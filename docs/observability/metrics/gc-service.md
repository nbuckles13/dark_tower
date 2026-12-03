# Global Controller Metrics Catalog

**Service**: Global Controller (gc-service)
**Implementation**: `crates/gc-service/src/observability/metrics.rs`
**Job Label**: `gc-service-local` (local development), `gc-service` (production)

All GC service metrics follow ADR-0011 naming conventions with the `gc_` prefix.

---

## HTTP Metrics

### `gc_http_requests_total`
- **Zero-init**: exempt — status_code is a raw HTTP status u16 and method a raw HTTP verb, an unbounded runtime-discovered label domain
- **Type**: Counter
- **Description**: Total HTTP requests received
- **Labels**:
  - `method`: HTTP method (GET, POST, PATCH, DELETE, etc.)
  - `endpoint`: Normalized endpoint path (e.g., `/api/v1/meetings/{code}`)
  - `status_code`: HTTP response status code — raw code as a string
    (`"200"`, `"400"`, `"401"`, `"403"`, `"404"`, `"500"`, etc.)
- **Cardinality**: nominal worst-case ~1,365 combinations (7 methods × 13 `normalize_endpoint` outputs — `/`, `/health`, `/ready`, `/metrics`, `/api/v1/me`, `/api/v1/media-handlers/selectable`, `/api/v1/meetings`, the two telemetry paths, the three meeting templates, `/other` —
  × ~15 realistic status codes) notionally nudges the ADR-0011 §62-63 1,000/metric
  ceiling, but observed series stay well under 300 because no single
  (method, endpoint) pair surfaces more than ~3 codes in practice (e.g., `POST
  /api/v1/meetings` emits roughly 200/400/401/500, not 15 codes). The catalog
  ceiling holds in practice; revisit if a new endpoint surfaces >5 distinct codes.
- **Usage**: Track request rate and error distribution by endpoint. Derive
  category breakdowns via PromQL regex on `status_code` (e.g., `"2.."` for
  success, `"[45].."` for errors, `"5.."` for server errors). No separate
  category label is emitted — aligns with AC's canonical shape per ADR-0031.
- **Example**:
  ```promql
  # Total request rate
  rate(gc_http_requests_total{job="gc-service-local"}[5m])

  # Server-error rate (5xx)
  sum(rate(gc_http_requests_total{status_code=~"5.."}[5m]))
  ```

### `gc_http_request_duration_seconds`
- **Type**: Histogram
- **Description**: HTTP request duration in seconds
- **Labels**:
  - `method`: HTTP method
  - `endpoint`: Normalized endpoint path
  - `status_code`: HTTP response status code — raw code as a string
    (matches `gc_http_requests_total`)
- **Buckets**: [0.005, 0.010, 0.025, 0.050, 0.100, 0.150, 0.200, 0.300, 0.500, 1.000, 2.000]
- **SLO Target**: p95 < 200ms (per ADR-0010)
- **Cardinality**: same worst-case framing as `gc_http_requests_total` — nominal
  ~1,050 label combinations nudges the 1,000/metric ceiling, observed stays well
  under 300 in practice. Note: `_bucket` time series ≈ 12× the label cardinality
  per the metrics library's histogram expansion, so the bucket surface is a
  separate (larger) concern tracked by `validate-histogram-buckets.sh`.
- **Usage**: Monitor request latency, calculate percentiles for SLO tracking.
  Filter by `status_code=~"2.."` to exclude error paths from latency SLOs if
  desired.
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_http_request_duration_seconds_bucket{job="gc-service-local"}[5m])) by (le)
  ) * 1000
  ```

---

## MC Assignment Metrics

### `gc_mc_assignments_total`
- **Type**: Counter
- **Description**: Total MC assignment attempts
- **Labels**:
  - `status`: Assignment outcome (success, rejected, error)
  <!-- ANCHOR (DRY): rejection_reason values are enumerated by the terminal match in
       crates/gc-service/src/services/mc_assignment.rs (the source of truth). Mirrors —
       edit in lockstep: this list, the Cardinality-Management table below, the
       gc-incident-response.md legend, and alerts.md GCMCAssignmentFailures response. -->
  - `rejection_reason`: Reason for rejection — emitted values: `at_capacity`, `draining`,
    `unhealthy`, `unspecified`, `no_mcs_available`, `invalid_request`, `commit_budget_exceeded`,
    `meeting_closed`, `none` (success path).
    Also `rpc_failed (declared/unemitted — see note)`.
    - `invalid_request` — GC sent a malformed `AssignMeetingWithMh` (empty MH selection, or an
      MH with an empty `grpc_endpoint`). A GC-side contract violation surfaced by MC; recorded with
      `status="error"` and GC fails fast rather than retrying the pool. It is **not** a controller
      health problem — do not read it as a sick fleet.
    - `commit_budget_exceeded` — the last attempt's MC accepted, but GC could not commit the
      assignment row within `GC_ASSIGN_COMMIT_BUDGET_MS` (ADR-0010 §3), so no row was written and
      the accepting MC holds a fenced orphan. `status="error"`: a GC→database latency problem, not
      an MC one.
    - `meeting_closed` — the last attempt's MC accepted, but the meeting was no longer `active`
      when the assignment row came to commit (a notify or release sweep ended it under the join;
      ADR-0010 §3 meeting release). No row is written and the accepting MC holds a fenced orphan;
      the join re-runs admission once. `status="error"`. Occasional is ordinary concurrency.

  > **Note**: `rpc_failed` is **declared but not currently emitted**. An all-RPC-failed assignment
  > exhaustion surfaces as `no_mcs_available` (the `Err` branch at `mc_assignment.rs` sets no
  > rejection reason), which is **indistinguishable from a genuinely empty pool**. Reconciling
  > `rpc_failed` — the runbook Scenario D and the two tests (`metrics.rs`,
  > `mc_assignment_metrics_integration.rs`) — with emission is tracked in `docs/TODO.md`
  > §Observability Debt (the `declared/unemitted` tag is provisional pending that reconciliation).
- **Cardinality**: Low (~19 combinations)
- **Usage**: Track assignment success rate and failure patterns. `status="success"` fires on
  BOTH paths — a new assignment and the reuse of an existing live one (R-6; its MC still
  heartbeats, whatever its `health_status`) — so it counts
  joins that obtained an MC, not new meetings.
- **Example**:
  ```promql
  sum(rate(gc_mc_assignments_total{status="success"}[5m])) /
  sum(rate(gc_mc_assignments_total[5m]))
  ```
- **Example — assignment reuse (join stickiness) rate, R-6**:
  <!-- ANCHOR (DRY): this identity holds only while `gc_mh_selections_total` is recorded at a
       single site, the new-assignment branch of `assign_meeting_with_mh`
       (crates/gc-service/src/services/mc_assignment.rs, which carries the mirror anchor).
       `MhSelectionService::select` has a second caller (AcquireMediaHandler) but records no
       metrics; replacements are `gc_mh_replacement_requests_total`. A second RECORDING site
       must update this expression. -->
  ```promql
  1 - (
    sum(rate(gc_mh_selections_total{status="success"}[5m]))
    /
    sum(rate(gc_mc_assignments_total{status="success"}[5m]))
  )
  ```
  Approximate in a known direction: a selection followed by every MC rejecting increments the
  numerator with no matching `gc_mc_assignments_total{status="success"}`, so this
  **under-reports** the reuse rate (the safe direction for a stickiness SLI). The reuse-path debug
  log is off at production log levels, so this is the production answer to "are joins sticky?".
  **A rejoin after the meeting ENDED is a new assignment, not a reuse** (story 2 task 12): MC
  tells GC when a meeting's last participant leaves, GC ends the assignment row, and the next join
  revives it on the new-assignment branch — a fresh MH selection. So stickiness here means "within
  one meeting incarnation"; ordinary meeting turnover lowers this rate by design.

### `gc_mc_assignment_duration_seconds`
- **Type**: Histogram
- **Description**: Time to assign meeting to MC
- **Labels**:
  - `status`: Assignment outcome (success, rejected, error)
- **Buckets**: [0.005, 0.010, 0.015, 0.020, 0.030, 0.050, 0.100, 0.250, 0.500]
- **SLO Target**: p95 < 20ms (per ADR-0010)
- **Cardinality**: Low (3 statuses)
- **Usage**: Monitor assignment latency for SLO compliance — subject to the population note below.
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_mc_assignment_duration_seconds_bucket{status="success"}[5m])) by (le)
  ) * 1000
  ```
- **Population note (R-6)**:
  <!-- ANCHOR (DRY): the population-dilution caveat is stated in full here; mirrors carrying a
       one-line pointer — edit in lockstep; SEVEN mirror sites in three files:
       infra/docker/prometheus/rules/gc-alerts.yaml (GCMCAssignmentSlow, GCHighJoinLatency);
       docs/runbooks/gc-incident-response.md (Scenario 2 Diagnosis step 4, Scenario 2 Common
       Root Causes item 2, Scenario 3 Symptoms); docs/observability/alerts.md
       (GCMCAssignmentSlow, GCHighJoinLatency sections). Cite by name/heading only, never by
       line number.
       Resolution options live only in docs/TODO.md §Observability Debt. -->
  Since the reuse path no longer performs MH selection, reused assignments are substantially
  faster than new ones and both emit `status="success"` — the histogram is strongly bimodal with
  no label separating the modes. New assignments are ~1/N of joins for a meeting of N
  participants, so at mean meeting size ≳ 20 they sit below the p95 cut and `GCMCAssignmentSlow`
  loses sensitivity to new-assignment latency entirely. Read the p95 drop at the R-6 roll as this
  population shift, **not** as a latency improvement, and do not tighten the 20 ms threshold
  against the diluted population. Separating the modes is tracked in `docs/TODO.md`
  §Observability Debt.

  Latency detection on the new-assignment path is diluted on **both** GC latency rules —
  `GCMCAssignmentSlow` and `GCHighJoinLatency` (`gc_meeting_join_duration_seconds` mixes the same
  populations for the same 1/N reason). The surviving detection is **error-side only**:
  `GCMCAssignmentFailures` and `GCHighJoinFailureRate`, neither touched by this change. Do not
  build replacement latency coverage — the error-side rules already cover the failure modes; what
  is lost is sensitivity to *slow* new assignments, not to *failed* ones.

### `gc_meeting_end_notifications_total`
- **Type**: Counter
- **Description**: What GC did with each `NotifyMeetingEnded` from an MC (ADR-0010 §3). The notify is
  FENCED: GC ends only the live row of (meeting, region) whose controller AND `assignment_id` both
  match the notify, decided in ONE statement (`MeetingAssignmentsRepository::end_assignment`).
- **Labels**:
  - `outcome`:
    - `ended` — the named incarnation was live and is now ended (the normal case).
    - `already_ended` — THIS incarnation's row exists and was already ended: a re-sent notify (MC
      retries every failure, since a duplicate can end nothing else), or the backstop got there
      first. Exact by construction (the probe matches controller AND `assignment_id`). Benign.
    - `fenced` — no row of this incarnation exists, so nothing was ended: a late notify after a
      revive or a failover re-point replaced its row, or the end of an ORPHAN meeting whose row
      never committed (an MC that accepted an assignment whose row another GC won, or whose row
      was abandoned past the accept->commit budget). The WARN log `gc.grpc.notify_meeting_ended`
      "Meeting-ended notify fenced" carries `meeting_id`, `mc_id`, `assignment_id` and
      `caller_sub`.
  Validation failures (`INVALID_ARGUMENT`) and DB errors are in none of these (DB errors:
  `gc_db_queries_total{operation="end_assignment",status="error"}`). Both non-`ended` outcomes
  answer MC with `NOT_CURRENT`, a success: MC stops retrying.
  `outcome="ended"` ends an ASSIGNMENT row; it releases the MEETING only when that was the
  meeting's last live row in any region, so `gc_meeting_releases_total{path="notify"}` <=
  `gc_meeting_end_notifications_total{outcome="ended"}`. The gap is meetings still live in another
  region. It is not a defect.
- **Cardinality**: 3 series. Zero-initialized.
- **Semantics**: before the fence, every `fenced` increase here would have been a live meeting's
  row ended under it (a split meeting). Occasional `fenced` is expected at ordinary concurrency
  (two first joins racing). A SUSTAINED rate is the detection signal for the accept->commit budget
  being breached (`GC_ASSIGN_COMMIT_BUDGET_MS`): rows committing after MC already ended the
  meeting, which leaves the row naming an MC that no longer holds it — joins to that meeting id
  then fail with `meeting_not_found` until that MC stops heartbeating. Correlate with
  `gc_db_queries_total{operation="atomic_assign",status="error"}` and the
  `gc.repository.assignments` WARN "accept->commit budget exhausted".
- **Example**:
  ```promql
  sum by(outcome) (increase(gc_meeting_end_notifications_total[5m]))
  ```

---

## Database Metrics

### `gc_db_queries_total`
- **Type**: Counter
- **Description**: Total database queries executed
- **Labels**:
  - `operation`: Query operation — a CLOSED set of literals passed at the `record_db_query` call sites (the
    30 in `GC_DB_QUERY_OPERATIONS`, `observability/metrics.rs`); never a runtime string. Meeting lifecycle
    (ADR-0010 §3 meeting release): `admit_meeting`, `readmit_meeting`, `get_meeting_status`,
    `sweep_orphaned_meetings`, `sweep_unstarted_meetings` (`activate_meeting` was removed; admission
    replaces it).
  - `status`: Query outcome (`success`, `error`) — the binary `if is_ok()` result.
- **Cardinality**: `operation × {success, error}` = 60 series. Every pair is real (each operation can succeed
  or fail), so this is a full enumeration, not a sparse pair-set; a domain check may treat it as the product
  of the two closed lists. Zero-initialized (present-at-zero) — the rare error series (e.g. a failing
  `atomic_assign`) are low-volume and were previously masked. `GC_DB_QUERY_OPERATIONS` is the source of truth.
- **`register_mh_txn`** (replaces `register_mh`): ONE sample over the whole RegisterMH transaction (advisory
  lock, selects, supersede DELETE, upsert, commit). `success` for every completed decision INCLUDING the rule's
  reject arms (`address_conflict`, `endpoint_changed`: the queries ran and the rule refused); `error` for a
  database failure OR a registry-invariant breach observed under the lock (short supersede DELETE, upsert not
  affecting one row: a GC bug). This is the ONLY signal for a registration that failed internally (it records
  no `gc_mh_registrations_total` outcome); the GC error log line distinguishes the two causes.
- **`create_meeting` / `readmit_meeting` / `end_assignment` / `sweep_*_meetings`**: each sample covers its
  whole meeting-lifecycle transaction (org-row lock where cap-gated, then the statement). `error` includes
  a lock wait past `GC_MEETING_LOCK_TIMEOUT_MS` or a deadlock, which the HTTP paths surface as the
  retryable 503 `RETRY_LATER` (`error_type="lock_contention"`).
- **`get_active_assignment_region`** (story 4 GC-3): the `AcquireMediaHandler` ownership check. `error` also
  covers a controller found active in more than one region for one meeting (a broken invariant; GC error log).
- **Usage**: Track database query rates and failures by operation
- **Example**:
  ```promql
  sum(rate(gc_db_queries_total{status="error"}[5m])) by (operation)
  ```

### `gc_db_query_duration_seconds`
- **Type**: Histogram
- **Description**: Database query duration
- **Labels**:
  - `operation`: Query operation type
- **Buckets**: [0.001, 0.002, 0.005, 0.010, 0.020, 0.050, 0.100, 0.250, 0.500, 1.000]
- **SLO Target**: p99 < 50ms
- **Cardinality**: Low (~15 operations)
- **Usage**: Monitor database query latency, identify slow queries
- **Example**:
  ```promql
  histogram_quantile(0.99,
    sum(rate(gc_db_query_duration_seconds_bucket{job="gc-service-local"}[5m])) by (le, operation)
  ) * 1000
  ```

---

## Token Manager Metrics (ADR-0010 Section 4a)

### `gc_token_refresh_total`
- **Type**: Counter
- **Description**: Total token refresh attempts
- **Labels**:
  - `status`: Refresh outcome (success, error)
- **Cardinality**: Low (2 statuses)
- **Usage**: Track token refresh rate and success
- **Example**:
  ```promql
  rate(gc_token_refresh_total{status="error"}[5m])
  ```

### `gc_token_refresh_duration_seconds`
- **Type**: Histogram
- **Description**: Token refresh operation duration
- **Labels**: None (aggregated)
- **Buckets**: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
- **Cardinality**: 1 (no labels)
- **Usage**: Monitor token refresh latency
- **Example**:
  ```promql
  histogram_quantile(0.99,
    sum(rate(gc_token_refresh_duration_seconds_bucket[5m])) by (le)
  )
  ```

### `gc_token_refresh_failures_total`
- **Expected-empty**: yes — every series is a token-refresh failure, zero when the token manager is healthy
- **Type**: Counter
- **Description**: Token refresh failures by error type
- **Labels**:
  - `error_type`: Type of failure (http, auth_rejected, invalid_response, acquisition_failed, configuration, channel_closed)
- **Cardinality**: Low (6 error types)
- **Alert**: High rate indicates AC connectivity issues
- **Usage**: Diagnose token refresh failures
- **Example**:
  ```promql
  sum(rate(gc_token_refresh_failures_total[5m])) by (error_type)
  ```

---

## Meeting Creation Metrics

### `gc_meeting_creation_total`
- **Type**: Counter
- **Description**: Total meeting creation attempts
- **Labels**:
  - `status`: Creation outcome (success, error)
- **Cardinality**: Low (2 statuses)
- **Usage**: Track meeting creation rate and success
- **Example**:
  ```promql
  rate(gc_meeting_creation_total{status="error"}[5m])
  ```

### `gc_meeting_creation_duration_seconds`
- **Type**: Histogram
- **Description**: Meeting creation operation duration (end-to-end handler time)
- **Labels**:
  - `status`: Creation outcome (success, error)
- **Buckets**: [0.005, 0.010, 0.025, 0.050, 0.100, 0.150, 0.200, 0.300, 0.500, 1.000]
- **Cardinality**: Low (2 statuses)
- **Usage**: Monitor meeting creation latency, identify slow DB or code-generation paths
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_meeting_creation_duration_seconds_bucket{status="success"}[5m])) by (le)
  )
  ```

### `gc_meeting_creation_failures_total`
- **Expected-empty**: yes — every series is a creation failure, so a healthy path reads zero
- **Type**: Counter
- **Description**: Meeting creation failures by error type
- **Labels**:
  - `error_type`: Type of failure. Ten values:
    - `bad_request`, `unauthorized`, `internal`, `db_error`, `code_collision`
      (`bad_request` also covers a `scheduled_start_time` outside
      `[now - GC_MEETING_UNSTARTED_EXPIRY_SECONDS, now + GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS]`)
    - `lock_contention` — the org-row lock wait exceeded `GC_MEETING_LOCK_TIMEOUT_MS` (or a
      deadlock): retryable `503 RETRY_LATER`, never a refusal. A sustained rate means create /
      re-admission is contending on some org's row lock (an org at or near its cap under
      concurrent load). The metric carries no org label by design.
    - `forbidden` — **role denial only**. Before story R-6 (2026-08-14) this
      value also carried organization-cap exhaustion; it no longer does.
    - `org_limit` — the organization is at `max_concurrent_meetings`. A routine
      policy refusal (`403 ORGANIZATION_MEETING_LIMIT_EXCEEDED`).
    - `org_inactive` — the organization row exists with `is_active = false`
      (`403 ORGANIZATION_INACTIVE`). Expected to read a permanent zero (present-at-zero); see below.
    - `org_not_provisioned` — a valid token names an organization with no row
      (`500 ORGANIZATION_NOT_PROVISIONED`). Expected to read a permanent zero (present-at-zero); see below.
- **Cardinality**: Low (10 error types — ADR-0011 bounds `error_type` at ~10, so this
  metric is AT its budget; an eleventh value warrants a look at whether the axis is
  still bounded by error *variants* rather than by causes.)
- **Alert**: `GCMeetingCreationOrgStateInvalid` (org_inactive / org_not_provisioned).
  A high `org_limit` rate indicates genuine capacity pressure, not a fault, and is
  deliberately excluded from that rule.
- **Usage**: Diagnose meeting creation failures. Because these three values are
  emitted from `MeetingRefusal::metric_label()` (`crates/gc-service/src/repositories/meetings.rs`),
  a `403` on `POST /api/v1/meetings` can be attributed to a specific cause without
  log-diving — which is the point of story R-6.
- **Absence semantics**: `org_inactive` and `org_not_provisioned` are expected to
  read a **permanent zero** in normal operation — they are present-at-zero from
  process start (`gc_meeting_creation_failures_total` is zero-init'd), so a healthy
  reading is `0`, not absent. *Absence* now means the series stopped being exported
  (pod down, scrape broken, metric/label renamed) and is itself worth investigating,
  not read as calm. Neither value is reachable
  through any application flow: AC's `org_extraction` resolves the organization by
  subdomain filtered on `is_active = true` and fails closed, so no token is minted
  for a missing or inactive org. They are reachable only inside the token TTL after
  the row changes underneath a live credential.
- **Example**:
  ```promql
  sum(rate(gc_meeting_creation_failures_total[5m])) by (error_type)
  # Organization-state faults only (excludes legitimate capacity refusals)
  sum(increase(gc_meeting_creation_failures_total{
    error_type=~"org_inactive|org_not_provisioned"}[1h])) > 0
  ```

---

## Meeting Join Metrics

> **Note**: The `gc_meeting_join_*` family is **shared between two handlers** —
> `join_meeting` (authenticated user, `participant=user`) and `get_guest_token`
> (public guest, `participant=guest`). The `participant` label discriminates so
> operators can triage user-vs-guest failures without log-diving (added per
> ADR-0032 Step 5, 2026-04-27). Do NOT introduce a parallel `gc_guest_token_*`
> family — both paths produce a join token + MC assignment with the same
> outcome shape; the `participant` axis is the canonical discriminator.

### `gc_meeting_join_total`
- **Type**: Counter
- **Description**: Total meeting join attempts (both `join_meeting` and `get_guest_token` handlers)
- **Labels**:
  - `participant`: `user` (authenticated) or `guest` (public). ADR-0032 Step 5.
  - `status`: Join outcome (success, error)
- **Cardinality**: Low (2 participants × 2 statuses = 4)
- **Usage**: Track meeting join rate and success per participant type
- **Dashboard**: "Meeting Join Rate by Status" and "Meeting Join Success Rate (%)" panels in `gc-overview.json`
- **Alerts**: `GCHighJoinFailureRate` (warning, >5% failure rate for 5m)
- **Example**:
  ```promql
  rate(gc_meeting_join_total{status="error"}[5m])
  # User-only success rate
  sum(rate(gc_meeting_join_total{participant="user", status="success"}[5m])) /
  sum(rate(gc_meeting_join_total{participant="user"}[5m]))
  ```

### `gc_meeting_join_duration_seconds`
- **Type**: Histogram
- **Description**: Meeting join operation duration (end-to-end handler time including MC assignment and AC token request)
- **Labels**:
  - `participant`: `user` (authenticated) or `guest` (public). ADR-0032 Step 5.
  - `status`: Join outcome (success, error)
- **Buckets**: [0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000]
- **Cardinality**: Low (2 participants × 2 statuses = 4)
- **Usage**: Monitor meeting join latency, identify slow MC assignment or AC token paths; compare guest vs user latency
- **Dashboard**: "Meeting Join Latency (P50/P95/P99)" panel in `gc-overview.json`
- **Alerts**: `GCHighJoinLatency` (info, p95 >2s for 5m)
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_meeting_join_duration_seconds_bucket{status="success"}[5m])) by (le)
  )
  ```

### `gc_meeting_join_failures_total`
- **Expected-empty**: yes — every series is a join failure, so a healthy path reads zero
- **Type**: Counter
- **Description**: Meeting join failures by error type and participant type
- **Labels**:
  - `participant`: `user` or `guest`. ADR-0032 Step 5.
  - `error_type`: Type of failure (bounded set):
    - `not_found` — meeting doesn't exist (both)
    - `bad_status` — meeting `cancelled` (both), or `ended` joined by a guest or an external
      user (only a same-org member may re-admit an ended meeting); also a meeting closed under
      the join twice (both)
    - `org_limit` / `org_inactive` / `org_not_provisioned` — a same-org member's re-admission of
      an `ended` meeting was refused by the org cap gate (`user` only; labels from
      `MeetingRefusal::metric_label()`, same values as `gc_meeting_creation_failures_total`)
    - `lock_contention` — org/meeting row lock wait past `GC_MEETING_LOCK_TIMEOUT_MS` or a
      deadlock: retryable `503 RETRY_LATER` (both)
    - `forbidden` — cross-org denied (`user` only) or `allow_guests=false` is reported as `guests_disabled` (`guest` only — distinct value)
    - `unauthorized` — JWT parse fails (`user` only — guest path is public)
    - `guests_disabled` — `meeting.allow_guests=false` (`guest` only). ADR-0032 Step 5.
    - `bad_request` — body validation fails (`guest` only — user path has no body)
    - `mc_assignment` — the MC assignment itself failed: no MC/MH available, or every MC rejected (both). Admission (meeting status) failures are never reported here
    - `ac_request` — AC token request failed (both)
    - `internal` — RNG/AC client construction failure, or a database/internal error during admission or assignment (both)
- **Cardinality**: Low (2 participants × 10 error types + 3 user-only re-admission refusals = 23 series;
  `error_type` is at the ADR-0011 cap-10-per-label budget per participant)
- **Alert**: High rate may indicate MC capacity issues or AC connectivity problems; `participant=guest, error_type=guests_disabled` spikes mean meeting hosts are receiving guest-join attempts on guest-disabled meetings
- **Usage**: Diagnose meeting join failures, distinguishing user vs guest paths for triage
- **Dashboard**: "Meeting Join Failures by Type" panel in `gc-overview.json`
- **Example**:
  ```promql
  sum(rate(gc_meeting_join_failures_total[5m])) by (participant, error_type)
  ```

---

## Meeting Release Metrics (ADR-0010 §3 meeting status lifecycle)

The org's `max_concurrent_meetings` cap counts meetings in `scheduled|active`. Every counted
meeting reaches `ended|cancelled` within a stated, config-driven bound, on three paths (the
`path` label):

- **`notify`** (path 1): MC's fenced `NotifyMeetingEnded` ended the meeting's last live assignment.
  This happens on the notify.
- **`orphaned`** (path 2): an `active` meeting with no live-MC assignment (a dead MC, or an
  admission whose MC assignment failed). Bound: <= grace + interval after the later of the MC's
  last heartbeat and the meeting's last write (admission, assignment, or host settings PATCH).
- **`unstarted_expired`** (path 3): a `scheduled` meeting never activated. Bound: <= expiry +
  interval after `LEAST(COALESCE(scheduled_start_time, created_at), created_at + horizon)`.

Paths 2 and 3 are steps of the cleanup task, so their bounds hold only while that task runs. See
`gc_cleanup_step_last_success_timestamp_seconds` and the `GCCleanupStepStalled` alert.

### `gc_meeting_releases_total`
- **Type**: Counter
- **Description**: Meetings released from the cap-counted set, by path. Increments by the number
  of rows transitioned (a sweep batch is one increment). Recorded by
  `services/mc_assignment.rs` (notify) and `tasks/meeting_release.rs` (sweeps).
- **Labels**:
  - `path`: `notify` | `orphaned` | `unstarted_expired` (`MeetingReleasePath::label()`, the same
    vocabulary as the `path` field of the `gc.meeting.lifecycle` "Meeting released" log line).
- **Cardinality**: 3 series. Zero-initialized.
- **Semantics**: `path="notify"` <= `gc_meeting_end_notifications_total{outcome="ended"}`. A notify that
  ends one region's row of a meeting still live in another region ends an assignment but releases
  no meeting. A rising `orphaned` share means MCs are dying with meetings, or joins are failing
  after admission. A rising `unstarted_expired` share means meetings are being created and never
  joined (the cap-exhaustion abuse signal). Expect a one-time burst after the first deploy of this
  change (legacy rows).
- **Example**:
  ```promql
  sum by(path) (increase(gc_meeting_releases_total[$__rate_interval]))
  ```

### `gc_meeting_readmissions_total`
- **Type**: Counter
- **Description**: A same-org member's join of an `ended` meeting: `ended -> active`, a new
  incarnation counted against the cap again (gated by the org lock and cap, like create).
  Releases alone cannot explain cap occupancy. Re-admissions add back to it.
- **Labels**:
  - `outcome`: `admitted` (the cap had room) | `refused` (cap exhausted, org inactive or not
    provisioned; the join failure carries the cause in `gc_meeting_join_failures_total{error_type}`).
- **Cardinality**: 2 series. Zero-initialized.
- **Example**:
  ```promql
  sum by(outcome) (increase(gc_meeting_readmissions_total[$__rate_interval]))
  ```

### `gc_cleanup_step_errors_total`
- **Expected-empty**: yes — every series is a failed cleanup step
- **Type**: Counter
- **Description**: Failed iterations of one cleanup-task step. The step logs the failure
  (`gc.task.assignment_cleanup`, field `step`) and the task continues with the next step. The
  first two steps already existed and are now instrumented too.
- **Labels**:
  - `step`: `assignment_backstop` (`end_stale_assignments`) | `assignment_retention`
    (`cleanup_old_assignments`) | `meeting_orphaned` (path 2) | `meeting_unstarted` (path 3)
    (`CleanupStep::label()`).
- **Cardinality**: 4 series. Zero-initialized.
- **Example**:
  ```promql
  sum by(step) (increase(gc_cleanup_step_errors_total[1h]))
  ```

### `gc_cleanup_step_last_success_timestamp_seconds`
- **Type**: Gauge (state)
- **Description**: Unix time of the step's last successful run on this replica, **or the task's
  start time if it has not succeeded yet**. Every step is seeded to the task start when the task
  starts, never 0 and never unset. That way a healthy start never alerts, and a step that never
  succeeds still alerts after 3 intervals. Every GC replica runs the task, so the series is per
  instance.
- **Labels**:
  - `step`: as `gc_cleanup_step_errors_total`.
- **Cardinality**: 4 per instance.
- **Alert**: `GCCleanupStepStalled` (warning): `time() - x > 3 * gc_cleanup_interval_seconds` for 10m.
- **Example**:
  ```promql
  max by(instance, step) (time() - gc_cleanup_step_last_success_timestamp_seconds)
  ```

### `gc_cleanup_interval_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_CLEANUP_INTERVAL_SECONDS`, the tick of the cleanup task (all four steps).
  It is the `interval` term of the path-2 and path-3 bounds and the unit of the stalled-step alert.
- **Labels**: none. **Cardinality**: 1 per instance.
- **Example**: `max(gc_cleanup_interval_seconds)`

### `gc_meeting_orphan_grace_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_MEETING_ORPHAN_GRACE_SECONDS`, the path-2 grace (>= `MC_STALENESS_THRESHOLD_SECONDS`,
  validated at startup, so staleness is not a separate term of the bound).
- **Labels**: none. **Cardinality**: 1 per instance.
- **Example**: `max(gc_meeting_orphan_grace_seconds)`

### `gc_meeting_unstarted_expiry_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_MEETING_UNSTARTED_EXPIRY_SECONDS`, the path-3 expiry. It is also the earliest
  `scheduled_start_time` create accepts (now - expiry).
- **Labels**: none. **Cardinality**: 1 per instance.
- **Example**: `max(gc_meeting_unstarted_expiry_seconds)`

### `gc_meeting_max_schedule_ahead_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS`, the scheduling horizon. Create rejects a
  later `scheduled_start_time`, and the path-3 sweep clamps every row to `created_at + horizon`.
  Worst-case cap hold for a never-joined meeting = horizon + expiry + interval.
- **Labels**: none. **Cardinality**: 1 per instance.
- **Example**: `max(gc_meeting_max_schedule_ahead_seconds)`

### `gc_meeting_lock_timeout_ms`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_MEETING_LOCK_TIMEOUT_MS`, the `lock_timeout` of the meeting-lifecycle
  transactions (create, re-admission, meeting end, sweep). A timeout surfaces as
  `error_type="lock_contention"` (503 `RETRY_LATER`).
- **Labels**: none. **Cardinality**: 1 per instance.
- **Example**: `max(gc_meeting_lock_timeout_ms)`

---

## AC Client Metrics

### `gc_ac_requests_total`
- **Type**: Counter
- **Description**: Total requests to Auth Controller internal endpoints
- **Labels**:
  - `operation`: Token operation (meeting_token, guest_token)
  - `status`: Request outcome (success, error)
- **Cardinality**: Low (4 combinations)
- **Usage**: Track AC request rate and errors by operation
- **Example**:
  ```promql
  rate(gc_ac_requests_total{status="error"}[5m])
  ```

### `gc_ac_request_duration_seconds`
- **Type**: Histogram
- **Description**: AC client request duration
- **Labels**:
  - `operation`: Token operation (meeting_token, guest_token)
- **Buckets**: Default histogram buckets
- **Cardinality**: Low (2 operations)
- **Usage**: Monitor AC request latency, detect degraded AC performance
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_ac_request_duration_seconds_bucket[5m])) by (le, operation)
  )
  ```

---

## gRPC Metrics

### `gc_grpc_mc_calls_total`
- **Type**: Counter
- **Description**: Total gRPC calls to Meeting Controllers
- **Labels**:
  - `method`: gRPC method — one emitted value, `assign_meeting_with_mh` (source of truth:
    `MC_METHOD_ASSIGN_MEETING_WITH_MH` in `crates/gc-service/src/observability/metrics.rs`,
    which `GRPC_MC_METHODS` derives from and `services/mc_client.rs` emits, on the
    new-assignment path)
  - `status`: Call outcome (success, rejected, error)
- **Cardinality**: Low (3 combinations: 1 method × 3 statuses)
- **Usage**: Track GC-MC communication rate and errors
- **Example**:
  ```promql
  rate(gc_grpc_mc_calls_total{status="error"}[5m])
  ```

### `gc_grpc_mc_call_duration_seconds`
- **Type**: Histogram
- **Description**: gRPC call duration to MCs
- **Labels**:
  - `method`: gRPC method — one emitted value, `assign_meeting_with_mh` (see above)
- **Buckets**: [0.005, 0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.500]
- **Cardinality**: Low (1 method). New-assignment-only by construction (the RPC is sent only on a
  new assignment), so unlike `gc_mc_assignment_duration_seconds` it is not diluted by reuse joins.
- **Usage**: Monitor GC-MC latency
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_grpc_mc_call_duration_seconds_bucket[5m])) by (le, method)
  )
  ```

---

## gRPC Auth Metrics (ADR-0003)

### `gc_jwt_validations_total`
- **Type**: Counter
- **Description**: Total JWT validation attempts at the gRPC auth layer by result, token type, and failure reason.
- **Labels**:
  - `result`: Validation outcome (`success`, `failure`)
  - `token_type`: Token type (`service` — GC's gRPC layer only sees service tokens; user/guest tokens flow through HTTP middleware)
  - `failure_reason`: Reason for failure (`none`, `signature_invalid`, `expired`, `missing_token`, `scope_mismatch`, `malformed`)
- **Cardinality**: Low (bounded, 2 x 1 x 6 = 12 max with headroom if `token_type` expands)
- **Usage**: Monitor gRPC auth health, detect service token validation failures, diagnose failure causes.
- **Recorded in**: `grpc/auth_layer.rs` on every validation that reaches the cryptographic layer. Structural rejects (missing/invalid-format/empty/oversized) return early without incrementing.
- **Dashboard**: GC Overview - JWT Validations by Result

### `gc_caller_type_rejected_total`
- **Expected-empty**: yes — any caller-type rejection is a misconfiguration/bug, zero when healthy
- **Type**: Counter
- **Description**: Total Layer 2 `service_type` routing rejections (valid token, wrong caller for the target gRPC service). ADR-0003.
- **Labels**:
  - `grpc_service`: Target gRPC service name (`GlobalControllerService`, `MediaHandlerRegistryService`)
  - `expected_type`: Expected `service_type` for the gRPC service (`meeting-controller`, `media-handler`)
  - `actual_type`: Caller's `service_type` claim, **clamped** at the emit site (`common::service_type::service_type_metric_label`) to the recognized identities (`global-controller`, `meeting-controller`, `media-handler`), plus `unknown` (claim absent) and `other` (present-but-unrecognized). A recognized-but-wrong identity keeps its real value; only genuinely-unrecognized strings collapse to `other`.
- **Cardinality**: Low — `actual_type` is bounded to 5 values by the emit-site clamp (3 identities + `unknown` + `other`), independent of the peer-controlled claim; `grpc_service` (2) and `expected_type` (2) are path-fixed literals.
- **Cardinality note**: `claims.service_type` is a peer-supplied JWT claim (only the signature is validated); recording it RAW would let a signature-valid peer inject an arbitrary label value (unbounded-cardinality / exporter-memory DoS). The emit site at `grpc/auth_layer.rs` now clamps it to the bounded set above via `common::service_type::service_type_metric_label` — the ADR-0032 Step 5 finding F1 fix. JWKS auth is defense-in-depth, not the bound; the clamp is the bound.
- **Alert**: ANY non-zero value indicates a bug or misconfiguration — a service is presenting a valid token but calling the wrong gRPC endpoint.
- **Usage**: Detect service-to-service routing errors, misconfigured tokens.
- **Recorded in**: `grpc/auth_layer.rs` on Layer 2 rejection.
- **Dashboard**: GC Overview - Caller Type Rejections

---

## MH Selection Metrics

### `gc_mh_selections_total`
- **Type**: Counter
- **Description**: Total MH selection attempts. Emitted on the **new-assignment path only** — a
  join into a meeting that already has a healthy assignment performs no MH selection (R-6). It is
  1:1 with NEW assignments' selections: replacement selections (`AcquireMediaHandler`, the same
  selection function) are NOT counted here — see `gc_mh_replacement_requests_total`.
- **Labels**:
  - `status`: Selection outcome (success, error). `status="error"` is the empty-MH-pool case; since
    R-6 it **cannot fire for a join into an existing meeting** — only a new meeting can hit it.
  - `has_multiple`: Whether multiple MH peers were selected (true, false)
- **Cardinality**: Low (4 combinations)
- **Rate expectation**: volume is per new meeting, not per join. The step-down on the
  `gc-overview.json` "MH Selections by Status" panel at the R-6 GC roll is expected, not an
  incident.
- **Usage**: Track MH selection patterns
- **Example**:
  ```promql
  sum(rate(gc_mh_selections_total{has_multiple="true"}[5m])) /
  sum(rate(gc_mh_selections_total[5m]))
  ```

### `gc_mh_selection_duration_seconds`
- **Type**: Histogram
- **Description**: MH selection operation duration. Emitted on the **new-assignment path only** —
  a join into a meeting that already has a healthy assignment performs no MH selection (R-6), so
  the sample count is per new meeting, not per join.
- **Labels**:
  - `status`: Selection outcome (success, error)
- **Buckets**: [0.002, 0.005, 0.010, 0.020, 0.050, 0.100, 0.250]
- **Cardinality**: Low (2 statuses)
- **Usage**: Monitor MH selection latency
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum(rate(gc_mh_selection_duration_seconds_bucket{status="success"}[5m])) by (le)
  )
  ```

### `gc_mh_replacement_requests_total`
- **Type**: Counter
- **Description**: `AcquireMediaHandler` requests (MC asking GC for one replacement handler after removing
  one; ADR-0039 §3), counted ONCE per request at one site (`McService::acquire_media_handler`), on every exit
  including `INVALID_ARGUMENT`.
- **Labels**:
  - `trigger`: `heartbeat_timeout` | `apply_lag` | `planned_transfer` (projected from `ReleaseCause`) |
    `invalid` (the request's own trigger was UNSPECIFIED, MEETING_ENDED or an unknown number; ONLY with
    `outcome="invalid_request"`).
  - `outcome`: `granted` (OK) | `no_capacity` (RESOURCE_EXHAUSTED: no eligible candidate after exclusion) |
    `not_owner` (FAILED_PRECONDITION: no active assignment pairs the meeting with the caller's
    self-asserted controller id) | `invalid_request` (INVALID_ARGUMENT: over the cap, a malformed id, or a
    bad trigger) | `error` (INTERNAL: database failure or broken invariant).
  - `gc_view`: GC's view of the REPLACED handler at request time, from its registry row: `healthy` |
    `degraded` | `unhealthy` | `draining` | `pending` (fresh row, by reported status) | `stale` (row older
    than the MH staleness bound, whatever its status) | `unregistered` (no `replaced_handler_id`, or no
    row) | `unevaluated` (the request ended before the row was read).
- **Emitted combinations** (NOT the full cross product; all are zero-initialized): `invalid_request` with
  any of the 4 triggers and `gc_view="unevaluated"` (4); `not_owner` with a valid trigger and
  `unevaluated` (3); `granted` / `no_capacity` with a valid trigger and an evaluated view (2 × 3 × 7 = 42);
  `error` with a valid trigger and any view (3 × 8 = 24). **73 series**, the single statement being
  `is_emitted_replacement_combination` in `observability/metrics.rs`.
- **No id labels**: no handler, meeting or controller id (per-incarnation ids churn; ADR-0039 §8). The
  per-handler source is the `gc.mh.replacement_report` INFO event (below).
- **Semantics**: `gc_view` is a label, never a veto; selection reads neither it nor `trigger`. It lags MC's
  detector by design (MC declares at about its heartbeat timeout; GC goes stale at k × the load-report
  interval), so a real death is usually requested while GC still says `healthy`. The MC/GC disagreement
  (partition) view is the query `trigger="heartbeat_timeout", gc_view="healthy"`; there is no second counter,
  and it is NOT the gray-failure discriminator (see the event). Sustained `no_capacity` means the region has no
  eligible handler for replacements (alert rule: OBS-ALERTS). `invalid_request` rising after a GC config change
  lowering `GC_MH_MAX_EXCLUDE_HANDLER_IDS` means MCs still hold the old cap (they adopt it on re-registration;
  `docs/runbooks/gc-deployment.md`).
- **Example**:
  ```promql
  sum by(outcome) (increase(gc_mh_replacement_requests_total[5m]))
  sum by(trigger, gc_view) (increase(gc_mh_replacement_requests_total{outcome="granted"}[1h]))
  ```

**`gc.mh.replacement_report` (INFO log event, not a metric).** One per request whose `replaced_handler_id`
is present and well-formed, on every outcome, with fields `handler_id` (the REPLACED handler),
`webtransport_endpoint` (from GC's row; omitted when there is no row or it was not read), `controller_id`
(omitted if malformed; self-asserted), `caller_sub` (the validated service token's subject; omitted without
claims), `trigger`, `gc_view`, `outcome` (the counter's label strings). `caller_sub` is today the SHARED MC
client id, identical for every MC replica: it proves the caller held a meeting-controller credential but does
NOT distinguish MC instances, so it must never be used to count distinct MCs. GC keeps no in-memory
corroboration window (2+ replicas would undercount), so "distinct MCs per handler within W" is a LOG QUERY over
this event. **Evidence rule**: only events that passed the ownership check count, i.e. `outcome` = `granted` | `no_capacity`, or `error` with `gc_view` != `unevaluated` (an evaluated view means ownership and the replaced-row read
succeeded; an `error` with `gc_view="unevaluated"` may be a failed ownership read). `not_owner` and
`invalid_request` events can be emitted by any meeting-controller token holder naming any handler. Even
owner-checked events carry a self-asserted `controller_id`, so "distinct MCs" is spoofable by anyone who knows a
live (meeting_id, controller_id) pair; that is why automatic quarantine waits on authenticated per-instance MC
identity (`docs/TODO.md`), and a manual drain stays the operator's call. The gray-failure discriminator is a
handler reported dead (`heartbeat_timeout` | `apply_lag`) by ≥ 2 distinct MCs while STILL load-reporting healthy
past the staleness bound; it is never `gc_view` at request time.

### `gc_mh_replacement_duration_seconds`
- **Type**: Histogram
- **Description**: `AcquireMediaHandler` handling time (validation, ownership read, optional replaced-handler
  read, candidate query), recorded with the counter above.
- **Labels**:
  - `outcome`: as `gc_mh_replacement_requests_total`.
- **Buckets**: [0.002, 0.005, 0.010, 0.020, 0.050, 0.100, 0.250, 0.500, 1.000]
- **Cardinality**: 5 series (histograms are not zero-initialized).
- **Example**:
  ```promql
  histogram_quantile(0.95,
    sum by(le) (rate(gc_mh_replacement_duration_seconds_bucket[5m]))
  )
  ```

---

## MH Registry Metrics (ADR-0039 §8, §10)

GC runs several replicas (`infra/services/gc-service/deployment.yaml`), and EVERY replica runs the MH
health checker against the same registry and publishes the same config. The gauges below are therefore
identical across replicas: aggregate with `max`, never `sum` (summing doubles the count). No series here
carries a handler id, meeting or connection label (ADR-0036 §11, ADR-0039 §8). Per-handler detail is in
logs (`gc.grpc.mh_service` "Load report for unknown handler" carries `handler_id`).

### `gc_mh_load_reports_total`
- **Type**: Counter
- **Description**: MH load reports by outcome, counted in `send_load_report`.
- **Labels**:
  - `outcome`: `accepted` (the report's UPDATE matched a row) | `unknown_handler` (no row for the
    handler: GC's NOT_FOUND "Handler not registered"). Invalid-argument rejections and DB errors are in
    neither (DB errors: `gc_db_queries_total{operation="update_load_report",status="error"}`).
- **Cardinality**: 2 series. Zero-initialized.
- **Semantics**: a dead process never reports, so any `unknown_handler` increase means a process GC has
  no row for is ALIVE: its row was deleted by retention (e.g. after a GC/DB outage longer than
  `GC_MH_REGISTRY_RETENTION_SECONDS`; the MH re-registers on its own), a lost registry, or a live
  duplicate on one address. A load report never recreates a row.
- **Example**:
  ```promql
  sum by(outcome) (increase(gc_mh_load_reports_total[5m]))
  ```

### `gc_usage_readings_discarded_total`
- **Type**: Counter
- **Description**: Present usage readings GC discarded because they were not a finite percent in `[0, 100]`, from MC `ComprehensiveHeartbeat` and MH `SendLoadReport`. The ONE rule is `grpc/mod.rs::sanitize_usage_percent`. Field-level: the discarded reading is stored (MH) / logged (MC) as no reading — never clamped — and the rest of the request, liveness included, still applies (these readings are advisory; whole-request rejection would let telemetry age a healthy MH out of selection).
- **Labels**:
  - `source`: `mc` | `mh`
  - `field`: `cpu` | `memory` | `bandwidth` (`bandwidth` is MH only)
  - `reason`: `non_finite` (NaN / ±inf) | `out_of_range` (finite, outside `[0, 100]`)
- **Cardinality**: 10 reachable series, zero-initialized: (mc x {cpu, memory}) + (mh x {cpu, memory, bandwidth}), each x 2 reasons. `source="mc", field="bandwidth"` cannot occur (MC's heartbeat has no bandwidth field) and is never registered. No sender-id or raw-value label: both are in the `gc.grpc.usage_readings` warn log (`controller_id` for `source="mc"`, `handler_id` for `source="mh"`, plus `raw_value`).
- **No alert, by design**: the readings are advisory. A non-zero rate means a peer bug (the proto obliges senders never to send such a value); find the peer from the warn log's `controller_id` / `handler_id`.
- **MC-side counterpart**: `mc_system_readings_unavailable_total` — MC classifies invalid values as unavailable before sending, so `source="mc"` stays at 0 unless MC has a bug.
- **Example**:
  ```promql
  sum by (source, field, reason) (increase(gc_usage_readings_discarded_total[5m]))
  ```
- **Dashboard**: GC Overview - Usage Readings Discarded

### `gc_mh_registrations_total`
- **Type**: Counter
- **Description**: RegisterMH outcomes under the GC registration rule (ADR-0039 §7; the rule is stated once above
  `RegisterMHRequest` in `proto/dark_tower/internal/v1/internal.proto`), counted at ONE site in
  `MhService::register_mh`. ONE increment per registration call, never per superseded row.
- **Labels**:
  - `outcome`: `ok` (registered; no other row matched — a new id, or the same id with identical endpoints) |
    `superseded` (registered; other row(s) holding an endpoint deleted) | `address_conflict` (rejected
    FAILED_PRECONDITION: a one-sided match with a fresh pending/healthy/degraded row) | `endpoint_changed`
    (rejected FAILED_PRECONDITION: an existing id re-registered with a changed endpoint) | `invalid_endpoint`
    (rejected INVALID_ARGUMENT: an endpoint outside its zone's allowlist).
  - `match`: ONLY on `superseded` (by construction: the recorder takes a closed enum): `both` (both endpoints
    matched: an in-place container restart) | `one_sided` (one endpoint matched a draining/unhealthy/stale
    row). When one registration supersedes several rows, `match="both"` if any of them matched both.
- **Not counted**: pre-rule field validation (handler_id, region, max_streams), and a failed registration —
  database failure or registry-invariant breach under the lock
  (`gc_db_queries_total{operation="register_mh_txn",status="error"}` + the GC error log).
- **Cardinality**: exactly 6 series. Zero-initialized. No `handler_id` or endpoint labels: ids are per
  incarnation and churn (ADR-0039 §8); the GC log lines carry them, per outcome: `superseded` — info with
  `handler_id`, `superseded_handler_ids`, `match`; `address_conflict` — warn with `handler_id`,
  `conflicting_handler_ids` and the requested endpoints; `endpoint_changed` — warn with `handler_id`, `changed`
  (`webtransport` | `grpc` | `both`) and the requested endpoints (never the stored ones); `invalid_endpoint` —
  warn with `handler_id`, `field`, `component` (`syntax` | `scheme` | `host` | `port`) and, for allowlist
  rejects, the requested endpoints (shape-bounds rejects carry the `reason` instead).
- **Semantics**: a single `superseded{match="both"}` is a routine in-place crash restart. `address_conflict`
  resolves by itself once the conflicting row passes the MH staleness bound (case c becomes case b), so
  persistence beyond the bound means two configured holders of one address. Any `invalid_endpoint` on a
  managed cluster means the rendered allowlist and the advertised addresses disagree. A sustained `superseded`
  rate together with `gc_mh_load_reports_total{outcome="unknown_handler"}` is the ping-pong signature (alert
  rules are OBS-ALERTS').
- **Example**:
  ```promql
  sum by(outcome, match) (increase(gc_mh_registrations_total[5m]))
  ```

### `gc_mh_available`
- **Type**: Gauge (recompute-and-set from the registry on every MH health-checker tick, every 5 s)
- **Description**: Registered MH rows by region bucket and effective state. Input to the fleet-level
  `MHDown` (rule owned by OBS-ALERTS).
- **Labels**:
  - `region`: exactly `{<GC_REGION value>, "other"}` — `GC_REGION` for rows whose region equals GC's own,
    `"other"` for every other row. The region string an MH asserts at registration NEVER becomes a label
    value. Per-region alerts key on the own-region value.
  - `state`: `pending` | `healthy` | `degraded` | `draining` | `unhealthy`.
- **Semantics**: a row with a load report within the MH staleness bound (`gc_mh_staleness_threshold_seconds`)
  counts under its reported state; an older row that retention has not yet deleted counts as `unhealthy`,
  whatever its stored status. So `unhealthy` is bounded by `GC_MH_REGISTRY_RETENTION_SECONDS`, and the
  non-`unhealthy` states count only fresh rows. Each tick runs sweep → retention delete → this recompute, so
  a row just swept reads `unhealthy` and a row just deleted is in no bucket. Every tick sets all 10
  combinations, writing 0 for empty ones (a state or region that empties reads 0, never its last value);
  all 10 are set to 0 at startup.
- **Staleness of the gauge itself**: if the recompute query fails the gauge keeps its previous values; a
  rising `gc_db_queries_total{operation="count_available_mh",status="error"}` means `gc_mh_available` is
  stale.
- **Not to be confused with** `gc_registered_controllers`: that gauge is refreshed only for
  `controller_type="meeting"`; `gc_mh_available` is the MH-by-state series and applies the staleness bound.
- **Cardinality**: 10 series.
- **Example**:
  ```promql
  max by(region, state) (gc_mh_available)
  ```

### `gc_mh_load_report_interval_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `GC_MH_LOAD_REPORT_INTERVAL_MS` in seconds — the interval GC pushes to every MH in
  `RegisterMHResponse` (GC is its single source). It shows GC's CONFIGURED value; an MH adopts it only when
  it registers, so a running MH may still report at the interval it registered with.
- **Labels**: none. **Cardinality**: 1.
- **Example**: `max(gc_mh_load_report_interval_seconds)`

### `gc_mh_staleness_threshold_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The MH staleness bound in seconds, derived as `GC_MH_STALENESS_MULTIPLIER` ×
  `GC_MH_LOAD_REPORT_INTERVAL_MS`. It is the ONE freshness bound GC applies to MHs: selection candidates,
  the stale sweep (draining included) and `gc_mh_available` all use it.
- **Labels**: none. **Cardinality**: 1.
- **Example**: `max(gc_mh_staleness_threshold_seconds)`

---

## Fleet Health Metrics

### `gc_registered_controllers`
- **Type**: Gauge
- **Description**: Number of registered controllers by type and health status
- **Labels**:
  - `controller_type`: Type of controller (`meeting`, `media`)
  - `status`: Health status (`pending`, `healthy`, `degraded`, `unhealthy`, `draining`)
- **Cardinality**: Low (2 types x 5 statuses = 10 series)
- **Usage**: Monitor fleet composition and health distribution. Detect capacity issues when healthy count drops.
- **Update Triggers**: GC startup, MC/MH registration, heartbeat status changes, health checker stale detection
- **Example**:
  ```promql
  sum by(controller_type, status) (gc_registered_controllers)
  ```

---

## Error Metrics

### `gc_errors_total`
- **Zero-init**: exempt — operation is a free-form subsystem string and status_code a raw u16, an unbounded label domain
- **Type**: Counter
- **Description**: Total errors by operation and type
- **Labels**:
  - `operation`: Operation that failed (join_meeting, guest_token, update_settings, mc_assignment, ac_meeting_token, ac_guest_token, mc_grpc)
  - `error_type`: Error classification (not_found, forbidden, unauthorized, rate_limit, service_unavailable, internal, bad_request, database, invalid_token, conflict)
  - `status_code`: HTTP status code
- **Cardinality**: Medium (~80 combinations, bounded by operations and error types)
- **Usage**: Track error rates by type, identify patterns in failures
- **Note**: Operation labels use subsystem prefixes (e.g., `ac_meeting_token`, `mc_grpc`) unlike per-subsystem metrics (`gc_ac_requests_total`) which use unprefixed operation names (`meeting_token`). Use prefixed values when filtering this metric.
- **Example**:
  ```promql
  sum(rate(gc_errors_total[5m])) by (operation, error_type)
  ```

---

## Telemetry Proxy Metrics (R-2 / R-51)

Metrics for the client telemetry proxy `POST /api/v1/telemetry/v1/{metrics,traces}`
(a sanitizing OTLP reverse-proxy with a deny-by-default attribute allowlist).

> **Declared-vs-emitted (ADR-0032 Step 5 honesty)** — some bounded label values
> are declared this story but never emitted yet, so alert authors do not write a
> PromQL selector against a value that can never appear:
> - `gc_telemetry_ingest_total{status="rejected_pii"}` — **declared, unemitted**.
>   The proxy DROPS disallowed attributes and still forwards (a 202 `success`);
>   dropped attributes are counted on `gc_telemetry_pii_attributes_dropped_total`.
>   `rejected_pii` is reserved for a future "reject-if-PII-present" mode.
> - `gc_telemetry_ingest_total{status="rejected_auth"}` — **declared, unemitted**.
>   401 unauthenticated requests are rejected by the `require_user_auth` route
>   layer BEFORE the handler runs, so the `IngestGuard` is never constructed and
>   this value never increments. 401s are observable on `gc_http_requests_total`
>   `{status_code="401"}` plus GC logs, NOT here — and NOT on
>   `gc_jwt_validations_total` either (gRPC service-token path only; see the
>   union bullet below). (A runbook / smoke test asserting a 401 — e.g.
>   R-50/O-2 — must read `gc_http_*`, not this.)
> - `gc_telemetry_ingest_total{payload_kind="log"}` — **declared, unemitted**.
>   The `/v1/logs` route is not implemented this story (reserved); only `metric`
>   and `trace` are emitted.
> - `gc_telemetry_rate_limited_total{reason="per_org"|"global"}` — **reserved,
>   unwired**. Only `per_user` is wired this story.
>
> The metric NAME + label spelling is a contract consumed by the live alerts
> `GCTelemetryProxyHighRejectionRate` and `GCTelemetryProxySilent`
> (`infra/docker/prometheus/rules/gc-alerts.yaml`) — do not rename without
> updating those alerts.
>
> **Two emitted-but-incomplete statuses whose full picture needs a `gc_http`
> UNION** (the counter is honest, not complete, where pre-handler layers reject):
> - `rejected_size` — covers `(max_bytes, 2×max_bytes]` only; union with
>   `gc_http_requests_total{endpoint=~"/api/v1/telemetry/v1/(metrics|traces)",status_code="413"}` for gross
>   overage (see the `status` label note below).
> - `rejected_auth` is declared-unemitted (above), so its size-class analogue —
>   401 visibility — is `gc_http_requests_total{endpoint=~"/api/v1/telemetry/v1/(metrics|traces)",status_code="401"}`
>   plus GC logs (authoritative).
>   `gc_jwt_validations_total` does NOT provide this visibility — it records
>   the gRPC service-token path only (user/guest HTTP tokens are never recorded
>   on it); treat it as corroboration for shared JWKS/AC root causes, never as
>   clearance for the HTTP user-token path telemetry uses.
>
> **Endpoint selectors (union)**: `normalize_endpoint()`
> (`crates/gc-service/src/observability/metrics.rs`) has explicit arms for
> `/api/v1/telemetry/v1/{metrics,traces}`, so telemetry requests carry their
> own `endpoint` values on `gc_http_*` series; `endpoint="/other"` holds only
> genuinely unrecognized paths (404s, scanners, typos).

### `gc_telemetry_ingest_total`
- **Zero-init**: exempt — absence is load-bearing: absent_over_time(gc_telemetry_ingest_total[15m]) at gc-alerts.yaml:144 detects restart-silence, which present-at-zero would defeat
- **Type**: Counter
- **Description**: Telemetry proxy ingest attempts, one per request that REACHES
  the handler, recorded on every handler-internal exit via a record-on-drop
  guard. Two request outcomes are rejected at a LAYER before the handler and are
  NOT counted here (see honesty block): 401 (auth) and the DoS-backstop 413 (a
  body above the `2× max_bytes` `DefaultBodyLimit` ceiling).
- **Labels**:
  - `status`: Outcome — `success`, `rejected_size`, `rejected_rate`,
    `rejected_auth` (declared/unemitted — 401 rejected upstream, see honesty
    block), `rejected_pii` (declared/unemitted), `error`.
    `rejected_size` is emitted for oversize bodies in the
    `(max_bytes, 2×max_bytes]` band ONLY — these reach the in-handler size check.
    It is NOT complete for the size class: a body ABOVE the `2×` ceiling (gross
    overage — the primary DoS/abuse case) is rejected by the `DefaultBodyLimit`
    layer PRE-handler and appears ONLY on
    `gc_http_requests_total{status_code="413"}`, never here. **Alert authors:
    the size-rejection class is the UNION**
    `gc_telemetry_ingest_total{status="rejected_size"}` ∪
    `gc_http_requests_total{endpoint=~"/api/v1/telemetry/v1/(metrics|traces)",status_code="413"}` —
    do not key a size-rejection rate/absent alert on the telemetry counter alone
    (it has a documented blind spot above the ceiling). This is the intended
    trade-off of @security's two-tier cap (bounded handler buffering); the counter
    is honest about exactly what it covers, not complete.
    `error` AGGREGATES four distinct failures: content-type-415 + decode-400
    (client fault) and collector-502 + disabled-503 (server fault). It does NOT
    distinguish them — split client-vs-server via the paired
    `gc_http_requests_total{status_code}` series (`415|400` vs `502|503`) for
    triage, scoped to the telemetry `endpoint` values.
    (Distinct `error` sub-statuses were considered for the shipped alerts and
    deliberately NOT split: `GCTelemetryProxyHighRejectionRate` keeps the
    catalog-canonical `rejected_.*|error` selector — dropping `error` would
    orphan the collector-down failure mode — and pushes the client-vs-collector
    split to runbook triage.)
  - `payload_kind`: `metric`, `trace`, `log` (declared/unemitted). Derived from
    the route, never from payload content (always a bounded literal).
- **Cardinality**: Low (6 × 3 = 18 max).
- **Example**:
  ```promql
  sum(rate(gc_telemetry_ingest_total{status=~"rejected_.*|error"}[5m]))
    / sum(rate(gc_telemetry_ingest_total[5m]))
  ```

### `gc_telemetry_ingest_duration_seconds`
- **Type**: Histogram
- **Description**: HANDLER-scoped duration — measured by the `IngestGuard` from
  handler entry to exit, for every request that REACHES the handler (same set as
  `gc_telemetry_ingest_total`). It is uniform across all emitted statuses (the
  guard times the same span concept for each). It does NOT include the
  pre-handler layer time (auth, body-buffer-up-to-ceiling) for the layer-rejected
  401/>2×-413 paths — those aren't counted here at all. So the p99 is
  handler-processing latency, not full-request latency. SLO: p99 < 200ms.
- **Labels**: `status` (same value set as `gc_telemetry_ingest_total`).
- **Buckets**: `[0.005, 0.010, 0.025, 0.050, 0.100, 0.150, 0.200, 0.300, 0.500, 1.0]`
  (seconds; `gc_telemetry_ingest` prefix matcher).
- **Cardinality**: Low.

### `gc_telemetry_payload_bytes`
- **Type**: Histogram
- **Description**: Size in bytes of accepted telemetry payloads.
- **Labels**: `payload_kind` (`metric`, `trace`).
- **Buckets**: `[1024, 4096, 16384, 65536, 131072, 262144]` (**bytes** — distinct
  `gc_telemetry_payload` prefix matcher so the histogram does NOT inherit the
  seconds-scale default buckets).
- **Cardinality**: Low.

### `gc_telemetry_rate_limited_total`
- **Expected-empty**: yes — rate-limiting client telemetry is exceptional, zero under normal load
- **Type**: Counter
- **Description**: Telemetry proxy rate-limit rejections.
- **Labels**: `reason` — `per_user` (wired); `per_org`, `global` (reserved/unwired).
- **Cardinality**: Low (3 max).

### `gc_telemetry_pii_attributes_dropped_total`
- **Expected-empty**: yes — dropped PII attributes are a client-hygiene signal, zero when clients send clean telemetry
- **Type**: Counter
- **Description**: Attributes stripped by the allowlist filter, by structural
  nesting level. Labeled by LEVEL, never by the dropped key/value (which would be
  unbounded and would re-leak the stripped PII). Counts BOTH non-allowlisted keys
  AND allowlisted keys whose value is non-scalar (`ArrayValue`/`KvlistValue`/
  `BytesValue`) — the latter is the value-smuggling defense (deny-by-default on
  value shape, not just key).
- **Labels**: `kind` — `resource`, `scope`, `datapoint` (incl. exemplar
  `filtered_attributes`), `span`, `span_event`, `span_link`.
- **Cardinality**: Low (6 max).
- **Example**:
  ```promql
  sum(rate(gc_telemetry_pii_attributes_dropped_total[5m])) by (kind)
  ```

> **Dashboards**: `infra/grafana/dashboards/gc-overview.json`, rows
> "Telemetry Ingest (R-2 / R-51)" (ingest by status, duration p50/p99, payload
> size p99 by kind, rate-limit rejections by reason, PII drops by kind) and
> "CORS Preflight (R-1 / R-52)".
> **Alerting**: `GCTelemetryProxyHighRejectionRate` (warning) and
> `GCTelemetryProxySilent` (page) — rules in
> `infra/docker/prometheus/rules/gc-alerts.yaml`, inventory in
> `docs/observability/alerts.md`, triage in
> `docs/runbooks/gc-incident-response.md` Scenarios 10–11.

---

## CORS Metrics (R-1 / R-52)

### `gc_cors_preflight_total`
- **Type**: Counter
- **Description**: CORS preflight (`OPTIONS` + `Access-Control-Request-Method`)
  outcomes observed by the `cors_preflight_observer` middleware, which sits just
  outside the router's `CorsLayer`. An allowed origin (CorsLayer emitted
  `Access-Control-Allow-Origin`) is recorded as `allowed`/`200`; a denied origin
  (no ACAO) is rewritten to a real `403` and recorded as `denied`/`403`.
  Non-preflight requests (no `Origin`, or not `OPTIONS`, or missing
  `Access-Control-Request-Method`) are never recorded.
- **Labels**:
  - `origin_class` — `allowed` | `denied`. BUCKETED, never the raw `Origin`
    (which would be unbounded and could leak caller identity).
  - `status` — `200` | `403`.
- **Cardinality**: 2×2 bounded (4 max). Cross cells (`allowed`/`403`,
  `denied`/`200`) are unreachable by construction.
- **Denied-preflight log**: emitted at `warn` with STRUCTURED fields
  `{origin_class, requested_method, requested_headers, requested_origin}` — the
  raw origin/method/headers live on the log line (structured fields, not
  interpolated into the message), never as metric labels.
- **Alerting**: no dedicated alert — a denied preflight also surfaces on
  `gc_http_requests_total{status_code="403"}` (the observer's rewritten 403 is
  seen by the outermost `http_metrics` layer).
- **Example**:
  ```promql
  sum(rate(gc_cors_preflight_total[5m])) by (origin_class, status)
  ```

---

## Prometheus Query Examples

### Request Rate (Total)
```promql
sum(rate(gc_http_requests_total{job="gc-service-local"}[5m]))
```

### Error Rate
```promql
sum(rate(gc_http_requests_total{job="gc-service-local",status_code=~"4..|5.."}[5m])) /
sum(rate(gc_http_requests_total{job="gc-service-local"}[5m]))
```

### HTTP p95 Latency
```promql
histogram_quantile(0.95,
  sum(rate(gc_http_request_duration_seconds_bucket{job="gc-service-local"}[5m])) by (le)
) * 1000
```

### MC Assignment Success Rate
```promql
sum(rate(gc_mc_assignments_total{status="success"}[5m])) /
sum(rate(gc_mc_assignments_total[5m]))
```

### MC Assignment p95 Latency
```promql
histogram_quantile(0.95,
  sum(rate(gc_mc_assignment_duration_seconds_bucket{status="success"}[5m])) by (le)
) * 1000
```

### Meeting Creation Success Rate
```promql
sum(rate(gc_meeting_creation_total{status="success"}[5m])) /
sum(rate(gc_meeting_creation_total[5m]))
```

### Meeting Creation p95 Latency
```promql
histogram_quantile(0.95,
  sum(rate(gc_meeting_creation_duration_seconds_bucket{status="success"}[5m])) by (le)
)
```

### Meeting Join Success Rate
```promql
sum(rate(gc_meeting_join_total{status="success"}[5m])) /
sum(rate(gc_meeting_join_total[5m]))
```

### Meeting Join p95 Latency
```promql
histogram_quantile(0.95,
  sum(rate(gc_meeting_join_duration_seconds_bucket{status="success"}[5m])) by (le)
)
```

### DB Query Latency by Operation
```promql
histogram_quantile(0.99,
  sum(rate(gc_db_query_duration_seconds_bucket[5m])) by (le, operation)
) * 1000
```

---

## Internal TLS Metrics (ADR-0041 §7)

Recorded by `observability::metrics::record_tls_event` from the events of the shared TLS
stack (`common::tls`). Every label value is a variant of a closed enum there.

### `gc_tls_handshake_failures_total`
- **Type**: Counter
- **Description**: TLS handshakes on an internal link that failed
- **Labels**:
  - `side`: which end GC was (`server` = an inbound connection to GC's listeners, `client` = GC dialling an internal server)
  - `reason`: `unknown_ca`, `wrong_name`, `expired`, `bad_certificate`, `not_tls`, `peer_alert`, `no_common_parameters`, `timeout`, `io`, `other`
- **Cardinality**: Low (2 sides × 10 reasons = 20 series)
- **Usage**: `side="server", reason="not_tls"` is a plaintext client of GC (a caller or probe not yet on TLS); `reason="peer_alert"` on the server side is a caller refusing GC's certificate (wrong CA bundle or expected name). Alert: `GCTlsHandshakeFailures`
- **Call Sites**: `common::tls::TlsListener` (server side); `common::tls::TrustBundle` verifier and gRPC connector (client side)

### `gc_tls_reloads_total`
- **Type**: Counter
- **Description**: Loads of TLS material from its mounted files: once at startup and once per change
- **Labels**:
  - `material`: `certificate` (GC's server certificate and key), `ca_bundle`
  - `outcome`: `success`, `error` (the changed files could not be loaded; the previous material stays in use)
- **Cardinality**: Low (2 × 2 = 4 series)
- **Usage**: `outcome="error"` means a renewed certificate is not being served. Alert: `GCTlsReloadFailures`
- **Call Sites**: `common::tls::ServerIdentity`, `common::tls::TrustBundle`

### `gc_tls_certificate_not_after_seconds`
- **Type**: Gauge
- **Description**: Expiry of the server certificate this process has loaded, in seconds since the Unix epoch
- **Labels**: None
- **Usage**: `gc_tls_certificate_not_after_seconds - time()` is the time left. cert-manager renews 30 days before expiry, so less than 14 days left means renewal or reload is broken. Alert: `GCTlsCertificateExpiringSoon`
- **Call Sites**: `common::tls::ServerIdentity` (startup and each reload)

---

## SLO Definitions

### HTTP Request Latency
- **SLI**: p95 HTTP request duration
- **Threshold**: < 200ms
- **Window**: 30 days
- **Objective**: 99% of requests under threshold

### MC Assignment Latency
- **SLI**: p95 MC assignment duration
- **Threshold**: < 20ms
- **Window**: 30 days
- **Objective**: 99.5% of assignments under threshold

### Meeting Join Availability
- **SLI**: Successful meeting joins / Total join attempts
- **Threshold**: 99.9%
- **Window**: 30 days

---

## Cardinality Management

All GC service metrics follow strict cardinality bounds per ADR-0011:

| Label | Bound | Values |
|-------|-------|--------|
| `method` | 7 max | GET, POST, PATCH, DELETE, PUT, HEAD, OPTIONS |
<!-- ANCHOR (DRY): source of truth = `normalize_endpoint` in crates/gc-service/src/observability/metrics.rs. Deliberately NO integer here: the Bound column exists to say a label CANNOT grow unbounded, and a count answers a weaker question. An approximate count also cannot go red — `~10` is not wrong at 12 — so it drifts indefinitely, which is exactly what happened to this row. -->
| `endpoint` | closed by construction | every path is mapped by `normalize_endpoint` to a fixed literal or placeholder, and anything unmatched collapses to a single sentinel — so the label is bounded no matter how many arms exist. Read the arms there; they are not mirrored here. |
| `status_code` | ~15 realistic | 200, 201, 400, 401, 403, 404, 429, 500, 503, etc. (HTTP metrics only) |
| `status` | 5 | success, error, timeout, rejected, accepted (non-HTTP outcome metrics: mc_assignments, db_queries, token_refresh, ac_requests, grpc_mc_calls, mh_selections, meeting_creation, meeting_join) |
| `operation` | ~18 | select_mc, atomic_assign, update_heartbeat, ac_meeting_token, ac_guest_token, mc_grpc, etc. |
<!-- ANCHOR (DRY): source of truth = terminal match in crates/gc-service/src/services/mc_assignment.rs; mirrors the gc_mc_assignments_total label list above, the gc-incident-response.md legend, and alerts.md GCMCAssignmentFailures response. -->
| `rejection_reason` | 8 emitted (+1 declared/unemitted) | at_capacity, draining, unhealthy, unspecified, no_mcs_available, invalid_request, commit_budget_exceeded, none; plus rpc_failed (declared/unemitted — see `gc_mc_assignments_total` note) |
| `error_type` | ~10 | not_found, forbidden, unauthorized, rate_limit, service_unavailable, internal, org_limit, org_inactive, org_not_provisioned, etc. `gc_meeting_creation_failures_total` carries 9 of these — near the bound. |

**Total Estimated Cardinality**: HTTP metrics ~1,050 worst-case (realistically a few hundred), plus ~200 non-HTTP series — well within Prometheus limits.

---

## References

- **ADR-0011**: Observability standards and metric naming conventions
- **ADR-0010**: GC-MC integration and SLO requirements
- **Implementation**: `crates/gc-service/src/observability/metrics.rs`
- **Dashboard**: `infra/grafana/dashboards/gc-overview.json`
- **Alerts**: `infra/docker/prometheus/rules/gc-alerts.yaml`
