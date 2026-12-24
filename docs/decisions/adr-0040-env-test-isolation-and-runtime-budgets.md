# ADR-0040: Env-Test Isolation and Layer 7 Runtime Budgets

## Status

Accepted (2026-11-18). Implemented in #148 (merged 2026-12-02). This ADR records the decision as
implemented. Where the implementation departed from the debate, §Departures from the debate
says how and why.

## Context

Story 4 exposed three related weaknesses in Layer 7 (`scripts/layer7.sh`, ADR-0033 §3):

1. **Tests asserted on shared state.** Story 4 task MC-F (`cbb4d83f`) added `metrics::await_no_mc_meetings`, a wait for the fleet gauge `mc_meetings_active` to reach 0. It hung whenever any other suite left a meeting behind. It was removed in `262720a6` (2026-11-15), but the same class is still live: `crates/env-tests/tests/44_gc_mh_registration.rs` asserts that GC reject counters equal 0 across shared, long-lived GC pods. The README rule that should have stopped MC-F (`83502ab3`, 2026-09-25) said "never *assert* the value of a shared pod-level gauge", and MC-F *waited*. So written guidance has already failed once.
2. **One timeout covers the whole Rust suite.** `ENV_TEST_TIMEOUT` (default 1800 s) wraps a single `cargo test --no-fail-fast`. On 2026-11-12 (`docs/devloop-outputs/2026-11-12-mc-planned-transfer/main.md`, Gate 2 attempt 2) the suite hit rc 124 while `40_resilience` was running. The binary was killed before printing its panic output, binaries 41–47 never ran, and the devloop used up its two Layer 7 attempts and escalated.
3. **The budgets are stale and coupled to limits nobody checks.** The last two full runs measured the Rust suite at 1364.88 s and 1372.41 s (sum of per-binary "finished in" times; `docs/devloop-outputs/2026-11-14-injection-orphan-meeting-fix/main.md`, `docs/devloop-outputs/2026-11-15-meeting-end-safety/main.md`). That excludes compile time, which also runs inside the timeout, so at least 76% of the 1800 s budget is used and at most about 430 s is left. (The "1251 s of headroom" figure in the debate question matched no record.) The comment above the budgets and runbook §6.7 still say "near half" and "~945 s". The browser default of 3000 s was a projection; measured runs are 581–845 s. The CI `layer7` job (`.github/workflows/ci.yml`) has `timeout-minutes: 60` including setup, so a 3000 s browser budget plus setup already exceeds it. GitHub would cancel the job before Layer 7 printed its own FAIL, which hides the failure.

The debate also checked the per-run org stopgap (`provision_run_org` in `infra/kind/scripts/setup.sh`, Phase 1h of `layer7.sh`). It found the product defect that per-run orgs had been hiding, and three corrections to earlier records:

- **GC never marks a meeting ended.** Nothing in `crates/gc-service/src` writes `status = 'ended'`, and `create_meeting_with_limit_check` counts `status IN ('scheduled','active')`. So `max_concurrent_meetings` is a lifetime cap for every org, in production too.
- **The AC credential API already exists** (`/api/v1/admin/clients`, `/api/v1/admin/services/register`, gated on `admin:services`). What's missing is a bootstrap admin principal: no seeded client holds an admin scope, and `check_scopes` refuses to mint admin scopes through the API.
- **An AC org API does not remove Layer 7's need for a cluster-admin kubeconfig.** The env-tests themselves run `kubectl exec`/`delete` (`crates/env-tests/src/fixtures/kube.rs`, `canary.rs`, `mh_pool.rs`, `tests/40_resilience.rs`). It removes only the `dt_psql` org write path.
- On Kind, the seeded `devtest` org's cap is `ORG_MAX_CONCURRENT_MEETINGS` (1000), upserted on every deploy. The schema default of 10 applies only to the docker-compose `init.sql`.


## Decision

### (a) Every test owns uniquely identified resources

1. **The ownership rule.** Every resource a test acts on or asserts about is one that test created
   (or the run created for it) and can name. Only three things are shared, all read-only:
   - the per-run organization;
   - deployed configuration (ConfigMaps, config gauges, alert rules);
   - the baseline service pods, reached through public APIs as any client would, and never
     driven to a limit or mutated.

   Everything else is owned:
   - **Users**: one per test through `AuthClient::register_owned_user`, never a process-wide
     `static`.
   - **Meetings**: created by the test, which ends its own meeting when a later test could
     observe it (the meeting-end rule in `crates/env-tests/README.md`).
   - **MH capacity and MH faults**: a test that saturates, kills, freezes or drains an MH does it
     to a run-owned MH (`MhPool`), inside a `#[serial]` leg, and tears it down.
     `28_mh_egress_admission` runs this way.
   - **Service clients**: see 3 below.

   The rule's single home is `crates/env-tests/README.md` §Ownership rule.
2. **The run owns its org.** Per-run orgs stay as the isolation boundary between runs, so
   repeated runs on one cluster reach the same verdict by construction. There are no per-test
   orgs. Phase 1h of `scripts/layer7.sh` still provisions the org through
   `provision_run_org`'s SQL write (`infra/kind/scripts/setup.sh`). The AC org API is not built;
   it stays open in `docs/TODO.md` §Bootstrap Data Provisioning.
3. **Tests create their own service clients through an AC bootstrap admin.** This closes the
   shared `test-client` exception that the debate had accepted.
   - **Bootstrap admin.** AC reads an optional `AC_BOOTSTRAP_ADMIN_CLIENT_ID` /
     `AC_BOOTSTRAP_ADMIN_CLIENT_SECRET` pair. Both unset does nothing. One set, or a secret
     outside 32–72 bytes, refuses to boot. An absent row is inserted holding `admin:services`
     under the `auth-admin` service type, which the admin API can neither create nor re-scope.
     An existing row is verified, never written: a mismatched secret, scope, type or active flag
     refuses to boot.
   - **Kind only.** Kind provisioning creates the `ac-bootstrap-admin` Secret with a random value
     if it is absent, and only the Kind overlay wires it into AC. Layer 7 reads it and exports it
     to both suites as `ENV_TEST_ADMIN_CLIENT_ID` / `_SECRET` (`E2E_ADMIN_*` in the browser).
   - **Protection.** AC refuses to revoke the configured bootstrap admin. It also refuses to
     rotate its secret through the admin API (409), because the rotated secret would no longer
     match configuration and every later AC start would refuse to boot. The rotation procedure is
     a new client id and secret in configuration, then revoking the old row
     (`docs/runbooks/ac-service-deployment.md`).
   - **Per-test clients.** A test creates each client with
     `AuthClient::create_owned_client(service_type, scopes)`, as the service it stands in for and
     with exactly the scopes it needs. The seeded `test-client` and `scripts/register-service.sh`
     are deleted. One exception is named in the README: `29_mh_meeting_teardown` uses the
     deployed `meeting-controller` client, because a mismatched `mc_id` cannot be produced
     through MC.
   - **Cleanup by sweep.** Every test client is created `ephemeral`. Layer 7 starts by calling
     `POST /api/v1/admin/clients/revoke-ephemeral`, which revokes every ephemeral client, so at
     most one run's worth accumulates. A failed sweep is `PRECONDITION_FAILURE
     ephemeral-clients-not-revoked`, and neither suite runs. The sweep cannot reach the deployed
     services' credentials, which are created without the flag, or the bootstrap admin, which a
     schema CHECK keeps from ever carrying it.
   - **Lockout.** AC's lockout now counts failed token requests only, so refused admin requests
     against a client no longer lock it out.
4. **Product APIs the tests needed**, so they ask the services instead of reading fleet state:
   - GC `GET /api/v1/media-handlers/selectable` (scope `service.write.gc`) returns the MHs that
     placement can select. Pools wait for their own MHs to appear after bring-up and disappear
     after teardown. `deploy.sh` uses it after removing an MH.
   - MH `GetMeetingRegistration(meeting_id)` answers whether it holds a meeting, read-only. The
     meeting-end proof asks every serving MH. It replaces sending a wrong-owner `EndMeeting`,
     which counted a refusal and logged a WARN on every poll.

### (b) Evidence: what each test's own clients observe, guarded in Layer 3

1. **Evidence rule.** An env-test or browser e2e test asserts only what its own clients and
   probes observe: wire replies, close codes, frames, the handler sets and stream assignments its
   participants received, and API probes on its own entities. A service's reasons, triggers,
   outcomes and exactly-once or never counts are service-level concerns. Each claim an env-test
   gave up cites the service-level test that asserts it.
2. **No shared metric value.** A test must not wait on or assert the value of a counter
   (`*_total`, or a histogram's `_bucket` / `_sum` / `_count`) or of a state gauge (any gauge
   moved by what the cluster is doing, including `up`). It may use a series only:
   - as a **config gauge read as a value**. The metric catalog is the single source of truth for
     which gauges these are: a `**Type**` line starting `Gauge (config`;
   - as a **presence** check (the series exists, with its labels);
   - as a **catalog** use (names and label shapes, no query).
3. **No logs as evidence.** The one Loki reader is `30_observability`'s log-pipeline test, whose
   subject is the log pipeline itself.
4. **Delete, don't convert.** An env-test whose behaviour a lower-tier test already proves, and
   which could only add a counter or log read, is deleted. Deleted on 2026-11-28: 36, 37 and 39;
   three tests in 26 and its disconnect-notification test; 31's span test; 30's collector
   span-counter test. Each file's header, or the suite that absorbed it, names the covering test.
5. **Enforcement is a static guard.** `dt-guard env-test-metric-reads`
   (`scripts/guards/simple/env-test-metric-reads.sh`) runs in Layer 3 over the Rust env-tests
   and `packages/web-app/e2e/`.
   - It flags every string literal that queries a series, and every rate-style PromQL function.
   - A series the catalog types as a config gauge passes as it stands.
   - Any other flagged series needs an entry in
     `scripts/guards/simple/env-test-metric-reads.yaml`: file, series, `kind: presence | catalog`
     and a reason. There is no kind for a value read, and an entry that no longer covers anything
     fails the guard.
   - The log rule has no guard; it is enforced by the README rule and review.
6. **What was given up**, accepted:
   - real-QUIC coverage of MH attribution, keyframe and recovery behaviour (37 and 39 deleted;
     mh-service integration tests cover the logic);
   - live fire probes for three MH alerts, replaced by promtool rule unit tests;
   - three claims only the log checks had proved, recorded as uncovered at any tier when those
     checks were removed (`e5151d91`): GC never treats a restarted MH's load report as unknown,
     GC accepts a restarted MH exactly once, and the Kind allow-lists never briefly reject a
     registration.

### (c) One per-binary budget, and a bound on the suite

1. **Per-binary runner.** Phase 2 builds once with
   `cargo test -p env-tests --features all --no-run --message-format=json-render-diagnostics`,
   streaming the compiler output. The units are the test executables named in that artifact
   stream: lib first, then each test target in name order, then `doc`. Nothing is listed
   separately, so a target cannot be built but silently not run. A build that produces no
   executables is a FAIL.
2. **Executables run directly**, from the crate directory with `CARGO_MANIFEST_DIR` set, so the
   budget bills only the binary's own run, never cargo's build lock or a rebuild after a mid-run
   edit. Doctests have no prebuilt executable, so `doc` runs through `cargo test --doc` and its
   compile counts against its limit.
3. **One budget, no table.** `DEVLOOP_ENV_TEST_BINARY_BUDGET` (default 300 s) applies to every
   unit. A binary that outgrows it is split or sped up; the budget is not raised to fit one file.
   `40_resilience` (454–492 s) was split into `40_resilience`, `40_resilience_handler_loss` and
   `40_resilience_planned_transfer`.
4. **Suite bound.** `DEVLOOP_ENV_TEST_TIMEOUT` (default 2400 s) bounds the sum, build included.
   Each unit's limit is clamped to the time remaining, and units that never ran are named. Both
   values must be positive whole numbers, checked before any cluster work
   (`PRECONDITION_FAILURE env-test-budget-invalid`).
5. **What a trip does.**
   - A unit still running at its limit gets SIGTERM to its process group, then SIGKILL after
     10 s. The layer is FAIL with `REASON=env-test-budget-exceeded`, naming the binary.
   - Every other unit still runs: one red binary must not hide the others' results.
   - A binary that exits 124 or 137 before its limit has elapsed (killed by the OOM killer, say)
     is reported as an ordinary failure with its exit code, not as an overrun.
   - A killed binary's run-owned MHs are not cleaned up. The next pool leg (`MhPool::run_leg`)
     refuses to start with `PRECONDITION (mh-run-leak)`, naming the reclaim command, because the
     run's shared owner token would otherwise let the pool's baseline check accept the leftover
     MH. A later binary that drives no pool leg runs alongside the leftover MH.
6. **Visibility.** Each unit prints a `LAYER=7 STEP=env-test:<name> DURATION=` line, and the
   build prints its own. Re-measure from these lines.
7. **The browser suite** keeps its own budget, `DEVLOOP_BROWSER_E2E_TIMEOUT` (default 3000 s).

### Production defects found by the debate

Per-run orgs and test isolation were not designed around these. Both are fixed:

- **GC never ended meetings**, so `max_concurrent_meetings` was a lifetime cap for every org.
  Meetings now have a status lifecycle with three release paths: MC's `NotifyMeetingEnded`, a
  sweep ending meetings whose MC has been dead past a grace period, and a sweep cancelling
  never-started meetings past expiry. The mechanism is recorded in the ADR-0010 §3 amendment
  (`43fa59b6`); GC integration tests cover each path.
- **MC's meeting count only ever increased**, so every MC pod refused all assignments after
  `MC_MAX_MEETINGS` lifetime meetings. Live counts now use RAII slots, and the heartbeat reports
  them to GC (`21701510`).

## Implementation

Landed in #148 in this order; key commits:

- (c): `01cb6e68` per-binary budget and the `40_resilience` split; `974c1ad3` executables run
  directly, suite bound 2400 s; `3111ae80` a crash is not an overrun; `bd4709d2` streamed build
  output.
- (a): `16b993dc` owned users and the run-owned MH in 28; `ff984dee` bootstrap admin and
  per-test clients; `7e5a9d50`, `5a448a5b`, `3315c34c` bootstrap admin protection and lockout;
  `2042dbfc` ephemeral clients and the sweep; `3d572753`, `e2d22ce9` GC's selectable list;
  `dfd8189d` MH `GetMeetingRegistration`.
- (b): `1be4fdff`, `49b1560b`, `198698b0` the guard; `8eb3e6fe`, `a607c2fe`, `65b0ee75`,
  `7a1315d0` counter reads removed; `97144d0d` tests deleted; `e5151d91` log evidence removed;
  `ca842194` promtool tests for the MH alerts.
- Defects: `21701510` MC live count; `43fa59b6` GC meeting release.

**Not built.** These parts of the debate's (c) design have no implementation:

- A declared == built == executed check. Units come from the build's artifact stream, so a test
  target that cargo declares but does not build is not detected, and neither is a lib that
  stops producing doctests.
- A post-kill hygiene step that cleans up a killed binary's leftovers and stops the suite if the
  cluster is dirty. Only the `mh-run-leak` check at the next pool leg exists.
- A pin between the budgets and the CI `layer7` job's `timeout-minutes` (60 for both shards).
  The browser default of 3000 s plus setup already exceeds it, so GitHub can cancel the job
  before Layer 7 prints its own FAIL. Context item 3 is still live for the browser shard.

## Departures from the debate

- **Org provisioning.** The debate chose an AC org API (`admin:orgs`, a Kind-only provisioner
  client) to replace the SQL stopgap, and no pre-seeded orgs. Neither was built: per-run orgs
  still come from the SQL write, and `deploy.sh` still seeds `demo` and `devtest`.
- **Service credentials.** The debate accepted the shared `test-client` while binaries run
  serially. The implementation removed it instead, adding the bootstrap admin and per-test
  ephemeral clients (§(a).3).
- **Evidence enforcement.** The debate chose a semantic-guard check permitting counter rises
  over a test's own baseline (A1), unscoped Loki checks keyed on owned ids (A4) and single-read
  headroom preconditions on shared gauges (A5). User rulings on 2026-11-28 replaced it with the
  stricter rule in §(b): no shared metric value at all, no logs, and deletion of tests already
  covered at a lower tier. Because the stricter rule can be checked lexically, a static guard
  enforces it, and the semantic check was not built.
- **Budgets.** The debate chose a per-binary ceiling of about twice the largest binary, a suite
  backstop derived from a measured envelope, a re-sized browser default, a utilization WARN, an
  OVERRIDE line and CI pins. The implementation uses one fixed 300 s budget, splitting the one
  binary over it, and a fixed 2400 s suite bound with about 40% headroom over the ~1430 s
  measured on 2026-11-28 (the suite measured ~845 s after the deletions). The browser default
  stays at 3000 s. The utilization WARN and OVERRIDE line were not built; the other gaps are
  listed under Not built.
- **GC meeting release.** The debate set the requirement and left the mechanism to a
  global-controller devloop. That devloop recorded it as an ADR-0010 §3 amendment rather than
  here. Its env-tests were dropped under the no-logs rule; GC integration tests prove each path.

## Consequences

### Positive

- A hang costs one binary's result, not every later binary's, and names itself.
- A test's pass or fail no longer depends on any other test's traffic: no shared counter, state
  gauge or log line is evidence, and the guard enforces the metric half in Layer 3.
- No service credential is shared between tests, so one test's deliberate wrong secrets cannot
  lock another out.
- GC and MH gained read-only APIs that answer the questions tests had answered from fleet
  metrics, and operators can use them too.
- Two production capacity defects that test isolation had been hiding are fixed.

### Negative

- Coverage was given up deliberately (§(b).6). Some behaviour is now proved only below Layer 7,
  and three claims at no tier.
- AC has a bootstrap admin principal in Kind. It is guarded against revocation, rotation through
  the API and re-scoping, but it is one more high-privilege credential.
- The ephemeral sweep is not scoped per caller, so concurrent Layer 7 runs on one cluster
  revoke each other's clients. Filed in `docs/TODO.md`; until it is fixed, one Layer 7 run per
  cluster at a time.
- AC's token lockout is keyed on the client id alone (filed in `docs/TODO.md`).
- A killed binary's leftovers are detected, not cleaned up, and the browser shard's CI timeout
  can pre-empt Layer 7's FAIL (§Implementation, Not built).

### Neutral

- Layer 7 keeps its cluster-admin kubeconfig. The env-tests themselves run `kubectl`.
- `STORY_TASK_TIMEOUT` stays at 14400 s. Nothing checks it against Layer 7's worst case.

## Participants

- **test** (93): owned-id rule; the semantic check over a README-only rule, after showing the written rule had already failed once; owns the coverage assertion and hygiene entrypoint; found the GC lifetime-cap leak.
- **infrastructure** (93): proposed the per-binary runner (scarce Layer 7 attempts, backed by the recorded 2026-11-12 hang); found the CI job-timeout coupling; independently found the MC lifetime counter; four conditions on the org API caller.
- **auth-controller** (93): org API shape; corrected the "credential API first" sequencing and the seeded cap.
- **security** (94): conditions on the org API, override visibility and stopping on a dirty cluster; corrected the kubeconfig claim; co-signs both production defects.
- **observability** (95): the A1–A5 / B1–B2 line; found the live instance in test 44; recorded the static-guard escalation design.
- **operations** (93): rejected a per-binary budget table in favour of derived budgets and visibility; the story-runner arithmetic; filed the MC lifetime counter.

User rulings during the debate: keep per-run orgs (over deleting them after the GC fix); state the GC release requirement here and leave its mechanism to a global-controller devloop. User rulings during implementation (2026-11-28): an env-test never reads a counter or a log; an env-test covered at a lower tier is deleted, not converted.

## Debate Reference

See: `docs/debates/2026-11-17-env-test-isolation-runtime-budgets/debate.md`
