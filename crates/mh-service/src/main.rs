//! Media Handler
//!
//! SFU (Selective Forwarding Unit) for real-time media routing.
//!
//! # Servers
//!
//! The Media Handler runs multiple servers:
//! - gRPC server for MC→MH communication (default: 0.0.0.0:50053)
//! - HTTPS server for health endpoints and metrics (0.0.0.0:8083; TLS only, ADR-0041)
//! - WebTransport server for client media (default: 0.0.0.0:4434) — stub
//!
//! # Startup Flow (ADR-0010)
//!
//! 1. Load configuration from environment
//! 2. Initialize Prometheus metrics recorder (ADR-0011)
//! 3. Spawn `TokenManager` for OAuth token acquisition from AC
//! 4. Start health HTTPS server (liveness, readiness, metrics)
//! 5. Start gRPC server for MC→MH communication
//! 6. Create `GcClient` and spawn GC task (registration + load reports)
//! 7. Wait for shutdown signal, then DRAIN (ADR-0039 §7; `mh_service::drain`)

#![warn(clippy::pedantic)]
#![allow(clippy::too_many_lines)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::jwt::JwksClient;
use common::token_manager::{spawn_token_manager, TokenManagerConfig};
use mh_service::config::Config;
use mh_service::errors::MhError;
use mh_service::grpc::{gc_task, GcClient, McClient, MhAuthLayer, MhMediaService};
use mh_service::observability::{health_router, HealthState};
use mh_service::session::{SessionManagerHandle, StreamAdmission};
use mh_service::webtransport::connection::ClientAdmission;
use mh_service::webtransport::WebTransportServer;
use proto_gen::dark_tower::internal::v1::media_handler_service_server::MediaHandlerServiceServer;
use tokio::signal;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Default timeout for initial token acquisition.
const TOKEN_ACQUISITION_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum accepted encoded size of an inbound MC→MH gRPC message.
///
/// 4 MiB, matching tonic's own default — stated rather than inherited. See the
/// call site for why this is the outermost bound on the control plane.
const MAX_GRPC_DECODING_BYTES: usize = 4 * 1024 * 1024;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load configuration BEFORE the tracing subscriber: the R-55 OTel layer
    // needs the endpoint/sample-rate from config, and the subscriber can only
    // be `.init()`'d once. A config-load failure here has no subscriber to log
    // through yet — it propagates as a non-zero exit via the default Debug-to-
    // stderr dump, same as AC's exemplar; nothing is lost because no spans/logs
    // have been emitted yet.
    //
    // One structured ERROR line first, in the same JSON shape the subscriber
    // would have produced, so a refusal is legible in the log pipeline as well
    // as on stderr. This matters most for the boot memory check (story 3
    // R-21): a pod that refuses to boot shows only as CrashLoopBackOff, and
    // this line — target `mh.config`, message beginning "Pod memory check
    // failed: refusing to start" — names every term, its key and the levers.
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            // serde_json, never `{:?}`: Debug escaping is not JSON, and the
            // message can carry operator-supplied values.
            eprintln!(
                "{}",
                serde_json::json!({
                    "level": "ERROR",
                    "target": "mh.config",
                    "fields": { "message": error.to_string() },
                })
            );
            return Err(error.into());
        }
    };

    // R-55: initialize the OpenTelemetry SDK only when explicitly enabled
    // (OTEL_ENABLED=true). `init_otel` is async, eagerly probes the collector,
    // and fails hard at init on an unreachable/misconfigured endpoint so the
    // pod fails K8s readiness instead of silently dropping spans. When OTel is
    // disabled, `otel_config()` returns `None`, `init_otel` is never called (no
    // probe), and no OTel layer is composed.
    let otel = match config.otel_config() {
        Some(otel_cfg) => Some(
            common::observability::otel::init_otel(
                "media-handler",
                env!("CARGO_PKG_VERSION"),
                &config.environment,
                otel_cfg,
            )
            .await?,
        ),
        None => None,
    };
    // Split into the composable layer and the RAII guard. `_otel_guard` is held
    // to the end of `main` so pending spans flush on shutdown via Drop; it is a
    // NAMED binding (not bare `_`) so it is not dropped immediately.
    let (otel_layer, _otel_guard) = match otel {
        Some(init) => (Some(init.layer), Some(init.guard)),
        None => (None, None),
    };

    // Initialize tracing with JSON structured logging. The OTel layer (if any)
    // composes onto the bare registry first; the default-off path adds zero
    // layers. JSON format enables robust parsing in Promtail without brittle regex.
    tracing_subscriber::registry()
        .with(otel_layer)
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mh_service=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer().json())
        .init();

    info!("Starting Media Handler");

    info!(
        region = %config.region,
        handler_id = %config.handler_id,
        grpc_bind_address = %config.grpc_bind_address,
        health_bind_address = %config.health_bind_address,
        webtransport_bind_address = %config.webtransport_bind_address,
        grpc_advertise_address = %config.grpc_advertise_address,
        webtransport_advertise_address = %config.webtransport_advertise_address,
        max_connections = config.max_connections,
        media_dial_clock_skew_seconds = config.media_dial_clock_skew_seconds,
        max_pending_connections_per_participant = config.max_pending_connections_per_participant,
        // ADR-0036 §1 QUIC transport parameters and the derived drain window.
        //
        // Layer-qualified `transport_` prefix on purpose: without it this line
        // would carry unrelated `max_`-prefixed fields — `max_connections`
        // (enforced by MH at accept) and the QUIC uni-stream bound (enforced by
        // quinn) — whose names suggest a kinship they do not have. The prefix
        // states which layer enforces the value. (The retired `max_streams` is
        // deliberately ABSENT from this line: nothing reads `MH_MAX_STREAMS`;
        // the value advertised to GC is `egress_stream_ceiling` below.)
        //
        // BOTH links of the frames->bytes conversion are printed. Logging only
        // frames hides the conversion at the exact moment an operator is
        // debugging it; logging bytes under a `_frames` name is the unit lie
        // this task exists to remove. `..._ms` is the figure ADR-0036 §1
        // actually reasons with (its "93 seconds of queued audio").
        //
        // Provenance is NOT visible here and cannot be: some of these are
        // ConfigMap keys and some are compile-time constants. `config.rs`
        // groups them so the distinction is legible in one place.
        transport_max_concurrent_uni_streams = config.quic_transport.max_concurrent_uni_streams,
        transport_datagram_send_buffer_audio_frames =
            config.quic_transport.datagram_send_buffer_audio_frames,
        transport_datagram_send_buffer_bytes = config.quic_transport.datagram_send_buffer_bytes,
        transport_datagram_send_buffer_ms = config.quic_transport.datagram_send_buffer_ms(),
        transport_datagram_receive_buffer_bytes = mh_service::config::DATAGRAM_RECEIVE_BUFFER_BYTES,
        // The negotiated wire limit. quinn derives it from the receive buffer,
        // so an operator debugging datagrams too large to send would otherwise
        // have to read quinn's source to learn it.
        transport_max_datagram_frame_size_bytes =
            config.quic_transport.max_datagram_frame_size_bytes(),
        transport_receive_window_bytes = mh_service::config::CONNECTION_RECEIVE_WINDOW_BYTES,
        transport_stream_receive_window_bytes = mh_service::config::STREAM_RECEIVE_WINDOW_BYTES,
        transport_keepalive_interval_ms = config.quic_transport.keepalive_interval_ms,
        transport_max_idle_timeout_ms = config.quic_transport.max_idle_timeout_ms,
        // BOTH conversion factors, so `frames x bytes_factor = bytes` AND
        // `frames x ms_factor = ms` are each checkable from this one line
        // rather than from source. The ms link matters at least as much as the
        // bytes link: `transport_datagram_send_buffer_ms` is the field an
        // operator actually reasons with, since queued-audio latency is the
        // quantity ADR-0036 §1 frames its whole complaint around.
        nominal_audio_frame_bytes = mh_service::config::NOMINAL_AUDIO_FRAME_BYTES,
        audio_frame_duration_ms = mh_service::config::AUDIO_FRAME_DURATION_MS,
        egress_queue_frames = mh_service::config::EGRESS_QUEUE_FRAMES,
        // Drain chain (ADR-0039 §7): seconds end to end, so nothing here is a
        // unit conversion. drain = grace − margin, no cap.
        termination_grace_seconds = config.termination_grace_seconds,
        shutdown_margin_seconds = mh_service::config::SHUTDOWN_MARGIN_SECONDS,
        drain_window_seconds = config.drain_window.as_secs(),
        // Owner-silence release (ADR-0039 §6).
        meeting_owner_silence_timeout_seconds = config.meeting_owner_silence_timeout.as_secs(),
        // ADR-0036 §8 policy bounds (REQUIRED since story 2 R-22). Logged for
        // two reasons: this line is where an operator reads the effective
        // value of every bound without reading the ConfigMap AND the pod start
        // time, and it is a TEST CONTRACT (below).
        max_egress_streams_per_meeting = config.policy_limits.max_egress_streams_per_meeting,
        max_candidate_sources_per_egress = config.policy_limits.max_candidate_sources_per_egress,
        max_total_egress_edges = config.policy_limits.max_total_egress_edges,
        policy_apply_timeout_ms = config.policy_limits.policy_apply_timeout_ms,
        // Registered-meeting cap (story 2 R-21), a resource guard.
        max_registered_meetings = config.policy_limits.max_registered_meetings,
        // Source-stream bound (story 3), a pre-allocation guard.
        max_source_streams_per_meeting = config.policy_limits.max_source_streams_per_meeting,
        // The shared media-codec-profile values both derived costs come from.
        media_audio_max_bitrate_bps = config.media_codec_profile.audio_max_bitrate_bps,
        media_audio_frame_rate_hz = config.media_codec_profile.audio_frame_rate_hz,
        media_video_max_bitrate_bps = config.media_codec_profile.video_max_bitrate_bps,
        media_video_frame_rate_hz = config.media_codec_profile.video_frame_rate_hz,
        // Egress-budget admission chain (story 2 R-19, R-23). BOTH ends of the
        // single bits->bytes conversion are logged, so it is checkable from
        // this line: the budget `_bps` is the ConfigMap value verbatim and the
        // cost `_bps` are DERIVED from the profile values above (BITS),
        // the `_bytes_per_second` fields are what enforcement and the gauges
        // read. `egress_stream_ceiling` is the value enforced at admission AND
        // advertised to GC as `max_streams` — the same field.
        egress_budget_bps = config.egress_admission.budget_bps,
        egress_budget_bytes_per_second = config.egress_admission.budget_bytes_per_second,
        stream_cost_audio_bps = config.egress_admission.stream_cost_audio_bps,
        stream_cost_audio_bytes_per_second =
            config.egress_admission.stream_cost_audio_bytes_per_second,
        stream_cost_video_bps = config.egress_admission.stream_cost_video_bps,
        stream_cost_video_bytes_per_second =
            config.egress_admission.stream_cost_video_bytes_per_second,
        egress_stream_ceiling = config.egress_admission.stream_ceiling,
        egress_stream_ceiling_floor = mh_service::config::MIN_EGRESS_STREAM_CEILING,
        egress_stream_ceiling_recommended_min =
            mh_service::config::EGRESS_STREAM_CEILING_RECOMMENDED_MIN,
        egress_rejection_ratio_threshold = config.egress_admission.rejection_ratio_threshold,
        otel_sample_rate = config.otel_sample_rate,
        environment = %config.environment,
        // PROVENANCE. Every ConfigMap key on this line is a REQUIRED read, so
        // its provenance is necessarily `env` — absence refuses to start, and
        // there is no default to confuse it with.
        media_latency_sample_ratio = config.media_latency_sample_ratio,
        // OPERATOR-FACING only: nothing parses this line. What the running
        // process loaded is read from the static gauges
        // `observability::metrics::publish_egress_admission` sets (env-test
        // 01), because a startup log line is lost to log rotation on a
        // long-lived pod.
        "Configuration loaded successfully"
    );

    // Stream-path limits and the boot memory check (story 3 R-21, R-23). All
    // REQUIRED reads, so provenance is `env`. The memory figures are the ones
    // `config::check_pod_memory` certified; OPS-B's runbook anchors on target
    // `mh.config.memory`.
    info!(
        target: "mh.config.memory",
        stream_opens_per_connection_per_sec = config.stream_path.opens_per_connection_per_sec,
        egress_stream_backlog_bytes = config.stream_path.egress_stream_backlog_bytes,
        stream_mid_frame_stall_ms =
            u64::try_from(config.stream_path.mid_frame_stall.as_millis()).unwrap_or(u64::MAX),
        pod_memory_limit_bytes = config.memory_budget.limit_bytes,
        memory_check_allowed_bytes = config.memory_budget.allowed_bytes,
        memory_check_backlog_term_bytes = config.memory_budget.backlog_term_bytes,
        memory_check_per_connection_bytes = config.memory_budget.per_connection_bytes,
        memory_check_connection_term_bytes = config.memory_budget.connection_term_bytes,
        memory_check_required_bytes = config.memory_budget.required_bytes,
        memory_check_headroom_bytes = config.memory_budget.headroom_bytes(),
        connection_send_window_bytes = mh_service::config::CONNECTION_SEND_WINDOW_BYTES,
        connection_receive_window_bytes = mh_service::config::CONNECTION_RECEIVE_WINDOW_BYTES,
        memory_check_backlog_allocation_factor = mh_service::config::BACKLOG_ALLOCATION_FACTOR,
        "Pod memory check passed: bounded media buffers fit the allowed share of the pod \
         memory limit (terms as computed by config::check_pod_memory)"
    );

    // Retired keys still present in the environment (two-deploy retirement,
    // step 1: present ON PURPOSE, so INFO, not WARN). Names only — never a
    // value — so nobody tunes a key believing it still applies.
    if !config.retired_keys_present.is_empty() {
        info!(
            retired_keys = ?config.retired_keys_present,
            "Retired configuration keys are set and IGNORED by this image (see RETIRED_KEYS in \
             crates/mh-service/src/config.rs for why each is still listed)"
        );
    }

    // The derived STREAM ceiling, loudly, on its own line (never "subscriber
    // ceiling": a subscriber holds N slots).
    info!(
        egress_stream_ceiling = config.egress_admission.stream_ceiling,
        egress_budget_bps = config.egress_admission.budget_bps,
        egress_stream_ceiling_recommended_min =
            mh_service::config::EGRESS_STREAM_CEILING_RECOMMENDED_MIN,
        "Egress stream ceiling derived: this handler admits and advertises to GC at most this \
         many egress streams across all meetings"
    );
    // The ADVISORY nudge. INFO, not WARN, deliberately: it fires on the
    // unsized ConfigMap placeholder by design and goes quiet once a production
    // budget is set — a configuration state, not a danger. A WARN here would
    // train operators to ignore WARNs.
    if config.egress_admission.below_recommended_min() {
        info!(
            egress_stream_ceiling = config.egress_admission.stream_ceiling,
            egress_stream_ceiling_recommended_min =
                mh_service::config::EGRESS_STREAM_CEILING_RECOMMENDED_MIN,
            "Configure me: the egress stream ceiling is below the recommended minimum (one \
             full all-hear-all meeting at the demo size). Set MH_EGRESS_BUDGET_BPS in \
             infra/services/mh-service/config.env to this deployment's expected peak \
             egress. This handler boots and serves as configured."
        );
    }

    // Registered-meeting cap, implausibly low. A WARN (unlike the egress nudge
    // above): the deployed value is far above this, so reaching it means
    // someone lowered the key — and the cap is consumed by every meeting whose
    // MC never calls EndMeeting, so a low value is a registration outage
    // waiting for uptime. It still boots: a small cap is legal.
    if config.policy_limits.max_registered_meetings
        < mh_service::config::REGISTERED_MEETINGS_ADVISORY_MIN
    {
        warn!(
            max_registered_meetings = config.policy_limits.max_registered_meetings,
            registered_meetings_advisory_min = mh_service::config::REGISTERED_MEETINGS_ADVISORY_MIN,
            "MH_MAX_REGISTERED_MEETINGS is implausibly low: new meetings are refused once \
             this many are registered, and a meeting whose MC never sends EndMeeting stays \
             registered until restart. Check the value in \
             infra/services/mh-service/config.env"
        );
    }

    // Initialize Prometheus metrics recorder (ADR-0011)
    // This must happen before any metrics are recorded
    info!("Initializing Prometheus metrics recorder...");
    let prometheus_handle =
        mh_service::observability::metrics::init_metrics_recorder().map_err(|e| {
            error!(error = %e, "Failed to install Prometheus metrics recorder");
            e
        })?;
    // Zero-initialize discrete-event counters so each series is present at 0 from
    // process start (counter-visibility fix). Infallible; runs right after the
    // recorder installs and before any event can fire. (The media-frame counters
    // are covered separately by `resolve_media_handles()` below.)
    mh_service::observability::metrics::zero_initialize_counters();
    // Egress-budget static gauges: AFTER the recorder, or they go nowhere and
    // the series silently never appear. Published from the same
    // `EgressAdmission` fields admission and `gc_client` read.
    mh_service::observability::metrics::publish_egress_admission(
        &config.egress_admission,
        &config.policy_limits,
    );
    // Story 4 MH-3 config gauges, from the same fields the owner-silence timer
    // and `build_transport_config` read.
    mh_service::observability::metrics::publish_liveness_config(
        config.meeting_owner_silence_timeout,
        config.quic_transport.max_idle_timeout_ms,
    );
    // Story 4 MC-F (O9): the planned-drain window, from the SAME field
    // `drain::run` waits on — present from process start, drained or not.
    mh_service::observability::metrics::publish_drain_window(config.drain_window);
    info!("Prometheus metrics recorder initialized");

    // Initialize health state
    let health_state = Arc::new(HealthState::new());

    // Create shutdown token. Cancelled ONLY by the drain coordinator, after
    // the drain (`mh_service::drain::run`).
    let shutdown_token = CancellationToken::new();
    // The process drain state (story 4 MH-3): read by the GC task (load-report
    // health) and the session actor (heartbeat ServingState).
    let (drain_tx, drain_rx) = mh_service::drain::channel();

    // Spawn TokenManager for OAuth token acquisition (ADR-0003)
    info!(
        ac_endpoint = %config.ac_endpoint,
        ac_client_assertion_path = %config.ac_client_assertion_path,
        "Spawning TokenManager for AC authentication..."
    );

    // ADR-0041: internal links are TLS-only. A plaintext URL stops startup, and
    // every client of an internal server is built from the CA bundle.
    config
        .require_tls_internal_urls()
        .map_err(|e| MhError::Config(e.to_string()))?;
    let on_tls_event: common::tls::TlsEventCallback =
        Arc::new(mh_service::observability::metrics::record_tls_event);
    let trust = common::tls::TrustBundle::load(
        &config.internal_ca_bundle_path,
        config.internal_tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| {
        error!(error = %e, "Failed to load the internal CA bundle");
        MhError::Config(format!("internal CA bundle: {e}"))
    })?;

    let token_config = TokenManagerConfig::new_secure(
        config.ac_endpoint.clone(),
        config.ac_client_assertion_path.clone(),
        common::jwt::SCOPE_CALL_MC,
        Arc::clone(&trust),
    )
    .map_err(|e| {
        error!(error = %e, "Failed to create TokenManager config");
        MhError::TokenAcquisition(format!("TokenManager config error: {e}"))
    })?
    .with_on_refresh(Arc::new(|event| {
        mh_service::observability::metrics::record_token_refresh_metrics(&event);
    }));

    // One token per recipient (ADR-0041 §3): each carries only the scope of
    // the service it is presented to, so a token one peer receives is worth
    // nothing at the other.
    let gc_token_config = token_config
        .clone()
        .with_scope(common::jwt::SCOPE_CALL_GC)
        .map_err(|e| MhError::TokenAcquisition(format!("TokenManager config error: {e}")))?;
    let (mc_token_task_handle, mc_token_rx) = acquire_initial_token(token_config).await?;
    let (gc_token_task_handle, gc_token_rx) = acquire_initial_token(gc_token_config).await?;

    info!("TokenManagers spawned successfully, initial tokens acquired");

    // Initialize the AC JWKS client — for MhAuthLayer's SERVICE tokens only.
    // Client admission never touches it: a `media_dial` token is verified
    // against its meeting's registered key (ADR-0039 §5), and MH never fetches
    // a key for it.
    info!(
        ac_jwks_url = %config.ac_jwks_url,
        "Initializing JWKS client..."
    );
    let jwks_http = trust
        .http_client_builder(&common::tls::VerifyName::Dialled)
        .map_err(|e| MhError::Config(format!("JWKS client creation failed: {e}")))?
        .build()
        .map_err(|e| {
            error!(error = %e, "Failed to create JWKS client");
            MhError::Config(format!("JWKS client creation failed: {e}"))
        })?;
    let jwks_client = Arc::new(JwksClient::with_http_client(
        config.ac_jwks_url.clone(),
        jwks_http,
    ));

    info!("JWKS client initialized");

    // Create session manager actor for meeting registration and connection tracking
    // The actor enforces the derived stream ceiling from the ONE
    // `EgressAdmission` computed at config load (story 2 R-19). Built AFTER the
    // metrics recorder, so the admission handles it resolves are live.
    // Media forward-path setup (ADR-0036 §11): every metric handle the hot
    // path uses is resolved ONCE, here, before any connection exists — so no
    // registry lookup can occur per frame. This is the sibling half of the
    // layout constraint; `crate::media` never resolves a handle. Resolved
    // before the session manager so its routing table's stream edges count
    // through these same handles.
    let media_setup = mh_service::media::MediaSetup {
        handles: Arc::new(mh_service::observability::metrics::resolve_media_handles()),
        latency_sample_ratio: config.media_latency_sample_ratio,
        stream_path: config.stream_path,
        downlink_channel_capacity: mh_service::media::downlink_channel_capacity(
            config.egress_admission.stream_ceiling,
        ),
    };
    // Per-meeting MH -> MC heartbeat (story 4 MH-2; ADR-0039 §1): the actor
    // builds beats into a bounded queue; the sender task (spawned below) sends
    // them. The jitter RNG is entropy-seeded here, and only here.
    let (heartbeat_tx, heartbeat_rx) =
        tokio::sync::mpsc::channel(mh_service::session::heartbeat::HEARTBEAT_QUEUE_CAPACITY);
    let session_manager = SessionManagerHandle::with_edge_context(
        StreamAdmission::from(&config.egress_admission),
        mh_service::media::edge_runtime::EdgeContext::new(
            config.stream_path.egress_stream_backlog_bytes,
            Arc::clone(&media_setup.handles),
        ),
        mh_service::session::heartbeat::HeartbeatSetup {
            handler_id: config.handler_id.clone(),
            commands: heartbeat_tx,
            rng: rand::make_rng(),
            drain: drain_rx.clone(),
            owner_silence_timeout: config.meeting_owner_silence_timeout,
        },
    );
    // MC endpoints arrive in RegisterMeeting as pod IPs: each must prove to be
    // an MC (ADR-0041 §2). One connector for heartbeats and notifications.
    let mc_connector = trust
        .grpc_connector(&common::tls::VerifyName::Service(
            config.mc_grpc_tls_name.clone(),
        ))
        .map_err(|e| MhError::Config(format!("MC connector: {e}")))?;
    // The sender holds only a WEAK handle to the actor's mailbox, so it never
    // keeps the actor alive; it stops on shutdown (aborting in-flight beats,
    // so SIGTERM never waits on MC) or when the actor goes away.
    tokio::spawn(
        mh_service::grpc::heartbeat_sender::HeartbeatSender::new(
            Arc::new(
                mh_service::grpc::heartbeat_sender::TonicHeartbeatTransport::new(
                    mc_token_rx.clone(),
                    config.policy_limits.max_registered_meetings,
                    mc_connector.clone(),
                ),
            ),
            heartbeat_rx,
            session_manager.verdict_sink(),
            config.policy_limits.max_registered_meetings,
        )
        .run(shutdown_token.child_token()),
    );
    // GC's `current_streams` reads the same live table admission counts
    // against (see `GcClient::current_streams`).
    let routing_table_for_gc = session_manager.routing_table();
    // The drain coordinator's handle (held count, deadline shed).
    let session_for_drain = session_manager.clone();
    info!("Session manager actor spawned");

    // Create MC notification client for MH→MC participant notifications (R-16/R-17)
    let mc_client = Arc::new(McClient::new(mc_token_rx, mc_connector));
    info!("MC notification client created");

    // Start health HTTP server (MUST succeed - fail startup if it doesn't)
    let health_addr: SocketAddr = config.health_bind_address.parse().map_err(|e| {
        error!(error = %e, addr = %config.health_bind_address, "Invalid health bind address");
        format!("Invalid health bind address: {e}")
    })?;

    // ADR-0041: every TCP listener of this service (health/metrics and gRPC)
    // serves TLS with its class certificate, re-read from its mounted files on
    // renewal. There is no plaintext listener; missing or unusable certificate
    // files stop startup. Loaded HERE, before the first listener binds.
    let identity = common::tls::ServerIdentity::load(
        &config.internal_tls_cert_path,
        &config.internal_tls_key_path,
        config.internal_tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| {
        error!(error = %e, "Failed to load the internal TLS certificate");
        MhError::Config(format!("internal TLS certificate: {e}"))
    })?;

    let health_router = health_router(Arc::clone(&health_state));

    // Add /metrics endpoint served by Prometheus exporter
    let metrics_router = Router::new().route(
        "/metrics",
        axum::routing::get(move || {
            let handle = prometheus_handle.clone();
            async move { handle.render() }
        }),
    );

    let app = health_router.merge(metrics_router);

    // Bind listener BEFORE spawning to fail fast on bind errors. TLS only
    // (ADR-0041): the kubelet probes it with `scheme: HTTPS`, Prometheus
    // scrapes it verifying this service's name.
    let listener = common::tls::TlsListener::bind(
        health_addr,
        identity
            .server_config(common::tls::ALPN_HTTP)
            .map_err(|e| MhError::Config(format!("internal TLS: {e}")))?,
        Some(Arc::clone(&on_tls_event)),
    )
    .await
    .map_err(|e| {
        error!(error = %e, addr = %health_addr, "Failed to bind health server");
        format!("Failed to bind health server to {health_addr}: {e}")
    })?;
    info!(addr = %health_addr, "Health server bound successfully");

    // Spawn health server task
    let health_shutdown_token = shutdown_token.child_token();
    tokio::spawn(async move {
        info!(addr = %health_addr, "Health server starting");
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            health_shutdown_token.cancelled().await;
            info!("Health server shutting down");
        });
        if let Err(e) = server.await {
            error!(error = %e, "Health server failed");
        }
    });
    info!(addr = %health_addr, "Health server started");

    // Start gRPC server BEFORE GC registration (correct ordering)
    // This prevents race condition where MC tries to call MH before server is ready
    let grpc_addr: SocketAddr = config.grpc_bind_address.parse().map_err(|e| {
        error!(error = %e, addr = %config.grpc_bind_address, "Invalid gRPC bind address");
        format!("Invalid gRPC bind address: {e}")
    })?;

    let mh_media_service = MhMediaService::new(
        session_manager.clone(),
        config.handler_id.clone(),
        config.policy_limits,
    );
    let auth_layer = MhAuthLayer::new(Arc::clone(&jwks_client), 300);

    // R-56: extract inbound W3C trace context (traceparent/tracestate) from
    // MC's request metadata and attach it as the parent of the handler span.
    // Independent of `auth_layer` above — that reads `authorization`, this
    // reads only the two W3C headers (common::observability::otel_grpc).
    //
    // `SpanLayer` is REQUIRED for the interceptor's `set_remote_parent` call to have
    // any effect: it supplies the ambient tracing span the interceptor
    // attaches to and keeps active through the handler's own `#[instrument]`
    // span (see `grpc::span_layer` module docs — without it, the extracted
    // context is silently dropped and every inbound call becomes a fresh
    // root trace, verified empirically).
    let grpc_listener = common::tls::TlsListener::bind(
        grpc_addr,
        identity
            .server_config(common::tls::ALPN_H2)
            .map_err(|e| MhError::Config(format!("internal TLS: {e}")))?,
        Some(Arc::clone(&on_tls_event)),
    )
    .await
    .map_err(|e| {
        error!(error = %e, addr = %grpc_addr, "Failed to bind the gRPC listener");
        MhError::Config(format!("gRPC listener {grpc_addr}: {e}"))
    })?;

    let grpc_shutdown_token = shutdown_token.child_token();
    let grpc_server = tonic::transport::Server::builder()
        // Layer ORDER (SpanLayer → extraction → auth) is decided in one place:
        // `grpc::server_layers` → `common::observability::otel_grpc::inbound_layers`
        // (see its INVARIANT doc).
        .layer(mh_service::grpc::server_layers(auth_layer))
        .add_service(
            // Explicit, not implicit. `RegisterMeetingRequest` grew two
            // unbounded repeated fields with the ADR-0036 §8 reshape, so the
            // decoder is the OUTERMOST allocation bound on this path — the
            // per-meeting and per-egress bounds in `PolicyLimits` only apply
            // once a message has already been decoded into memory. tonic's
            // default happens to be 4 MiB; stating it means a future default
            // change cannot silently widen MH's control-plane allocation
            // surface.
            MediaHandlerServiceServer::new(mh_media_service)
                .max_decoding_message_size(MAX_GRPC_DECODING_BYTES),
        )
        .serve_with_incoming_shutdown(grpc_listener.into_incoming(), async move {
            grpc_shutdown_token.cancelled().await;
            info!("gRPC server shutting down");
        });

    // Spawn gRPC server task
    tokio::spawn(async move {
        info!(addr = %grpc_addr, "gRPC server starting");
        if let Err(e) = grpc_server.await {
            error!(error = %e, "gRPC server failed");
        }
    });
    info!(addr = %grpc_addr, "gRPC server started");

    // The media setup (resolved before the session manager, above):
    // Published ONCE, unconditionally, at process start — not per media session.
    //
    // The handle is resolved above, so the series exists from startup either
    // way; publishing it only when a session starts means it renders **0**
    // until then. `0.0` is not a neutral "unset" for this gauge: it is a legal
    // configured value inside the accepted `0.0..=1.0` range meaning "observe
    // no frames", which is the reading the ConfigMap comment describes. A
    // responder could not tell "sampling is configured off" from "no media
    // session has ever started on this pod" — opposite diagnoses. It is also
    // the detector for a ConfigMap-only edit that never reached a running pod
    // (env vars are injected at container start), and that only works if it is
    // published unconditionally.
    //
    // The one-field-two-readers property is preserved and tightened: this and
    // every `ConnectionForwarder` read `media_setup.latency_sample_ratio`, the
    // same field, and this is the ONLY publish site.
    //
    // Do not add a second one per connection. Two writers to one gauge are
    // harmless only while both compute the same number, and the moment anything
    // clamps, rounds or otherwise transforms the ratio inside
    // `ConnectionForwarder` — a locally harmless-looking change — the gauge
    // starts alternating between the startup value and the per-connection value
    // on every new connection, silently, with no failing test. A gauge that
    // flaps between two readings of "the applied ratio" is worse than either
    // reading alone and defeats the property this comment is claiming.
    media_setup
        .handles
        .publish_sample_ratio(media_setup.latency_sample_ratio);
    // The stream-path bounds MH enforces, from the same fields enforcement
    // reads (ADR-0036 §11 "derive rather than guard").
    mh_service::observability::metrics::publish_media_dial_clock_skew(
        config.media_dial_clock_skew_seconds,
    );
    mh_service::observability::metrics::publish_stream_limits(
        config.quic_transport.max_concurrent_uni_streams,
        config.stream_path.egress_stream_backlog_bytes,
        config.stream_path.mid_frame_stall,
    );

    // Start WebTransport server BEFORE GC registration (ADR-0010 ordering)
    // This ensures MH can accept client connections before GC starts routing traffic here
    let wt_server = WebTransportServer::new(
        config.webtransport_bind_address.clone(),
        config.tls_cert_path.clone(),
        config.tls_key_path.clone(),
        ClientAdmission {
            clock_skew: Duration::from_secs(config.media_dial_clock_skew_seconds),
            max_pending_per_participant: config.max_pending_connections_per_participant,
        },
        session_manager,
        Arc::clone(&mc_client),
        config.handler_id.clone(),
        config.max_connections,
        config.quic_transport,
        media_setup,
        shutdown_token.child_token(),
    );

    let wt_endpoint = wt_server.bind().await.map_err(|e| {
        error!(error = %e, "Failed to bind WebTransport server");
        format!("WebTransport bind failed: {e}")
    })?;

    info!(
        addr = %config.webtransport_bind_address,
        "WebTransport server bound successfully"
    );

    tokio::spawn(async move {
        wt_server.accept_loop(wt_endpoint).await;
    });
    info!(
        addr = %config.webtransport_bind_address,
        "WebTransport accept loop started"
    );

    // Connect to Global Controller
    info!("Connecting to Global Controller...");
    let gc_connector = trust
        .grpc_connector(&common::tls::VerifyName::Dialled)
        .map_err(|e| MhError::Config(format!("GC connector: {e}")))?;
    let gc_client = GcClient::new(
        config.gc_grpc_url.clone(),
        gc_token_rx,
        config.clone(),
        routing_table_for_gc,
        gc_connector,
    )
    .await
    .map_err(|e| {
        error!(error = %e, "Failed to connect to GC");
        e
    })?;
    info!("Connected to Global Controller");

    // Spawn GC task (registration + load report heartbeats)
    let gc_task_token = shutdown_token.child_token();
    let gc_task_health = Arc::clone(&health_state);
    let gc_task_drain = drain_rx.clone();
    tokio::spawn(async move {
        gc_task::run(&gc_client, &gc_task_health, gc_task_drain, gc_task_token).await;
    });
    info!("GC task started");

    info!("Media Handler running - press Ctrl+C to shutdown");

    // Wait for shutdown signal
    shutdown_signal().await;

    // Planned drain (ADR-0039 §7, reversing ADR-0036 §11's shed-on-restart).
    // Not ready at once (latched: a GC registration completing mid-drain
    // cannot flip it back); /health stays 200. `drain::run` publishes the
    // deadline (DRAINING to GC and every meeting's MC), keeps everything
    // serving, waits for "holds nothing" or `grace − margin`, sheds the rest
    // with HANDLER_RELEASED, lingers for those coded closes, and only THEN
    // cancels `shutdown_token`. It writes the final log line itself.
    info!("Shutdown signal received: draining");
    health_state.begin_drain();
    tokio::select! {
        biased;
        _ = mh_service::drain::run(
            &session_for_drain,
            &drain_tx,
            config.drain_window,
            &shutdown_token,
        ) => {}
        () = ignore_further_signals() => {}
    }

    // Abort TokenManager background task
    info!("Stopping TokenManager...");
    mc_token_task_handle.abort();
    gc_token_task_handle.abort();

    info!("Media Handler shutdown complete");
    Ok(())
}

/// A second SIGTERM/SIGINT during the drain is IGNORED (logged once each):
/// Kubernetes' SIGKILL at the grace period is the backstop. Never completes.
async fn ignore_further_signals() {
    loop {
        shutdown_signal().await;
        info!("Further shutdown signal during the drain: ignored (the drain deadline stands)");
    }
}

/// Wait for shutdown signal (Ctrl+C or SIGTERM).
///
/// # Panics
///
/// Panics if signal handlers cannot be installed. This is acceptable because
/// without signal handlers, we cannot gracefully shut down the service.
async fn shutdown_signal() {
    let ctrl_c = async {
        #[expect(
            clippy::expect_used,
            reason = "Signal handler installation is critical - panic is appropriate if it fails"
        )]
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        #[expect(
            clippy::expect_used,
            reason = "Signal handler installation is critical - panic is appropriate if it fails"
        )]
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// Spawn one token manager and wait (bounded) for its first token.
async fn acquire_initial_token(
    token_config: TokenManagerConfig,
) -> Result<
    (
        tokio::task::JoinHandle<()>,
        common::token_manager::TokenReceiver,
    ),
    MhError,
> {
    let scope = token_config.scope.clone().unwrap_or_default();
    tokio::time::timeout(TOKEN_ACQUISITION_TIMEOUT, spawn_token_manager(token_config))
        .await
        .map_err(|_| {
            error!(
                timeout_secs = TOKEN_ACQUISITION_TIMEOUT.as_secs(),
                scope = %scope,
                "Token acquisition timed out - AC may be unreachable"
            );
            MhError::TokenAcquisitionTimeout
        })?
        .map_err(|e| {
            error!(error = %e, scope = %scope, "Failed to acquire initial token from AC");
            MhError::TokenAcquisition(format!("Initial token acquisition failed ({scope}): {e}"))
        })
}
