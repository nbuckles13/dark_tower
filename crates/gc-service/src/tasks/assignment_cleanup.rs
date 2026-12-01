//! Cleanup background task: ONE task, ONE interval
//! (`GC_CLEANUP_INTERVAL_SECONDS`), four steps per tick. It touches
//! assignment rows (steps 1-2) AND meeting rows (steps 3-4). Each step is
//! logged, counted (`gc_cleanup_step_errors_total{step}`) and timestamped
//! (`gc_cleanup_step_last_success_timestamp_seconds{step}`) on its own, and a
//! failing step never skips the others.
//!
//! 1. ASSIGNMENT BACKSTOP: soft-ends assignments MC never reported ended --
//!    rows whose MC is no longer alive (heartbeat older than
//!    `MC_STALENESS_THRESHOLD_SECONDS`) and that are older than
//!    `GC_INACTIVITY_HOURS`. MC itself ends a meeting and notifies GC
//!    (`NotifyMeetingEnded`) when its last participant leaves or when no
//!    participant connects within MC's join window (ADR-0010 §3); this step
//!    only covers an MC that died before it could. GC has no participant data,
//!    so it never ends a meeting for inactivity. The safety property is the
//!    MC-liveness predicate: a row whose MC still heartbeats is never ended
//!    here, WHATEVER its `health_status` (draining, degraded, re-registered),
//!    so no live meeting can be re-assigned to a second MC by this job. A
//!    notify lost while MC stays alive is not this job's case either: the
//!    notify is incarnation-fenced, so MC retries it until GC answers
//!    (ADR-0010 §3).
//! 2. ASSIGNMENT RETENTION: hard-deletes ended assignments older than
//!    `GC_RETENTION_DAYS` -- the only remover of soft-ended rows.
//! 3. MEETING RELEASE, orphaned (ADR-0010 §3 release path 2; [`super::meeting_release`]):
//!    `active -> ended` for meetings with no live-MC assignment past the
//!    orphan grace.
//! 4. MEETING RELEASE, unstarted (ADR-0010 §3 release path 3): `scheduled -> cancelled`
//!    for meetings never activated within the unstarted expiry. Same safety
//!    property for both: no meeting whose MC still heartbeats is touched.
//!
//! # Graceful Shutdown
//!
//! The task supports graceful shutdown via a cancellation token. When the token
//! is cancelled, the task completes its current iteration and exits cleanly.

pub use crate::config::AssignmentCleanupConfig;
use crate::config::MeetingReleaseConfig;
use crate::observability::metrics::{self, CleanupStep};
use crate::repositories::MeetingAssignmentsRepository;
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, instrument, warn};

/// Start the cleanup background task.
///
/// This task runs in a loop, performing cleanup operations at the configured interval.
/// It will exit gracefully when the cancellation token is triggered.
///
/// # Arguments
///
/// * `pool` - Database connection pool
/// * `config` - Cleanup configuration (interval, backstop age, retention)
/// * `meeting_release` - Meeting-release bounds (steps 3-4)
/// * `mc_staleness` - MC liveness threshold (`MC_STALENESS_THRESHOLD_SECONDS`)
/// * `cancel_token` - Token for graceful shutdown
///
/// # Returns
///
/// Returns when the cancellation token is triggered.
#[instrument(skip_all, name = "gc.task.assignment_cleanup")]
pub async fn start_assignment_cleanup(
    pool: PgPool,
    config: AssignmentCleanupConfig,
    meeting_release: MeetingReleaseConfig,
    mc_staleness: Duration,
    cancel_token: CancellationToken,
) {
    info!(
        target: "gc.task.assignment_cleanup",
        check_interval_seconds = config.check_interval_seconds,
        inactivity_hours = config.inactivity_hours,
        retention_days = config.retention_days,
        orphan_grace_seconds = meeting_release.orphan_grace.as_secs(),
        unstarted_expiry_seconds = meeting_release.unstarted_expiry.as_secs(),
        "Starting assignment cleanup task"
    );

    // Seed every step's last-success gauge with the task start time: never
    // zero (the stalled-step alert would fire at boot), never unset (a step
    // that never succeeds would be silent). It fires after
    // 3 x interval (+ `for:`) only if a step really never succeeds.
    for step in CleanupStep::ALL {
        metrics::set_cleanup_step_success_now(step);
    }

    let mut interval = tokio::time::interval(Duration::from_secs(config.check_interval_seconds));

    loop {
        tokio::select! {
            _ = interval.tick() => {
                run_cleanup(&pool, &config, &meeting_release, mc_staleness).await;
            }
            _ = cancel_token.cancelled() => {
                info!(
                    target: "gc.task.assignment_cleanup",
                    "Assignment cleanup task received shutdown signal, exiting"
                );
                break;
            }
        }
    }

    info!(
        target: "gc.task.assignment_cleanup",
        "Assignment cleanup task stopped"
    );
}

/// Run a single cleanup iteration (all four steps).
///
/// Separated from the main loop to allow direct testing. Each step logs and
/// counts its own failure and continues.
pub async fn run_cleanup(
    pool: &PgPool,
    config: &AssignmentCleanupConfig,
    meeting_release: &MeetingReleaseConfig,
    mc_staleness: Duration,
) {
    // Step 1: Backstop -- end rows a no-longer-alive MC never reported ended
    // Uses default batch size (None) to let repository use its default
    match MeetingAssignmentsRepository::end_stale_assignments(
        pool,
        config.inactivity_hours,
        mc_staleness,
        None,
    )
    .await
    {
        Ok(count) => {
            metrics::set_cleanup_step_success_now(CleanupStep::AssignmentBackstop);
            if count > 0 {
                warn!(
                    target: "gc.task.assignment_cleanup",
                    stale_count = count,
                    inactivity_hours = config.inactivity_hours,
                    mc_staleness_seconds = mc_staleness.as_secs(),
                    "Soft-deleted stale assignments"
                );
            }
        }
        Err(e) => {
            metrics::record_cleanup_step_error(CleanupStep::AssignmentBackstop);
            tracing::error!(
                target: "gc.task.assignment_cleanup",
                step = CleanupStep::AssignmentBackstop.label(),
                error = %e,
                "Failed to end stale assignments"
            );
        }
    }

    // Step 2: Hard-delete old ended assignments
    // Uses default batch size (None) to let repository use its default
    match MeetingAssignmentsRepository::cleanup_old_assignments(pool, config.retention_days, None)
        .await
    {
        Ok(count) => {
            metrics::set_cleanup_step_success_now(CleanupStep::AssignmentRetention);
            if count > 0 {
                info!(
                    target: "gc.task.assignment_cleanup",
                    deleted_count = count,
                    retention_days = config.retention_days,
                    "Hard-deleted old assignments"
                );
            }
        }
        Err(e) => {
            metrics::record_cleanup_step_error(CleanupStep::AssignmentRetention);
            tracing::error!(
                target: "gc.task.assignment_cleanup",
                step = CleanupStep::AssignmentRetention.label(),
                error = %e,
                "Failed to cleanup old assignments"
            );
        }
    }

    // Steps 3-4: meeting release (ADR-0010 §3 release paths 2 and 3).
    super::meeting_release::run_meeting_release(pool, meeting_release, mc_staleness).await;
}
