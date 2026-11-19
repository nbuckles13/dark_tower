//! Meeting Controller gRPC Service.
//!
//! Implements the `MeetingControllerService` that the Global Controller calls.
//! Per ADR-0023 Phase 6c and ADR-0010 Section 4a:
//!
//! - `AssignMeetingWithMh` - Accept/reject meeting assignments from GC
//!
//! # Accept/Reject Logic (ADR-0023 Section 5b)
//!
//! MC accepts assignment unless the meeting controller refuses the create:
//! - at capacity (live meetings, or the live-participant estimate) ->
//!   `AT_CAPACITY` ([`crate::actors::admission`], decided inside the controller
//!   actor against its live meeting set, so concurrent assigns cannot
//!   overshoot)
//! - shutting down (`McError::Draining`) -> `DRAINING`
//! - already holding the meeting, or a controller-side failure -> `UNHEALTHY`
//!
//! On acceptance:
//! - Create meeting actor
//! - Store MH assignments (the [`HandoffStore`]; Redis in production)
//! - Return accepted=true
//!
//! On rejection:
//! - Return accepted=false with rejection reason
//! - GC will retry with different MC

use crate::actors::MeetingControllerActorHandle;
use crate::errors::CapacityRefusal;
use crate::errors::McError;
use crate::media_routing::{HandlerEndpoint, HandlerId, HandlerSetError, MeetingHandlers};
use crate::redis::FencedRedisClient;
use common::meeting_lifecycle::AssignmentId;
use proto_gen::dark_tower::internal::v1::meeting_controller_service_server::MeetingControllerService;
use proto_gen::dark_tower::internal::v1::{
    AssignMeetingWithMhRequest, AssignMeetingWithMhResponse, MhAssignment, RejectionReason,
};
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, instrument, warn};

/// Where the assign handler stores GC's MH hand-off (`MhAssignmentData`).
///
/// THE store seam for [`McAssignmentService`]: production is
/// [`FencedRedisClient`]; tests drive the real handler against
/// `mc_test_utils::MockRedis` (never a production fake). One method: the only
/// store operation the handler performs.
#[tonic::async_trait]
pub trait HandoffStore: Send + Sync {
    /// Store a validated hand-off for `meeting_id` (with fencing token).
    ///
    /// # Errors
    ///
    /// `McError::InvalidArgument` for a GC contract violation; any other
    /// error is a controller-side storage failure.
    async fn store_mh_assignment(
        &self,
        meeting_id: &str,
        handlers: &[crate::redis::MhEndpointInfo],
    ) -> Result<(), McError>;
}

#[tonic::async_trait]
impl HandoffStore for FencedRedisClient {
    async fn store_mh_assignment(
        &self,
        meeting_id: &str,
        handlers: &[crate::redis::MhEndpointInfo],
    ) -> Result<(), McError> {
        FencedRedisClient::store_mh_assignment(self, meeting_id, handlers).await
    }
}

/// Meeting Controller gRPC service implementation.
///
/// Holds no admission state of its own: capacity and draining are decided by
/// the meeting controller actor, which owns the live meeting set.
pub struct McAssignmentService {
    /// Handle to the meeting controller actor.
    controller_handle: Arc<MeetingControllerActorHandle>,
    /// Where GC's MH hand-off is stored.
    store: Arc<dyn HandoffStore>,
    /// MC ID for logging.
    mc_id: String,
}

impl McAssignmentService {
    /// Create a new MC assignment service.
    ///
    /// # Arguments
    ///
    /// * `controller_handle` - Handle to the meeting controller actor
    /// * `store` - Where the MH hand-off is stored (Redis in production)
    /// * `mc_id` - This MC's identifier
    #[must_use]
    pub fn new(
        controller_handle: Arc<MeetingControllerActorHandle>,
        store: Arc<dyn HandoffStore>,
        mc_id: String,
    ) -> Self {
        Self {
            controller_handle,
            store,
            mc_id,
        }
    }

    /// Validate GC's hand-off (pure: nothing is written) and return the
    /// entries MC stores plus the meeting's handler set built from exactly
    /// those entries (ADR-0039 §3: the hand-off is consumed once, at actor
    /// creation; MC never reads it back).
    ///
    /// Converts proto `MhAssignment` messages into `MhEndpointInfo` structs.
    /// The Redis write is separate ([`Self::store_mh_assignments`]) and runs
    /// only AFTER the meeting was created, so a refused duplicate assign never
    /// touches the live meeting's stored hand-off.
    fn validate_mh_assignments(
        meeting_id: &str,
        mh_assignments: &[MhAssignment],
    ) -> Result<(Vec<crate::redis::MhEndpointInfo>, MeetingHandlers), McError> {
        // ANCHOR (DRY): these contract checks (empty `mh_assignments`; any
        // assignment failing `HandlerEndpoint::try_from(&MhAssignment)`
        // (`media_routing/placement.rs`) — empty
        // `mh_id`, `webtransport_endpoint` or `grpc_endpoint`) are the
        // validator-side definition of a malformed `AssignMeetingWithMhRequest`.
        // GC mirrors them producer-side in `selection_is_malformed`
        // (crates/gc-service/src/services/mc_assignment.rs).
        // Adding a condition HERE without updating that predicate does NOT fail loudly:
        // GC adjudicates INVALID_REQUEST against its own request rather than trusting
        // this peer, so it will read the rejection as "MC misreporting", relabel to
        // Unhealthy, and walk the whole pool — every MC rejecting identically. That is
        // exactly the burn-the-retry-budget / record-a-sick-fleet behaviour
        // REJECTION_REASON_INVALID_REQUEST was introduced to remove, silently restored
        // with no test failing. Keep the two condition sets in lockstep.
        if mh_assignments.is_empty() {
            error!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                "No MH assignments provided"
            );
            return Err(McError::InvalidArgument(
                "No MH assignments provided".to_string(),
            ));
        }

        let mut handlers: Vec<crate::redis::MhEndpointInfo> =
            Vec::with_capacity(mh_assignments.len());
        for a in mh_assignments {
            let endpoint = HandlerEndpoint::try_from(a).map_err(|rejected| {
                error!(
                    target: "mc.grpc.mc_service",
                    meeting_id = %meeting_id,
                    mh_id = %a.mh_id,
                    reason = rejected.label(),
                    "MH assignment is malformed (GC contract violation)"
                );
                McError::InvalidArgument(format!(
                    "MH assignment for {} is malformed: {}",
                    a.mh_id,
                    rejected.label()
                ))
            })?;
            handlers.push(crate::redis::MhEndpointInfo {
                mh_id: endpoint.id.as_str().to_string(),
                webtransport_endpoint: endpoint.webtransport_url,
                grpc_endpoint: endpoint.grpc_endpoint,
            });
        }

        // The meeting's handler set, from exactly the value stored below. NOT a
        // new contract condition (see the ANCHOR above): GC selects distinct,
        // registered handlers and GC-2 rejects address conflicts at
        // registration, so a duplicate id or url cannot arrive. If one ever
        // did, MC refuses the meeting loudly as a controller-side failure
        // (UNHEALTHY) rather than mint an INVALID_REQUEST GC would misread.
        let set = handler_set_from_handoff(&handlers).map_err(|e| {
            error!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                error = %e,
                "GC's MH hand-off cannot form a handler set; refusing the meeting"
            );
            McError::Internal(format!("MH hand-off rejected: {e}"))
        })?;

        Ok((handlers, set))
    }

    /// Store a validated hand-off in Redis (with fencing token).
    async fn store_mh_assignments(
        &self,
        meeting_id: &str,
        handlers: &[crate::redis::MhEndpointInfo],
    ) -> Result<(), McError> {
        self.store.store_mh_assignment(meeting_id, handlers).await?;
        debug!(
            target: "mc.grpc.mc_service",
            meeting_id = %meeting_id,
            handler_count = handlers.len(),
            "Stored MH assignments"
        );
        Ok(())
    }
}

/// THE one mapping from GC's hand-off (the `MhEndpointInfo` list MC stores as
/// `MhAssignmentData`) to a meeting's initial handler set (ADR-0039 §3). Every
/// url is server-derived: GC's assignment, never a client and never a pod
/// ordinal. Public so the integration suite builds its sets through this same
/// mapping rather than a copy.
///
/// # Errors
///
/// As [`MeetingHandlers::from_handoff`].
pub fn handler_set_from_handoff(
    handlers: &[crate::redis::MhEndpointInfo],
) -> Result<MeetingHandlers, HandlerSetError> {
    MeetingHandlers::from_handoff(handlers.iter().map(|info| HandlerEndpoint {
        id: HandlerId::new(info.mh_id.clone()),
        webtransport_url: info.webtransport_endpoint.clone(),
        grpc_endpoint: info.grpc_endpoint.clone(),
    }))
}

/// Map a `store_mh_assignments` failure to the rejection reason GC should see.
///
/// `McError::InvalidArgument` is a GC-side contract violation (empty
/// `mh_assignments`, or an `MhAssignment` with an empty `grpc_endpoint`) — every
/// MC would reject the identical malformed request the same way, so GC should
/// fail fast; it maps to `InvalidRequest`. Every *other* error that
/// `store_mh_assignments` can surface (`Redis`/`Internal`/`FencedOut` propagated
/// from `store_mh_assignment`) is a genuine controller-side problem GC may retry
/// elsewhere, so it stays `Unhealthy`.
///
/// This is a deliberate, explicit variant match — never a blanket map in either
/// direction. Distinguishing the two here is what stops a Redis outage from being
/// mislabelled `invalid_request` (masking real infra failure) and stops a bad
/// request from being mislabelled `unhealthy` (a false sick-fleet signal that
/// burns GC's retry budget). `McError::InvalidArgument` is constructed only at the
/// two contract checks in `store_mh_assignments`, so the match is watertight.
/// Stable metric-label spelling for a `RejectionReason`.
///
/// **Mirrors GC's vocabulary verbatim** (`gc-service/src/services/mc_assignment.rs`,
/// the `last_rejection_reason` match): same snake_case spellings, so
/// `mc_meeting_assignments_total` and `gc_mc_assignments_total` can be read side
/// by side. Bounded by the proto enum, so cardinality is closed.
///
/// Note MC labels every non-accept `status="rejected"`, including
/// `invalid_request`. GC maps that one to `status="error"` instead, because from
/// GC's side it is a fault in GC's own request rather than a refusal of a
/// healthy one. The `rejection_reason` values still match, which is what makes
/// the join across the two series work.
pub(crate) fn rejection_reason_label(reason: RejectionReason) -> &'static str {
    match reason {
        RejectionReason::AtCapacity => "at_capacity",
        RejectionReason::Draining => "draining",
        RejectionReason::Unhealthy => "unhealthy",
        RejectionReason::InvalidRequest => "invalid_request",
        RejectionReason::Unspecified => "unspecified",
    }
}

/// THE mapping from a refused `create_meeting` to the reason GC sees, with
/// the log line that tells an operator why. Sibling of
/// [`rejection_for_store_error`]; [`rejection_reason_label`] stays the one
/// label mapping.
///
/// - `McCapacityExceeded` -> `AT_CAPACITY` (warn: an expected refusal, logged
///   with the ceiling that tripped and the live/max it compared — the wire
///   answer stays bare)
/// - `Draining` -> `DRAINING` (the controller is shutting down)
/// - `Conflict` -> `UNHEALTHY` (an expected race: MC never adopts a second
///   assignment for a meeting it holds; GC tries another MC)
/// - anything else -> `UNHEALTHY` (a controller-side failure, at error)
fn rejection_for_create_error(
    meeting_id: &str,
    assignment_id: &AssignmentId,
    e: &McError,
) -> RejectionReason {
    match e {
        McError::McCapacityExceeded(CapacityRefusal { limit, live, max }) => {
            warn!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                limit = limit.as_str(),
                live = *live,
                max = *max,
                "Rejecting meeting assignment: at capacity"
            );
            RejectionReason::AtCapacity
        }
        McError::Draining => {
            warn!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                "Rejecting meeting assignment: MC is draining (shutting down)"
            );
            RejectionReason::Draining
        }
        McError::Conflict(_) => {
            warn!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                assignment_id = %assignment_id,
                "Duplicate assignment for a meeting this MC already holds refused (fence; \
                 the held assignment stands)"
            );
            RejectionReason::Unhealthy
        }
        _ => {
            error!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                error = %e,
                "Failed to create meeting actor"
            );
            // `unhealthy` conflates this with the Redis-store path. The log
            // record is what distinguishes them; see mc-incident-response.md
            // Scenario 6 root cause 6.
            RejectionReason::Unhealthy
        }
    }
}

fn rejection_for_store_error(e: &McError) -> RejectionReason {
    match e {
        McError::InvalidArgument(_) => RejectionReason::InvalidRequest,
        _ => RejectionReason::Unhealthy,
    }
}

#[tonic::async_trait]
impl MeetingControllerService for McAssignmentService {
    /// Handle meeting assignment with MH assignments (ADR-0010 Section 4a).
    ///
    /// This is the primary assignment endpoint. GC calls this BEFORE writing
    /// the assignment to its database, allowing MC to reject if at capacity.
    #[instrument(skip_all, fields(mc_id = %self.mc_id))]
    async fn assign_meeting_with_mh(
        &self,
        request: Request<AssignMeetingWithMhRequest>,
    ) -> Result<Response<AssignMeetingWithMhResponse>, Status> {
        let inner = request.into_inner();
        let meeting_id = &inner.meeting_id;
        let gc_id = &inner.requesting_gc_id;

        info!(
            target: "mc.grpc.mc_service",
            meeting_id = %meeting_id,
            gc_id = %gc_id,
            mh_count = inner.mh_assignments.len(),
            "Received meeting assignment request"
        );

        let ValidatedAssign {
            assignment_id,
            stored,
            handlers,
        } = match validate_assign_request(&inner) {
            Ok(validated) => validated,
            Err(reason) => return Ok(Response::new(reject(reason))),
        };

        // Create the meeting BEFORE anything is written. The controller
        // decides admission here (capacity and draining, against its live
        // meeting set in the same turn as the insert), and a meeting MC already
        // holds is refused (Conflict, never adopted — the fence invariant in
        // internal.proto). A refused assign has touched nothing: the live
        // meeting's stored hand-off survives a racing duplicate.
        if let Err(e) = self
            .controller_handle
            .create_meeting(meeting_id.clone(), assignment_id, handlers)
            .await
        {
            let reason = rejection_for_create_error(meeting_id, &assignment_id, &e);
            return Ok(Response::new(reject(reason)));
        }

        // Store the hand-off. On failure the just-created meeting is REMOVED
        // (released on its handlers, GC not told: GC never committed a row for
        // an assignment MC refused) and the assignment is refused as before.
        if let Err(e) = self.store_mh_assignments(meeting_id, &stored).await {
            error!(
                target: "mc.grpc.mc_service",
                meeting_id = %meeting_id,
                error = %e,
                "Failed to store MH assignments (controller-side error); removing the meeting"
            );
            if let Err(remove_err) = self
                .controller_handle
                .remove_meeting(meeting_id.clone())
                .await
            {
                error!(
                    target: "mc.grpc.mc_service",
                    meeting_id = %meeting_id,
                    error = %remove_err,
                    "Could not remove the meeting created for a refused assignment"
                );
            }
            return Ok(Response::new(reject(rejection_for_store_error(&e))));
        }

        info!(
            target: "mc.grpc.mc_service",
            meeting_id = %meeting_id,
            gc_id = %gc_id,
            assignment_id = %assignment_id,
            "Accepted meeting assignment"
        );
        crate::observability::metrics::record_meeting_assignment("success", None);
        Ok(Response::new(AssignMeetingWithMhResponse {
            accepted: true,
            rejection_reason: RejectionReason::Unspecified.into(),
        }))
    }
}

/// An `AssignMeetingWithMhRequest` that passed every GC contract check.
struct ValidatedAssign {
    assignment_id: AssignmentId,
    /// The hand-off entries MC stores.
    stored: Vec<crate::redis::MhEndpointInfo>,
    /// The meeting's handler set, built from exactly `stored`.
    handlers: MeetingHandlers,
}

/// GC contract checks, PURE (nothing written): the incarnation id, then the
/// MH hand-off. A violation is `INVALID_REQUEST` (GC fails fast after verifying
/// its own request); a hand-off that cannot form a handler set is a
/// controller-side `UNHEALTHY`. The parse detail is logged as a bounded variant
/// (no input echoed); the wire answer is the bare rejection reason.
fn validate_assign_request(
    inner: &AssignMeetingWithMhRequest,
) -> Result<ValidatedAssign, RejectionReason> {
    let meeting_id = &inner.meeting_id;
    let assignment_id = AssignmentId::parse(&inner.assignment_id).map_err(|e| {
        warn!(
            target: "mc.grpc.mc_service",
            meeting_id = %meeting_id,
            reason = %e,
            "Rejecting assignment: assignment_id is invalid (GC contract violation)"
        );
        RejectionReason::InvalidRequest
    })?;
    let (stored, handlers) =
        McAssignmentService::validate_mh_assignments(meeting_id, &inner.mh_assignments).map_err(
            |e| {
                let reason = rejection_for_store_error(&e);
                if reason == RejectionReason::InvalidRequest {
                    warn!(
                        target: "mc.grpc.mc_service",
                        meeting_id = %meeting_id,
                        rejection_reason = ?reason,
                        "Rejecting assignment: GC sent an invalid request"
                    );
                } else {
                    error!(
                        target: "mc.grpc.mc_service",
                        meeting_id = %meeting_id,
                        error = %e,
                        rejection_reason = ?reason,
                        "GC's MH hand-off cannot form a handler set (controller-side)"
                    );
                }
                reason
            },
        )?;
    Ok(ValidatedAssign {
        assignment_id,
        stored,
        handlers,
    })
}

/// A refusal, counted: `mc_meeting_assignments_total{status="rejected"}`.
fn reject(reason: RejectionReason) -> AssignMeetingWithMhResponse {
    crate::observability::metrics::record_meeting_assignment(
        "rejected",
        Some(rejection_reason_label(reason)),
    );
    AssignMeetingWithMhResponse {
        accepted: false,
        rejection_reason: reason.into(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::errors::CapacityLimit;

    #[test]
    fn test_rejection_reason_values() {
        // Verify proto enum values match our expectations
        assert_eq!(RejectionReason::Unspecified as i32, 0);
        assert_eq!(RejectionReason::AtCapacity as i32, 1);
        assert_eq!(RejectionReason::Draining as i32, 2);
        assert_eq!(RejectionReason::Unhealthy as i32, 3);
        assert_eq!(RejectionReason::InvalidRequest as i32, 4);
    }

    #[test]
    fn test_rejection_for_store_error_invalid_argument_maps_to_invalid_request() {
        // A GC contract violation must surface as INVALID_REQUEST so GC fails fast.
        assert_eq!(
            rejection_for_store_error(&McError::InvalidArgument("empty grpc_endpoint".to_string())),
            RejectionReason::InvalidRequest
        );
    }

    #[test]
    fn test_rejection_for_store_error_storage_errors_stay_unhealthy() {
        // Anti-mask: a genuine controller-side storage failure must NOT be reported
        // as invalid_request. Every non-InvalidArgument error stays UNHEALTHY so GC
        // may retry elsewhere. FencedOut is the semantically interesting one — a
        // split-brain fence is transient, so UNHEALTHY (retry) is correct.
        assert_eq!(
            rejection_for_store_error(&McError::Redis("connection refused".to_string())),
            RejectionReason::Unhealthy
        );
        assert_eq!(
            rejection_for_store_error(&McError::Internal("unexpected".to_string())),
            RejectionReason::Unhealthy
        );
        assert_eq!(
            rejection_for_store_error(&McError::FencedOut("stale generation".to_string())),
            RejectionReason::Unhealthy
        );
    }

    fn assignment() -> AssignmentId {
        AssignmentId::parse("6f9619ff-8b86-d011-b42d-00c04fc964ff").unwrap()
    }

    #[test]
    fn create_refusal_at_capacity_maps_to_at_capacity_for_both_limits() {
        for limit in [CapacityLimit::Meetings, CapacityLimit::Participants] {
            let e = McError::McCapacityExceeded(CapacityRefusal {
                limit,
                live: 2,
                max: 2,
            });
            assert_eq!(
                rejection_for_create_error("m", &assignment(), &e),
                RejectionReason::AtCapacity
            );
        }
    }

    #[test]
    fn create_refusal_draining_maps_to_draining() {
        assert_eq!(
            rejection_for_create_error("m", &assignment(), &McError::Draining),
            RejectionReason::Draining
        );
    }

    #[test]
    fn create_refusal_conflict_maps_to_unhealthy() {
        assert_eq!(
            rejection_for_create_error(
                "m",
                &assignment(),
                &McError::Conflict("Meeting already exists".to_string())
            ),
            RejectionReason::Unhealthy
        );
    }

    #[test]
    fn create_refusal_other_failures_map_to_unhealthy() {
        assert_eq!(
            rejection_for_create_error(
                "m",
                &assignment(),
                &McError::Internal("csprng".to_string())
            ),
            RejectionReason::Unhealthy
        );
    }
}
