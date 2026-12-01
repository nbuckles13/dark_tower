//! Meeting / organization seeding for GC integration tests.
//!
//! Since the meeting status lifecycle (ADR-0010 §3 meeting status lifecycle), `atomic_assign` writes an assignment only for a meeting whose
//! `meetings` row is `active`. Tests that exercise the assignment machinery
//! seed that row here instead of hand-writing org/user/meeting INSERTs.
//!
//! [`test_meeting_id`] keeps tests' readable names: it maps a name to a
//! deterministic UUID (FNV-1a, 128-bit), so `"m-fence"` is the same meeting
//! across a test's calls.

use sqlx::PgPool;
use uuid::Uuid;

/// The one shared test organization's id (seeded on demand, idempotent).
pub const TEST_ORG_ID: Uuid = Uuid::from_u128(0x7e57_0000_0000_4000_8000_0000_0000_0001);
/// The one shared test user's id.
pub const TEST_USER_ID: Uuid = Uuid::from_u128(0x7e57_0000_0000_4000_8000_0000_0000_0002);

/// A deterministic meeting UUID (as the TEXT `meeting_assignments` uses) for
/// a readable test name.
#[must_use]
pub fn test_meeting_id(name: &str) -> String {
    test_meeting_uuid(name).to_string()
}

/// [`test_meeting_id`] as a [`Uuid`].
#[must_use]
pub fn test_meeting_uuid(name: &str) -> Uuid {
    // FNV-1a 128-bit.
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for b in name.as_bytes() {
        h ^= u128::from(*b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    Uuid::from_u128(h)
}

/// Seed an organization with the given cap; returns its id.
///
/// # Panics
///
/// On a database error.
pub async fn seed_org(pool: &PgPool, max_concurrent_meetings: i32) -> Uuid {
    let org_id = Uuid::new_v4();
    insert_org(pool, org_id, max_concurrent_meetings).await;
    org_id
}

async fn insert_org(pool: &PgPool, org_id: Uuid, max_concurrent_meetings: i32) {
    sqlx::query(
        "INSERT INTO organizations (org_id, subdomain, display_name, plan_tier, max_concurrent_meetings) \
         VALUES ($1, $2, 'Test Org', 'free', $3) ON CONFLICT DO NOTHING",
    )
    .bind(org_id)
    .bind(format!("test-{}", org_id.simple()))
    .bind(max_concurrent_meetings)
    .execute(pool)
    .await
    .expect("seed org");
}

/// Seed a user in `org_id`; returns its id.
///
/// # Panics
///
/// On a database error.
pub async fn seed_user(pool: &PgPool, org_id: Uuid) -> Uuid {
    let user_id = Uuid::new_v4();
    insert_user(pool, user_id, org_id).await;
    user_id
}

async fn insert_user(pool: &PgPool, user_id: Uuid, org_id: Uuid) {
    sqlx::query(
        "INSERT INTO users (user_id, org_id, email, password_hash, display_name) \
         VALUES ($1, $2, $3, 'hashed', 'Test User') ON CONFLICT DO NOTHING",
    )
    .bind(user_id)
    .bind(org_id)
    .bind(format!("test-{}@example.com", user_id.simple()))
    .execute(pool)
    .await
    .expect("seed user");
}

/// Insert a meeting row with `status` (idempotent on `meeting_id`).
///
/// # Panics
///
/// On a database error.
pub async fn seed_meeting(
    pool: &PgPool,
    meeting_id: Uuid,
    org_id: Uuid,
    user_id: Uuid,
    status: &str,
) {
    sqlx::query(
        "INSERT INTO meetings (meeting_id, org_id, created_by_user_id, display_name, \
         meeting_code, join_token_secret, max_participants, status) \
         VALUES ($1, $2, $3, 'Test Meeting', $4, 'secret123', 100, $5) \
         ON CONFLICT DO NOTHING",
    )
    .bind(meeting_id)
    .bind(org_id)
    .bind(user_id)
    .bind(format!("C{}", &meeting_id.simple().to_string()[..11]))
    .bind(status)
    .execute(pool)
    .await
    .expect("seed meeting");
}

/// Ensure the meeting `meeting_id` (a [`test_meeting_id`]) exists and is
/// `active`, in the shared test org (cap 1000). Idempotent; an existing row
/// is moved back to `active`.
///
/// # Panics
///
/// If `meeting_id` is not a UUID, or on a database error.
pub async fn ensure_active_meeting(pool: &PgPool, meeting_id: &str) {
    let id = Uuid::parse_str(meeting_id).expect("test meeting ids are UUIDs (test_meeting_id)");
    insert_org(pool, TEST_ORG_ID, 1000).await;
    insert_user(pool, TEST_USER_ID, TEST_ORG_ID).await;
    seed_meeting(pool, id, TEST_ORG_ID, TEST_USER_ID, "active").await;
    sqlx::query(
        "UPDATE meetings SET status = 'active', actual_end_time = NULL WHERE meeting_id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("activate meeting");
}

/// The meeting's status, or `None` if no row.
///
/// # Panics
///
/// On a database error.
pub async fn meeting_status(pool: &PgPool, meeting_id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM meetings WHERE meeting_id = $1")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .expect("read meeting status")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_meeting_id_is_deterministic_and_distinct() {
        assert_eq!(test_meeting_id("m-fence"), test_meeting_id("m-fence"));
        assert_ne!(test_meeting_id("m-fence"), test_meeting_id("m-late"));
        assert!(Uuid::parse_str(&test_meeting_id("x")).is_ok());
    }
}
