//! Meeting Controller Assignment Service.
//!
//! Provides high-level business logic for assigning meetings to MCs
//! using the weighted round-robin algorithm from ADR-0010.
//!
//! # Architecture
//!
//! This service orchestrates the assignment flow:
//! 1. Check for an existing LIVE assignment (its MC still heartbeats, whatever
//!    its status). If one exists, return it as-is:
//!    no MH selection, no MC notification (R-6 join stickiness — the meeting's
//!    handler set was programmed into MC once per meeting INCARNATION, at its
//!    first join, and MC owns it; an ENDED assignment is not "existing", so a
//!    rejoin after the meeting ended starts a new incarnation below)
//! 2. Otherwise select MHs for the meeting via weighted load balancing
//! 3. Select a candidate MC via load balancing
//! 4. Mint a fresh `AssignmentId` for this attempt and call MC via gRPC with
//!    it (ADR-0010 Section 4a)
//! 5. On acceptance, atomic DB write within the accept->commit budget
//! 6. On rejection, RPC failure or a missed budget, retry with a different MC
//!    and a new id (max 3 attempts)
//!
//! # Security
//!
//! - Uses CSPRNG for weighted random selection
//! - All database operations use parameterized queries
//! - Error messages are generic to prevent information leakage

use crate::config::{McAssignmentConfig, MhRegistryConfig};
use crate::errors::GcError;
use crate::observability::metrics::{self, MeetingReleasePath};
use crate::repositories::{
    AssignmentId, AtomicAssignOutcome, EndAssignmentOutcome, McAssignment,
    MeetingAssignmentsRepository,
};
use crate::services::mc_client::{McAssignmentResult, McClientTrait, McRejectionReason};
use crate::services::mh_selection::{MhAssignmentInfo, MhSelection, MhSelectionService};
use crate::services::weighted_pick::{weighted_random_select, SystemSelectionRng};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::instrument;

/// Maximum number of retry attempts for MC rejection per ADR-0010.
const MAX_MC_ASSIGNMENT_RETRIES: usize = 3;

/// True if GC's own MH selection is malformed — empty, or any handler carrying an
/// empty `grpc_endpoint`. These are exactly the two conditions MC rejects as
/// `INVALID_REQUEST`, so GC can verify that claim against its own request instead of
/// trusting the peer (see the `Rejected` arm of `assign_meeting_with_mh`).
///
/// For a correct GC over clean data this is always `false`:
/// the new-assignment path never builds an empty `MhSelection` and MH registration
/// validates `grpc_endpoint` non-empty. So a `true` result is a genuine GC-side /
/// data-integrity fault — the only case in which failing fast (rather than retrying
/// the pool) is the right call.
///
/// ANCHOR (DRY): these conditions are the *producer-side mirror* of MC's
/// validator-side contract check in `store_mh_assignments`
/// (`crates/mc-service/src/grpc/mc_service.rs` — empty `mh_assignments`, or any
/// assignment failing `HandlerEndpoint::try_from(&MhAssignment)` in
/// `crates/mc-service/src/media_routing/placement.rs`: empty `mh_id`,
/// `webtransport_endpoint` or `grpc_endpoint` → `McError::InvalidArgument`).
/// They are the same wire contract (`AssignMeetingWithMhRequest` validity) on the
/// two sides of the RPC; if MC's definition of "malformed" changes, this predicate
/// must change in lockstep, or GC will retry-vs-fail-fast on the wrong criterion.
///
/// MC's third `INVALID_REQUEST` condition, an empty/malformed/nil
/// `assignment_id`, cannot occur on GC's side BY TYPE: the request carries an
/// [`AssignmentId`] minted by `AssignmentId::new_v4` and rendered by its
/// `Display`, and both sides validate through the one
/// `common::meeting_lifecycle::AssignmentId::parse`. So it needs no runtime
/// check here; were the id ever built from a raw string, it would.
fn selection_is_malformed(handlers: &[MhAssignmentInfo]) -> bool {
    handlers.is_empty()
        || handlers.iter().any(|h| {
            h.mh_id.is_empty() || h.webtransport_endpoint.is_empty() || h.grpc_endpoint.is_empty()
        })
}

/// Why the most recent failed MC attempt failed (the terminal metric label).
#[derive(Debug, Clone, Copy)]
enum AttemptFailure {
    /// MC refused the assignment.
    Mc(McRejectionReason),
    /// MC accepted, but GC could not commit the row within the
    /// accept->commit budget (no row written).
    CommitBudgetExceeded,
}

/// Service for MC assignment operations.
pub struct McAssignmentService;

/// Result of an assignment with MH information.
#[derive(Debug, Clone)]
pub struct AssignmentWithMh {
    /// MC assignment info.
    pub mc_assignment: McAssignment,
    /// MH selection (active/active peers). `Some` iff this call made a NEW
    /// assignment — it is exactly the selection sent to MC in the
    /// once-per-meeting-INCARNATION `assign_meeting` RPC. `None` on the reuse
    /// path: the meeting's handler set was frozen at the incarnation's first
    /// join and is owned by MC, so GC neither re-selects nor re-reads it. A
    /// rejoin after the meeting ENDED (MC's `notify_meeting_ended`) is a new
    /// incarnation, and takes the new-assignment path again.
    ///
    /// `None` is the only spelling of "no selection": a `Some` is never empty
    /// (the new-assignment path returns `ServiceUnavailable` on an empty selection), which is the
    /// premise `selection_is_malformed` relies on.
    ///
    /// No production code reads this field: the join response carries only
    /// `mc_assignment`, and handler ids are logged inside this service. It is the
    /// service's return contract, asserted by the integration tests to prove which
    /// branch ran (`None` = no MH selection on reuse).
    pub mh_selection: Option<MhSelection>,
}

impl McAssignmentService {
    /// End ONE incarnation of a meeting's assignment, fenced (ADR-0010 §3).
    ///
    /// Called for `NotifyMeetingEnded`. Ends the row only when it is live and
    /// names both `controller_id` and `assignment_id`; see
    /// [`MeetingAssignmentsRepository::end_assignment`]. This is the single
    /// INFO record of an end; the caller logs the other outcomes.
    ///
    /// # Arguments
    ///
    /// * `pool` - Database connection pool
    /// * `meeting_id` - Meeting the notify names
    /// * `region` - Region the notify names
    /// * `controller_id` - The notifying MC (self-asserted; a narrowing match)
    /// * `assignment_id` - The incarnation MC is ending
    /// * `lock_timeout` - `GC_MEETING_LOCK_TIMEOUT_MS`
    ///
    /// When the ended row was the meeting's last live row in any region, the
    /// same transaction also released the meeting (`active -> ended`, path 1
    /// of ADR-0010 §3's meeting release); that is reported here.
    #[instrument(skip_all, fields(meeting_id = %meeting_id, region = %region))]
    pub async fn end_assignment(
        pool: &PgPool,
        meeting_id: &str,
        region: &str,
        controller_id: &str,
        assignment_id: AssignmentId,
        lock_timeout: Duration,
    ) -> Result<EndAssignmentOutcome, GcError> {
        let ended = MeetingAssignmentsRepository::end_assignment(
            pool,
            meeting_id,
            region,
            controller_id,
            assignment_id,
            lock_timeout,
        )
        .await?;
        let outcome = ended.outcome;

        if outcome == EndAssignmentOutcome::Ended {
            tracing::info!(
                target: "gc.service.assignment",
                meeting_id = %meeting_id,
                region = %region,
                mc_id = %controller_id,
                assignment_id = %assignment_id,
                "Ended meeting assignment(s)"
            );
        }

        if ended.meeting_released {
            crate::services::meeting_lifecycle::report_released(
                meeting_id,
                MeetingReleasePath::Notify,
            );
            metrics::record_meeting_releases(MeetingReleasePath::Notify, 1);
        }

        Ok(outcome)
    }

    /// Get the live assignment for a meeting (its MC still heartbeats).
    ///
    /// # Arguments
    ///
    /// * `pool` - Database connection pool
    /// * `meeting_id` - Meeting to look up
    /// * `region` - Region to look up in
    /// * `mc_staleness` - MC liveness threshold
    // Allow: Used in tests; will be used for future status endpoints
    #[instrument(skip_all, fields(meeting_id = %meeting_id, region = %region))]
    pub async fn get_assignment(
        pool: &PgPool,
        meeting_id: &str,
        region: &str,
        mc_staleness: Duration,
    ) -> Result<Option<McAssignment>, GcError> {
        MeetingAssignmentsRepository::get_live_assignment(pool, meeting_id, region, mc_staleness)
            .await
    }

    /// Assign a meeting with MH selection and MC notification (ADR-0010 Section 4a).
    ///
    /// If the meeting already has a LIVE assignment (its MC still heartbeats,
    /// whatever its `health_status`), it is returned as-is
    /// with `mh_selection: None` — no MH selection and no MC call, so this path
    /// does not depend on a live MH pool (R-6). Otherwise this is the new
    /// assignment flow that:
    /// 1. Selects MHs for the meeting
    /// 2. Notifies MC via gRPC BEFORE writing to DB
    /// 3. Handles MC rejection with retry logic
    ///
    /// # Arguments
    ///
    /// * `pool` - Database connection pool
    /// * `mc_client` - Client for MC gRPC calls
    /// * `meeting_id` - Meeting to assign
    /// * `region` - Region to assign in
    /// * `gc_id` - ID of this GC instance
    /// * `mh_registry` - MH staleness bound and initial handler count for selection
    /// * `mc_assignment` - MC liveness threshold and accept->commit budget
    ///
    /// # Returns
    ///
    /// Returns `AssignmentWithMh`: the MC assignment, plus `Some(selection)` for a
    /// new assignment or `None` when an existing live assignment was reused.
    ///
    /// # Errors
    ///
    /// - `GcError::ServiceUnavailable` - New assignment only: no healthy MCs/MHs,
    ///   or all MCs rejected. The reuse path cannot fail on MC-candidate or MH-pool
    ///   state.
    /// - `GcError::Database` - Database operation failed (either path)
    #[instrument(skip_all, fields(meeting_id = %meeting_id, region = %region, gc_id = %gc_id))]
    pub async fn assign_meeting_with_mh(
        pool: &PgPool,
        mc_client: Arc<dyn McClientTrait>,
        meeting_id: &str,
        region: &str,
        gc_id: &str,
        mh_registry: &MhRegistryConfig,
        mc_assignment: &McAssignmentConfig,
    ) -> Result<AssignmentWithMh, GcError> {
        // Start timing for metrics (ADR-0011)
        let start = Instant::now();
        let mc_staleness = mc_assignment.mc_staleness();

        // Step 1: Check for an existing LIVE assignment. Liveness, not status:
        // a draining/degraded MC still holds the meeting, and placing this
        // joiner anywhere else would split it.
        if let Some(existing) = MeetingAssignmentsRepository::get_live_assignment(
            pool,
            meeting_id,
            region,
            mc_staleness,
        )
        .await?
        {
            tracing::debug!(
                target: "gc.service.assignment",
                meeting_id = %meeting_id,
                mc_id = %existing.mc_id,
                "Existing live assignment reused; handler owned by MC, no MH selection performed"
            );

            // Reuse path (R-6): return the already-assigned MC WITHOUT selecting MHs.
            // The handler set was programmed into MC once, by the `assign_meeting`
            // RPC on the new-assignment branch below, and MC owns it from then on;
            // MC learns about each later participant through its own client->MC
            // signalling, so there is nothing for GC to send. The join response
            // carries only `mc_assignment`, so a re-selection here would add latency
            // and DB load and turn a momentarily empty MH pool into a failed join
            // into a meeting whose handler is fixed and healthy.
            //
            // ANCHOR (DRY): canonical statement of the ceiling-enforcement pairing.
            // Mirrors — edit in lockstep: crates/gc-service/tests/mc_assignment_rpc_tests.rs
            // (test_reuse_path_skips_mh_selection_on_empty_pool doc, pointer only),
            // crates/gc-service/tests/meeting_tests.rs (Join Stickiness section header,
            // pointer only), docs/runbooks/gc-incident-response.md Scenario 3 (operator
            // register), docs/user-stories/2026-09-21-hear-each-other.md (requirement).
            //
            // Ceiling pairing — DELIBERATE, do not "restore" a check here. GC's
            // enforcement of the MH-advertised `max_streams` (R-19) is SOFT and
            // new-meeting-only: `get_candidate_mhs` excludes handlers at or over
            // their ceiling (`current_streams < max_streams`), selection returns
            // ServiceUnavailable when none remain, there is no reservation, and GC
            // can over-place between load reports. A sticky join is waved through
            // with no ceiling re-check because a meeting cannot be split across
            // handlers in story 2 (ADR-0036 §9): a re-check could only fail the
            // join, never move it. Over-ceiling growth is bounded by MH admission,
            // the HARD backstop. Not a regression: before R-6 the re-selection on
            // this path was discarded by `JoinMeetingResponse::new`, so the soft
            // ceiling was never enforced on a sticky join. GC consumes `max_streams`
            // unchanged: `register_mh` stores it, `update_load_report` stores the
            // MH-reported `current_streams`, `get_candidate_mhs` filters on them — no
            // GC code change for the egress chain.
            metrics::record_mc_assignment("success", None, start.elapsed());

            return Ok(AssignmentWithMh {
                mc_assignment: existing,
                mh_selection: None,
            });
        }

        // Step 2: Select MHs for the meeting. Kept as a concrete `MhSelection`
        // binding (not `Option`) through the RPC and `selection_is_malformed`, so
        // an absent selection is structurally unable to reach `assign_meeting`;
        // it is wrapped in `Some` only at `AssignmentWithMh` construction.
        //
        // ANCHOR (DRY): `MhSelectionService::select` has exactly TWO callers --
        // this new-assignment path (count = GC_MH_INITIAL_HANDLERS_PER_MEETING,
        // empty exclude) and `AcquireMediaHandler`
        // (`services/mh_replacement.rs`, count = 1, the MC's exclude list).
        // `select` records no metrics; each caller records its own series.
        // `gc_mh_selections_total` is recorded HERE ONLY, so it stays 1:1 with
        // NEW assignments (selection attempts on this path); replacements are
        // counted by `gc_mh_replacement_requests_total`. The stickiness (assignment
        // reuse) rate in docs/observability/metrics/gc-service.md (under
        // `gc_mc_assignments_total`) depends on that; recording selections at a
        // third site, or inside `select`, must update that expression.
        let selection_start = Instant::now();
        // A DB error propagates unrecorded here (as before the refactor);
        // `gc_db_queries_total{operation="get_candidate_mhs"}` counts it.
        let handlers = MhSelectionService::select(
            pool,
            region,
            mh_registry.staleness_bound(),
            mh_registry.initial_handlers_per_meeting(),
            &[],
            &SystemSelectionRng,
        )
        .await?;
        if handlers.is_empty() {
            tracing::warn!(
                target: "gc.service.mh_selection",
                region = %region,
                "No healthy MHs available for selection"
            );
            metrics::record_mh_selection("error", false, selection_start.elapsed());
            return Err(GcError::ServiceUnavailable(
                "No media handlers available in this region".to_string(),
            ));
        }
        metrics::record_mh_selection("success", handlers.len() > 1, selection_start.elapsed());
        let mh_selection = MhSelection { handlers };

        let mh_ids: Vec<&str> = mh_selection
            .handlers
            .iter()
            .map(|h| h.mh_id.as_str())
            .collect();
        // Deliberately NOT collapsed into the "Meeting assigned to MC with MH" info
        // below: this fires before the RPC, so it survives an all-MCs-reject
        // outcome; the info line fires only after an MC accepts.
        tracing::debug!(
            target: "gc.service.assignment",
            meeting_id = %meeting_id,
            mh_ids = ?mh_ids,
            mh_count = mh_selection.handlers.len(),
            "Selected MHs for meeting"
        );

        // Step 3: Get candidate MCs and try assignment with retry
        let mut tried_mcs: Vec<String> = Vec::new();
        let mut last_failure: Option<AttemptFailure> = None;

        for attempt in 1..=MAX_MC_ASSIGNMENT_RETRIES {
            // Get candidate MCs, excluding ones we've already tried
            let mut candidates =
                MeetingAssignmentsRepository::get_candidate_mcs(pool, region, mc_staleness).await?;

            // Filter out already-tried MCs
            candidates.retain(|c| !tried_mcs.contains(&c.controller_id));

            if candidates.is_empty() {
                tracing::warn!(
                    target: "gc.service.assignment",
                    meeting_id = %meeting_id,
                    region = %region,
                    attempt = attempt,
                    tried_mcs = ?tried_mcs,
                    "No more MCs available for assignment"
                );
                break;
            }

            // Select MC using weighted random
            let selected_mc =
                match weighted_random_select(&candidates, |c| c.load_ratio, &SystemSelectionRng) {
                    Some(mc) => mc,
                    None => break,
                };

            let mc_endpoint = selected_mc.grpc_endpoint.clone();
            let mc_id = selected_mc.controller_id.clone();

            tracing::debug!(
                target: "gc.service.assignment",
                meeting_id = %meeting_id,
                mc_id = %mc_id,
                attempt = attempt,
                "Attempting MC assignment"
            );

            // Step 4: Call MC to notify of assignment BEFORE writing to DB,
            // as a FRESH incarnation per attempt: if an earlier attempt's MC
            // accepted ambiguously (timeout), its orphan and this attempt's
            // meeting never share an id, so neither's notify can end the
            // other's row. The accept->commit budget runs from the SEND:
            // MC's join window starts no earlier than its acceptance.
            let assignment_id = AssignmentId::new_v4();
            let sent_at = Instant::now();
            let deadline = sent_at + mc_assignment.commit_budget();
            let result = mc_client
                .assign_meeting(
                    &mc_endpoint,
                    meeting_id,
                    assignment_id,
                    &mh_selection.handlers,
                    gc_id,
                )
                .await;

            match result {
                Ok(McAssignmentResult::Accepted) => {
                    tracing::info!(
                        target: "gc.service.assignment",
                        meeting_id = %meeting_id,
                        mc_id = %mc_id,
                        assignment_id = %assignment_id,
                        "MC accepted assignment"
                    );

                    // Step 5: MC accepted, now write to DB (within the budget)
                    let outcome = MeetingAssignmentsRepository::atomic_assign(
                        pool,
                        meeting_id,
                        region,
                        selected_mc,
                        gc_id,
                        assignment_id,
                        mc_staleness,
                        deadline,
                    )
                    .await?;

                    let assignment = match outcome {
                        AtomicAssignOutcome::Assigned { assignment, .. } => assignment,
                        AtomicAssignOutcome::MeetingClosed => {
                            // The meeting was ended or cancelled under this
                            // join (a notify or sweep won its meetings-row
                            // lock): no row written, so no MC can make it
                            // count again. The accepting MC holds a fenced
                            // orphan (like a budget miss). Not retried on
                            // another MC: the meeting, not the MC, refused.
                            // The join service re-runs admission once.
                            tracing::info!(
                                target: "gc.service.assignment",
                                meeting_id = %meeting_id,
                                mc_id = %mc_id,
                                assignment_id = %assignment_id,
                                "Assignment not written: meeting no longer active (the accepting MC holds a fenced orphan)"
                            );
                            metrics::record_mc_assignment(
                                "error",
                                Some(GcError::MeetingClosed.error_type_label()),
                                start.elapsed(),
                            );
                            return Err(GcError::MeetingClosed);
                        }
                        AtomicAssignOutcome::BudgetExceeded => {
                            // No row written; the accepting MC holds a fenced
                            // orphan that ends at its join window. Try the next
                            // MC with a new id. (WARN logged by the repository.)
                            last_failure = Some(AttemptFailure::CommitBudgetExceeded);
                            tried_mcs.push(mc_id);
                            continue;
                        }
                    };

                    tracing::info!(
                        target: "gc.service.assignment",
                        meeting_id = %meeting_id,
                        mc_id = %assignment.mc_id,
                        region = %region,
                        mh_ids = ?mh_ids,
                        mh_count = mh_selection.handlers.len(),
                        "Meeting assigned to MC with MH"
                    );

                    // Record success metrics (ADR-0011)
                    metrics::record_mc_assignment("success", None, start.elapsed());

                    return Ok(AssignmentWithMh {
                        mc_assignment: assignment,
                        mh_selection: Some(mh_selection),
                    });
                }
                Ok(McAssignmentResult::Rejected(reason)) => {
                    if reason == McRejectionReason::InvalidRequest {
                        // INVALID_REQUEST is a claim from a remote peer. Only act on it
                        // if GC's OWN request was actually malformed — never remove
                        // failover on the MC's word alone. GC has the ground truth in
                        // local scope (`mh_selection.handlers` is what it just sent), so
                        // it verifies rather than trusts: a buggy or rolled-back MC that
                        // returns `4` for a well-formed request must not be able to veto
                        // assignment for the whole pool.
                        if selection_is_malformed(&mh_selection.handlers) {
                            // GC genuinely sent bad data. Every MC rejects the identical
                            // request the same way, so retrying cannot succeed and would
                            // only burn the budget and falsely record a "sick fleet".
                            // Fail fast (adjudicated behaviour) — a GC contract violation.
                            last_failure =
                                Some(AttemptFailure::Mc(McRejectionReason::InvalidRequest));
                            tracing::error!(
                                target: "gc.service.assignment",
                                meeting_id = %meeting_id,
                                mc_id = %mc_id,
                                attempt = attempt,
                                "MC rejected a genuinely malformed assignment request (GC contract violation); failing fast without retrying the pool"
                            );
                            break;
                        }
                        // GC's request was well-formed, so this MC is misreporting.
                        // Treat it as a controller problem and preserve failover: retry
                        // the rest of the pool rather than letting one peer veto assignment.
                        last_failure = Some(AttemptFailure::Mc(McRejectionReason::Unhealthy));
                        tracing::error!(
                            target: "gc.service.assignment",
                            meeting_id = %meeting_id,
                            mc_id = %mc_id,
                            attempt = attempt,
                            "MC claimed INVALID_REQUEST for a well-formed request; treating as unhealthy and retrying the pool"
                        );
                        tried_mcs.push(mc_id);
                        continue;
                    }

                    last_failure = Some(AttemptFailure::Mc(reason));
                    tracing::warn!(
                        target: "gc.service.assignment",
                        meeting_id = %meeting_id,
                        mc_id = %mc_id,
                        rejection_reason = ?reason,
                        attempt = attempt,
                        "MC rejected assignment, will retry"
                    );
                    tried_mcs.push(mc_id);
                    // Continue to next attempt
                }
                Err(e) => {
                    tracing::warn!(
                        target: "gc.service.assignment",
                        meeting_id = %meeting_id,
                        mc_id = %mc_id,
                        error = %e,
                        attempt = attempt,
                        "MC RPC failed, will retry"
                    );
                    tried_mcs.push(mc_id);
                    // Continue to next attempt
                }
            }
        }

        // Loop ended (retries exhausted, pool drained, or fail-fast break) -
        // record the outcome metric. Exactly one emit for every failure path,
        // including the invalid_request fail-fast (which breaks here rather than
        // emitting inside the loop).
        //
        // ANCHOR (DRY): this match is the source of truth for
        // gc_mc_assignments_total{rejection_reason} label values. Mirrors — edit in
        // lockstep (prose AND code):
        //   docs/observability/metrics/gc-service.md (label list :74 + cardinality table)
        //   docs/observability/alerts.md (GCMCAssignmentFailures response)
        //   docs/runbooks/gc-incident-response.md (legend)
        //   infra/docker/prometheus/rules/gc-alerts.yaml (GCMCAssignmentFailures
        //     description — illustrative triage prose, not a complete enumeration)
        //   crates/gc-service/tests/mc_assignment_metrics_integration.rs (ALL_REJECTION_REASONS)
        //   crates/gc-service/src/observability/metrics.rs (metric-cluster test array)
        let (status, rejection_reason) = match last_failure {
            Some(AttemptFailure::Mc(McRejectionReason::AtCapacity)) => {
                ("rejected", Some("at_capacity"))
            }
            Some(AttemptFailure::Mc(McRejectionReason::Draining)) => ("rejected", Some("draining")),
            Some(AttemptFailure::Mc(McRejectionReason::Unhealthy)) => {
                ("rejected", Some("unhealthy"))
            }
            Some(AttemptFailure::Mc(McRejectionReason::Unspecified)) => {
                ("rejected", Some("unspecified"))
            }
            // GC contract violation surfaced by MC — a GC fault, not a rejection
            // of a healthy request, so status="error" (groups with no_mcs_available).
            Some(AttemptFailure::Mc(McRejectionReason::InvalidRequest)) => {
                ("error", Some("invalid_request"))
            }
            // MC accepted but GC could not commit the row in time (DB latency or
            // pool exhaustion): a GC-side failure, not an MC rejection.
            Some(AttemptFailure::CommitBudgetExceeded) => ("error", Some("commit_budget_exceeded")),
            None => ("error", Some("no_mcs_available")),
        };
        metrics::record_mc_assignment(status, rejection_reason, start.elapsed());

        // Generic, bounded static (log field only — errors.rs discards the payload
        // and returns a fixed client body; no meeting_id/mh_id/endpoint here).
        // Exhaustive (no catch-all), mirroring the metric match above so a future
        // RejectionReason variant compile-fails here too, not just at the metric match.
        let reason_str = match last_failure {
            Some(AttemptFailure::Mc(McRejectionReason::AtCapacity)) => {
                "All meeting controllers are at capacity"
            }
            Some(AttemptFailure::Mc(McRejectionReason::Draining)) => {
                "All meeting controllers are draining"
            }
            Some(AttemptFailure::Mc(McRejectionReason::Unhealthy)) => {
                "All meeting controllers are unhealthy"
            }
            Some(AttemptFailure::Mc(McRejectionReason::InvalidRequest)) => {
                "Meeting assignment request was invalid (GC contract violation)"
            }
            // A controller responded with a reason GC doesn't recognize (not "no MCs").
            Some(AttemptFailure::Mc(McRejectionReason::Unspecified)) => {
                "A meeting controller rejected the assignment for an unrecognized reason"
            }
            Some(AttemptFailure::CommitBudgetExceeded) => {
                "The assignment could not be recorded in time"
            }
            None => "No meeting controllers available",
        };

        // Fail-fast on a GC contract violation: return an internal (500) error, not
        // ServiceUnavailable (503). A GC-computed bad request is a server defect, not
        // transient unavailability; 503 would invite a retry that recomputes the same
        // bad request. The in-loop error! already logged the cause; the terminal log
        // here must NOT claim "after N attempts" (only one MC was tried).
        if matches!(
            last_failure,
            Some(AttemptFailure::Mc(McRejectionReason::InvalidRequest))
        ) {
            tracing::error!(
                target: "gc.service.assignment",
                meeting_id = %meeting_id,
                region = %region,
                "Failed to assign meeting: GC sent an invalid assignment request (contract violation); not retried"
            );
            return Err(GcError::Internal(reason_str.to_string()));
        }

        tracing::error!(
            target: "gc.service.assignment",
            meeting_id = %meeting_id,
            region = %region,
            tried_mcs = ?tried_mcs,
            "Failed to assign meeting after {} attempts",
            MAX_MC_ASSIGNMENT_RETRIES
        );

        Err(GcError::ServiceUnavailable(reason_str.to_string()))
    }
}

#[cfg(test)]
mod tests {
    // Loop-level behaviour (fail-fast, failover, metrics) is covered by the
    // #[sqlx::test] integration tests in tests/mc_assignment_rpc_tests.rs.
    use super::*;

    fn handler(grpc_endpoint: &str) -> MhAssignmentInfo {
        MhAssignmentInfo {
            mh_id: "mh-1".to_string(),
            webtransport_endpoint: "https://mh:443".to_string(),
            grpc_endpoint: grpc_endpoint.to_string(),
        }
    }

    #[test]
    fn selection_is_malformed_flags_empty_selection() {
        assert!(selection_is_malformed(&[]));
    }

    #[test]
    fn selection_is_malformed_flags_empty_grpc_endpoint() {
        assert!(selection_is_malformed(&[handler("")]));
        // Malformed even if only one of several handlers is bad.
        assert!(selection_is_malformed(&[
            handler("https://mh-1:50051"),
            handler(""),
        ]));
    }

    #[test]
    fn selection_is_malformed_flags_empty_id_or_url_in_lockstep_with_mc() {
        let mut no_id = handler("https://mh-1:50051");
        no_id.mh_id = String::new();
        assert!(selection_is_malformed(&[no_id]));
        let mut no_url = handler("https://mh-1:50051");
        no_url.webtransport_endpoint = String::new();
        assert!(selection_is_malformed(&[
            handler("https://mh-2:50051"),
            no_url
        ]));
    }

    #[test]
    fn selection_is_malformed_accepts_well_formed_selection() {
        assert!(!selection_is_malformed(&[handler("https://mh-1:50051")]));
        assert!(!selection_is_malformed(&[
            handler("https://mh-1:50051"),
            handler("https://mh-2:50051"),
        ]));
    }
}
