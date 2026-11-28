# Environment Integration Tests

Environment-level integration tests for the Dark Tower local development environment. These tests validate that Kubernetes deployments, observability stack, and service flows work correctly against actual deployment artifacts.

## Prerequisites

Before running these tests, ensure:

1. **Kind cluster running**: Execute `./infra/kind/scripts/setup.sh` from the repository root
2. **Port-forwards active**: The setup script starts port-forwards for:
   - AC Service: `localhost:8082`
   - Prometheus: `localhost:9090`
   - Grafana: `localhost:3000`
   - Loki (optional): `localhost:3100`
3. **kubectl in PATH**: Required for NetworkPolicy diagnostics, secret exposure validation, and reading the deployed ConfigMaps
4. **MH discovery and gRPC forwards (MH suites 26, 28, 29, 35, 38)**: the tests find every live MH pod by label (`app=mh-service`, `fixtures/kube.rs::live_mh_pods`) and start their OWN per-test `kubectl port-forward --address 127.0.0.1 pod/<pod> :50053` (local port 0, `fixtures/mh_grpc.rs::handlers`), stopped when the test's handlers drop. Nothing to export: they need only kubectl access to the `dark-tower` namespace. Every MH pod must be Ready and none Terminating (bounded wait, then a loud `PRECONDITION (mh-pods-unserving)`).

## Test Categories

Tests are organized by features to allow flexible execution:

| Feature | Tests | Duration | Purpose |
|---------|-------|----------|---------|
| `smoke` | Cluster health, auth smoke, secret exposure | 30s | Fast validation that cluster is working |
| `flows` | Auth flows, cross-replica, JWKS validation | 2-3min | Core service functionality |
| `observability` | Metrics scraping, log aggregation | 2-3min | Observability stack validation (Loki optional) |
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

# With observability stack (4min, Loki optional)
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
│   │   ├── gc_fleet.rs     # live GC replica set, GC config-key mirrors (drift-tested)
│   │   ├── mh_pool.rs      # THE MH pool fixture (T-1): MhPool/MhSlot/FreezeGuard over `mh.sh` (up, drain, signal KILL/STOP/CONT, baseline, owner teardown)
│   │   ├── mh_address.rs   # R-28 address invariant: pure verdict + `assert_addresses_unique()` live gather
│   │   ├── owned_placement.rs # Bounded, derived search placing a meeting on a run-owned MH (`owned-mh-not-placed`)
│   │   ├── loki.rs         # THE Loki client + meeting-scoped log evidence (`MeetingScope`, one home per matched MC/GC log line)
│   │   ├── meeting_end.rs  # End your OWN meeting, proved per meeting id (graceful leave, clean-close/end/release lines)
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
    ├── 41_gate_zero_hostport_policy.rs # Gate zero: MH policy on the UDP hostPort DNAT path (own binary)
    ├── 42_mh_address_invariant.rs # R-28: every live MH pod advertises its own unique slot address (needs DT_MH_SH)
    ├── 43_mh_slot_publish_udp.rs  # R-27: host-published UDP reaches each serving slot's own MH (own dial token admitted, a peer's refused)
    ├── 44_gc_mh_registration.rs   # R-25: GC accepts a run-owned MH on a real slot exactly once and never rejects it (GC's log lines for that handler id; own binary, #[serial], needs DT_MH_SH and Loki)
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
No leg waits on or asserts on a Prometheus counter (pinned to a pod or not);
see the evidence rule and the meeting-end rule below.

## Pre-Seeded Test Credentials

The kind cluster has these credentials seeded for testing:

- **Client ID**: `test-client`
- **Client Secret**: `test-client-secret-dev-999`
- **Scopes**: `test:all`

`29_mh_meeting_teardown` also uses the seeded **`meeting-controller`** service client — reading its id from the live `mc-0` Deployment and its secret from the live `mc-service-secrets` Secret, never a copy — narrowed to `service.write.mh`, to call MH's `MediaHandlerService` directly: MC does not call `EndMeeting` yet, and a mismatched `mc_id` cannot be produced through MC at all. That relaxes the suite's credential convention only; the suite's own dependency policy (no service crate, only wire-contract crates) is unchanged — the MH client comes from `proto-gen`, and the suite links no service crate. The test registers only uuid-named meetings of its own and releases them on every exit path.

## Observability Stack

- **Prometheus**: Required (lightweight ~200MB, essential for health monitoring)
- **Loki**: Required by every test whose evidence is log lines (~600MB with Promtail)
  - Such a test calls `loki::require_loki` first and FAILS with `PRECONDITION-loki-unavailable` when Loki is down; it never skips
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
- **Meetings**: created by the test (`GcClient::create_meeting`, `Invited`,
  `place_on_owned`); a test ends its own meeting when a later test could
  observe it (meeting-end rule below).
- **MH capacity and MH faults**: a test that saturates, kills, freezes or drains
  an MH does it to a RUN-OWNED MH (`MhPool`, owner = the run token), inside a
  `#[serial]` leg, and tears it down.
- **Evidence**: per-entity (evidence rule below).

Known exception, tracked in `docs/TODO.md` ("Env-Test Self-Sufficiency"): the
seeded `test-client` service credential (below) is shared by every test that
needs a service token, because nothing in the cluster can call AC's
client-creation API yet.

### Evidence rule: public APIs, per-entity evidence

Suites run in parallel against shared pods, so:

- **Drive the public APIs** (GC/MC signalling, WebTransport clients, the browser). Call an internal API directly only to *observe* an effect the public surface cannot show, or to reach a case no public path can (for example an `EndMeeting` from the wrong owner).
- **Assert per-entity evidence** a concurrent suite cannot disturb: an RPC reply about your own meeting, a close code or frames on your own connection, the handler sets and stream assignments your own participant received, a generation or ownership check on your own meeting id (`mh_grpc::holding`), and a service's own LOG LINES scoped to your own meeting id or to the handler id of your own run-owned MH (`fixtures/loki.rs`: `MeetingScope`, `HandlerScope`).
- **Never wait on or assert on a Prometheus counter.** A counter is process-wide: it rises for any suite's traffic, so it is not evidence about your meeting or your handler. Pinning it to one pod does not change that, not even a run-owned MH pod (GC may place another meeting on it). The same goes for the value of a shared pod-level gauge (`mh_media_egress_edges`, `mh_media_registered_meetings`, ...). What a metric read may be: a config-published gauge (a limit, ceiling, deadline or threshold) and a presence or label-shape check. That an event is COUNTED, under which labels, belongs in the owning service's in-process tests, where nothing else runs; cite that test where an env-test stops short of the claim. An env-test whose behaviour an in-process test already proves, and which could only add a counter read, is deleted rather than converted (2026-11-28: 36, 37, 39, three fns of 26, 31's span test and 30's collector span-counter test; each file's header, or the suite that absorbed it, names the covering test). ONE counter wait is left, pending a service change that replaces it: `fixtures/gc_fleet.rs`'s GC recompute-tick wait. Add no new one.
- **A log line is evidence only through `fixtures/loki.rs`**: every line a test matches is a `LogLine` const pinned to its emitter (message, target and the fields read) by a hermetic test, so a reword fails Layer 4. Ingestion lags: wait with the scope's bounded `await_entry`, never a sleep, and read an ABSENCE ("none", "exactly one") only after a later line of the same scenario has arrived (module doc).
- **Do not depend on shared capacity you do not need**: register a zero-edge policy when edges are irrelevant to what the test proves.

`tests/29_mh_meeting_teardown.rs` is the worked example.

### Meeting-end rule: prove your own meeting ended

A suite that releases MH state behind MC's back (the injection suites 26 S4/churn and 38 — `injection::release_and_end_meeting`), or a meeting `40_resilience`'s legs depend on (each leg and its placement misses), MUST end its meeting through `fixtures/meeting_end.rs` before it returns: every participant leaves gracefully (`mc_session::leave` / `Participant::leave`, never a bare `drop`, which at runtime teardown never sends the close), then THAT meeting is proved ended from MC's per-meeting Loki lines. Never wait on a fleet counter such as `mc_meetings_active`. Other meeting-creating suites are outside the rule: they never release a meeting on MH behind MC, so MC's handlers keep heartbeating it and MC ends it after its disconnect grace (the operator's "ends when the last participant leaves" rule working, not a leak). The proof's tokens, in the order they fire:

| Token | Meaning |
|-------|---------|
| `PRECONDITION-loki-unavailable` | Loki is down; checked at the START of the fn/leg (`loki::require_loki`). A failure, never a skip. |
| `loki-query-failed` | A Loki query failed (transport, non-2xx, bad shape); never read as "no line yet". |
| `clean-close-never-seen` | No "Clean transport close" line for a departed participant (named by label): a session was dropped, not left, or Loki is not ingesting mc-service. |
| `meeting-not-ended` | Every passed participant closed cleanly, yet MC logged no single `empty`/`last_participant_left` end for the meeting (or one BEFORE the last clean close): an MC product defect (see 195b7059), escalate — unless a participant of the meeting was not passed to the end path and is still connected. |
| `meeting-not-released` | The end was not followed by one complete "Meeting released on its media handlers" (`failed 0`, no quiesce timeout, `released == handlers`, `handlers >= 1` when a set was seen). |
| `meeting-ended-by-grace` | ANY participant of the meeting (passed ones by label, others by count) was removed by grace expiry instead of a clean close: a session was dropped, not left. |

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
