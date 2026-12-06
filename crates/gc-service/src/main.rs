//! Global Controller
//!
//! Entry point for the Dark Tower video conferencing platform.
//! Handles global routing, meeting discovery, and load balancing.
//!
//! # Servers
//!
//! The Global Controller runs two servers:
//! - HTTP/REST API server for client requests (default: 0.0.0.0:8080)
//! - gRPC server for MC registration and heartbeat (default: 0.0.0.0:50051)
//!
//! # Background Tasks
//!
//! - Health checker: Monitors MC heartbeats and marks stale controllers unhealthy

// Thin binary over the `gc_service` lib: the module tree is compiled (and its unit
// tests run) once, in the lib. Re-declaring it here with `mod` would compile and test
// it a second time (dt-guard bin-lib-single-compile).
use axum::serve::ListenerExt;
use common::token_manager::{spawn_token_manager, TokenManagerConfig};
use gc_service::auth::{JwksClient, JwtValidator};
use gc_service::config::Config;
use gc_service::grpc::auth_layer::GrpcAuthLayer;
use gc_service::grpc::{McService, MhService};
use gc_service::repositories::MeetingControllersRepository;
use gc_service::routes::AppState;
use gc_service::tasks::{start_assignment_cleanup, start_health_checker, start_mh_health_checker};
use gc_service::{grpc, handlers, observability, repositories, routes, services};
use proto_gen::dark_tower::internal::v1::global_controller_service_server::GlobalControllerServiceServer;
use proto_gen::dark_tower::internal::v1::media_handler_registry_service_server::MediaHandlerRegistryServiceServer;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server as TonicServer;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load configuration BEFORE the tracing subscriber: the R-55 OTel layer
    // needs the endpoint/sample-rate from config, and the subscriber can only
    // be `.init()`'d once. A config-load failure here propagates as a non-zero
    // exit (Debug to stderr) — nothing is lost because no spans/logs have been
    // emitted yet, and ConfigError carries no secret material. Mirrors AC's
    // task #25 main.rs ordering.
    // Every required key, including the assignment-cleanup and MC liveness
    // settings, is validated here: a missing or invalid value fails startup
    // before any connection is opened.
    let config = Config::from_env()?;
    let cleanup_config = config.assignment_cleanup;
    let drain = config.drain;

    // R-55: initialize the OpenTelemetry SDK only when explicitly enabled
    // (OTEL_ENABLED=true). `init_otel` is async, eagerly probes the collector,
    // and fails hard at init on an unreachable/misconfigured endpoint so the
    // pod fails K8s readiness instead of silently dropping spans. When OTel is
    // disabled, `otel_config()` returns `None`, `init_otel` is never called
    // (no probe), and no OTel layer is composed.
    let otel = match config.otel_config() {
        Some(otel_cfg) => Some(
            common::observability::otel::init_otel(
                "global-controller",
                env!("CARGO_PKG_VERSION"),
                &config.environment,
                otel_cfg,
            )
            .await?,
        ),
        None => None,
    };
    // Split into the composable layer and the RAII guard. `_otel_guard` is
    // held to the end of `main` so pending spans flush on shutdown via Drop;
    // it is a NAMED binding (not bare `_`) so it is not dropped immediately.
    let (otel_layer, _otel_guard) = match otel {
        Some(init) => (Some(init.layer), Some(init.guard)),
        None => (None, None),
    };

    // Initialize tracing with JSON structured logging. The OTel layer (if
    // any) composes onto the bare registry first; the default-off path adds
    // zero layers. JSON format enables robust parsing in Promtail without
    // brittle regex.
    tracing_subscriber::registry()
        .with(otel_layer)
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "gc_service=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer().json())
        .init();

    info!("Starting Global Controller");

    // Initialize Prometheus metrics recorder (ADR-0011)
    // Must be done before any metrics are recorded
    let metrics_handle = observability::metrics::init_metrics_recorder().map_err(|e| {
        error!("Failed to initialize metrics recorder: {}", e);
        e
    })?;
    // Zero-initialize discrete-event counters so each series is present at 0 from
    // process start (counter-visibility fix). Infallible; must run right after the
    // recorder installs and before any event can fire.
    observability::metrics::zero_initialize_counters();
    // MH registry config gauges (set once; same values the RegisterMHResponse
    // push and every freshness query read) and the gc_mh_available closed
    // label set at 0 before the first health-checker tick.
    observability::metrics::set_mh_registry_config_gauges(&config.mh_registry);
    // Cleanup interval + meeting-release bounds (ADR-0010 §3): every
    // config-driven release bound is readable from the pod.
    observability::metrics::set_meeting_release_config_gauges(
        &config.assignment_cleanup,
        &config.meeting_release,
    );
    observability::metrics::set_mh_available(&config.region, &[]);
    info!("Prometheus metrics recorder initialized");

    info!(
        region = %config.region,
        bind_address = %config.bind_address,
        grpc_bind_address = %config.grpc_bind_address,
        jwt_clock_skew_seconds = config.jwt_clock_skew_seconds,
        mc_staleness = ?config.mc_assignment.mc_staleness(),
        assign_commit_budget = ?config.mc_assignment.commit_budget(),
        drain = ?config.drain,
        otel_sample_rate = config.otel_sample_rate,
        environment = %config.environment,
        mh_load_report_interval = ?config.mh_registry.load_report_interval(),
        mh_staleness_multiplier = config.mh_registry.staleness_multiplier(),
        mh_staleness_bound = ?config.mh_registry.staleness_bound(),
        mh_registry_retention = ?config.mh_registry.retention(),
        mh_initial_handlers_per_meeting = config.mh_registry.initial_handlers_per_meeting(),
        "Configuration loaded successfully"
    );

    // Initialize database connection pool with query timeout
    info!("Connecting to database...");
    let db_pool =
        common::db::connect_pool(&config.database_url, &common::db::PoolSettings::default())
            .await
            .map_err(|e| {
                // `e` is already credential-safe: `common::db` redacts sqlx
                // `Configuration` errors, which can embed password characters.
                error!("Failed to connect to database: {}", e);
                e
            })?;

    info!("Database connection established");

    // Initialize registered controllers metric from database (ADR-0011)
    // Query current controller counts before accepting traffic
    init_registered_controllers_metric(&db_pool).await;

    // Parse bind addresses before moving config
    let http_bind_address = config.bind_address.clone();
    let grpc_bind_address = config.grpc_bind_address.clone();
    let tls_cert_path = config.internal_tls_cert_path.clone();
    let tls_key_path = config.internal_tls_key_path.clone();
    let tls_reload_interval = config.internal_tls_reload_interval;
    let mc_staleness = config.mc_assignment.mc_staleness();

    // ADR-0041: internal links are TLS-only. A plaintext URL stops startup, and
    // every client of an internal server is built from the CA bundle.
    config.require_tls_internal_urls()?;
    let on_tls_event: common::tls::TlsEventCallback =
        Arc::new(observability::metrics::record_tls_event);
    let trust = common::tls::TrustBundle::load(
        &config.internal_ca_bundle_path,
        config.internal_tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| {
        error!("Failed to load the internal CA bundle: {}", e);
        e
    })?;
    // One client for every call to AC (JWKS, meeting tokens): HTTPS-only,
    // verified for the host name in the AC URLs.
    let ac_http = trust
        .http_client_builder(&common::tls::VerifyName::Dialled)?
        .connect_timeout(Duration::from_secs(5))
        .build()?;

    // Spawn TokenManager for OAuth 2.0 client credentials flow
    let token_config = TokenManagerConfig::new_secure(
        config.ac_internal_url.clone(),
        config.ac_client_assertion_path.clone(),
        common::jwt::SCOPE_CALL_MC,
        Arc::clone(&trust),
    )
    .map_err(|e| format!("Token manager config error: {}", e))?
    .with_on_refresh(Arc::new(|event| {
        observability::metrics::record_token_refresh_metrics(&event);
    }));

    // One token per recipient (ADR-0041 §3): the token GC presents to an MC
    // carries only MC's scope, and the one it presents to AC only AC's, so
    // neither is worth anything to the other if replayed.
    info!("Starting token managers...");
    let ac_token_config = token_config
        .clone()
        .with_scope(common::jwt::SCOPE_CALL_AC_MEETING_TOKEN)
        .map_err(|e| format!("Token manager config error: {}", e))?;
    let (mc_token_task_handle, mc_token_rx): (JoinHandle<()>, _) =
        tokio::time::timeout(Duration::from_secs(30), spawn_token_manager(token_config))
            .await
            .map_err(|_| "Token manager (MC token) startup timed out after 30 seconds")?
            .map_err(|e| format!("Token manager (MC token) failed to start: {}", e))?;
    let (ac_token_task_handle, ac_token_rx): (JoinHandle<()>, _) = tokio::time::timeout(
        Duration::from_secs(30),
        spawn_token_manager(ac_token_config),
    )
    .await
    .map_err(|_| "Token manager (AC token) startup timed out after 30 seconds")?
    .map_err(|e| format!("Token manager (AC token) failed to start: {}", e))?;

    info!("Token managers started successfully");

    // Create MC client for GC->MC communication
    // MC endpoints are registered pod IPs: each must prove to be an MC before GC
    // sends it anything (ADR-0041 §2).
    let mc_connector = trust.grpc_connector(&common::tls::VerifyName::Service(
        config.mc_grpc_tls_name.clone(),
    ))?;
    let mc_client: Arc<dyn services::McClientTrait> =
        Arc::new(services::McClient::new(mc_token_rx, mc_connector));

    // Build telemetry proxy state (per-user rate limiter + collector forwarder)
    // before `config` is moved into AppState.
    let telemetry = handlers::TelemetryState::from_config(
        config.otel_collector_endpoint.clone(),
        config.telemetry_proxy_max_bytes,
        config.telemetry_proxy_rate_limit_per_minute,
        // ADR-0041 §5: the collector is verified against the internal CA.
        trust.http_client_builder(&common::tls::VerifyName::Dialled)?,
    )
    .map_err(|e| {
        error!("Failed to build telemetry proxy state: {}", e);
        e
    })?;

    // Periodically reclaim idle rate-limiter cells (bounds keyspace memory).
    let _telemetry_eviction_handle = handlers::spawn_rate_limiter_eviction(
        telemetry.clone(),
        std::time::Duration::from_secs(60),
    );

    // Create application state
    let state = Arc::new(AppState {
        pool: db_pool.clone(),
        config,
        mc_client,
        token_receiver: ac_token_rx,
        telemetry,
        ac_http,
    });

    // Create JWT validator for gRPC auth
    let jwks_client = Arc::new(JwksClient::with_http_client(
        state.config.ac_jwks_url.clone(),
        state.ac_http.clone(),
    ));
    let jwt_validator = Arc::new(JwtValidator::new(
        jwks_client,
        state.config.jwt_clock_skew_seconds,
    ));

    // Build HTTP application routes with metrics endpoint (ADR-0011)
    let http_app = routes::build_routes(state.clone(), metrics_handle).map_err(|e| {
        error!("Failed to build routes: {}", e);
        e
    })?;

    // Create gRPC services with auth layer
    let mc_service = McService::new(state.clone());
    let mh_service = MhService::new(
        Arc::new(db_pool.clone()),
        &state.config.mh_registry,
        state.config.mh_endpoint_allowlist.clone(),
    );
    let grpc_auth_layer = GrpcAuthLayer::new(jwt_validator);

    // Create cancellation token for graceful shutdown
    let cancel_token = CancellationToken::new();

    // Start health checker background task
    let health_checker_pool = db_pool.clone();
    let health_checker_token = cancel_token.clone();
    let health_checker_handle = tokio::spawn(async move {
        start_health_checker(
            health_checker_pool,
            mc_staleness.as_secs(),
            health_checker_token,
        )
        .await;
    });

    // Start assignment cleanup background task
    let cleanup_pool = db_pool.clone();
    let cleanup_token = cancel_token.clone();
    info!(
        cleanup_interval_seconds = cleanup_config.check_interval_seconds,
        inactivity_hours = cleanup_config.inactivity_hours,
        retention_days = cleanup_config.retention_days,
        "Assignment cleanup configuration loaded"
    );
    let meeting_release = state.config.meeting_release;
    let cleanup_handle = tokio::spawn(async move {
        start_assignment_cleanup(
            cleanup_pool,
            cleanup_config,
            meeting_release,
            mc_staleness,
            cleanup_token,
        )
        .await;
    });

    // Start MH health checker background task
    let mh_health_checker_pool = db_pool.clone();
    let mh_health_checker_token = cancel_token.clone();
    // The MH bound is GC's own derived value (k × load-report interval), never
    // the MC threshold (ADR-0039 §10).
    let mh_registry = state.config.mh_registry;
    let mh_own_region = state.config.region.clone();
    let mh_health_checker_handle = tokio::spawn(async move {
        start_mh_health_checker(
            mh_health_checker_pool,
            mh_registry,
            mh_own_region,
            mh_health_checker_token,
        )
        .await;
    });

    // Parse HTTP bind address
    let http_addr: SocketAddr = http_bind_address.parse().map_err(|e| {
        error!("Invalid HTTP bind address: {}", e);
        e
    })?;

    // Parse gRPC bind address
    let grpc_addr: SocketAddr = grpc_bind_address.parse().map_err(|e| {
        error!("Invalid gRPC bind address: {}", e);
        e
    })?;

    info!("Global Controller HTTP server listening on {}", http_addr);
    info!("Global Controller gRPC server listening on {}", grpc_addr);

    // ADR-0041: both listeners serve TLS with GC's class certificate, re-read
    // from its mounted files on renewal. There is no plaintext listener; missing
    // or unusable certificate files stop startup here.
    let identity = common::tls::ServerIdentity::load(
        &tls_cert_path,
        &tls_key_path,
        tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| {
        error!("Failed to load the TLS certificate: {}", e);
        e
    })?;

    // Start HTTP server
    let http_listener = common::tls::TlsListener::bind(
        http_addr,
        identity.server_config(common::tls::ALPN_HTTP)?,
        Some(Arc::clone(&on_tls_event)),
    )
    .await?;
    let http_server = axum::serve(
        // `tap_io` is what gives a custom listener axum's `ConnectInfo<SocketAddr>`.
        http_listener.tap_io(|_| {}),
        http_app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    let grpc_listener = common::tls::TlsListener::bind(
        grpc_addr,
        identity.server_config(common::tls::ALPN_H2)?,
        Some(on_tls_event),
    )
    .await?;

    // Start gRPC server with auth layer, both MC and MH services, and R-56
    // inbound trace-context extraction (surface (d)).
    //
    // `TraceLayer::new_for_grpc()` is REQUIRED, not optional: without a
    // span-creating layer on this builder, `otel_grpc::server_interceptor()`
    // below runs with no active `tracing::Span` to attach a parent to —
    // `Span::current()` resolves to the disabled/none span and
    // the reparent (`set_remote_parent`) has no span to attach to (verified against
    // `GrpcAuthService::call`, which only emits `debug!`/`warn!` events, and
    // against this builder, which previously had no span-creating layer at
    // all). (Gate-1 finding, @observability — 2026-07-03 GC OTel wiring devloop.)
    //
    // ORDER MATTERS here, and it's the OPPOSITE convention from
    // `axum::Router::layer` (see `routes/mod.rs`'s extraction-layer comment):
    // `tonic::transport::Server::builder().layer(...)` composes via
    // `tower::ServiceBuilder` semantics, where the FIRST `.layer()` added is
    // OUTERMOST (runs first). `TraceLayer::new_for_grpc()` must be outermost
    // — both so its span exists before `grpc_auth_layer`/the per-service
    // interceptor run inside it, AND because `GrpcAuthService`'s hand-rolled
    // `Service` impl (`grpc/auth_layer.rs`) requires its wrapped inner
    // service's response body type to be exactly `tonic`'s `Body` —
    // `TraceLayer` changes that body type, so it must wrap `GrpcAuthService`
    // from the outside, not be wrapped by it (confirmed by a body-type
    // mismatch compile error when the order was reversed).
    //
    // The extraction interceptor runs as a layer DIRECTLY inside `TraceLayer`,
    // before `grpc_auth_layer`: tracing-opentelemetry 0.32+ starts a span's
    // OTel context as soon as a child span is created under it, after which
    // reparenting fails. Auth's JWT validation creates child spans, so the
    // parent must be attached before auth runs.
    // The layer ORDER (span → extraction → auth) is decided in one place,
    // `grpc::server_layers` → `common::observability::otel_grpc::inbound_layers`
    // (see its INVARIANT doc).
    let grpc_server = TonicServer::builder()
        .layer(grpc::server_layers(grpc_auth_layer))
        .add_service(GlobalControllerServiceServer::new(mc_service))
        .add_service(MediaHandlerRegistryServiceServer::new(mh_service))
        .serve_with_incoming(grpc_listener.into_incoming());

    // Run both servers concurrently with graceful shutdown
    let cancel_for_shutdown = cancel_token.clone();
    tokio::select! {
        result = http_server.with_graceful_shutdown(shutdown_signal(cancel_for_shutdown.clone(), drain)) => {
            if let Err(e) = result {
                error!("HTTP server error: {}", e);
            }
        }
        result = grpc_server => {
            if let Err(e) = result {
                error!("gRPC server error: {}", e);
            }
        }
    }

    // Cancel background tasks
    cancel_token.cancel();

    // Abort token manager task (it doesn't use CancellationToken)
    mc_token_task_handle.abort();
    ac_token_task_handle.abort();

    // Wait for background tasks to finish
    info!("Waiting for background tasks to complete...");
    if let Err(e) = health_checker_handle.await {
        error!("Health checker task error: {}", e);
    }
    if let Err(e) = cleanup_handle.await {
        error!("Assignment cleanup task error: {}", e);
    }
    if let Err(e) = mh_health_checker_handle.await {
        error!("MH health checker task error: {}", e);
    }

    info!("Global Controller shutdown complete");

    Ok(())
}

/// Initialize the registered controllers metric from database.
///
/// Queries current controller counts by status and sets the gauge values.
/// This ensures the metric is accurate after GC restart when MCs are already registered.
async fn init_registered_controllers_metric(pool: &sqlx::PgPool) {
    use repositories::HealthStatus;

    match MeetingControllersRepository::get_controller_counts_by_status(pool).await {
        Ok(counts) => {
            // Convert to the format expected by the metrics helper
            let counts: Vec<(String, u64)> = counts
                .into_iter()
                .map(|(status, count)| {
                    let status_str = match status {
                        HealthStatus::Pending => "pending",
                        HealthStatus::Healthy => "healthy",
                        HealthStatus::Degraded => "degraded",
                        HealthStatus::Unhealthy => "unhealthy",
                        HealthStatus::Draining => "draining",
                    };
                    (status_str.to_string(), count as u64)
                })
                .collect();

            observability::metrics::update_registered_controller_gauges("meeting", &counts);

            // Log the initial counts
            let total: u64 = counts.iter().map(|(_, c)| c).sum();
            info!(
                target: "gc.startup",
                total_controllers = total,
                "Initialized registered controllers metric"
            );
        }
        Err(e) => {
            // Log warning but don't fail startup - metric will be populated on first heartbeat
            warn!(
                "Failed to initialize registered controllers metric: {}. Metric will be populated on first heartbeat.",
                e
            );
        }
    }
}

/// Listens for shutdown signals (SIGTERM, SIGINT).
/// Returns when a shutdown signal is received and drain period is complete.
/// Also triggers the cancellation token for coordinated shutdown.
async fn shutdown_signal(cancel_token: CancellationToken, drain: Duration) {
    let ctrl_c = async {
        match signal::ctrl_c().await {
            Ok(()) => info!("Received SIGINT, starting graceful shutdown..."),
            Err(e) => error!("Failed to listen for SIGINT: {}", e),
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
                info!("Received SIGTERM, starting graceful shutdown...");
            }
            Err(e) => {
                error!("Failed to listen for SIGTERM: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    // Trigger cancellation for all tasks
    cancel_token.cancel();

    // Graceful shutdown drain period (REQUIRED `GC_DRAIN_SECONDS`, validated
    // at startup).
    let drain_secs = drain.as_secs();

    if drain_secs > 0 {
        warn!("Draining connections for {} seconds...", drain_secs);
        tokio::time::sleep(drain).await;
        info!("Drain period complete");
    } else {
        info!("Skipping drain period (GC_DRAIN_SECONDS=0)");
    }
}
