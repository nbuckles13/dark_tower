//! Metrics definitions for Media Handler per ADR-0011
//!
//! All metrics follow Prometheus naming conventions:
//! - `mh_` prefix for Media Handler
//! - `_total` suffix for counters
//! - `_seconds` suffix for duration histograms
//!
//! # Cardinality
//!
//! Labels are bounded to prevent cardinality explosion (ADR-0011). The
//! per-metric label sets, their permitted values and their cardinality are
//! catalogued in `docs/observability/metrics/mh-service.md`, which is the
//! single source of truth for them.
//!
//! They are deliberately **not** re-listed here. Four homes used to restate
//! them and three of the four were wrong: this block claimed `method` had
//! three values and omitted `register_meeting`, at the time the only value the
//! code emitted. A docstring that *points at* a binding cannot drift; one that
//! *restates* an enumeration is a copy.

use common::observability::labels::{
    RemovalTrigger, KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR, TRIGGER_LABEL,
};
use media_protocol::codec::{RejectReason, ALL_REJECT_REASONS};
use metrics::{counter, gauge, histogram, Counter, Gauge, Histogram};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use std::time::Duration;

/// Initialize Prometheus metrics recorder and return the handle
/// for serving metrics via HTTP.
///
/// ADR-0011: Must be called before any metrics are recorded.
/// Configures histogram buckets aligned with SLO targets.
///
/// # Errors
///
/// Returns error if Prometheus recorder fails to install (e.g., already installed).
pub fn init_metrics_recorder() -> Result<PrometheusHandle, String> {
    configured_prometheus_builder()?
        .install_recorder()
        .map_err(|e| format!("Failed to install Prometheus recorder: {e}"))
}

/// `mh_mc_heartbeat_latency_seconds` buckets (story 4 MH-2). Low end copied
/// from `mh_gc_heartbeat` (in-cluster gRPC); the top is 10 s, the largest
/// heartbeat INTERVAL (the largest per-attempt deadline is 3/4 of it, 7.5 s).
pub const MC_HEARTBEAT_LATENCY_BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000, 10.000,
];

// The top latency bucket must cover MC's largest heartbeat interval (N/3 at the
// shared ceiling). Raising the ceiling fails here until the bucket is widened.
const MC_HEARTBEAT_LATENCY_TOP_BUCKET: f64 = {
    let [.., top] = MC_HEARTBEAT_LATENCY_BUCKETS;
    top
};
const _: () = assert!(
    MC_HEARTBEAT_LATENCY_TOP_BUCKET * 1_000.0
        >= (common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS / 3) as f64,
    "mh_mc_heartbeat_latency's top bucket is below MC's largest heartbeat interval"
);

/// `mh_drain_duration_seconds` buckets (story 4 MH-3): signal receipt to the
/// exit decision. A drain ends empty (as soon as MC has moved every meeting
/// off, typically seconds) or at the deadline, `grace − 5 s` (30 s at the
/// deployed 35 s grace). The top bucket MUST stay above the deployed drain
/// window, or every deadline exit lands in `+Inf`; a unit test derives the
/// window from the deployed grace and checks this.
pub const DRAIN_DURATION_BUCKETS: [f64; 11] =
    [0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 45.0, 60.0];

/// Build the `PrometheusBuilder` with MH's production bucket configuration,
/// WITHOUT installing it globally. Single source of the exporter config so the
/// present-at-zero render test exercises the SAME builder production installs.
/// NOTE: that test proves present-at-0 under this exact config; it does NOT prove
/// `idle_timeout` is absent — `render()` runs synchronously at t≈0, before a
/// realistic minutes-scale `idle_timeout` would reap idle 0-series — so
/// idle_timeout-absence is a CONFIG-REVIEW checkpoint here, not a test-enforced
/// invariant (neither this test nor the Layer-7 env-test reliably backstops it).
fn configured_prometheus_builder() -> Result<PrometheusBuilder, String> {
    PrometheusBuilder::new()
        // GC heartbeat latency buckets - internal service call (p95 < 100ms)
        .set_buckets_for_metric(
            Matcher::Prefix("mh_gc_heartbeat".to_string()),
            &[
                0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000,
            ],
        )
        .map_err(|e| format!("Failed to set GC heartbeat buckets: {e}"))?
        // MH -> MC per-meeting heartbeat latency (story 4 MH-2). Low end copied
        // from `mh_gc_heartbeat` (in-cluster gRPC); the top is 10 s, the
        // largest INTERVAL (the largest per-attempt deadline is 3/4 of it,
        // 7.5 s).
        //
        // The top bucket rests on MC's heartbeat interval bound (interval =
        // N/3, N <= `common::config::MH_HEARTBEAT_TIMEOUT_CEILING_MS`), and is
        // const-asserted against it at [`MC_HEARTBEAT_LATENCY_BUCKETS`].
        .set_buckets_for_metric(
            Matcher::Prefix("mh_mc_heartbeat_latency".to_string()),
            &MC_HEARTBEAT_LATENCY_BUCKETS,
        )
        .map_err(|e| format!("Failed to set MC heartbeat buckets: {e}"))?
        // Planned drain duration (story 4 MH-3); see [`DRAIN_DURATION_BUCKETS`].
        .set_buckets_for_metric(
            Matcher::Prefix("mh_drain_duration".to_string()),
            &DRAIN_DURATION_BUCKETS,
        )
        .map_err(|e| format!("Failed to set drain duration buckets: {e}"))?
        // GC registration latency buckets - registration can be slower
        .set_buckets_for_metric(
            Matcher::Prefix("mh_gc_registration".to_string()),
            &[0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000],
        )
        .map_err(|e| format!("Failed to set GC registration buckets: {e}"))?
        // Token refresh latency buckets
        .set_buckets_for_metric(
            Matcher::Prefix("mh_token_refresh".to_string()),
            &[0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000],
        )
        .map_err(|e| format!("Failed to set token refresh buckets: {e}"))?
        // WebTransport handshake latency buckets (R-26)
        .set_buckets_for_metric(
            Matcher::Prefix("mh_webtransport_handshake".to_string()),
            &[
                0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000,
            ],
        )
        .map_err(|e| format!("Failed to set WebTransport handshake buckets: {e}"))?
        // Media forward-path latency (ADR-0036 §11). Registered in the same
        // file as the `histogram!` that resolves the handle, which is what
        // `dt-guard histogram-buckets` scans; a bucket set registered anywhere
        // else fails Layer 3.
        //
        // The edge slice is [`MEDIA_FORWARD_LATENCY_BUCKETS`] rather than a
        // literal here, so [`MEDIA_FORWARD_OBJECTIVE_SECONDS`] can be asserted
        // to be one of the edges. The `Matcher::Prefix` argument stays a
        // literal: the guard's regex captures a quoted first argument.
        .set_buckets_for_metric(
            Matcher::Prefix("mh_media_forward_latency".to_string()),
            &MEDIA_FORWARD_LATENCY_BUCKETS,
        )
        .map_err(|e| format!("Failed to set media forward latency buckets: {e}"))?
        // Pending-edge durations (story 3 R-4, R-30); see
        // [`EDGE_PENDING_DURATION_BUCKETS`].
        .set_buckets_for_metric(
            Matcher::Prefix("mh_media_edge_pending_duration".to_string()),
            &EDGE_PENDING_DURATION_BUCKETS,
        )
        .map_err(|e| format!("Failed to set edge pending duration buckets: {e}"))
}

/// Record a GC registration attempt.
///
/// Metric: `mh_gc_registration_total`
/// Labels: `status` (success | error)
/// Cardinality: 2
pub fn record_gc_registration(status: &str) {
    counter!("mh_gc_registration_total", "status" => status.to_string()).increment(1);
}

/// Record GC registration RPC latency.
///
/// Metric: `mh_gc_registration_duration_seconds`
/// Labels: none
/// Buckets: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
pub fn record_gc_registration_latency(duration: Duration) {
    histogram!("mh_gc_registration_duration_seconds").record(duration.as_secs_f64());
}

/// Record a GC heartbeat (load report) attempt.
///
/// Metric: `mh_gc_heartbeats_total`
/// Labels: `status` (success | error)
/// Cardinality: 2
pub fn record_gc_heartbeat(status: &str) {
    counter!("mh_gc_heartbeats_total", "status" => status.to_string()).increment(1);
}

/// Record GC heartbeat RPC latency.
///
/// Metric: `mh_gc_heartbeat_latency_seconds`
/// Labels: none
/// Buckets: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000]
pub fn record_gc_heartbeat_latency(duration: Duration) {
    histogram!("mh_gc_heartbeat_latency_seconds").record(duration.as_secs_f64());
}

/// Record a token refresh attempt.
///
/// Metric: `mh_token_refresh_total`
/// Labels: `status` (success | error)
/// Cardinality: 2
///
/// On error, also increments `mh_token_refresh_failures_total` with `error_type`.
pub fn record_token_refresh(status: &str, error_type: Option<&str>, duration: Duration) {
    counter!("mh_token_refresh_total", "status" => status.to_string()).increment(1);
    histogram!("mh_token_refresh_duration_seconds").record(duration.as_secs_f64());

    if let Some(err_type) = error_type {
        counter!(
            "mh_token_refresh_failures_total",
            "error_type" => err_type.to_string()
        )
        .increment(1);
    }
}

/// Record metrics for a token-refresh attempt (ADR-0032 Category B extraction).
///
/// Callable from `main.rs`'s `TokenManager::with_on_refresh` closure and from
/// unit/integration tests. Maps `TokenRefreshEvent.success: bool` to the
/// bounded `status` label and forwards `error_category` + `duration` into
/// `record_token_refresh`. Production emission is byte-identical to the prior
/// inline closure body at `main.rs:114-122`.
pub fn record_token_refresh_metrics(event: &common::token_manager::TokenRefreshEvent) {
    let status = if event.success { "success" } else { "error" };
    record_token_refresh(status, event.error_category, event.duration);
}

/// The `method` label on `mh_grpc_requests_total`: one value per RPC on
/// `MediaHandlerService`.
///
/// **The method set is `internal.proto`'s `MediaHandlerService` service block,
/// which is the source of truth: `RegisterMeeting`, `EndMeeting` and
/// `GetMeetingRegistration`.** This enum is its compile-checked local binding,
/// and it is the label vocabulary's only home
/// (`docs/observability/label-taxonomy.md`). Every value is emitted and
/// zero-initialised with both statuses, so each of the six series is present
/// from process start.
///
/// ADR-0036 §8: FORWARDING POLICY gains fields, never sibling RPCs, so a new
/// forwarding knob never lands here. Meeting lifecycle teardown is a distinct
/// concern with its own RPC (story 2 R-20), and `GetMeetingRegistration` is a
/// read that changes nothing, which is why the set has three members. Another
/// RPC on the service is a compile error at
/// [`GrpcMethod::as_label`] and at the written-out length of
/// [`GrpcMethod::ALL`], which is the catalogued cardinality. The `register`,
/// `route_media` and `stream_telemetry` values retired with the 2026-09-01
/// reshape can never appear again: the proto's tombstone block forbids
/// resurrecting the names.
///
/// A recorder that took a free `&str` method, or none, could count a teardown
/// as a `RegisterMeeting` receipt — forging the R-26 receipt signal
/// `method="register_meeting"` exists to be. Taking this enum is what prevents
/// that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcMethod {
    /// `MediaHandlerService.RegisterMeeting` — the ADR-0036 §8 control plane.
    RegisterMeeting,
    /// `MediaHandlerService.EndMeeting` — meeting teardown (story 2 R-20).
    EndMeeting,
    /// `MediaHandlerService.GetMeetingRegistration` — the read-only "is this
    /// meeting registered here" query.
    GetMeetingRegistration,
}

impl GrpcMethod {
    /// Every value, in `internal.proto` service-block order. The one
    /// hand-maintained list — same reasoning as [`PolicyApplyOutcome::ALL`].
    pub const ALL: [Self; 3] = [
        Self::RegisterMeeting,
        Self::EndMeeting,
        Self::GetMeetingRegistration,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::RegisterMeeting => "register_meeting",
            Self::EndMeeting => "end_meeting",
            Self::GetMeetingRegistration => "get_meeting_registration",
        }
    }
}

/// Record an incoming gRPC request from MC.
///
/// Metric: `mh_grpc_requests_total`
/// Labels: `method` (the three [`GrpcMethod`] values — `internal.proto`'s
///   service block is the source of truth for the set), `status`
///   (success | error)
/// Cardinality: 6 = 3 methods x 2 statuses
pub fn record_grpc_request(method: GrpcMethod, status: &str) {
    counter!(
        "mh_grpc_requests_total",
        "method" => method.as_label(),
        "status" => status.to_string()
    )
    .increment(1);
}

/// Record the outcome of an ADR-0036 §8 forwarding-policy apply.
///
/// Metric: `mh_media_policy_applies_total`
/// Labels: `outcome` (the [`PolicyApplyOutcome`] variants — the compile-checked
///   [`PolicyApplyOutcome::ALL`] is the count), `key_custody` (single value `operator`)
///
/// Counts **registrations whose policy MH considered** — every terminal path
/// from the first read of a policy-bearing field (`egress_streams`,
/// `selection_rules`, `policy_generation`) onward, exactly once. Checks that
/// read only the caller-identity and reachability scalars (`meeting_id`,
/// `mc_id`, `mc_grpc_endpoint`) are *pre-boundary* and stay on
/// `mh_grpc_requests_total{method="register_meeting",status="error"}` alone: "MC's assignment computation
/// produced a policy MH will not apply" and "this caller's endpoint is
/// malformed" have different owners and different remedies, and folding them
/// into one series makes the sum unusable as a denominator.
///
/// The label key is `outcome`, not `status`. `status` is `label-taxonomy.md`'s
/// *coarse, fleet-wide shared* classification; this is a fine-grained,
/// metric-local taxonomy in which each value names a distinct remedy — and
/// `internal.proto` already names the MC-side counterpart of this same RPC
/// `outcome`, so both ends of the handshake carry one label key.
///
/// Emits no generation value, no `meeting_id` (raw or hashed), and no stream
/// identity. Generations belong in the log line and in this metric's *value*;
/// as labels they would be unbounded, one new series per policy change.
pub fn record_media_policy_apply(outcome: PolicyApplyOutcome) {
    counter!(
        "mh_media_policy_applies_total",
        "outcome" => outcome.as_label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Bounded `outcome` label values for `mh_media_policy_applies_total`.
///
/// An enum rather than a free `&str` so the label set is closed at the type
/// level: a typo or a sixth value is a compile error, not a new time series
/// discovered in production.
///
/// Each value exists because its **remedy differs**, which is the test for
/// whether a bounded outcome label is doing any work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyApplyOutcome {
    /// The live forward path reflects the generation MC sent. Covers a fresh
    /// install and an idempotent re-assert of an already-installed generation.
    ///
    /// The re-assert case belongs here, not under `RejectedStale`: ADR-0036
    /// §8's cadence re-asserts every meeting every <=10 s in perfect health, so
    /// counting it as a rejection would drive that series monotonically upward
    /// in the steady state and make any alert on it dead on arrival.
    Applied,
    /// Nothing installed because the handler is already ahead of the policy:
    /// a generation strictly lower than the installed one (reordered or
    /// retried delivery on the MC→MH path; abnormal), or a policy whose meeting
    /// an `EndMeeting` released between the apply being queued and being run.
    ///
    /// The second cause lands HERE only when the carrying RPC was still
    /// waiting for the reply, i.e. a release inside one live RPC, which MC's
    /// quiesce prevents. In the case the released-meeting guard exists for,
    /// the RPC had already timed out (counted `apply_failed`) and the refusal
    /// is NOT on this metric: it is on `mh_media_released_meeting_apply_refusals_total`,
    /// recorded by the session actor. Do not read a flat `rejected_stale` as
    /// "no late apply was refused".
    RejectedStale,
    /// `policy_generation` was 0 — MC named no generation.
    ///
    /// The **expected steady state for the whole task-11→task-13 window**, when
    /// MC has not yet begun emitting real generations. It is also the value the
    /// *rejection* will land on once task 13 turns enforcement on: two eras,
    /// one value, no rename, and the series falls to zero exactly when MC
    /// starts sending >= 1.
    NoGeneration,
    /// The policy failed structural validation. MC sent bad policy; the remedy
    /// is upstream. Distinct from `ApplyFailed` so an MC policy bug is never
    /// indistinguishable from an MH internal fault.
    RejectedInvalid,
    /// MH could not install it — mailbox full, apply timed out, actor gone, or
    /// the aggregate egress-edge bound. The prior generation stays live.
    ApplyFailed,
    /// Installing would take the handler's installed egress streams above its
    /// derived egress STREAM ceiling — a CAPACITY refusal (story 2 R-19), not
    /// an MC bug and not an MH fault. The prior generation stays live.
    ///
    /// Its own value, not folded into `ApplyFailed`, because the remedy
    /// differs (budget / placement, not MH internals) and because under a
    /// deliberately small placeholder budget it is EXPECTED: folding it into
    /// `apply_failed` would abort the deploy bake gate in
    /// `docs/runbooks/mh-deployment.md` on ordinary capacity pressure. The same
    /// event is counted, with the same token, on
    /// `mh_media_stream_admission_total` — different denominators; do not sum.
    RejectedStreamCeiling,
    /// The registration would take this handler past `MH_MAX_REGISTERED_MEETINGS`
    /// (story 2 R-21) — a RESOURCE-EXHAUSTION refusal of a NEW meeting id.
    /// Nothing was upserted, promoted or applied.
    ///
    /// Its own value because the remedy differs from both neighbours: not
    /// capacity (`rejected_stream_ceiling`: budget / placement) and not an MH
    /// fault (`apply_failed`: MH internals), but "which meetings are held and
    /// why were they not released" — leaked registrations (an `EndMeeting` that
    /// never arrived), an empty-meeting flood, or genuine load. Counted as a
    /// policy outcome because the check runs AFTER the policy boundary
    /// (validation has read the policy-bearing fields), so the
    /// one-outcome-per-post-boundary-path identity requires exactly one value
    /// here. It is NOT an admission decision — the check is on the register
    /// path and fires before config-apply admission ever runs — so it has no
    /// `mh_media_stream_admission_total` counterpart.
    RejectedMeetingCap,
    /// The registration's egress set and its declared source streams disagree
    /// (story 3 R-20; `internal.proto` `SourceStream`): a candidate names a
    /// stream absent from `source_streams` (every candidate, when
    /// `source_streams` is absent or empty — there is no fallback reading), or
    /// one egress's candidates declare different transport modes. Refused
    /// whole; the prior generation stays live.
    ///
    /// Its own value, not folded into `RejectedInvalid`, because the remedy
    /// differs: every field parsed, but MC's declaration and MC's assignment
    /// contradict each other — declaration drift inside one MC computation.
    /// MC sees the same `invalid_argument` status as `rejected_invalid`.
    /// Consumer: observability's MH transport-inconsistency alert (A8).
    RejectedTransportInconsistent,
}

impl PolicyApplyOutcome {
    /// Every value of this enum, in catalog order.
    ///
    /// **The one hand-maintained list, and it lives here.** `as_label`'s
    /// wildcard-free `match` is the only thing a new variant forces an update
    /// to; every *enumeration* of the variants elsewhere would compile clean
    /// while staying silently short, and the enumerations that go short first
    /// are the exhaustiveness tests whose whole job is to be complete.
    /// `media-protocol`'s `reject_reasons!` macro and its `ALL_REJECT_REASONS`
    /// slice exist for exactly this failure; that macro is not exported and
    /// lives in a Guarded Shared Area, so this applies the pattern locally.
    /// Every consumer — the recorders' tests, the cardinality test and the
    /// integration label assertions — iterates this slice.
    /// The length is written out rather than inferred: it is the catalogued
    /// cardinality of the `outcome` label, so a variant added to this array
    /// without the catalog and the dashboard being revisited fails to compile
    /// here first.
    pub const ALL: [Self; 8] = [
        Self::Applied,
        Self::RejectedStale,
        Self::NoGeneration,
        Self::RejectedInvalid,
        Self::ApplyFailed,
        Self::RejectedStreamCeiling,
        Self::RejectedMeetingCap,
        Self::RejectedTransportInconsistent,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::RejectedStale => "rejected_stale",
            Self::NoGeneration => "no_generation",
            Self::RejectedInvalid => "rejected_invalid",
            Self::ApplyFailed => "apply_failed",
            Self::RejectedStreamCeiling => "rejected_stream_ceiling",
            Self::RejectedMeetingCap => "rejected_meeting_cap",
            Self::RejectedTransportInconsistent => "rejected_transport_inconsistent",
        }
    }
}

// =============================================================================
// Meeting teardown (story 2 R-20)
// =============================================================================

/// Bounded `outcome` values for `mh_media_meeting_teardowns_total` — one per
/// `EndMeeting` the session actor decided.
///
/// Three values because there are three remedies. A request refused BEFORE the
/// actor decided (malformed ids; the actor unreachable or slow) records no
/// outcome here, only `mh_grpc_requests_total{method="end_meeting",
/// status="error"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingTeardownOutcome {
    /// The registering MC ended the meeting: its registration and routes are
    /// gone, its edges are back in the budget, its active connections closed.
    Released,
    /// No registration held for that meeting id — acknowledged as an
    /// idempotent no-op. Expected: MC calls EVERY handler in the meeting's
    /// assigned set, including ones it never registered with. Climbing well
    /// above `released` is an MC-side signal (double sends, or MC ending
    /// meetings this handler never held).
    UnknownMeeting,
    /// A different `mc_id` than the one that registered the meeting asked to
    /// end it: refused with `FAILED_PRECONDITION`, nothing released. A
    /// misrouted or stale MC — or a `service.write.mh` holder acting on a
    /// meeting it does not own (the scope-only authorization model; see
    /// `docs/TODO.md` "MH does not verify meeting ownership").
    RejectedOwnership,
    /// An `EndMeeting` whose `cause` is `UNSPECIFIED` or a number outside
    /// `ReleaseCause`: refused `INVALID_ARGUMENT` before any state changed
    /// (story 4 MH-2; `EndMeetingRequest.cause`).
    ///
    /// THE ONE OUTCOME RECORDED AT THE gRPC BOUNDARY, not by the session
    /// actor: the cause is checked before the request reaches the actor, so
    /// the actor never decides it. Every other value is the actor's decision.
    ///
    /// Non-zero means an MC below story 4 MC-B1 (which sends no cause) is in
    /// the fleet: see `docs/runbooks/mh-deployment.md` §Rollback, the MH-2
    /// coupling paragraph.
    RejectedInvalidCause,
}

impl MeetingTeardownOutcome {
    /// Every value, in catalog order. The one hand-maintained list — same
    /// reasoning as [`PolicyApplyOutcome::ALL`].
    pub const ALL: [Self; 4] = [
        Self::Released,
        Self::UnknownMeeting,
        Self::RejectedOwnership,
        Self::RejectedInvalidCause,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Released => "released",
            Self::UnknownMeeting => "unknown_meeting",
            Self::RejectedOwnership => "rejected_ownership",
            Self::RejectedInvalidCause => "rejected_invalid_cause",
        }
    }
}

/// Record a teardown outcome decided OUTSIDE the session actor — only
/// [`MeetingTeardownOutcome::RejectedInvalidCause`] today (the gRPC boundary's
/// cause check). The actor records its own decisions through
/// [`SessionMetricHandles::record_teardown`].
///
/// Metric: `mh_media_meeting_teardowns_total`
/// Labels: `outcome`, `key_custody` (single value `operator`)
pub fn record_meeting_teardown(outcome: MeetingTeardownOutcome) {
    counter!(
        "mh_media_meeting_teardowns_total",
        "outcome" => outcome.as_label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

// =============================================================================
// MH -> MC per-meeting heartbeat (story 4 MH-2; ADR-0039 §1, §6, §8)
// =============================================================================

/// Bounded `outcome` values for `mh_mc_heartbeats_total`: exactly ONE per beat
/// the session actor built, on every exit of the send path.
///
/// Matches the `mh_gc_heartbeats_total` convention (no `key_custody`: not an
/// `mh_media_*` series). Volume is per meeting per interval; cardinality is
/// fixed at five.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McHeartbeatOutcome {
    /// MC answered with a response (whatever the verdict).
    Success,
    /// The call completed with a gRPC status (incl. `FAILED_PRECONDITION`,
    /// `UNIMPLEMENTED`), a transport error, an undialable endpoint, or no
    /// usable service token (nothing sent: fail closed).
    Error,
    /// The per-attempt deadline (below the meeting's interval) expired. Not
    /// retried: the next tick is the retry.
    Timeout,
    /// The meeting's previous beat was still in flight, so this one was not
    /// sent (at most one outstanding beat per meeting).
    SkippedInFlight,
    /// The actor's bounded hand-off queue to the sender task was full, so the
    /// beat was dropped; the actor never blocks on it.
    DroppedQueueFull,
}

impl McHeartbeatOutcome {
    /// Every value, in catalog order.
    pub const ALL: [Self; 5] = [
        Self::Success,
        Self::Error,
        Self::Timeout,
        Self::SkippedInFlight,
        Self::DroppedQueueFull,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::SkippedInFlight => "skipped_in_flight",
            Self::DroppedQueueFull => "dropped_queue_full",
        }
    }
}

/// Record one heartbeat's outcome.
///
/// Metric: `mh_mc_heartbeats_total`
/// Labels: `outcome` ([`McHeartbeatOutcome`])
/// Cardinality: 5
pub fn record_mc_heartbeat(outcome: McHeartbeatOutcome) {
    counter!("mh_mc_heartbeats_total", "outcome" => outcome.as_label()).increment(1);
}

/// Record one heartbeat RPC's latency, for a call that completed ON THE WIRE
/// (`success`, or an `error` carrying a gRPC status). A `timeout`, skip, drop,
/// or an `error` that sent nothing is never observed.
///
/// Metric: `mh_mc_heartbeat_latency_seconds`
/// Labels: none
pub fn record_mc_heartbeat_latency(duration: Duration) {
    histogram!("mh_mc_heartbeat_latency_seconds").record(duration.as_secs_f64());
}

/// Bounded `outcome` values for `mh_mc_heartbeat_verdicts_total`: what MC's
/// answer to one beat MEANT, separate from whether the call completed
/// (`mh_mc_heartbeats_total`). There is no `unknown` value (ADR-0039 R4-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McHeartbeatVerdict {
    /// OWNED: this handler is in the meeting's set. Nothing done.
    Owned,
    /// RELEASED with a removal trigger or `MEETING_ENDED`, acted on: the
    /// meeting was released.
    Released,
    /// RELEASED for a registration that no longer exists or was re-registered
    /// (different `mc_id`/endpoint) while the beat was in flight: dropped,
    /// nothing done. Expected near zero.
    ReleasedStale,
    /// RELEASED with cause `UNSPECIFIED` (or an unknown cause number): MC's
    /// documented misroute. It STILL ends the meeting. Expected zero.
    Misroute,
    /// `FAILED_PRECONDITION`: the answering MC is not the meeting's registered
    /// one. Nothing done (ADR-0039 §6 owner check). Expected zero.
    OwnerMismatch,
    /// A response whose verdict is `UNSPECIFIED` or an unknown number:
    /// malformed. Nothing done, never read as OWNED or RELEASED.
    UnspecifiedVerdict,
}

impl McHeartbeatVerdict {
    /// Every value, in catalog order.
    pub const ALL: [Self; 6] = [
        Self::Owned,
        Self::Released,
        Self::ReleasedStale,
        Self::Misroute,
        Self::OwnerMismatch,
        Self::UnspecifiedVerdict,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Released => "released",
            Self::ReleasedStale => "released_stale",
            Self::Misroute => "misroute",
            Self::OwnerMismatch => "owner_mismatch",
            Self::UnspecifiedVerdict => "unspecified_verdict",
        }
    }
}

/// Record one heartbeat verdict.
///
/// Metric: `mh_mc_heartbeat_verdicts_total`
/// Labels: `outcome` ([`McHeartbeatVerdict`])
/// Cardinality: 6
pub fn record_mc_heartbeat_verdict(verdict: McHeartbeatVerdict) {
    counter!("mh_mc_heartbeat_verdicts_total", "outcome" => verdict.as_label()).increment(1);
}

/// The `trigger` label of `mh_media_handler_releases_total`: MH's OWN
/// vocabulary, which WRAPS the fleet-wide [`RemovalTrigger`] (never extends it;
/// see its doc in `crates/common`).
///
/// - [`Self::Removal`]: MC removed this handler (a removal-cause `EndMeeting`
///   or RELEASED verdict), projected from the wire `ReleaseCause`.
/// - [`Self::OwnerSilence`]: **MH-local, outside the `ReleaseCause`
///   projection** — it never crosses the wire. MH released the meeting
///   because its owning MC had not communicated for
///   `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` (ADR-0039 §6). `clients="none"`
///   is routine cleanup after an MC rollout; `clients="present"` means people
///   stayed attached to a meeting no MC owned for the whole window.
///
/// The drain-deadline shed is NOT here: it is counted only on
/// `mh_drain_meetings_shed_total` (one home per event).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseTrigger {
    /// A removal by MC, with its fleet-wide trigger.
    Removal(RemovalTrigger),
    /// MH-local owner-silence release.
    OwnerSilence,
}

// The zero-init list must carry every fleet-wide removal trigger plus the
// one MH-local value: a new `RemovalTrigger` fails here until it is added.
const _: () = assert!(ReleaseTrigger::ALL.len() == RemovalTrigger::ALL.len() + 1);

impl ReleaseTrigger {
    /// Every value, in catalog order: the three removal triggers, then
    /// `owner_silence`.
    pub const ALL: [Self; 4] = [
        Self::Removal(RemovalTrigger::HeartbeatTimeout),
        Self::Removal(RemovalTrigger::ApplyLag),
        Self::Removal(RemovalTrigger::PlannedTransfer),
        Self::OwnerSilence,
    ];

    /// The `trigger` label value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Removal(trigger) => trigger.label(),
            Self::OwnerSilence => "owner_silence",
        }
    }
}

/// Bounded `clients` values for `mh_media_handler_releases_total`: whether the
/// released meeting had at least one active connection at release. Read from
/// the SAME predicate as `mh_media_meetings_without_clients`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseClients {
    /// At least one active connection (a session that has begun its bind
    /// counts).
    Present,
    /// No active connection.
    None,
}

impl ReleaseClients {
    /// Every value, in catalog order.
    pub const ALL: [Self; 2] = [Self::Present, Self::None];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::None => "none",
        }
    }

    /// From the one "has clients" predicate.
    #[must_use]
    pub const fn from_present(present: bool) -> Self {
        if present {
            Self::Present
        } else {
            Self::None
        }
    }
}

// =============================================================================
// Egress-budget admission (story 2 R-19; ADR-0036 §11)
// =============================================================================

/// Bounded `outcome` values for `mh_media_stream_admission_total`.
///
/// One ADMISSION DECISION is made per generation-advancing policy apply the
/// session actor processes (stale and equal-generation applies are not
/// admission decisions). Sibling of [`PolicyApplyOutcome`], deliberately not
/// merged with it: the two counters have different denominators — see the
/// catalog for the identity between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamAdmissionOutcome {
    /// The projected installed egress streams fit the derived stream ceiling.
    Admitted,
    /// The projected installed egress streams exceed the derived stream
    /// ceiling; nothing was installed.
    RejectedStreamCeiling,
}

impl StreamAdmissionOutcome {
    /// Every value, in catalog order. The one hand-maintained list — same
    /// reasoning as [`PolicyApplyOutcome::ALL`].
    pub const ALL: [Self; 2] = [Self::Admitted, Self::RejectedStreamCeiling];

    /// The wire label value.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::RejectedStreamCeiling => "rejected_stream_ceiling",
        }
    }
}

/// The `basis` label on `mh_media_egress_budget_bytes_per_second`.
///
/// `unmeasured` because ADR-0036 records that the egress budget has "no
/// measurement behind it" (an open item): the configured budget is a declared
/// figure, not a measured capacity. When that open item closes this value
/// changes. A `&'static str` constant for the same reason as
/// `KEY_CUSTODY_OPERATOR` — never derived from config or a feature flag.
///
/// **No panel or alert may select on `basis`**: a `{basis="unmeasured"}`
/// selector goes silently empty on exactly the day the measurement lands.
pub const EGRESS_BUDGET_BASIS_UNMEASURED: &str = "unmeasured";

/// Publish the static capacity and resource-guard gauges: the egress-budget
/// admission chain plus the two resource bounds' limits. Call ONCE, at
/// startup, AFTER [`init_metrics_recorder`] — a `gauge!().set()` before the
/// recorder exists goes nowhere and the series silently never appear.
///
/// Every value is read from the ONE config field its enforcement reads, never
/// a parallel constant or a re-conversion:
/// - `mh_media_egress_budget_bytes_per_second` — the CONVERTED budget (bytes;
///   the key is bits, converted once at load);
/// - `mh_media_egress_stream_ceiling` — the derived ceiling, the same field
///   admission enforces and `gc_client` advertises as `max_streams`;
/// - `mh_media_egress_stream_ceiling_recommended_min` — the ADVISORY constant
///   (never an alert input);
/// - `mh_media_stream_admission_rejection_ratio_threshold` — the same field
///   the session actor's threshold log reads, so the exhaustion alert is a
///   bare gauge-to-gauge comparison with no `PromQL` literal;
/// - `mh_media_egress_edges_limit` — `PolicyLimits::max_total_egress_edges`,
///   the field `MhMediaService` hands the session actor on every apply. A
///   RESOURCE GUARD, not a saturation denominator: the stream ceiling is the
///   bound that binds (config load refuses a ceiling above this);
/// - `mh_media_registered_meetings_limit` —
///   `PolicyLimits::max_registered_meetings`, the field the actor's
///   registration cap reads, so a registered-meetings alert needs no literal.
/// - `mh_media_egress_streams_per_meeting_limit`,
///   `mh_media_candidate_sources_per_egress_limit`,
///   `mh_media_source_streams_per_meeting_limit` — the three `PolicyLimits`
///   PRE-ALLOCATION bounds registration validation reads;
/// - `mh_media_policy_apply_timeout_seconds` —
///   `PolicyLimits::policy_apply_timeout_ms`, in SECONDS (ms / 1000);
/// - `mh_media_stream_cost_{audio,video}_bytes_per_second` — the ENFORCED
///   per-stream costs, DERIVED at load from the shared `media-codec-profile`
///   (bits derived, bytes on the gauge, `div_ceil(8)`), the divisors of the
///   stream ceiling.
///
/// These are CONFIG REFLECTIONS, not signals: no alert selects on them. They
/// are also how env-tests read the configuration the RUNNING process loaded
/// (`crates/env-tests/tests/01_mh_deployment_config.rs`): per-process, static
/// for the process lifetime, and immune to log rotation.
#[expect(
    clippy::cast_precision_loss,
    reason = "gauge values are f64 by the metrics API; a budget or cost above 2^53 bytes/s is \
              not a real configuration, and the ceiling and every policy bound are bounded far \
              below that at load"
)]
pub fn publish_egress_admission(
    admission: &crate::config::EgressAdmission,
    policy_limits: &crate::config::PolicyLimits,
) {
    gauge!(
        "mh_media_egress_budget_bytes_per_second",
        "basis" => EGRESS_BUDGET_BASIS_UNMEASURED,
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(admission.budget_bytes_per_second as f64);
    gauge!(
        "mh_media_egress_stream_ceiling",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(f64::from(admission.stream_ceiling));
    gauge!(
        "mh_media_egress_stream_ceiling_recommended_min",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(crate::config::EGRESS_STREAM_CEILING_RECOMMENDED_MIN as f64);
    gauge!(
        "mh_media_stream_admission_rejection_ratio_threshold",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(admission.rejection_ratio_threshold);
    gauge!(
        "mh_media_egress_edges_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.max_total_egress_edges as f64);
    gauge!(
        "mh_media_registered_meetings_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.max_registered_meetings as f64);
    gauge!(
        "mh_media_egress_streams_per_meeting_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.max_egress_streams_per_meeting as f64);
    gauge!(
        "mh_media_candidate_sources_per_egress_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.max_candidate_sources_per_egress as f64);
    gauge!(
        "mh_media_source_streams_per_meeting_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.max_source_streams_per_meeting as f64);
    gauge!(
        "mh_media_policy_apply_timeout_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(policy_limits.policy_apply_timeout_ms as f64 / 1000.0);
    gauge!(
        "mh_media_stream_cost_audio_bytes_per_second",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(admission.stream_cost_audio_bytes_per_second as f64);
    gauge!(
        "mh_media_stream_cost_video_bytes_per_second",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(admission.stream_cost_video_bytes_per_second as f64);
}

/// Metric handles the session actor uses — admission, capacity occupancy and
/// teardown — resolved ONCE when the actor is built (the session manager is
/// constructed after the recorder is installed in `main`).
///
/// One struct because one actor owns every value these publish, and it is the
/// only place those values change: the gauges are set from the actor's own
/// state at each mutation site, never maintained by increments elsewhere.
#[derive(Debug, Clone)]
pub struct SessionMetricHandles {
    /// Indexed by [`StreamAdmissionOutcome::ALL`] order.
    decisions: [Counter; 2],
    rejection_ratio: Gauge,
    egress_edges: Gauge,
    stream_sources_declared: Gauge,
    registered_meetings: Gauge,
    /// Indexed by [`MeetingTeardownOutcome::ALL`] order.
    teardowns: [Counter; 4],
    /// `mh_media_handler_releases_total`, indexed by
    /// [`ReleaseTrigger::ALL`] x [`ReleaseClients::ALL`] order.
    releases: [[Counter; 2]; 4],
    /// `mh_media_meetings_without_clients`.
    meetings_without_clients: Gauge,
    /// `mh_media_released_meeting_apply_refusals_total`: see
    /// [`SessionMetricHandles::record_released_meeting_apply_refusal`].
    released_meeting_apply_refusals: Counter,
}

impl SessionMetricHandles {
    /// Count one admission decision.
    pub fn record(&self, outcome: StreamAdmissionOutcome) {
        let [admitted, rejected] = &self.decisions;
        match outcome {
            StreamAdmissionOutcome::Admitted => admitted.increment(1),
            StreamAdmissionOutcome::RejectedStreamCeiling => rejected.increment(1),
        }
    }

    /// Count one `EndMeeting` decision.
    pub fn record_teardown(&self, outcome: MeetingTeardownOutcome) {
        let [released, unknown, rejected, invalid_cause] = &self.teardowns;
        match outcome {
            MeetingTeardownOutcome::Released => released.increment(1),
            MeetingTeardownOutcome::UnknownMeeting => unknown.increment(1),
            MeetingTeardownOutcome::RejectedOwnership => rejected.increment(1),
            MeetingTeardownOutcome::RejectedInvalidCause => invalid_cause.increment(1),
        }
    }

    /// Count one handler release (ADR-0039 §6, §8): a removal-cause
    /// `EndMeeting`, a RELEASED verdict carrying a removal trigger, or the
    /// MH-local owner-silence release. `MEETING_ENDED` (and the misroute) stay
    /// on `mh_media_meeting_teardowns_total{outcome="released"}`, and a
    /// drain-deadline shed only on `mh_drain_meetings_shed_total`: one home per
    /// event.
    ///
    /// Metric: `mh_media_handler_releases_total`
    /// Labels: `trigger` ([`ReleaseTrigger`]), `clients` ([`ReleaseClients`]),
    /// `key_custody`
    /// Cardinality: 8. `trigger="heartbeat_timeout", clients="present"` is the
    /// false-declaration ground truth only MH can see.
    pub fn record_handler_release(&self, trigger: ReleaseTrigger, clients: ReleaseClients) {
        let [heartbeat_timeout, apply_lag, planned_transfer, owner_silence] = &self.releases;
        let [present, none] = match trigger {
            ReleaseTrigger::Removal(RemovalTrigger::HeartbeatTimeout) => heartbeat_timeout,
            ReleaseTrigger::Removal(RemovalTrigger::ApplyLag) => apply_lag,
            ReleaseTrigger::Removal(RemovalTrigger::PlannedTransfer) => planned_transfer,
            ReleaseTrigger::OwnerSilence => owner_silence,
        };
        match clients {
            ReleaseClients::Present => present.increment(1),
            ReleaseClients::None => none.increment(1),
        }
    }

    /// Publish registered meetings with zero active connections (the zombie
    /// and leak arm). ALWAYS recomputed from the actor's state on its tick and
    /// set, never delta-maintained.
    #[expect(
        clippy::cast_precision_loss,
        reason = "registered meetings are bounded by MH_MAX_REGISTERED_MEETINGS (<= 2^16)"
    )]
    pub fn publish_meetings_without_clients(&self, count: usize) {
        self.meetings_without_clients.set(count as f64);
    }

    /// Count one policy the session actor's released-meeting guard refused:
    /// an apply queued before an `EndMeeting` released its meeting, run after.
    ///
    /// Metric: `mh_media_released_meeting_apply_refusals_total`
    /// Labels: `key_custody` (single value `operator`)
    /// Cardinality: 1. No meeting, MC, handler or generation identity
    /// (ADR-0036 §11); those are on the guard's WARN.
    ///
    /// # A SEPARATE series, never a value of `mh_media_policy_applies_total`
    ///
    /// That metric counts REGISTRATIONS, exactly once each, in the gRPC
    /// handler. The case this counts produces a SECOND terminal event for one
    /// registration: the handler already recorded `apply_failed` when the RPC
    /// timed out, and this refusal happens later, in a different component.
    /// Folding it into that partition would make the sum stop counting
    /// registrations. So the two are NOT disjoint: one registration can appear
    /// on both. Never sum them and never build a ratio across them.
    ///
    /// Counted on EVERY guard refusal, whether or not the reply was delivered,
    /// so this series is the guard's own firing count. A delivered reply is
    /// also counted `rejected_stale` by the handler (the same event on two
    /// counters with different denominators; do not sum).
    ///
    /// Present at zero from process start. Non-zero is NOT a fault: it is the
    /// guard doing its job on the proto's deadline race (fate A on
    /// `EndMeetingRequest`). No alert.
    ///
    /// # This counter can NEVER detect a late registration
    ///
    /// A registration that lands AFTER `EndMeeting` re-registers the meeting,
    /// so the guard passes it by construction and this series stays flat (the
    /// proto's fate A/C orthogonality). ADR-0039 dropped the periodic
    /// re-assert; such a late registration is fenced instead by MC's RELEASED
    /// answer to its first heartbeat (`mh_mc_heartbeat_verdicts_total`,
    /// `mh_media_meeting_teardowns_total{outcome="released"}`). Never alert on
    /// this series for that purpose.
    pub fn record_released_meeting_apply_refusal(&self) {
        self.released_meeting_apply_refusals.increment(1);
    }

    /// Publish the windowed rejection ratio (never NaN; see
    /// `session::admission::AdmissionWindow::ratio`).
    pub fn publish_rejection_ratio(&self, ratio: f64) {
        self.rejection_ratio.set(ratio);
    }

    /// Publish installed egress streams on this handler — the same
    /// `total_edges()` `gc_client` reports as `current_streams`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "installed egress streams are bounded by MH_MAX_TOTAL_EGRESS_EDGES (<= 2^20)"
    )]
    pub fn publish_egress_edges(&self, edges: usize) {
        self.egress_edges.set(edges as f64);
    }

    /// Publish `STREAM_PER_GROUP` source streams declared across every
    /// installed policy on this handler — ALWAYS recomputed from the installed
    /// snapshot at each apply/release, never delta-maintained.
    #[expect(
        clippy::cast_precision_loss,
        reason = "declared source streams are bounded by MH_MAX_SOURCE_STREAMS_PER_MEETING x meetings (<= 2^30)"
    )]
    pub fn publish_stream_sources_declared(&self, count: usize) {
        self.stream_sources_declared.set(count as f64);
    }

    /// Publish how many meetings this handler holds registered.
    ///
    /// ALWAYS the map's current length, set at every mutation site — never
    /// incremented or decremented. A delta-maintained gauge drifts permanently
    /// the first time a removal path is missed and never self-heals.
    #[expect(
        clippy::cast_precision_loss,
        reason = "registered meetings are bounded by MH_MAX_REGISTERED_MEETINGS (<= 2^16)"
    )]
    pub fn publish_registered_meetings(&self, count: usize) {
        self.registered_meetings.set(count as f64);
    }
}

/// Resolve the session actor's handles. Resolving each counter registers its
/// series at zero, and every gauge is published by the actor at construction,
/// so every series here exists from boot.
#[must_use]
pub fn resolve_session_handles() -> SessionMetricHandles {
    SessionMetricHandles {
        decisions: StreamAdmissionOutcome::ALL.map(|outcome| {
            counter!(
                "mh_media_stream_admission_total",
                "outcome" => outcome.as_label(),
                KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
            )
        }),
        rejection_ratio: gauge!(
            "mh_media_stream_admission_rejection_ratio",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
        egress_edges: gauge!(
            "mh_media_egress_edges",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
        stream_sources_declared: gauge!(
            "mh_media_stream_sources_declared",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
        registered_meetings: gauge!(
            "mh_media_registered_meetings",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
        teardowns: MeetingTeardownOutcome::ALL.map(|outcome| {
            counter!(
                "mh_media_meeting_teardowns_total",
                "outcome" => outcome.as_label(),
                KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
            )
        }),
        releases: ReleaseTrigger::ALL.map(|trigger| {
            ReleaseClients::ALL.map(|clients| {
                counter!(
                    "mh_media_handler_releases_total",
                    TRIGGER_LABEL => trigger.label(),
                    "clients" => clients.as_label(),
                    KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
                )
            })
        }),
        meetings_without_clients: gauge!(
            "mh_media_meetings_without_clients",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
        // ANCHOR (DRY): `mh_media_released_meeting_apply_refusals_total` — prose
        // consumers that must hold this exact string, none of them guard-covered
        // (no guard reads metric names out of proto comments, Rust doc-comments,
        // `docs/TODO.md` or runbook prose), so a rename here must sweep them:
        //   - `proto/dark_tower/internal/v1/internal.proto`, `EndMeetingRequest`'s
        //     residual paragraph, fate (A);
        //   - `session/mod.rs`, BOTH `handle_end_meeting`'s doc and
        //     `refuse_apply_for_released_meeting`'s doc;
        //   - `PolicyApplyOutcome::RejectedStale`'s doc in this file, which points
        //     a reader of a flat `rejected_stale` at where the late refusal went;
        //   - `docs/TODO.md`, the `EndMeeting`-fence entry;
        //   - `docs/runbooks/mh-incident-response.md`, the quiesce-`timed_out` row;
        //   - `docs/runbooks/mc-incident-response.md`, Scenario 20's
        //     `mc_media_push_quiesce_total{outcome="timed_out"}` row;
        //   - `infra/docker/prometheus/rules/mc-alerts.yaml`, the
        //     `MCPushQuiesceTimeouts` description (prose, not its `expr`).
        // A renamed pointer names a series that returns no data, which is
        // INDISTINGUISHABLE from the series existing and being flat — the same
        // ambiguity this counter exists to remove. The name deliberately shares
        // no word with `rejected_stale`, which it does NOT count.
        released_meeting_apply_refusals: counter!(
            "mh_media_released_meeting_apply_refusals_total",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        ),
    }
}

/// Record `count` frames dropped for one MH-local reason, from a SIBLING of the
/// media forward path.
///
/// # Why this exists beside `MediaMetricHandles`, rather than instead of it
///
/// The hot path must not touch a macro or a registry (ADR-0036 §11), so
/// `crates/mh-service/src/media/**` counts exclusively through handles resolved
/// once at setup. This function is for the **connection lifecycle**, which is a
/// sibling of that directory and is entitled to the macro: it fires at most
/// twice per connection — never per frame — and the connection handler holds no
/// `MediaMetricHandles` of its own.
///
/// `count` rather than a bare increment because both callers have a whole
/// connection's tally to record in one step, and a loop calling `increment(1)`
/// n times would be the same series with more work and a wider window for a
/// partial write.
///
/// A zero `count` is recorded as zero rather than skipped: the series is
/// pre-registered by `resolve_media_handles` at process start, so it reads
/// present-and-zero either way, and a conditional here would be a branch whose
/// only effect is to make the code look like it does something.
pub fn record_media_frames_dropped(reason: MediaDropReason, count: u64) {
    counter!(
        "mh_media_frames_dropped_total",
        "reason" => reason.as_str(),
        "direction" => reason.direction().as_str(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(count);
}

/// Record one connection's terminal media-session-start decision.
///
/// Metric: `mh_media_session_starts_total`
/// Labels: `outcome` (the [`MediaSessionStartOutcome`] variants — the
///   compile-checked [`MediaSessionStartOutcome::ALL`] is the count), `key_custody`
///   (single value `operator`)
///
/// **Counts connections that ATTEMPTED to start a media session**, exactly once
/// each, on every terminal path from the boundary onward. The boundary is: the
/// connection passed the JWT gate and **entered the media-session start
/// sequence**, whose first action is the MC-endpoint lookup. Pre-boundary
/// rejects — JWT validation failure, WebTransport handshake failure, framing
/// errors — land on `mh_jwt_validations_total` / `mh_webtransport_connections_total`
/// alone and never touch this counter: "this caller's token is bad" and "MC could
/// not name this participant's sender" have different owners.
///
/// **The boundary sits where it does deliberately, and one step later is the
/// tempting simplification.** With the boundary at "MH issued the RPC", a meeting
/// that was never registered on this handler would close every connection while
/// incrementing only an undifferentiated `mh_webtransport_connections_total{status="error"}`
/// and emitting a `warn!` — MH healthy, forwarding nothing, detectable only in
/// logs. That is the exact failure shape this metric exists to close, reproduced
/// one condition earlier.
///
/// **This is NOT a frame drop and must never be folded into
/// `mh_media_frames_dropped_total`.** No frame was dropped. The catalog defines
/// `forwarded + dropped = attempts`; a decline counted as a drop puts a non-frame
/// event in the drop-rate numerator and corrupts the denominator identity. The
/// two counters have disjoint units — sessions here, frames there.
///
/// The label key is `outcome`, not `status`, for the same reason as
/// [`record_media_policy_apply`]: `status` is `label-taxonomy.md`'s coarse,
/// fleet-wide classification, and this is a metric-local taxonomy in which each
/// value names a distinct remedy.
///
/// Emits no `sender_id`, no `participant_id`, no `meeting_id` and no connection
/// identity (ADR-0036 §11). `outcome` is the only variable label.
pub fn record_media_session_start(outcome: MediaSessionStartOutcome) {
    counter!(
        "mh_media_session_starts_total",
        "outcome" => outcome.as_label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Bounded `outcome` label values for `mh_media_session_starts_total`.
///
/// An enum rather than a free `&str` so the label set is closed at the type
/// level, exactly as [`PolicyApplyOutcome`] is: a typo or a seventh value is a
/// compile error, not a new time series discovered in production.
///
/// Each value exists because its **remedy differs**, which is the test for
/// whether a bounded outcome label is doing any work. Ordered health-first, then
/// the three MC-allocator faults grouped, then the two MC-reachability faults;
/// the catalog table and the dashboard legend use the same order so the three
/// artefacts read alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSessionStartOutcome {
    /// The binding was installed and the three media loops were spawned.
    ///
    /// **Means the loops were spawned, not that media flowed.** It is measured
    /// strictly upstream of `mh_media_frames_forwarded_total`.
    ///
    /// # It LOCALISES; it does NOT attribute — corrected, and the old reading
    /// misdirected three sessions
    ///
    /// This docstring used to say that `started` climbing while ingress frames
    /// stay flat at zero "is a client-side condition rather than an MH one".
    /// **That is false**, and it is the reading a responder acted on at story
    /// task 24: they concluded MH was receiving nothing because the client was
    /// sending nothing, when in fact *nothing in the suite had sent a frame at
    /// all* — the only test in the tree that sends a media datagram was
    /// `#[ignore]`d. Every other scenario opens a connection, starts a session
    /// and sends nothing, so that shape is what a HEALTHY suite looks like.
    ///
    /// The honest claim is narrower. `started` proves the loops were
    /// **spawned**, which is upstream of the loop **receiving** anything — so
    /// the pair localises a fault to "at or after the spawn" and says nothing
    /// about which side owns it. The question that has to be asked *first* is
    /// whether any datagram arrived, and the discriminators for that are
    /// `mh_media_frames_dropped_total{reason="transport_receive_dropped"}` and
    /// `{reason="no_media_session"}`, which are non-zero only if datagrams
    /// actually reached the handler.
    ///
    /// This is one of three homes of the retired claim; the other two are the
    /// triage row and the panel description named in
    /// `docs/observability/metrics/mh-service.md`. They move together.
    Started,
    /// MC answered with no usable `sender_id`.
    ///
    /// Under the bare-`uint32` field, absent and `0` are one observable, so this
    /// value deliberately does **not** claim which cause — the same two-eras,
    /// one-value shape as [`PolicyApplyOutcome::NoGeneration`], and no rename is
    /// needed if explicit presence is ever reintroduced.
    ///
    /// It is the **union of MC's three unresolved outcomes**
    /// (`mc_media_sender_binding_responses_total{outcome}` in
    /// `meeting_unknown`, `participant_unknown`, `user_ambiguous`); all three
    /// answer the wire value `0`, and MH sees only that `0` and structurally
    /// cannot reconstruct which produced it. The split lives on MC's counter,
    /// not here — read it there when this rate moves. Note in particular that
    /// `user_ambiguous` never self-clears, so an elevated-but-flat rate in this
    /// MH-side value must not be characterised as a race. (A fourth outcome,
    /// `registry_full`, retired with MC's connection registry in story 2 task
    /// 20; connectivity now lives in MC's meeting actor, bounded by the roster
    /// and the meeting's handler set rather than by a cap that could refuse.)
    DeclinedNoSenderBinding,
    /// MC answered above the 16-bit key-id field.
    ///
    /// **Should read zero forever.** MC's allocator is bounded and `SenderId`
    /// wraps a `NonZeroU16`, so MC structurally cannot produce this: if it moves,
    /// the candidates are field corruption in transit or a mis-versioned or
    /// foreign peer answering. MC's allocator **range**.
    DeclinedSenderBindingOutOfRange,
    /// The `sender_id` MC returned is already bound to a **different**
    /// participant in that meeting, so MH refused rather than overwrote.
    ///
    /// **Should read zero forever.** Distinct from
    /// [`Self::DeclinedSenderBindingOutOfRange`] in cause — that is MC's
    /// allocator *range*, this is its *uniqueness / non-recycling* — and in
    /// consequence: this is the only decline where the binding MH refused could
    /// have crossed media between participants had it been accepted. The refusal
    /// is the control.
    ///
    /// **Two candidate causes and MH cannot tell them apart**: MC allocated one
    /// live ordinal to two participants, or MH did not unbind the previous holder
    /// on teardown. It is therefore the only value in this set with an MH-side
    /// first move; every other decline points upstream.
    ///
    /// Counts the **refused newcomer**, exactly once. The incumbent connection is
    /// untouched and increments nothing.
    DeclinedSenderBindingConflict,
    /// The RPC reached MC (or the network) and yielded no usable response —
    /// timeout, transport failure, or a non-auth error status — after the MC
    /// client's retries.
    ///
    /// MC availability or the network between them. **Not** a credential
    /// rejection, which is [`Self::DeclinedMcAuthRejected`]: MC refusing MH's
    /// token means MC is reachable and healthy, and reporting that as
    /// unavailability sends a responder to the wrong service. Read with
    /// `mh_mc_notifications_total{event_type="connected",status="error"}`, which
    /// is the **attempt**-level view of the same cause: one connection with three
    /// retries is three there and one here.
    ///
    /// Declines only after the whole retry budget, which is what distinguishes it
    /// live from the two fast-declining reachability outcomes.
    DeclinedMcUnavailable,
    /// MH's outbound credential failed — MC **refused** it
    /// (`UNAUTHENTICATED` / `PERMISSION_DENIED`), or MH could not **build** one.
    ///
    /// **MH's outbound auth, not MC's health** — in both routes MC may be
    /// entirely well; in the build route MH never even sent a request.
    ///
    /// The two are separated by a **log line**, not a counter: the build route
    /// is the only emitter of `"Authorization header parse failed"` **on target
    /// `mh.grpc.mc_client`**. The target qualifier is load-bearing, not
    /// decoration — `grpc::gc_client` emits the identical message on
    /// `mh.grpc.gc_client`, in the same process, off the same
    /// `TokenReceiver`, so an unqualified match fails OPEN: it hits under this
    /// very fault (both clients fail to build at once, so it is right for the
    /// wrong reason) and it also hits when a GC-path parse failure coincides
    /// with a genuine refusal, producing a confident wrong verdict.
    /// `mh_token_refresh_failures_total` is context for
    /// both and separates neither — a refresh can succeed and return a token MH
    /// cannot put on the wire, and a refresh can fail while the previously
    /// cached token still builds fine.
    ///
    /// More reachable than either allocator-fault value: an expired MH service
    /// token or a JWKS rotation fires this for **every connection on the handler
    /// at once** — precisely when someone is reading this label under pressure,
    /// and precisely when being told "MC is down" costs the most time.
    ///
    /// **The two routes differ in timing and the value does not claim
    /// otherwise**: a refusal is terminal and declines immediately, while a
    /// build failure is retried, because the token comes from a watch channel
    /// and a refresh landing mid-budget can genuinely fix it. So this value is
    /// *usually* fast but not always, and it must not be used as a timing
    /// discriminator on its own.
    DeclinedMcAuthRejected,
    /// MH holds no MC endpoint for this meeting, so it never asked.
    ///
    /// **Should read at or near zero** — the meeting should have been registered
    /// on this handler before any connection for it was accepted. A registration
    /// fault, not a reachability one: distinct from [`Self::DeclinedMcUnavailable`]
    /// because there MH knew where MC was and got no usable answer, and here it
    /// never knew.
    DeclinedMcEndpointUnknown,
    /// The participant (`(meeting, sub)`) already had
    /// `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT` connections awaiting MC's
    /// bind answer (ADR-0039 §5), so this one was closed `DECLINED` without
    /// asking MC. **Expected near-zero; a sustained rate means a client redial
    /// storm.**
    DeclinedPendingCap,
}

impl MediaSessionStartOutcome {
    /// Every value of this enum, in catalog order.
    ///
    /// The one hand-maintained list, for the reason spelled out on
    /// [`PolicyApplyOutcome::ALL`]: `as_label`'s wildcard-free `match` is the
    /// only thing a new variant forces an update to, and every *enumeration* of
    /// the variants elsewhere would compile clean while staying silently short.
    /// Every consumer — the recorder tests, the cardinality test and the
    /// integration label assertions — iterates this slice.
    ///
    /// The length is written out rather than inferred: it is the catalogued
    /// cardinality of the `outcome` label, so a variant added here without the
    /// catalog and the dashboard being revisited fails to compile first.
    pub const ALL: [Self; 8] = [
        Self::Started,
        Self::DeclinedNoSenderBinding,
        Self::DeclinedSenderBindingOutOfRange,
        Self::DeclinedSenderBindingConflict,
        Self::DeclinedMcUnavailable,
        Self::DeclinedMcAuthRejected,
        Self::DeclinedMcEndpointUnknown,
        Self::DeclinedPendingCap,
    ];

    /// The wire label value.
    ///
    /// The decline tokens spell `sender_binding` rather than `sender_id` so an
    /// auditor grepping metric code for `sender_id` gets no false hit to triage.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::DeclinedNoSenderBinding => "declined_no_sender_binding",
            Self::DeclinedSenderBindingOutOfRange => "declined_sender_binding_out_of_range",
            Self::DeclinedSenderBindingConflict => "declined_sender_binding_conflict",
            Self::DeclinedMcUnavailable => "declined_mc_unavailable",
            Self::DeclinedMcAuthRejected => "declined_mc_auth_rejected",
            Self::DeclinedMcEndpointUnknown => "declined_mc_endpoint_unknown",
            Self::DeclinedPendingCap => "declined_pending_cap",
        }
    }
}

/// Record one WebTransport SESSION close MH sent with a code (ADR-0039 §7):
/// `mh_webtransport_session_closes_total{code}`.
///
/// One count = one close capsule MH **wrote**, not one delivered: recorded once
/// the capsule write completes and before MH waits for the peer, so a close whose
/// linger expired still counts once. NOT counted (no code sent): a session
/// already closed, a capsule that could not be written, or a write that did not
/// complete within the deadline; their declines are still on
/// `mh_media_session_starts_total`. Reconcile only the 1:1 pairs
/// (`mc_unavailable` / `binding_conflict` against their `declined_*` outcomes);
/// `declined` sums several sources and has no single comparator.
///
/// `code` is bounded by [`CloseCode::ALL`] (5 values) and spelled exactly as
/// the client's `dt_client_mh_connection_total{outcome}` tokens, so MH-sent and
/// client-observed closes join. No meeting, participant, connection or handler
/// id, and no token-failure kind (those stay on `mh_jwt_validations_total`).
///
/// [`CloseCode::ALL`]: crate::webtransport::close::CloseCode::ALL
pub fn record_session_close(code: crate::webtransport::close::CloseCode) {
    counter!(
        "mh_webtransport_session_closes_total",
        "code" => code.as_label()
    )
    .increment(1);
}

/// Record an error for the global error counter.
///
/// Metric: `mh_errors_total`
/// Labels: `operation`, `error_type`, `status_code`
/// Cardinality: bounded by `MhError` variants x operations
pub fn record_error(operation: &str, error_type: &str, status_code: u16) {
    counter!(
        "mh_errors_total",
        "operation" => operation.to_string(),
        "error_type" => error_type.to_string(),
        "status_code" => status_code.to_string()
    )
    .increment(1);
}

/// Record a WebTransport connection event (R-26).
///
/// Metric: `mh_webtransport_connections_total`
/// Labels: `status` (accepted | rejected | error)
/// Cardinality: 3
pub fn record_webtransport_connection(status: &str) {
    counter!("mh_webtransport_connections_total", "status" => status.to_string()).increment(1);
}

/// Record WebTransport handshake duration (R-26).
///
/// Metric: `mh_webtransport_handshake_duration_seconds`
/// Labels: none
/// Buckets: [0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000]
pub fn record_webtransport_handshake_duration(duration: Duration) {
    histogram!("mh_webtransport_handshake_duration_seconds").record(duration.as_secs_f64());
}

/// The publish hook for the live WebTransport connection count (R-26): the
/// SAME count the `MH_MAX_CONNECTIONS` accept gate reads.
///
/// Metric: `mh_active_connections`
/// Labels: none
///
/// Delta-published (`LiveGauge` hook protocol, `crates/common`): `+1`/`-1`
/// commute, so racing connection tasks cannot leave the gauge stale; the
/// construction `+0` registers the series at 0 from boot. Build ONCE, at boot (`WebTransportServer::new`): a
/// delta-published gauge sums every `LiveGauge` publishing to it.
pub fn active_connections_sink() -> common::observability::live_gauge::DeltaHook {
    let gauge = gauge!("mh_active_connections");
    Box::new(move |delta| gauge.increment(f64::from(delta)))
}

/// Record the terminal outcome of one logical MC notification (R-16/R-17) —
/// called once per notification by `send_with_retry`, NOT once per retry attempt.
///
/// Metric: `mh_mc_notifications_total`
/// Labels: `event_type` (connected | disconnected), `status` (success | error)
/// Cardinality: 4 (2 event types x 2 statuses)
pub fn record_mc_notification(event_type: &str, status: &str) {
    counter!(
        "mh_mc_notifications_total",
        "event_type" => event_type.to_string(),
        "status" => status.to_string()
    )
    .increment(1);
}

/// Record a SERVICE-token validation attempt on the gRPC path (R-27).
///
/// Metric: `mh_jwt_validations_total`
/// Labels: `result`, `token_type="service"`, `failure_reason`
///
/// Failure reason values on this path: `none` (success), `signature_invalid`,
/// `expired`, `scope_mismatch`, `malformed` ([`JWT_SERVICE_FAILURE_REASONS`]).
/// The client path is [`record_media_dial_validation`].
pub fn record_jwt_validation(result: &str, token_type: &str, failure_reason: &str) {
    counter!("mh_jwt_validations_total",
        "result" => result.to_string(),
        "token_type" => token_type.to_string(),
        "failure_reason" => failure_reason.to_string()
    )
    .increment(1);
}

/// Record one client `media_dial` admission check (story 4 MH-1; ADR-0039 §8):
/// `mh_jwt_validations_total{token_type="media_dial"}` with `result="success",
/// failure_reason="none"` on `None`, else `result="failure"` and the
/// rejection's label. Exactly once per dial, from `webtransport::close::admit`.
/// The reasons are metric-only; the client sees `DECLINED` or `WRONG_HANDLER`.
pub fn record_media_dial_validation(rejection: Option<crate::auth::MediaDialRejection>) {
    let (result, reason) = match rejection {
        None => ("success", "none"),
        Some(r) => ("failure", r.as_label()),
    };
    counter!("mh_jwt_validations_total",
        "result" => result,
        "token_type" => MEDIA_DIAL_TOKEN_TYPE_LABEL,
        "failure_reason" => reason
    )
    .increment(1);
}

/// The `token_type` label of the client path: the `media_dial` credential's
/// own `token_type` value (`common::jwt::MEDIA_DIAL_TOKEN_TYPE`).
const MEDIA_DIAL_TOKEN_TYPE_LABEL: &str = common::jwt::MEDIA_DIAL_TOKEN_TYPE;

/// Publish `mh_media_dial_clock_skew_seconds` (config gauge, telemetry
/// contract "`media_dial` exp skew"): the configured
/// `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS`, from the same field admission reads.
#[expect(
    clippy::cast_precision_loss,
    reason = "a bounded config integer (<= 60)"
)]
pub fn publish_media_dial_clock_skew(skew_seconds: u64) {
    gauge!(
        "mh_media_dial_clock_skew_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(skew_seconds as f64);
}

/// Publish the two MH-3 config gauges (ADR-0039 §6, §7, §8), from the SAME
/// config fields the owner-silence timer and `build_transport_config` read:
///
/// - `mh_media_meeting_owner_silence_timeout_seconds`
///   (`MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS`);
/// - `mh_media_transport_idle_timeout_seconds` (`MH_MAX_IDLE_TIMEOUT_MS` / 1000):
///   the QUIC idle timeout a client's loss detection runs on, published
///   beside MC's `mc_media_handler_heartbeat_deadline_seconds` (N); the
///   client-loss evidence is interpretable only when the two are about equal.
#[expect(
    clippy::cast_precision_loss,
    reason = "bounded config integers (<= 3600 s, <= 30000 ms)"
)]
pub fn publish_liveness_config(owner_silence_timeout: Duration, max_idle_timeout_ms: u64) {
    gauge!(
        "mh_media_meeting_owner_silence_timeout_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(owner_silence_timeout.as_secs_f64());
    gauge!(
        "mh_media_transport_idle_timeout_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(max_idle_timeout_ms as f64 / 1_000.0);
}

// ============================================================================
// Planned drain (story 4 MH-3; ADR-0039 §7, §8). BEST-EFFORT: exit-time
// values may never be scraped. The authoritative drain outcome is MC's
// `mc_media_handler_migrations_total{trigger="planned_transfer"}`, and MH's
// final exit log line carries the outcome, duration and shed count.
// ============================================================================

/// Publish the configured planned-drain window (story 4 MC-F, operations O9;
/// ADR-0039 §7), once at boot, from the SAME `Config::drain_window` that
/// `drain::run` waits on (`grace − SHUTDOWN_MARGIN_SECONDS`, derived once in
/// `config::drain_window_for`; never recomputed here).
///
/// Metric: `mh_drain_window_seconds` (gauge, no labels — the `mh_drain_*`
/// family is not a media-path series)
///
/// The drain deadline is SIGTERM + this; MC cuts a planned transfer over at
/// that deadline − `MC_PLANNED_TRANSFER_MARGIN_MS`. Env-test 02 asserts the MC
/// margin fits inside it (minus one heartbeat interval) across every serving
/// MH pod.
pub fn publish_drain_window(window: Duration) {
    gauge!("mh_drain_window_seconds").set(window.as_secs_f64());
}

/// Set the meetings this handler still holds during a drain (0 when not
/// draining). Recompute-and-set from the session actor's held count.
///
/// Metric: `mh_drain_meetings_remaining` (gauge, no labels)
#[expect(
    clippy::cast_precision_loss,
    reason = "bounded by MH_MAX_REGISTERED_MEETINGS (<= 2^16)"
)]
pub fn set_drain_meetings_remaining(meetings: usize) {
    gauge!("mh_drain_meetings_remaining").set(meetings as f64);
}

/// Count the meetings still held at the drain deadline (shed with
/// `HANDLER_RELEASED`).
///
/// Metric: `mh_drain_meetings_shed_total` (counter, no labels)
pub fn record_drain_meetings_shed(meetings: usize) {
    counter!("mh_drain_meetings_shed_total").increment(u64::try_from(meetings).unwrap_or(u64::MAX));
}

/// Observe one drain, signal receipt to the exit decision.
///
/// Metric: `mh_drain_duration_seconds` (histogram, no labels;
/// [`DRAIN_DURATION_BUCKETS`])
pub fn record_drain_duration(duration: Duration) {
    histogram!("mh_drain_duration_seconds").record(duration.as_secs_f64());
}

// ============================================================================
// gRPC Auth Layer 2 Metrics (ADR-0003)
// ============================================================================

/// Record a caller `service_type` rejection by Layer 2 routing.
///
/// Metric: `mh_caller_type_rejected_total`
/// Labels: `grpc_service`, `expected_type`, `actual_type`
///
/// Cardinality: 1 x 1 x 3 = 3 max (1 gRPC service, 1 expected type, ~3 actual types + "unknown")
///
/// ALERT: Any non-zero value indicates a bug or misconfiguration — a service
/// is presenting a valid token but calling the wrong gRPC endpoint.
pub fn record_caller_type_rejected(grpc_service: &str, expected_type: &str, actual_type: &str) {
    counter!("mh_caller_type_rejected_total",
        "grpc_service" => grpc_service.to_string(),
        "expected_type" => expected_type.to_string(),
        "actual_type" => actual_type.to_string()
    )
    .increment(1);
}

// ---------------------------------------------------------------------------
// Media forward path (ADR-0036 §2 / §7 / §11)
// ---------------------------------------------------------------------------

/// Whether a media-path event happened on the way IN to the relay or on the
/// way OUT of it.
///
/// **Pipeline-relative, never participant-relative.** `ingress` is
/// publisher→relay and `egress` is relay→subscriber; the participant-relative
/// reading (`uplink`/`downlink`) is barred. Both readings are 2-valued and a
/// catalog entry cannot tell them apart, but only the pipeline-relative one is
/// *structurally incapable* of growing a third value that individuates a
/// participant — which is the property ADR-0036 §11 needs, not the arity.
///
/// `direction` is admitted on a media-path metric **because the relay is
/// keyless**: the leak a direction label would otherwise enable is an oracle
/// over receiver key-cache state, and a relay holds none. **That acceptance
/// does not generalise to the client's counter** (story task 19), which sits
/// on the other side of exactly that state. See
/// `docs/observability/label-taxonomy.md` §"Permitted partner: `direction`".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDirection {
    /// Publisher → relay.
    Ingress,
    /// Relay → subscriber.
    Egress,
}

impl MediaDirection {
    /// Every value, in catalog order.
    pub const ALL: [Self; 2] = [Self::Ingress, Self::Egress];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ingress => "ingress",
            Self::Egress => "egress",
        }
    }
}

/// The decomposition of MH's internal forward latency (ADR-0036 §11).
///
/// Service-local, not a fleet-shared vocabulary: these four names describe
/// MH's own three stages plus their sum, and each has a *different remedy* —
/// which is the whole reason §11 refuses an undifferentiated total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaLatencyPhase {
    /// Datagram received from the transport → popped off the ingress queue.
    ReceiveBuffer,
    /// Popped off the ingress queue → pushed onto a subscriber's egress queue.
    Processing,
    /// Pushed onto the egress queue → the transport send call returned.
    TransmitBuffer,
    /// Received from the transport → the transport send call returned.
    Total,
}

impl MediaLatencyPhase {
    /// Every value, in catalog order.
    pub const ALL: [Self; 4] = [
        Self::ReceiveBuffer,
        Self::Processing,
        Self::TransmitBuffer,
        Self::Total,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReceiveBuffer => "receive_buffer",
            Self::Processing => "processing",
            Self::TransmitBuffer => "transmit_buffer",
            Self::Total => "total",
        }
    }
}

/// MH-local `reason` values for `mh_media_frames_dropped_total`.
///
/// # One label space, two families — not two vocabularies
///
/// `reason` is a **shared, layered** label space. `media_protocol`'s
/// `reject_reasons!` macro documents its tokens as "the structural /
/// parse subset of a **shared** `reason` label space", and **MH is a
/// first-class member of the codec layer** —
/// `RejectReason::producible_by()` names `rewrite_relay_region` as a producing
/// entry point. So the codec tokens are emitted on this same metric, verbatim
/// via `RejectReason::as_str()`, and the tokens below are MH's own additions to
/// that space. Never re-spell a codec token here; never invent an MH spelling
/// for a condition the codec already names.
///
/// **MH must never emit a crypto- or key-layer token** — `signature_invalid`,
/// `decrypt_failed`, `unwrap_failed`, `replay_detected`,
/// `wrap_key_id_mismatch`, `no_kek_for_generation`, `kek_generation_stale`,
/// `no_roster_entry`, `no_transmit_key`. MH is keyless and never opens a frame,
/// so such a series asserts a verification MH is structurally incapable of
/// performing, and an operator reads it as "MH validates frames" and then
/// relies on a control that does not exist.
///
/// **MH must also never emit the assignment-layer token `sender_not_assigned`
/// — for a different reason.** Keylessness does not reach it: MH already
/// observes and emits the same condition as `no_subscriber`
/// ([`MediaDropReason::NoSubscriber`], "no egress edge names this source stream").
/// `sender_not_assigned` is the CLIENT's assignment-layer spelling of that
/// condition, so MH re-spelling it would conflate two drops from different
/// layers under `sum by(reason)` — the sharpest instance of the
/// `no_roster_entry` / `no_subscriber` sibling trap.
///
/// The collision test in
/// `crates/mh-service/tests/media_metrics_integration.rs` pins both bars
/// against every token in `proto/test-vectors/frame-v3.vectors.json`.
///
/// ANCHOR (DRY): the operator-facing meaning of each token, and the split
/// between the should-read-zero invariant-violation group and the
/// saturation-or-input group, live in
/// `docs/observability/metrics/mh-service.md` §Media Forward Path. That file is
/// the single source of truth for what these mean; this enum is the single
/// source of truth for how they are spelled.
///
/// Modelled on [`PolicyApplyOutcome`]: an `ALL` array plus a wildcard-free
/// `as_str`, so a typo or a new value is a compile error rather than a new
/// time series discovered in production.
/// RESERVED SENTINEL: `invalid` must never become a real token here. The
/// collector rewrites any client label value failing its charset check to
/// exactly that string (`infra/services/otel-collector/collector.yaml`), and
/// four of these spellings are deliberately mirrored by the client's
/// `MEDIA_SEND_DROP_REASONS` so `sum by(reason)` compares across the hop — so a
/// real token spelled `invalid` here would become indistinguishable from a
/// rewritten junk value on the client side of the same query.
/// `dt-guard client-metrics-export` (G6) fails the build if one appears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDropReason {
    /// MH's bounded ingress queue shed its oldest frame. MH ingest is
    /// saturated — the forward loop is not keeping up with the receive loop.
    IngressQueueOverflow,
    /// MH's bounded egress queue shed its oldest frame. A slow subscriber;
    /// **this is expected load shedding**, not a fault.
    EgressQueueOverflow,
    /// The transport seam refused a datagram it should have accepted
    /// (`TooLarge` or `DatagramsUnsupported`). **Invariant violation: should
    /// read zero forever.**
    TransportSendRefused,
    /// The subscriber's connection closed mid-flight. **Routine** — a
    /// participant leaves every meeting, many times — and deliberately not
    /// folded into [`Self::TransportSendRefused`], which would make that
    /// counter an unalertable mixture of "we have a bug" and "someone hung up".
    ConnectionClosed,
    /// The received datagram's **byte length** exceeded the wire-format frame
    /// maximum, rejected before any parse.
    ///
    /// Deliberately **not** the codec's `payload_length_exceeds_max`, even
    /// though the same constant is behind both: that token means "the declared
    /// `payload_length` **field** exceeded the max during header validation",
    /// which is identical to the client's condition and must keep the shared
    /// spelling. This one is a pre-parse whole-datagram cap. Same constant, two
    /// checks, two tokens, both implemented.
    OversizeDatagram,
    /// A publisher connection exceeded its per-connection unidirectional
    /// stream **creation-rate** cap (`MH_STREAM_OPENS_PER_CONNECTION_PER_SEC`).
    ///
    /// Enforced at accept by `crate::media::caps::TokenBucket` in
    /// `crate::media::stream_ingress`. The over-limit stream has ONLY its fixed
    /// header read (its group counter recorded, so MH repairs a declared source by
    /// its own keyframe request), then is `STOP_SENDING`'d with
    /// [`crate::transport::INGRESS_REFUSED`].
    ///
    /// **One increment per refused STREAM, on a frames counter.** A refused
    /// stream is a whole group whose frames MH never reads, so this is a LOWER
    /// BOUND on frames lost, not a frame count. Ingress direction: it happens
    /// before attribution.
    StreamRateLimited,
    /// No forwarding policy is installed for this meeting. The remedy is the
    /// control plane (ADR-0036 §8), not this handler.
    NoPolicy,
    /// A policy is installed and the frame was attributed to a declared source
    /// stream, but no egress edge names THAT source stream (an unwatched
    /// stream — e.g. a watched sender's unwatched other stream). The remedy
    /// is MC's assignment.
    NoSubscriber,
    /// An edge names a subscriber with no connection on this handler.
    NoLocalSubscriber,
    /// `rewrite_relay_region` failed on a frame that had already decoded
    /// cleanly. **This is an MH bug**, never a sender fault: it is the
    /// entry-point ambiguity `docs/TODO.md`'s reject-reason entry asks task 16
    /// to resolve, resolved structurally (a distinct token) rather than with an
    /// `entry_point` label. **Should read zero forever.**
    RelayRewriteFailed,
    /// A publisher's group stream ended — FIN, `RESET_STREAM`, a mid-frame
    /// stall, or the publisher's connection closing — while a frame HEADER was
    /// partly buffered.
    ///
    /// INGRESS direction (re-classified from egress at story 3 MH-A2): that
    /// frame never reached `forwarded{direction="ingress"}` (counted at header
    /// completion), so this term is what keeps the stream path's ingress
    /// identity whole. A stream that ends mid-PAYLOAD does NOT count here — the
    /// frame was already counted forwarded — and its downstream streams are
    /// reset, counted on `mh_media_group_resets_total`. It counts on EVERY
    /// non-clean end, MH's own abort (connection teardown, shutdown) included:
    /// a publisher disconnect reaches the group task either as a read error or
    /// as an abort, decided by scheduling, and one event must not have two
    /// counts. At most one per live group per teardown.
    PartialFrameDiscard,
    /// The QUIC connection received a DATAGRAM frame that MH's ingress loop
    /// never read.
    ///
    /// # Not a respelling of [`Self::IngressQueueOverflow`] — a different layer
    ///
    /// That one is **MH's own bounded ring** shedding a frame it had already
    /// accepted. This one is **quinn's receive buffer** discarding a frame MH
    /// never accepted, or a frame that arrived outside the ingress loop's
    /// lifetime. Different layer, different owner, different remedy. The three
    /// `no_*` tokens are likewise distinct: every one of them presupposes a
    /// live loop that *read* the frame.
    ///
    /// # How it is counted, and why it is not sampled at session start
    ///
    /// Computed **once per connection at teardown**, as
    /// `quinn::Connection::stats().frame_rx.datagram` minus the datagrams
    /// `run_ingress` actually took off the transport. quinn exposes no evicted
    /// count — its only native signal is a bare `debug!` in
    /// `quinn-proto`'s `connection/datagrams.rs` — so this is a difference of
    /// two counts of real events, never an inference from buffer arithmetic.
    ///
    /// Sampling `frame_rx.datagram` at session start instead **would
    /// double-count**, and that shape was written and withdrawn at review:
    /// quinn evicts drop-OLDEST, so the datagrams still buffered when a
    /// session starts are exactly the ones the loop reads moments later and
    /// counts as `forwarded{direction="ingress"}`. On the measurement that
    /// motivated this token — 60 datagrams, 47 accounted, 13 genuinely lost —
    /// the session-start sample would have recorded 20.
    ///
    /// # A UNION of three windows, not just the pre-session one
    ///
    /// Pre-session arrivals, mid-session eviction while the loop was behind,
    /// and post-teardown arrivals. MH cannot split them without more sampling.
    /// The pre-session window is expected to dominate, and the day it does not
    /// is the day mid-session matters most — so do not read a rise as
    /// necessarily pre-session.
    ///
    /// # The lexical pairing with [`Self::TransportSendRefused`] is NOT semantic
    ///
    /// The names pair deliberately — same `transport_*` prefix for "the layer
    /// below us", opposite direction — but that one is an invariant violation
    /// that should read zero forever, and **this one has a legitimately
    /// non-zero tail**. A reader who imports the zero-forever alerting
    /// discipline across the name pair will either alert on noise or dismiss a
    /// real rise as "the usual tail". Saturation-or-input group; see the
    /// catalog.
    ///
    /// **Value is client-influenced and is an upper bound, not a measurement.**
    /// `frame_rx.datagram` counts raw QUIC DATAGRAM frames one layer below
    /// WebTransport session demultiplexing, so datagrams carrying an unmatched
    /// HTTP/3 session-id varint increment it while `wtransport` discards them
    /// (`wtransport-0.7.2/src/driver/mod.rs:172-188`). **Therefore not usable
    /// as an SLI**: a client-inflatable SLI converts an availability attack
    /// into an error-budget attack.
    TransportReceiveDropped,
    /// Datagrams that arrived on a connection whose media session was
    /// **declined**, so no ingress loop was ever spawned.
    ///
    /// Exact rather than an upper bound, unlike [`Self::TransportReceiveDropped`]:
    /// with no loop, every one of these is discarded.
    ///
    /// # Why this is its own token and not the declined arm of that one
    ///
    /// **Neither series is a function of the other, and neither may be deleted
    /// as redundant.** They share a mechanism and differ only by connection
    /// outcome, which is exactly the shape a later reviewer merges as "one
    /// condition, redundant split" — so the reason is recorded here as well as
    /// in the catalog. The vocabulary's discriminator is REMEDY: a decline
    /// sends the responder to MC availability and the binding contract, a
    /// started session sends them to ingest or to a client publishing ahead of
    /// readiness.
    ///
    /// The operational argument is decisive on its own. The MC client's retry
    /// budget means a declined client can hold its admission slot for tens of
    /// seconds while publishing ~50 frames/s, so during an MC outage a shared
    /// token would be dominated by declines across a reconnect herd — burying
    /// the other signal exactly when it is needed, and firing a second page
    /// that merely restates the decline rate.
    ///
    /// Diagnostic only: no alert. It is fully explained one row up by
    /// `mh_media_session_starts_total{outcome=declined_*}`.
    NoMediaSession,
    /// Server mute at MH ingress (ADR-0036 §7; story 2 R-9, story 3 R-16), on
    /// either of two paths: the SENDER-LEVEL shortcut — every declared stream
    /// of the spawn-bound sender is `DROP_AT_INGRESS` (at least one declared)
    /// — checked at the top of
    /// `forward_one`, before decode, so even an unattributable frame counts
    /// here; or, after attribution, the frame's declared stream is
    /// `DROP_AT_INGRESS` (per-kind mute while the other kind flows). Either way
    /// before fan-out, so it consumes no hop number.
    ///
    /// A POLICY token, neither an MH fault nor a sender fault: a non-zero rate
    /// is healthy moderation. Its whole diagnostic value is reading it — zero
    /// or not — against whether a mute was intended, which is why it is in
    /// [`Self::ALL`] and present at zero from process start (absent and zero
    /// must not look alike). MC programs the muted set from story 2 task 12,
    /// so a deployed zero is informative only when read against whether a host
    /// mute was intended; what a zero does and does not prove is in the
    /// catalog.
    ///
    /// MH-local by the same rule as `no_policy`: it is NOT in the cross-language
    /// `reject_reasons` vocabulary, because no client can observe it (the
    /// muted sender is deliberately given no signal and no receiver ever sees
    /// the frame).
    ServerMuted,
    /// The frame's uplink relay `stream_id` names no stream MC declared for
    /// its connection-bound sender (story 3 R-20; `internal.proto`
    /// `SourceStream`). Dropped after decode, before any routing work, so it
    /// consumes no hop number. An id above 255 lands here (send ids are 8 bits,
    /// the relay field 16, and the id is never truncated).
    ///
    /// SATURATION-OR-INPUT group, not an invariant violation. Remedy:
    /// declaration drift (MC's `source_streams` is missing a stream the client
    /// was directed to send), or a sender labelling outside its declaration.
    /// Also the first thing to check if a client stamps the wrong send id.
    /// The label is publisher-set and
    /// unauthenticated: this counts a mismatch, it does not identify a stream.
    UnmatchedStream,
    /// The frame's uplink id names a declared stream, but it arrived on a
    /// transport other than that stream's declared `transport_mode` (story 3
    /// R-20). Dropped before the disposition is read, so a server-muted
    /// stream's wrong-transport frame counts here, not `server_muted`.
    ///
    /// SATURATION-OR-INPUT group. Kept separate from [`Self::UnmatchedStream`]
    /// because the remedy differs: a sender fault or a client/MC transport
    /// contract fault, not declaration drift.
    TransportMismatch,
}

impl MediaDropReason {
    /// Every value, in catalog order. The length is written out so a new token
    /// cannot be added without the catalog and the dashboards being revisited —
    /// this array fails to compile first.
    ///
    /// **The ordinal is deliberately not named.** This sentence said "a twelfth
    /// token" while the array held eleven, and story task 26 added two — making
    /// it describe a tripwire two tokens behind where it actually sits. Naming
    /// the next ordinal re-arms that trap at every addition, which is the same
    /// reason `docs/observability/metrics/mh-service.md`'s restated cardinality
    /// integer was DELETED rather than updated in that same change. The written
    /// out length below is compile-checked and is the guard; prose restating it
    /// is an unchecked copy.
    pub const ALL: [Self; 16] = [
        Self::IngressQueueOverflow,
        Self::EgressQueueOverflow,
        Self::TransportSendRefused,
        Self::ConnectionClosed,
        Self::OversizeDatagram,
        Self::StreamRateLimited,
        Self::NoPolicy,
        Self::NoSubscriber,
        Self::NoLocalSubscriber,
        Self::RelayRewriteFailed,
        Self::PartialFrameDiscard,
        Self::TransportReceiveDropped,
        Self::NoMediaSession,
        Self::ServerMuted,
        Self::UnmatchedStream,
        Self::TransportMismatch,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IngressQueueOverflow => "ingress_queue_overflow",
            Self::EgressQueueOverflow => "egress_queue_overflow",
            Self::TransportSendRefused => "transport_send_refused",
            Self::ConnectionClosed => "connection_closed",
            Self::OversizeDatagram => "oversize_datagram",
            Self::StreamRateLimited => "stream_rate_limited",
            Self::NoPolicy => "no_policy",
            Self::NoSubscriber => "no_subscriber",
            Self::NoLocalSubscriber => "no_local_subscriber",
            Self::RelayRewriteFailed => "relay_rewrite_failed",
            Self::PartialFrameDiscard => "partial_frame_discard",
            Self::TransportReceiveDropped => "transport_receive_dropped",
            Self::NoMediaSession => "no_media_session",
            Self::ServerMuted => "server_muted",
            Self::UnmatchedStream => "unmatched_stream",
            Self::TransportMismatch => "transport_mismatch",
        }
    }

    /// The pipeline direction this token can occur in.
    ///
    /// Paired with the token at its definition site, so `reason` and
    /// `direction` cannot disagree: each token has exactly ONE direction, which
    /// is why the counter carries one MH-local series per token rather than two.
    /// A token that could legitimately occur in both directions would be two
    /// conditions wearing one name.
    #[must_use]
    pub const fn direction(self) -> MediaDirection {
        match self {
            Self::IngressQueueOverflow
            | Self::OversizeDatagram
            | Self::StreamRateLimited
            | Self::NoPolicy
            | Self::TransportReceiveDropped
            | Self::NoMediaSession
            | Self::ServerMuted
            | Self::UnmatchedStream
            | Self::TransportMismatch
            | Self::PartialFrameDiscard => MediaDirection::Ingress,
            Self::EgressQueueOverflow
            | Self::TransportSendRefused
            | Self::ConnectionClosed
            | Self::NoSubscriber
            | Self::NoLocalSubscriber
            | Self::RelayRewriteFailed => MediaDirection::Egress,
        }
    }
}

/// Why MH abandoned one subscriber's downlink group stream —
/// `mh_media_group_resets_total{reason}` (story 3 R-12, R-21).
///
/// **One increment per downlink group abandoned for a destination, whether or
/// not its uni stream was opened**, counted in exactly one place,
/// `crate::media::downlink::Downlink::abandon`, which is idempotent. One
/// full-channel or backlog event on an edge with N live downlinks therefore
/// counts 1 + N. Not a subset of `group_starts{egress}`. Every abandonment is a `RESET_STREAM` with the single reasonless
/// code [`crate::transport::GROUP_ABANDONED`]; the reason is MH-local. A reset
/// made by the seam's DROP contract because the subscriber's connection is
/// already gone is deliberately NOT counted (the destination no longer
/// exists). Counts GROUPS, never frames: frames lost in an abandoned group are
/// not counted again on `mh_media_frames_dropped_total`. No `direction` label:
/// every reason is egress-side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupResetReason {
    /// The destination's capped backlog (`MH_EGRESS_STREAM_BACKLOG_BYTES`)
    /// overflowed, or its writer fell two groups behind.
    SubscriberBacklog,
    /// The publisher's group ended mid-group for a PUBLISHER-SIDE reason:
    /// `RESET_STREAM`, a FIN that truncates the frame in flight, or MH refusing
    /// the rest of the group for a sender fault (that fault is counted on
    /// `mh_media_frames_dropped_total` by its own token).
    PublisherReset,
    /// The publisher stalled mid-frame past `MH_STREAM_MID_FRAME_STALL_MS`.
    PublisherStall,
    /// The source ended: its publisher's connection closed, or MC stopped
    /// declaring the stream.
    SourceEnded,
    /// MC removed the edge, or `EndMeeting` released the meeting.
    EdgeRemoved,
}

impl GroupResetReason {
    /// Every value, in catalog order.
    pub const ALL: [Self; 5] = [
        Self::SubscriberBacklog,
        Self::PublisherReset,
        Self::PublisherStall,
        Self::SourceEnded,
        Self::EdgeRemoved,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubscriberBacklog => "subscriber_backlog",
            Self::PublisherReset => "publisher_reset",
            Self::PublisherStall => "publisher_stall",
            Self::SourceEnded => "source_ended",
            Self::EdgeRemoved => "edge_removed",
        }
    }
}

/// `mh_media_keyframe_requests_sent_total{trigger}` (story 3 R-10, R-13, R-30):
/// what MH actually WROTE to a publisher's control stream, after the
/// once-per-(source stream, counter) dedupe and the newest-only queue
/// replacement. A replaced or discarded queued request is never counted here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeTrigger {
    /// Every MH-ORIGINATED request: an edge waiting for a group start from a
    /// source MH has seen. Covers a first join, a source switch, a subscriber
    /// connecting, recovery after ANY abandonment (MH's own backlog reset, a
    /// propagated publisher reset, a stall), and the repair of a group MH
    /// refused at the stream-open limit. Not "first join only".
    Initial,
    /// A receiver's `RecoveryRequest`, remapped and forwarded.
    ReceiverRecovery,
}

impl KeyframeTrigger {
    /// Every value, in catalog order.
    pub const ALL: [Self; 2] = [Self::Initial, Self::ReceiverRecovery];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::ReceiverRecovery => "receiver_recovery",
        }
    }
}

/// `mh_media_recovery_requests_received_total{outcome}` (story 3 R-13): one
/// per post-connect control-stream message (or framing break) a subscriber
/// connection sent. The judging is `crate::media::keyframe::classify_recovery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// Equal to MH's newest counter and not yet requested: ACCEPTED for
    /// forwarding (one upstream `KeyframeRequest` handed to the publisher's
    /// outbox). Not "delivered": a newer request may replace it in the queue,
    /// and a publisher whose control stream already failed counts it on
    /// `mh_media_keyframe_request_write_failures_total` instead.
    Forwarded,
    /// Equal, but that (source stream, counter) was already requested — by
    /// any receiver or by MH itself.
    Duplicate,
    /// Lower than MH's newest counter: a newer group is already in flight.
    Stale,
    /// Higher than MH's newest counter, or MH has no counter for the source
    /// yet: MH never saw that group. Refused.
    CounterAhead,
    /// `sender_id` is not the slot's current (assigned) source.
    SourceMismatch,
    /// The slot is not one of this connection's stream-per-group edges with a
    /// FORWARD source (unknown slot, an audio/datagram slot, a paused or muted
    /// source).
    UnmappedSlot,
    /// Undecodable, not a `RecoveryRequest`, oversize, or a framing break.
    Malformed,
}

impl RecoveryOutcome {
    /// Every value, in catalog order.
    pub const ALL: [Self; 7] = [
        Self::Forwarded,
        Self::Duplicate,
        Self::Stale,
        Self::CounterAhead,
        Self::SourceMismatch,
        Self::UnmappedSlot,
        Self::Malformed,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Forwarded => "forwarded",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::CounterAhead => "counter_ahead",
            Self::SourceMismatch => "source_mismatch",
            Self::UnmappedSlot => "unmapped_slot",
            Self::Malformed => "malformed",
        }
    }
}

/// `mh_media_edge_pending_exits_total{outcome}` (story 3 R-4, R-30): how a
/// pending stream edge stopped being pending. Exactly one per exit, observed
/// with `mh_media_edge_pending_duration_seconds` at the same instant.
///
/// "Pending" = a stream-per-group edge whose subscriber is connected to this
/// handler, waiting for a group start (Waiting, or `SwitchPending`) from an
/// assigned FORWARD source whose publisher is connected to this handler, seen
/// or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingExit {
    /// The wanted source's group start was forwarded.
    GroupStart,
    /// The wanted source's publisher left this handler (its connection
    /// closed), or the source stopped being declared.
    AbandonedSourceLeft,
    /// MC assigned a different source, or none (a change of target exits and,
    /// if the new target is wanted, re-enters).
    Superseded,
    /// The assigned source became PAUSED (client mute) or `DROP_AT_INGRESS`
    /// (server mute): the policy forwards nothing.
    PausedForwardNothing,
    /// The edge was removed or stopped being a stream edge, its meeting was
    /// released, or its subscriber's connection left this handler.
    EdgeRemoved,
}

impl PendingExit {
    /// Every value, in catalog order.
    pub const ALL: [Self; 5] = [
        Self::GroupStart,
        Self::AbandonedSourceLeft,
        Self::Superseded,
        Self::PausedForwardNothing,
        Self::EdgeRemoved,
    ];

    /// The wire label value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GroupStart => "group_start",
            Self::AbandonedSourceLeft => "abandoned_source_left",
            Self::Superseded => "superseded",
            Self::PausedForwardNothing => "paused_forward_nothing",
            Self::EdgeRemoved => "edge_removed",
        }
    }
}

/// Histogram bucket edges for `mh_media_edge_pending_duration_seconds`.
///
/// 50 ms to 300 s. The stuck-pending alert scale is 10 x the minimum keyframe
/// interval, and that interval reaches 10 000 ms, so the edges must resolve
/// well past 100 s; the bottom resolves a healthy join (one interval).
pub const EDGE_PENDING_DURATION_BUCKETS: [f64; 12] = [
    0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// Histogram bucket edges for `mh_media_forward_latency_seconds`, in seconds.
///
/// 50 µs to 100 ms. The bottom of the range has to resolve a forward path whose
/// design target is tens of microseconds of processing, and the top has to
/// still show something when a subscriber stalls; a bucket set that bottoms out
/// at 1 ms would put every healthy observation in the first bucket and make the
/// histogram unable to distinguish "fast" from "instant".
///
/// Named rather than inlined so [`MEDIA_FORWARD_OBJECTIVE_SECONDS`] can be
/// asserted to be one of these edges.
pub const MEDIA_FORWARD_LATENCY_BUCKETS: [f64; 11] = [
    0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002_5, 0.005, 0.010, 0.030, 0.050, 0.100,
];

/// The forwarding latency objective, in seconds — **provisional**.
///
/// ADR-0011 carries a `< 30 ms` figure, but it is **not ratified against this
/// measurement point**: this histogram measures MH-internal
/// ingress-from-network to egress-to-network, not an end-to-end path. Story 8
/// ratifies the real objective. Recorded here as a named constant, and as
/// provisional in `docs/observability/slos.md`, so the figure has one home
/// while it is still moving.
///
/// **No burn-rate alert rests on it** until ratification — `slos.md` forbids
/// one, and an alert on an unratified objective is an alert nobody can act on.
///
/// It is asserted to be exactly one of [`MEDIA_FORWARD_LATENCY_BUCKETS`] (see
/// this module's tests): a histogram quantile at a non-edge value is
/// interpolated between buckets, so an objective that drifted off an edge would
/// silently become an estimate of an estimate, and nothing would fail.
pub const MEDIA_FORWARD_OBJECTIVE_SECONDS: f64 = 0.030;

/// Every metric handle the media forward path needs, resolved once at setup.
///
/// ADR-0036 §11: "Per-stream forwarders own metric handles resolved once at
/// setup, so **no metric macro is reachable from the forward function**." This
/// struct is the mechanism. `crates/mh-service/src/media/**` holds one of these
/// and calls `.increment(1)` / `.record(..)` / `.set(..)` on it; it invokes no
/// macro and performs no registry lookup per frame.
///
/// Handles are resolved through the base `counter!` / `histogram!` / `gauge!`
/// macros, which **return** the handle — never `describe_*` alone, which
/// documents without resolving and leaves `dt-guard metric-coverage` red while
/// `application-metrics` reports green.
///
/// The metric NAME at each site is a string literal, never a hoisted `const`:
/// `dt-guard`'s `MACRO_INVOCATION_WITH_FIRST_ARG_RE` captures a quoted literal
/// first argument, so a `const` name would make `metric-coverage`,
/// `histogram-buckets`, `application-metrics` and `dashboard-panels` all go
/// silently blind to this metric **while reporting clean**. Label values are
/// loop variables, which that regex does not care about.
#[derive(Debug, Clone)]
pub struct MediaMetricHandles {
    /// Indexed by [`MediaDirection::ALL`] order.
    forwarded: [Counter; 2],
    /// Indexed by [`MediaDropReason::ALL`] order.
    dropped: [Counter; 16],
    /// `mh_media_paused_source_frames_total`: arrivals on a PAUSED source
    /// stream (story 3 R-17). An OVERLAY on `forwarded{ingress}`, never a drop.
    paused_source_frames: Counter,
    /// `(reason, handle)` pairs for the codec family, built by iterating
    /// `ALL_REJECT_REASONS` rather than a hand-written token list — that const
    /// is generated by the same macro as the enum, so a ninth codec token added
    /// upstream automatically gets an MH handle instead of silently missing
    /// one.
    codec_dropped: Vec<(RejectReason, Counter)>,
    /// Indexed by [`MediaLatencyPhase::ALL`] order.
    latency: [Histogram; 4],
    /// Published once at setup from the same config field the sampler reads.
    sample_ratio: Gauge,
    /// MH's own application egress queue depth. **Not** quinn's send buffer,
    /// which `wtransport` exposes no accessor for.
    egress_queue_depth: Gauge,
    /// `mh_media_group_starts_total`, indexed by [`MediaDirection::ALL`].
    group_starts: [Counter; 2],
    /// `mh_media_group_resets_total`, indexed by [`GroupResetReason::ALL`].
    group_resets: [Counter; 5],
    /// `mh_media_stream_ingress_groups`: publisher group streams being read
    /// right now, process-wide (moved by an RAII guard, never last-writer-wins).
    stream_ingress_groups: Gauge,
    /// `mh_media_egress_stream_backlog_bytes`: bytes held across every
    /// destination's stream backlog on the pod, tick-sampled: summed from every
    /// per-destination budget's `used()` by `RoutingTable::publish_pending` on
    /// the session actor's 10 s tick, never per chunk. Blind spot: a writer
    /// still draining after its edge left the snapshot is not counted (a short
    /// tail).
    egress_stream_backlog_bytes: Gauge,
    /// `mh_media_keyframe_requests_sent_total`, indexed by [`KeyframeTrigger::ALL`].
    keyframe_requests_sent: [Counter; 2],
    /// `mh_media_keyframe_request_write_failures_total`.
    keyframe_request_write_failures: Counter,
    /// `mh_media_recovery_requests_received_total`, indexed by [`RecoveryOutcome::ALL`].
    recovery_requests: [Counter; 7],
    /// `mh_media_edges_pending` (tick-sampled, pod sum).
    edges_pending: Gauge,
    /// `mh_media_edge_pending_oldest_seconds` (tick-sampled, pod max).
    edge_pending_oldest: Gauge,
    /// `mh_media_edge_pending_duration_seconds`, observed at every exit.
    edge_pending_duration: Histogram,
    /// `mh_media_edge_pending_exits_total`, indexed by [`PendingExit::ALL`].
    edge_pending_exits: [Counter; 5],
}

impl MediaMetricHandles {
    /// The forwarded counter for one direction.
    ///
    /// Array destructuring rather than indexing: `indexing_slicing` is denied
    /// workspace-wide, and a `match` over the destructured handles is total by
    /// construction — a new [`MediaDirection`] variant fails to compile here
    /// AND in `ALL`, rather than resolving to a fallback handle that quietly
    /// mislabels.
    #[must_use]
    pub fn forwarded(&self, direction: MediaDirection) -> &Counter {
        let [ingress, egress] = &self.forwarded;
        match direction {
            MediaDirection::Ingress => ingress,
            MediaDirection::Egress => egress,
        }
    }

    /// The drop counter for one MH-local reason.
    #[must_use]
    pub fn dropped(&self, reason: MediaDropReason) -> &Counter {
        let [ingress_overflow, egress_overflow, send_refused, closed, oversize, rate_limited, no_policy, no_subscriber, no_local, rewrite_failed, partial, receive_dropped, no_session, server_muted, unmatched, transport_mismatch] =
            &self.dropped;
        match reason {
            MediaDropReason::IngressQueueOverflow => ingress_overflow,
            MediaDropReason::EgressQueueOverflow => egress_overflow,
            MediaDropReason::TransportSendRefused => send_refused,
            MediaDropReason::ConnectionClosed => closed,
            MediaDropReason::OversizeDatagram => oversize,
            MediaDropReason::StreamRateLimited => rate_limited,
            MediaDropReason::NoPolicy => no_policy,
            MediaDropReason::NoSubscriber => no_subscriber,
            MediaDropReason::NoLocalSubscriber => no_local,
            MediaDropReason::RelayRewriteFailed => rewrite_failed,
            MediaDropReason::PartialFrameDiscard => partial,
            MediaDropReason::TransportReceiveDropped => receive_dropped,
            MediaDropReason::NoMediaSession => no_session,
            MediaDropReason::ServerMuted => server_muted,
            MediaDropReason::UnmatchedStream => unmatched,
            MediaDropReason::TransportMismatch => transport_mismatch,
        }
    }

    /// The drop counter for one codec reject reason.
    ///
    /// `Option` rather than a fallback handle: the miss is unreachable by
    /// construction (the list is built from `ALL_REJECT_REASONS`, which the
    /// codec's own macro generates alongside the enum) and a fallback handle
    /// would be a silent mislabel if it ever were reachable. A unit test in
    /// this module asserts `Some` for every member, which is what makes the
    /// `None` arm on the hot path provably dead rather than merely believed to
    /// be.
    #[must_use]
    pub fn codec_dropped(&self, reason: RejectReason) -> Option<&Counter> {
        self.codec_dropped
            .iter()
            .find(|(candidate, _)| *candidate == reason)
            .map(|(_, handle)| handle)
    }

    /// The latency histogram for one phase.
    #[must_use]
    pub fn latency(&self, phase: MediaLatencyPhase) -> &Histogram {
        let [receive_buffer, processing, transmit_buffer, total] = &self.latency;
        match phase {
            MediaLatencyPhase::ReceiveBuffer => receive_buffer,
            MediaLatencyPhase::Processing => processing,
            MediaLatencyPhase::TransmitBuffer => transmit_buffer,
            MediaLatencyPhase::Total => total,
        }
    }

    /// The paused-source arrivals counter (`mh_media_paused_source_frames_total`).
    ///
    /// Incremented exactly where `forwarded{direction="ingress"}` is, for a
    /// frame attributed to a PAUSED stream, so paused ⊆ `forwarded{ingress}`.
    /// NOT part of the ingress accounting identity: do not add it to the
    /// received total.
    #[must_use]
    pub const fn paused_source_frames(&self) -> &Counter {
        &self.paused_source_frames
    }

    /// The egress-queue-depth gauge.
    #[must_use]
    pub const fn egress_queue_depth(&self) -> &Gauge {
        &self.egress_queue_depth
    }

    /// `mh_media_group_starts_total{direction}`: ingress = one per accepted,
    /// attributed publisher group stream; egress = one per downlink stream
    /// actually opened.
    #[must_use]
    pub fn group_starts(&self, direction: MediaDirection) -> &Counter {
        let [ingress, egress] = &self.group_starts;
        match direction {
            MediaDirection::Ingress => ingress,
            MediaDirection::Egress => egress,
        }
    }

    /// `mh_media_group_resets_total{reason}`.
    #[must_use]
    pub fn group_resets(&self, reason: GroupResetReason) -> &Counter {
        let [backlog, publisher_reset, stall, source_ended, edge_removed] = &self.group_resets;
        match reason {
            GroupResetReason::SubscriberBacklog => backlog,
            GroupResetReason::PublisherReset => publisher_reset,
            GroupResetReason::PublisherStall => stall,
            GroupResetReason::SourceEnded => source_ended,
            GroupResetReason::EdgeRemoved => edge_removed,
        }
    }

    /// The live publisher group streams gauge, moved only by
    /// `crate::media::stream_ingress`'s RAII guard.
    #[must_use]
    pub const fn stream_ingress_groups(&self) -> &Gauge {
        &self.stream_ingress_groups
    }

    /// The pod's stream backlog in-use gauge, SET (tick-sampled) by
    /// `RoutingTable::publish_pending` from every destination budget's
    /// `used()` on the session actor's 10 s tick, never per chunk.
    #[must_use]
    pub const fn egress_stream_backlog_bytes(&self) -> &Gauge {
        &self.egress_stream_backlog_bytes
    }

    /// `mh_media_keyframe_requests_sent_total{trigger}`: one per request
    /// actually written to a publisher.
    #[must_use]
    pub fn keyframe_requests_sent(&self, trigger: KeyframeTrigger) -> &Counter {
        let [initial, receiver] = &self.keyframe_requests_sent;
        match trigger {
            KeyframeTrigger::Initial => initial,
            KeyframeTrigger::ReceiverRecovery => receiver,
        }
    }

    /// `mh_media_keyframe_request_write_failures_total`: requests never
    /// delivered — a failed control-stream write, and every request counted at
    /// once after that publisher's control stream failed.
    #[must_use]
    pub const fn keyframe_request_write_failures(&self) -> &Counter {
        &self.keyframe_request_write_failures
    }

    /// `mh_media_recovery_requests_received_total{outcome}`.
    #[must_use]
    pub fn recovery_requests(&self, outcome: RecoveryOutcome) -> &Counter {
        let [forwarded, duplicate, stale, ahead, mismatch, unmapped, malformed] =
            &self.recovery_requests;
        match outcome {
            RecoveryOutcome::Forwarded => forwarded,
            RecoveryOutcome::Duplicate => duplicate,
            RecoveryOutcome::Stale => stale,
            RecoveryOutcome::CounterAhead => ahead,
            RecoveryOutcome::SourceMismatch => mismatch,
            RecoveryOutcome::UnmappedSlot => unmapped,
            RecoveryOutcome::Malformed => malformed,
        }
    }

    /// `mh_media_edges_pending`: set by the session actor's tick only.
    #[must_use]
    pub const fn edges_pending(&self) -> &Gauge {
        &self.edges_pending
    }

    /// `mh_media_edge_pending_oldest_seconds`: set by the session actor's tick
    /// only; 0 when nothing is pending.
    #[must_use]
    pub const fn edge_pending_oldest(&self) -> &Gauge {
        &self.edge_pending_oldest
    }

    /// `mh_media_edge_pending_duration_seconds`.
    #[must_use]
    pub const fn edge_pending_duration(&self) -> &Histogram {
        &self.edge_pending_duration
    }

    /// `mh_media_edge_pending_exits_total{outcome}`.
    #[must_use]
    pub fn edge_pending_exits(&self, exit: PendingExit) -> &Counter {
        let [group_start, left, superseded, nothing, removed] = &self.edge_pending_exits;
        match exit {
            PendingExit::GroupStart => group_start,
            PendingExit::AbandonedSourceLeft => left,
            PendingExit::Superseded => superseded,
            PendingExit::PausedForwardNothing => nothing,
            PendingExit::EdgeRemoved => removed,
        }
    }

    /// Publish the sampling ratio the sampler was built with.
    ///
    /// Takes the value rather than reading config itself, because the ONE
    /// property worth having here is that the published number and the number
    /// the sampler draws against are the same value from the same field.
    pub fn publish_sample_ratio(&self, ratio: f64) {
        self.sample_ratio.set(ratio);
    }
}

/// Resolve every media forward-path metric handle. Call once, at setup.
///
/// This is a **sibling** of `crates/mh-service/src/media/**` (ADR-0036 §11's
/// layout constraint): setup lives here so the media directory holds only the
/// hot path and the directory boundary is the hot-path boundary.
///
/// This function IS a zero-init entrypoint: resolving each `counter!` handle at
/// startup registers a present-at-0 series (proven — bare registration renders
/// `…_total 0`), so the media-frame counters get counter-visibility from here,
/// NOT from a duplicate enumeration in `zero_initialize_counters()`. If this
/// call is ever removed from `main.rs` startup, those counters go lazy again.
/// `dt-guard:zero-init-entrypoint`
// dt-guard:zero-init-entrypoint
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "ONE resolution site per handle (the zero-init entrypoint); splitting it would scatter the names the guards scan"
)]
pub fn resolve_media_handles() -> MediaMetricHandles {
    // Names are literals; labels are loop variables. See `MediaMetricHandles`.
    let forwarded = MediaDirection::ALL.map(|direction| {
        counter!(
            "mh_media_frames_forwarded_total",
            "direction" => direction.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });

    let dropped = MediaDropReason::ALL.map(|reason| {
        counter!(
            "mh_media_frames_dropped_total",
            "reason" => reason.as_str(),
            "direction" => reason.direction().as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });

    // The codec family, iterated from the codec's own generated list. Every
    // token MH emits from this family comes from `decode_datagram`, i.e. is a
    // sender-side condition, so the direction is `ingress` for all of them; a
    // failure from `rewrite_relay_region` on an already-decoded frame is not a
    // sender fault at all and carries `MediaDropReason::RelayRewriteFailed`
    // instead. That is what discharges the entry-point ambiguity structurally,
    // with no `entry_point` label.
    let codec_dropped = ALL_REJECT_REASONS
        .iter()
        .map(|reason| {
            (
                *reason,
                counter!(
                    "mh_media_frames_dropped_total",
                    "reason" => reason.as_str(),
                    "direction" => MediaDirection::Ingress.as_str(),
                    KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
                ),
            )
        })
        .collect();

    let latency = MediaLatencyPhase::ALL.map(|phase| {
        histogram!(
            "mh_media_forward_latency_seconds",
            "phase" => phase.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });

    let sample_ratio = gauge!(
        "mh_media_latency_sample_ratio",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );

    let egress_queue_depth = gauge!(
        "mh_media_egress_queue_depth",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );

    // Unlabelled beyond `key_custody`: no reason, no kind, no identity. An
    // arrival overlay, not a drop (story 3 R-17).
    let paused_source_frames = counter!(
        "mh_media_paused_source_frames_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );

    // Group-level stream-path series (story 3 R-30). Counters resolved here
    // are present at zero from boot; no kind, no identity.
    let group_starts = MediaDirection::ALL.map(|direction| {
        counter!(
            "mh_media_group_starts_total",
            "direction" => direction.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });
    let group_resets = GroupResetReason::ALL.map(|reason| {
        counter!(
            "mh_media_group_resets_total",
            "reason" => reason.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });
    let stream_ingress_groups = gauge!(
        "mh_media_stream_ingress_groups",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    // Stream backlog in use (story 3 R-21): tick-sampled, SET by
    // `RoutingTable::publish_pending` like the pending gauges; present at zero
    // from boot.
    let egress_stream_backlog_bytes = gauge!(
        "mh_media_egress_stream_backlog_bytes",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    egress_stream_backlog_bytes.set(0.0);

    // Keyframe and recovery requests, pending edges (story 3 R-4, R-10, R-13,
    // R-30). No kind, no identity, no counter value, no timing: pod-level only.
    let keyframe_requests_sent = KeyframeTrigger::ALL.map(|trigger| {
        counter!(
            "mh_media_keyframe_requests_sent_total",
            "trigger" => trigger.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });
    let keyframe_request_write_failures = counter!(
        "mh_media_keyframe_request_write_failures_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    let recovery_requests = RecoveryOutcome::ALL.map(|outcome| {
        counter!(
            "mh_media_recovery_requests_received_total",
            "outcome" => outcome.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });
    let edges_pending = gauge!(
        "mh_media_edges_pending",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    let edge_pending_oldest = gauge!(
        "mh_media_edge_pending_oldest_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    // Present at zero from boot (ops Q1): an absent series would silently
    // break the stuck-pending alert.
    edges_pending.set(0.0);
    edge_pending_oldest.set(0.0);
    let edge_pending_duration = histogram!(
        "mh_media_edge_pending_duration_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    );
    let edge_pending_exits = PendingExit::ALL.map(|exit| {
        counter!(
            "mh_media_edge_pending_exits_total",
            "outcome" => exit.as_str(),
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
    });

    MediaMetricHandles {
        forwarded,
        dropped,
        paused_source_frames,
        codec_dropped,
        latency,
        sample_ratio,
        egress_queue_depth,
        group_starts,
        group_resets,
        stream_ingress_groups,
        egress_stream_backlog_bytes,
        keyframe_requests_sent,
        keyframe_request_write_failures,
        recovery_requests,
        edges_pending,
        edge_pending_oldest,
        edge_pending_duration,
        edge_pending_exits,
    }
}

/// The stream-path bounds MH ENFORCES, published once at setup from the same
/// config fields enforcement reads (ADR-0036 §11 "derive rather than guard"):
///
/// - `mh_media_uni_streams_per_connection_limit` — the declared QUIC
///   `max_concurrent_uni_streams` handed to quinn, PER CONNECTION. It is NOT
///   the limit of the process-wide `mh_media_stream_ingress_groups`.
/// - `mh_media_egress_stream_backlog_limit_bytes` — the per-DESTINATION
///   backlog cap (`MH_EGRESS_STREAM_BACKLOG_BYTES`).
/// - `mh_media_stream_mid_frame_stall_seconds` — `MH_STREAM_MID_FRAME_STALL_MS`
///   in seconds.
#[expect(
    clippy::cast_precision_loss,
    reason = "every value is a bounded config integer far below 2^52"
)]
pub fn publish_stream_limits(
    uni_streams_per_connection: u32,
    backlog_limit_bytes: usize,
    stall: Duration,
) {
    gauge!(
        "mh_media_uni_streams_per_connection_limit",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(f64::from(uni_streams_per_connection));
    gauge!(
        "mh_media_egress_stream_backlog_limit_bytes",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(backlog_limit_bytes as f64);
    gauge!(
        "mh_media_stream_mid_frame_stall_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(stall.as_secs_f64());
}

// ============================================================================
// Zero-initialization of discrete-event counters (counter-visibility fix)
//
// A `metrics`-crate counter is created lazily — its series first appears in
// `/metrics` at its first increment, already at that value, so `increase()`
// reads 0 forever for a single low-volume event. Proven empirically: resolving
// a `counter!` handle (even `.increment(0)`) renders a scrapeable `…_total 0`
// line, so touching every enumerable label combination here at startup gives
// each series a present-at-zero point and makes the first real event a visible
// 0→1 edge.
//
// The mh media-frame counters (`mh_media_frames_dropped_total`,
// `mh_media_frames_forwarded_total`) are covered by `resolve_media_handles()`
// (marked `dt-guard:zero-init-entrypoint`), NOT re-enumerated here. `mh_errors_total`
// is catalog-exempt (unbounded `operation`/`status_code`). The media outcome
// counters and the gRPC `method` label have `ALL` and are iterated from it; the
// rest are enum-less `&str` vocabularies, each closed at its emit site (all call
// sites pass literals — never an external string).
// ============================================================================

/// `status` on the `success`/`error`-shaped counters. Emit sites pass literals.
const STATUS_SUCCESS_ERROR: &[&str] = &["success", "error"];
/// `mh_token_refresh_failures_total{error_type}` — `common::token_manager`
/// `error_category()` wildcard-free range (bounded by `TokenError`).
const TOKEN_ERROR_CATEGORIES: &[&str] = &[
    "http",
    "auth_rejected",
    "invalid_response",
    "acquisition_failed",
    "configuration",
    "channel_closed",
];
/// `mh_webtransport_connections_total{status}`. Emit sites pass literals.
const WEBTRANSPORT_STATUSES: &[&str] = &["accepted", "rejected", "error"];
/// `mh_mc_notifications_total{event_type}`. Emit sites pass literals.
const MC_EVENT_TYPES: &[&str] = &["connected", "disconnected"];
/// `mh_jwt_validations_total{token_type="service", failure_reason}` — the
/// service-token path's reasons (`classify_jwt_error` + the scope literal).
/// The `media_dial` path's reasons are `MediaDialRejection::ALL`, so each token
/// type zero-inits exactly the set it can emit (no cartesian product).
pub(crate) const JWT_SERVICE_FAILURE_REASONS: &[&str] = &[
    "signature_invalid",
    "expired",
    "scope_mismatch",
    "malformed",
];
/// `mh_caller_type_rejected_total{actual_type}` — the peer JWT's `service_type`
/// claim CLAMPED at the single emit site (`grpc/auth_interceptor.rs`) by
/// `common::service_type::service_type_metric_label`. MH's only path expects
/// `meeting-controller` (which therefore never rejects), so the reachable
/// recognized identities are `global-controller` and `media-handler`, plus
/// `unknown` (claim absent) and `other` (present-but-unrecognized — where a value
/// like `auth-controller`, not a recognized identity, now lands). Bounded
/// regardless of the peer-controlled value.
const CALLER_ACTUAL_TYPES: &[&str] = &["global-controller", "media-handler", "unknown", "other"];

/// Record an internal-TLS event (ADR-0041 §7) from `common::tls`.
///
/// Metrics: `mh_tls_handshake_failures_total{side, reason}`,
/// `mh_tls_reloads_total{material, outcome}`,
/// `mh_tls_certificate_not_after_seconds`. Every label value comes from a
/// closed enum in `common::tls`.
pub fn record_tls_event(event: common::tls::TlsEvent) {
    use common::tls::{Material, TlsEvent};
    match event {
        TlsEvent::CertificateLoaded { not_after_unix } => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a Unix timestamp in seconds is far below f64's exact-integer range"
            )]
            gauge!("mh_tls_certificate_not_after_seconds").set(not_after_unix as f64);
            counter!("mh_tls_reloads_total", "material" => Material::Certificate.as_str(), "outcome" => "success")
                .increment(1);
        }
        TlsEvent::CaBundleLoaded { .. } => {
            counter!("mh_tls_reloads_total", "material" => Material::CaBundle.as_str(), "outcome" => "success")
                .increment(1);
        }
        TlsEvent::ReloadFailed { material } => {
            counter!("mh_tls_reloads_total", "material" => material.as_str(), "outcome" => "error")
                .increment(1);
        }
        TlsEvent::HandshakeFailed { side, reason } => {
            counter!("mh_tls_handshake_failures_total", "side" => side.as_str(), "reason" => reason.as_str())
                .increment(1);
        }
    }
}

/// `mh_tls_reloads_total{outcome}`. Emit site: `record_tls_event`, fixed literals.
const TLS_RELOAD_OUTCOMES: &[&str] = &["success", "error"];

/// Zero-initialize every enumerable discrete-event `mh_*_total` counter NOT
/// already covered by `resolve_media_handles()`, so each series is present at 0
/// from process start (see module section header).
///
/// INFALLIBLE: no `Result`, no panic path — called at boot, must never fail a
/// service start. Uses `.increment(0)` at statement position (registers via side
/// effect; a scrapeable 0-series, proven empirically).
///
/// `dt-guard:zero-init-entrypoint`
// dt-guard:zero-init-entrypoint
pub fn zero_initialize_counters() {
    for side in common::tls::Side::ALL {
        for reason in common::tls::HandshakeFailure::ALL {
            counter!("mh_tls_handshake_failures_total", "side" => side.as_str(), "reason" => reason.as_str())
                .increment(0);
        }
    }
    for material in common::tls::Material::ALL {
        for outcome in TLS_RELOAD_OUTCOMES {
            counter!("mh_tls_reloads_total", "material" => material.as_str(), "outcome" => *outcome)
                .increment(0);
        }
    }
    // --- media outcome enums (iterate `ALL`, key_custody=operator) ---
    for o in PolicyApplyOutcome::ALL {
        counter!("mh_media_policy_applies_total", "outcome" => o.as_label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in StreamAdmissionOutcome::ALL {
        counter!("mh_media_stream_admission_total", "outcome" => o.as_label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // Teardown: `unknown_meeting` and `rejected_ownership` are rare-to-never,
    // so without present-at-zero "no teardown failures" and "no EndMeeting
    // support" would render identically.
    for o in MeetingTeardownOutcome::ALL {
        counter!("mh_media_meeting_teardowns_total", "outcome" => o.as_label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // Handler releases (story 4 MH-2, MH-3): 3 removal triggers plus the
    // MH-local `owner_silence`, x clients.
    for t in ReleaseTrigger::ALL {
        for c in ReleaseClients::ALL {
            counter!("mh_media_handler_releases_total", TRIGGER_LABEL => t.label(), "clients" => c.as_label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
    }
    // MH -> MC heartbeat outcomes and verdicts: misroute / owner_mismatch /
    // released_stale are expected zero, so they must be PRESENT at zero.
    for o in McHeartbeatOutcome::ALL {
        counter!("mh_mc_heartbeats_total", "outcome" => o.as_label()).increment(0);
    }
    for v in McHeartbeatVerdict::ALL {
        counter!("mh_mc_heartbeat_verdicts_total", "outcome" => v.as_label()).increment(0);
    }
    // Planned drain (story 4 MH-3): present from boot, so a pod that goes away
    // before its drain is scraped still had the series. The remaining-meetings
    // gauge reads 0 when not draining.
    counter!("mh_drain_meetings_shed_total").increment(0);
    gauge!("mh_drain_meetings_remaining").set(0.0);
    // The drain histogram too: each pod observes it at most once, inside its
    // exit linger, so without a boot-time zero there is never a prior sample
    // for `increase()` to diff against (the panel reads `increase(_sum) /
    // increase(_count)` from the 0 -> 1 transition).
    let _ = histogram!("mh_drain_duration_seconds");
    // Released-meeting guard: expected-empty and rare, which is exactly why it
    // must be present at zero. Absent must mean "not scraped", never "the guard
    // has not fired".
    counter!("mh_media_released_meeting_apply_refusals_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR)
        .increment(0);
    for o in MediaSessionStartOutcome::ALL {
        counter!("mh_media_session_starts_total", "outcome" => o.as_label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }

    // --- single-status counters ---
    for s in STATUS_SUCCESS_ERROR {
        counter!("mh_gc_registration_total", "status" => *s).increment(0);
        counter!("mh_gc_heartbeats_total", "status" => *s).increment(0);
        counter!("mh_token_refresh_total", "status" => *s).increment(0);
        // Every method x both statuses: an absent `end_meeting` series would
        // make "no MC is ending meetings here" indistinguishable from a scrape
        // fault; present-at-zero makes it a flat zero instead.
        for m in GrpcMethod::ALL {
            counter!("mh_grpc_requests_total", "method" => m.as_label(), "status" => *s)
                .increment(0);
        }
    }
    for e in TOKEN_ERROR_CATEGORIES {
        counter!("mh_token_refresh_failures_total", "error_type" => *e).increment(0);
    }
    for s in WEBTRANSPORT_STATUSES {
        counter!("mh_webtransport_connections_total", "status" => *s).increment(0);
    }
    // Session closes by code: the ONE label source is `CloseCode::ALL`. All five,
    // so "no closes" is a flat zero rather than an absent series.
    for code in crate::webtransport::close::CloseCode::ALL {
        counter!("mh_webtransport_session_closes_total", "code" => code.as_label()).increment(0);
    }
    // mc notifications: event_type × status.
    for ev in MC_EVENT_TYPES {
        for st in STATUS_SUCCESS_ERROR {
            counter!("mh_mc_notifications_total", "event_type" => *ev, "status" => *st)
                .increment(0);
        }
    }
    // JWT: success→none per token type; failure→exactly the reasons THAT path
    // emits (service: `JWT_SERVICE_FAILURE_REASONS`; media_dial:
    // `MediaDialRejection::ALL`, the same vocabulary the recorder takes).
    counter!("mh_jwt_validations_total", "result" => "success", "token_type" => "service", "failure_reason" => "none").increment(0);
    for fr in JWT_SERVICE_FAILURE_REASONS {
        counter!("mh_jwt_validations_total", "result" => "failure", "token_type" => "service", "failure_reason" => *fr).increment(0);
    }
    counter!("mh_jwt_validations_total", "result" => "success", "token_type" => MEDIA_DIAL_TOKEN_TYPE_LABEL, "failure_reason" => "none").increment(0);
    for r in crate::auth::MediaDialRejection::ALL {
        counter!("mh_jwt_validations_total", "result" => "failure", "token_type" => MEDIA_DIAL_TOKEN_TYPE_LABEL, "failure_reason" => r.as_label()).increment(0);
    }
    // caller type rejections: fixed grpc_service/expected_type × actual_types.
    for at in CALLER_ACTUAL_TYPES {
        counter!("mh_caller_type_rejected_total", "grpc_service" => "MediaHandlerService", "expected_type" => "meeting-controller", "actual_type" => *at).increment(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::MhError;

    /// Leg-1 completeness / touch-idiom proof — the ONLY place proving the real
    /// `metrics-exporter-prometheus` exposition emits a registered-but-never-
    /// incremented counter at 0. Runs through the SAME builder config production
    /// installs (`configured_prometheus_builder`), so a future `idle_timeout`
    /// that would reap idle 0-series is reflected here.
    #[test]
    fn zero_init_renders_counters_present_at_zero() {
        let recorder = configured_prometheus_builder()
            .expect("prometheus builder config")
            .build_recorder();
        let handle = recorder.handle();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            zero_initialize_counters();
        }
        let rendered = handle.render();

        // Positive control (anchor): a known-present series must exist, else a
        // wholesale-empty render lets every present-at-0 check pass vacuously.
        assert!(
            rendered
                .lines()
                .any(|l| l.starts_with("mh_gc_heartbeats_total{")),
            "ANCHOR ABSENT — render produced no mh_gc_heartbeats_total series: a \
             scrape/recorder failure (env-sanity), NOT a present-at-0 violation. \
             DO NOT satisfy this by deleting the check."
        );

        // Present-at-0, two-part per series: line exists AND value is exactly 0.
        let present_at_zero = |prefix: &str| {
            let found = rendered.lines().find(|l| l.starts_with(prefix));
            // Loud on absence WITHOUT `panic!` (the crate denies clippy::panic
            // even in tests): a missing series is a scrape/recorder failure, not
            // a present-at-0 violation — the assert carries the same message.
            assert!(found.is_some(), "series absent from /metrics: {prefix}");
            let value = found.and_then(|l| l.rsplit(' ').next()).unwrap_or("");
            assert_eq!(value, "0", "present-at-0 violation (value != 0): {found:?}");
        };

        present_at_zero(r#"mh_gc_heartbeats_total{status="success"}"#);
        present_at_zero(r#"mh_webtransport_connections_total{status="rejected"}"#);
        present_at_zero(
            r#"mh_jwt_validations_total{result="failure",token_type="media_dial",failure_reason="no_meeting_key"}"#,
        );
        assert!(
            !rendered.contains("mh_register_meeting_timeouts_total"),
            "the retired registration-timeout counter must not render (story 4 MH-1)"
        );
        assert!(
            !rendered.contains(r#"token_type="meeting""#)
                && !rendered.contains("validation_failed"),
            "the retired meeting-token vocabulary must not render (story 4 MH-1)"
        );
        present_at_zero(
            r#"mh_caller_type_rejected_total{grpc_service="MediaHandlerService",expected_type="meeting-controller",actual_type="unknown"}"#,
        );
        // Media enum-ALL counter (exposition preserves emission label order:
        // outcome then key_custody).
        present_at_zero(
            r#"mh_media_session_starts_total{outcome="started",key_custody="operator"}"#,
        );
        // Story 2 R-20: the teardown RPC's method label and its rare-to-never
        // outcomes must be present-at-0, or "no teardown failures" and "no
        // EndMeeting support" render identically.
        for status in ["success", "error"] {
            present_at_zero(&format!(
                r#"mh_grpc_requests_total{{method="end_meeting",status="{status}"}}"#
            ));
        }
        for outcome in MeetingTeardownOutcome::ALL {
            present_at_zero(&format!(
                r#"mh_media_meeting_teardowns_total{{outcome="{}",key_custody="operator"}}"#,
                outcome.as_label()
            ));
        }
        // ADR-0039 §7: every close code, `wrong_handler` (no emitter until MH-1)
        // included, so "no closes" is a flat zero, never an absent series.
        for code in crate::webtransport::close::CloseCode::ALL {
            present_at_zero(&format!(
                r#"mh_webtransport_session_closes_total{{code="{}"}}"#,
                code.as_label()
            ));
        }
        present_at_zero(
            r#"mh_media_policy_applies_total{outcome="rejected_meeting_cap",key_custody="operator"}"#,
        );
        // The released-meeting guard's own counter: expected-empty, so absent
        // and zero must not look alike.
        present_at_zero(
            r#"mh_media_released_meeting_apply_refusals_total{key_custody="operator"}"#,
        );

        // Story 4 MH-2: heartbeat outcomes, verdicts (misroute / owner_mismatch
        // / released_stale are expected zero) and the 3 x 2 release series.
        for o in McHeartbeatOutcome::ALL {
            present_at_zero(&format!(
                r#"mh_mc_heartbeats_total{{outcome="{}"}}"#,
                o.as_label()
            ));
        }
        for v in McHeartbeatVerdict::ALL {
            present_at_zero(&format!(
                r#"mh_mc_heartbeat_verdicts_total{{outcome="{}"}}"#,
                v.as_label()
            ));
        }
        for t in ReleaseTrigger::ALL {
            for c in ReleaseClients::ALL {
                present_at_zero(&format!(
                    r#"mh_media_handler_releases_total{{trigger="{}",clients="{}",key_custody="operator"}}"#,
                    t.label(),
                    c.as_label()
                ));
            }
        }

        // Story 4 MH-3: the planned-drain series, present from boot (a pod that
        // goes away before its drain is scraped still had them).
        present_at_zero("mh_drain_meetings_shed_total ");
        present_at_zero("mh_drain_meetings_remaining ");
        present_at_zero("mh_drain_duration_seconds_count ");
        present_at_zero("mh_drain_duration_seconds_sum ");

        // Series-count ceiling (security): a future enum variant can't silently
        // multiply the cross-product unnoticed.
        let total_series = rendered
            .lines()
            .filter(|l| l.contains("_total{") || l.contains("_total "))
            .count();
        assert!(
            (30..=200).contains(&total_series),
            "zero-init series count {total_series} outside expected band 30..=200 — a \
             vocabulary grew/shrank; update the band deliberately"
        );
    }

    /// The zero-initialised `mh_jwt_validations_total` series are EXACTLY the
    /// emittable set, per token type — never a cartesian product (a
    /// `media_dial`×`scope_mismatch` series could never move).
    #[test]
    fn jwt_validation_zero_init_is_exactly_the_emit_vocabulary() {
        let recorder = configured_prometheus_builder()
            .expect("prometheus builder config")
            .build_recorder();
        let handle = recorder.handle();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            zero_initialize_counters();
        }
        let rendered = handle.render();
        let mut series: Vec<String> = rendered
            .lines()
            .filter(|l| l.starts_with("mh_jwt_validations_total{"))
            .map(|l| l.split(' ').next().unwrap_or_default().to_string())
            .collect();
        series.sort();
        let mut expected = vec![
            r#"mh_jwt_validations_total{result="success",token_type="service",failure_reason="none"}"#.to_string(),
            r#"mh_jwt_validations_total{result="success",token_type="media_dial",failure_reason="none"}"#.to_string(),
        ];
        for fr in [
            "signature_invalid",
            "expired",
            "scope_mismatch",
            "malformed",
        ] {
            expected.push(format!(
                r#"mh_jwt_validations_total{{result="failure",token_type="service",failure_reason="{fr}"}}"#
            ));
        }
        for fr in [
            "malformed",
            "no_meeting_key",
            "signature_invalid",
            "expired",
            "wrong_type",
            "aud_mismatch",
        ] {
            expected.push(format!(
                r#"mh_jwt_validations_total{{result="failure",token_type="media_dial",failure_reason="{fr}"}}"#
            ));
        }
        expected.sort();
        assert_eq!(series, expected);
    }

    /// `server_muted` is present AT ZERO from the moment the media handles are
    /// resolved (story 2 R-9) — before any mute and before any frame.
    ///
    /// MH Scenario 19's diagnosis is READING THAT ZERO, and an absent series
    /// and a zero series must not look alike. The series exists only because
    /// `ServerMuted` is in `MediaDropReason::ALL`, which `resolve_media_handles`
    /// walks; dropping it from `ALL` fails here, not in production.
    #[test]
    fn server_muted_drop_series_is_present_at_zero_before_any_mute() {
        let recorder = configured_prometheus_builder()
            .expect("prometheus builder config")
            .build_recorder();
        let handle = recorder.handle();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            let _handles = resolve_media_handles();
        }
        let rendered = handle.render();

        // Positive control: a sibling media series from the same walk exists,
        // so a wholesale-empty render cannot pass the check below vacuously.
        assert!(
            rendered.lines().any(|l| l.starts_with(
                r#"mh_media_frames_dropped_total{reason="no_policy",direction="ingress",key_custody="operator"}"#
            )),
            "ANCHOR ABSENT — the media handle walk rendered no no_policy series: a \
             recorder failure, NOT a server_muted violation"
        );

        let prefix = r#"mh_media_frames_dropped_total{reason="server_muted",direction="ingress",key_custody="operator"}"#;
        let found = rendered.lines().find(|l| l.starts_with(prefix));
        assert!(found.is_some(), "server_muted series ABSENT from /metrics");
        let value = found.and_then(|l| l.rsplit(' ').next()).unwrap_or("");
        assert_eq!(value, "0", "present-at-0 violation: {found:?}");
        assert_eq!(
            MediaDropReason::ServerMuted.direction().as_str(),
            "ingress",
            "an ingress drop keeps forwarded{{ingress}} + dropped{{ingress}} = received"
        );
    }

    /// Assert a registered-at-0 counter survives to `render()` through the SHARED
    /// prod builder — present-at-0 under the exact prod config.
    ///
    /// HONEST SCOPE (OBS-F3): this does NOT pin `idle_timeout`-absence — `render()`
    /// is synchronous at t≈0, so a minutes-scale `idle_timeout` would not reap
    /// first; it duplicates the present-at-0 render assertion under a stronger
    /// name. idle_timeout-absence is a config-review checkpoint, not test-enforced.
    #[test]
    fn production_builder_has_no_idle_timeout() {
        let recorder = configured_prometheus_builder()
            .expect("prometheus builder config")
            .build_recorder();
        let handle = recorder.handle();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            counter!("mh_webtransport_session_closes_total", "code" => "declined").increment(0);
        }
        assert!(
            handle
                .render()
                .contains("mh_webtransport_session_closes_total"),
            "a registered-at-0 counter did NOT render through configured_prometheus_builder() \
             — present-at-0 broke under the prod exporter config (a recorder/scrape/config \
             regression). This does not by itself prove an idle_timeout was added; that stays \
             a config-review checkpoint."
        );
    }

    // Note: These tests execute the metric recording functions to ensure code coverage.
    // The metrics crate will record to a global no-op recorder if none is installed,
    // which is sufficient for coverage testing.
    //
    // Per ADR-0002: These tests do not panic on missing recorder.

    #[test]
    fn test_record_gc_registration() {
        record_gc_registration("success");
        record_gc_registration("error");
    }

    #[test]
    fn test_record_gc_registration_latency() {
        record_gc_registration_latency(Duration::from_millis(50));
        record_gc_registration_latency(Duration::from_millis(500));
        record_gc_registration_latency(Duration::from_secs(2));
    }

    #[test]
    fn test_record_gc_heartbeat() {
        record_gc_heartbeat("success");
        record_gc_heartbeat("error");
    }

    #[test]
    fn test_record_gc_heartbeat_latency() {
        record_gc_heartbeat_latency(Duration::from_millis(5));
        record_gc_heartbeat_latency(Duration::from_millis(50));
        record_gc_heartbeat_latency(Duration::from_millis(500));
    }

    #[test]
    fn test_record_token_refresh() {
        // Success path
        record_token_refresh("success", None, Duration::from_millis(50));

        // Error paths with different error types
        record_token_refresh("error", Some("http"), Duration::from_millis(100));
        record_token_refresh("error", Some("auth_rejected"), Duration::from_millis(200));
        record_token_refresh("error", Some("invalid_response"), Duration::from_millis(30));
        record_token_refresh(
            "error",
            Some("acquisition_failed"),
            Duration::from_millis(10),
        );
    }

    #[test]
    fn test_record_grpc_request() {
        // Every combination this recorder can emit: 3 methods x 2 statuses.
        for method in GrpcMethod::ALL {
            record_grpc_request(method, "success");
            record_grpc_request(method, "error");
        }
    }

    /// The method vocabulary is exactly `internal.proto`'s three RPCs, with
    /// distinct labels. Written against the source of truth's names so that
    /// dropping `end_meeting` from `ALL` (the partial-restoration failure)
    /// fails here rather than silently leaving the teardown RPC uncounted.
    #[test]
    fn grpc_method_vocabulary_is_the_media_handler_service_rpcs() {
        let labels: Vec<&str> = GrpcMethod::ALL.iter().map(|m| m.as_label()).collect();
        assert_eq!(
            labels,
            [
                "register_meeting",
                "end_meeting",
                "get_meeting_registration"
            ]
        );
    }

    #[test]
    fn meeting_teardown_outcome_labels_are_distinct_and_catalogued() {
        let labels: Vec<&str> = MeetingTeardownOutcome::ALL
            .iter()
            .map(|o| o.as_label())
            .collect();
        assert_eq!(
            labels,
            [
                "released",
                "unknown_meeting",
                "rejected_ownership",
                "rejected_invalid_cause"
            ]
        );
    }

    #[test]
    fn test_record_media_policy_apply_covers_every_outcome() {
        for outcome in PolicyApplyOutcome::ALL {
            record_media_policy_apply(outcome);
        }
    }

    #[test]
    fn test_record_media_session_start_covers_every_outcome() {
        for outcome in MediaSessionStartOutcome::ALL {
            record_media_session_start(outcome);
        }
    }

    #[test]
    fn media_session_start_outcome_labels_are_distinct_and_stable() {
        let labels: Vec<&str> = MediaSessionStartOutcome::ALL
            .iter()
            .map(|o| o.as_label())
            .collect();
        // Same split as the policy-apply test above: the expected side is the
        // wire contract and is spelled out, the variant set is iterated. A test
        // that derived both sides from `as_label` would assert nothing.
        assert_eq!(
            labels,
            [
                "started",
                "declined_no_sender_binding",
                "declined_sender_binding_out_of_range",
                "declined_sender_binding_conflict",
                "declined_mc_unavailable",
                "declined_mc_auth_rejected",
                "declined_mc_endpoint_unknown",
                "declined_pending_cap"
            ],
            "outcome label values are wire-visible; a rename silently breaks every dashboard and alert selecting on them"
        );
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(
            unique.len(),
            labels.len(),
            "outcome labels must be distinct"
        );
    }

    /// ADR-0036 §11: no per-participant identity may reach a metric label.
    ///
    /// The token spellings deliberately say `sender_binding` rather than
    /// `sender_id` so an auditor grepping metric code for the identifier gets no
    /// false hit. That is a convention, and a convention nothing checks is a
    /// comment — so it is checked here, over `ALL` rather than a hand-listed set.
    #[test]
    fn media_session_start_outcome_labels_name_no_identity() {
        for outcome in MediaSessionStartOutcome::ALL {
            let label = outcome.as_label();
            for barred in ["sender_id", "participant", "meeting", "connection"] {
                assert!(
                    !label.contains(barred),
                    "outcome label {label:?} names {barred:?}; ADR-0036 §11 keeps participant and \
                     stream identity out of labels, and the decline tokens spell `sender_binding` \
                     precisely so a `sender_id` audit grep stays clean"
                );
            }
        }
    }

    #[test]
    fn test_stream_admission_outcome_labels_are_distinct_and_stable() {
        let labels: Vec<&str> = StreamAdmissionOutcome::ALL
            .iter()
            .map(|o| o.as_label())
            .collect();
        // Spelled out: the wire contract the ratio and the alert select on.
        assert_eq!(labels, ["admitted", "rejected_stream_ceiling"]);
        // The capacity refusal carries the SAME token on both counters (the
        // catalog documents the relationship), so a responder greps one word.
        assert_eq!(
            StreamAdmissionOutcome::RejectedStreamCeiling.as_label(),
            PolicyApplyOutcome::RejectedStreamCeiling.as_label()
        );
    }

    #[test]
    fn test_policy_apply_outcome_labels_are_distinct_and_stable() {
        let labels: Vec<&str> = PolicyApplyOutcome::ALL
            .iter()
            .map(|o| o.as_label())
            .collect();
        // The expected side is spelled out on purpose: it is the wire
        // contract, and a test that derived it from `as_label` would assert
        // nothing. What must NOT be hand-listed is the variant set, which is
        // why the left side iterates `ALL`.
        assert_eq!(
            labels,
            [
                "applied",
                "rejected_stale",
                "no_generation",
                "rejected_invalid",
                "apply_failed",
                "rejected_stream_ceiling",
                "rejected_meeting_cap",
                "rejected_transport_inconsistent"
            ],
            "outcome label values are wire-visible; a rename silently breaks every dashboard and alert selecting on them"
        );
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(
            unique.len(),
            labels.len(),
            "outcome labels must be distinct"
        );
    }

    #[test]
    fn test_record_error() {
        record_error("gc_registration", "grpc", 503);
        record_error("gc_heartbeat", "grpc", 503);
        record_error("token_refresh", "http", 500);
        record_error("grpc_service", "internal", 500);
    }

    #[test]
    fn test_record_webtransport_connection() {
        record_webtransport_connection("accepted");
        record_webtransport_connection("rejected");
        record_webtransport_connection("error");
    }

    #[test]
    fn test_record_webtransport_handshake_duration() {
        record_webtransport_handshake_duration(Duration::from_millis(50));
        record_webtransport_handshake_duration(Duration::from_millis(200));
        record_webtransport_handshake_duration(Duration::from_secs(1));
    }

    #[test]
    fn active_connections_sink_zero_inits_then_moves_by_delta() {
        use common::observability::live_gauge::LiveGauge;
        use common::observability::testing::MetricAssertion;
        let snap = MetricAssertion::snapshot();
        let gauge = LiveGauge::new(Some(active_connections_sink()));
        snap.gauge("mh_active_connections").assert_value(0.0);
        let a = gauge.slot();
        let b = gauge.slot();
        snap.gauge("mh_active_connections").assert_value(2.0);
        drop(a);
        snap.gauge("mh_active_connections").assert_value(1.0);
        drop(b);
        snap.gauge("mh_active_connections").assert_value(0.0);
    }

    #[test]
    fn test_record_jwt_validation() {
        record_media_dial_validation(None);
        for r in crate::auth::MediaDialRejection::ALL {
            record_media_dial_validation(Some(r));
        }
        record_jwt_validation("success", "service", "none");
        record_jwt_validation("failure", "service", "signature_invalid");
        record_jwt_validation("failure", "service", "expired");
        record_jwt_validation("failure", "service", "malformed");
        record_jwt_validation("failure", "service", "scope_mismatch");
    }

    #[test]
    fn test_record_caller_type_rejected() {
        // Test representative label combinations (ADR-0003 Layer 2)
        record_caller_type_rejected(
            "MediaHandlerService",
            "meeting-controller",
            "global-controller",
        );
        record_caller_type_rejected("MediaHandlerService", "meeting-controller", "unknown");
    }

    #[test]
    fn test_record_mc_notification() {
        // All 4 combinations: 2 events x 2 statuses
        record_mc_notification("connected", "success");
        record_mc_notification("connected", "error");
        record_mc_notification("disconnected", "success");
        record_mc_notification("disconnected", "error");
    }

    #[test]
    fn test_cardinality_bounds() {
        // Verify status labels are bounded to 2 values
        let valid_statuses = ["success", "error"];
        for status in &valid_statuses {
            record_gc_registration(status);
            record_gc_heartbeat(status);
        }

        // The `method` label is bounded by `GrpcMethod::ALL` (the three
        // `MediaHandlerService` RPCs), so cardinality is 3 methods x 2 statuses.
        for method in GrpcMethod::ALL {
            for status in &valid_statuses {
                record_grpc_request(method, status);
            }
        }

        // Teardown `outcome` is bounded by `MeetingTeardownOutcome::ALL`.
        let handles = resolve_session_handles();
        for outcome in MeetingTeardownOutcome::ALL {
            handles.record_teardown(outcome);
        }

        // The `outcome` label is bounded by the PolicyApplyOutcome enum.
        for outcome in PolicyApplyOutcome::ALL {
            record_media_policy_apply(outcome);
        }

        // Likewise for the media-session-start `outcome` label, bounded by
        // `MediaSessionStartOutcome::ALL`; `key_custody` is a compile-time const
        // with a single permitted value, so it multiplies nothing.
        for outcome in MediaSessionStartOutcome::ALL {
            record_media_session_start(outcome);
        }

        // Verify `error_type` labels are bounded — DERIVED from the enum, not a
        // hand-typed list. The previous hand-list was doubly wrong: it carried
        // `token_timeout`, which `error_type_label` never returns (the real value
        // is `token_acquisition_timeout`), and it omitted six variants — a
        // vacuous assertion under a comment claiming it verified boundedness (F5).
        // One representative of every variant, so the assertion exercises
        // `error_type_label()` itself; the method's own wildcard-free `match` is
        // the forcing function that makes a new variant show up here.
        let all_errors = [
            MhError::Grpc(String::new()),
            MhError::NotRegistered,
            MhError::Config(String::new()),
            MhError::Internal(String::new()),
            MhError::TokenAcquisition(String::new()),
            MhError::TokenAcquisitionTimeout,
            MhError::JwtValidation(String::new()),
            MhError::WebTransportError(String::new()),
            MhError::MeetingNotRegistered(String::new()),
            MhError::McEndpointInvalid(String::new()),
            MhError::OutboundAuthUnavailable(String::new()),
        ];
        let labels: std::collections::HashSet<&str> =
            all_errors.iter().map(MhError::error_type_label).collect();
        assert_eq!(
            labels.len(),
            all_errors.len(),
            "each MhError variant must map to a DISTINCT bounded error_type label; a collision \
             would silently merge two error populations onto one series"
        );
        for err in &all_errors {
            record_error("test_op", err.error_type_label(), err.status_code());
        }
    }

    #[test]
    fn media_forward_objective_is_exactly_a_registered_bucket_edge() {
        // A quantile read at a value that is not a bucket edge is interpolated
        // between the neighbouring edges, so an objective that drifted off an
        // edge would silently become an estimate of an estimate and nothing
        // would fail. When story 8 ratifies a different figure it has to land
        // on an edge or move one.
        assert!(
            MEDIA_FORWARD_LATENCY_BUCKETS.contains(&MEDIA_FORWARD_OBJECTIVE_SECONDS),
            "objective {MEDIA_FORWARD_OBJECTIVE_SECONDS} is not one of \
             {MEDIA_FORWARD_LATENCY_BUCKETS:?}"
        );
    }

    #[test]
    fn every_codec_reject_reason_has_a_resolved_handle() {
        // This is what makes `codec_dropped`'s `None` arm provably dead on the
        // hot path rather than merely believed to be: the list is built by
        // iterating `ALL_REJECT_REASONS`, which the codec's own macro generates
        // alongside the enum, so a ninth token upstream gets a handle
        // automatically — and this test fails if that ever stops being true.
        let handles = resolve_media_handles();
        for reason in ALL_REJECT_REASONS {
            assert!(
                handles.codec_dropped(*reason).is_some(),
                "no handle resolved for codec reject reason '{}'",
                reason.as_str()
            );
        }
        assert!(
            !ALL_REJECT_REASONS.is_empty(),
            "the codec vocabulary is empty; the loop above proves nothing"
        );
    }

    #[test]
    fn every_media_drop_reason_has_exactly_one_direction_and_a_distinct_token() {
        let mut tokens = std::collections::BTreeSet::new();
        for reason in MediaDropReason::ALL {
            assert!(
                tokens.insert(reason.as_str()),
                "duplicate media drop token '{}'",
                reason.as_str()
            );
            // Pairing the direction with the token at the definition site is
            // what keeps `reason` and `direction` from disagreeing; a token
            // legitimately occurring in both directions would be two conditions
            // wearing one name.
            let _: MediaDirection = reason.direction();
        }
        assert_eq!(tokens.len(), MediaDropReason::ALL.len());
    }

    #[test]
    fn test_prometheus_metrics_endpoint_integration() {
        // NOT an ADR-0032 coverage assertion — this test pre-dates ADR-0032
        // and lives in `src/` (outside the guard's `tests/**/*.rs` scan), so
        // the `record_*` calls here are NOT the "test-side reference to a
        // production emission path" the guard is designed to catch. This is
        // an ADR-0011 plumbing test: it exercises every `record_*` wrapper
        // to verify the `counter!`/`histogram!` macro + recorder + exporter
        // wiring captures emissions (the guard's coverage-fidelity
        // requirement is separately met by the per-caller component tests in
        // `crates/mh-service/tests/*.rs` — `gc_integration.rs`,
        // `webtransport_integration.rs`, `webtransport_accept_loop_integration.rs`,
        // etc.). Future readers: do NOT propagate "test-body `record_*`" to
        // `crates/mh-service/tests/`; that DOES dodge the guard.
        //
        // Migrated from hand-rolled `DebuggingRecorder::new() + recorder.install()`
        // to `common::observability::testing::MetricAssertion` purely as DRY
        // cleanup (removes one of two hand-rolled-install sites tracked in
        // `docs/TODO.md`). `MetricAssertion::snapshot()` binds its own per-thread
        // test recorder for this test, dropping the global-install
        // isolation pain the original inline comment called out.
        use common::observability::testing::MetricAssertion;

        let snap = MetricAssertion::snapshot();

        // Record the same set of MH metrics the legacy test exercised so the
        // "every recorded metric actually lands in the recorder" intent is
        // preserved. Histograms are asserted before counters because
        // a `MetricAssertion` snapshot drains histogram observations on read
        // (see common::observability::testing §"Delta semantics").
        record_gc_registration("success");
        record_gc_registration("error");
        record_gc_registration_latency(Duration::from_millis(100));
        record_gc_heartbeat("success");
        record_gc_heartbeat("error");
        record_gc_heartbeat_latency(Duration::from_millis(10));
        record_token_refresh("success", None, Duration::from_millis(50));
        record_token_refresh("error", Some("http"), Duration::from_millis(100));
        record_grpc_request(GrpcMethod::RegisterMeeting, "success");
        record_grpc_request(GrpcMethod::EndMeeting, "error");
        record_media_policy_apply(PolicyApplyOutcome::Applied);
        record_error("gc_heartbeat", "grpc", 503);

        // Single histogram assertion — a `MetricAssertion` snapshot drains
        // every histogram across all names on read, so asserting multiple
        // histogram names after each other would see zero on the 2nd+ call.
        // A single representative observation proves the recorder captured
        // histogram emissions; the per-histogram-name coverage comes from
        // the individual `record_*_*_seconds` unit tests earlier in this
        // module + the gc_integration.rs assertions on gc-specific names.
        snap.histogram("mh_gc_registration_duration_seconds")
            .assert_observation_count_at_least(1);

        // Counters — one representative per name+label tuple emitted above.
        snap.counter("mh_gc_registration_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mh_gc_registration_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);
        snap.counter("mh_gc_heartbeats_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mh_gc_heartbeats_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);
        snap.counter("mh_token_refresh_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mh_token_refresh_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);
    }

    // =======================================================================
    // record_token_refresh_metrics (ADR-0032 Category B)
    // =======================================================================
    //
    // These tests cover the `TokenRefreshEvent -> metrics` mapping lifted out
    // of `main.rs` per ADR-0032 Step 2. Each test takes its own per-thread
    // `MetricAssertion::snapshot()`; histograms are asserted first because
    // a `MetricAssertion` snapshot drains histogram observations on read.

    #[test]
    fn record_token_refresh_metrics_success_event_emits_counter_and_histogram() {
        use common::observability::testing::MetricAssertion;
        use common::token_manager::TokenRefreshEvent;

        let snap = MetricAssertion::snapshot();
        record_token_refresh_metrics(&TokenRefreshEvent {
            success: true,
            duration: Duration::from_millis(42),
            error_category: None,
        });

        snap.histogram("mh_token_refresh_duration_seconds")
            .assert_observation_count_at_least(1);
        snap.counter("mh_token_refresh_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
    }

    // Each failure branch exercises a distinct `error_category` value. The
    // categories are bounded `&'static str`s produced by
    // `common::token_manager::error_category`; enumerating them here guards
    // the mapping against silent regression.

    #[test]
    fn record_token_refresh_metrics_error_http() {
        assert_token_refresh_failure_emits("http");
    }

    #[test]
    fn record_token_refresh_metrics_error_auth_rejected() {
        assert_token_refresh_failure_emits("auth_rejected");
    }

    #[test]
    fn record_token_refresh_metrics_error_invalid_response() {
        assert_token_refresh_failure_emits("invalid_response");
    }

    #[test]
    fn record_token_refresh_metrics_error_acquisition_failed() {
        assert_token_refresh_failure_emits("acquisition_failed");
    }

    #[test]
    fn record_token_refresh_metrics_error_configuration() {
        assert_token_refresh_failure_emits("configuration");
    }

    #[test]
    fn record_token_refresh_metrics_error_channel_closed() {
        assert_token_refresh_failure_emits("channel_closed");
    }

    fn assert_token_refresh_failure_emits(category: &'static str) {
        use common::observability::testing::MetricAssertion;
        use common::token_manager::TokenRefreshEvent;

        let snap = MetricAssertion::snapshot();
        record_token_refresh_metrics(&TokenRefreshEvent {
            success: false,
            duration: Duration::from_millis(10),
            error_category: Some(category),
        });

        snap.histogram("mh_token_refresh_duration_seconds")
            .assert_observation_count_at_least(1);
        snap.counter("mh_token_refresh_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);
        snap.counter("mh_token_refresh_failures_total")
            .with_labels(&[("error_type", category)])
            .assert_delta(1);
    }

    /// The stream-path bounds are published from the values enforcement reads
    /// (story 3 MH-A2), in their catalog units.
    #[test]
    fn stream_limits_and_declared_sources_are_published_in_catalog_units() {
        use common::observability::testing::MetricAssertion;
        let snapshot = MetricAssertion::snapshot();
        publish_stream_limits(64, 262_144, Duration::from_millis(1500));
        snapshot
            .gauge("mh_media_uni_streams_per_connection_limit")
            .assert_value(64.0);
        snapshot
            .gauge("mh_media_egress_stream_backlog_limit_bytes")
            .assert_value(262_144.0);
        snapshot
            .gauge("mh_media_stream_mid_frame_stall_seconds")
            .assert_value(1.5);
        resolve_session_handles().publish_stream_sources_declared(3);
        snapshot
            .gauge("mh_media_stream_sources_declared")
            .assert_value(3.0);
    }

    /// The `media_dial` skew config gauge publishes the configured value
    /// (telemetry contract "`media_dial` exp skew"), in seconds.
    #[test]
    fn media_dial_clock_skew_is_published_in_seconds() {
        use common::observability::testing::MetricAssertion;
        let snapshot = MetricAssertion::snapshot();
        publish_media_dial_clock_skew(7);
        snapshot
            .gauge("mh_media_dial_clock_skew_seconds")
            .with_labels(&[("key_custody", "operator")])
            .assert_value(7.0);
    }

    /// The drain recorders (ADR-0032): shed by the count, the remaining gauge
    /// recompute-and-set, one duration observation.
    #[test]
    fn the_drain_series_record_what_they_are_given() {
        use common::observability::testing::MetricAssertion;
        let snapshot = MetricAssertion::snapshot();
        record_drain_duration(Duration::from_secs(12));
        record_drain_meetings_shed(3);
        set_drain_meetings_remaining(5);
        set_drain_meetings_remaining(2);
        // Histograms first: a snapshot read drains histogram observations.
        snapshot
            .histogram("mh_drain_duration_seconds")
            .assert_observation_count(1);
        snapshot
            .counter("mh_drain_meetings_shed_total")
            .assert_delta(3);
        snapshot
            .gauge("mh_drain_meetings_remaining")
            .assert_value(2.0);
    }

    /// `owner_silence` is the MH-local fourth trigger, distinct from every
    /// fleet-wide removal value; the label set is exactly the catalog's.
    #[test]
    fn release_triggers_are_the_three_removals_plus_owner_silence() {
        let labels: Vec<&str> = ReleaseTrigger::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(
            labels,
            [
                "heartbeat_timeout",
                "apply_lag",
                "planned_transfer",
                "owner_silence"
            ]
        );
    }

    /// The drain-duration top bucket stays above the DEPLOYED drain window
    /// (grace − margin, the grace read from the MH template), so a deadline
    /// exit never lands only in `+Inf`.
    #[test]
    fn the_drain_duration_top_bucket_covers_the_deployed_drain_window() {
        let template = include_str!("../../../../infra/services/mh-service/deployment.yaml");
        let grace: Vec<u64> = template
            .lines()
            .filter_map(|l| l.trim().strip_prefix("terminationGracePeriodSeconds:"))
            .map(|v| v.trim().parse().expect("numeric grace"))
            .collect();
        assert_eq!(
            grace.len(),
            1,
            "one terminationGracePeriodSeconds in the template"
        );
        let window = crate::config::drain_window_for(grace[0]).as_secs_f64();
        let top = *DRAIN_DURATION_BUCKETS.last().expect("buckets");
        assert!(
            top > window,
            "top bucket {top}s must exceed the deployed drain window {window}s"
        );
        assert!(
            DRAIN_DURATION_BUCKETS.contains(&window),
            "the deployed deadline is itself an edge, so deadline exits are legible"
        );
    }

    #[test]
    fn group_reset_reasons_are_distinct_and_complete() {
        let tokens: std::collections::HashSet<&str> =
            GroupResetReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(tokens.len(), GroupResetReason::ALL.len());
        for token in [
            "subscriber_backlog",
            "publisher_reset",
            "publisher_stall",
            "source_ended",
            "edge_removed",
        ] {
            assert!(tokens.contains(token), "{token}");
        }
        assert_eq!(
            MediaDropReason::PartialFrameDiscard.direction(),
            MediaDirection::Ingress,
            "re-classified at story 3 MH-A2: it counts frames that never reached forwarded{{ingress}}"
        );
    }
}
