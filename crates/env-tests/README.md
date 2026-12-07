# Environment Integration Tests

Environment-level integration tests for the Dark Tower local development environment. These tests validate that Kubernetes deployments, observability stack, and service flows work correctly against actual deployment artifacts.

## Prerequisites

Before running these tests, ensure:

1. **Kind cluster running**: Execute `./infra/kind/scripts/setup.sh` from the repository root
2. **Port-forwards active**: The setup script starts port-forwards for:
   - AC Service: `localhost:8082`
   - Prometheus: `localhost:9090`
   - Grafana: `localhost:3000`
   - Loki: `localhost:3100` (read by ONE test, the log-pipeline test in `30_observability.rs`, which fails without it; nothing else reads a log)
3. **kubectl in PATH**: Required for NetworkPolicy diagnostics, secret exposure validation, and reading the deployed ConfigMaps
4. **MH discovery and gRPC forwards (MH suites 26, 28, 29, 35, 38)**: the tests find every live MH pod by label (`app=mh-service`, `fixtures/kube.rs::live_mh_pods`) and start their OWN per-test `kubectl port-forward --address 127.0.0.1 pod/<pod> :50053` (local port 0, `fixtures/mh_grpc.rs::handlers`), stopped when the test's handlers drop. Nothing to export: they need only kubectl access to the `dark-tower` namespace. Every MH pod must be Ready and none Terminating (bounded wait, then a loud `PRECONDITION (mh-pods-unserving)`).

## Test Categories

Tests are organized by features to allow flexible execution:

| Feature | Tests | Duration | Purpose |
|---------|-------|----------|---------|
| `smoke` | Cluster health, auth smoke, secret exposure | 30s | Fast validation that cluster is working |
| `flows` | Auth flows, cross-replica, JWKS validation | 2-3min | Core service functionality |
| `observability` | Metrics scraping, log aggregation | 2-3min | Observability stack validation (the log-pipeline test needs Loki) |
| `resilience` | Pod restarts, chaos scenarios | 5min+ | Pre-deploy resilience testing |
| `all` | All test categories | 8-10min | Complete validation suite |

## Usage

### From Repository Root

```bash
# Run 0 env-tests (no default features)
cargo test

# Smoke tests only (30s)
cargo test -p env-tests --features smoke

# Smoke + service flows (3min)
cargo test -p env-tests --features smoke,flows

# With observability stack (4min; the log-pipeline test needs Loki)
cargo test -p env-tests --features smoke,flows,observability

# Pre-deploy validation - full suite (8-10min)
cargo test -p env-tests --features all
```

### Pre-Deployment Validation

Before deploying to production, run the full test suite:

```bash
./infra/kind/scripts/setup.sh
cargo test -p env-tests --features all
```

## Test Structure

```
crates/env-tests/
├── src/
│   ├── cluster.rs          # ClusterConnection, health checks
│   ├── eventual.rs         # Retry helpers for eventual consistency
│   ├── fixtures/
│   │   ├── auth_client.rs  # Token issuance, JWKS operations
│   │   ├── client_probe.rs # A marked client gauge point posted through GC's telemetry proxy and read back by its marker (tests 31, 32)
│   │   ├── gc_fleet.rs     # live GC replica set, GC config-key mirrors (drift-tested)
│   │   ├── mh_pool.rs      # THE MH pool fixture (T-1): MhPool/MhSlot/FreezeGuard over `mh.sh` (up, drain, signal KILL/STOP/CONT, baseline, owner teardown)
│   │   ├── mh_address.rs   # R-28 address invariant: pure structural verdict + `assert_addresses_unique()` live gather + THE dial proof (`assert_each_address_reaches_its_own_handler`, shared with R-27 and every pool leg)
│   │   ├── owned_placement.rs # Bounded, derived search placing a meeting on a run-owned MH (`owned-mh-not-placed`)
│   │   ├── loki.rs         # Minimal Loki `query_range` client for the ONE log-pipeline test (30); no test uses a log line as evidence
│   │   ├── meeting_end.rs  # End your OWN meeting, proved per meeting id by asking every serving MH (`EndProbe`: held before the leave, by none after)
│   │   └── metrics.rs      # Prometheus queries
│   ├── canary.rs           # NetworkPolicy test pods (image = mh.sh MH_DEBUG_IMAGE)
│   └── resilience_hygiene.rs # Layer-4 checks: every test in a pool-mutating binary is #[serial]; no MH pod-delete/force path
└── tests/
    ├── 00_cluster_health.rs   # P0 smoke tests
    ├── 10_auth_smoke.rs       # P0 auth smoke tests
    ├── 20_auth_flows.rs       # P1 auth flow tests
    ├── 25_auth_security.rs    # P1 security tests
    ├── 30_observability.rs    # P1 observability tests
    ├── 40_resilience.rs       # Resilience: NetworkPolicy canaries + MH pool/injector smoke legs (EVERY test #[serial])
    ├── 40_resilience_handler_loss.rs # Resilience: crash-with-replacement, zombie and stranded-pair legs (EVERY test #[serial])
    ├── 40_resilience_planned_transfer.rs # Resilience: planned transfer with and without a target (EVERY test #[serial])
    ├── 41_gate_zero_nodeport_policy.rs # Gate zero: MH policy on the UDP NodePort DNAT path (own binary)
    ├── 42_mh_address_invariant.rs # R-28: every live MH pod advertises its own unique slot address and answers there as its own handler (needs DT_MH_SH)
    ├── 43_mh_slot_publish_udp.rs  # R-27: host-published UDP reaches each serving slot's own MH (own dial token admitted, a peer's refused)
    ├── 44_gc_mh_registration.rs   # R-25: GC accepts a run-owned MH on a real slot: it goes Ready and GC places meetings on it at its slot address (the dial proof; own binary, #[serial], needs DT_MH_SH)
    └── 90_runbook.rs          # P2 runbook validation (stubs)
```

## MH pool environment (Layer 7 exports; no defaults)

The MH pool fixture (`src/fixtures/mh_pool.rs`) and the browser twin
(`packages/web-app/e2e/mhPool.ts`) read these. `scripts/layer7.sh` exports all
three (Phase 1h and the per-run org provisioning); outside Layer 7, set them
yourself. None has a fallback: unset is a loud PRECONDITION naming layer7.sh.

| Variable | Meaning | Unset |
|----------|---------|-------|
| `DT_MH_SH` | ABSOLUTE path of `infra/kind/scripts/mh.sh` in this tree | `PRECONDITION (mh-sh-unset)`; relative or missing also refused |
| `DT_CLUSTER_NAME` | the devloop cluster; mh.sh targets `kind-<name>` (never the current context), and every printed reclaim/resume command carries it | `PRECONDITION (cluster-unset)`: mh.sh's own default could be another cluster |
| `ENV_TEST_ORG_SUBDOMAIN` (`E2E_ORG_SUBDOMAIN` in the browser) | the per-run org subdomain, which is ALSO the MH owner token (`dark-tower.io/mh-owner`) for every MH a run creates | `PRECONDITION (run-owner)` |

Isolation: new destructive legs go in a `tests/40_resilience*.rs` binary
(through `MhPool::run_leg`) — whichever keeps every binary under the Layer-7
per-binary budget (`DEVLOOP_ENV_TEST_BINARY_BUDGET`, `scripts/layer7.sh`); add a
fourth and list it in `resilience_hygiene::RESILIENCE_BINARIES` rather than
grow one past it. Every test in ANY pool-mutating binary (40, and e.g. 44,
which `up`s an MH) carries a bare `#[serial]`; `resilience_hygiene` checks this
at Layer 4, deriving the pool-mutating API from mh_pool.rs.
Concurrent runs on one cluster fail with `foreign-mh-activity`. A leaked run's
MHs are reclaimed with `DT_CLUSTER_NAME=<c> $DT_MH_SH drain --all --owner <run>`.
No leg waits on or asserts on the value of a Prometheus counter or state gauge
(pinned to a pod or not); see the evidence rule, the metric-value rule and the
meeting-end rule below.

**"Has GC's view of the MH fleet settled" is asked of GC, about the caller's
own MHs only.** `GET /api/v1/media-handlers/selectable` (service token with
`service.write.gc`; `GcClient::selectable_media_handlers`) lists every handler
placement could select at that moment, evaluated against the shared registry,
so one answer from any replica is authoritative. The pool fixture builds two
waits on it (`fixtures/gc_fleet.rs`), each bounded by GC's staleness bound B
read from the live GC ConfigMap (a failure-only ceiling):

- after `up`, `MhPool::up_selectable` waits until THAT MH's address is listed
  (`owned-mh-not-selectable`): `mh.sh up` returns at Ready, but placement cannot
  select the MH before its first load report;
- after the owner teardown, `MhPool::teardown_and_settle` waits until none of
  the addresses THAT pool removed is listed (`removed-mh-still-selectable`).
  "Removed" is every slot the run owned just before the teardown (an MH whose
  `up` failed and was left in place included), every address a successful `up`
  reported and any baseline MH the leg drained, minus an address a live MH
  holds again. Every fault of the settle itself is collected as an error
  beside the leg's own failure, never a panic that replaces it.

The same wait (`gc_fleet::wait_owned_mh_selectable`) runs wherever a leg needs
meetings placed on an MH it disturbed: after an injected KILL or a
freeze/resume before the R-28 dial proof, and on a restored baseline MH. No
leg waits on Prometheus `up` for an MH: the injector's `kill` / `resume`
return on mh.sh's own verdict.

Before a leg, `MhPool::run_leg` also refuses to start when a slot is still
owned by this run (`PRECONDITION (mh-run-leak)`, with the reclaim command):
every binary of one Layer-7 run shares the run's owner token, so an MH left by
a binary that was killed before its teardown would otherwise be inherited
silently.

Neither asks anything about the rest of the list (no "as many selectable as
serving slots", no "every listed address is a serving slot"): other tests add
and remove their own MHs. No test reads `gc_mh_available` or a recompute
counter to answer this. `03_gc_deployment_config.rs` asks the same API whether
every serving MH slot's address is selectable (the baseline is everyone's, and
the suites do not run concurrently), with the same wait and the same bound.

## Service Credentials

No service client is seeded for tests. A test that needs a service token creates its own
client with `AuthClient::create_owned_client(service_type, scopes)`
(`src/fixtures/auth_client.rs`), which calls AC's admin API (`POST` then `PUT`
`/api/v1/admin/clients`) with a token for AC's **bootstrap admin** credential. The client
is always created `"ephemeral": true` and is revoked by the sweep that starts the next
Layer 7 run (see the ownership rule below), not by the test:

| Variable | Meaning | Unset |
|----------|---------|-------|
| `ENV_TEST_ADMIN_CLIENT_ID` (`E2E_ADMIN_CLIENT_ID` in the browser) | client id of AC's bootstrap admin credential | `PRECONDITION (bootstrap-admin-env-missing)` |
| `ENV_TEST_ADMIN_CLIENT_SECRET` (`E2E_ADMIN_CLIENT_SECRET` in the browser) | its secret; random per cluster, never printed | `PRECONDITION (bootstrap-admin-env-missing)` |

`scripts/layer7.sh` Phase 1h reads both from the cluster's `ac-bootstrap-admin` Secret and
exports them (a missing Secret is `PRECONDITION_FAILURE bootstrap-admin-secret-missing`,
before either suite runs). Outside Layer 7, export them yourself from that Secret. Neither
has a default.

- `service_type` is the service the test stands in for; there is no default type, because
  every type's default scope set is a real privilege.
- `scopes` is exactly what the test needs, a subset of that type's defaults (AC only lets
  an admin narrow): `&[]` when any valid service token will do, one scope when the test
  asserts on the token's scopes.
- Assertions on a service token compare against the client the test created: `sub` is its
  `client_id`, `scope` is its registered scopes.

`29_mh_meeting_teardown` instead uses the deployed **`meeting-controller`** service client — obtaining a token the way MC does (ADR-0041): a Kubernetes service account token for `mc-0`'s ServiceAccount and token audience, both read from the live Deployment, exchanged at AC — narrowed to `service.write.mh`, to call MH's `MediaHandlerService` directly: MC does not call `EndMeeting` yet, and a mismatched `mc_id` cannot be produced through MC at all. That is the one exception to "a test creates its own client"; the suite's own dependency policy (no service crate, only wire-contract crates) is unchanged — the MH client comes from `proto-gen`, and the suite links no service crate. The test registers only uuid-named meetings of its own and releases them on every exit path.

## Observability Stack

- **Prometheus**: Required (lightweight ~200MB, essential for health monitoring)
- **Loki**: Required by ONE test, `30_observability.rs::test_all_services_have_logs_in_loki`, whose SUBJECT is the log pipeline itself (~600MB with Promtail)
  - It calls `loki::require_loki` first and FAILS with `PRECONDITION-loki-unavailable` when Loki is down; it never skips
  - No other env-test (and no browser spec) reads Loki: a log line is never used as evidence about a test's own meeting or handler
  - CI runs with `--features all` to ensure full validation

## Design

For the full architecture and design decisions, see:

- **ADR-0014**: [docs/decisions/adr-0014-environment-integration-tests.md](../../docs/decisions/adr-0014-environment-integration-tests.md)
- **Design Debate**: [docs/debates/2025-12-16-environment-integration-tests.md](../../docs/debates/2025-12-16-environment-integration-tests.md)

### Ownership rule: a test uses resources it owns and can uniquely identify

Every resource a test acts on or asserts about is one that test created (or the
run created for it) and can name. What may be SHARED is short and read-only:

| Shared, by design | Why it is safe |
|---|---|
| The per-run organization (`ENV_TEST_ORG_SUBDOMAIN`) | Created by Layer 7 for this run only; tests add their own users and meetings to it. |
| Deployed configuration (ConfigMaps, config-published gauges, alert rules) | Read-only. |
| The baseline service pods | Reached through public APIs as any client would; never driven to a limit, never mutated. |

Everything else is owned:

- **Users**: `AuthClient::register_owned_user` — one per test, never a
  process-wide `static`. A shared user couples tests through every per-user
  budget (GC's per-`sub` rate limit) and every per-user record.
  A fixture that creates SEVERAL meetings (a placement search, the address
  dial proof) registers its users ONCE and creates each meeting with them
  (`participant::RegisteredUsers`): AC limits registrations per source IP.
- **Meetings**: created by the test (`GcClient::create_meeting`, `Invited`,
  `place_on_owned`); a test ends its own meeting when a later test could
  observe it (meeting-end rule below).
- **MH capacity and MH faults**: a test that saturates, kills, freezes or drains
  an MH does it to a RUN-OWNED MH (`MhPool`, owner = the run token), inside a
  `#[serial]` leg, and tears it down.
- **Evidence**: per-entity (evidence rule below).

- **Service clients**: created by the test through AC's admin API
  (`AuthClient::create_owned_client(service_type, scopes)`), as the service the
  test stands in for and holding exactly the scopes it needs (`&[]` when any
  valid service token will do). No client is seeded and none is shared: AC
  locks a credential after repeated failed attempts, so a shared one lets one
  test's deliberate wrong secrets lock out the rest. Every client is created
  **ephemeral** (`"ephemeral": true`, AC's marker for a client made for a
  bounded job) and a test does not revoke its own: the NEXT Layer 7 run starts
  by asking AC to revoke every ephemeral client
  (`POST /api/v1/admin/clients/revoke-ephemeral`, `scripts/layer7.sh`), so a
  run's clients stay active — with the secret gone with the process — until
  then, and at most one run's worth accumulates. The sweep cannot reach a
  deployed service's credential or the bootstrap admin. The ONE cached client is the fixture's own
  fleet reader (`gc_fleet.rs` `FLEET_READER`, a `media-handler` client holding
  only `service.write.gc`, one per test process): it reads GC's selectable
  list for the pool waits, is never handed to a test and is never used with a
  wrong secret.

### Evidence rule: public APIs, per-entity evidence

Suites run in parallel against shared pods, so:

- **Drive the public APIs** (GC/MC signalling, WebTransport clients, the browser). Call an internal API directly only to *observe* an effect the public surface cannot show, or to reach a case no public path can (for example an `EndMeeting` from the wrong owner).
- **Assert per-entity evidence** a concurrent suite cannot disturb: an RPC reply about your own meeting, a close code or frames on your own connection, the handler sets and stream assignments your own participant received, and a generation or registration read on your own meeting id (`mh_grpc::holding`).
- **Never wait on or assert on the value of a Prometheus counter or state gauge.** A counter is process-wide: it rises for any suite's traffic, so it is not evidence about your meeting or your handler. Pinning it to one pod does not change that, not even a run-owned MH pod (GC may place another meeting on it). A state gauge is the same issue: the value of a shared gauge (`mh_media_egress_edges`, `mh_media_registered_meetings`, `gc_mh_available`, `mc_meetings_active`, Prometheus's own `up`, ...) is moved by every other test's meetings, handlers and faults. What a metric read may be: the value of a config-published gauge (a limit, ceiling, deadline or threshold the process set once from its own configuration) and a presence or label-shape check of any series. That an event is COUNTED, under which labels, belongs in the owning service's in-process tests, where nothing else runs; cite that test where an env-test stops short of the claim. An env-test whose behaviour an in-process test already proves, and which could only add a counter read, is deleted rather than converted (2026-11-28: 36, 37, 39, three fns of 26, 31's span test and 30's collector span-counter test; each file's header, or the suite that absorbed it, names the covering test). Enforced by a guard: see the metric-value rule below.
- **Never use a log line as evidence.** An env-test asserts only what its OWN clients and probes observe: wire replies, close codes, frames, the handler sets and stream assignments a participant received, API probes. A service's reasons, triggers, outcomes and "exactly once / never" counts are not observable there (a log read is only as good as its ingestion bound, and nothing a client sees bounds it): narrow the env-test's claim to what the client observes and cite the service-level test that asserts the rest; where nothing client-observable is left and a service-level test covers it, delete the env-test (2026-11-28: 26's MH-disconnect notification test; the log halves of 40's legs, 44 and 47 — each file's header names the covering tests and what is uncovered). The ONE Loki reader is `30_observability.rs::test_all_services_have_logs_in_loki`, whose subject is the log pipeline itself.
- **Do not depend on shared capacity you do not need**: register a zero-edge policy when edges are irrelevant to what the test proves.

`tests/29_mh_meeting_teardown.rs` is the worked example.

### Metric-value rule: no shared metric value in a Layer-7 test

A test in this crate or in `packages/web-app/e2e/` must not **wait on** or **assert the value of** a shared Prometheus series:

- a **counter** (`*_total`, or a histogram's `_bucket` / `_sum` / `_count`), or
- a **state gauge**: any gauge whose value follows what the cluster is doing (occupancy, registered meetings, active meetings or connections, healthy handlers, a computed ratio, `up`).

Both are global and moved by every concurrently running test, so such a test passes or fails on another test's traffic. Querying a state gauge is the same issue as querying a counter. Assert what your own clients and probes observe (the evidence rule above): GC's selectable-handlers API for "can placement select this MH", MH's `GetMeetingRegistration` (`mh_grpc::holding`) for "is my meeting held", your own connections for everything they can see. That an event is counted, or that a gauge tracks a state, belongs in the owning service's in-process tests.

What a series may still be used for:

- **A config gauge, read as a VALUE.** A config gauge is a process publishing its own deployed setting, set once at startup and constant for the process lifetime (`gc_mh_staleness_threshold_seconds`, `mc_media_handler_heartbeat_deadline_seconds`, every `*_limit`). No traffic moves it, so it is compared with the deployed ConfigMap (tests 01–03) or used as the bound of a wait. **The metric catalog is the single source of truth for which gauges these are**: a series whose `- **Type**:` line in `docs/observability/metrics/*.md` starts with `Gauge (config` (written `Gauge (config; set once at startup)`). The guard derives the set from the catalog, so a config gauge needs no allow-list entry and may be read in any test. To read a new one, type it that way in the catalog — after checking in the service source that it is set from configuration at startup only, never from traffic or a tick.
- **`presence`** (allow-list kind): the series exists, with its labels. Its value is never compared or waited on (`tests/29_mh_meeting_teardown.rs`, the anchors in 30 and 32). The live pod set a presence check runs over comes from the API server (`kube::settled_serving_pods`, `kube::live_mh_pods`), not from `up`.
- **`catalog`** (allow-list kind): a whole file of metric names and label shapes that never queries — metric hygiene, alert-rule selectors resolving, the names of series a test posts itself (`fixtures/metric_hygiene.rs`, `fixtures/alert_rules_loaded.rs`).

The `env-test-metric-reads` guard (`scripts/guards/simple/env-test-metric-reads.sh`, logic in `crates/dt-guard/src/env_test_metric_reads.rs`) enforces it in Layer 3. It flags every string literal that queries a series: one that starts with a series name, is a catalogued metric name on its own, or applies a PromQL aggregation or function to a series, and every `rate(` / `irate(` / `increase(` / `delta(` / `resets(` / `changes(` in a literal. A series is a counter by its shape, or any name under the project prefixes (`ac_`, `gc_`, `mc_`, `mh_`, `dt_client_`), or `up`. A series named mid-sentence in a failure message is an operator hint and is not flagged, and neither is an ordinary identifier that shares a prefix (`mc_id`). A flagged series the catalog types as a config gauge is allowed as it stands. Every other one must have an entry in `scripts/guards/simple/env-test-metric-reads.yaml` (`file`, `series`, `kind: presence | catalog`, and a `reason`); an entry that no longer covers anything fails the guard, and there is no kind for a value read (`kind: config` is refused, pointing at the catalog). If the guard flags your test and the use is neither presence nor catalog, and the series is not a config gauge, change the test rather than the list.

### Meeting-end rule: prove your own meeting ended

A suite that releases MH state behind MC's back (the injection suites 26 S4/churn and 38 — `injection::release_and_end_meeting`), or a meeting `40_resilience`'s legs depend on (each leg and its placement misses), MUST end its meeting through `fixtures/meeting_end.rs` before it returns: every participant leaves gracefully (`mc_session::leave` / `Participant::leave`, never a bare `drop`, which at runtime teardown never sends the close), then THAT meeting is proved ended by asking the handlers: MH's read-only `GetMeetingRegistration` (`mh_grpc::holding`), asked of every serving MH pod (`meeting_end::EndProbe`). Never wait on a fleet counter such as `mc_meetings_active`, and never read a log line. Other meeting-creating suites are outside the rule: they never release a meeting on MH behind MC, so MC's handlers keep heartbeating it and MC ends it after its disconnect grace (the operator's "ends when the last participant leaves" rule working, not a leak). The proof's tokens, in the order they fire:

| Token | Meaning |
|-------|---------|
| `meeting-not-held-before-leave` | The positive control, taken while the participants are still joined: a participant's handler set is non-empty, yet NO serving MH holds the meeting. "Held nowhere" after the leave would then prove nothing: the probe asks about the wrong meeting, or the test released the meeting on its handlers and left none holding it (an injection must leave its pod holding the meeting under MC's own id: `injection::release_and_end_meeting`). |
| `meeting-not-ended` | Every passed participant left gracefully, yet a serving MH still holds the meeting at MC's disconnect grace (a config echo; the failure ceiling). MC did not end the emptied meeting or did not release it (an MC product defect, see 195b7059: escalate) — unless a participant of the meeting was not passed to the end path and is still connected, or a session was dropped instead of left (MC then holds it for its idle timeout plus its grace). |

A fixture that creates meetings on a path the legs run through (the address dial proof, `mh_address::assert_each_address_reaches_its_own_handler`) ends its meeting on EVERY exit, a failed proof included: its failures are values, the meeting is left (and proved ended) first, and only then is the proof's own failure raised, unchanged, with a failed end appended (`EndProbe::try_leave_and_await_ended`, `mh_address::after_meeting_end`).

The probe is read-only: `GetMeetingRegistration` answers from MH's registration record and changes nothing — no registration is released or rebound, no teardown is counted and nothing is logged as a refusal. It is counted only as a received request (`mh_grpc_requests_total{method="get_meeting_registration"}`), which nothing in either suite reads. A handler that cannot answer returns an error status, which fails the proof instead of reading as "not held".

What the proof does NOT claim, and where it is asserted instead: why the meeting ended (`cause=empty`, `reason=last_participant_left`), that it ended exactly once, that MC's release was complete (`failed 0`, no quiesce timeout), and that no participant was removed by grace expiry — `crates/mc-service/tests/meeting_teardown_integration.rs` (`the_last_leave_releases_every_handler_once_after_its_pushes_stopped`, `a_clean_last_leave_still_ends_immediately_as_a_leave`) and `crates/mc-service/tests/disconnect_latency_integration.rs`.

### Media fixtures (ADR-0036; story 3)

Keyless, black-box clients for the media path. They build and parse frames only through the production `media-protocol` codec, hold no key material, and log nothing: GoP counters, stream and slot ids, key-id senders and lengths are returned values only (R-30).

- **Audio** — `src/fixtures/media.rs`. One frame-v3 datagram per frame, marker-only payload, uplink relay `stream_id` = `AUDIO_SEND_ID` (0). `gop_counter` equals `stream_sequence`, because every audio frame starts a group. The send-until-received loop draws its sequences from one process-wide, strictly increasing `next_audio_sequence()`, which is capped below `AUDIO_SEQUENCE_CEILING`, the lowest hand-rolled phase floor in tests 26 and 35. So a sender's counter never regresses across phases.
- **Video** — `src/fixtures/video/` (module docs carry the full contract). The video tests depend on MH-A1 (task 8) and MH-A2 (task 9).
  - **`VideoPublisher`** sends one uni stream per group of pictures, written through `encode_frame`.
    - **Group start, `GroupStartSource`**: one knob, default `None` (a group starts only at stream start).
      - `Periodic(interval)` starts a group on tokio time. **It is fixture-only and never a production keyframe interval**: ADR-0036 as amended has none, and keyframes are on demand only.
      - There is no request-driven source. The fixture half that answered MH's `keyframe_request` and wrote `recovery_request`s was removed with its only consumer (env-test 39, 2026-11-28); that behaviour is proven in-process in `crates/mh-service/tests/media_keyframe_integration.rs`.
    - **Independent knobs**: the uplink label (default: the directed send id `VIDEO_SEND_ID` = 1; override to relabel or to use an undeclared id) and the transport (uni-stream-per-group or one ≤MTU datagram per frame).
    - **Modes**: `KeepSendingWhileMuted` is the R-16 patched client.
    - **Group end**: a FIN by default. `GroupEnd::ReadProof` (fixture-only) ends each group with one frame of a different label and waits for MH's STOP_SENDING: MH reads a stream in order and stops it at a label change, so the stop is the publisher's own per-stream evidence that MH READ the whole group (a FIN's acknowledgement is only transport receipt). `38_mh_video_forwarding.rs` phase (c) uses it to lift a mute only after the muted groups were read under it; `groups_read_by_peer()` lists the proven groups.
    - Every group start goes into one ordered event log.
    - A compliant publisher finishes its group stream on withdrawal and starts a NEW group (`Resume`, next counter) when re-directed. MH's STOP_SENDING on a stream (a stream-path attribution drop) is an observable `StoppedByPeer` outcome, never a fixture panic.
  - **`VideoSubscriber`** reads every incoming uni stream with the chunk-fed `HeaderReader`, enforcing the maximum payload before any allocation. Per frame it reports the key-id sender, relay slot id, hop sequence, `gop_counter` and whether the frame is independently decodable. Per stream it reports first-frame-is-a-group-start, slot change within the stream, and finish / reset / partial. `next()` reports `Quiet` only while the connection is live, so an absence assertion cannot pass on a dead subscriber.
  - MH's expected outcome table (`unmatched_stream`, `transport_mismatch`, `server_muted`, PAUSED forwarding) is pinned in `src/fixtures/video/mod.rs` as what the consuming env-tests assert. The fixtures' own hermetic tests assert no MH behaviour.

### Per-file edge-sum header rule

Every env-test file states in its header the sum, over its **concurrently running** test fns, of **P × (N+M)**: participants, times the audio plus video receive slots each declares. `cargo test` runs one file's test fns in parallel and the files one after another, so that per-file sum is the load the Kind cluster carries at once.

EVERY file under `tests/` carries exactly one such line — `0` when it opens no media edges — so a new file cannot slip past the rule. The S9 exhaustion test is the one exception: it sizes its meeting from the live ceiling and deliberately exceeds it, so it carries the fixed exempt token instead of a number. The Kind egress window is sized against the PLANNED per-file cap `MAX_PER_FILE_EDGE_SUM` (`src/fixtures/egress_admission.rs`, beside the window's other constants). Each file's ACTUAL sum is the `Edge-sum` line in its own header, the one home for that number. The hermetic check `every_env_test_file_records_an_edge_sum_within_the_cap` (Layer 4) fails a missing, malformed or duplicate line, any sum above the cap, and any count of exemptions other than one. A change that pushes a file past the cap must, in the same change, either serialise that file's fns or raise the cap, which moves the window's lower side, so re-check the Kind budget.

## Future Work

- Resilience tests: pod restart recovery, network partition, DB connection loss (see TODO.md)
- Runbook validation tests: key rotation, graceful drain, scale-up procedures (see TODO.md)
- In-cluster test Job for CI (eliminate port-forward dependency)
