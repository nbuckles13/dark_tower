# Meeting Controller Metrics Catalog

**Service**: Meeting Controller (mc-service)
**Implementation**: `crates/mc-service/src/observability/metrics.rs`
**Job Label**: `mc-service-local` (local development), `mc-service` (production)

All MC service metrics follow ADR-0011 naming conventions with the `mc_` prefix.

---

## Connection & Meeting Metrics

### `mc_connections_active`
- **Type**: Gauge
- **Description**: Number of live client connections the meeting actors hold
- **Labels**: None
- **Usage**: Monitor connection load and capacity utilization
- **Live count, not paired calls**: each held connection carries a slot of one `LiveGauge` (published by delta, zero-initialised at boot), so it decrements on EVERY exit: disconnect, the health reap of a finished connection task, the shutdown drain, a meeting actor cancelled or panicking. Before the live-meeting admission fix the health reap, shutdown drain and panic paths never decremented it, so a floor that grew over a pod's lifetime was a counter leak, not load.
- **Dashboard**: MC Overview - Active Connections gauge

### `mc_meetings_active`
- **Type**: Gauge
- **Description**: Number of active meetings hosted by this MC instance
- **Labels**: None
- **Usage**: Monitor meeting load and capacity utilization
- **One count, three readers**: this is the SAME count MC reports to GC in its heartbeats (`meeting_controllers.current_meetings`) and enforces `MC_MAX_MEETINGS` against (published as `mc_meetings_limit`): each meeting the controller holds carries a slot of one `LiveGauge`, published by delta and zero-initialised at boot. Before the live-meeting admission fix, admission compared a LIFETIME counter (refusing everything after `MC_MAX_MEETINGS` meetings ever) and the heartbeat reported 0.
- **Counted from ASSIGNMENT, not from the first join**: GC's assignment creates the meeting actor, so a meeting nobody has joined yet is counted. MC never holds a meeting this gauge does not show. A never-joined meeting leaves at its join window (`mc_meeting_join_window_seconds`): MC ends a never-joined meeting AT the window (an exact deadline); an observer should allow up to one `LIFETIME_TICK` of tolerance and can check `age_ms` on the end line. A joined one leaves the moment its last participant does. **A floor that persists with zero connections for longer than the join window + one `LIFETIME_TICK` is a DEFECT** (a meeting-lifecycle leak, `MCLowConnectionCount`), never a "normal idle level".
- **Dashboard**: MC Overview - Active Meetings gauge

### `mc_participants_active`
- **Type**: Gauge
- **Description**: Number of participants on the roster of some meeting on this MC instance
- **Labels**: None
- **One count, three readers**: the SAME count MC reports to GC in its heartbeats and estimates `MC_MAX_PARTICIPANTS` headroom against (a new meeting is admitted only if this + `ESTIMATED_PARTICIPANTS_PER_MEETING` (`crates/mc-service/src/actors/admission.rs`) ≤ `mc_participants_limit`). Each rostered participant carries a slot of one `LiveGauge` (delta-published, zero-initialised), so a meeting cancelled or panicking with members still present releases them. Before the fix the cancel/panic paths leaked it upward and the admission check never read it.
- **Dashboard**: MC Overview - Admission saturation

### `mc_meetings_limit`
- **Type**: Gauge
- **Description**: CONFIG ECHO of `MC_MAX_MEETINGS` as the meeting controller enforces it, set once at boot from the same `AdmissionLimits` value the controller receives (`Config::admission_limits`), so published and enforced cannot drift
- **Labels**: None (cardinality 1)
- **Usage**: the denominator of meeting admission saturation, `mc_meetings_active / mc_meetings_limit` (per instance). At 1.0 that MC refuses new assignments `at_capacity`.
- **Alert**: `MCFleetAdmissionSaturation` (fleet sums)
- **Dashboard**: MC Overview - Admission saturation

### `mc_participants_limit`
- **Type**: Gauge
- **Description**: CONFIG ECHO of `MC_MAX_PARTICIPANTS` as the meeting controller enforces it, set once at boot from the same `AdmissionLimits` value as `mc_meetings_limit`
- **Labels**: None (cardinality 1)
- **Usage**: the denominator of participant admission saturation, `mc_participants_active / mc_participants_limit` (per instance). The ratio UNDERSTATES proximity to refusal: admission also adds `ESTIMATED_PARTICIPANTS_PER_MEETING` (`crates/mc-service/src/actors/admission.rs`) for the new meeting.
- **Alert**: `MCFleetAdmissionSaturation` (fleet sums)
- **Dashboard**: MC Overview - Admission saturation

### `mc_meetings_ended_total`
- **Type**: Counter
- **Description**: Meetings that ENDED, recorded once per meeting at the controller's reap, from the same value as the controller's "Meeting ended; releasing it on its media handlers" INFO line (which carries the same `cause` and `reason`)
- **Labels**:
  - `cause`: `MeetingEndCause::label()` — `empty`, `closed`
  - `reason`: `MeetingEndCause::reason_label()` — for `empty`: `last_participant_left` (the last roster participant was removed: clean leave, clean close, or grace expiry) or `join_window_expired` (nobody was admitted within the join window); for `closed`: `closed`
- **Cardinality**: the pairs of `MeetingEndCause::COUNTED` — `empty/last_participant_left`, `empty/join_window_expired`, `closed/closed`; zero-initialised from that list
- **MC shutdown is NOT a meeting end and is not counted**: the meeting is not over and GC is not told. Do not add a `shutdown` series or sum this counter as "meetings over" across a deploy.
- **No `key_custody`** (not a media-path family) and **no alert**: join-window ends are expected (GC-only joins, abandoned joins, a GC join whose client never connects). Its job is to make the never-joined class countable, where before it was only an unexplained floor on `mc_meetings_active`.
- **Reading it**: a rising `join_window_expired` share relative to `last_participant_left` means GC joins are not turning into MC joins. If it coincides with `MCJoinsNotReachingMC`, the browser → MC path is down; otherwise suspect a client defect. See `mc-incident-response.md` Scenario 31.
- **Recorded in**: `actors/controller.rs::reap_ended` via `observability/metrics.rs::record_meeting_ended`, only for an actor actually reaped, so the fence-backstop path can neither skip nor double-count a meeting
- **Dashboard**: MC Overview - Meetings Ended by Cause

### `mc_meeting_join_window_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: CONFIG ECHO of `MC_MEETING_JOIN_WINDOW_SECONDS` as the meeting actors enforce it, set once at boot from the same `MeetingTimers` every meeting actor receives (`Config::meeting_timers`), so published and enforced cannot drift
- **Labels**: None (cardinality 1)
- **Semantics**: a meeting no participant is admitted to within this long of its creation (GC's assignment) ends through the same path as an emptied meeting (`cause="empty"`, `reason="join_window_expired"`; handlers released if any were programmed, KEK dropped, GC notified after release). It is enforced as an EXACT deadline from creation (not a polling tick); an observer checks the end against window ≤ age ≤ window + one `LIFETIME_TICK` (the task's tolerance). MC logs the meeting's age on its MONOTONIC clock with the end: `age_ms` (plus `window_seconds`, `lifetime_tick_ms`) on the actor's "No participant joined within the join window; ending the meeting" line, and `age_ms` on the controller's "Meeting ended" line. Check the end against `age_ms`, never wall-clock log timestamps: on a host whose wall clock steps (WSL2 in Kind) those can disagree with the monotonic deadline by seconds. A parked first join is already on the roster and keeps the meeting. Only a successful admission disarms the window; a refused connect or join never moves it.
- **Configured values**: set explicitly per environment — production in `infra/services/mc-service/config.env`, Kind in `infra/kubernetes/overlays/kind/services/mc-service/configmap-join-window-patch.yaml` (operator direction 2026-11-13: short enough that an abandoned GC join holds MC capacity and its GC row only briefly, well above a real client's GC-join → MC-admission latency); read the live value from this gauge. Keep the window well above the p99 client GC-join → MC-admission latency: a client that is consistently slower than the window fails every retry, because each SDK retry gets a FRESH meeting with the SAME window. Symptom: `join_window_expired` rising together with `mc_session_join_failures_total{error_type=meeting_not_found|teardown_in_progress}`. Remedy: raise the window.
- **REQUIRED — no fallback (meeting-end safety P2)**: an unset key refuses boot. **Ceiling — DERIVED**: `common::meeting_token::MEETING_TOKEN_MAX_TTL_SECONDS` + `common::jwt::JWT_EXP_LEEWAY_SECONDS` + `SDK_JOIN_DEADLINE` (`crates/mc-service/src/actors/meeting_timers.rs::MAX_JOIN_WINDOW`; 975 s with today's constants). Why: GC assigns the meeting and then mints the assigning joiner's token. MC accepts that token until `iat + TTL + exp leeway`, and the joiner then has at most the SDK's join deadline to be admitted. Past that, no credential issued at assignment can still produce a participant, so a meeting that is still empty can only be a leak. A larger value would only re-open the leak, so it is the ceiling (never a value MC runs).
- **Floor**: 5 s — `common::meeting_lifecycle::MIN_MEETING_JOIN_WINDOW` (= `LIFETIME_TICK`; `crates/mc-service/src/actors/meeting_timers.rs::MIN_JOIN_WINDOW`), shared with GC, whose accept->commit budget for an assignment sits under it. The window is not a join-correctness bound: a parked first join is already on the roster (so the park is not exposed), and a join that loses the GC-join → MC-admission race is refused `meeting_not_found` / `teardown_in_progress` (keyless) and the SDK re-joins through GC with a fresh assignment. The window is enforced as an EXACT deadline; `LIFETIME_TICK` is only the observer tolerance the end is checked against ("window + one tick"), so a window below it could not be told apart from a much later end, and 0 / sub-tick is the degenerate configuration. Missing, outside [floor, ceiling], or unparseable refuses boot.
- **Assumes AC's and MC's wall clocks are synced**: `exp` is set on AC's clock and checked on MC's. If AC runs ahead, a token can outlive the window by the skew. The result is a refused join that the SDK's GC re-join recovers. Do NOT "fix" a skew-induced refusal by adding `DEFAULT_CLOCK_SKEW` to the ceiling.
- **Late joiners**: GC's reuse path does not tell MC about a later GC join, so a user who GC-joins a never-joined meeting and reaches MC after its window gets `meeting_not_found` or `teardown_in_progress`. The SDK re-runs the GC join (bounded, `JOIN_RETRY`), which re-assigns once GC has processed `NotifyMeetingEnded`. Residual: with a slow or unreachable MH, the refusal lasts until teardown completes (up to `teardown_fence_hold_max_seconds`, MC's startup line), the bounded retries run out, and the user must join again.
- **Recorded in**: `main.rs` via `observability/metrics.rs::set_meeting_timers`
- **Dashboard**: MC Overview - Meeting Join Window

### `mc_meeting_disconnect_grace_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: CONFIG ECHO of `MC_DISCONNECT_GRACE_PERIOD_SECONDS` (ADR-0023; REQUIRED, base value 30) as every meeting actor enforces it — how long a participant whose connection was LOST stays on the roster for a reconnect. A deliberate leave (`LeaveRequest`) or clean close never waits on it. Same boot-time source as `mc_meeting_join_window_seconds`.
- **Labels**: None (cardinality 1)
- **Recorded in**: `main.rs` via `observability/metrics.rs::set_meeting_timers`
- **Dashboard**: MC Overview - Disconnect Grace

---

## Actor System Metrics

### `mc_actor_mailbox_depth`
- **Type**: Gauge
- **Description**: Mailbox depth (pending messages) for each actor type
- **Labels**:
  - `actor_type`: Actor type (`controller`, `meeting`, `participant`; `ActorType::as_str`)
- **Cardinality**: Low (3 actor types)
- **Usage**: Monitor backpressure. High values indicate slow processing. Warning at 100, critical at 500.
- **Dashboard**: MC Overview - Actor Mailbox Depth by Type

### `mc_actor_panics_total`
- **Expected-empty**: yes — every actor panic is a bug, so a healthy service reads zero here
- **Type**: Counter
- **Description**: Total actor panic events
- **Labels**:
  - `actor_type`: Actor type (`controller`, `meeting`, `participant`; `ActorType::as_str`)
- **Cardinality**: Low (3 actor types)
- **Alert**: ANY non-zero value indicates a bug and should trigger investigation
- **Usage**: Detect actor crashes, identify problematic actor types
- **Dashboard**: MC Overview - Actor Panics (Total), Actor Panics by Type

---

## Message Processing Metrics

### `mc_messages_dropped_total`
- **Expected-empty**: yes — a healthy actor system drops no messages, so this reads zero when healthy
- **Type**: Counter
- **Description**: Messages dropped due to backpressure
- **Labels**:
  - `actor_type`: Actor type (`controller`, `meeting`, `participant`; `ActorType::as_str`)
- **Cardinality**: Low (3 actor types)
- **Usage**: Detect overload conditions. Non-zero values indicate the system is overloaded.
- **Dashboard**: MC Overview - Messages Dropped by Actor Type, Message Drop Rate (%)

---

## GC Heartbeat Metrics

### `mc_gc_heartbeats_total`
- **Type**: Counter
- **Description**: Total GC heartbeat attempts
- **Labels**:
  - `status`: Heartbeat outcome (`success`, `error`)
  - `heartbeat_type`: Heartbeat type (`fast`, `comprehensive`)
- **Cardinality**: Low (2 statuses x 2 types = 4 series)
- **Usage**: Monitor GC registration health, detect connectivity issues

### `mc_system_readings_unavailable_total`
- **Type**: Counter
- **Description**: Comprehensive-heartbeat host readings (CPU, memory) that were unavailable and therefore sent **unset** to GC (never as a placeholder 0; `ComprehensiveHeartbeatRequest` fields are `optional float`). One increment per unavailable reading per comprehensive tick (every 30s by default).
- **Labels**:
  - `reading`: `cpu` | `memory`
  - `reason`: `init_failed` (sysinfo `System` construction failed; retried every tick, the sysinfo error and its kind `unsupported|io|other` are in the `mc.system_info` warn log) | `no_cpus` (CPU stats unreadable; `reading=cpu` only) | `no_memory_total` (memory stats unreadable; `reading=memory` only) | `invalid_value` (non-finite or outside `[0, 100]`, e.g. sysinfo reporting used > total; never clamped; the raw value is in the `mc.system_info` warn log)
- **Cardinality**: 6 reachable series, zero-initialised: cpu x {`init_failed`, `no_cpus`, `invalid_value`}, memory x {`init_failed`, `no_memory_total`, `invalid_value`}. `no_cpus` never appears with `memory` and `no_memory_total` never with `cpu`.
- **One init failure increments BOTH series** (`cpu` and `memory`, `reason=init_failed`): one cause, two readings.
- **Not counted**: `cpu_baseline_pending` — no prior CPU refresh at least `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` old. Expected once per process start (the comprehensive ticker fires immediately) and once after an init retry succeeds; the CPU reading is still sent unset, logged at debug only, so a rollout does not move this series.
- **No alert, by design**: the readings are advisory (GC only logs them; nothing in placement reads them), so a gap has no actionable operator response. The counter plus the `mc.system_info` warn log are the loud signal. Heartbeat health is NOT degraded by a reading gap.
- **GC-side counterpart**: `gc_usage_readings_discarded_total{source="mc"}` (stays 0 unless MC sends an invalid value, which this filter prevents).
- **Recorded in**: `system_info.rs::SystemReadings::record_unavailable` via `observability/metrics.rs::record_system_reading_unavailable`
- **Dashboard**: MC Overview - Host Readings Unavailable

### `mc_gc_notify_meeting_ended_total`
- **Type**: Counter
- **Description**: `NotifyMeetingEnded` ATTEMPTS to GC — MC telling GC that the incarnation it held (the `assignment_id` GC sent with the assignment) ENDED (emptied — last participant left OR nobody joined within the join window — or closed) after its handlers were released (ADR-0010 §3). A never-joined meeting never registered on any MH, so its "release" is empty and the notify follows its teardown at once.
- **Labels**:
  - `outcome`: `acked` (GC answered `ENDED` or `NOT_CURRENT` — MC's action is the same: done), `retried` (this attempt failed; the notification stays pending), `rejected` (GC answered `INVALID_ARGUMENT` or no outcome — a defect, never retried)
- **Cardinality**: 3; zero-initialised
- **A GC-coordination metric, like its `mc_gc_heartbeats_total` sibling — no `key_custody`.**
- **Send policy: FENCED, so RETRIED.** The request carries MC's `controller_id` and the `assignment_id`; GC ends only the active row matching both, so a duplicate can end nothing but its own incarnation. Each pending notification is retried on its own capped backoff (`BACKOFF_BASE` doubling to `BACKOFF_MAX`, one attempt bounded by `NOTIFY_ATTEMPT_TIMEOUT`) until GC answers; one notification GC keeps failing never delays another.
- **`retried` is GC RPC flakiness, not user impact** (a retried notify that later acks harmed nobody); the user-visible symptom is `mc_gc_notify_meeting_ended_oldest_pending_age_seconds`.
- **Alert**: `MCNotifyMeetingEndedRejected` (on `rejected`)
- **Recorded in**: `grpc/gc_client.rs::notify_meeting_ended` via `observability/metrics.rs::record_gc_notify_meeting_ended`
- **Dashboard**: MC Overview - GC Meeting-Ended Notifications (Fencing & Heartbeat Latency row)

### `mc_gc_notify_meeting_ended_pending`
- **Type**: Gauge
- **Description**: Meeting-ended notifications MC holds unanswered by GC (count). Reads > 0 under routine churn; the stuck signal is the next metric. Set with it by `set_gc_notify_meeting_ended_pending`.
- **Labels**: none
- **Cardinality**: 1; initialised to 0 at boot
- **Dashboard**: MC Overview - GC Meeting-Ended Notify Backlog

### `mc_gc_notify_meeting_ended_oldest_pending_age_seconds`
- **Type**: Gauge
- **Description**: Meeting-ended notifications MC holds unanswered by GC (count), and the age of the OLDEST of them (seconds since the controller queued it). Both read 0 when nothing is pending. Set by the drain on every enqueue, attempt verdict and drop, AND every 5 s between events (`NOTIFY_PENDING_PUBLISH_INTERVAL`), so the age stays within one interval of the truth while an entry waits out its backoff.
- **Labels**: none
- **Cardinality**: 1 each; initialised to 0 at boot
- **What a pending entry costs, user-visibly**: GC still routes joins for that meeting id to this MC, which no longer holds it (`meeting_not_found`), until GC answers or this MC stops heartbeating (GC then fails the rows over).
- **Why the alert is on the AGE**: the count reads > 0 under routine churn (a notify milliseconds into a successful send); the oldest entry's age grows only when something is genuinely not getting through.
- **Alert**: `MCNotifyMeetingEndedStuck` (`max(...oldest_pending_age_seconds) > 120`)
- **Recorded in**: `grpc/gc_client.rs::PendingNotifies::publish` via `observability/metrics.rs::set_gc_notify_meeting_ended_pending`
- **Dashboard**: MC Overview - GC Meeting-Ended Notify Backlog (Fencing & Heartbeat Latency row)

### `mc_gc_meeting_ended_notifications_dropped_total`
- **Expected-empty**: yes
- **Type**: Counter
- **Description**: A meeting-ended notification DROPPED before it was attempted — the notify queue was full, or it was produced after the queue closed at shutdown, or it was still queued when the shutdown flush budget expired
- **Labels**: none
- **Cardinality**: 1; zero-initialised
- **Its own series, not an `outcome` value on `mc_gc_notify_meeting_ended_total`**: a pre-attempt loss ("MC is losing events") and an RPC failure ("GC is down") are opposite investigations.
- **Any non-zero is a stale GC assignment** — joins to that meeting id reach an MC that no longer holds it until this MC stops heartbeating.
- **Alert**: `MCMeetingEndedNotificationsDropped` (warning, `> 0`)
- **Two arms, and only one of them is reliably scraped.** The queue-full arm is ordinary runtime and is a dependable detector. The shutdown arms increment within seconds of process exit, so by this diff's own argument (a counter incremented that close to exit is never scraped) the counter there is BEST-EFFORT and the ERROR log line is the load-bearing evidence. Do not read a flat counter after a restart as proof nothing was dropped at shutdown; read the pod's last log lines.
- **At shutdown, every notification still pending when the flush budget expires is counted here** (an attempt cut off mid-send included: the notify is fenced, so whether GC committed it does not matter for correctness — if it did not, the row fails over once this MC stops heartbeating).
- **Recorded in**: `grpc/gc_client.rs::MeetingEndedQueue::meeting_ended` (queue full or closed) and `grpc/gc_client.rs::drain_meeting_ended` (the remainder past the shutdown flush budget), both via `observability/metrics.rs::record_gc_meeting_ended_notification_dropped`
- **Dashboard**: MC Overview - GC Meeting-Ended Notifications Dropped (Fencing & Heartbeat Latency row)

### `mc_gc_heartbeat_latency_seconds`
- **Type**: Histogram
- **Description**: GC heartbeat round-trip latency
- **Labels**:
  - `heartbeat_type`: Heartbeat type (`fast`, `comprehensive`)
- **Buckets**: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000]
- **SLO Target**: p99 < 100ms
- **Cardinality**: Low (2 types)
- **Usage**: Monitor heartbeat latency, detect GC connectivity degradation

---

## Redis Metrics

### `mc_redis_latency_seconds`
- **Type**: Histogram
- **Description**: Redis operation latency
- **Labels**:
  - `operation`: Redis command (`get`, `set`, `del`, `incr`, `hset`, `hget`, `eval`, `zadd`, `zrange`)
- **Buckets**: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000]
- **SLO Target**: p99 < 10ms
- **Cardinality**: Low (~10 operations)
- **Usage**: Monitor Redis dependency health, identify slow operations

---

## Fencing Metrics

### `mc_fenced_out_total`
- **Expected-empty**: yes — fencing is split-brain recovery; a healthy single-writer reads zero
- **Type**: Counter
- **Description**: Fenced-out events (split-brain recovery)
- **Labels**:
  - `reason`: Fencing reason (`stale_generation`, `concurrent_write`)
- **Cardinality**: Low (2-3 reasons)
- **Usage**: Detect split-brain scenarios. Should be rare in normal operation. Investigate if rate > 0.1/min.

---

## Join Flow Metrics (R-13)

### `mc_webtransport_connections_total`
- **Type**: Counter
- **Description**: Total WebTransport connection attempts by outcome
- **Labels**:
  - `status`: Connection outcome (`accepted`, `rejected`, `error`)
- **Cardinality**: Low (3 status values)
- **Usage**: Monitor connection acceptance rate, capacity rejections, and connection errors
- **Recorded in**: `server.rs` accept loop
- **Scope of `error`**: Connection ESTABLISHMENT errors ONLY — session/stream accept,
  first-message decode, JWT/join failures (i.e. the connection handler returns an
  `McError` before or during join). A participant departing MID-SESSION (clean tab-close
  or abrupt loss) is NOT an `error`; those are observed on
  `mc_participant_disconnects_total` / `mc_participant_leaves_total` below. (Prior to
  task #64, post-join transport read/write failures also bumped `status="error"`; that was
  reclassified as a normal disconnect.)
- **Alert**: `MCHighWebTransportRejections` (warning, rejection rate >10% for 5m — keys off
  `status="rejected"`, unaffected by the `error`-scope change)
- **Dashboard**: MC Overview - WebTransport Connections by Status (Join Flow row)

### `mc_jwt_validations_total`
- **Type**: Counter
- **Description**: Total JWT validation attempts by result, token type, and failure reason
- **Labels**:
  - `result`: Validation outcome (`success`, `failure`)
  - `token_type`: Token type (`meeting`, `guest`, `service`)
  - `failure_reason`: Reason for failure (`none`, `signature_invalid`, `expired`, `missing_token`, `scope_mismatch`, `malformed`)
- **Cardinality**: Low (bounded, 2 x 3 x 6 = 36 max, but most combos are sparse in practice)
- **Usage**: Monitor authentication health, detect token validation failures, diagnose failure causes
- **Recorded in**: `connection.rs` after JWT validation, `grpc/auth_interceptor.rs` for service tokens
- **Alert**: `MCHighJwtValidationFailures` (warning, failure rate >10% for 5m)
- **Dashboard**: MC Overview - JWT Validations by Result & Type (Join Flow row)

### `mc_session_joins_total`
- **Type**: Counter
- **Description**: Total session join attempts by outcome
- **Labels**:
  - `status`: Join outcome (`success`, `failure`)
- **Cardinality**: Low (2 status values)
- **Usage**: Monitor join success rate, overall join volume
- **Alert**: `MCHighJoinFailureRate` (warning, failure rate >5% for 5m)
- **Dashboard**: MC Overview - Session Joins by Status (Join Flow row)

### `mc_session_join_duration_seconds`
- **Type**: Histogram
- **Description**: Duration from WebTransport session accept to JoinResponse sent (or error)
- **Labels**:
  - `status`: Join outcome (`success`, `failure`)
- **Buckets**: [0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000]
- **Cardinality**: Low (2 status values)
- **Usage**: Monitor join latency, identify slow joins. Extended to 5s because join includes actor processing.
- **Mixes two populations since story 2 task 12.** A join whose meeting id is still being torn down on its media handlers can be PARKED behind the controller's teardown fence and served when the teardown completes: up to `teardown_fence_hold_max_seconds` later (MC's startup line), far past the top bucket, so those observations land in `+Inf`. A p99 excursion here is therefore either "MC is slow" or "one meeting's teardown wedged and its rejoins were parked". Separate them with `mc_media_push_quiesce_total{outcome="timed_out"}`, `mc_media_teardown_fence_backstop_total` and `mc_session_join_failures_total{error_type="teardown_in_progress"}` (the parked-queue overflow), all of which move only in the second case. The buckets are deliberately unchanged: this histogram backs the MC session-join SLO (`docs/observability/slos.md`), and re-bucketing would break burn-rate comparability. The parked population is bounded and rare (a rejoin during teardown normally reaches GC's live row and fails `meeting_not_found` instead), so it cannot move a 30-day p99 objective.
- **A third population since story 4 MC-A: first-join parking (register before token, ADR-0039 §3).** Every join admitted before a meeting's initial media handlers have a `RegisterMeeting` verdict has its JoinResponse PARKED until every initial handler has acked or failed, or until the 8 s park deadline (`actors/join_park.rs::FIRST_JOIN_PARK_DEADLINE`, kept below the SDK's 15 s join deadline by a drift test). Normally that costs one in-cluster MC→MH round trip. Worst case is the deadline, which sits above the top 5 s bucket, so a deadline release lands in `+Inf`; a failing-but-answering MH releases after the pusher's retries (about 3 s plus RPC time). A p99 excursion from a dead or hung initial MH coincides with the WARN `Parked joins released without every initial media handler registered` (`release_reason` = `verdicts` | `deadline`, `unacked_handler_ids`) and the pusher's `RegisterMeeting retries exhausted` / `failed terminally` lines and non-`match` `mc_media_policy_pushes_total`. A parked join answered because its meeting ENDED (last leave, join window, close) is a `failure` with `error_type="teardown_in_progress"` (since the join-window devloop; the SDK re-joins through GC on it); `draining` is only for a parked join answered at MC-wide shutdown. The buckets are deliberately unchanged, for the same burn-rate reason.
- **Recorded in**: `connection.rs` measuring full join flow
- **Alert**: `MCHighJoinLatency` (info, p95 >2s for 5m, success only)
- **Dashboard**: MC Overview - Session Join Latency (P50/P95/P99) (Join Flow row)

### `mc_session_join_failures_total`
- **Expected-empty**: yes — every series is a join failure, so a healthy join path reads zero
- **Type**: Counter
- **Description**: Total session join failures by error type
- **Labels**:
  - `error_type`: Bounded by `McError` enum variants (e.g., `jwt_validation`, `internal`, `meeting_not_found`, `mc_capacity_exceeded`, `meeting_capacity_exceeded`, `identity_key_invalid`)
- **Cardinality**: Low (~20 error variants, bounded by `McError` enum)
- **Label-name note**: the label is `error_type`, **not** `reason`. `reason` is reserved by
  `docs/observability/label-taxonomy.md` for per-frame media-path drop reasons; this classifies a
  *service operation* failure. Do not "normalise" one into the other.
- **ADR-0036 media-path values** (story task 10):
  - `identity_key_invalid` — the joiner presented an `identity_public_key` whose length was
    **neither 0 nor exactly 32 bytes**. Covers short, long and oversized as ONE value deliberately:
    the client-facing message is byte-identical across all of them, and a per-cause label would be a
    server-side oracle for a distinction the wire deliberately hides. **Absent is NOT here** — length
    0 is admitted (the contract's NO KEY PUBLISHED state) and lands on
    `mc_join_identity_key_presence_total{presence="absent"}` below. So this value means a client sent
    a wrongly-encoded key, never that a client has not implemented the field.
  - `teardown_in_progress` (story 2 task 12) — the join named a meeting whose PREVIOUS incarnation
    MC is still releasing on its media handlers (the last participant left moments ago and MC's
    teardown has not finished). **The OPPOSITE investigation from `conflict`**: `conflict` rising
    means clients double-joining (a client defect, no server action); this rising means teardowns
    are slow or wedging and rejoins are being turned away (an MC or MH fault). Normally a window of
    milliseconds; the worst case is MC's `teardown_fence_hold_max_seconds` startup-line field.
    Rising together with `mc_media_push_quiesce_total{outcome="timed_out"}` is the signature of a
    wedged teardown (see the EndMeeting scenario in `docs/runbooks/mc-incident-response.md`). The
    WIRE code is the same `CONFLICT` as `conflict` — only this operator-facing label splits them.
    **Since the join-window devloop it also covers every join that reaches a meeting which is
    ENDING** (the actor decided to end — last leave, join window, close — but has not exited, or
    has exited and the join hit its closed mailbox or dropped reply). Those were `draining` or
    `internal` before. `draining` now means MC-wide shutdown only, and `internal` is no longer
    emitted for an ended meeting. An actor PANIC also surfaces here for a join that hits it; the
    panic itself is counted on `mc_actor_panics_total`.
  - `meeting_not_found` / `teardown_in_progress` **are retried by the SDK** (join-window devloop):
    on either, `MeetingSession.join()` re-runs GC `joinMeeting` (bounded, `JOIN_RETRY`: 4 attempts,
    equal jitter), which re-assigns once GC has processed `NotifyMeetingEnded`. Read a rise
    alongside `mc_meetings_ended_total{reason="join_window_expired"}`: there it is the expected
    window race, not a user-visible failure. A user sees it only if the retries run out, i.e. a
    teardown slower than the retry span (a slow or unreachable MH; bound
    `teardown_fence_hold_max_seconds`).
  - **`sender_id_space_exhausted` is RETIRED (story 2 task 9, R-16) and is never emitted.** It meant
    MC refused a joiner because the meeting's 65535 `sender_id`s were used up. MC now performs an
    immediate KEK-epoch reset instead — a new KEK plus a fresh namespace that excludes every id
    bound at that moment — and **the join succeeds**. The event is counted on
    `mc_meeting_kek_generated_total{trigger="sender_space_exhausted"}`, not here, and the value is no
    longer zero-initialised (a permanently-zero series would read as "checked, clean" for a
    condition that cannot occur).
- **Story 3 join-media values** (MC-A, extended 2026-10-25; zero-initialised). All reach the
  client as `ERROR_CODE_INVALID_REQUEST` with the one generic message "Invalid join request" — only
  this label splits them. All but `reconnect_publish_set_mismatch` are checked by
  `webtransport/connection.rs::validate_join_media` after the JWT, meeting binding and identity key
  and before admission, **in this order** (the first failing check wins):
  - `header_version_unsupported` — `capabilities.supported_header_versions` lacks the current
    media header version (3). **The "old SDK / stale bundle meets new MC" signal**: a pre-story v2
    SDK lands HERE, never on `publish_kind_invalid`. A rise correlates with a client rollback, a
    partial rollout or cached bundles.
  - `publish_kind_invalid` — `published_kinds` named `UNSPECIFIED`, `VIDEO_SCREEN`, an unknown value
    or a duplicate kind (whatever its `client_muted`). A client bug. (Empty is a legal
    receive-only join, judged by the neither-publish-nor-receive check.)
  - `receive_capability_invalid` — the join-carried `receive_capability` failed the declaration
    parser. A client bug. The specific cause is ALSO counted on
    `mc_media_receive_capability_declarations_total{outcome}` — two views of one event; **alert on
    this series only**.
  - `publishes_and_receives_nothing` — no publish kinds and zero slots, judged on the declaration
    AS SENT (before per-kind truncation). A client bug. The post-join equivalent is
    `mc_media_receive_capability_declarations_total{outcome="would_publish_and_receive_nothing"}`.
  - `reconnect_publish_set_mismatch` — an ADR-0023 reconnect presented a different publish set from
    the membership's (fixed at join); refused, never adopted. Recorded by the meeting actor
    (`actors/meeting.rs::handle_reconnect`). **Not production-reachable today**: actor-level
    reconnect is not yet wired to the WebTransport accept path, so a browser reconnect is a fresh
    join. Counted on the FAILURE side only (`record_join_refusal`): a successful actor-level
    reconnect increments nothing on `mc_session_joins_total`, so these refusals have no matching
    attempt in `MCHighJoinFailureRate`'s denominator. When reconnect is wired to the accept path the
    actor-side call MUST be removed in favour of the connection's `record_session_join`, or each
    refusal is counted twice.
- **Usage**: Diagnose join failure root causes, alert on specific failure patterns
- **Recorded in**: `connection.rs` on join failure only (and `actors/meeting.rs::handle_reconnect` for `reconnect_publish_set_mismatch`)
- **Alert**: Used indirectly via `MCHighJoinFailureRate` (this metric provides error type breakdown for diagnosis)
- **Dashboard**: MC Overview - Session Join Failures by Type (Join Flow row)

---

### `mc_meeting_assignments_total`
- **Type**: Counter
- **Description**: Outcome of every `AssignMeetingWithMh` RPC — MC's only meeting-admission entry
  point from GC.
- **Labels**:
  - `status`: `success` | `rejected` — **`success`, not `accepted`**, matching GC (see below)
  - `rejection_reason`: bounded by the `RejectionReason` proto enum — `none` (on `success`),
    `at_capacity`, `draining`, `unhealthy`, `invalid_request`, `unspecified`
- **Cardinality**: Low (2 × 6, and most combinations unreachable)
- **Mirrors GC deliberately**: `gc_mc_assignments_total{status, rejection_reason}` is the other end
  of this same RPC and uses the same label names and value spellings, per `label-taxonomy.md`
  §Shared Label Names. Read them side by side to turn "GC says MC rejected 5% of assignments" into
  "which reason, on which MC instance" without a log dig. **The success arm is `success`, GC's
  spelling — deliberately NOT `accepted`**, which is what `mc_webtransport_connections_total` uses:
  that metric measures connection admission, a different concept with no cross-service counterpart,
  whereas this one measures the same RPC GC already measures, and GC is the incumbent emitter. A
  responder querying `status="success"` against both series must not get a silently empty one on the
  MC side, and no guard could catch that because both spellings are canonical in the taxonomy.
  One deliberate difference remains: MC labels `invalid_request` as `status="rejected"`, GC as
  `status="error"` (from GC's side it is a fault in GC's own request). The `rejection_reason` values
  match, which is what makes the join work.
- **Reachability**: `at_capacity` reflects LIVE meetings (or the live-participant estimate) as of the live-meeting admission fix — decided in the meeting controller in the same turn as the insert; the refusal's WARN line carries `limit="meetings"|"participants"`, `live` and `max`. `draining` is emitted when the controller is shutting down (it was mis-mapped to `unhealthy` before).
- **Usage**: Attribute `GCMCAssignmentFailures` pages to an MC-side cause. Before this metric the
  RPC had no instrumentation at all, so a responder paged by that alert opened the MC dashboard and
  found nothing to look at.
- **Known limitation**: `unhealthy` conflates a Redis MH-assignment store failure with a
  `create_meeting` failure (which includes meeting-KEK generation). Only the MC log record
  distinguishes them — see `mc-incident-response.md` Scenario 6 root cause 6. Separating them means a
  third `RejectionReason` enum value, i.e. a proto change, not a second counter.
- **Recorded in**: `grpc/mc_service.rs`, at all four exit points of `assign_meeting_with_mh`
- **Alert**: None MC-side; the fleet condition is covered by GC's `GCMCAssignmentFailures`
- **Dashboard**: MC Overview - Meeting Assignment Outcomes (Join Flow row)

---

### `mc_join_identity_key_presence_total`
- **Type**: Counter
- **Description**: Whether each joiner reaching the join call published an Ed25519 identity signing key.
- **Labels**:
  - `presence`: `present` (exactly 32 bytes, published on the roster) | `absent` (empty — the
    contract's NO KEY PUBLISHED state, which MC admits)
- **Cardinality**: 2
- **Usage**: The **absent ratio**. MC admits participants that publish no identity key (ADR-0036 §4,
  `signaling.proto`), so "every client omits the key and nobody notices" must not be the silent
  steady state. `absent / (absent + present)` answers "are clients publishing keys?" directly.
- **Why both arms rather than an absent-only counter**: an absence-only series has no denominator, so
  a raw count of absent joins is unreadable without a separate join count to divide by — the same
  defect that disqualified `mc_meeting_kek_generated_total` as a missing-key signal. Follows the
  `mc_join_display_name_resolved_total{outcome}` precedent.
- **Does NOT count malformed keys.** A length other than 0 or 32 is refused at the trust boundary and
  lands on `mc_session_join_failures_total{error_type="identity_key_invalid"}`.
- **Denominator is join ATTEMPTS, not admissions** — recorded at the parse, before the join call, so
  a join that then fails on capacity, `sender_id` exhaustion, Conflict or Draining is still counted.
  **Chosen, not inherited**: the question is about the client population, so conditioning on
  server-side admission would answer a different question and would blank the series during exactly
  the incident an operator would consult it in. **Therefore `sum()` of this counter does NOT equal
  `mc_session_joins_total{status="success"}`** — do not treat the gap as a bug.
- **What it does not tell you**: whether anything downstream fails closed on a keyless participant.
  That obligation is the consumer's (drop frames, never "skip verification"), is owned by client, and
  is tracked in `docs/TODO.md`. A healthy-looking `absent` series is not evidence the consumer
  handles it.
- **Carries no participant and no meeting dimension** (ADR-0036 §11), and no key material.
- **Recorded in**: `webtransport/connection.rs`, after authentication and identity-key validation, before the join call — see the denominator note above
- **Dashboard**: MC Overview - Identity Key Presence (Join Flow row)

---

## Media-path label conventions (ADR-0036 §11)

**This catalog is the only home for which labels a media-path metric carries.** Any
change routes through here — never peer-to-peer between an emitter and a dashboard,
and never by editing a panel description to match a label somebody added. Nothing in
the tree compares a label key or a label value to anything: `dt-guard`'s
`application-metrics` and `dashboard-panels` validate metric **names** against code,
catalogs, dashboards and alerts, and `alert_rules.rs` pins an alert `expr`
byte-for-byte against its `alerts.md` entry, but **no guard reads a label roster**. A
roster written anywhere else decays silently and CI stays green.

Note the division of labour with `docs/observability/label-taxonomy.md`, because the
two are easy to conflate: a **shared label's** name, bounded value set, and the reason
it is bounded live in the taxonomy — it is the *first* home for a label that more than
one service emits. **Which labels a given metric carries** lives here. Neither is a
copy of the other.

### `media_kind` + `content_kind` — which MC series carry them, and which are kind-free on purpose (story 3 R-29; `content_kind` 2026-10-26)

What the labels are, their value sets and the projection from the wire `MediaKind` live
in `docs/observability/label-taxonomy.md` (the `media_kind` / `content_kind` rows and the
projection table). The Rust projection is `media_kind::KindLabels::from_proto`
(`AUDIO`->`audio`/`main`, `VIDEO_CAMERA`->`video`/`main`, `VIDEO_SCREEN`->`video`/`screen`,
`UNSPECIFIED`->no labels); a served kind's pair is `MediaKindLabel::labels()`, derived from
that one projection. Every recorder below takes a `KindLabels`, never a string or a bare
kind, so a call site cannot stamp `media_kind` without `content_kind` (all or none), and
`dt-guard metric-labels` (`kind_label_literal`) fails any kind value that is not a
projection `.label()` call. The kind always comes from MC's own state (a declared slot's
kind, a directive stream's kind, which mute entry a request names, the per-participant
server-mute flags), never from a client string. **No MC series carries `screen`**: no
served kind projects to it (`served_kind` refuses `VIDEO_SCREEN`) — see the projection, not
a count.

**Per-kind** (carry BOTH `media_kind` and `content_kind`): `mc_media_slot_states_total`,
`mc_media_send_targets_total`, `mc_media_receive_slot_cap`, `mc_media_mute_requests_total`,
`mc_media_server_mute_requests_total`, `mc_media_server_muted_sources`,
`mc_media_send_directive_withdrawals_total`. Every new label combination over the SERVED
pairs (`KindLabels::served()`: `audio`/`main`, `video`/`main`), `video` included, is
zero-initialised at startup; the receive-slot cap is instead SET at boot for both kinds
from the configured caps (a `video` reading of 0 is the R-26 lever, not a zero-init). So
**presence of an MC `media_kind="video", content_kind="main"` series says nothing about traffic.**
Env-tests do not read counter rises at all (`crates/env-tests/README.md` evidence rule):
`crates/env-tests/tests/32_media_metric_hygiene.rs` checks these families' presence and
label domain only; that the right kind's series moves is in-process
(`record_slot_state_carries_the_kind`, `record_send_targets_is_per_kind`).

**2026-10-26 — series identity, not traffic.** `content_kind` was added to every series
above: each is a NEW series at rollout, so `rate()` / `increase()` across the deploy
boundary and any alert `for:` timer reset. No traffic changed (every series reads `main`).
Queries name both labels (label-taxonomy.md §query rule).

**Kind-free on purpose — do not "fix" these by adding the label:**

| Series | Why there is no honest kind |
|---|---|
| `mc_media_send_directives_total` | A `SendDirective` is composed per participant across ALL its streams, and its failure outcomes (`assignment_failed`, `meeting_state_unavailable`, `handler_url_unresolved`, `unknown_stream_number`, `transport_mode_unspecified`) occur before any stream exists. The kind split for directive activity is on `mc_media_send_targets_total` (here) and `mc_media_send_directive_withdrawals_total{media_kind, content_kind, reason}`. |
| `mc_media_unreachable_senders_total`, `mc_media_not_yet_connected_senders_total` | Unreachability / not-yet-connected is a property of a SENDER relative to a subscriber's handlers or connection, not of a kind. |
| `mc_media_unmute_requests_total` | Its outcome (`relayed`, `not_server_muted`, `no_host_connected`, …) is decided ONCE per request across the kinds it names. A request refused for its kind list (empty, malformed, or naming an unpublished kind) is not counted here at all: it is on `mc_media_mute_requests_rejected_total{surface="unmute_request"}` (since 2026-10-25). |
| `mc_media_slot_view_emissions_total`, `mc_media_receive_capability_declarations_total`, `mc_media_refusal_replies_suppressed_total` | Per participant / per declaration / per reply, not per kind. |
| `mc_media_client_mute_fanouts_total` | One fan-out carries a participant's FULL mute snapshot, all four controls at once; it is counted per subject, not per kind. |
| `mc_media_mute_requests_rejected_total` | A request refused WHOLE for its kind list (empty, malformed, or naming a kind the subject does not publish) applied no kind, so there is no honest kind to label (story 3 MC-B; widened 2026-10-25). |
| Policy, binding, edge, settle, divergence, teardown and KEK families: `mc_media_policy_pushes_total`, `mc_media_policy_generation_adoptions_total`, `mc_media_sender_binding_responses_total`, `mc_media_handler_*` (heartbeat intake), `mc_media_edge_moves_total`, `mc_media_connect_settles_total`, `mc_media_connect_settle_window_seconds`, `mc_media_end_meeting_total`, `mc_media_push_quiesce_total`, `mc_media_teardown_fence_backstop_total`, `mc_meeting_kek_*`, `mc_meeting_sender_ids_issued_max` | No media-kind subject: they describe a meeting, handler, edge or key generation. |

### Declared, not yet carried: `content_kind`

| Label | State |
|---|---|
| `content_kind` | **Declared, not carried.** No media-path metric emits it today. Values in `label-taxonomy.md`. |

**Do not write a dashboard query or an alert that selects on it** — the selector would
match nothing and yield an empty series rather than an error.

### The transmit/receive convention

`direction` (`ingress` | `egress`) is carried **only where both directions exist on one
counter**. The convention itself — that it is pipeline-relative and never
participant-relative, why the `uplink`/`downlink` reading is barred, why it is admitted
on relay metrics at all, and the explicit statement that the acceptance **does not
generalise to the client's drop counter** — is stated once in
`docs/observability/label-taxonomy.md` §Permitted partner: `direction`. It is not
restated here, because a partial copy that dropped either of those last two clauses
would read as complete.

**Receive-only counters carry no `direction` label at all.** A direction label with one
possible value is a label that can only ever be wrong: it invites a selector that will
one day match nothing, and it implies a second direction that does not exist.

### What that means for MC

**MC carries no `direction` label on any media metric, and is not expected to grow
one.** This is not an omission. MC's transmit and receive paths are *separate metrics*,
each inherently single-direction — `mc_media_send_directives_total` versus
`mc_media_receive_capability_declarations_total` — so there is no MC counter on which
both directions exist. Per the convention above, the label is therefore absent by
construction.

Every MC media-path metric carries `key_custody=operator` (ADR-0036 §4) and **no meeting,
participant or stream identifier of any kind**, hashed or otherwise.


---

## Media Key Custody Metrics (ADR-0036 §4, §11)

Every series here carries `key_custody=operator` and NO meeting, participant, sender or generation
label (ADR-0036 §11). Nothing here is, or may be described as, a forward-secrecy, end-to-end or
zero-trust measure: MC generates and holds every KEK it issues.

### `mc_meeting_kek_generated_total`
- **Type**: Counter
- **Description**: Meeting key-encryption keys generated, by what caused them
- **Labels**:
  - `trigger`: `meeting_created` | `participant_left` | `sender_space_exhausted` (`media_admission::RotationTrigger::ALL`)
  - `key_custody`: single permitted value `operator`. Adding a second requires an ADR-0036 §4
    amendment — this is a *constraint*, not a snapshot of today's deployment.
- **Cardinality**: 3
- **The three values are NEVER summed into one rate.** They have different bounds and different alerts:
  - `meeting_created` — one per meeting actor. Alerted by nothing.
  - `participant_left` — the leave-debounced rotation, at most one per meeting per W. → `MCKekRotationStorm`.
  - `sender_space_exhausted` — the immediate KEK-epoch reset when a meeting's `sender_id` namespace runs out. Exempt from the debounce, bounded by the `sender_id` namespace (`NonZeroU16`, pinned to `media_protocol::frame::KEY_ID_SENDER_ID_BITS` in `media_admission/sender_id.rs`). → `MCKekEpochResetOnSenderIdExhaustion` (info).
- **Alert partition — a new `trigger` value MUST be classified into exactly one of the above.** The storm rule uses a POSITIVE selector (`trigger="participant_left"`), so an unclassified new value is **silently unalerted**. This is the one place in the KEK telemetry that trades fail-closed for semantic honesty: the storm threshold `2/W` is derived from the debounce and can never be approached by an arm the debounce does not govern, so a per-trigger storm series would read as coverage while being unable to fire.
- **No longer identically the meeting-creation count.** It was until story 2 task 9, when rotation landed; the `meeting_created` series still is.
- **THIS LABEL IS WHERE RECONNECT RE-ISSUE AND ROTATION ARE TOLD APART — the client cannot.** A reconnect re-issues the CURRENT KEK, generation and W without a rotation (`actors/meeting.rs`, the R-15 comment in the reconnect path), so it increments NO `trigger` here; a rotation increments `participant_left` or `sender_space_exhausted`. **They do NOT reach the client the same way** (corrected at story 2 task 16). A re-issue rides the JoinResponse-shaped reconnect result and counts as `dt_client_media_kek_updates_total{source="join_response"}`; a rotation is a `MeetingKekUpdate` push and counts as `source="kek_update"`. The client cannot tell a rotation's CAUSE, which is why this label carries it and the client keeps a DELIBERATE two-value vocabulary (`MEDIA_KEK_SOURCES` in `packages/sdk-core/src/media/setup/mediaMetrics.ts`; recorded in `docs/observability/metrics/client.md`). Do not add a third client `source` value to split them: the client does not have the information, and the split already exists here.
- **Still NOT a "missing key material" signal.** That condition is per-join and client-observed (`MCMediaMissingKeyMaterial`, on `dt_client_media_frames_dropped_total`).
- **Emits no key material and no generation.** A per-meeting generation series would be a membership-change trace. *Which* meeting is answered by the meeting actor's span.
- **Recorded in**: `actors/meeting.rs` at meeting-actor creation, `rotate_due` and the epoch reset in `handle_join`, via `observability/metrics.rs::record_meeting_kek_generated`
- **Alert**: `MCKekRotationStorm` (warning, `participant_left` only), `MCKekEpochResetOnSenderIdExhaustion` (info)
- **Dashboard**: MC Overview - Meeting KEK Issuance by Trigger (Join Flow row)

### `mc_meeting_kek_pushes_total`
- **Type**: Counter
- **Description**: One outcome per rostered recipient per KEK rotation (`MeetingKekUpdate`)
- **Labels**:
  - `outcome`: `delivered` | `dropped_outbound` | `participant_gone` | `actor_unavailable` | `timed_out` (`media_admission::KekPushOutcome::ALL`)
  - `key_custody`: `operator`
- **Cardinality**: 5
- **The five values are disjoint and each names a distinct remedy.** Only `participant_gone` is benign.
  - `delivered` — handed to the connection's outbound stream. **Not a client acknowledgement.**
  - `dropped_outbound` — the outbound stream channel was full or closed. Also on `mc_participant_outbound_messages_dropped_total{payload_kind="meeting_kek_update"}`.
  - `participant_gone` — rostered but no live connection (inside the reconnect grace period). **Benign**: a returning participant receives the current KEK, on reconnect re-issue or a fresh join.
  - `actor_unavailable` — the participant actor exited or its mailbox closed. `MCActorPanic` territory.
  - `timed_out` — handed to the mailbox and no answer within `KEK_PUSH_OUTCOME_TIMEOUT` (`media_admission/rotation.rs`). **Names the observable, not an inferred cause**: MC cannot tell a wedged actor from a lost reply or a slow turn. Read `mc_actor_mailbox_depth`; `MCHighMailboxDepthCritical` territory. Distinct from `actor_unavailable` because the remedy is.
- **Exactly one increment per recipient, including a silent one.** A recipient that never answers is recorded as `timed_out` rather than dropped from the tally — otherwise it would leave BOTH the numerator and the denominator of the failure ratio, and `MCKekPushFailureRate` would get *quieter* as more actors wedged.
- **The security residual this is the only control for:** a member whose push is not delivered never rotates its own transmit keys, so a departed participant keeps opening THAT member's media past W.
- **PER RECIPIENT, SO THIS IS THE SMALL-DENOMINATOR DETECTOR.** `MCMediaMissingKeyMaterial` is a FLEET-WIDE client ratio (`dt_client_media_frames_dropped_total` over `dt_client_media_frames_received_total`): one client in a hundred whose pushes always fail reads about 1% there forever and never crosses its threshold. This counter sees that one recipient's failed push directly, which is why the `MCMediaMissingKeyMaterial` rule comment in `infra/docker/prometheus/rules/mc-alerts.yaml` names it (with `MCClientKekConflictingKey` for the unwrap split) as that alert's compensating control. The client-side symptom of a failed push is `no_kek_for_generation`.
- **Recorded in**: `media_admission/rotation.rs::collect_push_outcomes` via `observability/metrics.rs::record_kek_push`
- **Alert**: `MCKekPushFailureRate` (warning; selects `outcome!~"delivered|participant_gone"` — negated so a value added later fails CLOSED into the alert; threshold and `for:` live in the rule, `infra/docker/prometheus/rules/mc-alerts.yaml`, and its `alerts.md` entry)
- **Dashboard**: MC Media - KEK Push Outcomes (KEK Lifecycle row)

### `mc_meeting_kek_rotation_failures_total`
- **Expected-empty**: yes — a healthy rotation path fails nothing, so this reads zero when healthy
- **Type**: Counter
- **Description**: KEK rotations that could not be performed. The KEK was left unchanged.
- **Labels**:
  - `reason`: `rng` | `generation_exhausted` (`media_admission::KekRotationFailed::ALL`)
  - `key_custody`: `operator`
- **Cardinality**: 2
- **The two reasons have OPPOSITE remedies** — the point of the label. `rng` (CSPRNG failure) is overwhelmingly the live arm and is retried after W. `generation_exhausted` (the `u16` KEK generation at its ceiling) is permanent for that meeting and `MCKekRotationOverdue` will not clear until it ends; at the W floor it takes ~22.7 days of uninterrupted rotation in one meeting, so it is effectively unreachable.
- **While either persists, the W bound is SUSPENDED, not delayed**: every departed participant keeps a KEK that opens all current media.
- **No alert of its own**: `MCKekRotationOverdue` is the page for a rotation that is not happening, and its description forks on this counter's `reason` FIRST.
- **Recorded in**: `actors/meeting.rs::rotation_failed` and the epoch reset in `handle_join` via `observability/metrics.rs::record_kek_rotation_failure`
- **Dashboard**: MC Media - KEK Rotation Failures (KEK Lifecycle row)

### `mc_meeting_kek_rotation_coalesced_leaves`
- **Type**: Histogram
- **Description**: Roster removals covered by one leave-triggered rotation
- **Labels**:
  - `key_custody`: `operator`
- **Buckets**: 1, 2, 3, 5, 10, 25, 50, 100 (its own matcher on its full name — never a shared `mc_meeting_kek` prefix, which would also catch the seconds histogram below)
- **Unit-last spelling (`_leaves`)** deliberately: the tree's first unitless histogram, and `_count` would collide with the histogram's own `_count` series.
- The debounce is measured from the OLDEST un-rotated departure and never reset by a later one, so a busy meeting folds several departures into one rotation per W.
- **Recorded in**: `actors/meeting.rs::rotate_due` (`participant_left` only)
- **Dashboard**: MC Media - KEK Departures Coalesced per Rotation (KEK Lifecycle row)

### `mc_meeting_kek_rotation_duration_seconds`
- **Type**: Histogram
- **Description**: From the rotation decision to the LAST per-recipient push outcome
- **Labels**:
  - `key_custody`: `operator`
- **Buckets**: its own full-name matcher in `observability/metrics.rs` (the bucket list lives there). The top bucket covers `KEK_PUSH_OUTCOME_TIMEOUT`, so a fully timed-out rotation lands in a real bucket rather than `+Inf`.
- Measures the window in which some members already hold the new key and others do not — the operationally meaningful quantity, not CSPRNG cost. Emitted even when recipients time out.
- **No alert and no SLO**: rotation latency is explicitly OPEN in `docs/observability/slos.md` (no number ratified; story 8).
- **Recorded in**: `media_admission/rotation.rs::collect_push_outcomes`
- **Dashboard**: MC Media - KEK Rotation Duration (KEK Lifecycle row)

### `mc_meeting_kek_rotation_pending_age_seconds`
- **Type**: Gauge
- **Description**: Age of the oldest un-rotated departure, as a MAXIMUM across live meetings
- **Labels**:
  - `key_custody`: `operator`
- **Cardinality**: 1
- **A maximum, sampled — not written by the actors.** A timer (`KEK_GAUGE_REFRESH_INTERVAL`, `media_admission/rotation.rs`) samples the times the meeting actors recorded. Last-writer-wins would let a healthy meeting's 0 erase an overdue meeting's age; event-driven writes would go stale; and sampling what the actors wrote means a WEDGED actor still ages. Zero at boot.
- **Cleared at rotation**, not when every push succeeds — one wedged recipient must not pin it (that is the push counter's job).
- While above zero, a departed participant still holds a working KEK: a **confidentiality** window, not a media-quality one.
- **`MCKekRotationOverdue` compares this gauge against `mc_meeting_kek_rotation_overdue_threshold_seconds` BARE** (`pending_age > overdue_threshold`, no `on()`, no arithmetic, no literal), so W never appears in PromQL.
- **LABEL-SET IDENTITY CAVEAT: the label set MUST stay identical to the overdue threshold's.** A bare binary operator matches series by their FULL label set, so a label added to one gauge and not the other (a new target label, a `key_custody` change on one side) makes `a > b` match nothing and the page silently never fires — absence, which reads as health. Both are emitted from `observability/metrics.rs` with the same `key_custody` pair and nothing else; change them together.
- **Recorded in**: `media_admission/rotation.rs::KekLifecycle::publish_fleet_gauges` (sampler task in `main.rs`)
- **Alert**: `MCKekRotationOverdue` (page)
- **Dashboard**: MC Media - KEK Rotation Pending Age vs Overdue Threshold (KEK Lifecycle row)

### `mc_meeting_kek_rotation_window_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: W, the rotation debounce window this pod enforces (`MC_KEK_ROTATION_DEBOUNCE_SECONDS`)
- **Labels**:
  - `key_custody`: `operator`
- **Cardinality**: 1
- **A CONFIG ECHO**, set once at boot from the SAME value the debounce timer and the `kek_rotation_debounce_seconds` wire field use (`Config::kek_lifecycle`), so the three cannot drift. It should equal the ConfigMap value on every MC pod; a mismatch is a stale ConfigMap or a pod that did not roll — for W a **security** fact, since W is the exposure bound on a departed participant.
- **IN SECONDS, like every other form of W — no unit conversion anywhere on the MC side.** The config key `MC_KEK_ROTATION_DEBOUNCE_SECONDS` parses to `Config::kek_rotation_debounce_seconds: u32` (`config.rs`, bounded by `MIN_KEK_ROTATION_DEBOUNCE_SECONDS`..=`MAX_KEK_ROTATION_DEBOUNCE_SECONDS`); `KekLifecycle` stores that `u32` as-is (`media_admission/rotation.rs`); the wire field `kek_rotation_debounce_seconds` (`uint32`, `signaling.proto`) is `KekLifecycle::window_seconds()`, the stored value itself; and this gauge is `window().as_secs_f64()`, a widening of the same seconds. The only unit change in the whole chain is inside the client's `deriveKekRetention`, which turns W/2 into milliseconds at the one place retention is computed.
- **No retention gauge exists, deliberately**: clients derive retention as `min(W/2, KEK_RETENTION_CEILING_MS)` with `KEK_RETENTION_FLOOR_MS` substituted when W is absent or zero (`packages/sdk-core/src/config/clientConfig.ts::deriveKekRetention`), so it would always be a function of this one. See `docs/observability/metrics/client.md` §No retention gauge.
- **Recorded in**: `main.rs` via `KekLifecycle::publish_config_gauges`
- **Dashboard**: MC Media - KEK Rotation Pending Age vs Overdue Threshold (KEK Lifecycle row)

### `mc_meeting_kek_rotation_overdue_threshold_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: W × `KEK_ROTATION_OVERDUE_MULTIPLIER` — the pending age above which `MCKekRotationOverdue` pages
- **Labels**:
  - `key_custody`: `operator`
- **Cardinality**: 1
- **Exists so the page compares two gauges with no arithmetic**, keeping W out of PromQL. The multiplier is a named Rust constant (`KEK_ROTATION_OVERDUE_MULTIPLIER` in `media_admission/rotation.rs`, compile-time asserted ≥ 2): at 1, healthy pending age reaches the threshold just before every rotation.
- **In seconds**, derived from the same stored W as the window gauge (`KekLifecycle::overdue_threshold`). Label-set identity with pending age is load-bearing — see the caveat on `mc_meeting_kek_rotation_pending_age_seconds`.
- **Recorded in**: `main.rs` via `KekLifecycle::publish_config_gauges`
- **Alert**: `MCKekRotationOverdue` (page) — the right-hand side of its bare comparison
- **Dashboard**: MC Media - KEK Rotation Pending Age vs Overdue Threshold (KEK Lifecycle row)

### `mc_meeting_sender_ids_issued_max`
- **Type**: Gauge
- **Description**: The highest `sender_id` namespace consumption across live meetings, in the current epoch
- **Labels**:
  - `key_custody`: `operator`
- **Cardinality**: 1
- **Cursor consumption, NOT admissions.** After an epoch reset the allocator's cursor runs past ids excluded by the reset's snapshot without issuing them, and counts them. That is the right quantity for namespace pressure — an excluded id genuinely is not available — but it is **not comparable to a join count**, and it resets at each epoch.
- **A maximum, not a sum**, so one meeting near a reset is not hidden behind fleet noise.
- **Flapper visibility, deliberately without an alert.** Flapper eviction does not ship; nothing bounds a flapping client's join-path cost, and this is how it is seen. Exhaustion self-repairs into an epoch reset, so a threshold alert here would fire on a healthy condition. The retired `MCSenderIdSpaceExhausted` is replaced by the info rule `MCKekEpochResetOnSenderIdExhaustion` on `mc_meeting_kek_generated_total{trigger="sender_space_exhausted"}`, whose description points here (retirement recorded in `docs/observability/alerts.md`).
- **A media-path series by decision** (`docs/observability/label-taxonomy.md` §R4): it observes no frame, but it is the ADR-0036 §2 sender-handle space, so it carries `key_custody` and no identity.
- **Recorded in**: `media_admission/rotation.rs::KekLifecycle::publish_fleet_gauges`
- **Dashboard**: MC Media - Sender ID Namespace Consumption (max) (KEK Lifecycle row)

---

## MH Communication Metrics

### `mc_register_meeting_total`
- **Type**: Counter
- **Description**: Total RegisterMeeting RPC attempts by outcome
- **Labels**:
  - `status`: RPC outcome (`success`, `error`, `handler_replaced`)
- **Cardinality**: Low (3 status values; zero-initialised)
- **`handler_replaced` is NOT a coordination failure** (story 4 MC-B1, ADR-0039 §7): the endpoint MC dialed answered as a DIFFERENT handler incarnation — expected on an ordinary in-place MH restart at a reused address. The registration fails for the dialed handler (nothing credited, the answering id never adopted; the push worker stops), its liveness is judged by heartbeats alone, and the expected/answering ids are on a WARN at `mc.grpc.mh_client`. `MCRegisterMeetingFailureRate` reads `status="error"` only. **Interim (this commit):** Until story 4 MC-B2 (detection) and MC-C (replacement) land, such a handler stays Registering — client-invisible — for that meeting, and every later push to it (each structural change re-tries) gets the same answer; the meeting runs on its other handlers, and a meeting whose ONLY handler hit this has no media until it is re-created or rejoined after replacement lands. A non-zero rate on new meetings outside an MH restart window is worth checking.
- **Usage**: Monitor MC→MH meeting registration reliability, detect MH connectivity issues
- **Recorded in**: `mh_client.rs` after RegisterMeeting RPC completes (constants `REGISTER_MEETING_STATUSES`)
- **Dashboard**: MC Overview - RegisterMeeting RPC Rate by Status (MH Coordination row)

### `mc_register_meeting_duration_seconds`
- **Type**: Histogram
- **Description**: RegisterMeeting RPC round-trip latency
- **Labels**: None
- **Buckets**: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000]
- **Cardinality**: 1 (no labels)
- **Usage**: Monitor MC→MH RPC latency, detect MH performance degradation
- **Recorded in**: `mh_client.rs` measuring full RPC round-trip
- **Dashboard**: MC Overview - RegisterMeeting RPC Latency (P50/P95/P99) (MH Coordination row)

## Media-Routing Control Plane Metrics (ADR-0036 §8, §11)

The push metric is emitted on **every** classified push outcome including
`match`, by `MhClient::register_meeting`'s confirm step. It carries no meeting
identifier, `sender_id`, `egress_stream_id` or generation number as a label
(ADR-0036 §11), and no `handler_id`: it is a per-incarnation
token (`mh-service` derives it from `HOSTNAME` plus a fresh UUID at process
start, and `MH_HANDLER_ID` is unset in all three MH manifests), so as a label it
would be one permanently-retained series per MH incarnation MC has ever pushed
to — worst under a crashloop, which is exactly when the metric must work. The
one-handler-versus-all-handlers triage query is answered from the `error!` line,
which does carry `handler_id`. Under ADR-0039 handler ids are per incarnation
by design, so the label never returns (ADR-0039 §8).

### `mc_media_policy_pushes_total`
- **Type**: Counter
- **Description**: Forwarding-policy pushes to an MH, classified by what the handler's reply proved (ADR-0036 §8)
- **Labels**:
  - `outcome`: `match`, `no_applied_generation`, `generation_mismatch`, `transport_mode_mismatch` (`handler_id_mismatch` RETIRED, story 4 MC-B1 — see below)
  - `key_custody`: single value `operator` (ADR-0036 §4 — MC can read media keys; that is accepted operator custody, never described as end-to-end)
- **Cardinality**: 4 (bounded at the type level by `PolicyPushOutcome::ALL`; a fifth value is a compile error)
- **Counts response evaluations, NOT meetings — with ONE exception.** A retried push contributes one sample per attempt; a terminal outcome exactly one. A divergence *ratio* over this denominator is therefore per-attempt, not per-meeting. The exception: an MC-restart floor on the FIRST confirm of a (meeting, handler) in an MC process is recorded on `mc_media_policy_generation_adoptions_total` INSTEAD (or here as `generation_mismatch` if adoption fails). **Total evaluated replies = `sum(mc_media_policy_pushes_total) + sum(mc_media_policy_generation_adoptions_total)`.**
- **This is the detection signal**; alert expressions read `outcome!="match"` (`MCMediaGenerationDivergence`). The live per-(meeting, handler) magnitude is `mc_media_handler_applied_sequence_lag`, observed on every heartbeat.
- **`handler_id_mismatch` — RETIRED (story 4 MC-B1). Version-skew only.** A reply from a different handler incarnation is no longer classified here: it fails the registration and is `mc_register_meeting_total{status="handler_replaced"}`. Its former carve-out (`outcome!~"match|handler_id_mismatch"`) is removed from all three sites together — the alert rule, this entry and `docs/runbooks/mc-deployment.md`'s post-deploy checklist. A non-zero value can only come from an MC image predating MC-B1, and under the negated selector it PAGES (roll the rule back with such an image).
- **`transport_mode_mismatch` is a PER-STREAM echo check** (story 3 MC-A). MC compares MH's `applied_source_streams` against every `source_streams` entry it sent (one per (sender, stream) in every participant's publish set), unconditionally (`media_routing/confirm.rs::first_echo_mismatch`). Three arms all map to this ONE existing outcome, at the same precedence, and still page via `MCMediaGenerationDivergence`: `absent_from_echo` (a sent stream MH did not echo), `echoed_unspecified` (echoed with no transport mode) and `mode_differs` (echoed with a different mode). Which arm and which stream are on the confirm-failure ERROR line ("MH did not confirm the forwarding policy") as fields `echo_arm` and `echo_stream_number` — **log fields only, never labels**, and no sender id. (`EgressStream.transport_mode` is no longer written; the edge's mode is derived from its source stream.)
- **Label key is `outcome`, not `status`**, matching MH's `mh_media_policy_applies_total{outcome,key_custody}` so both ends of one handshake sit side by side in a query.
- **Usage**: Detect a meeting whose forwarding policy MC could not confirm as live
- **Recorded in**: `grpc/mh_client.rs::confirm` via `observability/metrics.rs::record_media_policy_push` (and `media_routing/pusher.rs` for a FAILED restart-floor adoption, as `generation_mismatch`)
- **Dashboard**: MC Media - Media Policy Pushes by Outcome (Media Routing row)

### `mc_media_policy_generation_adoptions_total`
- **Type**: Counter
- **Description**: MC-restart generation floors: a restarted MC's first push to a live handler was answered with a HIGHER applied generation (the pre-restart MC's number), and MC adopted it as a floor and re-pushed strictly above it (ADR-0036 §8; story 2, OPS-16)
- **Labels**:
  - `outcome`: `adopted`, `superseded`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded at the type level by `FloorAdoption::ALL`
- **Increment boundary**: once per restart-floor reply NOT recorded on `mc_media_policy_pushes_total`, under one of two values. A reply is a restart floor only when its `outcome` is `generation_mismatch` with `applied > sent` AND this (meeting, handler) has had no confirmed push and no adopted floor in this MC process — the first-confirm discriminator (`MeetingProgramming::restart_floor_adoptable`). **Fail-closed**: a higher echo after any confirm (including the `u64::MAX` ratchet wedge) is not a restart floor and is recorded on `mc_media_policy_pushes_total{outcome="generation_mismatch"}`; so is a restart floor whose adoption FAILED. Both page on `MCMediaGenerationDivergence`.
- **THE TWO VALUES ARE NOT INTERCHANGEABLE, and only one has an upper bound.** `adopted` is the RECOVERY event: the floor was adopted and the content re-pushed above it, at most **one per (meeting, handler) per MC process** (the discriminator latches). `superseded` is ROUTINE COALESCING: the reply was discarded because a newer render was already published and is pushed in its place, so **no adoption happened**, the pair stays adoptable, and it has NO per-pair bound — under churn one pair can contribute several. A rising `superseded` rate means renders are arriving faster than pushes settle during a restart, which is ordinary. They are separate label values rather than one count because merging them would hide a churn rate inside a number a responder reads as "how many meetings recovered".
- **WHY THIS EXISTS: without it, every MC rollout with live meetings pages.** The restart floor is the expected shape of an MC restart under a live meeting, not a divergence. Recorded as `generation_mismatch` it fired `MCMediaGenerationDivergence` (`for: 0m`, `> 0`) once per rollout with live meetings, training oncall to wave through the page whose real subject is a handler that never installed a policy. Recording it HERE instead leaves the alert expression, `alerts.md` and the `mc-deployment.md` post-deploy gate unchanged — deliberately no subtraction, which would be fail-open at window boundaries and would make the page's existence conditional on this series existing.
- **WHY A SIBLING COUNTER, NOT A SIXTH `outcome` VALUE — this is the design, not an unfinished GSA edit.** The `outcome` vocabulary is canonical in `proto/dark_tower/internal/v1/internal.proto`, and each value exists "because some field on this response can fail in a way MC must act on". A restart floor is not a response-field failure: MH answered truthfully, and "MC adopted a floor" is MC's own decision about what to do next. Folding it into the proto enum would make the MC↔MH contract carry MC-internal control flow and would put the false page back.
- **NOT VISIBLE UNDER ANY `outcome` LABEL.** A responder splitting `mc_media_policy_pushes_total` by `outcome` after an MC restart sees a clean breakdown for this arm by design; read this counter alongside it.
- **Denominator**: total evaluated replies = `sum(mc_media_policy_pushes_total) + sum(mc_media_policy_generation_adoptions_total)` — summing **both** label values, which is what keeps the reconstruction exact.
- **Triage surface**: the WARN at `mc.register_meeting.trigger` ("Handler holds a newer policy generation than this MC issued ... adopting it as a floor"), carrying `sent_generation`, `applied_generation` and `adopted_generation`. A rise here during an MC rollout is expected, one per live (meeting, handler); a rise with NO MC restart is not — investigate as a second MC programming the same meeting.
- **Recorded in**: `media_routing/pusher.rs::push_until_settled` via `observability/metrics.rs::record_policy_generation_adoption`; zero-initialised at boot
- **Dashboard**: MC Media - Policy Generation Floor Adoptions (Media Routing row)

### `mc_media_sender_binding_responses_total`
- **Type**: Counter
- **Description**: Whether MC could resolve a participant's `sender_id` for the Media Handler that asked, and if not, why (ADR-0036 §2, §4; R-15)
- **Labels**:
  - `outcome`: `resolved`, `meeting_unknown`, `participant_unknown`, `user_ambiguous`, `refused` (`registry_full` RETIRED, story 2 task 20 — see below)
  - `key_custody`: single value `operator` (ADR-0036 §4 — MC can read media keys; that is accepted operator custody, never described as end-to-end)
- **Cardinality**: bounded at the type level by `SenderBindingOutcome::ALL`. **Deliberately no restated integer** — the list above is the operator-facing artifact and a second encoding of its length only rots. (This number drifted four times during the devloop that added the metric; the compile-checked length in `ALL: [Self; N]` is the guard, a prose count is an unchecked copy.)
- **Increment boundary**: once per `NotifyParticipantConnected` **response MC emits**, on every path that produces a response. If the RPC fails before a response is formed, nothing increments here — that population is MH's `mh_media_session_starts_total{outcome="declined_mc_unavailable"}` plus MC's transport-level metrics.
- **THE `sender_id` VALUE IS NEVER A LABEL.** ADR-0036 §11 bars it as a per-participant metric dimension, span attribute or structured log field. The bounded `outcome` token carries every bit of triage signal the value would, at the `SenderBindingOutcome::ALL` cardinality instead of 65535.
- **Why this is NOT redundant with MH's counter — read this before deleting either.** MH observes only `sender_id == 0` and **structurally cannot** tell which unresolved outcome produced it; its `mh_media_session_starts_total{outcome="declined_no_sender_binding"}` is the **union of MC's `0`-answering outcomes**: `meeting_unknown` (routing/registration fault, remedy in the MC↔MH registration path), `participant_unknown` (join race — **self-clearing**), `user_ambiguous` (one user, two roster entries — **never self-clears, and reconnecting CAUSES it**). Only MC can split them. **This series therefore carries strictly more information than any function of the MH series.** The values are named rather than counted deliberately: a restated count is an unchecked copy that goes stale on the next addition, while naming them cannot.
- **The discriminator for this whole vocabulary is REMEDY, not cause.** Two of the four values exist as separate series because acting on a neighbour's remedy would be wrong or harmful, not because their causes differ. When adding a value, the question is "does a responder do something different?", not "is this a distinct cause?".
- **`user_ambiguous`: the folded label would have been actively harmful, which is why it is separate.** MC mints a fresh `participant_id` per join and does not bar a second join, so **a user who reconnects produces a second roster entry for the same `sub`**. If this were folded into `participant_unknown`, the union's documented remedy is "benign race — reconnect", and following that instruction on this cause **converts a transient failure into a permanent one**. This is not merely two remedies in one series; it is a series whose documented remedy is *harmful* for one of its members.
- **`user_ambiguous` is NOT resolved by `connection_id`** (story 2 task 20). `connection_id` distinguishes MH CONNECTIONS; this ambiguity is between two MC roster ENTRIES (joins) behind one token `sub`, and MC cannot map an MH connection to one of its own joins. The remedy has one home: `docs/TODO.md` §Media Path Obligations, "`user_ambiguous` has no operator remedy". Since task 20 the same fail-closed rule also governs connectivity: an ambiguous `sub` records connectivity for NO entry (counted `mc_mh_notifications_unapplied_total{reason="user_ambiguous"}`).
- **`refused` — the binding gate** (story 4 MC-B1, ADR-0039 §6): answered `0` BEFORE any roster lookup, and nothing recorded. Three causes — a handler never in the meeting's set, a removed handler, or an empty `connection_id`; the split is `mc_mh_notifications_unapplied_total{reason=handler_not_in_set|connection_id_missing}`. Not a join race: a removed handler's sessions are refused for the meeting's life.
- **`registry_full` — RETIRED (story 2 task 20). Version-skew only.** It counted the per-meeting `MhConnectionRegistry` cap declining a binding. The registry and its cap are gone: participant connectivity now lives in the meeting actor, bounded structurally (roster × the meeting's handler set × a small per-handler key bound), and MC never declines a binding for capacity. A non-zero value can only come from an MC image predating the retirement during a rolling deploy — **not a capacity signal; there is no cap to raise.** The actor's own bound refuses a surplus *connection key* without touching the binding, on `mc_mh_notifications_unapplied_total{reason="connection_bound_refused"}`.
- **Shared denominator, recorded so it is not alerted on twice.** This increments on the same path as `record_mh_notification("connected")`, after the same validation gate, so `sum(mc_media_sender_binding_responses_total)` equals `mc_mh_notifications_received_total{event_type="connected"}` **by construction**. Not duplication — this one carries the resolution dimension the other lacks — but two series encoding one count invite either a double alert or the deletion of the wrong one.
- **Label key is `outcome`, not `status`**, matching the sibling `mc_media_policy_pushes_total` and MH's counterpart so both ends of one handshake sit side by side in a query.
- **Usage**: Detect a participant MC cannot bind for MH — and distinguish a routing fault from a join race, which MH alone cannot
- **Recorded in**: `grpc/media_coordination.rs::notify_participant_connected` via `observability/metrics.rs::record_sender_binding_response`
- **Dashboard**: MC Media - Sender Binding Responses by Outcome (Media Routing row)

### `mc_media_generation_divergence`
- **RETIRED (story 4 MC-B1). Version-skew only.** The pod-level last-write-wins gauge is deleted; its job (how far behind is a handler) is now `mc_media_handler_applied_sequence_lag`, per (meeting, handler) per heartbeat. A series seen during a rollout comes from an MC image predating MC-B1.

## Client-Facing Media Signalling Metrics (ADR-0036 §5, §6, §11)

MC's client-facing half of the media path: the client declares what it can
decode, MC composes what it must produce and what will fill its slots.

**Identity rules, stated at the width MC actually keeps them.** An invariant
claimed more strongly than it is held is worse than none: the next person
auditing ADR-0036 §11 against this catalog would conclude something false and
then have to relitigate which of the two is the defect.

- **Meeting identifier** (raw or hashed) — barred from metric **labels** and
  **span attributes**. **Not barred from logs.** §11's flat prohibition is scoped
  to metrics, and MC's connection-lifecycle logs carry `meeting_id` by
  convention throughout; the media-signalling WARNs and ERRORs in
  `actors/meeting_media.rs` (where composition and emission now live) and the
  remaining media-signalling logs in `webtransport/connection.rs` carry it
  deliberately, because it is what makes the context-unavailable WARN
  actionable at all.
- **Participant id and stream identity** — `slot_id`, `sender_id`, stream
  number, `switch_command_id` — barred from labels, span attributes **and**
  logs. These are the per-frame/per-stream dimensions §11's log bullet names.

Every label domain is an exhaustive `match` over a Rust enum with an `ALL`
constant, so a new value is a compile error rather than an unbounded series. There is deliberately
no `#[instrument]` anywhere in `media_signaling`: its functions take
`SlotId`/`SenderId`/`&ReceiveCapability` parameters that an auto-instrumented
span would record as attributes, on a surface no guard covers.

**Scrape periodicity**: MC is scraped at the `mc-service` job's own per-job `scrape_interval` in `infra/kubernetes/observability/prometheus.yml`, the authoritative config (R-36; see `docs/observability/dashboard-conventions.md` §Periodicity). Cite the key, never a number.

### `mc_media_receive_capability_declarations_total`
- **Type**: Counter
- **Description**: Client receive-capability declarations, by disposition (ADR-0036 §6)
- **Labels**:
  - `outcome`: `accepted`, `accepted_unchanged`, `duplicate_slot_id`, `slot_id_out_of_range`, `pinned_sender_id_zero`, `pinned_sender_id_out_of_range`, `media_kind_unspecified`, `media_kind_unsupported`, `would_publish_and_receive_nothing`, `declaration_budget_exhausted`
  - `key_custody`: single value `operator` (ADR-0036 §4 — MC can read media keys; that is accepted operator custody, never described as end-to-end)
- **Cardinality**: 10 (bounded at the type level by `CapabilityOutcome::ALL`; an eleventh value is a compile error)
- **This metric PARTITIONS declarations.** Every declaration lands in exactly one bucket of exactly one metric. A rejection reported on some other series would silently break that relationship — which is why the identical-re-declaration no-op is *counted* rather than dropped. (`slot_count_over_cap` is **retired in story 3 MC-A**: an over-cap declaration is no longer rejected — each kind is truncated to its own cap and the excess slots are reported `SLOT_STATE_UNAVAILABLE`, counted on `mc_media_slot_states_total{slot_state="unavailable"}`. There is no truncation counter. A dashboard or runbook naming `slot_count_over_cap` is stale.)
- **A join-carried declaration is counted twice, on purpose — two views of one event.** The initial `receive_capability` rides the `JoinRequest`; when it fails the parser the join is refused as `mc_session_join_failures_total{error_type="receive_capability_invalid"}` AND the specific cause is counted here. **Alert on the join series only**; read this one for the cause.
- **THE SUCCESS SET IS `{accepted, accepted_unchanged}`.** The failure predicate is `outcome!~"accepted|accepted_unchanged"`. Same shape as `mc_media_send_directives_total`'s `{emitted, emitted_empty_targets}`: one pattern across both metrics in this family — the success set is the prefix-shared pair, the failure predicate is the negated alternation.
- **PERMANENT — no revert trigger.** This alternation is a correct, permanent classification, not a defect workaround. If you have seen a similar-looking alternation elsewhere in this catalog that carries a revert trigger, that one is a temporary carve-out and this is not; do not fold them together, and do not strip this alternation as part of any cleanup.
- **`accepted` ALONE means "declarations MC acted on", and that distinction is a security property.** `accepted_unchanged` records a re-declaration identical to the one already in force: MC does no work and sends nothing. It is therefore **client-inflatable at near-zero server cost**, and **must not appear in the denominator of any ratio a client has an incentive to deflate** — a rejection ratio computed over it is an evadable alert. Use `accepted` alone as that denominator. There is no alert on this metric today, which is exactly why the rule is written down now rather than discovered by whoever builds one.
- **A non-zero `accepted_unchanged` is also real information**: a sustained rate means a client is re-declaring pointlessly.
- **Rejection is always WHOLE-DECLARATION.** MC never accepts a prefix, never applies last-write-wins to a duplicate, and never clamps an out-of-range id.
- **Remedies differ by value:**
  - `duplicate_slot_id`, `slot_id_out_of_range`, `pinned_sender_id_zero`, `pinned_sender_id_out_of_range`, `media_kind_unsupported`, `would_publish_and_receive_nothing` — **client defects.** Fix the client. `media_kind_unsupported` is a slot naming a real kind this story does not serve (`MEDIA_KIND_VIDEO_SCREEN`) — rejected, never accepted-and-ignored (R-2). `would_publish_and_receive_nothing` is a redeclaration that would leave a receive-only participant receiving nothing (judged on the declaration as sent): **a refusal, not a success** — the previous declaration stays in force; the join-time equivalent is `mc_session_join_failures_total{error_type="publishes_and_receives_nothing"}`. Over-cap is not here: the SDK no longer refuses an over-cap declaration locally (story 3 C-A1; MC is the only authority) and MC truncates each kind to its own cap (`MC_MAX_AUDIO_RECEIVE_SLOTS` / `MC_MAX_VIDEO_RECEIVE_SLOTS`, read on `mc_media_receive_slot_cap`), reporting the excess `unavailable` on `mc_media_slot_states_total`.
  - `media_kind_unspecified` — a slot left `media_kind` unset or named a value outside the enum. **Since story 3 MC-A this is a v3-client defect, not version skew.** The proto's zero is what a pre-ADR-0036 peer's `AUDIO = 0` decodes to, but the join's header-version gate (`validate_join_media`) now refuses such a peer first, as `mc_session_join_failures_total{error_type="header_version_unsupported"}`, before the capability is parsed. So read skew on that join series, not here. *(Corrected 2026-10-24, story 3 OPS-B, raised by @meeting-controller: this previously said "read version skew first".)*
  - (`slot_id_not_planned` — **retired in story 2.** It rejected audio in a slot MC had not planned, because story 1 fixed the egress slot at the join-time push before a client could declare. Since story 2 declared audio slots are the assignment's INPUT, so no well-formed declaration can miss a plan and the value no longer exists. A story-1-era runbook or dashboard naming it is stale.)
  - `declaration_budget_exhausted` — a client re-declaring more than `MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS` times on one connection: a client bug or an attack. Since story 2 an ACCEPTED distinct declaration is a structural change (re-render, re-push, re-emit to every declared participant), which is exactly why this budget exists.
- **Logging**: every rejection increments this counter; the WARN fires **once per connection**, carries the outcome token, and never carries the offending `slot_id`/`pinned_sender_id` value.
- **Usage**: Are clients' capability declarations landing, and if not, whose bug is it?
- **Recorded in**: `webtransport/connection.rs::handle_receive_capability` via `observability/metrics.rs::record_receive_capability`. Only `accepted` declarations reach the meeting actor (`MeetingActorHandle::register_receive_capability`); every rejection is decided connection-side.
- **Dashboard**: MC Media - Receive Capability Declarations by Outcome (Client Media Signalling row)

### `mc_media_send_directives_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MCMediaSendDirectiveDefect` (page) and `MCMediaSendDirectiveFailures` (warning); classes in `DirectiveOutcome::alert_class()`.
- **Type**: Counter
- **Description**: Send-directive compositions, by disposition (ADR-0036 §5)
- **Labels**:
  - `outcome`: `emitted`, `emitted_empty_targets`, `unknown_stream_number`, `transport_mode_unspecified`, `handler_url_unresolved`, `meeting_state_unavailable`, `assignment_failed`
  - `key_custody`: single value `operator`
  - **No `media_kind` — deliberately** (§`media_kind` above: composed per participant before any stream exists).
- **Cardinality**: bounded at the type level by `DirectiveOutcome::ALL`. Deliberately no restated integer — the list above is the operator-facing artifact and a second encoding of its length only rots.
- **THE SUCCESS SET IS `{emitted, emitted_empty_targets}`, NOT `{emitted}`.** ADR-0036 §5 makes an empty target set a *specified success* — "A target set may be empty. That means send nothing." A failure predicate must read `outcome!~"emitted|emitted_empty_targets"`; `outcome!="emitted"` would page on a legal state. **`emitted_empty_targets` is ROUTINE**: a solo participant, a participant nobody holds in a slot, a participant server-muted on every kind it publishes (story 3 MC-B: a server mute withdraws that kind's directive; per-kind withdrawals by cause are on `mc_media_send_directive_withdrawals_total{reason}`), and a participant not yet connected to any handler (or still inside its connect settle window) is directed to send nothing — and is re-sent a non-empty directive the moment someone starts holding it. **"Holds" means shares a CONNECTED handler with** (story 2 task 20, ADR-0036 §9) — not "was placed on the same handler", which was task 6's meaning and is retired. **Frequency shift:** under task 6's round-robin placement this was routine in every split two-person meeting; under the edge model an all-connected meeting co-locates, so it collapses back to solo participants, unheld participants and the settle window. It stays a success either way; only the expected magnitude dropped. A target set now names EVERY handler owning one of the sender's edges, so a single directive may carry several targets (`mc_media_send_targets_total`).
- **PERMANENT — no revert trigger.** This alternation is a correct, permanent classification grounded in ADR-0036 §5, not a workaround. (`mc_media_policy_pushes_total` once carried a superficially identical *temporary* carve-out, retired in story 4 MC-B1; **the two shared a shape and nothing else.**) Do not strip this alternation as part of any cleanup: doing so starts paging on a routine success while appearing to complete a documented task.
- **MC defects vs environmental — the alert classes live in ONE home: `DirectiveOutcome::alert_class()` (`crates/mc-service/src/media_signaling/outcome.rs`, test module; an exhaustive, wildcard-free match, pinned to the rules by a unit test). Rules: `MCMediaSendDirectiveDefect` (page, the defect class) and `MCMediaSendDirectiveFailures` (warning, negated: the environmental class and any token nobody classified) in `infra/docker/prometheus/rules/mc-alerts.yaml`.** The partition is deliberately not restated here. Per-token meaning: `unknown_stream_number` (a forwarding plan named a stream number MC has no policy entry for, or named this publisher on a kind its publish set does not contain), `transport_mode_unspecified` (a plan carried no transport mode; MC fails closed rather than defaulting to datagram), `handler_url_unresolved` (every `handler_ref` on a `SendTarget` or `StreamAssignment` comes from one Active-only lookup of the meeting's `MeetingHandlers`, the view `MediaHandlerSet` is projected from — the edge's owning handler is only ever an Active member, because routing admits only Active members — so a miss cannot happen by construction; it fails CLOSED — nothing is emitted for that participant, never an `ACTIVE` slot or a send target with a non-member ref; the label value keeps its name, a rename would add a series) and `assignment_failed` (**an MC defect, not environmental — reclassified at story 3 OBS-B**: reachable only after the slot render fails, whose only error is unreachable from valid input, and then MEETING-WIDE until the membership changes) all indicate a bug when non-zero. `meeting_state_unavailable` is the only environmental value: a post-join capability re-declaration the meeting actor did not register (actor gone, usually a meeting ending, or the participant already left; recorded only in `webtransport/connection.rs::handle_receive_capability`). The previous declaration and view stay in force; the shipped SDK never re-declares, so with it this is near-unreachable. (`no_planned_egress_slot`, story 1's join-time "MC planned no slot for you", is retired: declared slots are now the assignment's input.)
- **Recorded by the MEETING ACTOR — failures on every composition, successes only on CHANGE.** Compositions are triggered by the participant's own actions and by a PEER's join, leave, declaration or mute (which the participant's own connection never sees); plus the connection's own record of a post-join re-declaration the actor did not register (`meeting_state_unavailable`). There is no join-time recording site. A composition FAILURE records its stage unconditionally, so every reason MC did not **compose** a directive lands on this one series. A SUCCESSFUL composition records `emitted`/`emitted_empty_targets` only when the directive CHANGED (see below); an unchanged recomposition records nothing. Under the story-2 model a roster change recomposes everyone but changes only some directives, so the `emitted` rate is well below the composition rate.
- **A failure RATIO over this series overstates the failure rate.** Its denominator excludes successful-but-unchanged compositions (never recorded) while failures are recorded every time. No alert divides by it (both rules are `increase(...[15m]) > 0` occurrence rules); if one is added, it must not treat `sum()` as "compositions".
- **Failure values are DISJOINT BY CONSTRUCTION.** Composition is sequential stages — render the slot table, resolve handler urls, build streams — and the first failing stage returns its own value. An assignment failure can never also be reported as an unresolved handler url, because url resolution is never reached.
- **`emitted` MEANS COMPOSED, NOT DELIVERED.** It fires when the actor sends a CHANGED directive, before the two delivery hops, each covered by a different series:
  1. the meeting-actor → participant-handle send — mailbox **CLOSED** (participant actor gone): `mc_media_slot_view_emissions_total{outcome="delivery_failed"}` (counted since story 2; previously a WARN only).
  2. the participant actor's stream `try_send` — channel **FULL**: `mc_participant_outbound_messages_dropped_total{payload_kind="signaling_raw"}`.
  So a healthy `emitted` alongside a non-zero value on either of those is the shape of "MC composed a directive the client never received".
- **Only CHANGED directives are emitted.** The actor retains each declared participant's last directive and sends a new one only when it differs, so the `emitted` rate tracks target-set changes (someone starts or stops holding this participant), not structural churn.
- **Usage**: Is MC actually directing clients to send, and when it silently is not, why?
- **Recorded in**: `actors/meeting_media.rs::flush_one` (every failed composition; every CHANGED successful one) and `webtransport/connection.rs::handle_receive_capability` (`meeting_state_unavailable` when the actor cannot register a declaration), both via `observability/metrics.rs::record_send_directive`
- **Dashboard**: MC Media - Send Directives by Outcome (Client Media Signalling row)

### `mc_media_slot_states_total`
- **Type**: Counter
- **Description**: Slot states conveyed to subscribers (ADR-0036 §6)
- **Labels**:
  - `slot_state`: `unspecified`, `active`, `withheld_by_congestion`, `fewer_sources_than_slots`, `source_unreachable`, `switch_pending`, `avatar_no_video`, `unavailable`, `avatar_client_muted`, `avatar_server_muted` (the story-3 flat-enum values, in the domain since P1, emitted since MC-A). Story 2's `source_muted` LEFT the domain on 2026-10-23 with its wire value (`SLOT_STATE_SOURCE_MUTED` deleted and reserved by MC-B): the series is now ABSENT, not flat, and no query may select it.
  - `media_kind`: `audio`, `video`; `content_kind`: `main` (served kinds; `KindLabels::served()`; SSoT the `media_kind` / `content_kind` rows of `docs/observability/label-taxonomy.md`)
  - `key_custody`: single value `operator`
- **Cardinality**: bounded at the type level by the proto `SlotState` enum, mirrored exhaustively by `media_signaling::slot_state_label`, x 2 served label pairs; the full `SLOT_STATES x KindLabels::served()` cross product is zero-initialised. `media_kind` is the DECLARED SLOT's kind (carried on the parsed `DeclaredSlot`), never a frame's. Both kinds move.
- **The bucketed slot-state signal ADR-0036 §11 mandates**, joined to no identity: it answers *how many and how bad*; **MC's own assignment state answers *who***, at investigation time, in a system that legitimately holds that mapping. There is no per-slot series and must not be one.
- **The label domain MIRRORS THE WIRE ENUM EXHAUSTIVELY** — every named `SlotState` variant, not only the ones MC can reach today. A hand-picked subset needs editing the moment §7 makes `switch_pending` live, and a `SLOT_STATE_UNSPECIFIED` reaching the wire is an MC defect that must be *visible* rather than absent. Keeping the vocabulary identical to the wire's is also what makes this distribution comparable with the client's.
- **Emitted since story 3 MC-A**: `active`, `avatar_no_video`, `avatar_client_muted`, `avatar_server_muted`, `fewer_sources_than_slots`, `unavailable`. (`source_muted` is gone from the domain: an image that still emits it predates the story-3 cutover.)
  - `unavailable` — the slot was truncated by its kind's cap (`MC_MAX_AUDIO_RECEIVE_SLOTS` / `MC_MAX_VIDEO_RECEIVE_SLOTS`; see `mc_media_receive_slot_cap`). Permanent for that declaration; with `MC_MAX_VIDEO_RECEIVE_SLOTS=0` (the R-26 lever) every `video` slot reads `unavailable`. There is no separate truncation counter: this cell IS the over-cap signal.
  - `avatar_no_video` — a `video` slot whose occupant publishes no video. **Takes precedence over any mute**; names the occupant, carries `handler_ref` 0 (no edge). Audio never uses it.
  - `avatar_server_muted` / `avatar_client_muted` — the occupant is muted for that slot's kind; **server wins** over client. A mute avatar keeps the edge's handler url (the edge still exists, so a resume needs no reconnect).
  - `active` — audio names the sender; **live video names no sender** (R-5: the verified key-id sender does).
- **Every declared-but-unfilled (kept) slot is `fewer_sources_than_slots`** — a solo participant (loopback is removed, R-3), a meeting smaller than N, a participant sharing a connected handler with too few peers, and every slot of a participant not yet connected. `source_unreachable` stays **unemitted** under the story-2 edge model: a participant the subscriber shares NO connected handler with consumes no slot and is named in `StreamAssignments.unreachable_sender_ids` instead (see `mc_media_unreachable_senders_total`); the state is reserved for a PINNED source with which the subscriber shares no connected handler, which static fill cannot produce. It stays in the label domain because the domain mirrors the wire. `withheld_by_congestion` is MH-observed (§6) and arrives with the slot-state notification; `switch_pending` arrives with §7 switching. `zero_requested` is **gone from the domain**: the proto reserved `SLOT_STATE_ZERO_REQUESTED` on 2026-10-13 as unemittable (a subscriber declaring zero slots of a kind owns no slot id to echo), closing the `docs/TODO.md` question; its reasoning lives at the `reserved` lines of `SlotState`.
- **Mute is now split by cause on the slot state** (`avatar_client_muted` vs `avatar_server_muted`; story 2's single `source_muted` covered both and is deleted). A client mute does **not** withdraw that source's send directive — the stream is PAUSED at MH; an `avatar_client_muted`/`active` oscillation with a flat `mc_media_send_directives_total` is the healthy shape. A SERVER mute does withdraw it: `avatar_server_muted` at the holders pairs with `mc_media_send_directive_withdrawals_total{reason="server_muted"}` +1 for that kind (when the stream was watched).
- **THIS COUNTER IS PER-EMISSION, AND EMISSIONS ARE BOTH CLIENT- AND SERVER-DRIVEN.** One increment per declared slot per `StreamAssignments` the actor actually SENDS (only changed views are sent). Since story 2 the actor re-emits on a PEER's join, leave, declaration or mute change (either kind since story 3), not only on the subscriber's own declaration, so the distribution is weighted by meeting churn as well as by any one client. **Any SLO or ratio built on it must be per-connection-normalised.**
  - The client-driven share is bounded: mute-driven re-emits are rate-limited per connection (`mc_media_mute_requests_total{outcome="rate_limited"}`), a video toggle by a non-video publisher changes nothing, and each re-emit reaches only the subscribers HOLDING the muted source. The server-driven share is bounded per meeting by the actor's per-turn flush bound (`mc_media_slot_view_emissions_total{outcome="deferred"}`).
- **Usage**: How many slots are filled versus dark, and in what way
- **Recorded in**: `actors/meeting_media.rs::flush_one` via `observability/metrics.rs::record_slot_state`
- **Dashboard**: MC Media - Slot States (Client Media Signalling row)

### `mc_media_mute_requests_total`
- **Type**: Counter
- **Description**: Client `MuteRequest` dispositions (ADR-0036 §5 client mute)
- **Labels**:
  - `outcome`: `applied`, `unchanged`, `rate_limited`, `actor_unavailable` (`applied_no_recompose`, unreachable since MC-A, was removed by MC-B on 2026-10-23; `not_published` MOVED on 2026-10-25 to `mc_media_mute_requests_rejected_total{reason="not_published"}`: both series are now absent here)
  - `media_kind`: `audio`, `video`; `content_kind`: `main` (served kinds; `KindLabels::served()`; SSoT the `media_kind` / `content_kind` rows of `docs/observability/label-taxonomy.md`)
  - `key_custody`: single value `operator`
- **Cardinality**: bounded at the type level by `MuteOutcome::ALL` x `KindLabels::served()`, zero-initialised as the full cross product
- **COUNTING UNIT: one increment per (request, NAMED kind)**, not per request. A per-kind field ABSENT on the wire means "that kind unchanged" and is not counted; the SDK names only the kind it changed. **Counting-unit changes, none a traffic change:** story 3 OBS-A roughly DOUBLED every rate here (an interim in which MC applied and counted both kinds on every request), MC-B (2026-10-23) roughly HALVED it again (only named kinds count), and the story 3 R-15 fix (2026-10-24) added one `applied` per PUBLISHED kind per JOIN (the SDK's post-join report). **A fourth change, 2026-10-25 (ADR-0036 §5 amendment of that date), none a traffic change: `applied` no longer rises with join rate** -- the join's `published_kinds` carries the initial state, so there is no post-join report (the SDK's join-window catch-up sends only a kind toggled between building the JoinRequest and Joined, normally nothing). In the same change `not_published` MOVED to `mc_media_mute_requests_rejected_total{reason="not_published"}`, and a request naming a published kind plus an unpublished one, which used to count `applied` for the published kind, is now refused WHOLE and counts NOTHING here. A reconnect's declared client mute is not a `MuteRequest` and is not counted here (it does count a fan-out when it changes something; not production-reachable). Compare against last week accordingly. A request refused for its kind list (empty, malformed, or naming an unpublished kind) is not counted here: it is counted on `mc_media_mute_requests_rejected_total{surface="client_mute"}`. Request-level outcomes (`unchanged` short-circuit, `rate_limited`, `actor_unavailable`) count once per named kind; all run AFTER the kind-list check. Otherwise the outcome comes from the meeting actor's per-kind decision: a named kind is `applied` iff its client state moved (`LIVE` <-> `CLIENT_MUTED`), else `unchanged` — for `video` as for `audio`. There is no "first report" case: every kind is definite from the join. An applied change flips the stream's disposition FORWARD <-> `PAUSED` and re-emits `AVATAR_CLIENT_MUTED` to its holders.
- **This metric PARTITIONS (mute report, named kind) pairs.** Every `MuteRequest` whose kind list passes validation lands in exactly one bucket PER NAMED KIND; whole-request refusals live on `mc_media_mute_requests_rejected_total`. `sum without (media_kind, content_kind)` is (report, kind) pairs — reports received when every report names one kind, as the SDK's do.
- **THE SUCCESS SET IS `{applied}`.** The failure predicate is `outcome=~"rate_limited|actor_unavailable"`, **not** `outcome!="applied"` — that would count a routine state as a failure.
- **THIS PREDICATE IS STATED POSITIVELY WHILE ITS TWO NEIGHBOURS ARE NEGATED, AND THAT IS DELIBERATE — do not harmonise it.** `mc_media_receive_capability_declarations_total` and `mc_media_send_directives_total` both use `outcome!~"..."`, which is correct for *them* because their success sets are closed and small. Here the enumeration is on the failure side, so **a variant added later defaults to NOT being counted as a failure** rather than silently joining the failure set the way a negated predicate would. A new disposition should have to be classified deliberately, not inherit "page-worthy" by omission. If a later pass makes these three consistent, it should move the others to positive form, not this one to negative.
  - `applied` — this kind's client state changed and was reported to the meeting actor, which owes every OTHER participant a roster fan-out (full `ParticipantMuteUpdate` snapshot, under the per-meeting bound — `mc_media_client_mute_fanouts_total`) and re-renders (the stream's `PAUSED` disposition rides `source_streams`) and re-emits the changed slot view to the subscribers HOLDING this source. Any composition failure on that re-emit is counted by the actor on `mc_media_send_directives_total` and `mc_media_slot_view_emissions_total{outcome="composition_failed"}` — it is no longer visible only in logs.
  - `unchanged` — **this named kind's state did not move**. Two sources: (1) the identical repeat — every named kind equals the state the actor last confirmed to this connection — short-circuited before any actor hop, token or recomposition; (2) a named kind the actor found already in the requested state (another named kind of the same request moved). Not a failure either way: MC correctly did no work for that kind.
- **`unchanged` IS CLIENT-INFLATABLE AT NEAR-ZERO SERVER COST (source 1), and must not appear in a ratio denominator — for either source.** Same property as `accepted_unchanged` on the capability counter, and the same rule: **the denominator is `applied`**. The short-circuit fires before any actor hop, roster read or recomposition, so a client repeating one state drives this value at line rate for a tuple compare and a counter increment. "What fraction of mute reports are being applied", computed over `unchanged`, is a number one participant can drive to zero.
- **`unchanged` is exempt from the rate limiter ON PURPOSE — do not "fix" the ordering.** The no-op check runs *before* the token is spent, so identical repeats do not drain the bucket. Reversing that would let a client spamming a steady state exhaust its own budget on messages that do no work and thereby suppress its next **genuine** toggle, while the metric reported `rate_limited` for an expensive path that was never approached.
- **`rate_limited` is the visible edge of the PER-CONNECTION mute-work bound, and is NOT by itself an incident.** Client mute is the only repeatable client-driven path that puts work on the **shared meeting actor's mailbox** — one actor hop, a roster fan-out owed to the other N-1 participants, and a re-emit to the source's holders. A per-connection token bucket (`MUTE_WORK_BURST`, one token per `MUTE_WORK_REFILL_INTERVAL_MS`, `webtransport/connection.rs`) bounds each sender; the slot-view re-emit is bounded per meeting by the actor's per-turn flush bound (`mc_media_slot_view_emissions_total{outcome="deferred"}`).
  - **An applied client mute IS meeting-wide work again (story 3 R-15 fix, 2026-10-24).** Security's S-2 (2026-09-03) had removed the self-mute roster `broadcast_update` on the judgment that no consumer needed it; the human decision of 2026-10-24 (ADR-0036 §5 amendment of that date) reversed it — every participant sees every other participant's client mute. Each applied report owes N-1 AWAITED sends on the shared meeting actor. N connections each within their own bucket are NOT bounded by this series; the meeting-wide bound is the per-meeting client-mute fan-out bucket (`CLIENT_MUTE_FANOUT_BURST`, `CLIENT_MUTE_FANOUT_REFILL_INTERVAL_MS`, `actors/client_mute_fanout.rs`), whose edge is `mc_media_client_mute_fanouts_total{outcome="awaiting_token"}`. Under churn the bound DELAYS facts and never drops one; per-recipient delivery loss is `mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_muted"}`, which leaves that observer stale until the subject's next change. For "mute indicators are slow in a big meeting", read that series, not this one.
  - **A human never reaches the limiter.** A sustained non-zero rate means one connection is toggling far above human rates: a client-side repeat loop or a reactive-state bug first, an abusive peer second. It is bounded to that connection either way.
  - **Why a rate limit and not a budget.** A cumulative budget would permanently deny a repeatable steady-state user action: once spent, that participant's client-mute fact freezes and every other client renders a live speaker as muted for the rest of the session. That is a correctness failure strictly worse than the amplification it would prevent. See `media_signaling`'s module doc for the criterion in general form.
  - **Dropping a report is safe, and here is why it is safe even for a merely broken client.** ADR-0036 §5 enforces client mute at **capture on the client**, so a suppressed report means the audio genuinely stopped and only the indicator other participants see is stale — since the story 3 R-15 fix, the indicator EVERY other participant sees, not only slot holders. There is no window in which someone believes they have stopped transmitting and has not. A suppressed report deliberately does not update MC's cache of the last reported pair, so the client's next toggle re-attempts rather than being swallowed — the staleness is bounded by that next action, not by the session.
- **`actor_unavailable` is environmental and terminal**: the meeting actor's mailbox is closed, so the connection is already going away.
- **`not_published` LEFT this counter on 2026-10-25.** A client mute naming a kind the participant does not publish (`VIDEO_SCREEN` included) is now refused WHOLE and counted kind-free on `mc_media_mute_requests_rejected_total{surface="client_mute", reason="not_published"}`; see there.
- **Usage**: Is client mute being applied, and when it is not, why? Is any connection driving mute work hard enough to be clamped? (Per-connection bound; the meeting-wide fan-out edge is `mc_media_client_mute_fanouts_total` — see the `rate_limited` bullet.)
- **Recorded in**: `webtransport/connection.rs::handle_mute_request` via `observability/metrics.rs::record_mute_request`
- **Dashboard**: MC Media - Mute Requests by Outcome (Client Media Signalling row)

### `mc_media_client_mute_fanouts_total`
- **Expected-empty**: no — `fanned_out` rises with every applied client-mute report, a solo participant's included (zero recipients)
- **Type**: Counter
- **Description**: Steps of the meeting actor's client-mute ROSTER fan-out (story 3 R-15 fix, 2026-10-24; ADR-0036 §5 amendment of that date) — the visible edge of its PER-MEETING bound
- **Labels**:
  - `outcome`: `fanned_out`, `awaiting_token` (`ClientMuteFanoutOutcome::ALL`; spellings distinct from every other media vocabulary, so `emitted`/`sent`/`deferred` are deliberately not reused)
  - `key_custody`: single value `operator`
- **Cardinality**: 2, zero-initialised. Kind-free (see the kind-free table). No meeting, participant or sender identity.
- **What it counts (2026-10-25):** post-join client-mute CHANGES and reconnect-declaration adoptions only. A joiner's state rides its own `ParticipantJoined` (the join's `publish` declaration), so **a join fans out nothing here**.
- **COUNTING UNIT: one increment per SUBJECT event, NEVER per recipient.** `fanned_out` — one subject's full `ParticipantMuteUpdate` snapshot was composed from the roster and handed to the AWAITED sends to every other participant present at that moment. **Composed, NOT delivered** (the "emitted means composed" rule of `mc_media_send_directives_total`); per-recipient wire loss is `mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_muted"}`. `awaiting_token` — one subject still pending at the end of a flush, waiting for the next per-meeting token. Do not compare either against N-1-scaled delivery counts.
- **It does NOT partition transitions.** It counts pending-subject-FLUSHES: a subject that waits across k flushes counts `awaiting_token` k times, then `fanned_out` once — or nothing more, if it left the meeting or a server-mute update already carried its state; a subject toggled many times while pending is fanned out ONCE with its latest state (latest-state-wins). So `awaiting_token / fanned_out` is NOT "the fraction of toggles delayed" (same caveat as `mc_media_slot_view_emissions_total`). It does not partition `mc_media_mute_requests_total{outcome="applied"}` either.
- **Both outcomes are success; there is no failure predicate and no alert.** The bound is `CLIENT_MUTE_FANOUT_BURST` fan-outs at once, one more per `CLIENT_MUTE_FANOUT_REFILL_INTERVAL_MS` (`actors/client_mute_fanout.rs`), served FIFO so no subject starves. Sustained `awaiting_token` means the bound is DELAYING facts — peers' mute indicators LAG — never dropping them (per-recipient delivery loss is `payload_kind="participant_update_muted"`, not this series).
- **Usage**: "Mute indicators are slow in a big meeting": a non-zero `awaiting_token` rate confirms the per-meeting bound is pacing the fan-out; zero rules it out (look at `participant_update_muted` drops next).
- **Recorded in**: `actors/meeting.rs::flush_client_mute` via `observability/metrics.rs::record_client_mute_fanout`
- **Dashboard**: MC Media - Client Mute Fan-outs (Client Media Signalling row)

### `mc_media_server_mute_requests_total`
- **Type**: Counter
- **Description**: `ServerMuteRequest` dispositions — a host's server mute of another participant (ADR-0036 §5, §7; story 2 R-8, R-9)
- **Labels**:
  - `action`: `mute`, `unmute` — the verb the request ASKED for **for that kind** (story 3: per kind, `ServerMuteAction::from_muted`), never its result. `changes: [{AUDIO, muted: true}, {VIDEO_CAMERA, muted: false}]` counts `action="mute",media_kind="audio", content_kind="main"` AND `action="unmute",media_kind="video", content_kind="main"`. Before story 3 it was request-level (`mute` if either kind was requested muted)
  - `outcome`: `applied`, `unchanged`, `not_permitted`, `unknown_target`, `rate_limited`, `actor_unavailable`
  - `media_kind`: `audio`, `video`; `content_kind`: `main` (served kinds; `KindLabels::served()`; SSoT the `media_kind` / `content_kind` rows of `docs/observability/label-taxonomy.md`)
  - `key_custody`: single value `operator`
- **Cardinality**: 24 (2 x 6 x 2), bounded at the type level by `ServerMuteAction::ALL` x `ServerMuteOutcome::ALL` x `KindLabels::served()`, and **zero-initialised as the FULL cross product, unreachable cells included** — so an absent series means "not up or not scraped", never zero
- **Deliberately SEPARATE from `mc_media_mute_requests_total`, and not merely because the names overlap.** Client mute and server mute differ in decider (the participant about itself versus a host about someone else), enforcement point (client capture, ADR-0036 §5, versus MH ingress, §7) and remedy. A merged series would make every existing client-mute query silently count moderation events.
- **`action` is NOT A JOIN KEY with `dt_client_media_mute_transitions_total{action}`**, whose value set is byte-identical: that series is a local user's capture-side toggle, this one a host's moderation decision. Summing `by(action)` across the two metric names means nothing (`docs/observability/label-taxonomy.md`, the `action` row).
- **COUNTING UNIT: one increment per (request, NAMED kind)**, in exactly one `outcome` per kind — so `sum()` is (request, named kind) pairs. An ABSENT per-kind field means "unchanged" and is not counted; the SDK names only the kind it changes. Rates roughly doubled at story 3 OBS-A (interim: both kinds applied and counted) and roughly HALVED at MC-B (2026-10-23) — counting unit, not traffic. Request-level refusals (`not_permitted`, `unknown_target`, `rate_limited`, `actor_unavailable`) count once per named kind with that kind's action. `applied`/`unchanged` are per named kind: the actor reports which kinds changed, and its whole-request `unchanged` is exactly "every named kind unchanged".
- **A request refused for its kind list is counted ONLY on `mc_media_mute_requests_rejected_total{surface="server_mute"}`.** The SHAPE reasons (`no_kind_named`, `media_kind_unspecified`, `duplicate_kind`) are counted there for ANY requester, host or not (authority is still checked first and a non-host gets the same refusal), so `not_permitted` here UNDERCOUNTS non-hosts by exactly those requests. `not_published` (a kind the TARGET does not publish, screen included) is decided by the meeting actor after authority and the target lookup, so it is reachable only for a host; a non-host naming an unpublished kind is `not_permitted` HERE, per kind. **Counting change 2026-10-25, not a traffic change**: a server mute of an unpublished kind used to be `applied` here and is now refused WHOLE (no cell here moves).
- **THE FAILURE PREDICATE IS STATED POSITIVELY: `outcome=~"rate_limited|actor_unavailable"`.** `unchanged`, `not_permitted` and `unknown_target` are not MC failures. Positive for the same reason as `mc_media_mute_requests_total`: a variant added later defaults to NOT being a failure. Do not harmonise it to `outcome!="applied"`.
- **The metric distinguishes two refusals the CLIENT never can — deliberately.** `not_permitted` and `unknown_target` reach the client as ONE byte-identical error; the split exists only here and in the `mc.webtransport.connection` WARN, which are operator-visible. Do not "harmonise" that asymmetry in either direction.
- **`unknown_target` is reachable ONLY for a host requester.** Authority is checked BEFORE the target is looked up, so a non-host naming a participant who does not exist is `not_permitted`. That ORDERING is the security control (a non-host learns nothing about who is in the meeting); the single wire error is defence in depth on top of it. The `{action="mute",outcome="unknown_target"}` cells (per kind) staying at zero while a non-host is refused is what the ordering test reads.
  - `applied` — the requested state differed and was recorded; MC re-rendered (that kind's stream rides every handler's next registration snapshot as `DROP_AT_INGRESS` in `source_streams`, edges kept, advancing the generation), WITHDREW the target's send directive for that kind (empty targets; `mc_media_send_directive_withdrawals_total{reason="server_muted"}` when it was watched) and re-emitted `AVATAR_SERVER_MUTED` to the source's holders of that kind. An `unmute` restores the directive and the disposition (`PAUSED` if the target is client-muted, else `FORWARD`).
  - `unchanged` — **this named kind** was already in the requested state. If every named kind was (the actor's whole-request no-op), nothing was broadcast or pushed; if only this kind was, another named kind was applied, broadcast and pushed — so `unchanged` on one kind does not mean the request was a no-op.
  - `not_permitted` — the requester's token does not carry `MeetingRole::Host` (refused at the connection, before any actor hop) or its roster entry is not a host (refused again in the actor; the two are AND-composed). **CLIENT-INFLATABLE, exactly like `unchanged` on the client-mute counter and `accepted_unchanged` on the declarations counter**: the check is cheap and precedes any actor hop, so one non-host drives it at line rate. **Never put it in a ratio denominator, and never alert on its raw rate without per-connection normalisation.**
  - `unknown_target` — an authorized host named a participant not in this meeting.
  - `rate_limited` — a host's server-mute work exceeded its per-connection bucket (no looser than client mute's: burst 8, 4/s sustained; a compile-time assertion keeps it so). Host requests only: a non-host is refused before the bucket.
  - `actor_unavailable` — the meeting actor's mailbox is closed; environmental. Not reachable through the public test path; a stays-at-zero cell in the unit suite.
- **No alert, by decision.** A non-zero mute rate is healthy moderation, and `not_permitted` is client-inflatable; MH's `server_muted` drop reason records the same no-alert decision for the enforcement side. The decision's home is the `DELIBERATELY NO ALERT` comment directly above `MCEndMeetingOwnershipRejected` in `infra/docker/prometheus/rules/mc-alerts.yaml` (covering this counter, `mc_media_unmute_requests_total` and `mc_media_refusal_replies_suppressed_total`), inventoried as a deliberate absence in `docs/observability/alerts.md`. The inverse condition (a mute that did not take) needs a per-meeting correlation ADR-0036 §11 bars; it is covered by the browser env-test S3 (`packages/web-app/e2e/server-mute.spec.ts`), MC runbook Scenario 21 and MH runbook Scenario 19 (Server Mute Not Taking Effect At Ingress) — not by an alert.
- **Usage**: Is moderation working, and when a mute seems not to take, did MC even apply it? (Then read the state gauge below and MH's `server_muted` drops.)
- **Recorded in**: `webtransport/connection.rs::handle_server_mute_request` / `refuse_server_mute` via `observability/metrics.rs::record_server_mute_request`
- **Dashboard**: MC Media - Server Mute Requests (Client Media Signalling row)

### `mc_media_unmute_requests_total`
- **Type**: Counter
- **Description**: Participant `UnmuteRequest` dispositions — a server-muted participant asking the host(s) to lift its mute (story 2 R-10). NOTIFIES only; never clears a mute.
- **Labels**:
  - `outcome`: `relayed`, `not_server_muted`, `no_host_connected`, `rate_limited`, `actor_unavailable`
  - `key_custody`: single value `operator`
  - **No `media_kind` — deliberately** (§`media_kind` above: the outcome is decided once per request across the kinds it names). One increment per REQUEST that passes its kind-list check.
- **One home per request (2026-10-25)**: a request refused for its kind list -- empty, malformed (unspecified/unknown kind, duplicate), or naming a kind the requester does not publish (`VIDEO_SCREEN` included) -- is counted ONLY on `mc_media_mute_requests_rejected_total{surface="unmute_request"}` and is not counted here. **Dated counting change**: before 2026-10-25 an unmute naming an unpublished kind answered `not_server_muted` here, and a both-false request was legal; both now move to the rejected counter (an empty list is `no_kind_named`).
- **Cardinality**: 5, bounded by `UnmuteRequestOutcome::ALL`; zero-initialised
- **A separate family from `mc_media_server_mute_requests_total`, with the sharper reason recorded:** merged, `action="unmute"` would name a host LIFTING a mute and a participant ASKING to be lifted in one series — two operations by two principals behind one selector. No `action` label here: the request has one direction.
- **Counting unit: ONE INCREMENT PER REQUEST, never per host it is relayed to.** A per-host delivery failure is the LATER hop, counted by the outbound path (`mc_participant_outbound_messages_dropped_total{payload_kind="signaling_raw"}`) — disjoint from this series, so alert on at most one of them.
- **Failure predicate, positive: `outcome=~"rate_limited|actor_unavailable"`.** `relayed` is success; `not_server_muted` and `no_host_connected` are ROUTINE (`no_host_connected` is normal once the host has left a meeting that carries on). `not_server_muted` is client-driven: keep it out of every ratio denominator.
- **No alert, by decision** — the same `DELIBERATELY NO ALERT` comment above `MCEndMeetingOwnershipRejected` in `infra/docker/prometheus/rules/mc-alerts.yaml`.
- **Usage**: Are muted participants' requests reaching a host?
- **Recorded in**: `webtransport/connection.rs::handle_unmute_request` via `observability/metrics.rs::record_unmute_request`
- **Dashboard**: MC Media - Unmute Requests (Client Media Signalling row)

### `mc_media_refusal_replies_suppressed_total`
- **Expected-empty**: yes — a legitimate client never reaches a reply burst, so this reads zero when healthy
- **Type**: Counter
- **Description**: A REFUSAL reply withheld by its path's reply-rate limiter
- **Labels**:
  - `surface`: `client_mute` (a rejected client `MuteRequest`; story 3 MC-B), `server_mute`, `unmute_request` (a refused `UnmuteRequest`; 2026-10-25), `capability`. The mute-family spellings are `MuteSurface::label()`'s — the same tokens as `mc_media_mute_requests_rejected_total{surface}`.
  - `key_custody`: single value `operator`
- **Cardinality**: 4, bounded by `RefusalReplySurface::ALL`; zero-initialised. Each surface has its OWN per-connection reply bucket, so flooding one never suppresses another's replies.
- **NOT A REFUSAL COUNT.** The refusal itself is counted once, on its own path — `mc_media_server_mute_requests_total{outcome="not_permitted"|"unknown_target"}`, `mc_media_mute_requests_rejected_total`, or a `mc_media_receive_capability_declarations_total` rejection outcome — whether or not a reply went out. These are deliberately DISJOINT views of one request: the refusal is about the request, the suppression about the reply. Suppression is therefore never an `outcome` value, which would break those counters' partition and under-count refusals exactly when a probe is most active.
- **EVERY SUPPRESSED REPLY IS COUNTED HERE; ONLY THE FIRST IS LOGGED PER CONNECTION. A SINGLE WARN DOES NOT MEAN A SINGLE SUPPRESSION.** The one-shot WARN only became safe *because* this counter exists; before story 2 task 12 the capability path's suppressed replies had a latched WARN and NO counter.
- **No alert, by decision**: client-inflatable by construction. Recorded in the `DELIBERATELY NO ALERT` comment above `MCEndMeetingOwnershipRejected` in `infra/docker/prometheus/rules/mc-alerts.yaml`.
- **Usage**: Is some connection looping refused requests (an SDK bug, or a probe)?
- **Recorded in**: `webtransport/connection.rs::reply_mute_refusal` (the three mute-family surfaces) and `reject_capability` via `observability/metrics.rs::record_refusal_reply_suppressed`
- **Dashboard**: MC Media - Suppressed Refusal Replies (Client Media Signalling row)

### `mc_media_mute_requests_rejected_total`
- **Expected-empty**: yes, on every surface — given both preconditions: the stock SDK names only kinds it publishes (and on unmute only kinds actually server-muted), and web-app offers no host mute control for a kind whose state is NOT_PUBLISHED. A non-zero value therefore reads as an SDK regression or a probe.
- **Type**: Counter
- **Description**: A mute-family request **refused WHOLE for its kind list**: the list is empty, malformed, or names a kind the subject does not publish. Kind-free because a refused request applied no kind (story 3 MC-B; widened 2026-10-25, ADR-0036 §5 amendment of that date)
- **Labels**:
  - `surface`: `client_mute` (a participant's `MuteRequest`), `server_mute` (a `ServerMuteRequest`), `unmute_request` (an `UnmuteRequest`; spelled after the wire message, since "unmute" alone would read as a host lifting a mute) — `MuteSurface::ALL`, the ONE home of these spellings (`mc_media_refusal_replies_suppressed_total{surface}` delegates to it)
  - `reason` (`MuteRejection::ALL`):
    - `no_kind_named` — the kind list is empty.
    - `media_kind_unspecified` — an entry named `MEDIA_KIND_UNSPECIFIED` or an unknown number.
    - `duplicate_kind` — two entries named one kind.
    - `not_published` — a named kind is one the subject does not publish. **Screen is `not_published` on all three surfaces** (nobody publishes `VIDEO_SCREEN`); `media_kind_unsupported` is NOT a reason here and stays a capability outcome.
  - `key_custody`: single value `operator`
  - **No `media_kind` — deliberately**: a refused request applied no kind (§`media_kind` above).
- **Cardinality**: 3 x 4 = 12, zero-initialised as the full cross product; every cell is reachable from a modified client.
- **Counting unit**: one increment per refused REQUEST. Such a request never reaches a per-kind cell of `mc_media_mute_requests_total` or `mc_media_server_mute_requests_total`, nor `mc_media_unmute_requests_total`, so every mute-family request lands in exactly one home.
- **Order and authority, per surface.**
  - `client_mute` and `unmute_request`: shape, then publish set, both on the connection BEFORE the rate limiter and any actor hop (no token spent).
  - `server_mute`: authority FIRST; then the shape reasons on the connection (no token spent), counted HERE for any requester, host or not -- so `mc_media_server_mute_requests_total{outcome="not_permitted"}` undercounts non-hosts by exactly the `no_kind_named`, `media_kind_unspecified` and `duplicate_kind` requests. `not_published` is decided by the meeting actor AFTER the token, the authority re-check and the target lookup (host requests only; it answers the same reply as an unknown target).
- **Dated note 2026-10-25**: `not_published` moved here from `mc_media_mute_requests_total` (where it was a per-kind "ignored" bucket and the published kind still applied); unmute and server-mute refusals of unpublished kinds are new here (they were `not_server_muted` and `applied` respectively).
- **CLIENT-INFLATABLE**: one connection drives it at line rate. **Never a ratio denominator; no alert** (the `DELIBERATELY NO ALERT` comment above `MCEndMeetingOwnershipRejected` in `infra/docker/prometheus/rules/mc-alerts.yaml`). Zero is healthy; an ABSENT series is a pipeline fault (it is zero-initialised).
- **The client reply**: one generic `ErrorMessage` per surface (`server_mute`: the same `FORBIDDEN` "Server mute request refused" as every server-mute refusal; `client_mute`: `INVALID_REQUEST` "Mute request refused"; `unmute_request`: `INVALID_REQUEST` "Unmute request refused"), rationed by that surface's reply bucket (`mc_media_refusal_replies_suppressed_total{surface}`).
- **Usage**: Is some client sending malformed or unpublished-kind mute requests (an SDK regression, or a probe)?
- **Recorded in**: `webtransport/connection.rs::reject_mute_request` via `observability/metrics.rs::record_mute_request_rejected`
- **Dashboard**: MC Media - Mute Requests Rejected (by surface, reason) (Client Media Signalling row)

### `mc_media_server_muted_sources`
- **Type**: Gauge
- **Description**: How many (participant, kind) sources MC believes are SERVER-muted right now, SUMMED across this pod's meetings
- **Labels**: `media_kind` (`audio`, `video`), `content_kind` (`main`), `key_custody` (single value `operator`)
- **Cardinality**: 2 (one per kind), both present at zero from process start
- **A STATE level, not an event rate.** Counting unit: server-muted (participant, kind) SOURCES in force on this MC pod — NOT mute events, and NOT participants: a participant server-muted on both kinds reads 1 on each kind. `sum without (media_kind, content_kind)` is muted sources; `{media_kind="audio", content_kind="main"}` is muted audio sources. Recomputed per (meeting, kind) by the census. A mute applied yesterday is still counted here; `mc_media_server_mute_requests_total` stays flat for it.
- **Present at zero from process start**, so ABSENT means "not up or not scraped", never "nobody is muted".
- **Recomputed and `set` from live state, never delta-maintained.** Each meeting actor writes its ABSOLUTE count into a census; the controller's health walk prunes meetings that no longer exist and re-sets the pod total (the load-bearing publish), and every mute change also publishes (freshness only). So an actor that dies without running its exit path cannot leave a phantom count behind.
- **Read it against MH's enforcement — at FLEET level, and directionally.** `sum(mc_media_server_muted_sources)` across MC instances AND kinds — since story 3 MC-A each kind's server mute reaches MH as that stream's `DROP_AT_INGRESS` disposition in `source_streams` (`media_routing/assignment.rs`), so a video server mute drops video at ingress just as an audio one drops audio (story 2 was audio only, and summing across kinds then manufactured a false disagreement) — against `sum(rate(mh_media_frames_dropped_total{reason="server_muted"}[5m]))` across MH instances. Per instance the comparison means nothing: MC and MH meeting sets do not nest (a meeting on mc-0 has edges on any one or more MH handlers, and each handler serves both MCs). A level and a counter are NEVER divided. **Since MC-B (2026-10-23) gauge > 0 with fleet drops near zero is the NORMAL shape**: a server mute withdraws the kind's send directive, so a compliant client stops sending and MH has nothing to drop; the comparison now detects only a sender that ignored its empty targets. The primary MC-side evidence that a mute took is `mc_media_send_directive_withdrawals_total{reason="server_muted"}`. Gauge > 0 with flat drops is a CANDIDATE disagreement only after excluding, first, a compliant client that honoured the withdrawal (the dominant cause), then a muted participant who is silent, disconnected, in grace or not yet on a handler (and a server mute of a kind the participant does not publish has no stream to drop). A level read against a rate: same class of caveat as any gauge-versus-counter comparison.
- **What it does NOT answer**: whether a mute is in force in ONE meeting. ADR-0036 §11 bars a per-meeting dimension; the meeting-scoped question is MC's state and the `mc.webtransport.connection` "Server mute decision" log.
- **Recorded in**: `actors/meeting_media.rs::MutedSourceCensus::publish` via `observability/metrics.rs::set_server_muted_sources`; boot zero in `webtransport/server.rs`
- **Dashboard**: MC Media - Server-Muted Sources (Client Media Signalling row)

### `mc_media_slot_view_emissions_total`
- **Type**: Counter
- **Description**: Dispositions of dirty participants in the meeting actor's slot-view flush (the server-driven re-emit of `SendDirective` + `StreamAssignments`, ADR-0036 §5/§6; story 2)
- **Labels**:
  - `outcome`: `sent`, `deferred`, `delivery_failed`, `composition_failed`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded at the type level by `SlotViewEmission::ALL`
- **Increment boundary**: once per dirty participant per actor flush turn in which it is carried over (`deferred`), or taken up AND its view composed (`composition_failed`) or composed as CHANGED and handed over (`sent`, `delivery_failed`). Taken-up cases that produce NO disposition: a participant whose recomposed view is UNCHANGED; the two ROUTINE skips — disconnected-in-grace (a reconnect re-dirties it) and not-yet-declared (its declaration dirties it); and the three invariant-violation skips (no roster entry, no routing deps, no view), which are logged as a WARN at `mc.actor.meeting` ("Dirty participant has no state to flush", with a bounded `reason`) rather than counted.
- **THIS DOES NOT PARTITION EMISSIONS.** A participant deferred on three turns and sent on the fourth increments four times for one delivered view, so `sum()` is flush-turn dispositions, not views delivered, and a "deferral ratio" is per-turn, not per-participant. Every neighbouring entry in this family partitions; this one deliberately does not.
- **Success set `{sent, deferred}`; the failure predicate is stated POSITIVELY: `outcome=~"delivery_failed|composition_failed"`.** `deferred` is the ROUTINE shape of the bound under load — the actor takes at most `SLOT_VIEW_FLUSH_BATCH` dirty participants per turn and carries the rest, coalesced, never dropped — so `outcome!="sent"` would page on normal operation. Positive form for the same reason as `mc_media_mute_requests_total`: **a variant added later defaults to NOT being a failure** and has to be classified deliberately. Do not harmonise it to the negated form.
- **Remedies differ by value:**
  - `composition_failed` — **MC defect; any non-zero value is a bug.** Nothing was sent to that participant (fail closed).
  - `delivery_failed` — **environmental**: the participant actor was gone (mailbox closed) when the actor handed it the view. Disjoint from `mc_participant_outbound_messages_dropped_total{payload_kind="signaling_raw"}`, which is the LATER hop (stream channel full).
  - `deferred` — routine. A sustained high rate against a meeting's size means large meetings with heavy churn; the view still converges.
- **Shared denominator, recorded so it is not alerted on twice.** A composition failure increments BOTH this series (`composition_failed`) and `mc_media_send_directives_total{outcome=<stage>}`. `mc_media_send_directives_total` carries the STAGE dimension and is the alerting and triage home; `composition_failed` exists here only so the flush-turn disposition set is complete. Do not alert on both.
- **Usage**: Is the meeting actor's server-driven re-emit keeping every declared participant's view current, and is the per-meeting bound engaging?
- **Recorded in**: `actors/meeting_media.rs::flush` / `flush_one` via `observability/metrics.rs::record_slot_view_emission`
- **Dashboard**: MC Media - Slot View Emissions by Outcome (Client Media Signalling row)

### `mc_media_unreachable_senders_total`
- **Type**: Counter
- **Description**: Roster participants named unreachable across emitted `StreamAssignments` — a routable participant whose connected handler set is DISJOINT from the subscriber's (ADR-0036 §9; story 2 R-33, task 20)
- **Labels**:
  - `key_custody`: single value `operator`
  - **No `media_kind` — deliberately** (§`media_kind` above: a property of a sender relative to a subscriber, not of a kind).
- **Cardinality**: 1
- **Increment boundary**: by the length of `unreachable_sender_ids` on each `StreamAssignments` the actor SENDS — recorded only after the handover succeeded, alongside `mc_media_slot_view_emissions_total{outcome="sent"}`, so a delivery failure moves neither side of the ratio below. No sender, meeting or handler identity, ever.
- **EMISSION-WEIGHTED, NOT A POPULATION.** It rises with churn among partially-connected participants, and a stable meeting emits nothing. It does NOT answer "who cannot reach whom right now" — that is the connectivity INFO lines at `mc.actor.meeting` ("Participant media connectivity changed", "Participant in-edge handlers changed"), whose latest line per participant is its current state. Mean unreachable senders per emitted view: `rate(mc_media_unreachable_senders_total[5m]) / rate(mc_media_slot_view_emissions_total{outcome="sent"}[5m])`.
- **A non-zero rate is now a CONNECTIVITY-DEGRADATION signal, not a design-expected steady state.** Every client is offered every handler and co-location puts an all-connected meeting on one handler, so a healthy meeting emits zero here. Non-zero means some participants reached a strict subset of their handlers — rare, and the affected user hears silence from the peers named (see Scenario 18 in `docs/runbooks/mc-incident-response.md`).
- **Permanently zero on a single-handler deployment** — by construction, not a vacuous detector: with one handler every ROUTABLE participant is connected to it, and a participant not yet connected (or re-establishing after losing every connection) is never named unreachable — it is counted on `mc_media_not_yet_connected_senders_total` instead.
- **This field is a wire contract, not a courtesy.** `signaling.proto` requires the client to mark these roster entries distinctly; client consumption lands with story 2 task 20 (SDK) and the rendering with task 15 (UI). Its rarity is not a reason for a client to ignore it: an unreachable peer is otherwise wholly silent.
- **Usage**: How often participants are told part of the roster is unreachable — read as degraded media connectivity
- **Recorded in**: `actors/meeting_media.rs::flush_one` via `observability/metrics.rs::record_unreachable_senders`
- **Dashboard**: MC Media - Unreachable Senders Named (Client Media Signalling row)

### `mc_media_not_yet_connected_senders_total`
- **Type**: Counter
- **Description**: Roster members NOT routable — not yet connected to any handler, inside their connect settle window, or re-establishing after losing every connection — counted per emitted `StreamAssignments`, the composed subscriber ITSELF INCLUDED
- **Labels**:
  - `key_custody`: single value `operator`
  - **No `media_kind` — deliberately** (§`media_kind` above: a property of a sender relative to a subscriber, not of a kind).
- **Cardinality**: 1
- **The partner of `mc_media_unreachable_senders_total`**: that series is "silent because the connected sets are disjoint"; this one is "silent because someone is not connected yet". Together they partition MC-explained silence on a delivered view.
- **Includes the subscriber itself**, because a subscriber that is not connected receives an all-`fewer_sources_than_slots` view that is byte-identical to a healthy small meeting's on `mc_media_slot_states_total` — counting only its peers would leave that case invisible. **This mixes two populations in one series** (the subscriber's own contribution of at most 1, and its peers' of up to N); no split is kept.
- **NOT expected-empty** — do not tighten it into one. Every join passes through this state until the handlers report the participant's connections, so the series is non-zero on ordinary churn. **Persistence, not rate, is the fault signal**: a participant that passes through the state at join is healthy; one that stays in it is the fault (its client reached no handler, or MH→MC notifications are not arriving). The rate alone cannot tell those apart — the connectivity INFO lines and `mc_mh_notifications_unapplied_total` can. Any future alert needs a duration-over-threshold shape (an operations decision).
- **Emission-weighted**: normalise by `mc_media_slot_view_emissions_total{outcome="sent"}`.
- **Usage**: Is MC silent toward participants because their media connectivity has not been observed?
- **Recorded in**: `actors/meeting_media.rs::flush_one` via `observability/metrics.rs::record_not_yet_connected_senders`
- **Dashboard**: MC Media - Not-Yet-Connected Senders (Media Connectivity row)

### `mc_media_send_targets_total`
- **Type**: Counter
- **Description**: Send targets carried on each emitted `SendDirective`, counted PER STREAM by that stream's kind (story 3: previously summed across streams, unlabelled)
- **Labels**:
  - `media_kind`: `audio`, `video`; `content_kind`: `main` (served kinds; `KindLabels::served()`; SSoT the `media_kind` / `content_kind` rows of `docs/observability/label-taxonomy.md`)
  - `key_custody`: single value `operator`
- **Cardinality**: 2 (one per kind), zero-initialised
- **Per stream, so the TOTAL is unchanged**: `sum without (media_kind, content_kind)` equals the old summed value, so the dashboard's mean-targets ratio (`sum()/sum()`) reads the same. **The denominator `mc_media_send_directives_total` is kind-free**, so a per-kind version of that ratio needs `sum by (media_kind, content_kind)(…targets…) / ignoring(media_kind, content_kind) group_left sum(…directives…)` — a plain `by (media_kind, content_kind)` on both sides matches nothing. Once video streams exist, total targets per directive rises with the number of streams (OBS-B re-derives the panel per kind)
- **The co-location objective, made observable.** A sender sends to every handler owning one of its edges (ADR-0036 §9 multi-handler send), and MC's edge policy minimises that. Mean targets per emitted directive: `rate(mc_media_send_targets_total[5m]) / rate(mc_media_send_directives_total{outcome="emitted"}[5m])` — ~1 when participants reach every handler; above 1 only with genuinely partial connectivity. A sustained rise with healthy connectivity means co-location has degraded, which shows up otherwise only as client uplink cost.
- **Only CHANGED directives are recorded** (same boundary as `emitted`), so this is emission-weighted too.
- **Usage**: Are senders being spread across handlers more than connectivity requires?
- **Recorded in**: `actors/meeting_media.rs::flush_one` via `observability/metrics.rs::record_send_targets`
- **Dashboard**: MC Media - Mean Send Targets per Directive (Media Connectivity row)

### `mc_media_edge_moves_total`
- **Type**: Counter
- **Description**: Publisher→subscriber edges that changed handler between two renders, by why
- **Labels**:
  - `reason`: `connectivity_change`, `unexpected`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `EdgeMove::ALL`
- **Per-value expectations differ.** `connectivity_change` is routine: an edge's handler left one party's connected set while another shared handler remained, so the edge moved (keeping its slot and its sender). **`unexpected` is expected-empty and alertable at `> 0`**: an edge moved while BOTH parties are still connected to its old handler — an edge-stability invariant violation (ADR-0036 §9 as implemented in task 20; the same principle as R-4 slot stability). The ERROR line at `mc.actor.meeting` names both handler ids.
- **Detected independently of the code it checks**: a diff of consecutive renders in `reconcile`, not a counter inside the slot table's mutation path, so a regression there cannot also hide its own evidence.
- **Usage**: Edge churn from connectivity changes; any `unexpected` is an MC defect to capture and escalate
- **Recorded in**: `actors/meeting_media.rs::record_edge_moves` via `observability/metrics.rs::record_edge_move`
- **Dashboard**: MC Media - Edge Moves by Reason (Media Connectivity row; `unexpected` red)

### `mc_media_connect_settles_total`
- **Type**: Counter
- **Description**: Participants' connectivity episodes settling, by how
- **Labels**:
  - `outcome`: `complete` (connected to every handler of its meeting before the window's end), `window_elapsed` (the settle window ended with a strict subset)
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `SettleOutcome::ALL`
- **Per EPISODE, so it IS a population**: `window_elapsed` counts participants that did not reach every handler within `MC_MEDIA_CONNECT_SETTLE_MS` — the operator's countable answer to "how many participants failed to connect everywhere". Read against `mc_media_connect_settle_window_seconds`.
- **The window is a masking mechanism, so it is counted.** While a participant is establishing, MC withholds routing (no edges, not unreachable) rather than act on a partial set; without the window, staggered connects would pin every edge involving the participant to its first handler permanently (see `media_routing/connectivity.rs`). `window_elapsed` is the visible edge of that mask.
- **Usage**: Scenario 18 Step 0's population signal; a rising `window_elapsed` share is participants that cannot reach every handler
- **Recorded in**: `actors/meeting_media.rs::sync_routing` via `observability/metrics.rs::record_connect_settle`
- **Dashboard**: MC Media - Connect Settles by Outcome (Media Connectivity row)

### `mc_media_connect_settle_window_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The connect settle window this pod enforces (`MC_MEDIA_CONNECT_SETTLE_MS`), in seconds
- **Labels**:
  - `key_custody`: single value `operator`
- **Cardinality**: 1
- **A CONFIG ECHO**, set once at boot from the same `ClientMediaConfig::connect_settle_window` the meeting actors enforce, so the published and enforced windows cannot drift (the `mc_media_receive_slot_cap` pattern). Env-test `27_mc_slot_placement.rs` derives its settle wait from this value.
- **Cost it names**: time-to-first-audio for a participant that does not reach every handler is delayed by up to this window; it never appears in `mc_session_join_duration_seconds` (which stops at the JoinResponse).
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_connect_settle_window`
- **Dashboard**: MC Media - Connect Settle Window (Media Connectivity row, stat panel)

## Handler Heartbeat Metrics (ADR-0039 §1, §2, §6; story 4 MC-B1)

Per-(meeting, handler) heartbeats from MH, answered by the meeting's actor.
Every series carries `key_custody="operator"` and NO meeting, participant,
connection, `handler_id`, `handler_ref`, slot, revision or generation label.
Heartbeats are logged on transitions only, never per heartbeat.

### `mc_media_handler_heartbeats_total`
- **Type**: Counter
- **Description**: Verdicts MC returned for heartbeats
- **Labels**:
  - `outcome`: `owned`, `released_removed`, `released_ended`, `released_unassigned`, `owner_mismatch`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `HeartbeatOutcome::ALL`; zero-initialised
- **Values**: `owned` — the handler is in the set (Registering included). `released_removed` — RELEASED(its removal trigger): a zombie or a lost EndMeeting being fenced. `released_ended` — no meeting actor, RELEASED(MEETING_ENDED), answered by the router: the lost-EndMeeting retry rate. `released_unassigned` — a live meeting whose set never held the handler, RELEASED(UNSPECIFIED): misroute, **expected zero**. `owner_mismatch` — the heartbeat's `mc_id` is not this MC: FAILED_PRECONDITION (checked first, before any lookup), **expected zero**. There is no UNKNOWN verdict.
- **Not counted here**: a heartbeat MC could not route to its actor in time (UNAVAILABLE) — that is `mc_messages_dropped_total{actor_type="meeting"|"controller"}`; and a malformed request (INVALID_ARGUMENT).
- **Usage**: Any increase of `released_unassigned` or `owner_mismatch` is a contract or routing defect (WARNING, OBS-ALERTS)
- **Recorded in**: `grpc/media_coordination.rs` (`owner_mismatch`, `released_ended`) and `actors/meeting.rs::handle_handler_heartbeat` (the rest) via `observability/metrics.rs::record_handler_heartbeat`
- **Dashboard**: MC Media Handlers - Handler Heartbeat Verdicts by Outcome (Handler Heartbeats row)

### `mc_media_handler_heartbeat_interval_seconds`
- **Type**: Histogram
- **Description**: Inter-arrival of accepted heartbeats per (meeting, handler)
- **Labels**: `key_custody` (1)
- **Buckets**: DERIVED from N (`MC_MH_HEARTBEAT_TIMEOUT_MS`): N/6, N/3, N/2, 2N/3, N, 1.5N, 2N
- **Observed**: on ACCEPTED heartbeats with a previous accepted receipt only; the first heartbeat of a pair and stale or replayed arrivals (applied generation lower than the last accepted) are excluded — those appear on `mc_media_handler_applied_sequence_lag`. This is the liveness clock the health decision judges against N.
- **Recorded in**: `actors/meeting.rs::handle_handler_heartbeat` via `observability/metrics.rs::observe_heartbeat_interval`
- **Dashboard**: MC Media Handlers - Handler Heartbeat Inter-Arrival vs Deadline (Handler Heartbeats row)

### `mc_media_handler_applied_sequence_lag`
- **Type**: Histogram
- **Description**: Sent minus applied `policy_generation` per (meeting, handler), per heartbeat. **Replaces the retired `mc_media_generation_divergence` gauge.**
- **Labels**: `key_custody` (1)
- **Buckets**: integer counts 0, 1, 2, 3, 5, 10, 25, 100
- **Observed**: on EVERY OWNED heartbeat, stale ones included. NOT observed while MC has never pushed to the pair (no "sent"), nor when MH reports a generation ahead of what MC sent (counted on `mc_media_handler_heartbeat_anomalies_total{reason="applied_ahead_of_sent"}`) — never a fake 0.
- **Recorded in**: `actors/meeting.rs::handle_handler_heartbeat` via `observability/metrics.rs::observe_applied_sequence_lag`
- **Dashboard**: MC Media Handlers - Handler Applied-Sequence Lag (Handler Heartbeats row)

### `mc_media_handler_connected_set_corrections_total`
- **Type**: Counter
- **Description**: Connections a heartbeat retired from MC's state (remove-only reconcile)
- **Labels**: `key_custody` (1)
- **Unit**: one per DISTINCT `(handler, connection_id)` a heartbeat retired, across connectivity keys and binding-ledger entries; a departed participant's leaked binding counts. Each increment is a lost `NotifyParticipantDisconnected` the heartbeat healed (closes O-11). A key is retired only if absent from the heartbeat AND bound strictly before that handler's previous accepted heartbeat; a heartbeat never adds.
- **Usage**: Sustained non-zero = a lossy MH→MC notification path (WARNING candidate)
- **Recorded in**: `actors/meeting.rs::reconcile_connected_set` via `observability/metrics.rs::record_connected_set_corrections`; zero-initialised
- **Dashboard**: MC Media Handlers - Connected-Set Corrections (Handler Heartbeats row)

### `mc_media_handler_heartbeat_anomalies_total`
- **Type**: Counter
- **Description**: Heartbeats MC answered but could not fully use
- **Labels**:
  - `reason`: `connection_ids_over_cap`, `connection_id_malformed`, `applied_ahead_of_sent`, `apply_refused_invalid`, `apply_refused_transport_inconsistent` (the last two story 4 MC-B2)
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `HeartbeatAnomaly::ALL`; zero-initialised
- **Counted on EVERY heartbeat carrying the anomaly** (`apply_refused_*` only while MC's policy is pending); logged per (meeting, handler) on transition only, ids but never connection ids. The verdict (OWNED) always applied.
- **Liveness applies for EVERY reason** (the verdict and the receipt are always recorded).
  - `connection_ids_over_cap`, `connection_id_malformed` — MH contract or version-skew fault. Liveness applied; only that heartbeat's reconcile was skipped (skipping only keeps connections; the bound is `MC_MAX_PARTICIPANTS` x `MAX_LIVE_MEDIA_CONNECTIONS_PER_HANDLER` (`media_routing/connectivity.rs`), the tightest MC holds).
  - `applied_ahead_of_sent` — MH reported a generation above what MC sent the pair (or above 0 with nothing sent): a policy MC never sent was installed (an out-of-band writer such as the env-test `Injection` fixture, a forgery, or a version skew). **Liveness, but the accepted watermark is CLAMPED to what MC sent** (story 4 MC-B2, security S-2, revised at Layer 7): it can never take the ahead value, so it cannot make every honest heartbeat after it read stale. No lag reading is taken. A refusal reported while MC's own policy is installed is likewise ignored (it concerns the policy MC never sent).
  - `apply_refused_invalid`, `apply_refused_transport_inconsistent` — MH refused MC's policy as malformed (`apply_refusal` INVALID / TRANSPORT_INCONSISTENT): an **MC CONTRACT FAULT** (ADR-0039 §1), logged at ERROR. Liveness applied; **never a declaration or replacement** (another handler would refuse the same policy), and the fault suppresses the apply-lag clock until it clears. The previous policy keeps forwarding.
- **Expected zero in PRODUCTION for every reason.** In the dev (Kind) cluster the env-test `Injection` fixture produces `applied_ahead_of_sent` BY DESIGN (it registers policy for MC's meeting directly on MH, above MC's generation) — not a forgery. A contract-fault reason is counted only while MC's policy is pending (the same gate as the health decision).
- **Usage**: WARNING candidate for OBS-ALERTS
- **Recorded in**: `actors/meeting.rs::handle_handler_heartbeat` via `observability/metrics.rs::record_heartbeat_anomaly`
- **Dashboard**: MC Media Handlers - Handler Heartbeat Anomalies by Reason (Handler Heartbeats row)

### `mc_media_handler_heartbeat_deadline_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: N, the heartbeat timeout this pod enforces (`MC_MH_HEARTBEAT_TIMEOUT_MS`), in seconds
- **Labels**: `key_custody` (1)
- **A CONFIG ECHO**, set once at boot from the same `HeartbeatTiming` that derives the interval MC sends MH (`max(1, floor(N/3))` ms) and the intake's send budget. Env-tests derive their waits from it; read beside MH's QUIC idle timeout.
- **Recorded in**: `main.rs` via `observability/metrics.rs::set_heartbeat_deadline`
- **Dashboard**: MC Media Handlers - Handler Heartbeat Deadline (N) (Handler Heartbeats row, stat panel)

## Handler Detection Metrics (ADR-0039 §2, §3, §6, §8; story 4 MC-B2)

The meeting actor's pure health decision (`media_routing/handler_health.rs::assess`) per (meeting, handler), and the removal a Dead/Impaired declaration triggers. Every series carries `key_custody="operator"` and NO meeting, participant, connection, `handler_id`, `handler_ref`, slot, revision or generation label. **Counting unit: per (meeting, handler)** — one MH death is one declaration per affected meeting (the handler-level census is MC-E's). One INFO per health transition on `mc.actor.meeting` ("Media handler health changed": meeting_id, handler_id, from, to, trigger, and bounded signals), and one INFO per removal ("Media handler removed from the meeting"); never per heartbeat.

- **Dead** (`heartbeat_timeout`): no ACCEPTED heartbeat for longer than N (`MC_MH_HEARTBEAT_TIMEOUT_MS`), the clock starting at the first confirmed `RegisterMeeting` (an unconfirmed handler is never Dead).
- **Impaired** (`apply_lag`): the applied generation behind the generation MH OWES (what MC had sent by the PREVIOUS accepted heartbeat, so a push racing one heartbeat is not lag) for longer than L = `APPLY_LAG_FACTOR` x N (2N), or a load-dependent `STREAM_CEILING` / `EDGE_CAP` refusal. **A refusal counts only while the applied generation is behind what MH owes**; a refusal reported while MC's policy is installed concerns a policy MC never sent and is ignored, so a real capacity refusal may be declared up to one heartbeat interval (N/3) after MH refused it. MH reporting `rejected_stream_ceiling` with no MC declaration is therefore not a detection bug if MC's own policy was installed.
- **Draining** never removes on the transition and is never a declaration: it starts a planned transfer (story 4 MC-F, below), whose removal is counted here with `trigger="planned_transfer"`; contract-fault refusals never declare.

### `mc_media_handler_declarations_total`
- **Type**: Counter
- **Description**: (meeting, handler) pairs declared Dead or Impaired and removed, or removed by a planned transfer's cutover
- **Labels**:
  - `trigger`: `heartbeat_timeout`, `apply_lag`, `planned_transfer` (the shared `RemovalTrigger` vocabulary; `planned_transfer` since story 4 MC-F)
  - `key_custody`: single value `operator`
- **Cardinality**: 3; zero-initialised for all three
- **Recorded**: `heartbeat_timeout` / `apply_lag` once per declaration, at the ONE transition site, whichever path produced it (a heartbeat's arrival or the actor's deadline arm); a declared handler leaves the set in the same actor turn, so it cannot be counted twice. `planned_transfer` once per planned CUTOVER (`completed` or `timed_out`), at the planned removal — never through the Dead/Impaired transition site, so a planned transfer never reaches the R-33 loss-metric snapshot. A transfer abandoned because its handler was declared Dead/Impaired first counts only that crash declaration.
- **Recorded in**: `actors/meeting/health.rs::act_on_health` (crash triggers) and `actors/meeting/planned_transfer.rs::cut_over` (`planned_transfer`) via `observability/metrics.rs::record_handler_declaration`
- **Dashboard**: MC Media Handlers - Handler Declarations by Trigger (Handler Detection row)

### `mc_media_handler_detection_seconds`
- **Type**: Histogram
- **Description**: Evidence start → declaration, per (meeting, handler); for `planned_transfer` it is the TRANSFER duration (first DRAINING heartbeat's receipt → the planned removal)
- **Labels**: `trigger` (as above) x `key_custody`
- **Buckets**: DERIVED from N (`HeartbeatTiming::detection_histogram_buckets`): N/2, N, 1.25N, 1.5N, 2N, 2.5N, 3N, 4N — Dead lands just past N, lag-held Impaired just past L = 2N
- **START POINT, per trigger** (the contract's "last accepted heartbeat → declaration", refined with observability at MC-B2 planning):
  - `heartbeat_timeout`: the last ACCEPTED heartbeat's receipt (gRPC arrival), or the first confirmed `RegisterMeeting` if none arrived — the same clock `assess` judges.
  - `apply_lag` (lag held): the lag ONSET — when the meeting started being impaired; a server-side bound on the media-dark window.
  - `apply_lag` (`STREAM_CEILING` / `EDGE_CAP`): the receipt of the QUALIFYING refusing heartbeat (the first one with MC's policy pending), so ≈ 0 from that heartbeat.
  - `planned_transfer` (story 4 MC-F): the receipt of the first DRAINING heartbeat ("drain notice → declaration" in the contract), to the cutover. Bounded by the drain window − margin; the N-derived buckets put a long make phase in the top buckets.
- **Observed only at a declaration or a planned cutover** — never for a cleared suspicion or the Draining transition itself.
- **NOT zero-initialised** (the one series of this family that is not): a histogram cannot be zero-initialised without a fake observation. It is ABSENT until the first declaration; env-test and panel baselines read an absent series as 0. The panel is a stat over `rate(...[$__range])` (the selected dashboard range), so a single rare declaration stays visible.
- **Recorded in**: as `mc_media_handler_declarations_total` (same call)
- **Dashboard**: MC Media Handlers - Handler Detection Time by Trigger vs N (selected range) (Handler Detection row)

### `mc_media_handler_suspicions_total`
- **Type**: Counter
- **Description**: How a LAG suspicion ended — the near-miss / N-tuning signal
- **Labels**:
  - `outcome`: `declared` (Lagging → Impaired), `cleared` (Lagging → caught up)
  - `key_custody`: single value `operator`
- **Cardinality**: 2, bounded by `SuspicionOutcome::ALL`; zero-initialised
- **NOT counted**: Lagging → Dead (a silence declaration, on `declarations_total{trigger="heartbeat_timeout"}`); Lagging → contract fault (the lag clock is suppressed, not cleared); a refusal-driven Healthy → Impaired (no suspicion preceded it).
- **Recorded in**: `actors/meeting/health.rs::act_on_health` via `observability/metrics.rs::record_handler_suspicion`
- **Dashboard**: MC Media Handlers - Lag Suspicions by Outcome (Handler Detection row)

### `mc_media_meetings_without_handlers`
- **Type**: Gauge (recompute-and-set)
- **Description**: Meetings on this MC whose handler set has NO member — "awaiting handler" (ADR-0039 §3)
- **Labels**: `key_custody` (1)
- **Semantics**: a meeting counts iff its set is EMPTY after a removal. A meeting whose only members are still Registering does NOT count (a handler is on its way). Such a meeting keeps acquiring a replacement from GC with bounded, jittered backoff and recovers by itself on a later grant (story 4 MC-C, `mc_media_handler_migrations_total`); the page bound derives from `mc_media_handler_replacement_retry_budget_seconds`.
- **Recompute-and-set, never inc/dec**: `HandlerlessCensus` (`actors/meeting_media.rs`, the `MeetingCensus` pattern shared with `MutedSourceCensus`), keyed by meeting id only. The controller's `check_meeting_health` walk prunes and re-sets it (LOAD-BEARING: a panicked actor's entry is erased); each membership change re-sets it for freshness; meeting teardown clears its entry; boot sets 0.
- **Alert**: none in this release (`MCMediaMeetingsAwaitingHandler` is OBS-ALERTS', with a config-derived bound from MC-C)
- **Recorded in**: `observability/metrics.rs::set_meetings_without_handlers`
- **Dashboard**: MC Media Handlers - Meetings Without Handlers (Handler Detection row)

### `mc_media_handler_removal_releases_total`
- **Type**: Counter
- **Description**: Outcome of the ONE `EndMeeting(cause)` a handler removal sends, per (meeting, handler)
- **Labels**:
  - `trigger`: `heartbeat_timeout`, `apply_lag`, `planned_transfer` (the cause carried in `EndMeetingRequest.cause`; `planned_transfer` since story 4 MC-F: `EndMeeting(old, PLANNED_TRANSFER)` at a planned cutover, after the set without it was sent and its push worker drained)
  - `outcome`: `EndMeetingOutcome::REMOVAL` — `released`, `rejected_ownership`, `unimplemented`, `unavailable_exhausted`, `invalid_argument`, `error` (the `mc_media_end_meeting_total` vocabulary minus `superseded_by_successor`, derived and test-pinned)
  - `key_custody`: single value `operator`
- **Cardinality**: 18 (3 x 6); zero-initialised
- **An ADDITION to the ADR-0039 telemetry contract**, approved by observability at MC-B2. Kept OFF `mc_media_end_meeting_total` on purpose: that series and its alerts mean "an ENDED meeting was released", whereas a removal's release targets a handler MC just declared dead or impaired, so `unavailable_exhausted` is the EXPECTED outcome after a crash and would page `MCEndMeetingFailureRate` on routine MH deaths.
- **Single attempt, never retried**, sent from a task the meeting's teardown awaits (never from the actor) after the removed handler's own push worker drained. **The retry is the handler's next heartbeat**, answered RELEASED(trigger): `mc_media_handler_heartbeats_total{outcome="released_removed"}`.
- **No alert**: a failed removal release is expected (the MH is dead or partitioned). `rejected_ownership` here is still an MC defect worth a look.
- **`apply_lag` includes a handler whose FIRST `RegisterMeeting` never acked** (story 4 MC-C, ADR-0039 §3: the unacked handler takes the replacement path). That removal is NOT a declaration: it moves this series but never `mc_media_handler_declarations_total` or any detection series.
- **Recorded in**: `media_routing/teardown.rs::release_removed` via `observability/metrics.rs::record_removal_release`
- **Dashboard**: MC Media Handlers - Removal Releases by Trigger and Outcome (Handler Detection row)

## Handler Replacement Metrics (ADR-0039 §3, §4, §8; story 4 MC-C)

After a removal leaves a meeting below its hand-off size, the meeting actor asks GC for ONE replacement at a time (`AcquireMediaHandler`; removal never waits on GC). A grant enters the set as Registering and goes through the same Registering → Active path as every hand-off handler, so clients see it (with a `media_dial` token) only after its `RegisterMeeting` was acked. Every series carries `key_custody="operator"` and NO meeting, participant, connection, `handler_id`, `handler_ref`, slot, revision or generation label. Logs (`mc.actor.meeting`) carry the ids: "Media handler migration started" (meeting_id, old_handler_id, trigger, `reason=declared|initial_registration_failed`), "Media handler replacement deferred by the per-meeting minimum interval" (`reason=min_interval`, never counted), and one terminal line per attempt ("Media handler replacement attempt ended", or the WARN/ERROR of a failed one: meeting_id, old/new handler_id, trigger, outcome, `reason`).

### `mc_media_handler_migrations_total`
- **Type**: Counter
- **Description**: Replacement acquisition attempts by outcome — **per acquisition attempt; a migration that retries contributes one failure outcome per failed attempt and at most one `completed`; NOT a migration count.**
- **Counting unit** (observability ruling, MC-C Gate 1; clarifies the telemetry contract's "terminal per meeting migration"): an attempt is ONE `AcquireMediaHandler` call, or ONE owed replacement refused at the per-meeting attempt bound; each records exactly one outcome. A minimum-interval deferral is not an attempt and is never counted. **Per-migration completion is `completed{trigger!="planned_transfer"} / mc_media_handler_declarations_total{trigger!="planned_transfer"}`** (both sides exclude planned transfers; their completion is `completed{trigger="planned_transfer"} / declarations_total{trigger="planned_transfer"}`), never `completed / sum(migrations_total)`.
- **`trigger="planned_transfer"` (story 4 MC-F; observability ruling + lead ruling 1)**: failed acquisition attempts count per attempt exactly as above (`no_capacity`, `gc_unavailable`, `admission_refused`, `rate_limited`, and `abandoned` for a superseded/refused/unusable grant). A planned grant reaching Active records **nothing**. Each planned transfer instead records ONE terminal when it ends, decided by the coverage OBSERVED at the removal (never by whether the deadline fired): `completed` (every routable participant was MH-reported Connected to a non-empty target when the old handler was removed, deadline or not), `timed_out` (cut over at `drain_remaining_ms − MC_PLANNED_TRANSFER_MARGIN_MS` with stragglers, or shed because there was neither a survivor nor a grant — the drain-shed signal), or `abandoned` (the meeting ended, or the draining handler was declared Dead/Impaired first). **Exact invariant: `completed + timed_out == mc_media_handler_declarations_total{trigger="planned_transfer"}`**, so planned completion is `completed / declarations_total{trigger="planned_transfer"}`. `abandoned` ALSO carries the attempt-level discards above, so it is never a transfer count. After a shed-at-cutover (`timed_out`) the planned owe keeps acquiring to restore the meeting's size and a later grant records nothing more; that recovery shows on `mc_media_meetings_without_handlers`. Logs: "Planned handler transfer started" (meeting_id, old_handler_id, `drain_remaining_ms`, `margin_ms`, `cutover_in_ms`) and "Planned handler transfer ended" (meeting_id, old_handler_id, `outcome` = this label's token, `elapsed_ms`; on a cutover also `new_handler_id` (only when the target was the grant), `target=grant|survivor|none` (`none` = a shed, and only a shed), `cutover=covered|deadline` (a deadline cutover with everyone on the target is `completed`: the deadline is visible here, never on the outcome), `routable`, `stragglers`; on an abandon a bounded `reason` instead).
- **Labels**:
  - `trigger`: `heartbeat_timeout`, `apply_lag`, `planned_transfer` (the shared `RemovalTrigger` vocabulary; `planned_transfer` is emitted from MC-F). **`apply_lag` includes a handler whose FIRST `RegisterMeeting` never acked** (hand-off or grant, ADR-0039 §3) — so a `completed{trigger="apply_lag"}` with no matching declaration is that path, not a detector fault.
  - `outcome`:
    - `completed`: the grant's first `RegisterMeeting` was acked (Active); for `planned_transfer`, the transfer cut over with everyone on the target (see above).
    - `no_capacity`: GC answered RESOURCE_EXHAUSTED.
    - `gc_unavailable`: GC did not answer (transport, UNAVAILABLE, DEADLINE_EXCEEDED, INTERNAL, UNIMPLEMENTED, UNAUTHENTICATED/PERMISSION_DENIED, other codes).
    - `admission_refused`: the grant was removed before its first `RegisterMeeting` ack. Either its registration failed after retries, OR it was declared Dead/Impaired while still Registering. It is excluded from now on, and acquisition continues. The terminal log's `reason` (`initial_registration_failed` | `declared`) and the "removed before its first RegisterMeeting ack" line's `removal_trigger` tell the two apart.
    - `rate_limited`: one owed replacement refused at the per-meeting attempt bound (`|current ∪ removed| ≥ max_exclude_handler_ids`, one stricter than GC's own `>` check). It is recorded once per owed replacement, including a later loss on an already-stopped meeting. There is no per-MC limiter.
    - `timed_out`: a planned transfer cut over at its drain deadline (stragglers, or a shed); never emitted by the crash path.
    - `abandoned`: refused or unusable. Covers a grant for a superseded `handler_set_version`, FAILED_PRECONDITION, INVALID_ARGUMENT, a malformed OK (no assignment or an empty id/url/grpc endpoint), a grant naming an excluded handler, a grant the set cannot add, and the meeting ending with the attempt open.
  - `key_custody`: single value `operator`
- **Cardinality**: 21 (3 x 7); zero-initialised as the full cross product
- **Retried**: `no_capacity`, `gc_unavailable` (bounded, jittered backoff: `mc_media_handler_replacement_*`), and a superseded or unusable grant. **Never retried**: FAILED_PRECONDITION, INVALID_ARGUMENT, a malformed OK (ERROR log with code and missing field).
- **Recorded in**: `actors/meeting/replacement.rs` (attempts) and `actors/meeting/planned_transfer.rs::end_transfer` (planned terminals) via `observability/metrics.rs::record_migration`
- **Dashboard**: MC Media Handlers - Handler Migration Attempts by Trigger and Outcome (Handler Replacement row)

### `mc_media_handler_migration_duration_seconds`
- **Type**: Histogram
- **Description**: One migration phase, per (meeting, handler)
- **Labels**:
  - `trigger`: as above
  - `phase`:
    - `replacement`: the removal that owed it → GC's grant, including every retry (`planned_transfer`: the first DRAINING heartbeat's receipt → the grant).
    - `registration`: the grant → its first `RegisterMeeting` ack.
    - `reconnect`: Active → every participant admitted at that moment, and still present, is MH-reported connected to it. Joiners are ignored, leavers stop being waited on, and a later migration or meeting end clears it.
    - A planned transfer to SURVIVORS (no grant) observes no phase; a planned grant observes `replacement` and `registration`, and `reconnect` only if it closes before the old handler's removal.
  - `key_custody`
- **Buckets**: DERIVED from config (`ReplacementTiming::duration_histogram_buckets`). The values are the connect settle window (/2, x1, x2), the backoff ladder's cumulative waits, the initial-registration bound and the retry budget. The longest legitimate replacement phase lands in a real bucket, never `+Inf`.
- **Zero-initialised**: every trigger x phase handle is registered at boot (count 0)
- **Recorded in**: `actors/meeting/replacement.rs` via `observability/metrics.rs::record_migration_phase`
- **Dashboard**: MC Media Handlers - Handler Migration Phase Duration p95 by Phase (Handler Replacement row)

### `mc_media_handler_replacement_retry_budget_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The DERIVED replacement retry budget. It has three terms:
  - the backoff ladder from `MC_MH_REPLACEMENT_MIN_INTERVAL_MS`, doubling, up to and including its first step capped at `MC_MH_REPLACEMENT_BACKOFF_MAX_MS`;
  - one more capped step;
  - the push worker's initial-registration bound (`pusher::initial_registration_bound`: attempts x (MH RPC + connect timeout) + the backoffs between them).

  The value is 91 s + 48 s = 139 s at the shipped defaults.
- **Labels**: `key_custody` (1)
- **Usage**: the awaiting-handler page bound (`MCMediaMeetingsAwaitingHandler`, OBS-ALERTS) and the env-test replacement ceilings derive from it — never a literal. Editing either key moves it.
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_replacement_timing` (the SAME `ReplacementTiming` every meeting's scheduler reads)
- **Dashboard**: MC Media Handlers - Replacement Pacing and Retry Budget (Handler Replacement row)


### `mc_media_handler_planned_transfer_margin_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MC_PLANNED_TRANSFER_MARGIN_MS` / 1000 — how far ahead of a draining handler's deadline MC cuts a planned transfer over (cutover = the draining heartbeat's receipt + `drain_remaining_ms` − this, clamped to `mc_media_handler_replacement_retry_budget_seconds`; story 4 MC-F, ADR-0039 §4)
- **Labels**: `key_custody` (1)
- **Usage**: read beside MH's `mh_drain_window_seconds` (MH Media): the margin must stay below the drain window minus one heartbeat interval or every planned transfer degrades to an immediate cutover (`timed_out`); env-test 02 (`test_planned_transfer_margin_fits_inside_the_mh_drain_window`) guards it. Env-test cutover ceilings derive from this gauge.
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_planned_transfer_margin` (the SAME `PlannedTransferTiming` every meeting's cutover reads)
- **Dashboard**: MC Media Handlers - Planned Transfer Margin (Handler Replacement row)
### `mc_media_handler_replacement_min_interval_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MC_MH_REPLACEMENT_MIN_INTERVAL_MS` / 1000: the per-meeting minimum interval between replacement attempts and the backoff ladder's first step
- **Labels**: `key_custody` (1)
- **Recorded in**: as the retry budget (same call)
- **Dashboard**: MC Media Handlers - Replacement Pacing and Retry Budget (Handler Replacement row)

### `mc_media_handler_replacement_backoff_max_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MC_MH_REPLACEMENT_BACKOFF_MAX_MS` / 1000: the backoff ladder's cap
- **Labels**: `key_custody` (1)
- **Recorded in**: as the retry budget (same call)
- **Dashboard**: MC Media Handlers - Replacement Pacing and Retry Budget (Handler Replacement row)

### `mc_media_receive_slot_cap`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured maximum receive slots per declaration, per kind (`MC_MAX_AUDIO_RECEIVE_SLOTS` for `audio`, `MC_MAX_VIDEO_RECEIVE_SLOTS` for `video`)
- **Labels**:
  - `media_kind`: `audio`, `video`; `content_kind`: `main` — BOTH published at boot. **A `media_kind="video", content_kind="main"` reading of 0 is how an operator confirms the R-26 video-off lever applied** (`MC_MAX_VIDEO_RECEIVE_SLOTS=0`; audio's floor is 1)
  - `key_custody`: single value `operator`
- **Cardinality**: 2
- **A CONFIG ECHO, NOT A UTILISATION GAUGE.** Set once, when the WebTransport server is built, from the very `ClientMediaConfig::max_receive_slots` every declaration is truncated against — so the published caps, the enforced caps and the `JoinResponse.receive_slot_caps` entries (tag 15, one per kind) clients read are one value per kind. Caps are read ONCE at startup; a change applies after the MC restart, and live slot vectors are never re-truncated. There is no numerator: do not build a "slots used / cap" ratio on it.
- **Usage**: Read beside `mc_media_slot_states_total{slot_state="unavailable"}` — a rising `unavailable` rate for a kind whose cap is below the client's configured N is a configuration mismatch (excess slots are truncated, never rejected; R-1), not a client bug
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_receive_slot_cap`
- **Dashboard**: MC Media - Receive Slot Cap (Client Media Signalling row, stat panel)

### `mc_media_send_directive_withdrawals_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): None, by decision: withdrawals are healthy, and the directive rules never infer them from `mc_media_send_directives_total`.
- **Type**: Counter
- **Description**: Stream WITHDRAWALS: a delivered `SendDirective` whose stream of this kind went from non-empty to EMPTY targets (story 3 R-8)
- **Labels**:
  - `media_kind`: `audio`, `video`; `content_kind`: `main` (served kinds; `KindLabels::served()`; SSoT the `media_kind` / `content_kind` rows of `docs/observability/label-taxonomy.md`)
  - `reason`: `unwatched` (nobody holds this stream in a slot any more; emitted since MC-A), `server_muted` (the kind was server-muted, so its directive is withdrawn whatever its watchers; emitted since MC-B)
  - `key_custody`: single value `operator`
- **Cardinality**: 4 (`KindLabels::served()` x `WithdrawalReason::ALL`), zero-initialised as the full cross product
- **Counted per TRANSITION, never per re-render.** A re-sent directive whose stream already had empty targets does not count, and a reconnect's fresh view does not count. The reason is the CURRENT cause at delivery: `server_muted` if that kind is server-muted, else `unwatched`. A server mute of an already-unwatched (already-empty) stream is no transition and counts nothing; a server UNMUTE is never counted (the restoration shows as `mc_media_send_directives_total{outcome="emitted"}`). Every kind in the participant's publish set is ALWAYS listed on the directive (audio stream 0 first, video stream 1); an unwatched kind is listed with empty targets, an unpublished kind never — so a withdrawal is a listed stream going empty.
- **Counted on DELIVERY, unlike `mc_media_send_directives_total` (composition).** A withdrawal whose delivery failed is visible only on `mc_media_slot_view_emissions_total{outcome="delivery_failed"}`.
- **A withdrawal is NOT media failure.** Nobody watching a camera is routine, and so is a host's server mute. Read it beside `mc_media_send_directives_total{outcome="emitted_empty_targets"}` before concluding anything is broken.
- **`{reason="server_muted"}` is the MC-side evidence that a server mute stopped capture** ("camera light still on after server mute" triage, `docs/runbooks/mc-incident-response.md` Scenario 21): a server mute of a watched stream that does NOT move this cell means MC did not withdraw (or could not deliver) the directive.
- **No identity**: no meeting, participant, sender, slot or stream label.
- **Usage**: How often MC tells publishers to stop sending a kind, and why
- **Recorded in**: `actors/meeting_media.rs::flush_one` via `observability/metrics.rs::record_send_directive_withdrawal`
- **Dashboard**: MC Media - Send Directive Withdrawals by Kind and Reason (Client Media Signalling row)

### `mc_media_video_keyframe_min_interval_seconds`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): the threshold source for `MHVideoKeyframeStorm` (`min()`), `MHVideoEdgeStuckPending` and `ClientVideoSlotUnfulfilled` (`max()`). Each of those rules cannot evaluate if no MC target is scraped (`MCDown` covers it).
- **Type**: Gauge (config; set once at startup)
- **Description**: The minimum keyframe interval MC directs on every video stream (`MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS` / 1000), in seconds (story 3 R-23)
- **Labels**:
  - `key_custody`: single value `operator`
- **Cardinality**: 1
- **A CONFIG ECHO, NOT GoP TIMING.** Set once at boot from the SAME validated `VideoEncoding` value the video directive carries as `min_keyframe_interval_ms`, so the published and directed values cannot drift (the `mc_media_receive_slot_cap` pattern). Bounds 100..=10000 ms (`media_signaling/directive.rs` `MIN_KEYFRAME_INTERVAL_MS_FLOOR` / `MIN_KEYFRAME_INTERVAL_MS_CEILING`), default 500; out of range refuses boot. The keyframe-storm alert reads it as a server-side bound — never a client-reported value. No keyframe timing ever appears in MC logs or labels.
- **Usage**: The configured lower bound on directed keyframe spacing
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_video_keyframe_min_interval`
- **Dashboard**: MC Media - Directed Video Minimum Keyframe Interval (Client Media Signalling row, stat panel)

### `mc_media_unmatched_plan_slots_total` — RETIRED (story 2)
Retired rather than left as a permanent zero. It counted egress plans for a slot the subscriber never declared; since story 2 plans are DERIVED from the declared slots, so the count is identically zero on every path — a detector that structurally cannot observe anything, and a flat panel that reads as coverage. The invariant it guarded now lives in `media_routing::slots`' exhaustive model check, which fails the build instead. Its story-1 twin, `slot_id_not_planned`, retired with it. **Re-add condition**: if story 5's MH-selects shape returns and the forwarding plan decouples from the declaration again, re-derive the counter from that decoupling — not from this entry's old rationale.

---

## Client-Loss Evidence and Handler Census Metrics (ADR-0039 §8; story 4 MC-E: R-33, R-34)

The user-required metric: at every Dead/Impaired declaration, how many of the clients MC believed connected to that handler had already reported losing it. Plus its opposite case (clients say gone, heartbeats say fine) and the handler-level own-path census. Every series is identity-free (no meeting, participant, connection, `handler_id`, `handler_ref`, slot or revision label; no cause label) and carries `key_custody="operator"`.

**Interpretability condition (ADR-0039 §8).** The loss metric means something only when client loss-detection time (MH's QUIC idle timeout, `mh_media_transport_idle_timeout_seconds`) is roughly MC's N (`mc_media_handler_heartbeat_deadline_seconds`). Both are published and shown side by side on the dashboard row. Otherwise a low share reads as "clients don't notice" when it means "clients were configured to notice later".

**Client-asserted evidence.** Every client-loss input is client-ASSERTED and diagnostic only: forgeable by `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS` or more colluding participants (or one user joining that many times). It is not a trust signal; promoting it to a removal trigger requires security review (quorum or per-client weighting).

**The ONE snapshot.** Taken by the declaring assessment itself (heartbeat path or deadline wake, built fresh at that instant, never cached):
- **Denominator**: participants with at least one live MH-reported connection key on the handler (server-observed, heartbeat-reconciled). A client whose MH-reported connection dropped before the declaration is OUTSIDE it, and so is a client that reported loss but was never MH-connected.
- **Numerator**: of those, participants whose LATEST `MhConnectionStatus` for the handler's `handler_ref` is DISCONNECTED or FAILED, received while the ref was in the set. A later CONNECTED (a redial) supersedes; a report naming a ref outside the current set (removed, or never issued) is ignored at intake; `handler_set_version` is correlation-only, never a discard criterion. Attribution is by `handler_ref`, never by URL (two incarnations at one URL stay apart).
- **Time**: MC RECEIPT time only (the meeting actor's clock at intake); client `observed_at` is never read.
- **Never for `planned_transfer`** (asserted unobserved; a planned removal does not pass the Dead/Impaired transition site).

### `mc_media_handler_loss_clients_total`
- **Type**: Counter
- **Description**: **Required metric, count.** The believed-connected clients at each `heartbeat_timeout` / `apply_lag` declaration, split by whether they had reported losing the handler
- **Labels**:
  - `reported`: `before_declaration` (latest status for the ref was a loss), `not_reported`
  - `key_custody`: single value `operator`
- **Cardinality**: 2; zero-initialised
- **Usage**: the fleet client-weighted share over a range is `sum(increase(mc_media_handler_loss_clients_total{reported="before_declaration"}[$__range])) / sum(increase(mc_media_handler_loss_clients_total[$__range]))` (summed over meetings; never an average of rates)
- **Recorded in**: `actors/meeting/health.rs::record_loss_observation` via `observability/metrics.rs::record_handler_loss`
- **Dashboard**: MC Media Handlers - Clients at Declaration by Prior Loss Report; Client-Weighted Prior-Report Share (Client-Loss Evidence row)

### `mc_media_handler_loss_prior_report_ratio`
- **Type**: Histogram, buckets 0, .1, .25, .5, .75, .9, 1 (`LOSS_PRIOR_REPORT_RATIO_BUCKETS`)
- **Description**: **Required metric, percent** (base units 0..1): reported / connected, observed ONCE per (meeting, handler) declaration — meeting-weighted. The policy evidence for promoting client connectivity to a trigger
- **Labels**: `key_custody` (1)
- **NOT observed with nobody connected** (no 0/0; both `loss_clients_total` cells add 0). So its `_count` may trail `mc_media_handler_declarations_total{trigger!="planned_transfer"}`: the gap is "declared with nobody connected".
- **Recorded in**: as `mc_media_handler_loss_clients_total` (same call)
- **Dashboard**: MC Media Handlers - Prior-Report Share Distribution (Client-Loss Evidence row)

### `mc_media_handler_loss_client_lead_seconds`
- **Type**: Histogram, buckets derived from N: N/4, N/2, N, 1.5N, 2N, 3N, 5N (`HeartbeatTiming::loss_lead_histogram_buckets`)
- **Description**: The earliest counted client loss report (MC receipt) → the declaration. Observed only when at least one client reported
- **Labels**: `key_custody` (1)
- **Semantics**: the receipt is the first report of that client's current loss run (DISCONNECTED → FAILED keeps it; CONNECTED clears it); never negative (saturating). Under the interpretability condition a crash lead is usually under N; an `apply_lag` (Impaired past L = 2N) lead can exceed 2N, hence the range.
- **Recorded in**: as `mc_media_handler_loss_clients_total` (same call)
- **Dashboard**: MC Media Handlers - Client Lead Before Declaration p50/p95 vs N (Client-Loss Evidence row)

### `mc_media_handler_client_loss_disagreements_total`
- **Type**: Counter
- **Description**: The client second opinion disagreeing with the heartbeats: at least `MC_CLIENT_LOSS_DISAGREEMENT_FRACTION` AND at least `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS` of a handler's believed-connected clients report losing it, held for LONGER than N (the one `expired` boundary: N + 1 ms), while the pair stays Live (Lagging and Draining included — its heartbeats keep it from Dead). The false-negative half of the evidence and a PARTIAL forged-heartbeat (S1b) detector: it detects only a forger that keeps reporting the live connection ids: a forged heartbeat with empty or wrong connection_ids retires the believed-connected set through the remove-only reconcile, so the denominator empties and the counter stays 0. Zero is NOT evidence of no forgery (story 4 MC-E security finding; a non-erasable denominator is a `docs/TODO.md` §Media Path Obligations item). The declaration histogram cannot see a forgery at all, because a forged heartbeat suppresses the declaration
- **Labels**: `key_custody` (1); zero-initialised
- **Unit**: one (meeting, handler) EPISODE, counted on its start. A forged-heartbeat MH serving k meetings on this MC yields k. The episode ends when an assessment no longer sees the quorum (a CONNECTED supersedes, MH reports the clients Disconnected so they leave the denominator, participants leave) or the pair is declared/removed; the quorum returning is a new episode, counted again — at most one per N per pair. The quorum is noticed at assessment instants (every accepted heartbeat, ≈ N/3, and deadline wakes); a client report never triggers an assessment by itself.
- **Never a removal** in this story: tuning the threshold changes only this counter. Client-asserted, forgeable by `min_clients` colluding participants: not a trust signal.
- **Logs**: the episode's start and end are health transitions ("Media handler health changed", `client_disagreement`, `clients_connected`, `clients_reporting_loss`; ids in the log only)
- **Recorded in**: `actors/meeting/health.rs::act_on_health` via `observability/metrics.rs::record_client_loss_disagreement`
- **Dashboard**: MC Media Handlers - Client-Loss Disagreements (Client-Loss Evidence row)

### `mc_media_handler_client_loss_disagreement_ratio`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MC_CLIENT_LOSS_DISAGREEMENT_FRACTION`, in (0, 1] (shipped 0.5): the share of a handler's believed-connected clients that must report loss for a disagreement
- **Labels**: `key_custody` (1)
- **Recorded in**: `webtransport/server.rs::WebTransportServer::new` via `observability/metrics.rs::set_client_loss_disagreement` (the SAME `DisagreementThreshold` every meeting's `assess` reads)
- **Dashboard**: MC Media Handlers - Disagreement Threshold (Client-Loss Evidence row)

### `mc_media_handler_client_loss_disagreement_min_clients`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MC_CLIENT_LOSS_DISAGREEMENT_MIN_CLIENTS`, in [1, 1000] (shipped 3): the minimum count of reporting clients for a disagreement
- **Labels**: `key_custody` (1)
- **Recorded in**: as `mc_media_handler_client_loss_disagreement_ratio` (same call)
- **Dashboard**: MC Media Handlers - Disagreement Threshold (Client-Loss Evidence row)

### `mc_media_handler_first_declarations_total`
- **Type**: Counter
- **Description**: A HANDLER's first declaration on this MC, however many meetings declare it — the only handler-level declaration count (every other detection series is per (meeting, handler)). Feeds the MC-own-path signature and the crash-rate warning (OBS-ALERTS)
- **Labels**:
  - `trigger`: `heartbeat_timeout`, `apply_lag`, `planned_transfer` (the shared `RemovalTrigger` vocabulary, as `mc_media_handler_declarations_total`)
  - `key_custody`: single value `operator`
- **Cardinality**: 3; zero-initialised
- **Semantics**: `HandlerCensus` (`actors/meeting_media.rs`) remembers recently-declared handler ids while some meeting's set still holds them; a handler that left every meeting's set and is later re-added and declared counts again. Counted only when the removal happened. **Over-counts past the cap** (`MAX_RECENTLY_DECLARED` = 4096 remembered handlers, a WARN logged once per overflow with the cap and count only): a jump here beside a WARN is the cap, not an MC-own-path signal. Handler ids are never labels.
- **Recorded in**: `actors/meeting/health.rs::declare_and_remove` via `observability/metrics.rs::record_first_handler_declaration`
- **Dashboard**: MC Media Handlers - First Declarations by Trigger vs Handlers in Use (Client-Loss Evidence row)

### `mc_media_handlers_in_use`
- **Type**: Gauge (recompute-and-set)
- **Description**: Distinct handlers across this MC's meetings (Registering and Active members) — the denominator of the MC-own-path signature
- **Labels**: `key_custody` (1)
- **Recompute-and-set, never inc/dec**: `HandlerCensus` (the `MeetingCensus` pattern), keyed by meeting id. The controller's `check_meeting_health` walk prunes dead meetings and re-sets it (LOAD-BEARING); every membership change (actor start, grant, removal incl. a planned cutover) re-sets it for freshness; teardown clears the meeting; boot sets 0. A declared member counts until its removal's set write in the same actor turn.
- **Recorded in**: `observability/metrics.rs::set_handlers_in_use`
- **Dashboard**: MC Media Handlers - First Declarations by Trigger vs Handlers in Use (Client-Loss Evidence row)

---

## Handler Set & `media_dial` Credential Metrics (ADR-0039 §5; story 4 MC-D)

MC signs a short-lived per-handler `media_dial` credential itself (per-meeting
Ed25519 key, no AC call) and keeps every participant's `MediaHandlerSet`
carrying a valid token for every member. Every series carries
`key_custody="operator"` and NO meeting, participant, connection,
`handler_id`, `handler_ref`, slot or revision label. Tokens and the signing
key are never logged, labelled or traced.

### `mc_media_handler_set_pushes_total`
- **Type**: Counter
- **Description**: `MediaHandlerSet` messages delivered to participants, by why they were sent
- **Labels**:
  - `reason`: `join` | `change` | `failed_report` | `token_refresh`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `media_dial::HandlerSetPushReason::ALL` (4); zero-initialised
- **Values**: `join` — the (re)joiner's own set (`JoinResponse`, or a reconnect). `change` — a handler-membership change (the set's version advanced), sent at once to every connected participant. `failed_report` — the credential re-push a client's `MediaConnectionUpdate` FAILED for an in-set ref triggers, to that sender only, limited per session (`media_dial::status::FAILED_REPUSH_BURST`). `token_refresh` — the TTL/3 refresh (version and refs unchanged, new tokens).
- **One reason per message**: several reasons landing on one participant in one actor turn coalesce to the highest, `join > change > failed_report > token_refresh`.
- **Counted at SUCCESSFUL ENQUEUE** onto the participant's outbound stream (`join`: when the `JoinResponse` write succeeds). A full channel is `mc_participant_outbound_messages_dropped_total{payload_kind="media_handler_set"}` instead, so pushes + drops = attempts.
- **Usage**: `token_refresh` tracks connected participants / (TTL/3); its absence while participants are connected means the refresh is broken (MH's `mh_jwt_validations_total{token_type="media_dial",failure_reason="expired"}` is the consumer-side signal). Sustained `failed_report` means clients are being DECLINED by handlers (dead tokens). Two different limiters, two different records: an update over the connection's status-forward limiter is NOT forwarded and is counted on `mc_participant_mh_status_dropped_total{reason="rate_limited"}`; a FAILED report that IS forwarded but refused by the per-session re-push limiter (`FAILED_REPUSH_BURST`) is recorded with no re-push, has no metric, and is debug-logged once per session. Statuses for refs outside the set are ignored, with no metric. Signing cost rides the meeting actor's turn: a handler `change` mints participants x handlers tokens in one turn; refreshes and FAILED re-pushes go through the per-turn bounded flush (`SLOT_VIEW_FLUSH_BATCH` participants per turn). The actor's mailbox and message-latency series are the turn-cost signal.
- **Recorded in**: `actors/participant.rs::handle_handler_set` (`change`, `failed_report`, `token_refresh`, reconnect `join`) and `webtransport/connection.rs` after the `JoinResponse` write (`join`), via `observability/metrics.rs::record_handler_set_push`
- **Dashboard**: MC Media Handlers - Handler Set Pushes by Reason (Handler Set & Dial Credential row)

### `mc_media_dial_token_ttl_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The `media_dial` credential lifetime this pod mints with (`MC_MEDIA_DIAL_TOKEN_TTL_SECONDS`), in seconds
- **Labels**: `key_custody` (1)
- **A CONFIG ECHO**, set once at boot from the same `MediaDialTiming` the mint (`exp = iat + TTL`) and the refresh schedule read. Range [60, 900]; env-tests read the live value from here.
- **Recorded in**: `webtransport/server.rs` (`WebTransportServer::new`) via `observability/metrics.rs::set_media_dial_token_timing`
- **Dashboard**: MC Media Handlers - Dial Credential TTL / Refresh Interval (Handler Set & Dial Credential row, stat panel)

### `mc_media_dial_token_refresh_interval_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The NOMINAL per-participant refresh interval, TTL/3, in seconds
- **Labels**: `key_custody` (1)
- **The one derivation** (`MediaDialTiming::refresh_interval`), shared by the scheduler. Each participant's actual gap is jittered EARLIER by up to a tenth of this (seeded per meeting), never later, so the longest gap between two pushes is TTL/3 < TTL: a held token expires only after about three consecutive dropped pushes.
- **Recorded in**: `webtransport/server.rs` via `observability/metrics.rs::set_media_dial_token_timing`
- **Dashboard**: MC Media Handlers - Dial Credential TTL / Refresh Interval (Handler Set & Dial Credential row, stat panel)

---

## Participant Outbound Delivery Metrics

### `mc_participant_outbound_messages_dropped_total`
- **Expected-empty**: yes — a healthy outbound path drops nothing, so this reads zero when healthy
- **Type**: Counter
- **Description**: Server messages dropped because a participant's outbound channel was full or closed
- **Labels**:
  - `payload_kind`: `signaling_raw`, `participant_update_joined`, `participant_update_left`, `participant_update_muted`, `meeting_kek_update`, `media_handler_set`. All six are zero-initialised from `OUTBOUND_PAYLOAD_KINDS` in `observability/metrics.rs`. `participant_update_muted` was missing from that list until story 2 task 16, so its series was absent until its first drop; it is emitted from `webtransport/handler.rs::PAYLOAD_KIND_PARTICIPANT_UPDATE_MUTED`
- **Cardinality**: bounded by one constant per `try_send` site in `actors/participant.rs` plus the roster-update labels `webtransport/handler.rs::encode_participant_update` returns with each wire-visible update (no restated count: it would be the third value of this line in one story)
- **`participant_update` was SPLIT into `_joined` / `_left`** (story 2 task 9). The rule applied is **demonstrated consumer need, not message-type taxonomy**: a named consumer — the client's R-18 rebind correlation — cannot do its job with the two merged, because a dropped LEAVE has a consequence a dropped join does not (the client keeps a stale roster entry and later counts a legitimate `sender_id` reissue as a rebind, `dt_client_media_roster_key_rebinds_total{outcome="rebind"}`). Non-zero `participant_update_left` over a window makes that explanation **supported** — not confirmed for any single rebind increment, since this counter is fleet-wide. `signaling_raw` also spans several message types and **stays merged**: that is the same rule returning the other answer, not an unfinished half of this split. The shared stem means `payload_kind=~"participant_update.*"` still recovers the old merged series.
- **`participant_update_muted` was split out at story 2 task 12, on the same DEMONSTRATED-CONSUMER-NEED rule.** A dropped `ParticipantMuteUpdate` has no re-sync path: join/leave state is rebuilt from the roster, but mute state after join is delivered ONLY by these updates — server mute by the live broadcast and client mute (since the story 3 R-15 fix, 2026-10-24) by the per-meeting fan-out; the join roster carries both only as the snapshot at join (there is no late-joiner replay since 2026-10-25). So a drop leaves that client rendering a stale mute indicator until the next mute change on that participant, or the observer's rejoin — which may never come. Client- and server-mute updates share this value (same message, same consequence, same remedy). This counts the participant-actor-to-stream hop only; the meeting-actor-to-participant hop is an awaited send and does not drop. Distinct consequence, distinct remedy. Past participle, matching `_joined` / `_left`, so `payload_kind=~"participant_update.*"` still recovers the merged series.
- **`meeting_kek_update`** is the KEK-update kind, a `try_send` site of its own (`OUTBOUND_PAYLOAD_MEETING_KEK_UPDATE`, `actors/participant.rs`): a KEK push the outbound channel dropped. The same event is also `mc_meeting_kek_pushes_total{outcome="dropped_outbound"}` — two angles on one event, one as outbound loss, one as a rotation that did not reach a member. Alert on the push counter (`MCKekPushFailureRate`), not here.
- **`media_handler_set`** (story 4 MC-A) is the `MediaHandlerSet` kind, a `try_send` site of its own (`OUTBOUND_PAYLOAD_MEDIA_HANDLER_SET`, `actors/participant.rs`), split out on the same DEMONSTRATED-CONSUMER-NEED rule: a dropped set leaves that client on the previous membership or the previous `media_dial` tokens (no media from a newly registered handler, dials to a removed one, or a token nearing expiry). Every push reason (`mc_media_handler_set_pushes_total{reason}`) drops here. Since story 4 MC-D the next TTL/3 refresh heals a drop; an in-set client holds only expired tokens only after about three consecutive drops. Expected-empty.
- **`participant_update_left` is the named CORRELATOR for the `MCClientRosterKeyRebind` tripwire** (`infra/docker/prometheus/rules/mc-alerts.yaml`). That rule's known cause 3 is a lost `ParticipantLeft` followed by an R-16 `sender_id` reissue. That cause REQUIRES a sender-id-exhaustion epoch reset in the meeting (`mc_meeting_kek_generated_total{trigger="sender_space_exhausted"}`; `media_admission/epoch.rs`), and no reset rules it out. That is the decisive check. `participant_update_left` read over MC's process lifetime only SUPPORTS it. A short-window zero rules nothing out, because the lost Left can precede the reissue by hours. Being fleet-wide, it never CONFIRMS any single rebind increment. It is a correlator, never an alert input.
- **The client did not receive something MC decided to send.**
- **EVERY DROP IS COUNTED HERE; ONLY THE FIRST IS LOGGED PER CONNECTION. A SINGLE WARN DOES NOT MEAN A SINGLE DROP.** The WARN at `mc.actor.participant` fires once per participant actor and is deliberately not repeated — a per-message log on a client-drivable path is a log-amplification vector, and a wedged outbound channel drops one message per roster broadcast, i.e. O(participants x events) from one bad connection. **So log-line volume understates drop volume by orders of magnitude, and this counter is the only complete record.** Triaging by `grep` first — which is what people actually do — shows one line and reads as an isolated blip; the truth is the opposite. Take the magnitude from here, never from the log.
- The one-shot WARN only became safe *because* this counter exists: before it, the repeated line **was** the record.
- **Deliberately a NEW metric, not a fourth `actor_type` on `mc_messages_dropped_total`.** That metric is fed by `MailboxMonitor` on the **inbound** actor path; a pseudo-`actor_type` value here would corrupt the `topk` on the cross-service `errors-overview.json` dashboard by mixing two different quantities.
- **No `key_custody` label**, deliberately: this is the generic outbound signalling choke point, not a media-path metric. Fleet-wide `key_custody` rollout is R-26 / story task 22. The key is not `reason` either — that key is spoken for by the frame-reject vocabulary.
- **RECIPROCAL WITH `mc_media_send_directives_total`.** That counter's `emitted` means a directive was **composed**, not delivered — it fires before the send. `payload_kind="signaling_raw"` is the stream-channel-FULL half of the evidence for what happened next; the participant-mailbox-CLOSED half is `mc_media_slot_view_emissions_total{outcome="delivery_failed"}` (a different, earlier hop — the two are disjoint). **A non-zero `signaling_raw` rate against a healthy `emitted` rate is the specific shape of "MC composed a send directive the client never received".**
- **Usage**: Detect a slow or wedged client connection losing server messages
- **Recorded in**: `actors/participant.rs::handle_send`, `handle_update` and `handle_kek_update` via `observability/metrics.rs::record_participant_outbound_dropped`
- **Dashboard**: MC Media - Dropped Outbound Messages (Client Media Signalling row)

---

## MH Coordination Metrics (R-15, R-20)

### `mc_mh_notifications_received_total`
- **Type**: Counter
- **Description**: Total MH→MC participant connection/disconnection notifications received
- **Labels**:
  - `event_type`: Notification event type (`connected`, `disconnected`)
- **Cardinality**: Low (2 event types)
- **Since story 2 task 20 these notifications ARE the source of truth for media visibility**: a participant hears a sender only if both are connected to a common handler, and "connected" is exactly what these notifications report (ADR-0036 §9). A stall here means participants silently hear nobody — while every slot state reads as a small meeting. Read with `mc_mh_notifications_unapplied_total` (notifications that did not become connectivity) and `mc_media_not_yet_connected_senders_total`.
- **Usage**: MH→MC notification volume; a flat `connected` rate while joins continue is the "nobody hears anybody" shape
- **Recorded in**: `grpc/media_coordination.rs` on notification receipt
- **Dashboard**: MC Overview - MH Notifications by Event (MH Coordination row)

### `mc_mh_notifications_unapplied_total`
- **Type**: Counter
- **Description**: MH notifications that did not become (or change) participant connectivity, by reason
- **Labels**:
  - `reason`: `meeting_unknown`, `participant_unknown`, `user_ambiguous`, `handler_not_in_set`, `connection_id_missing`, `unknown_connection`, `connection_bound_refused`, `retired_connection`
  - `key_custody`: single value `operator`
- **Cardinality**: bounded by `Unapplied::ALL`. Shares its first three spellings with `mc_media_sender_binding_responses_total` deliberately (connect path).
- **Per-value expectations — read per value, never as one rate**:
  - `unknown_connection` — **ROUTINE** (disconnect path): every connection MC declined to bind sends a Disconnected for a key MC never recorded; also a Disconnected naming a `sub` that resolves to no single roster entry. Never an error to MH.
  - `participant_unknown` — low-rate race (connect overtaking join). The connect is then forgotten for connectivity too; MH declines the session and the client's reconnect brings a fresh notification.
  - `user_ambiguous` — one user with two roster entries: connectivity recorded for NEITHER (fail closed). Never self-clears.
  - `meeting_unknown` — MH notifying about a meeting MC does not hold (both events).
  - `handler_not_in_set` — **the binding gate** (story 4 MC-B1, ADR-0039 §6): the `handler_id` is not byte-identical to a member of the meeting's handler set (never in it, or REMOVED). A Connected is answered `sender_id` 0 (`mc_media_sender_binding_responses_total{outcome="refused"}`) and NOTHING is recorded, ledger included; a Disconnected is a no-op that touches no other handler's state (a removed handler's bindings are released by the removal path). Sustained, it is an MH incarnation the meeting does not know — a restarted MH, or a zombie of a removed one (Scenario 18).
  - `connection_id_missing` — an empty `connection_id` (REQUIRED since story 4 MC-B1): refused at the gRPC boundary (Connected: `sender_id` 0 and `refused`; Disconnected: no-op), nothing recorded. Non-zero means an MH older than the connection_id image is in the fleet — an ordering violation (`docs/runbooks/mc-deployment.md`).
  - `connection_bound_refused` — **expected-empty, alertable at `> 0`**: a participant exceeded the live-connection bound on one handler (a reconnect storm or leaked sessions).
  - `retired_connection` — a Connected delivered after its own Disconnected (MH abandoned the Connected, then sent the decline Disconnected); refused by MC's tombstone. Rare; non-zero means MH→MC RPCs are slow enough to be abandoned.
- **No meeting, participant, handler or connection identity.** `connection_id` is unbounded (one per MH session) and appears in the INFO line at `mc.grpc.media_coordination` as a correlation field only.
- **Usage**: Every way MH-reported connectivity failed to become routing input
- **Recorded in**: `grpc/media_coordination.rs` via `observability/metrics.rs::record_notification_unapplied`
- **Dashboard**: MC Media - MH Notifications Unapplied by Reason (Media Connectivity row; per-reason colours)

### `mc_mh_notifications_without_connection_id_total`
- **RETIRED (story 4 MC-B1). Version-skew only.** `connection_id` is REQUIRED: an empty one is refused and counted on `mc_mh_notifications_unapplied_total{reason="connection_id_missing"}`. The legacy per-(participant, handler) key and the never-releasable binding set are deleted. A series seen during a rollout comes from an MC image predating MC-B1.

---

### `mc_media_end_meeting_total`
- **Type**: Counter
- **Description**: Outcome of releasing a meeting on ONE media handler (`EndMeeting`, story 2 R-20) — when the meeting ENDED, and best-effort on graceful MC shutdown. **Meeting ended / shutdown ONLY**: the release a handler REMOVAL sends (story 4 MC-B2) is counted on `mc_media_handler_removal_releases_total`, never here (its expected failures would page this series' alert). Every call here carries `cause = MEETING_ENDED`, and a meeting's teardown releases only its CURRENT set (removed handlers were already released).
- **Labels**:
  - `outcome`: `released`, `rejected_ownership`, `superseded_by_successor`, `unimplemented`, `unavailable_exhausted`, `invalid_argument`, `error`
  - `key_custody`: single value `operator`
- **Cardinality**: 7, bounded by `EndMeetingOutcome::ALL`; zero-initialised over the full set
- **COUNTING UNIT: ONE INCREMENT PER (MEETING, HANDLER)**, never per meeting — a handler missed from the release would otherwise be invisible. Every handler of the meeting's handler set (Registering included) is released, including one never pushed to.
- **No handler label** — the handler id is a per-incarnation token (see this section's intro); the `mc.teardown` log line carries `mh_id` for the one-handler-vs-all question.
  - `released` — acknowledged: released, OR the meeting was unknown on that handler (one outcome by design; MC's action is identical).
  - `rejected_ownership` — `FAILED_PRECONDITION` on a teardown for a meeting that ENDED (emptied or closed): another MC's `mc_id` holds the meeting. **An MC defect: any non-zero value is a bug** — MC only sends its own id, and a release is sent only after the meeting's handlers are no longer being re-assigned (GC is told the meeting ended AFTER the release). Terminal; never retried. **The shutdown population was split out into `superseded_by_successor` on purpose** (story 2 task 12, O-24): folded in here it would fire this value's alert on every rolling deploy, get silenced, and hide the defect. Do not merge them back.
  - `superseded_by_successor` — `FAILED_PRECONDITION` on a GRACEFUL-SHUTDOWN teardown. The expected cause is a successor MC that already re-registered the meeting during a rollout: MH's ownership check refusing a release that would have cut a live meeting. **Consistent with supersession, not proof of it**: a wrong `mc_id` sent during shutdown lands on this value too and is indistinguishable at the recording site. Decided from MC's own teardown reason, never inferred from MH's reply. Expected non-zero after deploys; rising OUTSIDE a rollout window is worth a look (confirm mixed MC images as `mh-incident-response.md` does for `no_generation`). **No alert**, recorded: alerting would page on every deploy. Zero-initialised, so a flat baseline is distinguishable from an absent series.
  - `unimplemented` — the handler predates the RPC: a rollout in the wrong order (MH rolls forward first, MC rolls back first). Non-fatal, never retried; that handler keeps the meeting until it restarts.
  - `unavailable_exhausted` — transport, `UNAVAILABLE` or `DEADLINE_EXCEEDED` on every attempt (a release is idempotent, so these are retried, bounded). The meeting leaks on that handler exactly like a crash.
  - `invalid_argument`, `error` — terminal; not expected from MC's own values.
- **Cross-hop counterpart — for COMPARISON only, never a sum or a ratio**: `mh_media_meeting_teardowns_total{outcome="rejected_ownership"}` (`docs/observability/metrics/mh-service.md`). **The correspondence is ASYMMETRIC**: MH cannot tell why an MC was tearing down, so MH's `rejected_ownership` corresponds to MC's `rejected_ownership` **plus** `superseded_by_successor`, not to the like-named MC value alone. Comparing token to token shows a gap that grows on every rolling deploy and looks exactly like lost MC→MH messages. And the denominators differ even for the union — MC counts per (meeting, handler) terminal outcome, MH per request received (including retries of retryable failures) — so different denominators; do not sum, and do not build a ratio across them.
- **Usage**: Are ended meetings being released on their handlers? A sustained rate of failure outcomes (anything but `released` and `superseded_by_successor`) means MH edge budget and `MH_MAX_REGISTERED_MEETINGS` slots are leaking.
- **THE FAILURE PREDICATE IS STATED POSITIVELY**: `outcome=~"rejected_ownership|unimplemented|unavailable_exhausted|invalid_argument|error"`, **not** `outcome!~"released|superseded_by_successor"`. This section's standing rule (see `mc_media_mute_requests_total`) is that a negated predicate is correct only where the SUCCESS set is closed and small. **This metric's success set is demonstrably not closed** — it grew from `{released}` to `{released, superseded_by_successor}` inside one devloop, and under a negated predicate that new benign value would have joined the failure set silently and paged on every rolling deploy. So an eighth value defaults to NOT a failure and must be classified deliberately. **The classification obligation is recorded at `EndMeetingOutcome` in `media_routing/teardown.rs`**, because that is where a variant is added and nothing in Rust connects it to a PromQL rule.
- **`superseded_by_successor` is in NEITHER the numerator NOR the denominator** of `MCEndMeetingFailureRate`. **The denominator is `released` + the five failure values** — the releases that were MC's to make. It leaks nothing, and it arrives in bursts on every rolling deploy: left in the denominator it would dilute the ratio exactly while deploys are happening, the fail-quiet direction, masking a real failure during a rollout. (`released` stays in, as the non-zero-denominator guard requires.)
- **Alerts**: `MCEndMeetingOwnershipRejected` (`> 0`, `rejected_ownership` only), `MCEndMeetingFailureRate` (positive predicate, above). `superseded_by_successor` has **no alert**, recorded.
- **Recorded in**: `media_routing/teardown.rs::run` via `observability/metrics.rs::record_end_meeting`
- **Dashboard**: MC Overview - EndMeeting Outcomes (MH Coordination row)

### `mc_media_push_quiesce_total`
- **Type**: Counter
- **Description**: How one meeting teardown's DRAIN of its push workers ended — every in-flight `RegisterMeeting` must have RETURNED before `EndMeeting` goes out (`EndMeetingRequest`'s quiesce MUST)
- **Labels**:
  - `outcome`: `quiesced`, `timed_out`
  - `key_custody`: single value `operator`
- **Cardinality**: 2, bounded by `QuiesceOutcome::ALL`; zero-initialised
- **COUNTING UNIT: ONE INCREMENT PER MEETING TEARDOWN, plus one per handler REMOVAL** (story 4 MC-B2: a removal drains that one handler's worker through the same `quiesce`, the same Race-B ordering before its `EndMeeting`) (contrast `mc_media_end_meeting_total`, per (meeting, handler)). That is why the two are separate metrics: "the drain timed out" and "released on every handler" are routinely both true.
- **Unlike most of this family, this IS a clean denominator**: both values are server-driven and neither is client-inflatable, so `timed_out / (quiesced + timed_out)` is a legitimate ratio.
- **`timed_out` is the LEADING indicator of the edge-budget ratchet.** The drain waited `push_quiesce_bound_seconds` (MC's startup line), then waited once more before releasing (so an in-flight registration's deadline expires first), and still released. A late apply that was already queued at MH is refused there; a registration still in flight is only ORDERED by that wait — a property of the RPC layer that fails open. See the EndMeeting scenario in `docs/runbooks/mc-incident-response.md`.
- **Alert**: `MCPushQuiesceTimeouts` (warning, `> 0`)
- **Recorded in**: `media_routing/teardown.rs::quiesce` via `observability/metrics.rs::record_push_quiesce`
- **Dashboard**: MC Overview - Push Quiesce Outcomes (MH Coordination row)

### `mc_media_teardown_fence_backstop_total`
- **Expected-empty**: yes — reads zero forever on a healthy MC
- **Type**: Counter
- **Description**: A teardown fence lifted by its DEADLINE rather than by the teardown reporting completion
- **Labels**: `key_custody` (single value `operator`)
- **Cardinality**: 1; zero-initialised
- The controller FENCES a meeting id while its previous incarnation is being released (a create for it waits), because `EndMeeting` releases by meeting id alone and would otherwise release a re-created meeting. Completion is reported from a `Drop` guard on EVERY exit of the teardown task, a panic included — so this fires only if that task HUNG or vanished without unwinding. When it fires, creates for that id proceed, a still-running release may land on the new incarnation, and — for a meeting that ENDED rather than one removed at shutdown — GC is told it ended (the cause is recorded when the fence is raised), so the id stays re-assignable rather than stuck on `meeting_not_found`.
- **NOT mutually exclusive with `mc_media_push_quiesce_total{outcome="timed_out"}`**: a wedged teardown can record both. A backstop WITHOUT a matching timeout is a different fault — the task hung somewhere other than the drain.
- **Alert**: `MCTeardownFenceBackstop` (warning, `> 0`)
- **Recorded in**: `actors/controller.rs::teardown_complete` via `observability/metrics.rs::record_teardown_fence_backstop`
- **Dashboard**: MC Overview - Teardown Fence Backstops (MH Coordination row)

---

## Participant MH-Status Metrics (R-60)

Post-join client→MC reporting plane: a browser client sends
`ClientMessage{MediaConnectionUpdate}` reporting its per-handler connection
outcomes (by `handler_ref`), which MC counts at the boundary.

### `mc_participant_mh_status_total`
- **Type**: Counter
- **Description**: Total per-MH connection statuses reported in client
  `MediaConnectionUpdate` messages: one increment per status entry in the
  first `MAX_MH_STATUSES_PER_UPDATE` (64) of an update, counted before and
  independent of the `handler_ref` filter and the status-forward rate limit
- **Labels**:
  - `state`: Reported MH connection state — `connected`, `failed`,
    `disconnected`, `unspecified` (the proto enum is total-matched; an unknown
    wire value clamps to `unspecified`, never panics or drops)
- **Cardinality**: Low (4 states, bounded by the `MhState` enum)
- **NOT the connectivity source for visibility.** These statuses are
  CLIENT-ASSERTED and diagnostic only: MC never reads them to decide who hears
  whom, never narrows a participant's connectivity from them, and never takes a
  handler from them (a client-chosen handler reaching a send target is a
  redirect primitive). Connectivity is what the HANDLERS report —
  `mc_mh_notifications_received_total`. Since story 2 task 20.
- **Usage**: Observe client-perceived MH reachability; a rising `failed` share
  is an early signal of MH-edge connectivity problems the client sees before MC
  does
- **Since story 4 C1**: the client sends a status on every per-ref state
  TRANSITION (connected, failed, disconnected; ADR-0039 §4), not once per MH at
  join; a repeated failure while already failed/disconnected sends nothing, and
  only DECLINED repeats `failed` (it is the re-push trigger).
- **Labels never carry** `handler_ref`, `handler_set_version`, participant id or
  the client strings (`failure_reason` / `failure_code`, which MC drops unread).
- **Recorded in**: `webtransport/connection.rs::handle_media_connection_update`
  (the one emit site; story 4 P3 moved it there from the deleted url-keyed
  participant-actor map, same name, label and semantics)
- **Dashboard**: MC Overview - Client-Reported MH Status by State

### `mc_participant_mh_status_dropped_total`
- **Expected-empty**: yes — drops are over-limit or rate-limited refusals of client-reported status, zero on a well-behaved client
- **Type**: Counter
- **Description**: Total per-MH status drops on the client→MC reporting path,
  by reason. Two independent security bounds:
  - `over_limit`: a per-MESSAGE drop when a single `MediaConnectionUpdate`
    carries more than `MAX_MH_STATUSES_PER_UPDATE = 64` statuses (input
    amplification bound); the excess is refused before any per-entry work.
  - `rate_limited` (story 4 MC-D): a per-MESSAGE drop when the update's
    ref-keyed reports were NOT forwarded to the meeting actor because the
    connection's status-forward limiter was empty
    (`MH_STATUS_FORWARD_BURST`, `webtransport/connection.rs`). Counted once
    per update, never per status; an update with no ref-keyed report spends
    and counts nothing. Its statuses are still counted in
    `mc_participant_mh_status_total`.
- **Labels**:
  - `reason`: Drop reason — `over_limit` (per-message, oversized batch) or
    `rate_limited` (per-message, the hop
    into the shared meeting mailbox over rate). Emitted only through the
    `MH_STATUS_DROP_*` consts; zero-initialised from `MH_STATUS_DROP_REASONS`.
- **Cardinality**: Low (2 reasons; `cap` was retired by story 4 P3 with the
  url-keyed per-participant map it bounded)
- **Usage**: Detect a client packing an oversized batch into one frame
  (`over_limit`) or sending ref-keyed updates faster than the status-forward
  limiter allows (`rate_limited`) — both abuse/bug signals. No
  client-supplied strings are logged on either reject path (security control),
  so this counter is the only signal.
- **Recorded in**: `webtransport/connection.rs::handle_media_connection_update` (`over_limit`)
  and `forward_client_handler_reports` (`rate_limited`)
- **Dashboard**: MC Overview - Dropped Client MH Status

---

## Participant Departure Metrics (task #64 — roster leave latency)

These two counters make the disconnect/leave path observable, and distinguish a
clean tab-close from a crash/network-loss departure. Both labels are bounded
`&'static str`s mapped from internal enums via EXHAUSTIVE matches (a new variant is
a compile error, never an unbounded or mislabeled series); neither is ever a
client-controlled string, `handler_ref`, participant-id, or raw close-reason text.

### `mc_participant_disconnects_total`
- **Type**: Counter
- **Description**: Total participant transport disconnects, by transport-authenticated
  cause, recorded at the moment the departure is detected (before the immediate-vs-grace
  decision). Derived ONLY from the WebTransport `Connection::closed()` classification.
- **Labels**:
  - `cause`: `client_closed` (clean tab/app close → immediate removal, grace skipped),
    `connection_lost` (idle-timeout/abrupt loss → grace period kept for reconnection),
    `server_initiated` (local close — shutdown/drain — of a participant still rostered)
- **Cardinality**: Low (3 causes)
- **Usage**: Observe the idle-timeout path directly (otherwise hidden inside
  `leaves{reason="timeout"}`), verify the configured `MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS`
  bound is firing, and derive reconnect rate:
  `disconnects{connection_lost} − leaves{timeout} ≈ reconnected within grace`.
  A `client_closed` disconnect always pairs with a `leaves{reason="voluntary"}`; a
  `connection_lost` disconnect resolves LATER as either a reconnect or a
  `leaves{reason="timeout"}`. The converse does not hold: `leaves{voluntary}` ALSO
  counts deliberate leaves (the SDK's `LeaveRequest`), which remove the participant
  before its transport ends and so emit NO disconnect (the close MC then sends finds
  the participant gone and is not counted).
- **Only the end of the participant's LIVE connection counts**: a superseded
  connection's end (after a reconnect on another connection) neither removes the
  participant nor starts a grace, and is not counted.
- **Recorded in**: `actors/meeting.rs::handle_disconnect`

### `mc_participant_leaves_total`
- **Type**: Counter
- **Description**: Total participant roster REMOVALS — one per `ParticipantLeft`
  broadcast — by leave reason. Emitted at the single roster-removal choke-point, so a
  `Left` broadcast can never occur without a matching increment.
- **Labels**:
  - `reason`: `voluntary` (clean transport close OR the deliberate `LeaveRequest` —
    grace skipped),
    `timeout` (disconnect grace period expired), `removed` (host-removed),
    `meeting_ended` (meeting ended)
  - **Emission honesty (ADR-0032 expected-vs-enforced):** `removed` is RESERVED —
    the enum variant, the `Kicked` wire-map (`handler.rs`), and the exhaustive label
    map are in place, but there is NO production emission site yet (no host-remove
    handler routes through `remove_and_broadcast_left`). Today only `voluntary`,
    `timeout`, and `meeting_ended` are actually emitted; `removed` will light up when
    the host-remove path lands.
- **Cardinality**: Low (4 reasons; `removed` reserved, see above)
- **Usage**: A deliberate leave (`LeaveRequest`; INFO "Participant left (LeaveRequest)
  — removing immediately") or a clean tab-close shows as `voluntary`; a crash/network-loss that did not
  reconnect shows as `timeout`. A rising `timeout` share is the primary signal of
  involuntary departures (network issues / crashes) — see the disconnect-reason runbook
  section.
- **Recorded in**: `actors/meeting.rs::remove_and_broadcast_left` (voluntary/timeout/removed)
  and `actors/meeting.rs::handle_close_meeting` (meeting_ended — the MC-side meeting
  lifecycle close, renamed from `handle_end_meeting` in story 2 task 12 so that
  `EndMeeting` names only the MC→MH release RPC, which records no leave reason)

### `mc_join_display_name_resolved_total`
- **Type**: Counter
- **Description**: How a joining participant's roster display name was resolved — one per
  successful join, at the `handle_join` name sink. Complements the AC-side
  `ac_meeting_token_display_name_total`, which covers only the token ISSUANCE vector: this
  metric makes the MC CONSUMER side observable, so a name lost between issuance and roster
  render (e.g. an old `#[serde(default)]`-empty token) does not degrade silently.
- **Labels**:
  - `outcome`: `present` (the validated meeting-token claim carried a display name, used
    verbatim), `fallback` (the claim was empty → the generic `Participant N` label was
    substituted)
  - The label is one of two fixed `&'static str` literals; it is NEVER the display-name
    value itself (display_name is PII and must never become a metric label).
- **Cardinality**: Low (2 outcomes)
- **Usage**: A rising `fallback` share is the "fail loudly" signal that registered names are
  not reaching the roster (a truncation/empty-claim edge, or stale tokens minted before the
  display-name feature). Under healthy issuance this should be almost entirely `present`.
- **Recorded in**: `actors/meeting.rs::handle_join`

**Worst-case roster-remove latency (SSoT — derived from config, not a fixed number):**
- Deliberate leave (the SDK's `LeaveRequest`): ≈ network RTT (sub-second). Removed on
  receipt; the grace period is never entered.
- Clean tab-close: ≈ network RTT (sub-second). `Connection::closed()` fires immediately
  and the grace period is skipped.
- Crash / network-loss: `MC_QUIC_MAX_IDLE_TIMEOUT_SECONDS` + `MC_DISCONNECT_GRACE_PERIOD_SECONDS`
  (enforced by every meeting actor; echoed as `mc_meeting_disconnect_grace_seconds`)
  + one `LIFETIME_TICK` (`actors/meeting_timers.rs`, the grace-check interval). With the base
  values: `10 + 30 + 5 = 45s`. See the MC incident runbook for the operational budget + PromQL.

---

## Token Manager Metrics (ADR-0010 Section 4a)

### `mc_token_refresh_total`
- **Type**: Counter
- **Description**: Total token refresh attempts
- **Labels**:
  - `status`: Refresh outcome (`success`, `error`)
- **Cardinality**: Low (2)
- **Usage**: Track token refresh rate and success
- **Recorded in**: `token_manager.rs` after refresh attempt completes

### `mc_token_refresh_duration_seconds`
- **Type**: Histogram
- **Description**: Token refresh operation duration
- **Labels**: None
- **Buckets**: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
- **Cardinality**: 1
- **Usage**: Monitor token refresh latency

### `mc_token_refresh_failures_total`
- **Expected-empty**: yes — every series is a token-refresh failure, so a healthy token manager reads zero
- **Type**: Counter
- **Description**: Token refresh failures by error type
- **Labels**:
  - `error_type`: Failure type (`http`, `auth_rejected`, `invalid_response`, `acquisition_failed`, `configuration`, `channel_closed`)
- **Cardinality**: Low (6)
- **Alert**: High rate indicates AC connectivity issues
- **Recorded in**: `token_manager.rs` on refresh failure only

---

## gRPC Auth Layer 2 Metrics (ADR-0003)

### `mc_caller_type_rejected_total`
- **Expected-empty**: yes — any caller-type rejection is a misconfiguration/bug, so this reads zero when healthy
- **Type**: Counter
- **Description**: Total Layer 2 service_type routing rejections (valid token, wrong caller for gRPC service)
- **Labels**:
  - `grpc_service`: Target gRPC service name (`MeetingControllerService`, `MediaCoordinationService`)
  - `expected_type`: Expected service_type for the gRPC service (`global-controller`, `media-handler`)
  - `actual_type`: Caller's `service_type` claim, **clamped** at the emit site (`common::service_type::service_type_metric_label`) to the recognized identities (`global-controller`, `media-handler`, `meeting-controller`), plus `unknown` (claim absent) and `other` (present-but-unrecognized — a forged/off-spec claim). A recognized-but-wrong identity keeps its real value; only genuinely-unrecognized strings collapse to `other`.
- **Cardinality**: Low — `actual_type` is bounded to 5 values by the emit-site clamp (3 identities + `unknown` + `other`), independent of the peer-controlled claim; `grpc_service` (2) and `expected_type` (2) are path-fixed literals.
- **Alert**: ANY non-zero value indicates a bug or misconfiguration
- **Usage**: Detect service-to-service routing errors, misconfigured tokens
- **Recorded in**: `grpc/auth_interceptor.rs` on Layer 2 rejection
- **Dashboard**: MC Overview - Caller Type Rejections (ADR-0003 Layer 2)

---

## Token Manager Metrics (ADR-0010 Section 4a)

### `mc_token_refresh_total`
- **Type**: Counter
- **Description**: Total token refresh attempts
- **Labels**:
  - `status`: Refresh outcome (success, error)
- **Cardinality**: 2
- **Usage**: Track token refresh rate and success
- **Example**:
  ```promql
  rate(mc_token_refresh_total{job="mc-service", status="error"}[5m])
  ```

### `mc_token_refresh_duration_seconds`
- **Type**: Histogram
- **Description**: Token refresh operation duration
- **Labels**: None (aggregated)
- **Buckets**: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
- **Cardinality**: 1
- **Usage**: Monitor token refresh latency
- **Example**:
  ```promql
  histogram_quantile(0.99,
    sum(rate(mc_token_refresh_duration_seconds_bucket{job="mc-service"}[5m])) by (le)
  )
  ```

### `mc_token_refresh_failures_total`
- **Type**: Counter
- **Description**: Token refresh failures by error type
- **Labels**:
  - `error_type`: Type of failure (http, auth_rejected, invalid_response, acquisition_failed, configuration, channel_closed)
- **Cardinality**: 6
- **Alert**: High rate indicates AC connectivity issues
- **Example**:
  ```promql
  sum(rate(mc_token_refresh_failures_total{job="mc-service"}[5m])) by (error_type)
  ```

---

## Internal TLS Metrics (ADR-0041 §7)

Recorded by `observability::metrics::record_tls_event` from the events of the shared TLS
stack (`common::tls`). Every label value is a variant of a closed enum there.

### `mc_tls_handshake_failures_total`
- **Type**: Counter
- **Description**: TLS handshakes on an internal link that failed
- **Labels**:
  - `side`: which end MC was (`server` = an inbound connection to MC's listeners, `client` = MC dialling an internal server)
  - `reason`: `unknown_ca`, `wrong_name`, `expired`, `bad_certificate`, `not_tls`, `peer_alert`, `no_common_parameters`, `timeout`, `io`, `other`
- **Cardinality**: Low (2 sides × 10 reasons = 20 series)
- **Usage**: `side="server", reason="not_tls"` is a plaintext client of MC (a caller or probe not yet on TLS); `reason="peer_alert"` on the server side is a caller refusing MC's certificate (wrong CA bundle or expected name). Alert: `MCTlsHandshakeFailures`
- **Call Sites**: `common::tls::TlsListener` (server side); `common::tls::TrustBundle` verifier and gRPC connector (client side)

### `mc_tls_reloads_total`
- **Type**: Counter
- **Description**: Loads of TLS material from its mounted files: once at startup and once per change
- **Labels**:
  - `material`: `certificate` (MC's server certificate and key), `ca_bundle`
  - `outcome`: `success`, `error` (the changed files could not be loaded; the previous material stays in use)
- **Cardinality**: Low (2 × 2 = 4 series)
- **Usage**: `outcome="error"` means a renewed certificate is not being served. Alert: `MCTlsReloadFailures`
- **Call Sites**: `common::tls::ServerIdentity`, `common::tls::TrustBundle`

### `mc_tls_certificate_not_after_seconds`
- **Type**: Gauge
- **Description**: Expiry of the server certificate this process has loaded, in seconds since the Unix epoch
- **Labels**: None
- **Usage**: `mc_tls_certificate_not_after_seconds - time()` is the time left. cert-manager renews 30 days before expiry, so less than 14 days left means renewal or reload is broken. Alert: `MCTlsCertificateExpiringSoon`
- **Call Sites**: `common::tls::ServerIdentity` (startup and each reload)

---

## Error Metrics

### `mc_errors_total` — NOT EMITTED (no recording site exists)

> **This metric does not exist.** Nothing in `crates/` records it; `McError::error_type_label()`'s doc
> (`crates/mc-service/src/errors.rs`) only reserves the name for a future global error counter. Any
> query against it returns no data, which is indistinguishable from "healthy and flat" — so the
> example below is marked NON-FUNCTIONAL rather than deleted, and the row is kept so a grep for
> the name lands here. What to read instead today: `mc_session_join_failures_total{error_type}` for
> join-path errors (present at zero over its join-reachable values) and `mc_actor_panics_total` for
> actor faults. The fields below describe the reserved design, not a live series.

- **Type**: Counter
- **Description**: Total errors by operation and type
- **Labels**:
  - `operation`: Operation that failed (token_refresh, gc_heartbeat, redis_session, meeting_join, session_binding)
  - `error_type`: Error classification — the authoritative value set is `McError::error_type_label()`
    (`crates/mc-service/src/errors.rs`), a wildcard-free match; do NOT re-list it here (an inline copy drifted
    from 18 to the method's full range and is the exact restated-roster rot `mh-service.md` §header warns of).
  - `status_code`: Signaling error code as string (2, 3, 4, 5, 6, 7)
- **Cardinality**: Medium (~90 combinations, bounded by operations and error types)
- **Usage**: Track error rates by type, identify patterns in failures
- **Example** (NON-FUNCTIONAL — the series does not exist; see the note above):
  ```text
  sum(rate(mc_errors_total{job="mc-service"}[5m])) by (operation, error_type)
  ```

---

## Prometheus Query Examples

### Active Meetings
```promql
sum(mc_meetings_active)
```

### Redis p99 Latency
```promql
histogram_quantile(0.99,
  sum(rate(mc_redis_latency_seconds_bucket[5m])) by (le)
)
```

### GC Heartbeat Success Rate
```promql
sum(rate(mc_gc_heartbeats_total{status="success"}[5m])) /
sum(rate(mc_gc_heartbeats_total[5m]))
```

### Join Success Rate
```promql
sum(rate(mc_session_joins_total{status="success"}[5m])) /
sum(rate(mc_session_joins_total[5m]))
```

### Join Duration p95
```promql
histogram_quantile(0.95,
  sum(rate(mc_session_join_duration_seconds_bucket{status="success"}[5m])) by (le)
)
```

### JWT Validation Failure Rate
```promql
sum(rate(mc_jwt_validations_total{result="failure"}[5m])) /
sum(rate(mc_jwt_validations_total[5m]))
```

### JWT Validation Failures by Reason
```promql
sum(rate(mc_jwt_validations_total{result="failure"}[5m])) by (failure_reason)
```

### Connection Rejection Rate
```promql
sum(rate(mc_webtransport_connections_total{status="rejected"}[5m])) /
sum(rate(mc_webtransport_connections_total[5m]))
```

### Join Failures by Error Type
```promql
sum(rate(mc_session_join_failures_total[5m])) by (error_type)
```

### RegisterMeeting RPC Success Rate
```promql
sum(rate(mc_register_meeting_total{status="success"}[5m])) /
sum(rate(mc_register_meeting_total[5m]))
```

### RegisterMeeting RPC Latency p99
```promql
histogram_quantile(0.99,
  sum(rate(mc_register_meeting_duration_seconds_bucket[5m])) by (le)
)
```

### MH Notification Rate by Event
```promql
sum(rate(mc_mh_notifications_received_total[5m])) by (event_type)
```

### Token Refresh Failures by Reason
```promql
sum(rate(mc_token_refresh_failures_total[5m])) by (error_type)
```

### Involuntary Departure Share (timeout leaves)
```promql
sum(rate(mc_participant_leaves_total{reason="timeout"}[5m])) /
sum(rate(mc_participant_leaves_total[5m]))
```
A rising share indicates crashes / network loss (not clean tab-closes). Gate on a
volume floor before alerting — see the MC incident runbook.

### Disconnect Cause Breakdown
```promql
sum(rate(mc_participant_disconnects_total[5m])) by (cause)
```

### Reconnect Rate (within grace)
```promql
sum(rate(mc_participant_disconnects_total{cause="connection_lost"}[5m])) -
sum(rate(mc_participant_leaves_total{reason="timeout"}[5m]))
```

---

## SLO Definitions

### Redis Latency
- **SLI**: p99 Redis operation duration
- **Threshold**: < 10ms
- **Window**: 30 days
- **Objective**: 99.9% of operations under threshold

### Token Refresh Latency
- **SLI**: p99 token refresh duration
- **Threshold**: < 5s
- **Window**: 30 days
- **Objective**: 99.9% of refreshes under threshold

---

## Cardinality Management

All MC service metrics follow strict cardinality bounds per ADR-0011:

| Label | Bound | Values |
|-------|-------|--------|
| `actor_type` | 3 | `controller`, `meeting`, `participant` |
| `operation` | ~10 | Bounded by Redis commands |
| `state` | 4 | `connected`, `failed`, `disconnected`, `unspecified` (participant MH status) |
| `reason` (fencing) | 2-3 | `stale_generation`, `concurrent_write` |
| `reason` (mh-status drop) | 2 | `over_limit` (per-message, oversized batch), `rate_limited` (per-message, status-forward limiter empty) |
| `status` | 2-3 | `success`, `error`/`failure`, `accepted`/`rejected` |
| `heartbeat_type` | 2 | `fast`, `comprehensive` |
| `result` | 2 | `success`, `failure` (JWT validation) |
| `token_type` | 3 | `meeting`, `guest`, `service` (JWT validation) |
| `failure_reason` | 6 | `none`, `signature_invalid`, `expired`, `missing_token`, `scope_mismatch`, `malformed` (JWT validation) |
| `error_type` (join failures) | ~19 | Bounded by `McError` enum variants |
| `error_type` (token refresh) | 6 | `http`, `auth_rejected`, `invalid_response`, `acquisition_failed`, `configuration`, `channel_closed` |
| `event_type` | 2 | `connected`, `disconnected` (MH notifications) |
| `grpc_service` | 2 | `MeetingControllerService`, `MediaCoordinationService` (Layer 2 auth) |
| `expected_type` | 3 | `global-controller`, `media-handler`, `meeting-controller` (Layer 2 auth) |
| `actual_type` | 5 | `global-controller`, `media-handler`, `meeting-controller`, `unknown`, `other` — emit-site clamp (`common::service_type::service_type_metric_label`); `other` = present-but-unrecognized claim |

**Total Estimated Cardinality**: ~115 time series (well within Prometheus limits) — +4 `state` (participant MH status) and +2 `reason` (mh-status drop: `over_limit`, `rate_limited`) over the prior ~105, plus a bounded `actual_type` clamp domain (`other` bucket + `meeting-controller` now zero-init'd) on `mc_caller_type_rejected_total`.

---

## References

- **ADR-0011**: Observability standards and metric naming conventions
- **ADR-0023**: Meeting Controller design (Section 11: Observability)
- **Implementation**: `crates/mc-service/src/observability/metrics.rs`
- **Dashboard**: `infra/grafana/dashboards/mc-overview.json`
