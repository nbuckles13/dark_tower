// Thin binary over the `ac_service` lib: the module tree is compiled (and its unit
// tests run) once, in the lib. Re-declaring it here with `mod` would compile and test
// it a second time (dt-guard bin-lib-single-compile).
use ac_service::config::{self, Config};
use ac_service::handlers::auth_handler::AppState;
use ac_service::services::{key_management_service, registration_service};
use ac_service::{observability, routes};
use axum::serve::ListenerExt;
use common::secret::ExposeSecret;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load configuration BEFORE the tracing subscriber: the R-55 OTel layer
    // needs the endpoint/sample-rate from config, and the subscriber can only
    // be `.init()`'d once. A config-load failure here propagates as a non-zero
    // exit (Debug to stderr) — nothing is lost because no spans/logs have been
    // emitted yet, and ConfigError carries no secret material.
    let config = Config::from_env()?;

    // R-55: initialize the OpenTelemetry SDK only when explicitly enabled
    // (OTEL_ENABLED=true). `init_otel` is async, eagerly probes the collector,
    // and fails hard at init on an unreachable/misconfigured endpoint
    // (Clarification Q13) so the pod fails K8s readiness instead of silently
    // dropping spans. When OTel is disabled, `otel_config()` returns `None`,
    // `init_otel` is never called (no probe), and no OTel layer is composed.
    let otel = match config.otel_config() {
        Some(otel_cfg) => Some(
            common::observability::otel::init_otel(
                "auth-controller",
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
                // The bin's own events (startup, shutdown, drain) carry this crate's
                // target, `auth_controller`, which differs from the lib's `ac_service`.
                .unwrap_or_else(|_| {
                    concat!(
                        env!("CARGO_CRATE_NAME"),
                        "=debug,ac_service=debug,tower_http=debug"
                    )
                    .into()
                }),
        )
        .with(tracing_subscriber::fmt::layer().json())
        .init();

    info!("Starting Auth Controller");

    // Initialize Prometheus metrics recorder (ADR-0011)
    // Must be done before any metrics are recorded
    let metrics_handle = observability::metrics::init_metrics_recorder().map_err(|e| {
        error!("Failed to initialize metrics recorder: {}", e);
        e
    })?;
    // Zero-initialize discrete-event counters so each series is present at 0 from
    // process start (counter-visibility fix). Infallible; runs right after the
    // recorder installs and before any event can fire.
    observability::metrics::zero_initialize_counters();
    info!("Prometheus metrics recorder initialized");

    // Every value below is REQUIRED (no code default), so it is always the
    // configured one; the `*_is_recommended` fields compare it to the
    // recommended value (ADR-0003 / NIST SP 800-63B).
    let clock_skew_is_recommended =
        config.jwt_clock_skew_seconds == config::RECOMMENDED_JWT_CLOCK_SKEW.as_secs() as i64;
    info!(
        jwt_clock_skew_seconds = config.jwt_clock_skew_seconds,
        is_recommended = clock_skew_is_recommended,
        bcrypt_cost = config.bcrypt_cost,
        otel_sample_rate = config.otel_sample_rate,
        environment = %config.environment,
        cluster_name = %config.cluster_name,
        drain_seconds = config.drain_seconds,
        "Configuration loaded successfully"
    );

    // Log rate limit configuration
    info!(
        rate_limit_window_minutes = config.rate_limit_window_minutes,
        rate_limit_window_is_recommended =
            (config.rate_limit_window_minutes == config::RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES),
        rate_limit_max_attempts = config.rate_limit_max_attempts,
        rate_limit_attempts_is_recommended =
            (config.rate_limit_max_attempts == config::RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS),
        registration_rate_limit_window_minutes = config.registration_rate_limit_window_minutes,
        reg_rate_limit_window_is_recommended = (config.registration_rate_limit_window_minutes
            == config::RECOMMENDED_REGISTRATION_RATE_LIMIT_WINDOW_MINUTES),
        registration_rate_limit_max_attempts = config.registration_rate_limit_max_attempts,
        reg_rate_limit_attempts_is_recommended = (config.registration_rate_limit_max_attempts
            == config::RECOMMENDED_REGISTRATION_RATE_LIMIT_MAX_ATTEMPTS),
        "Rate limit configuration"
    );

    // Compute the dummy bcrypt hash for the configured cost now, so the first
    // login for an unknown account doesn't pay a one-off hash that would make it
    // measurably slower than a known one.
    ac_service::crypto::dummy_hash(config.bcrypt_cost).map_err(|e| {
        error!("Failed to compute dummy bcrypt hash: {}", e);
        e
    })?;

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

    // Initialize signing key if none exists
    info!("Initializing signing keys...");
    key_management_service::initialize_signing_key(
        &db_pool,
        config.master_key.expose_secret(),
        &config.cluster_name,
    )
    .await
    .map_err(|e| {
        error!("Failed to initialize signing key: {}", e);
        e
    })?;

    info!("Signing keys initialized");

    // Ensure the bootstrap admin credential, when one is configured (both
    // AC_BOOTSTRAP_ADMIN_* unset = nothing happens). An existing row that
    // disagrees with the configuration refuses boot; it is never rewritten.
    registration_service::ensure_bootstrap_admin(
        &db_pool,
        config.bootstrap_admin.as_ref(),
        config.bcrypt_cost,
    )
    .await
    .map_err(|e| {
        error!("Bootstrap admin check failed: {}", e);
        e
    })?;

    // Initialize key management metric gauges from current DB state
    // This ensures gauges reflect actual state after restarts (not zero)
    if let Err(e) = key_management_service::init_key_metrics(&db_pool).await {
        warn!("Failed to initialize key management metrics: {}", e);
    }

    // Parse bind address before moving config
    let bind_address = config.bind_address.clone();
    let internal_tls_cert_path = config.internal_tls_cert_path.clone();
    let internal_tls_key_path = config.internal_tls_key_path.clone();
    let tls_reload_interval = config.internal_tls_reload_interval;
    let drain_seconds = config.drain_seconds;

    // ADR-0041 §3: deployed services authenticate with their Kubernetes service
    // account token, which this cluster's API server validates (TokenReview).
    // Built before serving: an unreadable cluster CA or a missing service
    // account token stops startup instead of failing every service's first
    // token request.
    // One callback for all of AC's TLS material: its server certificate, and
    // this CA bundle (the only one AC verifies anything against), so a failed
    // reload of either and a failed handshake to the API server are metered.
    let on_tls_event: common::tls::TlsEventCallback =
        Arc::new(observability::metrics::record_tls_event);
    let token_review_trust = common::tls::TrustBundle::load(
        &config.token_review.ca_path,
        tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| format!("token review CA ({}): {e}", config.token_review.ca_path))?;
    let token_review = Arc::new(ac_service::services::token_review::AssertionGate::new(
        Arc::new(ac_service::services::token_review::KubeTokenReview::new(
            config.token_review.url.clone(),
            &token_review_trust,
            config.token_review.token_path.clone(),
            config.token_review.audience.clone(),
        )?),
        // The same bound the secret path applies per client (AC_RATE_LIMIT_*),
        // applied here per source address.
        // Config validation keeps both positive; a value that does not fit
        // stops startup rather than quietly removing the limit.
        u32::try_from(config.rate_limit_max_attempts)?,
        Duration::from_secs(u64::try_from(config.rate_limit_window_minutes)? * 60),
    ));

    // Create application state
    let state = Arc::new(AppState {
        pool: db_pool,
        config,
        token_review: Some(token_review),
    });

    // Build application routes with HTTP request timeout
    // ADR-0012: 30s request timeout to prevent hung connections
    // ADR-0011: metrics_handle enables /metrics endpoint for Prometheus scraping
    let app = routes::build_routes(state, metrics_handle);

    // Parse bind address
    let addr: SocketAddr = bind_address.parse().map_err(|e| {
        error!("Invalid bind address: {}", e);
        e
    })?;

    info!("Auth Controller listening on {}", addr);

    // Start server with graceful shutdown support
    // ADR-0012: 30s graceful shutdown drain period
    // ADR-0041: the listener serves TLS with AC's class certificate, re-read
    // from its mounted files on renewal. There is no plaintext listener; missing
    // or unusable certificate files stop startup here.
    let identity = common::tls::ServerIdentity::load(
        &internal_tls_cert_path,
        &internal_tls_key_path,
        tls_reload_interval,
        Some(Arc::clone(&on_tls_event)),
    )
    .map_err(|e| {
        error!("Failed to load the TLS certificate: {}", e);
        e
    })?;
    let listener = common::tls::TlsListener::bind(
        addr,
        identity.server_config(common::tls::ALPN_HTTP)?,
        Some(on_tls_event),
    )
    .await?;
    axum::serve(
        // `tap_io` is what gives a custom listener axum's `ConnectInfo<SocketAddr>`.
        listener.tap_io(|_| {}),
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(drain_seconds))
    .await?;

    info!("Auth Controller shutdown complete");

    Ok(())
}

/// Listens for shutdown signals (SIGTERM, SIGINT)
/// Returns when a shutdown signal is received and drain period is complete
///
/// ADR-0012: Graceful shutdown, then a `drain_seconds` drain (`AC_DRAIN_SECONDS`)
async fn shutdown_signal(drain_seconds: u64) {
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
                // Fall through - ctrl_c will still work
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

    // ADR-0012: Graceful shutdown drain period
    // K8s sends SIGTERM, then waits terminationGracePeriodSeconds (35s in our StatefulSet)
    // We use 30s in production to allow 5s buffer for final cleanup
    //
    // During this period:
    // - axum stops accepting new connections (handled by with_graceful_shutdown)
    // - Existing connections are allowed to complete
    // - K8s removes us from service endpoints (readiness probe fails after SIGTERM)
    //
    // AC_DRAIN_SECONDS is REQUIRED and bounded in Config (local development
    // sets 0 to exit immediately).
    let drain_secs = drain_seconds;

    if drain_secs > 0 {
        warn!("Draining connections for {} seconds...", drain_secs);
        tokio::time::sleep(Duration::from_secs(drain_secs)).await;
        info!("Drain period complete");
    } else {
        info!("Skipping drain period (AC_DRAIN_SECONDS=0)");
    }
}
