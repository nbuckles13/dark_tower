//! The bootstrap admin credential end to end over HTTP: the credential AC
//! ensures at startup (`registration_service::ensure_bootstrap_admin`) is
//! issued a token that passes `require_admin_scope`, and the admin API it
//! unlocks can neither create nor re-scope an `auth-admin` client, nor revoke
//! the CONFIGURED bootstrap admin (a retired one is revocable).

use ac_service::config::BootstrapAdmin;
use ac_service::services::registration_service::{
    ensure_bootstrap_admin, BOOTSTRAP_ADMIN_SERVICE_TYPE,
};
use ac_test_utils::server_harness::TestAuthServer;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use common::secret::SecretString;
use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;

const ADMIN_ID: &str = "bootstrap-admin-http";
const ADMIN_SECRET: &str = "bootstrap-admin-http-secret-0123456789";

fn admin_config(client_id: &str) -> BootstrapAdmin {
    BootstrapAdmin {
        client_id: client_id.to_string(),
        client_secret: SecretString::from(ADMIN_SECRET.to_string()),
    }
}

/// Boot step: ensure the admin credential `client_id` on the server's own
/// database.
async fn bootstrap_as(server: &TestAuthServer, client_id: &str) -> Result<(), anyhow::Error> {
    let admin = admin_config(client_id);
    ensure_bootstrap_admin(server.pool(), Some(&admin), server.config().bcrypt_cost).await?;
    Ok(())
}

async fn bootstrap(server: &TestAuthServer) -> Result<(), anyhow::Error> {
    bootstrap_as(server, ADMIN_ID).await
}

/// A server CONFIGURED with the bootstrap admin `client_id`, its row ensured
/// as AC's startup does.
async fn server_with_bootstrap_admin(
    pool: PgPool,
    client_id: &str,
) -> Result<TestAuthServer, anyhow::Error> {
    let server =
        TestAuthServer::spawn_with_bootstrap_admin(pool, Some(admin_config(client_id))).await?;
    bootstrap_as(&server, client_id).await?;
    Ok(server)
}

async fn credential_id(
    server: &TestAuthServer,
    client_id: &str,
) -> Result<uuid::Uuid, anyhow::Error> {
    Ok(
        sqlx::query_scalar("SELECT credential_id FROM service_credentials WHERE client_id = $1")
            .bind(client_id)
            .fetch_one(server.pool())
            .await?,
    )
}

async fn is_active(server: &TestAuthServer, client_id: &str) -> Result<bool, anyhow::Error> {
    Ok(
        sqlx::query_scalar("SELECT is_active FROM service_credentials WHERE client_id = $1")
            .bind(client_id)
            .fetch_one(server.pool())
            .await?,
    )
}

async fn delete_client(
    server: &TestAuthServer,
    token: &str,
    id: uuid::Uuid,
) -> Result<StatusCode, anyhow::Error> {
    Ok(server
        .client()
        .delete(format!("{}/api/v1/admin/clients/{id}", server.url()))
        .bearer_auth(token)
        .send()
        .await?
        .status())
}

/// POST the client-credentials grant; the raw response.
async fn token_response(
    server: &TestAuthServer,
    client_id: &str,
    client_secret: &str,
) -> Result<reqwest::Response, anyhow::Error> {
    Ok(server
        .client()
        .post(format!("{}/api/v1/auth/service/token", server.url()))
        .json(&json!({
            "grant_type": "client_credentials",
            "client_id": client_id,
            "client_secret": client_secret,
        }))
        .send()
        .await?)
}

async fn admin_token(server: &TestAuthServer) -> Result<String, anyhow::Error> {
    admin_token_for(server, ADMIN_ID).await
}

async fn admin_token_for(
    server: &TestAuthServer,
    client_id: &str,
) -> Result<String, anyhow::Error> {
    let response = token_response(server, client_id, ADMIN_SECRET).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await?;
    string_field(&body, "accessToken")
}

/// A required string field of a JSON object.
fn string_field(value: &Value, key: &str) -> Result<String, anyhow::Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("response has no string field `{key}`"))
}

fn claims(token: &str) -> Result<Value, anyhow::Error> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("JWT has no payload segment"))?;
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?)
}

/// The bootstrap credential's token carries `admin:services` and the
/// `auth-admin` type, and the admin API accepts it.
#[sqlx::test(migrations = "../../migrations")]
async fn bootstrap_admin_token_passes_require_admin_scope(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    bootstrap(&server).await?;

    let token = admin_token(&server).await?;
    let claims = claims(&token)?;
    assert_eq!(string_field(&claims, "sub")?, ADMIN_ID);
    assert_eq!(string_field(&claims, "scope")?, "admin:services");
    assert_eq!(
        string_field(&claims, "service_type")?,
        BOOTSTRAP_ADMIN_SERVICE_TYPE
    );

    let response = server
        .client()
        .get(format!("{}/api/v1/admin/clients", server.url()))
        .bearer_auth(&token)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

/// A wrong secret for the bootstrap client is refused like any other.
#[sqlx::test(migrations = "../../migrations")]
async fn bootstrap_admin_wrong_secret_gets_no_token(pool: PgPool) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    bootstrap(&server).await?;
    let response =
        token_response(&server, ADMIN_ID, "not-the-bootstrap-secret-0123456789abc").await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

/// The path every env-test takes: the admin creates a client, narrows it, and
/// the client is issued a token holding exactly the narrowed scopes —
/// including NONE (an empty scope list issues a token with an empty `scope`).
#[sqlx::test(migrations = "../../migrations")]
async fn admin_created_client_is_issued_tokens_with_its_narrowed_scopes(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    bootstrap(&server).await?;
    let admin = admin_token(&server).await?;

    let created: Value = server
        .client()
        .post(format!("{}/api/v1/admin/clients", server.url()))
        .bearer_auth(&admin)
        .json(&json!({ "service_type": "media-handler" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let id = string_field(&created, "id")?;
    let client_id = string_field(&created, "client_id")?;
    let client_secret = string_field(&created, "client_secret")?;

    for scopes in [vec!["service.write.gc"], vec![]] {
        let response = server
            .client()
            .put(format!("{}/api/v1/admin/clients/{id}", server.url()))
            .bearer_auth(&admin)
            .json(&json!({ "scopes": scopes }))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "narrow to {scopes:?}");

        let response = token_response(&server, &client_id, &client_secret).await?;
        assert_eq!(response.status(), StatusCode::OK, "token with {scopes:?}");
        let body: Value = response.json().await?;
        assert_eq!(string_field(&body, "scope")?, scopes.join(" "));
        let claims = claims(&string_field(&body, "accessToken")?)?;
        assert_eq!(string_field(&claims, "sub")?, client_id);
        assert_eq!(string_field(&claims, "scope")?, scopes.join(" "));
        assert_eq!(string_field(&claims, "service_type")?, "media-handler");
    }
    Ok(())
}

/// The admin API cannot create an `auth-admin` client.
#[sqlx::test(migrations = "../../migrations")]
async fn admin_api_cannot_create_an_auth_admin_client(pool: PgPool) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    bootstrap(&server).await?;
    let admin = admin_token(&server).await?;

    for path in ["/api/v1/admin/clients", "/api/v1/admin/services/register"] {
        let response = server
            .client()
            .post(format!("{}{path}", server.url()))
            .bearer_auth(&admin)
            .json(&json!({ "service_type": BOOTSTRAP_ADMIN_SERVICE_TYPE }))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    }

    let auth_admin_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM service_credentials WHERE service_type = $1")
            .bind(BOOTSTRAP_ADMIN_SERVICE_TYPE)
            .fetch_one(server.pool())
            .await?;
    assert_eq!(auth_admin_rows, 1, "only the bootstrap row itself");
    Ok(())
}

/// The admin API cannot re-scope the `auth-admin` client: not to nothing,
/// not to another service's scopes, not to what it already holds.
#[sqlx::test(migrations = "../../migrations")]
async fn admin_api_cannot_rescope_the_auth_admin_client(pool: PgPool) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    bootstrap(&server).await?;
    let admin = admin_token(&server).await?;

    let id: uuid::Uuid =
        sqlx::query_scalar("SELECT credential_id FROM service_credentials WHERE client_id = $1")
            .bind(ADMIN_ID)
            .fetch_one(server.pool())
            .await?;

    for scopes in [
        vec![],
        vec!["admin:services"],
        vec!["service.write.gc"],
        vec!["admin:services", "internal:meeting-token"],
    ] {
        let response = server
            .client()
            .put(format!("{}/api/v1/admin/clients/{id}", server.url()))
            .bearer_auth(&admin)
            .json(&json!({ "scopes": scopes }))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{scopes:?}");
    }

    // Refused re-scopes are audited as `success = false` rows about the
    // bootstrap admin. They are not failed logins: past the token endpoint's
    // lockout threshold, the admin is still issued a token.
    for _ in 0..server.config().rate_limit_max_attempts {
        let response = server
            .client()
            .put(format!("{}/api/v1/admin/clients/{id}", server.url()))
            .bearer_auth(&admin)
            .json(&json!({ "scopes": ["service.write.gc"] }))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        token_response(&server, ADMIN_ID, ADMIN_SECRET)
            .await?
            .status(),
        StatusCode::OK,
        "refused admin operations must not lock the bootstrap admin out"
    );

    let stored: Vec<String> =
        sqlx::query_scalar("SELECT scopes FROM service_credentials WHERE client_id = $1")
            .bind(ADMIN_ID)
            .fetch_one(server.pool())
            .await?;
    assert_eq!(stored, vec!["admin:services".to_string()]);
    Ok(())
}

/// The admin API cannot revoke the CONFIGURED bootstrap admin (an inactive
/// bootstrap row would make every later AC start refuse to boot): DELETE is a
/// 409, the row stays active, its credential still gets tokens — however many
/// times the revoke is refused — and the next boot's ensure step still
/// accepts it. An ordinary client is still revocable.
#[sqlx::test(migrations = "../../migrations")]
async fn admin_api_cannot_revoke_the_configured_bootstrap_admin(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let server = server_with_bootstrap_admin(pool, ADMIN_ID).await?;
    let admin = admin_token(&server).await?;

    let id: uuid::Uuid =
        sqlx::query_scalar("SELECT credential_id FROM service_credentials WHERE client_id = $1")
            .bind(ADMIN_ID)
            .fetch_one(server.pool())
            .await?;

    // More refusals than the token endpoint's lockout threshold: a refused
    // revoke is not a failed login of the bootstrap admin, so it must not
    // lock the admin out of token issuance (asserted below).
    let refusals = server.config().rate_limit_max_attempts + 1;
    for attempt in 1..=refusals {
        assert_eq!(
            delete_client(&server, &admin, id).await?,
            StatusCode::CONFLICT,
            "attempt {attempt}"
        );
    }

    let active: bool =
        sqlx::query_scalar("SELECT is_active FROM service_credentials WHERE client_id = $1")
            .bind(ADMIN_ID)
            .fetch_one(server.pool())
            .await?;
    assert!(active, "the bootstrap admin row stays active");
    // Still usable, and the next boot still accepts it.
    let response = token_response(&server, ADMIN_ID, ADMIN_SECRET).await?;
    assert_eq!(response.status(), StatusCode::OK);
    bootstrap(&server).await?;

    // Positive control: the refusal is not a blanket one.
    let created: Value = server
        .client()
        .post(format!("{}/api/v1/admin/clients", server.url()))
        .bearer_auth(&admin)
        .json(&json!({ "service_type": "media-handler" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let other = string_field(&created, "id")?;
    let response = server
        .client()
        .delete(format!("{}/api/v1/admin/clients/{other}", server.url()))
        .bearer_auth(&admin)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

/// A RETIRED bootstrap admin — the `auth-admin` row left active after the
/// operator changed `AC_BOOTSTRAP_ADMIN_CLIENT_ID` — is revoked through the
/// admin API like any client: DELETE is a 200, the row goes inactive and its
/// credential gets no more tokens. The row the configuration names now stays
/// protected.
#[sqlx::test(migrations = "../../migrations")]
async fn admin_api_revokes_a_retired_bootstrap_admin(pool: PgPool) -> Result<(), anyhow::Error> {
    const RETIRED_ID: &str = "bootstrap-admin-http-retired";
    let server = server_with_bootstrap_admin(pool, ADMIN_ID).await?;
    // The previous configuration's row, still active with `admin:services`.
    bootstrap_as(&server, RETIRED_ID).await?;
    let service_type: String =
        sqlx::query_scalar("SELECT service_type FROM service_credentials WHERE client_id = $1")
            .bind(RETIRED_ID)
            .fetch_one(server.pool())
            .await?;
    assert_eq!(service_type, BOOTSTRAP_ADMIN_SERVICE_TYPE);
    assert_eq!(
        token_response(&server, RETIRED_ID, ADMIN_SECRET)
            .await?
            .status(),
        StatusCode::OK,
        "the retired admin still gets tokens until it is revoked"
    );

    let admin = admin_token(&server).await?;
    let retired = credential_id(&server, RETIRED_ID).await?;
    assert_eq!(
        delete_client(&server, &admin, retired).await?,
        StatusCode::OK
    );
    assert!(
        !is_active(&server, RETIRED_ID).await?,
        "the retired row is inactive"
    );
    assert_eq!(
        token_response(&server, RETIRED_ID, ADMIN_SECRET)
            .await?
            .status(),
        StatusCode::UNAUTHORIZED,
        "a revoked admin gets no token"
    );

    let current = credential_id(&server, ADMIN_ID).await?;
    assert_eq!(
        delete_client(&server, &admin, current).await?,
        StatusCode::CONFLICT,
        "the configured bootstrap admin stays protected"
    );
    assert!(is_active(&server, ADMIN_ID).await?);
    Ok(())
}

/// With no bootstrap admin configured, no row is protected: an `auth-admin`
/// client is revoked like any other.
#[sqlx::test(migrations = "../../migrations")]
async fn admin_api_revokes_an_auth_admin_client_when_bootstrap_is_unset(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let server = TestAuthServer::spawn(pool).await?;
    assert!(server.config().bootstrap_admin.is_none());
    bootstrap(&server).await?;
    let admin = admin_token(&server).await?;
    let id = credential_id(&server, ADMIN_ID).await?;
    assert_eq!(delete_client(&server, &admin, id).await?, StatusCode::OK);
    assert!(!is_active(&server, ADMIN_ID).await?);
    Ok(())
}

/// The ephemeral sweep, run BY the bootstrap admin, never reaches the
/// bootstrap admin: it revokes the ephemeral client it created and nothing
/// else, and the admin credential keeps working afterwards.
#[sqlx::test(migrations = "../../migrations")]
async fn ephemeral_sweep_leaves_the_bootstrap_admin_alone(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let server = server_with_bootstrap_admin(pool, ADMIN_ID).await?;
    let admin = admin_token(&server).await?;
    let created: Value = server
        .client()
        .post(format!("{}/api/v1/admin/clients", server.url()))
        .bearer_auth(&admin)
        .json(&json!({ "service_type": "media-handler", "ephemeral": true }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let client_id = string_field(&created, "client_id")?;
    let client_secret = string_field(&created, "client_secret")?;

    let swept: Value = server
        .client()
        .post(format!(
            "{}/api/v1/admin/clients/revoke-ephemeral",
            server.url()
        ))
        .bearer_auth(&admin)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(swept, json!({ "revoked": 1 }));

    assert!(!is_active(&server, &client_id).await?);
    let response = token_response(&server, &client_id, &client_secret).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(is_active(&server, ADMIN_ID).await?);
    let ephemeral: bool =
        sqlx::query_scalar("SELECT ephemeral FROM service_credentials WHERE client_id = $1")
            .bind(ADMIN_ID)
            .fetch_one(server.pool())
            .await?;
    assert!(!ephemeral, "the bootstrap admin row is never ephemeral");
    // A fresh admin login still works, and so does the next boot.
    admin_token(&server).await?;
    bootstrap(&server).await?;
    Ok(())
}
