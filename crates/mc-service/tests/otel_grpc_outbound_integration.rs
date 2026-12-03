//! Integration test: outbound gRPC trace injection (R-56, MC as client).
//!
//! MC's outbound clients (`GcClient` → GC, `MhClient` → MH) are each built with
//! `otel_grpc::client_interceptor()`. When a call is made from within an active
//! span, the outbound request MUST carry a `traceparent` metadata entry whose
//! trace-id matches that span's trace-id. When there is NO active recording
//! span, no `traceparent` is injected (the `BoundedTraceContextPropagator`
//! skips an invalid context).
//!
//! Both clients are exercised (paired-test must-resolve: "both outbound
//! clients"). The mock servers capture inbound metadata via a server-side
//! interceptor; the assertion is on what MC actually put on the wire.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/mod.rs"]
mod test_common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::secret::SecretString;
use mc_service::config::Config;
use mc_service::grpc::{GcClient, MeetingProgramming, MhClient};
use mc_test_utils::media::{two_party_assignment, TEST_HANDLER_ID};
use mc_test_utils::mock_mh::MediaHandlerStub;
use mc_test_utils::test_token_receiver;
use proto_gen::dark_tower::internal::v1::global_controller_service_server::{
    GlobalControllerService, GlobalControllerServiceServer,
};
use proto_gen::dark_tower::internal::v1::media_handler_service_server::MediaHandlerServiceServer;
use proto_gen::dark_tower::internal::v1::{
    ComprehensiveHeartbeatRequest, ComprehensiveHeartbeatResponse, FastHeartbeatRequest,
    FastHeartbeatResponse, NotifyMeetingEndedRequest, NotifyMeetingEndedResponse,
    RegisterMcRequest, RegisterMcResponse,
};
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use test_common::otel_capture::{install_test_propagator, known_traceparent, SpanCapture};

// ---------------------------------------------------------------------------
// Metadata-capturing server interceptor + mocks
// ---------------------------------------------------------------------------

type Captured = Arc<Mutex<Vec<Option<String>>>>;

// `tonic::Status` is a large `Err` variant, but the `Interceptor` closure
// signature is fixed by tonic — boxing it isn't possible here.
fn capture_interceptor(store: Captured) -> impl tonic::service::Interceptor + Clone {
    move |req: Request<()>| -> Result<Request<()>, Status> {
        let tp = req
            .metadata()
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        store.lock().expect("capture mutex poisoned").push(tp);
        Ok(req)
    }
}

#[derive(Default)]
struct MockGc;

#[tonic::async_trait]
impl GlobalControllerService for MockGc {
    async fn register_mc(
        &self,
        _request: Request<RegisterMcRequest>,
    ) -> Result<Response<RegisterMcResponse>, Status> {
        Ok(Response::new(RegisterMcResponse {
            accepted: true,
            message: "ok".to_string(),
            fast_heartbeat_interval_ms: 10_000,
            comprehensive_heartbeat_interval_ms: 30_000,
            max_exclude_handler_ids: 16,
        }))
    }
    async fn fast_heartbeat(
        &self,
        _request: Request<FastHeartbeatRequest>,
    ) -> Result<Response<FastHeartbeatResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn comprehensive_heartbeat(
        &self,
        _request: Request<ComprehensiveHeartbeatRequest>,
    ) -> Result<Response<ComprehensiveHeartbeatResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
    async fn notify_meeting_ended(
        &self,
        _request: Request<NotifyMeetingEndedRequest>,
    ) -> Result<Response<NotifyMeetingEndedResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn acquire_media_handler(
        &self,
        _request: Request<proto_gen::dark_tower::internal::v1::AcquireMediaHandlerRequest>,
    ) -> Result<Response<proto_gen::dark_tower::internal::v1::AcquireMediaHandlerResponse>, Status>
    {
        // Not exercised by these tests (MC's replacement client lands in MC-C).
        Err(Status::unimplemented("not used"))
    }
}

/// The TLS fixture every mock GC in this file serves with and every client
/// verifies against: production dials GC over TLS only (ADR-0041), so the
/// tests do too. Clients dial 127.0.0.1 and verify the service name.
fn gc_tls() -> &'static common::tls::testing::TestTls {
    static TLS: std::sync::OnceLock<common::tls::testing::TestTls> = std::sync::OnceLock::new();
    TLS.get_or_init(|| common::tls::testing::TestTls::new("gc-service.test"))
}

async fn start_gc_server(store: Captured) -> (SocketAddr, CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let incoming = gc_tls().grpc_incoming(listener);
    let server = Server::builder()
        .add_service(GlobalControllerServiceServer::with_interceptor(
            MockGc,
            capture_interceptor(store),
        ))
        .serve_with_incoming_shutdown(incoming, async move { cancel_clone.cancelled().await });
    tokio::spawn(async move {
        let _ = server.await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (addr, cancel)
}

async fn start_mh_server(store: Captured) -> (SocketAddr, CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let incoming = mc_test_utils::mock_mh::mh_tls().grpc_incoming(listener);
    let server = Server::builder()
        .add_service(MediaHandlerServiceServer::with_interceptor(
            // The shared stub, wrapped in this test's capture interceptor
            // rather than served by `MediaHandlerStub::spawn` — the subject
            // here is the outbound `traceparent` metadata, which only the
            // interceptor sees. Programmed successfully so the push confirms
            // and the assertion is about tracing, not about divergence.
            MediaHandlerStub::builder()
                .programs_successfully(TEST_HANDLER_ID)
                .build(),
            capture_interceptor(store),
        ))
        .serve_with_incoming_shutdown(incoming, async move { cancel_clone.cancelled().await });
    tokio::spawn(async move {
        let _ = server.await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (addr, cancel)
}

fn test_config(gc_url: &str) -> Config {
    let media = test_common::client_media_config();
    Config {
        mc_id: "mc-test-001".to_string(),
        region: "us-east-1".to_string(),
        webtransport_bind_address: "0.0.0.0:4433".to_string(),
        grpc_bind_address: "0.0.0.0:50052".to_string(),
        health_bind_address: "0.0.0.0:8081".to_string(),
        redis_url: SecretString::from("redis://localhost:6379"),
        gc_grpc_url: gc_url.to_string(),
        max_meetings: 1000,
        max_participants: 10000,
        clock_skew_seconds: 5,
        disconnect_grace_period_seconds: 30,
        meeting_join_window_seconds: mc_service::actors::meeting_timers::MAX_JOIN_WINDOW.as_secs(),
        quic_max_idle_timeout_seconds: 10,
        binding_token_secret: SecretString::from("dGVzdC1zZWNyZXQ="),
        ac_endpoint: "https://ac.example.com".to_string(),
        client_id: "mc-service".to_string(),
        client_secret: SecretString::from("test-client-secret"),
        ac_jwks_url: "https://ac.example.com/.well-known/jwks.json".to_string(),
        internal_ca_bundle_path: String::new(),
        internal_tls_cert_path: String::new(),
        internal_tls_key_path: String::new(),
        mh_grpc_tls_name: "mh-service.dark-tower.svc.cluster.local".to_string(),
        internal_tls_reload_interval: common::tls::DEFAULT_RELOAD_INTERVAL,
        tls_cert_path: "/dev/null".to_string(),
        tls_key_path: "/dev/null".to_string(),
        grpc_advertise_address: "https://localhost:50052".to_string(),
        webtransport_advertise_address: "https://localhost:4433".to_string(),
        otel_enabled: false,
        otel_endpoint: String::new(),
        otel_sample_rate: 1.0,
        environment: "development".to_string(),
        // Sourced from the shared fixture rather than restated. Its rustdoc
        // carries the load-bearing claim — these values match the ConfigMap, so
        // a test asserting on a directive's encoding parameters is asserting
        // the SHIPPED configuration and not a test-only one. A local copy
        // asserts that silently and drifts the moment the ConfigMap moves.
        receive_slot_caps: media.receive_slot_caps,
        media_connect_settle_ms: 1500,
        mh_heartbeat_timeout_ms: 6000,
        kek_rotation_debounce_seconds: 60,
        media_dial_token_ttl_seconds: test_common::media_dial_timing().ttl_seconds(),
        mh_replacement_min_interval_ms: 1000,
        mh_replacement_backoff_max_ms: 30000,
        planned_transfer_margin_ms: 5000,
        client_loss_disagreement: mc_service::media_routing::DisagreementThreshold::new(
            mc_service::media_routing::DisagreementFraction::new(0.5).unwrap(),
            std::num::NonZeroU32::new(3).unwrap(),
        ),
        max_receive_capability_declarations: media.max_receive_capability_declarations,
        audio_encoding: media.audio_encoding,
        video_encoding: media.video_encoding,
    }
}

/// Rebuild the fixed `traceparent`'s remote `Context` via the global
/// propagator, so a span parented to it produces the known trace-id.
fn known_remote_context() -> opentelemetry::Context {
    let mut carrier = HashMap::new();
    carrier.insert("traceparent".to_string(), known_traceparent());
    opentelemetry::global::get_text_map_propagator(|p| p.extract(&carrier))
}

fn expected_trace_id() -> String {
    known_traceparent()[3..35].to_string()
}

fn captured_traceparents(store: &Captured) -> Vec<Option<String>> {
    store.lock().expect("capture mutex poisoned").clone()
}

// ---------------------------------------------------------------------------
// GcClient
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gc_client_register_injects_active_span_traceparent() {
    install_test_propagator();
    let _capture = SpanCapture::install();

    let store: Captured = Arc::new(Mutex::new(Vec::new()));
    let (addr, cancel) = start_gc_server(Arc::clone(&store)).await;
    let gc_url = format!("https://{addr}");
    let gc_client = GcClient::new(
        gc_url.clone(),
        test_token_receiver(),
        test_config(&gc_url),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    let span = tracing::info_span!("mc.outbound.gc");
    assert!(span.set_parent(known_remote_context()).is_ok());
    gc_client.register().instrument(span).await.unwrap();

    let captured = captured_traceparents(&store);
    assert_eq!(captured.len(), 1, "expected exactly one register_mc call");
    let tp = captured[0]
        .as_ref()
        .expect("GC register_mc must carry a traceparent");
    assert!(tp.starts_with("00-"), "malformed traceparent: {tp:?}");
    assert_eq!(
        &tp[3..35],
        expected_trace_id(),
        "outbound GC traceparent trace-id must match the active span"
    );

    cancel.cancel();
}

// ---------------------------------------------------------------------------
// MhClient
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mh_client_register_meeting_injects_active_span_traceparent() {
    install_test_propagator();
    let _capture = SpanCapture::install();

    let store: Captured = Arc::new(Mutex::new(Vec::new()));
    let (addr, cancel) = start_mh_server(Arc::clone(&store)).await;
    let mh_endpoint = format!("https://{addr}");
    let mh_client = MhClient::new(
        test_token_receiver(),
        mc_test_utils::mock_mh::mh_tls().grpc_connector(),
    );

    let span = tracing::info_span!("mc.outbound.mh");
    assert!(span.set_parent(known_remote_context()).is_ok());
    let assignment = two_party_assignment();
    mh_client
        .register_meeting(&MeetingProgramming {
            mh_grpc_endpoint: &mh_endpoint,
            expected_handler_id: TEST_HANDLER_ID,
            meeting_id: "meeting-otel",
            mc_id: "mc-test-001",
            mc_grpc_endpoint: "https://mc:50052",
            assignment: &assignment,
            policy_generation: std::num::NonZeroU64::MIN,
            heartbeat_interval_ms: 2_000,
            media_dial_public_key: [0x5a; 32],
            restart_floor_adoptable: false,
        })
        .instrument(span)
        .await
        .unwrap();

    let captured = captured_traceparents(&store);
    assert_eq!(
        captured.len(),
        1,
        "expected exactly one register_meeting call"
    );
    let tp = captured[0]
        .as_ref()
        .expect("MH register_meeting must carry a traceparent");
    assert_eq!(
        &tp[3..35],
        expected_trace_id(),
        "outbound MH traceparent trace-id must match the active span"
    );

    cancel.cancel();
}

/// Negative (both clients share the interceptor): with NO active recording
/// span, `client_interceptor` injects nothing — the outbound request carries no
/// `traceparent`. Guards against a hard-coded/garbage header being emitted when
/// there's no trace to propagate.
#[tokio::test]
async fn outbound_without_active_span_injects_no_traceparent() {
    install_test_propagator();
    // Deliberately NO SpanCapture / no instrumented span.

    let store: Captured = Arc::new(Mutex::new(Vec::new()));
    let (addr, cancel) = start_gc_server(Arc::clone(&store)).await;
    let gc_url = format!("https://{addr}");
    let gc_client = GcClient::new(
        gc_url.clone(),
        test_token_receiver(),
        test_config(&gc_url),
        gc_tls().grpc_connector(),
    )
    .await
    .unwrap();

    gc_client.register().await.unwrap();

    let captured = captured_traceparents(&store);
    assert_eq!(captured.len(), 1);
    assert!(
        captured[0].is_none(),
        "no active span ⇒ no traceparent should be injected, got {:?}",
        captured[0]
    );

    cancel.cancel();
}
