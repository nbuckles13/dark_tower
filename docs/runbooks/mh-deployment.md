# MH Service Deployment Runbook

**Service**: Media Handler (mh-service)
**Owner**: Operations Team
**History**: `git log --follow -- docs/runbooks/mh-deployment.md`

---

## Overview

This runbook covers the post-deploy monitoring procedure for the Media Handler service, with particular focus on deployments that touch the WebTransport server or MC↔MH coordination paths (e.g. the MH QUIC connection user story and story 4 MH-1: client WebTransport handshake, `media_dial` admission and the pending cap, `RegisterMeeting` (dial-key intake), MH→MC participant notifications).

A deeper deployment-procedure section (manifest layout, rolling-update steps, smoke tests) lives alongside the existing service runbooks (`gc-deployment.md`, `mc-deployment.md`) and is tracked as a follow-up. The post-deploy monitoring checklist below is the primary deliverable for the MH QUIC story (R-36) and is what an on-call engineer follows after deploying mh-service to verify the WebTransport + coordination paths are healthy.

For active-incident triage (e.g. "an alert is firing right now"), see the companion runbook `docs/runbooks/mh-incident-response.md`. For the metric definitions referenced below, see the canonical metrics catalog at `docs/observability/metrics/mh-service.md` and `docs/observability/metrics/mc-service.md`.

---

## Table of Contents

1. [Deployment Procedure](#deployment-procedure) (including [Operating the MH pool](#operating-the-mh-pool-procedures-and-refusals-adr-0039-7-10): node maintenance, pool exhausted, `mh.sh` refusals, force-delete ban, attempt budget)
2. [Story 3 cutover (see each other): order, skew detection, rollback](#story-3-cutover-see-each-other-order-skew-detection-rollback)
3. [Post-Deploy Monitoring Checklist: MH WebTransport + MC↔MH Coordination](#post-deploy-monitoring-checklist-mh-webtransport--mcmh-coordination)
4. [Required environment keys](#required-environment-keys)
5. [Config-failure triage](#config-failure-triage-three-signals-and-kubectl-logs-is-wrong-for-all-three)
6. [Both pods CrashLoop immediately after apply](#both-pods-crashloop-immediately-after-apply)
7. [Rollout With Media Flowing](#rollout-with-media-flowing) (drain, [meetings shed at the deadline](#meetings-shed-at-the-drain-deadline), [upgrade stuck](#upgrade-stuck-the-new-mh-never-goes-available--check-gc), [Mixed-Transport Rollback Hazard](#mixed-transport-rollback-hazard), [Operator levers](#operator-levers-for-media-video-off-and-nothing-else))
8. [Rollback](#rollback)
9. [References](#references)

---

## Deployment Procedure

> **MH is a slot pool, not a Deployment you roll.** The procedure is the one converge below, the pool operations in [Operating the MH pool](#operating-the-mh-pool-procedures-and-refusals-adr-0039-7-10), and the drain model in [Rollout With Media Flowing](#rollout-with-media-flowing). Do NOT adapt `mc-deployment.md` §Deployment Steps to MH: its `rollout restart` / `set image` / `rollout undo` steps have no MH equivalent.

The MH service is deployed by the ONE converge (never `kubectl apply -k` of the MH base or its Kind
overlay: that would create the never-applied template Deployment `mh-template` directly):

```bash
./infra/kind/scripts/deploy.sh          # devloop container: dev-cluster deploy
./infra/kind/scripts/mh.sh list         # FIRST TRIAGE COMMAND for any MH page: every slot, state, owner, address
```

### The MH pool: address slots, `mh.sh`, and what deploy does (ADR-0039 §7, §10)

- **Shape.** MH has no fixed instances. One template (`infra/services/mh-service/deployment.yaml`,
  Deployment `mh-template`) is rendered by `deploy.sh` and stored as ConfigMap `mh-template`;
  `infra/kind/scripts/mh.sh` instantiates it per **address slot** as Deployment `mh-s<k>`. Each slot
  has its own client-facing address (slot ConfigMap `mh-slot-<k>-config-<hash>`) and its own NodePort
  Service `mh-slot-<k>` (rendered by `deploy.sh`; nodePort = the slot's port, selecting the pod that
  carries `dark-tower.io/mh-slot=<k>`, publishing not-ready addresses so a starting or draining MH is
  reachable). `mh.sh` gives each pod a required anti-affinity on its slot label — the **slot lock**:
  a draining MH holds its slot until it is gone, so no two live MHs ever share an address.
  (Until 2026-12-07 the slot was a pod `hostPort`; see the ADR-0039 §7 amendment for why it is not.)
- **What `deploy.sh` does for MH.** After every root workload is Ready: `mh.sh upgrade` (serial,
  start-new-then-drain-old for every MH whose revision is stale), then tops up with
  `mh.sh up --owner baseline` (or drains extra baseline MHs) until exactly **B** baseline MHs serve.
  It needs **one free slot** for an upgrade (K ≥ B+1), and checks that before touching any MH.
- **Never** `kubectl rollout restart` / `set image` / `scale` an `mh-s<k>`, and **never**
  `kubectl delete pod --force --grace-period=0` an MH pod (it defeats the slot lock). To replace one
  MH, keep its owner (the slot's `owner` in `mh.sh list`, normally `baseline`):
  `mh.sh up --owner <owner>`, then `mh.sh drain <k> --owner <owner>` (without `--owner` both default
  to `manual`: the drain refuses `foreign-owner`, and forcing it leaves a stray `manual` MH). To roll
  back: check out the previous revision and run `deploy.sh` (it re-renders `mh-template` and runs
  `mh.sh upgrade`) — if that revision predates the slot pool, see the recreate banner below first.
- **Deploy failures** (one `DEPLOY_FAILED` line; `MH_TOKEN`/`SLOT` carry mh.sh's own result):

  | `DEPLOY_FAILED REASON=` | Meaning | Oncall next step |
  |---|---|---|
  | `mh-no-free-slot` | No free slot for an upgrade or top-up (or deploy's own K ≥ B+1 check, `MH_TOKEN=-`). Old MHs keep serving. | `mh.sh list`: drain non-baseline owners you own (`mh.sh drain <k> --owner <id>`), or lower B (`mh-fleet.env`), then re-run `deploy.sh`. |
  | `mh-rollout-failed` | A new MH never went Available (`MH_TOKEN=mh-rollout-failed` from upgrade, `not-available-timeout` from top-up). **The old MH is untouched and still serving, and `mh.sh list` shows it `stale`.** | `kubectl logs -n dark-tower -l dark-tower.io/mh-slot=<SLOT> --tail=-1 --prefix` (and `describe pod`) on the NEW pod; fix, then re-run `deploy.sh`, or check out the previous revision and deploy. The failed new MH (top-up's `not-available-timeout`, or upgrade's replacement) is left in place for diagnosis; mh.sh's `MH_RESULT … DETAIL=` line prints the exact drain command that reclaims it (it carries `--owner`; a top-up pod is owner `baseline`). |
  | `apiserver-unreachable` / `runtime-unreachable` / `prerequisite-missing` | The MH step failed because the ENVIRONMENT is down (classified like every other step: a dead apiserver makes mh.sh report `kubectl-failed`, which is then probed). `MH_TOKEN` keeps mh.sh's own result. | Operator lane: fix the cluster/host, re-run `deploy.sh`. |
  | `mh-pool-failed` | Any other mh.sh outcome — branch on `MH_TOKEN`: `mh-pool-busy` (another mh.sh holds the `mh-pool` Lease: wait, re-run), `kubectl-failed`/`no-kubeconfig` (apiserver), `no-template` (the template or slot ConfigMaps are malformed — re-run `deploy.sh`), `stuck-terminating` (a pod past its grace: investigate, never force), `drain-timeout`. Also `MH_TOKEN=-` in three deploy-side cases, each with an `ERROR` line above it: `mh.sh upgrade` returned OK without its contract `replaced` array; `mh.sh list` returned an invalid baseline/K (B must be ≥ 1); or the final check found the serving current-revision baseline MHs ≠ B ("MH pool did not converge", e.g. a top-up MH that later went unready, or a leftover stale one). | Per `MH_TOKEN`, as listed; `mh.sh list` first. For `MH_TOKEN=-`: read the `ERROR` line, `mh.sh list`, re-run `deploy.sh`. |
  | `mh-removed-still-selectable` | Deploy's own check (`MH_TOKEN=-`, `WORKLOADS=deployment/gc-service`): the converge REMOVED an MH (upgrade's old MH, or a baseline-shrink drain), and deploy could not prove GC stopped selecting it. Deploy asks GC itself — `GET /api/v1/media-handlers/selectable`, every MH placement could select now — and the wait passes when every listed `webtransportEndpoint` is the address of a `serving` slot in `mh.sh list` (re-read on every poll, so an MH that comes up during the wait is not mistaken for a removed one). No metric is read. It fails with this REASON when a listed address that no serving MH holds is still there past B (`GC_MH_STALENESS_MULTIPLIER` × `GC_MH_LOAD_REPORT_INTERVAL_MS`, from the ConfigMap generation the gc-service Deployment references), or AT ONCE when the question cannot be asked; the `ERROR` line above the `DEPLOY_FAILED` names which — see the next column. To ask, deploy reads the bootstrap admin credential from Secret `dark-tower/ac-bootstrap-admin`, creates a temporary **ephemeral** `media-handler` client narrowed to `service.write.gc` through AC's admin API, and revokes it when the wait ends (success or failure; it logs `Revoked the temporary AC client <id>`). It reaches AC and GC on the host ports the kind config publishes their NodePort Services on, with `curl` (a deploy prerequisite). If the apiserver itself is down, the line says `apiserver-unreachable`/`runtime-unreachable` instead (operator lane). Since story 4 MH-3 a draining MH reports DRAINING to GC immediately on SIGTERM, so GC stops listing it at once and the wait normally ends at its first read. The pool itself converged. | By `ERROR` line: **`…it still lists <address>…, which no serving MH holds`** — a removed MH is still selectable past B: its DRAINING report never reached GC AND GC did not age the row out (`kubectl logs -n dark-tower deploy/gc-service`; compare `mh.sh list` with GC's registry). **`Could not read AC's bootstrap admin credential from Secret …`** — the Secret is absent or incomplete: re-provision the cluster (do not hand-create it beside an existing database). **`Could not get an admin token from AC …` / `Could not create the temporary … client …` / `Could not get a token for the temporary client …`** — AC: `no HTTP response` = not reachable on its published host port (`kubectl -n dark-tower get pods -l app=ac-service`); `HTTP 401` = the Secret is not the credential AC stored; other statuses → ac-service logs. **`Could not read GC's selectable MH list …`** (or `the last read failed` at the ceiling) — GC: `no HTTP response` = not reachable; `401`/`403` = GC refused the temporary client's token (scope `service.write.gc`); a body that is not `{"handlers": […]}` = a GC/tree mismatch. **`gc_mh_staleness_bound_seconds: …`** — the gc-service Deployment does not resolve one of the two registry keys to a positive integer. Separately, **`Could not revoke the temporary AC client <id>`** fails the step as `step-failed` (the wait itself passed): revoke it with `DELETE /api/v1/admin/clients/<id>` and a bootstrap admin token ([ac-service-deployment.md](ac-service-deployment.md), Bootstrap admin client), or revoke every ephemeral client (`POST /api/v1/admin/clients/revoke-ephemeral`), which the next Layer 7 run does before its suites. Re-run `deploy.sh` once the cause is fixed (the converge is then a no-op and does not wait). |

- **Image prune (R-30).** Per-slot Deployments have no rollout history, so for MH `deploy.sh` keeps
  the images of every live MH pod, the current template's, and the previous revision's
  (`mh-template` `previous_images`). A skipped MH prune prints `PRUNE_SKIPPED SERVICE=mh REASON=…`.

> **ROLLING ACROSS THE SLOT-POOL CHANGE (story 4 I-2) NEEDS A CLUSTER RECREATE.** The Kind
> `extraPortMappings` changed from fixed MH NodePorts to K slots, so a cluster built before
> it (or a rollback to before it) does not match the tree. Rebuild devloop-helper on the HOST
> FIRST, then `dev-cluster recreate` (host: `./infra/kind/scripts/setup.sh`) — `dev-cluster recreate`
> run with the OLD helper still tears the cluster down and then fails the same way. **Symptoms if you skip it:**
> `deploy.sh` fails `DEPLOY_FAILED REASON=blueprint-changed` (kind-config changed), or, with an old
> helper binary, provision refuses first with `PROVISION_FAILED REASON=kind-config-unrendered` (nothing deleted; deploy's `mh_slot_table` has the same check); a
> mismatched gateway fails `mh_slot_table: … listenAddress … != DT_HOST_GATEWAY_IP`.

### Operating the MH pool: procedures and refusals (ADR-0039 §7, §10)

Every procedure below uses `infra/kind/scripts/mh.sh` with your kubeconfig. Branch on its final
stderr line, `MH_RESULT STATUS=OK|FAIL REASON=<token> [SLOT=<k>] [DETAIL=…]`, and its exit code
(0 OK, 1 FAIL, 2 PRECONDITION, 3 CAPACITY, 4 REFUSED, 5 BUSY; the token list's one home is
`MH_TOKENS` in `mh.sh`). `mh.sh` defaults `--owner` to `manual`; a `deploy.sh` MH is owner
`baseline`, so pass `--owner baseline` to drain one.

#### Node maintenance

0. **Cordon the node:** `kubectl cordon <node>`. `mh.sh up` has no node placement, so without it
   the "capacity elsewhere" MH can land on the node you are about to drain.
1. **Capacity elsewhere first:** `mh.sh up --owner <owner>` for each MH on the node (returns once
   the new MH is Available = GC-selectable). Check `mh.sh list --json` has a free slot first.
2. **Drain the MHs on the node:** `mh.sh drain <k> --owner <owner>` for each. MC moves their meetings
   ([MH drains on SIGTERM](#mh-drains-on-sigterm)); `drain` returns when the pod is gone.
3. **Drain the node:** plain `kubectl drain <node> --ignore-daemonsets` is safe for any MH still on
   it. MHs are Deployment-managed, and the replacement pod is held Pending by the slot lock until the
   old pod has exited, so two live MHs never share an address. **The MH PDB (`minAvailable: 1`,
   `infra/services/mh-service/pdb.yaml`) stays and gates evictions.** Never pass `--grace-period`
   (0, or anything below the pod's own 35 s: it truncates the drain and frees the slot early),
   and never `--disable-eviction` (it bypasses the PDB). (`kubectl drain --force` only covers pods
   with no controller, which MH pods are not.)

On Kind the cluster is one node: there is no "elsewhere", so node maintenance there is a cluster
recreate.

#### Address pool exhausted (`mh-no-free-slot`)

`mh.sh up` and `mh.sh upgrade` exit **3** with `REASON=mh-no-free-slot` **before touching any
running MH** — the old MHs keep serving. (`deploy.sh` reports `DEPLOY_FAILED REASON=mh-no-free-slot`,
also for its own K ≥ B+1 check.) **K = 6 slots, fixed at cluster creation** (the helper port table,
`crates/devloop-helper/src/ports.rs`), so changing K means a helper rebuild and a **cluster
recreate**. Diagnose:

```bash
./infra/kind/scripts/mh.sh list --json | jq -c '.slots[] | {slot, state, owner, stale, terminating_past_grace}'
```

Free a slot you own (`mh.sh drain <k> --owner <id>`: a leftover `manual` MH or a Layer-7 run's
leak), wait out a `draining` slot, or lower B (`mh-fleet.env`). A `terminating_past_grace` slot is
[stuck-terminating](#mhsh-refusals-what-to-check-what-to-do), not capacity.

#### `mh.sh` refusals: what to check, what to do

| `REASON=` (exit) | Means | Check | Do |
|---|---|---|---|
| `last-serving-mh` (4) | `drain` (or an upgrade drain step) would remove the only serving MH. | `mh.sh list`: is a second MH `starting` rather than `serving`? | `mh.sh up` first, then drain. `--force` overrides it and leaves every meeting [awaiting a handler](mc-incident-response.md#scenario-25-meetings-awaiting-a-media-handler) — only for a deliberate full stop. |
| `stuck-terminating` (4) | An MH pod is Terminating past its grace (`terminating_past_grace: true`). `drain` (on a non-free slot) and `upgrade` (each step) refuse while it lasts; `up` does not (the stuck pod keeps its slot and `up` takes another). **`--force` never overrides it**. | `kubectl describe pod <pod>` (the DETAIL names it): finalizers, a kubelet/node problem, a wedged volume. | **Investigate, never force** ([force-delete ban](#never-force-delete-an-mh-pod)). Escalate to infrastructure if the kubelet is unhealthy. |
| `foreign-owner` (4) | The slot belongs to another owner (`baseline`, `manual`, or a Layer-7 run token). | `mh.sh list`: the slot's `owner`. | Re-run with `--owner <that owner>`. Draining a running Layer-7 run's MH breaks that run; wait for it. |
| `mh-pool-busy` (5) | Another `mh.sh` holds the `mh-pool` Lease (DETAIL `holder=<owner>@<host>:<pid>`). The Lease covers only seconds of decide-and-create/delete. | Who the holder is. | Wait a few seconds and re-run. A Lease is reclaimed only after it expires. |
| `drain-timeout` (1) | The pod was not gone within its own `terminationGracePeriodSeconds` + `MH_DRAIN_MARGIN_S` (30). No escalation. | `mh.sh list` (`terminating_past_grace`), `kubectl describe pod`. | As `stuck-terminating`. Re-running `drain` joins the wait (no second delete). |
| `not-available-timeout` (1, `up`) / `mh-rollout-failed` (1, `upgrade`) | The new MH never went Available. The new pod is **left in place**. For `upgrade`, the old MH is untouched and serving; `up` has no old MH. | [Upgrade stuck = check GC](#upgrade-stuck-the-new-mh-never-goes-available--check-gc). | **`up`**: fix the cause, then run the DETAIL's `mh.sh drain <k> --owner <owner>` (or re-run `deploy.sh` for a baseline top-up). **`upgrade`**: either that, or re-run `upgrade`, which resumes the pending pair. |

#### Never force-delete an MH pod

**Never `kubectl delete pod --force --grace-period=0` on an MH pod** (ADR-0039 §7, R-28). It removes
the API object while the process may still be running, so the scheduler lets a second MH take the
same slot: two live MHs behind one address, the one way around the one-process-per-address
invariant. (Signal: [`gc-incident-response.md` Scenario 14](gc-incident-response.md#scenario-14-two-live-media-handlers-on-one-address).)
A pod stuck terminating is **investigated, not forced**: `mh.sh drain` refuses
(`stuck-terminating`) and `mh.sh list` flags it (`terminating_past_grace`). `mh.sh` itself never
deletes a pod and never passes `--force`/`--grace-period`.

- **Planned removal** of one MH = `mh.sh drain <k> --owner <owner>` (after `mh.sh up` if it is the
  last one).
- **The crash drill is a process kill**, not a delete: the container restarts in place (same slot,
  same pod IP, new `handler_id`; GC supersedes the dead row, `gc_mh_registrations_total{outcome="superseded", match="both"}`),
  and MC declares the old incarnation dead within N and replaces it. **Run the drill on an MH you
  provisioned for it**, never on a `baseline` MH: `mh.sh signal` is owner-gated with no `--force`.

  ```bash
  ./infra/kind/scripts/mh.sh up --owner drill-<you> --json           # note .slot, .pod_uid, .restart_count
  ./infra/kind/scripts/mh.sh signal <k> KILL --owner drill-<you>     # SIGKILL the mh-service process (Kind only: needs shareProcessNamespace)
  ./infra/kind/scripts/mh.sh list --json | jq '.slots[] | select(.slot==<k>) | {state, pod_uid, restart_count}'   # same pod_uid, restart_count +1, back to serving
  ./infra/kind/scripts/mh.sh drain <k> --owner drill-<you>           # clean up
  ```

#### Replacement attempt budget per meeting

Each meeting's replacement attempts are bounded by GC's exclusion cap,
`GC_MH_MAX_EXCLUDE_HANDLER_IDS` (default 16, `gc-deployment.md` §Configuration). A meeting's exclude
list is its current ∪ removed ∪ refused handlers, and a removed handler is never re-added, so at the
default (16, minus the 2 initial handlers) **a meeting survives about 14 handler replacements in its
lifetime**. After that its owed replacements count `mc_media_handler_migrations_total{outcome="rate_limited"}`
and it **stops acquiring** — loud and counted, never silent.

- **When you would see it:** a very long meeting through repeated upgrades (every planned transfer
  consumes one), or a flapping detector / forged heartbeat loop declaring the same meeting's
  handlers again and again.
- **What it means:** the meeting keeps its surviving handlers and keeps working on them; it just
  gets no new one. If it has none left it is [awaiting a handler](mc-incident-response.md#scenario-25-meetings-awaiting-a-media-handler).
  **Rejoining resets it** once the meeting has ended: MC ends a meeting when its last participant
  leaves, and the next join starts a new meeting actor with an empty exclude list. A single
  participant rejoining a still-running meeting does not reset it.

Pre-deployment checks: GC reachable, MC reachable, JWKS endpoint reachable, MH WebTransport TLS secret provisioned. Post-rollout, run the post-deploy monitoring checklist below.

> **STOP — THE STORY 3 ("see each other") CUTOVER HAS ITS OWN ORDER: config → MH → MC → browser
> SDK, and rolling back across it means ALL of them together.** Read
> [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback) before you apply any
> build that contains story 3. It is the deploy-order authority for that cutover. The banner below
> covers an older contract and is scoped to it.
>
> **Corrected 2026-10-21 (story 3 OPS-A, R-25).** The banner below used to read as the standing
> deploy order for every MH deploy. Story 3's cutover puts **MH before MC**. A reader who trusted the
> old banner would apply MC first, and a story-3 MC that emits a video egress stream against a
> story-2 MH has its **whole registration rejected**, which silences the meeting's **audio**, not
> just its video ([Mixed-Transport Rollback Hazard](#mixed-transport-rollback-hazard)). The
> `sender_id` contract below is satisfied by every build that contains story 3. It still binds
> only against builds that predate the contract (story 2 task 20 and earlier). Those builds are on
> the far side of the story-3 cutover, and the all-together rule already covers them. The two orders
> never meet: within the v3 era there is no forced MC/MH order (R-25), and across the cutover
> nothing rolls alone.
>
> **(Pre-story-3 builds only) DEPLOY ORDER IS FORCED. MC FIRST, THEN MH.** Since
> `NotifyParticipantConnectedResponse` gained `sender_id`, a new MH against an
> old MC **declines every media session**: a total media outage for the skew
> window, not a degradation. **"MC reachable" above does not cover this** — an
> mc-service running a pre-contract image is perfectly reachable and answers
> every RPC successfully. Confirm MC is running a build that sets the field
> before applying MH:
>
> ```promql
> # Must return a series. Absent ⇒ MC predates the contract ⇒ DO NOT DEPLOY MH.
> mc_media_sender_binding_responses_total
> ```
>
> Absence is only meaningful once you have confirmed MC exports *anything*
> (`up{job="mc-service"}`), or an unreachable `/metrics` reads as version skew.
> Full statement, and the reverse constraint for rollback (**MH first, then
> MC**), in [§Cross-service ordering](#cross-service-ordering-mc-and-mh-are-coupled-by-the-sender_id-binding-contract)
> below. It is stated there under Rollback because that is where the sibling
> `no_applied_generation` carve-out lives; it is repeated here because a forward
> deploy never reaches that section.

---

## Story 3 cutover (see each other): order, skew detection, rollback

**Written before the code lands** (story 3 R-25, confirmed by the user 2026-10-08). The story-3
code tasks (MH-A1, MH-A2, MH-B, MC-A, MC-B, P2, C-A1, C-A2) land on one branch and ship as
**one coordinated release**. This section is the deploy-order authority for moving from the last
build without story 3 to a build that contains it, and back. `mc-deployment.md` §"Story 3
cutover" carries the MC view and links here rather than repeating the table.

### Why it is all-or-nothing, stated from code

- MH ingress calls `decode_datagram` on every audio frame (`crates/mh-service/src/media/forward.rs`).
  The codec rejects every version other than `PROTOCOL_VERSION`
  (`crates/media-protocol/src/frame.rs`) as `unknown_version` (`crates/media-protocol/src/codec.rs`).
- After P2, `PROTOCOL_VERSION` is 3 and is the **only** version. The v2 path is deleted in Rust,
  in TypeScript and in the vectors. There is no allowlist and no floor (R-22).
- The SDK encodes whatever `SendDirective.header_version` MC directs, and MC derives that from
  `PROTOCOL_VERSION`. Once C-A1 lands, the SDK **refuses** a directive whose `header_version` is
  not 3. MC-B also deletes the superseded proto fields within the story.

So a pre-story MH, MC or SDK, rolled forward or back **alone** against the other two, silences
audio. The failure is loud and counted, but it is **total**. One-component, one-version rollback
is safe only **within the v3 era**: between two builds that both contain story 3 (R-25).

### Forward order: config → MH → MC → browser SDK

| Step | What | Gate before the next step |
|---|---|---|
| (a) **Config** | The shared `media-codec-profile` ConfigMap (generator-only base `infra/services/media-codec-profile/`, required on mc-0, mc-1 and the MH template), the new required MC and MH keys, and the retiring keys flipped to `optional: true` with RETIRED banners. All of it landed with INF-A, ahead of the code. Current images ignore every new key, so applying it alone changes no behaviour. **It does still roll both MC pods and replace every MH** (`mh.sh upgrade`), because the pod templates change, and an MH replacement drains that pod, shedding at the drain deadline whatever MC has not moved off ([Rollout With Media Flowing](#rollout-with-media-flowing)). | Both MC and MH pods Ready. No `CreateContainerConfigError` ([Config-failure triage](#config-failure-triage-three-signals-and-kubectl-logs-is-wrong-for-all-three)). |
| (b) **MH** | The story-3 MH image. | MH's per-stream apply-time transport check is live. It ships with MH-A1: `mh_media_policy_applies_total{outcome="rejected_transport_inconsistent"}` is **present** on both pods. **Presence is the gate, not zero.** The series **rises** while the old MC is still up, because the shipped MH refuses each of the old MC's egress-bearing registrations (the skew table's old-MC row). That is expected until step (c). If the series is absent, that MH predates MH-A1, so do not roll MC. |
| (c) **MC** | The story-3 MC image. | `mc_session_join_failures_total{error_type="header_version_unsupported"}` is present on both pods (shipped by MC-A; zero-initialised, so presence is the gate), and `mc_media_policy_pushes_total{outcome="transport_mode_mismatch"}` is flat. |
| (d) **Browser SDK / web-app bundle** | A **separately named step**. Kind's `infra/kind/scripts/deploy.sh` does NOT deploy it. The bundle is served by the Vite dev server (`scripts/dev-web.sh`, restarted from the new tree) or by a built bundle, and browsers holding the old bundle must reload. | Old-bundle joins (the first row of the skew table below) fall to zero as users reload. |

**Why MH goes before MC inside the cutover.** MH's apply-time per-stream transport check and its
`applied_source_streams` echo (both MH-A1) must be live before any MC emits a video egress stream.
A story-2 MH hard-rejects a registration whose egress streams do not all share one transport
(`PolicyRejection::HeterogeneousTransportModes` in the story-2 image; removed by MH-A1, counted
`mh_media_policy_applies_total{outcome="rejected_invalid"}`). It rejects the **whole**
registration, so the meeting's **audio** goes dark, not just its video. Nothing re-pushes a
rejected registration until the meeting's next structural change (there is no periodic re-assert;
ADR-0039 dropped it). See [Mixed-Transport Rollback Hazard](#mixed-transport-rollback-hazard).

**The window between steps is a media outage in any order. Announce it.** A v2 component and a
v3 component cannot exchange audio, so no order keeps audio up between (b) and (d). The order
decides **whether the window's failures clear by themselves when the next component lands.**
- **With MH first:** the shipped MH refuses each of the old MC's egress-bearing registrations
  **whole**, as `rejected_transport_inconsistent`. A registration without `source_streams` is a
  reject once MC-B lands, and MC-B is part of the release. That refusal **clears at step (c)**,
  because the new MC pods re-register every meeting they serve. Every other skew in the window is
  a per-frame or per-join refusal that clears when the last component lands.
- **With MC first:** a story-2 MH rejects whole registrations, and **those do not clear on their
  own**. Nothing re-pushes until each meeting's next structural change, because there is no
  periodic re-assert (ADR-0039 dropped it; since story 4 a lagging apply is instead detected per
  heartbeat and migrated, which a story-2 MH cannot take part in).
- MH-A1's transitional path, which accepts a registration with no `source_streams`, exists **only
  at intermediate branch commits** before MC-B. It is never in a shipped build, so do not expect it
  during a release cutover.

**On Kind the cutover is ONE converge, not four steps.** `deploy.sh` applies the whole environment
root in a single `kubectl apply -k` (`apply_env_root`) and then waits for every workload
(`wait_for_env_root`). The profile, MC and MH roll together, and **nothing in the tree sequences
MH before MC**: there is no flag for it, and none should be invented here. Run the Kind cutover
with no live meetings, which is the normal state of a devloop cluster. A meeting that registered
mid-converge and was refused recovers with a rejoin. Step (d) still follows as its own action.
The config → MH → MC sequence above is the order to follow when rolling **by hand or in a non-Kind
environment**. There, apply each stage's ConfigMaps and Deployments together and hold at each gate.

### Skew detection, one row per one-component skew across the cutover

Every row is refused and counted somewhere an operator can query. None relies on a browser
console.

| Skew | What happens | Counted on | Shipped by |
|---|---|---|---|
| **Old SDK → new MC** | The join is refused before admission, because `ParticipantCapabilities.supported_header_versions` (signaling.proto) lacks 3 (an empty list included). The refusal uses the generic join-refusal shape and echoes no version. | `mc_session_join_failures_total{error_type="header_version_unsupported"}` | MC-A |
| **v3 frames → old MH**, and **v2 frames → new MH** | Every frame is dropped at MH ingress. Audio is **totally** silent on that handler. | `mh_media_frames_dropped_total{direction="ingress",reason="unknown_version"}` | live today (codec token, `crates/media-protocol/src/codec.rs`) |
| **Old MC directs `header_version` 2 → v3 SDK** | The SDK refuses the WHOLE directive, fail-closed, so neither kind sends (`client-dev-local.md` F25). | `dt_client_media_send_directive_header_version_refused_total` (kind-free, zero-initialised at join, reads zero forever against a conforming MC). | C-A1 |
| **New MC → story-2 MH** (video egress) | The whole registration is rejected, so the meeting's audio goes dark too. A story-2 MH that ACCEPTS a registration (an audio-only meeting, one transport) echoes no `applied_source_streams`; that reads `transport_mode_mismatch`, `echo_arm=absent_from_echo`. | MH: `mh_media_policy_applies_total{outcome="rejected_invalid"}`. MC: the RPC fails, so nothing lands on `mc_media_policy_pushes_total`. Read `mc_register_meeting_total{status="error"}` and the WARN "RegisterMeeting RPC failed" (target `mc.grpc.mh_client`). | live today; see [Mixed-Transport Rollback Hazard](#mixed-transport-rollback-hazard) |
| **Old MC → new MH** (registration) | The old MC sends no `source_streams`, so the shipped MH refuses every egress-bearing registration **whole** (audio dark). It clears when the new MC re-registers. Both the forward order (between steps b and c) and the reversed by-hand rollback pass through this. | MH: `mh_media_policy_applies_total{outcome="rejected_transport_inconsistent"}`. This is also A8's selector, so A8 can fire if the window is held past its `for: 15m`. MC: the old MC's RegisterMeeting fails, read as above. | MH-A1 + MC-B |

The receiver-side `dt_client_media_frames_dropped_total{reason="unknown_version"}` also moves on
the first three rows' media path. It is the one detector that survives a rollback, and it is
re-scoped in [Rollback for the media path](#rollback-for-the-media-path).

### Rollback: three layers

1. **CONFIG rollback is safe.** ConfigMaps are content-addressed (ADR-0038 §2), and nothing in
   this tree prunes generations (`deploy.sh` `prune_superseded_images()` touches images only). The
   retiring keys' `optional: true` refs cover a partial revert. **MC**: `kubectl rollout undo` lands
   each pod template on the previous hash-suffixed generation; undo exactly the MC Deployments the
   change rolled. **MH has no rollout history and no undo** (each MH is a per-slot `mh-s<k>`
   Deployment created by `infra/kind/scripts/mh.sh`): its rollback is a tree revert plus
   `deploy.sh`, which re-renders the `mh-template` ConfigMap and runs `mh.sh upgrade`
   (start-new-then-drain-old; meetings migrate as in a normal upgrade), then
   `infra/kind/scripts/mh.sh list --json` shows no slot `stale`. Its safety does not rest on
   content-addressed undo: the rollback renders the previous tree's ConfigMaps afresh, and
   ConfigMap generations referenced by a live MH pod are never pruned, so a mid-upgrade
   old-revision MH can still crash-restart in place. A `media-codec-profile` change
   touched MC and MH, so roll both back (the tree revert does). Otherwise MC directs one profile
   while MH costs against another. **On Kind an MC undo is transient**: the next `deploy.sh`
   converges back to the tree. The durable rollback is a tree revert plus `deploy.sh`.
2. **WITHIN the v3 era, one component by one version holds** (R-25): MH, MC or the SDK, between
   builds that both contain story 3, with the other components and the ConfigMaps in place. It
   starts, serves and never degrades audio. Video may be absent.
   **Except MC and the SDK bundle from 2026-10-25 (ADR-0036 §5 amendment of that date): MC and
   client deploy and revert together.**
3. **ACROSS the cutover, roll back everything together.** MH, MC, the SDK bundle and the config
   go back as one action. No step proposes a v2 component serving beside a v3 one. The window is
   an outage, not a mode.
   - **On Kind:** check out the last commit without story 3 and run `deploy.sh`. It **rebuilds**
     every first-party image from that tree (`build_first_party_images`) and re-applies that
     tree's ConfigMaps, so it neither depends on nor needs retained images. Do NOT reach for
     `kubectl rollout undo` here. Undo can only land on a revision whose image is still on the
     node, which means the deployed one or the previous rollout-history revision. Older revisions
     are still in rollout history (no `revisionHistoryLimit` is set, so the default of 10
     applies), but their images were removed by `prune_superseded_images()`. The pods are
     `imagePullPolicy: Never`, so an undo to one of them stalls in `ErrImageNeverPull`. Once
     anything has rolled since the cutover, the reachable revision is not the pre-story build. **Then roll back the SDK bundle**: restart
     `scripts/dev-web.sh` (or rebuild the bundle) from the same commit, and have users reload.
   - **By hand or outside Kind**, if the steps cannot be one action: reverse the forward order
     (SDK bundle, MC, MH, then the config) and treat the whole window as a media outage. Every
     skew you pass through is a row of the table above.
   - **Do not run the retired-key deletion while this rollback is still possible.** A pre-story
     image hard-reads those keys. The trigger is in `docs/TODO.md` §Media Path Obligations,
     "Delete the story-3 retired config keys", condition (b).
   - Schema: none. Story 3 has no migration.

---

## Post-Deploy Monitoring Checklist: MH WebTransport + MC↔MH Coordination

Use this checklist after any deployment that touches MH WebTransport server code (handshake, `media_dial` admission, the pending cap) or MC↔MH coordination wiring (`RegisterMeeting`, MH→MC notifications). For routine deployments that do not touch these paths, the general MH monitoring section is sufficient.

This checklist implements the post-deploy verification required by user story `docs/user-stories/2026-04-12-mh-quic-connection.md` §operations (R-36). Required windows: 30-min, 2-hour, 4-hour, 24-hour.

> **Asymmetry note**: success-rate gates use the affirmative (`{result="success"}` / `{status="accepted"}`) over total. Rollback rules use the negative (`{result="failure"}` / `{status!="accepted"}`) over total. The two are mathematically dual; they're written different ways here so each block reads naturally for its purpose (verification gate vs. rollback floor).
>
> **Rollback applies throughout**: the rollback criteria below remain authoritative across all four windows. If any rollback PromQL evaluates true at any point — at 30-min, 2-hour, 4-hour, 24-hour, or in between — the deploy must be rolled back regardless of which window's checklist you happen to be working through.
>
> **Sparse-traffic note**: during the 30-min check immediately after deploy, ratio queries can return empty vectors (Grafana renders this as "No data") if there is no traffic yet. Treat that as "no traffic yet, re-run in a few minutes" — not as a failure. The rollback criteria below use explicit `and sum(rate(...)) > 0` guards so phantom rollbacks cannot fire under no-traffic conditions; do NOT remove those guards if you adapt the queries elsewhere.

> **Why no `or vector(0)` denominator guard?** It looks like a sparse-traffic guard but is actually unsafe in rollback contexts: when no series match, `sum(rate(...))` returns an empty vector and `or vector(0)` falls through to scalar `0`, so the division becomes `A / 0 = +Inf`. Then `+Inf > 0.10` evaluates true and triggers a phantom rollback. The dashboard queries below intentionally produce a clean "No data" empty vector instead, and the rollback queries use the alert-style `and ... > 0` guard.

### 30-minute check

```promql
# WebTransport handshake success rate (target: >95%, R-36 §operations).
# Empty result under no traffic is intentional — see Sparse-traffic note above.
sum(rate(mh_webtransport_connections_total{status="accepted"}[5m]))
/
sum(rate(mh_webtransport_connections_total[5m]))

# JWT validation success rate (target: >99%, R-36 §operations)
sum(rate(mh_jwt_validations_total{result="success"}[5m]))
/
sum(rate(mh_jwt_validations_total[5m]))

# media_dial admission rejections in the bake window, by reason (story 4 MH-1).
# GATE only on the reasons that need a token SIGNED WITH THE MEETING KEY:
# `expired` (incl. a future iat; MC's TTL/3 refresh push or clock drift) and
# `wrong_type` (token confusion), at 0 once sustained. `no_meeting_key`,
# `malformed` and `signature_invalid` are ATTACKER-DRIVABLE (an unauthenticated
# peer moves them with a forged token: they are decided before or at the
# signature check) and an MH restart moves `no_meeting_key` too, so they are
# INVESTIGATE-ONLY, never a gate. A sustained `no_meeting_key` means an MC
# ordering bug (token before RegisterMeeting acked) only once probing is
# excluded: it must correlate with mc_register_meeting_total{status="error"}.
# The pending-cap decline (redial storm) is read beside it.
sum by(failure_reason) (increase(mh_jwt_validations_total{token_type="media_dial",result="failure"}[30m]))
sum(increase(mh_media_session_starts_total{outcome="declined_pending_cap"}[30m]))

# Forwarding-policy apply failures in the bake window (target: 0).
#
# RegisterMeeting SUCCEEDING DOES NOT MEAN POLICY APPLIED. The RPC answers
# `accepted: true` and records mh_grpc_requests_total{method="register_meeting",status="success"} on
# apply_failed, rejected_stale and rejected_invalid alike — correct RPC
# semantics, but it means every other RegisterMeeting gate in this file is
# blind to a build that refuses all policy. See mh-incident-response.md
# Scenario 27.
#
# Cumulative-zero, same shape and justification as the admission reasons above:
# no rate threshold is invented here (alerting is the alert rules' scope; since
# story 4 a handler whose apply lags is detected per heartbeat as APPLY_LAG and
# migrated, MC Scenario 24), and zero is unambiguously correct for all three values.
#
# `no_generation` is DELIBERATELY EXCLUDED: it is the expected steady state for
# the whole task-11 -> task-13 window, so including it would fail every deploy
# until MC starts emitting policy_generation >= 1. The gate stays valid
# unchanged when the shape inverts at task 13.
#
# `rejected_stream_ceiling` (story 2 task 8) is DELIBERATELY EXCLUDED too, and
# the regex was revisited rather than left alone by luck: it is a CAPACITY
# refusal, not a fault, and under the base ConfigMap's deliberately unsized
# placeholder budget it is expected. Gating a deploy on it would abort rollouts
# on ordinary capacity pressure. Its signal is the admission rejection ratio
# against its threshold gauge (the egress-exhaustion alert), not this gate.
sum(increase(mh_media_policy_applies_total{outcome=~"apply_failed|rejected_invalid|rejected_stale"}[30m]))

# MC RegisterMeeting RPC success rate (target: >95%, R-36 §operations)
sum(rate(mc_register_meeting_total{status="success"}[5m]))
/
sum(rate(mc_register_meeting_total[5m]))

# MH→MC notification delivery success rate (target: >95%, R-36 §operations)
# Uses the MH-side counter — only the sender knows whether the gRPC call landed.
# The MC-side `mc_mh_notifications_received_total` has no status label and only
# counts arrivals, so it cannot distinguish "delivered" from "delivery failed".
sum(rate(mh_mc_notifications_total{status="success"}[5m]))
/
sum(rate(mh_mc_notifications_total[5m]))

# Every MH pod sends a connection_id (REQUIRED since story 4 MC-B1; target: 0).
# MC refuses each notification WITHOUT one; any non-zero rate means an MH
# predating the story 2 task 20 image is serving and its sessions never bind.
sum(rate(mc_mh_notifications_unapplied_total{reason="connection_id_missing"}[5m]))

# MH -> MC per-meeting heartbeat success ratio (story 4 MH-2; target: ~1).
# A dip is MC unreachable or an MC predating MeetingHeartbeat (UNIMPLEMENTED,
# counted `error`); MH takes NO action on either.
sum(rate(mh_mc_heartbeats_total{outcome="success"}[5m]))
/
sum(rate(mh_mc_heartbeats_total[5m]))

# Handler removals (story 4 MH-2): flat outside planned transfers.
sum by (trigger, clients) (increase(mh_media_handler_releases_total[30m]))

# EndMeeting refused for no cause (target: 0). Non-zero = an MC below story 4
# MC-B1 is in the fleet (§Rollback, MH-2 coupling).
sum(increase(mh_media_meeting_teardowns_total{outcome="rejected_invalid_cause"}[30m]))

# Media sessions that actually STARTED in the bake window (target: >0 once
# test traffic flows). THIS IS THE POSITIVE CONTROL FOR THE BINDING CONTRACT
# AND IT IS THE ONLY GATE IN THIS FILE A VERSION SKEW CAN FAIL.
#
# Every other gate here is green during a total media blackout: handshakes
# succeed, JWTs validate, RegisterMeeting does not time out, policy applies,
# connections are accepted and held. The failure is AFTER all of them.
sum(increase(mh_media_session_starts_total{outcome="started"}[30m]))

# Media-session decline share (gate: < 0.20). Reuses the ratified R-60 figure
# rather than inventing one, and is the same number MHMediaSessionDeclineRate
# fires on, so the gate and the alert cannot drift apart.
#
# clamp_min guards the no-traffic case exactly as the R-60 query below does:
# 0/1 = 0 passes, because no traffic is not a failure.
#
# mh_mc_notifications_total CANNOT SUBSTITUTE FOR THIS GATE, and the reason is
# the whole point of the two queries above. An mc-service image predating the
# sender_id field answers `acknowledged: true, sender_id: 0` — the RPC
# SUCCEEDS. The delivery gate reads 100% while every media session declines.
# Same "receipt is not application" shape as the policy-applies gate above,
# one contract layer further on: DELIVERY IS NOT BINDING.
sum(increase(mh_media_session_starts_total{outcome!="started"}[30m]))
/
clamp_min(sum(increase(mh_media_session_starts_total[30m])), 1)

# Active connections across all MH pods (target: >0 once traffic flows)
sum(mh_active_connections)

# Is traffic flowing? (sanity check; mirrors join-flow precedent's rate spot-check)
sum(increase(mh_webtransport_connections_total{status="accepted"}[5m]))

# Client-reported media-connection FAILED share (R-60; MC-side metric). Gate: < 0.20.
# This is the canonical query for both mh-deployment.md and mc-deployment.md — the MC
# runbook references it rather than duplicating (single home avoids silent divergence).
# Widen the window to [2h] / [24h] for the longer gate tiers below.
# NOTE: this is a RATIO, not a `{state="failed"}` increase == 0 check. The deleted
# mc_media_connection_failures_total{all_failed} was a rare total-failure counter where
# ==0 was reasonable; mc_participant_mh_status_total{state="failed"} increments on ANY
# single per-MH client hiccup, so ==0 would false-fail every deploy. clamp_min guards the
# no-traffic case (0/1 = 0 → passes; no traffic is not a failure). Mirrors the
# MCMediaConnectionAllFailed page alert, which fires at >0.80 sustained 5m.
sum(increase(mc_participant_mh_status_total{state="failed"}[30m]))
/
clamp_min(sum(increase(mc_participant_mh_status_total{state=~"connected|failed"}[30m])), 1)
```

- [ ] `mh_webtransport_connections_total{status="accepted"}` rate / total >95% (handshake success SLO from R-36)
- [ ] `mh_jwt_validations_total{result="success"}` rate / total >99% (JWT success SLO from R-36)
- [ ] `mh_jwt_validations_total{token_type="media_dial",result="failure",failure_reason=~"expired|wrong_type"}` increase over 30m = 0, evaluated from T+10m after the rollout completes (healthy token refresh and no token confusion; story 4 MH-1 — only these two reasons need a meeting-key signature, so no unauthenticated peer can move them). Investigate-only, never a gate: `no_meeting_key`, `malformed`, `signature_invalid` (attacker-drivable; `no_meeting_key` also moves on every MH restart with live meetings — read it against `mc_register_meeting_total{status="error"}`). And `mh_media_session_starts_total{outcome="declined_pending_cap"}` near zero (no client redial storm). Triage: `mh-incident-response.md` Scenario 24.
- [ ] `mh_media_policy_applies_total{outcome=~"apply_failed|rejected_invalid|rejected_stale"}` increase over 30m = 0 (forwarding policy actually took effect — **receipt is not application**; the `mc_register_meeting_total` gate below cannot see this). `no_generation` is excluded and is the expected value until story task 13.
- [ ] `mc_register_meeting_total{status="success"}` rate / total >95% (MC RegisterMeeting RPC SLO; emitter labels are `success|error`, see `crates/mc-service/src/observability/metrics.rs::record_register_meeting`)
- [ ] `mh_mc_notifications_total{status="success"}` rate / total >95% (MH→MC delivery SLO)
- [ ] `sum(rate(mc_mh_notifications_unapplied_total{reason="connection_id_missing"}[5m])) == 0` — every MH pod sends `connection_id` (story 2 task 20 image or later). Non-zero means an MH predating the field is in the fleet and, since story 4 MC-B1, MC REFUSES its Connecteds (`sender_id` 0): its sessions never bind; see §Rollback "`connection_id` coupling".
- [ ] `mh_mc_heartbeats_total{outcome="success"}` rate / total ≈ 1 (story 4 MH-2: every held meeting heartbeats its MC). An ABSENT `mh_mc_heartbeats_total` series means the new image is not running (every outcome is present at 0 from boot).
- [ ] `mh_media_handler_releases_total` flat over 30m outside planned transfers (`trigger="planned_transfer"` is expected during a drain). `trigger="heartbeat_timeout", clients="present"` is a false declaration: MC declared this handler dead while it served people.
- [ ] `mh_media_meeting_teardowns_total{outcome="rejected_invalid_cause"}` increase over 30m = 0, AND no `reason="zero_heartbeat_interval"` WARN (target `mh.grpc.service`, message "Rejecting registration: heartbeat_interval_ms is 0") while `mh_grpc_requests_total{method="register_meeting",status="error"}` is non-zero. Either one means an MC below story 4 MC-B1 is in the fleet: see §Rollback, MH-2 coupling. The 0-interval refusal has NO dedicated series (the telemetry contract defines none; the generic `register_meeting` error series also carries every other registration error), so the WARN's `reason` field is the discriminator: search the logs for `reason="zero_heartbeat_interval"`.
- [ ] `mh_media_session_starts_total{outcome="started"}` increase over 30m **> 0** once test traffic is flowing (**the binding contract works end to end on this build**). This is the only gate in this checklist a MC/MH version skew can fail — every other one is green throughout a total media blackout. If it is zero while connections are being accepted, **stop and read the decline-share gate below before proceeding**; do not sign the deploy off on the other nine.
- [ ] `mh_media_session_starts_total` **decline share < 0.20** over 30m (run the query above). Breach ⇒ break down by `outcome` and follow `mh-incident-response.md` §Scenario 15, which partitions on *which service to open* before the label is read. **`mh_mc_notifications_total{status="success"}` above cannot cover this**: an MC image predating the `sender_id` field answers `acknowledged: true, sender_id: 0`, so delivery succeeds at 100% while every session declines.
- [ ] `sum(mh_active_connections) > 0` once test traffic is flowing (proof clients are connecting)
- [ ] `mc_participant_mh_status_total` **failed-share < 0.20** over 30m (R-60 client→MH media-plane health; run the canonical ratio query above). A breach means clients are reaching MC signaling but failing the MH media connection — triage per `mc-incident-response.md` §"Scenario 11: Media Connection Failures".
- [ ] No new MH alerts firing: `MHHighJwtValidationFailures`, `MHHighWebTransportRejections`, `MHWebTransportHandshakeSlow`, `MHMediaSessionDeclineRate`, `MHMediaSenderBindingOutOfRange`, `MHMediaSenderBindingConflict`. The last two fire on a **single occurrence** (no `for:` debounce — steady state is zero forever), so a tick against them means something; the first three are ratio alerts and need a sustained breach.
- [ ] No new MC alerts firing: `MCMediaConnectionAllFailed` (pages at >0.80 failed-share for 5m — the media-plane paging line above the 0.20 gate)

### 2-hour check

- [ ] WebTransport handshake success rate trend stable (no downward drift toward 95%)
- [ ] JWT validation success rate trend stable (no downward drift toward 99%)
- [ ] `mh_jwt_validations_total{token_type="media_dial",result="failure",failure_reason=~"expired|wrong_type"}` increase over the last 2 hours = 0 (the attacker-drivable `no_meeting_key|malformed|signature_invalid` are investigate-only, not gates)
- [ ] `mh_media_policy_applies_total{outcome=~"apply_failed|rejected_invalid|rejected_stale"}` increase over the last 2 hours = 0
- [ ] `mc_participant_mh_status_total` failed-share still < 0.20 over 2h (no upward drift toward the 0.80 `MCMediaConnectionAllFailed` paging line)
- [ ] No mh-service or mc-service pod restarts since deploy completed (`kubectl get pods -n dark-tower -l app=mh-service` — `RESTARTS` column should match pre-deploy baseline)
- [ ] Logs show no repeated error patterns related to WebTransport, JWT, or RegisterMeeting (cross-reference `mh-incident-response.md` Scenarios 2, 5, 10 if anything looks off)

```promql
# 2-hour ratio re-checks (same `[5m]` window as 30-min so the dashboard panel
# matches the existing alerts at infra/docker/prometheus/rules/mh-alerts.yaml;
# the trend stability check is "do these readings still match what we saw at
# 30-min", which is read off a panel duration, not the rate window).
sum(rate(mh_webtransport_connections_total{status="accepted"}[5m]))
/
sum(rate(mh_webtransport_connections_total[5m]))

sum(rate(mh_jwt_validations_total{result="success"}[5m]))
/
sum(rate(mh_jwt_validations_total[5m]))

# Cumulative-zero counters use the per-window increase
sum by(failure_reason) (increase(mh_jwt_validations_total{token_type="media_dial",result="failure"}[2h]))
sum(increase(mh_media_policy_applies_total{outcome=~"apply_failed|rejected_invalid|rejected_stale"}[2h]))

# Client-reported media-connection failed share over 2h (R-60; gate < 0.20).
# Same shape as the 30-min canonical query, window widened to [2h].
sum(increase(mc_participant_mh_status_total{state="failed"}[2h]))
/
clamp_min(sum(increase(mc_participant_mh_status_total{state=~"connected|failed"}[2h])), 1)
```

### 4-hour check

```promql
# WebTransport handshake P95 latency (track against handshake SLO trend).
# Uses `[5m]` to match the existing alert defined at
# infra/docker/prometheus/rules/mh-alerts.yaml § "MHWebTransportHandshakeSlow".
histogram_quantile(0.95,
  sum by(le) (rate(mh_webtransport_handshake_duration_seconds_bucket[5m]))
)
```

- [ ] All MH and MC alerts clear and stable (no flapping)
- [ ] `mh_webtransport_handshake_duration_seconds` P95 stable (not drifting upward toward an SLO boundary)
- [ ] WebTransport rejection rate steady (no upward trend in `mh_webtransport_connections_total{status="rejected"}` or `{status="error"}`)
- [ ] JWT failure rate steady, no new `failure_reason` label values appearing (cross-reference `mh-incident-response.md` §"Scenario 2: JWT Validation Failures" for the `failure_reason` taxonomy)
- [ ] No anomalous patterns in MH→MC notification failures (`mh_mc_notifications_total{status="error"}` rate flat)

### 24-hour check

This is the long-tail window where slow leaks show up — `media_dial` token-refresh breakage (`expired` rising), service-token JWKS eviction interacting with token rotation, MC↔MH connection-pool drift, gradual handshake-latency creep under sustained load. The 24-hour cadence is required by R-36 (the join-flow post-deploy precedent goes 15-min/1-hour/4-hour; this checklist extends to 24-hour because QUIC connection state is more long-lived than the join handshake).

```promql
# Cumulative coordination-failure counts since deploy (target: 0).
# The policy-apply arm matters most at this tier: the aggregate egress-edge
# bound is consumed by finished meetings over uptime, so `apply_failed` from
# that cause surfaces at the 24-hour window rather than at 30 minutes
# (mh-incident-response.md Scenario 27).
sum by(failure_reason) (increase(mh_jwt_validations_total{token_type="media_dial",result="failure"}[24h]))
sum(increase(mh_media_session_starts_total{outcome="declined_pending_cap"}[24h]))
sum(increase(mh_media_policy_applies_total{outcome=~"apply_failed|rejected_invalid|rejected_stale"}[24h]))

# Client-reported media-connection failed share over 24h (R-60; gate < 0.20).
sum(increase(mc_participant_mh_status_total{state="failed"}[24h]))
/
clamp_min(sum(increase(mc_participant_mh_status_total{state=~"connected|failed"}[24h])), 1)

# 24-hour averaged success rates — should still match 30-min readings
sum(rate(mh_webtransport_connections_total{status="accepted"}[24h]))
/
sum(rate(mh_webtransport_connections_total[24h]))

sum(rate(mh_jwt_validations_total{result="success"}[24h]))
/
sum(rate(mh_jwt_validations_total[24h]))

# Latency-trend slow-leak checks — additional (beyond R-36).
# Catches gradual P95 drift before the rejection counters fire:
# session-actor lag on the admission key lookup, QUIC connection-pool
# fragmentation, or MC→MH RegisterMeeting RPC slowdown (which delays MC's
# register-before-token release of dial tokens).
# Trailing `[1h]` rate means this reads "P95 over the last hour, evaluated
# at the 24h mark".
histogram_quantile(0.95,
  sum by(le) (rate(mh_webtransport_handshake_duration_seconds_bucket[1h]))
)
histogram_quantile(0.95,
  sum by(le) (rate(mc_register_meeting_duration_seconds_bucket[1h]))
)
```

- [ ] `mh_jwt_validations_total{token_type="media_dial",result="failure",failure_reason=~"expired|wrong_type"}` increase over 24h = 0 (a sustained `expired` is the only sign MC's token refresh push is broken; `no_meeting_key|malformed|signature_invalid` are attacker-drivable and investigate-only)
- [ ] `mc_participant_mh_status_total` failed-share still < 0.20 over 24h (catches a slow media-plane regression — MH-edge reachability or TLS drift — that stays under the paging line but degrades a growing share of clients)
- [ ] 24-hour averaged WebTransport handshake success rate still >95%
- [ ] 24-hour averaged JWT validation success rate still >99% (catches slow token-refresh, clock-drift or service-token JWKS regressions that don't show up at 30-min)
- [ ] No upward trend in WebTransport rejection rate over the past 24h
- [ ] No new `MHHighJwtValidationFailures` flapping pattern across the day-long window
- [ ] `mh_active_connections` follows expected diurnal/load pattern (no clamping at 0, no unexplained spikes)
- [ ] *Additional (beyond R-36)*: WebTransport handshake P95 trailing-1h trend is flat (slow-leak detection — admission key-lookup lag or connection-pool drift)
- [ ] *Additional (beyond R-36)*: `mc_register_meeting_duration_seconds` P95 trailing-1h trend is flat (leading indicator for `no_meeting_key` and slow first joins; see `crates/mc-service/src/observability/metrics.rs::record_register_meeting`)

#### Story 4 MH replacement: the 24-hour watch (ADR-0039)

Run after any MH, MC or GC deploy of story 4 or later, and after any roll that drained MHs. Every
line is pod- or fleet-level; none carries a meeting or handler identity.

```promql
# 1. No migration timed out (the drain-shed reading) or found no capacity. Expected UNOBSERVED (0).
#    Non-zero: mc-incident-response.md Scenario 26 (timed_out) / Scenario 25 (no_capacity).
sum by (trigger, outcome) (increase(mc_media_handler_migrations_total{outcome=~"timed_out|no_capacity"}[24h]))

# 2. Planned transfers completed ~= the meetings that were on the rolled MHs (read the old MHs'
#    meeting counts before the roll; each rolled MH's final "Drain finished" log line should read
#    exit_reason=empty; exit_reason=deadline with shed_completed=false is an MH defect, see
#    §Meetings shed at the drain deadline). Meetings may move twice when every MH rolls.
sum(increase(mc_media_handler_migrations_total{trigger="planned_transfer", outcome="completed"}[24h]))

# 3. No meeting is awaiting a handler. Expected 0 on every MC pod (paged by
#    MCMediaMeetingsAwaitingHandler).
max(mc_media_meetings_without_handlers)

# 4. GC registrations: address_conflict FLAT; superseded only at crash restarts (match="both").
#    Superseded with no crash, or any unknown_handler: gc-incident-response.md Scenario 14.
sum by (outcome, match) (increase(gc_mh_registrations_total{outcome=~"address_conflict|superseded"}[24h]))
sum(increase(gc_mh_load_reports_total{outcome="unknown_handler"}[24h]))

# 5. Client dials declined / wrong_handler near zero (a share of all dials).
#    declined sustained: mh-incident-response.md Scenario 24.
sum by (outcome) (increase(dt_client_mh_connection_total{outcome=~"declined|wrong_handler"}[24h]))
  / scalar(sum(increase(dt_client_mh_connection_total[24h])))

# 6. Owner-silence releases appear ONLY ~15 min (MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS) after an
#    MC exit that did not release its meetings (crash/OOM/SIGKILL, or a rollout whose teardowns were
#    cut off), clients="none"; a graceful MC rollout releases via EndMeeting and leaves ~0 here.
#    clients="present", or releases with no such MC exit before them: mh-incident-response.md Scenario 26.
sum by (clients) (increase(mh_media_handler_releases_total{trigger="owner_silence"}[24h]))
```

```bash
# 7. The pool: at least B serving, at least one free slot (the next upgrade needs it).
./infra/kind/scripts/mh.sh list --json | jq '{baseline,
  serving: [.slots[] | select(.state=="serving")] | length,
  free:    [.slots[] | select(.state=="free")]    | length,
  stale:   [.slots[] | select(.stale)]            | length,
  stuck:   [.slots[] | select(.terminating_past_grace)] | length}'
# Expect serving >= baseline, free >= 1, stale == 0, stuck == 0.
```

#### Story 3 video: the 24-hour watch list, in the order things rise first

This list is the single home for the watch-list queries. `mc-deployment.md` points here and lists
only its MC-side items. Read the items in this order, because an earlier item usually explains a
later one. Every query is pod-level or fleet-level, with no meeting, participant, sender or stream
identity.

```promql
# 1. Transport contract mismatch -- both EXPECTED AT ZERO. Non-zero: §Mixed-Transport Rollback Hazard.
sum(increase(mc_media_policy_pushes_total{outcome="transport_mode_mismatch"}[24h]))
sum(increase(mh_media_policy_applies_total{outcome="rejected_transport_inconsistent"}[24h]))

# 2. Admission rejection ratio vs its threshold gauge (per pod; MH Scenario 18)
mh_media_stream_admission_rejection_ratio
mh_media_stream_admission_rejection_ratio_threshold

# 3. Backlog and memory: backlog in use against the pod's charge bound (cap x stream ceiling),
#    then memory (MH Scenario 21). In-use is the CHARGE, not memory.
max by (instance) (mh_media_egress_stream_backlog_bytes)
max by (instance) (mh_media_egress_stream_backlog_limit_bytes * mh_media_egress_stream_ceiling)
container_memory_usage_bytes{container="mh-service"} / container_spec_memory_limit_bytes{container="mh-service"}   # MHHighMemory's ratio; limit reaches MH as MH_POD_MEMORY_LIMIT_BYTES

# 4. Pending edges: count, and oldest age against the min keyframe interval that scales A3 (MH Scenario 22)
sum(mh_media_edges_pending)
max(mh_media_edge_pending_oldest_seconds)
max(mc_media_video_keyframe_min_interval_seconds)

# 5. Fleet subscriber_backlog reset ratio (MH Scenario 21; alert A2)
sum(rate(mh_media_group_resets_total{reason="subscriber_backlog"}[1h]))
  / clamp_min(sum(rate(mh_media_group_starts_total{direction="egress"}[1h])), 1e-9)

# 6. Ingress group starts per source vs 1 / min interval (MH Scenario 20; alert A1)
sum(rate(mh_media_group_starts_total{direction="ingress"}[1h])) / clamp_min(sum(mh_media_stream_sources_declared), 1)
1 / max(mc_media_video_keyframe_min_interval_seconds)

# 7. Recovery-request outcomes (MH Scenario 20 arm c)
sum by (outcome) (increase(mh_media_recovery_requests_received_total{outcome=~"duplicate|stale|counter_ahead|source_mismatch"}[24h]))

# 8. MH server_muted drops (MH Scenario 19 video arm)
sum(rate(mh_media_frames_dropped_total{direction="ingress",reason="server_muted"}[1h]))

# 9. MC policy-push rate under mute churn (R-17 bounds it)
sum(rate(mc_media_policy_pushes_total[1h]))
sum(rate(mc_media_mute_requests_total[1h]))
# ...and the client-mute ROSTER fan-out it now also drives (story 3 R-15 fix; paced
# per meeting, awaiting_token = indicators lagging, never lost BY THE BOUND; MC runbook counter 4)
sum by (outcome) (rate(mc_media_client_mute_fanouts_total[1h]))

# 2026-10-26 (series identity, not traffic): client per-kind series carry content_kind beside media_kind; "main" = mic/camera (no screen share yet).
# 10. Client video decode drops (MC Scenario 22; alert A6)
sum(rate(dt_client_media_decoder_errors_total{media_kind="video", content_kind="main"}[1h]))
  / clamp_min(sum(rate(dt_client_media_frames_accepted_total{media_kind="video", content_kind="main"}[1h])), 1e-9)

# 11. Unfulfilled video slots: the p95 (A9) is the check (MC Scenario 23). The gauge is ONE
#     browser's last value (single-writer), not a fleet count; never read it as healthy at 0.
histogram_quantile(0.95, sum by (le) (rate(dt_client_media_slot_unfulfilled_duration_ms_bucket{media_kind="video", content_kind="main"}[1h])))
max by (media_kind, content_kind) (dt_client_media_slots_unfulfilled{media_kind="video", content_kind="main"})

# 12. A client VIDEO series is present in Prometheus at all (R-29). Empty = the client pipe is dead.
#     Empty can ALSO mean content_kind was stripped (GC MEDIA_DATAPOINT_EXTRA / collector keep_keys).
count(dt_client_media_frames_received_total{media_kind="video", content_kind="main"})
```

- [ ] 1. MC `transport_mode_mismatch` and MH `rejected_transport_inconsistent` are both **zero**.
  Non-zero means a component is on the wrong side of the cutover, so work
  [§Mixed-Transport Rollback Hazard](#mixed-transport-rollback-hazard) before anything else.
- [ ] 2. The MH admission rejection ratio is below its threshold gauge on every pod
  ([MH Scenario 18](mh-incident-response.md#scenario-18-media-egress-budget-exhaustion)).
- [ ] 3. MH backlog and memory are in bounds. Backlog in use (`mh_media_egress_stream_backlog_bytes`)
  stays below the pod's charge bound (`mh_media_egress_stream_backlog_limit_bytes` ×
  `mh_media_egress_stream_ceiling`) and returns toward 0 as meetings end (sampled every 10 s, so
  expect step changes, not a smooth line). Memory
  vs `MH_POD_MEMORY_LIMIT_BYTES` stays well under `MHHighMemory`'s threshold, because startup validated
  cap × streams against that limit ([MH Scenario 21](mh-incident-response.md#scenario-21-slow-video-subscriber-stream-credit-stall)).
- [ ] 4. `mh_media_edges_pending` follows joins and returns to near zero.
  `mh_media_edge_pending_oldest_seconds` stays well under A3's threshold
  ([MH Scenario 22](mh-incident-response.md#scenario-22-video-slot-stuck-pending)). A rising
  oldest age is a missing-event bug, never a slow retry.
- [ ] 5. The fleet `subscriber_backlog` reset ratio is well under A2's threshold (MH Scenario 21). This is the leading
  indicator for egress exhaustion.
- [ ] 6. Ingress group starts per source stay well under 1 / min interval, except for a burst right
  after an MH roll, which is expected ([MH Scenario 20](mh-incident-response.md#scenario-20-video-keyframe-storm) arm a).
- [ ] 7. Recovery-request outcomes: `duplicate` and `stale` may be non-zero (shared loss). A
  sustained `counter_ahead` or `source_mismatch` is a client or contract fault.
- [ ] 8. MH `server_muted` drops. **Flat under an applied mute is the healthy state**: a compliant
  client stops capture when its directive is withdrawn. A brief blip at mute onset (frames in
  flight before the withdrawal lands) is expected. A SUSTAINED rise means a client is still
  sending after withdrawal. MH is holding the line, but the device is still capturing, so work the
  "camera light still on" sub-arm via `mc_media_send_directive_withdrawals_total{reason="server_muted"}`
  ([MH Scenario 19](mh-incident-response.md#scenario-19-server-mute-not-taking-effect-at-ingress) video arm).
- [ ] 9. The MC policy-push rate under mute churn stays bounded (R-17) and does not track the
  mute-request rate one-for-one.
- [ ] 10. *(Only meaningful if item 12 holds: confirm item 12 before reading this as green.)*
  The client video decode-error ratio is well under A6's threshold
  ([MC Scenario 22](mc-incident-response.md#scenario-22-client-video-decode-failures)).
- [ ] 11. *(Only meaningful if item 12 holds: confirm item 12 before reading this as green.)*
  The `dt_client_media_slot_unfulfilled_duration_ms` p95 is well under A9's threshold. It is
  observed on exit only, so it lags. The `dt_client_media_slots_unfulfilled` gauge is one browser's
  last value, so a zero proves nothing
  ([MC Scenario 23](mc-incident-response.md#scenario-23-client-video-slot-unfulfilled)).
- [ ] 12. **A client video series is present in Prometheus at all** (R-29). An empty result is not
  "no problems". A dead client pipe leaves every client alert (A5, A6, A9) green. Work
  `gc-deployment.md` §When the client series go quiet.

### Rollback criteria

Trigger an immediate rollback if any of the following hold (verbatim from user story §operations):

- `mh_webtransport_connections_total` non-accepted ratio > 10% sustained for 10 minutes. The `and sum(rate(...)) > 0` guard prevents phantom rollbacks when there is no traffic (without it, a single rejected connection during low-traffic periods would compute `A / 0 = +Inf > 0.10` and fire). Mirrors the pattern at `infra/docker/prometheus/rules/mh-alerts.yaml § "MHHighWebTransportRejections"`.

  > **READ THIS BEFORE ACTING ON THIS CRITERION. It has a cause for which rolling MH back is the WRONG action, and the rollback will look like it worked.**
  >
  > This matcher is `{status!="accepted"}`, which is **wider than the alert it mirrors** — `MHHighWebTransportRejections` matches `{status="rejected"}` only. The extra bucket is `error`, and since the `sender_id` binding contract landed, a **declined media session is a deliberate, fail-closed, counted refusal** that MH is *supposed* to perform. Check `mh_media_session_starts_total{outcome="declined_mc_unavailable"}` **before** rolling back:
  >
  > - **Climbing ⇒ the fault is MC, and this criterion is reporting MH doing its job.** Rolling MH back removes the component that reports the problem: declines stop, the ratio recovers, this criterion goes green, and **media is still dead with every panel healthy.** The rollback *self-certifies*. Fix MC; leave MH forward.
  > - **Flat, with `declined_no_sender_binding` climbing instead ⇒ version skew**, MH new against an old MC. Rolling MH back *is* correct here — but so is rolling MC forward, and §Cross-service ordering is the authority on which.
  > - **Both flat ⇒ a genuine capacity, TLS or listener fault.** This criterion means what it always meant; roll back.
  >
  > **The general hazard, stated because the next signal routed into a rollback gate will have it too**: a gate whose remedy removes the reporter cannot distinguish "fixed" from "silenced". Whenever a fail-closed, deliberately-counted outcome feeds an automatic rollback rule, the rule inverts under exactly the fault it exists to catch. Ask what the *absence* of the signal would mean after the remedy, not just what its presence means now.

  ```promql
  (
    sum(rate(mh_webtransport_connections_total{status!="accepted"}[10m]))
    /
    sum(rate(mh_webtransport_connections_total[10m]))
  ) > 0.10
  and
  sum(rate(mh_webtransport_connections_total[10m])) > 0
  ```

- `mh_jwt_validations_total` failure ratio > 20% sustained for 5 minutes:

  ```promql
  (
    sum(rate(mh_jwt_validations_total{result="failure"}[5m]))
    /
    sum(rate(mh_jwt_validations_total[5m]))
  ) > 0.20
  and
  sum(rate(mh_jwt_validations_total[5m])) > 0
  ```

- `mh_media_session_starts_total` decline share > 20% sustained for 10 minutes. **This is the only rollback criterion a MC/MH version skew trips**; the three above are green throughout a total media blackout. Same 0.20 as the 30-minute gate and as `MHMediaSessionDeclineRate`, so all three move together. Triage per the note on the first criterion above **before** acting — a decline share can mean "roll MH back" (skew) or "do NOT roll MH back, fix MC" (MC outage), and the `outcome` breakdown is the only thing that separates them.

  ```promql
  (
    sum(rate(mh_media_session_starts_total{outcome!="started"}[10m]))
    /
    sum(rate(mh_media_session_starts_total[10m]))
  ) > 0.20
  and
  sum(rate(mh_media_session_starts_total[10m])) > 0
  ```

- A `media_dial` admission rejection for `expired` or `wrong_type` that is genuinely SUSTAINED for 10 minutes (non-zero in every minute of the window, so a single blip right after the rollout does not trigger it). Only these two reasons need a token signed with the meeting's key, so an unauthenticated peer cannot pull this trigger: `expired` is a skew/refresh defect, `wrong_type` a token-confusion defect, and either means clients holding valid MC credentials cannot get media on this build. **Never roll back on `no_meeting_key`, `malformed` or `signature_invalid`**: an unauthenticated peer drives them with forged tokens (they are decided before or at the signature check), and an MH restart moves `no_meeting_key` on its own — investigate them (Scenario 24; correlate `no_meeting_key` with `mc_register_meeting_total{status="error"}`), do not roll back on them:

  ```promql
  min_over_time(sum(rate(mh_jwt_validations_total{token_type="media_dial",result="failure",failure_reason=~"expired|wrong_type"}[1m]))[10m:1m]) > 0
  ```

The 20%/5m JWT floor is intentionally looser than the existing `MHHighJwtValidationFailures` warning alert (which fires at >10%/5m, see `infra/docker/prometheus/rules/mh-alerts.yaml`). The alert is for "investigate"; this rollback floor is for "abort the deploy regardless of cause". Do not tighten the rollback floor to alert thresholds — that conflates investigation with rollback.

```bash
# Rollback command (mh-service). MH is a POOL of per-slot Deployments `mh-s<k>`
# (ADR-0039 §7), created by infra/kind/scripts/mh.sh from the `mh-template`
# ConfigMap. They have NO rollout history, so `kubectl rollout undo` has no MH
# equivalent; there is also NO Deployment named `mh-service` (NotFound).
#
# WITHIN THE v3 ERA ONLY (both builds contain story 3, or neither does). Across
# the story-3 cutover an MH-only rollback silences all audio: roll MH, MC, the SDK
# bundle and the config back together -- see "Story 3 cutover" above.
# If <previous-good-commit> predates the slot pool (story 4 I-2), see "ROLLING ACROSS THE
# SLOT-POOL CHANGE" (§Deployment Procedure) first: helper rebuild + cluster recreate.
git checkout <previous-good-commit> && ./infra/kind/scripts/deploy.sh   # re-renders mh-template, runs mh.sh upgrade
./infra/kind/scripts/mh.sh list --json | jq '[.slots[] | select(.stale)] | length'   # 0 = every MH on the rolled-back revision

# `mh.sh upgrade` replaces EVERY stale MH (serially, start-new-then-drain-old), so
# there is no split-version pair once it returns OK.

# Meetings MIGRATE as in a normal upgrade: each old MH drains on SIGTERM and MC
# moves its meetings make-before-break (a small blip, no rejoin; see "Rollout With
# Media Flowing"). MH state is in-memory only, so no data migration or auth-state
# cleanup is required: a pure binary replacement. No database schema change.
```

#### Cross-service ordering: MC and MH are coupled by the sender_id binding contract

> **Scope (corrected 2026-10-21, story 3 OPS-A, R-25): this section binds ONLY against builds that
> predate the `sender_id` contract.** Every build that contains story 3 sets the field, so within
> the v3 era this section imposes no order. Its "forward MC first / back MH first" rule is
> **superseded for the story-3 cutover** by
> [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback): forward
> config → MH → MC → SDK, and rollback across the cutover is all components together. A reader who
> applied this section's "MC first" to the story-3 deploy would put a video-emitting MC in front of
> a story-2 MH, and that MH rejects the meeting's whole registration, audio included. A reader who
> applied "back: MH first" across the cutover would roll MH alone onto a pre-v3 build, which drops
> every v3 frame as `unknown_version`. Both are total, not partial. The text below is kept
> unchanged for pre-story-3 history.

Since `NotifyParticipantConnectedResponse` gained `sender_id`, **MC and MH are a
two-sided contract and the deploy order is forced.** The field is a bare `uint32`,
not `optional`, so an MC that does not set it is indistinguishable on the wire from
an MC that answered `0` — and `0` is the reject value. That makes every skew
fail-closed, which is correct, but it also makes it **total** rather than partial.

- **Forward: MC FIRST, then MH.** A new MH against an old MC decodes the absent
  field as `0` and **declines every media session**. That is a total media outage
  for the skew window, not a degradation.
- **Backward: MH FIRST, then MC.** The reverse order, for the same reason.

This pair sits inside a three-service order since story 2 task 12: **forward
GC → MC → MH; rollback MH → MC → GC** (`mc-deployment.md` §Coordination). GC
goes before MC because an MC that ends meetings needs GC's revive of an ended
assignment. Where any other **pre-story-3** ordering note appears to conflict
with this section — including the `EndMeeting` rollout-order note below, written
for the release that introduced the RPC — **this section wins**: its skew is a
total blackout, theirs a counted degradation. For the story-3 cutover the
precedence is reversed: the story-3 cutover section wins over this one (scope
note above). Story 3 makes no GC change, so GC is not part of that cutover.

> **DO NOT roll MC back alone after this contract has landed.** `kubectl rollout
> undo deployment/mc-0` returns MC to a binary that never sets `sender_id`, so a
> still-new MH declines **everything**. Rolling MC back is a **total media
> blackout**, not a mitigation.
>
> This is the **second instance of one mechanism** in this runbook pair. The first
> is the `no_applied_generation` carve-out in
> [`mc-deployment.md`](mc-deployment.md) §"Post-Deploy Monitoring Checklist: MC↔MH
> Coordination" — rolling MC back there returns it to `policy_generation: 0`
> registrations, which MH installs nothing for. Same shape, same wrong instinct,
> same remedy: **roll MH, not MC.** Both are recorded because a reader who has to
> infer the second from the first at 3am will do the intuitive thing.

**Symptom if you get the order wrong**: `mh_media_session_starts_total{outcome="declined_no_sender_binding"}`
at ~100% of attempts, with `mc_media_sender_binding_responses_total` **absent** on
MC (an MC image predating the contract does not export that series at all). See
[`mh-incident-response.md` Scenario 15](mh-incident-response.md#scenario-15-media-sessions-declining--no-sender-binding)
Step 2.

**In a devloop Kind cluster, a stale image on either side is the single most likely
cause** of a `declined_no_sender_binding` spike — `dev-cluster deploy` rebuilds
every image and converges both from the one environment root, which is why Layer 7
runs it on every gate rather than patching one service.

#### MH's media path now depends on MC's gRPC availability, and the wait is ~48s

Since the participant → `sender_id` binding contract landed,
`NotifyParticipantConnected` is a **blocking precondition** for a media session
rather than a fire-and-forget ack: MC's response carries the ordinal MH binds the
connection's media route to. When MC is unreachable, MH exhausts the MC client's
retry budget before declining and closing the connection.

The budget is `MC_CONNECT_TIMEOUT` 5s + `MC_RPC_TIMEOUT` 10s per attempt,
`MAX_RETRY_ATTEMPTS` 3, with 1s and 2s backoff between them
(`crates/mh-service/src/grpc/mc_client.rs`) — **~48s worst case**, plus bounded
jitter before the close.

**Do not shorten this to make connects fail faster.** It is functioning as an
accidental **rate limiter on the reconnect herd**. MH now sends the retryable
`MC_UNAVAILABLE` close code (ADR-0039 §7; `mh-incident-response.md` §Close codes), but
the client only acts on it from story 4 task C1; until then it retries on its own
cadence against a down MC, and cutting the budget to ~10s would multiply the retry rate
roughly 5× against the service that is already the bottleneck. A fast fail is only
correct once the client backs off on the code, and **the deadline and the client-side
handling of the close code are one decision, not two** — keep the budget until C1 ships. The jitter is the complementary
control and acts on a different variable: it spreads the *phase* of each wave, it
does not bound the *rate*.

**What an operator sees during an MC outage.** Connections are accepted, held
~48s, then closed. `mh_media_session_starts_total{outcome="declined_mc_unavailable"}`
climbs — that is the positive signal, and it is the one to read;
`mh_mc_notifications_total{event_type="connected",status="error"}` shows the same
cause at *attempt* granularity (3 retries there = 1 decline here). Note the two
known blind spots: connections sitting in the wait count against
`MH_MAX_CONNECTIONS`, and the wait lands **after**
`mh_webtransport_handshake_duration_seconds` is recorded, so **a 48s media-connect
stall reads as a healthy sub-second handshake**. The second is filed rather than
fixed — see `docs/TODO.md`.

**A brief `declined_mc_unavailable` bump during an MC rolling deploy is expected**:
MC gates readiness on `httpGet /ready` port 8081 while this call is gRPC on 50052,
so a Ready-but-not-yet-serving window is normal. Sustained past the rollout is not.

Full triage: [`mh-incident-response.md` Scenario 15](mh-incident-response.md#scenario-15-media-sessions-declining--no-sender-binding).

#### Rollback ordering: the image may roll back alone, the manifests may not

MH reads a set of **required** environment variables (see
[Required environment keys](#required-environment-keys); stated without a count,
because story 2 grew the set and a restated count is what went stale). That makes the image
and the manifests orderable rather than independent:

- **Forward — manifests, then image.** Already satisfied: the ConfigMap keys
  landed ahead of the code that requires them, so the tree was never in a state
  where a running image demanded a key no manifest supplied.
- **Backward — the image may roll back alone.** This is the normal rollback and
  the tree-revert + `deploy.sh` (`mh.sh upgrade`) above is the whole of it. Older MH
  code ignores environment variables it does not read, so extra keys are inert.
  **Except across the story-3 cutover** (corrected 2026-10-21, R-25). An MH
  image rolled back alone to a pre-story-3 build drops every v3 frame as
  `unknown_version` and so silences all audio. There, MH, MC and the SDK roll
  back together:
  [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback).
  "The image may roll back alone" holds within the v3 era, one version back.
- **Backward — the manifests must NOT roll back alone.** Reverting the ConfigMap
  to an earlier state while the new image is running strips variables that image
  requires (the ADR-0036 §1 transport parameters, and since story 2 the
  egress-budget chain and the four §8 policy bounds). `Config::from_env()` fails, **both** pods enter
  `CrashLoopBackOff`, and MH accepts no connections at all.

  That last case is **not a media-only degradation**: with no MH, no new meeting
  can start (GC cannot place it) and media is dead in every in-progress meeting.
  Joins into already-assigned meetings still return 200 from GC (R-6) but carry
  no media, so the outage is partly silent. **Page, do not ticket.** If you must
  revert the ConfigMap, revert the image in the same action.

> **Do not deploy MH with `kubectl apply -f`.** `MH_TERMINATION_GRACE_SECONDS`
> is not a ConfigMap key: it is written into each Deployment's env at build time
> by the kustomize `replacements:` block in
> `infra/services/mh-service/kustomization.yaml`, from **the template's own**
> `spec.template.spec.terminationGracePeriodSeconds`. The literal checked into
> `deployment.yaml` (the MH template) is a `"0"` sentinel. `kubectl apply -f` bypasses the
> replacement and applies the sentinel verbatim — and because `0` is not a valid
> grace, **the MH refuses to start**. Deploy MH only through `deploy.sh` (the root render stores
> the template; `mh.sh` instantiates it), never `kubectl apply` of the MH base.
>
> That refusal is deliberate: a sentinel that reached a running pod silently
> would give MH a drain window nobody chose, which is the failure the derivation
> exists to prevent. Failing to start is the safe reading of an invalid value.

If the deploy bundled MC changes alongside MH (e.g. an MC-side `RegisterMeeting` client revision), also roll back MC:

```bash
# NOT the same shape as MH: MC is two per-instance Deployments, `mc-0` and `mc-1`,
# which DO have rollout history (MH's per-slot pool does not; its rollback is the converge above).
# There is no Deployment named `mc-service` — that string is a Service, a PDB,
# a NetworkPolicy, a ServiceMonitor and a *container* name, which is the trap.
kubectl rollout undo deployment/mc-0 -n dark-tower
kubectl rollout undo deployment/mc-1 -n dark-tower
```

See `docs/runbooks/mc-deployment.md` §"Post-Deploy Monitoring Checklist: MC↔MH Coordination (RegisterMeeting + Notifications)" for the MC-side perspective on the same checklist.

---

## Required environment keys

MH refuses to start if any of these is missing or invalid. There is no default
for any of them: a value nobody chose, running forever because nothing failed,
is the defect this list exists to prevent.

**Story 3's keys (marked *story 3*) work in two layers.** The MH template holds hard refs to
them, so an absent key is a `CreateContainerConfigError` (kubelet, empty logs) **today**. MH's own
refusal to start on a missing or out-of-bounds value arrives with the task named in each row:
**the MH-A2 rows (`MH_STREAM_OPENS_PER_CONNECTION_PER_SEC`, `MH_EGRESS_STREAM_BACKLOG_BYTES`,
`MH_STREAM_MID_FRAME_STALL_MS`, `MH_POD_MEMORY_LIMIT_BYTES`) are enforced by the current image**.
MH-B adds no key: keyframe and recovery requests are event-driven, once per (source stream,
counter), with no retry, aggregation window or rate limit (story 3 amendment 4). The cutover order that lands these keys before
the images is in [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback).

The **Enforced by** column is the load-bearing one. Several keys begin `MH_MAX_`
and mean unrelated things — the transport bound, the connection guard, the
retired stream count below, (since story 2) the registered-meeting cap and the
ADR-0036 §8 policy bounds, and (since story 3) the source-stream bound; the layer that enforces
a bound is what tells them apart, and it is also what tells you where to look
when one trips. (Stated without a count deliberately: a restated count here is
what this story's configuration task found false.)

| Key | Source | Kind value | What it bounds — and **who enforces it** |
|---|---|---|---|
| `MH_MAX_CONCURRENT_UNI_STREAMS` | ConfigMap `mh-service-config` | `64` | How many unidirectional QUIC streams a **peer** may have open toward MH. **Enforced by quinn**, inside MH's process, at stream-open. Ingress only — it does not bound MH's egress, which the subscriber's own advertised limit does. A peer at the limit **stalls** (QUIC withholds stream credit) rather than MH rejecting, so there is **no MH-side metric for it**: diagnose from the publisher, not from an MH dashboard. |
| `MH_DATAGRAM_BUFFER_AUDIO_FRAMES` | ConfigMap `mh-service-config` | `32` | The QUIC datagram **send** buffer, per connection, expressed in **frames of 20 ms Opus** and converted to bytes once at startup. **Enforced by quinn.** A latency ceiling, not a capacity guarantee — quinn's unchosen default is ~1 MiB, i.e. roughly 87 seconds of queued audio on a realtime path. (`config.env` says ~93 s for the same default: identical arithmetic, differing only in the assumed frame size — ADR-0036 §1's rounded ~225 B versus the 240 B the code sums from the v3 wire format. Neither is wrong; do not reconcile them by editing one to match.) Must stay strictly **above** MH's own application-level egress queue bound, or MH refuses to start. |
| `MH_KEEPALIVE_INTERVAL_MS` | ConfigMap `mh-service-config` | `2000` | QUIC connection-level keepalive. **Enforced by quinn.** This is what refreshes the NAT binding of a **muted** participant, who by definition sends no media — without it an intermediary can reap the path and unmute is not instantaneous. Validated at startup to sit at or below one third of `MH_MAX_IDLE_TIMEOUT_MS` (next row), so one lost keepalive is not fatal; the shipped 2000 / 6000 pair sits EXACTLY on that wall, so lower both together or MH refuses to start. Also the browser's first-redial floor: `MH_KEEPALIVE_FLOOR_MS` in `packages/sdk-core/src/config/clientConfig.ts` must equal it (pinned by `scripts/guards/simple/validate-keyframe-floor-sync.sh`). |
| `MH_MAX_IDLE_TIMEOUT_MS` *(story 4 MH-3)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` (`6000`) | MH's QUIC `max_idle_timeout` (ADR-0039 §7). **Enforced by quinn.** How a client notices a **silently** dead MH: with no app-level keepalive the browser's `WebTransport.closed` fires once nothing arrived for this long. **Relationships:** ≥ 3 × `MH_KEEPALIVE_INTERVAL_MS` (startup refuses otherwise), and **equal to MC's N** (`MC_MH_HEARTBEAT_TIMEOUT_MS`, `infra/services/mc-service/config.env`): MC's client-loss evidence at a Dead declaration is interpretable only when the two match, so retune them together (a Layer-4 test and env-test 01 fail on drift). Bounds `1000..=30000` ms (30000 = MC's largest legal N; out of range refuses to start; REQUIRED, no code default). Replaces the retired compile-time 30 s constant. Published as `mh_media_transport_idle_timeout_seconds`, read beside `mc_media_handler_heartbeat_deadline_seconds`. |
| `MH_MAX_CONNECTIONS` | ConfigMap `mh-service-config` | `500` | Maximum concurrent WebTransport connections. **Enforced by mh-service itself**, at accept, before allocating handler resources. A **resource-exhaustion guard, never a capacity figure, never advertised to GC.** It sits far above expected peak, so rejections attributed to it mean a connection **flood or leak** — not demand that has outgrown the deployment. Scaling out is the wrong response. Visible as `mh_webtransport_connections_total{status="rejected"}`. |
| `MH_TERMINATION_GRACE_SECONDS` | **Not a ConfigMap key** — written into each Deployment's env at build time by the kustomize `replacements:` block | `35` | The pod's own termination grace, from which MH derives its **planned drain** (ADR-0039 §7): MH keeps forwarding for `grace − 5 s` after SIGTERM (30 s at 35), with no cap, so **raising it lengthens every drain, upgrade and node maintenance**, and how long a terminating pod holds its hostPort slot. **Enforced by mh-service** at startup (it refuses to start if the grace leaves no room for the 5 s shutdown margin). **Never hand-type this.** It is derived from that instance's own `spec.template.spec.terminationGracePeriodSeconds`, so the two cannot drift; the literal in the deployment file is a `"0"` sentinel. |
| `MH_EGRESS_BUDGET_BPS` | ConfigMap `mh-service-config`; Kind value from `infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml` | the patch (the base `config.env` value is a deliberately unsized placeholder) | Egress bandwidth budget, **bits** per second. A **capacity** figure: MH derives ONE egress stream ceiling from it (budget ÷ the heavier per-stream cost), **enforces it at stream admission** (`rejected_stream_ceiling`), **advertises it to GC as `max_streams`** (placement stays soft), and publishes it as `mh_media_egress_stream_ceiling`. MH refuses to start if the ceiling is below 2 (remedy: RAISE this key; never lower the floor) or above `MH_MAX_TOTAL_EGRESS_EDGES`. **Not a kill switch** — see [Operator levers](#operator-levers-for-media-video-off-and-nothing-else). Exhaustion: `mh-incident-response.md` Scenario 18. |
| `MH_EGRESS_REJECTION_RATIO_THRESHOLD` | ConfigMap `mh-service-config` | `config.env` | The ONE threshold for the admission rejection ratio, `0.0..=1.0`. **Read by** mh-service's debugging WARN and — through the `mh_media_stream_admission_rejection_ratio_threshold` gauge, never as a PromQL literal — by `MHMediaEgressBudgetExhausted`. Tuning it to quiet that alert is the wrong response. |
| `MH_MAX_REGISTERED_MEETINGS` | ConfigMap `mh-service-config` | `config.env` | Registration cap — a **resource-exhaustion guard, never capacity, never advertised to GC.** Enforced by mh-service when a NEW meeting registers; refusals count as `mh_media_policy_applies_total{outcome="rejected_meeting_cap"}`. `0` and values above its hard ceiling in code refuse to start. Raising it only postpones a leak (Scenario 18 Arm C). |
| `MH_MAX_EGRESS_STREAMS_PER_MEETING` | ConfigMap `mh-service-config` | `config.env` | ADR-0036 §8 pre-allocation bound on ONE registration. Enforced by mh-service before allocation; a registration exceeding it is refused **whole** as `rejected_invalid`. Resource guard, never capacity. |
| `MH_MAX_CANDIDATE_SOURCES_PER_EGRESS` | ConfigMap `mh-service-config` | `config.env` | §8 pre-allocation bound, same enforcement and refusal as the row above. |
| `MH_MAX_TOTAL_EGRESS_EDGES` | ConfigMap `mh-service-config` | `config.env` | Aggregate installed-edge **backstop**. Enforced by mh-service at apply (`apply_failed`, `reason=total_egress_edge_cap_exceeded` on the WARN). MH refuses to start with the stream ceiling above it, so the ceiling always binds first; reaching this means the ceiling did not bind. |
| `MH_POLICY_APPLY_TIMEOUT_MS` | ConfigMap `mh-service-config` | `config.env` | How long a registration waits for the session actor to apply its policy; expiry is `apply_failed` with the prior generation live. Resource guard. |
| `MH_MAX_SOURCE_STREAMS_PER_MEETING` *(story 3)* | ConfigMap `mh-service-config` | `config.env` | Pre-allocation bound on a registration's `source_streams`: every stream published in the meeting, watched or not, so it is NOT sized against egresses. **Enforced by mh-service** (a required read), which refuses an over-limit registration **whole** as `rejected_invalid`, taking the meeting's media dark on that handler, audio included. MH refuses to boot if it is below `MH_MAX_EGRESS_STREAMS_PER_MEETING`. Hard ceiling: `crates/mh-service/src/config.rs`. Replaces the retired muted-sources bound (below). |
| `MH_STREAM_OPENS_PER_CONNECTION_PER_SEC` *(story 3)* | ConfigMap `mh-service-config` | `config.env` | Per-connection RATE of incoming unidirectional stream opens (R-21). This is NOT `MH_MAX_CONCURRENT_UNI_STREAMS`, which is a quinn concurrency cap. Bounds land with **MH-A2**. A token bucket at accept, bounds 1..=100 (out of range refuses to boot); an over-limit stream has its header prefix read, its GoP counter recorded (so MH repairs the source by keyframe request — the publisher does not re-key for MH's refusal), then is `STOP_SENDING`'d; still counted once as `mh_media_frames_dropped_total{reason="stream_rate_limited"}`. A malformed header is stopped without a counter and gets no repair. |
| `MH_EGRESS_STREAM_BACKLOG_BYTES` *(story 3)* | ConfigMap `mh-service-config` | `config.env` | Backlog cap per subscriber egress (group) stream (R-12, R-21). Past it MH **resets** that subscriber's group stream, never finishes it, and counts the reset. Recovery comes from the next keyframe request. Per DESTINATION (shared by an edge's at most two live streams), bounds 16384..=4194304; counted `mh_media_group_resets_total{reason="subscriber_backlog"}`, published as `mh_media_egress_stream_backlog_limit_bytes`. It enters MH's boot-time memory check (next row). |
| `MH_STREAM_MID_FRAME_STALL_MS` *(story 3)* | ConfigMap `mh-service-config` | `config.env` | A publisher stalled mid-frame (no progress) for longer than this is reset downstream and its stream stopped (R-21), counted `mh_media_group_resets_total{reason="publisher_stall"}`. Bounds 100..=10000; published as `mh_media_stream_mid_frame_stall_seconds`. |
| `MH_POD_MEMORY_LIMIT_BYTES` *(story 3)* | **Not a ConfigMap key**: a downward-API `resourceFieldRef` to this container's `resources.limits.memory` (`divisor: "1"`) in `deployment.yaml` (the MH template) | the container's memory limit (never restated) | The input to MH's boot-time memory check, from **MH-A2**: the formula has ONE executable home, `check_pod_memory` / `per_connection_memory_bound_bytes` in `crates/mh-service/src/config.rs` (see there for the terms; the passing boot's INFO line logs each one), so that exhaustion is a counted reset and never an OOM kill. Absent, empty, unparseable or 0 refuses to boot (no default, no cgroup fallback). A refusal is one ERROR line on stderr, target `mh.config`, message "Pod memory check failed: refusing to start", naming every term, its key and the levers (the pod shows CrashLoopBackOff); a passing boot logs the figures and headroom at INFO on target `mh.config.memory`. With the send window, `MH_MAX_CONNECTIONS` has roughly 1.3x headroom at 1 GiB — the binding constraint on raising it. **The limit must stay declared.** If it were absent, Kubernetes would resolve the variable to the node's allocatable memory and the check would pass vacuously. `dt-guard kustomize` (`crates/dt-guard/src/kustomize_resource_field_refs.rs`) fails any `resourceFieldRef` whose container does not declare the resource, over the base and the rendered Kind root. |
| `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS` *(story 4 MH-1)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` (`30`) | Clock skew MH allows on a client `media_dial` token's `exp` and `iat` at admission (ADR-0039 §5). **Enforced by mh-service** (`crates/mh-service/src/auth/mod.rs`); bounds `0..=60` inclusive; unset or above 60 refuses to start (REQUIRED: there is no code default). Published as `mh_media_dial_clock_skew_seconds`; a too-small value shows as `mh_jwt_validations_total{token_type="media_dial",failure_reason="expired"}`. **Do NOT raise skew to mask clock drift; fix NTP.** |
| `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT` *(story 4 MH-1)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` (`2`) | Connections still awaiting MC's bind answer (`NotifyParticipantConnected` in flight) allowed per (meeting, participant); the excess is closed `DECLINED` without asking MC (ADR-0039 §5). **Enforced by mh-service's session actor**; bounds `1..=16` (`0` would decline every dial and refuses to start; the 16 ceiling is our own choice, ADR-0039 says only "small"; unset refuses to start — REQUIRED, no code default). Counted `mh_media_session_starts_total{outcome="declined_pending_cap"}`: near zero is healthy, sustained means a client redial storm — raising the cap does not fix a redial storm. |
| `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` *(story 4 MH-3)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` (`900`) | Owner-silence release (ADR-0039 §6): MH ends a meeting whose **owning MC** has not communicated (a registration, teardown or heartbeat verdict; errors and owner-mismatch answers do not count) for this long, closing its sessions `HANDLER_RELEASED`. Reclaims capacity after an MC exit that did not release its meetings (a restarted MC has a new id and answers its predecessor's meetings with owner-mismatch). **Not an MC-failover mechanism.** **Enforced by mh-service's session actor**; bounds `300..=3600` (out of range or unset refuses to start; REQUIRED). **Relationship to MC's N** (`MC_MH_HEARTBEAT_TIMEOUT_MS`, range `(0, 30000]` ms, default 6000): N ≤ 30 s, so the 300 s floor is ≥ 10× the largest N (≥ 30 of MC's largest heartbeat intervals, N/3 ≤ 10 s) — checked at compile time, never per registration. That gap is what makes the release safe: a live MC always declares a silent MH dead and moves off long before MH releases on owner silence. **Never shorten owner silence toward N.** Published as `mh_media_meeting_owner_silence_timeout_seconds`; releases count `mh_media_handler_releases_total{trigger="owner_silence"}` (`clients="none"` is routine ~15 min after an MC crash, or a rollout whose shutdown teardowns were cut off; a graceful rollout releases via `EndMeeting` and leaves ~0; `clients="present"` means people stayed attached to an ownerless meeting for the whole window). |
| `MH_REGION` *(meeting-end safety P2)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` | The region MH registers with GC. **Enforced by mh-service** at startup: REQUIRED, no code default (it used to fall back to `us-east-1`, a pod that started, passed readiness and registered in the wrong region). |
| `GC_GRPC_URL` *(meeting-end safety P2)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` | GC's gRPC endpoint for registration and load reports. REQUIRED, no code default (it used to fall back to `http://localhost:50051`, a pod that talks to nothing). |
| `MH_GRPC_BIND_ADDRESS`, `MH_HEALTH_BIND_ADDRESS`, `MH_WEBTRANSPORT_BIND_ADDRESS` *(meeting-end safety P2)* | ConfigMap `mh-service-config` (REQUIRED refs) | `config.env` | MH's listener addresses (MC→MH gRPC, health/metrics, client WebTransport). REQUIRED, no code default. |
| `INTERNAL_CA_BUNDLE_PATH`, `INTERNAL_TLS_CERT_PATH`, `INTERNAL_TLS_KEY_PATH`, `INTERNAL_TLS_RELOAD_INTERVAL_SECONDS` *(ADR-0041)* | ConfigMap `mh-service-config` (REQUIRED refs); files from ConfigMap `internal-ca-bundle` and Secret `mh-service-internal-tls` | `config.env` | Internal TLS. The bundle is what MH verifies AC, GC and MC against; the certificate and key are what MH's gRPC (50053) and health/metrics (8083) listeners serve — there is no plaintext listener. REQUIRED, no code default; a missing or unusable file stops startup. Files are re-read on this interval, so a renewal needs no restart. |
| `AC_CLIENT_ASSERTION_PATH` *(ADR-0041)* | ConfigMap `mh-service-config` (REQUIRED ref); file from the projected `ac-client-assertion` volume | `config.env` (`/var/run/secrets/ac-service/token`) | MH's credential to AC: its pod's Kubernetes service account token (ServiceAccount `mh-service`, audience `ac-service`), sent as a client assertion and re-read on every refresh. There is no `MH_CLIENT_ID` / `MH_CLIENT_SECRET` and no `mh-service-secrets`. A missing or empty file stops startup. |
| `MC_GRPC_TLS_NAME` *(ADR-0041)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` (`mc-service.dark-tower.svc.cluster.local`) | The DNS name every MC gRPC endpoint MH dials must present a certificate for. MC endpoints are pod IPs; MH sends nothing, its bearer included, to one that does not prove to be an MC. |
| `MH_MEDIA_LATENCY_SAMPLE_RATIO` *(meeting-end safety P2)* | ConfigMap `mh-service-config` (REQUIRED ref) | `config.env` | Fraction of forwarded frames whose latency is observed into `mh_media_forward_latency_seconds` (ADR-0036 §11). **Enforced by mh-service**: REQUIRED (formerly optional with a code default), `0.0..=1.0` or MH refuses to start. Published as `mh_media_latency_sample_ratio`. |
| `OTEL_SAMPLE_RATE`, `DEPLOYMENT_ENVIRONMENT` *(meeting-end safety P2)* | ConfigMap `mh-service-config` (REQUIRED refs) | `config.env` | Trace head-sampling ratio (validated by `init_otel` when export is enabled) and the `deployment.environment` telemetry attribute. REQUIRED, no code default (they used to substitute `1.0` / `development`). `OTEL_ENABLED` / `OTLP_ENDPOINT` stay unset-means-off. |
| `MEDIA_VIDEO_MAX_BITRATE_BPS`, `MEDIA_VIDEO_FRAME_RATE_HZ`, `MEDIA_AUDIO_MAX_BITRATE_BPS`, `MEDIA_AUDIO_FRAME_RATE_HZ` *(story 3)* | ConfigMap **`media-codec-profile`** (`infra/services/media-codec-profile/profile.env`), shared with MC | `profile.env` | MH derives **both** per-stream egress costs from these (required reads): bitrate plus code-derived per-frame overhead × frame rate, with no headroom knob. Raising either video value **lowers every MH's stream ceiling**. MH also refuses to boot on an audio bitrate outside its supported band or an audio frame rate other than the one its frame duration implies (constants in `crates/mh-service/src/config.rs`). Read the result on `mh_media_egress_stream_ceiling`. **Editing the profile rolls MC and MH together** ([Operator levers](#operator-levers-for-media-video-off-and-nothing-else)). |

The ConfigMap comments in `infra/services/mh-service/config.env` carry each key's value, derivation
and remedy; the value column above cites that file rather than restating numbers that live there.
Each key is also reflected as a gauge MH publishes from the value it loaded
(`docs/observability/metrics/mh-service.md` §Egress Admission Metrics), which
`crates/env-tests/tests/01_mh_deployment_config.rs` compares against the deployed ConfigMap.

**The RegisterMeeting-timeout key `MH_REGISTER_MEETING_TIMEOUT_*` (RETIRED by story 4 MH-1, ADR-0039 §3)** was never in `config.env` or the template (a code default only) and has no ref to retire. MH no longer reads it: the pending-before-registration path it bounded is deleted, and a dial for a meeting MH holds no key for is DECLINED at accept. It is in `RETIRED_KEYS` (`crates/mh-service/src/config.rs`), so a stale override still set on a pod is reported at startup as ignored. Do not set it.

**Retired keys** are listed **for contrast only**. Each still has a key and an `optional: true` ref
(step 1 of the two-deploy retirement). Deleting a key and its refs together is step 2, scheduled in
`docs/TODO.md` §Media Path Obligations, "Delete the story-3 retired config keys". That entry's
trigger includes the story-3 cutover's rollback window having closed. **Do not tune them, and do not
delete them by hand.** The method is [`MH_MAX_STREAMS`: the rule applied, over two
deploys](#mh_max_streams-the-rule-applied-over-two-deploys).

| Key | Source | Kind value | What it bounds — and who enforces it |
|---|---|---|---|
| `MH_MAX_STREAMS` *(RETIRED by story 2 — step 1 done in story 3; not required)* | ConfigMap `mh-service-config` | `config.env` | **Retired by story 2.** Superseded by the stream ceiling MH derives from `MH_EGRESS_BUDGET_BPS`, which is what MH advertises to GC as of story 2 task 8. **Nothing reads this key any more** — editing it changes nothing, and the startup log's `egress_stream_ceiling` is the value GC places against. **The key and both `configMapKeyRef` entries deliberately remain.** Do not tune it, and do not delete it by hand. The retirement and its ordering are in [`MH_MAX_STREAMS`: the rule applied, over two deploys](#mh_max_streams-the-rule-applied-over-two-deploys). |
| `MH_STREAM_COST_AUDIO_BPS`, `MH_STREAM_COST_VIDEO_BPS` *(RETIRED by story 3)* | ConfigMap `mh-service-config` | `config.env` | Superseded by the costs MH derives from `media-codec-profile`, with no headroom knob (row above). **UNREAD by the current image** (it logs at INFO that they are set and ignored; `mh_media_stream_cost_{audio,video}_bytes_per_second` now publish the DERIVED costs), so editing them changes nothing. They stay only because the PREVIOUS image (the rollback target) reads both as required. Step 2 waits until the rollback floor is at or past the image that removed the reads (`docs/TODO.md` §Media Path Obligations, "Delete the story-3 retired config keys"). |
| `MH_MAX_MUTED_SOURCES_PER_MEETING` *(RETIRED by story 3)* | ConfigMap `mh-service-config` | `config.env` | Superseded by `MH_MAX_SOURCE_STREAMS_PER_MEETING`, which bounds `source_streams` (the sender-only `server_muted_sources` it once bounded was deleted by MC-B). **UNREAD by the current image** (INFO at startup, name only). It stays because the PREVIOUS image (the rollback target) still reads it and refuses to boot if it is below `MH_MAX_EGRESS_STREAMS_PER_MEETING`, so **keep it at least that value until step 2** — do not lower or drop it. Step 2 waits until the rollback floor is at or past the image that removed the read (`docs/TODO.md` §Media Path Obligations, "Delete the story-3 retired config keys"). |

**MH pool sizing** (not MH config keys — no MH process reads them; ADR-0039 §7):

| Setting | Home | Kind value | What it bounds, and what a wrong value does |
|---|---|---|---|
| **K**, MH slot count | `crates/devloop-helper/src/ports.rs` (`PortOffsets::MH_SLOT_COUNT`; the kind-config mappings, slot ConfigMaps and GC allowlists derive from it) | `6` | The most MHs that can be live at once (one per slot). **Changing K needs a devloop-helper rebuild on the host AND a cluster recreate** (the kind `extraPortMappings` are fixed at creation); the static `infra/kind/kind-config.yaml` is pinned to it by a helper unit test. Too small for B: see B. |
| **B**, baseline MH count | `infra/kubernetes/overlays/kind/services/mh-service/mh-fleet.env` (`MH_BASELINE`; rendered into ConfigMap `mh-template` `baseline`, read back by `mh.sh list .baseline`) | `2` | How many `baseline`-owned MHs `deploy.sh` keeps serving. Changeable by redeploy (no recreate). **B + 1 > K fails deploy `mh-no-free-slot`** before touching any MH (an upgrade needs a free slot); **B < 2 breaks env-test 27's two-handler placement**; B < 1 fails deploy. Distinct from GC's per-meeting initial handler count. |

Table contributed at the request of the observability review, which found that
this runbook — unlike GC's, AC's and MC's — had no configuration section at all.

---

## Config-failure triage: three signals, and `kubectl logs` is wrong for all three

MH's startup configuration fails in three distinct ways, with **opposite first steps**. All three present
at the same moment, right after an apply. What they share is the trap: **the standard `kubectl logs`
reflex is wrong for every one of them.** The kubelet mechanism is the same for every service and is
explained once in `mc-deployment.md` §Config-failure triage. This section carries MH's spellings and
MH's ordering consequences. (Until story 2 task 18, MH borrowed the MC section outright.)

| Cause | Signal | Where the answer is |
|---|---|---|
| A Deployment holds a `configMapKeyRef` that its ConfigMap generation lacks: a key deleted while a hard ref to it remains, or a template pointing at a ConfigMap generation that no longer exists | `CreateContainerConfigError`: **no container ever ran** | `kubectl describe pod -n dark-tower -l app=mh-service`. It names the missing key, or the missing `mh-service-config-<hash>`. `logs` is **empty** and `exec` is impossible |
| A new image started with a pod template that lacks a required `env` entry (`kubectl set image`, a partial apply, the manifests reverted under a newer image) | `CrashLoopBackOff` | `kubectl logs -n dark-tower -l app=mh-service --tail=-1 --previous --prefix`: `ConfigError::MissingEnvVar` names the variable. Then [Both pods CrashLoop immediately after apply](#both-pods-crashloop-immediately-after-apply) |
| The `mh-service-tls` Secret is absent (fresh namespace; it is created imperatively by `infra/kind/scripts/provision.sh:create_tls_secret()` and is not in the kustomization) | `FailedMount`; pod Pending in `ContainerCreating` | `kubectl describe pod`. The `mh-tls` volume is not `optional:`, so kubelet blocks the mount and the process **never starts**. There is no config load, no `MH_TLS_CERT_PATH` error and no log at all. A Secret that exists but is malformed is a different failure (`Identity::load_pemfiles`, a CrashLoop with a log) |

**Pod phase alone tells them apart before you read anything**: Pending/`ContainerCreating` is the
Secret, `CreateContainerConfigError` is the ConfigMap, and a pod that runs and exits is the pod
template or the image. `describe pod` names the artifact for the first and third. `logs --previous`
names it for the second, and plain `logs` is empty for both of those.

**ConfigMap names are content-hash-suffixed** (`mh-service-config-<hash>`, and the per-slot
`mh-slot-<k>-config-<hash>` rendered by `infra/kind/scripts/deploy.sh:render_env_overlay`;
`configMapGenerator` in `infra/services/mh-service/kustomization.yaml`, ADR-0038 §2). A config change changes the pod template and rolls exactly the pods that consume it, so a wrong
value fails at deploy time. **An MH config change replaces every MH** (`mh.sh upgrade`): each
drains and MC moves its meetings, a small blip per meeting
([Rollout With Media Flowing](#rollout-with-media-flowing)), so schedule it like an image roll. Do not
`kubectl edit` the live ConfigMap: nothing references that name after the next apply, and the next
apply of the environment root overwrites it anyway. `kubectl get configmap -n dark-tower -l app=mh-service`
lists every generation. The pod template's `configMapKeyRef` names the live one.

### The key-ordering rule, and its add-versus-remove inversion

**Adding a required key: the ConfigMap entry lands WITH or BEFORE the image that reads it.** Under
content addressing, a key and the image that reads it land in one pod template in one apply when they
are in the same commit, so "with" holds by construction when you deploy the tree through the
environment root (`dev-cluster deploy` / `infra/kind/scripts/deploy.sh`). **The case that actually
fails is a split commit or a cherry-pick in which the image lands without its key.** Examples: a
release branch that takes the MH code change but not the `config.env` / `deployment.yaml` (MH template)
change, or a `kubectl set image` ahead of the manifests. That is the CrashLoop row above.

**Removing a key: the INVERSE order. Code read first, key later. A ConfigMap key is never removed in
the same deploy that removes its code read.**

- **MH has no `rollout undo`** (ADR-0039 §7). Each MH is a per-slot `mh-s<k>` Deployment with no
  rollout history, and the rollback is the converge from the previous checkout: `deploy.sh`
  re-renders the previous tree's ConfigMaps and template and runs `mh.sh upgrade`
  ([Rollback](#rollback)). So MH's rollback safety does **not** rest on an undo landing on a retained
  ConfigMap generation. (MC still has `rollout undo`; its content-addressed undo reasoning is in
  `mc-deployment.md` §Config-failure triage and does not apply to MH.)
- **Retention still matters for live pods.** ConfigMap generations referenced by a live MH pod are
  never pruned (nothing in `deploy.sh` prunes ConfigMaps; `prune_superseded_images()` touches images
  only, and keeps every live MH pod's image plus the previous revision's), so an old-revision MH
  still serving mid-upgrade can crash-restart in place. **Any future pruning pipeline** (`kubectl
  apply --prune`, a GitOps controller with pruning on) **must spare the generations and images a
  live MH pod references**, or that in-place restart fails `CreateContainerConfigError` /
  `ErrImageNeverPull`.
- **Where the key-ordering rule bites:**
  - **A tree revert or partial apply in which the ConfigMap and the template do not move
    together.** Remove a key in the same commit as its read, then revert only the code, or apply
    only the manifests, and a running image demands a key its generation lacks. Removing the read one
    deploy before the key keeps every such intermediate state startable.
  - **ADR-0038 §2's stable-name-plus-checksum-annotation variant.** If MH's config ever moved to a
    stable name, a revert of the template would no longer bring its ConfigMap with it.
- **So the `MH_MAX_STREAMS` two-deploy retirement below stays**, because it is cheap and correct for
  both cases above.

**The durable rollback is a tree revert of the image and its manifests together**, applied by
`deploy.sh`. Never revert the ConfigMap alone under a newer image. A `git revert` of `config.env`
followed by a deploy produces a new generation that lacks keys the template still holds hard refs to:
every replacement MH comes up `CreateContainerConfigError` (or `CrashLoopBackOff` if the env is
reverted too) and never goes Available, so `mh.sh upgrade` stops at `mh-rollout-failed` with the old
MHs still serving ([Rollback ordering](#rollback-ordering-the-image-may-roll-back-alone-the-manifests-may-not)).

### `MH_MAX_STREAMS`: the rule applied, over two deploys

`MH_MAX_STREAMS` is retired by story 2 (R-19). **Deploy 1** (story 2 task 8's image) removed the code
read and kept the ConfigMap key and both `configMapKeyRef` entries. Nothing reads the key; it survives
so that a rollback onto the previous image has what that image required. **The scheduled removal is
itself two deploys**: first flip both refs to `optional: true`, then delete the key and both refs
together. The trigger is the task-8 image deployed and proven, with no rollback taken. The
entry, with its site inventory and guard interactions, is in `docs/TODO.md` §Media Path Obligations
("Delete the retired `MH_MAX_STREAMS`"). Do not delete it by hand ahead of that.

---

## Both pods CrashLoop immediately after apply

Symptom: after a deploy, every new MH (`mh-s<k>` pods) enters `CrashLoopBackOff` and MH
accepts no connections. **Page, not ticket** — this is not a media-only
degradation: no new meeting can start (GC cannot place it) and media is dead in
every in-progress meeting. Joins into already-assigned meetings still succeed at
GC (R-6) but carry no media.

Entry point — the container is already dead, so read the previous container's
logs, not the current one's:

```bash
kubectl logs -n dark-tower -l app=mh-service --tail=-1 --previous --prefix
```

### First, partition on how much output there is

The **absence** of MH's structured startup line is itself a diagnostic, and it
splits the failure space three ways before you read any error text:

| What you see | What it means |
|---|---|
| **No JSON log lines at all**, just a `Debug`-style dump | MH died *before* the tracing subscriber existed. Exactly two things run that early: configuration load, and the OpenTelemetry initialiser. See the ambiguity note below. |
| `Starting Media Handler`, then the structured `Configuration loaded successfully` line, then it stops | Configuration was **valid and fully logged**. The failure is downstream — token acquisition against an unreachable AC, GC registration, or a bind failure — and all of those emit structured errors. Read them. |
| **No Rust output at all** | Not a boot refusal. Look at the image, the entrypoint, or scheduling (`kubectl describe pod`). |

> **Ambiguity inside the first row, and it will mislead you if you do not know
> about it.** A rejected configuration and an **unreachable OTLP collector**
> produce the *identical* signature — zero structured log lines and a `Debug`
> dump — because the collector probe deliberately runs before the subscriber is
> initialised and fails hard rather than silently dropping spans.
>
> The only discriminator is the **type** of the dumped error: a `ConfigError::*`
> variant versus an OpenTelemetry initialisation error. **Read the error's type,
> not just its message** — the instinct is to skim the message, and the message
> alone will send you to inspect a ConfigMap that is perfectly fine.
>
> (This ordering is pre-existing and deliberate: the OTel layer needs the
> endpoint from configuration, and the tracing subscriber can only be
> initialised once. It is recorded here because the growing set of required
> keys makes the configuration branch much more likely than it used to be.)

### Then, the three causes in likelihood order

1. **A required ConfigMap key is missing or renamed.** The error names the exact
   variable. Check it against
   [Required environment keys](#required-environment-keys) and against
   `infra/services/mh-service/config.env`. Most likely after a ConfigMap
   edit or a partial revert.
2. **`MH_TERMINATION_GRACE_SECONDS` reads `0`.** The kustomize replacement did
   not run — almost always because the deploy used `kubectl apply -f` on the
   deployment files instead of `kubectl apply -k` on the overlay. Re-deploy with
   `apply -k`. See the sentinel note under
   [Rollback criteria](#rollback-criteria).
3. **The manifests were rolled back under a newer image.** The image requires
   variables the reverted ConfigMap no longer supplies. Roll the image back
   to match, or restore the ConfigMap. See
   [Rollback ordering](#rollback-ordering-the-image-may-roll-back-alone-the-manifests-may-not).

Every startup refusal names the offending variable. Where the remediation
location travels with it differs by refusal kind, and it is worth knowing which
you are looking at, because in a CrashLoop the message is the only diagnostic an
operator gets:

- The startup **validations** embed the remediation **inline**: the offending
  value, the bound it was compared against, and which ConfigMap key or pod-spec
  field to change. They are (listed, deliberately not counted — a count here is
  what went stale when story 2 added two): egress-queue ordering, termination
  grace, keepalive ratio, the media latency sample ratio's `0.0..=1.0` range,
  and — since story 2 task 8 — the two **egress stream ceiling** derivations:
  - **Ceiling below the refuse-boot floor of 2** (`Derived egress STREAM ceiling
    … is below the refuse-boot floor`). Every variable is present, so this is
    not a missing-variable refusal. Remedy: RAISE `MH_EGRESS_BUDGET_BPS`.
    **Never lower the floor** — it is a code constant, and a handler that small
    would boot, be placed by GC, and reject nearly every stream.
  - **Ceiling above `MH_MAX_TOTAL_EGRESS_EDGES`.** The resource guard must sit at
    or above the capacity it backstops. Remedy: raise `MH_MAX_TOTAL_EGRESS_EDGES`,
    or lower `MH_EGRESS_BUDGET_BPS`.
  - The media latency sample ratio is **present-but-invalid**: `MH_MEDIA_LATENCY_SAMPLE_RATIO`
    is REQUIRED (since 2026-11-15; a missing key is likelihood cause 1 below), and a
    present value that does not parse, or parses outside `0.0..=1.0`, also refuses —
    deliberately, because neither end fails safe (above 1.0 silently observes every frame on the per-frame path;
    below 0.0 silently observes none, which reads as a healthy quiet path).
- A **missing variable** refuses with the variable name alone
  (`Missing required environment variable: MH_...`). That is by design, not an
  omission: its remediation is the
  [Required environment keys](#required-environment-keys) section above, whose
  table names the source of each key it lists. Look the variable up there;
  story 2's keys are rows in that table.

Deliberately unchanged, so nobody "improves" it: the missing-variable error
carries the variable as a **plain string literal**, and `dt-guard env-config`
discovers MH's required variables by matching exactly that shape in
`crates/mh-service/src/config.rs`. Restructuring it to carry a remediation field
would blind that guard on **every one of them** while it kept reporting clean.

---

## Rollout With Media Flowing

**Read this before rolling MH while meetings are in progress.** ADR-0039 §7 reverses ADR-0036 §11
("MH sheds media sessions on restart"): **MH drains on SIGTERM, and MC moves each meeting off it.**
One mechanism serves `mh.sh drain`, `mh.sh upgrade` (and so `deploy.sh`), baseline shrink and
[node maintenance](#node-maintenance).

### MH drains on SIGTERM

The sequence for one replaced MH (`mh.sh upgrade` repeats it per stale MH, serially):

1. **`mh.sh up` (or upgrade's create step) returns only when the new MH is Available**, which means
   GC-selectable: MH sets `/ready` only after GC accepted its `RegisterMH`, and it sends GC a load
   report immediately after that registration, so GC can select it within one RPC.
2. **The old MH is drained** (`mh.sh` deletes its `mh-s<k>` Deployment; the pod gets SIGTERM). At
   once it goes **not ready** (`/ready` 503, latched — a GC re-registration mid-drain cannot flip it
   back; `/health` stays 200 so the kubelet never kills it early), reports
   **`HEALTH_STATUS_DRAINING` to GC** (an out-of-cycle load report, then on every later report until
   exit, so GC stops selecting it now, not at the staleness bound), and flags **DRAINING in each
   meeting's heartbeat** to that meeting's MC, sent at once and carrying `drain_remaining_ms`
   (relative; MH's grace is the only copy).
3. **MC moves each meeting make-before-break** (planned transfer, story 4 MC-F): it asks GC for a
   replacement, registers it, waits until every routable participant is connected to it, then
   removes the old handler. With **no grant** (GC unavailable or out of capacity) the meeting's
   **surviving handlers** are the target instead.
4. **The old MH keeps forwarding** — servers, media and heartbeats all stay up — and stays reachable
   on its own slot address until it exits (its slot's Service publishes not-ready addresses, so a
   terminating pod stays an endpoint).
5. **It exits at zero meetings** (an empty MH is gone in about a second), **or at the drain
   deadline** `terminationGracePeriodSeconds − 5 s` (30 s at the deployed 35). At the deadline every
   meeting still held is **shed**: its sessions close `HANDLER_RELEASED`. The count is on MH's
   **final log line** (target `mh.drain`, "Drain finished": `exit_reason=empty|deadline`,
   `meetings_shed`, `shed_completed`, `drain_duration_seconds`). The healthy reading is
   `exit_reason=empty`. If the shed itself cannot finish (session actor gone, or its 2 s budget
   exceeded) the line reads `shed_completed=false` (always with `meetings_shed=0`), a WARN on
   `mh.drain` precedes it, and the remaining sessions end **code-less**.
6. **The slot frees only when the pod is gone.** A terminating pod holds its slot (the anti-affinity lock), so no second
   MH can take that address while the old process lives ([force-delete ban](#never-force-delete-an-mh-pod)).

Draining never self-fences on MC silence, and it relaxes no admission check: a draining MH still
accepts a `RegisterMeeting` (it counts as held and hears DRAINING at once) and still verifies every
dial. A second SIGTERM during the drain is ignored; SIGKILL at the grace period is the backstop.

### The client-visible consequence, stated plainly

**A small blip per meeting**: one handler-set push, a directive change and a keyframe, because edges
move only at the old handler's removal (multi-handler send, ADR-0036 §9 story 6, is the path to
hitless). **No "reconnecting", no rejoin**: the client dials the new handler from the set MC pushes,
and closes the old one as a directed removal. Shown on `dt_client_media_resume_ms` (the planned blip
starts an episode too; read it against `mc_media_handler_migrations_total{trigger}`).

- **Rolling every MH at once may move some meetings twice** (a meeting can land on another MH that
  is itself about to drain). That is expected, and it shows as extra
  `mc_media_handler_migrations_total{trigger="planned_transfer"}`. A serial `mh.sh upgrade` does it
  too: a meeting moved onto a still-stale MH moves again when that MH's turn comes.
- **The drain deadline is ONE value.** It is derived from the MH template's
  `terminationGracePeriodSeconds` (the `MH_TERMINATION_GRACE_SECONDS` row); there is no second
  drain key. Raising it lengthens every drain, upgrade and node maintenance, and how long a
  terminating pod holds its slot.

### Meetings shed at the drain deadline

**Signal:** MC's `mc_media_handler_migrations_total{trigger="planned_transfer", outcome="timed_out"}`
— never MH's exit-time counter (`mh_drain_meetings_shed_total` is best-effort: the pod is gone within
one scrape interval). **Evidence:** the old MH's final `mh.drain` "Drain finished" line with
`exit_reason=deadline` and `meetings_shed` > 0. **`exit_reason=deadline` with `shed_completed=false`**
(the `meetings_shed` value is then not a count of what was dropped) means an unknown number of
meetings ended code-less, not `HANDLER_RELEASED`: an MH defect, escalate to `media-handler` with the
preceding `mh.drain` WARN ("Drain-deadline shed did not complete within its budget…" or "Session
actor unavailable at the drain deadline…"). Triage: [`mc-incident-response.md` Scenario 26](mc-incident-response.md#scenario-26-media-handler-migration-timed-out).

```promql
sum(increase(mc_media_handler_migrations_total{trigger="planned_transfer", outcome="timed_out"}[1h]))
```

**Causes** (there is no per-MC limiter — user ruling 2026-10-31 — so never name one):
- the drain deadline is too short for the number of meetings on the pod → raise
  `terminationGracePeriodSeconds` in the MH template (the one value), redeploy;
- GC was unavailable (or out of capacity) **and** the meeting had no surviving handler → fix GC
  (`gc-incident-response.md`), check free slots (`mh.sh list --json`) before the next roll.

### Upgrade stuck: the new MH never goes Available = check GC

MH is Ready only once GC has accepted its registration. With GC down or refusing (allowlist,
`address_conflict`), the new MH never goes Available and **the old MH keeps serving — the safe
direction**. `mh.sh up` exits 1 `REASON=not-available-timeout`; `mh.sh upgrade` exits 1
`REASON=mh-rollout-failed` (deploy: `DEPLOY_FAILED REASON=mh-rollout-failed`). Either way the new
pod is **left in place for diagnosis**, and the `MH_RESULT … DETAIL=` line prints the exact
`mh.sh drain <k> --owner <owner>` that reclaims it.

```bash
kubectl logs -n dark-tower -l dark-tower.io/mh-slot=<new-slot> --prefix --tail=-1 \
  | grep -E "Registration failed, will retry|GC rejected registration|registration failed or was rejected|Failed to connect to GC"   # targets mh.grpc.gc_client / mh.grpc.gc_task
kubectl get pods -n dark-tower -l app=gc-service                                         # GC up?
```

A gRPC-status refusal from GC (e.g. `FAILED_PRECONDITION` `address_conflict`) logs "Registration
failed, will retry" and "GC task: registration failed or was rejected; retrying while not ready";
"GC rejected registration" appears only for an `accepted=false` answer. "Failed to connect to GC"
at startup makes the process exit, so that case shows as `CrashLoopBackOff` (read it with
`--previous`), not as a running not-ready pod.

Then `gc-incident-response.md` (registration outcomes: `gc_mh_registrations_total{outcome}`), fix,
re-run `deploy.sh` (or `mh.sh upgrade`, which resumes).

### Mixed-Transport Rollback Hazard

**The hazard: an MC that emits a video egress stream against an MH that does not accept it.**
Story 3 puts datagram audio and stream-per-group video in one meeting's registration (R-20).
ADR-0036 §8 requires every two-ends-must-agree setting to be echoed back with a loud mismatch, and
the transport is one of them. Two builds disagree about it when MH is older than MC, or when the
order is wrong in either direction (a forward deploy that put MC first, or a rollback that took MH
back alone).
Deploy order: [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback).

**MC side: it pages.** `mc_media_policy_pushes_total{outcome="transport_mode_mismatch"}` fires
`MCMediaGenerationDivergence`, triaged in
[`mc-incident-response.md` Scenario 15](mc-incident-response.md#scenario-15-media-generation-divergence),
whose `transport_mode_mismatch` row links back here. Since story 3 MC-A the token means **any
per-stream echo disagreement**. MC compares each declared `SourceStream` against MH's
`RegisterMeetingResponse.applied_source_streams`, unconditionally, and three arms map to this one
token, with no new outcome value. **Fork on MC's confirm-failure ERROR line** ("MH did not confirm
the forwarding policy", target `mc.grpc.mh_client`), which carries the arm and the stream as log
fields `echo_arm` and `echo_stream_number`, never as labels (and no sender id):

| `echo_arm` | Means | Do |
|---|---|---|
| `absent_from_echo` | The MH that answered never echoed that stream. It is an older or mis-ordered MH build that predates the per-stream echo. | **Roll MH FORWARD.** Do NOT roll MC back. Across the story-3 cutover that is a partial rollback (above), and within the v3 era it does not remove the old MH. |
| `echoed_unspecified` | MH echoed the stream with no transport. This is a contract fault. | Escalate to `media-handler` and `meeting-controller` together. |
| `mode_differs` | MH applied a different transport than MC declared. This is configuration or contract drift between the two builds, not a version skew. | Compare MC's declared transport for that `stream_number` with MH's applied one. Escalate to both specialists. A rejoin re-sends the same declaration and will not clear it. |

*(History: before MC-A, MC compared the single superseded `RegisterMeetingResponse.transport_mode`,
and the token had its story-2 meaning.)*

**MH side: warning `MHTransportInconsistent` (A8; `mh-alerts.yaml`, OBS-B).** Two arms with
different firing shapes. The **apply arm** (`rate()[5m] > 0`, `for: 15m`) fires only while refusals
RECUR for 15 minutes; a one-off refusal in a quiet meeting is backstopped by MC's page
(`MCMediaGenerationDivergence` on the same push). The **mismatch arm**
(`increase(mh_media_frames_dropped_total{reason="transport_mismatch"}[20m]) > 0`) fires on a
**single** refused stream, because that event can be the only one (see the `transport_mismatch` row
below): it fires once `for: 15m` elapses after that refusal and clears about 20 minutes after it,
so it can be active for only ~5 minutes, and clearing is not recovery.
`mh_media_policy_applies_total{outcome="rejected_transport_inconsistent"}` (MH-A1) means MH refused
a whole registration. It has two arms, and their remedies differ:
- **One egress's candidates' declared streams differ in transport.** This is a contract fault in
  MC's render. Escalate to `meeting-controller` and `media-handler`.
- **A candidate names a stream absent from `source_streams`.** This includes an absent or empty
  `source_streams` from an MC that predates it, once MC-B lands. It is MC/MH declaration drift:
  check the MC build first, then roll MH and MC to matching builds. **During the story-3 cutover
  window (steps b to c), this arm from the still-old MC is the expected skew, not a fault**. It
  clears at step (c), and A8 may fire if the window is held past 15 minutes.

There is no per-egress transport any more: `EgressStream.transport_mode` is removed (wire-freeze
Amendment 1), and an edge's transport derives from its candidate's declared `SourceStream`. Two MH ingress drop
reasons separate the per-frame causes, and their remedies differ:

| `mh_media_frames_dropped_total{direction="ingress", reason=…}` (MH-A1) | Means | Remedy |
|---|---|---|
| `transport_mismatch` | The frame matched a declared stream, keyed by (connection-bound sender, uplink relay `stream_id` = the publisher-stamped `SendStream.stream_number`), but arrived on the other transport. **It can be ONE-SHOT and the stream stays dark:** a group stream for a source declared datagram is STOP_SENDING'd, the SDK does not re-key after an MH stop, and MH requests no keyframe for a datagram-declared source (its edges are never pending, so `MHVideoEdgeStuckPending` cannot see it). Subscribers of that source get silence on its slot; nothing server-side repairs it, and the publisher's rejoin (a fresh directed start) is the user-side recovery. | **Fork before any rollback.** (1) Fleet-wide or on several pods, and some component rolled recently: a **cutover applied out of the required order** (config → MH → MC → SDK), the default cause; complete the order, see [Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback). (2) Only on one pod, no recent rollout: likely **one misbehaving client** (a single client can produce it); route to `client`, with `media-handler`. Never roll back on (2). |
| `unmatched_stream` | No declared stream matches (sender, uplink `stream_id`). | **MC/MH declaration drift**: MC did not list a stream the publisher is sending. At intermediate branch commits before MC-B (never in a shipped build), that includes a story-2 MC registering on MH-A1's transitional no-`source_streams` path. Route to `meeting-controller`, and check the MC build first. |

**Against a story-2 MH (before MH-A1)** none of these exist. The registration is rejected **whole**
as `mh_media_policy_applies_total{outcome="rejected_invalid"}`
(`PolicyRejection::HeterogeneousTransportModes`, story-2 image; removed by MH-A1), and the meeting's **audio** goes dark with it. MH
answers with a gRPC error (`invalid_argument`), so MC never reaches its echo check and **nothing
lands on `mc_media_policy_pushes_total`**. MC's reading is `mc_register_meeting_total{status="error"}`
and the WARN "RegisterMeeting RPC failed" (target `mc.grpc.mh_client`). A story-2 MH that accepts
(an audio-only meeting) echoes no `applied_source_streams`, which reads as `absent_from_echo` above.
The remedy is the same: roll MH forward.

**Consistent with MC Scenario 12's trap** ("roll MH FORWARD; do NOT roll MC back",
[`mc-incident-response.md` Scenario 12](mc-incident-response.md#scenario-12-registermeeting-coordination-failures)).
Rolling MC back is never the fix for a transport disagreement. Before the cutover it returns MC to
registrations MH installs nothing for. Across the cutover it is a partial rollback that silences
audio. Within the v3 era it leaves the disagreeing MH in place.

### Scaling MH to zero is NOT a media kill switch

If you need to stop media, **draining every MH to zero (`mh.sh drain --force`, or scaling any
`mh-s<k>` to zero) is the wrong lever, and it is worse than the problem it is reaching for.** (`mh.sh
drain` refuses the last serving MH without `--force` — `last-serving-mh` — precisely because of this.)

**Draining ONE MH is not a kill switch either**: it moves that MH's meetings onto the others
(planned transfer, [above](#mh-drains-on-sigterm)), so media keeps flowing everywhere.

**MH placement is part of starting a meeting.** With no MH available, GC cannot place a new
meeting, so **every new meeting fails to start, fleet-wide**. Meetings that already have an MC
assignment keep admitting participants (a sticky join never re-checks the MH pool, R-6) — **but
those joins succeed into silence**: GC returns 200, the participant's handler is gone, and no media
flows. That is worse for the operator than a clean failure, because nothing at the join tells the participant
it went wrong. Every existing meeting loses its last handler and sits **awaiting a handler**, visible as
`mc_media_meetings_without_handlers` > 0 and paged by `MCMediaMeetingsAwaitingHandler`
([`mc-incident-response.md` Scenario 25](mc-incident-response.md#scenario-25-meetings-awaiting-a-media-handler)).
So scaling to zero converts a media-path problem into a **new-meeting outage plus
silent media in every existing meeting**, whose blast radius is strictly wider than the problem it
was aimed at, including meetings that were not affected by whatever prompted the action.

| Action | Intended blast radius | Actual blast radius |
|---|---|---|
| Scale MH to 0 | media on affected meetings | **every new meeting, fleet-wide**, plus media on **every** existing meeting (whose joins still succeed, silently) |

**There is no finer-grained lever for media as a whole.** There is no per-meeting media disable, no
feature flag, and no runtime toggle. If media must be stopped, the only correct action is a
**rollback** ([below](#rollback-for-the-media-path)): within the v3 era, one component one version
back; across the story-3 cutover, **all components together**, never an MH-only redeploy. It keeps
joins working.
**Video alone has a lever** (story 3, R-26): `MC_MAX_VIDEO_RECEIVE_SLOTS=0`, an MC roll that never
touches MH ([Operator levers](#operator-levers-for-media-video-off-and-nothing-else)).
*(Corrected 2026-10-21, story 3 OPS-A: this paragraph said there was no finer-grained lever at all.)*

<a id="operator-levers-there-are-none-for-media"></a>

### Operator levers for media: video off, and nothing else

> **Corrected 2026-10-21 (story 3 OPS-A, R-26).** This section was titled "there are none for
> media" and opened "This story adds zero operator-reachable media levers". Story 3 makes that
> false for video. A reader who trusted it during a video-only incident would roll back, and
> across the story-3 cutover a rollback is all-components-together and silences audio for the
> whole window. They would skip the one lever that turns video off and leaves audio untouched. The
> old anchor (`#operator-levers-there-are-none-for-media`) still resolves here.

- **`MC_MAX_VIDEO_RECEIVE_SLOTS=0` disables video (R-26).** Every declared video slot is
  truncated to `SLOT_STATE_UNAVAILABLE` (R-1). No publisher is watched, so no camera is directed
  to send. **Audio is unaffected.** MC reads the cap once at startup and never re-truncates a live
  slot vector, so it applies to declarations made after the new MC pods are up (the restart
  reconnects everyone). Confirm it on
  `mc_media_receive_slot_cap{media_kind="video", content_kind="main"}` reading 0 on both MC pods.
  - **Its cost.** The key lives in `infra/services/mc-service/config.env` **only**, never in
    `media-codec-profile`, so pulling it **never rolls MH** and never sheds an MH session. The MC
    ConfigMap is content-addressed (ADR-0038 §2), so the change **rolls both MC pods**. It is
    **not a hot toggle**: it costs one MC restart for every meeting on each pod. Procedure:
    `mc-deployment.md` §"Video-off lever".
  - **Its blast radius.** It is fleet-wide across every meeting served by those MC pods. No
    per-meeting or per-participant form exists. Video comes back with the reverse edit, at the
    cost of another MC roll. Restoring it lets directives resume. **A host's server unmute can
    resume a participant's camera or microphone** (R-18), at any time, unless the participant has
    client-muted that kind. The participant is shown a non-suppressible notice at that moment and
    can client-mute at once. The lever does not change that.
  - **For a video-only incident, pull this lever BEFORE any rollback.** It does not cross the v3
    wire break. A rollback across the story-3 cutover takes MH, MC and the SDK back together and
    silences audio for its window
    ([Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback)).
  - **Verification of the lever itself** is MC's and test's:
    - MC (shipped with MC-A, R-26): the integration test
      `the_video_cap_zero_lever_turns_video_off_and_leaves_audio_identical` in
      `crates/mc-service/tests/video_slots_integration.rs` — with the cap at 0, a video-only
      receive-only client is still admitted, every video slot is UNAVAILABLE, no camera is
      directed to send, and the audio slots and audio directive are identical to a run without
      video — backed by the unit tests
      `a_video_cap_of_zero_leaves_audio_identical_and_renders_no_video`
      (`crates/mc-service/src/media_routing/slots.rs`) and
      `neither_publish_nor_receive_is_judged_before_truncation`
      (`crates/mc-service/src/webtransport/connection.rs`).
    - T-B's manual test plan, step (8) "Video cap 0" (planned in
      `docs/user-stories/2026-10-07-see-each-other.md`).
    It is deliberately not an env-test, because it needs MC restarted mid-suite.
- **Beside it, the cost of a `media-codec-profile` change.** It is a coordinated MC+MH roll: the
  profile is referenced by mc-0, mc-1 and the MH template, so any edit rolls both MC pods and
  replaces every MH (`mh.sh upgrade`), and **each replaced MH drains** (MC moves its meetings; only what is not moved by the deadline is shed). It is a capacity change too, because MH derives its stream costs
  from the profile. See the header of `infra/services/media-codec-profile/profile.env`, which is
  where the membership rule lives (only values both services must agree on, a header rule and not
  a guard). It is not a lever.
- **Lowering `MH_EGRESS_BUDGET_BPS` is not a kill switch.** It starves GC placement and produces a
  new-meeting outage plus silent media in existing meetings, by the same mechanism as
  [scaling MH to zero](#scaling-mh-to-zero-is-not-a-media-kill-switch). Two facts that section does
  not carry:
  - The change is itself a ConfigMap change, so it **replaces every MH**, each draining (MC moves its
    meetings; only what is not moved by the deadline is shed; the drain described above).
  - The ceiling gates only generation-advancing applies. So it is the roll that silences existing
    meetings, not the lower budget: their rejoins re-register against the lowered ceiling and are
    refused.
- **Server mute is a host control with no operator-facing API or tooling.** But it is carried on the
  controller-to-handler registration contract, and is therefore reachable by **any holder of the
  service credential that contract accepts** (the MC service credential, scope `service.write.mh`).
  It is never "impossible". From story 3 it is **per kind**: once MH-A1 lands, a registration that
  sets a stream's disposition to `DROP_AT_INGRESS` mutes that stream (audio or video), and one that
  clears it unmutes. That path is unsupported, untooled, and MH 19's second triage arm
  ([`mh-incident-response.md` Scenario 19](mh-incident-response.md#scenario-19-server-mute-not-taking-effect-at-ingress)).

Beyond the video-off lever, the only supported remedy for bad media-path behaviour is a **rollback**
(below). It is a remedy, not a media stop control: it drains each MH, MC moves the meetings, and
they continue on the rolled-back build.

### Rollback for the media path

> **Corrected 2026-10-21 (story 3 OPS-A, R-25).** This section read "Redeploy only — `kubectl
> rollout undo`" of the MH Deployments alone, with "Partial rollback: Not available". Applied across the
> story-3 cutover, an MH-only undo lands a v2 MH under v3 clients and MC: it drops every frame as
> `unknown_version` and **silences all audio**. Which rollback applies depends on which side of
> the cutover the two builds are on.

| Property | Within the v3 era (both builds contain story 3) | Across the story-3 cutover |
|---|---|---|
| **Mechanism** | Tree revert + `deploy.sh`, which runs `mh.sh upgrade` over every MH (below). One component, one version back (R-25). | **All together**: MH, MC, the SDK bundle and the config ([Story 3 cutover](#story-3-cutover-see-each-other-order-skew-detection-rollback), layer 3). Never an MH-only undo. |
| **Schema change** | None | None |
| **Data change** | None | None |
| **Feature flag** | None. For a video-only problem, the [video-off lever](#operator-levers-for-media-video-off-and-nothing-else) comes first. | None |
| **MTTR** | One MH rollout | One converge on Kind (`deploy.sh` from the pre-story commit), plus the bundle and user reloads |
| **Partial rollback** | Video only, via the video-off lever (an MC roll, not an MH roll) | Not available |

```bash
# --- WSL2 --- WITHIN THE v3 ERA ONLY. Across the story-3 cutover, see the cutover section.
# MH per-slot Deployments have no rollout history: the rollback IS the converge.
# If <previous-good-commit> predates the slot pool (story 4 I-2), see "ROLLING ACROSS THE
# SLOT-POOL CHANGE" (§Deployment Procedure) first: helper rebuild + cluster recreate.
git checkout <previous-good-commit> && ./infra/kind/scripts/deploy.sh   # mh.sh upgrade, start-new-then-drain-old
./infra/kind/scripts/mh.sh list   # every slot serving on the rolled-back revision, none stale
```

**The rollback is an upgrade, so meetings migrate as in a normal upgrade** (within the v3 era):
each rolled-back MH comes up Available first, then the old one drains and MC moves its meetings
make-before-break — a small blip per meeting, no rejoin ([MH drains on SIGTERM](#mh-drains-on-sigterm)).
Only what MC cannot move by the drain deadline is shed. Across the story-3 cutover the all-together
rollback is still an outage window (above).

**The version-skew detector that survives a rollback.** If a rolled-back component speaks a frame
version its peers do not, the receiving side counts it individually, never collapsed into a
generic decode reject, **specifically** so a version-skewed rollback is detectable. This agrees
with the [skew table](#skew-detection-one-row-per-one-component-skew-across-the-cutover):

- **At MH:**
  `mh_media_frames_dropped_total{direction="ingress",reason="unknown_version"}`. An MH rolled back
  alone across the cutover counts every v3 frame here. A v3 MH under a rolled-back MC whose clients
  still send v2 counts the reverse.
- **At the receiving client:** `dt_client_media_frames_dropped_total{reason="unknown_version"}` (exported).

Within the v3 era, both read zero: there is only one version. **If either rises after a rollback,
the rollback crossed the cutover with only part of the set.** Finish it: roll the rest of the set
back with it, or roll the stray component forward. Never leave the set mixed.

### Post-rollout verification, media path

Run these after the rollout completes. All are pod- or service-level; none carries a meeting,
participant or stream dimension.

```promql
# 1. MH is forwarding at all (should be non-zero once any media session is up).
sum(rate(mh_media_frames_forwarded_total{direction="egress"}[5m]))

# 2. Egress attempts are not dominated by queue overflow.
#    Compare against the MHMediaEgressQueueOverflowRate threshold. `connection_closed`
#    is routine; `no_subscriber` is routine only as a SHORT tail after a sender's last
#    holder leaves -- SUSTAINED is a fault (see Scenario 17 for its two causes).
sum by(reason) (rate(mh_media_frames_dropped_total{direction="egress"}[5m]))

# 3. Policy is applying, not merely arriving.
sum by(outcome) (increase(mh_media_policy_applies_total[15m]))

# 4. MC agrees about what MH applied. Anything but `match` means read MC
#    Scenario 15. (A reply from a restarted MH incarnation is not a push
#    outcome: it is mc_register_meeting_total{status="handler_replaced"},
#    expected after an in-place MH restart at a reused address; story 4 MC-B1.)
#    OUT OF THIS GATE'S SCOPE: an MC-restart floor adoption appears under NO
#    outcome label (it is recorded on mc_media_policy_generation_adoptions_total);
#    it is an MC-rollout event, covered by mc-deployment.md's checklist.
sum by(outcome) (increase(mc_media_policy_pushes_total[15m]))
```

**`mc_register_meeting_total{status="handler_replaced"}` is expected after an in-place MH restart**
(a crash, or a rollout that reuses a slot address). It is a later incarnation answering at a reused
address, not a fault; `MCRegisterMeetingFailureRate` reads
`status="error"` only, and `MCMediaGenerationDivergence` never sees it.

**Related**:
- [`mh-incident-response.md` Scenario 17: Media Datagram Drop](mh-incident-response.md#scenario-17-media-datagram-drop)
- [`mc-incident-response.md` Scenario 15: Media Generation Divergence](mc-incident-response.md#scenario-15-media-generation-divergence)

---

## Rollback

For the MH-WebTransport / MC↔MH-coordination deploy path, see [Rollback criteria](#rollback-criteria) above. For every MH rollback (ADR-0039 §7, §10; story 4 R-30):

- **MH rollback = run the upgrade from the previous checkout**: `git checkout <previous-good-commit>
  && ./infra/kind/scripts/deploy.sh` (it re-renders `mh-template` and runs `mh.sh upgrade`, then the
  baseline top-up; [The MH pool](#the-mh-pool-address-slots-mhsh-and-what-deploy-does-adr-0039-7-10)).
  `mh.sh upgrade` alone does the same against an already-rendered template. **Meetings migrate as in
  a normal upgrade** ([Rollout With Media Flowing](#rollout-with-media-flowing)). There is no
  `kubectl rollout undo` for MH: per-slot Deployments have no rollout history.
- **What survives pruning, so the rollback and an in-flight upgrade can both start**: the images of
  every live MH pod plus the previous revision's (`mh-template` `previous_images`), and every
  ConfigMap generation a live MH pod references (ConfigMaps are never pruned). A mid-upgrade
  old-revision MH can therefore still crash-restart in place.
- **The first deploy of story 4 changes Kind's host port mappings to MH slots, so that
  deploy, and any rollback across it, requires a cluster recreate** (helper rebuild on the host
  first; see the "ROLLING ACROSS THE SLOT-POOL CHANGE" banner in §Deployment Procedure).
- **No database schema change** in story 4: code, config and Kind topology only.

**`EndMeeting` rollout order (story 2 R-20, R-24; holds within an era, never across the story-3 cutover, where everything rolls back together — corrected 2026-10-21).** MH gains the `EndMeeting` RPC before any MC calls it; **roll MH first, and roll back in reverse — MC first**. Rolling MH back alone is safe: the tree revert + `deploy.sh` (`mh.sh upgrade`) starts each MH on the previous hash-suffixed ConfigMap generation, which still exists because nothing prunes generations ([Config-failure triage](#config-failure-triage-three-signals-and-kubectl-logs-is-wrong-for-all-three)), and an MC talking to a one-version-older MH gets `UNIMPLEMENTED` for `EndMeeting`, which MC counts and does not retry — that older MH simply keeps the meeting's state and edges until it restarts, today's pre-teardown behaviour. After an MH deploy, `mh_grpc_requests_total{method="end_meeting"}` and every `mh_media_meeting_teardowns_total{outcome}` series are present at 0; an ABSENT series means the new image is not running.

**Close codes (story 4 MH-CLOSE, ADR-0039 §7) — MH stays at or ahead of the client.** MH
closes every intentional session end with a numeric `MhCloseCode` capsule; the story-4 SDK
(task C1) reads it. Old clients are unaffected (they treat any close alike), so a mixed MH
fleet is safe for them. **After C1 has shipped, do not roll MH back below MH-CLOSE** unless
you accept the consequence: every decline and release then reads to new clients as
transport loss (loss reports, redials, no back-off on `MC_UNAVAILABLE`). **Safe-revert
units and direction — emission first, patch second:** (1) the MH emission (`close.rs`, the
connection wiring) together with its counter, panel and runbook rows reverts as ONE unit, and
that unit is safe to revert alone (the patch stays, unused); (2) the vendored wtransport patch
and its machinery (`[patch.crates-io]`, the `.dockerignore` entry, `dt-guard vendor-patches`,
the audit.sh/_audit_gate vendored plumbing, the dependabot note;
`vendor/patches/wtransport/PATCH.md`) can be reverted only TOGETHER WITH or AFTER (1), never
before it — mh-service calls the patch's API, so reverting the patch alone breaks the next build.
Images: the patch changes `Cargo.lock`, so ALL FOUR service images rebuild.

**MH-2 heartbeat / `EndMeeting` cause coupling (story 4 MH-2; ADR-0039 §1, §6).** MH now refuses a `RegisterMeeting` whose `heartbeat_interval_ms` is 0 and an `EndMeeting` whose `cause` is `UNSPECIFIED`, and heartbeats every held meeting to its MC. **Roll MC (MC-B1) first, then MH (MH-2); roll back in reverse — MH first.**
- **Rolling MC back below MC-B1 while MH-2 is live is UNSAFE.** That MC sends `heartbeat_interval_ms` 0, so MH refuses EVERY `RegisterMeeting` it sends (`INVALID_ARGUMENT`): a total media outage for new and re-pushed meetings. Its `EndMeeting` carries no cause and is refused too, so the meetings it ends keep their streams (the ratchet). Its heartbeat answers are `UNIMPLEMENTED`, counted `mh_mc_heartbeats_total{outcome="error"}` with no action. Roll MH back below MH-2 FIRST.
- **Rolling MH back alone below MH-2 is safe while MC is at MC-B1 and below MC-B2** (verified: MC-B1 never removes a handler on heartbeat silence; only MC-B2's detection does). This MH-only revert is **THE lever for a bad MH-2 deploy** — a jump in `mh_media_handler_releases_total` or in `mh_mc_heartbeat_verdicts_total{outcome="misroute"}` after the roll — because MH-2 has no kill switch. **Once MC-B2 is live, a pre-MH-2 MH sends no heartbeats and is declared dead**: do not roll MH below MH-2 after MC-B2.
- **Signals**: the 0-interval refusal is `mh_grpc_requests_total{method="register_meeting",status="error"}` plus the WARN with `reason="zero_heartbeat_interval"` (no dedicated series; see the 30-minute check); the cause-less `EndMeeting` is `mh_media_meeting_teardowns_total{outcome="rejected_invalid_cause"}`; an MC predating the heartbeat rpc is `mh_mc_heartbeats_total{outcome="error"}`. After an MH-2 deploy every `mh_mc_heartbeats_total`, `mh_mc_heartbeat_verdicts_total` and `mh_media_handler_releases_total` series is present at 0; ABSENT means the new image is not running.
- **Rolling MH back alone below MH-3 is safe** (story 4 MH-3: drain, owner silence, idle timeout as config). The previous image ignores `MH_MAX_IDLE_TIMEOUT_MS` and `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS`, and the new `MH_KEEPALIVE_INTERVAL_MS=2000` still passes its own check against its compiled 30 s idle timeout, so the manifests need not roll back with it. That image sheds sessions ~2 s after SIGTERM (no drain) and idles out a silently dead MH only after 30 s. A mixed window of a NEW browser bundle (first-redial floor 2 s) against an OLD MH (10 s keepalive) only means an earlier first redial — harmless (the redial backs off). **Safe-revert unit:** the MH-3 code, its two keys, the keepalive/floor pair and its series, panels and runbook rows revert as one unit; never revert the keepalive alone (it would break the 3:1 wall against `MH_MAX_IDLE_TIMEOUT_MS=6000` and CrashLoop the new image).
- **Safe-revert unit**: the whole MH-2 change — the heartbeat code, the release-cause handling, the `process_start_epoch_ms` proto deletion (wire-safe both ways: MC only logged it), and their series, panels and runbook rows — reverts as one unit.

**`media_dial` admission coupling (story 4 MH-1; ADR-0039 §3, §5).** MH admits a client ONLY on an MC-minted `media_dial` token verified against the key in the meeting's `RegisterMeetingRequest.media_dial_public_key`, refuses a registration whose key is not exactly 32 bytes (`INVALID_ARGUMENT`, nothing recorded); the dial token is the only connect credential (an old client's string on the reserved `MhConnectRequest` tag 1 is an unknown field, never read). **Deploy order: MC (MC-D) → SDK (C1) → MH (MH-1); roll back in reverse — MH first.**
- **Rolling MC back below MC-D while MH-1 is live is UNSAFE.** That MC sends no key, so MH refuses every `RegisterMeeting` it sends: **new meetings get no media** (and an MC below MC-D mints no dial tokens either). Signal: `mh_grpc_requests_total{method="register_meeting",status="error"}` with the WARN `reason="media_dial_key_length"`.
- **An SDK below C1 sends no `media_dial_token`**: every dial is DECLINED (`failure_reason="malformed"`).
- **Never roll MH back below MH-1 (the MH rollback floor, unconditionally since story 4 P3).** The SDK sends no meeting JWT to MH any more, so a pre-MH-1 MH admits NO dial: a full media-admission outage on that handler, not a degradation.
- **Signals**: `mh_jwt_validations_total{token_type="media_dial",result="failure"}` by `failure_reason` and `mh_media_session_starts_total{outcome="declined_pending_cap"}` (`mh-incident-response.md` Scenario 24).
- **Safe-revert unit**: the single MH-1 commit — the admission switch, the pending-path deletion, the env-test fixture switch to `media_dial_token`, and the config/metric retirement with their panels and runbook rows. Reverting it can never produce an image that accepts both credential types.

**P3 coupling — superseded signalling/connect surfaces retired (story 4 P3; ADR-0039 §4, §5).** `JoinResponse.media_servers`, `SendTarget`/`StreamAssignment.media_handler_url`, `MhConnectionStatus.mh_url` and `MhConnectRequest.join_token` are deleted (tags and names reserved); handlers reach clients only through `MediaHandlerSet`, named everywhere else by `handler_ref`.
- **Deploy order**: P3 ships only after MC-A, C1, MH-1 and T-1 are fleet-wide (every consumer already reads the replacements).
- **Safe-revert unit**: the single P3 commit — proto, regenerated TS, the MC/SDK/env-fixture population lines, the `mc_participant_mh_status_total` emission move and the `reason="cap"` retirement, and these docs. Reverting it is wire-safe in both directions: an old peer's tags are skipped as unknown, and the current SDK never reads the restored fields. The `MCMediaConnectionAllFailed` input (`mc_participant_mh_status_total{state}`) keeps its name, labels and expression across the MC roll, so the alert stays continuous through a mixed fleet and on revert.
- **Hazard — a pre-C1 SDK bundle (including a stale cached browser tab)**: it reads only `media_servers`, which is now always empty, so it dials NOTHING and fails SILENTLY (no client error; signalling and roster work). Such a client reports NOTHING (its update is empty), so it adds no increment to any `mc_participant_mh_status_total` state: the failed share does not move and **`MCMediaConnectionAllFailed` will NOT page for this** (see the Limitation note in `mc-incident-response.md`). A raw connected rate only tracks traffic, so use the normalized signal — connected statuses per successful join, which falls below the expected per-join handler count: `sum(rate(mc_participant_mh_status_total{state="connected"}[5m])) / sum(rate(mc_session_joins_total{status="success"}[5m]))`. A drop after a P3 roll with joins holding steady means stale bundles. Per client, use the empty-fan-out triage in `client-dev-local.md`. Remedy: reload.
- **Floors raised (THE list)**: after P3 never roll MC below MC-A, the SDK below C1, or MH below MH-1.

**`connection_id` coupling (story 2 task 20).** MH now threads its per-session `connection_id` into `NotifyParticipantConnected`/`Disconnected`; MC keys connectivity on it. **Since story 4 MC-B1 this is a HARD ordering:** MC refuses an empty `connection_id`, so rolling MH back below the task-20 image (or an MH pod left on an older image) gets every Connected on that MH **refused** (`sender_id` 0) — its sessions never bind, a total media outage for that handler. With the current fleet every MH sends the field; never roll an MH back below task 20 while an MC-B1 MC is live. Signalled by `mc_mh_notifications_unapplied_total{reason="connection_id_missing"}` rising (see the 30-minute check). The MC-side view of the same coupling is `mc-deployment.md` §Coordination.

---

## References

- **User story**: `docs/user-stories/2026-04-12-mh-quic-connection.md` (R-36, §operations)
- **Story 3 cutover**: `docs/user-stories/2026-10-07-see-each-other.md` (R-23, R-25, R-26; Design §Wire freeze)
- **Companion runbook (active incidents)**: `docs/runbooks/mh-incident-response.md`
- **MC-side post-deploy checklist (companion)**: `docs/runbooks/mc-deployment.md` §"Post-Deploy Monitoring Checklist: MC↔MH Coordination (RegisterMeeting + Notifications)"
- **Metrics catalog**: `docs/observability/metrics/mh-service.md`, `docs/observability/metrics/mc-service.md`
- **Alert rules**: `infra/docker/prometheus/rules/mh-alerts.yaml`, `infra/docker/prometheus/rules/mc-alerts.yaml`
- **ADR-0036**: Media Flow Between Participants — §1 (transport, the application egress queue bound), §8 (MC→MH control plane, the applied-generation echo and its four re-fire triggers), §11 (shed-on-restart, reversed by ADR-0039 §7; media telemetry constraints)
- **ADR-0039**: Media Handler Replacement and Migration — §7 (address slots, `mh.sh`, drain on SIGTERM), §10 (operations), §3 (attempt budget); runbook change list `docs/debates/2026-10-28-mh-replacement-and-migration/runbook-alert-changes.md`
- **ADR-0011**: Observability Framework
- **ADR-0029**: Dashboard / counter conventions (counters vs rates; Category A vs B PromQL)

---

**Last Reviewed**: 2026-05-01
**Next Review**: 2026-06-01
