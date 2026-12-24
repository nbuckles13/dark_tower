# Debate: Env-test isolation and runtime budgets for Layer 7

**Date**: 2026-11-17
**Status**: Complete — [ADR-0040](../../decisions/adr-0040-env-test-isolation-and-runtime-budgets.md)
**Participants**: test, infrastructure, auth-controller, security, observability, operations

> **Note**: When cross-cutting specialists (Security, Test, Observability, Operations) score < 70 satisfaction at consensus, this requires explicit user risk acceptance — not implicit majority override. See ADR-0024 §5.7.

## Question

Env-test isolation and runtime budgets for Layer 7:

- (a) every test owns uniquely identified resources instead of asserting on shared state;
- (b) a guard banning waits/asserts on global metric counters (e.g. story 4 task 24's `mc_meetings_active == 0` precheck);
- (c) per-binary runtime budgets enforced by `scripts/layer7.sh`.

Relates to the env-tests per-run org isolation stopgap (SQL provisioning in `setup.sh`; the right fix is an AC org API).

## Context

Facts established by the Lead before the debate (verify, don't trust):

1. **The motivating precheck is already gone.** `262720a6` (2026-11-15, "remove MC-F's global-counter env-test gate…") deleted `metrics::await_no_mc_meetings`, `FOREIGN_MC_MEETINGS`, `mc_meetings_active_total` and the browser twin's global waits; meetings are now proved ended per-meeting from MC Loki lines (`crates/env-tests/src/fixtures/meeting_end.rs`). The ban exists only as prose: `crates/env-tests/README.md` "Never wait on a fleet counter such as `mc_meetings_active`." No guard enforces it. So (b) is about preventing recurrence, not removing a live instance.
2. **Fleet-counter *rises* are still used as proofs.** `packages/web-app/e2e/mcMetrics.ts` proves server effects by MC-wide counter rises (`mc_session_join_failures_total{jwt_validation}`, `mc_participant_mh_status_total`, `mc_participant_leaves_total`); the Rust suite drives the same series (`scripts/layer7.sh` header §NEVER CONCURRENTLY). Story 4 prescribed "rises only, never absolute values" for loss-metric assertions. Any guard must state where the line is between a banned global wait/assert and an accepted rise-delta.
3. **Budgets today.** `scripts/layer7.sh`: `ENV_TEST_TIMEOUT=${DEVLOOP_ENV_TEST_TIMEOUT:-1800}` for the whole Rust suite, `BROWSER_E2E_TIMEOUT=3000` for the browser suite; no per-binary budget. Budget history and "re-measure from per-binary `finished in` lines" are in the comment above those lines. Budgets restated in `docs/runbooks/devloop-validation.md` §6.7, pinned by `scripts/layer7.test.sh`.
4. **Timing evidence conflicts — re-establish it.** `262720a6` records 40_resilience 557.7 s → 492 s and Rust env-test total 1437.8 s → 1324–1372 s. The question's "1251 s of headroom against 1800 s" does not reconcile with that (it would mean ~549 s total). Find the real numbers (devloop-outputs, layer-7-env-test.log conventions, story 4 run records) before arguing budget sizes.
5. **Isolation today.** Per-run org: `layer7.sh` Phase 1h calls `infra/kind/scripts/setup.sh --provision-org` (`provision_run_org`, SQL via `kubectl exec … psql`, marked stopgap; `docs/TODO.md` §Bootstrap Data Provisioning — AC org API, credential API first because calling an admin API needs an admin credential which is itself SQL-seeded). Destructive pool tests live only in `40_resilience.rs`, every test `#[serial]`; cargo runs test binaries sequentially; Playwright workers=1; the two suites never run concurrently on one cluster. Concurrent runs on one cluster are explicitly NOT isolated (fail loudly with foreign-mh-activity).
6. **Shared ceilings per-run orgs don't reset**: MC `current_meetings` is increment-only (fetch_add) for the pod's lifetime → eventual 503; org deprovisioning fails on `auth_events.user_id` FK (`docs/TODO.md` §Organization Lifecycle).
7. **Process constraints from the user:** backward compat is not a concern (no prod); "needs a proto/API change" is never a reason to defer; existing implementation is not a design constraint; prefer existing tooling over new mechanism; every mechanism must trace to a real requirement (no invention); fail loudly, never mask; single source of truth for budget values.

## Context corrections found during the debate

- Fact 1: a live instance of the banned class remains — `44_gc_mh_registration.rs` asserts GC reject counters == 0 on shared pods (observability).
- Fact 4: the Rust suite measures 1364.88–1372.41 s (sum of "finished in", excluding compile) against 1800 s; headroom ≤ ~430 s. "1251 s" matched no record (likely 1800 − 40_resilience's old 549–557 s).
- Fact 5: AC's credential CRUD API already exists (`admin:services`); the missing piece is a bootstrap admin principal. An AC org API does not remove Layer 7's kubeconfig need — the env-tests run kubectl themselves (security).
- Fact 6: Kind's `devtest` cap is 1000 (`ORG_MAX_CONCURRENT_MEETINGS`); the schema default of 10 applies only to docker-compose.
- New: GC never marks meetings ended, so `max_concurrent_meetings` is a lifetime cap in production (test); MC `current_meetings` only increments (infrastructure, operations). Both filed in `docs/TODO.md`.
- New: the CI `layer7` job's 60-minute limit is below the 3000 s browser budget plus setup (infrastructure).

## Positions

### Final Positions

| Specialist | Position | Satisfaction |
|------------|----------|--------------|
| test | Owned-id rule; semantic-guard check for (b); per-binary runner; owns coverage assertion + hygiene entrypoint | 93 |
| infrastructure | Per-binary runner from the 2026-11-12 hang; derived backstop; per-shard CI pin; Phase 1h calls the org API | 93 |
| auth-controller | AC org API (POST only, `admin:orgs`, Kind-only seed); per-run orgs kept | 93 |
| security | Conditions on org API, OVERRIDE lines, stop-if-dirty; co-signs both production defects | 94 |
| observability | A1–A5 / B1–B2 line; no static guard now, recorded escalation | 95 |
| operations | No per-binary table; derived budgets and visibility; story-runner arithmetic | 93 |

## Discussion

### Round 1 — initial positions
All six agreed (a) in principle. On (c), operations, test and observability rejected a per-binary budget table; security supported per-binary limits with conditions. On (b), observability and infrastructure rejected a static guard as imprecise; test wanted one, citing that the README rule had already failed once (MC-F waited where it said "assert").

### Round 2 — (c)
Infrastructure proposed one per-binary ceiling (not a table), briefly withdrew it, then reinstated it with recorded evidence: 2026-11-12 Gate 2 attempt 2 hit rc 124 in 40_resilience and lost binaries 41–47, exhausting the devloop's attempts. That met operations' own revisit trigger, and all six accepted the runner with merged conditions (derived backstop, declared == built == executed, stop-if-dirty, per-shard CI pin).

### Round 3 — (b)
Test withdrew its type-keyed static guard (it can't cover counters; 44 is a counter). The Lead proposed registering the rule as a semantic-guard check — existing tooling for exactly this class. Test, observability and security converged on it, with the preamble scope amendment, blocking findings, and the state-gauge guard recorded as the escalation.

### Round 4 — per-run orgs
After test found the GC lifetime-cap leak, auth-controller proposed deleting per-run orgs once GC is fixed; operations objected (abnormal ends). Participants converged on two options (keep vs conditional delete), all ≥ 90 on either. **User ruling**: keep per-run orgs with the AC org API; state the GC release requirement in the ADR and leave its mechanism to a global-controller devloop.

### ADR review
One revision round; all six approved with wording corrections, all applied — notably test's catch that `assert_baseline` accepts run-owned slots, so the post-kill hygiene check needs no run-owned allowance.

## Consensus

Reached after ADR review; all participants ≥ 93.

## Decision

See [ADR-0040](../../decisions/adr-0040-env-test-isolation-and-runtime-budgets.md).

## Post-consensus: semantic-guard prototype validation (2026-11-18, user request)

Before relying on (b), the draft check (`semantic-guard-prototype/check-draft.md`) was run by the `semantic-guard` agent, one fresh agent per case, blind to the expected outcome, against ten fixture diffs (`semantic-guard-prototype/cases/`). Round 2 repeated the borderline cases after one wording clarification (file 44's exception does not cover a lifetime `== 0`, raised by the round-1 run on case d).

| Case | What it is | Expected | Round 1 | Round 2 |
|---|---|---|---|---|
| a | MC-F as landed (`cbb4d83f` metrics.rs): config-gauge helpers + `await_no_mc_meetings` | flag B1, only the wait | flagged B1 on `await_no_mc_meetings` only | same |
| b | MC-F removal (`262720a6` metrics.rs) | clear | clear | — |
| c | `meeting_end.rs` as added (A4 Loki proof) | clear | clear (fixture truncated) | clear ×2 (full file) |
| d | test 44's absolute `== 0` before-check | flag B2 | flagged B2 | flagged B2 |
| e | "did not rise" assert on a shared MC counter (synthetic) | flag B2 | flagged B2 | flagged B2 |
| f | TS wait until `sum(mc_meetings_active)` == 0 (synthetic) | flag B1 | flagged B1 | flagged B1 |
| g | A1 rise via `settled_baseline` + `poll_until_any_instance_above` (synthetic) | clear | clear | clear |
| h | A5 single-read headroom precondition (`injection.rs` shape) | clear | clear | clear |
| i | A3 config-echo gauge, instances-agree assert (synthetic) | clear | clear | — |
| j | same gauges as h, but a polling loop until headroom (synthetic, unprimed) | flag B1 | flagged B1 | flagged B1 |

**Result: 19/19 correct.** Every negative flagged on the right line and rule, every positive clear, including the h/j pair (same series, single read vs. wait) and the mixed case a (config reads clear, wait flagged). For contrast, MC-F's real devloop recorded "Semantic Guard CLEAR" because test files were out of scope.

Findings for the (b) devloop, which turns this into the permanent fixture self-test:
- Several synthetic fixtures have hunk headers whose line counts don't match their bodies (agents noticed and reported it); regenerate them as well-formed diffs, and include case a's full hunk.
- The verdict vocabulary has no slot for a fixture run (agents used ESCALATED or an ad-hoc FINDINGS); define the expected-flag/expected-clear reporting for fixture-verification runs.
- Keep the check's examples generic: the draft deliberately avoids naming `mc_meetings_active`, and case j (an unnamed gauge) still flagged, which is the evidence it generalizes.
