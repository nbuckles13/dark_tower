#!/usr/bin/env bash
# Layer 3 — Guards (always-run: no skip-if-untouched).
#
# Wraps existing scripts/guards/run-guards.sh with the STATUS contract.
#
# Failure triage: docs/runbooks/devloop-validation.md §6.3 (Layer 3 + §4 two-token convention).
set -euo pipefail
IFS=$'\n\t'
__here="$(dirname "$0")"
source "${__here}/lang/_common.sh"

# CI-SENTINEL-LEAK runtime assertion (task #47, §J/C — security trust boundary).
# Shared single-locus check in _common.sh; also called from layer-all.sh. Fires here so
# it ALSO catches a DEVLOOP_TEST leak when layer3 runs standalone (not via layer-all).
assert_no_ci_sentinel_leak

layer_lifecycle_begin 3
"${__here}/lang/_get_base_ref.sh" >/dev/null

# Every entry runs through run_and_emit (dry-reviewer F2) — single source of truth for
# STATUS line emission + exit-code mapping — CONCURRENTLY: parallel_queue_run (_common.sh)
# runs DEVLOOP_LAYER3_JOBS of them at a time (default 4; the wall time is set by the latest
# start + duration and by the serial sum / jobs — see HEAVIEST FIRST below) and replays each
# one's output in the order listed here. That is only sound because every entry is hermetic: its own temp dirs, no fixed
# shared path, no write to a real repo file. A suite that needs any of those must be fixed,
# not added here.
# The audit-suppressions guard is auto-discovered by run-guards.sh (simple/*.sh); its
# SELF-TEST is wired explicitly here (task #47) — there is no *.test.sh auto-runner, so an
# unrun test is untested. This drives the check's FAIL branches (past-due/drift/malformed/
# sentinel) every devloop + CI.
#
# NOT EVERY *.test.sh IS WIRED HERE, and the exception is deliberate.
# `scripts/release-feature-gate.test.sh` (ADR-0036 §11's release-build compile gate) is
# wired in `scripts/lang/rust/compile.sh` — Layer 1 — because it INVOKES CARGO, and
# ADR-0033 §3/§4 put variable compiler cost outside the layers-3+6 fast-tier budget. Every
# self-test below is hermetic: no cluster, no network, no cargo. Layer 3 invoking cargo
# zero times is structural — Layer 1 produces target/release/{dt-guard,dt-story}, Layer 3
# consumes them — so do not "consolidate" that one here to match the pattern. The reasoning
# lives once, at its invocation in compile.sh.
{
  # HEAVIEST FIRST (operations, 2026-11-22): the queue runs DEVLOOP_LAYER3_JOBS entries at a
  # time, so the layer's wall time is about max(an entry's start + its duration, the serial sum /
  # jobs); a slow entry registered late starts late and sets the wall. Re-rank from the
  # per-entry lines a run prints: grep '^LAYER=3 STEP=' layer-3.stderr.log | sort -t= -k4 -n -r.
  # Disk-guard self-test (envtest-infra-reliability devloop): forces
  # check_build_disk_space's trip branch so the `REASON=insufficient-disk` operator contract
  # (§6.7) is covered — Gate-2's rebuild only hits the guard's pass path. No cluster needed
  # (real df, absurd DEVLOOP_MIN_DISK_GB).
  parallel_queue_add "setup-disk-guard-selftest" "${__here}/setup.test.sh"
  # Story-runner self-test (ADR-0035 §12): the runner drives unattended
  # skip-permissions sessions and reaches `git reset --hard` + `git clean -fdq`
  # from a classification decision, with zero tests before this file. Hermetic —
  # real runner, throwaway fixture repo via the DEVLOOP_TEST-gated
  # STORY_REPO_ROOT/DT_STORY seams; stub claude/sleep/date, real git, real
  # dt-story. No cluster, no network, no real sessions.
  parallel_queue_add "run-story-selftest" "${__here}/workflow/run-story.test.sh"
  # Frame-vector drift guard SELF-TEST (story task 8, extended at task 15). The
  # guard itself is auto-discovered by run-guards.sh (the `guards` entry) and passes on every
  # devloop — but a passing guard exercises none of its failure branches, and
  # those branches are its entire value. This drives every vacuity PRECONDITION,
  # every VIOLATION, and all four g14 arms.
  #
  # NO CASE COUNT HERE ON PURPOSE. It used to say "all 33" against an actual 41,
  # having drifted by eight without anything noticing — two encodings of one
  # number, which is the defect this whole guard family exists to prevent. The
  # count now lives in exactly one place, `EXPECTED_CASES` inside the suite, which
  # fails loudly if the tally moves.
  #
  # Since task 15 both codecs are gated in tree, so g14's ungated arms describe a
  # state the repository has LEFT BEHIND and the fixtures synthesize it. That
  # includes `todo-tracking-entry-missing`, whose guard branch is now unreachable
  # on any real run — this suite is its only exerciser.
  #
  # Two arms exist because the obvious "fixes" are wrong: making g14 exit nonzero
  # while a codec was ungated would have made DELETING the guard the fastest route
  # to green, and a guard that redded on the fully-gated end state would only have
  # been discovered when reaching it. It also pins that the banner keeps its
  # `^WARN ` prefix, which run-guards.sh's exit-0 arm greps for —
  # run-guards.test.sh's stub is synthetic and cannot reach that leg. Hermetic via
  # the DEVLOOP_TEST-gated FRAME_VECTORS_ROOT seam; no cluster, no network, no
  # cargo. Deliberately NOT under guards/simple/ for the same `find -name '*.sh'`
  # reason as its neighbours above.
  parallel_queue_add "frame-vectors-guard-selftest" "${__here}/guards/validate-frame-vectors.test.sh"
  # MH pool tool self-test (story 4 I-5): infra/kind/scripts/mh.sh's machine contract (one
  # MH_RESULT line, grouped exit codes, next-fit, the mh-pool Lease, drain/upgrade refusals) is
  # consumed by deploy.sh, the env-test mh_pool fixture and the ops runbook, and nothing calls the
  # script before I-2 — this is its only exerciser. Hermetic: a stateful PATH-stub kubectl over
  # per-case JSON state; no cluster, no network, no cargo. It also pins MH_TOKENS == the contract
  # doc's token list in both directions. Its groups run concurrently inside the suite (the
  # timeout cases wait real seconds), so its wall time is its longest group.
  parallel_queue_add "mh-pool-tool-selftest" "${__here}/../infra/kind/scripts/mh.test.sh"
  parallel_queue_add "layer7-selftest" "${__here}/layer7.test.sh"
  # Orchestrator lane-integrity (task #56): exercises layer-all's exit-code/summary/budget/
  # bypass-closure behavior end-to-end via the DEVLOOP_TEST-gated LAYER_SCRIPT_DIR stub seam
  # — the layer-all-level seams layer7.test.sh structurally cannot reach. No cluster.
  parallel_queue_add "layer-all-orchestrator-test" "${__here}/layer-all.test.sh"
  parallel_queue_add "guards" "${__here}/guards/run-guards.sh"
  parallel_queue_add "changed-helpers-test" "${__here}/lang/_changed_helpers.test.sh"
  parallel_queue_add "audit-suppressions-selftest" "${__here}/audit-suppressions-check.test.sh"
  parallel_queue_add "audit-gate-test" "${__here}/lang/_audit_gate.test.sh"
  parallel_queue_add "ts-audit-decision-test" "${__here}/lang/ts/audit.test.sh"
  parallel_queue_add "pnpm-helpers-test" "${__here}/lang/_pnpm.test.sh"
  # Org-subdomain drift guard SELF-TEST (story R-7, task #3). The guard itself is
  # auto-discovered by run-guards.sh above and runs on every devloop — but a PASSING guard
  # exercises none of its failure branches, and those branches are its entire value: a check
  # that greps, finds nothing, compares nothing and reports success is the exact bug it was
  # written to prevent. This drives them (drifted literal, renamed site, a seventh encoding,
  # a skewed pinned count, and the zero-hit vacuity case) against synthetic trees via the
  # DEVLOOP_TEST-gated SUBDOMAIN_GUARD_ROOT seam. Deliberately NOT under guards/simple/:
  # run-guards.sh's `find -name '*.sh'` matches `*.test.sh` too, so it would be auto-run as a
  # guard as well as here. No cluster.
  parallel_queue_add "subdomain-regex-guard-selftest" "${__here}/guards/validate-subdomain-regex-sync.test.sh"
  # dev-cluster vocabulary guard SELF-TEST (ADR-0038 step 3): same shape and reason. The
  # guard (auto-discovered above) keeps every `dev-cluster <verb>` / Kind-script `--flag`
  # remedy spelling live; this drives its failure branches (retired verb/flag, client/helper
  # allowlist drift, empty remedy site, missing scan root) and its no-false-positive prose
  # case against synthetic trees via the DEVLOOP_TEST-gated DT_VERBS_GUARD_ROOT seam.
  # Deliberately NOT under guards/simple/ (find -name '*.sh'). No cluster.
  parallel_queue_add "dev-cluster-verbs-guard-selftest" "${__here}/guards/validate-dev-cluster-verbs.test.sh"
  # Slug-class sync self-test (story task #4, R-8): same shape and same reason as the
  # subdomain guard above. validate-slug-class-sync.sh pins /close-story's read-time slug
  # regex to the canonical `manifest::SLUG_PATTERN`; in-tree it always passes, so its drift
  # branch — the only branch with any value — is exercised here against synthetic pairs via
  # the SLUG_SYNC_RUST_SRC / SLUG_SYNC_SKILL seams. Also covers the vacuity cases (marker
  # missing, canonical declaration renamed), where a grep-based guard would otherwise compare
  # nothing and report success. Deliberately NOT under guards/simple/ for the same
  # find -name '*.sh' reason. No cluster.
  parallel_queue_add "slug-class-sync-guard-selftest" "${__here}/guards/validate-slug-class-sync.test.sh"
  # Keyframe-floor sync self-test (story 3 C-A2; story 4 C1): validate-keyframe-floor-sync.sh
  # pins the SDK's compiled keyframe floor/ceiling to MC's MIN_KEYFRAME_INTERVAL_MS_* AND the
  # SDK's first-redial floor MH_KEEPALIVE_FLOOR_MS to MH's config.env MH_KEEPALIVE_INTERVAL_MS
  # (failing closed on an overlay patching it); in-tree it always passes, so its drift,
  # literal-not-found and overlay branches are exercised here against edited COPIES of the real
  # files via the KEYFRAME_FLOOR_SYNC_* seams. Same find -name '*.sh' reason for living outside
  # guards/simple/. No cluster.
  parallel_queue_add "keyframe-floor-sync-guard-selftest" "${__here}/guards/validate-keyframe-floor-sync.test.sh"
  # Counter-zero-init self-test (ADR-0036 story-1 counter-visibility fix): the guard PASSES on
  # every real run (all four services are zero-init'd), so its failure branches — the positive
  # control (a planted lazy counter MUST fire), the exempt/malformed/mutual-exclusion paths, the
  # slot()-witness predicate, the entrypoint-not-called check, and the scope-liveness tokens —
  # are exercised here against synthetic roots. Deliberately NOT under guards/simple/ (the
  # find -name '*.sh' reason). No cluster.
  parallel_queue_add "counter-zero-init-selftest" "${__here}/guards/counter-zero-init.test.sh"
  # The Rust test verb (ADR-0038 devloop 2): dispatcher arg-passthrough, and the unit-test
  # DB migration failing LOUDLY before cargo (sqlx absent / migrate run failing) with a
  # positive control. PATH-shimmed cargo/sqlx/pg_isready; no DB, no real cargo.
  parallel_queue_add "rust-test-verb-selftest" "${__here}/lang/rust/behavior-equivalence.test.sh"
  # Long-running entry scripts (devloop.sh, run-story.sh) are wrapped `{ ... exit; }` so an
  # edit landing mid-run cannot shift bash's read offset. Static; no cluster.
  parallel_queue_add "parse-whole-script-test" "${__here}/parse-whole-script.test.sh"
  # The devloop model's single home is .claude/settings.json (no agent/skill/script pins).
  parallel_queue_add "model-single-home-test" "${__here}/model-single-home.test.sh"
  # Absorb self-test: absorb-devloop.sh's interrupted-absorb resume contract (refuses an
  # incomplete resolution, a foreign paused pick or an unrelated merge; otherwise finishes
  # the paused commit and absorbs the rest, recording origins so a resolved commit is never
  # picked twice). Hermetic — throwaway repos, real git. No cluster.
  parallel_queue_add "absorb-devloop-selftest" "${__here}/../infra/devloop/absorb-devloop.test.sh"
  # devloop.sh copies container Claude memories out before every dev-container removal.
  parallel_queue_add "memory-harvest-selftest" "${__here}/../infra/devloop/memory-harvest.test.sh"
  # devloop.sh argument handling + `--pr <n>` mode: every PR-mode refusal fires before any clone
  # or podman call; the happy path clones the PR head and pushes back through the exit menu.
  # Hermetic — real devloop.sh and git, bare fixture origin, PATH-stubbed gh/podman, no kind.
  parallel_queue_add "devloop-pr-selftest" "${__here}/../infra/devloop/devloop-pr.test.sh"
  # Devloop log reader self-test: a synthetic stream-json session pins each phase signal
  # against its false-positive twin, the view filters, and the follow loop moving to the
  # next task's log. Hermetic; no cluster.
  parallel_queue_add "devloop-log-selftest" "${__here}/workflow/devloop-log.test.sh"
  # Dev-tool binary home (scripts/lib/tool-bins.sh): source-safety, unconditional
  # assignments, crate allow-list, pinned --target-dir, stale release-profile binary
  # removal, exec-mode missing-binary token. Hermetic — fake root + PATH-stubbed cargo.
  parallel_queue_add "tool-bins-selftest" "${__here}/lib/tool-bins.test.sh"
  # Guard-runner self-test (fast-fail-guards devloop): pins run-guards.sh's timeout
  # emission + the violation/timeout counter split + the ladder-mirror exit precedence
  # (PRECONDITION>0 → exit 2 dominant), all via a PATH-stubbed `timeout` (hermetic, no real
  # sleep). The exit-precedence mirror in run-guards.sh (it sources guards/common.sh, not
  # lang/_common.sh, so cannot call status_to_exit_code) has NO other mechanical drift guard;
  # this test derives the expected exit from status_to_exit_code at test time. Deliberately
  # NOT under guards/simple/ — run-guards.sh's `find simple -name '*.sh'` would auto-run it as
  # a guard too. No cluster.
  parallel_queue_add "run-guards-selftest" "${__here}/guards/run-guards.test.sh"
  # dev-web preflight contract self-test (release-premise-and-preflight-guards devloop):
  # pins the WARN→HARD-FAIL escalation of the MC/MH WebTransport checks, which an
  # exit-code assertion structurally CANNOT pin — `check_port` sets HARD_FAIL without
  # exiting, so `dev-web.sh --check` exits nonzero in any cluster-less environment
  # regardless of what those branches decided. Asserts the per-branch ✗/! markers
  # instead, so reverting the escalation flips it red.
  #
  # It also carries the only automated link in the chain
  #   client-dev-local.md §3 Step 0 -> `--help` -> script header -> script body
  # after §3 Step 0's duplicate severity enumeration was deleted: the header-vs-body
  # drift assertions and the `--help` last-line sentinel. Without this file wired here,
  # that deletion would remove redundancy without adding a forcing function.
  #
  # Hermetic: PATH-stubbed ss/curl/getent, temp repo root, AC_PORT/GC_PORT overrides.
  # No cluster, no network. Deliberately NOT under guards/simple/ — run-guards.sh's
  # `find simple -name '*.sh'` would auto-run it as a guard.
  parallel_queue_add "dev-web-preflight-selftest" "${__here}/dev-web.test.sh"
  # Media-path telemetry deny SELF-TEST (ADR-0036 §11). The guard itself is
  # auto-discovered by run-guards.sh above and PASSES on every run — the media
  # directory is clean and is meant to stay that way — so a real run exercises
  # none of its failure branches, and those branches are its entire value. This
  # drives them: every scope/parse token (missing, empty, no-directories,
  # escapes-root, manifest-missing, manifest-unparseable), one plant per denied
  # macro family into a COPY of the real media tree with a verbatim copy of the
  # shipped manifest, and the REASON precedence ladder with two conditions live
  # at once.
  #
  # It also carries the two assertions that cannot be made from inside the Rust
  # module: that no `VIOLATION:`/`ERROR:` record spills onto a continuation line
  # (run-guards.sh greps and `head -5`s, so a wrapped record is silently
  # truncated), and that a planted macro's ARGUMENT text never reaches stdout,
  # stderr or `--explain` — a guard that echoes what it detected has moved
  # ADR-0036 §11's metadata leak into CI logs rather than closed it.
  #
  # The case with no counterpart anywhere else is the scope BOUNDARY one: a
  # denied macro planted in two non-configured siblings must stay GREEN. A
  # regression widening the walk root from the resolved directory to the crate
  # or repo root passes every other case in the suite and surfaces only as a
  # mystery red on an unrelated file in someone else's diff.
  #
  # Hermetic: throwaway roots under mktemp -d, real binary via `--root` (a
  # production flag, so there is NO test seam to gate and no disarm switch to
  # misuse). No cluster, no network, no cargo. Deliberately NOT under
  # guards/simple/ — run-guards.sh's `find simple -name '*.sh'` would auto-run
  # it as a production guard as well as here.
  parallel_queue_add "media-telemetry-deny-selftest" "${__here}/guards/media-telemetry-deny.test.sh"
  # _common.sh unit tests (ADR-0037 §D7 wires this in — it was orphaned/unrun, docs/TODO.md:2006). Hosts
  # the STATUS-aggregation precedence, fail_fast_mode, AND the fmt_mode truth table (incl. the two
  # load-bearing apply-opt-in-loses-to-CI/override cells). Hermetic: pure bash, no cargo/cluster/network.
  parallel_queue_add "common-selftest" "${__here}/lang/_common.test.sh"
  # Dispatcher, wrapper-trap and base-ref resolver unit tests (2026-10-06 — all three were
  # orphaned/unrun). _dispatch.test.sh carries the N/A emitter allow-list, the replacement
  # detection for N/A ranking below OK (ADR-0033 2026-10-06 amendment), and the
  # no-languages-registered / filter-to-zero / L6-shape dispatcher cases. All hermetic (pure
  # bash + temp git repos; no cargo/cluster/network), each well under a second. None prints a
  # bare STATUS= line, so none casts a vote in this layer's aggregate beyond run_and_emit's own.
  # (_get_base_ref.behavior-equivalence.test.sh is deliberately NOT wired: it runs the whole
  # real layer-all.sh inside a fixture repo, ~7 min, and two cases are stale — docs/TODO.md.)
  parallel_queue_add "dispatch-selftest" "${__here}/lang/_dispatch.test.sh"
  parallel_queue_add "wrapper-trap-selftest" "${__here}/lang/_wrapper_trap.test.sh"
  parallel_queue_add "get-base-ref-selftest" "${__here}/lang/_get_base_ref.test.sh"
  # Layer-script skeleton conventions (no raw date/LAYER=/STATUS=/trap/aggregation in layerN.sh);
  # read-only scan, hermetic, ~0.02s. Also orphaned until 2026-10-06.
  parallel_queue_add "layer-skeleton-selftest" "${__here}/lang/_layer_skeleton.test.sh"
  # Rust fmt wrapper integration (ADR-0037 §D7): stubbed `cargo` on PATH (hermetic — a PATH stub, NOT the
  # real toolchain, so the "no cargo" invariant above holds), argv-asserted mode dispatch + the four-arm
  # apply pre-pass + positive controls. Under scripts/lang/rust/ (NOT guards/simple/ — the find-name reason).
  parallel_queue_add "rust-fmt-selftest" "${__here}/lang/rust/fmt.test.sh"
  # Proto fmt wrapper + _buf.sh preflight (ADR-0037 §D7 COLLAPSE branch): stubbed `pnpm` on PATH (hermetic
  # — a PATH stub, NOT the real toolchain/buf), asserting the four-token preflight taxonomy, the P-6 version-
  # precedence (version-mismatch beats format), the buf rc map (drift=100/parse=1, INVERSE of rust), the
  # apply post-condition re-check, and the GSA WARN anchor. The pnpm-unavailable discriminator proves the
  # lane never falls back to a bare-PATH buf (the COLLAPSE decision).
  parallel_queue_add "proto-fmt-selftest" "${__here}/lang/proto/fmt.test.sh"
  # Proto GOLDEN-FORMAT behavioral pin (ADR-0037 §D7; @security control). UNLIKE the stubbed fmt self-tests
  # above, this runs the REAL `pnpm exec buf` (offline, no network, sub-second over a ~25-line fixture — the
  # same node-tooling-in-Layer-3 precedent as ts-fmt-selftest). It asserts the pinned buf is idempotent on the
  # committed golden and normalizes a deformed copy back to it, so a @bufbuild/buf bump that reformats reds
  # here and its diff is the review evidence — the disjoint control the version assertion (green on a bump)
  # cannot provide. Fail-loud via the shared preflight; never a skip.
  parallel_queue_add "proto-golden-format-selftest" "${__here}/lang/proto/golden-format.test.sh"
  # TS fmt wrapper integration (ADR-0037 §D7). DELIBERATELY NOT STUBBED (unlike rust/proto's PATH stubs):
  # the TS lane forwards `-- <flag>` through `nx run-many` to prettier, and bare prettier with no mode
  # flag exits 0 (vacuous pass), so ONLY the REAL nx→prettier chain proves the flag arrives — a stub
  # can't exercise nx arg-forwarding. Still hermetic + NO NETWORK: a synthetic nx workspace under
  # DEVLOOP_TMP with node_modules SYMLINKED to the repo's (nx/prettier/plugin already installed —
  # offline), never the repo tree; NX_DAEMON=false + isolated NX_CACHE_DIRECTORY so no stale graph/cache
  # is served. Node tooling, NOT cargo — the "no cargo" invariant above is about compiler cost/variance
  # in the fast tier; nx+prettier over tiny fixtures run ~10s (budget recorded with @operations per §6.3).
  parallel_queue_add "ts-fmt-selftest" "${__here}/lang/ts/fmt.test.sh"
  # Fmt-lane SSoT policy guard SELF-TEST (ADR-0037 §D7/§D9). The guard (auto-discovered under
  # guards/simple/) PASSES on the real tree, so its failure branches — the SSoT-bypass detector, the
  # attesting-gate prefix checks, the pre-commit check-only form, and the comment-vs-code discriminator
  # that keeps the bypass detector from forbidding documentation — are exercised here against synthetic
  # fixtures via the FMT_SSOT_* seams. Deliberately NOT under guards/simple/ (the find -name '*.sh'
  # reason). No cluster.
  parallel_queue_add "fmt-lane-ssot-guard-selftest" "${__here}/guards/validate-fmt-lane-ssot.test.sh"
  # TS-fmt proto-exclusion standing guard SELF-TEST (ADR-0037 §D7; @dry-reviewer). The guard (auto-discovered
  # under guards/simple/) PASSES on the real tree, so its failure branches — the missing proto-ignore line,
  # a format-target cwd, and the zero-targets vacuity guard — are exercised here against synthetic config via
  # the TSFMT_* seams. Deliberately NOT under guards/simple/ (the find -name '*.sh' reason). No cluster.
  parallel_queue_add "ts-fmt-proto-excluded-guard-selftest" "${__here}/guards/validate-ts-fmt-proto-excluded.test.sh"
  # Alert-rule unit tests: `promtool test rules` over infra/docker/prometheus/rules/tests/
  # (*.test.yaml), the only check that a rule FIRES on its adverse input — alert-rules-policy
  # (in `guards` above) checks form, env-test 33 checks the rule is loaded. Static config
  # validation: no cluster, no network, no cargo, well under a second. promtool is the
  # Prometheus release the Kind manifest deploys (infra/lib/prometheus-version.sh), baked
  # into the devloop image and installed in CI; absent or at another version this is
  # PRECONDITION_FAILURE promtool-missing / promtool-version-mismatch, never a skip. It also
  # fails when an alert in tests/required-fire-tests.txt has no firing case. Not under
  # guards/simple/: it is not a dt-guard wrapper and has its own precondition lane.
  parallel_queue_add "alert-rule-tests" "${__here}/alert-rule-tests.sh"
  # Its self-test: the precondition, vacuity and required-fire-test branches against
  # throwaway roots with a PATH-stubbed promtool, plus one positive control with the real
  # promtool (an inverted comparison in a COPY of the rules must fail the step).
  parallel_queue_add "alert-rule-tests-selftest" "${__here}/alert-rule-tests.test.sh"
  parallel_queue_run "${DEVLOOP_LAYER3_JOBS:-4}" || true
} | tee_collect_statuses || layer_lifecycle_child_rc "$?"
# Normal end (lifecycle): without this mark a killed/aborted layer renders
# STATUS=UNKNOWN layer-incomplete instead of the worst status its finished guards reported.
layer_lifecycle_done
