//! Meeting release sweeps (ADR-0010 §3 meeting release, paths 2 and 3):
//! steps 3-4 of the cleanup task (`super::assignment_cleanup`), same task and
//! interval.
//!
//! - `meeting_orphaned` (path 2): `active -> ended` for a meeting with no
//!   live-MC assignment whose last sign of life is older than
//!   `GC_MEETING_ORPHAN_GRACE_SECONDS`. Bound: <= grace + interval after the
//!   later of the MC's last heartbeat and the meeting's last write
//!   (admission, assignment, or host settings PATCH).
//! - `meeting_unstarted` (path 3): `scheduled -> cancelled` (terminal) for a
//!   meeting never activated within `GC_MEETING_UNSTARTED_EXPIRY_SECONDS` of
//!   `LEAST(COALESCE(scheduled_start_time, created_at), created_at + horizon)`.
//!
//! No step ever touches a meeting whose MC still heartbeats. The SQL, its
//! concurrency argument and the lock order are on
//! `MeetingsRepository::sweep_meetings`. Each step runs batches of
//! `GC_MEETING_SWEEP_BATCH_SIZE` while a batch comes back full, at most
//! `GC_MEETING_SWEEP_MAX_BATCHES_PER_TICK` per tick; exiting at that cap with
//! the last batch full is a `warn!` (backlog carried over, the stated bound
//! at risk).

use crate::config::MeetingReleaseConfig;
use crate::observability::metrics::{self, CleanupStep, MeetingReleasePath};
use crate::repositories::meetings::SweepPath;
use crate::repositories::MeetingsRepository;
use crate::services::meeting_lifecycle::report_released;
use sqlx::PgPool;
use std::time::Duration;
use tracing::{info, instrument, warn};

/// The cleanup step each sweep reports as.
fn step_of(path: SweepPath) -> CleanupStep {
    match path {
        SweepPath::Orphaned => CleanupStep::MeetingOrphaned,
        SweepPath::UnstartedExpired => CleanupStep::MeetingUnstarted,
    }
}

/// Run both meeting-release steps once. Each step logs and counts its own
/// failure; a failing step never skips the other.
#[instrument(skip_all, name = "gc.task.meeting_release")]
pub async fn run_meeting_release(
    pool: &PgPool,
    config: &MeetingReleaseConfig,
    mc_staleness: Duration,
) {
    for path in SweepPath::ALL {
        let step = step_of(path);
        match run_step(pool, config, mc_staleness, path).await {
            Ok(StepResult {
                released,
                saturated,
            }) => {
                metrics::set_cleanup_step_success_now(step);
                if released > 0 {
                    info!(
                        target: "gc.task.assignment_cleanup",
                        step = step.label(),
                        released = released,
                        "Released meetings"
                    );
                }
                if saturated {
                    warn!(
                        target: "gc.task.assignment_cleanup",
                        step = step.label(),
                        batch_size = config.sweep_batch_size,
                        max_batches = config.sweep_max_batches_per_tick,
                        "Meeting release step hit its per-tick batch cap with the last batch full; \
                         the backlog carries over to the next tick and the stated release bound is at risk"
                    );
                }
            }
            Err(e) => {
                metrics::record_cleanup_step_error(step);
                tracing::error!(
                    target: "gc.task.assignment_cleanup",
                    step = step.label(),
                    error = %e,
                    "Meeting release step failed"
                );
            }
        }
    }
}

/// What one step did this tick.
struct StepResult {
    released: u64,
    /// Exited at the batch cap with the last batch full.
    saturated: bool,
}

async fn run_step(
    pool: &PgPool,
    config: &MeetingReleaseConfig,
    mc_staleness: Duration,
    path: SweepPath,
) -> Result<StepResult, crate::errors::GcError> {
    let release_path: MeetingReleasePath = path.release_path();
    let full_batch = usize::try_from(config.sweep_batch_size).unwrap_or(usize::MAX);
    let mut released = 0u64;
    let mut last_full = false;
    for _ in 0..config.sweep_max_batches_per_tick {
        let batch = MeetingsRepository::sweep_meetings(pool, path, config, mc_staleness).await?;
        for id in &batch.released {
            report_released(id, release_path);
        }
        let n = u64::try_from(batch.released.len()).unwrap_or(u64::MAX);
        if n > 0 {
            metrics::record_meeting_releases(release_path, n);
        }
        released = released.saturating_add(n);
        last_full = batch.released.len() >= full_batch;
        if !last_full {
            break;
        }
    }
    Ok(StepResult {
        released,
        saturated: last_full,
    })
}
