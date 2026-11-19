# Devloop Output: MC admission reflects live meetings

**Date**: 2026-11-19
**Task**: Fix the MC lifetime meeting counter (docs/TODO.md: "MC's self-reported meeting count only ever rises"). Admission must reflect live meetings; prove with a test that ends meetings and shows admission recovers.
**Specialist**: meeting-controller
**Mode**: Agent Teams (v2) — full, Gate-1 present
**Branch**: `feature/post-story4`
**Duration**: ~2h (setup 01:41 UTC → Gate 2 green; Layer 7 alone ~37m)

---

## Loop Metadata

| Field | Value |
|-------|-------|
| Start Commit | `394a6103a73fab467ff2de40d37200c2eb05bc62` |
| Branch | `feature/post-story4` |
| Lead Model | `claude-opus-5-5` |

---

## Loop State (Internal)

<!-- This section is maintained by the Lead for state recovery after interruption. -->
<!-- Do not edit manually - the Lead updates this as the loop progresses. -->

| Field | Value |
|-------|-------|
| Phase | `complete` |
| Implementer | `implementer` |
| Implementing Specialist | `meeting-controller` |
| Tier | `full` |
| Iteration | `1` |
| Security | `security` |
| Test | `test` |
| Observability | `observability` |
| Code Quality | `code-reviewer` |
| DRY | `dry-reviewer` |
| Operations | `operations` |
| Semantic Guard | `not spawned — no semantic-guard check surface in scope` |
| Paired (media-handler) | `paired-media-handler` — MH edits upgraded to Domain-judgment by code-reviewer |

<!-- LEAD REMINDER:
     - Update this table at EVERY phase transition
     - Capture teammate IDs AS SOON as you spawn them
     - When phase is review and all reviewers approve, advance to complete and proceed to Step 8 (Commit)
     - Only mark complete after Gate 3 approval
     - Use /devloop-status to check state
     - If interrupted, restart the devloop; main.md records start commit for rollback
     - Tier (ADR-0037 §D2): set the Tier row at setup from the manifest tier; under `light`, Step 5 SKIPS the Gate-1 plan round and writes a `### Gate 1 — SKIPPED (tier=light; reason: …)` marker instead of pending rows. A resumed devloop reads the tier from THIS Tier row (not the manifest, not the confirmations table); no Tier row ⇒ full (fail-safe).
-->

---

## Task Overview

### Objective
{What was the goal of this task?}

### Scope
- **Service(s)**: {Which services were affected}
- **Schema**: {Database schema changes? Yes/No}
- **Cross-cutting**: {Does this affect multiple services? Yes/No}

### Debate Decision
{NEEDED/NOT NEEDED} - {Brief justification}

{If debate was needed, link to debate record: `docs/debates/YYYY-MM-DD-{topic}.md`}

---

## Cross-Boundary Classification

<!-- List EVERY planned file change. For each, classify per ADR-0024 §6.2:
     - Mine — in the implementing specialist's domain (trivial, the common case)
     - Not mine, Mechanical — cross-boundary, sed-test clean, guard-pipeline covered
     - Not mine, Minor-judgment — cross-boundary, bounded impact; owner must review & confirm at Gate 1 + Gate 3
     - Not mine, Domain-judgment — needs owner-implements or --paired-with=<owner>

     For Guarded Shared Area paths (ADR-0024 §6.4), Mechanical is disallowed; Owner must be filled.
     Fill Owner (if not mine) for cross-boundary rows.

     Path column convention: backtick-quoted paths. Globs (`*`, `?`, `[]`,
     trailing `/`, `/**`) and parenthetical annotations like `foo.rs` (regen)
     are tolerated by the `validate-cross-boundary-scope` parser at
     scripts/guards/common.sh, and are recommended where they clarify intent
     — use `dir/**` (or `dir/`, which the parser canonicalizes to
     `dir/**`) to scope a whole tree, `*.svelte` for a filename glob,
     and `(regen)` / `(cleanup)` /
     `(skeleton-only)` suffixes for per-row context. Prefer the simplest
     form that is accurate: if a literal path conveys the same information,
     use that; reach for a glob when enumerating every file would be noise,
     and reach for a parenthetical when the row's nature (regen, cleanup,
     new-vs-modify) materially changes how a reviewer reads it. Longer-form
     file-shape context (rationale, scope qualifiers, "why this shape") still
     belongs in § Implementation Summary or § Files Modified — the table
     answers one question per row: whose domain is this, and how stringent
     is the involvement. -->

| Path | Classification | Owner (if not mine) |
|------|----------------|---------------------|
| `crates/mc-service/src/actors/metrics.rs` | Mine | — |
| `crates/mc-service/src/actors/controller.rs` | Mine | — |
| `crates/mc-service/src/actors/meeting.rs` | Mine | — |
| `crates/mc-service/src/actors/mod.rs` | Mine | — |
| `crates/mc-service/src/grpc/mc_service.rs` | Mine | — |
| `crates/mc-service/src/webtransport/server.rs` | Mine | — |
| `crates/mc-service/src/config.rs` | Mine | — |
| `crates/mc-service/src/main.rs` | Mine | — |
| `crates/mc-service/tests/**` | Mine | — |
| `docs/specialist-knowledge/meeting-controller/INDEX.md` | Mine | — |
| `docs/TODO.md` | Mine (close the MC entry, record the corrected facts) | — |
| `crates/common/src/observability/live_gauge.rs` (new; `LiveGauge`/`LiveSlot`, std-only) | Not mine, Minor-judgment (non-GSA `crates/common`; approvers dry-reviewer + code-reviewer) | dry-reviewer / code-reviewer |
| `crates/common/src/observability/mod.rs` (module export) | Not mine, Mechanical | dry-reviewer / code-reviewer |
| `crates/mh-service/src/webtransport/server.rs` (accept cap onto `LiveSlot`) | Not mine, Domain-judgment (paired: @paired-media-handler) | media-handler |
| `crates/mh-service/src/observability/metrics.rs` (`set_active_connections` -> delta sink for `mh_active_connections`) | Not mine, Domain-judgment (paired) | media-handler |
| `crates/mh-service/tests/**` (accept-loop recovery test, exact gauge assertion, rig read handle) | Not mine, Domain-judgment (paired) | media-handler |
| `docs/observability/metrics/mh-service.md` (`mh_active_connections` line) | Not mine, Domain-judgment (paired) | media-handler |
| `docs/runbooks/mh-incident-response.md` (~:393 leak wording, one clause) | Not mine, Minor-judgment | operations |
| `crates/mc-service/src/observability/metrics.rs` (`mc_meetings_limit`, `mc_participants_limit`, `mc_participants_active` wrappers) | Mine | — |
| `infra/grafana/dashboards/mc-overview.json` ("Admission saturation" panel) | Not mine, Minor-judgment | observability |
| `infra/docker/prometheus/rules/mc-alerts.yaml` (`MCFleetAdmissionSaturation`) | Not mine, Minor-judgment | observability |
| `docs/observability/alerts.md` (alert inventory entry) | Not mine, Minor-judgment | observability |
| `docs/runbooks/mc-incident-response.md` (new Scenario 32 "Capacity saturation"; draining-vs-unhealthy note in the unhealthy triage; at_capacity first checks) | Not mine, Minor-judgment | operations |
| `docs/observability/metrics/mc-service.md` (`mc_meetings_active` / `mc_connections_active` description only, if wording changes) | Not mine, Minor-judgment | observability |
| `docs/runbooks/mc-deployment.md` (`MC_MAX_MEETINGS` row: "concurrent", reported count now real) | Not mine, Minor-judgment | operations |
| `docs/runbooks/gc-incident-response.md` (Scenario A note: MC heartbeat count was 0 before this fix) | Not mine, Minor-judgment | operations |
| `crates/mc-service/src/actors/admission.rs` (new; THE admission decision + `AdmissionLimits`) | Mine | — |
| `crates/mc-service/src/errors.rs` (`McCapacityExceeded(CapacityRefusal)`) | Mine | — |
| `crates/mc-service/src/observability/mod.rs` (drop removed re-exports) | Mine | — |
| `docs/observability/alert-conventions.md` (anchor example: `MCCapacityWarning` replaced by `MCFleetAdmissionSaturation`) | Not mine, Minor-judgment | observability |
| `.claude/skills/devloop/review-protocol.md` (historical worked example: keeps `set_active_connections` as what that commit touched, plus a rename note, so the doc-citation guard no longer resolves a removed symbol) | Not mine, Minor-judgment | infrastructure |
| `crates/mc-test-utils/src/mock_redis.rs` (`impl HandoffStore for MockRedis` + scriptable failure) | Mine | — |

---

## Planning

### Verified facts (code at `394a6103`)

1. `grpc/mc_service.rs`: `current_meetings` is `fetch_add`ed on every accepted assign, never decremented; `set_meeting_count` has no caller. Admission is a LIFETIME ceiling (as filed).
2. **Correction to the TODO entry:** the actor-side `ControllerMetrics::current_meetings` is NOT correctly maintained — nothing in production ever writes it (`increment_meetings`/`decrement_meetings`/`set_meetings` have test-only callers). Every MC heartbeat therefore reports `current_meetings = 0` to GC, and GC's MC selection (`gc-service/src/repositories/meeting_assignments.rs`: `current_meetings < max_meetings` filter + `current_meetings / max_meetings` load ratio) runs blind. The correctly maintained live meeting count is `ActorMetrics::active_meetings` (Prometheus `mc_meetings_active`), inc/dec'd at the four sites that mutate the controller's `meetings` map.
3. Same file: `current_participants` (admission's participant-headroom input) is never written (`set_participant_count` has no caller) — the headroom check always reads 0. `is_draining`/`set_draining` likewise have no caller — the gRPC `DRAINING` arm is unreachable. The controller actor already refuses creates while shutting down (`accepting_new` -> `McError::Draining`), but `assign_meeting_with_mh` maps that to wire `UNHEALTHY`, so GC never sees `DRAINING`.

### Mechanism restatement (wider class)

"A live-count is maintained by paired increment/decrement calls placed at each exit path, so any exit path that skips the decrement (or a counter with no decrement at all) makes the count monotone, and any admission/report reading it drifts." Same-owner (MC) siblings found:

| Counter | Read by | Missing decrement path |
|---|---|---|
| gRPC `current_meetings` | assign admission | all (the filed bug) |
| `ControllerMetrics::current_meetings` | GC heartbeats | never written at all (always 0) |
| `ControllerMetrics::current_participants` | GC heartbeats (+ admission headroom after this fix) | meeting actor cancelled (`RemoveMeeting`, shutdown) or panicking with participants present: only `remove_and_broadcast_left` decrements, so the remaining roster leaks upward |
| `ActorMetrics::active_connections` (`mc_connections_active`, `ControllerStatus`) | dashboards | `check_connection_health` removes finished connections without `connection_closed`; `graceful_shutdown` drains without it; panic |
| `webtransport/server.rs` `active_connections` | WebTransport accept cap (admission) | `handle_connection` unwinding skips the `fetch_sub` |

Cross-owner sibling, FIXED in this devloop (Lead ruling): `mh-service/src/webtransport/server.rs` has the same accept-cap `fetch_sub`-after-await pattern (:198/:220). It moves onto the shared `LiveSlot` (Revision 2).

### Design

*(§A-§D and §Tests below: superseded where Revision 2/3 differ — location, publish shape, test-limit naming, test list.)*

**A. One mechanism: RAII live slots.** New `LiveGauge` (in `crates/common/src/observability/live_gauge.rs`, see Revision 2): an `Arc` atomic count plus an optional Prometheus publish fn; `LiveGauge::slot()` increments and returns a `LiveSlot` whose `Drop` decrements (and republishes). A counted entity holds its slot, so "counted" == "exists": removal, bulk drain, actor drop, cancellation and unwind all decrement by construction. No inc/dec call sites remain.
- Meetings: `ManagedMeeting` holds a slot of `ControllerMetrics::meetings` (publishes `mc_meetings_active`). Removes `ActorMetrics::active_meetings`/`meeting_created`/`meeting_removed`/`meeting_count` and `ControllerMetrics::{set,increment,decrement}_meetings`. ONE meeting count: map membership; GC heartbeat and Prometheus read the same gauge.
- Participants: `Participant` holds a slot of `ControllerMetrics::participants`; removes `increment/decrement/set_participants`.
- Connections: `ManagedConnection` holds a slot of `ActorMetrics::connections` (publishes `mc_connections_active`); removes `connection_created`/`connection_closed`.
- WebTransport accept cap: the spawned task owns a slot; same gauge type (no Prometheus fn).

**B. Admission moves into the controller actor (race fix).** `create_meeting_inner` (the one creation body; parked creates behind a teardown fence also pass through it) checks, after `accepting_new` and the `Conflict` check: `self.meetings.len() >= max_meetings` -> `McError::McCapacityExceeded`; `participants + ESTIMATED_PARTICIPANTS_PER_MEETING > max_participants` -> same. Pure fn `admission(live_meetings, live_participants, limits) -> Result<(), McError>` unit-tested directly (replacing the mirror-copy `check_capacity` tests, which tested a duplicate of the logic). Limits come from config via a small `AdmissionLimits { max_meetings, max_participants }` (`Config::admission_limits()`), passed to the controller constructor; test `new()` uses `AdmissionLimits::for_tests()` (unbounded-ish).
- **Race:** the controller actor is single-threaded and the count is its own map, so check-and-insert is atomic: N concurrent assigns at `max - 1` admit exactly one. No overshoot (today's check-then-act in the gRPC handler would admit all N).
- Participant headroom stays an estimate (live participants is read from an atomic other actors write); acceptable — it was always a heuristic, and today it is dead.
- Teardown-fenced meetings (actor gone, handler release in flight, bounded by `TEARDOWN_MAX`) do not count; the actor/resources the cap protects are gone.

**C. gRPC handler.** Drops `current_meetings`, `current_participants`, `is_draining`, `set_meeting_count`, `set_participant_count`, `set_draining`, `can_accept_meeting`. The create-error mapping becomes one pure fn: `McCapacityExceeded` -> `AT_CAPACITY` (warn, not error), `Draining` -> `DRAINING` (fixes the UNHEALTHY mis-map), `Conflict` -> `UNHEALTHY` (unchanged), else `UNHEALTHY`. Rejection metric vocabulary unchanged (`at_capacity`, `draining` still reachable — now actually).
- Ordering change: capacity is checked after request validation (inside the actor), so an invalid request at capacity answers `INVALID_REQUEST`. Harmless.

**D. Not doing:** MC-wide participant cap on the JOIN path (`MeetingCapacityExceeded` is unused; `MC_MAX_PARTICIPANTS` is enforced only via the assign estimate). No ADR section here requires it in this task — surfacing only.

### Tests
- New `crates/mc-service/tests/live_meeting_admission_integration.rs` (real controller actor, paused time): `max_meetings = 2`; create m1, m2 OK; m3 refused `McCapacityExceeded`; reported `ControllerMetrics` meetings == 2 and `mc_meetings_active` == 2; end m1 NATURALLY (join-window expiry -> `reap_ended`) and assert m3 now admitted; end via `remove_meeting` and assert count falls; cycle more than `max_meetings` total meetings through to prove it is not a lifetime ceiling.
- Concurrency: fire K concurrent creates at `max - 1`; exactly one admitted.
- Participants: join a participant (test stack), cancel the meeting with it present, assert reported participants returns to 0 (fails today).
- Connections: `mc_connections_active`/`ControllerStatus.connection_count` returns to 0 after meeting cancel (fails today).
- `LiveSlot` unit tests incl. drop during unwind (`catch_unwind`).
- gRPC mapping unit test (`McCapacityExceeded`->AT_CAPACITY, `Draining`->DRAINING).
- Update existing tests using removed APIs (`actor_metrics_integration.rs`, `heartbeat_tasks.rs`, `gc_integration.rs`, `metrics.rs` units).

### Operational effect (for @operations)
After rollout MCs report real meeting/participant counts, so GC's `current_meetings < max_meetings` filter and load ratio start working (previously always 0). The lifetime refusal disappears. Runbook `MC_MAX_MEETINGS` row wording checked.

### Gate 1 addendum (reviewer input folded in)

**Draining (Lead ruling).** Evidence: MC's only drain trigger is SIGTERM in `main.rs` (~:620-636). It cancels `shutdown_token` (which stops the gRPC server via `serve_with_shutdown`) in the same step that marks the pod not-ready, and `controller_handle.shutdown()` (which sets `accepting_new = false`) runs only after `SHUTDOWN_PRE_DRAIN_SECONDS`. So there is no window where gRPC is still serving while MC is draining. In this devloop: delete the dead `McAssignmentService::is_draining`/`set_draining`, and map the controller's existing `McError::Draining` to wire `DRAINING`, which today becomes `UNHEALTHY`. That covers an in-flight assign racing shutdown and takes a few lines. Serving while draining (ADR-0023 `McDraining`, Phase 6e, marked "Pending" in the ADR's status table) is new drain semantics, so the Lead should file it separately.

**End-to-end through the real `assign_meeting_with_mh` (security #1, #5; code-reviewer #4; ops #7).** `meeting_assignment_metrics_integration.rs` does NOT build `McAssignmentService`. Its header explains that `FencedRedisClient::new` connects eagerly, so the handler cannot be built without live Redis. The handler uses exactly one store method (`store_mh_assignment`). Plan: put it behind a one-method `HandoffStore` trait (`crates/mc-service/src/grpc/mc_service.rs`), implemented for `FencedRedisClient`. `McAssignmentService` holds `Arc<dyn HandoffStore>`. With that, the tests drive the real handler with a fake store, which also makes a scripted store failure possible:
- `max_meetings = 2`: two accepts, then a third that returns wire `AT_CAPACITY` (positive control). One meeting then ends through a real path: a join-window expiry reaped by the actor, plus a separate `remove_meeting` case. A fourth assign is then accepted. The heartbeat snapshot (`ControllerMetrics::snapshot().meetings`) and `mc_meetings_active` (`MetricAssertion`) are asserted equal on the way up and on the way down. Total meetings cycled exceeds `max_meetings`.
- Store failure: at `max - 1`, an assign whose store fails is refused `UNHEALTHY` and leaves admission unchanged, so the next assign is accepted.
- Shutdown race: an assign after `controller.shutdown` returns wire `DRAINING`.
- Concurrency: K concurrent assigns at `max - 1` give exactly one accept and K-1 `AT_CAPACITY`. The ceiling is EXACT, so no "soft ceiling" comment is needed.

**One source per quantity.** Meetings: the controller's `meetings` map is the truth. Each `ManagedMeeting` holds a `LiveSlot` of ONE gauge, `ControllerMetrics::meetings`. That gauge feeds the GC heartbeat and publishes `mc_meetings_active`. Admission compares `self.meetings.len()`, which equals the gauge by construction because a slot lives in each map entry. `ActorMetrics::active_meetings`, `McAssignmentService::current_meetings` and every setter are deleted. Participants: one `LiveSlot` gauge, `ControllerMetrics::participants`, feeds the heartbeat and the admission headroom check. `McAssignmentService::current_participants`/`set_participant_count` are deleted. Underflow cannot happen: a slot decrements exactly once, in `Drop`, and only for an increment it made itself. A unit test pins this, including drop during unwind.

**Rejection log (obs, ops #5).** The controller logs the refusal with the values it actually compared (`live_meetings`, `max_meetings`, `live_participants`, `max_participants`; no meeting id beyond the existing field). The gRPC warn keeps only the reason.

**Teardown (security #4).** Fenced teardowns are not counted. Each is bounded by `TEARDOWN_MAX + FENCE_BACKSTOP_MARGIN`, and the meeting actor is already gone. Accepted by security.

**Residual (security #2).** Admission is now a concurrency ceiling, not a lifetime one. Concurrent creation can still fill it. The bound on that is GC's per-org `max_concurrent_meetings` (`gc-service/src/repositories/meetings.rs`), so filling every MC across tenants needs roughly `sum(MC_MAX_MEETINGS) / max_concurrent_meetings` orgs. The lifetime-exhaustion DoS is closed; capacity exhaustion by many orgs is the normal capacity problem.

**Docs.** `docs/observability/metrics/mc-service.md` §`mc_meetings_active`: the gauge is now also the GC-heartbeat count and equals the admission count. `docs/TODO.md`: close the entry with the corrected facts (the heartbeat was pinned at 0, not rising) (no MH TODO: the MH sibling is fixed in this devloop). `docs/runbooks/mc-deployment.md:1144`: "concurrent" is now true, so add a sentence that the heartbeat count is real. `docs/runbooks/gc-incident-response.md` Scenario A (No Healthy MCs, ~:439): note that before this fix GC saw every MC at 0, so placement now spreads by load ratio and `current < max` filtering is effective. Rows added to the Cross-Boundary table. gc-service code is unchanged.

**Rollback.** No config, schema or proto change. Rolling back means redeploying the previous image, which restores the lifetime cap and the heartbeat pinned at 0. Behaviour change GC will see after rollout: heartbeats report non-zero meetings, so placement shifts toward the less-loaded MC and full MCs are filtered out before the assign RPC. This is intended.


### Revision 2 (Lead rulings + second reviewer round)

**What changed from the addendum:** (1) the MH accept cap is fixed in this devloop and no MH TODO is filed; (2) `LiveGauge`/`LiveSlot` move to `crates/common`; (3) observability ask 6 and the saturation alert are in-loop, together with operations' runbook stanza; (4) the test plan absorbs @test's items 1-8 and the extensions.

*(R2-1 publish-ordering mutex superseded by R3-1: delta publication, no lock.)*

**R2-1. Shared type: `crates/common/src/observability/live_gauge.rs`** (non-GSA; NOT `common/src/webtransport/**`). std-only, so no new dependency in common's Cargo.toml.
- `LiveGauge::new(publish: Option<fn(u64)>) -> Arc<LiveGauge>` publishes 0 at construction (zero-init: `*_active` series exist from startup; `MCLowConnectionCount` reads them). Also `get() -> u64`.
- `LiveGauge::slot(self: &Arc<Self>) -> LiveSlot` is `#[must_use]`. `LiveSlot` has private fields, is not `Clone`, has no other constructor, and `Drop` decrements. It cannot underflow: a slot decrements only its own increment. The publish hook is a plain `fn(u64)`, never a metric name, so common stays service-agnostic.
- **Publish ordering.** Observability ask 1 (publish `load()`) and code-reviewer ask 3 (publish the `fetch_*` result) disagree, and both leave a reorder window. Resolution: the gauge holds a `std::sync::Mutex<()>` taken ONLY around "load, then publish", after the atomic op. The final publish therefore always happens after the final op and loads the final value. Exact, with no stale residual. The cost is one uncontended lock per meeting/participant/connection event, and it is never taken on a read path. Admission and heartbeat reads stay lock-free (`get()`). Code-reviewer said "no locking"; this lock is only there to make the published value exact. If you object, reply and I fall back to load-after-op plus a residual comment.
- **MH `GroupGauge` stays as it is (reason).** It keeps no count and nothing reads one back. Its whole state is the Prometheus gauge, moved by `increment(1.0)`/`decrement(1.0)`, which are atomic and commutative, so it has neither the drift nor the ordering problem. Moving it onto `LiveGauge` would add a shadow atomic that nothing reads (see R3-3 for the final reason; the set-from-count concern no longer applies after R3-1). This is not a substitution, and no second count-bearing RAII type remains. Agreed reason per @code-reviewer (c). @dry-reviewer decides whether that remainder is TODO-worthy.

**R2-2. Consumers.** MC: meetings (publishes `mc_meetings_active`), participants (publishes the new `mc_participants_active`), connections (`mc_connections_active`), and the WebTransport accept cap (no publish). MH: the accept cap. `set_active_connections` becomes its publish hook, and admission reads `get()`. Both `server.rs` accept loops end up the same shape: `if gauge.get() >= max { reject }`, take `let slot = gauge.slot()`, and move the slot into the spawned task. The check-then-slot is a single-task accept loop, so it is race-free. `set_meetings_active`/`set_connections_active`/`set_participants_active` are called only as LiveGauge hooks (one emit site each). `ControllerStatus` and the heartbeat read the same gauges.

**R2-3. Limits and admission (dry 2, 3, 7; cr 4).** `AdmissionLimits` reaches the controller only via `Config::admission_limits()` in production. `McAssignmentService::new` stops taking limits. `ESTIMATED_PARTICIPANTS_PER_MEETING` moves next to `admission()`. The test affordance is `AdmissionLimits::unbounded()` (`u32::MAX` for both, documented), used by the existing `new()` test constructor. Tests that need small caps pass explicit limits through ONE helper in `tests/common`.
- The refusal is `McError::McCapacityExceeded` extended to carry `{ limit: CapacityLimit::{Meetings, Participants}, live, max }` (no new variant meaning the same thing). The mapping fn next to `rejection_for_store_error` logs it at warn with `limit = "meetings"|"participants"` (bounded), live and max, then maps it to `AT_CAPACITY`. It is exhaustive over the listed arms plus `_`, and all four arms are unit-tested. `mc_meeting_assignments_total` gets no new label.

**R2-4. Observability ask 6 + alert (in-loop).** `mc_meetings_limit` and `mc_participants_limit` (unlabeled) are set once at boot from the SAME `AdmissionLimits` value that is passed to the controller, following the `set_meeting_timers` precedent. `mc_participants_active` comes from the participants LiveGauge. MC Overview gets an "Admission saturation" panel with per-instance ratios, and its description notes the `ESTIMATED_PARTICIPANTS_PER_MEETING` understatement. `MCFleetAdmissionSaturation` goes in `mc-alerts.yaml` (warning, `for: 10m`, the fleet-level expression as specified, per-instance breakdown query and levers in the description, no "scale"), with `runbook_url` pointing at new mc-incident-response **Scenario 32 "Capacity saturation"**, written with operations' content. Also: an entry in `docs/observability/alerts.md`, catalog entries, and MetricAssertion tests. Alert tooling (`validate-alert-rules`, `33_alert_rules_loaded`) must pass.

**R2-5. Runbooks (ops).** mc-incident-response: in the unhealthy triage (~799-811), shutdown refusals are now `draining`. In the at_capacity paths (~1045), the first check is `mc_meetings_active` against `mc_meetings_limit` and GC's `meeting_controllers.current_meetings` (now real). Plus gc-incident-response Scenario A and the mc-deployment.md:1144 notes. TODO.md: close the entry with operations' correction (ControllerMetrics was never written; the heartbeat was pinned at 0).

**R2-6. Drop ownership (cr 5).** To verify at implementation: `Participant`, `ManagedMeeting` and `ManagedConnection` are owned only by their actor's maps. `Participant::to_info()` copies data into `ParticipantInfo` and holds no slot. If any of the three turns out to be shared through an `Arc` or a snapshot, the slot moves to the owning-only struct.

**R2-7. Tests (replaces §Tests).**
- common `live_gauge` units: inc/drop; N slots dropped out of order return to 0; drop during unwind (`catch_unwind`); the hook sees the post-change value on increment and on drop; zero-init publish.
- Real `assign_meeting_with_mh` with a fake `HandoffStore`. Per security, the fake lives only in `tests/` or `mc-test-utils`.
  - Caps of 2: two accepts, then `AT_CAPACITY` (positive control), and the live count is STILL exactly 2.
  - A Conflict duplicate leaves the count at 2.
  - End one meeting by join-window expiry (`tokio::time::advance` + an actor round-trip, no sleeps) and remove another with `remove_meeting`, then confirm an accept. Cycle more than the cap.
  - At every step, a three-way equality: `ControllerMetrics::snapshot()` (the production heartbeat read) == the `mc_meetings_active` absolute value (MetricAssertion, current_thread, paused) == the admission outcome.
  - Store failure at max-1 gives `UNHEALTHY` and leaves the count unchanged; the next assign is accepted.
  - After shutdown, assigns get `DRAINING`.
- Concurrency (actor): K≥3 creates at max-1 give exactly one Ok and K-1 `McCapacityExceeded{limit: Meetings}`, after which live == max.
- Participant headroom recovery: live participants put `+ESTIMATE` over the cap, so creates are refused `{limit: Participants}`. Cancel the participant-bearing meeting, and the create is admitted. The snapshot participants count, `mc_participants_active` and `mc_connections_active` return to 0. This test fails today.
- A parked create behind a teardown fence, released while at capacity, is refused and leaves no slot behind.
- Actor panic: if the rig can inject one cheaply, check that the slot is released on the `record_panic` path. Otherwise the `catch_unwind` unit test covers the mechanism, and the gap is recorded.
- Accept caps:
  - MC: extend `webtransport_accept_loop_integration.rs` (rig has `start_with(max_connections)`). With cap 1, conn 1 holds and conn 2 is refused. Conn 1 then ends via the handler's error exit, and conn 3 is admitted.
  - MH: same flow in `crates/mh-service/tests/webtransport_accept_loop_integration.rs` (`start_rig(.., max_connections)`). The cap is passed as the rig's config value, not a matching constant.
  - Unwind is covered by the common unit test, and the note says so.
- `tests/heartbeat_tasks.rs`: the simulated heartbeat-loop tests that poke `set_meetings` are deleted. No test-only setter survives, and the heartbeat value is asserted through `snapshot()` in the admission test. `PRODUCTION_REJECTION_REASONS` doc comment updated.
- Residual (recorded per @test): the shape of the gRPC wire response is covered through the real handler with a fake store. The Redis store implementation itself remains covered only by inspection, which is unchanged.


### Revision 3 (paired-media-handler, MH Domain-judgment, final-round conditions)

**R3-1. Publication is by DELTA, not by set(count). This supersedes R2-1's mutex.** Following @paired-media-handler P1: Prometheus gauge increments and decrements commute, so concurrent slots cannot leave the published value stale. The final gauge value equals the atomic count with no lock at all. This removes the reorder race (obs ask 1 / cr ask 3) and the poisoned-lock-in-Drop hazard (security 1 / cr 1) at the root, because there is no lock to poison.
- Hook shape (P2, cr (a)): `LiveGauge::new(on_change: Option<Box<dyn Fn(i64) + Send + Sync>>)`, called with `+1` on `slot()`, `-1` on drop and `0` at construction. The `0` call is the zero-init (obs ask 2): it registers the series at 0 at startup. Common names no metric and gains no dependency (`metrics` stays optional, behind test-utils). Each service builds the closure in its own `observability/metrics.rs` from a pre-resolved gauge handle, e.g. `move |d| handle.increment(d as f64)`, so the name and dashboard guards still find the gauge there. Each `*_active` gauge has exactly one emit site: its sink fn.
- Drop never panics (ADR-0002, security 1): `Drop` does the atomic `fetch_sub` first and then calls the hook. Nothing in `LiveGauge` itself can panic (no lock, no unwrap). The doc contract says the hook must not panic, and service hooks are a single gauge increment. Unit test: a hook that panics once under `catch_unwind` still leaves the count correct, and later slots keep counting and publishing.
- Common unit tests (test (a)): increment and drop; N slots dropped out of order return to 0; drop during unwind; the hook sees `+1`/`-1`/`0` and the sum of deltas equals `get()`; the panicking-hook case.

**R3-2. MH accept cap (P3, security 3, obs MH ask).** `WebTransportServer` holds `Arc<LiveGauge>` in place of `Arc<AtomicUsize>`, with `mh_active_connections` as its delta sink. The cap check reads `gauge.get() >= max`. The accept loop is the only incrementer and concurrent drops only lower the count, so check-then-`slot()` is race-free without a CAS.
- The slot is taken BEFORE `tokio::spawn` and bound by name at the top of the `async move` block (`let _slot = slot;`), so it is captured and dropped at the END of the block, after `record_webtransport_connection("error")`. This keeps the `active_connection_count()` doc promise ("release and status in one synchronous block") true.
- Both `metrics::set_active_connections` call sites (:220-222, :235-237) are deleted. `set_active_connections` becomes the delta sink constructor, and its unit test (metrics.rs ~:3434) is updated.
- `active_connection_count()` returns `Arc<LiveGauge>` (read via `get()`), never a raw atomic. Its only reader outside the gate is `tests/common/accept_loop_rig.rs:140`. No second `AtomicUsize` remains. MC's `server.rs` gets the same shape.
- Cancel, abort and panic all drop the future, so the moved slot decrements.

**R3-3. MH `GroupGauge` stays.** P4 condition (a) now holds (delta-shaped), and (b)/(c) are achievable. Even so, the swap would give `GroupGauge` an atomic count that nothing reads (dead state), and today it is already RAII and delta-correct. DRY, code-reviewer and observability accepted this reason, and @paired-media-handler's P4 allows leaving it with the reason recorded. Not a partial invariant: no count-bearing RAII type is duplicated. `crates/mh-service/src/media/**` is untouched, so the ADR-0036 §11 `gauge!` deny question does not arise.

**R3-4. MH tests (P5, test (b)/(c)).** `crates/mh-service/tests/webtransport_accept_loop_integration.rs`:
- the `1.0..=2.0` range tightens to an exact `1.0`;
- at-capacity recovery: cap 1 from the rig's config value, conn 2 refused, conn 1 ends via the handler error exit, count reaches 0, conn 3 ACCEPTED;
- cancelling the server token mid-session gives count 0, if the rig supports it cheaply.

No panic-injection seam: the capture structure (P3) plus the common unwind test cover it, and @paired-media-handler verifies the capture at Gate 3. MC's accept-loop test mirrors this.

**R3-5. Limits gating (security 2, cr 4).** `AdmissionLimits::unbounded()` is `#[cfg(any(test, feature = "test-seams"))]`, the same gate as the existing `MeetingControllerActorHandle::new()` test constructor (controller.rs:108). `test-seams` is `compile_error!`'d out of release builds (lib.rs, OPS-10). In production `AdmissionLimits` is built only by `Config::admission_limits()` from the already-`bounded()` config values.

**R3-6. Precision (cr 3).** The ceiling is EXACT for meetings only (the actor's own map, with check and insert in one turn). Participant headroom reads `ControllerMetrics` participants, which other meeting actors write, so it is an estimate, as it always was by design (`ESTIMATED_PARTICIPANTS_PER_MEETING`). This is stated in the plan and in the doc comment on `admission()`.

**R3-7. `HandoffStore` (cr 4, dry, security).** It is `pub` with a doc comment ("the store seam for the assign handler"), because `mc-test-utils` implements it. It uses `#[tonic::async_trait]` (already used in `mc_service.rs`, no new dependency). The fake is `impl HandoffStore for MockRedis` in `crates/mc-test-utils/src/mock_redis.rs`, with a scriptable failure. It is never in production code or `tests/`.

**R3-8. Where @test's items live.** All are in R2-7:
- B: `heartbeat_tasks.rs` simulations are deleted, with no test-only setter.
- C: after AT_CAPACITY and after a Conflict, snapshot and gauge are still exactly 2.
- D: participant-headroom admission recovery, refused `{limit: Participants}` then admitted after the cancel.
- E: paused time, `advance` plus an actor round-trip, current_thread, absolute values.
- F: a parked create at capacity is refused and leaves no slot.

**R3-9. MH docs.** `mh-service.md` `mh_active_connections` adds one line: it is the count the `MH_MAX_CONNECTIONS` gate reads, released when the handler task ends, including panic and abort. Grep of `mh-deployment.md`/`mh-incident-response.md`: the only affected wording is mh-incident-response ~:393/:422 "a connection leak". A climbing count is still a real held-connection leak; add one clause saying the count can no longer drift from handler unwinds. mh-deployment.md: none found.

**R3-10. Rollback additions (ops).** Recorded in §Rollback: MC and MH roll back independently; MH's behavioural delta; the alert-skew inertness note.

**R3-11. Final-confirmation implementation notes.**
- `slot()` order (security, code-reviewer): `fetch_add`, then construct the `LiveSlot`, then call hook(+1), then return. If the hook panics, unwinding drops the slot and restores the count. The panicking-hook unit test covers both `slot()` and `Drop` and asserts `get()` returns to its prior value.
- MH capture: `let _slot = slot;` gets a comment explaining that the binding is what moves the slot into the task, so it must never become `let _ =`.
- Zero-init (ops): every delta-published `*_active` series is explicitly zero-initialised at construction (the `0` call).
- One instance per metric name (obs a): each sink constructor's doc says it is built once at boot. A delta gauge sums across instances, so a second instance would diverge from `get()`. A test asserts this if it is cheap.
- Test recorder scope (test): each test builds the gauge (and the controller that owns it) INSIDE the MetricAssertion snapshot scope. It asserts the zero-init 0 before the first assign as the reference, then checks ABSOLUTE values against `snapshot()`/`get()` at every step (obs b). If the MH token-cancel case is skipped, the test-file note says so.

---

## Gate 1 — Plan Confirmations (against Revision 3; 3 planning rounds)

| Reviewer | Plan Status |
|----------|-------------|
| Security | confirmed |
| Test | confirmed |
| Observability | confirmed |
| Code Quality | confirmed |
| DRY | confirmed |
| Operations | confirmed |
| Paired (media-handler) | confirmed |

Classification-sanity guard: `STATUS=OK REASON=cross-boundary-classification-clean-1-files`.

Lead rulings: MH accept-cap sibling fixed in-loop (not filed); `LiveGauge` hoisted to non-GSA `crates/common/src/observability/`; MH rows upgraded to Domain-judgment (code-reviewer challenge accepted, paired-media-handler added); draining-while-serving (ADR-0023 Phase 6e) out of scope — new semantics, filed to `docs/TODO.md` at completion.

Note: INDEX.md contents and review protocol were injected by reference (each teammate read its file verbatim as first action) rather than inline, to avoid ~300 KB of duplicated prompt text.

---

## Gate 3 — Reviewer Verdicts

| Reviewer | Verdict | Findings | Fixed | Deferred | Notes |
|----------|---------|----------|-------|----------|-------|
| Security | RESOLVED-DEFERRED | 1 | 0 | 1 | Accepted spin-out: pre-auth WebTransport slot hold (MC+MH) |
| Test | RESOLVED-DEFERRED | 4 | 3 | 1 | Same spin-out (T4) |
| Observability | CLEAR | 0 | 0 | 0 | MCCapacityWarning removal endorsed |
| Code Quality | RESOLVED-FIXED | 4 | 4 | 0 | |
| DRY | RESOLVED-FIXED | 3 | 3 | 0 | No extraction opportunities |
| Operations | RESOLVED-FIXED | 2 | 2 | 0 | |
| Paired (media-handler) | RESOLVED-DEFERRED | 2 | 1 | 1 | F2 = same spin-out |
| Semantic Guard | — | — | — | — | not spawned (no check surface) |

**At least one accepted deferral exists** (single item, shared by security/test/media-handler).

---

## Gate 2 — Full Validation (`DEVLOOP_FMT_APPLY=1 ./scripts/layer-all.sh`, attempt 1)

| Layer | Result | Duration |
|-------|--------|----------|
| 1 Compile | OK | 9s |
| 2 Format | OK (no FMT_APPLIED) | 6s |
| 3 Guards | OK | 130s |
| 4 Test | OK (nextest, doctest, nx) | 156s |
| 5 Lint | OK (clippy, buf lint, nx lint) | 3s |
| 6 Audit | OK (cargo audit pre-existing advisories only; pnpm no-dep-changes; buf breaking passed) | 8s |
| 7 Env-tests | OK (env-tests-passed, browser-e2e-passed) | 2247s |

`TOTAL_RESULT=OK`, `TOTAL_DURATION=2559`.

---

## Pre-Work

{Any pending changes committed before starting, dependencies resolved, etc.}

{Or "None" if no pre-work was required}

---

## Implementation Summary

### Live counts (one mechanism)
| Item | Before | After |
|------|--------|-------|
| Meeting count | gRPC lifetime `fetch_add` (admission) + `ActorMetrics::active_meetings` (gauge) + `ControllerMetrics::current_meetings` (heartbeat, never written) | ONE `LiveGauge` (`ControllerMetrics::meetings`): a `LiveSlot` in each `ManagedMeeting`; feeds heartbeat `snapshot()` + `mc_meetings_active`; admission compares `meetings.len()` (equal by construction) |
| Participant count | inc/dec calls (leaked on cancel/panic); gRPC copy never written | ONE `LiveGauge` (`ControllerMetrics::participants`), slot in `Participant`; heartbeat + new `mc_participants_active` + admission headroom |
| `mc_connections_active` | inc/dec (leaked on health reap, shutdown drain, panic) | slot in `ManagedConnection` |
| MC / MH accept caps | `fetch_sub` after the handler await (leaked on unwind) | slot taken before spawn, bound by name in the task; MH publishes `mh_active_connections` from the same gauge (exact; range assertion tightened to 1.0) |
| Publication | `set(count)` | delta sinks (`+1/-1`, `0` = zero-init) built from pre-resolved handles in each service's metrics.rs |

### Admission
- `actors/admission.rs`: pure `admission()` + `AdmissionLimits` (`unbounded()` behind `cfg(test | test-seams)`; prod only via `Config::admission_limits()`), called in `create_meeting_inner` (same turn as insert; parked creates included). Refusal `McCapacityExceeded(CapacityRefusal{limit, live, max})`.
- `grpc/mc_service.rs`: no admission state; `HandoffStore` seam (prod `FencedRedisClient`, test `MockRedis`); `rejection_for_create_error` (capacity -> AT_CAPACITY with `limit/live/max` warn; Draining -> DRAINING; Conflict/other -> UNHEALTHY). Dead `set_meeting_count`/`set_participant_count`/`set_draining`/`can_accept_meeting` and the mirror-copy tests removed.
- Controller handle: a create the controller cannot answer after shutdown is `Draining` (cancel token set), else `Internal`.

### Observability / ops
- `mc_meetings_limit`, `mc_participants_limit` (boot echo of the same `AdmissionLimits`), `mc_participants_active`; MC Overview "Admission saturation" panel; `MCFleetAdmissionSaturation` replaces `MCCapacityWarning` (hardcoded 80 meetings — same-class config-over-hardcoding; flagged to observability); catalog, alerts.md, alert-conventions, runbooks (mc Scenario 32 + draining/at_capacity notes, gc Scenario A, mc-deployment, mh-incident-response).

### Tests
- `crates/common/src/observability/live_gauge.rs` units (8, incl. unwind + panicking hook on `slot()` and `Drop`).
- `crates/mc-service/tests/live_meeting_admission_integration.rs` (6): real handler; three-way equality each step; recovery via join-window reap + removal; store failure; exact concurrency; participant-headroom recovery after cancel-with-members; parked create at capacity; DRAINING after shutdown; RPC outcome counter.
- Accept-cap recovery tests (MC + MH). `tests/heartbeat_tasks.rs` deleted (simulated loop + setters).
- Residuals: actor-panic slot release covered by the common unwind test only; MH server-token-cancel leg not cheaply drivable (pre-admission handler does not watch the token) — noted in the test file.

---

## Devloop Verification Steps

### Layer 1: cargo check
**Status**: PASS/FAIL
**Duration**: ~Xs
**Output**: {Any relevant notes}

### Layer 2: cargo fmt
**Status**: PASS/FAIL
**Duration**: ~Xs
**Output**: {Any relevant notes}

### Layer 3: Simple Guards
**Status**: ALL PASS / X FAILED
**Duration**: ~Xs

| Guard | Status |
|-------|--------|
| api-version-check | PASS/FAIL |
| no-hardcoded-secrets | PASS/FAIL |
| no-pii-in-logs | PASS/FAIL |
| no-secrets-in-logs | PASS/FAIL |
| test-coverage | PASS/FAIL |

{Details on any failures}

### Layer 4: Unit Tests
**Status**: PASS/FAIL
**Duration**: ~Xs
**Output**: {Test counts, any failures}

### Layer 5: All Tests (Integration)
**Status**: PASS/FAIL
**Duration**: ~Xs
**Tests**: {X passed, Y failed}

{Details on any failures}

### Layer 6: Clippy
**Status**: PASS/FAIL
**Duration**: ~Xs
**Output**: {Any warnings}

### Layer 7: Env-tests
**Status**: PASS/FAIL
**Duration**: ~Xs
**Output**: {Wall-clock time for dev-cluster rebuild + env-test run; pass/fail summary; log path}

(Semantic-guard relocated to the Gate 2 reviewer panel per ADR-0033 Wave 3 #9. See § Code Review Results → Semantic Guard Reviewer below for its findings.)

---

## Code Review Results

### Security Specialist
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Findings**: {count} found, {count} fixed, {count} deferred

{Key findings and resolutions, or "No findings"}

### Test Specialist
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Findings**: {count} found, {count} fixed, {count} deferred

{Key findings and resolutions, or "No findings"}

### Observability Specialist
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Findings**: {count} found, {count} fixed, {count} deferred

{Key findings and resolutions, or "No findings"}

### Code Quality Reviewer
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Findings**: {count} found, {count} fixed, {count} deferred

{Key findings and resolutions, or "No findings"}

### DRY Reviewer
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED

**True duplication findings** (entered fix-or-defer flow):
{List findings sent to implementer, or "None"}

**Extraction opportunities** (appended to `docs/TODO.md`):
{One bullet per `docs/TODO.md` entry added, citing the section heading the entry was added under, or "None"}

### Operations Reviewer
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Findings**: {count} found, {count} fixed, {count} deferred

{Key findings and resolutions, or "No findings"}

### Semantic Guard Reviewer
**Verdict**: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED
**Native verdict**: SAFE / UNSAFE (mapped by Lead per `.claude/agents/semantic-guard.md` §Verdict Mapping)
**Findings**: {count} found, {count} fixed, {count} deferred

{Per-finding `[check-name]: file/path.rs:line - description` block, or "No findings"}

{Note any findings folded with Code Reviewer at Gate 3 §Deduplication, with "(also flagged by code-reviewer)" attribution.}

---

## Accepted Deferrals

**Each entry here is an issue the devloop chose NOT to fix.** Every bullet is a cost shift: the implementer didn't pay the fix-now cost, so a future reader will pay fix-later cost + tracking overhead. List only what was actually deferred — not "follow-ups" or "future improvements" or "potential extractions." If something was fixed, it doesn't belong here.

**Tech debt entries themselves live in `docs/TODO.md`. This section holds only pointers to those entries.** Do not create a `TODO.md` at the repo root or anywhere else — there is exactly one `docs/TODO.md` for the whole project. Do not inline the debt body here — multi-line entries belong in `docs/TODO.md`, not in this section.

Each pointer is exactly one bullet of the form `- \`docs/TODO.md\` §SECTION-NAME — one-line hook (≤80 chars)`. If you wrote more than one line per entry, you're writing it in the wrong file — move the body to `docs/TODO.md` and leave only the pointer here.

Examples:

```
- `docs/TODO.md` §Observability Debt — orphan recording-site audit follow-up
- `docs/TODO.md` §Cross-Service Duplication (DRY) — extract record_token_refresh_metrics
```

or:

```
- (none surfaced in this devloop)
```

**This devloop:**

- `docs/TODO.md` §Media Path Obligations — pre-auth WebTransport slot hold (MC + MH)

Scope decision (not a finding): MC serving-while-draining (ADR-0023 Phase 6e) filed to `docs/TODO.md` §MC / MH Resource and Capacity Reporting.

---

## Rollback Procedure

If this devloop needs to be reverted:
1. Verify start commit from Loop Metadata: `{start_commit}`
2. Review all changes: `git diff {start_commit}..HEAD`
3. Soft reset (preserves changes): `git reset --soft {start_commit}`
4. Hard reset (clean revert): `git reset --hard {start_commit}`
5. For schema changes: rollback requires a forward migration — `git reset` alone is insufficient if migrations were applied
6. For infrastructure changes: may require `skaffold delete` or `kubectl delete -f` if manifests were applied
7. **Safe-revert unit** (answer explicitly, even if "the whole commit"): can any part of this diff be reverted or cherry-picked on its own, or does a partial revert reconstruct a state worse than either endpoint (e.g. a security fix split from the change that made it necessary, or a client/server/alert-rule set that must move together)? If partial reverts are unsafe, name the unit and the safe direction. **Answer**: the whole commit. Rollback = redeploy the previous MC and MH images; no config, schema or proto change. Reverting restores the lifetime cap and the heartbeat pinned at 0, and removes the saturation gauges, panel and alert. Those must revert together: an alert left without `mc_meetings_limit` evaluates to empty and never fires. A partial revert that keeps `LiveGauge` in common but drops the MC/MH consumers is harmless, but pointless. **MC and MH images roll back independently** (shared library type, no wire, proto or config change). Rolling back MH alone brings back its accept-cap leak; before this fix, a connection whose handler unwound never released its `MH_MAX_CONNECTIONS` slot, so the cap could drift up and refuse dials. **Alert skew:** rules ship through the Prometheus config, not the MC image. If the MC image is rolled back and the rules are left in place, `MCFleetAdmissionSaturation` is inert (no `mc_meetings_limit` series), so its silence does NOT mean healthy. Acceptable for a warning. (This converts silence into a visible unanswered slot; it cannot distinguish a checked answer from a reflexive one.)

---

## Issues Encountered & Resolutions

### Issue 1: {Brief title}
**Problem**: {What went wrong}
**Resolution**: {How it was fixed}

### Issue 2: {Brief title}
**Problem**: {What went wrong}
**Resolution**: {How it was fixed}

{Add more issues as needed, or "None" if no issues}

---

## Lessons Learned

1. {Key takeaway 1}
2. {Key takeaway 2}
3. {Key takeaway 3}

{Add more as applicable}

---

## Appendix: Verification Commands

```bash
# Commands used for verification
./scripts/verify-completion.sh --layer full

# Individual steps
cargo check --workspace
cargo fmt --all --check
./scripts/guards/run-guards.sh
DATABASE_URL=... cargo test --workspace
DATABASE_URL=... cargo clippy --workspace --lib --bins -- -D warnings
./scripts/guards/semantic/credential-leak.sh path/to/file.rs
```
