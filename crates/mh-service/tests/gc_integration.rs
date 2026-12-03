//! Integration tests for MH-GC communication.
//!
//! Tests the registration, heartbeat, and re-registration flows between
//! Media Handler and Global Controller.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/mod.rs"]
mod test_common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use mh_service::config::Config;
use mh_service::errors::MhError;
use mh_service::grpc::GcClient;

use common::observability::testing::MetricAssertion;
use common::secret::SecretString;
use common::token_manager::TokenReceiver;
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
use opentelemetry::Context;
use proto_gen::dark_tower::internal::v1::media_handler_registry_service_server::{
    MediaHandlerRegistryService, MediaHandlerRegistryServiceServer,
};
use proto_gen::dark_tower::internal::v1::{
    HealthStatus, RegisterMhRequest, RegisterMhResponse, SendLoadReportRequest,
    SendLoadReportResponse,
};
use test_common::otel_capture::{
    install_test_propagator, SpanCapture, KNOWN_SPAN_ID_U64, KNOWN_TRACE_ID_U128,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

// ============================================================================
// Mock GC Server
// ============================================================================

/// Behavior mode for the mock GC server.
#[derive(Debug, Clone, Copy)]
enum MockBehavior {
    /// Accept all requests normally.
    Accept,
    /// Reject registrations.
    Reject,
    /// Return NOT_FOUND for load reports (simulates MH not registered).
    NotFound,
}

/// Mock GC server for testing MH registration and load reports.
struct MockGcServer {
    behavior: MockBehavior,
    load_report_interval_ms: u64,
    registration_count: AtomicU32,
    load_report_count: AtomicU32,
    registration_tx: Option<mpsc::Sender<RegisterMhRequest>>,
    load_report_tx: Option<mpsc::Sender<SendLoadReportRequest>>,
    /// Captures the inbound `traceparent` metadata value (if any) seen on
    /// each call, in call order — one send per RPC regardless of outcome.
    /// Used by the R-56 outbound-injection assertions in
    /// `otel_grpc_integration.rs`.
    traceparent_tx: Option<mpsc::Sender<Option<String>>>,
}

impl MockGcServer {
    fn new() -> Self {
        Self {
            behavior: MockBehavior::Accept,
            load_report_interval_ms: 10_000,
            registration_count: AtomicU32::new(0),
            load_report_count: AtomicU32::new(0),
            registration_tx: None,
            load_report_tx: None,
            traceparent_tx: None,
        }
    }

    fn accepting() -> Self {
        Self::new()
    }

    fn rejecting() -> Self {
        Self {
            behavior: MockBehavior::Reject,
            ..Self::new()
        }
    }

    fn not_found() -> Self {
        Self {
            behavior: MockBehavior::NotFound,
            ..Self::new()
        }
    }

    fn with_registration_channel(mut self, tx: mpsc::Sender<RegisterMhRequest>) -> Self {
        self.registration_tx = Some(tx);
        self
    }

    fn with_load_report_channel(mut self, tx: mpsc::Sender<SendLoadReportRequest>) -> Self {
        self.load_report_tx = Some(tx);
        self
    }

    fn with_load_report_interval(mut self, interval_ms: u64) -> Self {
        self.load_report_interval_ms = interval_ms;
        self
    }

    fn with_traceparent_channel(mut self, tx: mpsc::Sender<Option<String>>) -> Self {
        self.traceparent_tx = Some(tx);
        self
    }
}

/// Read the `traceparent` metadata value off an inbound request, if present.
fn extract_traceparent<T>(request: &Request<T>) -> Option<String> {
    request
        .metadata()
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

#[tonic::async_trait]
impl MediaHandlerRegistryService for MockGcServer {
    async fn register_mh(
        &self,
        request: Request<RegisterMhRequest>,
    ) -> Result<Response<RegisterMhResponse>, Status> {
        let traceparent = extract_traceparent(&request);
        let inner = request.into_inner();
        self.registration_count.fetch_add(1, Ordering::SeqCst);

        if let Some(tx) = &self.registration_tx {
            let _ = tx.send(inner.clone()).await;
        }
        if let Some(tx) = &self.traceparent_tx {
            let _ = tx.send(traceparent).await;
        }

        match self.behavior {
            MockBehavior::Accept | MockBehavior::NotFound => {
                Ok(Response::new(RegisterMhResponse {
                    accepted: true,
                    message: "Registration accepted".to_string(),
                    load_report_interval_ms: self.load_report_interval_ms,
                }))
            }
            MockBehavior::Reject => Ok(Response::new(RegisterMhResponse {
                accepted: false,
                message: "Registration rejected by mock".to_string(),
                load_report_interval_ms: 0,
            })),
        }
    }

    async fn send_load_report(
        &self,
        request: Request<SendLoadReportRequest>,
    ) -> Result<Response<SendLoadReportResponse>, Status> {
        let traceparent = extract_traceparent(&request);
        let inner = request.into_inner();
        self.load_report_count.fetch_add(1, Ordering::SeqCst);

        if let Some(tx) = &self.load_report_tx {
            let _ = tx.send(inner).await;
        }
        if let Some(tx) = &self.traceparent_tx {
            let _ = tx.send(traceparent).await;
        }

        match self.behavior {
            MockBehavior::NotFound => Err(Status::not_found("MH not registered with GC")),
            MockBehavior::Accept | MockBehavior::Reject => {
                Ok(Response::new(SendLoadReportResponse {
                    acknowledged: true,
                    timestamp: 1_700_000_000,
                }))
            }
        }
    }
}

// ============================================================================
// Test Helpers
// ============================================================================

/// The deployed `terminationGracePeriodSeconds`; the drain window is derived
/// from it, never restated.
const TEST_GRACE_SECONDS: u64 = 35;

fn test_config(gc_url: &str) -> Config {
    Config {
        grpc_bind_address: "0.0.0.0:50053".to_string(),
        health_bind_address: "0.0.0.0:8083".to_string(),
        webtransport_bind_address: "0.0.0.0:4434".to_string(),
        region: "us-east-1".to_string(),
        gc_grpc_url: gc_url.to_string(),
        handler_id: "mh-test-001".to_string(),
        ac_endpoint: "https://ac.example.com".to_string(),
        client_id: "media-handler".to_string(),
        client_secret: SecretString::from("test-client-secret"),
        tls_cert_path: "/dev/null".to_string(),
        tls_key_path: "/dev/null".to_string(),
        grpc_advertise_address: "https://localhost:50053".to_string(),
        webtransport_advertise_address: "https://localhost:4434".to_string(),
        ac_jwks_url: "http://localhost:8082/.well-known/jwks.json".to_string(),
        internal_ca_bundle_path: String::new(),
        internal_tls_cert_path: String::new(),
        internal_tls_key_path: String::new(),
        mc_grpc_tls_name: "mc-service.dark-tower.svc.cluster.local".to_string(),
        internal_tls_reload_interval: common::tls::DEFAULT_RELOAD_INTERVAL,
        media_dial_clock_skew_seconds: 30,
        max_pending_connections_per_participant: 2,
        max_connections: 500,
        quic_transport: mh_test_utils::admission::fixture_quic_transport(),
        stream_path: mh_test_utils::admission::fixture_stream_path_limits(),
        // Through the production check against a 1 GiB limit, never assembled.
        memory_budget: mh_service::config::check_pod_memory(
            262_144,
            40,
            mh_service::config::per_connection_memory_bound_bytes(
                &mh_test_utils::admission::fixture_quic_transport(),
            ),
            500,
            1 << 30,
        )
        .expect("fixture fits"),
        termination_grace_seconds: TEST_GRACE_SECONDS,
        drain_window: mh_service::config::drain_window_for(TEST_GRACE_SECONDS),
        meeting_owner_silence_timeout: std::time::Duration::from_secs(900),
        policy_limits: mh_test_utils::admission::fixture_policy_limits(),
        // Derived through the production function, never hand-assembled, so the
        // advertised `max_streams` below is a real derivation (Kind-overlay
        // values: 100 Mbit/s over a 2.5 Mbit/s video cost -> 40 streams).
        egress_admission: mh_service::config::EgressAdmission::derive(
            100_000_000,
            90_000,
            2_500_000,
            0.05,
            mh_test_utils::admission::fixture_policy_limits().max_total_egress_edges,
        )
        .expect("fixture budget derives a valid ceiling"),
        media_codec_profile: mh_service::config::MediaCodecProfile {
            audio_max_bitrate_bps: 48_000,
            audio_frame_rate_hz: 50,
            video_max_bitrate_bps: 800_000,
            video_frame_rate_hz: 30,
        },
        retired_keys_present: Vec::new(),
        media_latency_sample_ratio: 0.01,
        otel_enabled: false,
        otel_endpoint: String::new(),
        otel_sample_rate: 1.0,
        environment: "test".to_string(),
    }
}

/// A routing table with nothing installed: `current_streams` reports 0.
fn empty_routing() -> std::sync::Arc<mh_service::routing::RoutingTable> {
    std::sync::Arc::new(mh_service::routing::RoutingTable::unbounded_for_tests())
}

/// Create a mock `TokenReceiver` for testing.
fn mock_token_receiver() -> TokenReceiver {
    use std::sync::OnceLock;

    static TOKEN_SENDER: OnceLock<watch::Sender<SecretString>> = OnceLock::new();

    let sender = TOKEN_SENDER.get_or_init(|| {
        let (tx, _rx) = watch::channel(SecretString::from("test-service-token"));
        tx
    });

    TokenReceiver::from_watch_receiver(sender.subscribe())
}

/// The TLS fixture every mock GC in this file serves with and every client
/// verifies against: production dials GC over TLS only (ADR-0041), so the
/// tests do too. Clients dial 127.0.0.1 and verify the service name.
fn gc_tls() -> &'static common::tls::testing::TestTls {
    static TLS: std::sync::OnceLock<common::tls::testing::TestTls> = std::sync::OnceLock::new();
    TLS.get_or_init(|| common::tls::testing::TestTls::new("gc-service.test"))
}

async fn start_mock_gc_server(mock_gc: MockGcServer) -> (SocketAddr, CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel_token = CancellationToken::new();
    let cancel_token_clone = cancel_token.clone();

    let incoming = gc_tls().grpc_incoming(listener);

    let server = Server::builder()
        .add_service(MediaHandlerRegistryServiceServer::new(mock_gc))
        .serve_with_incoming_shutdown(incoming, async move {
            cancel_token_clone.cancelled().await;
        });

    tokio::spawn(async move {
        let _ = server.await;
    });

    // Give server time to start
    tokio::time::sleep(Duration::from_millis(50)).await;

    (addr, cancel_token)
}

// ============================================================================
// Registration Tests
// ============================================================================

#[tokio::test]
async fn test_gc_client_registration_success() {
    let mock_gc = MockGcServer::accepting();
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    assert!(!gc_client.is_registered());

    let snap = MetricAssertion::snapshot();
    gc_client.register().await.unwrap();

    assert!(gc_client.is_registered());

    // Histogram first — a `MetricAssertion` snapshot drains histograms on read.
    snap.histogram("mh_gc_registration_duration_seconds")
        .assert_observation_count_at_least(1);
    snap.counter("mh_gc_registration_total")
        .with_labels(&[("status", "success")])
        .assert_delta(1);

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_registration_rejected() {
    let mock_gc = MockGcServer::rejecting();
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    let snap = MetricAssertion::snapshot();
    let result = gc_client.register().await;
    assert!(result.is_err());
    assert!(!gc_client.is_registered());

    // Note: `gc_client::register` currently emits `status=success` even when
    // the RPC succeeds but `response.accepted=false` (see `gc_client.rs:149`
    // vs the `accepted` branch at `:152`). The `status=error` branch only
    // fires on an RPC-transport failure. This test exercises the "GC rejects
    // registration" path, so `status=success` is what reaches the counter.
    snap.histogram("mh_gc_registration_duration_seconds")
        .assert_observation_count_at_least(1);
    snap.counter("mh_gc_registration_total")
        .with_labels(&[("status", "success")])
        .assert_delta(1);

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_registration_content() {
    let (registration_tx, mut registration_rx) = mpsc::channel(1);
    let mock_gc = MockGcServer::accepting().with_registration_channel(registration_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config.clone(),
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    gc_client.register().await.unwrap();

    let request = registration_rx.recv().await.unwrap();
    assert_eq!(request.handler_id, config.handler_id);
    assert_eq!(request.region, config.region);
    // `max_streams` is the DERIVED egress stream ceiling — the same field
    // admission enforces and `mh_media_egress_stream_ceiling` publishes —
    // never the retired `MH_MAX_STREAMS`.
    assert_eq!(request.max_streams, config.egress_admission.stream_ceiling);
    assert_eq!(request.max_streams, 40);
    assert_eq!(request.grpc_endpoint, config.grpc_advertise_address);
    assert_eq!(
        request.webtransport_endpoint,
        config.webtransport_advertise_address
    );

    cancel_token.cancel();
}

// ============================================================================
// Load Report Tests
// ============================================================================

#[tokio::test]
async fn test_gc_client_load_report_success() {
    let (load_report_tx, mut load_report_rx) = mpsc::channel(1);
    let mock_gc = MockGcServer::accepting().with_load_report_channel(load_report_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config.clone(),
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    gc_client.register().await.unwrap();

    let snap = MetricAssertion::snapshot();
    gc_client
        .send_load_report(HealthStatus::Healthy)
        .await
        .unwrap();

    snap.histogram("mh_gc_heartbeat_latency_seconds")
        .assert_observation_count_at_least(1);
    snap.counter("mh_gc_heartbeats_total")
        .with_labels(&[("status", "success")])
        .assert_delta(1);

    let request = load_report_rx.recv().await.unwrap();
    assert_eq!(request.handler_id, config.handler_id);
    assert_eq!(request.health, 1); // HEALTHY
                                   // Unmeasured readings go out unset, never as a placeholder 0.
    assert_eq!(request.cpu_usage_percent, None);
    assert_eq!(request.memory_usage_percent, None);
    assert_eq!(request.bandwidth_usage_percent, None);

    cancel_token.cancel();
}

/// The health the caller passes is what goes on the wire (story 4 MH-3):
/// DRAINING is `HealthStatus::DRAINING = 4`, which GC parses and excludes from
/// selection. Positive arm: HEALTHY is 1. Over the real tonic channel.
#[tokio::test]
async fn test_gc_client_load_report_carries_the_given_health_on_the_wire() {
    let (load_report_tx, mut load_report_rx) = mpsc::channel(2);
    let mock_gc = MockGcServer::accepting().with_load_report_channel(load_report_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;
    let gc_url = format!("https://{addr}");
    let gc_client = GcClient::new(
        gc_url.clone(),
        mock_token_receiver(),
        test_config(&gc_url),
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();
    gc_client.register().await.unwrap();

    gc_client
        .send_load_report(HealthStatus::Healthy)
        .await
        .unwrap();
    gc_client
        .send_load_report(HealthStatus::Draining)
        .await
        .unwrap();
    assert_eq!(load_report_rx.recv().await.unwrap().health, 1);
    assert_eq!(load_report_rx.recv().await.unwrap().health, 4);
    cancel_token.cancel();
}

/// `current_streams` is REAL and is the SAME value `mh_media_egress_edges`
/// publishes (story 2 task 8).
///
/// Before this task `current_streams` was a hardcoded 0, which made GC's soft
/// filter `current_streams < max_streams` always true. Two encodings of one
/// runtime quantity — the gauge and the wire field — both read
/// `RoutingTable::total_edges()`; this asserts they agree, so the mh-media
/// board and GC's placement view cannot disagree about the same pod.
#[tokio::test]
async fn test_gc_client_load_report_carries_installed_streams_equal_to_the_gauge() {
    use mh_service::routing::MeetingPolicy;
    use mh_service::session::{ApplyOutcome, SessionManagerHandle};
    use mh_test_utils::admission::{fixture_policy_limits, never_binding};
    use mh_test_utils::media_policy::{egress, register_request};
    use mh_test_utils::session::apply_registered;

    // Snapshot FIRST: the actor resolves its handles at construction, on this
    // (current-thread) runtime's thread.
    let snap = MetricAssertion::snapshot();
    let session_manager = SessionManagerHandle::new_for_tests(never_binding());
    snap.gauge("mh_media_egress_edges")
        .with_labels(&[("key_custody", "operator")])
        .assert_value(0.0);

    let limits = fixture_policy_limits();
    let policy = MeetingPolicy::from_request(
        &register_request(
            "m-load",
            1,
            vec![egress(1, 1, 0, 2), egress(2, 2, 0, 1), egress(3, 3, 0, 1)],
        ),
        &limits,
    )
    .unwrap();
    // Register, then apply: the production order (see `mh_test_utils::session`).
    let outcome = apply_registered(&session_manager, policy).await;
    assert_eq!(outcome, ApplyOutcome::Applied);

    let (load_report_tx, mut load_report_rx) = mpsc::channel(1);
    let mock_gc = MockGcServer::accepting().with_load_report_channel(load_report_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;
    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let gc_client = GcClient::new(
        gc_url,
        mock_token_receiver(),
        config,
        session_manager.routing_table(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();
    gc_client.register().await.unwrap();
    gc_client
        .send_load_report(HealthStatus::Healthy)
        .await
        .unwrap();

    let request = load_report_rx.recv().await.unwrap();
    assert_eq!(request.current_streams, 3, "three installed egress streams");
    snap.gauge("mh_media_egress_edges")
        .with_labels(&[("key_custody", "operator")])
        .assert_value(f64::from(request.current_streams));

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_load_report_skipped_when_not_registered() {
    let mock_gc = MockGcServer::accepting();
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    // Don't register - load report should be silently skipped
    assert!(!gc_client.is_registered());

    // Should succeed (skipped, not failed)
    gc_client
        .send_load_report(HealthStatus::Healthy)
        .await
        .unwrap();

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_load_report_not_found_clears_registration() {
    // First register with an accepting server, then switch to NOT_FOUND
    // We use NOT_FOUND mock directly and manually set is_registered via register()
    let mock_gc = MockGcServer::not_found();
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    // Register (mock accepts registrations even in NotFound mode)
    gc_client.register().await.unwrap();
    assert!(gc_client.is_registered());

    // Load report should get NOT_FOUND and return NotRegistered
    let snap = MetricAssertion::snapshot();
    let result = gc_client.send_load_report(HealthStatus::Healthy).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, MhError::NotRegistered),
        "Expected NotRegistered, got: {err:?}"
    );

    snap.histogram("mh_gc_heartbeat_latency_seconds")
        .assert_observation_count_at_least(1);
    snap.counter("mh_gc_heartbeats_total")
        .with_labels(&[("status", "error")])
        .assert_delta(1);

    // is_registered should be cleared
    assert!(!gc_client.is_registered());

    cancel_token.cancel();
}

// ============================================================================
// R-56: Outbound trace-context injection tests
// ============================================================================
//
// `GcClient` wraps both `MediaHandlerRegistryServiceClient` construction
// sites with `common::observability::otel_grpc::client_interceptor()`. These
// tests exercise the REAL `GcClient` → mock-GC round trip (not the
// interceptor in isolation, which `otel_grpc.rs`'s own unit tests already
// cover) and assert the mock actually receives a `traceparent` header whose
// trace id matches a known ambient span the RPC call is wrapped in.

/// A remote `Context` with a known, fixed trace/span id — used as the
/// "caller's" ambient trace context for injection assertions.
fn known_remote_context() -> Context {
    Context::new().with_remote_span_context(SpanContext::new(
        TraceId::from(KNOWN_TRACE_ID_U128),
        SpanId::from(KNOWN_SPAN_ID_U64),
        TraceFlags::SAMPLED,
        true,
        TraceState::default(),
    ))
}

#[tokio::test]
async fn test_gc_client_register_injects_traceparent_matching_ambient_span() {
    install_test_propagator();
    // Needed for `set_parent`/`Span::current().context()` to do anything —
    // without an installed `OpenTelemetryLayer`, both are no-ops.
    let _capture = SpanCapture::install();

    let (traceparent_tx, mut traceparent_rx) = mpsc::channel(1);
    let mock_gc = MockGcServer::accepting().with_traceparent_channel(traceparent_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();
    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    let span = tracing::info_span!("test_register_root");
    assert!(span.set_parent(known_remote_context()).is_ok());
    async {
        gc_client.register().await.unwrap();
    }
    .instrument(span)
    .await;

    let traceparent = traceparent_rx
        .recv()
        .await
        .expect("mock GC should have received one RegisterMH call");
    let tp = traceparent.expect("RegisterMH RPC should carry a traceparent header");
    assert!(
        tp.starts_with("00-"),
        "traceparent header missing or malformed: {tp:?}"
    );
    let trace_id_hex = tp.get(3..35).unwrap_or_default();
    assert_eq!(
        trace_id_hex,
        format!("{KNOWN_TRACE_ID_U128:032x}"),
        "injected trace_id should match the ambient span's trace id"
    );

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_send_load_report_injects_traceparent_matching_ambient_span() {
    install_test_propagator();
    let _capture = SpanCapture::install();

    let (traceparent_tx, mut traceparent_rx) = mpsc::channel(2);
    let mock_gc = MockGcServer::accepting().with_traceparent_channel(traceparent_tx);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();
    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    // Register outside any ambient span (its own #[instrument] root span
    // still injects SOME traceparent — drain and discard it below).
    gc_client.register().await.unwrap();

    let span = tracing::info_span!("test_load_report_root");
    assert!(span.set_parent(known_remote_context()).is_ok());
    async {
        gc_client
            .send_load_report(HealthStatus::Healthy)
            .await
            .unwrap();
    }
    .instrument(span)
    .await;

    let _register_traceparent = traceparent_rx
        .recv()
        .await
        .expect("mock GC should have received the RegisterMH call first");
    let load_report_traceparent = traceparent_rx
        .recv()
        .await
        .expect("mock GC should have received the SendLoadReport call second");
    let tp = load_report_traceparent.expect("SendLoadReport RPC should carry a traceparent header");
    let trace_id_hex = tp.get(3..35).unwrap_or_default();
    assert_eq!(
        trace_id_hex,
        format!("{KNOWN_TRACE_ID_U128:032x}"),
        "injected trace_id should match the ambient span's trace id"
    );

    cancel_token.cancel();
}

#[tokio::test]
async fn test_gc_client_load_report_interval_from_gc() {
    let mock_gc = MockGcServer::accepting().with_load_report_interval(5000);
    let (addr, cancel_token) = start_mock_gc_server(mock_gc).await;

    let gc_url = format!("https://{addr}");
    let config = test_config(&gc_url);
    let token_rx = mock_token_receiver();

    let gc_client = GcClient::new(
        gc_url,
        token_rx,
        config,
        empty_routing(),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    gc_client.register().await.unwrap();

    // Interval should be updated from GC response
    assert_eq!(gc_client.load_report_interval_ms(), 5000);

    cancel_token.cancel();
}
