use crate::errors::AcError;
use crate::models::ServiceCredential;
use crate::observability::metrics::record_db_query;
use sqlx::PgPool;
use std::time::Instant;
use uuid::Uuid;

/// Create a new service credential, ephemeral or not. `ephemeral` is fixed at
/// creation: no statement in this module updates it, which is what lets
/// [`deactivate_ephemeral`] never reach a credential a service runs on.
pub async fn create_service_credential(
    pool: &PgPool,
    client_id: &str,
    client_secret_hash: &str,
    service_type: &str,
    region: Option<&str>,
    scopes: &[String],
    ephemeral: bool,
) -> Result<ServiceCredential, AcError> {
    let credential = sqlx::query_as::<_, ServiceCredential>(
        r#"
        INSERT INTO service_credentials
            (client_id, client_secret_hash, service_type, region, scopes, ephemeral)
        VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .bind(client_id)
    .bind(client_secret_hash)
    .bind(service_type)
    .bind(region)
    .bind(scopes)
    .bind(ephemeral)
    .fetch_one(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to create service credential: {}", e)))?;

    Ok(credential)
}

/// Create a service credential unless one with this `client_id` already
/// exists. `None` when it does: the existing row is left untouched, so of
/// several concurrent callers exactly one gets `Some`.
pub async fn create_if_absent(
    pool: &PgPool,
    client_id: &str,
    client_secret_hash: &str,
    service_type: &str,
    scopes: &[String],
) -> Result<Option<ServiceCredential>, AcError> {
    sqlx::query_as::<_, ServiceCredential>(
        r#"
        INSERT INTO service_credentials (client_id, client_secret_hash, service_type, scopes)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (client_id) DO NOTHING
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .bind(client_id)
    .bind(client_secret_hash)
    .bind(service_type)
    .bind(scopes)
    .fetch_optional(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to create service credential: {}", e)))
}

/// Get service credential by client_id
pub async fn get_by_client_id(
    pool: &PgPool,
    client_id: &str,
) -> Result<Option<ServiceCredential>, AcError> {
    let start = Instant::now();
    let result = sqlx::query_as::<_, ServiceCredential>(
        r#"
        SELECT
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        FROM service_credentials
        WHERE client_id = $1
        "#,
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await;

    let status = if result.is_ok() { "success" } else { "error" };
    record_db_query("select", "service_credentials", status, start.elapsed());

    let credential = result
        .map_err(|e| AcError::Database(format!("Failed to fetch service credential: {}", e)))?;

    Ok(credential)
}

/// Create a credential for a deployed service that authenticates as a
/// Kubernetes service account (ADR-0041 §3). It has no secret. The schema
/// refuses a subject that is not a named service account, a `default` account,
/// or one another credential already names.
pub async fn create_subject_credential(
    pool: &PgPool,
    client_id: &str,
    subject: &str,
    service_type: &str,
    region: Option<&str>,
    scopes: &[String],
) -> Result<ServiceCredential, AcError> {
    sqlx::query_as::<_, ServiceCredential>(
        r#"
        INSERT INTO service_credentials (client_id, subject, service_type, region, scopes)
        VALUES ($1, $2, $3, $4, $5)
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .bind(client_id)
    .bind(subject)
    .bind(service_type)
    .bind(region)
    .bind(scopes)
    .fetch_one(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to create service credential: {}", e)))
}

/// The credential that authenticates as this service account, if any. At most
/// one exists (unique index).
pub async fn get_by_subject(
    pool: &PgPool,
    subject: &str,
) -> Result<Option<ServiceCredential>, AcError> {
    let start = Instant::now();
    let result = sqlx::query_as::<_, ServiceCredential>(
        r#"
        SELECT
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        FROM service_credentials
        WHERE subject = $1
        "#,
    )
    .bind(subject)
    .fetch_optional(pool)
    .await;

    let status = if result.is_ok() { "success" } else { "error" };
    record_db_query("select", "service_credentials", status, start.elapsed());

    result.map_err(|e| AcError::Database(format!("Failed to fetch service credential: {}", e)))
}

/// Row returned by [`update_scopes`]: the updated credential plus the scopes
/// it held immediately before this UPDATE.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScopeUpdate {
    #[sqlx(flatten)]
    pub credential: ServiceCredential,
    pub old_scopes: Vec<String>,
}

/// Update scopes for a service credential.
///
/// `old_scopes` is read from the row this statement locks (`FOR UPDATE`), not
/// from an earlier read, so concurrent updates can never record a stale
/// "before" value. `None` when the credential does not exist.
pub async fn update_scopes(
    pool: &PgPool,
    credential_id: Uuid,
    scopes: &[String],
) -> Result<Option<ScopeUpdate>, AcError> {
    sqlx::query_as::<_, ScopeUpdate>(
        r#"
        UPDATE service_credentials s
        SET scopes = $2, updated_at = NOW()
        FROM (
            SELECT credential_id, scopes AS old_scopes
            FROM service_credentials
            WHERE credential_id = $1
            FOR UPDATE
        ) o
        WHERE s.credential_id = o.credential_id
        RETURNING
            s.credential_id, s.client_id, s.client_secret_hash, s.subject, s.service_type, s.region,
            s.scopes, s.is_active, s.ephemeral, s.created_at, s.updated_at, o.old_scopes
        "#,
    )
    .bind(credential_id)
    .bind(scopes)
    .fetch_optional(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to update scopes: {}", e)))
}

/// Deactivate a service credential (revoke). Token issuance rejects inactive
/// credentials; rows are never hard-deleted because `auth_events.credential_id`
/// references them (the audit trail must survive revocation).
///
/// Conditional on `is_active`: returns `Some` only for the call that performed
/// the active→inactive transition, `None` when the credential was already
/// inactive or does not exist. The check is part of the write, so concurrent
/// callers cannot both observe the transition.
pub async fn deactivate(
    pool: &PgPool,
    credential_id: Uuid,
) -> Result<Option<ServiceCredential>, AcError> {
    sqlx::query_as::<_, ServiceCredential>(
        r#"
        UPDATE service_credentials
        SET is_active = false, updated_at = NOW()
        WHERE credential_id = $1 AND is_active = true
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .bind(credential_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to deactivate credential: {}", e)))
}

/// Deactivate EVERY active ephemeral credential, in one statement, and return
/// the rows it deactivated (oldest first). The `ephemeral = true` predicate is
/// the whole selection: a non-ephemeral credential — a deployed service's, the
/// bootstrap admin's — cannot match it. Already-inactive rows are not
/// returned, so a repeat call returns nothing.
pub async fn deactivate_ephemeral(pool: &PgPool) -> Result<Vec<ServiceCredential>, AcError> {
    let mut deactivated = sqlx::query_as::<_, ServiceCredential>(
        r#"
        UPDATE service_credentials
        SET is_active = false, updated_at = NOW()
        WHERE ephemeral = true AND is_active = true
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to deactivate ephemeral credentials: {}", e)))?;
    deactivated.sort_by_key(|c| c.created_at);
    Ok(deactivated)
}

/// Get all active service credentials by service type
pub async fn get_active_by_service_type(
    pool: &PgPool,
    service_type: &str,
) -> Result<Vec<ServiceCredential>, AcError> {
    let credentials = sqlx::query_as::<_, ServiceCredential>(
        r#"
        SELECT
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        FROM service_credentials
        WHERE service_type = $1 AND is_active = true
        ORDER BY created_at DESC
        "#,
    )
    .bind(service_type)
    .fetch_all(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to fetch credentials by type: {}", e)))?;

    Ok(credentials)
}

/// Get all service credentials (for admin listing)
pub async fn get_all(pool: &PgPool) -> Result<Vec<ServiceCredential>, AcError> {
    let credentials = sqlx::query_as::<_, ServiceCredential>(
        r#"
        SELECT
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        FROM service_credentials
        ORDER BY created_at DESC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to fetch all credentials: {}", e)))?;

    Ok(credentials)
}

/// Get service credential by credential_id
pub async fn get_by_credential_id(
    pool: &PgPool,
    credential_id: Uuid,
) -> Result<Option<ServiceCredential>, AcError> {
    let credential = sqlx::query_as::<_, ServiceCredential>(
        r#"
        SELECT
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        FROM service_credentials
        WHERE credential_id = $1
        "#,
    )
    .bind(credential_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to fetch service credential: {}", e)))?;

    Ok(credential)
}

/// Rotate client secret (update hash).
///
/// Conditional on `is_active`: an inactive (or missing) credential is not
/// updated and `None` is returned, so a secret is never stored for a
/// credential that was revoked concurrently with the rotation. Likewise for a
/// credential that authenticates as a service account (`subject`): it has no
/// secret to rotate and must never gain one.
pub async fn rotate_secret(
    pool: &PgPool,
    credential_id: Uuid,
    new_secret_hash: &str,
) -> Result<Option<ServiceCredential>, AcError> {
    sqlx::query_as::<_, ServiceCredential>(
        r#"
        UPDATE service_credentials
        SET client_secret_hash = $2, updated_at = NOW()
        WHERE credential_id = $1 AND is_active = true AND subject IS NULL
        RETURNING
            credential_id, client_id, client_secret_hash, subject, service_type, region, scopes,
            is_active, ephemeral, created_at, updated_at
        "#,
    )
    .bind(credential_id)
    .bind(new_secret_hash)
    .fetch_optional(pool)
    .await
    .map_err(|e| AcError::Database(format!("Failed to rotate secret: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_create_and_get_service_credential(pool: PgPool) -> Result<(), AcError> {
        // Create a service credential
        let scopes = vec!["scope-a".to_string(), "scope-b".to_string()];
        let credential = create_service_credential(
            &pool,
            "gc-test-client-001",
            "hashed_secret_123",
            "global-controller",
            Some("us-west-2"),
            &scopes,
            false,
        )
        .await?;

        // Verify fields
        assert_eq!(credential.client_id, "gc-test-client-001");
        assert_eq!(
            credential.client_secret_hash.as_deref(),
            Some("hashed_secret_123")
        );
        assert_eq!(credential.service_type, "global-controller");
        assert_eq!(credential.region, Some("us-west-2".to_string()));
        assert_eq!(credential.scopes, scopes);
        assert!(credential.is_active);

        // Retrieve by client_id
        let retrieved = get_by_client_id(&pool, "gc-test-client-001").await?;
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.credential_id, credential.credential_id);
        assert_eq!(retrieved.client_id, "gc-test-client-001");

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_nonexistent_credential(pool: PgPool) -> Result<(), AcError> {
        let result = get_by_client_id(&pool, "nonexistent-client").await?;
        assert!(result.is_none());
        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_update_scopes(pool: PgPool) -> Result<(), AcError> {
        // Create credential
        let initial_scopes = vec!["scope-a".to_string()];
        let credential = create_service_credential(
            &pool,
            "test-client-update",
            "hash",
            "meeting-controller",
            None,
            &initial_scopes,
            false,
        )
        .await?;

        // Update scopes
        let new_scopes = vec![
            "scope-a".to_string(),
            "scope-b".to_string(),
            "scope-c".to_string(),
        ];
        let update = update_scopes(&pool, credential.credential_id, &new_scopes)
            .await?
            .expect("existing credential must be updated");
        assert_eq!(update.old_scopes, initial_scopes);
        let updated = update.credential;

        assert_eq!(updated.scopes, new_scopes);
        assert_eq!(updated.credential_id, credential.credential_id);
        // updated_at should be more recent than created_at
        assert!(updated.updated_at >= updated.created_at);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_deactivate_credential(pool: PgPool) -> Result<(), AcError> {
        // Create active credential
        let credential = create_service_credential(
            &pool,
            "test-deactivate",
            "hash",
            "media-handler",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;
        assert!(credential.is_active);

        // Deactivate
        let deactivated = deactivate(&pool, credential.credential_id)
            .await?
            .expect("active credential must transition to inactive");
        assert!(!deactivated.is_active);
        assert_eq!(deactivated.credential_id, credential.credential_id);

        // Verify it's still in database but inactive
        let retrieved = get_by_client_id(&pool, "test-deactivate").await?;
        assert!(retrieved.is_some());
        assert!(!retrieved.unwrap().is_active);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_active_by_service_type(pool: PgPool) -> Result<(), AcError> {
        // Create multiple credentials of different types
        create_service_credential(
            &pool,
            "gc-1",
            "hash1",
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        let gc2 = create_service_credential(
            &pool,
            "gc-2",
            "hash2",
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        create_service_credential(
            &pool,
            "mc-1",
            "hash3",
            "meeting-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Deactivate one global-controller
        deactivate(&pool, gc2.credential_id).await?;

        // Get active global-controller credentials
        let active_gc = get_active_by_service_type(&pool, "global-controller").await?;
        assert_eq!(active_gc.len(), 1);
        assert_eq!(active_gc[0].client_id, "gc-1");

        // Get active meeting-controller credentials
        let active_mc = get_active_by_service_type(&pool, "meeting-controller").await?;
        assert_eq!(active_mc.len(), 1);
        assert_eq!(active_mc[0].client_id, "mc-1");

        // No active media-handler credentials
        let active_mh = get_active_by_service_type(&pool, "media-handler").await?;
        assert_eq!(active_mh.len(), 0);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_duplicate_client_id_fails(pool: PgPool) -> Result<(), AcError> {
        // Create first credential
        create_service_credential(
            &pool,
            "duplicate-test",
            "hash1",
            "global-controller",
            None,
            &["scope1".to_string()],
            false,
        )
        .await?;

        // Try to create duplicate client_id (should fail due to unique constraint)
        let result = create_service_credential(
            &pool,
            "duplicate-test", // Same client_id
            "hash2",
            "meeting-controller",
            None,
            &["scope2".to_string()],
            false,
        )
        .await;

        let err = result.expect_err("Expected Database error for duplicate client_id");
        assert!(matches!(err, AcError::Database(_)));

        Ok(())
    }

    // ============================================================================
    // Tests for new CRUD repository functions
    // ============================================================================

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_all_empty(pool: PgPool) -> Result<(), AcError> {
        // Get all credentials when database is empty
        let credentials = get_all(&pool).await?;
        assert_eq!(
            credentials.len(),
            0,
            "Empty database should return empty vec"
        );
        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_all_multiple(pool: PgPool) -> Result<(), AcError> {
        // Create multiple credentials
        let cred1 = create_service_credential(
            &pool,
            "client-1",
            "hash1",
            "global-controller",
            Some("us-west-2"),
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        let cred2 = create_service_credential(
            &pool,
            "client-2",
            "hash2",
            "meeting-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        let cred3 = create_service_credential(
            &pool,
            "client-3",
            "hash3",
            "media-handler",
            Some("eu-west-1"),
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Get all credentials
        let all = get_all(&pool).await?;
        assert_eq!(all.len(), 3, "Should return all 3 credentials");

        // Verify they're ordered by created_at DESC (newest first)
        assert_eq!(all[0].credential_id, cred3.credential_id);
        assert_eq!(all[1].credential_id, cred2.credential_id);
        assert_eq!(all[2].credential_id, cred1.credential_id);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_by_credential_id_found(pool: PgPool) -> Result<(), AcError> {
        // Create a credential
        let created = create_service_credential(
            &pool,
            "test-get-by-id",
            "hash",
            "global-controller",
            Some("us-west-2"),
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        // Retrieve by credential_id
        let result = get_by_credential_id(&pool, created.credential_id).await?;
        assert!(result.is_some(), "Should find credential by ID");

        let retrieved = result.unwrap();
        assert_eq!(retrieved.credential_id, created.credential_id);
        assert_eq!(retrieved.client_id, "test-get-by-id");
        assert_eq!(retrieved.service_type, "global-controller");
        assert_eq!(retrieved.region, Some("us-west-2".to_string()));
        assert_eq!(retrieved.scopes, vec!["valid-scope".to_string()]);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_get_by_credential_id_not_found(pool: PgPool) -> Result<(), AcError> {
        // Try to get nonexistent credential by random UUID
        let random_uuid = Uuid::new_v4();
        let result = get_by_credential_id(&pool, random_uuid).await?;
        assert!(result.is_none(), "Should return None for unknown UUID");
        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_update_scopes_returns_row_and_bumps_updated_at(
        pool: PgPool,
    ) -> Result<(), AcError> {
        // Create credential with initial scopes
        let created = create_service_credential(
            &pool,
            "test-update-scopes-ts",
            "hash",
            "meeting-controller",
            None,
            &["scope1".to_string()],
            false,
        )
        .await?;

        // Update scopes
        let new_scopes = vec![
            "scope1".to_string(),
            "scope2".to_string(),
            "scope3".to_string(),
        ];
        let updated = update_scopes(&pool, created.credential_id, &new_scopes)
            .await?
            .expect("existing credential must be updated")
            .credential;

        assert_eq!(updated.credential_id, created.credential_id);
        assert_eq!(updated.scopes, new_scopes);
        assert!(
            updated.updated_at >= created.updated_at,
            "updated_at should be >= created_at"
        );

        // Verify in database
        let retrieved = get_by_credential_id(&pool, created.credential_id).await?;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().scopes, new_scopes);

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_update_scopes_not_found(pool: PgPool) -> Result<(), AcError> {
        // Try to update nonexistent credential
        let random_uuid = Uuid::new_v4();
        let result = update_scopes(&pool, random_uuid, &["scope".to_string()]).await?;

        assert!(result.is_none(), "unknown credential updates nothing");

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_rotate_secret_success(pool: PgPool) -> Result<(), AcError> {
        // Create credential
        let created = create_service_credential(
            &pool,
            "test-rotate",
            "original-hash",
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        assert_eq!(created.client_secret_hash.as_deref(), Some("original-hash"));

        // Rotate secret
        let new_hash = "new-hash-value";
        let rotated = rotate_secret(&pool, created.credential_id, new_hash)
            .await?
            .expect("active credential must be rotated");

        assert_eq!(rotated.credential_id, created.credential_id);
        assert_eq!(rotated.client_secret_hash.as_deref(), Some(new_hash));
        assert_ne!(rotated.client_secret_hash, created.client_secret_hash);
        assert!(
            rotated.updated_at >= created.updated_at,
            "updated_at should be >= created_at"
        );

        // Verify in database
        let retrieved = get_by_credential_id(&pool, created.credential_id).await?;
        assert!(retrieved.is_some());
        assert_eq!(
            retrieved.unwrap().client_secret_hash.as_deref(),
            Some(new_hash)
        );

        Ok(())
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn test_rotate_secret_not_found(pool: PgPool) -> Result<(), AcError> {
        // Try to rotate secret for nonexistent credential
        let random_uuid = Uuid::new_v4();
        let result = rotate_secret(&pool, random_uuid, "new-hash").await?;

        assert!(result.is_none(), "unknown credential rotates nothing");

        Ok(())
    }

    /// The state check is part of the write: rotating an inactive credential
    /// stores nothing, so a secret can never be persisted for a credential
    /// revoked concurrently with the rotation.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_rotate_secret_on_inactive_credential_is_none_and_hash_unchanged(
        pool: PgPool,
    ) -> Result<(), AcError> {
        let created = create_service_credential(
            &pool,
            "test-rotate-inactive",
            "original-hash",
            "global-controller",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;
        deactivate(&pool, created.credential_id).await?;

        let result = rotate_secret(&pool, created.credential_id, "new-hash").await?;
        assert!(result.is_none(), "inactive credential must not be rotated");

        let stored = get_by_credential_id(&pool, created.credential_id)
            .await?
            .expect("credential still exists");
        assert_eq!(stored.client_secret_hash.as_deref(), Some("original-hash"));

        Ok(())
    }

    /// Only the call that performs the active→inactive transition gets a row
    /// back; a second deactivate (or a concurrent one that lost the race) sees
    /// `None`, so the transition is observed exactly once.
    #[sqlx::test(migrations = "../../migrations")]
    async fn test_deactivate_on_inactive_credential_is_none(pool: PgPool) -> Result<(), AcError> {
        let created = create_service_credential(
            &pool,
            "test-deactivate-twice",
            "hash",
            "media-handler",
            None,
            &["valid-scope".to_string()],
            false,
        )
        .await?;

        assert!(deactivate(&pool, created.credential_id).await?.is_some());
        assert!(deactivate(&pool, created.credential_id).await?.is_none());

        Ok(())
    }
}
