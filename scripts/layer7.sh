#!/usr/bin/env bash
# Layer 7 — Env-tests (integration) against the live Kind cluster.
#
# TWO Phase-2 suites since task #19 (R-48), run SEQUENTIALLY against the same cluster
# under the same single-attempt budget:
#   1. Rust env-tests — ALWAYS attempted. Built once (`cargo test -p env-tests --features all
#      --no-run`), then ONE BINARY AT A TIME (each test executable that build reports, run
#      directly; then `… --doc`), each under the single per-binary budget
#      DEVLOOP_ENV_TEST_BINARY_BUDGET; every binary runs whatever the earlier ones did
#      (__run_env_tests).
#   2. Browser E2E (`pnpm exec nx run web-app:test:e2e`) — runs WHENEVER Layer 7
#      runs (2026-08-20: the diff-trigger was retired; subject only to its Phase-1g
#      preconditions), AFTER the Rust suite and only when it passed (an env-test FAIL skips
#      the browser suite with a loud stderr note — fixing the Rust failures comes first;
#      the browser suite runs on the retry).
#
# NEVER CONCURRENTLY ON ONE CLUSTER (analysed 2026-10-26 when CI time was the motive,
# re-derived 2026-11-28; do not "parallelise" Phase 2 without re-reading this). THIS BLOCK IS
# THE ONE HOME of the reasons — the runbook (docs/runbooks/devloop-validation.md, Layer 7) points
# here and does not restate them. Neither suite reads a process-wide counter as proof any more
# (operator ruling 2026-11-28: per-meeting log lines and per-session evidence instead), so
# "both suites drive the same counter" is no longer a reason. What the two suites STILL share,
# and why each overlap is not benign:
#   * THE MH SLOT POOL. Both suites bring up RUN-OWNED MHs (env-tests: fixtures/mh_pool.rs;
#     browser: e2e/mhPool.ts for mh-replacement.spec.ts) and both then break them on purpose:
#     env-test S9 (28_mh_egress_admission.rs) drives its own past its stream ceiling, and the
#     pool legs (40_resilience*.rs, 44; the browser MH-replacement legs) kill, freeze and drain
#     theirs. GC places ANY new meeting on ANY registered MH (weighted-random), the other
#     suite's meetings included: such a meeting gets refused streams or loses a handler
#     mid-test — a flaky FAIL billed to the diff — and its edges on that MH break the owner's
#     exclusivity check (`foreign-mh-activity`). The pool's SHAPE is shared too: both suites
#     assert "baseline slots only" around their legs, 42/43 judge every serving slot (43 needs
#     them all to fit one meeting's handler set), and the slots are finite (`mh-no-free-slot`).
#   * GC's VIEW OF THE POOL is NO LONGER shared evidence (2026-11-29): after adding or removing
#     an MH each suite asks GC's `GET /api/v1/media-handlers/selectable` about ITS OWN MH
#     addresses only (fixtures/gc_fleet.rs, e2e/mhLeg.ts), so the other suite adding or
#     removing an MH meanwhile does not move the answer. (A slot address freed by one suite
#     and reused by the other is excluded from the first one's wait.)
#   * THE PER-RUN ORGANIZATION. One Layer-7 run provisions ONE org and hands it to both suites
#     (Phase 1h), so everything keyed by org (the live-meeting cap) is one budget for both.
#   * AC's REGISTRATION RATE WINDOW, keyed by source IP, above the org: the browser cohort is
#     sized against the whole window (e2e/cohort.ts), and the Rust suite registers users from
#     the same address.
# The supported way to overlap them is ONE SUITE PER CLUSTER: the CI-only DEVLOOP_LAYER7_SUITE
# selector below, one CI job per suite, each with its own Kind cluster.
#
# SUITE SELECTOR — DEVLOOP_LAYER7_SUITE=<one of LAYER7_SUITES in lang/_common.sh:
# env-tests | browser-e2e>. Unset/empty = BOTH suites, exactly as described above (every
# devloop, run-story and local caller). Set = ONLY that suite's Phase-1 preconditions and
# Phase-2 run; the other suite's are not touched (env-tests: no 1g dev-cert / Chromium /
# media-codec-profile checks; browser-e2e: no env-test build/run). All
# shared Phase-1 steps (gate, provision, deploy, health, observability, per-run org) still run.
#   TRUST BOUNDARY: it narrows what Layer 7 VALIDATES, so it is a validation-disable lever,
#   and it is refused (PRECONDITION_FAILURE, exit 2) unless GITHUB_ACTIONS is set and
#   DEVLOOP_FMT_CHECK_ONLY is not — the same convenience gate as layer-all.sh `--layers`.
#   GITHUB_ACTIONS is trivially settable, so the gate is NOT what keeps a subset from passing
#   as full Layer 7; three structural facts are: (1) layer-all.sh refuses the variable outside
#   `--layers` shard mode, and shard mode writes no Gate-2 verdict; (2) `--aggregate` requires
#   the layer-7 shards' SUITE= fields to cover LAYER7_SUITES exactly; (3) a subset run emits
#   `STATUS=OK REASON=subset-<suite>-only` FIRST, so the layer's LAYER= line names the subset.
#   Deliberately NOT a DEVLOOP_TEST-gated seam: it redirects and executes nothing, and
#   DEVLOOP_TEST can never be set in CI, where it is needed.
#   An unknown value is PRECONDITION_FAILURE layer7-suite-invalid (never a silent "run both").
#
# ALWAYS-RUN (ADR-0033 §3; user ruling 2026-06-26, task #56): Layer 7 attempts the
# env-test suite on every devloop regardless of diff surface — business-logic changes
# can break integration even when no infra/proto file is touched. The ONLY clean SKIP is
# CI with no devloop helper (no cluster, none provisionable). A LOCAL devloop with a
# missing/dead helper is NOT a skip — it is a LOUD PRECONDITION_FAILURE (a local run always
# expects a cluster), the four-way gate in __layer7_main below. (Socket-absence ALONE does
# not skip; the GITHUB_ACTIONS discriminator splits CI-skip from local-loud — that split is
# what keeps the 6-week silent-skip from relocating to "helper-not-running".)
#
# FOUR terminal lanes, each a STATUS line through the lifecycle (the browser suite adds
# REASON tokens — browser-e2e-passed / browser-e2e-failed / dev-certs-missing /
# playwright-browser-missing / media-codec-profile-unresolved / browser-vp8-unsupported —
# and the selector adds subset-<suite>-only / layer7-suite-invalid / layer7-suite-outside-ci —
# but NO new lanes):
#   SKIPPED-NO-CLUSTER (exit 0) — socket ABSENT + `GITHUB_ACTIONS` set (CI, no cluster, not
#                                 provisionable). The ONLY clean-skip case; below OK. A
#                                 PRESENT socket runs even in CI (forward-compatible).
#   OK                 (exit 0) — every suite that ran was green (both the Rust env-tests
#                                 and the browser E2E, which now always runs — or, in a
#                                 CI shard, the one DEVLOOP_LAYER7_SUITE names, preceded by
#                                 `REASON=subset-<suite>-only`).
#   FAIL               (exit 1) — IMPLEMENTER lane: a suite returned non-zero on a
#                                 confirmed-healthy cluster (the diff's problem), OR
#                                 `provision`/`deploy` failed on the TREE
#                                 (`provision-failed` / `deploy-failed`: the REASON is
#                                 not an environment reason — CLUSTER_ENV_REASONS;
#                                 ADR-0038 applies the tree on every gate).
#   PRECONDITION_FAILURE (exit 2) — OPERATOR lane: a Phase-1 pre-suite step (helper
#                                 liveness / provision or deploy on the ENVIRONMENT / health /
#                                 browser-suite preconditions) failed, OR a LOCAL run
#                                 with no/dead helper (a local devloop ALWAYS expects a
#                                 cluster — never a silent skip).
#
# TWO-PHASE classifier (task #56 ruling #3 — the suite-output log-grep is RETIRED):
#   Phase 1 (pre-suite, deterministic) is the ONLY infra lane (its one implementer-lane exit
#   is a provision/deploy failure the script itself classified as the tree). It brings the cluster to
#   a confirmed-healthy state. Phase 2 runs the suite; ANY non-zero is a test FAIL. We do
#   NOT grep the suite output for "connection refused" etc. — that would let a real test
#   failure whose output happens to contain an infra phrase silently escape as infra
#   (the 6-week silent-skip bug, one level down). Load-bearing asymmetry: when uncertain,
#   default to FAIL/loud, never infra/swallow.
#
# Failure triage: docs/runbooks/devloop-validation.md §6.7 (Layer 7 + §4 two-token convention).
set -euo pipefail
IFS=$'\n\t'

__layer7_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
__repo_root="$(cd "${__layer7_dir}/.." && pwd)"
# shellcheck source=lang/_common.sh
source "${__layer7_dir}/lang/_common.sh"
# shellcheck source=lang/_pnpm.sh
source "${__layer7_dir}/lang/_pnpm.sh"  # NX_PIPELINE_OUTPUT_STYLE for the browser suite
# The bootstrap admin Secret reader and AC's admin-API calls (definitions only; one home
# shared with infra/kind/scripts/deploy.sh).
# shellcheck source=../infra/kind/scripts/lib/ac-clients.sh
source "${__repo_root}/infra/kind/scripts/lib/ac-clients.sh"
# (ac-clients.sh sources lib/internal-tls.sh: AC is https, verified for the AC
# service at the address the helper allocated — ADR-0041.)

# --- Test seams, DEVLOOP_TEST-gated (security; same class as LAYER_SCRIPT_DIR) ---
# These three env overrides REDIRECT or EXECUTE the cluster machinery: the dev-cluster
# binary (DEVLOOP_DEV_CLUSTER_BIN), the helper-socket presence predicate
# (DEVLOOP_HELPER_SOCKET), and the suite's port map (DEVLOOP_PORTS_JSON). Honoring them
# outside the test sentinel would be a silent-validation-disable lever (e.g. point the
# socket at a nonexistent path → mis-gate; point the binary at a stub → fake cluster). So
# they are consulted ONLY under DEVLOOP_TEST=1; in production the paths are the fixed
# ADR-0030 canonical ones (the dev-cluster client itself hardcodes /tmp/devloop/{helper.sock,
# ports.json}). @operations/@security boundary call — mirrors the LAYER_SCRIPT_DIR gate;
# assert_no_ci_sentinel_leak independently reds a DEVLOOP_TEST leak into CI.
if [[ "${DEVLOOP_TEST:-}" == "1" ]]; then
  DEV_CLUSTER="${DEVLOOP_DEV_CLUSTER_BIN:-${__repo_root}/infra/devloop/dev-cluster}"
  DEVLOOP_HELPER_SOCKET="${DEVLOOP_HELPER_SOCKET:-/tmp/devloop/helper.sock}"
  ENV_TEST_PORTS_JSON="${DEVLOOP_PORTS_JSON:-/tmp/devloop/ports.json}"
  # HTTP readiness probe for Phase-1f (command-swap seam — security: gated like the others;
  # the test injects a fake probe keyed on FAKE_{PROM,LOKI}_READY so the obs gate is hermetic).
  HTTP_PROBE="${DEVLOOP_HTTP_PROBE:-curl -fsS -o /dev/null --max-time 5}"
  # Browser-E2E seams (task #19, same trust boundary): the executed suite command
  # (DEVLOOP_BROWSER_E2E_CMD) and the fingerprints-file path the Phase-1g gate reads
  # (DEVLOOP_FINGERPRINTS_JSON — pointing it elsewhere could fake the cert precondition).
  # (The former DEVLOOP_BROWSER_E2E_TRIGGER force-run/skip seam was retired with the
  # diff-trigger — the browser suite now always runs, so there is no branch to pin.)
  BROWSER_E2E_FINGERPRINTS="${DEVLOOP_FINGERPRINTS_JSON:-${__repo_root}/infra/docker/certs/fingerprints.json}"
  BROWSER_E2E_CMD_OVERRIDE="${DEVLOOP_BROWSER_E2E_CMD:-}"
  # Phase-1h org provisioning (R-7): the EXECUTED provisioning script. Same trust boundary as
  # DEVLOOP_DEV_CLUSTER_BIN — pointing it at a stub would fake the per-run organization, so the
  # suites would silently run against whatever org they last used and the cross-run meeting-cap
  # exhaustion R-7 removes would come straight back with every gate still green.
  # DELIBERATELY NOT A SEAM: the generated subdomain itself. An override there would let a
  # PINNED subdomain reach production, which is cross-run org REUSE — the exact defect — wearing
  # a config knob. The self-test observes the generated value through the stub instead.
  SETUP_SH="${DEVLOOP_SETUP_SH:-${__repo_root}/infra/kind/scripts/setup.sh}"
  # AC org-resolution probe (Phase-1h verification). Command-swap seam, gated exactly like
  # HTTP_PROBE: it must return an HTTP STATUS CODE on stdout, because the check discriminates
  # 401 (org resolved, credentials rejected) from 404 (org_extraction failed closed). A
  # pass/fail probe cannot express that distinction.
  #
  # DEVLOOP_ORG_PROBE_TIMEOUT is a PLAIN BUDGET KNOB, not a seam — same class as
  # DEVLOOP_ORG_PROVISION_TIMEOUT, so it is deliberately NOT DEVLOOP_TEST-gated: it redirects
  # nothing and executes nothing, it only moves a deadline. It exists because this cap was the
  # one hardcoded budget on the Phase-1h path while every sibling (DEVLOOP_HEALTH_BUDGET,
  # DEVLOOP_ORG_PROVISION_TIMEOUT, ENV_TEST_TIMEOUT, BROWSER_E2E_TIMEOUT) is tunable — and it
  # is the budget MOST likely to bite. The probe's latency is dominated by AC running bcrypt
  # UNCONDITIONALLY at cost 12 against a dummy hash for non-existent users (a deliberate
  # timing-attack mitigation: ac-service/src/services/token_service.rs, "Always run bcrypt to
  # prevent timing attacks"), so the cost is CPU-bound on a possibly-throttled Kind node, NOT
  # the two indexed lookups. Blowing this budget lands PRECONDITION_FAILURE / ac-unreachable,
  # which under scripts/workflow/run-story.sh is PIPELINE-PRECONDITION -> exit 2 and HALTS THE
  # WHOLE STORY for operator intervention. An operator who has diagnosed a slow node needs a
  # deadline they can move; without the knob the only remedy the runbook could offer was
  # "re-run".
  ORG_PROBE="${DEVLOOP_ORG_PROBE:-curl -s -o /dev/null -w %{http_code} --max-time ${DEVLOOP_ORG_PROBE_TIMEOUT:-10}}"
  # Phase-1g media-codec-profile resolution: the EXECUTED kubectl. Same trust boundary as
  # DEVLOOP_DEV_CLUSTER_BIN — a stub kubectl would fake which profile the browser suite probes.
  KUBECTL_BIN="${DEVLOOP_KUBECTL:-kubectl}"
  INTERNAL_TLS_KUBECTL=("$KUBECTL_BIN")
  # Phase-1h ephemeral-client sweep: the EXECUTED HTTP client of lib/ac-clients.sh (AC_CURL).
  # Same trust boundary — a stub could answer "0 revoked" for an AC it never asked.
  AC_CURL=("${DEVLOOP_AC_CURL:-curl}")
else
  DEV_CLUSTER="${__repo_root}/infra/devloop/dev-cluster"
  DEVLOOP_HELPER_SOCKET="/tmp/devloop/helper.sock"
  ENV_TEST_PORTS_JSON="/tmp/devloop/ports.json"
  HTTP_PROBE="curl -fsS -o /dev/null --max-time 5"
  BROWSER_E2E_FINGERPRINTS="${__repo_root}/infra/docker/certs/fingerprints.json"
  BROWSER_E2E_CMD_OVERRIDE=""
  SETUP_SH="${__repo_root}/infra/kind/scripts/setup.sh"
  ORG_PROBE="curl -s -o /dev/null -w %{http_code} --max-time ${DEVLOOP_ORG_PROBE_TIMEOUT:-10}"
  KUBECTL_BIN="kubectl"
  INTERNAL_TLS_KUBECTL=("$KUBECTL_BIN")
  AC_CURL=(curl)
fi

# NOT a DEVLOOP_TEST-gated seam, deliberately: PLAYWRIGHT_BROWSERS_PATH is Playwright's OWN
# runtime env var — the Phase-1g presence check MUST read the same location the runner will,
# or the gate and the runtime drift. Redirecting it cannot silently disable validation: an
# empty dir fails the gate loudly, and a dir without a real Chromium fails the suite loudly.
PLAYWRIGHT_BROWSERS_DIR="${PLAYWRIGHT_BROWSERS_PATH:-/opt/ms-playwright}"

# Paths of the suite output logs. Named `layer-7-*` so both fall under layer-all.sh's
# existing `rm -f ${DEVLOOP_TMP}/layer-*.log` per-run cleanup (security: token-bearing suite
# logs — RUST_LOG=trace, Playwright request lines etc. — must not persist across runs; the
# 700-perm DEVLOOP_TMP bounds them to same-user, the naming makes them transient). `tee`
# (below) truncates each on its Phase-2 run. NB: Playwright's OWN failure artifacts
# (traces/screenshots under packages/web-app/test-results/) live OUTSIDE DEVLOOP_TMP and are
# retained across runs by design — gitignored, local-only, and they CAN contain live tokens;
# see packages/web-app/e2e/README.md §Artifacts and runbook §6.7.
ENV_TESTS_CRATE_DIR="${__repo_root}/crates/env-tests"
ENV_TEST_LOG="${DEVLOOP_TMP}/layer-7-env-test.log"
BROWSER_E2E_LOG="${DEVLOOP_TMP}/layer-7-browser-e2e.log"

# Story 3 R-28 — the VP8 substrate probe's two Layer-7 files (both REMOVED in Phase 1g before
# anything can write them, so a stale one from an earlier run can never route this one):
#   * the DEPLOYED media-codec-profile, dumped verbatim (every key, `KEY=value`; bash names no
#     key — the key list and its validation live once, in packages/web-app/e2e/configEnv.ts);
#   * the probe's VERDICT FILE, written by packages/web-app/e2e/global-setup.ts ONLY on an
#     unsupported verdict: line 1 a token from VP8_VERDICT_TOKEN_LIST, line 2 a sub-check from
#     VP8_PROBE_SUBCHECKS. Both lists MIRROR packages/web-app/e2e/vp8Probe.ts and are
#     drift-tested by packages/web-app/tests/vp8Probe.test.ts (keep each on ONE line). Nothing
#     else from the file is ever echoed: it is suite-written, so it is validated, not trusted.
MEDIA_CODEC_PROFILE_DUMP="${DEVLOOP_TMP}/layer-7-media-codec-profile.env"
VP8_VERDICT_FILE="${DEVLOOP_TMP}/layer-7-vp8-verdict"
readonly VP8_VERDICT_TOKEN_LIST=(browser-vp8-unsupported)
readonly VP8_PROBE_SUBCHECKS=(webcodecs_unavailable encoder_config_unsupported decoder_config_unsupported encode_failed encode_timeout decode_failed decode_timeout dimension_mismatch)

# Wall-clock budgets, one PER SUITE (the browser suite must never eat the Rust suite's
# budget, or vice versa); Phase-1 bring-up is unbounded here (the helper enforces its own
# setup timeout). The env-test default carries real headroom over the measured Rust
# suite envelope: ~605s on 2026-10-21 (story 3 task 10), which broke the former 600s; then
# ~812s at story 4 task 17 (sum of per-binary times, + compile) and ~945s at story 4
# task 18 on 2026-11-10 (866s through env-test 43, which timed out the former 900s inside 44,
# + 44/45 measured live at 41s/24s, + compile). 1800s kept that envelope near half the
# budget while story 4's resilience legs landed. Measured 2026-11-28 with all of them: ~1,430s
# (sum of the per-binary `STEP=env-test:<name> DURATION=` lines), ~80% of the former 1800s, so
# the default is 2400s (~60%). The per-binary budget below catches a hung binary long before
# this does; this is only the bound on the SUM. The browser default covers the Vite dev-server start (60s webServer
# ceiling) + the specs' own 120s/test ceilings; the suite measured ~556s on 2026-10-24
# (story 3 task 17 added eight video specs + a video partial-connectivity case to the
# former ~4 min), which left the former 600s no headroom, so 1500s keeps the measured
# suite under 40% of the budget. Story 4 C3 (2026-11-13) adds mh-replacement.spec.ts: three
# MH-pool legs, each projected at ~5-7 min from deployed config (MC disconnect grace,
# GC removal settle, mh.sh up/kill/drain, the owned-placement search; e2e/README.md
# §"What the MH-replacement spec asserts"), ~20 min together, so the projected suite is
# ~30 min and the default rises to 3000s (~60%). Re-measure from layer-7-browser-e2e.log's final
# "N passed (Xm)" line before changing it. Both defaults are restated in
# docs/runbooks/devloop-validation.md §6.7, pinned by scripts/layer7.test.sh.
ENV_TEST_TIMEOUT="${DEVLOOP_ENV_TEST_TIMEOUT:-2400}"
# ONE budget for EVERY env-test binary (the lib unit tests, each tests/NN_*.rs, the doctests):
# a binary still running at this many seconds is killed and Layer 7 FAILs
# (env-test-budget-exceeded). Deliberately a single number, not a per-binary table — the point
# is a ceiling no binary may grow past (split or speed up the binary; do not raise this to fit
# one file). Measured 2026-11-28: the slowest binaries are the two 40_resilience_* leg
# binaries at ~175-200s (the former single 40_resilience ran 454-492s and was split for
# this), then 40_resilience and 46 at ~100s and 28 (run-owned MH) at ~85s; re-measure from the `LAYER=7 STEP=env-test:<name> DURATION=`
# lines this script prints for every binary. The suite-wide ENV_TEST_TIMEOUT above stays as
# the backstop on the SUM.
ENV_TEST_BINARY_BUDGET="${DEVLOOP_ENV_TEST_BINARY_BUDGET:-300}"
BROWSER_E2E_TIMEOUT="${DEVLOOP_BROWSER_E2E_TIMEOUT:-3000}"

# -----------------------------------------------------------------------------
# Browser-E2E: ALWAYS RUN whenever Layer 7 runs (2026-08-20)
# -----------------------------------------------------------------------------
# The diff-trigger (task #19's __browser_e2e_triggered + __BROWSER_E2E_TRIGGER_PATHS)
# was RETIRED: gate coverage is now independent of change-detection, so the browser E2E
# suite runs on every Layer-7 run, exactly like the Rust env-tests. It stays subject to
# its Phase-1g preconditions (dev-cert fingerprints + Playwright Chromium) and to the
# sequential-after-Rust / env-red-skips-browser-this-attempt discipline below (and, in a CI
# shard only, to the DEVLOOP_LAYER7_SUITE selector — header §SUITE SELECTOR). There is no
# longer a "no diff" case for the browser suite, so the SKIPPED-NO-DIFF browser-e2e-no-diff
# lane is gone.

# -----------------------------------------------------------------------------
# Cluster-availability gate (the env-awareness the always-run model requires)
# -----------------------------------------------------------------------------

# True iff the helper socket is present (a manageable cluster exists / can be brought up).
# This is ONLY the socket-presence predicate — it does NOT decide skip-vs-loud. The CALLER
# (__layer7_main) splits its FALSE result on GITHUB_ACTIONS: socket ABSENT + CI ⇒ clean SKIP
# (SKIPPED-NO-CLUSTER, exit 0); socket ABSENT + local ⇒ LOUD PRECONDITION_FAILURE (exit 2,
# never a silent skip). Socket PRESENT ⇒ cluster EXPECTED ⇒ a bring-up failure (incl. a
# present-but-dead socket — the helper was supposed to be running) is the OPERATOR lane.
# Args: (none)  Returns: 0 if the helper socket is present, 1 otherwise.
__env_test_cluster_available() {
  [[ -S "$DEVLOOP_HELPER_SOCKET" ]]
}

# The DEVLOOP_LAYER7_SUITE selection, resolved once by __layer7_resolve_suite (empty = all).
__LAYER7_SUITE=""

# True iff suite $1 runs in this invocation (always, when no subset is selected).
# Args: $1=suite name from LAYER7_SUITES  Returns: 0 if it runs, 1 otherwise.
__suite_selected() {
  [[ -z "$__LAYER7_SUITE" || "$__LAYER7_SUITE" == "$1" ]]
}

# Run the Rust env-tests ONE BINARY AT A TIME, each under ENV_TEST_BINARY_BUDGET.
#
# Units: the test executables cargo itself reports having built for the crate
# (`cargo test --no-run --message-format=json` — never a private glob or a second listing, so
# a `tests/NN_x/main.rs` or a `[[test]]` entry cannot be built but silently not run): the lib
# unit tests first, then every test target in name (= NN_) order, then `doc` — the same set,
# in the same order, as one `cargo test -p env-tests`.
#
# Each executable is run DIRECTLY (from the crate directory, with CARGO_MANIFEST_DIR set, as
# cargo would), not through `cargo test`: the budget then bills only the binary's own run —
# never a wait on cargo's build-directory lock (another cargo in this clone) or a rebuild
# after a source edit made mid-run. The one exception is `doc`: doctests have no prebuilt
# executable, so that unit is `cargo test --doc` and its compile is inside its limit.
#
# EVERY unit runs regardless of earlier failures or overruns (the no-fail-fast ruling: one red
# binary must not hide the others' results). A budget kill is SIGTERM to the whole process
# group, then SIGKILL after 10s, so a destructive binary (28, 40_resilience_*, 44: overloaded,
# frozen or killed run-owned MHs) dies without its cleanup. Every binary of the run shares the
# run's MH owner token, so the pool's baseline check alone would ACCEPT the leftover MH as
# "this run's"; instead the next pool leg (`MhPool::run_leg`, any later 28 / 40_resilience_* /
# 44 binary) refuses to start with `PRECONDITION (mh-run-leak)` naming the reclaim command
# (`MhPool::assert_no_run_leak`, the twin of the browser legs' `beforeLeg`). That is the
# intended reading: the overrun is the first failure to fix. (A binary that drives no pool leg
# has no such check and runs beside the leftover MH.)
#
# The suite-wide ENV_TEST_TIMEOUT is enforced on the SUM (build included): each unit's limit
# is clamped to the time remaining, and units that never got to run are named.
#
# Emits exactly ONE env-test STATUS line. Sets ENV_TEST_RC (0 = every unit passed).
ENV_TEST_RC=0
__run_env_tests() {
  local -a base units=() exes=() failed=() over=() notrun=()
  if [[ "${DEVLOOP_TEST:-}" == "1" && -n "${DEVLOOP_ENV_TEST_CMD:-}" ]]; then
    # Split on spaces only (IFS is \n\t here); the seam takes a path to a fake `cargo test`:
    # handed `--no-run --message-format=…` it prints the compiler-artifact lines naming the
    # fake test executables, and handed `--doc` it is the doctest unit.
    IFS=' ' read -r -a base <<<"$DEVLOOP_ENV_TEST_CMD"
  else
    base=(cargo test -p env-tests --features all)
  fi
  local build_json="${DEVLOOP_TMP}/layer-7-env-test-build.json"
  local build_err="${DEVLOOP_TMP}/layer-7-env-test-build.stderr.log"
  local suite_start rc t0 remaining limit suite_hit=0 i u listing
  ENV_TEST_RC=1
  suite_start=$(layer_now)
  : >"$ENV_TEST_LOG"

  # Build once. Diagnostics are rendered to stderr; stdout is the artifact stream.
  set +e
  # Compiler output is STREAMED (stderr and the log) while the build runs — a cold-cache build
  # is minutes long and must not be silent — and kept in $build_err for the messages below.
  # Its stdout, the artifact stream, goes to $build_json only.
  { timeout -k 10 "$ENV_TEST_TIMEOUT" "${base[@]}" --no-run --message-format=json-render-diagnostics \
      2>&1 >"$build_json" | tee "$build_err" | tee -a "$ENV_TEST_LOG" >&2; rc=${PIPESTATUS[0]}; }
  set -e
  emit_step_duration env-test-build "$suite_start"
  if (( rc != 0 )); then
    printf 'Layer7: env-test build (%s --no-run) exited %s — no env-test binary ran (full output: %s).\n' "${base[*]}" "$rc" "$ENV_TEST_LOG" >&2
    if (( (rc == 124 || rc == 137) && $(layer_now) - suite_start >= ENV_TEST_TIMEOUT )); then
      printf 'Layer7: env-test suite hit DEVLOOP_ENV_TEST_TIMEOUT=%ss during the BUILD — not a compile error: a cold cache, or another cargo holding the build lock of this clone (devloop-validation.md §6.7).\n' "$ENV_TEST_TIMEOUT" >&2
    fi
    emit_status FAIL env-tests-failed | tee_collect_statuses
    return 0
  fi
  # "<sort key>\t<unit name>\t<executable>": lib unit tests first, then test targets by name.
  # pipefail is on: a jq failure (an artifact stream that is not JSON) fails the substitution.
  if ! listing="$(jq -r 'select(.reason == "compiler-artifact" and .profile.test == true and .executable != null)
        | (if (.target.kind | index("test")) then "1\t\(.target.name)" else "0\tlib" end) + "\t\(.executable)"' \
        "$build_json" 2>>"$build_err" | LC_ALL=C sort -u)"; then
    printf 'Layer7: could not read the env-test executables from the build output %s: %s\n' "$build_json" "$(tail -n 3 "$build_err" | tr '\n' ' ')" >&2
    emit_status FAIL env-tests-failed | tee_collect_statuses
    return 0
  fi
  while IFS=$'\t' read -r _ u i; do
    [[ -n "$u" ]] || continue
    units+=("$u"); exes+=("$i")
  done <<<"$listing"
  if (( ${#units[@]} == 0 )); then
    printf 'Layer7: the env-test build produced no test executables (%s) — refusing to report a suite that ran nothing.\n' "$build_json" >&2
    emit_status FAIL env-tests-failed | tee_collect_statuses
    return 0
  fi
  units+=(doc); exes+=("")

  for i in "${!units[@]}"; do
    u="${units[$i]}"
    remaining=$(( ENV_TEST_TIMEOUT - ($(layer_now) - suite_start) ))
    if (( remaining <= 0 )); then
      suite_hit=1; notrun+=("$u"); continue
    fi
    limit="$ENV_TEST_BINARY_BUDGET"
    if (( remaining < limit )); then limit="$remaining"; fi
    printf 'Layer7: env-test binary %s (limit %ss)\n' "$u" "$limit" | tee -a "$ENV_TEST_LOG" >&2
    t0=$(layer_now)
    set +e
    if [[ "$u" == doc ]]; then
      timeout -k 10 "$limit" "${base[@]}" --doc 2>&1 | tee -a "$ENV_TEST_LOG"
    else
      ( cd "$ENV_TESTS_CRATE_DIR" && CARGO_MANIFEST_DIR="$ENV_TESTS_CRATE_DIR" exec timeout -k 10 "$limit" "${exes[$i]}" ) 2>&1 | tee -a "$ENV_TEST_LOG"
    fi
    rc=${PIPESTATUS[0]}
    set -e
    emit_step_duration "env-test:${u}" "$t0"
    # timeout(1): 124 = killed at the limit, 137 = needed the SIGKILL follow-up. Both are
    # also what a binary that died on its OWN reports (137 = SIGKILLed, e.g. the OOM killer),
    # so the exit code alone is never read as an overrun: the limit must have elapsed.
    if (( (rc == 124 || rc == 137) && $(layer_now) - t0 >= limit )); then
      if (( limit < ENV_TEST_BINARY_BUDGET )); then
        suite_hit=1; notrun+=("${u} (killed mid-run)")
      else
        over+=("$u")
      fi
    elif (( rc != 0 )); then
      failed+=("${u} (rc ${rc})")
    fi
  done

  if (( ${#failed[@]} == 0 && ${#over[@]} == 0 && suite_hit == 0 )); then
    ENV_TEST_RC=0
    emit_status OK env-tests-passed | tee_collect_statuses
    return 0
  fi

  # No grep: a non-zero binary on a confirmed-healthy cluster is the diff's problem.
  local IFS=$'\n'
  if (( ${#failed[@]} > 0 )); then
    printf 'Layer7: %s env-test binary(ies) FAILED (full output: %s):\n%s\n' "${#failed[@]}" "$ENV_TEST_LOG" "${failed[*]/#/  - }" >&2
  fi
  if (( suite_hit == 1 )); then
    # Same FAIL lane (no reclassification) — but a budget overrun must not read like any
    # other test failure, or it is diagnosed by hand (story 3 task 10's Gate 2).
    printf 'Layer7: env-test suite hit DEVLOOP_ENV_TEST_TIMEOUT=%ss — these binaries did NOT complete:\n%s\nIf no binary hung, the suite outgrew the budget: re-measure from the per-binary "STEP=env-test:<name> DURATION=" lines (devloop-validation.md §6.7).\n' "$ENV_TEST_TIMEOUT" "${notrun[*]/#/  - }" >&2
  fi
  if (( ${#over[@]} > 0 )); then
    printf 'Layer7: %s env-test binary(ies) exceeded the per-binary budget DEVLOOP_ENV_TEST_BINARY_BUDGET=%ss and were KILLED:\n%s\nA test hung, or the binary outgrew the budget: speed it up or split it (devloop-validation.md §6.7). Do not raise the budget to fit one binary. Later failures in this run may be fallout of the kill (leaked test resources).\n' "${#over[@]}" "$ENV_TEST_BINARY_BUDGET" "${over[*]/#/  - }" >&2
    emit_status FAIL env-test-budget-exceeded | tee_collect_statuses
  else
    emit_status FAIL env-tests-failed | tee_collect_statuses
  fi
  return 0
}

# Refuse a suite/per-binary budget that is not a positive whole number of seconds, before any
# cluster work.
__layer7_validate_budgets() {
  # Both feed bash arithmetic (the suite budget is enforced on the SUM, per unit), so a
  # timeout(1)-style suffix ("30m") or 0 (= timeout's "no limit") must be refused up front,
  # not die mid-suite or silently switch a budget off.
  local var
  for var in DEVLOOP_ENV_TEST_TIMEOUT:"$ENV_TEST_TIMEOUT" DEVLOOP_ENV_TEST_BINARY_BUDGET:"$ENV_TEST_BINARY_BUDGET"; do
    if ! [[ "${var#*:}" =~ ^[1-9][0-9]*$ ]]; then
      precondition_fail env-test-budget-invalid \
        "${var%%:*}=${var#*:} is not a positive whole number of seconds" \
        "set ${var%%:*} to seconds as a plain integer (no unit suffix, not 0), or unset it for the default"
    fi
  done
}

# Validate DEVLOOP_LAYER7_SUITE and its trust boundary (header §SUITE SELECTOR), before any
# cluster work. Unset/empty: no-op, both suites. Otherwise exactly one LAYER7_SUITES name,
# under GITHUB_ACTIONS and outside an attesting (DEVLOOP_FMT_CHECK_ONLY) run — else the
# operator lane, loudly. Sets __LAYER7_SUITE.
__layer7_resolve_suite() {
  local sel="${DEVLOOP_LAYER7_SUITE:-}"
  [[ -n "$sel" ]] || return 0
  if ! layer7_suite_known "$sel"; then
    precondition_fail layer7-suite-invalid \
      "DEVLOOP_LAYER7_SUITE=${sel@Q} is not a Layer-7 suite (valid: ${LAYER7_SUITES[*]}; unset = all)" \
      "set exactly one suite name, or unset it to run every suite"
  fi
  if [[ -z "${GITHUB_ACTIONS:-}" || -n "${DEVLOOP_FMT_CHECK_ONLY:-}" ]]; then
    precondition_fail layer7-suite-outside-ci \
      "DEVLOOP_LAYER7_SUITE=${sel} narrows Layer 7 to one suite, which is allowed only in a CI shard (GITHUB_ACTIONS set, not an attesting DEVLOOP_FMT_CHECK_ONLY run) — a devloop / run-story / local Layer 7 runs every suite" \
      "unset DEVLOOP_LAYER7_SUITE"
  fi
  __LAYER7_SUITE="$sel"
  printf 'Layer7: LAYER7_SUITE=%s — CI shard: ONLY this suite runs here; the other Layer-7 suite(s) are NOT run by this invocation. Layer 7 is complete only with its sibling shard(s), which layer-all.sh --aggregate proves.\n' "$sel" >&2
}

# -----------------------------------------------------------------------------
# Operator lane — Phase-1 precondition failure (exit 2 via the lifecycle)
# -----------------------------------------------------------------------------

# Emit the OPERATOR lane: a greppable PRECONDITION_FAILURE banner on stderr (the 3am
# anchor naming the cause + fix) PLUS a STATUS line through tee_collect_statuses so the
# layer aggregate is PRECONDITION_FAILURE and the lifecycle maps it to exit 2. No `trap`
# disarming — the lifecycle's LAYER=/DURATION= anchors still emit on this lane.
# Args: $1=reason-token  $2=human-cause  $3=remediation
# Outputs: stderr banner; stdout STATUS line. Does NOT return (exits via lifecycle).
precondition_fail() {
  local token="$1" cause="$2" fix="$3"
  printf 'PRECONDITION_FAILURE: %s\n  Fix: %s\n' "$cause" "$fix" >&2
  emit_status PRECONDITION_FAILURE "$token" | tee_collect_statuses
  # The layer_lifecycle_begin EXIT trap recomputes the exit code from the aggregated
  # enum (PRECONDITION_FAILURE → 2); the literal arg here is irrelevant. A deliberate
  # end: mark it, or the lifecycle renders UNKNOWN layer-incomplete.
  layer_lifecycle_done
  exit 0
}

# -----------------------------------------------------------------------------
# dev-cluster status parsing (§C.1 — no --json on the helper; ADR-0030 out of scope)
# -----------------------------------------------------------------------------

# Combined stdout+stderr of `dev-cluster status`. The helper client renders the structured
# health as human-readable lines on STDERR (stdout is empty for status), so we merge with
# 2>&1 and grep (§C.1; the ADR-0030 helper has no --json — out of scope). Its exit code is 0
# whenever the QUERY ran, regardless of health — so the exit code is NOT a readiness signal;
# the grep is.
#
# COUPLED: these greps parse the EXACT field lines `infra/devloop/dev-cluster` prints
# (`Cluster exists:`, `Pods healthy:`, `Cluster write in progress:` — its status-summary block,
# ~line 454). Keep the two in sync; a matching cross-ref comment lives there. The self-test's
# fake dev-cluster is a frozen copy of this wording and can't catch real-client drift — this
# comment is the insurance (@operations).
__dev_cluster_status_text() {
  "$DEV_CLUSTER" status 2>&1
}

# True iff the cluster is READY to run the suite. FAIL-CLOSED, positive-match (@operations
# condition 2): requires the POSITIVE tokens `Cluster exists: true` AND `Pods healthy: true`
# AND `Cluster write in progress: false`. Absence of any positive token — pods down OR the client's
# wording drifted — counts as NOT-ready. This is the load-bearing direction: drift/down
# degrades to "not ready → health wait → self-heal / PRECONDITION_FAILURE" (operator lane),
# and structurally CANNOT yield a false-ready that runs the suite against a broken cluster.
# Args: (none)  Returns: 0 if ready, 1 otherwise.
__cluster_ready() {
  local out
  out="$(__dev_cluster_status_text)" || return 1
  grep -qE 'Cluster exists:[[:space:]]+true' <<<"$out" \
    && grep -qE 'Pods healthy:[[:space:]]+true' <<<"$out" \
    && grep -qE 'Cluster write in progress:[[:space:]]+false' <<<"$out"
}

# True while a cluster-building write (provision / deploy / recreate / teardown) is in
# flight — e.g. devloop.sh's eager provision+deploy still running when Layer 7 starts.
# Args: (none)  Returns: 0 if a cluster write is in progress, 1 otherwise.
__cluster_write_in_progress() {
  local out
  out="$(__dev_cluster_status_text)" || return 1
  grep -qE 'Cluster write in progress:[[:space:]]+true' <<<"$out"
}

# Block until an in-flight cluster write finishes (or a bounded timeout). Polls every 10s.
# Args: (none)  Returns: 0 when no longer in progress, 1 on timeout.
__poll_write_idle() {
  local waited=0 budget="${DEVLOOP_SETUP_POLL_BUDGET:-900}"
  while __cluster_write_in_progress; do
    if (( waited >= budget )); then
      return 1
    fi
    sleep 10
    waited=$(( waited + 10 ))
  done
  return 0
}

# The devloop cluster's name from ports.json (empty when unresolvable — the CALLER decides the
# failure, never a default) and its kubectl context. ONE home for both derivations: Phase 1h
# (per-run org) and Phase 1g (media-codec-profile) use them.
# The `|| true` swallows nothing: every caller inspects the value it produced.
__devloop_cluster_name() {
  jq -r '.cluster_name // empty' "$ENV_TEST_PORTS_JSON" 2>/dev/null || true
}
__kind_context() {  # $1 = cluster name
  printf 'kind-%s' "$1"
}

# Story 3 R-28: resolve the DEPLOYED media-codec-profile and dump it for the browser suite's VP8
# substrate probe. The ConfigMap is content-addressed (hash-suffixed, ADR-0038 §2), so its name
# is read off the LIVE mc-service pods — MC is the service that directs the codec to browsers —
# the same rule as crates/env-tests/src/fixtures/kube.rs:resolve_generation: skip terminating
# pods, collect every configMapKeyRef / configMapRef / volume / projected-volume ConfigMap name,
# refuse a BARE (unhashed) name, and require EXACTLY ONE `media-codec-profile-<hash>` generation,
# <hash> being kustomize's 10 lowercase-alphanumeric characters (zero = not wired; more = a
# rollout in flight).
# ANCHOR (DRY): a deliberate bash TWIN of kube.rs's resolve_generation / referenced_configmaps /
# is_generation_of (bash cannot call the Rust). Held to the same cases by scripts/layer7.test.sh
# (projected volume, wrong-length hash, bare name, 0/2 generations); change both together. Then the ConfigMap's data, every key, verbatim. Reads only
# pods and that one ConfigMap — never a Secret. Every failure is decided on exit status /
# counts, pre-suite, and is the OPERATOR lane: media-codec-profile-unresolved.
# Args: $1=kube context  $2=output file
__dump_media_codec_profile() {
  local context="$1" out="$2" pods_json names gen
  local err="${DEVLOOP_TMP}/layer-7-media-codec-profile.stderr.log"
  local fix="kubectl --context ${context} -n dark-tower get pods -l app=mc-service -o yaml | grep media-codec-profile; wait for an in-flight rollout to settle, or redeploy (dev-cluster deploy), then re-run Layer 7"
  pods_json="$("$KUBECTL_BIN" --context "$context" -n dark-tower get pods -l app=mc-service -o json 2>"$err")" \
    || precondition_fail media-codec-profile-unresolved \
      "could not list the mc-service pods in context ${context} to resolve the deployed media-codec-profile: $(tail -n 3 "$err" | tr '\n' ' ')" \
      "$fix"
  # A jq failure is its OWN cause (an unparseable pod list), never folded into the
  # "0 generations = not wired" branch below — same device as the kubectl call above.
  names="$(jq -r '
      [ .items[] | select(.metadata.deletionTimestamp == null) | .spec as $s
        | ( ([$s.containers[]?, $s.initContainers[]?]
              | map((.env[]?.valueFrom.configMapKeyRef.name // empty),
                    (.envFrom[]?.configMapRef.name // empty))[]),
            ($s.volumes[]?.configMap.name // empty),
            ($s.volumes[]?.projected.sources[]?.configMap.name // empty) ) ]
      | map(select(startswith("media-codec-profile"))) | unique | .[]' <<<"$pods_json" 2>>"$err")" \
    || precondition_fail media-codec-profile-unresolved \
      "could not parse the mc-service pod list: $(tail -n 3 "$err" | tr '\n' ' ')" \
      "$fix"
  if grep -qx 'media-codec-profile' <<<"$names"; then
    precondition_fail media-codec-profile-unresolved \
      "a live mc-service pod references the BARE ConfigMap name media-codec-profile: it is not content-addressed (ADR-0038 §2), so the deployed profile cannot be identified" \
      "$fix"
  fi
  names="$(grep -xE 'media-codec-profile-[a-z0-9]{10}' <<<"$names" || true)"
  if [[ -z "$names" || "$(printf '%s\n' "$names" | wc -l)" -ne 1 ]]; then
    precondition_fail media-codec-profile-unresolved \
      "the live mc-service pods reference $( [[ -z "$names" ]] && echo 0 || printf '%s\n' "$names" | wc -l) generation(s) of the media-codec-profile ConfigMap (need exactly one: zero = not wired, more = a rollout in flight)" \
      "$fix"
  fi
  gen="$names"
  # A multi-line value cannot be one `KEY=value` line: refused (jq error → non-zero), never
  # truncated into a silently different profile.
  "$KUBECTL_BIN" --context "$context" -n dark-tower get configmap "$gen" -o json 2>>"$err" \
    | jq -r '.data // {} | to_entries[]
        | if (.value | test("\n")) then error("multi-line value") else "\(.key)=\(.value)" end' \
    >"$out" 2>>"$err" \
    || precondition_fail media-codec-profile-unresolved \
      "could not read the deployed ConfigMap ${gen} (or a value spans lines): $(tail -n 3 "$err" | tr '\n' ' ')" \
      "kubectl --context ${context} -n dark-tower get configmap ${gen} -o yaml"
  if [[ ! -s "$out" ]]; then
    precondition_fail media-codec-profile-unresolved \
      "the deployed ConfigMap ${gen} has no data" \
      "kubectl --context ${context} -n dark-tower get configmap ${gen} -o yaml; redeploy (dev-cluster deploy)"
  fi
}

# Story 3 R-28: route a FAILED browser suite by the VP8 verdict file, fail-closed. Calls
# precondition_fail (does not return) ONLY when line 1 is exactly a VP8_VERDICT_TOKEN_LIST token
# AND line 2 is exactly a VP8_PROBE_SUBCHECKS member; returns 1 otherwise (the caller keeps
# today's FAIL). No file, an empty file, a garbage token, or a bad sub-check all stay FAIL — a
# forged file can at most turn a FAIL into a loud halt, never into green. Only validated values
# reach the status output; the file is never echoed.
__route_vp8_verdict() {
  [[ -f "$VP8_VERDICT_FILE" ]] || return 1
  local line1 line2 token="" sub="" t
  line1="$(sed -n 1p "$VP8_VERDICT_FILE")"
  line2="$(sed -n 2p "$VP8_VERDICT_FILE")"
  for t in "${VP8_VERDICT_TOKEN_LIST[@]}"; do
    if [[ "$line1" == "$t" ]]; then token="$t"; fi
  done
  if [[ -z "$token" ]]; then
    printf 'Layer7: a VP8 verdict file exists but line 1 is not a routable token — NOT routed; the browser failure stays FAIL (implementer lane).\n' >&2
    return 1
  fi
  for t in "${VP8_PROBE_SUBCHECKS[@]}"; do
    if [[ "$line2" == "$t" ]]; then sub="$t"; fi
  done
  if [[ -z "$sub" ]]; then
    printf 'Layer7: the VP8 verdict file names %s but line 2 is not a known probe sub-check — NOT routed; the browser failure stays FAIL (implementer lane).\n' "$token" >&2
    return 1
  fi
  precondition_fail "$token" \
    "the browser test substrate cannot encode/decode VP8 at the DEPLOYED media-codec-profile (R-28) — failed sub-check: ${sub} (*_timeout = a WebCodecs step hung, *_failed = it errored or produced nothing). Probed profile: ${MEDIA_CODEC_PROFILE_DUMP}; the probe's own error in ${BROWSER_E2E_LOG} prints its values" \
    "FIRST check whether this change touched infra/services/media-codec-profile/ or the Kind profile patch (infra/kubernetes/overlays/kind/services/media-codec-profile/) — a profile Chromium cannot encode lands here, not as a test FAIL. Otherwise check the Playwright Chromium pin/bake (infra/devloop). Never edit the probe to pass; docs/runbooks/devloop-validation.md §6.7"
}

# Wait (bounded) for the cluster to become healthy. `dev-cluster deploy` itself waits for
# every root workload's rollout; this poll is the belt-and-braces check on the HELPER's
# view (`dev-cluster status`), which can still lag a just-completed rollout (terminating
# old pods). Poll every 10s up to a budget; only a genuinely stuck cluster trips
# PRECONDITION_FAILURE.
# Args: $1=budget-seconds (default 300)  Returns: 0 when ready, 1 on timeout.
# Uses REAL wall-clock (layer_now) rather than counting sleeps, so the budget is
# honoured against actual elapsed time — each __cluster_ready poll itself costs
# wall-clock (kubectl get pods, and now the apiserver-reachability probe), so a
# sleep-counter would overrun the stated budget and make the emitted "within Ns"
# cause string a lie.
__wait_cluster_ready() {
  local budget="${1:-300}" start
  start=$(layer_now)
  until __cluster_ready; do
    if (( $(layer_now) - start >= budget )); then
      return 1
    fi
    sleep 10
  done
  return 0
}

# Bounded poll of an HTTP readiness endpoint (Phase-1f observability gate — task #56 user
# ruling (a)). Mirrors __wait_cluster_ready's poll shape but for an HTTP /ready. Uses the
# DEVLOOP_TEST-gated $HTTP_PROBE (fixed curl in production; a fake in the self-test). A 2xx
# answer (curl -f exits 0) ends the poll. budget=0 ⇒ one probe then timeout (no sleep).
# Args: $1=url  $2=budget-seconds (default 300)  Returns: 0 ready / 1 timeout.
__wait_http_ready() {
  local url="$1" budget="${2:-300}" waited=0
  # $HTTP_PROBE is a multi-word command string ("curl -fsS -o /dev/null --max-time 5").
  # This script runs under IFS=$'\n\t' (no space), so an UNQUOTED $HTTP_PROBE would NOT
  # word-split into argv — the whole string would be treated as a single command name and
  # fail with exit 127 (command-not-found) on every probe, manifesting as a phantom
  # observability-*-not-ready against a perfectly healthy endpoint. Split on space into an
  # array so the probe runs regardless of the script's IFS (mirrors the DEVLOOP_ENV_TEST_CMD
  # `IFS=' ' read -r -a` handling in __layer7_main).
  local -a probe; IFS=' ' read -r -a probe <<<"$HTTP_PROBE"
  # Through lib/internal-tls.sh: an https URL (AC) is verified for the service
  # declared for its address; any other URL is probed unchanged.
  local -a INTERNAL_TLS_CURL=("${probe[@]}")
  until internal_tls_curl "$url" >/dev/null 2>&1; do
    if (( waited >= budget )); then
      return 1
    fi
    sleep 5
    waited=$(( waited + 5 ))
  done
  return 0
}

# One invocation of a dev-cluster WRITE verb, optionally `timeout`-wrapped.
# DEVLOOP_DC_WRITE_TIMEOUT (a caller `local`) wraps the call in coreutils
# `timeout` so a wedged helper can't hang the caller; unset ⇒ unbounded (the
# helper enforces its own write timeout). Merges stderr so the client's health/
# summary/self-heal lines (all on stderr) are captured.
# Args: <verb...>  Outputs: combined stdout+stderr on stdout  Returns: verb rc.
__dc_write_once() {
  if [[ -n "${DEVLOOP_DC_WRITE_TIMEOUT:-}" ]]; then
    timeout "$DEVLOOP_DC_WRITE_TIMEOUT" "$DEV_CLUSTER" "$@" 2>&1
  else
    "$DEV_CLUSTER" "$@" 2>&1
  fi
}

# The ONE home for busy-tolerant dev-cluster WRITE dispatch (@operations condition
# 4, @dry-reviewer one-home). The helper serializes writes behind a mutex; if
# another write holds it (typically devloop.sh's eager provision+deploy still running when
# Layer 7 starts) the verb returns non-zero with a `(busy)` error. That is a
# transient race, NOT a failure — short-circuiting it to PRECONDITION_FAILURE
# would spuriously red the operator lane. So on a busy result, wait the in-flight
# write out (__poll_write_idle) and retry ONCE; a non-busy non-zero is genuine.
#
# CAPTURES AND PRINTS on BOTH attempts (load-bearing): printing relays deploy.sh's
# `REASON=insufficient-disk` banner into layer-7.stderr.log (operators grep it —
# docs/runbooks/devloop-validation.md §6.7); the capture is REPOPULATED on the
# retry so a verb that succeeds on the busy-retry is classified from the RETRY's
# output, not the busy attempt's. Sets globals DC_WRITE_RC + DC_WRITE_OUT for
# callers (e.g. __self_heal_recreate parses the helper's SELF_HEAL line out of
# DC_WRITE_OUT).
# Args: <verb...>  Returns: the verb's exit code (0 on success).
DC_WRITE_RC=0
DC_WRITE_OUT=""
__dev_cluster_write() {
  local out rc
  out="$(__dc_write_once "$@")"; rc=$?
  printf '%s\n' "$out" >&2
  if (( rc != 0 )) && grep -qiE '\(busy\)|in.?flight write|another write' <<<"$out"; then
    if ! __poll_write_idle; then
      DC_WRITE_RC=1; DC_WRITE_OUT="$out"; return 1
    fi
    out="$(__dc_write_once "$@")"; rc=$?   # REPOPULATE — classify from the retry
    printf '%s\n' "$out" >&2
  fi
  DC_WRITE_RC=$rc
  DC_WRITE_OUT="$out"
  return "$rc"
}

# The remedy when the HOST helper predates this tree's verbs (ADR-0030 corollary: the helper
# is built from the host checkout, the client and this script from the devloop's tree). The
# old helper answers `invalid command: <verb> (invalid_command)`; that is a version skew, not
# a cluster fault, and it is never papered over with a fallback to an older verb.
__fail_if_helper_lacks_verb() {  # $1 = verb
  if grep -qF '(invalid_command)' <<<"$DC_WRITE_OUT"; then
    precondition_fail helper-verb-unsupported \
      "the host devloop helper rejected 'dev-cluster $1' as an unknown command — it was built from a tree older than this one (ADR-0030: the helper cannot validate its own changes)" \
      "rebuild and restart the helper on the HOST from this tree (re-run infra/devloop/devloop.sh), then re-run Layer 7. Do NOT fall back to an older verb"
  fi
}

# The `<VERB>_FAILED REASON=… …` line provision.sh / deploy.sh prints on failure
# (relayed in the helper's output), or empty when there is none.
# Args: $1 = provision|deploy
__cluster_failed_line() {
  local prefix
  prefix="$(tr '[:lower:]' '[:upper:]' <<<"$1")_FAILED"
  grep -m1 -oE "${prefix} REASON=[a-z-]+( STEP=[a-z_]+)?( MH_TOKEN=[a-z-]+ SLOT=[0-9-]+)?( WORKLOADS=[^[:space:]]*)?" <<<"$DC_WRITE_OUT" || true
}

# The cluster-failure REASONs that are the ENVIRONMENT (operator lane,
# PRECONDITION_FAILURE cluster-<verb>-failed) — ONE list for provision and deploy.
# provision.sh / deploy.sh classify each failure at the source (the shared bounded
# probes live in infra/kind/scripts/lib/common.sh:classify_env_failure); EVERY other
# reason — rollout-failed, collector-rollout-failed, step-failed at any step, or a
# reason this list has never heard of — is the TREE (implementer lane, FAIL
# <verb>-failed): under ADR-0038 both verbs apply the tree on every gate, so a
# code-caused failure is the common case, and routing it to the operator would
# hide it from the implementer. Fail-closed by construction: an unlisted reason
# is FAIL. scripts/layer7.test.sh extracts every reason both scripts can emit and
# pins that each lands where this list says.
readonly CLUSTER_ENV_REASONS=(runtime-unreachable runtime-incapable apiserver-unreachable insufficient-disk prerequisite-missing blueprint-missing blueprint-changed blueprint-unreadable image-ref-read-failed operator-declined port-held kind-config-unrendered)

# Emit the IMPLEMENTER lane for a failure Phase 1 attributes to the tree: a stderr
# banner plus STATUS=FAIL through the lifecycle (exit 1). Mirrors precondition_fail.
# Args: $1=reason-token  $2=cause  $3=fix
implementer_fail() {
  printf 'FAIL: %s\n  Fix: %s\n' "$2" "$3" >&2
  emit_status FAIL "$1" | tee_collect_statuses
  layer_lifecycle_done
  exit 0
}

# THE routing of a failed `provision` or `deploy`, by the REASON of its
# `<VERB>_FAILED` line (see CLUSTER_ENV_REASONS). No line at all means the script
# never reached its EXIT trap (the helper or transport failed, or it was killed) —
# the environment. Does not return.
# Args: $1 = provision|deploy
__cluster_failure_lane() {
  local verb="$1" line reason env
  line="$(__cluster_failed_line "$verb")"
  if [[ -z "$line" ]]; then
    precondition_fail "cluster-${verb}-failed" \
      "dev-cluster ${verb} failed and produced no ${verb^^}_FAILED line: the helper or its transport failed, or ${verb}.sh was killed before its EXIT trap (${verb}.sh prints one on every failure it survives)" \
      "inspect /tmp/devloop/helper.log and the relayed output above; re-run Layer 7 once the helper is healthy"
  fi
  reason="$(sed -E 's/^[A-Z]+_FAILED REASON=([a-z-]+).*/\1/' <<<"$line")"
  for env in "${CLUSTER_ENV_REASONS[@]}"; do
    if [[ "$reason" == "$env" ]]; then
      precondition_fail "cluster-${verb}-failed" \
        "dev-cluster ${verb} failed on the ENVIRONMENT — ${line}" \
        "read the relayed ${verb} output above and docs/runbooks/devloop-validation.md §6.7 (${reason})"
    fi
  done
  implementer_fail "${verb}-failed" \
    "dev-cluster ${verb} failed on the TREE — ${line}" \
    "the relayed ${verb} output above carries the detail; docs/runbooks/devloop-validation.md §6.7. An unfamiliar REASON (not in CLUSTER_ENV_REASONS) is routed here fail-closed — if it is genuinely environmental, add it to that list"
}

# -----------------------------------------------------------------------------
# Self-heal (Guard-C symbol: __self_heal_cluster) — the SOLE cluster-unhealthy
# emitter. Reached only when __wait_cluster_ready timed out at the :health-confirm
# gate. A bounded, LOUD, SCOPED, once-per-helper-lifetime recovery:
#   LOUD    — every reached path emits a greppable `SELF_HEAL CASE=` line BEFORE
#             its precondition_fail (which exits); absence of a CASE= line on a
#             cluster-unhealthy log = self-heal did not run = a regression.
#   SCOPED  — a destroy is requested ONLY on a POSITIVE `apiserver unreachable`
#             (control-plane container down) or `Cluster exists: false`; `unknown`
#             fails closed (probe-inconclusive → escalate, never destroy).
#   BOUNDED — the destructive `dev-cluster recreate` is a distinct helper verb
#             that RE-CONFIRMS control-plane-dead host-side and is bounded to one
#             per helper lifetime by an in-helper AtomicBool (survives the Gate-2
#             outer retry).
# -----------------------------------------------------------------------------

# Single-source default for the self-heal write-verb (recreate/restore) `timeout`
# wrapper (@dry-reviewer C4): generous (> the provision+deploy envelope) so a wedged helper
# can't hang recovery, but bounded. The `local DEVLOOP_DC_WRITE_TIMEOUT` pattern
# must repeat per-verb (a global would apply the timeout to Phase-1 provision/deploy too),
# but the DEFAULT value must not.
readonly SELF_HEAL_WRITE_TIMEOUT_DEFAULT=900

# Escalation shared by the recreate/restore failure paths (the automated fix ran
# and the cluster is still unhealthy). Exits via precondition_fail.
__self_heal_escalate_failed() {
  precondition_fail cluster-self-heal-failed \
    "the automated self-heal (recreate/restore) already ran and the cluster still did not become healthy on re-verify" \
    "the automated recreate/restore already ran and failed — do NOT run teardown + provision + deploy (the self-heal just tried exactly that). Inspect \${DEVLOOP_TMP:-/tmp/devloop}/self-heal-evidence-* + /tmp/devloop/helper.log, check host disk/resources for a fresh KIND cluster, then escalate to the host/operator"
}

# Validate the helper-reported EVIDENCE_LEAF and compose the container-side
# EVIDENCE= value. Closes the enum at the log surface (@observability): a
# `capture-failed:<reason>` passes through ONLY if <reason> is in the closed set,
# else ⇒ `capture-failed:unrecognized-reason` (so §8's enumeration is true by
# construction, not by helper good behaviour); a leaf must match
# `^self-heal-evidence-…$` (no `/`, no `..`) or it becomes
# `capture-failed:malformed-leaf` rather than composing an untrusted path.
# ANCHOR (DRY): the closed `capture-failed:` set is mirrored in three places —
# the Rust producers in crates/devloop-helper/src/commands.rs (capture_evidence_bundle),
# this shell validator, and the §8 row in docs/runbooks/devloop-validation.md.
# Add a member to all three together.
# Args: $1=raw EVIDENCE_LEAF value  Outputs: the composed EVIDENCE= value.
__self_heal_compose_evidence() {
  local raw="$1"
  if [[ -z "$raw" ]]; then
    printf 'capture-failed:no-evidence-line'
    return
  fi
  # `none` is the helper's sentinel for "no bundle captured" (refused /
  # already-attempted / restore paths) — pass through, it is not a leaf.
  if [[ "$raw" == "none" ]]; then
    printf 'none'
    return
  fi
  if [[ "$raw" == capture-failed:* ]]; then
    case "${raw#capture-failed:}" in
      bundle-dir-unwritable|timeout-unavailable|no-evidence-line|malformed-leaf|unrecognized-reason)
        printf '%s' "$raw" ;;
      *) printf 'capture-failed:unrecognized-reason' ;;
    esac
    return
  fi
  if [[ "$raw" =~ ^self-heal-evidence-[0-9A-Za-z_-]+$ ]]; then
    printf '%s/%s' "${DEVLOOP_TMP:-/tmp/devloop}" "$raw"
  else
    printf 'capture-failed:malformed-leaf'
  fi
}

# Parse the helper's `SELF_HEAL HELPER_OUTCOME=<o> ATTEMPT=<n>/<max>
# EVIDENCE_LEAF=<leaf>` transport line (client-rendered from the structured
# CommandResult.data.self_heal) out of DC_WRITE_OUT. Sets SH_OUTCOME / SH_ATTEMPT
# / SH_LEAF. The outcome is AUTHORITATIVE from HELPER_OUTCOME= (a structured
# field), NOT scraped prose. No line (transport/helper failure) ⇒ a synthetic
# failed outcome with the no-evidence-line marker.
__self_heal_parse_helper_line() {
  local out="$1" hl
  hl="$(grep -E 'SELF_HEAL HELPER_OUTCOME=' <<<"$out" | tail -1)"
  if [[ -n "$hl" ]]; then
    SH_OUTCOME="$(sed -n 's/.*HELPER_OUTCOME=\([^ ]*\).*/\1/p' <<<"$hl")"
    SH_ATTEMPT="$(sed -n 's/.*ATTEMPT=\([^ ]*\).*/\1/p' <<<"$hl")"
    SH_LEAF="$(sed -n 's/.*EVIDENCE_LEAF=\([^ ]*\).*/\1/p' <<<"$hl")"
  else
    SH_OUTCOME="recreate-failed"; SH_ATTEMPT="0/1"; SH_LEAF=""
  fi
  [[ -n "$SH_OUTCOME" ]] || SH_OUTCOME="recreate-failed"
  [[ -n "$SH_ATTEMPT" ]] || SH_ATTEMPT="0/1"
}

# Case A: apiserver-unreachable → the guarded, host-re-confirmed recreate.
# Args: $1=health budget seconds. Returns 0 on recovery; otherwise exits via
# precondition_fail.
__self_heal_recreate() {
  local budget="$1"
  # Bound the recreate (teardown + provision + deploy) so a wedged helper can't hang
  # recovery; generous (> that envelope). `local` is visible to __dc_write_once.
  local DEVLOOP_DC_WRITE_TIMEOUT="${DEVLOOP_SELF_HEAL_WRITE_TIMEOUT:-$SELF_HEAL_WRITE_TIMEOUT_DEFAULT}"
  __dev_cluster_write recreate || true   # rc/output consumed via DC_WRITE_* below
  local SH_OUTCOME SH_ATTEMPT SH_LEAF evidence
  __self_heal_parse_helper_line "$DC_WRITE_OUT"
  evidence="$(__self_heal_compose_evidence "$SH_LEAF")"

  case "$SH_OUTCOME" in
    recreated)
      if __wait_cluster_ready "$budget"; then
        printf 'SELF_HEAL RESULT=recovered ACTION=recreate ATTEMPT=%s EVIDENCE=%s\n' \
          "$SH_ATTEMPT" "$evidence" >&2
        return 0
      fi
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-failed\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      __self_heal_escalate_failed
      ;;
    recreate-refused-cluster-alive)
      # NOT a container-visibility/kubeconfig problem (@observability F3 /
      # @paired-operations): reachability is container-INSPECT-based and
      # kubeconfig-independent, and the SAME host-side probe runs at classify
      # (cmd_status) and at the destroy gate (cmd_recreate) — the container never
      # probes independently. A refusal here means the helper's own probe
      # DISAGREED WITH ITSELF across the interval (unreachable/absent at T1,
      # Reachable at T2): a flap/race, or the cluster came up in between. So it is
      # a raced observation, and `restore-kubeconfig` cannot change an
      # inspect-based verdict.
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-refused-cluster-alive\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      precondition_fail cluster-self-heal-probe-inconclusive \
        "the helper's own host-side probe reported the control plane unreachable at classification time and Reachable moments later at the destroy gate — the two host-side observations DISAGREE (a flap/race, or the cluster came up between them), so the destroy was correctly declined; the cluster is very likely fine" \
        "re-run 'dev-cluster status'; if it now shows healthy, re-run the devloop. If it repeats, the control plane is FLAPPING — /tmp/devloop/helper.log has both observations. This is NOT a kubeconfig problem (do NOT run 'dev-cluster restore-kubeconfig' — it cannot change an inspect-based reachability verdict); do NOT force a destroy"
      ;;
    recreate-refused-inconclusive)
      # Refused because the host could NOT determine the control-plane state
      # (container runtime down, or inspect errored/timed out) — NOTHING was
      # confirmed, alive or dead. Opposite operator action from
      # refused-cluster-alive: a HOST container-runtime problem, NOT a kubeconfig
      # one (Security F2). The helper's refusal eprintln records the observed
      # reachability=/cluster_exists= in helper.log.
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-refused-inconclusive\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      precondition_fail cluster-self-heal-probe-inconclusive \
        "the host could NOT determine the control-plane state (the container runtime is unreachable, or 'inspect' errored/timed out) and refused to destroy — nothing was confirmed, alive OR dead; failing closed" \
        "check the HOST CONTAINER RUNTIME (podman/docker daemon up?) + /tmp/devloop/helper.log (the helper's refusal line records the observed reachability=/cluster_exists=) — NOT the kubeconfig. The cluster state is UNKNOWN, not confirmed alive; do NOT force a destroy until the runtime is back and 'dev-cluster status' can answer"
      ;;
    recreate-already-attempted-this-helper-lifetime)
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-already-attempted-this-helper-lifetime\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      __self_heal_escalate_failed
      ;;
    recreate-failed)
      # Genuine failure (helper reported recreate-failed, or the transport line
      # was absent so __self_heal_parse_helper_line synthesized it).
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-failed\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      __self_heal_escalate_failed
      ;;
    *)
      # DRIFT DETECTOR (dry-F2): the helper reported a HELPER_OUTCOME this shell
      # version has no arm for — a SelfHealOutcome Rust variant added without the
      # matching case here. Symmetric with capture-failed:unrecognized-reason:
      # escalate LOUDLY as a code defect rather than silently misclassifying it
      # as recreate-failed (a wrong operator lane). ANCHOR (DRY): a new
      # SelfHealOutcome variant must add BOTH a Rust site and an arm above.
      printf 'SELF_HEAL RESULT=failed ACTION=recreate ATTEMPT=%s EVIDENCE=%s DETAIL=recreate-unrecognized-outcome\n' \
        "$SH_ATTEMPT" "$evidence" >&2
      precondition_fail cluster-self-heal-failed \
        "the helper reported a self-heal outcome '${SH_OUTCOME}' this Layer-7 shell version does not recognize — a Rust↔shell vocabulary DRIFT (a SelfHealOutcome variant was added without the matching __self_heal_recreate arm)" \
        "this is a CODE defect, not an environment problem: add a '${SH_OUTCOME}' arm to __self_heal_recreate + a row to docs/runbooks/devloop-validation.md §8; inspect /tmp/devloop/helper.log"
      ;;
  esac
}

# Case B: kubeconfig-stale → the non-destructive restore-kubeconfig.
# Args: $1=health budget seconds. Returns 0 on recovery; otherwise exits.
__self_heal_restore_kubeconfig() {
  local budget="$1"
  local DEVLOOP_DC_WRITE_TIMEOUT="${DEVLOOP_SELF_HEAL_WRITE_TIMEOUT:-$SELF_HEAL_WRITE_TIMEOUT_DEFAULT}"
  __dev_cluster_write restore-kubeconfig || true
  local SH_OUTCOME SH_ATTEMPT SH_LEAF
  __self_heal_parse_helper_line "$DC_WRITE_OUT"
  if [[ "$SH_OUTCOME" == "restored" ]] && __wait_cluster_ready "$budget"; then
    printf 'SELF_HEAL RESULT=recovered ACTION=restore-kubeconfig ATTEMPT=%s EVIDENCE=none\n' \
      "$SH_ATTEMPT" >&2
    return 0
  fi
  printf 'SELF_HEAL RESULT=failed ACTION=restore-kubeconfig ATTEMPT=%s EVIDENCE=none DETAIL=restore-failed\n' \
    "$SH_ATTEMPT" >&2
  __self_heal_escalate_failed
}

# The self-heal entry. Runs a timeout-wrapped `dev-cluster status` probe (rc +
# output captured SEPARATELY — NOT via __cluster_ready, which collapses rc into
# the readiness verdict and would destroy the helper-unreachable vs
# probe-inconclusive discriminator), classifies, and applies AT MOST one fix.
# Returns 0 if the cluster was recovered (Phase 1 continues); otherwise exits via
# precondition_fail.
__self_heal_cluster() {
  local budget="${DEVLOOP_HEALTH_BUDGET:-300}"
  local status_timeout="${DEVLOOP_SELF_HEAL_STATUS_TIMEOUT:-20}"
  local out rc
  set +e
  out="$(timeout "$status_timeout" "$DEV_CLUSTER" status 2>&1)"; rc=$?
  set -e

  # Split on TERMINATION MODE, not content: rc!=0 / timeout(124) = "couldn't ask
  # the helper" (helper-unreachable); rc==0-but-unclassifiable = probe-inconclusive.
  if (( rc != 0 )); then
    printf 'SELF_HEAL CASE=helper-unreachable ACTION=none\n' >&2
    precondition_fail helper-unreachable \
      "the Phase-1e self-heal probe could not reach the helper (dev-cluster status rc=${rc}$( (( rc == 124 )) && printf ' — timed out')) within ${status_timeout}s" \
      "re-run devloop.sh on the host to restart the helper; check /tmp/devloop/helper.log + helper-stderr.log"
  fi

  # rc==0 — classify from the status lines. Value greps are TAIL-ANCHORED because
  # `unreachable` contains `reachable` as a substring; anchoring the tail keeps a
  # dead apiserver from reading as reachable.
  local exists=false reachable=absent
  grep -qE 'Cluster exists:[[:space:]]+true[[:space:]]*$' <<<"$out" && exists=true
  local pods_healthy=false write_in_progress=false
  grep -qE 'Pods healthy:[[:space:]]+true[[:space:]]*$' <<<"$out" && pods_healthy=true
  grep -qE 'Cluster write in progress:[[:space:]]+true[[:space:]]*$' <<<"$out" && write_in_progress=true
  if   grep -qE 'Apiserver reachable:[[:space:]]+unreachable[[:space:]]*$' <<<"$out"; then reachable=unreachable
  elif grep -qE 'Apiserver reachable:[[:space:]]+reachable[[:space:]]*$'   <<<"$out"; then reachable=reachable
  elif grep -qE 'Apiserver reachable:[[:space:]]+unknown[[:space:]]*$'     <<<"$out"; then reachable=unknown
  fi

  # Dispatch — explicit arms + explicit else. The CASE= line is emitted once the
  # verdict is known, BEFORE the fix/escalation.
  if [[ "$reachable" == "unreachable" || "$exists" == "false" ]]; then
    printf 'SELF_HEAL CASE=apiserver-unreachable ACTION=recreate\n' >&2
    __self_heal_recreate "$budget"
  elif [[ "$reachable" == "reachable" && "$pods_healthy" == "true" && "$write_in_progress" == "false" ]]; then
    # WHAT THIS ARM ACTUALLY DETECTS (@observability F4): NOT a stale container
    # kubeconfig — the CASE name names a presumed cause the detection path cannot
    # observe. Every input above is HOST-side (helper `cluster_already_exists`,
    # the helper's host-kubeconfig `kubectl`, the kubeconfig-free reachability
    # probe, the write mutex); nothing here reads the CONTAINER kubeconfig. This
    # arm fires only after __wait_cluster_ready timed out on the SAME
    # helper-reported fields and the self-heal's own probe then read them healthy
    # — i.e. the cluster went READY LATE (a race between the wait expiring and the
    # probe). `restore-kubeconfig` here is a PROPHYLACTIC refresh of the container
    # kubeconfig the Phase-2 suites consume via KUBECONFIG=/tmp/devloop/kubeconfig,
    # NOT a repair of a diagnosed fault.
    printf 'SELF_HEAL CASE=kubeconfig-stale ACTION=restore-kubeconfig\n' >&2
    __self_heal_restore_kubeconfig "$budget"
  elif [[ "$reachable" == "reachable" && "$pods_healthy" == "false" ]]; then
    printf 'SELF_HEAL CASE=rollout-wedged ACTION=none\n' >&2
    precondition_fail cluster-unhealthy \
      "cluster did not become healthy within ${budget}s after deploy — the apiserver is LISTENING but pods are not ready (a wedged rollout on a live control plane, NOT a dead cluster; deliberately NOT self-healed — recreating a cluster whose apiserver answers would mask a code defect)" \
      "'dev-cluster status' for the not-ready pods; check pod logs (rollout may be wedged, e.g. ImagePullBackOff/CrashLoopBackOff). Do NOT teardown + provision."
  else
    printf 'SELF_HEAL CASE=probe-inconclusive ACTION=none\n' >&2
    precondition_fail cluster-self-heal-probe-inconclusive \
      "the self-heal probe could not classify the cluster (apiserver reachable=${reachable}, exists=${exists}, pods_healthy=${pods_healthy}, write_in_progress=${write_in_progress}) — failing closed, refusing to destroy on an uncertain state" \
      "determine cluster state by hand ('dev-cluster status' + /tmp/devloop/helper.log). If the control-plane container is up but nothing is listening at the apiserver, inspect its logs before any manual recreate — do not force a destroy"
  fi
}

# -----------------------------------------------------------------------------
# AC bootstrap admin credential (Phase 1h)
# -----------------------------------------------------------------------------

# Read the bootstrap admin client id + secret from the cluster and export them to the
# env-test suite (ENV_TEST_ADMIN_CLIENT_ID / ENV_TEST_ADMIN_CLIENT_SECRET). Each test creates
# its OWN service client through AC's admin API with a token for this credential
# (crates/env-tests/src/fixtures/auth_client.rs, create_owned_client) — nothing is seeded.
# The Secret's name and keys, and the reader itself, live in
# infra/kind/scripts/lib/ac-clients.sh (ac_bootstrap_admin_read; deploy.sh reads the same
# Secret through it).
#
# NEVER ECHOED. The secret exists only in shell variables and the exported environment (so
# EVERY later child of this script inherits it — the suites, but also the build and the
# probes; accepted for a per-cluster random credential of a disposable Kind cluster): it is
# not printed, not written to a file, never an argument of an external command (the reader's
# discipline — see the lib's header), and the failure banners name the Secret and its keys,
# never a value. kubectl's stderr (the only thing logged) carries no Secret data.
#
# ONE token for every way the credential can be unavailable — the Secret is absent, cannot be
# read, or lacks a non-empty value under either key: bootstrap-admin-secret-missing, OPERATOR
# lane, decided pre-suite. A suite that started without it would fail every service-token
# test at AC and bill a provisioning fact to the diff.
# Args: $1=kube context
__export_bootstrap_admin() {
  local context="$1" rc=0
  local err="${DEVLOOP_TMP}/layer-7-bootstrap-admin.stderr.log"
  local secret_ref="${AC_BOOTSTRAP_ADMIN_NAMESPACE}/${AC_BOOTSTRAP_ADMIN_SECRET}"
  local fix="the Secret is created at PROVISION (infra/kind/scripts/provision.sh:create_ac_bootstrap_admin_secret), and only if absent — a cluster provisioned before that step existed has none. Check: kubectl --context ${context} -n ${AC_BOOTSTRAP_ADMIN_NAMESPACE} get secret ${AC_BOOTSTRAP_ADMIN_SECRET}. Do NOT hand-create one beside a database that already holds the bootstrap admin row with another secret (AC refuses to boot on a mismatch): re-provision the cluster ('dev-cluster provision' rebuilds it when the blueprint changed; otherwise 'dev-cluster recreate'), then re-run Layer 7"
  ac_bootstrap_admin_read "$err" "$KUBECTL_BIN" --context "$context" || rc=$?
  if (( rc == 2 )); then
    # A short read, or a decoded value that itself contains a newline, lands here rather
    # than exporting a truncated credential.
    precondition_fail bootstrap-admin-secret-missing \
      "Secret ${secret_ref} in context ${context} does not hold exactly one single-line value under each of ${AC_BOOTSTRAP_ADMIN_ID_KEY} and ${AC_BOOTSTRAP_ADMIN_SECRET_KEY}" \
      "$fix"
  elif (( rc != 0 )); then
    precondition_fail bootstrap-admin-secret-missing \
      "could not read AC's bootstrap admin credential from Secret ${secret_ref} in context ${context} (absent, unreadable, or missing a key): $(tail -n 3 "$err" | tr '\n' ' ') — without it no test can create its own service client, so neither suite is run" \
      "$fix"
  fi
  export ENV_TEST_ADMIN_CLIENT_ID="$AC_ADMIN_CLIENT_ID" ENV_TEST_ADMIN_CLIENT_SECRET="$AC_ADMIN_CLIENT_SECRET"
  AC_ADMIN_CLIENT_SECRET=""
}

# -----------------------------------------------------------------------------
# Ephemeral service clients left by earlier runs (Phase 1h)
# -----------------------------------------------------------------------------

# Ask AC to revoke every EPHEMERAL service client. A test creates its own clients through
# AC's admin API, always marked ephemeral (AuthClient::create_owned_client, the browser
# harness's createOwnedClient, and deploy.sh's removed-MH wait), and never revokes them on
# success — and a killed run revokes nothing — so a long-lived cluster would otherwise
# accumulate active credentials run after run. Runs before any suite, so no client of THIS
# run exists yet.
#
# NOTHING IS SELECTED HERE. AC revokes by the `ephemeral` flag alone
# (POST /api/v1/admin/clients/revoke-ephemeral): the credentials GC, MC and MH run on were
# created without it and the bootstrap admin can never carry it (a schema CHECK), so there is
# no protected list to keep in step with the deployment and no id to get wrong.
#
# ONE token for every way the phase cannot finish (no admin token, the sweep refused or
# unanswered, an answer that is not a count): ephemeral-clients-not-revoked, OPERATOR lane.
# Nothing secret is printed: a fault names a method, a path and a status, never a body.
# Args: (none; reads ENV_TEST_AC_URL and the exported bootstrap admin credential)
__revoke_ephemeral_clients() {
  local ac="$ENV_TEST_AC_URL"
  local fix="AC answered the organization probe moments ago, so this is AC's admin API or the bootstrap admin credential, not the cluster: check the ac-service logs (kubectl -n dark-tower logs -l app=ac-service --tail=100). HTTP 401 on the token request = Secret ${AC_BOOTSTRAP_ADMIN_NAMESPACE}/${AC_BOOTSTRAP_ADMIN_SECRET} is not the credential AC stored (re-provision; see bootstrap-admin-secret-missing). HTTP 404/405 on the sweep = the deployed AC predates the endpoint: 'dev-cluster deploy'. Re-running Layer 7 is reasonable (the sweep is idempotent)"
  if ! ac_issue_token "$ac" "$ENV_TEST_ADMIN_CLIENT_ID" "$ENV_TEST_ADMIN_CLIENT_SECRET"; then
    precondition_fail ephemeral-clients-not-revoked \
      "could not get a bootstrap admin token from AC to revoke the ephemeral service clients earlier runs left active: ${AC_FAULT} — neither suite is run" \
      "$fix"
  fi
  if ! ac_revoke_ephemeral "$ac" "$AC_ACCESS_TOKEN"; then
    AC_ACCESS_TOKEN=""
    precondition_fail ephemeral-clients-not-revoked \
      "AC did not revoke the ephemeral service clients earlier runs left active: ${AC_FAULT} — neither suite is run" \
      "$fix"
  fi
  AC_ACCESS_TOKEN=""
  printf 'Layer7: AC revoked %s ephemeral service client(s) left active by earlier runs\n' "$AC_REVOKED_COUNT" >&2
}

# -----------------------------------------------------------------------------
# Per-run organization (Phase 1h, R-7)
# -----------------------------------------------------------------------------

# Generate the per-run organization subdomain: `e2e-<16 lowercase hex>`, 20 chars, no inputs.
#
# VALID BY CONSTRUCTION — no sanitizer, no validation, nothing a future input can break. The
# fixed `e2e-` prefix and a lowercase-hex suffix mean the result cannot begin or end with a
# hyphen, cannot contain uppercase, and is 20 chars against a 63-char limit. This function
# therefore carries NO copy of the schema's subdomain CHECK regex (@code-reviewer: generation
# over validation). migrations/20250118000001_initial_schema.sql:16 is the format SSoT;
# setup.sh's own check is defense-in-depth at the point the value meets SQL and must NOT be
# collapsed on DRY grounds (@dry-reviewer, @security) — provenance ("it happens to be locally
# generated") does not survive future edits; construction does.
#
# NO CLUSTER/STORY SLUG IN THE SUBDOMAIN, deliberately (@client). An earlier draft used
# `e2e-<sanitized-slug>-<hex>`, where the middle was valid by *sanitization* — a function of
# inputs this script does not control (story slug, task name, branch), and story titles in this
# repo already contain em-dashes and other non-ASCII. That gap lands on the WRONG LANE: a
# malformed subdomain is exported, reaches packages/web-app/e2e/env.ts's required-var check, and
# throws at Playwright CONFIG-LOAD time — so the browser suite exits non-zero and Phase 2 records
# `FAIL browser-e2e-failed`, exit 1, IMPLEMENTER lane. A provisioning-input defect billed to the
# diff is the exact misattribution R-7 forbids and R-4 exists to prevent. Human-readable
# identification lives in the org's `display_name`, which has no DNS-label constraint.
#
# RANDOMNESS — `od -An -tx1 -N8 /dev/urandom` reads EXACTLY 8 bytes and exits. The idiomatic
# `tr -dc 'a-z0-9' </dev/urandom | head -c N` is a landmine under this script's `set -euo
# pipefail`: head closes the pipe, tr takes SIGPIPE (141), pipefail propagates, and set -e kills
# layer7.sh with NO STATUS line and NO lane — a bare non-zero exit that never reaches
# precondition_fail. Same defect class this story's Deferred section records for `find` in
# run-story.sh (@security). `od` also emits lowercase hex by construction, so there is nothing to
# normalize between generation and INSERT (@security S12: no `${x,,}`, no trim, no truncate — a
# value that changed shape after validation would land under a different subdomain than the one
# exported to the suites, and both suites would then fail at AC token acquisition).
#
# 64 bits ⇒ P(collision) over k=1000 orgs accumulated on one cluster ≈ k²/2^65 ≈ 2.7e-14. A
# collision is loud regardless: the INSERT carries no ON CONFLICT, so it is a unique violation,
# never a silent reuse of an at-cap org.
# Args: (none)  Outputs: the subdomain on stdout.
__generate_org_subdomain() {
  # LC_ALL=C pins the bracket ranges in the postcondition below to ASCII. Bash applies a
  # `local LC_ALL=` assignment through setlocale and restores it on unwind, so the scope is
  # exactly this function. Same control, same reason, as infra/kind/scripts/setup.sh's
  # `local LC_ALL=C` above `subdomain_re` — under a UTF-8 locale `[0-9a-f]` is
  # collation-dependent and does not reliably mean ASCII, so the pattern LOOKS structural
  # without being so. Not exploitable today (the input is `od -tx1` output, ASCII by
  # construction) — but that is PROVENANCE, and this postcondition exists precisely because
  # "valid by construction" can silently stop holding. A check that catches provenance
  # breaking must not itself depend on the environment. (@security)
  local LC_ALL=C
  local suffix
  suffix="$(od -An -tx1 -N8 /dev/urandom | LC_ALL=C tr -d ' \n')"
  # POSTCONDITION ON THE ENTROPY READ. `set -e` does NOT catch a failed command substitution in
  # argument position — measured: `printf 'e2e-%s' "$(od -An -tx1 -N8 /nonexistent 2>/dev/null
  # | tr -d ' \n')"` yields the string `e2e-` with rc 0. That ends in a hyphen, so it fails the
  # schema CHECK, and "valid by construction" would have silently stopped holding while the
  # function still reported success. setup.sh's boundary check does catch it — which is that
  # layered check earning its keep — but it names the wrong problem at 3am ("invalid subdomain
  # at the SQL boundary" when the fault is "the entropy read failed").
  # NOT a copy of the schema regex, and deliberately so (@code-reviewer, @dry-reviewer ruled
  # against that): this asserts `[0-9a-f]{16}` — that the generator produced the entropy it
  # claims — and says nothing about DNS-label format. Generation-over-validation is preserved;
  # this is a postcondition on generation itself. (@operations)
  [[ "$suffix" =~ ^[0-9a-f]{16}$ ]] || return 1
  printf 'e2e-%s' "$suffix"
}

# -----------------------------------------------------------------------------
# Env-test URL wiring (Phase 1d)
# -----------------------------------------------------------------------------

# Export ENV_TEST_{AC,GC,PROMETHEUS,GRAFANA,LOKI}_URL from /tmp/devloop/ports.json's
# .container_urls.* (the in-container service URLs the helper writes; ADR-0030). Loki is
# optional — omit the var if empty; the ONE test that needs it (30_observability's log-pipeline
# test) then fails loudly with PRECONDITION-loki-unavailable, never skips.
# Args: (none)  Returns: 0 on success, 1 if ports.json is missing/unreadable.
__env_test_export_urls() {
  local ports="$ENV_TEST_PORTS_JSON"  # DEVLOOP_TEST-gated at the top of this file
  [[ -f "$ports" ]] || return 1

  local ac gc prom graf loki
  ac="$(jq -r '.container_urls.ac // empty' "$ports")" || return 1
  gc="$(jq -r '.container_urls.gc // empty' "$ports")"
  prom="$(jq -r '.container_urls.prometheus // empty' "$ports")"
  graf="$(jq -r '.container_urls.grafana // empty' "$ports")"
  loki="$(jq -r '.container_urls.loki // empty' "$ports")"

  # The helper allocates the ADDRESS; whether a listener speaks TLS is the tree's
  # fact, and AC's and GC's do (ADR-0041). The address is dialled and AC's certificate is
  # verified for the AC service (lib/internal-tls.sh; the Rust and browser suites
  # apply the same rule from this URL).
  if [[ -n "$ac" ]]; then
    ac="https://${ac#*://}"
    internal_tls_expect "$ac" "$AC_TLS_NAME" || return 1
    export ENV_TEST_AC_URL="$ac"
  fi
  if [[ -n "$gc" ]]; then
    gc="https://${gc#*://}"
    internal_tls_expect "$gc" "$GC_TLS_NAME" || return 1
    export ENV_TEST_GC_URL="$gc"
  fi
  # The observability stack serves TLS only too (ADR-0041 §5): same rule, each
  # verified for its own service name.
  if [[ -n "$prom" ]]; then
    prom="https://${prom#*://}"
    internal_tls_expect "$prom" "$PROMETHEUS_TLS_NAME" || return 1
    export ENV_TEST_PROMETHEUS_URL="$prom"
  fi
  if [[ -n "$graf" ]]; then
    graf="https://${graf#*://}"
    internal_tls_expect "$graf" "$GRAFANA_TLS_NAME" || return 1
    export ENV_TEST_GRAFANA_URL="$graf"
  fi
  if [[ -n "$loki" ]]; then
    loki="https://${loki#*://}"
    internal_tls_expect "$loki" "$LOKI_TLS_NAME" || return 1
    export ENV_TEST_LOKI_URL="$loki"
  fi
  return 0
}

# Export the MH pool tool for the env-tests (ADR-0039 §7; the fixture
# crates/env-tests/src/fixtures/mh_pool.rs fails loudly when DT_MH_SH is unset):
#   DT_MH_SH        the ABSOLUTE path of infra/kind/scripts/mh.sh in this tree;
#   DT_CLUSTER_NAME the devloop cluster (ports.json `.cluster_name`) — mh.sh always
#                   targets `kind-<DT_CLUSTER_NAME>` (default dark-tower), never the
#                   current context, so without it mh.sh would read another cluster.
# Called in Phase 1h right after the cluster name is resolved (fail-closed there).
# Args: $1 = the devloop cluster name.
__env_test_export_mh_pool() {
  export DT_MH_SH="${__repo_root}/infra/kind/scripts/mh.sh"
  export DT_CLUSTER_NAME="$1"
}

# Per-step timing (observability — `LAYER=7 STEP=<name> DURATION=<s>`) is provided by
# `_common.sh::layer_now` + `emit_step_duration`. Using those helpers (rather than a direct
# timestamp call in this layer body) keeps the `_layer_skeleton.test.sh` "lifecycle owns
# timestamps" invariant intact.

# -----------------------------------------------------------------------------
# Main
# -----------------------------------------------------------------------------

__layer7_main() {
  layer_lifecycle_begin 7
  # The suite logs and forward logs below live in DEVLOOP_TMP (700-perm). Layer 7 ran
  # _get_base_ref.sh for its (retired) diff arms, which created it as a side effect; with no
  # diff inspection left, create it explicitly (layer-all.sh does too; a standalone run must).
  init_devloop_tmp
  # Suite selector FIRST: a refused or invalid selection must not spend a cluster bring-up.
  __layer7_resolve_suite
  __layer7_validate_budgets

  # --- Environment / cluster gate (FAIL-CLOSED) -------------------------------
  # The clean-skip lane (SKIPPED-NO-CLUSTER, exit 0) is reachable ONLY when a cluster is
  # both absent AND not expected (CI). A LOCAL devloop ALWAYS expects a cluster, so a
  # missing/dead helper is LOUD (PRECONDITION_FAILURE, exit 2), never a silent skip — the
  # exact exit-0 silent-skip hole this task closes (task #56; @operations + @security).
  #
  # ORDER MATTERS — socket-presence is checked FIRST (the `[[ -S ]]` is not a dev-cluster
  # call): a PRESENT socket → proceed REGARDLESS of GITHUB_ACTIONS (forward-compatible — if
  # CI ever provisions a helper+cluster, env-tests run with zero code change; team-lead's
  # "GITHUB_ACTIONS + *no usable cluster*" qualifier). GITHUB_ACTIONS only disambiguates the
  # socket-ABSENT case: CI (legit no cluster → skip) vs local (forgot the helper → loud).
  #
  #   socket PRESENT + reachable      → run (Phase 1 below), regardless of CI
  #   socket PRESENT but DEAD          → PRECONDITION_FAILURE helper-unreachable (exit 2)
  #   socket ABSENT + GITHUB_ACTIONS   → SKIPPED-NO-CLUSTER (exit 0) — the ONLY skip
  #   socket ABSENT + local            → PRECONDITION_FAILURE local-helper-not-running (exit 2)
  if __env_test_cluster_available; then
    # Cluster expected. Liveness probe: a stale/unconnectable socket (helper crashed →
    # `dev-cluster status` connection-refused) is an OPERATOR problem, NOT a skip.
    if ! "$DEV_CLUSTER" status >/dev/null 2>&1; then
      precondition_fail helper-unreachable \
        "helper socket is present at ${DEVLOOP_HELPER_SOCKET} but the helper is unreachable (crashed / stale socket → connection refused)" \
        "re-run devloop.sh on the host to restart the helper; check /tmp/devloop/helper.log + helper-stderr.log"
    fi
    # alive → fall through to Phase 1.
  elif [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    # CI, no cluster, not provisionable this round → the ONLY clean skip.
    printf 'Layer7: GITHUB_ACTIONS set + no devloop cluster (provisioning out of scope); skipping env-tests cleanly.\n' >&2
    emit_status SKIPPED-NO-CLUSTER no-cluster-ci | tee_collect_statuses
    layer_lifecycle_done
    exit 0  # lifecycle maps SKIPPED-NO-CLUSTER → exit 0
  else
    # Local, no helper socket → a cluster was expected but the helper isn't running. LOUD
    # operator lane, NEVER a skip. (To run only layers 1-6, invoke the individual
    # scripts/layerN.sh; `layer-all` legitimately demands a cluster for Layer 7.)
    precondition_fail local-helper-not-running \
      "no devloop helper socket at ${DEVLOOP_HELPER_SOCKET} and this is not CI — a local devloop expects a running cluster" \
      "start the devloop cluster (run devloop.sh on the host); to run only layers 1-6 invoke the individual scripts/layerN.sh"
  fi

  # Subset visibility (header §SUITE SELECTOR, fact 3). Emitted AFTER the gate, deliberately:
  # every path from here ends OK / FAIL / PRECONDITION_FAILURE, so this OK can never out-rank
  # the SKIPPED-NO-CLUSTER skip above (OK ranks above it). Emitted BEFORE every other status,
  # so on a green subset run the LAYER= line's REASON is this token, not a suite's -passed.
  if [[ -n "$__LAYER7_SUITE" ]]; then
    emit_status OK "subset-${__LAYER7_SUITE}-only" | tee_collect_statuses
  fi

  # ======================= PHASE 1 — pre-suite (operator lane) ===============
  # Every failure below is PRECONDITION_FAILURE (exit 2). This is the ONLY infra lane.
  #
  # ADR-0038: Layer 7 is `provision && deploy && tests`. It inspects NO diff — every run
  # compares the tree with what the cluster RECORDS (provision's blueprint) and converges
  # the application to the tree (deploy), so cherry-picks, absorbs, reverts and resets
  # cannot leave the cluster stale. There is no health-then-reuse order: a half-built
  # cluster carries no blueprint record, so provision rebuilds it.

  # (a) Provision: the platform, rebuilt only when its blueprint changed (the helper runs
  #     infra/kind/scripts/provision.sh; its `BLUEPRINT ACTION=… REASON=…` decision line is
  #     relayed into this stream).
  local t_step
  t_step=$(layer_now)
  if ! __dev_cluster_write provision; then
    __fail_if_helper_lacks_verb provision
    __cluster_failure_lane provision
  fi
  emit_step_duration provision "$t_step"

  # (b) Deploy: converge the application to the tree — content-tagged images, the migration
  #     Job, the ONE environment root (observability included), a wait for every rollout.
  #     Content addressing rolls exactly what changed; nothing restarts unconditionally.
  t_step=$(layer_now)
  if ! __dev_cluster_write deploy; then
    __fail_if_helper_lacks_verb deploy
    __cluster_failure_lane deploy
  fi
  emit_step_duration deploy "$t_step"

  # (d) Wire the env-test service URLs from the helper's port map.
  t_step=$(layer_now)
  __env_test_export_urls || precondition_fail ports-json-missing \
    "/tmp/devloop/ports.json is missing or unreadable — cannot resolve service URLs" \
    "ensure 'dev-cluster provision' completed; the helper writes ports.json on success"
  emit_step_duration ports-json "$t_step"

  # (e) Wait (bounded) for the cluster to become healthy AFTER deploy, BEFORE the suite.
  #     This is what makes Phase 2's "any non-zero == the diff's fault" sound — a green
  #     pre-check means a subsequent failure cannot be blamed on cluster bring-up. We POLL
  #     (not one-shot): see __wait_cluster_ready — the helper's status can lag a converge.
  t_step=$(layer_now)
  # SOLE cluster-unhealthy site: on timeout, hand off to the self-heal
  # (Guard-C: scripts/layer7.sh::__self_heal_cluster). It probes the REAL cause
  # and applies at most one bounded, host-re-confirmed fix — or escalates loudly.
  # A bare `cluster-unhealthy` now emits ONLY from __self_heal_cluster's
  # rollout-wedged arm (with a preceding `SELF_HEAL CASE=rollout-wedged`);
  # __self_heal_cluster returns 0 only if it recovered the cluster.
  __wait_cluster_ready "${DEVLOOP_HEALTH_BUDGET:-300}" || __self_heal_cluster
  emit_step_duration health-confirm "$t_step"

  # (f) Observability-stack HTTP readiness (Phase-1e completion; task #56 user ruling (a)).
  #     Pods-healthy (1e) confirms the containers are UP; THIS confirms the observability HTTP
  #     endpoints the SUITE probes are READY — closing the Phase-1-vs-Phase-2 gap where a cold
  #     observability stack flaked a Phase-2 test (the cold-Loki flake from the first live run).
  #     PER-PROBE disposition (@semantic-guard: NOT a blanket `|| true` that could swallow a hard
  #     fail): Prometheus HARD — `30_observability.rs` one-shot-`.expect()`s an `up{}` query, so a
  #     cold Prometheus flakes it independently of Loki → PRECONDITION_FAILURE; Loki SOFT — only
  #     the log-pipeline test reads it (no test verifies anything else through logs) + ~15s
  #     cold-start, so warm-or-WARN
  #     (a loud, self-attributing breadcrumb; never a silent swallow). Grafana SKIPPED — no suite
  #     queries its HTTP API; its init TCP check is covered by pods-healthy. Probes the SAME
  #     ENV_TEST_*_URL the suite will use (no gate-vs-suite URL drift). Bounded by DEVLOOP_HEALTH_BUDGET.
  t_step=$(layer_now)
  local obs_budget="${DEVLOOP_HEALTH_BUDGET:-300}"
  # Prometheus and Loki serve TLS only (ADR-0041 §5), so this is the first place the
  # internal CA bundle is needed. Without it nothing can be verified — say THAT, rather
  # than letting the probes time out and blame Prometheus.
  if ! internal_ca_bundle_pem; then
    precondition_fail internal-ca-bundle-unreadable \
      "${INTERNAL_TLS_FAULT} — no internal certificate can be verified, so neither the observability stack nor AC can be asked anything" \
      "check the bundle: kubectl get configmap -n ${INTERNAL_CA_NAMESPACE} ${INTERNAL_CA_CONFIGMAP}, and the platform: kubectl get bundle,clusterissuer; then 'dev-cluster provision' + 'dev-cluster deploy'"
  fi
  if [[ -n "${ENV_TEST_PROMETHEUS_URL:-}" ]]; then
    __wait_http_ready "${ENV_TEST_PROMETHEUS_URL}/-/ready" "$obs_budget" \
      || precondition_fail observability-prometheus-not-ready \
        "Prometheus did not answer ready (${ENV_TEST_PROMETHEUS_URL}/-/ready != 2xx) within ${obs_budget}s — the metrics tests one-shot-query it, so a cold Prometheus would flake them" \
        "check the prometheus pod ('dev-cluster status'; kubectl -n monitoring get pods) + its logs"
  fi
  if [[ -n "${ENV_TEST_LOKI_URL:-}" ]]; then
    __wait_http_ready "${ENV_TEST_LOKI_URL}/ready" "$obs_budget" \
      || printf 'WARN LOKI_NOT_READY_AFTER=%ss — proceeding; the one Loki-dependent test, test_all_services_have_logs_in_loki (30_observability), WILL fail and that failure is the observability stack, NOT your diff (tokens PRECONDITION-loki-unavailable / loki-query-failed). See docs/runbooks/devloop-validation.md §8.\n' "$obs_budget" >&2
  fi
  emit_step_duration observability-ready "$t_step"

  # (h) Per-run organization (R-7). No production code ever marks a meeting ROW ended (MC's
  #     meeting-end notify, story 2 task 12, ends only GC's MC-assignment row, never
  #     meetings.status, which is what the cap counts), so an org's
  #     count of live meetings only CLIMBS toward max_concurrent_meetings: the browser suite
  #     creates ~7 meetings/run against demo's cap of 10, so a second run against the same
  #     cluster failed partway with a 403 the pipeline attributed to the code under test.
  #     Provisioning a FRESH org per run makes run N's verdict independent of runs 1..N-1 for
  #     everything keyed by org_id. (NOT for anything keyed above it — AC's registration limiter
  #     counts auth_events by IP, org-independent (user_service.rs:203-229). Not a regression,
  #     but the same mechanism one level up; see the story's Deferred section.)
  #
  #     ORDERING IS LOAD-BEARING: this runs AFTER (e) pods-healthy and (f) observability-HTTP,
  #     so a failure here can be attributed narrowly — the cluster and the NodePort path are
  #     already confirmed, which is what lets `ac-unreachable` and `org-provision-unverified` be
  #     different lanes instead of one ambiguous cell. Do not reorder without re-reading this.
  #
  #     OPERATOR LANE THROUGHOUT: every failure below is precondition_fail (exit 2). There is
  #     deliberately NO fallback to the static devtest/demo orgs — a fallback would report R-7
  #     fixed while the cluster kept accumulating meetings, i.e. a false green.
  t_step=$(layer_now)
  local run_org cluster_name provision_out provision_rc
  # THE ONE `|| true` IN THIS FILE, AND IT IS LOAD-BEARING — do not delete it to satisfy the
  # "no `|| true`" rule declared above (@operations F5). Without it, a missing or unreadable
  # ports.json makes jq exit non-zero and `set -e` kills layer7.sh on THIS line: no STATUS
  # line, no REASON token, no lane — the same shape as the stray-`fi` parse failure. With it,
  # the emptiness is caught by the `-z` check two lines down and routed to
  # org-provision-context-unresolved, which is a named operator lane. The `|| true` converts a
  # lane-less death into a diagnosed one; it swallows nothing, because the very next statement
  # inspects the value it produced.
  cluster_name="$(__devloop_cluster_name)"
  if [[ -z "$cluster_name" ]] || ! command -v kubectl >/dev/null 2>&1; then
    precondition_fail org-provision-context-unresolved \
      "cannot resolve a kubectl context for the devloop cluster (ports.json '.cluster_name'='${cluster_name:-<empty>}', kubectl $(command -v kubectl >/dev/null 2>&1 && echo present || echo MISSING)) — refusing to provision the per-run organization against an unknown database" \
      "this is a cluster-addressing problem, NOT a database problem: ensure 'dev-cluster provision' completed and wrote /tmp/devloop/ports.json, and that the container kubeconfig is mounted (re-run devloop.sh on the host)"
  fi
  # The MH pool tool for the env-tests, bound to THIS cluster (resolved just above).
  __env_test_export_mh_pool "$cluster_name"
  # AC's bootstrap admin credential, read from THIS cluster and exported (never echoed) for
  # the suites to create their own service clients with. Before the org is provisioned: a
  # cluster without the Secret must not gain an organization nobody will use.
  __export_bootstrap_admin "$(__kind_context "$cluster_name")"
  # Folded into org-provision-failed with an explicit cause rather than a sixth token: the
  # runbook is scoped at five and this cause is too rare to earn a dedicated row (@operations).
  run_org="$(__generate_org_subdomain)" || precondition_fail org-provision-failed \
    "could not generate a per-run organization subdomain — the read from /dev/urandom did not yield 16 hex characters, so the generator's postcondition failed (this is an ENTROPY/environment fault, not a SQL or subdomain-format problem)" \
    "check /dev/urandom is readable in this container and that od/tr are present on PATH"
  # Emitted BEFORE the call, unconditionally: with no audit log on this route this is the only
  # record of which org the run used, and printing it first means it precedes every later
  # failure note in this same stream (incl. env-tests-failed / browser-e2e-failed).
  printf 'Layer7: provisioning per-run organization subdomain=%s cluster=%s\n' \
    "$run_org" "$cluster_name" >&2
  # DELIBERATE, NARROW DEPARTURE from this file's own "no post-hoc $? under set -e" rule, and
  # signed off as correct (@code-reviewer): `timeout`'s rc 124 must stay distinguishable from
  # generic non-zero, and the `if ! cmd` form collapses every non-zero into one branch. The
  # window is exactly one statement wide and the rc is branched three ways (124, then non-zero,
  # then the fail-closed PROVISIONED_ORG positive match). Do not "fix" this back to `if !`.
  #
  # SINGLE ATTEMPT, AND ANY FUTURE RETRY MUST REGENERATE `run_org` FIRST (@database). The INSERT
  # in provision_run_org() carries NO `ON CONFLICT`, deliberately — a duplicate subdomain must be
  # a detectable collision, not a silently reused at-cap org. So a retry loop wrapped around this
  # call that re-sends the SAME subdomain would hit the `organizations_subdomain_key` unique
  # violation on attempt 2 and surface as `org-provision-failed` — reading as a provisioning
  # DEFECT when the real fault was whatever made attempt 1 transient. Regenerate per attempt, or
  # do not retry. (This is the opposite direction from the "never regenerated" note at the export
  # below, which forbids re-deriving the subdomain AFTER a successful provision.)
  set +e
  provision_out="$(DT_CLUSTER_NAME="$cluster_name" \
    timeout "${DEVLOOP_ORG_PROVISION_TIMEOUT:-120}" "$SETUP_SH" --provision-org "$run_org" 2>&1)"
  provision_rc=$?
  set -e
  # Relay to STDERR: setup.sh's log_* write to STDOUT, and THIS script's stdout is the STATUS=
  # channel tee_collect_statuses/parse_status_line consume. Mirrors __dev_cluster_write.
  printf '%s\n' "$provision_out" >&2
  # 124 branched FIRST — a timeout is a distinct operator action from a rejected INSERT.
  if (( provision_rc == 124 )); then
    precondition_fail org-provision-timeout \
      "provisioning the per-run organization did not complete within ${DEVLOOP_ORG_PROVISION_TIMEOUT:-120}s — the cluster passed pods-healthy and observability-HTTP, so a hang here points at the K8s API server or the postgres pod, not at the diff" \
      "kubectl -n dark-tower get pods; check the postgres-0 pod and its logs; raise DEVLOOP_ORG_PROVISION_TIMEOUT only after ruling out a wedged pod"
  fi
  # Positive-match, fail-closed (same discipline as __cluster_ready): absence of the token counts
  # as failure. setup.sh interleaves log_step/log_info on stdout, so there is no "last line".
  if (( provision_rc != 0 )) || ! grep -qF "PROVISIONED_ORG " <<<"$provision_out"; then
    precondition_fail org-provision-failed \
      "could not provision the per-run organization '${run_org}' — setup.sh --provision-org exited ${provision_rc}$( (( provision_rc == 0 )) && printf ' but emitted no PROVISIONED_ORG line, so the statement never confirmably ran (a success-looking no-op)') — the env-test and browser suites have no organization to run against" \
      "the relayed setup.sh output above carries the psql diagnostic; verify the postgres pod is up and the migrations ran ('kubectl -n dark-tower exec postgres-0 -c postgres -- psql -U darktower -d dark_tower -c \\\\dt')"
  fi
  # TWO TIMERS, NOT ONE (@observability F2). `provision-org` is closed HERE, before verification,
  # and `org-verify` is opened for the AC probes. Verification waits up to $obs_budget (300s) on
  # AC /health, so a single timer spanning both would bill a cold AC to PROVISIONING: an operator
  # reading `STEP=provision-org DURATION=200` goes looking at postgres-0, which is exactly where
  # the org-provision-timeout row also sends them. That is the timing surface committing the same
  # attribution error the lane tokens go to real lengths to avoid. The failure lanes already
  # discriminate the two halves; the timing line now does too, for the same reason.
  emit_step_duration provision-org "$t_step"
  t_step=$(layer_now)

  # Verify DIRECTLY (story R-7 / Task-3 notes). A provisioning failure surfaces at AC TOKEN
  # ACQUISITION, not at GC meeting creation: AC's org_extraction middleware resolves the Host
  # subdomain via organizations::get_by_subdomain (WHERE subdomain = $1 AND is_active = true) and
  # FAILS CLOSED with AcError::NotFound, so no token is minted and the request never reaches
  # POST /api/v1/meetings. A detector keyed on a GC meeting-creation status would be permanently
  # dead code.
  #
  # AC's own health is probed FIRST so "AC is down" and "the org is not there" get DIFFERENT
  # lanes rather than one ambiguous cell. Built on __wait_http_ready (not a raw curl) so it
  # inherits the DEVLOOP_TEST-gated $HTTP_PROBE seam — which makes this lane hermetically
  # testable — and the IFS=$'\n\t' array-splitting handling documented at :284-291, whose absence
  # would produce exit 127 on every probe and surface as a phantom ac-unreachable against a
  # perfectly healthy AC.
  # ABSENT AC URL IS A FAILURE, NOT A SKIP (@operations). This deliberately INVERTS the `-n`
  # shape used for Prometheus/Loki at 1f: those are optional to Layer 7's own bring-up (a suite
  # that needs one fails loudly on its absence), so guarding them on presence is
  # correct. AC is NOT optional — both suites acquire their tokens through it — so the same
  # shape here would mean the opposite thing. Reachable, not theoretical: Phase 1d's
  # __env_test_export_urls returns 0 when ports.json EXISTS but lacks `.container_urls.ac`
  # (stale file, partial write, helper crashed mid-write), so `ports-json-missing` never trips
  # and ENV_TEST_AC_URL stays unset. Guarding on presence would then skip verification silently
  # and run the suites against an unverified org — both fail at AC token acquisition, and the
  # verdict is FAIL env-tests-failed, exit 1, IMPLEMENTER lane, consuming an attempt. A
  # provisioning-verification gap billed to the diff is the precise misattribution this task
  # exists to prevent.
  if [[ -z "${ENV_TEST_AC_URL:-}" ]]; then
    precondition_fail ac-unreachable \
      "ports.json has no '.container_urls.ac', so AC has no address and the per-run organization '${run_org}' cannot be verified — refusing to run the suites against an unverified org" \
      "re-run 'dev-cluster provision' so the helper rewrites /tmp/devloop/ports.json with a complete container_urls block; inspect it with: jq .container_urls /tmp/devloop/ports.json"
  fi
  # Verification runs UNCONDITIONALLY from here — there is no path to Phase 2 that skips it.
  # AC serves TLS only (ADR-0041): every AC call below is verified against the
  # internal CA bundle. Without it nothing can be asked of AC — say THAT, rather
  # than letting the health probe time out and blame AC.
  if ! internal_ca_bundle_pem; then
    precondition_fail internal-ca-bundle-unreadable \
      "${INTERNAL_TLS_FAULT} — AC's certificate cannot be verified, so AC cannot be asked anything" \
      "check the bundle: kubectl get configmap -n ${INTERNAL_CA_NAMESPACE} ${INTERNAL_CA_CONFIGMAP}, and the platform: kubectl get bundle,clusterissuer; then 'dev-cluster provision' + 'dev-cluster deploy'"
  fi
  __wait_http_ready "${ENV_TEST_AC_URL}/health" "$obs_budget" \
      || precondition_fail ac-unreachable \
        "AC did not answer ready (${ENV_TEST_AC_URL}/health != 2xx) within ${obs_budget}s — the per-run organization was provisioned, but AC cannot be asked whether it resolves, so a failure here is NOT attributable to provisioning" \
        "check the ac-service pod ('dev-cluster status'; kubectl -n dark-tower get pods) + its logs"
  # 401 vs 404 is the whole check. A deliberately NON-EXISTENT email means: org missing or
  # inactive -> 404 (org_extraction fails closed); org present and active -> user lookup misses
  # -> 401. Consumes NO rate-limit budget: token_service.rs:222-235 only rate-limits by_user
  # when the user exists, and the IP-keyed registration counter (user_service.rs:203-229) counts
  # only success=true events. A registering probe would instead spend from the very budget the
  # two suites share -- causing the flake it exists to prevent.
  #
  # NOT WRAPPED IN AN `if`, deliberately — see the "runs UNCONDITIONALLY" note above. An earlier
  # revision of this hunk guarded the probe on `[[ -n "$ENV_TEST_AC_URL" ]]`; inverting that to
  # the fail-closed check at :639 left its closing `fi` behind, which made this whole FILE
  # unparseable (`bash -n` → "syntax error near unexpected token `fi'"). That is worse than any
  # lane bug: bash rejects the script before line 1 runs, so layer7 exits 2 from the shell itself
  # with NO STATUS line, NO REASON token and NO lane — layer-all records UNKNOWN. layer7.test.sh
  # runs the real script for every flow case, so the suite catches this class immediately; keep
  # it wired (scripts/layer3.sh) and keep new branches balanced.
  local -a org_probe; IFS=' ' read -r -a org_probe <<<"$ORG_PROBE"
  local ac_authority probe_code
  ac_authority="${ENV_TEST_AC_URL#*://}"
  # The verified form of the probe URL, for the copy-paste remediation below (the
  # plan made inside the substitution is lost with its subshell).
  local ac_probe_url="${ENV_TEST_AC_URL}/api/v1/auth/user/token" ac_probe_connect_to=""
  if internal_tls_plan "$ac_probe_url"; then
    ac_probe_url="$INTERNAL_TLS_URL" ac_probe_connect_to="$INTERNAL_TLS_CONNECT_TO"
  fi
  local -a INTERNAL_TLS_CURL=("${org_probe[@]}")
  probe_code="$(internal_tls_curl "${ENV_TEST_AC_URL}/api/v1/auth/user/token" -X POST \
    -H "Host: ${run_org}.${ac_authority}" \
    -H 'Content-Type: application/json' \
    --data '{"email":"layer7-provision-probe@invalid.test","password":"not-a-real-password"}' \
    2>/dev/null)" || probe_code="000"
  # DISCRIMINATE BY WHAT THE CODE ACTUALLY EVIDENCES (@operations F1+F2, @observability F1,
  # @semantic-guard, @code-reviewer, @security). Each token fires ONLY on the condition it names:
  #
  #   401  -> PASS. AC resolved the org and reached credential checking.
  #   404  -> org-provision-unverified. THE ONLY code that evidences a provisioning fault:
  #           org_extraction fell through get_by_subdomain's
  #           `WHERE subdomain = $1 AND is_active = true` and failed closed.
  #   2xx  -> ac-auth-bypass-signature. AC ANSWERED, and authenticated an account that cannot
  #           exist. Neither a provisioning fault nor an availability one. Own token (@security
  #           F4) — see the arm below for why the catch-all is the wrong home for it.
  #   *    -> ac-unreachable. The shared cause is "AC could not answer the question", which is
  #           that token's meaning. The observed code goes in the cause line.
  #
  # WHY THE CATCH-ALL IS ON ac-unreachable AND NOT ON unverified. An earlier revision had
  # `!= 401 -> org-provision-unverified`, whose remediation asserts with maximum confidence
  # "this is a PROVISIONING fault, not a flake — re-running will not change it". That sentence is
  # FALSE for a transport failure (`000`) and for a 5xx, and it sends the operator to inspect an
  # `organizations` row that is fine — the exact misattribution R-7 exists to remove, produced by
  # the check built to prevent it. Defaulting the unknown case to the SPECIFIC diagnosis was the
  # bug; defaulting it to "AC could not answer" is the honest one.
  #
  # NO DEDICATED 429 LANE, deliberately — and this is a CORRECTION, recorded rather than silently
  # applied. An earlier revision had one, justified by "repeated failed auth is exactly what AC's
  # 60s sliding-window limiter counts". That is FALSE for this probe, as the comment above already
  # implies: `issue_user_token`'s limiter is inside `if let Some(ref u) = user`
  # (token_service.rs:226-246) and returns AcError::TooManyRequests, so a deliberately
  # NON-EXISTENT email never reaches it. The other 429 sources are off this path entirely —
  # token_service.rs:61-68 is `issue_service_token` (client_credentials) and returns
  # AcError::RateLimitExceeded; user_service.rs:86 is registration, IP-keyed. AC has no
  # rate-limit middleware. So 429 CANNOT occur here today, and a dedicated LANE would have been a
  # TOKEN that cannot fire — the same dead-code defect this story refused to commit for
  # `helper-verb-unsupported` / `org-provision-helper-busy`. The catch-all still routes a future
  # 429 to ac-unreachable, so @security's forward-compatible fail-safe is preserved WITHOUT a
  # dead token: if AC ever gains an IP or endpoint limiter, it lands on the operator lane
  # naming the code, never as a phantom provisioning fault.
  #
  # PRECISION ON WHAT SURVIVED, because the sentence above used to overclaim (@code-reviewer N4).
  # What was deleted is the dedicated 429 LANE — its own REASON token, its own runbook row, its
  # own operator action. What REMAINS is a `429)` arm in the sub-cause `case` below, and that arm
  # genuinely cannot fire today. It is deliberate and it is NOT the dead-branch class, because it
  # claims no diagnosis: it selects explanatory TEXT inside a lane (`ac-unreachable`) that has
  # already been chosen by the catch-all, and the text it selects says exactly "if you are
  # reading this, AC has GAINED a limiter this probe does not model — update both." A dead LANE
  # asserts a wrong cause and sends an operator somewhere; a forward-compatible sub-cause string
  # costs one `case` arm and turns a future silent misfile into a self-describing one. Those are
  # different things and the earlier wording conflated them — worth correcting in place, since a
  # comment naming a property the code does not have is the exact failure mode this file is
  # otherwise careful about.
  #
  # The false justification is corrected rather than deleted because it was actively dangerous:
  # a reader citing it as evidence that this probe spends failed-auth budget would "fix" the
  # probe by registering a user — spending the IP-KEYED REGISTRATION budget the two suites
  # genuinely DO share, and causing the very flake the 401 probe was chosen to avoid.
  if [[ "$probe_code" == "404" ]]; then
    precondition_fail org-provision-unverified \
      "AC is healthy and ANSWERED, but will not resolve the organization just provisioned: a token request with Host '${run_org}.${ac_authority}' returned 404. AC's org_extraction fell through organizations::get_by_subdomain's 'WHERE subdomain = \$1 AND is_active = true' — the row is missing or inactive despite provisioning reporting success" \
      "this is a PROVISIONING fault, not a flake — re-running will not change it. Check the row: kubectl -n dark-tower exec postgres-0 -c postgres -- psql -U darktower -d dark_tower -c \"SELECT subdomain, is_active FROM organizations WHERE subdomain = '${run_org}'\""
  fi
  # 2xx BEFORE the catch-all, on its OWN token (@security F4). This is the one non-401 status
  # that is neither "AC could not answer" nor "the org is missing": AC answered, and the answer
  # is that it AUTHENTICATED an account that cannot exist. Filing it under ac-unreachable would
  # repeat, one arm over, the precise defect F1 fixed — that token's cause line closes with "AC
  # simply could not be asked", which is FALSE here in the most load-bearing way available.
  # `ac-unreachable` is NOT a neutral bucket: it makes a positive claim about what did not
  # happen, so an unknown-but-answering code must not default there any more than it may default
  # to org-provision-unverified. A security signature filed under a name that says "the service
  # was unreachable" is a misattribution an operator acts on at 3am — and this one is acted on
  # by re-running, which is the single worst response available.
  #
  # NOT the dead-token class this file refuses elsewhere (see the 429 note above): unlike 429,
  # which is unreachable by inspection, a 2xx here is not provably impossible. It is the
  # signature of a regression in AC's user-token path, which is exactly a mode worth naming.
  if [[ "$probe_code" == 2?? ]]; then
    precondition_fail ac-auth-bypass-signature \
      "the organization-resolution probe for Host '${run_org}.${ac_authority}' got ${probe_code} — a SUCCESS status for an account that CANNOT EXIST. The probe posts 'layer7-provision-probe@invalid.test', an address nothing registers, so any 2xx means AC accepted credentials for a non-existent user. This is NOT a provisioning fault and NOT an availability problem: AC answered, promptly, with the wrong answer. It is an authentication-bypass signature in AC's user-token path" \
      "TREAT THIS AS A SECURITY FINDING. Do NOT re-run to see if it clears, and do NOT raise any timeout — neither changes what AC just did, and a second green run would bury it. Note the org-resolution question this probe exists to ask went UNANSWERED, so the per-run organization is also unverified. Capture the full response before anything is redeployed or torn down: kubectl get configmap ${INTERNAL_CA_CONFIGMAP} -n ${INTERNAL_CA_NAMESPACE} -o jsonpath='{.data.ca-bundle\\.pem}' > /tmp/dt-ca.pem && curl -i --cacert /tmp/dt-ca.pem --connect-to ${ac_probe_connect_to} -X POST -H \"Host: ${run_org}.${ac_authority}\" -H 'Content-Type: application/json' --data '{\"email\":\"layer7-provision-probe@invalid.test\",\"password\":\"not-a-real-password\"}' \"${ac_probe_url}\" ; then grab AC's logs (kubectl -n dark-tower logs -l app=ac-service --tail=200) and escalate to the auth-controller and security owners"
  fi
  if [[ "$probe_code" != "401" ]]; then
    # Sub-cause detail only — ONE token, because the operator action is the same in kind ("find
    # out why AC could not answer"), while the specific hint differs. No 2xx arm here: 2xx is
    # claimed by its own lane above and can never reach this case.
    local probe_detail
    case "$probe_code" in
      000) probe_detail="got NO HTTP RESPONSE at all (transport failure, or the probe's own ${DEVLOOP_ORG_PROBE_TIMEOUT:-10}s cap elapsed). AC answered /health moments ago, so a cold or CPU-starved AC exceeding the probe budget on its FIRST token request is the likely cause: /health is a trivial handler, whereas this endpoint does two indexed lookups AND — dominating both — an UNCONDITIONAL bcrypt verify at cost 12 against a dummy hash, which AC runs even for a non-existent account to keep the path constant-time. That is CPU-bound, so a throttled or contended node stretches it. Raise DEVLOOP_ORG_PROBE_TIMEOUT (default 10) rather than re-running blind if this recurs" ;;
      5??) probe_detail="got ${probe_code}: AC answered but failed INTERNALLY. Since org_extraction returns 404 when an organization does not resolve, a 5xx is not evidence about the per-run organization — look at AC's own dependencies (database, JWKS)" ;;
      429) probe_detail="got 429. NOTE: no AC limiter counts this request today (a non-existent email never reaches the by-user window), so this means AC has GAINED a limiter that layer7.sh's probe does not model — both the probe and this token's guidance need updating" ;;
      *)   probe_detail="got the unexpected status ${probe_code}, which is neither 401 (org resolved) nor 404 (org not resolved). AC did not answer the question this probe asks" ;;
    esac
    precondition_fail ac-unreachable \
      "the organization-resolution probe for Host '${run_org}.${ac_authority}' ${probe_detail}. This is NOT a provisioning fault — the per-run organization may well be fine; AC simply could not be asked" \
      "check the ac-service pod ('dev-cluster status'; kubectl -n dark-tower get pods) and its logs ('kubectl -n dark-tower logs -l app=ac-service --tail=100'). Unlike org-provision-unverified, re-running Layer 7 is a reasonable action here"
  fi

  # ONE generation site, ONE exported value — the subdomain actually provisioned and verified,
  # never regenerated. The browser half is exported with its E2E_* siblings below (Phase 2).
  export ENV_TEST_ORG_SUBDOMAIN="$run_org"
  emit_step_duration org-verify "$t_step"

  # Revoke the ephemeral service clients earlier runs left ACTIVE (tests create their own,
  # marked ephemeral, and do not revoke them on success). HERE, deliberately: AC has just
  # answered (so a failure below is the admin API's, on its own token, not "AC is down"), and
  # no suite has created a client of this run yet.
  t_step=$(layer_now)
  __revoke_ephemeral_clients
  emit_step_duration revoke-ephemeral-clients "$t_step"

  # (g) Browser-E2E preconditions (task #19, R-48). ALWAYS run (2026-08-20 — the browser
  #     suite is no longer diff-triggered, so these run on every Layer-7 run). Both checks
  #     are deterministic pre-suite facts, so a failure is the OPERATOR lane (exit 2) — a
  #     missing cert/browser can only produce cryptic spec timeouts if allowed through,
  #     which would masquerade as a test FAIL (the exact misattribution the hard
  #     requirement forbids). AC/GC/Prometheus reachability is deliberately NOT re-checked
  #     here: steps (e)/(f) above already confirmed the very endpoints the browser suite's
  #     global-setup probes (same ports.json-derived URLs — see the Phase-2 export).
  #     Skipped ONLY when a CI shard selects DEVLOOP_LAYER7_SUITE=env-tests (header §SUITE
  #     SELECTOR): these are facts about the browser suite alone, and that shard never runs it.
  if __suite_selected browser-e2e; then
    t_step=$(layer_now)
    # WebTransport cert fingerprints: without BOTH pinned hashes the browser refuses the
    # MC/MH self-signed certs (serverCertificateHashes) and every join spec can only time
    # out at the handshake. Writer: scripts/generate-dev-certs.sh; same canonical keys the
    # Vite loader (packages/web-app/vite/fingerprints.ts) and the suite's global-setup read.
    if ! jq -e '(.MC_CERT_SHA256 // "" | length > 0) and (.MH_CERT_SHA256 // "" | length > 0)' \
        "$BROWSER_E2E_FINGERPRINTS" >/dev/null 2>&1; then
      precondition_fail dev-certs-missing \
        "WebTransport dev cert fingerprints missing/incomplete at ${BROWSER_E2E_FINGERPRINTS} (need MC_CERT_SHA256 + MH_CERT_SHA256) — the browser cannot pin the MC/MH certs, so the browser E2E suite would only time out" \
        "run scripts/generate-dev-certs.sh on the host, then restart the Vite dev server if one is running (fingerprints are read at Vite config time)"
    fi
    # Playwright Chromium: same location the runner itself resolves (PLAYWRIGHT_BROWSERS_PATH).
    if ! compgen -G "${PLAYWRIGHT_BROWSERS_DIR}/chromium*" >/dev/null; then
      precondition_fail playwright-browser-missing \
        "no Playwright Chromium installation under ${PLAYWRIGHT_BROWSERS_DIR} — the browser E2E suite cannot launch a browser" \
        "run 'pnpm exec playwright install chromium' (the devloop image is expected to bake it; see infra/devloop/Dockerfile)"
    fi
    # Story 3 R-28, the VP8 substrate probe's inputs. The verdict file is REMOVED first, so only
    # this run's global-setup can write it (a stale one could otherwise route this run). Then the
    # DEPLOYED profile is resolved and dumped — the probe runs at the profile the cluster directs,
    # so INF-C's Kind test-profile patch is probed by construction. The probe itself runs in the
    # browser suite's global-setup (Phase 2), FIRST: a pre-suite run here is impossible without a
    # TS runner outside Playwright, and a Playwright run would trigger global-setup's cohort
    # registration (AC budget). Residual, accepted: a substrate defect surfaces only after the
    # Rust suite, and not at all on an attempt whose Rust suite fails.
    rm -f "$VP8_VERDICT_FILE" "$MEDIA_CODEC_PROFILE_DUMP"
    export E2E_VP8_VERDICT_FILE="$VP8_VERDICT_FILE"
    __dump_media_codec_profile "$(__kind_context "$cluster_name")" "$MEDIA_CODEC_PROFILE_DUMP"
    export E2E_MEDIA_CODEC_PROFILE_ENV="$MEDIA_CODEC_PROFILE_DUMP"
    emit_step_duration browser-e2e-preconditions "$t_step"
  else
    printf 'Layer7: Phase-1g browser preconditions (dev certs, Chromium, media-codec-profile) NOT checked — browser-e2e is not selected (LAYER7_SUITE=%s).\n' "$__LAYER7_SUITE" >&2
  fi

  # ======================= PHASE 2 — run the suites (no grep) ================
  # Cluster is confirmed healthy. ANY non-zero from a suite is a test FAIL (exit 1,
  # implementer lane).
  #
  # DEVLOOP_ENV_TEST_CMD is a test seam that SWAPS THE EXECUTED COMMAND, so (per security)
  # it is honored ONLY under DEVLOOP_TEST=1 — the same trust boundary as the audit-
  # suppressions overrides. assert_no_ci_sentinel_leak (run at the top of layer-all.sh /
  # layer3.sh) hard-fails the pipeline if DEVLOOP_TEST leaks into CI, so this seam can never
  # redirect the real suite in production. Outside the test sentinel the override is ignored.
  # `local rc` lives OUTSIDE the selection: a browser-e2e-only shard has no Rust result, and
  # 0 there is what lets its browser suite run (the after-pass rule below needs one).
  local rc=0
  if __suite_selected env-tests; then
    __run_env_tests
    rc="$ENV_TEST_RC"
  fi

  # --- Browser E2E (task #19, R-48): sequentially AFTER the Rust suite, same cluster ---
  # The browser suite ALWAYS runs (2026-08-20 — no longer diff-triggered), subject only to
  # the env-red-skips-this-attempt discipline below and the Phase-1g preconditions above —
  # and, in a CI shard, to DEVLOOP_LAYER7_SUITE (header §SUITE SELECTOR; never concurrent).
  if ! __suite_selected browser-e2e; then
    # env-tests-only shard: already announced (subset-env-tests-only STATUS + stderr note).
    printf 'Layer7: browser-e2e not run by this invocation — not selected (LAYER7_SUITE=%s); its CI sibling shard runs it.\n' "$__LAYER7_SUITE" >&2
  elif [[ "$rc" -ne 0 ]]; then
    # Shared single-attempt budget (Gate-1 Q1 ruling): with the Rust suite already FAIL,
    # running the browser suite against the same possibly-diff-broken backend adds
    # attribution noise, not signal. Loud + greppable (stable `browser-e2e-not-run:`
    # token — runbook §6.7/§8); deliberately NO STATUS line — the layer is already FAIL
    # and a SKIPPED-* enum would misstate the cause as a diff/cluster condition.
    printf 'Layer7: browser-e2e-not-run: env-tests failed first (shared single-attempt budget) — fix the env-test failures; the browser suite runs on the retry.\n' >&2
  else
    # Suite command seam: same DEVLOOP_TEST trust boundary as DEVLOOP_ENV_TEST_CMD above.
    local -a browser_cmd
    if [[ "${DEVLOOP_TEST:-}" == "1" && -n "$BROWSER_E2E_CMD_OVERRIDE" ]]; then
      IFS=' ' read -r -a browser_cmd <<<"$BROWSER_E2E_CMD_OVERRIDE"
    else
      # Through the Nx task graph, NOT `pnpm --filter … test:e2e`: the web-app `test:e2e`
      # target declares `dependsOn: proto-gen:codegen` (packages/web-app/project.json), and
      # only an nx invocation honours it. The generated `packages/sdk-core/src/proto/**` is
      # gitignored, so a pnpm-filter run on a clean checkout died on a missing `_pb.js`
      # (FAIL browser-e2e-failed for an absent build artifact). Same shape as the layer 1-6
      # TS wrappers (lang/ts/*.sh: `pnpm exec nx …`); codegen is Nx-cached, so it costs
      # ~nothing when proto/ is unchanged. Output style from _pnpm.sh, like those wrappers, so
      # an agent shell still gets the failing spec's output inline.
      browser_cmd=(pnpm exec nx run web-app:test:e2e "$NX_PIPELINE_OUTPUT_STYLE")
    fi

    # Suite URLs: the SAME ports.json-derived values the Rust suite just used (exported
    # once in Phase 1d) — one read, zero gate-vs-suite drift. E2E_* feeds the Playwright
    # harness (packages/web-app/e2e/env.ts); VITE_* points the dev proxy the browser
    # traffic flows through at the same AC/GC endpoints.
    export E2E_AC_URL="$ENV_TEST_AC_URL" E2E_GC_URL="$ENV_TEST_GC_URL"
    # The internal CA bundle as a FILE, for the Node processes (the Vite proxy and the
    # Playwright harness verify AC's certificate against it; ADR-0041). A public
    # certificate list, rewritten each run.
    if ! internal_ca_bundle_pem; then
      precondition_fail internal-ca-bundle-unreadable \
        "${INTERNAL_TLS_FAULT} — the browser suite's AC calls cannot be verified" \
        "check the bundle: kubectl get configmap -n ${INTERNAL_CA_NAMESPACE} ${INTERNAL_CA_CONFIGMAP}; re-run 'dev-cluster provision' + 'dev-cluster deploy'"
    fi
    export DT_INTERNAL_CA_BUNDLE="${DEVLOOP_TMP}/internal-ca-bundle.pem"
    printf '%s\n' "$INTERNAL_CA_BUNDLE_PEM" > "$DT_INTERNAL_CA_BUNDLE"
    # The per-run org (Phase 1h), DERIVED from the one generation site — not regenerated.
    # E2E_BASE_URL is deliberately NOT exported: packages/web-app/e2e/env.ts derives it from
    # this value and hard-throws if both are set and the host label disagrees, so exporting it
    # here would trip that check on the first mismatch. One knob, one encoding.
    export E2E_ORG_SUBDOMAIN="$ENV_TEST_ORG_SUBDOMAIN"
    # AC's bootstrap admin credential (Phase 1h), the same value the Rust suite got. Never echoed.
    export E2E_ADMIN_CLIENT_ID="$ENV_TEST_ADMIN_CLIENT_ID" E2E_ADMIN_CLIENT_SECRET="$ENV_TEST_ADMIN_CLIENT_SECRET"
    export VITE_AC_PROXY_TARGET="$ENV_TEST_AC_URL" VITE_GC_PROXY_TARGET="$ENV_TEST_GC_URL"
    # Browser telemetry endpoint: set ONCE, in packages/web-app/playwright.config.ts
    # (webServer env, which wins over this environment for the dev server it starts),
    # with the relative/same-origin rationale beside it. Not exported here: a second
    # copy is drift nothing could catch.
    if [[ -n "${ENV_TEST_PROMETHEUS_URL:-}" ]]; then
      export E2E_PROMETHEUS_URL="$ENV_TEST_PROMETHEUS_URL"
    fi

    local browser_rc
    t_step=$(layer_now)
    set +e
    timeout "$BROWSER_E2E_TIMEOUT" "${browser_cmd[@]}" 2>&1 | tee "$BROWSER_E2E_LOG"
    browser_rc=${PIPESTATUS[0]}
    set -e
    emit_step_duration browser-e2e "$t_step"

    if [[ "$browser_rc" -eq 0 && -e "$VP8_VERDICT_FILE" ]]; then
      # A green suite cannot have written an unsupported verdict (global-setup throws right
      # after writing it). Contradictory evidence is LOUD, never a silent green.
      printf 'Layer7: the browser suite exited 0 but the VP8 verdict file %s exists — contradictory (global-setup writes it only on an unsupported verdict and then throws). Treated as FAIL; inspect %s.\n' \
        "$VP8_VERDICT_FILE" "$BROWSER_E2E_LOG" >&2
      emit_status FAIL browser-e2e-failed | tee_collect_statuses
    elif [[ "$browser_rc" -eq 0 ]]; then
      emit_status OK browser-e2e-passed | tee_collect_statuses
    else
      # Story 3 R-28: an UNSUPPORTED VP8 verdict (validated) is the OPERATOR lane; every other
      # non-zero stays the implementer lane below. No output grep — the verdict file only.
      __route_vp8_verdict || true
      # No grep (same rule as the Rust suite). Playwright's retained failure artifacts
      # live OUTSIDE DEVLOOP_TMP and can contain live tokens — named here so triage finds
      # them, flagged so nobody promotes them off the workstation.
      printf 'Layer7: browser E2E suite exited %s (full output: %s; Playwright traces/screenshots: packages/web-app/test-results/ — retained on failure, may contain live tokens, local-only).\n' \
        "$browser_rc" "$BROWSER_E2E_LOG" >&2
      if [[ "$browser_rc" -eq 124 ]]; then
        printf 'Layer7: browser E2E suite hit DEVLOOP_BROWSER_E2E_TIMEOUT=%ss (rc 124) — if no spec hung, the suite outgrew the budget: re-measure it (devloop-validation.md §6.7).\n' "$BROWSER_E2E_TIMEOUT" >&2
      fi
      emit_status FAIL browser-e2e-failed | tee_collect_statuses
    fi
  fi
}

# Run only when executed, not when sourced by the self-test (which exercises the pure
# helpers directly).
if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  __layer7_main "$@"
  # Normal end (lifecycle): without this mark a killed/aborted Layer 7 renders STATUS=UNKNOWN
  # layer-incomplete instead of the worst status of the suites that finished.
  layer_lifecycle_done
fi
