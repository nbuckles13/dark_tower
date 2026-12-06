//! Test server harness for E2E testing
//!
//! Provides TestAuthServer for spawning real AC server instances in tests.

use crate::crypto_fixtures::test_master_key;
use ac_service::config::{Config, RECOMMENDED_MIN_BCRYPT_COST};
use ac_service::crypto;
use ac_service::handlers::auth_handler::AppState;
use ac_service::repositories::{service_credentials, signing_keys};
use ac_service::routes;
use ac_service::services::{key_management_service, token_service};
use chrono::Utc;
use common::secret::{ExposeSecret, SecretBox};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Test harness for spawning Auth Controller server in E2E tests
///
/// # Example
/// ```rust,ignore
/// #[sqlx::test(migrations = "../../migrations")]
/// async fn test_auth_flow_e2e(pool: PgPool) -> Result<()> {
///     let server = TestAuthServer::spawn(pool).await?;
///     let client = reqwest::Client::new();
///
///     let response = client
///         .post(&format!("{}/api/v1/auth/service/token", server.url()))
///         .json(&token_request)
///         .send()
///         .await?;
///
///     assert_eq!(response.status(), 200);
///     Ok(())
/// }
/// ```
pub struct TestAuthServer {
    addr: SocketAddr,
    pool: PgPool,
    config: Config,
    _handle: JoinHandle<()>,
}

impl TestAuthServer {
    /// Spawn a new test server instance with isolated database
    ///
    /// The server will:
    /// - Bind to a random available port (127.0.0.1:0)
    /// - Initialize signing keys using the test master key
    /// - Start the HTTP server in the background
    ///
    /// # Arguments
    /// * `pool` - Database connection pool (typically from `#[sqlx::test]`)
    ///
    /// # Returns
    /// * `Ok(TestAuthServer)` - Running server instance
    /// * `Err(anyhow::Error)` - If server spawn fails
    pub async fn spawn(pool: PgPool) -> Result<Self, anyhow::Error> {
        Self::spawn_with(pool, None, None).await
    }

    /// [`Self::spawn`] with a stand-in for the cluster's TokenReview API, so a
    /// test can drive the service-account path (ADR-0041 §3) without a cluster.
    pub async fn spawn_with_token_review(
        pool: PgPool,
        token_review: Arc<dyn ac_service::services::token_review::TokenReview>,
    ) -> Result<Self, anyhow::Error> {
        Self::spawn_with(pool, None, Some(token_review)).await
    }

    /// [`Self::spawn`] with `Config::bootstrap_admin` set, as AC runs when
    /// `AC_BOOTSTRAP_ADMIN_CLIENT_ID` / `_SECRET` are configured. Only the
    /// CONFIG is set: the harness does not run AC's startup, so a test that
    /// needs the row calls `registration_service::ensure_bootstrap_admin`
    /// itself.
    pub async fn spawn_with_bootstrap_admin(
        pool: PgPool,
        bootstrap_admin: Option<ac_service::config::BootstrapAdmin>,
    ) -> Result<Self, anyhow::Error> {
        Self::spawn_with(pool, bootstrap_admin, None).await
    }

    async fn spawn_with(
        pool: PgPool,
        bootstrap_admin: Option<ac_service::config::BootstrapAdmin>,
        token_review: Option<Arc<dyn ac_service::services::token_review::TokenReview>>,
    ) -> Result<Self, anyhow::Error> {
        // Use test master key from crypto_fixtures
        let master_key = test_master_key();

        // Initialize signing key if none exists
        key_management_service::initialize_signing_key(&pool, &master_key, "test-cluster")
            .await
            .map_err(|e| anyhow::anyhow!("Failed to initialize signing key: {}", e))?;

        // Build configuration
        let config = Config {
            database_url: String::new(), // Not used after connection established
            bind_address: "127.0.0.1:0".to_string(),
            // The harness serves the router over a plain listener in-process; the
            // TLS listener is `main`'s (ADR-0041) and is exercised by the env-tests.
            internal_tls_cert_path: String::new(),
            internal_tls_key_path: String::new(),
            internal_tls_reload_interval: common::tls::DEFAULT_RELOAD_INTERVAL,
            master_key: SecretBox::new(Box::new(master_key.clone())),
            hash_secret: SecretBox::new(Box::new(master_key.clone())), // Use same as master_key for tests
            otel_enabled: false,
            otel_endpoint: String::new(),
            otel_sample_rate: 1.0,
            environment: "development".to_string(),
            jwt_clock_skew_seconds: ac_service::config::RECOMMENDED_JWT_CLOCK_SKEW.as_secs() as i64,
            bcrypt_cost: RECOMMENDED_MIN_BCRYPT_COST,
            rate_limit_window_minutes: ac_service::config::RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            rate_limit_max_attempts: ac_service::config::RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            registration_rate_limit_window_minutes:
                ac_service::config::RECOMMENDED_REGISTRATION_RATE_LIMIT_WINDOW_MINUTES,
            registration_rate_limit_max_attempts:
                ac_service::config::RECOMMENDED_REGISTRATION_RATE_LIMIT_MAX_ATTEMPTS,
            cluster_name: "test-cluster".to_string(),
            drain_seconds: 0,
            bootstrap_admin,
            // The harness substitutes the reviewer (`spawn_with_token_review`)
            // and never dials a cluster.
            token_review: ac_service::config::TokenReviewConfig::default(),
            internal_ca_bundle_path: String::new(),
        };

        // Create application state
        let state = Arc::new(AppState {
            pool: pool.clone(),
            config: config.clone(),
            token_review: token_review.map(|reviewer| {
                Arc::new(ac_service::services::token_review::AssertionGate::new(
                    reviewer,
                    u32::try_from(config.rate_limit_max_attempts).unwrap_or(u32::MAX),
                    std::time::Duration::from_secs(60),
                ))
            }),
        });

        // Initialize metrics recorder for test server
        // Note: This may fail if already installed in the test process.
        // In that case, we create a new recorder without installing it globally.
        let metrics_handle = match ac_service::observability::metrics::init_metrics_recorder() {
            Ok(handle) => handle,
            Err(_) => {
                // If metrics recorder already installed globally, create a standalone recorder
                // without installing it. This allows each test to have its own metrics.
                use metrics_exporter_prometheus::PrometheusBuilder;
                let recorder = PrometheusBuilder::new().build_recorder();
                recorder.handle()
            }
        };

        // Build routes using ac-service's real route builder
        let app = routes::build_routes(state, metrics_handle);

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

    /// Get reference to the database pool
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Get the base URL of the test server
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Get the socket address
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Get reference to the server configuration
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Create a service token with specified scopes
    ///
    /// Registers a test service credential and issues a token.
    /// Uses a deterministic client secret for reproducibility.
    ///
    /// # Arguments
    /// * `client_id` - Unique identifier for the test service
    /// * `scopes` - List of scopes to include in token
    ///
    /// # Example
    /// ```rust,ignore
    /// let token = server.create_service_token("test-client", &["service.rotate-keys.ac"]).await?;
    /// ```
    pub async fn create_service_token(
        &self,
        client_id: &str,
        scopes: &[&str],
    ) -> Result<String, anyhow::Error> {
        // Use deterministic test secret for reproducibility
        let client_secret = "test-secret-12345";
        let client_secret_hash =
            crypto::hash_client_secret(client_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        // Convert scopes to Vec<String>
        let scopes_vec: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();

        // Register service credential
        // Use 'global-controller' as it's a valid service_type per DB constraint
        service_credentials::create_service_credential(
            &self.pool,
            client_id,
            &client_secret_hash,
            "global-controller", // service_type (must be valid per DB constraint)
            None,                // region
            &scopes_vec,
            false,
        )
        .await?;

        // Issue token
        let token_response = token_service::issue_service_token(
            &self.pool,
            self.config.master_key.expose_secret(),
            self.config.hash_secret.expose_secret(),
            client_id,
            client_secret,
            "client_credentials", // grant_type
            None,                 // requested_scopes (use credential's scopes)
            None,                 // ip_address
            None,                 // user_agent
            self.config.rate_limit_window_minutes,
            self.config.rate_limit_max_attempts,
            self.config.bcrypt_cost,
        )
        .await?;

        Ok(token_response.access_token)
    }

    /// The active signing key's decrypted private key bytes and key id, for the
    /// token-minting helpers below.
    async fn active_signing_key(&self) -> Result<(Vec<u8>, String), anyhow::Error> {
        let signing_key = signing_keys::get_active_key(&self.pool)
            .await?
            .ok_or_else(|| anyhow::anyhow!("No active signing key available"))?;
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: SecretBox::new(Box::new(signing_key.private_key_encrypted.clone())),
            nonce: signing_key.encryption_nonce.clone(),
            tag: signing_key.encryption_tag.clone(),
        };
        let private_key_bytes =
            crypto::decrypt_private_key(&encrypted_key, self.config.master_key.expose_secret())?;
        Ok((private_key_bytes, signing_key.key_id))
    }

    /// Create a scope-bearing token WITHOUT a `service_type` claim.
    ///
    /// NOTE: this is NOT a real AC user token — it signs `ServiceClaims`
    /// (with `scope`) and leaves `service_type: None`. Real user tokens are
    /// `UserClaims` (no `scope` field); use [`Self::create_real_user_token`]
    /// for those.
    ///
    /// # Arguments
    /// * `sub` - Subject identifier
    /// * `scopes` - List of scopes to include in token
    ///
    /// # Example
    /// ```rust,ignore
    /// let token = server
    ///     .create_scope_token_without_service_type("user-123", &["user.read"])
    ///     .await?;
    /// ```
    pub async fn create_scope_token_without_service_type(
        &self,
        sub: &str,
        scopes: &[&str],
    ) -> Result<String, anyhow::Error> {
        let (private_key_bytes, key_id) = self.active_signing_key().await?;

        // ServiceClaims with no service_type (see doc comment)
        let now = Utc::now().timestamp();
        let claims = crypto::Claims {
            sub: sub.to_string(),
            exp: now + 3600, // 1 hour
            iat: now,
            scope: scopes.join(" "),
            service_type: None, // User token, not service token
        };

        // Sign and return JWT
        let token = crypto::sign_jwt(&claims, &private_key_bytes, &key_id)?;
        Ok(token)
    }

    /// Create a REAL AC user token: `UserClaims` signed with the active key
    /// via `crypto::sign_user_jwt`, exactly as user login issues them.
    pub async fn create_real_user_token(
        &self,
        org_id: uuid::Uuid,
        roles: &[&str],
    ) -> Result<String, anyhow::Error> {
        let (private_key_bytes, key_id) = self.active_signing_key().await?;

        let now = Utc::now().timestamp();
        let claims = crypto::UserClaims {
            sub: uuid::Uuid::new_v4().to_string(),
            org_id: org_id.to_string(),
            email: "real-user@example.com".to_string(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            iat: now,
            exp: now + 3600,
            jti: uuid::Uuid::new_v4().to_string(),
        };
        Ok(crypto::sign_user_jwt(&claims, &private_key_bytes, &key_id)?)
    }

    /// Create an expired service token
    ///
    /// Creates a JWT that expired a specified number of seconds ago.
    /// Useful for testing token expiration validation.
    ///
    /// # Arguments
    /// * `client_id` - Subject identifier
    /// * `scopes` - List of scopes to include
    /// * `expired_seconds_ago` - How many seconds ago the token expired
    ///
    /// # Example
    /// ```rust,ignore
    /// let token = server.create_expired_token("test-client", &["admin"], 3600).await?;
    /// ```
    pub async fn create_expired_token(
        &self,
        client_id: &str,
        scopes: &[&str],
        expired_seconds_ago: i64,
    ) -> Result<String, anyhow::Error> {
        let (private_key_bytes, key_id) = self.active_signing_key().await?;

        // Create expired claims
        let now = Utc::now().timestamp();
        let exp_time = now - expired_seconds_ago;
        let iat_time = exp_time - 3600; // Issued 1 hour before expiration

        let claims = crypto::Claims {
            sub: client_id.to_string(),
            exp: exp_time,
            iat: iat_time,
            scope: scopes.join(" "),
            service_type: Some("service".to_string()),
        };

        // Sign and return JWT
        let token = crypto::sign_jwt(&claims, &private_key_bytes, &key_id)?;
        Ok(token)
    }

    /// Create a test organization in the database
    ///
    /// Creates an organization with the given subdomain and display name.
    /// Used for setting up multi-tenant test scenarios.
    ///
    /// # Arguments
    /// * `subdomain` - The subdomain for the organization (e.g., "acme")
    /// * `display_name` - Human-readable name (e.g., "Acme Corp")
    ///
    /// # Returns
    /// The org_id (UUID) of the newly created organization
    ///
    /// # Example
    /// ```rust,ignore
    /// let org_id = server.create_test_org("acme", "Acme Corp").await?;
    /// ```
    pub async fn create_test_org(
        &self,
        subdomain: &str,
        display_name: &str,
    ) -> Result<uuid::Uuid, anyhow::Error> {
        let org: (uuid::Uuid,) = sqlx::query_as(
            r#"
            INSERT INTO organizations (subdomain, display_name)
            VALUES ($1, $2)
            RETURNING org_id
            "#,
        )
        .bind(subdomain)
        .bind(display_name)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create test organization: {}", e))?;

        Ok(org.0)
    }

    /// Create a test user in an organization
    ///
    /// Creates a user with the given email, password, and display name.
    /// The password is hashed with bcrypt before storage.
    ///
    /// # Arguments
    /// * `org_id` - The organization ID
    /// * `email` - User email address
    /// * `password` - Plain text password (will be hashed)
    /// * `display_name` - Human-readable name
    ///
    /// # Returns
    /// The user_id (UUID) of the newly created user
    ///
    /// # Example
    /// ```rust,ignore
    /// let user_id = server.create_test_user(org_id, "alice@example.com", "password123", "Alice").await?;
    /// ```
    pub async fn create_test_user(
        &self,
        org_id: uuid::Uuid,
        email: &str,
        password: &str,
        display_name: &str,
    ) -> Result<uuid::Uuid, anyhow::Error> {
        // Hash password with bcrypt (use low cost for tests)
        let password_hash = crypto::hash_client_secret(password, RECOMMENDED_MIN_BCRYPT_COST)
            .map_err(|e| anyhow::anyhow!("Failed to hash password: {:?}", e))?;

        let user: (uuid::Uuid,) = sqlx::query_as(
            r#"
            INSERT INTO users (org_id, email, password_hash, display_name)
            VALUES ($1, $2, $3, $4)
            RETURNING user_id
            "#,
        )
        .bind(org_id)
        .bind(email)
        .bind(&password_hash)
        .bind(display_name)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create test user: {}", e))?;

        // Add default "user" role
        sqlx::query(
            r#"
            INSERT INTO user_roles (user_id, role)
            VALUES ($1, 'user')
            "#,
        )
        .bind(user.0)
        .execute(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to add user role: {}", e))?;

        Ok(user.0)
    }

    /// Create an inactive test user in an organization
    ///
    /// Creates a user with is_active = false for testing inactive user scenarios.
    ///
    /// # Arguments
    /// * `org_id` - The organization ID
    /// * `email` - User email address
    /// * `password` - Plain text password (will be hashed)
    /// * `display_name` - Human-readable name
    ///
    /// # Returns
    /// The user_id (UUID) of the newly created inactive user
    pub async fn create_inactive_test_user(
        &self,
        org_id: uuid::Uuid,
        email: &str,
        password: &str,
        display_name: &str,
    ) -> Result<uuid::Uuid, anyhow::Error> {
        // Hash password with bcrypt (use low cost for tests)
        let password_hash = crypto::hash_client_secret(password, RECOMMENDED_MIN_BCRYPT_COST)
            .map_err(|e| anyhow::anyhow!("Failed to hash password: {:?}", e))?;

        let user: (uuid::Uuid,) = sqlx::query_as(
            r#"
            INSERT INTO users (org_id, email, password_hash, display_name, is_active)
            VALUES ($1, $2, $3, $4, false)
            RETURNING user_id
            "#,
        )
        .bind(org_id)
        .bind(email)
        .bind(&password_hash)
        .bind(display_name)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create inactive test user: {}", e))?;

        Ok(user.0)
    }

    /// Get Host header value for a subdomain
    ///
    /// Returns the Host header value for the given subdomain at localhost
    /// with the test server's port.
    ///
    /// # Arguments
    /// * `subdomain` - The subdomain (e.g., "acme")
    ///
    /// # Returns
    /// Host header value (e.g., "acme.localhost:12345")
    ///
    /// # Example
    /// ```rust,ignore
    /// let host = server.host_header("acme");
    /// // host = "acme.localhost:12345"
    /// ```
    pub fn host_header(&self, subdomain: &str) -> String {
        format!("{}.localhost:{}", subdomain, self.addr.port())
    }

    /// Get a reqwest client for making requests to the test server
    ///
    /// Returns a configured reqwest client suitable for testing.
    pub fn client(&self) -> reqwest::Client {
        reqwest::Client::new()
    }
}

impl Drop for TestAuthServer {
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
    async fn test_server_spawns_successfully(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestAuthServer::spawn(pool).await?;

        // Verify server is accessible
        assert!(server.url().starts_with("http://127.0.0.1:"));

        // Verify health endpoint works
        let response = reqwest::get(&format!("{}/health", server.url())).await?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await?, "OK");

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_server_provides_pool_access(pool: PgPool) -> Result<(), anyhow::Error> {
        let server = TestAuthServer::spawn(pool.clone()).await?;

        // Verify we can access the pool
        let pool_ref = server.pool();

        // Execute a simple query to verify pool works
        let result: (i32,) = sqlx::query_as("SELECT 1").fetch_one(pool_ref).await?;

        assert_eq!(result.0, 1);

        Ok(())
    }
}
