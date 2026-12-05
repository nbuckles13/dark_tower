//! A deployed service authenticating with its Kubernetes service account
//! token (ADR-0041 §3), end to end over HTTP. The cluster's TokenReview API
//! is substituted: [`FakeCluster`] vouches for exactly the tokens a test
//! registers with it, and counts how often it was asked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ac_service::repositories::service_credentials;
use ac_service::services::token_review::{ReviewUnavailable, Reviewed, TokenReview};
use ac_test_utils::server_harness::TestAuthServer;
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;

const ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const MC_SUBJECT: &str = "system:serviceaccount:dark-tower:mc-service";
const MH_SUBJECT: &str = "system:serviceaccount:dark-tower:mh-service";

/// Stands in for the API server. `Some(user)`: the token is valid and
/// authenticates `user`. Absent: not authenticated. `down`: no answer.
#[derive(Default)]
struct FakeCluster {
    valid: Mutex<HashMap<String, String>>,
    down: Mutex<bool>,
    reviews: AtomicUsize,
}

impl FakeCluster {
    fn vouch(&self, token: &str, username: &str) {
        self.valid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token.to_owned(), username.to_owned());
    }
    fn reviews(&self) -> usize {
        self.reviews.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TokenReview for FakeCluster {
    async fn review(&self, token: &str) -> Result<Reviewed, ReviewUnavailable> {
        self.reviews.fetch_add(1, Ordering::SeqCst);
        if *self
            .down
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(ReviewUnavailable("the API server could not be reached"));
        }
        Ok(
            match self
                .valid
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(token)
            {
                Some(username) => Reviewed::Authenticated {
                    username: username.clone(),
                },
                None => Reviewed::NotAuthenticated,
            },
        )
    }
}

/// A token-shaped string CLAIMING `sub`. `tag` makes distinct tokens.
fn sa_token(sub: &str, tag: &str) -> String {
    format!(
        "e30.{}.{}",
        URL_SAFE_NO_PAD.encode(json!({ "sub": sub, "aud": ["ac-service"] }).to_string()),
        URL_SAFE_NO_PAD.encode(tag)
    )
}

struct Fixture {
    server: TestAuthServer,
    cluster: Arc<FakeCluster>,
}

/// A second server (its own cluster stand-in and its own limiter) on a
/// database that already has the client record.
async fn fixture_on(pool: PgPool) -> Result<Fixture, anyhow::Error> {
    let cluster = Arc::new(FakeCluster::default());
    let server =
        TestAuthServer::spawn_with_token_review(pool, Arc::clone(&cluster) as Arc<dyn TokenReview>)
            .await?;
    Ok(Fixture { server, cluster })
}

async fn fixture(pool: PgPool) -> Result<Fixture, anyhow::Error> {
    let cluster = Arc::new(FakeCluster::default());
    let server =
        TestAuthServer::spawn_with_token_review(pool, Arc::clone(&cluster) as Arc<dyn TokenReview>)
            .await?;
    service_credentials::create_subject_credential(
        server.pool(),
        "meeting-controller",
        MC_SUBJECT,
        "meeting-controller",
        None,
        &[
            "service.write.mh".to_string(),
            "service.write.gc".to_string(),
        ],
    )
    .await?;
    Ok(Fixture { server, cluster })
}

async fn request(f: &Fixture, body: Value) -> Result<reqwest::Response, anyhow::Error> {
    Ok(f.server
        .client()
        .post(format!("{}/api/v1/auth/service/token", f.server.url()))
        .json(&body)
        .send()
        .await?)
}

async fn assert_with(
    f: &Fixture,
    token: &str,
    scope: &str,
) -> Result<reqwest::Response, anyhow::Error> {
    request(
        f,
        json!({
            "grant_type": "client_credentials",
            "client_assertion_type": ASSERTION_TYPE,
            "client_assertion": token,
            "scope": scope,
        }),
    )
    .await
}

async fn failed_events(pool: &PgPool) -> Result<i64, anyhow::Error> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_events WHERE event_type = 'service_token_failed'",
    )
    .fetch_one(pool)
    .await?)
}

fn claims(access_token: &str) -> Result<Value, anyhow::Error> {
    let payload = access_token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("not a JWT"))?;
    Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?)
}

/// The token the cluster vouches for gets the client's service token: the
/// same claims a secret would have earned, one recipient's scope.
#[sqlx::test(migrations = "../../migrations")]
async fn a_reviewed_service_account_token_is_issued_a_service_token(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let token = sa_token(MC_SUBJECT, "pod-a");
    f.cluster.vouch(&token, MC_SUBJECT);

    let resp = assert_with(&f, &token, "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await?;
    assert_eq!(body["scope"], "service.write.mh");
    let claims = claims(body["accessToken"].as_str().unwrap_or_default())?;
    assert_eq!(claims["sub"], "meeting-controller");
    assert_eq!(claims["service_type"], "meeting-controller");
    assert_eq!(claims["scope"], "service.write.mh");
    // Nothing of the pod's identity is copied into the issued token.
    assert!(!claims.to_string().contains("serviceaccount"));

    // The one-recipient rule applies on this path too.
    let resp = assert_with(&f, &token, "service.write.mh service.write.gc").await?;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let (issued,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM auth_events WHERE event_type = 'service_token_issued' AND success",
    )
    .fetch_one(f.server.pool())
    .await?;
    assert_eq!(issued, 1);
    Ok(())
}

/// Tokens that do not even CLAIM a registered service account are refused
/// without a review: junk never costs the API server a call.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unregistered_claim_is_refused_without_asking_the_cluster(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let default_account = sa_token("system:serviceaccount:dark-tower:default", "x");
    // Even a token the cluster WOULD vouch for: `default` is never a client.
    f.cluster
        .vouch(&default_account, "system:serviceaccount:dark-tower:default");
    let oversized = format!("e30.{}.c2ln", "A".repeat(9000));
    for token in [
        sa_token(MH_SUBJECT, "unregistered"),
        default_account,
        sa_token("system:node:worker-1", "x"),
        "not-a-jwt".to_string(),
        oversized,
    ] {
        let resp = assert_with(&f, &token, "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.json::<Value>().await?["error"]["code"],
            "INVALID_CREDENTIALS"
        );
    }
    assert_eq!(f.cluster.reviews(), 0);
    assert_eq!(failed_events(f.server.pool()).await?, 0);
    Ok(())
}

/// The CLAIM only earns a review. What the cluster says decides: a token it
/// does not vouch for, or vouches for as someone else, is refused, audited,
/// and indistinguishable to the caller.
#[sqlx::test(migrations = "../../migrations")]
async fn the_review_decides_not_the_claim(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;

    // Claims MC; the cluster does not vouch for it (forged, expired, wrong audience).
    let forged = sa_token(MC_SUBJECT, "forged");
    // Claims MC; the cluster says it is really MH's.
    let lying = sa_token(MC_SUBJECT, "lying");
    f.cluster.vouch(&lying, MH_SUBJECT);

    for token in [&forged, &lying] {
        let resp = assert_with(&f, token, "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.json::<Value>().await?["error"]["code"],
            "INVALID_CREDENTIALS"
        );
    }
    assert_eq!(f.cluster.reviews(), 2);
    assert_eq!(failed_events(f.server.pool()).await?, 2);

    // Refusals are not held against the CLIENT: a valid token is still accepted.
    let real = sa_token(MC_SUBJECT, "real");
    f.cluster.vouch(&real, MC_SUBJECT);
    let resp = assert_with(&f, &real, "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(())
}

/// An unauthenticated caller cannot make AC ask the API server, or write audit
/// rows, without limit: after the configured number of refusals its address is
/// answered 429 with nothing reviewed and nothing recorded.
#[sqlx::test(migrations = "../../migrations")]
async fn refusals_are_limited_per_source_address(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let max = usize::try_from(f.server.config().rate_limit_max_attempts)?;
    let forged = sa_token(MC_SUBJECT, "forged");
    for _ in 0..max {
        let resp = assert_with(&f, &forged, "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    for _ in 0..5 {
        let resp = assert_with(&f, &forged, "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(f.cluster.reviews(), max);
    assert_eq!(failed_events(f.server.pool()).await?, i64::try_from(max)?);

    // The limit is on (address, claimed account): a token that claims nothing
    // registered was never counted and is still answered as itself.
    let resp = assert_with(&f, "not-a-jwt", "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = assert_with(&f, &sa_token(MH_SUBJECT, "other"), "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // ...and free refusals never use up a source's allowance.
    let h = fixture_on(f.server.pool().clone()).await?;
    for _ in 0..(max + 2) {
        let resp = assert_with(&h, &sa_token(MH_SUBJECT, "other"), "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(h.cluster.reviews(), 0);

    // An unavailable review is AC's problem and is never counted against the caller.
    let g = fixture_on(f.server.pool().clone()).await?;
    *g.cluster
        .down
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    for _ in 0..(max + 2) {
        let resp = assert_with(&g, &forged, "service.write.mh").await?;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(())
}

/// A deactivated client's pod is refused even with a valid token.
#[sqlx::test(migrations = "../../migrations")]
async fn a_deactivated_client_is_refused(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let token = sa_token(MC_SUBJECT, "pod-a");
    f.cluster.vouch(&token, MC_SUBJECT);
    sqlx::query("UPDATE service_credentials SET is_active = false WHERE subject = $1")
        .bind(MC_SUBJECT)
        .execute(f.server.pool())
        .await?;
    let resp = assert_with(&f, &token, "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(failed_events(f.server.pool()).await?, 1);
    Ok(())
}

/// The API server being unreachable is AC's problem, not the caller's: 503,
/// and no failure recorded against the client.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unavailable_review_is_503_not_a_refusal(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let token = sa_token(MC_SUBJECT, "pod-a");
    f.cluster.vouch(&token, MC_SUBJECT);
    *f.cluster
        .down
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    let resp = assert_with(&f, &token, "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.json::<Value>().await?["error"]["code"],
        "SERVICE_UNAVAILABLE"
    );
    assert_eq!(failed_events(f.server.pool()).await?, 0);
    Ok(())
}

/// The limit holds against requests sent in parallel: each takes its slot
/// before the review, so they cannot all pass a check none has yet failed.
#[sqlx::test(migrations = "../../migrations")]
async fn parallel_refusals_cannot_exceed_the_limit(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let max = usize::try_from(f.server.config().rate_limit_max_attempts)?;
    let forged = sa_token(MC_SUBJECT, "forged");
    let attempts = (0..(max * 6)).map(|_| assert_with(&f, &forged, "service.write.mh"));
    let mut refused = 0;
    let mut limited = 0;
    for resp in futures::future::join_all(attempts).await {
        match resp?.status() {
            StatusCode::UNAUTHORIZED => refused += 1,
            StatusCode::TOO_MANY_REQUESTS => limited += 1,
            other => anyhow::bail!("unexpected status {other}"),
        }
    }
    assert_eq!(refused, max, "exactly the allowance was reviewed");
    assert_eq!(limited, max * 5);
    assert_eq!(f.cluster.reviews(), max);
    assert_eq!(failed_events(f.server.pool()).await?, i64::try_from(max)?);
    Ok(())
}

/// An assertion is sent alone, with the one assertion type AC accepts.
#[sqlx::test(migrations = "../../migrations")]
async fn an_assertion_never_mixes_with_a_secret(pool: PgPool) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let token = sa_token(MC_SUBJECT, "pod-a");
    f.cluster.vouch(&token, MC_SUBJECT);
    for body in [
        json!({"grant_type": "client_credentials", "client_assertion_type": ASSERTION_TYPE,
               "client_assertion": token, "client_id": "meeting-controller"}),
        json!({"grant_type": "client_credentials", "client_assertion_type": ASSERTION_TYPE,
               "client_assertion": token, "client_secret": "x"}),
        json!({"grant_type": "client_credentials", "client_assertion_type": "urn:other",
               "client_assertion": token}),
        json!({"grant_type": "client_credentials", "client_assertion": token}),
        json!({"grant_type": "client_credentials", "client_assertion_type": ASSERTION_TYPE}),
    ] {
        let resp = request(&f, body.clone()).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    // Basic credentials alongside an assertion are refused whatever the case
    // of the scheme name (it is case-insensitive).
    for scheme in ["Basic", "basic", "BASIC"] {
        let resp = f
            .server
            .client()
            .post(format!("{}/api/v1/auth/service/token", f.server.url()))
            .header(
                "authorization",
                format!("{scheme} bWVldGluZy1jb250cm9sbGVyOng="),
            )
            .json(&json!({"grant_type": "client_credentials",
                "client_assertion_type": ASSERTION_TYPE, "client_assertion": token}))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{scheme}");
    }
    assert_eq!(f.cluster.reviews(), 0);
    Ok(())
}

/// A service-account client has no secret. Guessing one at its client_id is
/// answered exactly as for a client that does not exist, records nothing, and
/// so can never lock the deployed service out.
#[sqlx::test(migrations = "../../migrations")]
async fn a_secret_cannot_reach_or_lock_a_service_account_client(
    pool: PgPool,
) -> Result<(), anyhow::Error> {
    let f = fixture(pool).await?;
    let guess = |client_id: &'static str| {
        request(
            &f,
            json!({"grant_type": "client_credentials", "client_id": client_id,
                   "client_secret": "guess", "scope": "service.write.mh"}),
        )
    };
    let unknown: Value = guess("no-such-client").await?.json().await?;
    for _ in 0..8 {
        let resp = guess("meeting-controller").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.json::<Value>().await?, unknown);
    }
    assert_eq!(failed_events(f.server.pool()).await?, 0);

    let token = sa_token(MC_SUBJECT, "pod-a");
    f.cluster.vouch(&token, MC_SUBJECT);
    let resp = assert_with(&f, &token, "service.write.mh").await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(())
}

/// The schema, not the code that writes rows, holds the record rules: a
/// subject or a secret (never both, never neither), a named service account
/// (never `default`), and one client per subject.
#[sqlx::test(migrations = "../../migrations")]
async fn the_schema_holds_the_subject_rules(pool: PgPool) -> Result<(), anyhow::Error> {
    let insert =
        |client_id: &'static str, hash: Option<&'static str>, subject: Option<&'static str>| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO service_credentials (client_id, client_secret_hash, subject, \
                 service_type, scopes) VALUES ($1, $2, $3, 'media-handler', '{}')",
                )
                .bind(client_id)
                .bind(hash)
                .bind(subject)
                .execute(&pool)
                .await
            }
        };
    assert!(insert("ok-subject", None, Some(MH_SUBJECT)).await.is_ok());
    assert!(insert("ok-secret", Some("hash"), None).await.is_ok());
    // The longest valid subject (63-character namespace, 253-character name)
    // is stored: its shape is the limit, not a column width.
    let long_subject: &'static str = Box::leak(
        format!(
            "system:serviceaccount:{}:{}",
            "n".repeat(63),
            "a".repeat(253)
        )
        .into_boxed_str(),
    );
    assert!(insert("ok-long-subject", None, Some(long_subject))
        .await
        .is_ok());
    // A subject credential never gains a secret: rotation finds nothing to update.
    let subject_row = service_credentials::get_by_subject(&pool, MH_SUBJECT)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the subject credential was just inserted"))?;
    assert!(
        service_credentials::rotate_secret(&pool, subject_row.credential_id, "new-hash")
            .await?
            .is_none()
    );
    for (client_id, hash, subject) in [
        ("both", Some("hash"), Some(MC_SUBJECT)),
        ("neither", None, None),
        ("same-subject", None, Some(MH_SUBJECT)),
        (
            "default-account",
            None,
            Some("system:serviceaccount:dark-tower:default"),
        ),
        ("not-an-account", None, Some("meeting-controller")),
        ("a-node", None, Some("system:node:worker-1")),
    ] {
        assert!(
            insert(client_id, hash, subject).await.is_err(),
            "{client_id} must be refused by the schema"
        );
    }
    Ok(())
}
