//! Meetings repository for database operations.
//!
//! Provides meeting creation with org limit enforcement, the meeting status
//! lifecycle (admission, re-admission, release sweeps) and audit logging.
//!
//! # Status lifecycle (ADR-0010 §3 meeting status lifecycle)
//!
//! The org's `max_concurrent_meetings` cap counts `scheduled|active`
//! ([`MeetingStatus::counts_against_cap`], SQL spelling
//! [`counted_statuses!`]). Every counted row reaches an uncounted state within
//! a stated, config-driven bound, and rows are marked, never deleted:
//!
//! | From -> To | Writer |
//! |---|---|
//! | — -> `scheduled` | create (cap-gated) |
//! | `scheduled\|active` -> `active` | join admission ([`MeetingsRepository::admit_meeting`]), count-neutral |
//! | `ended` -> `active` | same-org member re-admission ([`MeetingsRepository::readmit_meeting`]), cap-gated |
//! | `active` -> `ended` | path 1: `MeetingAssignmentsRepository::end_assignment`; path 2: [`MeetingsRepository::sweep_meetings`] (orphaned) |
//! | `scheduled` -> `cancelled` | path 3: [`MeetingsRepository::sweep_meetings`] (unstarted), terminal |
//!
//! # Lock order
//!
//! ONE rule for every writer that takes more than one row lock:
//! **organizations -> meetings -> meeting_assignments**. The two cap-gated
//! writers (create, re-admission) lock the org row and then count in a NEW
//! statement; `atomic_assign` and `end_assignment` lock the meeting row before
//! the assignment row; the sweep locks only meetings rows; nothing locks a
//! meetings row and then the org row, so no two writers of DIFFERENT kinds
//! can deadlock. Two replicas' multi-row sweep UPDATEs can, rarely, lock
//! the same meetings rows in different plan orders and deadlock with each
//! other; Postgres aborts one (40P01 -> `GcError::LockContention`), which is
//! logged and counted as a step error and retried on the next tick.
//!
//! # Security
//!
//! - The cap is ENFORCED under concurrency: both cap-gated writers run in a
//!   transaction that first takes `FOR NO KEY UPDATE` on the org row and only
//!   then counts, in a fresh snapshot (see
//!   [`MeetingsRepository::create_meeting_with_limit_check`]).
//! - Lock waits are bounded by `GC_MEETING_LOCK_TIMEOUT_MS` and surface as
//!   the retryable `GcError::LockContention` (503), never as a refusal.
//! - All queries use parameterized statements (SQL injection safe)
//! - Audit log failures are logged but don't block meeting creation

use crate::config::MeetingReleaseConfig;
use crate::errors::{lifecycle_db_error, GcError};
use crate::models::{MeetingRow, MeetingStatus};
use crate::observability::metrics::{self, MeetingReleasePath};
use crate::repositories::meeting_assignments::{
    last_sign_of_life_older_than, no_live_mc_row, seconds_param, set_lock_timeout, staleness_param,
};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use std::time::{Duration, Instant};
use tracing::{error, instrument};
use uuid::Uuid;

/// THE SQL spelling of the cap-counted status set: the `IN (…)` list of
/// [`MeetingStatus::counts_against_cap`]. Every query that counts against, or
/// sources a transition out of, the counted set uses this macro; the
/// `counted_set_ssot` test pins its expansion to the enum and the schema's
/// CHECK set.
macro_rules! counted_statuses {
    () => {
        "'scheduled', 'active'"
    };
}

/// THE org cap count: the number of the org's meetings the cap counts.
/// `$org` is the placeholder binding the org id. Shared by create and
/// re-admission (one predicate, two cap-gated writers).
macro_rules! org_cap_count {
    ($org:literal) => {
        concat!(
            "(SELECT COUNT(*) FROM meetings WHERE org_id = ",
            $org,
            " AND status IN (",
            counted_statuses!(),
            "))"
        )
    };
}

/// Lock the org row for a cap-gated write (security L1–L4, paired-database
/// C1). `FOR NO KEY UPDATE`, not `FOR UPDATE`: it serialises the cap writers
/// against each other without blocking the `FOR KEY SHARE` that every FK
/// check on `organizations` takes (a meeting INSERT would otherwise
/// self-block). The caller MUST count in a LATER statement: a statement that
/// waited for this lock still reads the snapshot it started with, so folding
/// the lock into the counting statement does not serialise the count.
async fn lock_org_for_cap(conn: &mut sqlx::PgConnection, org_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1 FROM organizations WHERE org_id = $1 FOR NO KEY UPDATE")
        .bind(org_id)
        .fetch_optional(conn)
        .await?;
    Ok(())
}

/// Outcome of [`MeetingsRepository::readmit_meeting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadmitOutcome {
    /// `ended -> active`: the meeting is counted again.
    Readmitted,
    /// The org refused it (cap exhausted, inactive, or not provisioned).
    Refused(MeetingRefusal),
    /// The meeting is no longer `ended` (a concurrent join re-admitted it, or
    /// it does not exist): the caller re-reads the status.
    NotEnded,
}

/// Outcome of one [`MeetingsRepository::sweep_meetings`] batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepBatch {
    /// The meetings released by this batch.
    pub released: Vec<Uuid>,
}

/// SQLSTATE for `unique_violation`.
const SQLSTATE_UNIQUE_VIOLATION: &str = "23505";

/// Unique constraint on `(org_id, meeting_code)`.
///
/// Declared as `CONSTRAINT meetings_org_code_unique UNIQUE (org_id, meeting_code)`
/// in `migrations/20250118000001_initial_schema.sql`. Pinned by
/// `tests/db_metrics_integration.rs`, which asserts a duplicate meeting code
/// classifies as [`CreateMeetingOutcome::MeetingCodeTaken`] — so a rename in the
/// migration reds a test rather than silently degrading collisions into 500s.
const CONSTRAINT_MEETING_CODE_UNIQUE: &str = "meetings_org_code_unique";

/// Why the database refused to create a meeting.
///
/// One home for the refusal taxonomy. The three causes are unrelated — a full
/// cap is a routine policy refusal, while the other two mean the organization
/// row is in a state no application flow produces — so collapsing them (as this
/// repository did until story R-6) makes a broken organization indistinguishable
/// from a busy one.
///
/// Ordering of the variants matches the reporting precedence documented on
/// [`MeetingsRepository::create_meeting_with_limit_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingRefusal {
    /// No `organizations` row for this `org_id`.
    ///
    /// A valid, correctly-signed token naming an organization that does not
    /// exist: a referential-integrity violation the schema cannot express,
    /// because a JWT is not a foreign key.
    OrganizationNotProvisioned,

    /// The `organizations` row exists with `is_active = false`.
    ///
    /// A modeled state — `is_active` is a designed column whose semantics the
    /// schema and AC's queries both honour.
    OrganizationInactive,

    /// The organization is active but already at `max_concurrent_meetings`.
    CapacityExhausted,
}

impl MeetingRefusal {
    /// Bounded `error_type` metric label for this cause (ADR-0011).
    ///
    /// Returns `&'static str` by construction, so no unbounded value can reach
    /// a label position. These strings are also the `CASE` discriminants the
    /// creation query emits and the values in
    /// `docs/observability/metrics/gc-service.md`; the round-trip is pinned by
    /// `discriminant_and_metric_label_round_trip` below.
    pub fn metric_label(self) -> &'static str {
        match self {
            MeetingRefusal::OrganizationNotProvisioned => "org_not_provisioned",
            MeetingRefusal::OrganizationInactive => "org_inactive",
            MeetingRefusal::CapacityExhausted => "org_limit",
        }
    }

    /// Parse the `outcome` discriminant emitted by the creation query.
    ///
    /// Returns `None` for `'created'` (not a refusal) and for any unrecognised
    /// value; callers must treat the latter as an error class, never as a
    /// business cause.
    fn from_discriminant(discriminant: &str) -> Option<Self> {
        match discriminant {
            "org_not_provisioned" => Some(MeetingRefusal::OrganizationNotProvisioned),
            "org_inactive" => Some(MeetingRefusal::OrganizationInactive),
            "org_limit" => Some(MeetingRefusal::CapacityExhausted),
            _ => None,
        }
    }
}

/// Outcome of a meeting-creation attempt.
///
/// Replaces the `Option<MeetingRow>` that made "refused" a single
/// indistinguishable state (story R-6).
#[derive(Debug)]
pub enum CreateMeetingOutcome {
    /// The meeting was inserted.
    Created(Box<MeetingRow>),

    /// The database declined to insert, for the carried reason.
    Refused(MeetingRefusal),

    /// The generated `meeting_code` was already taken for this org.
    ///
    /// Not a refusal: the caller is expected to retry with a fresh code.
    MeetingCodeTaken,
}

/// Classification of an error raised by the creation statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsertErrorClass {
    /// Unique violation on the org/meeting-code constraint — retryable.
    MeetingCodeTaken,
    /// Anything else — surfaced to the caller as a database error.
    Other,
}

/// Classify a creation-statement failure from its SQLSTATE and constraint name.
///
/// A pure function over the two fields that carry the decision, so both inputs
/// are unit-testable without a database. Replaces matching on the English text
/// of the driver's error message, which changes with driver and server locale.
///
/// A `23505` on any *other* constraint is [`InsertErrorClass::Other`]: retrying
/// with a fresh meeting code cannot clear it, so retrying would burn attempts
/// and then report the wrong cause.
fn classify_insert_error(sqlstate: Option<&str>, constraint: Option<&str>) -> InsertErrorClass {
    match (sqlstate, constraint) {
        (Some(SQLSTATE_UNIQUE_VIOLATION), Some(CONSTRAINT_MEETING_CODE_UNIQUE)) => {
            InsertErrorClass::MeetingCodeTaken
        }
        _ => InsertErrorClass::Other,
    }
}

/// Meetings repository for database operations.
pub struct MeetingsRepository;

impl MeetingsRepository {
    /// Create a meeting, enforcing the organization's concurrent-meeting limit.
    ///
    /// Uses a single CTE query that:
    /// 1. Fetches the org row (limits and `is_active`)
    /// 2. Counts scheduled/active meetings for the org
    /// 3. Inserts the meeting only if the org is active and under the limit
    /// 4. Caps max_participants at the org's max_participants_per_meeting
    /// 5. Reports which of those conditions refused the insert
    ///
    /// # Return value
    ///
    /// Returns [`CreateMeetingOutcome`]. The statement always returns exactly
    /// one row, so "no rows" is not a representable state — which is what let
    /// three unrelated causes collapse into one `None` before story R-6.
    ///
    /// # Reporting precedence
    ///
    /// When more than one condition holds, the cause reported is the first of:
    /// `OrganizationNotProvisioned` → `OrganizationInactive` → `CapacityExhausted`.
    /// An inactive org that is *also* at its cap reports inactive: organization
    /// state is the more actionable fact, and reporting it first is precisely
    /// what stops a broken organization from looking like a busy one.
    ///
    /// # Concurrency
    ///
    /// ONE transaction, two statements: (1) [`lock_org_for_cap`] takes
    /// `FOR NO KEY UPDATE` on the org row; (2) the count + INSERT CTE runs as
    /// a NEW statement, so its snapshot is taken after the lock and sees every
    /// meeting a previous lock holder committed. Concurrent creates and
    /// re-admissions for one org therefore serialise, and the count can never
    /// exceed the cap (it could, by M+N-1, while the count ran unlocked).
    /// `participants.rs` names this function as the model for the future
    /// join-capacity check: copy the TWO-statement shape, not the CTE alone
    /// (`docs/TODO.md`, Database). The lock wait is bounded by `lock_timeout`
    /// and surfaces as `GcError::LockContention`.
    ///
    /// Because the diagnostic branches read the same `org_row` CTE the INSERT
    /// consulted, under one snapshot, the reported cause cannot disagree with
    /// the decision the INSERT actually made.
    ///
    /// # Arguments
    ///
    /// * `pool` - Database connection pool
    /// * `org_id` - Organization UUID
    /// * `created_by_user_id` - User UUID from token
    /// * `display_name` - Meeting display name (already trimmed)
    /// * `meeting_code` - Generated meeting code (12 base62 chars)
    /// * `join_token_secret` - Generated join token secret (hex-encoded)
    /// * `max_participants` - Requested max participants
    /// * `enable_e2e_encryption` - E2E encryption setting
    /// * `require_auth` - Auth required setting
    /// * `recording_enabled` - Recording setting
    /// * `allow_guests` - Guest access setting
    /// * `allow_external_participants` - External participants setting
    /// * `waiting_room_enabled` - Waiting room setting
    /// * `scheduled_start_time` - Optional scheduled start time (already
    ///   validated against the S1 window by the handler)
    /// * `lock_timeout` - `GC_MEETING_LOCK_TIMEOUT_MS`
    #[instrument(skip_all, name = "gc.repo.create_meeting")]
    #[expect(
        clippy::too_many_arguments,
        reason = "Represents all meeting table columns for atomic INSERT"
    )]
    pub async fn create_meeting_with_limit_check(
        pool: &PgPool,
        org_id: Uuid,
        created_by_user_id: Uuid,
        display_name: &str,
        meeting_code: &str,
        join_token_secret: &str,
        max_participants: i32,
        enable_e2e_encryption: bool,
        require_auth: bool,
        recording_enabled: bool,
        allow_guests: bool,
        allow_external_participants: bool,
        waiting_room_enabled: bool,
        scheduled_start_time: Option<DateTime<Utc>>,
        lock_timeout: Duration,
    ) -> Result<CreateMeetingOutcome, GcError> {
        let start = Instant::now();

        // Statement 1: the org lock (lock order: organizations first).
        let mut tx = match Self::begin_cap_txn(pool, org_id, lock_timeout).await {
            Ok(tx) => tx,
            Err(e) => {
                metrics::record_db_query("create_meeting", "error", start.elapsed());
                return Err(lifecycle_db_error(e));
            }
        };

        // Statement 2, fresh snapshot after the lock.
        let row = sqlx::query(concat!(
            r#"
            WITH org_row AS (
                SELECT org_id, is_active,
                       max_concurrent_meetings, max_participants_per_meeting
                FROM organizations
                WHERE org_id = $1
            ),
            current_count AS (
                SELECT "#,
            org_cap_count!("$1"),
            r#" AS cnt
            ),
            inserted AS (
                INSERT INTO meetings (
                    org_id, created_by_user_id, display_name, meeting_code,
                    join_token_secret, max_participants, enable_e2e_encryption,
                    require_auth, recording_enabled, allow_guests,
                    allow_external_participants, waiting_room_enabled,
                    scheduled_start_time, status
                )
                SELECT
                    $1, $2, $3, $4, $5,
                    LEAST($6, o.max_participants_per_meeting),
                    $7, $8, $9, $10, $11, $12, $13,
                    'scheduled'
                -- INNER join, deliberately: LEAST($6, NULL) returns $6 in
                -- Postgres, so a LEFT JOIN here would silently uncap
                -- max_participants for an organization that does not exist.
                -- The LEFT JOINs below are diagnostic only and never feed the
                -- inserted values.
                FROM org_row o, current_count c
                WHERE o.is_active AND c.cnt < o.max_concurrent_meetings
                RETURNING
                    meeting_id, org_id, created_by_user_id, display_name,
                    meeting_code, join_token_secret, max_participants,
                    enable_e2e_encryption, require_auth, recording_enabled,
                    meeting_controller_id, meeting_controller_region,
                    status, scheduled_start_time, actual_start_time,
                    actual_end_time, created_at, updated_at,
                    allow_guests, allow_external_participants, waiting_room_enabled
            )
            -- Always exactly one row: a one-row anchor left-joined to two
            -- at-most-one-row relations. The discriminants below are the
            -- MeetingRefusal::metric_label() values verbatim.
            SELECT
                CASE
                    WHEN i.meeting_id IS NOT NULL THEN 'created'
                    WHEN o.org_id IS NULL         THEN 'org_not_provisioned'
                    WHEN NOT o.is_active          THEN 'org_inactive'
                    ELSE 'org_limit'
                END AS outcome,
                i.*
            FROM (SELECT 1) AS anchor
            LEFT JOIN org_row  o ON true
            LEFT JOIN inserted i ON true
            "#,
        ))
        .bind(org_id) // $1
        .bind(created_by_user_id) // $2
        .bind(display_name) // $3
        .bind(meeting_code) // $4
        .bind(join_token_secret) // $5
        .bind(max_participants) // $6
        .bind(enable_e2e_encryption) // $7
        .bind(require_auth) // $8
        .bind(recording_enabled) // $9
        .bind(allow_guests) // $10
        .bind(allow_external_participants) // $11
        .bind(waiting_room_enabled) // $12
        .bind(scheduled_start_time) // $13
        .fetch_one(&mut *tx)
        .await;

        let row = match row {
            Ok(row) => row,
            Err(e) => {
                // The statement failed: record "error" regardless of how the
                // failure classifies. A meeting-code collision is a failed
                // statement that the caller retries, not a successful query.
                let duration = start.elapsed();
                metrics::record_db_query("create_meeting", "error", duration);

                let db_err = e.as_database_error();
                let class = classify_insert_error(
                    db_err.and_then(|d| d.code()).as_deref(),
                    db_err.and_then(|d| d.constraint()),
                );
                return match class {
                    InsertErrorClass::MeetingCodeTaken => {
                        Ok(CreateMeetingOutcome::MeetingCodeTaken)
                    }
                    // Includes `RowNotFound`: the statement is built to return
                    // exactly one row, so its absence means that invariant is
                    // broken. Report it as the error it is — never as a
                    // business cause. Lock contention is the retryable 503.
                    InsertErrorClass::Other => Err(lifecycle_db_error(e)),
                };
            }
        };
        if let Err(e) = tx.commit().await {
            metrics::record_db_query("create_meeting", "error", start.elapsed());
            return Err(lifecycle_db_error(e));
        }

        let duration = start.elapsed();
        metrics::record_db_query("create_meeting", "success", duration);

        let outcome: String = row.try_get("outcome")?;
        if outcome == "created" {
            return Ok(CreateMeetingOutcome::Created(Box::new(map_row_to_meeting(
                row,
            )?)));
        }

        match MeetingRefusal::from_discriminant(&outcome) {
            Some(refusal) => Ok(CreateMeetingOutcome::Refused(refusal)),
            None => {
                // Query and enum have drifted. Fail loudly as an error class:
                // bucketing this into any business cause would recreate the
                // exact defect R-6 removed, in a form that looks deliberate.
                error!(
                    target: "gc.repo.meetings",
                    outcome = %outcome,
                    "create_meeting returned an unrecognised outcome discriminant"
                );
                Err(GcError::Database(format!(
                    "create_meeting returned an unrecognised outcome discriminant: {outcome}"
                )))
            }
        }
    }

    /// Log a meeting audit event.
    ///
    /// Fire-and-forget: failures are logged at warn level but do not
    /// block the calling operation.
    ///
    /// # Arguments
    ///
    /// * `pool` - Database connection pool
    /// * `org_id` - Organization UUID
    /// * `user_id` - User UUID who triggered the action (None for guests)
    /// * `meeting_id` - Meeting UUID
    /// * `action` - Audit action string (e.g., "meeting_created", "meeting_activated")
    #[instrument(skip_all, name = "gc.repo.log_audit_event", fields(action = %action))]
    pub async fn log_audit_event(
        pool: &PgPool,
        org_id: Uuid,
        user_id: Option<Uuid>,
        meeting_id: Uuid,
        action: &str,
    ) -> Result<(), GcError> {
        let start = Instant::now();

        sqlx::query(
            r#"
            INSERT INTO audit_logs (org_id, user_id, action, resource_type, resource_id, details)
            VALUES ($1, $2, $3, 'meeting', $4, $5)
            "#,
        )
        .bind(org_id)
        .bind(user_id)
        .bind(action)
        .bind(meeting_id)
        .bind(serde_json::json!({"action": action}))
        .execute(pool)
        .await
        .map_err(|e| {
            let duration = start.elapsed();
            metrics::record_db_query("log_audit_event", "error", duration);
            GcError::Database(e.to_string())
        })?;

        let duration = start.elapsed();
        metrics::record_db_query("log_audit_event", "success", duration);

        Ok(())
    }

    /// Begin a cap-gated transaction: `lock_timeout`, then the org-row lock.
    async fn begin_cap_txn(
        pool: &PgPool,
        org_id: Uuid,
        lock_timeout: Duration,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        set_lock_timeout(&mut tx, lock_timeout).await?;
        lock_org_for_cap(&mut tx, org_id).await?;
        Ok(tx)
    }

    /// The current status of a meeting, parsed. `None` if no row.
    ///
    /// # Errors
    ///
    /// `GcError::Database` on a query failure; `GcError::Internal` for a
    /// status the enum does not know (schema/enum drift is loud, never a
    /// silent refusal).
    #[instrument(skip_all, name = "gc.repo.get_meeting_status", fields(meeting_id = %meeting_id))]
    pub async fn get_meeting_status(
        pool: &PgPool,
        meeting_id: Uuid,
    ) -> Result<Option<MeetingStatus>, GcError> {
        let start = Instant::now();
        let row: Result<Option<(String,)>, sqlx::Error> =
            sqlx::query_as("SELECT status FROM meetings WHERE meeting_id = $1")
                .bind(meeting_id)
                .fetch_optional(pool)
                .await;
        let status = if row.is_ok() { "success" } else { "error" };
        metrics::record_db_query("get_meeting_status", status, start.elapsed());
        Ok(match row? {
            Some((s,)) => Some(s.parse::<MeetingStatus>()?),
            None => None,
        })
    }

    /// Join admission, count-neutral arm: `scheduled|active -> active`.
    ///
    /// Sets `actual_start_time` on the FIRST activation only (COALESCE), and
    /// — through the status write and the `update_meetings_updated_at`
    /// trigger — bumps `updated_at`, the meeting's last sign of life for the
    /// orphan sweep. Both counted statuses are sources, so a re-join of an
    /// already-active meeting refreshes its sign of life too.
    ///
    /// # Returns
    ///
    /// `true` if the meeting is now `active`; `false` if it is not in a
    /// counted status (`ended`/`cancelled`, or no row): the caller re-reads.
    #[instrument(skip_all, name = "gc.repo.admit_meeting", fields(meeting_id = %meeting_id))]
    pub async fn admit_meeting(pool: &PgPool, meeting_id: Uuid) -> Result<bool, GcError> {
        let start = Instant::now();
        let result = sqlx::query(ADMIT_SQL)
            .bind(meeting_id)
            .fetch_optional(pool)
            .await;
        let status = if result.is_ok() { "success" } else { "error" };
        metrics::record_db_query("admit_meeting", status, start.elapsed());
        Ok(result.map_err(lifecycle_db_error)?.is_some())
    }

    /// Same-org member re-admission: `ended -> active`, cap-gated.
    ///
    /// ONE transaction, lock order organizations -> meetings: (1) the org
    /// lock ([`lock_org_for_cap`]); (2) a NEW statement that re-reads
    /// `is_active` and the cap under the lock (security L2/R3) and moves the
    /// meeting only if the org's counted meetings are below the cap. Clears
    /// `actual_end_time` (an `active` row carries no end time) and keeps
    /// `actual_start_time`. The status write bumps `updated_at` (trigger).
    ///
    /// Refusals use the create causes and precedence: not provisioned ->
    /// inactive -> capacity exhausted.
    ///
    /// # Errors
    ///
    /// `GcError::LockContention` on a lock timeout or deadlock (never a
    /// refusal); `GcError::Database` otherwise.
    #[instrument(skip_all, name = "gc.repo.readmit_meeting", fields(meeting_id = %meeting_id))]
    pub async fn readmit_meeting(
        pool: &PgPool,
        org_id: Uuid,
        meeting_id: Uuid,
        lock_timeout: Duration,
    ) -> Result<ReadmitOutcome, GcError> {
        let start = Instant::now();
        let result = Self::readmit_meeting_txn(pool, org_id, meeting_id, lock_timeout).await;
        let status = if result.is_ok() { "success" } else { "error" };
        metrics::record_db_query("readmit_meeting", status, start.elapsed());
        result.map_err(lifecycle_db_error)
    }

    async fn readmit_meeting_txn(
        pool: &PgPool,
        org_id: Uuid,
        meeting_id: Uuid,
        lock_timeout: Duration,
    ) -> Result<ReadmitOutcome, sqlx::Error> {
        let mut tx = Self::begin_cap_txn(pool, org_id, lock_timeout).await?;
        let row = sqlx::query(READMIT_SQL)
            .bind(org_id)
            .bind(meeting_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;

        let readmitted: bool = row.try_get("readmitted")?;
        let status: Option<String> = row.try_get("status")?;
        let status = status.map(|s| s.parse::<MeetingStatus>()).transpose();
        let is_active: Option<bool> = row.try_get("is_active")?;
        Ok(if readmitted {
            ReadmitOutcome::Readmitted
        } else if !matches!(status, Ok(Some(MeetingStatus::Ended))) {
            // Not `ended` any more (or unreadable): the caller re-reads the
            // status through `get_meeting_status`, which reports drift.
            ReadmitOutcome::NotEnded
        } else {
            match is_active {
                None => ReadmitOutcome::Refused(MeetingRefusal::OrganizationNotProvisioned),
                Some(false) => ReadmitOutcome::Refused(MeetingRefusal::OrganizationInactive),
                Some(true) => ReadmitOutcome::Refused(MeetingRefusal::CapacityExhausted),
            }
        })
    }

    /// One batch of a meeting-release sweep (ADR-0010 §3 release paths 2 and 3).
    ///
    /// [`SweepPath::Orphaned`] (path 2): `active -> ended` for a meeting with
    /// no live-MC assignment ([`no_live_mc_row!`]) whose last sign of life
    /// ([`last_sign_of_life_older_than!`]) is older than the orphan grace.
    /// Bound: <= grace + interval after the later of the MC's last heartbeat
    /// and the meeting's last write (admission, assignment, or host settings
    /// PATCH).
    ///
    /// [`SweepPath::UnstartedExpired`] (path 3): `scheduled -> cancelled`
    /// (terminal) once `LEAST(COALESCE(scheduled_start_time, created_at),
    /// created_at + horizon)` is older than the expiry, and no live-MC
    /// assignment exists. The `created_at + horizon` clamp is MANDATORY
    /// (security M1): it bounds rows whose `scheduled_start_time` predates
    /// the create-time validation.
    ///
    /// ONE statement, the `end_stale_assignments` pattern: candidates are
    /// chosen in a LIMITed subquery and EVERY predicate is re-asserted on the
    /// outer row. Under READ COMMITTED an UPDATE that waits on a row lock
    /// re-checks only the locked row (EvalPlanQual), not the subqueries' other
    /// tables. The outer `status` and `updated_at` re-checks are what make
    /// this safe: every concurrent writer changes one of them — admission and
    /// re-admission change `status` (and, by trigger, `updated_at`), and
    /// `atomic_assign`'s LOAD-BEARING `SET updated_at = NOW()` bumps
    /// `updated_at`. A meeting re-joined or re-assigned under the sweep thus
    /// fails the re-check and is skipped. The [`no_live_mc_row!`] subquery
    /// alone would protect nothing.
    ///
    /// Lock order: meetings rows only (assignments and MCs are read). Lock
    /// waits are bounded by `lock_timeout`. Every GC replica sweeps; the
    /// statement is idempotent (a row another replica released fails the
    /// outer status re-check). Rows are marked, never deleted.
    ///
    /// # Errors
    ///
    /// `GcError::LockContention` / `GcError::Database`.
    #[instrument(skip_all, name = "gc.repo.sweep_meetings", fields(path = path.release_path().label()))]
    pub async fn sweep_meetings(
        pool: &PgPool,
        path: SweepPath,
        config: &MeetingReleaseConfig,
        mc_staleness: Duration,
    ) -> Result<SweepBatch, GcError> {
        let start = Instant::now();
        let batch = i64::from(config.sweep_batch_size);
        let (operation, query) = match path {
            SweepPath::Orphaned => (
                "sweep_orphaned_meetings",
                sqlx::query_as(ORPHANED_SWEEP_SQL)
                    .bind(seconds_param(config.orphan_grace))
                    .bind(staleness_param(mc_staleness))
                    .bind(batch),
            ),
            SweepPath::UnstartedExpired => (
                "sweep_unstarted_meetings",
                sqlx::query_as(UNSTARTED_SWEEP_SQL)
                    .bind(seconds_param(config.unstarted_expiry))
                    .bind(staleness_param(mc_staleness))
                    .bind(batch)
                    .bind(seconds_param(config.max_schedule_ahead)),
            ),
        };
        let result = Self::sweep_txn(pool, query, config.lock_timeout).await;
        let status = if result.is_ok() { "success" } else { "error" };
        metrics::record_db_query(operation, status, start.elapsed());
        Ok(SweepBatch {
            released: result.map_err(lifecycle_db_error)?,
        })
    }

    /// The one sweep transaction: `lock_timeout`, the statement, commit.
    async fn sweep_txn(
        pool: &PgPool,
        query: sqlx::query::QueryAs<'_, sqlx::Postgres, (Uuid,), sqlx::postgres::PgArguments>,
        lock_timeout: Duration,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        set_lock_timeout(&mut tx, lock_timeout).await?;
        let rows = query.fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }
}

/// The two meeting-release sweeps (paths 2 and 3). Path 1 (the notify) is
/// never a sweep, so it is not representable here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepPath {
    /// Path 2: `active -> ended`.
    Orphaned,
    /// Path 3: `scheduled -> cancelled`.
    UnstartedExpired,
}

impl SweepPath {
    /// Both sweeps, in the order the cleanup task runs them.
    pub const ALL: [SweepPath; 2] = [Self::Orphaned, Self::UnstartedExpired];

    /// The release-path vocabulary (metric label, log field).
    #[must_use]
    pub fn release_path(self) -> MeetingReleasePath {
        match self {
            Self::Orphaned => MeetingReleasePath::Orphaned,
            Self::UnstartedExpired => MeetingReleasePath::UnstartedExpired,
        }
    }
}

/// Join admission (count-neutral): `scheduled|active -> active`. `$1`
/// meeting id. Status literals pinned by `status_writers_pin`.
pub(crate) const ADMIT_SQL: &str = concat!(
    "UPDATE meetings SET status = 'active', \
     actual_start_time = COALESCE(actual_start_time, NOW()) \
     WHERE meeting_id = $1 AND status IN (",
    counted_statuses!(),
    ") RETURNING 1"
);

/// Member re-admission: `ended -> active`, cap-gated; runs after the org
/// lock. `$1` org id, `$2` meeting id. Status literals pinned by
/// `status_writers_pin`.
pub(crate) const READMIT_SQL: &str = concat!(
    r#"
    WITH org_row AS (
        SELECT is_active, max_concurrent_meetings
        FROM organizations WHERE org_id = $1
    ),
    readmitted AS (
        UPDATE meetings m
        SET status = 'active', actual_end_time = NULL
        FROM org_row o
        WHERE m.meeting_id = $2
          AND m.org_id = $1
          AND m.status = 'ended'
          AND o.is_active
          AND "#,
    org_cap_count!("$1"),
    r#" < o.max_concurrent_meetings
        RETURNING 1
    )
    SELECT
        EXISTS (SELECT 1 FROM readmitted) AS readmitted,
        (SELECT status FROM meetings WHERE meeting_id = $2) AS status,
        o.is_active AS is_active
    FROM (SELECT 1) AS anchor
    LEFT JOIN org_row o ON true
    "#,
);

/// Path 2 sweep: `active -> ended`. `$1` grace seconds, `$2` MC staleness
/// seconds, `$3` batch size. Every predicate appears twice: once to choose
/// candidates, once re-asserted on the outer row (see
/// [`MeetingsRepository::sweep_meetings`]).
///
/// DELIBERATE NON-COLLAPSE with path 1 (`meeting_assignments::END_RELEASE_SQL`):
/// this sweep counts only a LIVE-MC open row ([`no_live_mc_row!`]) as keeping
/// the meeting, while the notify keeps it for ANY open row, whatever its
/// MC's liveness (security CLARIFY A). A dead MC's leftover row is this
/// sweep's job, after the grace.
pub(crate) const ORPHANED_SWEEP_SQL: &str = concat!(
    r#"
    UPDATE meetings m
    SET status = 'ended', actual_end_time = NOW()
    WHERE m.meeting_id IN (
        SELECT c.meeting_id FROM meetings c
        WHERE c.status = 'active'
          AND "#,
    last_sign_of_life_older_than!("c", "$1"),
    r#"
          AND "#,
    no_live_mc_row!("c", "$2"),
    r#"
        ORDER BY c.updated_at
        LIMIT $3
    )
      AND m.status = 'active'
      AND "#,
    last_sign_of_life_older_than!("m", "$1"),
    r#"
      AND "#,
    no_live_mc_row!("m", "$2"),
    r#"
    RETURNING m.meeting_id
    "#,
);

/// Path 3 sweep: `scheduled -> cancelled`. `$1` expiry seconds, `$2` MC
/// staleness seconds, `$3` batch size, `$4` horizon seconds. The
/// `created_at + horizon` clamp is mandatory (security M1).
pub(crate) const UNSTARTED_SWEEP_SQL: &str = concat!(
    r#"
    UPDATE meetings m
    SET status = 'cancelled', actual_end_time = NOW()
    WHERE m.meeting_id IN (
        SELECT c.meeting_id FROM meetings c
        WHERE c.status = 'scheduled'
          AND LEAST(COALESCE(c.scheduled_start_time, c.created_at),
                    c.created_at + ($4 || ' seconds')::INTERVAL)
              < NOW() - ($1 || ' seconds')::INTERVAL
          AND "#,
    no_live_mc_row!("c", "$2"),
    r#"
        ORDER BY c.created_at
        LIMIT $3
    )
      AND m.status = 'scheduled'
      AND LEAST(COALESCE(m.scheduled_start_time, m.created_at),
                m.created_at + ($4 || ' seconds')::INTERVAL)
          < NOW() - ($1 || ' seconds')::INTERVAL
      AND "#,
    no_live_mc_row!("m", "$2"),
    r#"
    RETURNING m.meeting_id
    "#,
);

/// Map a database row to a MeetingRow struct.
///
/// Shared by all queries that return meeting rows to avoid
/// field-by-field mapping duplication.
///
/// Uses `try_get` rather than `get`: `get` panics on a decode failure, and the
/// creation query's diagnostic projection returns a row whose meeting columns
/// are all NULL on every refusal path. That row is unreachable here by `CASE`-arm
/// discipline alone, and "unreachable by construction" is exactly the argument
/// this module refuses elsewhere (see the unrecognised-discriminant arm above),
/// so the decode failure is returned rather than panicked (ADR-0002).
pub fn map_row_to_meeting(row: sqlx::postgres::PgRow) -> Result<MeetingRow, GcError> {
    Ok(MeetingRow {
        meeting_id: row.try_get("meeting_id")?,
        org_id: row.try_get("org_id")?,
        created_by_user_id: row.try_get("created_by_user_id")?,
        display_name: row.try_get("display_name")?,
        meeting_code: row.try_get("meeting_code")?,
        join_token_secret: row.try_get("join_token_secret")?,
        max_participants: row.try_get("max_participants")?,
        enable_e2e_encryption: row.try_get("enable_e2e_encryption")?,
        require_auth: row.try_get("require_auth")?,
        recording_enabled: row.try_get("recording_enabled")?,
        meeting_controller_id: row.try_get("meeting_controller_id")?,
        meeting_controller_region: row.try_get("meeting_controller_region")?,
        status: row.try_get("status")?,
        scheduled_start_time: row.try_get("scheduled_start_time")?,
        actual_start_time: row.try_get("actual_start_time")?,
        actual_end_time: row.try_get("actual_end_time")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        allow_guests: row.try_get("allow_guests")?,
        allow_external_participants: row.try_get("allow_external_participants")?,
        waiting_room_enabled: row.try_get("waiting_room_enabled")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a SQL `'a', 'b'` list into its values.
    fn sql_list(list: &str) -> std::collections::BTreeSet<String> {
        list.split(',')
            .map(|v| v.trim().trim_matches('\'').to_string())
            .filter(|v| !v.is_empty())
            .collect()
    }

    /// THE counted-set SSoT pin (DRY C): the SQL macro, the enum, the
    /// schema CHECK, and every transition's source and target are tied
    /// together, so a fifth status can neither silently bypass the cap nor
    /// silently never release.
    #[test]
    fn counted_set_ssot() {
        use MeetingStatus::*;
        let counted: std::collections::BTreeSet<String> = MeetingStatus::ALL
            .into_iter()
            .filter(|s| s.counts_against_cap())
            .map(|s| s.as_str().to_string())
            .collect();
        // 1. The SQL spelling == the enum's counted set.
        assert_eq!(
            sql_list(counted_statuses!()),
            counted,
            "counted_statuses! drifted"
        );

        // 2. The schema CHECK set == every MeetingStatus.
        let schema = include_str!("../../../../migrations/20250118000001_initial_schema.sql");
        let check = schema
            .split("CONSTRAINT valid_status CHECK (status IN (")
            .nth(1)
            .and_then(|rest| rest.split("))").next())
            .expect("valid_status CHECK in the initial schema");
        let all: std::collections::BTreeSet<String> = MeetingStatus::ALL
            .iter()
            .map(|s| s.as_str().to_string())
            .collect();
        assert_eq!(
            sql_list(check),
            all,
            "schema CHECK and MeetingStatus drifted"
        );

        // 3. Transitions: (sources, target). Sources ⊆ counted, their union
        //    == counted, and every release target is uncounted.
        let releases: [(&[MeetingStatus], MeetingStatus); 3] = [
            (&[Active], Ended),             // path 1 (end_assignment) and path 2 (orphaned)
            (&[Scheduled], Cancelled),      // path 3 (unstarted)
            (&[Scheduled, Active], Active), // admission (count-neutral)
        ];
        let mut sourced = std::collections::BTreeSet::new();
        for (sources, target) in releases {
            for s in sources {
                assert!(
                    s.counts_against_cap(),
                    "{s:?} sources a transition but is uncounted"
                );
                sourced.insert(s.as_str().to_string());
            }
            if target != Active {
                assert!(
                    !target.counts_against_cap(),
                    "release target {target:?} is counted"
                );
            }
        }
        assert_eq!(sourced, counted, "some counted status has no way out");
        // Re-admission is the ONLY uncounted -> counted move, and it is
        // cap-gated (`readmit_meeting`).
        assert!(!Ended.counts_against_cap() && Active.counts_against_cap());
    }

    /// Every single-quoted lowercase token in `sql` (status literals; the
    /// `' seconds'` interval suffix starts with a space and is skipped).
    fn quoted_words(sql: &str) -> Vec<String> {
        sql.split('\'')
            .skip(1)
            .step_by(2)
            .filter(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .map(str::to_string)
            .collect()
    }

    /// DRY 1: every status writer's SQL is pinned. Each declares its source
    /// and target statuses; the test asserts the SQL carries exactly those
    /// spellings (`status = '<target>'` in SET, each source in WHERE) and
    /// that EVERY quoted word in it is a `MeetingStatus`, so a typo in a
    /// WHERE literal (which would silently match nothing) fails here.
    /// (name, sql, sources, target, statuses the SQL only COUNTS for the cap).
    type Writer = (
        &'static str,
        &'static str,
        &'static [MeetingStatus],
        Option<MeetingStatus>,
        &'static [MeetingStatus],
    );

    #[test]
    fn status_writers_pin() {
        use crate::repositories::meeting_assignments::{END_RELEASE_SQL, MEETING_HELD_SQL};
        use MeetingStatus::*;
        // (name, sql, sources, target, statuses the SQL only COUNTS (cap check))
        let writers: [Writer; 6] = [
            ("admit", ADMIT_SQL, &[Scheduled, Active], Some(Active), &[]),
            (
                "readmit",
                READMIT_SQL,
                &[Ended],
                Some(Active),
                &[Scheduled, Active],
            ),
            ("atomic_assign held", MEETING_HELD_SQL, &[Active], None, &[]),
            (
                "end_assignment release",
                END_RELEASE_SQL,
                &[Active],
                Some(Ended),
                &[],
            ),
            (
                "orphaned sweep",
                ORPHANED_SWEEP_SQL,
                &[Active],
                Some(Ended),
                &[],
            ),
            (
                "unstarted sweep",
                UNSTARTED_SWEEP_SQL,
                &[Scheduled],
                Some(Cancelled),
                &[],
            ),
        ];
        for (name, sql, sources, target, counted) in writers {
            let words = quoted_words(sql);
            for w in &words {
                assert!(
                    w.parse::<MeetingStatus>().is_ok(),
                    "{name}: {w:?} is not a MeetingStatus"
                );
            }
            for s in sources {
                assert!(
                    words.iter().any(|w| w == s.as_str()),
                    "{name}: source {s:?} missing"
                );
            }
            if let Some(t) = target {
                let set = format!("status = '{}'", t.as_str());
                assert!(sql.contains(&set), "{name}: SET {set:?} missing");
                assert!(
                    !t.counts_against_cap() || t == Active,
                    "{name}: target {t:?}"
                );
            }
            let mut spelled: Vec<&str> = sources.iter().map(|s| s.as_str()).collect();
            spelled.extend(target.map(|t| t.as_str()));
            spelled.extend(counted.iter().map(|c| c.as_str()));
            for w in &words {
                assert!(
                    spelled.contains(&w.as_str()),
                    "{name}: unexpected status {w:?}"
                );
            }
        }
    }

    /// Every variant's label, asserted individually.
    ///
    /// This is the link the wrapper-level `ALL_ERROR_TYPES` mirror in
    /// `tests/meeting_creation_metrics_integration.rs` cannot cover: that test
    /// hands the recording wrapper a string literal, so it would still pass if
    /// this mapping changed underneath it (@observability, O-7).
    #[test]
    fn metric_label_per_variant() {
        assert_eq!(
            MeetingRefusal::OrganizationNotProvisioned.metric_label(),
            "org_not_provisioned"
        );
        assert_eq!(
            MeetingRefusal::OrganizationInactive.metric_label(),
            "org_inactive"
        );
        assert_eq!(
            MeetingRefusal::CapacityExhausted.metric_label(),
            "org_limit"
        );
    }

    /// The SQL `CASE` discriminants and the metric label values are the same
    /// strings. That makes either side greppable from the other, but it also
    /// means a future edit that bypassed `metric_label()` and passed the raw
    /// discriminant into a label position would emit exactly the right value
    /// and be undetectable by observation. This pins the coincidence as
    /// intentional, so un-aligning either side reds a test (@database).
    #[test]
    fn discriminant_and_metric_label_round_trip() {
        for variant in [
            MeetingRefusal::OrganizationNotProvisioned,
            MeetingRefusal::OrganizationInactive,
            MeetingRefusal::CapacityExhausted,
        ] {
            let label = variant.metric_label();
            assert_eq!(
                MeetingRefusal::from_discriminant(label),
                Some(variant),
                "discriminant {label} must parse back to the variant that emits it"
            );
        }
    }

    #[test]
    fn unknown_discriminant_is_not_a_refusal() {
        assert_eq!(MeetingRefusal::from_discriminant("created"), None);
        assert_eq!(MeetingRefusal::from_discriminant("cap_exhausted"), None);
        assert_eq!(MeetingRefusal::from_discriminant(""), None);
    }

    #[test]
    fn unique_violation_on_meeting_code_is_retryable() {
        assert_eq!(
            classify_insert_error(Some("23505"), Some("meetings_org_code_unique")),
            InsertErrorClass::MeetingCodeTaken
        );
    }

    /// A unique violation on a *different* constraint must not be retried:
    /// a fresh meeting code cannot clear it, so retrying burns the attempts and
    /// then reports the wrong cause.
    #[test]
    fn unique_violation_on_other_constraint_is_not_retryable() {
        assert_eq!(
            classify_insert_error(Some("23505"), Some("meetings_pkey")),
            InsertErrorClass::Other
        );
    }

    #[test]
    fn non_unique_violations_are_not_retryable() {
        // Foreign-key violation on the constraint we do retry on: the SQLSTATE
        // half of the pair is load-bearing, not decoration.
        assert_eq!(
            classify_insert_error(Some("23503"), Some("meetings_org_code_unique")),
            InsertErrorClass::Other
        );
        assert_eq!(
            classify_insert_error(Some("23505"), None),
            InsertErrorClass::Other
        );
        assert_eq!(classify_insert_error(None, None), InsertErrorClass::Other);
    }
}
