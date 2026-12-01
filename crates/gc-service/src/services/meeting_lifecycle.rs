//! Meeting status lifecycle service (ADR-0010 §3 meeting status
//! lifecycle).
//!
//! - **Join admission** ([`MeetingLifecycleService::admit_and_assign`]): ONE
//!   function that both join handlers (user and guest) call. It moves the
//!   meeting into `active` per [`MeetingStatus::admission`] and then assigns
//!   it to an MC.
//! - **Release reporting** ([`report_released`]): the one emit site of the
//!   per-meeting `gc.meeting.lifecycle` "Meeting released" line, for all three
//!   release paths.
//!
//! The decision table (who may join a meeting in which status) is
//! [`MeetingStatus::admission`]; the repository writers are in
//! `repositories::meetings`.

use crate::config::{McAssignmentConfig, MeetingReleaseConfig, MhRegistryConfig};
use crate::errors::{GcError, LOCK_CONTENTION_LABEL, NOT_JOINABLE_MESSAGE};
use crate::models::{Admission, MeetingRow, MeetingStatus};
use crate::observability::metrics::{self, MeetingReleasePath, ReadmissionOutcome};
use crate::repositories::meetings::ReadmitOutcome;
use crate::repositories::MeetingsRepository;
use crate::services::mc_assignment::{AssignmentWithMh, McAssignmentService};
use crate::services::McClientTrait;
use sqlx::PgPool;
use std::fmt::Display;
use std::sync::Arc;
use tracing::instrument;
use uuid::Uuid;

/// Admission reads the status at most this many times. Each re-read follows
/// a concurrent transition (a join, notify or sweep won the meeting's row),
/// and the lifecycle has no cycle shorter than this, so running out means
/// the meeting is flapping under contention: a retryable 503.
const MAX_ADMISSION_READS: usize = 3;

/// Join attempts: the first, plus ONE re-run when the assignment write found
/// the meeting closed under the join (paired-database C3).
const JOIN_ATTEMPTS: usize = 2;

/// The generic "not found or has ended" refusal (no status, no org state on
/// the wire).
fn not_joinable() -> GcError {
    GcError::NotFound(NOT_JOINABLE_MESSAGE.to_string())
}

/// The inputs of a join's admission + assignment.
pub struct JoinContext<'a> {
    /// Database connection pool.
    pub pool: &'a PgPool,
    /// GC -> MC client.
    pub mc_client: Arc<dyn McClientTrait>,
    /// This GC's region.
    pub region: &'a str,
    /// This GC's instance id.
    pub gc_id: &'a str,
    /// MH registry config (selection).
    pub mh_registry: &'a MhRegistryConfig,
    /// MC liveness and commit budget.
    pub mc_assignment: &'a McAssignmentConfig,
    /// Meeting release config (lock timeout).
    pub meeting_release: &'a MeetingReleaseConfig,
}

/// Meeting lifecycle service.
pub struct MeetingLifecycleService;

impl MeetingLifecycleService {
    /// Admit a join into `meeting` and assign it to an MC.
    ///
    /// `is_same_org` is whether the joiner is an authenticated member of the
    /// meeting's own org: only such a member may re-admit an `ended` meeting
    /// (a new incarnation, counted against the cap again). Guests and
    /// external users joining an `ended` meeting get the generic 404, never
    /// the cap refusal (security CHANGE 1).
    ///
    /// If the assignment write finds the meeting closed under the join
    /// (`GcError::MeetingClosed`: a notify or sweep ended it after admission),
    /// admission is re-run ONCE from the meeting's new status, so a member's
    /// re-join of a meeting that just ended is re-admitted (cap-gated) rather
    /// than answered "not found"; `cancelled` (or a second closure) is 404.
    ///
    /// # Errors
    ///
    /// - `GcError::NotFound` for a meeting this joiner may not (re)join;
    /// - `GcError::OrgMeetingLimitExceeded` / `OrgInactive` /
    ///   `OrgNotProvisioned` for a refused member re-admission;
    /// - `GcError::LockContention` (503) on lock contention;
    /// - the assignment's own errors.
    #[instrument(skip_all, name = "gc.service.meeting_lifecycle.admit_and_assign", fields(meeting_id = %meeting.meeting_id))]
    pub async fn admit_and_assign(
        ctx: &JoinContext<'_>,
        meeting: &MeetingRow,
        is_same_org: bool,
    ) -> Result<AssignmentWithMh, GcError> {
        let meeting_id_text = meeting.meeting_id.to_string();
        let mut status: MeetingStatus = meeting.status.parse()?;
        for attempt in 1..=JOIN_ATTEMPTS {
            Self::admit(ctx, meeting.org_id, meeting.meeting_id, status, is_same_org).await?;
            match McAssignmentService::assign_meeting_with_mh(
                ctx.pool,
                ctx.mc_client.clone(),
                &meeting_id_text,
                ctx.region,
                ctx.gc_id,
                ctx.mh_registry,
                ctx.mc_assignment,
            )
            .await
            {
                Err(GcError::MeetingClosed) if attempt < JOIN_ATTEMPTS => {
                    status = MeetingsRepository::get_meeting_status(ctx.pool, meeting.meeting_id)
                        .await?
                        .ok_or_else(not_joinable)?;
                }
                // Closed again after the re-run: the generic not-found.
                Err(GcError::MeetingClosed) => return Err(not_joinable()),
                other => return other,
            }
        }
        Err(not_joinable())
    }

    /// Move the meeting into `active` per [`MeetingStatus::admission`],
    /// re-reading the status after a concurrent transition.
    async fn admit(
        ctx: &JoinContext<'_>,
        org_id: Uuid,
        meeting_id: Uuid,
        initial: MeetingStatus,
        is_same_org: bool,
    ) -> Result<(), GcError> {
        let mut status = initial;
        for _ in 0..MAX_ADMISSION_READS {
            match status.admission(is_same_org) {
                Admission::Activate => {
                    if MeetingsRepository::admit_meeting(ctx.pool, meeting_id).await? {
                        return Ok(());
                    }
                }
                Admission::Readmit => {
                    match MeetingsRepository::readmit_meeting(
                        ctx.pool,
                        org_id,
                        meeting_id,
                        ctx.meeting_release.lock_timeout,
                    )
                    .await?
                    {
                        ReadmitOutcome::Readmitted => {
                            metrics::record_meeting_readmission(ReadmissionOutcome::Admitted);
                            return Ok(());
                        }
                        ReadmitOutcome::Refused(refusal) => {
                            metrics::record_meeting_readmission(ReadmissionOutcome::Refused);
                            return Err(refusal.into());
                        }
                        ReadmitOutcome::NotEnded => {}
                    }
                }
                Admission::NotJoinable => return Err(not_joinable()),
            }
            status = MeetingsRepository::get_meeting_status(ctx.pool, meeting_id)
                .await?
                .ok_or_else(not_joinable)?;
        }
        // Flapping under contention: the retryable 503 of lock contention
        // (`lock_contention`, `RETRY_LATER`), not an MC-assignment failure.
        Err(GcError::LockContention)
    }
}

/// The bounded `gc_meeting_join_failures_total{error_type}` label for a
/// failed [`MeetingLifecycleService::admit_and_assign`]. One mapping for both
/// join handlers.
#[must_use]
pub fn join_failure_label(err: &GcError) -> &'static str {
    match err {
        GcError::NotFound(_) | GcError::MeetingClosed => "bad_status",
        // Equal to `MeetingRefusal::metric_label()` by construction (pinned
        // in `errors.rs`), so a refused re-admission carries the create
        // cause's label.
        GcError::OrgMeetingLimitExceeded | GcError::OrgInactive | GcError::OrgNotProvisioned => {
            err.error_type_label()
        }
        GcError::LockContention => LOCK_CONTENTION_LABEL,
        // A database or internal failure (admission's queries, or the
        // assignment's) is not an MC assignment failure.
        GcError::Database(_) | GcError::Internal(_) => "internal",
        // Everything else comes from the MC assignment itself (no MC/MH
        // available, all MCs rejected).
        _ => "mc_assignment",
    }
}

/// Report one released meeting: the per-meeting
/// `target: "gc.meeting.lifecycle"`, "Meeting released" line, with
/// `meeting_id` and `path` ONLY (no org, user or display data).
///
/// TEST CONTRACT: Layer 7 env-tests `47_mc_join_window` and
/// `48_gc_meeting_release` key on this target, message and these two fields
/// through Loki (registered in `crates/env-tests/src/fixtures/loki.rs`, whose
/// hermetic pin reads this site). Rewording any of them fails that pin.
/// `path` is [`MeetingReleasePath::label`], the same vocabulary as
/// `gc_meeting_releases_total{path}`.
pub fn report_released(meeting_id: impl Display, path: MeetingReleasePath) {
    tracing::info!(
        target: "gc.meeting.lifecycle",
        meeting_id = %meeting_id,
        path = path.label(),
        "Meeting released"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::MeetingRefusal;

    /// Each join failure carries the label of the phase that failed: an
    /// admission refusal, contention or DB error is never `mc_assignment`.
    #[test]
    fn join_failure_labels_by_phase() {
        let cases: [(GcError, &str); 9] = [
            (not_joinable(), "bad_status"),
            (GcError::MeetingClosed, "bad_status"),
            (
                MeetingRefusal::CapacityExhausted.into(),
                MeetingRefusal::CapacityExhausted.metric_label(),
            ),
            (
                MeetingRefusal::OrganizationInactive.into(),
                MeetingRefusal::OrganizationInactive.metric_label(),
            ),
            (
                MeetingRefusal::OrganizationNotProvisioned.into(),
                MeetingRefusal::OrganizationNotProvisioned.metric_label(),
            ),
            (GcError::LockContention, LOCK_CONTENTION_LABEL),
            (GcError::Database("x".into()), "internal"),
            (GcError::Internal("x".into()), "internal"),
            (
                GcError::ServiceUnavailable("no MCs".into()),
                "mc_assignment",
            ),
        ];
        for (err, want) in cases {
            assert_eq!(join_failure_label(&err), want, "{err:?}");
        }
    }
}
