#[cfg(test)]
use crate::config::{
    RECOMMENDED_JWT_CLOCK_SKEW, RECOMMENDED_MIN_BCRYPT_COST, RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
    RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
};
use crate::crypto::{self, Claims, EncryptedKey, UserClaims};
use crate::errors::AcError;
use crate::models::{AuthEventType, ServiceCredential, TokenResponse};
use crate::observability::hash_for_correlation;
use crate::observability::metrics::{
    record_audit_log_failure, record_client_assertion, record_rate_limit_decision,
};
use crate::repositories::{auth_events, service_credentials, signing_keys, users};
use crate::services::token_review::{self, AssertionGate, Reviewed};
use chrono::Utc;
use common::secret::SecretBox;
use sqlx::PgPool;
use uuid::Uuid;

// Token configuration
const TOKEN_EXPIRY_SECONDS: u64 = 3600; // 1 hour
const TOKEN_EXPIRY_SECONDS_I64: i64 = 3600; // 1 hour (for timestamp calculations)

/// The log message emitted once per successful service-token issuance.
pub const SERVICE_TOKEN_ISSUED_MESSAGE: &str = "Service token issued";

/// Issue a service token using OAuth 2.0 Client Credentials flow
///
/// Verifies client credentials, generates JWT with scopes, logs event
#[expect(clippy::too_many_arguments)] // OAuth 2.0 token endpoint requires many params
pub async fn issue_service_token(
    pool: &PgPool,
    master_key: &[u8],
    hash_secret: &[u8],
    client_id: &str,
    client_secret: &str,
    grant_type: &str,
    requested_scopes: Option<Vec<String>>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    rate_limit_window_minutes: i64,
    rate_limit_max_attempts: i64,
    bcrypt_cost: u32,
) -> Result<TokenResponse, AcError> {
    // Validate grant_type
    if grant_type != "client_credentials" {
        return Err(AcError::InvalidCredentials);
    }

    // Fetch credential from database. A credential that authenticates as a
    // service account (ADR-0041 §3) has no secret and is not reachable through
    // this path at all: it is treated exactly as a client that does not exist
    // — no lockout counting, no audit row — so nobody who knows its client_id
    // can lock a deployed service out by guessing secrets at it.
    let credential = service_credentials::get_by_client_id(pool, client_id)
        .await?
        .filter(|c| c.client_secret_hash.is_some());

    // Check for account lockout (prevent brute force)
    if let Some(ref cred) = credential {
        let rate_limit_window_ago =
            Utc::now() - chrono::Duration::minutes(rate_limit_window_minutes);
        let failed_count = auth_events::get_failed_attempts_count(
            pool,
            &cred.credential_id,
            rate_limit_window_ago,
        )
        .await?;

        if failed_count >= rate_limit_max_attempts {
            // ADR-0011: Log hashed client_id to prevent PII leakage while preserving correlation
            tracing::warn!(
                "Account locked due to excessive failed attempts: client_id_hash={}",
                hash_for_correlation(client_id, hash_secret)
            );
            record_rate_limit_decision("rejected");
            return Err(AcError::RateLimitExceeded);
        }
        record_rate_limit_decision("allowed");
    }

    // Always run bcrypt, against a dummy hash at the configured cost when the
    // credential doesn't exist, so response time doesn't reveal existence.
    let is_valid = crypto::verify_secret_or_dummy(
        client_secret,
        credential
            .as_ref()
            .and_then(|c| c.client_secret_hash.as_deref()),
        bcrypt_cost,
    )?;

    // Now check if credential existed and was active
    let credential = credential.ok_or(AcError::InvalidCredentials)?;

    if !credential.is_active || !is_valid {
        // Log failed attempt
        if let Err(e) = auth_events::log_event(
            pool,
            AuthEventType::ServiceTokenFailed.as_str(),
            None,
            Some(credential.credential_id),
            false,
            Some(if !credential.is_active {
                "Credential is inactive"
            } else {
                "Invalid client secret"
            }),
            ip_address,
            user_agent,
            None,
        )
        .await
        {
            tracing::warn!("Failed to log auth event: {}", e);
            record_audit_log_failure(AuthEventType::ServiceTokenFailed, "db_write_failed");
        }

        return Err(AcError::InvalidCredentials);
    }

    issue_for_credential(
        pool,
        master_key,
        &credential,
        requested_scopes,
        ip_address,
        user_agent,
    )
    .await
}

/// Outcome of a client assertion, for `ac_client_assertions_total{outcome}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssertionOutcome {
    /// The cluster vouched for the token and it names a registered, active client.
    Accepted,
    /// Not a token: oversized, not a JWT, or no `sub`.
    Malformed,
    /// The token does not claim a registered service account. No review was asked for.
    UnknownSubject,
    /// The cluster does not vouch for the token (signature, expiry, audience, pod gone).
    NotAuthenticated,
    /// The cluster vouches for the token, but as a different user than it claims.
    SubjectMismatch,
    /// The client the token names is deactivated.
    Inactive,
    /// The review could not be carried out. Not a statement about the token.
    ReviewUnavailable,
    /// This source address has been refused too often; nothing was reviewed.
    RateLimited,
}

impl AssertionOutcome {
    /// Every outcome, for zero-initialising the counter.
    pub const ALL: &'static [Self] = &[
        Self::Accepted,
        Self::Malformed,
        Self::UnknownSubject,
        Self::NotAuthenticated,
        Self::SubjectMismatch,
        Self::Inactive,
        Self::ReviewUnavailable,
        Self::RateLimited,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Malformed => "malformed",
            Self::UnknownSubject => "unknown_subject",
            Self::NotAuthenticated => "not_authenticated",
            Self::SubjectMismatch => "subject_mismatch",
            Self::Inactive => "inactive",
            Self::ReviewUnavailable => "review_unavailable",
            Self::RateLimited => "rate_limited",
        }
    }
}

/// Issue a service token to a deployed service that authenticates with its
/// pod's Kubernetes service account token (ADR-0041 §3) instead of a secret.
///
/// The order matters:
/// 1. The token's CLAIMED subject must be a registered service client's. This
///    is unverified and decides only whether a review is worth asking for, so
///    junk never costs the API server a call.
/// 2. The cluster reviews the token (signature, expiry, AC's audience, the
///    pod still exists) and says who it authenticates.
/// 3. That reviewed user — not the claim — must be the client's subject.
///
/// Every refusal is the same `InvalidCredentials` to the caller. There is no
/// lockout of the CLIENT here: a lockout keyed by the client would let a
/// forger deny service to the real one. Refusals are limited per SOURCE
/// ADDRESS instead ([`AssertionGate`]), which bounds what an unauthenticated
/// caller can cost the API server and the audit log.
pub async fn issue_service_token_for_assertion(
    pool: &PgPool,
    master_key: &[u8],
    gate: &AssertionGate,
    assertion: &str,
    requested_scopes: Option<Vec<String>>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<TokenResponse, AcError> {
    let credential =
        match authenticate_assertion(pool, gate, assertion, ip_address, user_agent).await {
            Ok(credential) => {
                record_client_assertion(AssertionOutcome::Accepted);
                credential
            }
            Err((Some(outcome), error)) => {
                record_client_assertion(outcome);
                if outcome == AssertionOutcome::RateLimited {
                    record_rate_limit_decision("rejected");
                } else {
                    tracing::warn!(
                        target: "ac.token",
                        outcome = outcome.as_str(),
                        "Client assertion refused"
                    );
                }
                return Err(error);
            }
            // AC's own fault (the database): the existing error and database
            // metrics carry it, and it is no statement about the assertion.
            Err((None, error)) => return Err(error),
        };
    issue_for_credential(
        pool,
        master_key,
        &credential,
        requested_scopes,
        ip_address,
        user_agent,
    )
    .await
}

async fn authenticate_assertion(
    pool: &PgPool,
    gate: &AssertionGate,
    assertion: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<ServiceCredential, (Option<AssertionOutcome>, AcError)> {
    let refused = |outcome| (Some(outcome), AcError::InvalidCredentials);

    if assertion.len() > common::jwt::MAX_JWT_SIZE_BYTES {
        return Err(refused(AssertionOutcome::Malformed));
    }
    let claimed =
        token_review::claimed_subject(assertion).ok_or(refused(AssertionOutcome::Malformed))?;
    if !token_review::is_registrable_subject(&claimed) {
        return Err(refused(AssertionOutcome::UnknownSubject));
    }
    let credential = service_credentials::get_by_subject(pool, &claimed)
        .await
        .map_err(|e| (None, e))?
        .ok_or(refused(AssertionOutcome::UnknownSubject))?;

    // From here a request costs a review and, if refused, an audit row. One
    // of its source's refusals is taken BEFORE the review, so requests sent in
    // parallel cannot all slip past a limit none of them has yet reached. The
    // key is the source address and the REGISTERED subject just looked up, so
    // its space is bounded by real clients, never by what a token claims.
    // Counted against the source unless released below. A request the caller
    // abandons mid-review is therefore counted: walking away is not a way to
    // have a refused token reviewed for free.
    let reservation = match ip_address {
        Some(ip) => Some(gate.try_reserve(&format!("{ip}|{claimed}")).ok_or((
            Some(AssertionOutcome::RateLimited),
            AcError::RateLimitExceeded,
        ))?),
        None => None,
    };

    let failure = match gate.reviewer().review(assertion).await {
        Err(unavailable) => {
            tracing::error!(
                target: "ac.token",
                reason = unavailable.0,
                "The cluster could not review a client assertion"
            );
            // AC's failure, not the caller's: the slot is given back.
            if let Some(reservation) = reservation {
                reservation.release();
            }
            return Err((
                Some(AssertionOutcome::ReviewUnavailable),
                AcError::Unavailable("Client assertions cannot be validated right now; retry"),
            ));
        }
        Ok(Reviewed::NotAuthenticated) => (
            AssertionOutcome::NotAuthenticated,
            "Service account token rejected by the cluster",
        ),
        Ok(Reviewed::Authenticated { username })
            if Some(&username) != credential.subject.as_ref() =>
        {
            (
                AssertionOutcome::SubjectMismatch,
                "Service account token is for another subject",
            )
        }
        Ok(Reviewed::Authenticated { .. }) if !credential.is_active => {
            (AssertionOutcome::Inactive, "Credential is inactive")
        }
        Ok(Reviewed::Authenticated { .. }) => {
            if let Some(reservation) = reservation {
                reservation.release();
            }
            return Ok(credential);
        }
    };
    // A counted refusal: it cost a review and costs an audit row. The
    // reservation is simply not released.
    drop(reservation);

    let (outcome, reason) = failure;
    if let Err(e) = auth_events::log_event(
        pool,
        AuthEventType::ServiceTokenFailed.as_str(),
        None,
        Some(credential.credential_id),
        false,
        Some(reason),
        ip_address,
        user_agent,
        None,
    )
    .await
    {
        tracing::warn!("Failed to log auth event: {}", e);
        record_audit_log_failure(AuthEventType::ServiceTokenFailed, "db_write_failed");
    }
    Err(refused(outcome))
}

/// Everything after authentication: decide the scopes, sign, audit. Shared by
/// the secret and the service-account paths, so a token is the same token
/// whichever way its client proved who it is.
async fn issue_for_credential(
    pool: &PgPool,
    master_key: &[u8],
    credential: &ServiceCredential,
    requested_scopes: Option<Vec<String>>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<TokenResponse, AcError> {
    let client_id = credential.client_id.as_str();

    // Determine scopes (use requested scopes if provided and valid, otherwise use default)
    let scopes = if let Some(req_scopes) = requested_scopes {
        // `scope: ""` (or only whitespace) asks for nothing. It is refused
        // rather than answered with a token that carries no scope.
        if req_scopes.is_empty() {
            return Err(AcError::BadRequest(
                "scope must name at least one scope when present",
            ));
        }
        // Verify requested scopes are subset of allowed scopes
        let all_valid = req_scopes.iter().all(|s| credential.scopes.contains(s));

        if !all_valid {
            return Err(AcError::InsufficientScope {
                required: req_scopes.join(" "),
                provided: credential.scopes.clone(),
            });
        }
        req_scopes
    } else {
        credential.scopes.clone()
    };

    // One token per recipient (ADR-0041 §3). A scope that authorizes a call to
    // a service class (`service.write.*`) is the token's ONLY scope, so a token
    // one service receives is worth nothing at any other. Enforced here, not
    // left to callers: a client holding several such scopes that omits `scope`
    // (or names several) is refused, never handed the bundle.
    if scopes.len() > 1
        && scopes
            .iter()
            .any(|s| s.starts_with(common::jwt::RECIPIENT_SCOPE_PREFIX))
    {
        tracing::warn!(
            target: "ac.token",
            client_id = %client_id,
            scope_count = scopes.len(),
            "Service token refused: more than one scope alongside a service.write.* scope"
        );
        return Err(AcError::BadRequest(
            "A service token carries one recipient's scope: request exactly one scope \
             (service.write.* cannot be combined with any other scope)",
        ));
    }

    // Load active signing key
    let signing_key = signing_keys::get_active_key(pool)
        .await?
        .ok_or_else(|| AcError::Crypto("No active signing key available".to_string()))?;

    // Decrypt private key
    let encrypted_key = EncryptedKey {
        encrypted_data: SecretBox::new(Box::new(signing_key.private_key_encrypted)),
        nonce: signing_key.encryption_nonce,
        tag: signing_key.encryption_tag,
    };

    let private_key_pkcs8 = crypto::decrypt_private_key(&encrypted_key, master_key)?;

    // Generate JWT claims
    let now = Utc::now().timestamp();
    let claims = Claims {
        sub: client_id.to_string(),
        exp: now + TOKEN_EXPIRY_SECONDS_I64,
        iat: now,
        scope: scopes.join(" "),
        service_type: Some(credential.service_type.clone()),
    };

    // Sign JWT with key_id
    let token = crypto::sign_jwt(&claims, &private_key_pkcs8, &signing_key.key_id)?;

    // Log successful token issuance
    if let Err(e) = auth_events::log_event(
        pool,
        AuthEventType::ServiceTokenIssued.as_str(),
        None,
        Some(credential.credential_id),
        true,
        None,
        ip_address,
        user_agent,
        Some(serde_json::json!({
            "key_id": signing_key.key_id,
            "scopes": scopes,
        })),
    )
    .await
    {
        tracing::warn!("Failed to log auth event: {}", e);
        record_audit_log_failure(AuthEventType::ServiceTokenIssued, "db_write_failed");
    }

    // No identifiers: the request span already carries the normalized
    // `endpoint`, and the audit row carries the credential. One line per
    // issuance makes a successful client-credentials grant visible in the log
    // stream (the env-test leak scan's in-window positive control keys on it).
    tracing::info!("{SERVICE_TOKEN_ISSUED_MESSAGE}");

    Ok(TokenResponse {
        access_token: token,
        token_type: "Bearer".to_string(),
        expires_in: TOKEN_EXPIRY_SECONDS,
        scope: scopes.join(" "),
    })
}

/// User token response (ADR-0020).
///
/// Contains the JWT access token and its metadata. Login (`/api/v1/auth/user/token`) is a
/// user-flow endpoint, so the wire shape is uniform camelCase
/// (`accessToken`/`tokenType`/`expiresIn`) — task #51 single-rule reversal. Rust field idents
/// stay snake_case (the `rename_all` flips only the wire keys).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
}

/// Issue a user token using email/password authentication (ADR-0020).
///
/// Authenticates user within an organization, generates JWT with UserClaims.
///
/// # Security
///
/// - Rate limiting by IP + email (via auth_events)
/// - Constant-time bcrypt verification (dummy hash for non-existent users)
/// - Check is_active status
/// - Log auth events
#[expect(clippy::too_many_arguments)]
pub async fn issue_user_token(
    pool: &PgPool,
    master_key: &[u8],
    hash_secret: &[u8],
    org_id: Uuid,
    email: &str,
    password: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    rate_limit_window_minutes: i64,
    rate_limit_max_attempts: i64,
    bcrypt_cost: u32,
) -> Result<UserTokenResponse, AcError> {
    // Check for account lockout (prevent brute force)
    // We use email as the identifier for rate limiting in user context
    let rate_limit_window_ago = Utc::now() - chrono::Duration::minutes(rate_limit_window_minutes);

    // Get failed attempts for this email (using correlation hash)
    // For user auth, we need to check by email correlation, not credential_id
    // We'll use a simple approach: get user first if exists, then check
    let user = users::get_by_email(pool, org_id, email).await?;

    if let Some(ref u) = user {
        let failed_count =
            auth_events::get_failed_attempts_count_by_user(pool, &u.user_id, rate_limit_window_ago)
                .await
                .unwrap_or(0);

        if failed_count >= rate_limit_max_attempts {
            tracing::warn!(
                "User account locked due to excessive failed attempts: email_hash={}",
                hash_for_correlation(email, hash_secret)
            );
            record_rate_limit_decision("rejected");
            return Err(AcError::TooManyRequests {
                retry_after_seconds: rate_limit_window_minutes * 60,
                message: "Too many failed login attempts. Please try again later.".to_string(),
            });
        }
        record_rate_limit_decision("allowed");
    }

    // Always run bcrypt, against a dummy hash at the configured cost when the
    // user doesn't exist, so response time doesn't reveal existence.
    let is_valid = crypto::verify_secret_or_dummy(
        password,
        user.as_ref().map(|u| u.password_hash.as_str()),
        bcrypt_cost,
    )?;

    // Now check if user existed and credentials were valid
    let user = user.ok_or(AcError::InvalidCredentials)?;

    if !user.is_active {
        // Log failed attempt
        log_user_auth_event(
            pool,
            &user.user_id,
            false,
            Some("User account is inactive"),
            ip_address,
            user_agent,
        )
        .await;
        return Err(AcError::InvalidCredentials);
    }

    if !is_valid {
        // Log failed attempt
        log_user_auth_event(
            pool,
            &user.user_id,
            false,
            Some("Invalid password"),
            ip_address,
            user_agent,
        )
        .await;
        return Err(AcError::InvalidCredentials);
    }

    // Get user roles
    let roles = users::get_user_roles(pool, user.user_id).await?;

    // Load active signing key
    let signing_key = signing_keys::get_active_key(pool)
        .await?
        .ok_or_else(|| AcError::Crypto("No active signing key available".to_string()))?;

    // Decrypt private key
    let encrypted_key = EncryptedKey {
        encrypted_data: SecretBox::new(Box::new(signing_key.private_key_encrypted)),
        nonce: signing_key.encryption_nonce,
        tag: signing_key.encryption_tag,
    };

    let private_key_pkcs8 = crypto::decrypt_private_key(&encrypted_key, master_key)?;

    // Generate user JWT claims per ADR-0020
    let now = Utc::now().timestamp();
    let jti = Uuid::new_v4().to_string();
    let claims = UserClaims {
        sub: user.user_id.to_string(),
        org_id: user.org_id.to_string(),
        email: user.email.clone(),
        roles,
        iat: now,
        exp: now + TOKEN_EXPIRY_SECONDS_I64,
        jti,
    };

    // Sign JWT with user claims
    let token = crypto::sign_user_jwt(&claims, &private_key_pkcs8, &signing_key.key_id)?;

    // Log successful login
    log_user_auth_event(pool, &user.user_id, true, None, ip_address, user_agent).await;

    // Update last_login_at
    if let Err(e) = users::update_last_login(pool, user.user_id).await {
        tracing::warn!("Failed to update last login timestamp: {}", e);
    }

    Ok(UserTokenResponse {
        access_token: token,
        token_type: "Bearer".to_string(),
        expires_in: TOKEN_EXPIRY_SECONDS,
    })
}

/// Log a user authentication event.
async fn log_user_auth_event(
    pool: &PgPool,
    user_id: &Uuid,
    success: bool,
    failure_reason: Option<&str>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) {
    let event_type = if success {
        AuthEventType::UserLogin
    } else {
        AuthEventType::UserLoginFailed
    };

    if let Err(e) = auth_events::log_event(
        pool,
        event_type.as_str(),
        Some(*user_id),
        None,
        success,
        failure_reason,
        ip_address,
        user_agent,
        None,
    )
    .await
    {
        tracing::warn!("Failed to log user auth event: {}", e);
        record_audit_log_failure(event_type, "db_write_failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto;
    use crate::repositories::service_credentials;
    use crate::services::key_management_service;
    use common::observability::testing::MetricAssertion;

    /// P0-1 (CG-1): Test timing attack prevention - invalid client_id
    ///
    /// An unknown client_id must cost the same bcrypt work as a known one, or
    /// response time reveals which client_ids exist. bcrypt verify time is set by
    /// the cost in the hash alone, so this reduces to two exact facts: each path
    /// runs one verify and no hash (asserted here), and the not-found path's dummy
    /// hash carries the configured cost (`crypto::tests::test_dummy_hash_carries_
    /// requested_cost_for_every_valid_cost`). This replaces a wall-clock comparison
    /// that flaked under CI CPU contention.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_timing_attack_prevention_invalid_client_id(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_hash =
            crypto::hash_client_secret("valid-secret-12345", RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "valid-client",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;
        // Fill the dummy-hash cache now, as main.rs does at startup, so its
        // one-time hash isn't counted against the not-found path.
        crypto::dummy_hash(RECOMMENDED_MIN_BCRYPT_COST)?;

        for client_id in ["valid-client", "nonexistent-client"] {
            let snap = MetricAssertion::snapshot();
            let result = issue_service_token(
                &pool,
                &master_key,
                &master_key,
                client_id,
                "wrong-password",
                "client_credentials",
                None,
                None,
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;

            assert!(
                matches!(result, Err(AcError::InvalidCredentials)),
                "{client_id}: expected InvalidCredentials, got {result:?}"
            );
            snap.histogram("ac_bcrypt_duration_seconds")
                .with_labels(&[("operation", "verify")])
                .assert_observation_count(1);
            snap.histogram("ac_bcrypt_duration_seconds")
                .with_labels(&[("operation", "hash")])
                .assert_unobserved();
        }

        Ok(())
    }

    /// P0-1 (CG-1): Test timing attack prevention - consistent error messages
    ///
    /// Verifies that the same error is returned for invalid client_id and invalid secret
    /// to prevent username enumeration.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_timing_attack_prevention_consistent_errors(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create valid credential
        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "valid-client",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;

        // Test invalid client_id
        let invalid_client_result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "nonexistent-client",
            "some-password",
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Test valid client_id with wrong password
        let wrong_password_result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "valid-client",
            "wrong-password",
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Both should return the same error type (InvalidCredentials)
        assert!(matches!(
            invalid_client_result,
            Err(AcError::InvalidCredentials)
        ));
        assert!(matches!(
            wrong_password_result,
            Err(AcError::InvalidCredentials)
        ));

        Ok(())
    }

    /// P0-2 (CG-2): Test rate limiting - basic lockout after 5 failed attempts
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_rate_limiting_basic_lockout(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        let _credential = service_credentials::create_service_credential(
            &pool,
            "test-client",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;

        // Attempt RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS failed logins
        for _ in 0..RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS {
            let _ = issue_service_token(
                &pool,
                &master_key,
                &master_key,
                "test-client",
                "wrong-password",
                "client_credentials",
                None,
                Some("192.168.1.1"),
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;
        }

        // 6th attempt should be rate limited
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "test-client",
            "wrong-password",
            "client_credentials",
            None,
            Some("192.168.1.1"),
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(matches!(result, Err(AcError::RateLimitExceeded)));

        // Even with correct password, should still be locked
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "test-client",
            valid_secret,
            "client_credentials",
            None,
            Some("192.168.1.1"),
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(matches!(result, Err(AcError::RateLimitExceeded)));

        Ok(())
    }

    /// P0-2 (CG-2): Test rate limiting - window expiration
    ///
    /// Verifies that failed attempts outside the 15-minute window don't count
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_rate_limiting_window_expiration(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "test-client-window",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;

        // Note: This test simulates the window but doesn't actually wait 15 minutes.
        // In a real scenario, old events would be outside the window.
        // For this test, we just verify the logic doesn't lock out with < 5 recent failures.

        // Make 3 failed attempts
        for _ in 0..3 {
            let _ = issue_service_token(
                &pool,
                &master_key,
                &master_key,
                "test-client-window",
                "wrong-password",
                "client_credentials",
                None,
                Some("192.168.1.2"),
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;
        }

        // Should NOT be locked (only 3 failures)
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "test-client-window",
            "wrong-password",
            "client_credentials",
            None,
            Some("192.168.1.2"),
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Should get InvalidCredentials, not RateLimitExceeded
        assert!(matches!(result, Err(AcError::InvalidCredentials)));

        Ok(())
    }

    /// P0-4 (CG-6): Test scope escalation prevention - reject unauthorized scopes
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_scope_escalation_prevention(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        // Create credential with limited scopes
        service_credentials::create_service_credential(
            &pool,
            "limited-client",
            &valid_hash,
            "media-handler",
            None,
            &["scope-a".to_string(), "scope-b".to_string()],
            false,
        )
        .await?;

        // Attempt to request unauthorized scope
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "limited-client",
            valid_secret,
            "client_credentials",
            Some(vec![
                "scope-a".to_string(),
                "invalid-scope".to_string(), // Unauthorized!
            ]),
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(matches!(result, Err(AcError::InsufficientScope { .. })));

        Ok(())
    }

    /// P0-4 (CG-6): Test scope validation - subset of allowed scopes works
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_scope_validation_subset_allowed(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "multi-scope-client",
            &valid_hash,
            "global-controller",
            None,
            &[
                "scope-a".to_string(),
                "scope-b".to_string(),
                "scope-c".to_string(),
            ],
            false,
        )
        .await?;

        // Request subset of scopes (should succeed)
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "multi-scope-client",
            valid_secret,
            "client_credentials",
            Some(vec!["scope-b".to_string()]),
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        assert_eq!(result.scope, "scope-b");
        assert_eq!(result.token_type, "Bearer");

        Ok(())
    }

    /// P0-3 (CG-5): Test authentication bypass - inactive credentials rejected
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_authentication_bypass_inactive_credential(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        let credential = service_credentials::create_service_credential(
            &pool,
            "deactivated-client",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;

        // Deactivate the credential
        service_credentials::deactivate(&pool, credential.credential_id).await?;

        // Attempt to authenticate with valid password but inactive credential
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "deactivated-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(matches!(result, Err(AcError::InvalidCredentials)));

        Ok(())
    }

    /// P0-3 (CG-5): Test authentication bypass - invalid grant type rejected
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_authentication_bypass_invalid_grant_type(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "test-grant-client",
            &valid_hash,
            "global-controller",
            None,
            &["test:scope".to_string()],
            false,
        )
        .await?;

        // Attempt with invalid grant_type
        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "test-grant-client",
            valid_secret,
            "password", // Wrong grant type
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(matches!(result, Err(AcError::InvalidCredentials)));

        Ok(())
    }

    /// P0: Test successful token issuance with all parameters
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_successful_token_issuance(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "success-client",
            &valid_hash,
            "global-controller",
            Some("us-west-2"),
            &["scope-a".to_string(), "scope-b".to_string()],
            false,
        )
        .await?;

        let result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "success-client",
            valid_secret,
            "client_credentials",
            None,
            Some("192.168.1.100"),
            Some("TestAgent/1.0"),
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        assert_eq!(result.token_type, "Bearer");
        assert_eq!(result.expires_in, TOKEN_EXPIRY_SECONDS);
        assert!(result.scope.contains("scope-a"));
        assert!(result.scope.contains("scope-b"));
        assert!(!result.access_token.is_empty());

        // Verify JWT structure using test utilities
        use ac_test_utils::assertions::TokenAssertions;
        result
            .access_token
            .assert_valid_jwt()
            .assert_has_scope("scope-a")
            .assert_has_scope("scope-b");

        Ok(())
    }

    // ============================================================================
    // P1 Security Tests - JWT Validation & Manipulation
    // ============================================================================

    /// P1-1: Test JWT payload tampering detection
    ///
    /// Verifies that modifying JWT claims (sub, scope, etc.) is detected
    /// and rejected even if the signature appears valid.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_payload_tampering_rejected(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "tamper-client",
            &valid_hash,
            "media-handler",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "tamper-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Tamper with the payload by changing scope claim
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT should have 3 parts");

        // Decode the payload
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(parts[1])
            .expect("Failed to decode payload");
        let mut payload: serde_json::Value =
            serde_json::from_slice(&payload_bytes).expect("Failed to parse payload JSON");

        // Tamper: escalate scope to admin
        payload["scope"] = serde_json::Value::String("admin:all meeting:delete".to_string());

        // Re-encode the tampered payload
        let tampered_payload = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).expect("Failed to serialize payload"));

        // Reconstruct JWT with tampered payload (signature will be invalid)
        let tampered_token = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);

        // Attempt to verify the tampered token
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &tampered_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected due to signature mismatch
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "Tampered JWT should be rejected"
        );

        Ok(())
    }

    /// P1-1: Test JWT signed with wrong key is rejected
    ///
    /// Verifies that a valid JWT signed with a different key is rejected.
    /// This is critical - if signature verification is broken, attackers could
    /// generate tokens with their own keys.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_wrong_signature_rejected(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the correct signing key
        let correct_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Generate a DIFFERENT keypair (attacker's key)
        let (wrong_public_key, wrong_private_key) = crypto::generate_signing_key()?;

        // Create valid claims
        let claims = crypto::Claims {
            sub: "test-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Sign with the WRONG key (attacker's key)
        let token_wrong_key = crypto::sign_jwt(&claims, &wrong_private_key, "attacker-key-01")?;

        // Try to verify with the CORRECT public key
        let result = crypto::verify_jwt(
            &token_wrong_key,
            &correct_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected - signature won't match
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT signed with wrong key should be rejected"
        );

        // Also verify that verifying with the wrong public key would succeed
        // (to prove the token itself is valid, just not for our system)
        let verify_with_wrong_key = crypto::verify_jwt(
            &token_wrong_key,
            &wrong_public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            verify_with_wrong_key.is_ok(),
            "Token should be valid for the key it was signed with"
        );

        Ok(())
    }

    /// P1-1: Test JWT signature stripping attack
    ///
    /// Verifies that removing the signature component is detected and rejected.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_signature_stripped_rejected(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "sig-strip-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "sig-strip-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Strip signature (remove third component)
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        let stripped_token = format!("{}.{}", parts[0], parts[1]);

        // Attempt to verify the stripped token
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &stripped_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected - invalid JWT format
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT without signature should be rejected"
        );

        Ok(())
    }

    /// P1-1: Test JWT algorithm confusion prevention
    ///
    /// Verifies that changing the algorithm in the header (e.g., EdDSA -> HS256)
    /// is rejected even if the signature appears valid.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_algorithm_confusion_rejected(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "alg-conf-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token with EdDSA
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "alg-conf-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Attempt to change algorithm to HS256
        let parts: Vec<&str> = token_response.access_token.split('.').collect();

        // Decode the header
        let header_bytes = URL_SAFE_NO_PAD
            .decode(parts[0])
            .expect("Failed to decode header");
        let mut header: serde_json::Value =
            serde_json::from_slice(&header_bytes).expect("Failed to parse header JSON");

        // Tamper: change algorithm from EdDSA to HS256
        header["alg"] = serde_json::Value::String("HS256".to_string());

        // Re-encode the tampered header
        let tampered_header = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).expect("Failed to serialize header"));

        // Reconstruct JWT with tampered header
        let tampered_token = format!("{}.{}.{}", tampered_header, parts[1], parts[2]);

        // Attempt to verify with EdDSA public key
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &tampered_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected due to algorithm mismatch
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with modified algorithm should be rejected"
        );

        Ok(())
    }

    /// P1-1: Test JWT "none" algorithm attack
    ///
    /// Verifies that JWTs with alg: "none" are rejected. This is a classic
    /// JWT vulnerability (CVE-2015-2951) where attackers bypass signature
    /// verification by claiming no algorithm is used.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_none_algorithm_rejected(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "none-alg-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token first
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "none-alg-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Modify the algorithm to "none"
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        let header_bytes = URL_SAFE_NO_PAD
            .decode(parts[0])
            .expect("Failed to decode header");
        let mut header: serde_json::Value =
            serde_json::from_slice(&header_bytes).expect("Failed to parse header JSON");

        // Classic attack: set alg to "none"
        header["alg"] = serde_json::Value::String("none".to_string());

        let tampered_header = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).expect("Failed to serialize header"));

        // Reconstruct JWT with "none" algorithm (no signature or empty signature)
        let none_token = format!("{}.{}.", tampered_header, parts[1]);

        // Attempt to verify
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &none_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected - "none" algorithm not allowed
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with 'none' algorithm should be rejected"
        );

        Ok(())
    }

    /// P1-1: Test expired token rejection in full validation flow
    ///
    /// Verifies that tokens with exp < current time are rejected.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_expired_token_rejected(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Manually create an expired token
        let expired_claims = crypto::Claims {
            sub: "expired-client".to_string(),
            exp: Utc::now().timestamp() - TOKEN_EXPIRY_SECONDS_I64, // Expired 1 hour ago
            iat: Utc::now().timestamp() - (TOKEN_EXPIRY_SECONDS_I64 * 2), // Issued 2 hours ago
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Sign the expired token
        let expired_token =
            crypto::sign_jwt(&expired_claims, &private_key, &signing_key_model.key_id)?;

        // Attempt to verify the expired token
        let result = crypto::verify_jwt(
            &expired_token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected due to expiration
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "Expired JWT should be rejected"
        );

        Ok(())
    }

    /// P1-SECURITY: Test JWT with far-future iat is rejected (beyond clock skew)
    ///
    /// Verifies that tokens with iat more than 5 minutes (JWT_CLOCK_SKEW_SECONDS)
    /// in the future are rejected. This prevents token pre-generation attacks
    /// and detects compromised systems with incorrect clocks.
    ///
    /// This test validates the custom iat validation implemented in crypto::verify_jwt()
    /// which supplements the jsonwebtoken library's standard validation.
    ///
    /// Security rationale:
    /// - Prevents attackers from pre-generating tokens for future use
    /// - Detects systems with severely incorrect clocks (potential compromise)
    /// - Allows reasonable clock skew (±5 minutes) for distributed systems
    ///
    /// Per NIST SP 800-63B: Clock synchronization should be maintained within
    /// reasonable bounds (typically 5 minutes) for time-based security controls.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_future_iat_beyond_clock_skew_rejected(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Create a token with future iat (issued in the future, beyond clock skew)
        let future_claims = crypto::Claims {
            sub: "future-client".to_string(),
            exp: Utc::now().timestamp() + (TOKEN_EXPIRY_SECONDS_I64 * 2), // Expires in 2 hours
            iat: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64, // Issued 1 hour from now (way beyond 5 min skew!)
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Sign the token with future iat
        let future_token =
            crypto::sign_jwt(&future_claims, &private_key, &signing_key_model.key_id)?;

        // Verify the token - should be REJECTED due to custom iat validation
        let result = crypto::verify_jwt(
            &future_token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected - iat too far in the future
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with iat 1 hour in future should be rejected (beyond clock skew tolerance)"
        );

        Ok(())
    }

    /// P1-SECURITY: Test JWT with future iat within clock skew is accepted
    ///
    /// Verifies that tokens with iat slightly in the future (2 minutes) are accepted,
    /// allowing for reasonable clock drift between distributed servers.
    ///
    /// The 5-minute clock skew tolerance (JWT_CLOCK_SKEW_SECONDS) balances security
    /// with operational reliability for systems that may have minor time synchronization
    /// differences.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_future_iat_within_clock_skew_accepted(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Create a token with iat 2 minutes in the future (within 5 min clock skew)
        let claims_within_skew = crypto::Claims {
            sub: "clock-skew-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64, // Expires in 1 hour
            iat: Utc::now().timestamp() + 120, // Issued 2 minutes from now (within tolerance)
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Sign the token
        let token = crypto::sign_jwt(&claims_within_skew, &private_key, &signing_key_model.key_id)?;

        // Verify the token - should be accepted (within clock skew)
        let result = crypto::verify_jwt(
            &token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        assert!(
            result.is_ok(),
            "JWT with iat 2 minutes in future should be accepted (within clock skew tolerance)"
        );

        let verified_claims = result.unwrap();
        assert_eq!(verified_claims.sub, "clock-skew-client");
        assert_eq!(verified_claims.scope, "valid-scope");

        Ok(())
    }

    /// P1-SECURITY: Test JWT iat at exact clock skew boundary is accepted
    ///
    /// Verifies that tokens with iat exactly at the 5-minute boundary are accepted.
    /// This is a boundary condition test to ensure the validation uses <= not <.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_iat_at_clock_skew_boundary_accepted(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Create a token with iat exactly at the clock skew boundary (5 minutes)
        // Capture `now` once to avoid timing race conditions in CI
        let now = Utc::now();
        let claims_at_boundary = crypto::Claims {
            sub: "boundary-client".to_string(),
            exp: now.timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: now.timestamp() + RECOMMENDED_JWT_CLOCK_SKEW.as_secs() as i64, // Exactly at 5 min boundary
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Sign the token
        let token = crypto::sign_jwt(&claims_at_boundary, &private_key, &signing_key_model.key_id)?;

        // Verify the token - should be accepted (exactly at boundary)
        let result = crypto::verify_jwt(
            &token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        assert!(
            result.is_ok(),
            "JWT with iat exactly at 5 minute boundary should be accepted"
        );

        let verified_claims = result.unwrap();
        assert_eq!(verified_claims.sub, "boundary-client");

        Ok(())
    }

    /// P1-SECURITY: Test JWT with a future iat beyond the clock skew boundary is rejected
    ///
    /// End-to-end WIRING check: a token whose iat is well beyond the 5-minute skew
    /// window is rejected through the full `sign_jwt` → `verify_jwt` → `validate_iat`
    /// path. It proves `verify_jwt` actually enforces the skew, NOT the exact
    /// boundary offset — the razor-strict "+300 ok / +301 rejected" boundary is pinned
    /// deterministically in `common::jwt::test_validate_iat_at_boundary_exact` via
    /// `validate_iat_at(iat, skew, now)` with an injected clock. `verify_jwt` exposes no
    /// `now` seam and reads the real wall clock, so a 1-second margin here flaked under
    /// load (elapsed test time closed the gap); a comfortable margin keeps this reliable
    /// without duplicating boundary coverage.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_iat_beyond_clock_skew_rejected(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Create a token with iat well beyond the clock skew boundary (twice the skew).
        // A comfortable margin (not +1s) so real elapsed test time cannot close the gap
        // and flip the verdict — this is a wiring check, not a razor-boundary check.
        let now = Utc::now();
        let claims_beyond_boundary = crypto::Claims {
            sub: "beyond-boundary-client".to_string(),
            exp: now.timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: now.timestamp() + RECOMMENDED_JWT_CLOCK_SKEW.as_secs() as i64 * 2, // well beyond 5 min
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Sign the token
        let token = crypto::sign_jwt(
            &claims_beyond_boundary,
            &private_key,
            &signing_key_model.key_id,
        )?;

        // Verify the token - should be rejected (beyond boundary)
        let result = crypto::verify_jwt(
            &token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with iat well beyond the 5 minute skew window should be rejected"
        );

        Ok(())
    }

    // ============================================================================
    // P1 Security Tests - JWT Header Injection
    // ============================================================================

    /// P1-SECURITY: Test JWT header typ claim tampering
    ///
    /// Verifies that tokens with various `typ` header values are handled correctly.
    /// Per RFC 7519 Section 5.1, the `typ` (type) header is OPTIONAL and is used
    /// by JWT applications to declare the media type of the complete JWT.
    ///
    /// Common values:
    /// - "JWT" (uppercase) - Traditional JWT type
    /// - "at+jwt" - RFC 9068 OAuth 2.0 Access Token type
    /// - null/missing - Valid per RFC 7519 (typ is optional)
    ///
    /// Security rationale:
    /// The `typ` header is NOT security-critical. It's a hint for parsers and
    /// is not part of the signature verification or claims validation.
    /// We verify that our implementation correctly:
    /// 1. Accepts tokens regardless of typ value (since it's optional)
    /// 2. Does not use typ for security decisions
    /// 3. Validates tokens based on signature and claims, not header metadata
    ///
    /// This test documents expected behavior and prevents regressions if
    /// we add typ validation in the future.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_header_typ_tampering(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Create standard claims
        let claims = crypto::Claims {
            sub: "typ-test-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        let encoding_key = EncodingKey::from_ed_der(&private_key);

        // Test 1: typ = "at+jwt" (RFC 9068 access token type)
        let mut header_at_jwt = Header::new(Algorithm::EdDSA);
        header_at_jwt.typ = Some("at+jwt".to_string());
        let token_at_jwt = encode(&header_at_jwt, &claims, &encoding_key)
            .expect("Failed to encode token with typ=at+jwt");

        let result = crypto::verify_jwt(
            &token_at_jwt,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            result.is_ok(),
            "JWT with typ='at+jwt' should be accepted (RFC 9068 standard)"
        );

        // Test 2: typ = "jwt" (lowercase)
        let mut header_lowercase = Header::new(Algorithm::EdDSA);
        header_lowercase.typ = Some("jwt".to_string());
        let token_lowercase = encode(&header_lowercase, &claims, &encoding_key)
            .expect("Failed to encode token with typ=jwt");

        let result = crypto::verify_jwt(
            &token_lowercase,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            result.is_ok(),
            "JWT with typ='jwt' (lowercase) should be accepted"
        );

        // Test 3: typ = "CUSTOM" (arbitrary value)
        let mut header_custom = Header::new(Algorithm::EdDSA);
        header_custom.typ = Some("CUSTOM".to_string());
        let token_custom = encode(&header_custom, &claims, &encoding_key)
            .expect("Failed to encode token with typ=CUSTOM");

        let result = crypto::verify_jwt(
            &token_custom,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            result.is_ok(),
            "JWT with typ='CUSTOM' should be accepted (typ is optional, any value allowed)"
        );

        // Test 4: typ = null/missing (manually construct header without typ)
        // The default Header::new() sets typ to Some("JWT"), so we need to manually clear it
        let mut header_no_typ = Header::new(Algorithm::EdDSA);
        header_no_typ.typ = None;
        let token_no_typ = encode(&header_no_typ, &claims, &encoding_key)
            .expect("Failed to encode token without typ");

        let result = crypto::verify_jwt(
            &token_no_typ,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            result.is_ok(),
            "JWT without typ header should be accepted (typ is optional per RFC 7519)"
        );

        // Verify the verified claims are correct regardless of typ
        let verified_claims = result.unwrap();
        assert_eq!(verified_claims.sub, "typ-test-client");
        assert_eq!(verified_claims.scope, "valid-scope");

        Ok(())
    }

    /// P1-SECURITY: Test JWT header alg mismatch is rejected
    ///
    /// Verifies that tampering with the `alg` header (e.g., changing EdDSA to HS256)
    /// is rejected. This tests defense against algorithm confusion attacks.
    ///
    /// Algorithm confusion (CVE-2015-2951, CVE-2016-5431) occurs when:
    /// 1. Attacker changes alg from asymmetric (EdDSA/RS256) to symmetric (HS256)
    /// 2. Server's public key is used as HMAC secret
    /// 3. Attacker signs token with HMAC-SHA256 using the public key
    /// 4. Server incorrectly validates with HS256 instead of EdDSA
    ///
    /// Our defense:
    /// - jsonwebtoken library enforces algorithm on decoding
    /// - crypto::verify_jwt() specifies EdDSA algorithm explicitly
    /// - Signature verification will fail if algorithm doesn't match
    ///
    /// Security impact: CRITICAL - prevents complete authentication bypass
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_header_alg_mismatch_rejected(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "alg-mismatch-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token with EdDSA
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "alg-mismatch-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Tamper with the algorithm header: EdDSA -> HS256
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT should have 3 parts");

        // Decode the header
        let header_bytes = URL_SAFE_NO_PAD
            .decode(parts[0])
            .expect("Failed to decode header");
        let mut header: serde_json::Value =
            serde_json::from_slice(&header_bytes).expect("Failed to parse header JSON");

        // Verify original algorithm is EdDSA
        assert_eq!(
            header["alg"].as_str().unwrap(),
            "EdDSA",
            "Original token should use EdDSA algorithm"
        );

        // Tamper: change algorithm from EdDSA to HS256
        header["alg"] = serde_json::Value::String("HS256".to_string());

        // Re-encode the tampered header
        let tampered_header = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).expect("Failed to serialize header"));

        // Reconstruct JWT with tampered header (same payload and signature)
        let tampered_token = format!("{}.{}.{}", tampered_header, parts[1], parts[2]);

        // Attempt to verify with EdDSA public key
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &tampered_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected - algorithm mismatch
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with tampered algorithm header (EdDSA->HS256) should be rejected"
        );

        // Also test other algorithm confusions
        header["alg"] = serde_json::Value::String("RS256".to_string());
        let tampered_header_rs256 = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).expect("Failed to serialize header"));
        let tampered_token_rs256 = format!("{}.{}.{}", tampered_header_rs256, parts[1], parts[2]);

        let result = crypto::verify_jwt(
            &tampered_token_rs256,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with tampered algorithm header (EdDSA->RS256) should be rejected"
        );

        Ok(())
    }

    /// P1-SECURITY: Test JWT header kid injection
    ///
    /// Verifies that a token with a manipulated `kid` (key ID) header pointing to
    /// an "attacker-controlled" key ID is still validated against our actual public key,
    /// not some attacker's key.
    ///
    /// The `kid` (Key ID) header parameter (RFC 7515 Section 4.1.4) is a hint
    /// indicating which key was used to sign the JWT. It's commonly used in:
    /// - Multi-key environments (key rotation)
    /// - JWKS (JSON Web Key Set) endpoints
    ///
    /// Attack scenario:
    /// 1. Attacker generates their own keypair
    /// 2. Attacker creates JWT with kid="attacker-key-123"
    /// 3. Attacker signs JWT with their private key
    /// 4. Vulnerable server fetches key from JWKS using kid
    /// 5. Server validates with attacker's public key -> success!
    ///
    /// Our defense:
    /// - We do NOT use kid to fetch keys dynamically
    /// - crypto::verify_jwt() requires explicit public_key parameter
    /// - Verification always uses our trusted signing key, ignoring kid
    /// - kid is informational only, not used for security decisions
    ///
    /// Security impact: CRITICAL - prevents authentication bypass via key substitution
    ///
    /// Note: When we implement key rotation with get_by_key_id(), we must ensure:
    /// - Only keys from our database are trusted
    /// - kid cannot reference external/attacker-controlled keys
    /// - Whitelist approach: validate kid against known key IDs before lookup
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_header_kid_injection(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use chrono::Utc;
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get our legitimate signing key
        let legitimate_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Generate attacker's keypair
        let (attacker_public_key, attacker_private_key) = crypto::generate_signing_key()?;

        // Create claims
        let claims = crypto::Claims {
            sub: "kid-injection-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "admin:all meeting:delete".to_string(), // Escalated privileges!
            service_type: Some("global-controller".to_string()),
        };

        // Create header with attacker's kid
        let mut attacker_header = Header::new(Algorithm::EdDSA);
        attacker_header.kid = Some("attacker-controlled-key-12345".to_string());

        // Sign with attacker's private key
        let attacker_encoding_key = EncodingKey::from_ed_der(&attacker_private_key);
        let attacker_token = encode(&attacker_header, &claims, &attacker_encoding_key)
            .expect("Failed to encode attacker token");

        // Attempt to verify with OUR legitimate public key (not attacker's)
        // This simulates the secure behavior: we ignore kid and use our trusted key
        let result = crypto::verify_jwt(
            &attacker_token,
            &legitimate_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be REJECTED - signature won't match our public key
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT signed with attacker's key should be rejected even with spoofed kid header"
        );

        // Verify that the token WOULD be valid if verified with attacker's key
        // (to prove the token itself is well-formed, just signed by wrong key)
        let attacker_verification = crypto::verify_jwt(
            &attacker_token,
            &attacker_public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            attacker_verification.is_ok(),
            "Token should be valid when verified with the key it was signed with (attacker's key)"
        );

        // Test 2: Legitimate token with manipulated kid header
        // Issue a real token
        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "kid-test-client",
            &valid_hash,
            "media-handler",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "kid-test-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Manually add/modify kid header
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        let header_bytes = URL_SAFE_NO_PAD
            .decode(parts[0])
            .expect("Failed to decode header");
        let mut header: serde_json::Value =
            serde_json::from_slice(&header_bytes).expect("Failed to parse header JSON");

        // Inject malicious kid
        header["kid"] = serde_json::Value::String("../../../etc/passwd".to_string());

        let tampered_header = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).expect("Failed to serialize header"));
        let tampered_token = format!("{}.{}.{}", tampered_header, parts[1], parts[2]);

        // Verify still succeeds because kid is ignored (only signature matters)
        let result = crypto::verify_jwt(
            &tampered_token,
            &legitimate_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Token should be REJECTED because changing the header invalidates the signature
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with tampered kid header should be rejected due to signature mismatch"
        );

        Ok(())
    }

    /// P1-2: Test JWT claims injection - extra claims
    ///
    /// Verifies that extra claims in the JWT are safely ignored during deserialization.
    /// This tests that serde correctly handles unknown fields when deserializing into
    /// the Claims struct, which is critical for forward compatibility.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_extra_claims_ignored_safely(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Create a custom struct with EXTRA fields beyond what Claims has
        #[derive(serde::Serialize)]
        struct ClaimsWithExtra {
            sub: String,
            exp: i64,
            iat: i64,
            scope: String,
            service_type: Option<String>,
            // Extra fields that Claims doesn't have
            admin: bool,
            roles: Vec<String>,
            custom_field: String,
        }

        let claims_with_extra = ClaimsWithExtra {
            sub: "extra-claims-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
            admin: true,                                // Extra field
            roles: vec!["superuser".to_string()],       // Extra field
            custom_field: "malicious_data".to_string(), // Extra field
        };

        // Sign the token WITH extra fields
        let encoding_key = EncodingKey::from_ed_der(&private_key);
        let header = Header::new(Algorithm::EdDSA);
        let token_with_extra = encode(&header, &claims_with_extra, &encoding_key)
            .expect("Failed to encode token with extra claims");

        // Verify it deserializes into Claims struct (should ignore extra fields)
        let verified = crypto::verify_jwt(
            &token_with_extra,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        )?;

        // Should successfully parse the standard fields
        assert_eq!(verified.sub, "extra-claims-client");
        assert_eq!(verified.scope, "valid-scope");
        assert_eq!(verified.service_type, Some("global-controller".to_string()));

        // Extra fields (admin, roles, custom_field) are silently ignored
        // This is the expected behavior for forward compatibility

        Ok(())
    }

    /// P1-2: Test JWT missing required claims
    ///
    /// Verifies that JWTs missing required claims (sub, exp, iat, scope) are rejected.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_missing_required_claims_rejected(pool: PgPool) -> Result<(), AcError> {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Create a JWT with missing 'scope' claim
        #[derive(serde::Serialize)]
        struct IncompleteClaims {
            sub: String,
            exp: i64,
            iat: i64,
            // Missing 'scope' field!
        }

        let incomplete_claims = IncompleteClaims {
            sub: "incomplete-client".to_string(),
            exp: chrono::Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: chrono::Utc::now().timestamp(),
        };

        let encoding_key = EncodingKey::from_ed_der(&private_key);
        let header = Header::new(Algorithm::EdDSA);
        let incomplete_token = encode(&header, &incomplete_claims, &encoding_key)
            .expect("Failed to encode incomplete token");

        // Attempt to verify - should fail during deserialization
        let result = crypto::verify_jwt(
            &incomplete_token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT missing required claims should be rejected"
        );

        Ok(())
    }

    /// P1-2: Test JWT sub claim tampering
    ///
    /// Verifies that changing the subject claim is detected by signature verification.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_sub_claim_tampering_rejected(pool: PgPool) -> Result<(), AcError> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;

        service_credentials::create_service_credential(
            &pool,
            "sub-tamper-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Issue a valid token
        let token_response = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "sub-tamper-client",
            valid_secret,
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Tamper with the sub claim
        let parts: Vec<&str> = token_response.access_token.split('.').collect();
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(parts[1])
            .expect("Failed to decode payload");
        let mut payload: serde_json::Value =
            serde_json::from_slice(&payload_bytes).expect("Failed to parse payload JSON");

        // Change sub to impersonate another client
        payload["sub"] = serde_json::Value::String("admin-client".to_string());

        let tampered_payload = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&payload).expect("Failed to serialize payload"));
        let tampered_token = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);

        // Attempt to verify
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");
        let result = crypto::verify_jwt(
            &tampered_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected due to signature mismatch
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "JWT with tampered sub claim should be rejected"
        );

        Ok(())
    }

    // ============================================================================
    // P1 Security Tests - JWT Size Limit (DoS Prevention)
    // ============================================================================

    /// P1-SECURITY: Test JWT size limit enforcement
    ///
    /// Verifies that oversized JWTs are rejected before any parsing or signature
    /// verification to prevent Denial-of-Service (DoS) attacks via resource exhaustion.
    ///
    /// Attack scenario:
    /// - Attacker sends extremely large JWT (e.g., 10MB) to /token/verify endpoint
    /// - Without size limit: System allocates large buffers, wastes CPU on base64 decode
    ///   and signature verification, potentially exhausting memory/CPU resources
    /// - With size limit: Token rejected immediately with minimal resource usage
    ///
    /// Defense-in-depth rationale:
    /// - Size check happens BEFORE base64 decode (prevents allocation attacks)
    /// - Size check happens BEFORE signature verification (prevents CPU exhaustion)
    /// - 4KB limit is generous (typical JWTs are 200-500 bytes) but prevents abuse
    ///
    /// Security impact: HIGH - prevents resource exhaustion DoS attacks
    ///
    /// Per OWASP API Security Top 10 - API4:2023 (Unrestricted Resource Consumption)
    /// Per CWE-400 (Uncontrolled Resource Consumption)
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_jwt_oversized_token_rejected(pool: PgPool) -> Result<(), AcError> {
        use chrono::Utc;
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Get the signing key
        let signing_key_model = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key found");

        // Decrypt the private key
        let encrypted_key = crypto::EncryptedKey {
            encrypted_data: common::secret::SecretBox::new(Box::new(
                signing_key_model.private_key_encrypted.clone(),
            )),
            nonce: signing_key_model.encryption_nonce.clone(),
            tag: signing_key_model.encryption_tag.clone(),
        };
        let private_key = crypto::decrypt_private_key(&encrypted_key, &master_key)?;

        // Create a JWT with an EXTREMELY large payload (10KB of extra claims data)
        // This simulates an attacker trying to cause resource exhaustion
        #[derive(serde::Serialize)]
        struct OversizedClaims {
            sub: String,
            exp: i64,
            iat: i64,
            scope: String,
            service_type: Option<String>,
            // Add a massive payload to exceed 4KB limit
            bloat: String,
        }

        // Create 10KB of junk data (far exceeding the 4KB limit)
        // This will cause the final JWT to be much larger than MAX_JWT_SIZE_BYTES
        let bloat_data = "A".repeat(10_000);

        let oversized_claims = OversizedClaims {
            sub: "oversized-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
            bloat: bloat_data,
        };

        // Sign the oversized token (this will succeed, signature is valid)
        let encoding_key = EncodingKey::from_ed_der(&private_key);
        let header = Header::new(Algorithm::EdDSA);
        let oversized_token = encode(&header, &oversized_claims, &encoding_key)
            .expect("Failed to encode oversized token");

        // Verify the token is indeed oversized (should be > 4KB)
        assert!(
            oversized_token.len() > 4096,
            "Test token must exceed 4KB limit for this test to be valid. Got {} bytes",
            oversized_token.len()
        );

        tracing::info!(
            "Test generated oversized JWT: {} bytes (limit: 4096 bytes)",
            oversized_token.len()
        );

        // Attempt to verify the oversized token
        // Should be rejected BEFORE signature verification (efficiency)
        let result = crypto::verify_jwt(
            &oversized_token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );

        // Should be rejected due to size limit
        assert!(
            matches!(result, Err(AcError::InvalidToken(_))),
            "Oversized JWT should be rejected to prevent DoS attacks"
        );

        // Verify that a normal-sized token still works (regression test)
        let normal_claims = crypto::Claims {
            sub: "normal-client".to_string(),
            exp: Utc::now().timestamp() + TOKEN_EXPIRY_SECONDS_I64,
            iat: Utc::now().timestamp(),
            scope: "valid-scope".to_string(),
            service_type: Some("global-controller".to_string()),
        };

        let normal_token =
            crypto::sign_jwt(&normal_claims, &private_key, &signing_key_model.key_id)?;

        // Verify the normal token is under the size limit
        assert!(
            normal_token.len() <= 4096,
            "Normal token should be under 4KB. Got {} bytes",
            normal_token.len()
        );

        // Normal token should verify successfully
        let result = crypto::verify_jwt(
            &normal_token,
            &signing_key_model.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        );
        assert!(
            result.is_ok(),
            "Normal-sized JWT should still be accepted (regression check)"
        );

        let verified = result.unwrap();
        assert_eq!(verified.sub, "normal-client");
        assert_eq!(verified.scope, "valid-scope");

        Ok(())
    }

    // NOTE: JWT size limit boundary testing (4095, 4096, 4097 bytes) is complex
    // because base64 encoding affects final size unpredictably. The unit tests
    // in crypto::tests::test_jwt_size_limit_enforcement and
    // crypto::tests::test_jwt_size_limit_allows_normal_tokens provide adequate
    // coverage for the size limit logic. The integration test above
    // (test_jwt_oversized_token_rejected) validates the full flow with a 10KB token.

    // ============================================================================
    // P1 Security Tests - Key Rotation & Lifecycle
    // ============================================================================
    //
    // TODO(security): Add key rotation tests when supporting repository methods exist:
    // - signing_keys::get_by_key_id() - Retrieve specific key by ID
    // - signing_keys::list_all_keys() - List all keys (active and inactive)
    //
    // Required tests:
    // 1. test_jwt_signed_with_deactivated_key_rejected - Verify old keys don't work after rotation
    // 2. test_key_rotation_lifecycle - Verify only one key active at a time

    // ============================================================================
    // P1 Security Tests - Error Message Information Leakage Prevention
    // ============================================================================

    /// P1-SECURITY: Test that error messages don't leak sensitive information
    ///
    /// Verifies that error messages don't reveal:
    /// - Whether a client_id exists in the database (username enumeration)
    /// - Database implementation details
    /// - Stack traces or internal paths
    /// - Specific authentication failure reasons (password vs client_id)
    ///
    /// Per OWASP A05:2021 (Security Misconfiguration), CWE-209 (Information Exposure)
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_error_messages_no_info_leakage(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create a valid credential
        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "existing-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Test various failure scenarios
        let scenarios = vec![
            (
                "nonexistent-client",
                "any-password",
                "nonexistent client_id should not be revealed",
            ),
            (
                "existing-client",
                "wrong-password",
                "invalid password should not be revealed",
            ),
        ];

        for (client_id, password, expectation) in scenarios {
            let result = issue_service_token(
                &pool,
                &master_key,
                &master_key,
                client_id,
                password,
                "client_credentials",
                None,
                None,
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;

            // Both scenarios should return InvalidCredentials
            assert!(
                matches!(result, Err(AcError::InvalidCredentials)),
                "Expected InvalidCredentials for: {}",
                expectation
            );

            if let Err(e) = result {
                let error_msg = e.to_string();

                // Error message should NOT contain sensitive information
                assert!(
                    !error_msg.to_lowercase().contains("not found"),
                    "Error should not reveal 'not found': {}",
                    expectation
                );
                assert!(
                    !error_msg.to_lowercase().contains("password"),
                    "Error should not reveal 'password': {}",
                    expectation
                );
                assert!(
                    !error_msg.to_lowercase().contains("database"),
                    "Error should not reveal 'database': {}",
                    expectation
                );
                assert!(
                    !error_msg.to_lowercase().contains("sql"),
                    "Error should not reveal 'sql': {}",
                    expectation
                );
                assert!(
                    !error_msg.contains("client_id"),
                    "Error should not reveal 'client_id': {}",
                    expectation
                );
                // Allow "credentials" (plural, generic) but not "credential_id" or specific details
                assert!(
                    !error_msg.contains("credential_id")
                        && !error_msg.contains("service_credential"),
                    "Error should not reveal specific credential details: {}",
                    expectation
                );
                assert!(
                    !error_msg.contains("/home/") && !error_msg.contains("C:\\"),
                    "Error should not reveal file paths: {}",
                    expectation
                );

                // Error message should be generic
                assert!(
                    error_msg.contains("Invalid") || error_msg.contains("invalid"),
                    "Error message should be generic: {}",
                    error_msg
                );
            }
        }

        Ok(())
    }

    /// P1-SECURITY: Test error message consistency for timing attack prevention
    ///
    /// Ensures that different failure types return the same error type and similar messages
    /// to prevent information leakage via error message differences.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_error_message_consistency(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let valid_secret = "valid-secret-12345";
        let valid_hash = crypto::hash_client_secret(valid_secret, RECOMMENDED_MIN_BCRYPT_COST)?;
        service_credentials::create_service_credential(
            &pool,
            "valid-client",
            &valid_hash,
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Both scenarios should return the same error type
        let invalid_client_result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "nonexistent-client",
            "any-password",
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        let invalid_password_result = issue_service_token(
            &pool,
            &master_key,
            &master_key,
            "valid-client",
            "wrong-password",
            "client_credentials",
            None,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Both should return InvalidCredentials
        assert!(matches!(
            invalid_client_result,
            Err(AcError::InvalidCredentials)
        ));
        assert!(matches!(
            invalid_password_result,
            Err(AcError::InvalidCredentials)
        ));

        // Error messages should be similar in content and length
        let err1 = invalid_client_result.unwrap_err().to_string();
        let err2 = invalid_password_result.unwrap_err().to_string();

        // Messages should have similar length (within 50%) to prevent information leakage
        let length_ratio = if err1.len() > err2.len() {
            err1.len() as f64 / err2.len() as f64
        } else {
            err2.len() as f64 / err1.len() as f64
        };

        assert!(
            length_ratio < 1.5,
            "Error message lengths should be similar: {} chars vs {} chars",
            err1.len(),
            err2.len()
        );

        Ok(())
    }

    // ============================================================================
    // User Token Tests (ADR-0020)
    // ============================================================================

    /// Helper to create a test organization
    async fn create_test_org(pool: &PgPool, subdomain: &str) -> uuid::Uuid {
        let org: (uuid::Uuid,) = sqlx::query_as(
            r#"
            INSERT INTO organizations (subdomain, display_name)
            VALUES ($1, $2)
            RETURNING org_id
            "#,
        )
        .bind(subdomain)
        .bind(format!("{} Org", subdomain))
        .fetch_one(pool)
        .await
        .expect("Should create organization");

        org.0
    }

    /// Helper to create a test user
    async fn create_test_user(
        pool: &PgPool,
        org_id: uuid::Uuid,
        email: &str,
        password: &str,
    ) -> uuid::Uuid {
        let password_hash = crypto::hash_client_secret(password, RECOMMENDED_MIN_BCRYPT_COST)
            .expect("Should hash password");

        let user = crate::repositories::users::create_user(
            pool,
            org_id,
            email,
            &password_hash,
            "Test User",
        )
        .await
        .expect("Should create user");

        // Add default role
        crate::repositories::users::add_user_role(pool, user.user_id, "user")
            .await
            .expect("Should add role");

        user.user_id
    }

    /// Test issue_user_token happy path: valid credentials return JWT with correct UserClaims
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_happy_path(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "happy-test").await;
        let password = "secure-password-123";
        let email = "user@example.com";
        let _user_id = create_test_user(&pool, org_id, email, password).await;

        // Issue token
        let result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            password,
            Some("192.168.1.1"),
            Some("TestAgent/1.0"),
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Verify response structure
        assert_eq!(result.token_type, "Bearer");
        assert_eq!(result.expires_in, TOKEN_EXPIRY_SECONDS);
        assert!(!result.access_token.is_empty());

        // Verify JWT structure and claims
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key");
        let claims = crypto::verify_user_jwt(
            &result.access_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        )?;

        assert_eq!(claims.org_id, org_id.to_string());
        assert_eq!(claims.email, email);
        assert!(claims.roles.contains(&"user".to_string()));
        assert!(!claims.jti.is_empty());

        Ok(())
    }

    /// Test issue_user_token: invalid password returns same error as non-existent user (no enumeration)
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_no_enumeration(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "enum-test").await;
        let password = "secure-password-123";
        let email = "existing@example.com";
        let _user_id = create_test_user(&pool, org_id, email, password).await;

        // Test 1: Invalid password for existing user
        let invalid_password_result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            "wrong-password",
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Test 2: Non-existent user
        let nonexistent_result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            "nonexistent@example.com",
            "some-password",
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        // Both should return InvalidCredentials
        assert!(
            matches!(invalid_password_result, Err(AcError::InvalidCredentials)),
            "Invalid password should return InvalidCredentials"
        );
        assert!(
            matches!(nonexistent_result, Err(AcError::InvalidCredentials)),
            "Non-existent user should return InvalidCredentials"
        );

        Ok(())
    }

    /// Test issue_user_token: inactive user is rejected
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_inactive_user_rejected(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "inactive-test").await;
        let password = "secure-password-123";
        let email = "inactive@example.com";
        let user_id = create_test_user(&pool, org_id, email, password).await;

        // Deactivate user
        sqlx::query(
            r#"
            UPDATE users SET is_active = false WHERE user_id = $1
            "#,
        )
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("Should deactivate user");

        // Attempt to authenticate
        let result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            password,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(
            matches!(result, Err(AcError::InvalidCredentials)),
            "Inactive user should return InvalidCredentials"
        );

        Ok(())
    }

    /// Test issue_user_token: account lockout after 5 failed attempts
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_lockout_after_5_failures(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "lockout-test").await;
        let password = "secure-password-123";
        let email = "lockout@example.com";
        let _user_id = create_test_user(&pool, org_id, email, password).await;

        // Attempt RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS failed logins
        for _ in 0..RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS {
            let _ = issue_user_token(
                &pool,
                &master_key,
                &master_key,
                org_id,
                email,
                "wrong-password",
                Some("192.168.1.1"),
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;
        }

        // 6th attempt should be rate limited
        let result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            "wrong-password",
            Some("192.168.1.1"),
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(
            matches!(result, Err(AcError::TooManyRequests { .. })),
            "6th failed attempt should trigger rate limit"
        );

        // Even with correct password, should still be locked
        let result_correct = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            password,
            Some("192.168.1.1"),
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await;

        assert!(
            matches!(result_correct, Err(AcError::TooManyRequests { .. })),
            "Account should remain locked even with correct password"
        );

        Ok(())
    }

    /// Test issue_user_token: successful login updates last_login_at
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_updates_last_login(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "last-login-test").await;
        let password = "secure-password-123";
        let email = "lastlogin@example.com";
        let user_id = create_test_user(&pool, org_id, email, password).await;

        // Verify last_login_at is null initially
        let user = crate::repositories::users::get_by_id(&pool, user_id)
            .await?
            .expect("User should exist");
        assert!(
            user.last_login_at.is_none(),
            "last_login_at should be null initially"
        );

        // Issue token (successful login)
        let _result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            password,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Verify last_login_at is now set
        let user_after = crate::repositories::users::get_by_id(&pool, user_id)
            .await?
            .expect("User should exist");
        assert!(
            user_after.last_login_at.is_some(),
            "last_login_at should be set after login"
        );

        Ok(())
    }

    /// Test issue_user_token: user with multiple roles includes all roles in token
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_includes_all_roles(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        // Create org and user
        let org_id = create_test_org(&pool, "roles-test").await;
        let password = "secure-password-123";
        let email = "admin@example.com";
        let user_id = create_test_user(&pool, org_id, email, password).await;

        // Add admin role
        crate::repositories::users::add_user_role(&pool, user_id, "admin").await?;

        // Issue token
        let result = issue_user_token(
            &pool,
            &master_key,
            &master_key,
            org_id,
            email,
            password,
            None,
            None,
            RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
            RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
            RECOMMENDED_MIN_BCRYPT_COST,
        )
        .await?;

        // Verify claims include both roles
        let signing_key = signing_keys::get_active_key(&pool)
            .await?
            .expect("No active signing key");
        let claims = crypto::verify_user_jwt(
            &result.access_token,
            &signing_key.public_key,
            RECOMMENDED_JWT_CLOCK_SKEW,
        )?;

        assert!(claims.roles.contains(&"user".to_string()));
        assert!(claims.roles.contains(&"admin".to_string()));
        assert_eq!(claims.roles.len(), 2);

        Ok(())
    }

    /// Test issue_user_token: timing attack prevention with dummy hash
    ///
    /// An unknown email must cost the same bcrypt work as a known one. Same
    /// method as `test_timing_attack_prevention_invalid_client_id`: one verify and
    /// no hash on each path; dummy-hash cost is covered in `crypto::tests`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_issue_user_token_timing_attack_prevention(pool: PgPool) -> Result<(), AcError> {
        let master_key = crypto::generate_random_bytes(32)?;
        key_management_service::initialize_signing_key(&pool, &master_key, "test").await?;

        let org_id = create_test_org(&pool, "timing-test").await;
        create_test_user(&pool, org_id, "exists@example.com", "secure-password-123").await;
        // Fill the dummy-hash cache now, as main.rs does at startup.
        crypto::dummy_hash(RECOMMENDED_MIN_BCRYPT_COST)?;

        for email in ["exists@example.com", "nonexistent@example.com"] {
            let snap = MetricAssertion::snapshot();
            let result = issue_user_token(
                &pool,
                &master_key,
                &master_key,
                org_id,
                email,
                "wrong-password",
                None,
                None,
                RECOMMENDED_RATE_LIMIT_WINDOW_MINUTES,
                RECOMMENDED_RATE_LIMIT_MAX_ATTEMPTS,
                RECOMMENDED_MIN_BCRYPT_COST,
            )
            .await;

            assert!(
                matches!(result, Err(AcError::InvalidCredentials)),
                "{email}: expected InvalidCredentials, got {result:?}"
            );
            snap.histogram("ac_bcrypt_duration_seconds")
                .with_labels(&[("operation", "verify")])
                .assert_observation_count(1);
            snap.histogram("ac_bcrypt_duration_seconds")
                .with_labels(&[("operation", "hash")])
                .assert_unobserved();
        }

        Ok(())
    }
}
