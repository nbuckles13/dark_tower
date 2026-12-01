// Every `#[sqlx::test]` is current_thread; `MetricAssertion` is thread-bound,
// so that pinning is LOAD-BEARING for the metric assertions below.
//
//! ADR-0010 §3 meeting release: every `meetings` row the org cap counts
//! (`scheduled|active`) reaches an uncounted state (`ended|cancelled`) within
//! a stated, config-driven bound, on every path, and the cap recovers.
//!
//! Each path is proved WITHOUT a fresh org: the org is filled to its cap,
//! a create is refused (positive control), the meeting is released through
//! THAT path only, the row is still there with its terminal status (marked,
//! never deleted), and a create in the SAME org then succeeds.
//!
//! Paths are driven through production code: the real
//! `McService::notify_meeting_ended` gRPC handler (path 1), the cleanup
//! task's `run_cleanup` with real config shapes (paths 2 and 3), and the join
//! lifecycle service (`MeetingLifecycleService::admit_and_assign`). Time is
//! moved by backdating DB timestamps, never by sleeping.
//!
//! Also here: the sweeps' safety negatives (a meeting whose MC still
//! heartbeats is never touched), bounds just inside / just outside, the
//! join decision table at the service (members-only re-admission), the
//! security S1 clamp (year 9999), and the lock-order races (two
//! connections, explicit transactions, a bounded "is blocked" probe).

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/mod.rs"]
mod test_common;

use ::common::observability::testing::MetricAssertion;
use chrono::{DateTime, Utc};
use gc_service::config::{AssignmentCleanupConfig, MeetingReleaseConfig};
use gc_service::errors::GcError;
use gc_service::grpc::McService;
use gc_service::models::MeetingRow;
use gc_service::models::MeetingStatus;
use gc_service::observability::metrics::MeetingReleasePath;
use gc_service::repositories::meeting_assignments::MEETING_HELD_SQL;
use gc_service::repositories::meetings::{ReadmitOutcome, SweepPath};
use gc_service::repositories::{
    map_row_to_meeting, AssignmentId, AtomicAssignOutcome, CreateMeetingOutcome,
    EndAssignmentOutcome, HealthStatus, McCandidate, MeetingAssignmentsRepository,
    MeetingControllersRepository, MeetingRefusal, MeetingsRepository,
};
use gc_service::routes::AppState;
use gc_service::services::meeting_lifecycle::{JoinContext, MeetingLifecycleService};
use gc_service::services::MockMcClient;
use gc_service::tasks::assignment_cleanup::run_cleanup;
use gc_test_utils::{meeting_status, seed_org, seed_user};
use proto_gen::dark_tower::internal::v1::global_controller_service_server::GlobalControllerService;
use proto_gen::dark_tower::internal::v1::{NotifyMeetingEndedOutcome, NotifyMeetingEndedRequest};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use test_common::mc_grpc::mc_app_state;
use tonic::Request;
use uuid::Uuid;

const MC: &str = "mc-release-1";
const CAP: i32 = 2;
const LOCK: Duration = Duration::from_millis(2000);
/// Lock wait for the second writer in the interleaving tests: far longer
/// than the probe needs, so the test observes blocking, never a timeout.
const RACE_LOCK: Duration = Duration::from_secs(60);
const STALENESS: Duration = Duration::from_secs(30);
const GRACE: Duration = Duration::from_secs(60);
const EXPIRY: Duration = Duration::from_secs(86_400);
const HORIZON: Duration = Duration::from_secs(30 * 86_400);
const RELEASES: &str = "gc_meeting_releases_total";

// ============================================================================
// Rig
// ============================================================================

/// An `AppState` over the pool, a healthy MC and two fresh MHs in its
/// region, and an accepting mock MC client.
struct Rig {
    pool: PgPool,
    state: Arc<AppState>,
    mc: Arc<MockMcClient>,
}

impl Rig {
    async fn new(pool: &PgPool) -> Self {
        let state = mc_app_state(pool.clone(), None);
        let region = state.config.region.clone();
        MeetingControllersRepository::register_mc(
            pool,
            MC,
            &region,
            &format!("https://{MC}.example.com:50051"),
            Some(&format!("https://{MC}.example.com:443")),
            100,
            1000,
        )
        .await
        .expect("register mc");
        MeetingControllersRepository::update_heartbeat(pool, MC, 0, 0, HealthStatus::Healthy)
            .await
            .expect("mc heartbeat");
        for mh in ["mh-release-1", "mh-release-2"] {
            test_common::mh_registry::seed(pool, mh, &region, "healthy", 0).await;
        }
        Self {
            pool: pool.clone(),
            state,
            mc: Arc::new(MockMcClient::accepting()),
        }
    }

    fn region(&self) -> &str {
        &self.state.config.region
    }

    fn ctx(&self) -> JoinContext<'_> {
        JoinContext {
            pool: &self.pool,
            mc_client: self.mc.clone(),
            region: &self.state.config.region,
            gc_id: "gc-test",
            mh_registry: &self.state.config.mh_registry,
            mc_assignment: &self.state.config.mc_assignment,
            meeting_release: &self.state.config.meeting_release,
        }
    }

    /// Join `meeting_id` as a same-org member (`same_org`) or not, from its
    /// CURRENT row (the lifecycle service reads the status it is handed).
    async fn join(&self, meeting_id: Uuid, same_org: bool) -> Result<(), GcError> {
        let row = meeting_row(&self.pool, meeting_id).await;
        MeetingLifecycleService::admit_and_assign(&self.ctx(), &row, same_org)
            .await
            .map(|_| ())
    }

    /// Send `NotifyMeetingEnded` for the meeting's live row in this region,
    /// through the real gRPC handler.
    async fn notify(&self, meeting_id: Uuid) -> NotifyMeetingEndedOutcome {
        self.notify_region(meeting_id, &self.state.config.region.clone())
            .await
    }

    async fn notify_region(&self, meeting_id: Uuid, region: &str) -> NotifyMeetingEndedOutcome {
        let (controller, id): (String, Uuid) = sqlx::query_as(
            "SELECT meeting_controller_id, assignment_id FROM meeting_assignments \
             WHERE meeting_id = $1 AND region = $2",
        )
        .bind(meeting_id.to_string())
        .bind(region)
        .fetch_one(&self.pool)
        .await
        .expect("assignment row");
        self.notify_with(meeting_id, region, &controller, &id.to_string())
            .await
    }

    async fn notify_with(
        &self,
        meeting_id: Uuid,
        region: &str,
        controller: &str,
        assignment_id: &str,
    ) -> NotifyMeetingEndedOutcome {
        let resp = McService::new(self.state.clone())
            .notify_meeting_ended(Request::new(NotifyMeetingEndedRequest {
                meeting_id: meeting_id.to_string(),
                region: region.to_string(),
                controller_id: controller.to_string(),
                assignment_id: assignment_id.to_string(),
            }))
            .await
            .expect("notify succeeds")
            .into_inner();
        NotifyMeetingEndedOutcome::try_from(resp.outcome).expect("known outcome")
    }
}

/// The meeting-release config under test: the shipped batching, with the
/// bounds these tests are ABOUT set explicitly.
fn release_cfg() -> MeetingReleaseConfig {
    MeetingReleaseConfig {
        unstarted_expiry: EXPIRY,
        max_schedule_ahead: HORIZON,
        orphan_grace: GRACE,
        lock_timeout: LOCK,
        ..gc_test_utils::reference_meeting_release()
    }
}

fn cleanup_cfg() -> AssignmentCleanupConfig {
    AssignmentCleanupConfig {
        check_interval_seconds: 10,
        inactivity_hours: 1,
        retention_days: 7,
    }
}

/// One cleanup tick (all four steps), as the task runs it.
async fn tick(pool: &PgPool) {
    run_cleanup(pool, &cleanup_cfg(), &release_cfg(), STALENESS).await;
}

/// Create a meeting in `org` through the cap-gated repository writer.
async fn create(
    pool: &PgPool,
    org: Uuid,
    user: Uuid,
    scheduled: Option<DateTime<Utc>>,
) -> CreateMeetingOutcome {
    create_waiting(pool, org, user, scheduled, LOCK).await
}

/// [`create`] with an explicit lock wait (the race tests use [`RACE_LOCK`]
/// so a slow "is blocked" probe can never turn into a lock timeout).
async fn create_waiting(
    pool: &PgPool,
    org: Uuid,
    user: Uuid,
    scheduled: Option<DateTime<Utc>>,
    lock_timeout: Duration,
) -> CreateMeetingOutcome {
    let code = Uuid::new_v4().simple().to_string()[..12].to_string();
    MeetingsRepository::create_meeting_with_limit_check(
        pool,
        org,
        user,
        "Release",
        &code,
        "secret",
        10,
        true,
        false,
        false,
        false,
        false,
        false,
        scheduled,
        lock_timeout,
    )
    .await
    .expect("create statement")
}

async fn created(pool: &PgPool, org: Uuid, user: Uuid) -> Uuid {
    created_id(create(pool, org, user, None).await)
}

/// The created meeting's id; fails the test on any other outcome.
fn created_id(outcome: CreateMeetingOutcome) -> Uuid {
    assert!(
        matches!(outcome, CreateMeetingOutcome::Created(_)),
        "expected Created, got {outcome:?}"
    );
    match outcome {
        CreateMeetingOutcome::Created(row) => row.meeting_id,
        _ => Uuid::nil(),
    }
}

/// The org is at its cap: a create is refused (the positive control).
async fn assert_at_cap(pool: &PgPool, org: Uuid, user: Uuid) {
    assert!(
        matches!(
            create(pool, org, user, None).await,
            CreateMeetingOutcome::Refused(MeetingRefusal::CapacityExhausted)
        ),
        "positive control: the org must be at its cap before the release"
    );
}

/// The cap recovered: a create in the SAME org succeeds.
async fn assert_cap_recovered(pool: &PgPool, org: Uuid, user: Uuid) {
    assert!(
        matches!(
            create(pool, org, user, None).await,
            CreateMeetingOutcome::Created(_)
        ),
        "the cap must be released"
    );
}

async fn status(pool: &PgPool, id: Uuid) -> String {
    meeting_status(pool, id)
        .await
        .expect("row is marked, never deleted")
}

async fn meeting_row(pool: &PgPool, id: Uuid) -> MeetingRow {
    let row = sqlx::query("SELECT * FROM meetings WHERE meeting_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("meeting row");
    map_row_to_meeting(row).expect("decode")
}

/// The trigger forces `updated_at = NOW()` on every UPDATE; tests that move
/// a meeting's last sign of life into the past disable it in this test's
/// own database (`sqlx::test` databases are per test).
async fn backdate_updated_at(pool: &PgPool, id: Uuid, secs: i64) {
    sqlx::query("ALTER TABLE meetings DISABLE TRIGGER update_meetings_updated_at")
        .execute(pool)
        .await
        .expect("disable trigger");
    sqlx::query(
        "UPDATE meetings SET updated_at = NOW() - ($2 || ' seconds')::INTERVAL WHERE meeting_id = $1",
    )
    .bind(id)
    .bind(secs.to_string())
    .execute(pool)
    .await
    .expect("backdate updated_at");
    sqlx::query("ALTER TABLE meetings ENABLE TRIGGER update_meetings_updated_at")
        .execute(pool)
        .await
        .expect("enable trigger");
}

async fn backdate_created(pool: &PgPool, id: Uuid, secs: i64, scheduled: Option<DateTime<Utc>>) {
    sqlx::query(
        "UPDATE meetings SET created_at = NOW() - ($2 || ' seconds')::INTERVAL, \
         scheduled_start_time = $3 WHERE meeting_id = $1",
    )
    .bind(id)
    .bind(secs.to_string())
    .bind(scheduled)
    .execute(pool)
    .await
    .expect("backdate created_at");
}

async fn age_mc_heartbeat(pool: &PgPool, mc: &str, secs: i64) {
    sqlx::query(
        "UPDATE meeting_controllers SET last_heartbeat_at = NOW() - ($2 || ' seconds')::INTERVAL \
         WHERE controller_id = $1",
    )
    .bind(mc)
    .bind(secs.to_string())
    .execute(pool)
    .await
    .expect("age heartbeat");
}

async fn set_mc_status(pool: &PgPool, mc: &str, status: &str) {
    sqlx::query("UPDATE meeting_controllers SET health_status = $2 WHERE controller_id = $1")
        .bind(mc)
        .bind(status)
        .execute(pool)
        .await
        .expect("mc status");
}

async fn live_rows(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM meeting_assignments WHERE meeting_id = $1 AND ended_at IS NULL",
    )
    .bind(id.to_string())
    .fetch_one(pool)
    .await
    .expect("count rows")
}

/// An org at cap with `CAP` meetings and a member user.
async fn full_org(pool: &PgPool) -> (Uuid, Uuid, Vec<Uuid>) {
    let org = seed_org(pool, CAP).await;
    let user = seed_user(pool, org).await;
    let mut ids = Vec::new();
    for _ in 0..CAP {
        ids.push(created(pool, org, user).await);
    }
    assert_at_cap(pool, org, user).await;
    (org, user, ids)
}

/// Wait (bounded) until some backend is waiting on a lock: the "is blocked"
/// probe for the interleaving tests.
async fn wait_until_blocked(pool: &PgPool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
             AND datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .expect("pg_stat_activity");
        if waiting > 0 {
            return;
        }
        assert!(Instant::now() < deadline, "the second writer never blocked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ============================================================================
// Path 1: NotifyMeetingEnded
// ============================================================================

/// Path 1 cap recovery: a fenced `Ended` notify releases the meeting
/// (`active -> ended`) in the notify's own transaction.
#[sqlx::test(migrations = "../../migrations")]
async fn path1_notify_releases_the_cap(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (org, user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    assert_eq!(status(&pool, ids[0]).await, "active");
    assert_at_cap(&pool, org, user).await;

    let snap = MetricAssertion::snapshot();
    assert_eq!(rig.notify(ids[0]).await, NotifyMeetingEndedOutcome::Ended);

    assert_eq!(status(&pool, ids[0]).await, "ended");
    let row = meeting_row(&pool, ids[0]).await;
    assert!(row.actual_end_time.is_some(), "the end is recorded");
    snap.counter(RELEASES)
        .with_labels(&[("path", MeetingReleasePath::Notify.label())])
        .assert_delta(1);
    assert_cap_recovered(&pool, org, user).await;
}

/// A fenced (wrong incarnation) notify releases nothing; a duplicate notify
/// on an already-ended meeting is a no-op (no error, no regression).
#[sqlx::test(migrations = "../../migrations")]
async fn path1_fenced_and_duplicate_notifies_release_nothing(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (org, user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    let region = rig.region().to_string();

    let snap = MetricAssertion::snapshot();
    let foreign = AssignmentId::new_v4().to_string();
    assert_eq!(
        rig.notify_with(ids[0], &region, MC, &foreign).await,
        NotifyMeetingEndedOutcome::NotCurrent,
        "a notify for another incarnation is fenced"
    );
    assert_eq!(status(&pool, ids[0]).await, "active");
    snap.counter(RELEASES)
        .with_labels(&[("path", MeetingReleasePath::Notify.label())])
        .assert_delta(0);
    assert_at_cap(&pool, org, user).await;

    assert_eq!(rig.notify(ids[0]).await, NotifyMeetingEndedOutcome::Ended);
    assert_eq!(
        rig.notify(ids[0]).await,
        NotifyMeetingEndedOutcome::NotCurrent
    );
    assert_eq!(status(&pool, ids[0]).await, "ended", "no regression");
}

/// Multi-region (security S3): ending one region's row of a meeting still
/// live in another region releases nothing; ending the last one releases it.
#[sqlx::test(migrations = "../../migrations")]
async fn path1_releases_only_when_no_region_is_live(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (_org, _user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    // A second region's live row (its MC elsewhere).
    test_common::mc_grpc::seed_mc(&pool, "mc-eu", "eu-west-1").await;
    test_common::mc_grpc::seed_assignment(&pool, &ids[0].to_string(), "mc-eu", "eu-west-1", false)
        .await;

    assert_eq!(rig.notify(ids[0]).await, NotifyMeetingEndedOutcome::Ended);
    assert_eq!(
        status(&pool, ids[0]).await,
        "active",
        "another region's live row keeps the meeting counted"
    );

    assert_eq!(
        rig.notify_region(ids[0], "eu-west-1").await,
        NotifyMeetingEndedOutcome::Ended
    );
    assert_eq!(status(&pool, ids[0]).await, "ended");
}

// ============================================================================
// Path 2: dead MC / failed assignment (orphan sweep)
// ============================================================================

/// Path 2 cap recovery: the meeting's MC stopped heartbeating more than the
/// grace ago and nobody re-joined, so the sweep ends it.
#[sqlx::test(migrations = "../../migrations")]
async fn path2_dead_mc_releases_the_cap(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (org, user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    backdate_updated_at(&pool, ids[0], GRACE.as_secs() as i64 + 30).await;
    age_mc_heartbeat(&pool, MC, GRACE.as_secs() as i64 + 5).await;
    assert_at_cap(&pool, org, user).await;

    let snap = MetricAssertion::snapshot();
    tick(&pool).await;

    assert_eq!(status(&pool, ids[0]).await, "ended");
    snap.counter(RELEASES)
        .with_labels(&[("path", MeetingReleasePath::Orphaned.label())])
        .assert_delta(1);
    assert_cap_recovered(&pool, org, user).await;
}

/// THE SAFETY PROPERTY: a meeting whose MC still heartbeats is never ended
/// by the sweep, however old, whatever the MC's `health_status`.
#[sqlx::test(migrations = "../../migrations")]
async fn path2_never_touches_a_meeting_whose_mc_heartbeats(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (_org, _user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    backdate_updated_at(&pool, ids[0], 30 * 86_400).await;

    let snap = MetricAssertion::snapshot();
    for health in ["healthy", "degraded", "draining", "pending", "unhealthy"] {
        set_mc_status(&pool, MC, health).await;
        tick(&pool).await;
        assert_eq!(status(&pool, ids[0]).await, "active", "MC {health}");
    }
    snap.counter(RELEASES)
        .with_labels(&[("path", MeetingReleasePath::Orphaned.label())])
        .assert_delta(0);
}

/// Bound: a dead MC whose last heartbeat is just inside the grace keeps the
/// meeting; just outside releases it.
#[sqlx::test(migrations = "../../migrations")]
async fn path2_grace_boundary(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (_org, _user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    backdate_updated_at(&pool, ids[0], GRACE.as_secs() as i64 + 300).await;

    // Dead (past staleness) but inside the grace.
    age_mc_heartbeat(&pool, MC, GRACE.as_secs() as i64 - 10).await;
    tick(&pool).await;
    assert_eq!(status(&pool, ids[0]).await, "active", "inside the grace");

    age_mc_heartbeat(&pool, MC, GRACE.as_secs() as i64 + 10).await;
    tick(&pool).await;
    assert_eq!(status(&pool, ids[0]).await, "ended", "outside the grace");
}

/// A recent write to the meeting (admission, assignment, host PATCH) keeps
/// it inside the grace even when its MC is long dead: the bound runs from
/// the LATER of the MC's last heartbeat and the meeting's last write.
#[sqlx::test(migrations = "../../migrations")]
async fn path2_grace_runs_from_the_meetings_last_write(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (_org, _user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    age_mc_heartbeat(&pool, MC, 3600).await;
    backdate_updated_at(&pool, ids[0], GRACE.as_secs() as i64 - 10).await;
    tick(&pool).await;
    assert_eq!(status(&pool, ids[0]).await, "active");
}

/// A meeting re-pointed to a LIVE MC after its first MC died is not
/// released (the join failover is the "reassigned within the grace").
#[sqlx::test(migrations = "../../migrations")]
async fn path2_reassigned_meeting_is_not_released(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let (_org, _user, ids) = full_org(&pool).await;
    rig.join(ids[0], true).await.expect("join");
    // MC dies; a second, live MC appears; the next join fails the row over.
    age_mc_heartbeat(&pool, MC, 3600).await;
    MeetingControllersRepository::register_mc(
        &pool,
        "mc-release-2",
        rig.region(),
        "https://mc-release-2.example.com:50051",
        Some("https://mc-release-2.example.com:443"),
        100,
        1000,
    )
    .await
    .unwrap();
    MeetingControllersRepository::update_heartbeat(
        &pool,
        "mc-release-2",
        0,
        0,
        HealthStatus::Healthy,
    )
    .await
    .unwrap();
    rig.join(ids[0], true).await.expect("failover join");
    backdate_updated_at(&pool, ids[0], 3600).await;
    tick(&pool).await;
    assert_eq!(status(&pool, ids[0]).await, "active");
}

/// The orphan an admission can leave: admitted (`active`) but the MC
/// assignment failed, so no row exists. Released after the grace; kept
/// inside it.
#[sqlx::test(migrations = "../../migrations")]
async fn path2_releases_an_admission_whose_assignment_failed(pool: PgPool) {
    let (org, user, ids) = full_org(&pool).await;
    assert!(MeetingsRepository::admit_meeting(&pool, ids[0])
        .await
        .unwrap());
    assert!(MeetingsRepository::admit_meeting(&pool, ids[1])
        .await
        .unwrap());
    backdate_updated_at(&pool, ids[0], GRACE.as_secs() as i64 + 5).await;
    backdate_updated_at(&pool, ids[1], GRACE.as_secs() as i64 - 10).await;

    tick(&pool).await;
    assert_eq!(status(&pool, ids[0]).await, "ended", "past the grace");
    assert_eq!(status(&pool, ids[1]).await, "active", "inside the grace");
    assert_cap_recovered(&pool, org, user).await;
}

// ============================================================================
// Path 3: never activated (unstarted sweep)
// ============================================================================

/// Path 3 cap recovery: meetings nobody ever joined are cancelled once
/// `COALESCE(scheduled_start_time, created_at)` is older than the expiry
/// (one by `created_at`, one by a past `scheduled_start_time`).
#[sqlx::test(migrations = "../../migrations")]
async fn path3_unstarted_meetings_release_the_cap(pool: PgPool) {
    let (org, user, ids) = full_org(&pool).await;
    let expiry = EXPIRY.as_secs() as i64;
    backdate_created(&pool, ids[0], expiry + 5, None).await;
    let past = Utc::now() - chrono::Duration::seconds(expiry + 5);
    backdate_created(&pool, ids[1], 60, Some(past)).await;

    let snap = MetricAssertion::snapshot();
    tick(&pool).await;

    assert_eq!(status(&pool, ids[0]).await, "cancelled");
    assert_eq!(status(&pool, ids[1]).await, "cancelled");
    snap.counter(RELEASES)
        .with_labels(&[("path", MeetingReleasePath::UnstartedExpired.label())])
        .assert_delta(2);
    assert_cap_recovered(&pool, org, user).await;
}

/// Bound and negatives: just inside the expiry is kept; a future
/// `scheduled_start_time` keeps an old row; a `scheduled` row older than the
/// expiry whose MC still heartbeats (a meeting joined through a pre-fix
/// replica) is never cancelled (ops O1).
#[sqlx::test(migrations = "../../migrations")]
async fn path3_boundaries_and_live_mc_negative(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, 10).await;
    let user = seed_user(&pool, org).await;
    let expiry = EXPIRY.as_secs() as i64;

    let inside = created(&pool, org, user).await;
    backdate_created(&pool, inside, expiry - 60, None).await;
    let future = created(&pool, org, user).await;
    let soon = Utc::now() + chrono::Duration::days(1);
    backdate_created(&pool, future, expiry * 3, Some(soon)).await;
    let live = created(&pool, org, user).await;
    backdate_created(&pool, live, expiry * 3, None).await;
    test_common::mc_grpc::seed_assignment(&pool, &live.to_string(), MC, rig.region(), false).await;

    tick(&pool).await;
    assert_eq!(
        status(&pool, inside).await,
        "scheduled",
        "inside the expiry"
    );
    assert_eq!(status(&pool, future).await, "scheduled", "future start");
    assert_eq!(
        status(&pool, live).await,
        "scheduled",
        "MC still heartbeats"
    );
}

/// Security S1 / M1: a legacy row scheduled for year 9999 (written before
/// create validated the field) is cancelled at `created_at + horizon +
/// expiry`, not in 9999; a row just inside that bound is kept.
#[sqlx::test(migrations = "../../migrations")]
async fn path3_far_future_schedule_is_clamped_to_the_horizon(pool: PgPool) {
    let org = seed_org(&pool, 10).await;
    let user = seed_user(&pool, org).await;
    let bound = (HORIZON + EXPIRY).as_secs() as i64;
    let y9999 = DateTime::parse_from_rfc3339("9999-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let past_bound = created(&pool, org, user).await;
    backdate_created(&pool, past_bound, bound + 10, Some(y9999)).await;
    let inside = created(&pool, org, user).await;
    backdate_created(&pool, inside, bound - 60, Some(y9999)).await;

    tick(&pool).await;
    assert_eq!(status(&pool, past_bound).await, "cancelled");
    assert_eq!(status(&pool, inside).await, "scheduled");
}

/// Create refuses `scheduled_start_time` outside `[now - expiry, now +
/// horizon]` at the HTTP layer (models test pins the window); here, the
/// abuse case end to end: cap-many meetings scheduled at the horizon hold the
/// cap until horizon + expiry and no longer.
#[sqlx::test(migrations = "../../migrations")]
async fn path3_cap_many_at_the_horizon_release_at_horizon_plus_expiry(pool: PgPool) {
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let horizon_start = Utc::now() + chrono::Duration::from_std(HORIZON).unwrap();
    let mut ids = Vec::new();
    for _ in 0..CAP {
        ids.push(created_id(
            create(&pool, org, user, Some(horizon_start)).await,
        ));
    }
    assert_at_cap(&pool, org, user).await;
    tick(&pool).await;
    assert_at_cap(&pool, org, user).await;
    // Time passes: the start was horizon ahead of creation, and the expiry
    // has run since it.
    let bound = (HORIZON + EXPIRY).as_secs() as i64 + 10;
    for id in &ids {
        let start = Utc::now() - chrono::Duration::seconds(EXPIRY.as_secs() as i64 + 10);
        backdate_created(&pool, *id, bound, Some(start)).await;
    }
    tick(&pool).await;
    assert_cap_recovered(&pool, org, user).await;
}

// ============================================================================
// Join decision table (service level) and re-admission
// ============================================================================

/// A same-org member re-joining an ended meeting re-admits it: counted
/// again, `actual_end_time` cleared, a new incarnation assigned.
#[sqlx::test(migrations = "../../migrations")]
async fn member_rejoin_of_an_ended_meeting_readmits_it(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    rig.join(m, true).await.unwrap();
    rig.notify(m).await;
    assert_eq!(status(&pool, m).await, "ended");

    let snap = MetricAssertion::snapshot();
    rig.join(m, true).await.expect("member re-join");
    snap.counter("gc_meeting_readmissions_total")
        .with_labels(&[("outcome", "admitted")])
        .assert_delta(1);
    assert_eq!(status(&pool, m).await, "active");
    assert!(meeting_row(&pool, m).await.actual_end_time.is_none());
    assert_eq!(live_rows(&pool, m).await, 1, "a new incarnation");
}

/// At cap, a member's re-join of an ended meeting is refused with the
/// create cause, and the meeting stays `ended` (never counted).
#[sqlx::test(migrations = "../../migrations")]
async fn member_rejoin_at_cap_is_refused_and_stays_ended(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    rig.join(m, true).await.unwrap();
    rig.notify(m).await;
    for _ in 0..CAP {
        created(&pool, org, user).await;
    }
    let snap = MetricAssertion::snapshot();
    let err = rig.join(m, true).await.unwrap_err();
    assert!(matches!(err, GcError::OrgMeetingLimitExceeded), "{err:?}");
    snap.counter("gc_meeting_readmissions_total")
        .with_labels(&[("outcome", "refused")])
        .assert_delta(1);
    assert_eq!(status(&pool, m).await, "ended");
}

/// An inactive org's member cannot re-admit: refused with the cause create
/// gives an inactive org (security L2/R3: re-read under the lock).
#[sqlx::test(migrations = "../../migrations")]
async fn member_rejoin_in_an_inactive_org_is_refused(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    rig.join(m, true).await.unwrap();
    rig.notify(m).await;
    sqlx::query("UPDATE organizations SET is_active = false WHERE org_id = $1")
        .bind(org)
        .execute(&pool)
        .await
        .unwrap();
    let err = rig.join(m, true).await.unwrap_err();
    assert!(matches!(err, GcError::OrgInactive), "{err:?}");
    assert_eq!(status(&pool, m).await, "ended");
}

/// Security CHANGE 1: a guest or external user joining an ENDED meeting
/// gets the generic not-found and the meeting stays `ended` (no cap write,
/// no capacity signal), even when the org has room.
#[sqlx::test(migrations = "../../migrations")]
async fn non_member_rejoin_of_an_ended_meeting_is_not_found(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    rig.join(m, true).await.unwrap();
    rig.notify(m).await;

    let snap = MetricAssertion::snapshot();
    let err = rig.join(m, false).await.unwrap_err();
    assert!(matches!(err, GcError::NotFound(_)), "{err:?}");
    assert_eq!(status(&pool, m).await, "ended");
    snap.counter("gc_meeting_readmissions_total")
        .assert_delta(0);
}

/// `cancelled` is terminal for everyone, and admission never flips it back.
#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_is_terminal(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    backdate_created(&pool, m, EXPIRY.as_secs() as i64 + 5, None).await;
    tick(&pool).await;
    assert_eq!(status(&pool, m).await, "cancelled");

    for same_org in [true, false] {
        let err = rig.join(m, same_org).await.unwrap_err();
        assert!(matches!(err, GcError::NotFound(_)), "{err:?}");
    }
    assert!(!MeetingsRepository::admit_meeting(&pool, m).await.unwrap());
    assert_eq!(status(&pool, m).await, "cancelled");
}

/// First activation sets `actual_start_time`; a later admission keeps it.
#[sqlx::test(migrations = "../../migrations")]
async fn first_activation_sets_the_start_time_once(pool: PgPool) {
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    assert!(MeetingsRepository::admit_meeting(&pool, m).await.unwrap());
    let first = meeting_row(&pool, m).await.actual_start_time.unwrap();
    assert!(MeetingsRepository::admit_meeting(&pool, m).await.unwrap());
    assert_eq!(
        meeting_row(&pool, m).await.actual_start_time.unwrap(),
        first
    );
}

// ============================================================================
// Races (two connections, explicit transactions, bounded "is blocked" probe)
// ============================================================================

/// CHANGE 2 / paired-database B: a notify ends the meeting between
/// admission and the assignment write. The write blocks on the meetings
/// row, then finds it `ended`: `MeetingClosed`, no live row, the status is
/// not resurrected and the org count never exceeds its cap.
#[sqlx::test(migrations = "../../migrations")]
async fn end_between_admission_and_assignment_writes_no_row(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, 1).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    assert!(MeetingsRepository::admit_meeting(&pool, m).await.unwrap());

    // "The notify": holds the meetings row and ends the meeting, uncommitted.
    let mut end = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE meetings SET status = 'ended', actual_end_time = NOW() WHERE meeting_id = $1",
    )
    .bind(m)
    .execute(&mut *end)
    .await
    .unwrap();

    let assign_pool = pool.clone();
    let region = rig.region().to_string();
    let assign = tokio::spawn(async move {
        let candidate = McCandidate {
            controller_id: MC.to_string(),
            grpc_endpoint: format!("https://{MC}.example.com:50051"),
            webtransport_endpoint: None,
            load_ratio: 0.0,
        };
        MeetingAssignmentsRepository::atomic_assign(
            &assign_pool,
            &m.to_string(),
            &region,
            &candidate,
            "gc-test",
            AssignmentId::new_v4(),
            STALENESS,
            Instant::now() + Duration::from_secs(20),
        )
        .await
    });
    wait_until_blocked(&pool).await;
    end.commit().await.unwrap();

    let outcome = assign.await.unwrap().unwrap();
    assert!(
        matches!(outcome, AtomicAssignOutcome::MeetingClosed),
        "{outcome:?}"
    );
    assert_eq!(live_rows(&pool, m).await, 0);
    assert_eq!(status(&pool, m).await, "ended");
    // The freed slot is usable, and the count never exceeded the cap.
    assert_cap_recovered(&pool, org, user).await;
    assert_at_cap(&pool, org, user).await;
}

/// The orphan sweep racing a writer that holds the meeting's row, uncommitted.
/// `bump` is the holder's statement. Returns what the sweep released.
async fn sweep_against_a_held_meeting(
    pool: &PgPool,
    holder_sql: &'static str,
) -> (Uuid, Vec<Uuid>) {
    let org = seed_org(pool, CAP).await;
    let user = seed_user(pool, org).await;
    let m = created(pool, org, user).await;
    assert!(MeetingsRepository::admit_meeting(pool, m).await.unwrap());
    backdate_updated_at(pool, m, GRACE.as_secs() as i64 + 60).await;

    let mut holder = pool.begin().await.unwrap();
    sqlx::query(holder_sql)
        .bind(m)
        .execute(&mut *holder)
        .await
        .unwrap();

    let sweep_pool = pool.clone();
    let sweep = tokio::spawn(async move {
        let config = MeetingReleaseConfig {
            lock_timeout: RACE_LOCK,
            ..release_cfg()
        };
        MeetingsRepository::sweep_meetings(&sweep_pool, SweepPath::Orphaned, &config, STALENESS)
            .await
    });
    wait_until_blocked(pool).await;
    holder.commit().await.unwrap();
    (m, sweep.await.unwrap().unwrap().released)
}

/// The reverse order: an assignment write holds the meetings row (its
/// load-bearing `updated_at` bump, the production statement) while the
/// orphan sweep runs. The sweep waits, re-checks the bumped `updated_at` on
/// the outer row, and skips it.
#[sqlx::test(migrations = "../../migrations")]
async fn sweep_skips_a_meeting_an_assignment_is_writing(pool: PgPool) {
    let (m, released) = sweep_against_a_held_meeting(&pool, MEETING_HELD_SQL).await;
    assert!(released.is_empty(), "{released:?}");
    assert_eq!(status(&pool, m).await, "active");
}

/// Positive control (paired-database D2b): the SAME interleaving with a
/// holder that locks the row WITHOUT bumping `updated_at`. The sweep then
/// releases it, so the outer `updated_at` re-check is what protects the
/// meeting above, and that race test can fail.
#[sqlx::test(migrations = "../../migrations")]
async fn sweep_releases_a_held_meeting_whose_writer_does_not_bump(pool: PgPool) {
    let (m, released) = sweep_against_a_held_meeting(
        &pool,
        "SELECT 1 FROM meetings WHERE meeting_id = $1 FOR UPDATE",
    )
    .await;
    assert_eq!(released, vec![m]);
    assert_eq!(status(&pool, m).await, "ended");
}

/// Paired-database D2a: the bump is in the PRODUCTION assignment write.
/// `atomic_assign` moves a backdated `updated_at` to now.
#[sqlx::test(migrations = "../../migrations")]
async fn atomic_assign_bumps_the_meetings_updated_at(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    assert!(MeetingsRepository::admit_meeting(&pool, m).await.unwrap());
    backdate_updated_at(&pool, m, 3600).await;
    let before: DateTime<Utc> = sqlx::query_scalar("SELECT NOW()")
        .fetch_one(&pool)
        .await
        .unwrap();

    let outcome = MeetingAssignmentsRepository::atomic_assign(
        &pool,
        &m.to_string(),
        rig.region(),
        &McCandidate {
            controller_id: MC.to_string(),
            grpc_endpoint: format!("https://{MC}.example.com:50051"),
            webtransport_endpoint: None,
            load_ratio: 0.0,
        },
        "gc-test",
        AssignmentId::new_v4(),
        STALENESS,
        Instant::now() + Duration::from_secs(20),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, AtomicAssignOutcome::Assigned { written: true, .. }),
        "{outcome:?}"
    );
    let updated: DateTime<Utc> =
        sqlx::query_scalar("SELECT updated_at FROM meetings WHERE meeting_id = $1")
            .bind(m)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        updated >= before,
        "atomic_assign must bump updated_at ({updated} < {before})"
    );
}

/// Paired-database D1: `end_assignment`'s release is a FRESH statement after
/// the meetings-row lock. Region B's assignment holds the meetings row and
/// writes a live region-B row, uncommitted; the region-A notify blocks on
/// the lock, then (after B commits) sees B's row and does NOT release the
/// meeting. A statement-snapshot (CTE-folded) release would not see it.
#[sqlx::test(migrations = "../../migrations")]
async fn notify_release_sees_a_region_committed_under_its_lock(pool: PgPool) {
    let rig = Rig::new(&pool).await;
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let m = created(&pool, org, user).await;
    rig.join(m, true).await.unwrap();
    let (a_controller, a_id): (String, Uuid) = sqlx::query_as(
        "SELECT meeting_controller_id, assignment_id FROM meeting_assignments WHERE meeting_id = $1",
    )
    .bind(m.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    test_common::mc_grpc::seed_mc(&pool, "mc-eu", "eu-west-1").await;

    let mut b = pool.begin().await.unwrap();
    sqlx::query(MEETING_HELD_SQL)
        .bind(m)
        .execute(&mut *b)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO meeting_assignments \
         (meeting_id, meeting_controller_id, region, assigned_by_gc_id, assignment_id) \
         VALUES ($1, 'mc-eu', 'eu-west-1', 'gc-test', gen_random_uuid())",
    )
    .bind(m.to_string())
    .execute(&mut *b)
    .await
    .unwrap();

    let p = pool.clone();
    let region = rig.region().to_string();
    let end = tokio::spawn(async move {
        MeetingAssignmentsRepository::end_assignment(
            &p,
            &m.to_string(),
            &region,
            &a_controller,
            AssignmentId::from_uuid(a_id).unwrap(),
            RACE_LOCK,
        )
        .await
    });
    wait_until_blocked(&pool).await;
    b.commit().await.unwrap();

    let ended = end.await.unwrap().unwrap();
    assert_eq!(ended.outcome, EndAssignmentOutcome::Ended);
    assert!(!ended.meeting_released, "region B is live");
    assert_eq!(status(&pool, m).await, "active");
}

/// Paired-database C1 / security R2 / L4: the org lock serialises the cap
/// writers. A writer holding the org lock inserts the cap-th meeting; a
/// concurrent create blocks on the lock and, counting in a NEW statement
/// after it, is refused. Positive control: the same count read WITHOUT the
/// lock, at the same moment, still sees room (the overshoot the lock
/// prevents), so this test can fail.
#[sqlx::test(migrations = "../../migrations")]
async fn org_lock_serialises_concurrent_creates(pool: PgPool) {
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    created(&pool, org, user).await; // cap - 1

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM organizations WHERE org_id = $1 FOR NO KEY UPDATE")
        .bind(org)
        .execute(&mut *holder)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO meetings (org_id, created_by_user_id, display_name, meeting_code, \
         join_token_secret, status) VALUES ($1, $2, 'held', 'HELD000001', 's', 'scheduled')",
    )
    .bind(org)
    .bind(user)
    .execute(&mut *holder)
    .await
    .unwrap();

    // Positive control: an unlocked count now still sees cap - 1. The
    // counted set comes from the enum (one definition).
    let counted: Vec<&str> = MeetingStatus::ALL
        .into_iter()
        .filter(|s| s.counts_against_cap())
        .map(|s| s.as_str())
        .collect();
    let unlocked: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM meetings WHERE org_id = $1 AND status = ANY($2)")
            .bind(org)
            .bind(&counted)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        unlocked,
        i64::from(CAP) - 1,
        "control: without the lock the count admits"
    );

    let p = pool.clone();
    let contender =
        tokio::spawn(async move { create_waiting(&p, org, user, None, RACE_LOCK).await });
    wait_until_blocked(&pool).await;
    holder.commit().await.unwrap();

    assert!(
        matches!(
            contender.await.unwrap(),
            CreateMeetingOutcome::Refused(MeetingRefusal::CapacityExhausted)
        ),
        "the create that waited for the lock must count the holder's meeting"
    );
}

/// The two cap-gated writers serialise TOGETHER: a re-admission blocked
/// behind a create that takes the last slot is refused.
#[sqlx::test(migrations = "../../migrations")]
async fn org_lock_serialises_readmission_with_create(pool: PgPool) {
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let ended = created(&pool, org, user).await;
    sqlx::query("UPDATE meetings SET status = 'ended' WHERE meeting_id = $1")
        .bind(ended)
        .execute(&pool)
        .await
        .unwrap();
    created(&pool, org, user).await; // cap - 1 counted

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM organizations WHERE org_id = $1 FOR NO KEY UPDATE")
        .bind(org)
        .execute(&mut *holder)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO meetings (org_id, created_by_user_id, display_name, meeting_code, \
         join_token_secret, status) VALUES ($1, $2, 'held', 'HELD000002', 's', 'scheduled')",
    )
    .bind(org)
    .bind(user)
    .execute(&mut *holder)
    .await
    .unwrap();

    let p = pool.clone();
    let readmit = tokio::spawn(async move {
        MeetingsRepository::readmit_meeting(&p, org, ended, RACE_LOCK).await
    });
    wait_until_blocked(&pool).await;
    holder.commit().await.unwrap();

    assert_eq!(
        readmit.await.unwrap().unwrap(),
        ReadmitOutcome::Refused(MeetingRefusal::CapacityExhausted)
    );
    assert_eq!(status(&pool, ended).await, "ended");
}

/// Security L3/R4: a lock wait past `lock_timeout` is the retryable
/// `LockContention` (503), never a refusal and never a not-found.
#[sqlx::test(migrations = "../../migrations")]
async fn lock_timeout_is_lock_contention(pool: PgPool) {
    let org = seed_org(&pool, CAP).await;
    let user = seed_user(&pool, org).await;
    let ended = created(&pool, org, user).await;
    sqlx::query("UPDATE meetings SET status = 'ended' WHERE meeting_id = $1")
        .bind(ended)
        .execute(&pool)
        .await
        .unwrap();

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM organizations WHERE org_id = $1 FOR NO KEY UPDATE")
        .bind(org)
        .execute(&mut *holder)
        .await
        .unwrap();

    let short = Duration::from_millis(100);
    let code = "LOCKTEST0001";
    let created_err = MeetingsRepository::create_meeting_with_limit_check(
        &pool, org, user, "x", code, "s", 10, true, false, false, false, false, false, None, short,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(created_err, GcError::LockContention),
        "{created_err:?}"
    );
    let readmit_err = MeetingsRepository::readmit_meeting(&pool, org, ended, short)
        .await
        .unwrap_err();
    assert!(
        matches!(readmit_err, GcError::LockContention),
        "{readmit_err:?}"
    );
    assert_eq!(created_err.status_code(), 503);
    holder.rollback().await.unwrap();
}

/// The shared fixture is safe to call concurrently (it seeds a fixed org,
/// user and meeting; every unique constraint is absorbed, not just the PK).
#[sqlx::test(migrations = "../../migrations")]
async fn ensure_active_meeting_is_concurrency_safe(pool: PgPool) {
    let id = gc_test_utils::test_meeting_id("fixture-race");
    let barrier = Arc::new(tokio::sync::Barrier::new(10));
    let tasks: Vec<_> = (0..10)
        .map(|_| {
            let (pool, id, barrier) = (pool.clone(), id.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                gc_test_utils::ensure_active_meeting(&pool, &id).await;
            })
        })
        .collect();
    for t in tasks {
        t.await.expect("concurrent seeding must not fail");
    }
    assert_eq!(status(&pool, Uuid::parse_str(&id).unwrap()).await, "active");
}
