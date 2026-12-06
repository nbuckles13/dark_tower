//! Test server harness for E2E testing
//!
//! Provides `TestGcServer` for spawning real GC server instances in tests.

use common::secret::SecretString;
use common::token_manager::TokenReceiver;
use gc_service::config::Config;
use gc_service::observability::metrics::init_metrics_recorder;
use gc_service::routes::{self, AppState};
use gc_service::services::MockMcClient;
use sqlx::PgPool;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Global metrics handle shared across all test servers.
/// We can only install a Prometheus recorder once per process, so we reuse
/// the handle for all test servers.
static METRICS_HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();

/// Initialize or get the global metrics handle for tests.
fn get_or_init_metrics_handle() -> metrics_exporter_prometheus::PrometheusHandle {
    METRICS_HANDLE
        .get_or_init(|| {
            init_metrics_recorder().unwrap_or_else(|_| {
                // If recorder is already installed (by another test process),
                // create a minimal recorder just for the handle
                metrics_exporter_prometheus::PrometheusBuilder::new()
                    .install_recorder()
                    .unwrap_or_else(|_| {
                        // Last resort: build a handle without installing
                        // This should never happen in practice
                        metrics_exporter_prometheus::PrometheusBuilder::new()
                            .build_recorder()
                            .handle()
                    })
            })
        })
        .clone()
}

/// Test harness for spawning Global Controller server in E2E tests.
///
/// # Example
/// ```rust,ignore
/// #[sqlx::test(migrations = "../../migrations")]
/// async fn test_health_flow_e2e(pool: PgPool) -> Result<()> {
///     let server = TestGcServer::spawn(pool).await?;
///     let client = reqwest::Client::new();
///
///     let response = client
///         .get(&format!("{}/health", server.url()))
///         .send()
///         .await?;
///
///     assert_eq!(response.status(), 200);
///     Ok(())
/// }
/// ```
pub struct TestGcServer {
    addr: SocketAddr,
    pool: PgPool,
    config: Config,
    _handle: JoinHandle<()>,
}

impl TestGcServer {
    /// Spawn a new test server instance with isolated database.
    ///
    /// The server will:
    /// - Bind to a random available port (127.0.0.1:0)
    /// - Start the HTTP server in the background
    ///
    /// # Arguments
    /// * `pool` - Database connection pool (typically from `#[sqlx::test]`)
    ///
    /// # Returns
    /// * `Ok(TestGcServer)` - Running server instance
    /// * `Err(anyhow::Error)` - If server spawn fails
    pub async fn spawn(pool: PgPool) -> Result<Self, anyhow::Error> {
        // Build configuration for test environment
        let mut vars = HashMap::from([
            (
                "DATABASE_URL".to_string(),
                "postgresql://test/test".to_string(),
            ),
            ("BIND_ADDRESS".to_string(), "127.0.0.1:0".to_string()),
            ("GC_REGION".to_string(), "test-region".to_string()),
            (
                "INTERNAL_CA_BUNDLE_PATH".to_string(),
                "/etc/internal-ca/ca-bundle.pem".to_string(),
            ),
            (
                "INTERNAL_TLS_CERT_PATH".to_string(),
                "/etc/internal-tls/tls.crt".to_string(),
            ),
            (
                "INTERNAL_TLS_KEY_PATH".to_string(),
                "/etc/internal-tls/tls.key".to_string(),
            ),
            (
                "MC_GRPC_TLS_NAME".to_string(),
                "mc-service.dark-tower.svc.cluster.local".to_string(),
            ),
            (
                "INTERNAL_TLS_RELOAD_INTERVAL_SECONDS".to_string(),
                "30".to_string(),
            ),
            (
                "AC_JWKS_URL".to_string(),
                "http://localhost:8082/.well-known/jwks.json".to_string(),
            ),
            (
                "AC_CLIENT_ASSERTION_PATH".to_string(),
                "/var/run/secrets/ac-service/token".to_string(),
            ),
        ]);

        crate::mh_endpoint_allowlist::fill_required_config(&mut vars);
        let config = Config::from_vars(&vars)
            .map_err(|e| anyhow::anyhow!("Failed to create config: {}", e))?;

        // Create a mock TokenReceiver for testing
        let (_tx, rx) = watch::channel(SecretString::from("test-token"));
        let token_receiver = TokenReceiver::from_watch_receiver(rx);

        // Create application state with MockMcClient
        let mock_mc_client = Arc::new(MockMcClient::accepting());
        let telemetry = gc_service::handlers::TelemetryState::from_config(
            config.otel_collector_endpoint.clone(),
            config.telemetry_proxy_max_bytes,
            config.telemetry_proxy_rate_limit_per_minute,
            reqwest::Client::builder(),
        )
        .map_err(|e| anyhow::anyhow!("Failed to build telemetry state: {}", e))?;
        let state = Arc::new(AppState {
            pool: pool.clone(),
            config: config.clone(),
            mc_client: mock_mc_client,
            token_receiver,
            telemetry,
            ac_http: reqwest::Client::new(),
        });

        // Get or initialize the metrics handle (shared across all test servers)
        let metrics_handle = get_or_init_metrics_handle();

        // Build routes using global-controller's real route builder
        let app = routes::build_routes(state, metrics_handle)
            .map_err(|e| anyhow::anyhow!("Failed to build routes: {}", e))?;

        // Bind to random port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bind test server: {}", e))?;

        let addr = listener
            .local_addr()
            .map_err(|e| anyhow::anyhow!("Failed to get local address: {}", e))?;

        // Spawn server in background
        let handle = tokio::spawn(async move {
            // Use into_make_service_with_connect_info to support SocketAddr extraction
            let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, make_service).await {
                eprintln!("Test server error: {}", e);
            }
        });

        Ok(Self {
            addr,
            pool,
            config,
            _handle: handle,
        })
    }

    /// Get reference to the database pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Get the base URL of the test server.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Get the socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Get reference to the server configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }
}

impl Drop for TestGcServer {
    fn drop(&mut self) {
        // Explicitly abort the HTTP server task to ensure immediate cleanup
        // when the test completes. This stops the server gracefully.
        self._handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_health_endpoint_liveness(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestGcServer::spawn(pool).await?;

        // Verify server is accessible
        assert!(server.url().starts_with("http://127.0.0.1:"));

        // Verify liveness endpoint returns plain text "OK"
        let response = reqwest::get(&format!("{}/health", server.url())).await?;
        assert_eq!(response.status(), 200);

        // Verify response is plain text "OK" (not JSON)
        let body = response.text().await?;
        assert_eq!(body, "OK");

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_readiness_endpoint_checks_dependencies(
        pool: PgPool,
    ) -> Result<(), anyhow::Error> {
        let server = TestGcServer::spawn(pool).await?;

        // Verify readiness endpoint returns JSON with dependency status
        let response = reqwest::get(&format!("{}/ready", server.url())).await?;
        assert_eq!(response.status(), 200);

        // Verify response body contains expected fields
        let body: serde_json::Value = response.json().await?;
        assert_eq!(body["status"], "ready");
        assert_eq!(body["database"], "healthy");
        // `acJwks` is camelCase per `ReadinessResponse` (R-53). The stale `ac_jwks`
        // read yielded Null, so this value-compare FAILED (this assertion was in the
        // task-#49 failing surface) — read the camelCase key so the compare is
        // meaningful and a future snake regression re-trips.
        assert_eq!(body["acJwks"], "available");

        // Error field should be null or absent when ready
        assert!(body.get("error").is_none() || body["error"].is_null());

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_server_provides_pool_access(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestGcServer::spawn(pool.clone()).await?;

        // Verify we can access the pool
        let pool_ref = server.pool();

        // Execute a simple query to verify pool works
        let result: (i32,) = sqlx::query_as("SELECT 1").fetch_one(pool_ref).await?;

        assert_eq!(result.0, 1);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_server_provides_addr(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestGcServer::spawn(pool).await?;

        // Verify addr() returns a valid SocketAddr
        let addr = server.addr();

        // Should be localhost
        assert!(addr.ip().is_loopback());

        // Should have a non-zero port
        assert!(addr.port() > 0);

        // Verify addr matches url
        let expected_url = format!("http://{}", addr);
        assert_eq!(server.url(), expected_url);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_server_provides_config_access(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestGcServer::spawn(pool).await?;

        // Verify we can access the config
        let config = server.config();

        // Verify region is set from test environment
        assert_eq!(config.region, "test-region");

        // Verify bind address is set
        assert_eq!(config.bind_address.to_string(), "127.0.0.1:0");

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_server_cleanup_on_drop(pool: PgPool) -> Result<(), anyhow::Error> {
        let addr;
        {
            let server = TestGcServer::spawn(pool).await?;
            addr = server.addr();

            // Verify server is running
            let response = reqwest::get(&format!("http://{}/health", addr)).await?;
            assert_eq!(response.status(), 200);

            // Server will be dropped here
        }

        // Give the server time to shut down
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // After drop, server should no longer accept connections
        // Note: We can't reliably test this as the port might be quickly reused
        // The key thing is that Drop::drop() was called and abort() was invoked
        // This test exercises the Drop implementation path

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_multiple_servers_different_ports(pool: PgPool) -> Result<(), anyhow::Error> {
        let server1 = TestGcServer::spawn(pool.clone()).await?;
        let server2 = TestGcServer::spawn(pool).await?;

        // Verify both servers have different addresses
        assert_ne!(server1.addr(), server2.addr());

        // Verify both servers are accessible
        let response1 = reqwest::get(&format!("{}/health", server1.url())).await?;
        assert_eq!(response1.status(), 200);

        let response2 = reqwest::get(&format!("{}/health", server2.url())).await?;
        assert_eq!(response2.status(), 200);

        Ok(())
    }
}
