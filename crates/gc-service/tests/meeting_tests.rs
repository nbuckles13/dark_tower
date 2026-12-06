//! Meeting integration tests for Global Controller.
//!
//! Tests the meeting join, guest token, and settings update endpoints:
//!
//! - `GET /api/v1/meetings/{code}` - Join meeting (authenticated)
//! - `POST /api/v1/meetings/{code}/guest-token` - Get guest token (public)
//! - `PATCH /api/v1/meetings/{id}/settings` - Update meeting settings (host only)
//!
//! # Test Setup
//!
//! Tests use:
//! - wiremock to mock AC internal endpoints for token generation
//! - sqlx test macro for database setup with migrations
//! - Ed25519 keypair for signing test tokens

// Test code is allowed to use expect/unwrap for assertions
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/mod.rs"]
mod test_common;
use test_common::jwt_fixtures::{TestKeypair, TestServiceClaims, TestUserClaims};

use ::common::observability::testing::MetricAssertion;
use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use common::secret::SecretString;
use common::token_manager::TokenReceiver;
use futures::future::join_all;
use gc_service::config::Config;
use gc_service::observability::metrics::init_metrics_recorder;
use gc_service::routes::{self, AppState};
use gc_service::services::{McAssignmentService, MockMcClient};
use std::sync::OnceLock;

/// Global metrics handle for test servers
static TEST_METRICS_HANDLE: OnceLock<metrics_exporter_prometheus::PrometheusHandle> =
    OnceLock::new();

fn get_test_metrics_handle() -> metrics_exporter_prometheus::PrometheusHandle {
    TEST_METRICS_HANDLE
        .get_or_init(|| {
            init_metrics_recorder().unwrap_or_else(|_| {
                metrics_exporter_prometheus::PrometheusBuilder::new()
                    .build_recorder()
                    .handle()
            })
        })
        .clone()
}
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use sqlx::PgPool;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// `TestKeypair` / `TestServiceClaims` / `TestUserClaims` / `build_pkcs8_from_seed`
// are imported from `tests/common/jwt_fixtures.rs` per @team-lead Path Y
// completion authorization (2026-04-27). User-facing attack-vector helpers
// (`create_hs256_token_for_user`, `create_token_with_wrong_key`,
// `create_tampered_token`) live as methods on `TestMeetingServer` below —
// they operate on `TestUserClaims` shapes specific to this file.

/// Test server with mocked JWKS and AC internal endpoints.
struct TestMeetingServer {
    addr: SocketAddr,
    _server_handle: JoinHandle<()>,
    mock_server: MockServer,
    keypair: TestKeypair,
    pool: PgPool,
}

impl TestMeetingServer {
    async fn spawn(pool: PgPool) -> Result<Self> {
        Self::spawn_with_mc_client(pool, Arc::new(MockMcClient::accepting())).await
    }

    /// Spawn with a caller-held MC client, so a test can read the mock's
    /// `call_count()` after driving joins through the real HTTP stack.
    async fn spawn_with_mc_client(pool: PgPool, mc_client: Arc<MockMcClient>) -> Result<Self> {
        // Create mock server for JWKS and AC internal endpoints
        let mock_server = MockServer::start().await;
        let keypair = TestKeypair::new(1, "test-key-01");

        // Set up JWKS endpoint
        let jwks_response = serde_json::json!({
            "keys": [keypair.jwk_json()]
        });

        Mock::given(method("GET"))
            .and(path("/.well-known/jwks.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&jwks_response))
            .mount(&mock_server)
            .await;

        // Set up AC internal meeting-token endpoint (default success)
        Mock::given(method("POST"))
            .and(path("/api/v1/auth/internal/meeting-token"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token": "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSJ9.test-meeting-token",
                "expiresIn": 900
            })))
            .mount(&mock_server)
            .await;

        // Set up AC internal guest-token endpoint (default success)
        Mock::given(method("POST"))
            .and(path("/api/v1/auth/internal/guest-token"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token": "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSJ9.test-guest-token",
                "expiresIn": 900
            })))
            .mount(&mock_server)
            .await;

        // Build configuration pointing to mock server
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
                format!("{}/.well-known/jwks.json", mock_server.uri()),
            ),
            ("AC_INTERNAL_URL".to_string(), mock_server.uri()),
            (
                "AC_CLIENT_ASSERTION_PATH".to_string(),
                "/var/run/secrets/ac-service/token".to_string(),
            ),
        ]);

        gc_test_utils::fill_required_config(&mut vars);
        let config = Config::from_vars(&vars)
            .map_err(|e| anyhow::anyhow!("Failed to create config: {}", e))?;

        // Create a mock TokenReceiver for testing
        let (_tx, rx) = watch::channel(SecretString::from("test-token"));
        let token_receiver = TokenReceiver::from_watch_receiver(rx);

        // Application state with the caller's MockMcClient (tests production code path)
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
            mc_client,
            token_receiver,
            telemetry,
            ac_http: reqwest::Client::new(),
        });

        // Build routes with metrics handle
        let metrics_handle = get_test_metrics_handle();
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
        let server_handle = tokio::spawn(async move {
            let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, make_service).await {
                eprintln!("Test server error: {}", e);
            }
        });

        Ok(Self {
            addr,
            _server_handle: server_handle,
            mock_server,
            keypair,
            pool,
        })
    }

    /// Spawn a server variant where the AC meeting-token endpoint returns 500.
    ///
    /// JWKS still works (so user auth passes), but the subsequent AC call
    /// to get a meeting token fails, exercising the AC-down error path.
    async fn spawn_with_ac_failure(pool: PgPool) -> Result<Self> {
        let mock_server = MockServer::start().await;
        let keypair = TestKeypair::new(1, "test-key-01");

        // JWKS endpoint (still works — auth must pass)
        let jwks_response = serde_json::json!({
            "keys": [keypair.jwk_json()]
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/jwks.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&jwks_response))
            .mount(&mock_server)
            .await;

        // AC meeting-token returns 500 (simulates AC down)
        Mock::given(method("POST"))
            .and(path("/api/v1/auth/internal/meeting-token"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "error": "internal server error"
            })))
            .mount(&mock_server)
            .await;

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
                format!("{}/.well-known/jwks.json", mock_server.uri()),
            ),
            ("AC_INTERNAL_URL".to_string(), mock_server.uri()),
            (
                "AC_CLIENT_ASSERTION_PATH".to_string(),
                "/var/run/secrets/ac-service/token".to_string(),
            ),
        ]);

        gc_test_utils::fill_required_config(&mut vars);
        let config = Config::from_vars(&vars)
            .map_err(|e| anyhow::anyhow!("Failed to create config: {}", e))?;

        let (_tx, rx) = watch::channel(SecretString::from("test-token"));
        let token_receiver = TokenReceiver::from_watch_receiver(rx);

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

        let metrics_handle = get_test_metrics_handle();
        let app = routes::build_routes(state, metrics_handle)
            .map_err(|e| anyhow::anyhow!("Failed to build routes: {}", e))?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| anyhow::anyhow!("Failed to bind test server: {}", e))?;

        let addr = listener
            .local_addr()
            .map_err(|e| anyhow::anyhow!("Failed to get local address: {}", e))?;

        let server_handle = tokio::spawn(async move {
            let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, make_service).await {
                eprintln!("Test server error: {}", e);
            }
        });

        Ok(Self {
            addr,
            _server_handle: server_handle,
            mock_server,
            keypair,
            pool,
        })
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Create a valid user token for a specific user ID and org ID.
    fn create_token_for_user(&self, user_id: Uuid, org_id: Uuid) -> String {
        let now = Utc::now().timestamp();
        let claims = TestUserClaims {
            sub: user_id.to_string(),
            org_id: org_id.to_string(),
            email: format!("{}@test.com", user_id),
            roles: vec!["user".to_string()],
            iat: now,
            exp: now + 3600, // 1 hour
            jti: Uuid::new_v4().to_string(),
        };
        self.keypair.sign_user_token(&claims)
    }

    /// Create an expired user token.
    fn create_expired_token(&self) -> String {
        let now = Utc::now().timestamp();
        let claims = TestUserClaims {
            sub: Uuid::new_v4().to_string(),
            org_id: Uuid::new_v4().to_string(),
            email: "expired@test.com".to_string(),
            roles: vec!["user".to_string()],
            iat: now - 7200, // Issued 2 hours ago
            exp: now - 3600, // Expired 1 hour ago
            jti: Uuid::new_v4().to_string(),
        };
        self.keypair.sign_user_token(&claims)
    }

    /// Create a user token with HS256 algorithm (algorithm confusion attack).
    fn create_hs256_token_for_user(&self, user_id: Uuid, org_id: Uuid) -> String {
        let now = Utc::now().timestamp();
        let claims = TestUserClaims {
            sub: user_id.to_string(),
            org_id: org_id.to_string(),
            email: format!("{}@test.com", user_id),
            roles: vec!["user".to_string()],
            iat: now,
            exp: now + 3600,
            jti: Uuid::new_v4().to_string(),
        };
        // Use public key as HMAC secret (algorithm confusion attack)
        let encoding_key = EncodingKey::from_secret(&self.keypair.public_key_bytes);
        let mut header = Header::new(Algorithm::HS256);
        header.typ = Some("JWT".to_string());
        header.kid = Some(self.keypair.kid.clone());
        encode(&header, &claims, &encoding_key).expect("Failed to sign HS256 token")
    }

    /// Create a user token signed with a different (wrong) key.
    fn create_token_with_wrong_key(&self, user_id: Uuid, org_id: Uuid) -> String {
        let now = Utc::now().timestamp();
        let claims = TestUserClaims {
            sub: user_id.to_string(),
            org_id: org_id.to_string(),
            email: format!("{}@test.com", user_id),
            roles: vec!["user".to_string()],
            iat: now,
            exp: now + 3600,
            jti: Uuid::new_v4().to_string(),
        };
        // Sign with a different keypair (same kid, different private key)
        let wrong_keypair = TestKeypair::new(99, &self.keypair.kid);
        wrong_keypair.sign_user_token(&claims)
    }

    /// Create a service token (wrong claims shape for user auth).
    ///
    /// This token has valid EdDSA signature but contains service claims
    /// (scope, service_type) instead of user claims (org_id, roles, email, jti).
    /// The user auth middleware should reject it with 401.
    fn create_service_token(&self) -> String {
        let now = Utc::now().timestamp();
        let claims = TestServiceClaims {
            sub: "gc-service".to_string(),
            exp: now + 3600,
            iat: now,
            scope: "read write".to_string(),
            service_type: Some("global-controller".to_string()),
        };
        self.keypair.sign_service_token(&claims)
    }

    /// Create a tampered user token (payload modified after signing).
    fn create_tampered_token(&self, user_id: Uuid, org_id: Uuid) -> String {
        let now = Utc::now().timestamp();
        let claims = TestUserClaims {
            sub: user_id.to_string(),
            org_id: org_id.to_string(),
            email: format!("{}@test.com", user_id),
            roles: vec!["user".to_string()],
            iat: now,
            exp: now + 3600,
            jti: Uuid::new_v4().to_string(),
        };
        // Sign the valid token first
        let valid_token = self.keypair.sign_user_token(&claims);
        let parts: Vec<&str> = valid_token.split('.').collect();
        let header = parts.first().expect("JWT missing header");
        let signature = parts.get(2).expect("JWT missing signature");

        // Modify claims to escalate privileges
        let mut modified_claims = claims;
        modified_claims.roles = vec!["admin".to_string(), "superuser".to_string()];
        let modified_payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_string(&modified_claims).unwrap().as_bytes());

        // Reassemble with original signature (won't match)
        format!("{}.{}.{}", header, modified_payload, signature)
    }
}

impl Drop for TestMeetingServer {
    fn drop(&mut self) {
        self._server_handle.abort();
    }
}

// ============================================================================
// Database Fixture Helpers
// ============================================================================

/// Create a test organization in the database.
async fn create_test_org(pool: &PgPool, subdomain: &str, display_name: &str) -> Uuid {
    let org_id = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO organizations (org_id, subdomain, display_name, plan_tier, is_active)
        VALUES ($1, $2, $3, 'pro', true)
        "#,
    )
    .bind(org_id)
    .bind(subdomain)
    .bind(display_name)
    .execute(pool)
    .await
    .expect("Failed to create test organization");

    org_id
}

/// Create a test user in the database.
async fn create_test_user(pool: &PgPool, org_id: Uuid, email: &str, display_name: &str) -> Uuid {
    let user_id = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO users (user_id, org_id, email, password_hash, display_name, is_active)
        VALUES ($1, $2, $3, '$2b$12$test_hash_not_real', $4, true)
        "#,
    )
    .bind(user_id)
    .bind(org_id)
    .bind(email)
    .bind(display_name)
    .execute(pool)
    .await
    .expect("Failed to create test user");

    user_id
}

/// Create a test meeting in the database.
#[allow(clippy::too_many_arguments)]
async fn create_test_meeting(
    pool: &PgPool,
    org_id: Uuid,
    created_by_user_id: Uuid,
    meeting_code: &str,
    status: &str,
    allow_guests: bool,
    allow_external_participants: bool,
    waiting_room_enabled: bool,
) -> Uuid {
    let meeting_id = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO meetings (
            meeting_id, org_id, created_by_user_id, display_name, meeting_code,
            join_token_secret, status, allow_guests, allow_external_participants,
            waiting_room_enabled
        )
        VALUES ($1, $2, $3, 'Test Meeting', $4, 'test-secret', $5, $6, $7, $8)
        "#,
    )
    .bind(meeting_id)
    .bind(org_id)
    .bind(created_by_user_id)
    .bind(meeting_code)
    .bind(status)
    .bind(allow_guests)
    .bind(allow_external_participants)
    .bind(waiting_room_enabled)
    .execute(pool)
    .await
    .expect("Failed to create test meeting");

    meeting_id
}

/// Register a healthy Meeting Controller for testing.
///
/// MC assignment is required for meeting join operations. This helper
/// creates a healthy MC in the test-region that can handle assignments.
async fn register_healthy_mc_for_region(pool: &PgPool, region: &str) {
    register_healthy_mc(pool, &format!("mc-test-{}", region), region).await;
}

/// Register one healthy Meeting Controller with an explicit id.
async fn register_healthy_mc(pool: &PgPool, controller_id: &str, region: &str) {
    let grpc_endpoint = format!("https://{}.example.com:50051", controller_id);
    sqlx::query(
        r#"
        INSERT INTO meeting_controllers (
            controller_id, region, endpoint, grpc_endpoint, webtransport_endpoint,
            max_meetings, max_participants, current_meetings, current_participants,
            health_status, last_heartbeat_at, created_at
        )
        VALUES ($1, $2, $3, $3, $4, 100, 1000, 0, 0, 'healthy', NOW(), NOW())
        ON CONFLICT (controller_id) DO UPDATE SET
            last_heartbeat_at = NOW(),
            health_status = 'healthy'
        "#,
    )
    .bind(controller_id)
    .bind(region)
    .bind(&grpc_endpoint)
    .bind(format!("https://{}.example.com:443", controller_id))
    .execute(pool)
    .await
    .expect("Failed to register healthy MC for testing");
}

/// Register healthy Media Handlers for testing.
///
/// MH assignment is required for meeting join operations with the new flow.
/// This helper creates two healthy MH peers in the test-region.
async fn register_healthy_mhs_for_region(pool: &PgPool, region: &str) {
    // Register first MH peer
    sqlx::query(
        r#"
        INSERT INTO media_handlers (
            handler_id, region, webtransport_endpoint, grpc_endpoint,
            max_streams, current_streams, health_status, last_heartbeat_at, registered_at
        )
        VALUES ($1, $2, $3, $4, 1000, 0, 'healthy', NOW(), NOW())
        ON CONFLICT (handler_id) DO UPDATE SET
            last_heartbeat_at = NOW(),
            health_status = 'healthy'
        "#,
    )
    .bind(format!("mh-1-{}", region))
    .bind(region)
    .bind(format!("https://mh-1-{}.example.com:443", region))
    .bind(format!("https://mh-1-{}.example.com:50051", region))
    .execute(pool)
    .await
    .expect("Failed to register MH peer 1 for testing");

    // Register second MH peer
    sqlx::query(
        r#"
        INSERT INTO media_handlers (
            handler_id, region, webtransport_endpoint, grpc_endpoint,
            max_streams, current_streams, health_status, last_heartbeat_at, registered_at
        )
        VALUES ($1, $2, $3, $4, 1000, 0, 'healthy', NOW(), NOW())
        ON CONFLICT (handler_id) DO UPDATE SET
            last_heartbeat_at = NOW(),
            health_status = 'healthy'
        "#,
    )
    .bind(format!("mh-2-{}", region))
    .bind(region)
    .bind(format!("https://mh-2-{}.example.com:443", region))
    .bind(format!("https://mh-2-{}.example.com:50051", region))
    .execute(pool)
    .await
    .expect("Failed to register MH peer 2 for testing");
}

// ============================================================================
// Meeting Join Flow Tests - GET /api/v1/meetings/{code}
// ============================================================================

/// Test that valid authenticated user can join a meeting.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_authenticated_success(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region (required for meeting join)
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    // Create test fixtures
    let org_id = create_test_org(&server.pool, "test-org", "Test Organization").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "ABC123",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Create token for the user
    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/ABC123", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Should return 200 OK");

    let body: serde_json::Value = response.json().await?;
    assert!(body["token"].is_string(), "Should return a meeting token");
    assert_eq!(body["expiresIn"], 900, "Should return expiresIn (mock TTL)");
    assert!(body["meetingId"].is_string(), "Should return meetingId");
    assert_eq!(body["meetingName"], "Test Meeting");
    // Verify MC assignment is present
    assert!(
        body["mcAssignment"]["mcId"].is_string(),
        "Should return mcAssignment with mcId"
    );
    assert!(
        body["mcAssignment"]["grpcEndpoint"].is_string(),
        "Should return mcAssignment with grpcEndpoint"
    );

    Ok(())
}

/// Test that meeting not found returns 404.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_not_found(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Create test fixtures (no meeting with code "NOTFOUND")
    let org_id = create_test_org(&server.pool, "test-org", "Test Organization").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/NOTFOUND", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 404, "Should return 404 Not Found");

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "NOT_FOUND");

    Ok(())
}

/// Test that cancelled meeting returns 404.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_cancelled_returns_not_found(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "test-org", "Test Organization").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "CANCEL1",
        "cancelled", // Cancelled meeting
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/CANCEL1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        404,
        "Cancelled meeting should return 404"
    );

    Ok(())
}

/// An ENDED meeting is re-joinable by a same-org member: the join re-admits
/// it (`ended -> active`, counted against the cap again) and starts a new
/// incarnation (ADR-0010 §3 status lifecycle). Guests / external users get
/// 404 on an ended meeting (covered in `meeting_release_tests.rs`).
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_ended_readmits_same_org_member(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "test-org", "Test Organization").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "ENDED1",
        "ended", // Ended meeting
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/ENDED1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        200,
        "A same-org member's join re-admits an ended meeting"
    );
    let (status, end_time): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, actual_end_time FROM meetings WHERE meeting_id = $1")
            .bind(meeting_id)
            .fetch_one(&server.pool)
            .await?;
    assert_eq!(status, "active", "re-admitted meeting is active again");
    assert!(end_time.is_none(), "an active meeting carries no end time");

    Ok(())
}

/// Test that cross-org user is denied when allow_external=false.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_cross_org_denied(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Create two organizations
    let org1_id = create_test_org(&server.pool, "org-one", "Organization One").await;
    let org2_id = create_test_org(&server.pool, "org-two", "Organization Two").await;

    // Host in org1
    let host_id = create_test_user(&server.pool, org1_id, "host@org1.com", "Host User").await;
    // User in org2 (external)
    let external_user_id =
        create_test_user(&server.pool, org2_id, "external@org2.com", "External User").await;

    // Meeting with allow_external_participants = false
    let _meeting_id = create_test_meeting(
        &server.pool,
        org1_id,
        host_id,
        "NOEXT1",
        "scheduled",
        false,
        false, // External not allowed
        true,
    )
    .await;

    // External user tries to join (token carries org2_id)
    let token = server.create_token_for_user(external_user_id, org2_id);

    let response = client
        .get(format!("{}/api/v1/meetings/NOEXT1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        403,
        "External user should be denied when allow_external=false"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    Ok(())
}

/// Test that cross-org user can join when allow_external=true.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_cross_org_allowed(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    // Create two organizations
    let org1_id = create_test_org(&server.pool, "org-one-ext", "Organization One").await;
    let org2_id = create_test_org(&server.pool, "org-two-ext", "Organization Two").await;

    // Host in org1
    let host_id = create_test_user(&server.pool, org1_id, "host@org1.com", "Host User").await;
    // User in org2 (external)
    let external_user_id =
        create_test_user(&server.pool, org2_id, "external@org2.com", "External User").await;

    // Meeting with allow_external_participants = true
    let _meeting_id = create_test_meeting(
        &server.pool,
        org1_id,
        host_id,
        "EXT001",
        "scheduled",
        false,
        true, // External allowed
        true,
    )
    .await;

    // External user joins (token carries org2_id)
    let token = server.create_token_for_user(external_user_id, org2_id);

    let response = client
        .get(format!("{}/api/v1/meetings/EXT001", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        200,
        "External user should be allowed when allow_external=true"
    );

    Ok(())
}

/// Test that host joins own meeting successfully.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_host_success(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "host-org", "Host Organization").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Meeting Host").await;

    // Host's own meeting
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "HOST01",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/HOST01", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Host should join successfully");

    Ok(())
}

/// Test that non-host member joins as participant.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_non_host_member(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "member-org", "Member Organization").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Meeting Host").await;
    let member_id = create_test_user(&server.pool, org_id, "member@test.com", "Team Member").await;

    // Meeting created by host
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "MEMBER1",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Member joins
    let token = server.create_token_for_user(member_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/MEMBER1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        200,
        "Same-org member should join successfully"
    );

    Ok(())
}

/// Test that missing auth returns 401.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_missing_auth(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "noauth-org", "No Auth Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "NOAUTH1",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // No Authorization header
    let response = client
        .get(format!("{}/api/v1/meetings/NOAUTH1", server.url()))
        .send()
        .await?;

    assert_eq!(response.status(), 401, "Missing auth should return 401");

    Ok(())
}

/// Test that invalid auth returns 401.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_invalid_auth(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "badauth-org", "Bad Auth Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "BADAUTH",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Expired token
    let token = server.create_expired_token();

    let response = client
        .get(format!("{}/api/v1/meetings/BADAUTH", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 401, "Expired token should return 401");

    Ok(())
}

// ============================================================================
// Guest Token Flow Tests - POST /api/v1/meetings/{code}/guest-token
// ============================================================================

/// Test that valid guest request returns token.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_success(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "guest-org", "Guest Organization").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "GUEST01",
        "scheduled",
        true, // Guests allowed
        false,
        true,
    )
    .await;

    let response = client
        .post(format!(
            "{}/api/v1/meetings/GUEST01/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "John Guest",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Guest token request should succeed");

    let body: serde_json::Value = response.json().await?;
    assert!(body["token"].is_string(), "Should return guest token");
    assert_eq!(body["expiresIn"], 900, "Should return expiresIn (mock TTL)");

    Ok(())
}

/// Test that guest token for non-existent meeting returns 404.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_meeting_not_found(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let response = client
        .post(format!(
            "{}/api/v1/meetings/NOSUCH/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "John Guest",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        404,
        "Non-existent meeting should return 404"
    );

    Ok(())
}

/// Test that guest token for meeting with allow_guests=false returns 403.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_guests_not_allowed(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "noguest-org", "No Guest Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "NOGUEST",
        "scheduled",
        false, // Guests NOT allowed
        false,
        true,
    )
    .await;

    let response = client
        .post(format!(
            "{}/api/v1/meetings/NOGUEST/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "John Guest",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        403,
        "Guests not allowed should return 403"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    Ok(())
}

/// Test that empty display_name returns 400.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_empty_display_name(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "empty-org", "Empty Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "EMPTY01",
        "scheduled",
        true,
        false,
        true,
    )
    .await;

    // Empty display_name
    let response = client
        .post(format!(
            "{}/api/v1/meetings/EMPTY01/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Empty display name should return 400"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "BAD_REQUEST");

    Ok(())
}

/// Test that whitespace-only display_name returns 400.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_whitespace_display_name(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "ws-org", "Whitespace Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "WS0001",
        "scheduled",
        true,
        false,
        true,
    )
    .await;

    // Whitespace-only display_name
    let response = client
        .post(format!(
            "{}/api/v1/meetings/WS0001/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "   ",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Whitespace-only display name should return 400"
    );

    Ok(())
}

/// Test that display_name too short returns 400.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_short_display_name(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "short-org", "Short Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "SHORT1",
        "scheduled",
        true,
        false,
        true,
    )
    .await;

    // Single character display_name (min is 2)
    let response = client
        .post(format!(
            "{}/api/v1/meetings/SHORT1/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "J",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Too short display name should return 400"
    );

    Ok(())
}

/// Test that empty captcha_token returns 400.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_empty_captcha(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "captcha-org", "Captcha Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "CAPT01",
        "scheduled",
        true,
        false,
        true,
    )
    .await;

    // Empty captcha_token
    let response = client
        .post(format!(
            "{}/api/v1/meetings/CAPT01/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "John Guest",
            "captchaToken": ""
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Empty captcha token should return 400"
    );

    Ok(())
}

/// Test that guest token for cancelled meeting returns 404.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_cancelled_meeting(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "cancel-org", "Cancel Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "GCAN01",
        "cancelled", // Cancelled
        true,
        false,
        true,
    )
    .await;

    let response = client
        .post(format!(
            "{}/api/v1/meetings/GCAN01/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": "John Guest",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        404,
        "Guest token for cancelled meeting should return 404"
    );

    Ok(())
}

// ============================================================================
// Update Meeting Settings Tests - PATCH /api/v1/meetings/{id}/settings
// ============================================================================

/// Test that host can update allow_guests setting.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_allow_guests(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org1", "Update Org 1").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD001",
        "scheduled",
        false, // Initially false
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowGuests": true
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Host should update settings");

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["allowGuests"], true, "allow_guests should be updated");

    Ok(())
}

/// Test that host can update allow_external_participants setting.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_allow_external(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org2", "Update Org 2").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD002",
        "scheduled",
        false,
        false, // Initially false
        true,
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowExternalParticipants": true
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["allowExternalParticipants"], true,
        "allow_external_participants should be updated"
    );

    Ok(())
}

/// Test that host can update waiting_room_enabled setting.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_waiting_room(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org3", "Update Org 3").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD003",
        "scheduled",
        false,
        false,
        true, // Initially true
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "waitingRoomEnabled": false
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 200);

    let body: serde_json::Value = response.json().await?;
    assert_eq!(
        body["waitingRoomEnabled"], false,
        "waiting_room_enabled should be updated"
    );

    Ok(())
}

/// Test that non-host user gets 403.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_non_host_forbidden(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org4", "Update Org 4").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let other_user_id =
        create_test_user(&server.pool, org_id, "other@test.com", "Other User").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD004",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Other user (not host) tries to update
    let token = server.create_token_for_user(other_user_id, org_id);

    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowGuests": true
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 403, "Non-host should get 403 Forbidden");

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "FORBIDDEN");

    Ok(())
}

/// Test that updating non-existent meeting returns 404.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_meeting_not_found(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org5", "Update Org 5").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "User").await;

    let token = server.create_token_for_user(user_id, org_id);
    let non_existent_id = Uuid::new_v4();

    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            non_existent_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowGuests": true
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        404,
        "Non-existent meeting should return 404"
    );

    Ok(())
}

/// Test that empty update (no changes) returns 400.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_empty_update(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org6", "Update Org 6").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD006",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    // Empty update body (no fields set)
    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({}))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Empty update should return 400 Bad Request"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "BAD_REQUEST");

    Ok(())
}

/// Test that partial updates work correctly.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_partial_update(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org7", "Update Org 7").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD007",
        "scheduled",
        false, // allow_guests = false
        false, // allow_external = false
        true,  // waiting_room = true
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    // Only update allow_guests
    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowGuests": true
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Partial update should succeed");

    let body: serde_json::Value = response.json().await?;
    // Updated field
    assert_eq!(body["allowGuests"], true);
    // Unchanged fields
    assert_eq!(
        body["allowExternalParticipants"], false,
        "Unchanged field should remain false"
    );
    assert_eq!(
        body["waitingRoomEnabled"], true,
        "Unchanged field should remain true"
    );

    Ok(())
}

/// Test that multiple settings can be updated at once.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_multiple_fields(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org8", "Update Org 8").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD008",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(host_id, org_id);

    // Update all three settings
    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .header("Authorization", format!("Bearer {}", token))
        .json(&serde_json::json!({
            "allowGuests": true,
            "allowExternalParticipants": true,
            "waitingRoomEnabled": false
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        200,
        "Multiple field update should succeed"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["allowGuests"], true);
    assert_eq!(body["allowExternalParticipants"], true);
    assert_eq!(body["waitingRoomEnabled"], false);

    Ok(())
}

/// Test that update settings requires authentication.
#[sqlx::test(migrations = "../../migrations")]
async fn test_update_settings_requires_auth(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "upd-org9", "Update Org 9").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "UPD009",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // No authorization header
    let response = client
        .patch(format!(
            "{}/api/v1/meetings/{}/settings",
            server.url(),
            meeting_id
        ))
        .json(&serde_json::json!({
            "allowGuests": true
        }))
        .send()
        .await?;

    assert_eq!(response.status(), 401, "Missing auth should return 401");

    Ok(())
}

// ============================================================================
// Security Reviewer Findings - JWT Manipulation Tests (MAJOR)
// ============================================================================

/// Test that token with wrong algorithm (HS256 instead of EdDSA) returns 401.
///
/// This tests defense against algorithm confusion attacks where an attacker
/// tries to use the public key as an HMAC secret.
#[sqlx::test(migrations = "../../migrations")]
async fn test_jwt_wrong_algorithm_returns_401(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "jwt-alg-org", "JWT Algorithm Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "JWTALG",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Create token with HS256 algorithm (should be rejected)
    let token = server.create_hs256_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/JWTALG", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        401,
        "Token with wrong algorithm (HS256) should return 401"
    );

    Ok(())
}

/// Test that token signed with unknown/different key returns 401.
///
/// This tests defense against key substitution attacks where an attacker
/// creates a valid-looking token but signs it with their own key.
#[sqlx::test(migrations = "../../migrations")]
async fn test_jwt_wrong_key_returns_401(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "jwt-key-org", "JWT Key Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "JWTKEY",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Create token signed with a different key (same kid, wrong private key)
    let token = server.create_token_with_wrong_key(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/JWTKEY", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        401,
        "Token signed with unknown key should return 401"
    );

    Ok(())
}

/// Test that tampered token (payload modified after signing) returns 401.
///
/// This tests defense against token manipulation attacks where an attacker
/// modifies the payload (e.g., to escalate privileges) while keeping the
/// original signature.
#[sqlx::test(migrations = "../../migrations")]
async fn test_jwt_tampered_payload_returns_401(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "jwt-tamper-org", "JWT Tamper Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "JWTAMP",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Create tampered token (payload modified after signing)
    let token = server.create_tampered_token(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/JWTAMP", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        401,
        "Token with tampered payload should return 401"
    );

    Ok(())
}

/// Test that guest display_name exceeding 100 characters returns 400.
///
/// This tests boundary validation for the maximum display name length.
#[sqlx::test(migrations = "../../migrations")]
async fn test_guest_token_max_display_name_boundary(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "max-name-org", "Max Name Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "MAXNAM",
        "scheduled",
        true, // Guests allowed
        false,
        true,
    )
    .await;

    // Create display_name with 101 characters (exceeds max of 100)
    let long_name = "a".repeat(101);

    let response = client
        .post(format!(
            "{}/api/v1/meetings/MAXNAM/guest-token",
            server.url()
        ))
        .json(&serde_json::json!({
            "displayName": long_name,
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        400,
        "Display name > 100 chars should return 400"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "BAD_REQUEST");

    Ok(())
}

/// Test that concurrent guest token requests all succeed and don't cause issues.
///
/// This tests the CSPRNG-based guest ID generation under concurrent load
/// to ensure thread safety and no race conditions.
///
/// Note: Token uniqueness is verified through the generate_guest_id() unit tests.
/// This integration test verifies the endpoint handles concurrent load correctly.
#[sqlx::test(migrations = "../../migrations")]
async fn test_concurrent_guest_requests_succeed(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "conc-org", "Concurrent Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "CONCUR",
        "scheduled",
        true, // Guests allowed
        false,
        true,
    )
    .await;

    let num_requests = 20;
    let url = format!("{}/api/v1/meetings/CONCUR/guest-token", server.url());

    // Spawn concurrent guest token requests
    let mut handles = Vec::new();
    for i in 0..num_requests {
        let client = client.clone();
        let url = url.clone();
        let display_name = format!("Guest {}", i);

        handles.push(tokio::spawn(async move {
            client
                .post(&url)
                .json(&serde_json::json!({
                    "displayName": display_name,
                    "captchaToken": "valid-captcha-token"
                }))
                .send()
                .await
        }));
    }

    // Wait for all requests to complete
    let responses = join_all(handles).await;

    // Count successful responses
    let mut success_count = 0;

    for result in responses {
        let response = result
            .expect("Task should not panic")
            .expect("Request should succeed");

        if response.status() == 200 {
            success_count += 1;
            let body: serde_json::Value = response.json().await?;
            // Verify response structure is valid
            assert!(body["token"].is_string(), "Response should contain token");
            assert_eq!(
                body["expiresIn"], 900,
                "Response should contain expiresIn (mock TTL)"
            );
        }
    }

    // All requests should succeed under concurrent load
    assert_eq!(
        success_count, num_requests,
        "All {} concurrent requests should succeed (got {} successes)",
        num_requests, success_count
    );

    Ok(())
}

// ============================================================================
// Token-based Auth Tests (UserClaims)
// ============================================================================

/// Test that user with valid token but non-existent user_id can still join
/// (org_id comes from token, not DB lookup).
///
/// After migrating from service Claims to UserClaims, the join handler no
/// longer performs a get_user_org_id DB lookup — org_id is extracted directly
/// from the JWT. A non-existent user_id in the token is still a valid UUID
/// and the join proceeds based on the token's org_id claim.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_non_existent_user_succeeds_with_valid_token(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "nouser-org", "No User Org").await;
    let host_id = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "NOUSER",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Token with valid org_id but non-existent user_id — should succeed
    // because org_id comes from the token, not a DB lookup
    let non_existent_user_id = Uuid::new_v4();
    let token = server.create_token_for_user(non_existent_user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/NOUSER", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        200,
        "Non-existent user with valid org_id token should join (no DB user lookup)"
    );

    Ok(())
}

// ============================================================================
// R-18 Join Integration Tests (Task 14)
// ============================================================================

/// Test that a properly signed service token (wrong claims shape) is rejected
/// by the user auth middleware on the join endpoint.
///
/// The token has a valid EdDSA signature but contains service claims
/// (scope, service_type) instead of user claims (org_id, roles, email, jti).
/// The require_user_auth middleware should reject it with 401.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_service_token_rejected(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    let org_id = create_test_org(&server.pool, "svctoken-org", "Service Token Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "SVCTOK",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Service token: valid signature, but wrong claims shape for user auth
    let token = server.create_service_token();

    let response = client
        .get(format!("{}/api/v1/meetings/SVCTOK", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        401,
        "Service token (wrong claims shape) should return 401 on user-auth endpoint"
    );

    Ok(())
}

/// Test that join fails with 503 when AC is unavailable (cannot issue meeting token).
///
/// Auth passes (JWKS works), MC assignment succeeds, but the AC meeting-token
/// endpoint returns 500 — GC should map this to 503 Service Unavailable.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_ac_unavailable(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn_with_ac_failure(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs (so assignment succeeds before AC call)
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "acdown-org", "AC Down Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "ACDOWN",
        "active",
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/ACDOWN", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        503,
        "AC unavailable should return 503 Service Unavailable"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "SERVICE_UNAVAILABLE");

    Ok(())
}

/// Test that join fails with 503 when no Meeting Controllers are available.
///
/// Auth passes, meeting is found, but MC assignment fails because no healthy
/// MCs are registered in the database for the test region.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_no_mc_available(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Deliberately do NOT register any MCs or MHs
    let org_id = create_test_org(&server.pool, "nomc-org", "No MC Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "NOMCAV",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/NOMCAV", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(
        response.status(),
        503,
        "No available MCs should return 503 Service Unavailable"
    );

    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["error"]["code"], "SERVICE_UNAVAILABLE");

    Ok(())
}

/// Test that joining an active meeting succeeds with full response validation.
///
/// Verifies the complete success path: user joins an active (not just scheduled)
/// meeting and receives meeting token, MC assignment with webtransport_endpoint.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_meeting_active_status_success(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "active-org", "Active Meeting Org").await;
    let user_id = create_test_user(&server.pool, org_id, "user@test.com", "Test User").await;
    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        user_id,
        "ACTIV1",
        "active", // Active status (not scheduled)
        false,
        false,
        true,
    )
    .await;

    let token = server.create_token_for_user(user_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/ACTIV1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Active meeting should be joinable");

    let body: serde_json::Value = response.json().await?;
    assert!(body["token"].is_string(), "Should return a meeting token");
    assert_eq!(body["expiresIn"], 900, "Should return expiresIn (mock TTL)");
    assert!(body["meetingId"].is_string(), "Should return meetingId");
    assert_eq!(body["meetingName"], "Test Meeting");
    // Verify MC assignment fields including webtransportEndpoint
    assert!(
        body["mcAssignment"]["mcId"].is_string(),
        "Should return mcAssignment with mcId"
    );
    assert!(
        body["mcAssignment"]["grpcEndpoint"].is_string(),
        "Should return mcAssignment with grpcEndpoint"
    );
    assert!(
        body["mcAssignment"]["webtransportEndpoint"].is_string(),
        "Should return mcAssignment with webtransportEndpoint"
    );

    Ok(())
}

// ============================================================================
// Regression Tests — home_org_id same-org invariant (Bug Fix)
// ============================================================================

/// Regression test: same-org member join must send home_org_id equal to user_org_id.
///
/// Before the fix, GC sent `home_org_id: null` for same-org users (the field was
/// `Option<Uuid>` with `skip_serializing_if`), causing AC deserialization failure.
/// Now `home_org_id` is always `Uuid` and set to the user's org_id.
#[sqlx::test(migrations = "../../migrations")]
async fn test_same_org_join_sends_home_org_id_equal_to_user_org_id(pool: PgPool) -> Result<()> {
    let server = TestMeetingServer::spawn(pool.clone()).await?;
    let client = reqwest::Client::new();

    // Register healthy MC and MHs for the test region
    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    // Create org and user — both in the SAME org as the meeting
    let org_id = create_test_org(&server.pool, "same-org-test", "Same Org Test").await;
    let host_id = create_test_user(&server.pool, org_id, "host@sameorg.com", "Host User").await;
    let member_id = create_test_user(
        &server.pool,
        org_id,
        "member@sameorg.com",
        "Same Org Member",
    )
    .await;

    let _meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        host_id,
        "HOMEORG1",
        "scheduled",
        false,
        false,
        true,
    )
    .await;

    // Same-org member joins
    let token = server.create_token_for_user(member_id, org_id);

    let response = client
        .get(format!("{}/api/v1/meetings/HOMEORG1", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    assert_eq!(response.status(), 200, "Same-org join should succeed");

    // Inspect the request that GC sent to AC's meeting-token endpoint
    let received = server
        .mock_server
        .received_requests()
        .await
        .expect("Request recording should be enabled");

    let token_requests: Vec<_> = received
        .iter()
        .filter(|r| r.url.path() == "/api/v1/auth/internal/meeting-token")
        .collect();

    assert_eq!(
        token_requests.len(),
        1,
        "Should have sent exactly one meeting-token request to AC"
    );

    let body: serde_json::Value =
        serde_json::from_slice(&token_requests[0].body).expect("Request body should be valid JSON");

    // The core invariant: home_org_id must be present and equal to the user's org_id
    let home_org_id = body["homeOrgId"]
        .as_str()
        .expect("home_org_id must be present in request body (not null/missing)");

    assert_eq!(
        home_org_id,
        org_id.to_string(),
        "home_org_id must equal user's org_id for same-org joins"
    );

    // Also verify meeting_org_id matches (same-org scenario)
    let meeting_org_id = body["meetingOrgId"]
        .as_str()
        .expect("meeting_org_id must be present");

    assert_eq!(
        home_org_id, meeting_org_id,
        "For same-org joins, home_org_id must equal meeting_org_id"
    );

    Ok(())
}

// ============================================================================
// Join Stickiness Tests (R-6) - one MC, one `assign_meeting`, no live MH pool
// ============================================================================
//
// No MH-pool or ceiling re-check on reuse is DELIBERATE (R-19 soft,
// new-meeting-only; ADR-0036 §9): the ceiling test below waves a sticky join
// through while refusing a new meeting in the same at-ceiling state. Full
// ceiling-enforcement pairing: the ANCHOR on the reuse branch in
// `src/services/mc_assignment.rs`.
//
// No dedicated env-test: cluster-level stickiness is proven transitively by the
// multi-party browser scenario (N+1 participants hearing each other share one
// handler set and one MC).

/// GET-join `code` as `user_id`, asserting 200, and return the response body.
async fn join_as_user(
    server: &TestMeetingServer,
    client: &reqwest::Client,
    code: &str,
    user_id: Uuid,
    org_id: Uuid,
) -> Result<serde_json::Value> {
    let token = server.create_token_for_user(user_id, org_id);
    let response = client
        .get(format!("{}/api/v1/meetings/{}", server.url(), code))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;
    assert_eq!(response.status(), 200, "join into {} should succeed", code);
    Ok(response.json().await?)
}

/// Request a guest token for `code`, returning the raw response.
async fn request_guest_token(
    server: &TestMeetingServer,
    client: &reqwest::Client,
    code: &str,
) -> Result<reqwest::Response> {
    Ok(client
        .post(format!(
            "{}/api/v1/meetings/{}/guest-token",
            server.url(),
            code
        ))
        .json(&serde_json::json!({
            "displayName": "Sticky Guest",
            "captchaToken": "valid-captcha-token"
        }))
        .send()
        .await?)
}

/// Mark every MH in `region` unhealthy, emptying the MH candidate pool.
async fn make_mhs_unhealthy(pool: &PgPool, region: &str) {
    sqlx::query("UPDATE media_handlers SET health_status = 'unhealthy' WHERE region = $1")
        .bind(region)
        .execute(pool)
        .await
        .expect("Failed to mark MHs unhealthy");
}

/// Put every MH in `region` at its advertised ceiling (`current_streams =
/// max_streams`) while leaving it healthy — the R-19 soft-ceiling exclusion.
async fn put_mhs_at_ceiling(pool: &PgPool, region: &str) {
    sqlx::query("UPDATE media_handlers SET current_streams = max_streams WHERE region = $1")
        .bind(region)
        .execute(pool)
        .await
        .expect("Failed to put MHs at ceiling");
}

/// Two different users joining one meeting resolve to the same MC, and GC calls
/// `assign_meeting` exactly once (first join only). Two healthy MCs are registered
/// so "same MC" is not trivially true.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_sticky_two_users_same_mc_single_assign_rpc(pool: PgPool) -> Result<()> {
    let mc_client = Arc::new(MockMcClient::accepting());
    let server = TestMeetingServer::spawn_with_mc_client(pool.clone(), mc_client.clone()).await?;
    let client = reqwest::Client::new();

    register_healthy_mc(&server.pool, "mc-sticky-a", "test-region").await;
    register_healthy_mc(&server.pool, "mc-sticky-b", "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "sticky-org", "Sticky Org").await;
    let alice = create_test_user(&server.pool, org_id, "alice@test.com", "Alice").await;
    let bob = create_test_user(&server.pool, org_id, "bob@test.com", "Bob").await;
    let meeting_id = create_test_meeting(
        &server.pool,
        org_id,
        alice,
        "STICKY1",
        "scheduled",
        false,
        false,
        false,
    )
    .await;

    let first = join_as_user(&server, &client, "STICKY1", alice, org_id).await?;
    let second = join_as_user(&server, &client, "STICKY1", bob, org_id).await?;

    let first_mc = first["mcAssignment"]["mcId"]
        .as_str()
        .expect("mcAssignment.mcId present");
    assert!(!first_mc.is_empty());
    assert_eq!(
        second["mcAssignment"]["mcId"],
        first["mcAssignment"]["mcId"]
    );
    assert_eq!(
        second["mcAssignment"]["grpcEndpoint"],
        first["mcAssignment"]["grpcEndpoint"]
    );

    // Tie "same MC" to the persisted assignment, not just two bodies agreeing.
    let persisted = McAssignmentService::get_assignment(
        &server.pool,
        &meeting_id.to_string(),
        "test-region",
        gc_test_utils::reference_mc_assignment().mc_staleness(),
    )
    .await?
    .expect("assignment row persisted by the first join");
    assert_eq!(persisted.mc_id, first_mc);

    assert_eq!(
        mc_client.call_count(),
        1,
        "assign_meeting is called once per meeting incarnation, by its first join only"
    );

    Ok(())
}

/// A join into a meeting with a healthy MC assignment succeeds with ZERO healthy
/// MHs — for both join callers (user GET and guest-token) — and makes no MC call.
///
/// Also proves, through the real HTTP stack, that reuse emits no MH selection and
/// keeps `gc_mc_assignments_total{status="success"}`.
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_sticky_succeeds_with_zero_healthy_mhs(pool: PgPool) -> Result<()> {
    let mc_client = Arc::new(MockMcClient::accepting());
    let server = TestMeetingServer::spawn_with_mc_client(pool.clone(), mc_client.clone()).await?;
    let client = reqwest::Client::new();

    register_healthy_mc(&server.pool, "mc-sticky-a", "test-region").await;
    register_healthy_mc(&server.pool, "mc-sticky-b", "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "sticky-org", "Sticky Org").await;
    let host = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let member = create_test_user(&server.pool, org_id, "member@test.com", "Member").await;
    create_test_meeting(
        &server.pool,
        org_id,
        host,
        "STICKY2",
        "scheduled",
        true, // guests allowed, for the guest-token leg
        false,
        false,
    )
    .await;

    // This test's server runs on the test thread: `#[sqlx::test]` uses a
    // current-thread runtime, so the `tokio::spawn`ed axum task emits on the thread
    // that owns the thread-local snapshot. Do NOT switch this test to a
    // multi-thread runtime — emissions would miss the snapshot and the `+0`
    // assertions below would pass vacuously. The `+1` on the first (new) join is
    // the positive control that the recorder sees server-side emissions.
    let snap_new = MetricAssertion::snapshot();
    let first = join_as_user(&server, &client, "STICKY2", host, org_id).await?;
    snap_new
        .counter("gc_mh_selections_total")
        .with_labels(&[("status", "success")])
        .assert_delta(1);
    drop(snap_new);
    assert_eq!(mc_client.call_count(), 1);

    // Empty the MH pool: the meeting's handler is fixed, the candidate pool is not.
    make_mhs_unhealthy(&server.pool, "test-region").await;

    let snap_reuse = MetricAssertion::snapshot();

    let second = join_as_user(&server, &client, "STICKY2", member, org_id).await?;
    assert_eq!(
        second["mcAssignment"]["mcId"],
        first["mcAssignment"]["mcId"]
    );

    let guest = request_guest_token(&server, &client, "STICKY2").await?;
    assert_eq!(
        guest.status(),
        200,
        "guest join into an assigned meeting should succeed"
    );
    let guest: serde_json::Value = guest.json().await?;
    assert_eq!(
        guest["mcAssignment"]["mcId"], second["mcAssignment"]["mcId"],
        "guest and user callers land on the same MC"
    );

    for status in ["success", "error"] {
        snap_reuse
            .counter("gc_mh_selections_total")
            .with_labels(&[("status", status)])
            .assert_delta(0);
    }
    snap_reuse
        .counter("gc_mc_assignments_total")
        .with_labels(&[("status", "success"), ("rejection_reason", "none")])
        .assert_delta(2);

    assert_eq!(mc_client.call_count(), 1, "reuse joins make no MC RPC");

    Ok(())
}

/// Ceiling flavour of "no MH candidate": every MH is healthy but at its
/// advertised `max_streams`. A sticky join still succeeds (no ceiling re-check on
/// reuse, by design — see the pairing note above), while a NEW meeting in the
/// same state is refused 503 with no MC call. The refusal is the positive control
/// that the at-ceiling state really excludes every handler (it would catch a
/// `<=` off-by-one in the candidate filter).
#[sqlx::test(migrations = "../../migrations")]
async fn test_join_sticky_succeeds_with_all_mhs_at_ceiling(pool: PgPool) -> Result<()> {
    let mc_client = Arc::new(MockMcClient::accepting());
    let server = TestMeetingServer::spawn_with_mc_client(pool.clone(), mc_client.clone()).await?;
    let client = reqwest::Client::new();

    register_healthy_mc_for_region(&server.pool, "test-region").await;
    register_healthy_mhs_for_region(&server.pool, "test-region").await;

    let org_id = create_test_org(&server.pool, "ceiling-org", "Ceiling Org").await;
    let host = create_test_user(&server.pool, org_id, "host@test.com", "Host").await;
    let member = create_test_user(&server.pool, org_id, "member@test.com", "Member").await;
    for code in ["CEIL001", "CEIL002"] {
        create_test_meeting(
            &server.pool,
            org_id,
            host,
            code,
            "scheduled",
            false,
            false,
            false,
        )
        .await;
    }

    let first = join_as_user(&server, &client, "CEIL001", host, org_id).await?;
    assert_eq!(mc_client.call_count(), 1);

    put_mhs_at_ceiling(&server.pool, "test-region").await;

    // Current-thread runtime: the spawned server emits on this thread (see the
    // zero-healthy-MH test above). The `{error}` +1 on the refused new meeting
    // below is this snapshot's capture control for the +0 assertions here.
    let snap = MetricAssertion::snapshot();

    let second = join_as_user(&server, &client, "CEIL001", member, org_id).await?;
    assert_eq!(
        second["mcAssignment"]["mcId"],
        first["mcAssignment"]["mcId"]
    );
    assert_eq!(mc_client.call_count(), 1, "sticky join makes no MC RPC");
    for status in ["success", "error"] {
        snap.counter("gc_mh_selections_total")
            .with_labels(&[("status", status)])
            .assert_delta(0);
    }

    // Positive control: a new meeting cannot be placed when every MH is at ceiling.
    let token = server.create_token_for_user(host, org_id);
    let refused = client
        .get(format!("{}/api/v1/meetings/CEIL002", server.url()))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;
    assert_eq!(
        refused.status(),
        503,
        "a new meeting must be refused when every MH is at its ceiling"
    );
    assert_eq!(
        mc_client.call_count(),
        1,
        "no MC call when MH selection finds no candidate"
    );
    // Attribute the 503 to MH selection (not, e.g., an empty MC candidate pool,
    // which is looked up after MH selection and would also leave call_count at 1).
    snap.counter("gc_mh_selections_total")
        .with_labels(&[("status", "error")])
        .assert_delta(1);

    Ok(())
}
