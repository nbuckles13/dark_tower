//! Metrics definitions for Meeting Controller per ADR-0011 and ADR-0023 Section 11
//!
//! All metrics follow Prometheus naming conventions:
//! - `mc_` prefix for Meeting Controller
//! - `_total` suffix for counters
//! - `_seconds` suffix for duration histograms
//!
//! # Cardinality
//!
//! Labels are bounded to prevent cardinality explosion (ADR-0011):
//! - `actor_type`: 3 values max (controller, meeting, participant)
//! - `operation`: bounded by Redis commands (~10 values)
//! - `reason`: bounded fencing reasons (2-3 values)
//!
//! Maximum 1,000 unique label combinations per metric.

use crate::media_admission::SenderBindingOutcome;
use crate::media_kind::KindLabels;
use crate::media_routing::teardown::{EndMeetingOutcome, QuiesceOutcome};
use crate::media_routing::{
    DisagreementThreshold, FloorAdoption, HeartbeatAnomaly, HeartbeatOutcome, HeartbeatTiming,
    MigrationOutcome, MigrationPhase, PlannedTransferTiming, PolicyPushOutcome, RemovalTrigger,
    ReplacementTiming, SettleOutcome, SuspicionOutcome, Unapplied, APPLIED_SEQUENCE_LAG_BUCKETS,
};
use crate::media_signaling::{
    slot_state_label, CapabilityOutcome, ClientMuteFanoutOutcome, DirectiveOutcome, MuteOutcome,
    MuteRejection, MuteSurface, RefusalReplySurface, ServerMuteAction, ServerMuteOutcome,
    SlotViewEmission, UnmuteRequestOutcome, WithdrawalReason,
};
use crate::system_info::{Reading, ReadingUnavailable};
use common::observability::live_gauge::DeltaHook;
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use std::time::Duration;

/// Initialize Prometheus metrics recorder and return the handle
/// for serving metrics via HTTP.
///
/// ADR-0011: Must be called before any metrics are recorded.
/// Configures histogram buckets aligned with SLO targets:
/// - GC heartbeat p95 < 100ms
/// - Redis latency p99 < 10ms
///
/// # Errors
///
/// Returns error if Prometheus recorder fails to install (e.g., already installed).
/// `heartbeat` is the validated N: the heartbeat interval histogram's buckets
/// are derived from it (ADR-0039 §1), so they follow config, never a literal.
/// `replacement` and `connect_settle` likewise shape the migration duration
/// histogram (story 4 MC-C).
pub fn init_metrics_recorder(
    heartbeat: HeartbeatTiming,
    replacement: ReplacementTiming,
    connect_settle: Duration,
) -> Result<PrometheusHandle, String> {
    configured_prometheus_builder(heartbeat, replacement, connect_settle)?
        .install_recorder()
        .map_err(|e| format!("Failed to install Prometheus metrics recorder: {e}"))
}

/// Build the `PrometheusBuilder` with MC's production bucket configuration,
/// WITHOUT installing it globally. Single source of the exporter config so the
/// present-at-zero render test (`zero_init_renders_counters_present_at_zero`)
/// exercises the SAME builder production installs. NOTE: that test proves
/// present-at-0 under this exact config; it does NOT prove `idle_timeout` is
/// absent — `render()` runs synchronously at t≈0, before a realistic
/// minutes-scale `idle_timeout` would reap idle 0-series — so idle_timeout-
/// absence is a CONFIG-REVIEW checkpoint here, not a test-enforced invariant
/// (neither this test nor the Layer-7 env-test reliably backstops it).
fn configured_prometheus_builder(
    heartbeat: HeartbeatTiming,
    replacement: ReplacementTiming,
    connect_settle: Duration,
) -> Result<PrometheusBuilder, String> {
    PrometheusBuilder::new()
        // Migration phases per (meeting, handler) attempt: buckets DERIVED
        // from config (settle window, the backoff ladder's cumulative waits,
        // the registration bound, the retry budget), so the longest legitimate
        // replacement phase lands in a real bucket, never +Inf.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_migration_duration_seconds".to_string()),
            &replacement.duration_histogram_buckets(connect_settle),
        )
        .map_err(|e| format!("Failed to set migration duration buckets: {e}"))?
        // Heartbeat inter-arrival per (meeting, handler): buckets DERIVED from
        // N (N/6 .. 2N), around the healthy cadence N/3, N/2 and the deadline.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_heartbeat_interval_seconds".to_string()),
            &heartbeat.interval_histogram_buckets(),
        )
        .map_err(|e| format!("Failed to set heartbeat interval buckets: {e}"))?
        // Detection (evidence -> declaration) per (meeting, handler): buckets
        // DERIVED from N (N/2 .. 4N), covering Dead just past N and lag-held
        // Impaired just past L = 2N. Prefix of the FULL name (the form the
        // histogram-buckets guard reads); no other series shares it.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_detection_seconds".to_string()),
            &heartbeat.detection_histogram_buckets(),
        )
        .map_err(|e| format!("Failed to set detection buckets: {e}"))?
        // Required loss metric (story 4 MC-E): the contract's ratio buckets,
        // and the client lead DERIVED from N (N/4 .. 5N: a client may notice
        // a lag-held Impaired handler more than 2N before MC declares it).
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_loss_prior_report_ratio".to_string()),
            &LOSS_PRIOR_REPORT_RATIO_BUCKETS,
        )
        .map_err(|e| format!("Failed to set loss ratio buckets: {e}"))?
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_loss_client_lead_seconds".to_string()),
            &heartbeat.loss_lead_histogram_buckets(),
        )
        .map_err(|e| format!("Failed to set loss lead buckets: {e}"))?
        // Sent minus applied generation: integer counts, not seconds.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_media_handler_applied_sequence_lag".to_string()),
            &APPLIED_SEQUENCE_LAG_BUCKETS,
        )
        .map_err(|e| format!("Failed to set applied-sequence lag buckets: {e}"))?
        // GC heartbeat latency buckets - internal service call (p95 < 100ms)
        .set_buckets_for_metric(
            Matcher::Prefix("mc_gc_heartbeat".to_string()),
            &[
                0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000,
            ],
        )
        .map_err(|e| format!("Failed to set GC heartbeat buckets: {e}"))?
        // Redis latency buckets - internal service call (like DB queries)
        .set_buckets_for_metric(
            Matcher::Prefix("mc_redis".to_string()),
            &[
                0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000,
            ],
        )
        .map_err(|e| format!("Failed to set Redis latency buckets: {e}"))?
        // Token refresh buckets - SLO-aligned (matches GC buckets)
        .set_buckets_for_metric(
            Matcher::Prefix("mc_token_refresh".to_string()),
            &[0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000],
        )
        .map_err(|e| format!("Failed to set token refresh buckets: {e}"))?
        // Session join buckets - extended to 5s (join includes actor processing)
        .set_buckets_for_metric(
            Matcher::Prefix("mc_session_join".to_string()),
            &[
                0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000,
            ],
        )
        .map_err(|e| format!("Failed to set session join buckets: {e}"))?
        // MH RegisterMeeting RPC buckets - internal service call
        .set_buckets_for_metric(
            Matcher::Prefix("mc_register_meeting".to_string()),
            &[
                0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000,
            ],
        )
        .map_err(|e| format!("Failed to set register meeting buckets: {e}"))?
        // KEK rotation duration: rotate -> last per-recipient outcome. Top
        // buckets cover the collector's 2s outcome timeout, so a fully
        // timed-out rotation lands in a real bucket, not +Inf.
        //
        // Each KEK histogram gets its OWN matcher on its FULL name: a shared
        // `mc_meeting_kek` prefix would also catch the coalesced-leaves
        // histogram, which is a COUNT, not seconds. Spelled `Matcher::Prefix`
        // of the full name: MC's bucket convention is Prefix-only, a deliberate
        // decision recorded at `dt-guard`'s `histogram_buckets.rs` (@observability
        // S2 — no `Matcher::Full`). A prefix equal to the full name matches
        // exactly that metric, since no other name extends it.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_meeting_kek_rotation_duration_seconds".to_string()),
            &[
                0.0005, 0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500,
            ],
        )
        .map_err(|e| format!("Failed to set KEK rotation duration buckets: {e}"))?
        // Departures folded into one rotation: integer counts, bounded above by
        // the participant cap.
        .set_buckets_for_metric(
            Matcher::Prefix("mc_meeting_kek_rotation_coalesced_leaves".to_string()),
            &[1.0, 2.0, 3.0, 5.0, 10.0, 25.0, 50.0, 100.0],
        )
        .map_err(|e| format!("Failed to set KEK coalesced-leaves buckets: {e}"))
}

// ============================================================================
// Connection & Meeting Metrics (Gauges)
// ============================================================================

/// The publish hook for the live WebTransport connection count.
///
/// Metric: `mc_connections_active`
/// Labels: none
///
/// Delta-published (`LiveGauge` hook protocol, `crates/common`): `+1`/`-1`
/// commute, so racing slots cannot leave the gauge stale; the construction
/// `+0` registers the series at 0 from boot. Build ONCE, at boot
/// (`ActorMetrics::new`): a delta-published gauge sums every `LiveGauge`
/// publishing to it, so a second instance would diverge from the count the
/// actors hold.
pub fn connections_active_sink() -> DeltaHook {
    let gauge = gauge!("mc_connections_active");
    Box::new(move |delta| gauge.increment(f64::from(delta)))
}

/// The publish hook for the live meeting count: the SAME count MC reports to
/// GC in heartbeats and enforces `MC_MAX_MEETINGS` against.
///
/// Metric: `mc_meetings_active`
/// Labels: none
///
/// Build ONCE, at boot (`ControllerMetrics::new`); see
/// [`connections_active_sink`].
pub fn meetings_active_sink() -> DeltaHook {
    let gauge = gauge!("mc_meetings_active");
    Box::new(move |delta| gauge.increment(f64::from(delta)))
}

/// The publish hook for the live participant count: the SAME count MC reports
/// to GC in heartbeats and estimates `MC_MAX_PARTICIPANTS` headroom against.
///
/// Metric: `mc_participants_active`
/// Labels: none
///
/// Build ONCE, at boot (`ControllerMetrics::new`); see
/// [`connections_active_sink`].
pub fn participants_active_sink() -> DeltaHook {
    let gauge = gauge!("mc_participants_active");
    Box::new(move |delta| gauge.increment(f64::from(delta)))
}

/// Publish the admission caps MC enforces.
///
/// Metrics: `mc_meetings_limit`, `mc_participants_limit` (no labels,
/// cardinality 1 each)
///
/// A CONFIG ECHO set once at boot from the SAME `AdmissionLimits` the meeting
/// controller enforces (`Config::admission_limits`), so published and
/// enforced cannot drift. The saturation panel and `MCFleetAdmissionSaturation`
/// divide the `*_active` gauges by these.
pub fn set_admission_limits(limits: crate::actors::AdmissionLimits) {
    gauge!("mc_meetings_limit").set(f64::from(limits.max_meetings));
    gauge!("mc_participants_limit").set(f64::from(limits.max_participants));
}

// ============================================================================
// Actor Mailbox Metrics (Gauges)
// ============================================================================

/// Set the mailbox depth for an actor type.
///
/// Metric: `mc_actor_mailbox_depth`
/// Labels: `actor_type` (controller, meeting, connection)
///
/// Cardinality: 3 (bounded by ActorType enum)
///
/// Used for backpressure monitoring. High values indicate the actor is
/// falling behind in message processing.
pub fn set_actor_mailbox_depth(actor_type: &str, depth: usize) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "mailbox depths are bounded by the channel capacity, far below 2^53"
    )]
    gauge!("mc_actor_mailbox_depth", "actor_type" => actor_type.to_string()).set(depth as f64);
}

// ============================================================================
// Latency Metrics (Histograms)
// ============================================================================

/// Record Redis operation latency.
///
/// Metric: `mc_redis_latency_seconds`
/// Labels: `operation`
///
/// Cardinality: ~10 (bounded by Redis command types)
/// Operations: get, set, del, incr, hset, hget, eval, zadd, zrange, etc.
///
/// SLO target: p99 < 10ms for Redis operations
pub fn record_redis_latency(operation: &str, duration: Duration) {
    histogram!("mc_redis_latency_seconds", "operation" => operation.to_string())
        .record(duration.as_secs_f64());
}

// ============================================================================
// Fencing Metrics (Counters)
// ============================================================================

/// Record a fenced-out event (split-brain recovery).
///
/// Metric: `mc_fenced_out_total`
/// Labels: `reason`
///
/// Cardinality: 2-3 (bounded by fencing reasons)
/// Reasons: stale_generation, concurrent_write
///
/// Non-zero values indicate split-brain scenarios occurred.
/// Should be rare in normal operation - investigate if rate > 0.1/min.
pub fn record_fenced_out(reason: &str) {
    counter!("mc_fenced_out_total", "reason" => reason.to_string()).increment(1);
}

// ============================================================================
// Additional Operational Metrics
// ============================================================================

/// Record an actor panic event.
///
/// Metric: `mc_actor_panics_total`
/// Labels: `actor_type`
///
/// ALERT: Any non-zero value indicates a bug and should trigger investigation.
pub fn record_actor_panic(actor_type: &str) {
    counter!("mc_actor_panics_total", "actor_type" => actor_type.to_string()).increment(1);
}

/// Record messages dropped due to backpressure.
///
/// Metric: `mc_messages_dropped_total`
/// Labels: `actor_type`
///
/// Non-zero values indicate the system is overloaded.
pub fn record_message_dropped(actor_type: &str) {
    counter!("mc_messages_dropped_total", "actor_type" => actor_type.to_string()).increment(1);
}

/// Record GC heartbeat result.
///
/// Metric: `mc_gc_heartbeats_total`
/// Labels: `status` (success, error), `heartbeat_type` (fast, comprehensive)
///
/// Cardinality: 4 (2 statuses x 2 types)
pub fn record_gc_heartbeat(status: &str, heartbeat_type: &str) {
    counter!("mc_gc_heartbeats_total", "status" => status.to_string(), "heartbeat_type" => heartbeat_type.to_string())
        .increment(1);
}

/// Record a host reading that is unavailable for a comprehensive heartbeat
/// (and so sent unset).
///
/// Metric: `mc_system_readings_unavailable_total`
/// Labels: `reading` (cpu, memory), `reason` (init_failed, no_cpus,
/// no_memory_total, invalid_value). `no_cpus` is CPU-only and
/// `no_memory_total` memory-only; `cpu_baseline_pending` is never counted
/// (see [`ReadingUnavailable::is_counted`]).
///
/// Cardinality: 6 reachable series.
pub fn record_system_reading_unavailable(reading: Reading, reason: ReadingUnavailable) {
    counter!("mc_system_readings_unavailable_total", "reading" => reading.label(), "reason" => reason.label())
        .increment(1);
}

/// Record GC heartbeat latency.
///
/// Metric: `mc_gc_heartbeat_latency_seconds`
/// Labels: `heartbeat_type` (fast, comprehensive)
///
/// SLO target: p99 < 100ms for heartbeats
pub fn record_gc_heartbeat_latency(heartbeat_type: &str, duration: Duration) {
    histogram!("mc_gc_heartbeat_latency_seconds", "heartbeat_type" => heartbeat_type.to_string())
        .record(duration.as_secs_f64());
}

// ============================================================================
// Token Manager Metrics (ADR-0010 Section 4a)
// ============================================================================

/// Record token refresh attempt.
///
/// Emits three metrics per the metrics catalog (`docs/observability/metrics/mc-service.md`):
/// - `mc_token_refresh_total` counter (labels: `status`)
/// - `mc_token_refresh_duration_seconds` histogram (no labels)
/// - `mc_token_refresh_failures_total` counter (labels: `error_type`, on failure only)
///
/// Called from the `TokenRefreshCallback` wired in `main.rs`.
///
/// # Arguments
///
/// * `status` - "success" or "error"
/// * `error_type` - Error category for failures (e.g., "http", "auth_rejected")
/// * `duration` - Duration of the acquire_token call (excludes backoff)
pub fn record_token_refresh(status: &str, error_type: Option<&str>, duration: Duration) {
    histogram!("mc_token_refresh_duration_seconds").record(duration.as_secs_f64());

    counter!("mc_token_refresh_total",
        "status" => status.to_string()
    )
    .increment(1);

    if let Some(err_type) = error_type {
        counter!("mc_token_refresh_failures_total",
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
/// inline closure body at `main.rs:147-155`.
pub fn record_token_refresh_metrics(event: &common::token_manager::TokenRefreshEvent) {
    let status = if event.success { "success" } else { "error" };
    record_token_refresh(status, event.error_category, event.duration);
}

// ============================================================================
// Join Flow Metrics (R-13)
// ============================================================================

/// Record a WebTransport connection acceptance or rejection.
///
/// Metric: `mc_webtransport_connections_total`
/// Labels: `status`
///
/// Status values: "accepted", "rejected", "error"
/// Cardinality: 3
///
/// Recorded in the WebTransport accept loop (`server.rs`).
pub fn record_webtransport_connection(status: &str) {
    counter!("mc_webtransport_connections_total",
        "status" => status.to_string()
    )
    .increment(1);
}

/// Record a JWT validation attempt.
///
/// Metric: `mc_jwt_validations_total`
/// Labels: `result`, `token_type`, `failure_reason`
///
/// Result values: "success", "failure"
/// Token type values: "meeting", "guest", "service"
/// Failure reason values: "none" (success), "signature_invalid", "expired",
///   "missing_token", "scope_mismatch", "malformed"
/// Cardinality: bounded (2 x 3 x 6 = 36 max, but most combos are sparse in practice)
///
/// Recorded in `connection.rs` after JWT validation,
/// `grpc/auth_interceptor.rs` for service tokens.
pub fn record_jwt_validation(result: &str, token_type: &str, failure_reason: &str) {
    counter!("mc_jwt_validations_total",
        "result" => result.to_string(),
        "token_type" => token_type.to_string(),
        "failure_reason" => failure_reason.to_string()
    )
    .increment(1);
}

/// Record a session join attempt.
///
/// Emits three metrics per the GC `record_meeting_join()` pattern:
/// - `mc_session_joins_total` counter (labels: `status`)
/// - `mc_session_join_duration_seconds` histogram (labels: `status`)
/// - `mc_session_join_failures_total` counter (labels: `error_type`, on failure only)
///
/// # Arguments
///
/// * `status` - "success" or "failure"
/// * `error_type` - Error category for failures. Bounded by `McError::error_type_label()`
///   enum variants (e.g., "jwt_validation", "internal", "meeting_not_found",
///   "mc_capacity_exceeded"). `None` for success.
/// * `duration` - Duration from session accept to JoinResponse sent (or error).
pub fn record_session_join(status: &str, error_type: Option<&str>, duration: Duration) {
    histogram!("mc_session_join_duration_seconds",
        "status" => status.to_string()
    )
    .record(duration.as_secs_f64());
    count_join(status, error_type);
}

/// `mc_session_joins_total{status}` and, for a failure,
/// `mc_session_join_failures_total{error_type}` — the ONE place a join outcome
/// is counted, shared by [`record_session_join`] and [`record_join_refusal`],
/// so the failure breakdown always sums to the failure count by construction.
fn count_join(status: &str, error_type: Option<&str>) {
    counter!("mc_session_joins_total",
        "status" => status.to_string()
    )
    .increment(1);

    if let Some(err_type) = error_type {
        counter!("mc_session_join_failures_total",
            "error_type" => err_type.to_string()
        )
        .increment(1);
    }
}

/// Record a membership refusal decided INSIDE the meeting actor, where no
/// session-accept timer exists: the actor-level reconnect's
/// `reconnect_publish_set_mismatch` (story 3 R-2).
///
/// Counts through the same `count_join` as [`record_session_join`], so the
/// failure breakdown still sums to the failure count — but records no
/// join-duration sample, which would be a fabricated 0.
///
/// FAILURE SIDE ONLY: a successful actor-level reconnect increments nothing on
/// `mc_session_joins_total`, so these refusals enter a failure ratio's
/// numerator with no matching attempt in its denominator (unreachable today:
/// the actor-level reconnect has no production caller). WHEN RECONNECT IS
/// WIRED TO THE ACCEPT PATH, this call MUST be removed in favour of the
/// connection's `record_session_join`, or every refusal is counted twice.
pub fn record_join_refusal(error_type: &'static str) {
    count_join("failure", Some(error_type));
}

// ============================================================================
// MH Registration Metrics
// ============================================================================

/// Record a RegisterMeeting RPC attempt to an MH.
///
/// Emits two metrics:
/// - `mc_register_meeting_total` counter (labels: `status`)
/// - `mc_register_meeting_duration_seconds` histogram (no labels)
///
/// # Arguments
///
/// * `status` - one of [`REGISTER_MEETING_STATUSES`]
/// * `duration` - Duration of the RegisterMeeting RPC call
///
/// `handler_replaced` is NOT a coordination failure: the endpoint answered as
/// a different incarnation (expected on an in-place MH restart; ADR-0039 §7).
/// `MCRegisterMeetingFailureRate` reads `status="error"` only.
pub fn record_register_meeting(status: &'static str, duration: Duration) {
    histogram!("mc_register_meeting_duration_seconds").record(duration.as_secs_f64());

    counter!("mc_register_meeting_total",
        "status" => status.to_string()
    )
    .increment(1);
}

// ============================================================================
// Media-Routing Control Plane Metrics (ADR-0036 §8, §11)
// ============================================================================

/// Record the outcome of one media-policy push to a handler (ADR-0036 §8).
///
/// Metric: `mc_media_policy_pushes_total` — counter, labels `outcome` +
/// `key_custody`, on **every** outcome including `match`.
///
/// `outcome` is `internal.proto`'s canonical four-value vocabulary, bounded by
/// [`PolicyPushOutcome::ALL`] so a fifth value is a compile error rather than a
/// time series discovered in production. The label **key** is `outcome`, not
/// `status`, matching MH's `mh_media_policy_applies_total{outcome,key_custody}`
/// so both ends of one handshake sit side by side in a query.
///
/// **Counts response evaluations, not meetings.** A retried push contributes one
/// sample per attempt; a terminal outcome exactly one.
///
/// A reply from a different handler incarnation is never classified here (it
/// is `mc_register_meeting_total{status="handler_replaced"}`), so every
/// non-`match` outcome is a real divergence: alert expressions read
/// `outcome!="match"`. The magnitude of a live lag is
/// `mc_media_handler_applied_sequence_lag`, observed per heartbeat (the
/// retired `mc_media_generation_divergence` gauge was pod-level
/// last-write-wins). Generation numbers ride the `error!` line, never a label.
pub fn record_media_policy_push(outcome: PolicyPushOutcome) {
    counter!(
        "mc_media_policy_pushes_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// # `mc_media_sender_binding_responses_total`
///
/// Counter, labels `outcome` x `key_custody` (single value `operator`).
///
/// Cardinality is bounded at the type level by [`SenderBindingOutcome::ALL`].
/// **No restated integer here** — the compile-checked length in `ALL: [Self; N]`
/// is the guard; a count repeated in prose is an unchecked copy that goes stale
/// on the next addition (it drifted four times in the devloop that added this).
///
/// Whether MC could resolve a participant's `sender_id` for the Media Handler
/// that asked, and if not, why. Increments **once per
/// `NotifyParticipantConnected` response MC emits**, on every path that produces
/// a response. If the RPC fails before a response is formed, nothing increments
/// here — that population is MH's `declined_mc_unavailable` plus MC's
/// transport-level metrics.
///
/// `outcome` is bounded by [`SenderBindingOutcome`]; its wildcard-free
/// `label()` match rejects any unhandled variant at compile time, so a newly
/// added value is a compile error rather than a time series discovered in
/// production. (No restated ordinal here — see the guard note above; the count
/// drifted repeatedly in the devloop that added this.) The label
/// **key** is `outcome`, not `status`, matching the sibling
/// `mc_media_policy_pushes_total` and MH's counterpart so both ends of one
/// handshake sit side by side in a query.
///
/// # Why this is not redundant with MH's counter
///
/// MH observes only `sender_id == 0` and **structurally cannot** tell which
/// unresolved outcome produced it — its
/// `mh_media_session_starts_total{outcome="declined_no_sender_binding"}` is the
/// *union* of MC's `0`-answering outcomes: `meeting_unknown` (routing fault),
/// `participant_unknown` (join race, self-clearing), `user_ambiguous` (one user,
/// two roster entries — never self-clears, and **reconnecting causes it**).
/// (`registry_full` is retired; see `SenderBindingOutcome`'s docs in
/// `media_admission/binding_response.rs` for its version-skew note.) Only MC
/// can split them, and
/// each wants a different action. This series therefore carries strictly more
/// information than any function of the MH series. **Do not "discover" the
/// redundancy and delete either one.**
///
/// Named rather than counted on purpose: a restated count is an unchecked copy.
///
/// # Shared denominator, recorded so it is not alerted on twice
///
/// This increments on the same path as `record_mh_notification("connected")`,
/// after the same validation gate, so
/// `sum(mc_media_sender_binding_responses_total)` equals
/// `mc_mh_notifications_received_total{event_type="connected"}` **by
/// construction**. Not duplication — this one carries the resolution dimension
/// the other lacks — but two series encoding one count invite either a double
/// alert or a deletion of the wrong one.
///
/// # Observability floor
///
/// The `sender_id` **value** is never a label, span attribute or structured log
/// field (ADR-0036 §11). Only the outcome is. `key_custody=operator` is
/// mandatory on every `mc_media_*` series and comes from the shared constants,
/// never a re-spelled literal.
pub fn record_sender_binding_response(outcome: SenderBindingOutcome) {
    counter!(
        "mc_media_sender_binding_responses_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

// ============================================================================
// Client-facing media signalling (ADR-0036 §5, §6, §11)
//
// Every metric here carries `key_custody=operator`. Every label domain is an
// exhaustive `match` over a Rust enum with an `ALL` constant, so cardinality is
// bounded by the type rather than by review.
//
// The identity rules, stated at the width the code actually keeps them — an
// invariant claimed more strongly than it is held is worse than none, because
// the next person auditing ADR-0036 §11 from this comment concludes something
// false and then has to relitigate which of the two is the defect:
//
//   - **Meeting identifier** (raw or hashed): barred from metric LABELS and
//     SPAN ATTRIBUTES. NOT barred from logs — §11's flat prohibition is scoped
//     to metrics, and connection-lifecycle logs across MC carry `meeting_id` by
//     convention. The media-signalling WARNs and DEBUGs in
//     `webtransport::connection` carry it deliberately: it is what makes the
//     context-unavailable WARN actionable at all.
//   - **Participant id and stream identity** (slot id, sender id, stream
//     number, switch command id): barred from labels, span attributes AND logs.
//     These are the per-stream dimensions §11's log bullet names.
// ============================================================================

/// Record the disposition of one client receive-capability declaration.
///
/// Metric: `mc_media_receive_capability_declarations_total`
/// Labels: `outcome`, `key_custody`
/// Cardinality: bounded by `CapabilityOutcome::ALL`
///
/// **Partitions declarations**: every declaration lands in exactly one bucket of
/// this one metric — a rejection reported on some other metric would silently
/// break the relationship, which is why every disposition lives here.
///
/// **The success set is `{accepted, accepted_unchanged}`**, so the complete
/// rejection count is `outcome!~"accepted|accepted_unchanged"`. It is NOT
/// `outcome!="accepted"`: that counts a success as a rejection, and the success
/// it counts is the one value a client can inflate for free, which makes
/// anything built on it evadable or spuriously firing.
///
/// **`accepted` alone is the ratio denominator** — see
/// [`CapabilityOutcome::AcceptedUnchanged`] for why that distinction is a
/// security property rather than an accounting nicety.
///
/// Every rejection value is a client defect except
/// `declaration_budget_exhausted`, which is a client looping. (The story-1
/// `slot_id_not_planned` value is retired: since story 2 declared audio slots
/// are the assignment's input, so no well-formed declaration can miss a plan.
/// The story-2 `slot_count_over_cap` value is retired by story 3 MC-A: an
/// over-cap declaration is TRUNCATED, read on
/// `mc_media_slot_states_total{slot_state="unavailable"}`.)
///
/// Also counts the JOIN-CARRIED declaration's rejections (its specific cause);
/// the join itself is counted once more on
/// `mc_session_join_failures_total{error_type="receive_capability_invalid"}`.
/// Two views of one event: alert on the join series only.
pub fn record_receive_capability(outcome: CapabilityOutcome) {
    counter!(
        "mc_media_receive_capability_declarations_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record the disposition of one send-directive composition.
///
/// Metric: `mc_media_send_directives_total`
/// Labels: `outcome`, `key_custody`
/// Cardinality: bounded by `DirectiveOutcome::ALL`
///
/// Answers *"is MC actually telling clients to send, and when it silently isn't,
/// why?"* — the failure a missing directive would otherwise hide entirely, since
/// a client that is never told to send simply produces nothing.
///
/// The success set is `{emitted, emitted_empty_targets}`, not `{emitted}`:
/// ADR-0036 §5 makes an empty target set a *specified* success ("that means send
/// nothing"), and it becomes routine rather than anomalous once §7 turns off
/// publishers nobody watches. An alerting predicate of `outcome!="emitted"` would
/// page on a legal state.
///
/// The alert classes of the failure values (MC defect vs environmental) live in
/// ONE home, `DirectiveOutcome::alert_class()` (`media_signaling/outcome.rs`,
/// test module), pinned to the two rules in
/// `infra/docker/prometheus/rules/mc-alerts.yaml` by a unit test; they are not
/// restated here. In short: `assignment_failed` is an MC defect (story 3
/// OBS-B), and `meeting_state_unavailable` is the only environmental value — a
/// post-join capability re-declaration the meeting actor did not register. All
/// are disjoint by construction: composition is sequential stages and the first
/// failing stage returns its own value.
///
/// **Recorded by the meeting actor on every composition**, unconditionally —
/// including compositions triggered by a peer's join, leave, declaration or
/// mute — plus by the connection when a post-join re-declaration is not
/// registered (`meeting_state_unavailable`). There is no join-time recording
/// site.
///
/// # The one caveat before concluding anything from a healthy graph
///
/// COMPOSED, not DELIVERED. `emitted` fires before the participant-handle send,
/// so a directive composed and then lost still reads as `emitted` here. This
/// metric answers "did MC compose a directive, and if not why" — not "was the
/// client told to send". The two hops after it are covered by
/// `mc_media_slot_view_emissions_total{outcome="delivery_failed"}` (participant
/// mailbox CLOSED) and
/// `mc_participant_outbound_messages_dropped_total{payload_kind="signaling_raw"}`
/// (stream channel FULL). The counter is deliberately NOT moved below the send: that would
/// conflate composition failure with delivery failure and destroy the
/// disjoint-by-construction property.
///
/// # Deliberately KIND-FREE — do not "fix" this by adding `media_kind`
///
/// A `SendDirective` is composed per PARTICIPANT across all of its streams, and
/// its failure outcomes (`assignment_failed`, `meeting_state_unavailable`,
/// `handler_url_unresolved`, `unknown_stream_number`,
/// `transport_mode_unspecified`) occur before any stream exists, so a kind label
/// would have no honest value. The per-kind split of directive activity lives on
/// `mc_media_send_targets_total{media_kind}` (per stream) and on
/// `mc_media_send_directive_withdrawals_total{media_kind, reason}`.
pub fn record_send_directive(outcome: DirectiveOutcome) {
    counter!(
        "mc_media_send_directives_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record one slot state conveyed to a subscriber.
///
/// Metric: `mc_media_slot_states_total`
/// Labels: `slot_state`, `media_kind`, `content_kind`, `key_custody`
/// Cardinality: bounded by the proto `SlotState` enum x `KindLabels::served()` (2)
///
/// `kind` is the DECLARED slot's kind (`DeclaredSlot::kind_label`, projected at
/// parse), never a frame's: the subject of a slot state is the slot. Both kinds
/// are zero-initialised at boot and both are emitted (story 3 MC-A); a video
/// read-back is still a baseline-to-rise check.
///
/// The bucketed slot-state signal ADR-0036 §11 mandates, joined to no identity:
/// it answers *how many and how bad*, and MC's own assignment state answers
/// *who*, at investigation time, in a system that legitimately holds that
/// mapping.
///
/// The `slot_state` label domain **mirrors the wire enum exhaustively** — every named
/// `SlotState` variant, not only the ones MC emits (`active`,
/// `avatar_no_video`, `avatar_client_muted`, `avatar_server_muted`,
/// `fewer_sources_than_slots`, `unavailable`; story 2's `source_muted` left
/// the domain with its wire value). Server-muted wins over client-muted; a
/// video slot whose occupant publishes no video is `avatar_no_video` whatever
/// its mutes. `unavailable`
/// counts slots truncated by the per-kind cap. A hand-picked subset needs
/// editing every time §7 makes `switch_pending` live, and a
/// `SLOT_STATE_UNSPECIFIED` reaching the wire is an MC defect that must be
/// visible rather than absent. Keeping the vocabulary identical to the wire's is
/// also what makes this distribution comparable with the client's.
pub fn record_slot_state(
    labels: KindLabels,
    state: proto_gen::dark_tower::signaling::v1::SlotState,
) {
    counter!(
        "mc_media_slot_states_total",
        "slot_state" => slot_state_label(state),
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record the disposition of one dirty participant in one slot-view flush turn.
///
/// Metric: `mc_media_slot_view_emissions_total`
/// Labels: `outcome`, `key_custody`
/// Cardinality: bounded by `SlotViewEmission::ALL`
///
/// The visible edge of the meeting actor's per-turn re-emit bound. Success set
/// `{sent, deferred}`; the failure predicate is stated positively,
/// `outcome=~"delivery_failed|composition_failed"`. **Does not partition
/// emissions** — see [`SlotViewEmission`].
pub fn record_slot_view_emission(outcome: SlotViewEmission) {
    counter!(
        "mc_media_slot_view_emissions_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record one step of the client-mute roster fan-out (story 3 R-15 fix).
///
/// Metric: `mc_media_client_mute_fanouts_total`
/// Labels: `outcome`, `key_custody`
/// Cardinality: bounded by `ClientMuteFanoutOutcome::ALL`
///
/// The visible edge of the meeting actor's PER-MEETING client-mute fan-out
/// bound. One increment per SUBJECT event, never per recipient; does NOT
/// partition transitions (see [`ClientMuteFanoutOutcome`]). Both outcomes are
/// success -- no failure predicate, no alert. KIND-FREE: one fan-out carries all
/// four controls.
///
/// `count` subject events at once (a flush counts every still-pending subject
/// in one call); 0 records nothing.
pub fn record_client_mute_fanout(outcome: ClientMuteFanoutOutcome, count: u64) {
    if count == 0 {
        return;
    }
    counter!(
        "mc_media_client_mute_fanouts_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(count);
}

/// Record the unreachable senders named in one emitted `StreamAssignments`.
///
/// Metric: `mc_media_unreachable_senders_total`
/// Labels: `key_custody` (1)
/// Cardinality: 1
///
/// Emission-weighted, NOT a population: it rises with churn in a split meeting
/// and a stable split meeting emits nothing. Divide by
/// `mc_media_slot_view_emissions_total{outcome="sent"}` for the mean per
/// emitted view. Permanently zero on a single-handler deployment, because every
/// ROUTABLE participant then shares that handler and a participant not yet
/// connected is never unreachable (it is counted on
/// `mc_media_not_yet_connected_senders_total` instead). No sender, meeting or
/// handler identity, ever.
///
/// Deliberately KIND-FREE: unreachability is a property of a SENDER relative to
/// a subscriber's connected handlers, not of a media kind — every stream of an
/// unreachable sender is unreachable together.
pub fn record_unreachable_senders(count: usize) {
    if count == 0 {
        return;
    }
    // Bounded by the roster; saturation is a total conversion, not a panic.
    let count = u64::try_from(count).unwrap_or(u64::MAX);
    counter!(
        "mc_media_unreachable_senders_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(count);
}

/// Record how many roster members were NOT routable (not yet connected, or
/// settling) when a `StreamAssignments` was sent — the composed subscriber
/// itself INCLUDED.
///
/// Metric: `mc_media_not_yet_connected_senders_total`
/// Labels: `key_custody` (1)
/// Cardinality: 1
///
/// The partner of `mc_media_unreachable_senders_total`: that one is "silent
/// because the connected sets are disjoint", this one is "silent because
/// someone is not connected yet". NOT expected-empty — every join passes
/// through the state — so persistence, not rate, is the fault signal.
/// Emission-weighted; mixes the subscriber's own contribution (at most 1) with
/// its peers'.
///
/// Deliberately KIND-FREE, for the same reason as
/// `mc_media_unreachable_senders_total`: "not yet connected" is a property of a
/// participant's connection, not of a kind.
pub fn record_not_yet_connected_senders(count: usize) {
    if count == 0 {
        return;
    }
    let count = u64::try_from(count).unwrap_or(u64::MAX);
    counter!(
        "mc_media_not_yet_connected_senders_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(count);
}

/// Record the targets on ONE stream of an emitted `SendDirective`.
///
/// Metric: `mc_media_send_targets_total`
/// Labels: `media_kind`, `content_kind`, `key_custody`
/// Cardinality: 2 (`KindLabels::served()`)
///
/// Counted PER STREAM, labelled with that stream's kind (story 3 OBS-A) — never
/// summed across a directive's streams, which would put video targets on an
/// audio series. The per-stream counts sum to exactly the old per-directive
/// total, so the all-kinds rate is unchanged.
///
/// Mean targets per sender = `sum(this)` / `mc_media_send_directives_total{outcome="emitted"}`.
/// The directives counter is kind-free, so a per-kind version of that ratio
/// needs `ignoring(media_kind)` / `on()` on the division.
/// The co-location objective (fewest send targets per sender) made
/// observable: ~1 in an all-connected meeting, rising only with genuinely
/// partial connectivity.
pub fn record_send_targets(labels: KindLabels, count: usize) {
    if count == 0 {
        return;
    }
    let count = u64::try_from(count).unwrap_or(u64::MAX);
    counter!(
        "mc_media_send_targets_total",
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(count);
}

/// Why an edge changed handler between two renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeMove {
    /// The old handler left one party's connected set. Expected.
    ConnectivityChange,
    /// Both parties are still on the old handler: an edge-stability invariant
    /// violation. Expected-empty.
    Unexpected,
}

impl EdgeMove {
    /// Every value, for zero-initialisation.
    pub const ALL: [Self; 2] = [Self::ConnectivityChange, Self::Unexpected];

    /// The metric label value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ConnectivityChange => "connectivity_change",
            Self::Unexpected => "unexpected",
        }
    }
}

/// Record one edge moving between handlers.
///
/// Metric: `mc_media_edge_moves_total`
/// Labels: `reason` x `key_custody`
/// Cardinality: bounded by [`EdgeMove::ALL`]
///
/// `unexpected` is expected-empty and alertable at `> 0`.
pub fn record_edge_move(reason: EdgeMove) {
    counter!(
        "mc_media_edge_moves_total",
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record a handler notification that did not become connectivity.
///
/// Metric: `mc_mh_notifications_unapplied_total`
/// Labels: `reason` x `key_custody`
/// Cardinality: bounded by `Unapplied::ALL`
///
/// Connectivity decides who hears whom, so every way a notification fails to
/// become connectivity is counted. Per-value expectations differ:
/// `unknown_connection` is routine (every declined connection's Disconnected);
/// `connection_bound_refused` is expected-empty; `handler_not_in_set` is the
/// binding gate refusing an out-of-set or removed handler (ADR-0039 §6);
/// `connection_id_missing` is an MH that sent no `connection_id` (REQUIRED;
/// non-zero = an MH below the connection_id image). No meeting, participant,
/// handler or connection identity.
pub fn record_notification_unapplied(reason: Unapplied) {
    counter!(
        "mc_mh_notifications_unapplied_total",
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record how an establishing participant settled.
///
/// Metric: `mc_media_connect_settles_total`
/// Labels: `outcome` x `key_custody`
/// Cardinality: bounded by `SettleOutcome::ALL`
///
/// Per episode, so it IS a population: `window_elapsed` counts participants
/// that did not reach every handler of their meeting within the window.
pub fn record_connect_settle(outcome: SettleOutcome) {
    counter!(
        "mc_media_connect_settles_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Label key of `mc_meetings_ended_total`'s cause (`MeetingEndCause::label`).
/// MC-local: `common::observability::labels` has no end-cause key.
pub const MEETING_END_CAUSE_LABEL: &str = "cause";
/// Label key of `mc_meetings_ended_total`'s reason
/// (`MeetingEndCause::reason_label`).
pub const MEETING_END_REASON_LABEL: &str = "reason";

/// Record one meeting END (not a shutdown), once per meeting, at the
/// controller's reap — from the same value as the controller's
/// "Meeting ended; releasing it on its media handlers" line.
///
/// Metric: `mc_meetings_ended_total`
/// Labels: `cause` x `reason`, the pairs of `MeetingEndCause::COUNTED`
/// (`empty/last_participant_left`, `empty/join_window_expired`,
/// `closed/closed`)
///
/// No `key_custody` (not a media-path family) and no alert: join-window ends
/// are expected (GC-only joins, abandoned joins). It makes the
/// never-joined-meeting class countable instead of a floor on
/// `mc_meetings_active`.
pub fn record_meeting_ended(cause: crate::actors::MeetingEndCause) {
    counter!(
        "mc_meetings_ended_total",
        MEETING_END_CAUSE_LABEL => cause.label(),
        MEETING_END_REASON_LABEL => cause.reason_label()
    )
    .increment(1);
}

/// Publish the meeting actors' lifetime timers as MC enforces them.
///
/// Metrics: `mc_meeting_join_window_seconds`,
/// `mc_meeting_disconnect_grace_seconds` (no labels, cardinality 1 each)
///
/// A CONFIG ECHO set once at boot from the SAME `MeetingTimers` every meeting
/// actor receives (`Config::meeting_timers`), so published and enforced
/// cannot drift.
pub fn set_meeting_timers(timers: crate::actors::MeetingTimers) {
    gauge!("mc_meeting_join_window_seconds").set(timers.join_window.as_secs_f64());
    gauge!("mc_meeting_disconnect_grace_seconds").set(timers.disconnect_grace.as_secs_f64());
}

/// Publish the configured connect settle window.
///
/// Metric: `mc_media_connect_settle_window_seconds`
/// Labels: `key_custody` (1)
/// Cardinality: 1
///
/// A CONFIG ECHO set once at boot from the SAME field the actor enforces
/// (`MC_MEDIA_CONNECT_SETTLE_MS`), so the published and enforced windows cannot
/// drift. Read `window_elapsed` against it.
pub fn set_connect_settle_window(window: Duration) {
    gauge!(
        "mc_media_connect_settle_window_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(window.as_secs_f64());
}

/// Record the verdict MC returned for one heartbeat (ADR-0039 §6).
///
/// Metric: `mc_media_handler_heartbeats_total`
/// Labels: `outcome` x `key_custody`
/// Cardinality: bounded by [`HeartbeatOutcome::ALL`]
///
/// `released_ended` is the lost-EndMeeting retry rate; `released_unassigned`
/// and `owner_mismatch` are expected zero (WARNING on any increase). No
/// meeting, handler or connection identity.
pub fn record_handler_heartbeat(outcome: HeartbeatOutcome) {
    counter!(
        "mc_media_handler_heartbeats_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record connections a heartbeat retired from MC's state (remove-only
/// reconcile, ADR-0039 §6).
///
/// Metric: `mc_media_handler_connected_set_corrections_total`
/// Labels: `key_custody` (1)
///
/// Unit: one per DISTINCT `(handler, connection_id)` a heartbeat retired,
/// across connectivity keys and binding-ledger entries (a departed
/// participant's leaked binding counts). Each increment is a lost
/// Disconnected the heartbeat healed.
pub fn record_connected_set_corrections(retired: usize) {
    counter!(
        "mc_media_handler_connected_set_corrections_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    // usize -> u64 is lossless on every supported target; saturate rather
    // than `as` (a count this large is not reachable).
    .increment(u64::try_from(retired).unwrap_or(u64::MAX));
}

/// Record one heartbeat MC answered but could not fully use.
///
/// Metric: `mc_media_handler_heartbeat_anomalies_total`
/// Labels: `reason` x `key_custody`
/// Cardinality: bounded by [`HeartbeatAnomaly::ALL`]
///
/// Expected zero in PRODUCTION (in the dev cluster the env-test `Injection`
/// fixture produces `applied_ahead_of_sent` by design). Counted on EVERY
/// heartbeat carrying the anomaly; `apply_refused_*` only while MC's policy
/// is pending (the refusal gate `Observations::effective_refusal`). The
/// verdict (OWNED) and liveness always applied. An over-cap or malformed list
/// only skips the reconcile; `applied_ahead_of_sent` takes no lag reading and
/// its generation is clamped to what MC sent (it never moves the watermark
/// above `sent`). `apply_refused_invalid` /
/// `apply_refused_transport_inconsistent` are MC CONTRACT faults (MH refused
/// MC's policy as malformed; logged at ERROR, never a declaration); the other
/// reasons are MH contract or version-skew faults.
pub fn record_heartbeat_anomaly(reason: HeartbeatAnomaly) {
    counter!(
        "mc_media_handler_heartbeat_anomalies_total",
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record one Dead/Impaired declaration of a (meeting, handler), or one
/// planned-transfer removal, and how long detection took (ADR-0039 §2/§8).
///
/// Metrics: `mc_media_handler_declarations_total` (counter) and
/// `mc_media_handler_detection_seconds` (histogram, buckets derived from N)
/// Labels: `trigger` x `key_custody`; `trigger` from the ONE shared
/// vocabulary (`RemovalTrigger::label`), every value zero-initialised.
///
/// Detection starts at the declaration's EVIDENCE, per trigger:
/// `heartbeat_timeout` from the last accepted heartbeat's receipt (or the
/// first confirmed `RegisterMeeting` if none arrived); `apply_lag` from the lag
/// onset (lag held past L) or from the refusing heartbeat's receipt
/// (`STREAM_CEILING` / `EDGE_CAP`); `planned_transfer` (story 4 MC-F) from the
/// first DRAINING heartbeat's receipt to the old handler's removal — for this
/// trigger it is the TRANSFER duration, recorded at the planned removal only
/// (never through the Dead/Impaired transition site, so a planned transfer
/// never reaches the loss-metric snapshot). Per (meeting, handler): one MH death is one
/// declaration per affected meeting. Recorded at the ONE transition site,
/// whichever path (heartbeat, deadline arm) produced it. No identity labels.
pub fn record_handler_declaration(trigger: RemovalTrigger, detection: Duration) {
    counter!(
        "mc_media_handler_declarations_total",
        TRIGGER_LABEL => trigger.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
    histogram!(
        "mc_media_handler_detection_seconds",
        TRIGGER_LABEL => trigger.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(detection.as_secs_f64());
}

/// Record ONE replacement acquisition attempt's outcome (ADR-0039 §3/§8;
/// story 4 MC-C).
///
/// Metric: `mc_media_handler_migrations_total`
/// Labels: `trigger` (`RemovalTrigger::ALL`, 3) x `outcome`
/// (`MigrationOutcome::ALL`, 7) x `key_custody`
///
/// Per ACQUISITION ATTEMPT, NOT per migration: an attempt is one
/// `AcquireMediaHandler` call, or one owed replacement refused at the
/// per-meeting attempt bound (`rate_limited`), and each records exactly one
/// outcome. A migration that retries contributes one failure outcome per
/// failed attempt and at most one `completed`; a minimum-interval deferral is
/// never counted. Per-migration completion is
/// `completed / mc_media_handler_declarations_total{trigger!="planned_transfer"}`.
/// `apply_lag` here includes a handler whose FIRST `RegisterMeeting` never
/// acked (`replacement::registration_failure_trigger`). No identity labels.
pub fn record_migration(trigger: RemovalTrigger, outcome: MigrationOutcome) {
    counter!(
        "mc_media_handler_migrations_total",
        TRIGGER_LABEL => trigger.label(),
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Observe one migration phase (ADR-0039 §8; story 4 MC-C).
///
/// Metric: `mc_media_handler_migration_duration_seconds` (histogram, buckets
/// derived from config: `ReplacementTiming::duration_histogram_buckets`)
/// Labels: `trigger` x `phase` (`replacement` = removal -> grant,
/// `registration` = grant -> first ack, `reconnect` = Active -> every
/// participant admitted at that moment and still present is MH-reported
/// connected to it) x `key_custody`
pub fn record_migration_phase(trigger: RemovalTrigger, phase: MigrationPhase, elapsed: Duration) {
    histogram!(
        "mc_media_handler_migration_duration_seconds",
        TRIGGER_LABEL => trigger.label(),
        "phase" => phase.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(elapsed.as_secs_f64());
}

/// Publish the replacement pacing (story 4 MC-C).
///
/// Metrics: `mc_media_handler_replacement_retry_budget_seconds`,
/// `mc_media_handler_replacement_min_interval_seconds`,
/// `mc_media_handler_replacement_backoff_max_seconds`
/// Labels: `key_custody` (1)
///
/// CONFIG ECHOES set once at boot from the SAME `ReplacementTiming` every
/// meeting's scheduler reads (`MC_MH_REPLACEMENT_MIN_INTERVAL_MS`,
/// `MC_MH_REPLACEMENT_BACKOFF_MAX_MS`). The retry budget is DERIVED (the
/// backoff ladder to its cap + one capped step + the push worker's
/// initial-registration bound); the awaiting-handler page bound and the
/// env-test ceilings read it, never a literal.
pub fn set_replacement_timing(timing: ReplacementTiming) {
    gauge!(
        "mc_media_handler_replacement_retry_budget_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.retry_budget().as_secs_f64());
    gauge!(
        "mc_media_handler_replacement_min_interval_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.min_interval().as_secs_f64());
    gauge!(
        "mc_media_handler_replacement_backoff_max_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.backoff_max().as_secs_f64());
}

/// Publish the planned-transfer cutover margin (story 4 MC-F).
///
/// Metric: `mc_media_handler_planned_transfer_margin_seconds`
/// Labels: `key_custody` (1)
///
/// CONFIG ECHO set once at boot from the SAME `PlannedTransferTiming` every
/// meeting's cutover deadline subtracts (`MC_PLANNED_TRANSFER_MARGIN_MS`). MC
/// cuts over at the draining heartbeat's `drain_remaining_ms` − this; env-test
/// 02 compares it with MH's `mh_drain_window_seconds`.
pub fn set_planned_transfer_margin(timing: PlannedTransferTiming) {
    gauge!(
        "mc_media_handler_planned_transfer_margin_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.margin().as_secs_f64());
}

/// Record the outcome of the ONE `EndMeeting` a handler REMOVAL sends
/// (ADR-0039 §6), per (meeting, handler).
///
/// Metric: `mc_media_handler_removal_releases_total`
/// Labels: `trigger` (`RemovalTrigger::ALL`; `planned_transfer` since MC-F) x
/// `outcome` (`EndMeetingOutcome::REMOVAL`) x `key_custody`
///
/// Separate from `mc_media_end_meeting_total` on purpose: that series and its
/// failure alert mean "an ENDED meeting was released", whereas a removal's
/// release targets a handler MC just declared dead or impaired, so
/// `unavailable_exhausted` is its EXPECTED outcome after a crash. Single
/// attempt, never retried: the retry is the handler's next heartbeat,
/// answered RELEASED (`mc_media_handler_heartbeats_total{outcome=
/// "released_removed"}`). No alert.
pub fn record_removal_release(trigger: RemovalTrigger, outcome: EndMeetingOutcome) {
    counter!(
        "mc_media_handler_removal_releases_total",
        TRIGGER_LABEL => trigger.label(),
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record how a LAG suspicion ended (ADR-0039 §8 near-miss signal).
///
/// Metric: `mc_media_handler_suspicions_total`
/// Labels: `outcome` (`declared` = Lagging -> Impaired, `cleared` = Lagging
/// -> caught up) x `key_custody`
///
/// Lagging -> Dead and a refusal-direct Healthy -> Impaired are NOT
/// suspicion outcomes (`SuspicionOutcome::of`). Lag is judged against the
/// generation owed since the PREVIOUS heartbeat, so a push racing one
/// heartbeat never counts as a `cleared` near-miss.
pub fn record_handler_suspicion(outcome: SuspicionOutcome) {
    counter!(
        "mc_media_handler_suspicions_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// The required loss metric at ONE Dead/Impaired declaration (story 4 MC-E;
/// ADR-0039 §8, R-33), from the ONE snapshot the declaring assessment judged.
///
/// Metrics:
/// - `mc_media_handler_loss_clients_total` (counter), labels `reported`
///   (`before_declaration` | `not_reported`) x `key_custody`: the believed-
///   connected clients (MH-reported) split by whether their LATEST status for
///   the handler's ref was a loss received while the ref was in the set;
/// - `mc_media_handler_loss_prior_report_ratio` (histogram, buckets
///   [`LOSS_PRIOR_REPORT_RATIO_BUCKETS`]), `key_custody`: reported/connected,
///   observed once per (meeting, handler) declaration — NOT observed with
///   nobody connected (no 0/0), so its `_count` may trail the declarations;
/// - `mc_media_handler_loss_client_lead_seconds` (histogram, buckets derived
///   from N), `key_custody`: first counted loss report (MC receipt) ->
///   declaration, observed only when at least one client reported.
///
/// Triggers `heartbeat_timeout` / `apply_lag` only, never `planned_transfer`
/// (the caller's match). Client-asserted: forgeable by colluding
/// participants, evidence only. No identity labels.
pub fn record_handler_loss(
    reported: u32,
    not_reported: u32,
    ratio: Option<f64>,
    lead: Option<Duration>,
) {
    for (value, count) in [
        (LOSS_REPORTED_BEFORE_DECLARATION, reported),
        (LOSS_NOT_REPORTED, not_reported),
    ] {
        counter!(
            "mc_media_handler_loss_clients_total",
            "reported" => value,
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
        .increment(u64::from(count));
    }
    if let Some(ratio) = ratio {
        histogram!(
            "mc_media_handler_loss_prior_report_ratio",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
        .record(ratio);
    }
    if let Some(lead) = lead {
        histogram!(
            "mc_media_handler_loss_client_lead_seconds",
            KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
        )
        .record(lead.as_secs_f64());
    }
}

/// `reported` label value: the client's latest status was a loss.
pub const LOSS_REPORTED_BEFORE_DECLARATION: &str = "before_declaration";
/// `reported` label value: it was not.
pub const LOSS_NOT_REPORTED: &str = "not_reported";

/// `mc_media_handler_loss_prior_report_ratio` buckets: the contract's
/// (telemetry-contract.md §MC), in base units 0..1.
pub const LOSS_PRIOR_REPORT_RATIO_BUCKETS: [f64; 7] = [0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0];

/// Count ONE client-loss disagreement episode (story 4 MC-E; ADR-0039 §8).
///
/// Metric: `mc_media_handler_client_loss_disagreements_total`
/// Labels: `key_custody` (1)
///
/// Unit: one (meeting, handler) episode — a quorum (configured fraction AND
/// minimum count) of the handler's believed-connected clients reporting loss
/// for LONGER than N while the pair stays Live (Lagging and Draining
/// included). A forged-heartbeat MH serving k meetings yields k; re-entry
/// after the quorum is lost counts again (at most one per N per pair). Never
/// a removal. Client-asserted, forgeable by `min_clients` colluding
/// participants: not a trust signal. Detects a forged heartbeat only when the
/// forger echoes the live connection ids (an empty list empties the
/// denominator through the reconcile): zero is not evidence of no forgery.
pub fn record_client_loss_disagreement() {
    counter!(
        "mc_media_handler_client_loss_disagreements_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Count a handler's FIRST declaration on this MC (story 4 MC-E;
/// ADR-0039 §8 round 4).
///
/// Metric: `mc_media_handler_first_declarations_total`
/// Labels: `trigger` (`RemovalTrigger::ALL`) x `key_custody`
///
/// Once per HANDLER per MC however many meetings declare it (`HandlerCensus`);
/// counts again only after the handler left every meeting's set. Past
/// `MAX_RECENTLY_DECLARED` remembered handlers it OVER-counts (WARN logged).
/// Handler ids are never labels.
pub fn record_first_handler_declaration(trigger: RemovalTrigger) {
    counter!(
        "mc_media_handler_first_declarations_total",
        TRIGGER_LABEL => trigger.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Publish the distinct handlers across this MC's meetings (story 4 MC-E).
///
/// Metric: `mc_media_handlers_in_use` (gauge)
/// Labels: `key_custody` (1)
///
/// RECOMPUTE-AND-SET from `HandlerCensus` (never inc/dec): the controller's
/// health walk prunes and re-sets it (load-bearing), each membership change
/// re-sets it for freshness, and boot sets 0. Registering and Active members
/// count; a declared member counts until its removal's set write in the same
/// actor turn.
pub fn set_handlers_in_use(count: u64) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a handler count above 2^53 is unreachable"
    )]
    let value = count as f64;
    gauge!(
        "mc_media_handlers_in_use",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(value);
}

/// Publish the client-loss disagreement threshold (story 4 MC-E).
///
/// Metrics: `mc_media_handler_client_loss_disagreement_ratio`
/// (`MC_CLIENT_LOSS_DISAGREEMENT_FRACTION`) and
/// `mc_media_handler_client_loss_disagreement_min_clients`
/// (`MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`), gauges
/// Labels: `key_custody` (1)
///
/// CONFIG ECHO set once at boot from the SAME threshold every meeting's
/// `assess` reads.
pub fn set_client_loss_disagreement(threshold: DisagreementThreshold) {
    gauge!(
        "mc_media_handler_client_loss_disagreement_ratio",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(threshold.fraction().get());
    gauge!(
        "mc_media_handler_client_loss_disagreement_min_clients",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(f64::from(threshold.min_clients().get()));
}

/// Publish how many meetings have NO handler in their set ("awaiting
/// handler", ADR-0039 §3).
///
/// Metric: `mc_media_meetings_without_handlers` (gauge)
/// Labels: `key_custody` (1)
///
/// RECOMPUTE-AND-SET from `HandlerlessCensus` (never inc/dec): the
/// controller's health walk prunes and re-sets it (load-bearing), each
/// membership change re-sets it for freshness, and boot sets 0. A meeting whose
/// only members are still Registering does not count.
pub fn set_meetings_without_handlers(count: u64) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a meeting count above 2^53 is unreachable"
    )]
    let value = count as f64;
    gauge!(
        "mc_media_meetings_without_handlers",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(value);
}

/// Observe one heartbeat inter-arrival per (meeting, handler).
///
/// Metric: `mc_media_handler_heartbeat_interval_seconds` (histogram, buckets
/// derived from N)
/// Labels: `key_custody` (1)
///
/// ACCEPTED heartbeats with a previous accepted receipt only: stale or
/// replayed arrivals are excluded (they appear on
/// `mc_media_handler_applied_sequence_lag`). This is the liveness clock MC-B2's
/// `assess()` judges against N.
pub fn observe_heartbeat_interval(inter_arrival: Duration) {
    histogram!(
        "mc_media_handler_heartbeat_interval_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(inter_arrival.as_secs_f64());
}

/// Observe sent minus applied `policy_generation` for one OWNED heartbeat
/// (stale ones included). Not observed while MC has never pushed to the pair,
/// nor when MH reports a generation ahead of what MC sent (counted as an
/// anomaly instead) — never a fake 0.
///
/// Metric: `mc_media_handler_applied_sequence_lag` (histogram, integer buckets)
/// Labels: `key_custody` (1)
pub fn observe_applied_sequence_lag(lag: u64) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a generation lag above 2^53 is 'enormous, investigate', not a precise quantity"
    )]
    let value = lag as f64;
    histogram!(
        "mc_media_handler_applied_sequence_lag",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(value);
}

/// Publish N, the configured heartbeat deadline.
///
/// Metric: `mc_media_handler_heartbeat_deadline_seconds`
/// Labels: `key_custody` (1)
///
/// A CONFIG ECHO set once at boot from the SAME `HeartbeatTiming` the intake
/// and the RegisterMeeting interval derive from (`MC_MH_HEARTBEAT_TIMEOUT_MS`).
/// Env-tests derive their waits from it; the dashboard shows it beside MH's
/// QUIC idle timeout.
pub fn set_heartbeat_deadline(heartbeat: HeartbeatTiming) {
    gauge!(
        "mc_media_handler_heartbeat_deadline_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(heartbeat.timeout().as_secs_f64());
}

/// Record one `MediaHandlerSet` delivered to a participant (ADR-0039 §5).
///
/// Metric: `mc_media_handler_set_pushes_total`
/// Labels: `reason` x `key_custody`
/// Cardinality: bounded at the type level by
/// [`crate::media_dial::HandlerSetPushReason::ALL`] (4)
///
/// Counted at SUCCESSFUL ENQUEUE onto the participant's outbound stream
/// (`join`: when the `JoinResponse` write succeeds). A full channel is counted
/// on `mc_participant_outbound_messages_dropped_total{payload_kind=
/// "media_handler_set"}` instead, so pushes + drops = attempts. One reason per
/// message (coalesced: join > change > failed_report > token_refresh).
pub fn record_handler_set_push(reason: crate::media_dial::HandlerSetPushReason) {
    counter!(
        "mc_media_handler_set_pushes_total",
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Publish the `media_dial` TTL and its derived refresh interval.
///
/// Metrics: `mc_media_dial_token_ttl_seconds`,
/// `mc_media_dial_token_refresh_interval_seconds`
/// Labels: `key_custody` (1)
///
/// CONFIG ECHOES set once at boot from the SAME `MediaDialTiming` the mint and
/// the refresh schedule read (`MC_MEDIA_DIAL_TOKEN_TTL_SECONDS`; refresh =
/// TTL/3, the nominal cadence — each participant's actual gap is up to a tenth
/// earlier, never later).
pub fn set_media_dial_token_timing(timing: &crate::media_dial::MediaDialTiming) {
    gauge!(
        "mc_media_dial_token_ttl_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.ttl().as_secs_f64());
    gauge!(
        "mc_media_dial_token_refresh_interval_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(timing.refresh_interval().as_secs_f64());
}

/// Record one MC-restart generation-floor reply.
///
/// Metric: `mc_media_policy_generation_adoptions_total`
/// Labels: `outcome` x `key_custody`
/// Cardinality: bounded at the type level by [`FloorAdoption::ALL`]
///
/// Increments once per restart-floor reply — a reply `confirm` deliberately did
/// NOT record on `mc_media_policy_pushes_total` (see
/// `MeetingProgramming::restart_floor_adoptable`), so
/// `MCMediaGenerationDivergence` does not page on every MC rollout with live
/// meetings. **The two values are not interchangeable**: `adopted` is the
/// recovery event and is bounded at one per (meeting, handler) per MC process;
/// `superseded` is routine coalescing with no such bound. A FAILED adoption is
/// recorded on `mc_media_policy_pushes_total` as `generation_mismatch` and
/// pages.
///
/// Summing BOTH values is what makes
/// `sum(mc_media_policy_pushes_total) + sum(mc_media_policy_generation_adoptions_total)`
/// the exact count of evaluated replies.
///
/// A sibling counter in MC's own namespace, not a sixth `PolicyPushOutcome`:
/// that vocabulary (canonical in `internal.proto`) names what MH's reply said
/// when a response field failed in a way MC must act on. Here nothing on MH's
/// side failed; what happened next is MC's own decision, and putting it on the
/// wire would make the MC<->MH contract carry MC-internal control flow.
pub fn record_policy_generation_adoption(outcome: FloorAdoption) {
    counter!(
        "mc_media_policy_generation_adoptions_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Publish the configured receive-slot cap for one kind.
///
/// Metric: `mc_media_receive_slot_cap`
/// Labels: `media_kind`, `content_kind`, `key_custody`
/// Cardinality: 2 (`KindLabels::served()`), BOTH published at boot
///
/// Story 3 MC-A: one cap per kind (`MC_MAX_AUDIO_RECEIVE_SLOTS`,
/// `MC_MAX_VIDEO_RECEIVE_SLOTS`), each published from
/// `ClientMediaConfig::receive_slot_caps` — the SAME values MC truncates every
/// declaration to and advertises as `JoinResponse.receive_slot_caps` (one
/// entry per kind) — so the published, enforced and advertised caps
/// cannot drift. `media_kind="video"` reading **0** is a real sample, and it is
/// how an operator confirms the R-26 video-off lever applied
/// (`docs/runbooks/mc-deployment.md` §Video-off lever).
///
/// A CONFIG ECHO, not a utilisation gauge: set once at boot. There is no
/// numerator to divide it by; truncation is read off
/// `mc_media_slot_states_total{slot_state="unavailable"}`.
pub fn set_receive_slot_cap(labels: KindLabels, cap: u8) {
    // `u8` by type, so the conversion is total and exact.
    let value = f64::from(cap);
    gauge!(
        "mc_media_receive_slot_cap",
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(value);
}

/// Record one stream WITHDRAWAL: a delivered send directive whose `kind`
/// stream went from non-empty to EMPTY targets (story 3 R-8).
///
/// Metric: `mc_media_send_directive_withdrawals_total`
/// Labels: `media_kind`, `content_kind`, `reason`, `key_custody`
/// Cardinality: `KindLabels::served()` (2) x `WithdrawalReason::ALL` (2),
/// zero-initialised as the full cross product
///
/// Reason = the CURRENT cause at delivery: `server_muted` if that kind of the
/// publisher is server-muted (its directive is withdrawn whatever its
/// watchers), else `unwatched`. A server mute of an already-empty (unwatched)
/// stream is no transition and counts nothing; an unmute is never counted
/// (restoration shows on `mc_media_send_directives_total{outcome="emitted"}`).
/// Counted per TRANSITION, never per re-render: a re-sent directive whose stream already
/// had empty targets does not count, and a reconnect's fresh view does not
/// count. Counted on DELIVERY, unlike `mc_media_send_directives_total`
/// (composition): a withdrawal whose delivery failed is visible only on
/// `mc_media_slot_view_emissions_total{outcome="delivery_failed"}`. Read beside
/// `mc_media_send_directives_total{outcome="emitted_empty_targets"}` so a
/// withdrawal is never read as total media failure. No meeting, participant,
/// sender, slot or stream identity.
pub fn record_send_directive_withdrawal(labels: KindLabels, reason: WithdrawalReason) {
    counter!(
        "mc_media_send_directive_withdrawals_total",
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Publish the minimum keyframe interval MC directs on every video stream, in
/// SECONDS (story 3 R-23).
///
/// Metric: `mc_media_video_keyframe_min_interval_seconds`
/// Labels: `key_custody`
/// Cardinality: 1
///
/// Set once at boot from the SAME validated `VideoEncoding` value the video
/// directive carries as `min_keyframe_interval_ms`
/// (`MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS` / 1000), so the published and directed
/// values cannot drift. The keyframe-storm alert reads it as a server-side
/// bound (never a client-reported value). This is CONFIGURATION, not GoP or
/// frame timing: no keyframe timing ever appears in MC logs or labels.
pub fn set_video_keyframe_min_interval(min_keyframe_interval_ms: u32) {
    gauge!(
        "mc_media_video_keyframe_min_interval_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(f64::from(min_keyframe_interval_ms) / 1000.0);
}

/// Record the disposition of one client `MuteRequest` FOR ONE NAMED KIND.
///
/// Metric: `mc_media_mute_requests_total`
/// Labels: `outcome`, `media_kind`, `content_kind`, `key_custody`
/// Cardinality: `MuteOutcome::ALL` x `KindLabels::served()` (2), zero-initialised
///
/// # Counting unit: one increment per (request, NAMED kind)
///
/// Not per request (story 3 OBS-A), and only the kinds the request NAMES (story
/// 3 MC-B: an absent per-kind field means "unchanged" and is not counted; the
/// SDK names only the kind it changed, so rates roughly HALVED at MC-B against
/// the interim both-kinds count -- a counting-unit change, not a traffic
/// change). A request naming NO kind is not counted here: it is rejected and
/// counted on `mc_media_mute_requests_rejected_total{surface="client_mute"}`,
/// as is (since 2026-10-25) a request naming an unpublished kind -- refused
/// WHOLE, so it applied no kind. Request-level outcomes (`unchanged` on an identical repeat, `rate_limited`,
/// `actor_unavailable`) count once per named kind; `applied`/`unchanged`
/// otherwise come from the meeting actor's per-kind decision. The named kinds
/// are `MuteChange::named` (`media_kind.rs`).
///
/// Answers *"is client mute being applied, and when it is not, why?"*, and it is
/// the only visibility into the mute-work rate limiter. Mute is the one
/// repeatable client-driven path that puts work on the SHARED meeting actor's
/// mailbox — an actor hop, a roster fan-out owed to every other participant,
/// and a slot-view re-emit to the source's holders — so `rate_limited` is the
/// series that says a connection is driving mute work hard enough to be
/// clamped, per connection; the note below describes the meeting-wide cost
/// and where its bound is visible.
///
/// The success set is `{applied}` (the unreachable `applied_no_recompose` was
/// removed). **`unchanged` is not a failure** — this kind did not move,
/// whether from an identical repeat (no work) or as the unmoved named kind of
/// an applied request — and it is
/// client-inflatable via the repeat source, so never a denominator. An
/// ordinary camera button is `{media_kind="video", outcome="applied"}` plus
/// `unchanged` on audio. So the failure predicate is
/// `outcome=~"rate_limited|actor_unavailable"`, NOT `outcome!="applied"`.
///
/// **`rate_limited` is not by itself an incident.** A human never reaches the
/// limiter; a sustained non-zero rate means one connection is toggling far above
/// human rates, which is a client defect or an abusive peer, and it is bounded
/// to that connection either way.
///
/// **`applied` means MC recorded a changed client-mute FACT for that kind**,
/// a participant's first report included (story 3 R-15 fix: `None ->
/// Some(false)` is applied and fans out to peers, though it moves no media).
/// **Counting-unit shift, not a traffic change (2026-10-24):** the SDK reports
/// every kind it publishes once after each join, so `applied` gains one per
/// published kind per join with no human toggle -- it rises with join churn.
/// Compare against last week accordingly.
///
/// **An applied client mute IS meeting-wide work again** (story 3 R-15 fix,
/// 2026-10-24, reversing security S-2's 2026-09-03 removal of the fan-out):
/// every applied report owes a full-snapshot roster fan-out to the other
/// N-1 participants, AWAITED sends on the shared meeting actor. That fan-out
/// is bounded PER CONNECTION by the mute-work bucket and PER MEETING by the
/// client-mute fan-out bucket (`actors::client_mute_fanout`), whose edge is
/// `mc_media_client_mute_fanouts_total{outcome="awaiting_token"}`. Under churn
/// the bound DELAYS facts and never drops one (per-recipient delivery loss is
/// `payload_kind="participant_update_muted"`, stale until the subject's next
/// change); read that series, not this one,
/// for "mute indicators are slow in a big meeting".
pub fn record_mute_request(labels: KindLabels, outcome: MuteOutcome) {
    counter!(
        "mc_media_mute_requests_total",
        "outcome" => outcome.label(),
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

// ============================================================================
// Server mute and meeting teardown (story 2 task 12; R-8..R-11, R-20)
// ============================================================================

/// Record the disposition of one `ServerMuteRequest` FOR ONE NAMED KIND.
///
/// Metric: `mc_media_server_mute_requests_total`
/// Labels: `action` (`ServerMuteAction::ALL`), `outcome` (`ServerMuteOutcome::ALL`),
/// `media_kind` + `content_kind` (`KindLabels::served()`), `key_custody`
/// Cardinality: 24 (2 x 6 x 2), zero-initialised as the FULL cross product
///
/// # Counting unit: one increment per (request, named kind)
///
/// Request-level refusals (`not_permitted`, `unknown_target`, `rate_limited`,
/// `actor_unavailable`) count once per named kind; `applied` / `unchanged` are
/// per kind, from the actor's per-kind decision. `unchanged` means THIS kind
/// was already in the requested state: if another named kind was `applied`,
/// the actor still broadcast, re-rendered and pushed for it. `action` is THAT KIND's
/// asked-for direction (`ServerMuteAction::from_muted`): a request
/// `{audio: true, video: false}` counts `action="mute", media_kind="audio"`
/// plus `action="unmute", media_kind="video"`; `{audio: true}` counts only the
/// first. Only NAMED kinds count (story 3 MC-B; rates roughly halved against
/// the interim both-kinds count -- counting unit, not traffic). A request
/// naming no kind -- from ANY requester, host or not -- is counted on
/// `mc_media_mute_requests_rejected_total{surface="server_mute"}` instead, so
/// `not_permitted` here undercounts non-hosts by exactly those requests.
///
/// Counted SEPARATELY from `mc_media_mute_requests_total` — see
/// `ServerMuteOutcome`'s type doc for the decider/enforcement/remedy split, the
/// partition, the positive failure predicate, and why `not_permitted` never
/// belongs in a denominator. No meeting, participant or sender identity: those
/// are in the `mc.webtransport.connection` decision log, where identity is
/// legitimate.
pub fn record_server_mute_request(
    labels: KindLabels,
    action: ServerMuteAction,
    outcome: ServerMuteOutcome,
) {
    counter!(
        "mc_media_server_mute_requests_total",
        "action" => action.label(),
        "outcome" => outcome.label(),
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record the disposition of one participant `UnmuteRequest`.
///
/// Metric: `mc_media_unmute_requests_total`
/// Labels: `outcome` (`UnmuteRequestOutcome::ALL`), `key_custody`
/// Cardinality: 5
///
/// One increment per REQUEST, never per host relayed to.
///
/// # Deliberately KIND-FREE (story 3 OBS-A, decision D2)
///
/// Unlike the two mute counters, this one carries no `media_kind`.
/// `UnmuteRequest` carries plain `bool`s with no presence, its outcome
/// (`relayed`, `not_server_muted`, `no_host_connected`, …) is decided ONCE per
/// request across kinds, and a request with both flags false is legal on the
/// wire — so a per-kind count would either drop that request or invent a kind.
pub fn record_unmute_request(outcome: UnmuteRequestOutcome) {
    counter!(
        "mc_media_unmute_requests_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record a mute-family request refused WHOLE for its kind list (story 3
/// MC-B; extended 2026-10-25): the list is empty, malformed, or names a kind
/// the subject does not publish (screen included).
///
/// Metric: `mc_media_mute_requests_rejected_total`
/// Labels: `surface` (`MuteSurface::ALL`: `client_mute`, `server_mute`,
/// `unmute_request`), `reason` (`MuteRejection::ALL`: `no_kind_named`,
/// `media_kind_unspecified`, `duplicate_kind`, `not_published`), `key_custody`
/// Cardinality: 3 x 4 = 12, zero-initialised, every cell reachable from a
/// modified client
///
/// KIND-FREE ON PURPOSE: a refused request applied no kind, so it cannot land
/// on the per-kind mute counters without inventing one (`docs/observability/label-taxonomy.md`
/// "Kind-free on purpose"). One increment per refused request. On the
/// server-mute surface the SHAPE reasons count EVERY requester, host or not
/// (authority is still checked first and a non-host gets the same generic
/// refusal), so `mc_media_server_mute_requests_total{outcome="not_permitted"}`
/// undercounts non-hosts by exactly those requests; server-mute
/// `not_published` is decided by the actor for a host only.
///
/// CLIENT-INFLATABLE: one connection drives it at line rate. Never a ratio
/// denominator; no alert. EXPECTED EMPTY for the stock client (it names only
/// kinds it publishes, and only server-muted ones on unmute; web-app offers no
/// host control for a NOT_PUBLISHED kind). An ABSENT series is a pipeline
/// fault.
pub fn record_mute_request_rejected(surface: MuteSurface, reason: MuteRejection) {
    counter!(
        "mc_media_mute_requests_rejected_total",
        "surface" => surface.label(),
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record a refusal REPLY withheld by its path's reply limiter.
///
/// Metric: `mc_media_refusal_replies_suppressed_total`
/// Labels: `surface` (`RefusalReplySurface::ALL`: `client_mute`,
/// `server_mute`, `capability`), `key_custody`
/// Cardinality: 3
///
/// EVERY SUPPRESSED REPLY IS COUNTED HERE; ONLY THE FIRST IS LOGGED PER
/// CONNECTION. A single WARN does not mean a single suppression — the one-shot
/// WARN is only safe BECAUSE this counter exists. Not a refusal count: the
/// refusal itself is counted once on its own path, so these are disjoint views
/// of one request. Expected-empty (a legitimate client never reaches the
/// burst); client-inflatable, so no alert.
pub fn record_refusal_reply_suppressed(surface: RefusalReplySurface) {
    counter!(
        "mc_media_refusal_replies_suppressed_total",
        "surface" => surface.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Publish how many (participant, kind) sources MC believes are SERVER-muted
/// right now for ONE kind, summed across this pod's meetings.
///
/// Metric: `mc_media_server_muted_sources`
/// Labels: `media_kind`, `content_kind`, `key_custody`
/// Cardinality: 2 (`KindLabels::served()`), both present at zero from start
///
/// A participant server-muted on both kinds is one source per kind, so it reads
/// `1` on each series. `sum(mc_media_server_muted_sources)` across kinds is
/// therefore NOT "participants muted". Each kind's server mute reaches MH as
/// that kind's stream `DROP_AT_INGRESS` in `source_streams`, AND withdraws that
/// kind's send directive (story 3 MC-B), so a compliant client sends nothing
/// to drop: gauge > 0 with fleet `server_muted` drops near zero is the NORMAL
/// shape, and a fleet-level comparison (never divided, never per instance)
/// detects only a sender that ignored its empty targets. The MC-side evidence
/// that a mute took is `mc_media_send_directive_withdrawals_total{reason="server_muted"}`.
///
/// A STATE level, not an event rate: a mute applied yesterday is still here.
/// Recomputed and `set` from live state (the meeting-actor census), never
/// delta-maintained, so it cannot drift after an actor dies without running its
/// exit path. Present at zero from process start. Pod-level and identity-free
/// by design (ADR-0036 §11): it answers "is any mute in force on this MC pod",
/// NOT "in this meeting".
pub fn set_server_muted_sources(labels: KindLabels, total: u64) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a participant count; exact in f64 far beyond any roster cap"
    )]
    let value = total as f64;
    gauge!(
        "mc_media_server_muted_sources",
        MEDIA_KIND_LABEL => labels.media_kind.label(),
        CONTENT_KIND_LABEL => labels.content_kind.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(value);
}

/// Record the outcome of releasing one meeting on one handler.
///
/// Metric: `mc_media_end_meeting_total`
/// Labels: `outcome` (`EndMeetingOutcome::ALL`), `key_custody`
/// Cardinality: 7
///
/// ONE INCREMENT PER (MEETING, HANDLER), never per meeting: a handler missed
/// from the release would otherwise be invisible. No handler label — the
/// handler id is a per-incarnation token and belongs in the `mc.teardown` log
/// line, as for the policy-push pair.
pub fn record_end_meeting(outcome: EndMeetingOutcome) {
    counter!(
        "mc_media_end_meeting_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record how one meeting teardown's push drain ended.
///
/// Metric: `mc_media_push_quiesce_total`
/// Labels: `outcome` (`QuiesceOutcome::ALL`), `key_custody`
/// Cardinality: 2
///
/// ONE INCREMENT PER MEETING TEARDOWN (contrast `mc_media_end_meeting_total`,
/// per (meeting, handler)). Both values are server-driven, so unlike most of
/// this family `timed_out / (quiesced + timed_out)` IS a clean ratio.
pub fn record_push_quiesce(outcome: QuiesceOutcome) {
    counter!(
        "mc_media_push_quiesce_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record a teardown fence lifted by its DEADLINE rather than by the teardown
/// reporting completion.
///
/// Metric: `mc_media_teardown_fence_backstop_total`
/// Labels: `key_custody` (1)
/// Cardinality: 1
///
/// Expected-empty. Completion is reported from a `Drop` guard on every exit
/// of the teardown task, so this fires only if that task hung or vanished
/// without unwinding. NOT mutually exclusive with
/// `mc_media_push_quiesce_total{outcome="timed_out"}`: a wedged teardown can
/// record both, and a backstop WITHOUT a matching timeout is a different fault
/// (the task hung somewhere other than the drain).
pub fn record_teardown_fence_backstop() {
    counter!(
        "mc_media_teardown_fence_backstop_total",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// The outcome of one `NotifyMeetingEnded` ATTEMPT to GC.
///
/// The notify is fenced by `assignment_id` (a duplicate can only end its own
/// incarnation), so MC retries it until GC answers. `Acked` = GC answered
/// ENDED or NOT_CURRENT (MC's action is the same: stop); `Retried` = this
/// attempt failed and the notification stays pending; `Rejected` = GC said the
/// request is invalid, or answered UNSPECIFIED — a defect, final, never
/// retried. Drops (queue full / shutdown) are NOT here: they keep their own
/// counter, `mc_gc_meeting_ended_notifications_dropped_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyMeetingEndedOutcome {
    Acked,
    Retried,
    Rejected,
}

impl NotifyMeetingEndedOutcome {
    pub const ALL: [Self; 3] = [Self::Acked, Self::Retried, Self::Rejected];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Acked => "acked",
            Self::Retried => "retried",
            Self::Rejected => "rejected",
        }
    }
}

/// Record one `NotifyMeetingEnded` attempt.
///
/// Metric: `mc_gc_notify_meeting_ended_total`
/// Labels: `outcome` (acked, retried, rejected)
/// Cardinality: 3
///
/// A GC-coordination metric, like its `mc_gc_heartbeats_total` sibling — not a
/// media-path one — so it carries no `key_custody`. `retried` measures GC RPC
/// flakiness, NOT user impact (a retried notify that later acks harmed nobody);
/// the user-visible symptom — a meeting id GC still routes to MC after MC
/// ended it — is `mc_gc_notify_meeting_ended_oldest_pending_age_seconds`.
/// `rejected` is a defect (GC refused the request as invalid, or answered with
/// no outcome) and is alerted on at once.
pub fn record_gc_notify_meeting_ended(outcome: NotifyMeetingEndedOutcome) {
    counter!("mc_gc_notify_meeting_ended_total", "outcome" => outcome.label()).increment(1);
}

/// Publish the meeting-ended notifications not yet answered by GC, and the age
/// of the OLDEST of them.
///
/// Metrics: `mc_gc_notify_meeting_ended_pending`,
/// `mc_gc_notify_meeting_ended_oldest_pending_age_seconds`
/// Labels: none
/// Cardinality: 1 each
///
/// The age is the alerting signal (`MCNotifyMeetingEndedStuck`): a COUNT reads
/// above zero under routine churn (a notify milliseconds into a successful
/// send), while the oldest entry's age only grows when something is genuinely
/// not getting through. Both read 0 when nothing is pending. While an entry is
/// pending, GC still routes joins for that meeting id to this MC, which no
/// longer holds it.
pub fn set_gc_notify_meeting_ended_pending(count: usize, oldest_age: Duration) {
    #[expect(
        clippy::cast_precision_loss,
        reason = "bounded by MEETING_ENDED_QUEUE_CAPACITY, far below 2^52"
    )]
    gauge!("mc_gc_notify_meeting_ended_pending").set(count as f64);
    gauge!("mc_gc_notify_meeting_ended_oldest_pending_age_seconds").set(oldest_age.as_secs_f64());
}

/// Record a meeting-ended notification DROPPED before it was attempted,
/// because the notify queue was full.
///
/// Metric: `mc_gc_meeting_ended_notifications_dropped_total`
/// Labels: none
/// Cardinality: 1
///
/// Its OWN series, not a `status` value on the RPC counter: a pre-attempt loss
/// ("MC is losing events") and an RPC failure ("GC is down") are opposite
/// investigations. Expected-empty; any non-zero is a stale GC assignment with
/// no other detector.
pub fn record_gc_meeting_ended_notification_dropped() {
    counter!("mc_gc_meeting_ended_notifications_dropped_total").increment(1);
}

// ============================================================================
// Participant outbound delivery
//
// DELIBERATELY OUTSIDE the media-path invariants stated in the section header
// above, on both counts, and filed separately so neither exemption reads as an
// oversight to a future reader:
//
//   - **No `key_custody` label.** This is the generic outbound signalling choke
//     point, not a media-path metric. Fleet-wide `key_custody` rollout is
//     R-26 / story task 22.
//   - **The label domain is NOT an exhaustive enum**, and its bound is
//     stated precisely rather than as a convention. `payload_kind` is a
//     `&'static str` bounded by: (a) one constant per `try_send` site in
//     `actors/participant.rs` (`signaling_raw`, `meeting_kek_update`); plus (b)
//     `ParticipantStateUpdate::payload_kind()`'s `Some` arms for the roster
//     updates, derived beside `encode_participant_update` — the single place
//     that decides wire-visibility — so making a third update variant
//     wire-visible FORCES a label decision there instead of inheriting a
//     call-site literal. A new `try_send` site must add a constant, never pass
//     a literal.
//
//     `participant_update` was SPLIT into `_joined` / `_left` (story 2 task 9)
//     because a named consumer — the client's R-18 rebind correlation — cannot
//     do its job with the two merged. The rule is demonstrated consumer need,
//     NOT message-type taxonomy: `signaling_raw` also spans several message
//     types and stays merged because nothing needs them apart. The shared
//     `participant_update` stem keeps `payload_kind=~"participant_update.*"`
//     recovering the old series.
//
// Mirrors the section split in `docs/observability/metrics/mc-service.md`.
// ============================================================================

/// Record an outbound signalling message dropped at the participant mailbox.
///
/// Metric: `mc_participant_outbound_messages_dropped_total`
/// Labels: `payload_kind`
/// Cardinality: bounded as stated in this section's header
///
/// A full or closed participant outbound channel means the client did not
/// receive something MC decided to send. Previously WARN-only, which made the
/// loss unqueryable.
///
/// **Deliberately a new metric, not a fourth `actor_type` on
/// `mc_messages_dropped_total`.** That one is fed by `MailboxMonitor` on the
/// *inbound* actor path; a pseudo-`actor_type` value would corrupt the `topk`
/// on the cross-service errors dashboard.
///
/// See the section header above for why this carries no `key_custody` and why
/// its label domain is bounded by call sites rather than by an exhaustive enum.
/// Not `reason` either — that key is spoken for by the frame reject vocabulary.
pub fn record_participant_outbound_dropped(payload_kind: &'static str) {
    counter!(
        "mc_participant_outbound_messages_dropped_total",
        "payload_kind" => payload_kind
    )
    .increment(1);
}

// ============================================================================
// MH Coordination Metrics (R-28)
// ============================================================================

/// Record an MH participant notification received by MC.
///
/// Metric: `mc_mh_notifications_received_total`
/// Labels: `event_type`
///
/// Event type values: "connected", "disconnected"
/// Cardinality: 2
///
/// Recorded in `media_coordination.rs` when MH notifies MC
/// of participant connection/disconnection events.
pub fn record_mh_notification(event_type: &str) {
    counter!("mc_mh_notifications_received_total",
        "event_type" => event_type.to_string()
    )
    .increment(1);
}

/// `mc_participant_mh_status_dropped_total{reason="over_limit"}`: an update
/// carried more statuses than one update may (once per update).
pub const MH_STATUS_DROP_OVER_LIMIT: &str = "over_limit";
/// `reason="rate_limited"`: a whole update NOT forwarded to the meeting actor
/// because the connection's status-forward limiter was empty (once per update,
/// never per status; may fire alongside `over_limit` for the same oversized,
/// over-rate update).
pub const MH_STATUS_DROP_RATE_LIMITED: &str = "rate_limited";

/// Record one per-MH connection status reported by a client `MediaConnectionUpdate` (R-60).
///
/// Metric: `mc_participant_mh_status_total`
/// Labels: `state`
///
/// State values: "connected", "disconnected", "failed", "unspecified"
/// Cardinality: 4 (allowlist-clamped — the caller maps the proto `ConnectionState`
/// via a total match with an `unspecified` catch-all, so a malformed/unknown
/// wire value can never widen the label domain).
///
/// Incremented once per `MhConnectionStatus` entry in the first
/// `MAX_MH_STATUSES_PER_UPDATE` of a `MediaConnectionUpdate`, at the ONE emit
/// site (`webtransport::connection::handle_media_connection_update`), before
/// and independent of the `handler_ref` filter and the status-forward rate
/// limit. `handler_ref`, `handler_set_version` and the client strings
/// (`failure_reason` / `failure_code`) are NEVER labels.
pub fn record_participant_mh_status(state: &str) {
    counter!("mc_participant_mh_status_total",
        "state" => state.to_string()
    )
    .increment(1);
}

/// Record a dropped client-reported MH status (R-60 security). Two independent
/// bounds, one per `reason`, each counted ONCE per update:
/// - `"over_limit"` — a single `MediaConnectionUpdate` carried more than
///   `MAX_MH_STATUSES_PER_UPDATE` statuses, so the excess is refused before any
///   per-entry work. Fires alongside the per-state counts of the truncated
///   prefix.
/// - `"rate_limited"` — the update's ref-keyed reports were not forwarded to
///   the meeting actor (status-forward limiter empty). May fire alongside
///   `over_limit` for the same oversized, over-rate update.
///
/// Metric: `mc_participant_mh_status_dropped_total`
/// Labels: `reason`
///
/// Reason values: [`MH_STATUS_DROP_OVER_LIMIT`], [`MH_STATUS_DROP_RATE_LIMITED`]
/// Cardinality: 2.
///
/// A bounded counter is used instead of a per-entry log to avoid the
/// log-amplification vector a hostile client could drive by packing an
/// oversized batch or flooding updates.
pub fn record_participant_mh_status_dropped(reason: &'static str) {
    counter!("mc_participant_mh_status_dropped_total",
        "reason" => reason.to_string()
    )
    .increment(1);
}

// ============================================================================
// Participant Departure Metrics (task #64 — roster leave latency)
// ============================================================================

/// Record a participant roster REMOVAL (one per `ParticipantLeft` broadcast).
///
/// Metric: `mc_participant_leaves_total`
/// Labels: `reason`
///
/// Reason values: "voluntary", "timeout", "removed", "meeting_ended"
/// Cardinality: 4 (bounded — the caller maps the internal `LeaveReason` enum via
/// an EXHAUSTIVE match, so a new variant is a compile error, never an unbounded
/// or mislabeled series). The label is a fixed `&'static str`, never a client
/// string / `handler_ref` / participant-id.
///
/// Emitted at the single roster-removal choke-point in `actors::meeting`:
/// - `voluntary` — clean transport close (skip-grace) OR explicit leave
/// - `timeout` — disconnect grace period expired (abrupt loss that did not reconnect)
/// - `removed` — host-removed
/// - `meeting_ended` — meeting ended
///
/// Distinguishes a clean tab-close (`voluntary`) from a crash/network-loss that
/// timed out of grace (`timeout`).
pub fn record_participant_leave(reason: &str) {
    counter!("mc_participant_leaves_total",
        "reason" => reason.to_string()
    )
    .increment(1);
}

/// Record a participant transport DISCONNECT (one per connection drop, at the
/// moment the departure is detected — before the immediate-vs-grace decision).
///
/// Metric: `mc_participant_disconnects_total`
/// Labels: `cause`
///
/// Cause values: "client_closed", "connection_lost", "server_initiated"
/// Cardinality: 3 (bounded — the caller maps the internal `DisconnectCause` enum
/// via an EXHAUSTIVE match). The label is a fixed `&'static str`, derived ONLY
/// from the transport-authenticated `Connection::closed()` classification — never
/// from a client-controlled close error-code / reason string.
///
/// This is a DIFFERENT event from a terminal leave (a `connection_lost` disconnect
/// may later reconnect within grace instead of producing a `timeout` leave), so it
/// does not double-count leaves. It makes the idle-timeout path observable (which
/// is otherwise hidden inside `mc_participant_leaves_total{reason="timeout"}`) and
/// lets reconnect rate be derived
/// (`disconnects{connection_lost} − leaves{timeout} ≈ reconnected`).
pub fn record_participant_disconnect(cause: &str) {
    counter!("mc_participant_disconnects_total",
        "cause" => cause.to_string()
    )
    .increment(1);
}

/// Record how a joining participant's roster display name was resolved (one per
/// successful join, at the `handle_join` name sink).
///
/// Metric: `mc_join_display_name_resolved_total`
/// Labels: `outcome`
///
/// Outcome values: "present" (the validated meeting-token claim carried a name,
/// used verbatim) | "fallback" (the claim was empty, so the generic
/// `Participant N` label was substituted). Cardinality: 2 (bounded — the caller
/// passes one of two fixed `&'static str` literals; the label is NEVER the name
/// value itself, which is PII).
///
/// Makes the empty-claim degradation OBSERVABLE on the MC consumer side: the
/// AC-side `ac_meeting_token_display_name_total` only covers token issuance, so
/// without this a name lost between issuance and roster render (e.g. an old
/// `#[serde(default)]`-empty token) would degrade silently. A rising `fallback`
/// rate is the "fail loudly" signal for that gap.
pub fn record_display_name_resolution(outcome: &str) {
    counter!("mc_join_display_name_resolved_total",
        "outcome" => outcome.to_string()
    )
    .increment(1);
}

// ============================================================================
// Media-path key custody (ADR-0036 §4, §11)
// ============================================================================

// The `key_custody` label vocabulary lives in `crates/common` as of the second
// emission site (mh-service, ADR-0036 §8 policy applies). The promotion note
// that used to sit here named this exact trigger; it has now fired, so the
// definitions moved rather than being copied. Re-exported so MC's existing
// call sites — qualified (`actors/meeting.rs`) and unqualified (below) — keep
// resolving through this module unchanged.
/// The removal-trigger label KEY, shared by MC, GC and MH (one constant; MC's
/// KEK `trigger` label is a different vocabulary and keeps its literal).
use common::observability::labels::TRIGGER_LABEL;
pub use common::observability::labels::{
    CONTENT_KIND_LABEL, KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR, MEDIA_KIND_LABEL,
};

/// Record that a meeting KEK was generated.
///
/// Metric: `mc_meeting_kek_generated_total`
/// Labels: `trigger`, `key_custody`
/// Cardinality: bounded by `RotationTrigger::ALL`
///
/// KEK issuance rate, split by what caused it. Since story 2 task 9 this is no
/// longer identically the meeting-creation count: `meeting_created` is one per
/// meeting actor, `participant_left` is the leave-debounced rotation (at most
/// one per meeting per W), and `sender_space_exhausted` is the immediate
/// KEK-epoch reset. The three are never summed into one rate — they have
/// different bounds and different alerts; see `RotationTrigger` for the alert
/// partition every value must be classified into.
///
/// Still **not** a missing-key-material signal: that is defined on the
/// receiving client (`MCMediaMissingKeyMaterial`).
///
/// Emits NO key material, no `meeting_id`, no generation (ADR-0036 §11 — a
/// per-meeting generation series is a membership-change trace). Which meeting
/// is answered by the meeting actor's own span.
pub fn record_meeting_kek_generated(trigger: crate::media_admission::RotationTrigger) {
    counter!(
        "mc_meeting_kek_generated_total",
        "trigger" => trigger.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record one recipient's outcome for one `MeetingKekUpdate`.
///
/// Metric: `mc_meeting_kek_pushes_total`
/// Labels: `outcome`, `key_custody`
/// Cardinality: bounded by `KekPushOutcome::ALL`
///
/// Exactly ONE increment per rostered recipient per rotation, including a
/// recipient that never answered (`timed_out`) — so the failure ratio's
/// denominator is complete and `MCKekPushFailureRate` cannot get quieter as
/// participant actors wedge. `participant_gone` is the only benign value.
///
/// This is the only control for a security residual: a member whose push is
/// not delivered never rotates its own transmit keys, so a departed participant
/// keeps opening that member's media past W. Participant identity stays on the
/// span, never here.
pub fn record_kek_push(outcome: crate::media_admission::KekPushOutcome) {
    counter!(
        "mc_meeting_kek_pushes_total",
        "outcome" => outcome.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record a rotation that could not be performed. The KEK is unchanged.
///
/// Metric: `mc_meeting_kek_rotation_failures_total`
/// Labels: `reason`, `key_custody`
/// Cardinality: bounded by `KekRotationFailed::ALL`
///
/// The two reasons have OPPOSITE remedies, which is the point of the label:
/// `rng` is transient and retried after W; `generation_exhausted` is permanent
/// for the meeting and `MCKekRotationOverdue` will not clear until it ends.
/// While either persists the W bound is SUSPENDED: departed participants keep a
/// working KEK.
pub fn record_kek_rotation_failure(reason: crate::media_admission::KekRotationFailed) {
    counter!(
        "mc_meeting_kek_rotation_failures_total",
        "reason" => reason.label(),
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .increment(1);
}

/// Record how many departures one leave-triggered rotation covered.
///
/// Metric: `mc_meeting_kek_rotation_coalesced_leaves`
/// Labels: `key_custody`
///
/// Unit-last spelling (`_leaves`), since this is the tree's first unitless
/// histogram. Observed for `participant_left` rotations only.
pub fn record_kek_rotation_coalesced_leaves(leaves: u32) {
    histogram!(
        "mc_meeting_kek_rotation_coalesced_leaves",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(f64::from(leaves));
}

/// Record how long a rotation took to reach every recipient.
///
/// Metric: `mc_meeting_kek_rotation_duration_seconds`
/// Labels: `key_custody`
///
/// From the rotation decision to the LAST per-recipient outcome — the window in
/// which some members already hold the new key and others do not. Bounded by
/// the collector's outcome timeout, which the top bucket covers.
pub fn record_kek_rotation_duration(duration: Duration) {
    histogram!(
        "mc_meeting_kek_rotation_duration_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .record(duration.as_secs_f64());
}

/// Publish W as MC enforces it.
///
/// Metric: `mc_meeting_kek_rotation_window_seconds`
/// Labels: `key_custody`
///
/// A config echo set once at boot from the SAME `Duration` the debounce timer
/// and the wire field use, so the published and enforced W cannot drift.
pub fn set_kek_rotation_window(window: Duration) {
    gauge!(
        "mc_meeting_kek_rotation_window_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(window.as_secs_f64());
}

/// Publish the overdue threshold, W × the overdue multiplier.
///
/// Metric: `mc_meeting_kek_rotation_overdue_threshold_seconds`
/// Labels: `key_custody`
///
/// Exists so `MCKekRotationOverdue` compares two gauges with no arithmetic.
/// Its label set MUST stay identical to pending age's, or `a > b` matches
/// nothing and the page silently never fires.
pub fn set_kek_rotation_overdue_threshold(threshold: Duration) {
    gauge!(
        "mc_meeting_kek_rotation_overdue_threshold_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(threshold.as_secs_f64());
}

/// Publish the age of the oldest un-rotated departure across live meetings.
///
/// Metric: `mc_meeting_kek_rotation_pending_age_seconds`
/// Labels: `key_custody`
///
/// A MAXIMUM across live meetings, sampled on a timer from actor-written
/// `Instant`s — not written by the actors themselves. Last-writer-wins would let
/// a healthy meeting's 0 erase an overdue one; event-driven writes would go
/// stale; and sampling what the actors wrote means a wedged actor still ages.
pub fn set_kek_rotation_pending_age(age: Duration) {
    gauge!(
        "mc_meeting_kek_rotation_pending_age_seconds",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(age.as_secs_f64());
}

/// Publish the highest `sender_id` namespace consumption across live meetings.
///
/// Metric: `mc_meeting_sender_ids_issued_max`
/// Labels: `key_custody`
///
/// A MAXIMUM, not a sum, so one meeting near a reset is not hidden behind fleet
/// noise. Measures **cursor consumption in the current epoch, including ids
/// skipped by an epoch reset's exclusion snapshot** — namespace pressure, NOT a
/// count of admissions and not comparable to a join count. Resets with each
/// epoch. Flapper visibility; deliberately no alert on it, because exhaustion
/// self-repairs.
pub fn set_sender_ids_issued_max(issued: u32) {
    gauge!(
        "mc_meeting_sender_ids_issued_max",
        KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR
    )
    .set(f64::from(issued));
}

/// Record whether an admitted joiner published an identity signing key.
///
/// Metric: `mc_join_identity_key_presence_total`
/// Labels: `presence`
///
/// Values: `"present"` (exactly 32 bytes, published on the roster) |
/// `"absent"` (empty — the contract's NO KEY PUBLISHED state, admitted).
/// Cardinality: 2, bounded by two `&'static str` literals at the single call
/// site. A wrong-length key is never counted here — it is refused at the
/// boundary and lands on `mc_session_join_failures_total{error_type=
/// "identity_key_invalid"}`.
///
/// **Why both arms rather than an absent-only counter**: an absence-only series
/// has no denominator, so "20 absent joins" is unreadable without a separate
/// join count to divide by — the same defect that made
/// `mc_meeting_kek_generated_total` useless as a missing-key signal. Counting
/// both arms makes the absent *ratio* directly computable, which is the actual
/// question ("are clients publishing keys?"). Follows the in-tree
/// `mc_join_display_name_resolved_total{outcome}` precedent.
///
/// **Denominator: authenticated join ATTEMPTS that passed identity-key
/// validation — not admissions.** Recorded at the parse, before the join call,
/// so a join that later fails on capacity, `sender_id` exhaustion, Conflict or
/// Draining is still counted. Deliberate: the question is about the client
/// population, so conditioning it on server-side admission would answer a
/// different one and would blank the series during exactly the incident an
/// operator would consult it in. Consequence to know before you use it:
/// `sum()` of this counter does **not** equal
/// `mc_session_joins_total{status="success"}`.
///
/// **Why this exists at all**: MC admits a keyless participant, so "every client
/// omits the key and nobody notices" must not be the silent steady state. The
/// fail-closed obligation this rests on is the CONSUMER's — see `docs/TODO.md`,
/// owner client, trigger before the SDK verifies any frame — and this counter is
/// how an operator sees the population it applies to.
///
/// Carries **no participant and no meeting dimension** (ADR-0036 §11), and no
/// key material: the label is presence, never a key or an id.
/// Record the outcome of an `AssignMeetingWithMh` RPC — MC's only meeting-
/// admission entry point from GC.
///
/// **Deliberately mirrors GC's `gc_mc_assignments_total{status,
/// rejection_reason}`** (`gc-service/src/observability/metrics.rs`), which is
/// the other end of this same RPC. Same label names, same value vocabulary —
/// including `"success"` (**not** `"accepted"`) on the accepted arm, and
/// `"none"` rather than an absent label or an empty string.
/// `label-taxonomy.md` §Shared Label Names requires the canonical name for a
/// shared concept, and diverging here would create a drift alias on day one —
/// the point is that a responder can put the two series side by side and turn
/// "GC says MC rejected 5%" into "which reason, on which MC instance" without a
/// log dig.
///
/// The `"success"` spelling is GC's and MC follows it because **GC is the
/// incumbent emitter of this same RPC**: a responder querying `status="success"`
/// on both sides must not get a silently empty series on one of them, which no
/// guard could catch since both spellings are canonical in the taxonomy. This
/// deliberately differs from `mc_webtransport_connections_total`'s
/// `accepted|rejected|error` — that measures connection admission, a different
/// concept with no cross-service counterpart.
///
/// One divergence remains and is deliberate: MC labels `invalid_request` as
/// `status="rejected"`, GC as `status="error"` (from GC's side it is a fault in
/// its own request rather than a refusal of a healthy one). The
/// `rejection_reason` values match, which is what makes the join work.
///
/// **Why this exists**: before it, this RPC had *no* instrumentation at all, so
/// a responder paged by `GCMCAssignmentFailures` opened the MC dashboard and
/// found nothing. Detection was never the gap — attribution on the MC side was.
///
/// Both arms, so the ratio has its denominator. `rejection_reason` is bounded by
/// the `RejectionReason` proto enum, so cardinality is small and closed. No
/// meeting dimension (ADR-0036 §11) — *which* meeting is answered by the log
/// record, not by a label.
///
/// Note `UNHEALTHY` conflates a Redis-store failure with a `create_meeting`
/// failure (which now includes KEK generation). Separating them is a third
/// `RejectionReason` enum value and therefore a proto change, not a second
/// counter bolted on here.
pub fn record_meeting_assignment(status: &str, rejection_reason: Option<&str>) {
    counter!("mc_meeting_assignments_total",
        "status" => status.to_string(),
        "rejection_reason" => rejection_reason.unwrap_or("none").to_string()
    )
    .increment(1);
}

pub fn record_join_identity_key_presence(presence: &str) {
    counter!("mc_join_identity_key_presence_total",
        "presence" => presence.to_string()
    )
    .increment(1);
}

// ============================================================================
// gRPC Auth Layer 2 Metrics (ADR-0003)
// ============================================================================

/// Record a caller service_type rejection by Layer 2 routing.
///
/// Metric: `mc_caller_type_rejected_total`
/// Labels: `grpc_service`, `expected_type`, `actual_type`
///
/// Cardinality: bounded — `actual_type` is clamped at the emit site
/// (`common::service_type::service_type_metric_label`) to the 3 recognized
/// service-type identities plus `unknown` (claim absent) and `other`
/// (present-but-unrecognized), so the label domain is 5, independent of the
/// peer-controlled claim. Callers MUST pass an already-clamped `actual_type`
/// (the interceptor does); this wrapper does not re-clamp.
///
/// ALERT: Any non-zero value indicates a bug or misconfiguration — a service
/// is presenting a valid token but calling the wrong gRPC endpoint.
pub fn record_caller_type_rejected(grpc_service: &str, expected_type: &str, actual_type: &str) {
    counter!("mc_caller_type_rejected_total",
        "grpc_service" => grpc_service.to_string(),
        "expected_type" => expected_type.to_string(),
        "actual_type" => actual_type.to_string()
    )
    .increment(1);
}

// ============================================================================
// Zero-initialization of discrete-event counters (counter-visibility fix)
//
// A `metrics`-crate counter series is created lazily — it first appears in
// `/metrics` at the instant of its first increment, already at that value, so
// no `0` sample precedes it and `increase()` reads 0 forever for a single
// low-volume event (the ADR-0036 story-1 Join Flow defect). Empirically proven
// against metrics-exporter-prometheus 0.16.2: resolving a `counter!` handle —
// even `.increment(0)` — DOES render a scrapeable `…_total 0` line, so touching
// every enumerable label combination here at startup gives each series a
// present-at-zero point and makes the first real event a visible 0→1 edge.
//
// Enumeration derives from a wildcard-free source so a new label value cannot
// silently escape zero-init (which would reintroduce this very defect):
//   - media outcome enums carry `ALL`; iterate it.
//   - the fieldless domain enums (`ActorType`/`LeaveReason`/`DisconnectCause`)
//     and the proto `SlotState` are enumerated IN-DOMAIN by a `const VARIANTS`
//     array here, with a co-located wildcard-free index-map `slot_*` witness so
//     a new variant fails to compile IN THIS FILE. Labels always defer to the
//     enum's own `label()`/`as_str()`/`slot_state_label` — never restated here.
//   - genuinely enum-less string vocabularies are `const [&str]` lists here,
//     each proven closed at its emit site (see per-list notes).
// Counters whose label domain is unbounded/runtime-discovered, or that have no
// emit site, are catalog-marked `Zero-init: exempt` and are NOT touched here.
// ============================================================================

use crate::actors::messages::{DisconnectCause, LeaveReason};
use crate::actors::metrics::ActorType as McActorType;

/// `mc_actor_panics_total{actor_type}` / `mc_messages_dropped_total{actor_type}`
/// domain. VARIANTS holds the enum values; the label defers to `as_str()`.
const ACTOR_TYPES: &[McActorType] = &[
    McActorType::Controller,
    McActorType::Meeting,
    McActorType::Participant,
];

/// Wildcard-free witness: this exhaustive match is the SOLE drift control for
/// `ACTOR_TYPES`. Do NOT add a `_ =>` arm and do NOT move it behind
/// `#[cfg(test)]`. Discharging this compile error on a new variant ALSO requires
/// adding the variant to `ACTOR_TYPES` above. (Deliberate in-domain divergence
/// from the `PolicyApplyOutcome::ALL` house doctrine, for ownership-containment;
/// hoist-to-`ALL` tracked in docs/TODO.md.)
const fn slot_actor_type(v: McActorType) -> usize {
    match v {
        McActorType::Controller => 0,
        McActorType::Meeting => 1,
        McActorType::Participant => 2,
    }
}

/// `mc_media_slot_states_total{slot_state}` domain — every named wire
/// `SlotState` variant (label via the pub `slot_state_label`; `ZERO_REQUESTED`
/// is reserved, so absent). Proto enum, enumerated in-domain with a witness so
/// a regen adding a variant fails to compile here.
const SLOT_STATES: &[proto_gen::dark_tower::signaling::v1::SlotState] = {
    use proto_gen::dark_tower::signaling::v1::SlotState;
    &[
        SlotState::Unspecified,
        SlotState::Active,
        SlotState::WithheldByCongestion,
        SlotState::FewerSourcesThanSlots,
        SlotState::SourceUnreachable,
        SlotState::SwitchPending,
        SlotState::AvatarNoVideo,
        SlotState::Unavailable,
        SlotState::AvatarClientMuted,
        SlotState::AvatarServerMuted,
    ]
};

/// Sole drift control for `SLOT_STATES` — see `slot_actor_type`.
const fn slot_slot_state(v: proto_gen::dark_tower::signaling::v1::SlotState) -> usize {
    use proto_gen::dark_tower::signaling::v1::SlotState;
    match v {
        SlotState::Unspecified => 0,
        SlotState::Active => 1,
        SlotState::WithheldByCongestion => 2,
        SlotState::FewerSourcesThanSlots => 3,
        SlotState::SourceUnreachable => 4,
        SlotState::SwitchPending => 5,
        SlotState::AvatarNoVideo => 6,
        SlotState::Unavailable => 7,
        SlotState::AvatarClientMuted => 8,
        SlotState::AvatarServerMuted => 9,
    }
}

/// `mc_meeting_assignments_total{rejection_reason}` domain on the `rejected`
/// arm — all five wire `RejectionReason` variants (label via the pub(crate)
/// `rejection_reason_label`). Proto enum, enumerated in-domain with a witness so
/// a regen adding a variant fails to compile here. Closes the main.md §Planning
/// (proto enums) gap: `SlotState` shipped this witness, `RejectionReason` did not,
/// so `ASSIGNMENT_REJECTION_REASONS` had a silent proto-regen drift path.
const REJECTION_REASONS: &[proto_gen::dark_tower::internal::v1::RejectionReason] = {
    use proto_gen::dark_tower::internal::v1::RejectionReason;
    &[
        RejectionReason::AtCapacity,
        RejectionReason::Draining,
        RejectionReason::Unhealthy,
        RejectionReason::InvalidRequest,
        RejectionReason::Unspecified,
    ]
};

/// Sole drift control for `REJECTION_REASONS` — see `slot_actor_type`.
const fn slot_rejection_reason(v: proto_gen::dark_tower::internal::v1::RejectionReason) -> usize {
    use proto_gen::dark_tower::internal::v1::RejectionReason;
    match v {
        RejectionReason::AtCapacity => 0,
        RejectionReason::Draining => 1,
        RejectionReason::Unhealthy => 2,
        RejectionReason::InvalidRequest => 3,
        RejectionReason::Unspecified => 4,
    }
}

// Keep the drift-witnesses live (referenced in non-test const context). Each
// `slot_*` still type-checks its exhaustive match regardless, so a new variant
// is a compile error in this file; this reference only prevents a dead-code
// lint. No restated variant COUNT here (defers to the exhaustive match).
const _: () = {
    let _ = slot_actor_type(McActorType::Controller);
    let _ = slot_slot_state(proto_gen::dark_tower::signaling::v1::SlotState::Unspecified);
    let _ =
        slot_rejection_reason(proto_gen::dark_tower::internal::v1::RejectionReason::Unspecified);
    let _ = REJECTION_REASONS.len();
};

// ---- Enum-less string vocabularies (each proven closed at its emit site) ----
//
// These labels arrive at the recorder as `&str` classified by the caller; the
// arrays below are the SINGLE in-file home for each vocabulary (the in-module
// tests reference them, not their own literals). None of these values is ever
// forwarded from an external/request/DB/peer string — all emit sites pass a
// fixed literal or a wildcard-free enum mapping — so the domain is closed.

/// `status` on the `success`/`error`-shaped counters. Emit sites: fixed literals.
const STATUS_SUCCESS_ERROR: &[&str] = &["success", "error"];
/// `mc_register_meeting_total{status}`: the meeting is programmed.
pub const REGISTER_MEETING_SUCCESS: &str = "success";
/// `mc_register_meeting_total{status}`: a coordination failure.
pub const REGISTER_MEETING_ERROR: &str = "error";
/// `mc_register_meeting_total{status}`: answered by a different incarnation.
pub const REGISTER_MEETING_HANDLER_REPLACED: &str = "handler_replaced";
/// `mc_register_meeting_total{status}`: the whole vocabulary.
const REGISTER_MEETING_STATUSES: &[&str] = &[
    REGISTER_MEETING_SUCCESS,
    REGISTER_MEETING_ERROR,
    REGISTER_MEETING_HANDLER_REPLACED,
];
/// `status` on `mc_session_joins_total`. Emit sites: `connection.rs` literals.
const JOIN_STATUSES: &[&str] = &["success", "failure"];
/// `mc_webtransport_connections_total{status}`. Emit sites: `server.rs` literals.
const WEBTRANSPORT_STATUSES: &[&str] = &["accepted", "rejected", "error"];
/// `mc_gc_heartbeats_total{heartbeat_type}`. Emit sites: `gc_client.rs` literals.
const HEARTBEAT_TYPES: &[&str] = &["fast", "comprehensive"];
/// `mc_fenced_out_total{reason}`. Emit sites: `redis/client.rs` literals.
const FENCE_REASONS: &[&str] = &["stale_generation", "concurrent_write"];
/// `mc_token_refresh_failures_total{error_type}` — `common::token_manager`
/// `error_category()` wildcard-free range (bounded by `TokenError`).
const TOKEN_ERROR_CATEGORIES: &[&str] = &[
    "http",
    "auth_rejected",
    "invalid_response",
    "acquisition_failed",
    "configuration",
    "channel_closed",
];
/// `mc_session_join_failures_total{error_type}` — the join-path-reachable subset
/// of `McError::error_type_label()`. NOTE: this counter's presence at 0 for a
/// value is NOT evidence that failure mode is reachable on the join path; it is
/// the visibility ("0 jwt_validation failures") this fix exists to create. Emit
/// site: `connection.rs` via `e.error_type_label()`, a wildcard-free mapping.
pub const JOIN_FAILURE_ERROR_TYPES: &[&str] = &[
    "jwt_validation",
    "internal",
    "meeting_not_found",
    "mc_capacity_exceeded",
    "meeting_capacity_exceeded",
    "identity_key_invalid",
    "session_binding",
    "conflict",
    "teardown_in_progress",
    "draining",
    "header_version_unsupported",
    "publish_kind_invalid",
    "receive_capability_invalid",
    "publishes_and_receives_nothing",
    "reconnect_publish_set_mismatch",
];
/// `mc_jwt_validations_total{result, token_type, failure_reason}` — token types.
const JWT_TOKEN_TYPES: &[&str] = &["meeting", "guest", "service"];
/// JWT failure reasons (result="failure"). `classify_jwt_error` + call-site literals.
const JWT_FAILURE_REASONS: &[&str] = &[
    "signature_invalid",
    "expired",
    "missing_token",
    "scope_mismatch",
    "malformed",
];
/// `mc_mh_notifications_received_total{event_type}`. Emit: media_coordination.rs.
const MH_EVENT_TYPES: &[&str] = &["connected", "disconnected"];
/// `mc_participant_mh_status_total{state}` — proto `ConnectionState` via a total
/// match with an `unspecified` catch-all in the caller.
const MH_STATUS_STATES: &[&str] = &["connected", "disconnected", "failed", "unspecified"];
/// `mc_participant_mh_status_dropped_total{reason}`. Emit sites: the
/// `MH_STATUS_DROP_*` consts.
const MH_STATUS_DROP_REASONS: &[&str] = &[MH_STATUS_DROP_OVER_LIMIT, MH_STATUS_DROP_RATE_LIMITED];
/// `mc_join_display_name_resolved_total{outcome}`. Emit sites: two literals.
const DISPLAY_NAME_OUTCOMES: &[&str] = &["present", "fallback"];
/// `mc_join_identity_key_presence_total{presence}`. Emit sites: two literals.
const IDENTITY_KEY_PRESENCES: &[&str] = &["present", "absent"];
/// `mc_meeting_assignments_total` rejection reasons on the `rejected` arm —
/// the proto `RejectionReason` label range (mirrors GC). `success` pairs with
/// `none`. Emit site: `grpc/mc_service.rs` via a wildcard-free mapping.
const ASSIGNMENT_REJECTION_REASONS: &[&str] = &[
    "at_capacity",
    "draining",
    "unhealthy",
    "invalid_request",
    "unspecified",
];
/// `mc_participant_outbound_messages_dropped_total{payload_kind}` — the bound
/// is stated in the "Participant outbound delivery" section header. Emit sites
/// pass `&'static str` constants, never a runtime value.
///
/// Built FROM those constants, never restated as literals: a literal list is
/// how `participant_update_muted` (story 2 task 12) went un-zero-initialised
/// until story 2 task 16. A new `payload_kind` const must be added here.
const OUTBOUND_PAYLOAD_KINDS: &[&str] = &[
    crate::actors::participant::OUTBOUND_PAYLOAD_SIGNALING_RAW,
    crate::webtransport::handler::PAYLOAD_KIND_PARTICIPANT_UPDATE_JOINED,
    crate::webtransport::handler::PAYLOAD_KIND_PARTICIPANT_UPDATE_LEFT,
    crate::webtransport::handler::PAYLOAD_KIND_PARTICIPANT_UPDATE_MUTED,
    crate::actors::participant::OUTBOUND_PAYLOAD_MEETING_KEK_UPDATE,
    crate::actors::participant::OUTBOUND_PAYLOAD_MEDIA_HANDLER_SET,
];
/// `mc_caller_type_rejected_total{grpc_service, expected_type, actual_type}` —
/// the Layer-2 (ADR-0003) rejection combinations. `grpc_service`/`expected_type`
/// are fixed literals chosen by the gRPC path at the `grpc/auth_interceptor.rs`
/// emit site. `actual_type` is the peer JWT's `service_type` claim CLAMPED to the
/// recognized vocabulary by `common::service_type::service_type_metric_label`
/// before it becomes a label: a recognized-but-wrong identity is preserved (real
/// service-confusion), a present-but-unrecognized claim collapses to `other`, an
/// absent claim to `unknown` — so the domain is bounded regardless of the
/// peer-controlled value. Per path we stand up every recognized identity except
/// the expected one, plus the two clamp buckets, so the const, the catalog
/// `actual_type` list, and the emitted set agree.
const CALLER_TYPE_REJECTIONS: &[(&str, &str, &str)] = &[
    // MeetingControllerService path — expects `global-controller`.
    (
        "MeetingControllerService",
        "global-controller",
        "media-handler",
    ),
    (
        "MeetingControllerService",
        "global-controller",
        "meeting-controller",
    ),
    ("MeetingControllerService", "global-controller", "unknown"),
    ("MeetingControllerService", "global-controller", "other"),
    // MediaCoordinationService path — expects `media-handler`.
    (
        "MediaCoordinationService",
        "media-handler",
        "global-controller",
    ),
    (
        "MediaCoordinationService",
        "media-handler",
        "meeting-controller",
    ),
    ("MediaCoordinationService", "media-handler", "unknown"),
    ("MediaCoordinationService", "media-handler", "other"),
];

/// Record an internal-TLS event (ADR-0041 §7) from `common::tls`.
///
/// Metrics: `mc_tls_handshake_failures_total{side, reason}`,
/// `mc_tls_reloads_total{material, outcome}`,
/// `mc_tls_certificate_not_after_seconds`. Every label value comes from a
/// closed enum in `common::tls`.
pub fn record_tls_event(event: common::tls::TlsEvent) {
    use common::tls::{Material, TlsEvent};
    match event {
        TlsEvent::CertificateLoaded { not_after_unix } => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a Unix timestamp in seconds is far below f64's exact-integer range"
            )]
            gauge!("mc_tls_certificate_not_after_seconds").set(not_after_unix as f64);
            counter!("mc_tls_reloads_total", "material" => Material::Certificate.as_str(), "outcome" => "success")
                .increment(1);
        }
        TlsEvent::CaBundleLoaded { .. } => {
            counter!("mc_tls_reloads_total", "material" => Material::CaBundle.as_str(), "outcome" => "success")
                .increment(1);
        }
        TlsEvent::ReloadFailed { material } => {
            counter!("mc_tls_reloads_total", "material" => material.as_str(), "outcome" => "error")
                .increment(1);
        }
        TlsEvent::HandshakeFailed { side, reason } => {
            counter!("mc_tls_handshake_failures_total", "side" => side.as_str(), "reason" => reason.as_str())
                .increment(1);
        }
    }
}

/// `mc_tls_reloads_total{outcome}`. Emit site: `record_tls_event`, fixed literals.
const TLS_RELOAD_OUTCOMES: &[&str] = &["success", "error"];

/// Zero-initialize every enumerable discrete-event `*_total` counter so each
/// series is present at 0 from process start (see module section header).
///
/// INFALLIBLE: no `Result`, no panic path — it is called at boot and must never
/// be able to fail a service start. Uses `.increment(0)` at statement position
/// (registers via side effect; a scrapeable 0-series, proven empirically).
///
/// `dt-guard:zero-init-entrypoint` (counter-zero-init guard scans marked fns).
// dt-guard:zero-init-entrypoint
pub fn zero_initialize_counters() {
    for side in common::tls::Side::ALL {
        for reason in common::tls::HandshakeFailure::ALL {
            counter!("mc_tls_handshake_failures_total", "side" => side.as_str(), "reason" => reason.as_str())
                .increment(0);
        }
    }
    for material in common::tls::Material::ALL {
        for outcome in TLS_RELOAD_OUTCOMES {
            counter!("mc_tls_reloads_total", "material" => material.as_str(), "outcome" => *outcome)
                .increment(0);
        }
    }
    // --- media outcome enums (iterate `ALL`, key_custody=operator) ---
    for o in PolicyPushOutcome::ALL {
        counter!("mc_media_policy_pushes_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in SenderBindingOutcome::ALL {
        counter!("mc_media_sender_binding_responses_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in CapabilityOutcome::ALL {
        counter!("mc_media_receive_capability_declarations_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in DirectiveOutcome::ALL {
        counter!("mc_media_send_directives_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // The FULL kind x reason cross product, so `server_muted` reads "present and
    // flat" when no mute withdrew a directive (runbook Scenario 21).
    for l in KindLabels::served() {
        for r in WithdrawalReason::ALL {
            counter!("mc_media_send_directive_withdrawals_total", MEDIA_KIND_LABEL => l.media_kind.label(), CONTENT_KIND_LABEL => l.content_kind.label(), "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
    }
    for l in KindLabels::served() {
        for o in MuteOutcome::ALL {
            counter!("mc_media_mute_requests_total", "outcome" => o.label(), MEDIA_KIND_LABEL => l.media_kind.label(), CONTENT_KIND_LABEL => l.content_kind.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
    }
    // The FULL kind x action x outcome cross product, unreachable cells included (a
    // non-host never reaches `unknown_target`, and that cell staying at zero is
    // what the R-8 ordering test reads — absent would prove nothing).
    for l in KindLabels::served() {
        for a in ServerMuteAction::ALL {
            for o in ServerMuteOutcome::ALL {
                counter!("mc_media_server_mute_requests_total", "action" => a.label(), "outcome" => o.label(), MEDIA_KIND_LABEL => l.media_kind.label(), CONTENT_KIND_LABEL => l.content_kind.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
            }
        }
    }
    for o in UnmuteRequestOutcome::ALL {
        counter!("mc_media_unmute_requests_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for s in RefusalReplySurface::ALL {
        counter!("mc_media_refusal_replies_suppressed_total", "surface" => s.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for s in MuteSurface::ALL {
        for r in MuteRejection::ALL {
            counter!("mc_media_mute_requests_rejected_total", "surface" => s.label(), "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
    }
    for o in EndMeetingOutcome::ALL {
        counter!("mc_media_end_meeting_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // Reachable (reading, reason) pairs only.
    for reading in Reading::ALL {
        for reason in ReadingUnavailable::counted_for(reading) {
            counter!("mc_system_readings_unavailable_total", "reading" => reading.label(), "reason" => reason.label()).increment(0);
        }
    }
    for o in QuiesceOutcome::ALL {
        counter!("mc_media_push_quiesce_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    counter!("mc_media_teardown_fence_backstop_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR)
        .increment(0);
    // GC-coordination, no key_custody (see `record_gc_notify_meeting_ended`).
    for o in NotifyMeetingEndedOutcome::ALL {
        counter!("mc_gc_notify_meeting_ended_total", "outcome" => o.label()).increment(0);
    }
    set_gc_notify_meeting_ended_pending(0, Duration::ZERO);
    counter!("mc_gc_meeting_ended_notifications_dropped_total").increment(0);
    for o in FloorAdoption::ALL {
        counter!("mc_media_policy_generation_adoptions_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in SlotViewEmission::ALL {
        counter!("mc_media_slot_view_emissions_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in ClientMuteFanoutOutcome::ALL {
        counter!("mc_media_client_mute_fanouts_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for l in KindLabels::served() {
        for s in SLOT_STATES {
            counter!("mc_media_slot_states_total", "slot_state" => slot_state_label(*s), MEDIA_KIND_LABEL => l.media_kind.label(), CONTENT_KIND_LABEL => l.content_kind.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
        counter!("mc_media_send_targets_total", MEDIA_KIND_LABEL => l.media_kind.label(), CONTENT_KIND_LABEL => l.content_kind.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // key_custody-only media counters (cardinality 1)
    counter!("mc_media_unreachable_senders_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR)
        .increment(0);
    counter!("mc_media_not_yet_connected_senders_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR)
        .increment(0);
    for r in EdgeMove::ALL {
        counter!("mc_media_edge_moves_total", "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for r in Unapplied::ALL {
        counter!("mc_mh_notifications_unapplied_total", "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in HeartbeatOutcome::ALL {
        counter!("mc_media_handler_heartbeats_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for r in HeartbeatAnomaly::ALL {
        counter!("mc_media_handler_heartbeat_anomalies_total", "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // Story 4 MC-B2 + MC-F: every removal trigger (planned_transfer since MC-F).
    for t in RemovalTrigger::ALL {
        counter!("mc_media_handler_declarations_total", TRIGGER_LABEL => t.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in SuspicionOutcome::ALL {
        counter!("mc_media_handler_suspicions_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for t in RemovalTrigger::ALL {
        for o in EndMeetingOutcome::REMOVAL {
            counter!("mc_media_handler_removal_releases_total", TRIGGER_LABEL => t.label(), "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
    }
    // Story 4 MC-C: the FULL trigger vocabulary (planned_transfer emitted
    // since MC-F) x every outcome, and the phase histogram.
    for t in RemovalTrigger::ALL {
        for o in MigrationOutcome::ALL {
            counter!("mc_media_handler_migrations_total", TRIGGER_LABEL => t.label(), "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
        }
        for p in MigrationPhase::ALL {
            // Registering the handle makes the series present (count 0).
            let _ = histogram!("mc_media_handler_migration_duration_seconds", TRIGGER_LABEL => t.label(), "phase" => p.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR);
        }
    }
    // Boot value of the recompute-and-set gauge (the health walk re-sets it).
    set_meetings_without_handlers(0);
    // Story 4 MC-E: the loss metric, disagreements, first declarations (every
    // trigger) and the handler census gauge, present at 0.
    for reported in [LOSS_REPORTED_BEFORE_DECLARATION, LOSS_NOT_REPORTED] {
        counter!("mc_media_handler_loss_clients_total", "reported" => reported, KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    // Registering the handle makes the series present (count 0).
    let _ = histogram!("mc_media_handler_loss_prior_report_ratio", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR);
    let _ = histogram!("mc_media_handler_loss_client_lead_seconds", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR);
    counter!("mc_media_handler_client_loss_disagreements_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    for t in RemovalTrigger::ALL {
        counter!("mc_media_handler_first_declarations_total", TRIGGER_LABEL => t.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    set_handlers_in_use(0);
    for r in crate::media_dial::HandlerSetPushReason::ALL {
        counter!("mc_media_handler_set_pushes_total", "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    counter!("mc_media_handler_connected_set_corrections_total", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    for o in SettleOutcome::ALL {
        counter!("mc_media_connect_settles_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for t in crate::media_admission::RotationTrigger::ALL {
        counter!("mc_meeting_kek_generated_total", "trigger" => t.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for o in crate::media_admission::KekPushOutcome::ALL {
        counter!("mc_meeting_kek_pushes_total", "outcome" => o.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }
    for r in crate::media_admission::KekRotationFailed::ALL {
        counter!("mc_meeting_kek_rotation_failures_total", "reason" => r.label(), KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR).increment(0);
    }

    // --- fieldless domain enums (VARIANTS + witness, label via method) ---
    for a in ACTOR_TYPES {
        counter!("mc_actor_panics_total", "actor_type" => a.as_str()).increment(0);
        counter!("mc_messages_dropped_total", "actor_type" => a.as_str()).increment(0);
    }
    for r in LeaveReason::ALL {
        counter!("mc_participant_leaves_total", "reason" => r.label()).increment(0);
    }
    for c in DisconnectCause::ALL {
        counter!("mc_participant_disconnects_total", "cause" => c.label()).increment(0);
    }
    for c in crate::actors::MeetingEndCause::COUNTED {
        counter!(
            "mc_meetings_ended_total",
            MEETING_END_CAUSE_LABEL => c.label(),
            MEETING_END_REASON_LABEL => c.reason_label()
        )
        .increment(0);
    }

    // --- enum-less string vocabularies ---
    for s in STATUS_SUCCESS_ERROR {
        counter!("mc_token_refresh_total", "status" => *s).increment(0);
    }
    for s in REGISTER_MEETING_STATUSES {
        counter!("mc_register_meeting_total", "status" => *s).increment(0);
    }
    for s in JOIN_STATUSES {
        counter!("mc_session_joins_total", "status" => *s).increment(0);
    }
    for s in WEBTRANSPORT_STATUSES {
        counter!("mc_webtransport_connections_total", "status" => *s).increment(0);
    }
    for st in STATUS_SUCCESS_ERROR {
        for ht in HEARTBEAT_TYPES {
            counter!("mc_gc_heartbeats_total", "status" => *st, "heartbeat_type" => *ht)
                .increment(0);
        }
    }
    for r in FENCE_REASONS {
        counter!("mc_fenced_out_total", "reason" => *r).increment(0);
    }
    for e in TOKEN_ERROR_CATEGORIES {
        counter!("mc_token_refresh_failures_total", "error_type" => *e).increment(0);
    }
    for e in JOIN_FAILURE_ERROR_TYPES {
        counter!("mc_session_join_failures_total", "error_type" => *e).increment(0);
    }
    // JWT: success × token_type × failure_reason="none"; failure × token_type × reasons
    for tt in JWT_TOKEN_TYPES {
        counter!("mc_jwt_validations_total", "result" => "success", "token_type" => *tt, "failure_reason" => "none").increment(0);
        for fr in JWT_FAILURE_REASONS {
            counter!("mc_jwt_validations_total", "result" => "failure", "token_type" => *tt, "failure_reason" => *fr).increment(0);
        }
    }
    for e in MH_EVENT_TYPES {
        counter!("mc_mh_notifications_received_total", "event_type" => *e).increment(0);
    }
    for s in MH_STATUS_STATES {
        counter!("mc_participant_mh_status_total", "state" => *s).increment(0);
    }
    for r in MH_STATUS_DROP_REASONS {
        counter!("mc_participant_mh_status_dropped_total", "reason" => *r).increment(0);
    }
    for o in DISPLAY_NAME_OUTCOMES {
        counter!("mc_join_display_name_resolved_total", "outcome" => *o).increment(0);
    }
    for p in IDENTITY_KEY_PRESENCES {
        counter!("mc_join_identity_key_presence_total", "presence" => *p).increment(0);
    }
    // meeting assignments: success→none, rejected→each rejection reason
    counter!("mc_meeting_assignments_total", "status" => "success", "rejection_reason" => "none")
        .increment(0);
    for r in ASSIGNMENT_REJECTION_REASONS {
        counter!("mc_meeting_assignments_total", "status" => "rejected", "rejection_reason" => *r)
            .increment(0);
    }
    for k in OUTBOUND_PAYLOAD_KINDS {
        counter!("mc_participant_outbound_messages_dropped_total", "payload_kind" => *k)
            .increment(0);
    }
    for (svc, expected, actual) in CALLER_TYPE_REJECTIONS {
        counter!("mc_caller_type_rejected_total", "grpc_service" => *svc, "expected_type" => *expected, "actual_type" => *actual).increment(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_kind::MediaKindLabel;
    use common::observability::testing::MetricAssertion;
    use common::token_manager::TokenRefreshEvent;

    /// Leg-1 completeness / touch-idiom proof.
    ///
    /// This is the ONLY place the story's core premise is proven rather than
    /// assumed: that the real `metrics-exporter-prometheus` exposition emits a
    /// registered-but-never-incremented counter at 0. It runs
    /// `zero_initialize_counters()` through the SAME builder config production
    /// installs (`configured_prometheus_builder`), so a future `idle_timeout`
    /// that would reap idle 0-series is reflected here. A red on the anchor is a
    /// recorder/scrape failure, NOT a present-at-0 violation.
    #[test]
    fn zero_init_renders_counters_present_at_zero() {
        let recorder = configured_prometheus_builder(
            HeartbeatTiming::from_timeout_ms(6_000),
            ReplacementTiming::from_config_ms(1_000, 30_000),
            Duration::from_millis(1_500),
        )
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
                .any(|l| l.starts_with("mc_session_joins_total{")),
            "ANCHOR ABSENT — render produced no mc_session_joins_total series: a \
             scrape/recorder failure (env-sanity), NOT a present-at-0 violation. \
             DO NOT satisfy this by deleting the check."
        );

        // Present-at-0, two-part per series: the line exists AND value is exactly 0.
        let present_at_zero = |prefix: &str| {
            let found = rendered.lines().find(|l| l.starts_with(prefix));
            // Loud on absence WITHOUT `panic!` (the crate denies clippy::panic
            // even in tests): a missing series is a scrape/recorder failure, not
            // a present-at-0 violation — the assert carries the same message.
            assert!(found.is_some(), "series absent from /metrics: {prefix}");
            let value = found.and_then(|l| l.rsplit(' ').next()).unwrap_or("");
            assert_eq!(value, "0", "present-at-0 violation (value != 0): {found:?}");
        };

        // Demo-symptom Join Flow counters that read 0/No-Data on the story-1 demo.
        present_at_zero(r#"mc_session_joins_total{status="success"}"#);
        // Every payload kind, so the next kind added without zero-init reds here.
        for kind in OUTBOUND_PAYLOAD_KINDS {
            present_at_zero(&format!(
                r#"mc_participant_outbound_messages_dropped_total{{payload_kind="{kind}"}}"#
            ));
        }
        present_at_zero(
            r#"mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_muted"}"#,
        );
        present_at_zero(r#"mc_session_joins_total{status="failure"}"#);
        present_at_zero(r#"mc_webtransport_connections_total{status="rejected"}"#);
        present_at_zero(r#"mc_actor_panics_total{actor_type="controller"}"#);
        present_at_zero(r#"mc_session_join_failures_total{error_type="jwt_validation"}"#);
        // Every counted meeting end (cause, reason) pair, from the enum; and
        // NO shutdown series (a shutdown is not a meeting end).
        for cause in crate::actors::MeetingEndCause::COUNTED {
            present_at_zero(&format!(
                r#"mc_meetings_ended_total{{cause="{}",reason="{}"}}"#,
                cause.label(),
                cause.reason_label()
            ));
        }
        assert!(
            !rendered
                .lines()
                .any(|l| l.starts_with(r#"mc_meetings_ended_total{cause="shutdown""#)),
            "mc_meetings_ended_total must not render a shutdown series"
        );
        // Media enum-ALL counter (exposition preserves emission label order:
        // outcome then key_custody).
        present_at_zero(
            r#"mc_media_send_directives_total{outcome="emitted",key_custody="operator"}"#,
        );
        // Every per-kind family is zero-initialised for BOTH kinds, so `rate()`
        // has a series before the first event (story 3 OBS-A).
        for kind in MediaKindLabel::ALL {
            let k = kind.label();
            present_at_zero(&format!(
                r#"mc_media_send_targets_total{{media_kind="{k}",content_kind="main",key_custody="operator"}}"#
            ));
            present_at_zero(&format!(
                r#"mc_media_slot_states_total{{slot_state="active",media_kind="{k}",content_kind="main",key_custody="operator"}}"#
            ));
            present_at_zero(&format!(
                r#"mc_media_mute_requests_total{{outcome="applied",media_kind="{k}",content_kind="main",key_custody="operator"}}"#
            ));
            present_at_zero(&format!(
                r#"mc_media_server_mute_requests_total{{action="mute",outcome="unknown_target",media_kind="{k}",content_kind="main",key_custody="operator"}}"#
            ));
            for r in WithdrawalReason::ALL {
                present_at_zero(&format!(
                    r#"mc_media_send_directive_withdrawals_total{{media_kind="{k}",content_kind="main",reason="{}",key_custody="operator"}}"#,
                    r.label()
                ));
            }
        }
        // Story 3 MC-A join refusals and capability outcomes.
        for e in [
            "header_version_unsupported",
            "publish_kind_invalid",
            "receive_capability_invalid",
            "publishes_and_receives_nothing",
            "reconnect_publish_set_mismatch",
        ] {
            present_at_zero(&format!(
                r#"mc_session_join_failures_total{{error_type="{e}"}}"#
            ));
        }
        for o in [
            CapabilityOutcome::MediaKindUnsupported,
            CapabilityOutcome::WouldPublishAndReceiveNothing,
        ] {
            present_at_zero(&format!(
                r#"mc_media_receive_capability_declarations_total{{outcome="{}",key_custody="operator"}}"#,
                o.label()
            ));
        }
        assert!(
            !rendered.contains("slot_count_over_cap"),
            "the retired slot_count_over_cap outcome must not be zero-initialised"
        );

        // Story 4 MC-B1 (ADR-0039 §1/§6): every new heartbeat series, and the
        // new values on existing ones, present at 0 for EVERY label value.
        for o in HeartbeatOutcome::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_heartbeats_total{{outcome="{}",key_custody="operator"}}"#,
                o.label()
            ));
        }
        for r in HeartbeatAnomaly::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_heartbeat_anomalies_total{{reason="{}",key_custody="operator"}}"#,
                r.label()
            ));
        }
        present_at_zero(
            r#"mc_media_handler_connected_set_corrections_total{key_custody="operator"}"#,
        );
        // Story 4 MC-B2: detection series (planned_transfer since MC-F).
        for t in RemovalTrigger::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_declarations_total{{trigger="{}",key_custody="operator"}}"#,
                t.label()
            ));
        }
        for o in SuspicionOutcome::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_suspicions_total{{outcome="{}",key_custody="operator"}}"#,
                o.label()
            ));
        }
        present_at_zero(r#"mc_media_meetings_without_handlers{key_custody="operator"}"#);
        // Story 4 MC-E: every new series and label cell.
        for reported in [LOSS_REPORTED_BEFORE_DECLARATION, LOSS_NOT_REPORTED] {
            present_at_zero(&format!(
                r#"mc_media_handler_loss_clients_total{{reported="{reported}",key_custody="operator"}}"#
            ));
        }
        present_at_zero(
            r#"mc_media_handler_loss_prior_report_ratio_count{key_custody="operator"}"#,
        );
        present_at_zero(
            r#"mc_media_handler_loss_client_lead_seconds_count{key_custody="operator"}"#,
        );
        present_at_zero(
            r#"mc_media_handler_client_loss_disagreements_total{key_custody="operator"}"#,
        );
        for t in RemovalTrigger::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_first_declarations_total{{trigger="{}",key_custody="operator"}}"#,
                t.label()
            ));
        }
        present_at_zero(r#"mc_media_handlers_in_use{key_custody="operator"}"#);
        for t in RemovalTrigger::ALL {
            for o in EndMeetingOutcome::REMOVAL {
                present_at_zero(&format!(
                    r#"mc_media_handler_removal_releases_total{{trigger="{}",outcome="{}",key_custody="operator"}}"#,
                    t.label(),
                    o.label()
                ));
            }
        }
        // Story 4 MC-F: planned_transfer is now zero-initialised on both
        // (flipped from MC-B2's "absent until MC-F" assertion).
        for series in [
            "mc_media_handler_declarations_total",
            "mc_media_handler_removal_releases_total",
        ] {
            assert!(
                rendered
                    .lines()
                    .any(|l| l.starts_with(series) && l.contains(r#"trigger="planned_transfer""#)),
                "{series}: planned_transfer is zero-initialised (story 4 MC-F)"
            );
        }
        // Story 4 MC-C: the FULL trigger vocabulary x every outcome, and the
        // phase histogram for every trigger x phase.
        for t in RemovalTrigger::ALL {
            for o in MigrationOutcome::ALL {
                present_at_zero(&format!(
                    r#"mc_media_handler_migrations_total{{trigger="{}",outcome="{}",key_custody="operator"}}"#,
                    t.label(),
                    o.label()
                ));
            }
            for p in MigrationPhase::ALL {
                present_at_zero(&format!(
                    r#"mc_media_handler_migration_duration_seconds_count{{trigger="{}",phase="{}",key_custody="operator"}}"#,
                    t.label(),
                    p.label()
                ));
            }
        }
        // Story 4 MC-D (ADR-0039 §5): every push reason, and the new status
        // drop reason.
        for r in crate::media_dial::HandlerSetPushReason::ALL {
            present_at_zero(&format!(
                r#"mc_media_handler_set_pushes_total{{reason="{}",key_custody="operator"}}"#,
                r.label()
            ));
        }
        for r in MH_STATUS_DROP_REASONS {
            present_at_zero(&format!(
                r#"mc_participant_mh_status_dropped_total{{reason="{r}"}}"#
            ));
        }
        for s in REGISTER_MEETING_STATUSES {
            present_at_zero(&format!(r#"mc_register_meeting_total{{status="{s}"}}"#));
        }
        present_at_zero(
            r#"mc_mh_notifications_unapplied_total{reason="connection_id_missing",key_custody="operator"}"#,
        );
        present_at_zero(
            r#"mc_media_sender_binding_responses_total{outcome="refused",key_custody="operator"}"#,
        );
        // Retired in MC-B1: never emitted again.
        for retired in [
            "mc_media_generation_divergence",
            "mc_mh_notifications_without_connection_id_total",
            "handler_id_mismatch",
        ] {
            assert!(
                !rendered.contains(retired),
                "retired series/value rendered: {retired}"
            );
        }

        // Series-count ceiling (security): a future enum variant can't silently
        // multiply the cross-product unnoticed. Count zero-init'd `_total` lines.
        let total_series = rendered
            .lines()
            .filter(|l| l.contains("_total{") || l.contains("_total "))
            .count();
        assert!(
            (60..=440).contains(&total_series),
            "zero-init series count {total_series} outside expected band 60..=440 — a \
             vocabulary grew/shrank; update the band deliberately"
        );
    }

    /// Assert a registered-at-0 counter survives to `render()` through the SHARED
    /// prod builder (`configured_prometheus_builder`) — i.e. present-at-0 holds
    /// under the exact prod config.
    ///
    /// HONEST SCOPE (OBS-F3): this does NOT pin `idle_timeout`-absence. `render()`
    /// runs synchronously at t≈0, so a realistically-configured `idle_timeout`
    /// (minutes) would not reap before the render — the test would still pass. It
    /// is effectively the present-at-0 render assertion under a second name, kept
    /// as a focused single-counter check. idle_timeout-absence is a CONFIG-REVIEW
    /// checkpoint, not a test-enforced invariant, and neither this test nor the
    /// Layer-7 env-test reliably backstops it (the builder exposes no readback).
    #[test]
    fn production_builder_has_no_idle_timeout() {
        let recorder = configured_prometheus_builder(
            HeartbeatTiming::from_timeout_ms(6_000),
            ReplacementTiming::from_config_ms(1_000, 30_000),
            Duration::from_millis(1_500),
        )
        .expect("prometheus builder config")
        .build_recorder();
        let handle = recorder.handle();
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            counter!("mc_meeting_kek_generated_total", "trigger" => "meeting_created", KEY_CUSTODY_LABEL => KEY_CUSTODY_OPERATOR)
                .increment(0);
        }
        assert!(
            handle.render().contains("mc_meeting_kek_generated_total{"),
            "a registered-at-0 counter did NOT render through configured_prometheus_builder() \
             — present-at-0 broke under the prod exporter config (a recorder/scrape/config \
             regression). NOTE: this does not by itself prove an idle_timeout was added (a \
             minutes-scale one would not reap before this synchronous render); idle_timeout \
             remains a config-review checkpoint."
        );
    }

    /// TEST-F1 drift control for `JOIN_FAILURE_ERROR_TYPES`.
    ///
    /// The zero-init set for `mc_session_join_failures_total{error_type}` is the
    /// join-path-reachable SUBSET of `McError::error_type_label()` (a full-enum
    /// zero-init would manufacture permanently-0 series for failure modes the join
    /// path cannot reach — see the const's doc). A hand-listed subset with no
    /// compiler tie to the enum is exactly how this devloop's defect returns for
    /// one combo: a NEW join-reachable variant, or a RENAMED label, silently never
    /// gets zero-init'd. This test ties the subset back to the enum:
    ///
    ///  * `join_reachable` is a **wildcard-free exhaustive** match — a new
    ///    `McError` variant fails to COMPILE here, forcing the author to classify
    ///    it in/out of the join set. Discharging that compile error also requires
    ///    updating `JOIN_FAILURE_ERROR_TYPES` (the assertion below reds otherwise).
    ///  * labels are read from `error_type_label()` (the single source), so a
    ///    renamed label flows through and a stale const is caught.
    ///
    /// RESIDUAL — the `all` array is hand-maintained, and exhaustiveness does
    /// NOT cover it: the compiler forces a new variant to be CLASSIFIED in
    /// `join_reachable`, not LISTED in `all`, and a variant absent from `all`
    /// enters neither side of the assertion, so it passes silently. (That is how
    /// `MeetingTeardownInProgress` went un-zero-initialised.) The mitigation is
    /// `MCERROR_VARIANT_COUNT`, pinned beside the match: the author discharging
    /// the compile error sees it, and `all.len()` must equal it. It narrows the
    /// gap to "bumped the count without listing the variant", which the length
    /// assertion catches; a variant listed twice is caught by the
    /// distinct-discriminant check. What remains is an author who adds the
    /// match arm and neither bumps nor lists — the count then reds.
    #[test]
    fn join_failure_error_types_tracks_mcerror_enum() {
        use crate::errors::{McError, SessionBindingError};
        use std::collections::BTreeSet;

        let all: &[McError] = &[
            McError::Redis(String::new()),
            McError::Grpc(String::new()),
            McError::NotRegistered,
            McError::Config(String::new()),
            McError::InvalidArgument(String::new()),
            McError::SessionBinding(SessionBindingError::InvalidToken),
            McError::MeetingNotFound(String::new()),
            McError::ParticipantNotFound(String::new()),
            McError::MeetingCapacityExceeded(String::new()),
            McError::McCapacityExceeded(crate::errors::CapacityRefusal {
                limit: crate::errors::CapacityLimit::Meetings,
                live: 0,
                max: 0,
            }),
            McError::Draining,
            McError::Migrating {
                new_mc_endpoint: String::new(),
            },
            McError::FencedOut(String::new()),
            McError::Conflict(String::new()),
            McError::MeetingTeardownInProgress,
            McError::JwtValidation(String::new()),
            McError::PermissionDenied(String::new()),
            McError::Internal(String::new()),
            McError::TokenAcquisition(String::new()),
            McError::TokenAcquisitionTimeout,
            McError::IdentityKeyInvalid,
            McError::HeaderVersionUnsupported,
            McError::PublishKindInvalid,
            McError::ReceiveCapabilityInvalid(crate::media_signaling::CapabilityOutcome::ALL[0]),
            McError::PublishesAndReceivesNothing,
            McError::ReconnectPublishSetMismatch,
            McError::MediaPolicyDivergence {
                outcome: PolicyPushOutcome::ALL[0],
                applied_generation: 0,
            },
            McError::HandlerReplaced,
        ];

        // WILDCARD-FREE: adding an `McError` variant breaks compilation here until
        // it is classified. Do NOT add a `_ =>` arm — that reopens the drift gap.
        // When you classify a new variant here, ALSO list it in `all` above and
        // bump this count; `all` is otherwise invisible to the assertion below.
        const MCERROR_VARIANT_COUNT: usize = 28;
        assert_eq!(
            all.len(),
            MCERROR_VARIANT_COUNT,
            "every McError variant must be listed in `all` (one instance each)"
        );
        let distinct: std::collections::HashSet<_> =
            all.iter().map(std::mem::discriminant).collect();
        assert_eq!(
            distinct.len(),
            all.len(),
            "a variant is listed twice in `all`"
        );
        fn join_reachable(e: &McError) -> bool {
            match e {
                McError::JwtValidation(_)
                | McError::Internal(_)
                | McError::MeetingNotFound(_)
                | McError::McCapacityExceeded(_)
                | McError::MeetingCapacityExceeded(_)
                | McError::IdentityKeyInvalid
                | McError::HeaderVersionUnsupported
                | McError::PublishKindInvalid
                | McError::ReceiveCapabilityInvalid(_)
                | McError::PublishesAndReceivesNothing
                | McError::ReconnectPublishSetMismatch
                | McError::SessionBinding(_)
                | McError::Conflict(_)
                | McError::MeetingTeardownInProgress
                | McError::Draining => true,
                McError::Redis(_)
                | McError::Grpc(_)
                | McError::NotRegistered
                | McError::Config(_)
                | McError::InvalidArgument(_)
                | McError::ParticipantNotFound(_)
                | McError::Migrating { .. }
                | McError::FencedOut(_)
                | McError::PermissionDenied(_)
                | McError::TokenAcquisition(_)
                | McError::TokenAcquisitionTimeout
                | McError::MediaPolicyDivergence { .. }
                | McError::HandlerReplaced => false,
            }
        }

        let reachable: BTreeSet<&str> = all
            .iter()
            .filter(|e| join_reachable(e))
            .map(McError::error_type_label)
            .collect();
        let declared: BTreeSet<&str> = JOIN_FAILURE_ERROR_TYPES.iter().copied().collect();
        assert_eq!(
            reachable,
            declared,
            "JOIN_FAILURE_ERROR_TYPES drifted from the McError join-reachable set — \
             missing (in enum, not const): {:?}; extra (in const, not enum): {:?}. \
             A drifted value is never zero-init'd → the counter-visibility defect returns \
             for that error_type.",
            reachable.difference(&declared).collect::<Vec<_>>(),
            declared.difference(&reachable).collect::<Vec<_>>(),
        );
    }

    /// TEST-F1 (RejectionReason) drift control for `ASSIGNMENT_REJECTION_REASONS`.
    ///
    /// The zero-init set for `mc_meeting_assignments_total{rejection_reason}` mirrors
    /// the proto `RejectionReason` enum, but the hand-listed string const has no
    /// compiler tie to it. `rejection_reason_label` (grpc/mc_service.rs) is
    /// WILDCARD-FREE, so a proto regen adding a variant reds that mapping → a dev
    /// adds an arm → a new `rejection_reason` series is emitted → but the string
    /// const stays stale → that combo is never zero-init'd (`increase()` reads 0
    /// forever for it), this devloop's exact defect. `slot_rejection_reason` (above,
    /// non-test) makes a new proto variant a COMPILE error in this file; this test
    /// asserts the enum-derived label set equals the const, catching a stale const
    /// or a renamed label. Closes the main.md §Planning proto-enum witness gap
    /// (`SlotState` shipped this, `RejectionReason` had not).
    #[test]
    fn assignment_rejection_reasons_track_the_rejectionreason_enum() {
        use crate::grpc::mc_service::rejection_reason_label;
        use std::collections::BTreeSet;

        let from_enum: BTreeSet<&str> = REJECTION_REASONS
            .iter()
            .map(|r| rejection_reason_label(*r))
            .collect();
        let declared: BTreeSet<&str> = ASSIGNMENT_REJECTION_REASONS.iter().copied().collect();
        assert_eq!(
            from_enum, declared,
            "ASSIGNMENT_REJECTION_REASONS drifted from RejectionReason::rejection_reason_label — \
             missing (in enum, not const): {:?}; extra (in const, not enum): {:?}. A drifted value \
             is never zero-init'd → the counter-visibility defect returns for that rejection_reason.",
            from_enum.difference(&declared).collect::<Vec<_>>(),
            declared.difference(&from_enum).collect::<Vec<_>>(),
        );
    }

    /// TEST-F1 leg-1 comparison primitive + its does-it-fire proof.
    ///
    /// GUARD 1's designed leg-1 (symmetric catalog-label-VALUES ↔ emitted-VALUES)
    /// is NOT wired end-to-end in this pass: several catalog entries document label
    /// values non-exhaustively (`mc_session_join_failures_total` uses "e.g."), so a
    /// value-parsing comparison would false-positive until the catalog value lists
    /// are normalized (tracked in `docs/TODO.md`). This is the reusable symmetric
    /// checker that full leg-1 will call once the catalog is machine-readable; it
    /// ships tested-for-firing (the plan's does-it-fire requirement) so the
    /// primitive is trustworthy when wired. Reds in BOTH directions.
    fn diff_label_sets(
        expected: &std::collections::BTreeSet<String>,
        emitted: &std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        let missing: Vec<&String> = expected.difference(emitted).collect();
        let extra: Vec<&String> = emitted.difference(expected).collect();
        if missing.is_empty() && extra.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "label-set drift: missing-from-emitted {missing:?}, extra-in-emitted {extra:?}"
            ))
        }
    }

    #[test]
    fn diff_label_sets_fires_on_missing_and_extra() {
        use std::collections::BTreeSet;
        let expected: BTreeSet<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();

        // Equal → Ok.
        assert!(diff_label_sets(&expected, &expected).is_ok());

        // Emitted MISSING a combo the catalog has → Err (the defect direction:
        // a value never zero-init'd).
        let missing: BTreeSet<String> = ["a", "b"].iter().map(|s| s.to_string()).collect();
        assert!(
            diff_label_sets(&expected, &missing).is_err(),
            "checker must red when a catalog value is not emitted"
        );

        // Emitted has an EXTRA combo the catalog lacks → Err (catalog drift).
        let extra: BTreeSet<String> = ["a", "b", "c", "d"].iter().map(|s| s.to_string()).collect();
        assert!(
            diff_label_sets(&expected, &extra).is_err(),
            "checker must red when an emitted value is undocumented"
        );
    }

    // Note: The legacy `test_*` functions below execute the metric recording
    // functions without a recorder — the metrics crate records to a global
    // no-op recorder when none is installed, which is sufficient for coverage
    // testing. They are retained because they exercise constant-folded code
    // paths the per-failure-class tests don't reach (e.g.,
    // `test_cardinality_bounds`).
    //
    // The newer per-failure-class tests in this module use
    // `MetricAssertion::snapshot()` which binds its own per-thread test recorder
    // for the duration of the snapshot — see `common::observability::testing`
    // module docs for the isolation model. These tests live in
    // `#[test]` (not `#[tokio::test]`) blocks: the recorders bind to the test
    // thread and all wrapper calls happen synchronously on it, so no
    // `flavor = "current_thread"` discipline is needed for the metrics-module
    // tests specifically. Tests that drive metric emission through `tokio::spawn`
    // paths live in `crates/mc-service/tests/` and DO need the explicit pinning
    // (see those file headers).
    //
    // Per ADR-0002: These tests do not panic on missing recorder.

    /// The three live-count sinks: zero-init at construction, then exact
    /// deltas. Absolute values, gauges built after the recorder is bound.
    #[test]
    fn live_count_sinks_zero_init_then_move_by_delta() {
        use common::observability::live_gauge::LiveGauge;
        let snap = MetricAssertion::snapshot();
        let meetings = LiveGauge::new(Some(meetings_active_sink()));
        let participants = LiveGauge::new(Some(participants_active_sink()));
        let connections = LiveGauge::new(Some(connections_active_sink()));
        snap.gauge("mc_meetings_active").assert_value(0.0);
        snap.gauge("mc_participants_active").assert_value(0.0);
        snap.gauge("mc_connections_active").assert_value(0.0);

        let m: Vec<_> = (0..3).map(|_| meetings.slot()).collect();
        let p: Vec<_> = (0..5).map(|_| participants.slot()).collect();
        let c = connections.slot();
        snap.gauge("mc_meetings_active").assert_value(3.0);
        snap.gauge("mc_participants_active").assert_value(5.0);
        snap.gauge("mc_connections_active").assert_value(1.0);

        drop(m);
        drop(p);
        drop(c);
        snap.gauge("mc_meetings_active").assert_value(0.0);
        snap.gauge("mc_participants_active").assert_value(0.0);
        snap.gauge("mc_connections_active").assert_value(0.0);
    }

    #[test]
    fn admission_limits_are_published_as_configured() {
        let snap = MetricAssertion::snapshot();
        set_admission_limits(crate::actors::AdmissionLimits {
            max_meetings: 7,
            max_participants: 70,
        });
        snap.gauge("mc_meetings_limit").assert_value(7.0);
        snap.gauge("mc_participants_limit").assert_value(70.0);
    }

    #[test]
    fn test_set_actor_mailbox_depth() {
        // Test with all actor types
        set_actor_mailbox_depth("controller", 0);
        set_actor_mailbox_depth("meeting", 50);
        set_actor_mailbox_depth("connection", 100);
        set_actor_mailbox_depth("meeting", 500); // Warning threshold
        set_actor_mailbox_depth("connection", 200); // Critical threshold
    }

    #[test]
    fn test_record_redis_latency() {
        // Test with various Redis operations
        record_redis_latency("get", Duration::from_micros(500));
        record_redis_latency("set", Duration::from_micros(800));
        record_redis_latency("del", Duration::from_micros(300));
        record_redis_latency("incr", Duration::from_micros(400));
        record_redis_latency("hset", Duration::from_millis(1));
        record_redis_latency("eval", Duration::from_millis(2));
    }

    #[test]
    fn test_record_fenced_out() {
        // Test with various fencing reasons
        record_fenced_out("stale_generation");
        record_fenced_out("concurrent_write");
    }

    #[test]
    fn test_record_actor_panic() {
        // Test with all actor types
        record_actor_panic("controller");
        record_actor_panic("meeting");
        record_actor_panic("connection");
    }

    #[test]
    fn test_record_message_dropped() {
        // Test with all actor types
        record_message_dropped("controller");
        record_message_dropped("meeting");
        record_message_dropped("connection");
    }

    #[test]
    fn test_record_gc_heartbeat() {
        // Test with various statuses and types
        record_gc_heartbeat("success", "fast");
        record_gc_heartbeat("success", "comprehensive");
        record_gc_heartbeat("error", "fast");
        record_gc_heartbeat("error", "comprehensive");
    }

    #[test]
    fn test_record_gc_heartbeat_latency() {
        // Test with various heartbeat types and durations
        record_gc_heartbeat_latency("fast", Duration::from_millis(5));
        record_gc_heartbeat_latency("comprehensive", Duration::from_millis(20));
        record_gc_heartbeat_latency("fast", Duration::from_millis(100)); // Slow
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
    fn test_record_register_meeting() {
        // Success path
        record_register_meeting("success", Duration::from_millis(20));

        // Error path
        record_register_meeting("error", Duration::from_millis(100));
    }

    #[test]
    fn test_record_webtransport_connection() {
        // Test all 3 bounded status values
        record_webtransport_connection("accepted");
        record_webtransport_connection("rejected");
        record_webtransport_connection("error");
    }

    #[test]
    fn test_record_jwt_validation() {
        // Test all bounded combinations (2 results x 3 token types x representative reasons)
        record_jwt_validation("success", "meeting", "none");
        record_jwt_validation("success", "guest", "none");
        record_jwt_validation("success", "service", "none");
        record_jwt_validation("failure", "meeting", "signature_invalid");
        record_jwt_validation("failure", "guest", "expired");
        record_jwt_validation("failure", "service", "scope_mismatch");
        record_jwt_validation("failure", "service", "malformed");
        record_jwt_validation("failure", "service", "missing_token");
    }

    #[test]
    fn test_record_session_join() {
        // Success path
        record_session_join("success", None, Duration::from_millis(200));

        // Failure paths with bounded error types from McError::error_type_label()
        record_session_join("failure", Some("jwt_validation"), Duration::from_millis(5));
        record_session_join("failure", Some("internal"), Duration::from_millis(10));
        record_session_join(
            "failure",
            Some("meeting_not_found"),
            Duration::from_millis(3),
        );
        record_session_join(
            "failure",
            Some("mc_capacity_exceeded"),
            Duration::from_millis(1),
        );
        record_session_join(
            "failure",
            Some("meeting_capacity_exceeded"),
            Duration::from_millis(8),
        );
    }

    #[test]
    fn test_record_mh_notification() {
        // Test all 2 bounded event values
        record_mh_notification("connected");
        record_mh_notification("disconnected");
    }

    #[test]
    fn test_record_caller_type_rejected() {
        // Test representative label combinations (ADR-0003 Layer 2)
        record_caller_type_rejected(
            "MeetingControllerService",
            "global-controller",
            "media-handler",
        );
        record_caller_type_rejected(
            "MediaCoordinationService",
            "media-handler",
            "global-controller",
        );
        record_caller_type_rejected("MeetingControllerService", "global-controller", "unknown");
        record_caller_type_rejected("MediaCoordinationService", "media-handler", "unknown");
    }

    #[test]
    fn test_cardinality_bounds() {
        // Verify actor_type labels are bounded
        let valid_actor_types = ["controller", "meeting", "participant"];
        for actor_type in &valid_actor_types {
            set_actor_mailbox_depth(actor_type, 10);
            record_actor_panic(actor_type);
            record_message_dropped(actor_type);
        }

        // Verify heartbeat type labels are bounded
        let valid_heartbeat_types = ["fast", "comprehensive"];
        for hb_type in &valid_heartbeat_types {
            record_gc_heartbeat("success", hb_type);
            record_gc_heartbeat_latency(hb_type, Duration::from_millis(10));
        }

        // Verify fencing reason labels are bounded
        let valid_reasons = ["stale_generation", "concurrent_write"];
        for reason in &valid_reasons {
            record_fenced_out(reason);
        }

        // Verify join flow labels are bounded
        let valid_connection_statuses = ["accepted", "rejected", "error"];
        for status in &valid_connection_statuses {
            record_webtransport_connection(status);
        }

        let valid_jwt_results = ["success", "failure"];
        let valid_token_types = ["meeting", "guest", "service"];
        let valid_failure_reasons = [
            "none",
            "signature_invalid",
            "expired",
            "missing_token",
            "scope_mismatch",
            "malformed",
        ];
        for result in &valid_jwt_results {
            for token_type in &valid_token_types {
                for reason in &valid_failure_reasons {
                    record_jwt_validation(result, token_type, reason);
                }
            }
        }

        let valid_join_statuses = ["success", "failure"];
        for status in &valid_join_statuses {
            record_session_join(status, None, Duration::from_millis(100));
        }

        // Verify MH coordination labels are bounded
        let valid_mh_events = ["connected", "disconnected"];
        for event in &valid_mh_events {
            record_mh_notification(event);
        }

        // Verify caller type rejection labels are bounded (ADR-0003)
        record_caller_type_rejected(
            "MeetingControllerService",
            "global-controller",
            "media-handler",
        );
        record_caller_type_rejected(
            "MediaCoordinationService",
            "media-handler",
            "global-controller",
        );
    }

    // ========================================================================
    // ADR-0032 Category B: pure-fn extraction matrix for `record_token_refresh_metrics`
    //
    // The `with_on_refresh` closure at `main.rs:147-155` now calls
    // `record_token_refresh_metrics(&event)` instead of inlining the
    // `success bool → status &str` mapping. This matrix covers the success path
    // plus every `error_category` variant emitted by `common::token_manager`
    // (`http`, `auth_rejected`, `invalid_response`, `acquisition_failed`,
    // `configuration`, `channel_closed`).
    //
    // Histogram-first ordering (drain-on-read) and per-failure-class
    // `assert_delta(0)` adjacency on sibling `error_type` labels per ADR-0032.
    // ========================================================================

    fn make_event(success: bool, error_category: Option<&'static str>) -> TokenRefreshEvent {
        TokenRefreshEvent {
            success,
            duration: Duration::from_millis(42),
            error_category,
        }
    }

    /// Both arms plus the full bounded `rejection_reason` vocabulary, so a
    /// refactor collapsing a reason into `unspecified` fails here. The label
    /// spellings are pinned deliberately: they mirror GC's
    /// `gc_mc_assignments_total` and the two series are meant to be joinable.
    #[test]
    fn record_meeting_assignment_covers_both_arms_and_every_rejection_reason() {
        let snap = MetricAssertion::snapshot();
        record_meeting_assignment("success", None);
        snap.counter("mc_meeting_assignments_total")
            .with_labels(&[("status", "success"), ("rejection_reason", "none")])
            .assert_delta(1);

        for reason in &[
            "at_capacity",
            "draining",
            "unhealthy",
            "invalid_request",
            "unspecified",
        ] {
            let snap = MetricAssertion::snapshot();
            record_meeting_assignment("rejected", Some(reason));
            snap.counter("mc_meeting_assignments_total")
                .with_labels(&[("status", "rejected"), ("rejection_reason", *reason)])
                .assert_delta(1);
            snap.counter("mc_meeting_assignments_total")
                .with_labels(&[("status", "success"), ("rejection_reason", "none")])
                .assert_delta(0);
        }
    }

    /// `mc_media_server_mute_requests_total`: every (kind, action, outcome)
    /// cell records under its own labels, and the other kind's cell does not
    /// move.
    #[test]
    fn record_server_mute_request_covers_every_kind_action_and_outcome() {
        for kind in MediaKindLabel::ALL {
            let other = if kind == MediaKindLabel::Audio {
                MediaKindLabel::Video
            } else {
                MediaKindLabel::Audio
            };
            for action in ServerMuteAction::ALL {
                for outcome in ServerMuteOutcome::ALL {
                    let snap = MetricAssertion::snapshot();
                    record_server_mute_request(kind.labels(), action, outcome);
                    snap.counter("mc_media_server_mute_requests_total")
                        .with_labels(&[
                            ("action", action.label()),
                            ("outcome", outcome.label()),
                            (MEDIA_KIND_LABEL, kind.label()),
                            (CONTENT_KIND_LABEL, "main"),
                            (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                        ])
                        .assert_delta(1);
                    snap.counter("mc_media_server_mute_requests_total")
                        .with_labels(&[
                            ("action", action.label()),
                            ("outcome", outcome.label()),
                            (MEDIA_KIND_LABEL, other.label()),
                        ])
                        .assert_delta(0);
                }
            }
        }
    }

    /// `mc_media_mute_requests_total`: per (kind, outcome).
    #[test]
    fn record_mute_request_covers_every_kind_and_outcome() {
        for kind in MediaKindLabel::ALL {
            for outcome in MuteOutcome::ALL {
                let snap = MetricAssertion::snapshot();
                record_mute_request(kind.labels(), outcome);
                snap.counter("mc_media_mute_requests_total")
                    .with_labels(&[
                        ("outcome", outcome.label()),
                        (MEDIA_KIND_LABEL, kind.label()),
                        (CONTENT_KIND_LABEL, "main"),
                        (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                    ])
                    .assert_delta(1);
            }
        }
    }

    /// `mc_media_slot_states_total` carries the slot's kind.
    #[test]
    fn record_slot_state_carries_the_kind() {
        use proto_gen::dark_tower::signaling::v1::SlotState;
        for kind in MediaKindLabel::ALL {
            let snap = MetricAssertion::snapshot();
            record_slot_state(kind.labels(), SlotState::Active);
            snap.counter("mc_media_slot_states_total")
                .with_labels(&[
                    ("slot_state", "active"),
                    (MEDIA_KIND_LABEL, kind.label()),
                    (CONTENT_KIND_LABEL, "main"),
                    (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                ])
                .assert_delta(1);
        }
    }

    /// `mc_media_send_targets_total` is per stream kind; zero is not recorded.
    #[test]
    fn record_send_targets_is_per_kind() {
        let snap = MetricAssertion::snapshot();
        record_send_targets(MediaKindLabel::Audio.labels(), 2);
        record_send_targets(MediaKindLabel::Video.labels(), 0);
        snap.counter("mc_media_send_targets_total")
            .with_labels(&[(MEDIA_KIND_LABEL, "audio")])
            .assert_delta(2);
        snap.counter("mc_media_send_targets_total")
            .with_labels(&[(MEDIA_KIND_LABEL, "video")])
            .assert_delta(0);
    }

    /// `mc_media_receive_slot_cap` is published per kind.
    #[test]
    fn set_receive_slot_cap_publishes_the_kind() {
        let snap = MetricAssertion::snapshot();
        set_receive_slot_cap(MediaKindLabel::Audio.labels(), 4);
        snap.gauge("mc_media_receive_slot_cap")
            .with_labels(&[
                (MEDIA_KIND_LABEL, "audio"),
                (CONTENT_KIND_LABEL, "main"),
                (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
            ])
            .assert_value(4.0);
    }

    /// `mc_media_unmute_requests_total`.
    #[test]
    fn record_unmute_request_covers_every_outcome() {
        for outcome in UnmuteRequestOutcome::ALL {
            let snap = MetricAssertion::snapshot();
            record_unmute_request(outcome);
            snap.counter("mc_media_unmute_requests_total")
                .with_labels(&[
                    ("outcome", outcome.label()),
                    (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                ])
                .assert_delta(1);
        }
    }

    /// `mc_media_mute_requests_rejected_total`: per (surface, reason), and
    /// kind-free -- no `media_kind` label on the cell.
    #[test]
    fn record_mute_request_rejected_covers_every_surface_and_reason() {
        for surface in MuteSurface::ALL {
            for reason in MuteRejection::ALL {
                let snap = MetricAssertion::snapshot();
                record_mute_request_rejected(surface, reason);
                snap.counter("mc_media_mute_requests_rejected_total")
                    .with_labels(&[
                        ("surface", surface.label()),
                        ("reason", reason.label()),
                        (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                    ])
                    .assert_delta(1);
            }
        }
    }

    /// `mc_media_refusal_replies_suppressed_total`.
    #[test]
    fn record_refusal_reply_suppressed_covers_every_surface() {
        for surface in RefusalReplySurface::ALL {
            let snap = MetricAssertion::snapshot();
            record_refusal_reply_suppressed(surface);
            snap.counter("mc_media_refusal_replies_suppressed_total")
                .with_labels(&[
                    ("surface", surface.label()),
                    (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                ])
                .assert_delta(1);
        }
    }

    /// `mc_media_server_muted_sources` is SET (a level), not incremented.
    #[test]
    fn set_server_muted_sources_publishes_the_level() {
        let snap = MetricAssertion::snapshot();
        set_server_muted_sources(MediaKindLabel::Audio.labels(), 3);
        set_server_muted_sources(MediaKindLabel::Video.labels(), 1);
        snap.gauge("mc_media_server_muted_sources")
            .with_labels(&[
                (MEDIA_KIND_LABEL, "audio"),
                (CONTENT_KIND_LABEL, "main"),
                (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
            ])
            .assert_value(3.0);
        snap.gauge("mc_media_server_muted_sources")
            .with_labels(&[(MEDIA_KIND_LABEL, "video")])
            .assert_value(1.0);
    }

    /// `mc_media_end_meeting_total`.
    #[test]
    fn record_end_meeting_covers_every_outcome() {
        for outcome in EndMeetingOutcome::ALL {
            let snap = MetricAssertion::snapshot();
            record_end_meeting(outcome);
            snap.counter("mc_media_end_meeting_total")
                .with_labels(&[
                    ("outcome", outcome.label()),
                    (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                ])
                .assert_delta(1);
        }
    }

    /// `mc_media_push_quiesce_total`.
    #[test]
    fn record_push_quiesce_covers_every_outcome() {
        for outcome in QuiesceOutcome::ALL {
            let snap = MetricAssertion::snapshot();
            record_push_quiesce(outcome);
            snap.counter("mc_media_push_quiesce_total")
                .with_labels(&[
                    ("outcome", outcome.label()),
                    (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                ])
                .assert_delta(1);
        }
    }

    /// `mc_media_client_mute_fanouts_total` — each outcome lands on its own
    /// cell and no other.
    #[test]
    fn record_client_mute_fanout_counts_each_outcome_on_its_own_cell() {
        for outcome in ClientMuteFanoutOutcome::ALL {
            let snap = MetricAssertion::snapshot();
            record_client_mute_fanout(outcome, 3);
            record_client_mute_fanout(outcome, 0);
            for other in ClientMuteFanoutOutcome::ALL {
                snap.counter("mc_media_client_mute_fanouts_total")
                    .with_labels(&[
                        ("outcome", other.label()),
                        (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                    ])
                    .assert_delta(if other == outcome { 3 } else { 0 });
            }
        }
    }

    /// `mc_media_teardown_fence_backstop_total`.
    #[test]
    fn record_teardown_fence_backstop_increments() {
        let snap = MetricAssertion::snapshot();
        record_teardown_fence_backstop();
        snap.counter("mc_media_teardown_fence_backstop_total")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_delta(1);
    }

    /// `mc_gc_notify_meeting_ended_total` — every outcome on its own cell, no
    /// `key_custody` (a GC-coordination metric, like its heartbeat sibling).
    #[test]
    fn record_gc_notify_meeting_ended_counts_each_outcome_on_its_own_cell() {
        for outcome in NotifyMeetingEndedOutcome::ALL {
            let snap = MetricAssertion::snapshot();
            record_gc_notify_meeting_ended(outcome);
            for other in NotifyMeetingEndedOutcome::ALL {
                snap.counter("mc_gc_notify_meeting_ended_total")
                    .with_labels(&[("outcome", other.label())])
                    .assert_delta(u64::from(other == outcome));
            }
        }
    }

    /// `mc_gc_meeting_ended_notifications_dropped_total`.
    #[test]
    fn record_gc_meeting_ended_notification_dropped_increments() {
        let snap = MetricAssertion::snapshot();
        record_gc_meeting_ended_notification_dropped();
        snap.counter("mc_gc_meeting_ended_notifications_dropped_total")
            .assert_delta(1);
    }

    #[test]
    fn record_token_refresh_metrics_success_emits_success_status_no_failure_counter() {
        let snap = MetricAssertion::snapshot();
        record_token_refresh_metrics(&make_event(true, None));

        // Histogram first (drain-on-read).
        snap.histogram("mc_token_refresh_duration_seconds")
            .assert_observation_count_at_least(1);
        snap.counter("mc_token_refresh_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mc_token_refresh_total")
            .with_labels(&[("status", "error")])
            .assert_delta(0);
        // No failure counter on success path — adjacency check across all
        // bounded error_type labels.
        for sibling in &[
            "http",
            "auth_rejected",
            "invalid_response",
            "acquisition_failed",
            "configuration",
            "channel_closed",
        ] {
            snap.counter("mc_token_refresh_failures_total")
                .with_labels(&[("error_type", *sibling)])
                .assert_delta(0);
        }
    }

    #[test]
    fn record_token_refresh_metrics_failure_matrix_per_error_category() {
        // One snapshot per error_category — each must isolate cleanly.
        for category in &[
            "http",
            "auth_rejected",
            "invalid_response",
            "acquisition_failed",
            "configuration",
            "channel_closed",
        ] {
            let snap = MetricAssertion::snapshot();
            record_token_refresh_metrics(&make_event(false, Some(category)));

            // Histogram first.
            snap.histogram("mc_token_refresh_duration_seconds")
                .assert_observation_count_at_least(1);

            snap.counter("mc_token_refresh_total")
                .with_labels(&[("status", "error")])
                .assert_delta(1);
            snap.counter("mc_token_refresh_total")
                .with_labels(&[("status", "success")])
                .assert_delta(0);

            // Named error_type counter delta=1, every sibling delta=0
            // (label-swap-bug catcher per ADR-0032 §Pattern #3).
            snap.counter("mc_token_refresh_failures_total")
                .with_labels(&[("error_type", *category)])
                .assert_delta(1);
            for sibling in &[
                "http",
                "auth_rejected",
                "invalid_response",
                "acquisition_failed",
                "configuration",
                "channel_closed",
            ] {
                if sibling == category {
                    continue;
                }
                snap.counter("mc_token_refresh_failures_total")
                    .with_labels(&[("error_type", *sibling)])
                    .assert_delta(0);
            }
        }
    }

    // ========================================================================
    // Per-cluster MetricAssertion tests — replaces the pre-ADR-0032 hand-rolled
    // `DebuggingRecorder::install()` block (which only proved the snapshot was
    // non-empty). These exercise the same wrappers but with per-failure-class
    // delta assertions, mirroring the MH Step 2 migration in
    // `crates/mh-service/src/observability/metrics.rs`.
    //
    // NOTE: These are wrapper-invocation tests (Cat C name-coverage tier).
    // The PRODUCTION-PATH coverage for these metrics lives in:
    //   - tests/webtransport_accept_loop_integration.rs (accept_loop, jwt, session_join)
    //   - tests/auth_layer_integration.rs (service-token jwt, caller_type_rejected)
    //   - tests/media_coordination_integration.rs (mh_notifications)
    //   - tests/register_meeting_integration.rs (register_meeting + duration)
    //   - tests/gc_integration.rs (gc_heartbeats + latency)
    //   - tests/actor_metrics_integration.rs (mailbox_depth, panics, dropped, gauges)
    //   - tests/redis_metrics_integration.rs (redis_latency, fenced_out)
    // The block here is the in-file mirror that exercises the metrics.rs
    // wrappers themselves end-to-end through MetricAssertion.
    // ========================================================================

    #[test]
    fn metrics_module_emits_join_flow_cluster() {
        let snap = MetricAssertion::snapshot();

        // Histogram first.
        record_session_join("success", None, Duration::from_millis(200));
        record_session_join("failure", Some("jwt_validation"), Duration::from_millis(5));
        snap.histogram("mc_session_join_duration_seconds")
            .with_labels(&[("status", "success")])
            .assert_observation_count_at_least(1);

        record_webtransport_connection("accepted");
        record_webtransport_connection("rejected");
        record_webtransport_connection("error");
        snap.counter("mc_webtransport_connections_total")
            .with_labels(&[("status", "accepted")])
            .assert_delta(1);
        snap.counter("mc_webtransport_connections_total")
            .with_labels(&[("status", "rejected")])
            .assert_delta(1);
        snap.counter("mc_webtransport_connections_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);

        record_jwt_validation("success", "meeting", "none");
        record_jwt_validation("failure", "meeting", "signature_invalid");
        snap.counter("mc_jwt_validations_total")
            .with_labels(&[("token_type", "meeting"), ("result", "success")])
            .assert_delta(1);
        snap.counter("mc_jwt_validations_total")
            .with_labels(&[
                ("token_type", "meeting"),
                ("result", "failure"),
                ("failure_reason", "signature_invalid"),
            ])
            .assert_delta(1);

        snap.counter("mc_session_joins_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mc_session_joins_total")
            .with_labels(&[("status", "failure")])
            .assert_delta(1);
        snap.counter("mc_session_join_failures_total")
            .with_labels(&[("error_type", "jwt_validation")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_actor_system_cluster() {
        let snap = MetricAssertion::snapshot();

        set_actor_mailbox_depth("meeting", 42);
        record_actor_panic("controller");
        record_message_dropped("participant");

        snap.gauge("mc_actor_mailbox_depth")
            .with_labels(&[("actor_type", "meeting")])
            .assert_value(42.0);
        snap.counter("mc_actor_panics_total")
            .with_labels(&[("actor_type", "controller")])
            .assert_delta(1);
        snap.counter("mc_messages_dropped_total")
            .with_labels(&[("actor_type", "participant")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_gc_heartbeat_cluster() {
        let snap = MetricAssertion::snapshot();

        // Histogram first.
        record_gc_heartbeat_latency("fast", Duration::from_millis(10));
        record_gc_heartbeat_latency("comprehensive", Duration::from_millis(40));
        snap.histogram("mc_gc_heartbeat_latency_seconds")
            .with_labels(&[("heartbeat_type", "fast")])
            .assert_observation_count_at_least(1);

        record_gc_heartbeat("success", "fast");
        record_gc_heartbeat("error", "comprehensive");
        snap.counter("mc_gc_heartbeats_total")
            .with_labels(&[("status", "success"), ("heartbeat_type", "fast")])
            .assert_delta(1);
        snap.counter("mc_gc_heartbeats_total")
            .with_labels(&[("status", "error"), ("heartbeat_type", "comprehensive")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_mh_coordination_cluster() {
        let snap = MetricAssertion::snapshot();

        record_mh_notification("connected");
        record_mh_notification("disconnected");

        snap.counter("mc_mh_notifications_received_total")
            .with_labels(&[("event_type", "connected")])
            .assert_delta(1);
        snap.counter("mc_mh_notifications_received_total")
            .with_labels(&[("event_type", "disconnected")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_participant_mh_status_cluster() {
        let snap = MetricAssertion::snapshot();

        // Facade coverage (R-60) — the per-status emission is exercised at
        // its one site in `webtransport::connection::tests`; this pins the
        // facade → metric-name/label wiring per ADR-0032
        // (validate-metric-coverage).
        record_participant_mh_status("connected");
        record_participant_mh_status("failed");
        record_participant_mh_status("disconnected");
        record_participant_mh_status("unspecified");
        record_participant_mh_status_dropped(MH_STATUS_DROP_OVER_LIMIT);

        snap.counter("mc_participant_mh_status_total")
            .with_labels(&[("state", "connected")])
            .assert_delta(1);
        snap.counter("mc_participant_mh_status_total")
            .with_labels(&[("state", "failed")])
            .assert_delta(1);
        snap.counter("mc_participant_mh_status_total")
            .with_labels(&[("state", "disconnected")])
            .assert_delta(1);
        snap.counter("mc_participant_mh_status_total")
            .with_labels(&[("state", "unspecified")])
            .assert_delta(1);
        snap.counter("mc_participant_mh_status_dropped_total")
            .with_labels(&[("reason", "over_limit")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_participant_departure_cluster() {
        let snap = MetricAssertion::snapshot();

        // Leaves — every bounded reason (task #64).
        record_participant_leave("voluntary");
        record_participant_leave("timeout");
        record_participant_leave("removed");
        record_participant_leave("meeting_ended");

        // Disconnects — every bounded cause.
        record_participant_disconnect("client_closed");
        record_participant_disconnect("connection_lost");
        record_participant_disconnect("server_initiated");

        for reason in ["voluntary", "timeout", "removed", "meeting_ended"] {
            snap.counter("mc_participant_leaves_total")
                .with_labels(&[("reason", reason)])
                .assert_delta(1);
        }
        for cause in ["client_closed", "connection_lost", "server_initiated"] {
            snap.counter("mc_participant_disconnects_total")
                .with_labels(&[("cause", cause)])
                .assert_delta(1);
        }
    }

    #[test]
    fn metrics_module_participant_leave_reason_adjacency() {
        // Label-swap-bug catcher (ADR-0032 §Pattern #3): a single reason bumps
        // ONLY its own series; every sibling stays at delta 0.
        for reason in ["voluntary", "timeout", "removed", "meeting_ended"] {
            let snap = MetricAssertion::snapshot();
            record_participant_leave(reason);
            snap.counter("mc_participant_leaves_total")
                .with_labels(&[("reason", reason)])
                .assert_delta(1);
            for sibling in ["voluntary", "timeout", "removed", "meeting_ended"] {
                if sibling == reason {
                    continue;
                }
                snap.counter("mc_participant_leaves_total")
                    .with_labels(&[("reason", sibling)])
                    .assert_delta(0);
            }
        }
    }

    #[test]
    fn metrics_module_participant_disconnect_cause_adjacency() {
        for cause in ["client_closed", "connection_lost", "server_initiated"] {
            let snap = MetricAssertion::snapshot();
            record_participant_disconnect(cause);
            snap.counter("mc_participant_disconnects_total")
                .with_labels(&[("cause", cause)])
                .assert_delta(1);
            for sibling in ["client_closed", "connection_lost", "server_initiated"] {
                if sibling == cause {
                    continue;
                }
                snap.counter("mc_participant_disconnects_total")
                    .with_labels(&[("cause", sibling)])
                    .assert_delta(0);
            }
        }
    }

    #[test]
    fn metrics_module_emits_register_meeting_cluster() {
        let snap = MetricAssertion::snapshot();

        record_register_meeting("success", Duration::from_millis(20));
        record_register_meeting("error", Duration::from_millis(150));

        snap.histogram("mc_register_meeting_duration_seconds")
            .assert_observation_count_at_least(2);
        snap.counter("mc_register_meeting_total")
            .with_labels(&[("status", "success")])
            .assert_delta(1);
        snap.counter("mc_register_meeting_total")
            .with_labels(&[("status", "error")])
            .assert_delta(1);
    }

    #[test]
    fn metrics_module_emits_caller_type_rejected_cluster() {
        let snap = MetricAssertion::snapshot();

        record_caller_type_rejected(
            "MeetingControllerService",
            "global-controller",
            "media-handler",
        );
        record_caller_type_rejected(
            "MediaCoordinationService",
            "media-handler",
            "global-controller",
        );

        snap.counter("mc_caller_type_rejected_total")
            .with_labels(&[
                ("grpc_service", "MeetingControllerService"),
                ("expected_type", "global-controller"),
                ("actual_type", "media-handler"),
            ])
            .assert_delta(1);
        snap.counter("mc_caller_type_rejected_total")
            .with_labels(&[
                ("grpc_service", "MediaCoordinationService"),
                ("expected_type", "media-handler"),
                ("actual_type", "global-controller"),
            ])
            .assert_delta(1);
    }

    #[test]
    fn test_all_adr0023_metrics_have_correct_names() {
        // This test verifies the metric names match ADR-0023 Section 11 requirements.
        // We can't easily verify the exact names without parsing Prometheus output,
        // but we verify the functions exist and can be called without panicking.

        // Required metrics per ADR-0023 Section 11:
        // 1. mc_connections_active (gauge)
        let _ = connections_active_sink();

        // 2. mc_meetings_active (gauge)
        let _ = meetings_active_sink();

        // 3. mc_actor_mailbox_depth (gauge with actor_type label)
        set_actor_mailbox_depth("controller", 0);

        // 4. mc_redis_latency_seconds (histogram with operation label)
        record_redis_latency("test_op", Duration::from_millis(1));

        // 5. mc_fenced_out_total (counter with reason label)
        record_fenced_out("test_reason");

        // If we get here without panicking, all metric functions are callable
    }

    /// The heartbeat interval histogram's buckets follow N (config, never a
    /// literal): rendered for N = 7000 they are N/6 .. 2N, and not the 6000 set.
    /// The lag histogram's buckets are integer counts.
    #[test]
    fn heartbeat_histogram_buckets_are_derived_from_n() {
        let timing = HeartbeatTiming::from_timeout_ms(7_000);
        let recorder = configured_prometheus_builder(
            timing,
            ReplacementTiming::from_config_ms(1_000, 30_000),
            Duration::from_millis(1_500),
        )
        .expect("prometheus builder config")
        .build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            observe_heartbeat_interval(Duration::from_millis(2_333));
            observe_applied_sequence_lag(3);
        });
        let rendered = handle.render();
        let les = |name: &str| -> Vec<String> {
            rendered
                .lines()
                .filter(|l| l.starts_with(&format!("{name}_bucket{{")))
                .filter_map(|l| l.split("le=\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .map(str::to_string)
                .collect()
        };
        let expected: Vec<String> = timing
            .interval_histogram_buckets()
            .iter()
            .map(|b| b.to_string())
            .chain(["+Inf".to_string()])
            .collect();
        assert_eq!(les("mc_media_handler_heartbeat_interval_seconds"), expected);
        assert_ne!(
            timing.interval_histogram_buckets(),
            HeartbeatTiming::from_timeout_ms(6_000).interval_histogram_buckets()
        );
        assert_eq!(
            les("mc_media_handler_applied_sequence_lag"),
            ["0", "1", "2", "3", "5", "10", "25", "100", "+Inf"]
        );
    }

    #[test]
    fn heartbeat_deadline_gauge_echoes_n() {
        let recorder = configured_prometheus_builder(
            HeartbeatTiming::from_timeout_ms(6_000),
            ReplacementTiming::from_config_ms(1_000, 30_000),
            Duration::from_millis(1_500),
        )
        .expect("prometheus builder config")
        .build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            set_heartbeat_deadline(HeartbeatTiming::from_timeout_ms(7_500));
        });
        assert!(handle.render().contains(
            r#"mc_media_handler_heartbeat_deadline_seconds{key_custody="operator"} 7.5"#
        ));
    }

    /// Story 4 MC-C: the three replacement config echoes publish the SAME
    /// `ReplacementTiming` the scheduler reads, the budget DERIVED (here a
    /// non-default 500 ms / 4000 ms: ladder 0.5+1+2+4 + one 4 s cap = 11.5 s,
    /// + the 48 s registration bound), all with key_custody.
    #[test]
    fn replacement_timing_gauges_echo_the_config_and_the_derived_budget() {
        let timing = ReplacementTiming::from_config_ms(500, 4_000);
        let snap = MetricAssertion::snapshot();
        set_replacement_timing(timing);
        snap.gauge("mc_media_handler_replacement_min_interval_seconds")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(0.5);
        snap.gauge("mc_media_handler_replacement_backoff_max_seconds")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(4.0);
        assert_eq!(
            timing.retry_budget(),
            Duration::from_millis(11_500 + 48_000)
        );
        snap.gauge("mc_media_handler_replacement_retry_budget_seconds")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(59.5);
    }

    /// Story 4 MC-F: the margin echo publishes the SAME `PlannedTransferTiming`
    /// the cutover deadline reads (a non-default 2500 ms -> 2.5 s).
    #[test]
    fn planned_transfer_margin_gauge_echoes_the_config() {
        let snap = MetricAssertion::snapshot();
        set_planned_transfer_margin(PlannedTransferTiming::from_margin_ms(2_500));
        snap.gauge("mc_media_handler_planned_transfer_margin_seconds")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(2.5);
    }

    /// Story 4 MC-E: the disagreement threshold echo publishes the SAME
    /// `DisagreementThreshold` every meeting's `assess` reads (NON-default
    /// values: 0.6 and 2).
    #[test]
    fn client_loss_disagreement_gauges_echo_the_config() {
        let snap = MetricAssertion::snapshot();
        set_client_loss_disagreement(DisagreementThreshold::new(
            crate::media_routing::DisagreementFraction::new(0.6).unwrap(),
            std::num::NonZeroU32::new(2).unwrap(),
        ));
        snap.gauge("mc_media_handler_client_loss_disagreement_ratio")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(0.6);
        snap.gauge("mc_media_handler_client_loss_disagreement_min_clients")
            .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
            .assert_value(2.0);
    }

    /// Story 4 MC-E: one loss observation moves both `reported` cells by
    /// their counts and observes the ratio; nobody connected observes no
    /// ratio (no 0/0); no reporter observes no lead.
    #[test]
    fn record_handler_loss_splits_the_counts_and_skips_absent_observations() {
        let kc = (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR);
        let snap = MetricAssertion::snapshot();
        record_handler_loss(2, 3, Some(0.4), None);
        snap.histogram("mc_media_handler_loss_prior_report_ratio")
            .with_labels(&[kc])
            .assert_observation_count(1);
        snap.histogram("mc_media_handler_loss_client_lead_seconds")
            .with_labels(&[kc])
            .assert_unobserved();
        snap.counter("mc_media_handler_loss_clients_total")
            .with_labels(&[("reported", LOSS_REPORTED_BEFORE_DECLARATION), kc])
            .assert_delta(2);
        snap.counter("mc_media_handler_loss_clients_total")
            .with_labels(&[("reported", LOSS_NOT_REPORTED), kc])
            .assert_delta(3);

        let snap = MetricAssertion::snapshot();
        record_handler_loss(0, 0, None, None);
        snap.histogram("mc_media_handler_loss_prior_report_ratio")
            .with_labels(&[kc])
            .assert_unobserved();
    }

    /// Story 4 MC-C: each migration outcome moves only its own (trigger,
    /// outcome) cell; each phase observation lands on its own phase.
    #[test]
    fn record_migration_moves_only_its_cell() {
        for t in RemovalTrigger::ALL {
            for o in MigrationOutcome::ALL {
                let snap = MetricAssertion::snapshot();
                record_migration(t, o);
                for t2 in RemovalTrigger::ALL {
                    for o2 in MigrationOutcome::ALL {
                        snap.counter("mc_media_handler_migrations_total")
                            .with_labels(&[
                                ("trigger", t2.label()),
                                ("outcome", o2.label()),
                                (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                            ])
                            .assert_delta(u64::from(t2 == t && o2 == o));
                    }
                }
            }
            for p in MigrationPhase::ALL {
                let snap = MetricAssertion::snapshot();
                record_migration_phase(t, p, Duration::from_secs(2));
                snap.histogram("mc_media_handler_migration_duration_seconds")
                    .with_labels(&[
                        ("trigger", t.label()),
                        ("phase", p.label()),
                        (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                    ])
                    .assert_observation_count(1);
            }
        }
    }

    /// `mc_media_handler_set_pushes_total{reason}`: each reason moves only its
    /// own cell (story 4 MC-D).
    #[test]
    fn record_handler_set_push_moves_only_its_reason() {
        use crate::media_dial::HandlerSetPushReason;
        for reason in HandlerSetPushReason::ALL {
            let snap = MetricAssertion::snapshot();
            record_handler_set_push(reason);
            for other in HandlerSetPushReason::ALL {
                snap.counter("mc_media_handler_set_pushes_total")
                    .with_labels(&[
                        ("reason", other.label()),
                        (KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR),
                    ])
                    .assert_delta(u64::from(other == reason));
            }
        }
    }

    /// The two media_dial config gauges echo the TTL and TTL/3 at both bounds.
    #[test]
    fn media_dial_config_gauges_echo_ttl_and_refresh() {
        for (ttl, refresh) in [(60_u32, 20.0), (900, 300.0)] {
            let snap = MetricAssertion::snapshot();
            set_media_dial_token_timing(&crate::media_dial::MediaDialTiming::from_ttl_seconds(ttl));
            snap.gauge("mc_media_dial_token_ttl_seconds")
                .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
                .assert_value(f64::from(ttl));
            snap.gauge("mc_media_dial_token_refresh_interval_seconds")
                .with_labels(&[(KEY_CUSTODY_LABEL, KEY_CUSTODY_OPERATOR)])
                .assert_value(refresh);
        }
    }

    #[test]
    fn meeting_timer_gauges_echo_the_enforced_timers() {
        let snap = MetricAssertion::snapshot();
        set_meeting_timers(crate::actors::MeetingTimers {
            join_window: std::time::Duration::from_secs(40),
            disconnect_grace: std::time::Duration::from_secs(12),
        });
        snap.gauge("mc_meeting_join_window_seconds")
            .assert_value(40.0);
        snap.gauge("mc_meeting_disconnect_grace_seconds")
            .assert_value(12.0);
    }

    /// One increment on exactly its own (cause, reason) cell; the sibling
    /// reason is untouched.
    #[test]
    fn meetings_ended_counts_the_cause_and_reason_cell() {
        use crate::actors::{EmptyReason, MeetingEndCause};
        let snap = MetricAssertion::snapshot();
        record_meeting_ended(MeetingEndCause::Empty(EmptyReason::JoinWindowExpired));
        snap.counter("mc_meetings_ended_total")
            .with_labels(&[("cause", "empty"), ("reason", "join_window_expired")])
            .assert_delta(1);
        snap.counter("mc_meetings_ended_total")
            .with_labels(&[("cause", "empty"), ("reason", "last_participant_left")])
            .assert_delta(0);
    }

    /// `rate_limited` is its own cell: an over-rate update counts there once
    /// and never on `over_limit`.
    #[test]
    fn mh_status_rate_limited_is_distinct_from_over_limit() {
        let snap = MetricAssertion::snapshot();
        record_participant_mh_status_dropped(MH_STATUS_DROP_RATE_LIMITED);
        snap.counter("mc_participant_mh_status_dropped_total")
            .with_labels(&[("reason", "rate_limited")])
            .assert_delta(1);
        snap.counter("mc_participant_mh_status_dropped_total")
            .with_labels(&[("reason", "over_limit")])
            .assert_delta(0);
    }
}
