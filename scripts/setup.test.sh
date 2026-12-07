#!/usr/bin/env bash
# setup.test.sh — self-test for the Kind scripts: infra/kind/scripts/{setup,provision,deploy}.sh
# and lib/common.sh (ADR-0038 step 3 split setup.sh by lifecycle).
#
# Groups:
#   (A) the disk precondition guard (deploy.sh);
#   (P) provision.sh — the blueprint render / check / record;
#   (D) deploy.sh — content-tagged images, the migration Job, the one environment root;
#   (B) `--provision-org` (setup.sh), the one mode invoked from INSIDE the devloop container
#       (scripts/layer7.sh Phase 1h, story R-7). scripts/layer7.test.sh structurally cannot
#       reach it: setup.sh is STUBBED there through the DEVLOOP_SETUP_SH seam, so the real
#       script's early dispatch, its subdomain validation and its psql shapes are invisible
#       to that tier. This file runs the REAL script against PATH-stubbed
#       kubectl/psql/kind/docker/podman.
#
# The keystone of this devloop (.dockerignore + cleanup GC) is self-validated by Gate-2
# Layer 7's cluster rebuild — but that rebuild only exercises the disk guard's PASS path
# (the host has space → the guard returns 0). The guard's WHOLE POINT — emitting
# `PRECONDITION_FAILURE: … REASON=insufficient-disk` and `exit 2` — is a documented operator
# contract (docs/runbooks/devloop-validation.md §6.7 + the §4 two-token convention) that
# Gate 2 never reaches. Without this test a future refactor could drop/rename the token or
# break exit 2 unnoticed.
#
# REAL-input test (ADR-0034 — no mocked internals): we force DEVLOOP_MIN_DISK_GB absurdly
# high so the comparison trips on any real filesystem, then assert exit 2 + the line-anchored
# token. One case covers override-read + graphroot fallback + df + arithmetic + comparison +
# banner + exit. setup.sh's `BASH_SOURCE[0]==$0` guard lets us source it without running main.
#
# Wired into scripts/layer3.sh (there is no *.test.sh auto-runner), so it runs every devloop
# + CI. Consumes scripts/lang/_test_helpers.sh (assert_rc/assert_status/report_results).
set -euo pipefail
IFS=$'\n\t'

__here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${__here}/.." && pwd)"
SETUP="${REPO_ROOT}/infra/kind/scripts/setup.sh"
DEPLOY="${REPO_ROOT}/infra/kind/scripts/deploy.sh"
PROVISION="${REPO_ROOT}/infra/kind/scripts/provision.sh"
LIB_COMMON="${REPO_ROOT}/infra/kind/scripts/lib/common.sh"
# shellcheck source=lang/_test_helpers.sh
source "${__here}/lang/_test_helpers.sh"

# The guard deliberately `exit 2`s on the trip lane; run each case in its own `bash -c`
# subshell (fresh _DT_DISK_CHECKED sentinel + isolated exit) and capture rc/output, so the
# harness's set -e must not abort. report_results sets the final code.
set +e

# A copy of the repo inputs deploy.sh reads, for tests that mutate them: `infra/` plus the
# ONE list of root files deploy.sh reads (Cargo.lock: sqlx-cli pin; rust-toolchain.toml: image
# RUST_VERSION). A new root input is added HERE, once, not at each copy site.
deploy_tree_copy() {
  mkdir -p "$1"; cp -r "${REPO_ROOT}/infra" "$1/"
  cp "${REPO_ROOT}/Cargo.lock" "${REPO_ROOT}/rust-toolchain.toml" "$1/"
}

# src_run [-u VAR]... <script> <snippet> [args...]: the ONE way this file calls a Kind script's
# functions directly. Runs <snippet> in ONE fresh `bash -c` with <script> SOURCED (each Kind
# script's `BASH_SOURCE[0]==$0` guard suppresses its main; `_` is $0, never the script).
#   - `set --` clears the positionals BEFORE the source, so the caller's args never reach the
#     sourced script's option parser; the snippet gets them as "${ARGS[@]}".
#   - Source-time noise is discarded; the snippet's own stdout/stderr pass through.
#   - The snippet runs under the SOURCED script's shell options (Kind scripts: `set -euo
#     pipefail`) and its top-level logic (provision.sh: AUTO_YES from `[[ -t 0 ]]`) — a snippet
#     that needs a failing rc must capture it with `|| rc=$?`.
#   - `-u VAR` unsets VAR for the run (e.g. an ambient DT_HOST_GATEWAY_IP must not leak in).
#   - `-t SECS` bounds the run: `timeout --kill-after=5 SECS` (no --foreground, no setsid), which
#     signals its WHOLE process group, so the case and every stub under it die together and a
#     never-ending wait fails as a case instead of hanging Layer 3.
#   - Env for the run is passed as temporary assignments: `FOO=1 src_run …`.
#   - A snippet that calls `main` is an END-TO-END run of <script>: it is recorded for the e2e
#     run budget (e2e_record, below).
src_run() {
  local -a unset_vars=() bound=()
  while [[ "${1:-}" == -[ut] ]]; do
    if [[ "$1" == -u ]]; then unset_vars+=("$2"); else bound=(timeout --kill-after=5 "$2"); fi
    shift 2
  done
  local sp="$1" snip="$2"; shift 2
  [[ ! "$snip" =~ (^|[^[:alnum:]_-])main([^[:alnum:]_-]|$) ]] || e2e_record "${sp##*/}"
  (
    for v in "${unset_vars[@]}"; do unset "$v"; done
    exec "${bound[@]}" bash -c 'sp="$1"; snip="$2"; shift 2; ARGS=("$@"); set --; source "$sp" >/dev/null 2>&1; eval "$snip"' \
      _ "$sp" "$snip" "$@"
  )
}

# --- The e2e run budget: e2e is for main's ORCHESTRATION only ------------------------------
# Every end-to-end run of a Kind script's main costs a whole converge (deploy.sh ~1.6s,
# provision.sh more), so a single step's behaviour is tested by calling THAT step (dstep /
# ptrap / psrc), never through main. Unchecked, each new branch became one more converge:
# setup.test.sh went ~30s -> ~118s in story 4 (85e28783, 9106aee9) that way, after the same
# mechanism had already cost (P) ~7 minutes (2026-09-30). The count is asserted EQUAL to the
# budget at the end of the suite: converting a case to a direct call LOWERS the number here;
# a NEW orchestration assertion (step order, a stop point, the EXIT trap) RAISES it, with a
# comment saying what it orchestrates.
# Recorded where main actually runs: src_run (a snippet calling `main`) and run_main (every
# executed `bash <script>`); a static check below fails on any `bash` run of these scripts
# outside run_main. Limits: setup.sh's own runs are not budgeted; the count does not see a
# converge getting DEARER (the other half of the story-4 growth) — the per-entry
# `LAYER=3 STEP=<entry> DURATION=<s>` line Layer 3 prints is the signal for that.
declare -A E2E_BUDGET=(
  # (D8) 3 full converges (deploy-rc: step order, renders-once, pool after root; unchanged
  # redeploy; unreadable history) + 16 stop points / EXIT-trap classifications (root render,
  # postgres, apply rejected x3, hung probes x2, disk, image-ref, no-runtime, no-timeout,
  # migration, debug-image FATAL x2, collector, mc-0) + node-has-ref + kind-list-fail; the
  # blueprint guard x5 (changed/missing/unreadable, host remedy, match); no cluster; 3 retired
  # flags; main-migrate-failure.
  [deploy.sh]=31
  # (P) main's orchestration cases (fresh, no-op, stage failures, destroy/decline, TTY, ...)
  # + (C) the provision.sh entry-point name-length rejection.
  [provision.sh]=25
)
# e2e_record <script-basename>: one line per main run (the caller's line stack, for diagnosis),
# under $WORK (removed by the EXIT trap).
e2e_record() { { printf 'lines'; printf ' %s' "${BASH_LINENO[@]}"; printf '\n'; } >> "${E2E_DIR:?e2e_record before WORK}/$1"; }
# run_main <script> [args...]: THE way to execute a budgeted Kind script (`bash <script>`).
run_main() { e2e_record "${1##*/}"; bash "$@"; }

# Source deploy.sh (src_run; its BASH_SOURCE guard suppresses main), then call the guard with
# the runtime arg. The guard's stderr banner is what we capture.
RUN_GUARD='check_build_disk_space "${ARGS[0]}"'

# === (1) forced TRIP: min-disk floor absurdly high → comparison trips on the real fs ========
# Real df on the guard's fallback graphroot (ending at PROJECT_ROOT — always df-able, so
# avail_gb is always populated and the huge floor always trips). The runtime is a name that
# does not exist, so `info` fails at once: a real podman that is slow to answer (cold rootless
# podman on a CI runner) would hit ENV_PROBE_TIMEOUT and take the runtime-unreachable exit 2
# instead, which this case would misread. The hung-runtime path has its own stubbed case below.
NO_RUNTIME="dt-no-such-container-runtime"
trip_out="$(DEVLOOP_MIN_DISK_GB=999999999 src_run "$DEPLOY" "$RUN_GUARD" "$NO_RUNTIME" 2>&1)"
trip_rc=$?
assert_rc "trip-exit2" 2 "$trip_rc"
# The operator contract: line-anchored, greppable by the §4 one-pass scan.
grep -Eq '^PRECONDITION_FAILURE:.*REASON=insufficient-disk' <<<"$trip_out"
assert_rc "trip-banner-anchored" 0 $?
assert_status "trip-remediation-hint" "podman image prune -f" "$trip_out"

# === (2) PASS path: a 0 GB floor cannot trip (avail_gb >= 0) → exit 0, no banner ============
# Guards against a regression where the guard trips unconditionally (which would still pass
# case 1). Proves the comparison is real, not always-fail.
pass_out="$(DEVLOOP_MIN_DISK_GB=0 src_run "$DEPLOY" "$RUN_GUARD" "$NO_RUNTIME" 2>&1)"
pass_rc=$?
assert_rc "pass-exit0" 0 "$pass_rc"
grep -Eq 'PRECONDITION_FAILURE' <<<"$pass_out"
assert_rc "pass-no-banner" 1 $?  # grep exit 1 == token NOT present (correct)

# =============================================================================================
# === (B) --provision-org: per-run organization provisioning (story R-7, task #3) ==============
# =============================================================================================

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
STUB_BIN="${WORK}/bin"
MARK="${WORK}/marks"
mkdir -p "$STUB_BIN" "$MARK"

# A SEALED PATH for everything below: every executable on the outer PATH, symlinked into
# one directory, EXCEPT the container runtimes and kind. Each case prefixes its own stub
# dir, so a stub that is absent or deliberately removed (the provider case moves `podman`
# away) must leave the tool absent, not fall through to the host's real one.
TOOLBOX="${WORK}/toolbox"
mkdir -p "$TOOLBOX"
IFS=: read -r -a __path_dirs <<<"$PATH"
for __d in "${__path_dirs[@]}"; do
  [[ -d "$__d" ]] || continue
  for __f in "$__d"/*; do
    [[ -f "$__f" && -x "$__f" ]] || continue
    __n="${__f##*/}"
    case "$__n" in podman|docker|kind) continue ;; esac
    [[ -e "$TOOLBOX/$__n" ]] || ln -s "$__f" "$TOOLBOX/$__n"
  done
done
unset __path_dirs __d __f __n
export PATH="$TOOLBOX"
# ...and a sealed KUBECONFIG: no fixture can reach the host's real kubeconfig (or $HOME's), so
# a step that misses its kubectl stub fails closed instead of talking to a live cluster.
export KUBECONFIG="${WORK}/no-such-kubeconfig"
E2E_DIR="${WORK}/e2e-runs"; mkdir -p "$E2E_DIR"

# --- PATH stubs --------------------------------------------------------------
# Each stub drops a marker when invoked. Markers, not exit codes, are the evidence here: a
# rejection case passes trivially on exit code alone, because a BROKEN harness also exits
# non-zero. "The psql stub did not run" is what actually distinguishes "the value was
# rejected before reaching SQL" from "the value reached SQL and something else went wrong".
#
# Every stub is LOUD on an invocation it does not model (non-zero + a named message on
# stderr) rather than silently exiting 0. A permissive stub is a vacuous-pass generator:
# setup.sh could start calling something entirely different and every case here would stay
# green.

# kubectl: models exactly two invocations — the kubeconfig context read, and `exec`.
# On `exec` it runs the in-pod command (everything after `--`) LOCALLY, so the PATH-stubbed
# `psql` is what actually executes and can be observed. Without that, `psql` never runs as a
# process at all (it runs inside the pod) and no psql assertion would mean anything.
cat > "${STUB_BIN}/kubectl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/kubectl.calls"
: > "${MARK}/ran.kubectl"
args=("\$@")
for ((i=0; i<\${#args[@]}; i++)); do
  case "\${args[i]}" in
    config)
      if [[ "\${args[i+1]:-}" == "get-contexts" ]]; then
        printf '%s\n' "\${STUB_CONTEXTS:-kind-devloop-fixture}"
        exit 0
      fi ;;
    exec)
      for ((j=i; j<\${#args[@]}; j++)); do
        if [[ "\${args[j]}" == "--" ]]; then exec "\${args[@]:j+1}"; fi
      done
      echo "kubectl stub: 'exec' with no '--' separator: \$*" >&2; exit 90 ;;
  esac
done
echo "kubectl stub: unmodelled invocation: \$*" >&2
exit 91
EOF

# psql: answers the two statements provision_run_org issues, discriminating on the SQL it
# receives ON STDIN. Reading stdin is itself an assertion: setup.sh passes SQL via
# `kubectl exec -i` + a QUOTED heredoc with --set variables, never `psql -c "…"`. `-c`
# performs no `:'var'` interpolation at all (verified on the live pod:
# `psql -v sub=abc -tAc "SELECT :'sub'"` -> `ERROR: syntax error at or near ":"`), so a stub
# that looked for the SQL in argv would be modelling an interface that does not work.
cat > "${STUB_BIN}/psql" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/psql.calls"
: > "${MARK}/ran.psql"
sql="\$(cat)"
printf '%s\n---\n' "\$sql" >> "${MARK}/psql.sql"
if [[ "\$sql" == *"INSERT INTO organizations"* ]]; then
  printf '%s\n' "\${STUB_ORG_ID:-11111111-2222-3333-4444-555555555555}"
elif [[ "\$sql" == *"SELECT count(*)"* ]]; then
  printf '%s\n' "\${STUB_READBACK_COUNT:-1}"
else
  echo "psql stub: unmodelled SQL: \$sql" >&2; exit 92
fi
EOF

# kind / docker / podman: present on PATH but must NEVER be reached on this path. See the
# early-dispatch case for why that is a containment control, not a performance one.
for tool in kind docker podman; do
  cat > "${STUB_BIN}/${tool}" <<EOF
#!/usr/bin/env bash
: > "${MARK}/ran.${tool}"
printf '%s\n' "\$*" >> "${MARK}/${tool}.calls"
exit 0
EOF
done
chmod +x "${STUB_BIN}"/*

reset_marks() { rm -rf "$MARK"; mkdir -p "$MARK"; }

# Invoke the REAL setup.sh with the stubs in front of PATH. Sets global PROV_RC / PROV_OUT.
#
# LC_ALL=C is pinned for the whole group so the harness is DETERMINISTIC — not because any
# value below is currently locale-sensitive.
#
# CLAIM CORRECTED 2026-08-15 (@code-reviewer N3). An earlier version of this comment asserted
# that the Cyrillic row "would otherwise pass because of the ENVIRONMENT rather than because of
# the control it names". That does not reproduce, and it is corrected rather than deleted
# because a comment naming a control that is not there is exactly what the `psql -c`
# interpolation correction in this changeset exists to prevent. Measured: running the real
# `subdomain_re` over аbc / Ä / ábc / ABC / aBc / abc under LC_ALL=C and LC_ALL=C.utf8 gives
# IDENTICAL verdicts — the pin discriminates on nothing here. This image ships only C, C.utf8
# and POSIX (`locale -a`), and `[a-z]` already rejects uppercase in all three, so the locales
# where range-vs-collation actually bites are not installed and the question cannot be settled
# on this host either way.
#
# `setup.sh`'s own `local LC_ALL=C` above `subdomain_re` therefore stands as cheap,
# correct-in-principle insurance at a SQL trust boundary rather than as a control any currently
# testable value demonstrates. B4 below asserts its PRESENCE statically, which is what keeps it
# from being deleted as apparently-redundant — a harness that pins its own locale structurally
# cannot prove the script pins its own.
run_provision() {  # $1 = subdomain argument (passed verbatim, including empty)
  PROV_OUT="$(PATH="${STUB_BIN}:${PATH}" LC_ALL=C DT_CLUSTER_NAME=devloop-fixture \
    bash "$SETUP" --provision-org "$1" 2>&1)"
  PROV_RC=$?
}

# === (B1) HAPPY PATH + EARLY DISPATCH =========================================================
# The single most important assertion in this file is a NEGATIVE one: `kind`, `docker` and
# `podman` must not be touched.
#
# Two independent reasons, and the second is the stronger:
#   1. Correctness — those three are ABSENT in the devloop container, so falling through to
#      check_prerequisites()/detect_container_runtime() dies on "Neither Podman nor Docker
#      found": the wrong problem, and unfixable from inside the container.
#   2. CREDENTIAL CONTAINMENT — falling through also reaches seed_test_data() and
#      create_ac_secrets(), which put a `client_secret_hash` and a master key into psql/kubectl
#      arguments. Under Layer 7 that output is captured and relayed, landing in
#      ${DEVLOOP_TMP}/layer-7*.log. A `--provision-org` that merely set a flag without
#      short-circuiting main() would rebuild the cluster and leak on EVERY run while every
#      hermetic layer7 case stayed green — which is precisely why this assertion cannot live
#      in the layer7 tier, where setup.sh is stubbed out.
reset_marks
run_provision "e2e-0123456789abcdef"
assert_rc     "provision-happy-exit0" 0 "$PROV_RC"
assert_status "provision-happy-token" "PROVISIONED_ORG org_id=11111111-2222-3333-4444-555555555555 subdomain=e2e-0123456789abcdef" "$PROV_OUT"
assert_marker    "provision-happy-psql-ran"   "$MARK" 'ran.psql'
assert_no_marker "provision-happy-no-kind"    "$MARK" 'ran.kind'
assert_no_marker "provision-happy-no-docker"  "$MARK" 'ran.docker'
assert_no_marker "provision-happy-no-podman"  "$MARK" 'ran.podman'
# Exactly TWO psql invocations, and one of each kind.
#
# NB — main.md's test plan says "exactly once"; the SHIPPED function issues two statements
# (the INSERT, then the readback that item 9 requires), so "once" would red against correct
# code. Corrected to the real shape rather than relaxed to ">= 1", which would stop
# distinguishing "the readback ran" from "the readback was dropped".
assert_rc "provision-happy-psql-call-count" 2 "$(wc -l < "${MARK}/psql.calls")"
assert_status "provision-happy-insert-ran"   "INSERT INTO organizations" "$(cat "${MARK}/psql.sql")"
assert_status "provision-happy-readback-ran" "SELECT count(*) FROM organizations" "$(cat "${MARK}/psql.sql")"
# The values reach SQL as psql --set variables, never concatenated into the statement text.
assert_status "provision-happy-set-sub" "--set=sub=e2e-0123456789abcdef" "$(cat "${MARK}/psql.calls")"
assert_status "provision-happy-on-error-stop" "ON_ERROR_STOP=1" "$(cat "${MARK}/psql.calls")"
# `kubectl exec -i` — without `-i` psql reads an EMPTY stdin and exits 0, a silent no-op.
assert_status "provision-happy-kubectl-exec-i" "exec -i" "$(cat "${MARK}/kubectl.calls")"
# max_participants_per_meeting is never named, so it keeps the schema default of 100 that
# crates/env-tests/tests/23_meeting_creation.rs asserts and GC's LEAST() would silently cap.
assert_absent "provision-happy-omits-max-participants" "max_participants_per_meeting" "$(grep -A3 -F 'INSERT INTO organizations' "${MARK}/psql.sql" || true)"

# CREDENTIAL CONTAINMENT, ASSERTED BY NAME RATHER THAN BY PROXY (@security F2). The marker
# assertions above detect a fall-through VIA check_prerequisites, which is only one route. They
# would not catch a `create_ac_secrets` call added to the provision path "for the secrets it
# needs", a reordering of main() that lands the branch after a seeding step, or a future
# --provision-org variant that also refreshes credentials — in all of which kind/docker/podman
# stay untouched and the psql call-count is the last line of defence, and that count looks like
# an arithmetic detail so whoever adds the statement will simply update it.
#
# These four assert the property the comment above states in words: NO credential material
# appears in anything this mode emits or executes. Named in the language of the thing being
# protected, so they survive a refactor that renames the proxy.
prov_all="$(cat "${MARK}/psql.sql" "${MARK}/psql.calls" "${MARK}/kubectl.calls" 2>/dev/null; printf '%s' "$PROV_OUT")"
assert_absent "provision-happy-no-client-secret-hash"  "client_secret_hash"  "$prov_all"
assert_absent "provision-happy-no-service-credentials" "service_credentials" "$prov_all"
assert_absent "provision-happy-no-master-key"          "AC_MASTER_KEY"       "$prov_all"
assert_absent "provision-happy-no-mh-secret"           "MH_CLIENT_SECRET"    "$prov_all"

# === (B2) READBACK ASSERTS ON OUTPUT, NOT EXIT CODE ==========================================
# A SELECT matching ZERO rows exits 0. "The readback ran and exited 0" — the natural thing to
# write — would move the success-looking-no-op bug one step later instead of killing it. The
# stub returns count=0 with exit 0; provisioning must still FAIL.
reset_marks
PROV_OUT="$(PATH="${STUB_BIN}:${PATH}" LC_ALL=C DT_CLUSTER_NAME=devloop-fixture \
  STUB_READBACK_COUNT=0 bash "$SETUP" --provision-org "e2e-0123456789abcdef" 2>&1)"; PROV_RC=$?
if [[ "$PROV_RC" -ne 0 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[provision-readback-zero-rows] a readback returning count=0 with exit 0 was accepted as success — the readback must assert on OUTPUT, since psql exits 0 on an empty result set")
fi
assert_absent "provision-readback-zero-no-success-line" "PROVISIONED_ORG" "$PROV_OUT"

# === (B3) REJECTION TABLE ====================================================================
# Merged @security/@test corpus. EVERY row asserts BOTH halves:
#   - a non-zero exit, and
#   - assert_no_marker on the psql stub.
# The no-marker half is load-bearing. An exit-code-only assertion passes even when the hostile
# value reached psql and the DATABASE rejected it — i.e. it would keep passing after the
# in-script validation was deleted, which is the one regression it exists to catch.
#
# The classes are not five spellings of one idea:
#   shell  — would matter if the value were ever interpolated into a shell command string;
#   psql   — psql's own metacharacters (`:var` is RAW TEXT SUBSTITUTION, not quoting; only
#            `:'var'` quotes, which is why the shipped SQL uses the quoted form throughout);
#   argv   — a LEADING-HYPHEN value, which a bare `-z "${2:-}"` argument check does
#            NOT catch. `--provision-org --yes` silently consumes the next flag as the
#            subdomain; the anchored regex is the only thing that rejects it. This is the row
#            that stops that hole being copied into a second mode;
#   format — the schema CHECK's own boundaries, including a 64-char all-lowercase value that
#            must be REJECTED rather than outsourced to VARCHAR(63) truncation (truncation
#            would provision an org under a DIFFERENT subdomain than the one exported to the
#            suites, and both suites would then fail at AC token acquisition);
#   unicode — Cyrillic `а` (U+0430) is not ASCII `a`.
reject_case() {  # $1=label  $2=value
  local label="$1" value="$2"
  reset_marks
  run_provision "$value"
  if [[ "$PROV_RC" -ne 0 ]]; then PASS=$((PASS+1)); else
    FAIL=$((FAIL+1))
    FAILURES+=("[reject-${label}-exit] setup.sh --provision-org ACCEPTED the rejected value ${value@Q} (exit 0)")
  fi
  assert_no_marker "reject-${label}-no-psql" "$MARK" 'ran.psql'
}

# shell class
reject_case "sql-injection"   "x'; DROP TABLE organizations;--"
reject_case "command-sub"     '$(id)'
reject_case "backticks"       '`id`'
reject_case "embedded-newline" 'e2e-abc
devtest'
# psql class
reject_case "single-quote"    "'"
reject_case "double-quote-pair" "''"
reject_case "psql-var-bare"   ':sub'
reject_case "psql-var-quoted" ":'other'"
reject_case "backslash"       '\'
# argv class
reject_case "leading-hyphen-flag"  "-x"
reject_case "leading-hyphen-known" "--yes"
# format class
reject_case "uppercase"       "UPPER"
reject_case "leading-hyphen"  "-leading"
reject_case "trailing-hyphen" "trailing-"
reject_case "empty"           ""
reject_case "64-chars"        "0123456789012345678901234567890123456789012345678901234567890123"
# unicode
reject_case "cyrillic-a"      "аbc"

# === (B4) STATIC: the locale pin is in the SCRIPT, not only in this harness ===================
# This harness pins LC_ALL=C for determinism, which structurally prevents it from proving that
# setup.sh pins its own. Asserted textually instead: `local LC_ALL=C` must immediately precede
# the `subdomain_re` assignment. Without it the anchored pattern LOOKS structural while
# `[a-z]` silently means "whatever this locale collates", and the Cyrillic row above would
# invert on a UTF-8 host.
locale_pin="$(grep -A1 -F 'local LC_ALL=C' "$SETUP" | grep -c "subdomain_re=" || true)"
if [[ "$locale_pin" -ge 1 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[provision-locale-pin] setup.sh's subdomain_re is no longer immediately preceded by 'local LC_ALL=C' — bracket ranges become collation-dependent and the subdomain validator stops meaning ASCII")
fi

# === (B5) DT_CLUSTER_NAME has NO fallback on this path ========================================
# The global default (${DT_CLUSTER_NAME:-dark-tower}) stays for host-side runs, but here a
# fallback is a hazard: on a workstation that also has a manual `dark-tower` cluster,
# `kind-dark-tower` RESOLVES, and the row would be written to the wrong database while the
# suites ran against the devloop one — a silent cross-cluster write surfacing later as an
# unexplained auth failure.
reset_marks
PROV_OUT="$(PATH="${STUB_BIN}:${PATH}" LC_ALL=C env -u DT_CLUSTER_NAME \
  bash "$SETUP" --provision-org "e2e-0123456789abcdef" 2>&1)"; PROV_RC=$?
if [[ "$PROV_RC" -ne 0 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[provision-requires-cluster-name] --provision-org ran without DT_CLUSTER_NAME set, so it fell back to the 'dark-tower' default and could write to the wrong cluster")
fi
assert_no_marker "provision-requires-cluster-name-no-psql" "$MARK" 'ran.psql'

# === (B6) --provision-org rejects an unknown trailing flag (the retired --skip-build) =========
reset_marks
PROV_OUT="$(PATH="${STUB_BIN}:${PATH}" LC_ALL=C DT_CLUSTER_NAME=devloop-fixture \
  bash "$SETUP" --provision-org "e2e-0123456789abcdef" --skip-build 2>&1)"; PROV_RC=$?
if [[ "$PROV_RC" -ne 0 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[provision-rejects-retired-flag] --provision-org was silently combined with the retired --skip-build instead of failing")
fi
assert_status "provision-rejects-retired-flag-unknown" "Unknown option '--skip-build'" "$PROV_OUT"
assert_no_marker "provision-rejects-retired-flag-no-psql" "$MARK" 'ran.psql'

# === (B7) CONTEXT MISMATCH: a kubeconfig without kind-${CLUSTER_NAME} must NOT write =========
# Found by @infrastructure at Gate 3 and mutation-confirmed here before writing the case:
# replacing provision_run_org's context check with `if false; then` left this file at 63/0.
# B1-B6 all pass through a kubeconfig that HAPPENS to contain the expected context, so the
# fail-closed branch — step (3), the whole point of which is that a wrong-cluster write reads
# as "wrong cluster" rather than as a provisioning bug — had zero coverage. The stub was already
# parameterised (`${STUB_CONTEXTS:-kind-devloop-fixture}`); nothing ever overrode it, which is
# the quieter half of the same vacuity class: a seam built for a case that was never written.
#
# WHY IT MATTERS beyond the branch: without this check a cross-cluster write SUCCEEDS. The org
# lands in whatever database the ambient context points at, Phase 1h reports PROVISIONED_ORG,
# and both Phase-2 suites then fail at AC token acquisition against a cluster that never got the
# row — a provisioning fault surfacing as a suite failure two phases later, which is precisely
# the lane confusion R-7 exists to remove.
#
# `run_provision` cannot drive this (it hardcodes DT_CLUSTER_NAME=devloop-fixture, matching the
# stub's default context), so the invocation is spelled out.
reset_marks
PROV_OUT="$(PATH="${STUB_BIN}:${PATH}" LC_ALL=C DT_CLUSTER_NAME=devloop-fixture \
  STUB_CONTEXTS=kind-some-other-cluster \
  bash "$SETUP" --provision-org "e2e-0123456789abcdef" 2>&1)"; PROV_RC=$?
if [[ "$PROV_RC" -ne 0 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[provision-context-mismatch] --provision-org wrote to a kubeconfig that does NOT hold kind-devloop-fixture — a silent cross-cluster write; the suites would then fail at AC token acquisition against a cluster that never received the row")
fi
# The no-marker half is the load-bearing one: an exit-code-only assertion also passes when the
# INSERT reached psql and something downstream happened to fail.
assert_no_marker "provision-context-mismatch-no-psql" "$MARK" 'ran.psql'
# The diagnostic must name the context that was SOUGHT and the ones that were AVAILABLE, or the
# operator cannot tell "wrong cluster" from "provisioning bug" — which is this branch's entire
# reason to exist.
assert_status "provision-context-mismatch-names-expected"  "kind-devloop-fixture"    "$PROV_OUT"
assert_status "provision-context-mismatch-names-available" "kind-some-other-cluster" "$PROV_OUT"
# And it must NOT report success.
assert_absent "provision-context-mismatch-no-success-line" "PROVISIONED_ORG" "$PROV_OUT"

# =============================================================================================
# === (C) #1 name-length — CLUSTER_NAME cap 49 (lib/common.sh + teardown.sh), slug cap 41 (devloop.sh)
# =============================================================================================
# The cap is DERIVED from the 63-char DNS-label limit (see lib/common.sh's validate_cluster_name).
# A literal `49` at a slug site is the specific bug that passes review while leaving the hole
# open, so these boundary cases pin 49/50 (cluster) and 41/42 (slug). Reject cases assert the
# create/delete verb did NOT run (marker), not exit-code alone — a broken fixture also exits
# non-zero.
TEARDOWN="${REPO_ROOT}/infra/kind/scripts/teardown.sh"
DEVLOOP="${REPO_ROOT}/infra/devloop/devloop.sh"
NAME50="$(printf 'a%.0s' {1..50})"
NAME49="$(printf 'a%.0s' {1..49})"
SLUG42="$(printf 'a%.0s' {1..42})"
SLUG41="$(printf 'a%.0s' {1..41})"

# --- lib/common.sh (definitions only): source + call validate_cluster_name directly. The
#     function has NO cluster calls, so a reject cannot create anything — "before creation" is
#     structural. provision.sh reaches it through dt_init_cluster_env, pinned below.
SETUP_VALIDATE='validate_cluster_name "${ARGS[0]}"'

c_rej_out="$(src_run "$LIB_COMMON" "$SETUP_VALIDATE" "$NAME50" 2>&1)"; c_rej_rc=$?
assert_rc     "namelen-setup-reject-exit1"  1 "$c_rej_rc"
assert_status "namelen-setup-reject-token"  "CLUSTER_NAME_TOO_LONG SUBJECT=cluster-name NAME=${NAME50} LEN=50 MAX=49" "$c_rej_out"

c_acc_out="$(src_run "$LIB_COMMON" "$SETUP_VALIDATE" "$NAME49" 2>&1)"; c_acc_rc=$?
assert_rc     "namelen-setup-accept-exit0"    0 "$c_acc_rc"
assert_absent "namelen-setup-accept-no-token" "CLUSTER_NAME_TOO_LONG" "$c_acc_out"   # not rejecting on some other axis
# The entry points really apply it: provision.sh with a 50-char DT_CLUSTER_NAME is rejected
# before it creates anything.
prov_long="$(DT_CLUSTER_NAME="$NAME50" run_main "$PROVISION" --check 2>&1)"
assert_status "namelen-provision-entry-rejects" "CLUSTER_NAME_TOO_LONG SUBJECT=cluster-name NAME=${NAME50}" "$prov_long"
# Sourcing the lib runs nothing (teardown.sh relies on it: its validation deliberately differs).
# NOT src_run, deliberately: this case asserts on what SOURCING itself prints, which src_run
# discards by design.
lib_src_out="$(DT_CLUSTER_NAME="$NAME50" bash -c 'source "$1"; echo sourced-ok' _ "$LIB_COMMON" 2>&1)"
assert_status "lib-common-is-definitions-only" "sourced-ok" "$lib_src_out"
assert_absent "lib-common-sourcing-validates-nothing" "CLUSTER_NAME_TOO_LONG" "$lib_src_out"

# --- teardown.sh DELIBERATELY has NO length cap (inverse precondition, @paired-operations):
#     it must be able to DELETE a pre-existing orphan cluster whose name is >49 chars. So a
#     50-char name must NOT be rejected — it must REACH `kind delete`. (Charset is still
#     enforced; the charset-in-sync check below covers that.) Run the REAL script (no
#     source-guard); the `get clusters` stub reports the orphan so teardown proceeds to delete.
cat > "${STUB_BIN}/kind" <<EOF
#!/usr/bin/env bash
case "\$1 \$2" in
  "get clusters")   [[ -z "\${STUB_KIND_LIST_FAIL:-}" ]] || exit 1
                    echo "\${DT_CLUSTER_NAME}" ;;   # report the orphan cluster exists
  "delete cluster") touch "${MARK}/ran.kind_delete" ;;
  *)                : ;;
esac
exit 0
EOF
chmod +x "${STUB_BIN}/kind"
reset_marks
td_out="$(PATH="${STUB_BIN}:${PATH}" DT_CLUSTER_NAME="$NAME50" bash "$TEARDOWN" 2>&1)"; td_rc=$?
# Positive control (@dry-reviewer): a 50-char name is ACCEPTED (exit 0), emits NO token, and
# REACHES `kind delete` (the marker — exit-code-only would pass if teardown returned 0 for an
# unrelated reason). This assertion IS the ruling: teardown must not strand a long-named orphan.
assert_rc     "namelen-teardown-accepts-long-exit0"          0 "$td_rc"
assert_absent "namelen-teardown-accepts-long-no-token"       "CLUSTER_NAME_TOO_LONG" "$td_out"
assert_marker "namelen-teardown-accepts-long-reaches-delete" "$MARK" "ran.kind_delete"
# teardown STILL enforces charset (the injection control): a malformed name is rejected before
# any delete, so the length-cap divergence didn't drop the format check.
reset_marks
tdbad_out="$(PATH="${STUB_BIN}:${PATH}" DT_CLUSTER_NAME='Bad_Name' bash "$TEARDOWN" 2>&1)"; tdbad_rc=$?
assert_rc        "namelen-teardown-charset-reject-exit1"        1 "$tdbad_rc"
assert_status    "namelen-teardown-charset-reject-msg"          "Invalid cluster name" "$tdbad_out"
assert_no_marker "namelen-teardown-charset-reject-before-delete" "$MARK" "ran.kind_delete"
# teardown uses lib/common.sh:cluster_exists: `kind get clusters` FAILING is not "absent" — it
# fails loudly instead of reporting a teardown that deleted nothing.
reset_marks
tdlist_out="$(PATH="${STUB_BIN}:${PATH}" DT_CLUSTER_NAME=pcluster STUB_KIND_LIST_FAIL=1 bash "$TEARDOWN" 2>&1)"; tdlist_rc=$?
assert_rc        "teardown-kind-list-fail-rc"        1 "$tdlist_rc"
assert_status    "teardown-kind-list-fail-says-so"   "'kind get clusters' failed" "$tdlist_out"
assert_absent    "teardown-kind-list-fail-not-absent" "does not exist" "$tdlist_out"
assert_no_marker "teardown-kind-list-fail-no-delete" "$MARK" "ran.kind_delete"

# --- CHARSET regex in sync (@dry-reviewer): pin the CANONICAL literal absolutely (not just
#     compare the two files — a change applied to BOTH would pass a mutual compare). The charset
#     rule is the one thing lib/common.sh + teardown.sh must still agree on after the length-cap
#     divergence; a teardown charset STRICTER than provision's would strand a cluster it could
#     create. `grep -c -F` the exact `=~`-anchored condition in EACH; require >= 1 in BOTH (zero
#     is drift — renamed fn / edited literal / deleted file — never a pass). NOTE a THIRD charset
#     site exists at infra/devloop/devloop.sh (TASK_SLUG) — deliberately NOT pinned here: it
#     validates the SLUG (different subject), and drift there surfaces loudly at setup.
# Needle is the `=~`-anchored PATTERN only (not the `[[ ! "${name}" … ]]` wrapper), so a
# reindent or a local-variable rename can't falsely red this (@dry-reviewer).
readonly CHARSET_NEEDLE='=~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?$'
setup_n="$(grep -c -F -- "$CHARSET_NEEDLE" "$LIB_COMMON" || true)"
teardown_n="$(grep -c -F -- "$CHARSET_NEEDLE" "$TEARDOWN" || true)"
if (( setup_n >= 1 && teardown_n >= 1 )); then
  PASS=$((PASS + 1))
else
  FAIL=$((FAIL + 1))
  FAILURES+=("[charset-validators-in-sync] lib/common.sh(${setup_n})/teardown.sh(${teardown_n}) must EACH contain the canonical charset check — they must share the CHARSET rule (their LENGTH caps deliberately differ: teardown has none, by design; see its header)")
fi

# --- Guard the single-control-plane-node ASSUMPTION the 49/41 caps derive from (@test).
#     The caps subtract len("-control-plane")=14; a SECOND control-plane node makes KIND emit
#     `-control-plane2` (suffix 15) → real cap 48/40, but every pinned cap test above stays
#     green (they pin the caps, not the config). CLAUDE.md SSoT: two places encode one fact →
#     guard the drift. Match the node-list ENTRY precisely (anchored `-  role: control-plane`),
#     NOT a bare `grep 'role: control-plane'` — the back-reference NOTE comment contains that
#     string, so a naive count returns 2 and the guard would be vacuous. Require EXACTLY 1 in
#     BOTH configs; 0 (extractor drifted / node renamed) is a FAILURE, never "fine".
CP_NEEDLE='^[[:space:]]*-[[:space:]]+role:[[:space:]]*control-plane'
KIND_STATIC="${REPO_ROOT}/infra/kind/kind-config.yaml"
KIND_TMPL="${REPO_ROOT}/infra/kind/kind-config.yaml.tmpl"
cp_static="$(grep -cE "$CP_NEEDLE" "$KIND_STATIC" || true)"
cp_tmpl="$(grep -cE "$CP_NEEDLE" "$KIND_TMPL" || true)"
if [[ "$cp_static" == "1" && "$cp_tmpl" == "1" ]]; then
  PASS=$((PASS + 1))
else
  FAIL=$((FAIL + 1))
  FAILURES+=("[single-control-plane-node] kind-config.yaml(${cp_static})/kind-config.yaml.tmpl(${cp_tmpl}) must EACH declare EXACTLY ONE control-plane node — the 49/41 name-length caps assume it (a 2nd shifts the real cap to 48/40; the pinned cap tests would stay green). Adjust the caps at all four sites if this changes.")
fi

# --- [single-node-cluster] The MH slot lock is a pod anti-affinity PER NODE, while a slot's
#     NodePort Service selects the slot's pod on ANY node (infra/kind/scripts/mh.sh,
#     MH_SLOT_LOCK_TOPOLOGY_KEY). One node makes the two the same thing; a worker node would let
#     two pods of one slot run and share its address. Exactly one node entry, in BOTH configs.
NODE_NEEDLE='^[[:space:]]*-[[:space:]]+role:'
nodes_static="$(grep -cE "$NODE_NEEDLE" "$KIND_STATIC" || true)"
nodes_tmpl="$(grep -cE "$NODE_NEEDLE" "$KIND_TMPL" || true)"
if [[ "$nodes_static" == "1" && "$nodes_tmpl" == "1" ]]; then
  PASS=$((PASS + 1))
else
  FAIL=$((FAIL + 1))
  FAILURES+=("[single-node-cluster] kind-config.yaml(${nodes_static})/kind-config.yaml.tmpl(${nodes_tmpl}) must EACH declare EXACTLY ONE node — the MH slot lock (pod anti-affinity per node, mh.sh MH_SLOT_LOCK_TOPOLOGY_KEY) only keeps one MH per slot address on a single-node cluster. Give the lock a cluster-wide topology before adding a node.")
fi

# --- [kind-netpol-podsubnet-sync] The Kind overlay admits host clients to AC/GC through their
#     NodePorts with ONE rule: ipBlock 0.0.0.0/0 EXCEPT the cluster's podSubnet (the overlay's
#     network-policy-nodeport-patch.yaml explains why that is the narrowest rule that works).
#     The except CIDR is what keeps every pod — above all another namespace's
#     (40_resilience) — DENIED, so it restates a fact the kind config owns. CLAUDE.md SSoT:
#     guard the drift. Checked on the RENDERED overlay (a patch that stops applying, or targets
#     the wrong policy, fails here too, not only a wrong CIDR), and non-vacuously: exactly one
#     podSubnet per config, exactly one ipBlock per rendered policy, exactly one except entry.
#     The bases must carry NO ipBlock and NO `from: []` (admit-all: the latent bug this replaced;
#     production admits the ingress gateway instead). kubectl is required, never skipped.
podsubnet_of() { sed -nE 's/^[[:space:]]*podSubnet:[[:space:]]*"?([^"#[:space:]]+)"?.*$/\1/p' "$1"; }
ps_static="$(podsubnet_of "$KIND_STATIC")"
ps_tmpl="$(podsubnet_of "$KIND_TMPL")"
netpol_fail=()
if [[ -z "$ps_static" || "$ps_static" == *$'\n'* || "$ps_static" != "$ps_tmpl" ]]; then
  netpol_fail+=("kind-config.yaml podSubnet '${ps_static}' and kind-config.yaml.tmpl podSubnet '${ps_tmpl}' must each be exactly one value, and equal")
elif ! command -v kubectl >/dev/null 2>&1; then
  netpol_fail+=("kubectl is not on PATH, so the Kind overlay's NetworkPolicies cannot be rendered (never skipped: install kubectl)")
else
  for svc in ac-service gc-service; do
    base_np="${REPO_ROOT}/infra/services/${svc}/network-policy.yaml"
    # Comment lines are dropped first: the base explains, in prose, why it carries neither.
    if grep -vE '^[[:space:]]*#' "$base_np" | grep -qE 'ipBlock|from:[[:space:]]*\[\]'; then
      netpol_fail+=("${base_np#"${REPO_ROOT}"/} carries an ipBlock or \`from: []\`; the base (production) admits external clients only via the ingress gateway, the Kind NodePort rule belongs in the overlay")
    fi
    if ! rendered="$(kubectl kustomize "${REPO_ROOT}/infra/kubernetes/overlays/kind/services/${svc}" 2>&1)"; then
      netpol_fail+=("kubectl kustomize overlays/kind/services/${svc} failed: ${rendered}")
      continue
    fi
    # The NetworkPolicy document named ${svc}, alone.
    np="$(awk -v want="$svc" '
      function flush() { if (k == "NetworkPolicy" && n == want) printf "%s", buf; buf = ""; k = ""; n = ""; m = 0 }
      /^---/ { flush(); next }
      { buf = buf $0 "\n" }
      /^kind: / { k = $2 }
      /^metadata:/ { m = 1; next }
      /^[^ ]/ { m = 0 }
      m && /^  name: / { n = $2 }
      END { flush() }' <<<"$rendered")"
    n_ipblock="$(grep -c 'ipBlock:' <<<"$np" || true)"
    cidr="$(sed -nE 's/^[[:space:]]*cidr:[[:space:]]*([^[:space:]]+).*$/\1/p' <<<"$np")"
    excepts="$(awk '/^[[:space:]]*except:/ { f = 1; next } f && /^[[:space:]]*- / { sub(/^[[:space:]]*- /, ""); print; next } { f = 0 }' <<<"$np")"
    # AC carries a second rule of the SAME shape: egress to the API server
    # (network-policy-apiserver-patch.yaml, ADR-0041 §3 TokenReview).
    want_ipblocks=1; [[ "$svc" != "ac-service" ]] || want_ipblocks=2
    cidrs="$(sort -u <<<"$cidr")"; excepts="$(sort -u <<<"$excepts")"
    if [[ "$n_ipblock" != "$want_ipblocks" || "$cidrs" != "0.0.0.0/0" || "$excepts" != "$ps_static" ]]; then
      netpol_fail+=("rendered ${svc} NetworkPolicy (Kind overlay) must carry exactly ${want_ipblocks} ipBlock(s), each {cidr: 0.0.0.0/0, except: [${ps_static}]} (the kind podSubnet); got ipBlocks=${n_ipblock} cidr='${cidrs//$'\n'/,}' except='${excepts//$'\n'/,}'")
    fi
  done
fi
if (( ${#netpol_fail[@]} == 0 )); then
  PASS=$((PASS + 1))
else
  FAIL=$((FAIL + 1))
  for __m in "${netpol_fail[@]}"; do FAILURES+=("[kind-netpol-podsubnet-sync] ${__m}"); done
fi
unset netpol_fail ps_static ps_tmpl svc base_np rendered np n_ipblock cidr cidrs excepts want_ipblocks __m

# --- devloop.sh launch-time slug cap 41. Reject exits BEFORE any container/cluster creation:
#     run in a NON-git temp dir ($WORK) so a passing slug can't proceed to real work, and prove
#     the podman stub never ran on the reject.
cat > "${STUB_BIN}/podman" <<EOF
#!/usr/bin/env bash
touch "${MARK}/ran.podman"
exit 0
EOF
chmod +x "${STUB_BIN}/podman"
reset_marks
dl_rej_out="$(cd "$WORK" && PATH="${STUB_BIN}:${PATH}" bash "$DEVLOOP" "$SLUG42" 2>&1)"; dl_rej_rc=$?
assert_rc        "namelen-devloop-reject-exit1"           1 "$dl_rej_rc"
assert_status    "namelen-devloop-reject-token"           "CLUSTER_NAME_TOO_LONG SUBJECT=slug NAME=${SLUG42} LEN=42 MAX=41" "$dl_rej_out"
assert_no_marker "namelen-devloop-reject-before-creation" "$MARK" "ran.podman"

# accept: a 41-char slug passes the length gate (it then fails later at the git step in the
# non-repo dir — WITHOUT the token, which is the boundary proof).
reset_marks
dl_acc_out="$(cd "$WORK" && PATH="${STUB_BIN}:${PATH}" bash "$DEVLOOP" "$SLUG41" 2>&1)"
assert_absent "namelen-devloop-accept-no-token" "CLUSTER_NAME_TOO_LONG" "$dl_acc_out"

# --- devloop.sh dev-container memory cap: a bad DEVLOOP_CONTAINER_MEMORY exits BEFORE any
#     container creation (same non-git $WORK + podman marker as the slug cap above).
reset_marks
dl_mem_rej_out="$(cd "$WORK" && DEVLOOP_CONTAINER_MEMORY=lots PATH="${STUB_BIN}:${PATH}" bash "$DEVLOOP" "$SLUG41" 2>&1)"; dl_mem_rej_rc=$?
assert_rc        "devloop-memory-reject-exit1"           1 "$dl_mem_rej_rc"
assert_status    "devloop-memory-reject-message"         "ERROR: DEVLOOP_CONTAINER_MEMORY='lots' is not a podman size" "$dl_mem_rej_out"
assert_no_marker "devloop-memory-reject-before-creation" "$MARK" "ran.podman"

# accept: an explicit size, and the default derived from the real /proc/meminfo, both pass the
# check (each then fails later at the git step — WITHOUT the error, which is the boundary proof).
reset_marks
dl_mem_acc_out="$(cd "$WORK" && DEVLOOP_CONTAINER_MEMORY=10g PATH="${STUB_BIN}:${PATH}" bash "$DEVLOOP" "$SLUG41" 2>&1)"
assert_absent "devloop-memory-accept-override" "DEVLOOP_CONTAINER_MEMORY" "$dl_mem_acc_out"
reset_marks
dl_mem_def_out="$(cd "$WORK" && env -u DEVLOOP_CONTAINER_MEMORY PATH="${STUB_BIN}:${PATH}" bash "$DEVLOOP" "$SLUG41" 2>&1)"
assert_absent "devloop-memory-accept-derived-default" "DEVLOOP_CONTAINER_MEMORY" "$dl_mem_def_out"

# The cap is only a cap if swap is capped to the SAME value: --memory alone lets the container
# swap (podman's default memory-swap is 2x memory), which is the freeze this exists to stop.
dl_mem_flags="$(grep -cE -- '--memory(-swap)? "\$DEVLOOP_CONTAINER_MEMORY"' "$DEVLOOP")"
assert_rc "devloop-memory-and-swap-same-cap" 0 "$([[ "$(grep -c -- '--memory "$DEVLOOP_CONTAINER_MEMORY"' "$DEVLOOP")" -eq 1 && "$(grep -c -- '--memory-swap "$DEVLOOP_CONTAINER_MEMORY"' "$DEVLOOP")" -eq 1 ]] && echo 0 || echo "1 (memory/memory-swap flag lines=${dl_mem_flags}, want one of each)")"

# --- devloop.sh detect_orphan_clusters: a FAILED listing is "unknown", never "no orphans" ------
# devloop.sh has no source guard (sourcing it runs the launcher), so the REAL function body is
# extracted from the file and run against PATH stubs — never a re-typed copy.
ORPHAN_FN="$(sed -n '/^detect_orphan_clusters() {/,/^}/p' "$DEVLOOP")"
assert_rc "orphan-scan-fn-extracted" 0 "$([[ "$ORPHAN_FN" == 'detect_orphan_clusters() {'* && "$ORPHAN_FN" == *$'\n}' && "$ORPHAN_FN" == *'kind get clusters'* ]] && echo 0 || echo 1)"
OS_BIN="${WORK}/orphanbin"; mkdir -p "$OS_BIN"
cat > "${OS_BIN}/kind" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_KIND_LIST_FAIL:-}" ]] || exit 1
printf 'devloop-zz-orphan-probe\nother-cluster\n'
STUB
printf '#!/usr/bin/env bash\nexit 0\n' > "${OS_BIN}/podman"   # no dev container is running
chmod +x "${OS_BIN}/kind" "${OS_BIN}/podman"
orphan_scan() {
  PATH="${OS_BIN}:${PATH}" bash -c 'eval "$1"; CLUSTER_PREFIX="devloop-"; is_helper_process_alive() { return 1; }; detect_orphan_clusters' _ "$ORPHAN_FN" 2>&1 </dev/null
}
os_out="$(STUB_KIND_LIST_FAIL=1 orphan_scan)"; os_rc=$?
assert_rc     "orphan-scan-list-fail-rc0-advisory"   0 "$os_rc"
assert_status "orphan-scan-list-fail-warns"          "'kind get clusters' failed; cannot scan for orphaned devloop clusters" "$os_out"
# Positive control: with a listing, the same function DOES report the prefixed orphan (so the
# warning above is the failure path, not a scan that never looks).
os_out="$(orphan_scan)"; os_rc=$?
assert_rc     "orphan-scan-listing-rc0"              0 "$os_rc"
assert_status "orphan-scan-listing-reports-orphan"   "Orphaned Kind cluster: devloop-zz-orphan-probe" "$os_out"
assert_absent "orphan-scan-listing-prefix-only"      "other-cluster" "$os_out"

# =============================================================================================
# === (P) provision.sh — the blueprint (ADR-0038 §1, step 3) ===================================
# =============================================================================================
# provision.sh runs against a COPY of the tree (so a case can edit a PROVISION_INPUT) with
# PATH-stubbed kind/kubectl/podman and a stubbed cert recipe. The "cluster" lives in $PSTATE:
# `clusters` (one name per line, what `kind get clusters` prints) and `rec.hash`/`rec.manifest`
# (the kube-system/devloop-blueprint record). Knobs (env):
#   STUB_KIND_VERSION      what `kind version` prints
#   STUB_KIND_LIST_FAIL=1  `kind get clusters` fails (cannot tell whether a cluster exists)
#   STUB_RECORD_READ_FAIL=1  `kubectl get configmap devloop-blueprint` fails (unreadable record)
#   STUB_FAIL_AT=create|calico|secret|record  that build stage fails
#   STUB_MUTATE_ON_CREATE=<rel>  `kind create` edits that tree file (a tree edit mid-build)
#   STUB_RENEWAL_RC        the recipe's --check-renewal exit (0 fresh, 10 due)
#   STUB_RENEW_WRITES=1    a normal recipe run rewrites mc-webtransport.crt (a renewal)
#   STUB_RUNTIME_INFO=fail|hang   `podman info` fails / hangs (the shared env classifier)
#   STUB_READYZ=fail|hang  `kubectl get --raw /readyz` fails / hangs
#   STUB_NODE_IMAGE        non-empty = the pinned node image is in the local store
#                          (`podman image inspect` succeeds); default: absent
#   STUB_NODE_RUN=fail|hang  the node-container probe (`podman run … kindest/node…`) fails / hangs
#   STUB_CALICO_BYTES      what the curl stub serves for the Calico manifest (the copy's pin is
#                          the sha256 of the default, "CALICO FIXTURE v1")
#
# SHAPE (why this group is not ~75 end-to-end runs). A case runs provision.sh END TO END only
# where the behaviour under test IS main's orchestration — step order, the decision -> action
# mapping, the EXIT trap's one-line invariant, mode dispatch, tty detection. Everything else
# calls the sourced functions directly (src_run via psrc), and a failure path runs under the
# PRODUCTION mechanism itself — `trap __provision_exit_trap EXIT; pstep <fn>` (ptrap) — so its
# STEP/REASON line comes from the real trap and the real shared classifier, never a copy.
# `pstep` is never run under if/||/&&/! there: set -e would be suspended and the trap would see
# rc 0. A cluster "with a recorded blueprint" is SEEDED by the real blueprint_decide +
# record_blueprint (seed_record), not by a whole provision.
PTREE="${WORK}/ptree"; PTEMPLATE="${WORK}/ptree.template"; PBIN="${WORK}/pbin"; PSTATE="${WORK}/pstate"
mkdir -p "$PBIN"
# The pristine tree copy is built ONCE; each case resets it with one `cp -a`.
mkdir -p "$PTEMPLATE/infra/kind/scripts/lib" "$PTEMPLATE/scripts" \
  "$PTEMPLATE/infra/services/postgres" "$PTEMPLATE/infra/docker/certs"
cp "${REPO_ROOT}/infra/kind/scripts/provision.sh" "${REPO_ROOT}/infra/kind/scripts/deploy.sh" "$PTEMPLATE/infra/kind/scripts/"
cp "${REPO_ROOT}/infra/kind/scripts/lib/common.sh" "$PTEMPLATE/infra/kind/scripts/lib/"
# The real kind config WITHOUT its `hostPort` lines: those fixed ports (8443, 9090, ...) are
# held on any host running its dev cluster, and check_host_ports would then fail every
# end-to-end case with port-held. The port-held cases below write their own config.
sed '/^[[:space:]]*hostPort:/d' "${REPO_ROOT}/infra/kind/kind-config.yaml" > "$PTEMPLATE/infra/kind/kind-config.yaml"
cp "${REPO_ROOT}/infra/services/postgres/secret.yaml" "$PTEMPLATE/infra/services/postgres/"
mkdir -p "$PTEMPLATE/infra/kind/platform"
cp "${REPO_ROOT}/infra/kind/platform/trust-manager.yaml" "${REPO_ROOT}/infra/kind/platform/internal-ca.yaml" "$PTEMPLATE/infra/kind/platform/"
printf 'MC PUBLIC CERT v1\n' > "$PTEMPLATE/infra/docker/certs/mc-webtransport.crt"
printf 'MH PUBLIC CERT v1\n' > "$PTEMPLATE/infra/docker/certs/mh-webtransport.crt"
printf 'NOT-HASHED KEY\n' | tee "$PTEMPLATE/infra/docker/certs/mc-webtransport.key" > "$PTEMPLATE/infra/docker/certs/mh-webtransport.key"
cat > "$PTEMPLATE/scripts/generate-dev-certs.sh" <<EOF
#!/usr/bin/env bash
if [[ "\${1:-}" == "--check-renewal" ]]; then : > "${MARK}/ran.renewal-check"; exit "\${STUB_RENEWAL_RC:-0}"; fi
: > "${MARK}/ran.recipe"
[[ -z "\${STUB_RENEW_WRITES:-}" ]] || printf 'MC PUBLIC CERT v2\n' > "$PTREE/infra/docker/certs/mc-webtransport.crt"
exit 0
EOF
chmod +x "$PTEMPLATE/scripts/generate-dev-certs.sh" "$PTEMPLATE/infra/kind/scripts/"*.sh
# The copy pins the fixture manifest's sha256 (the real pin names the real artifact).
sed -i -E -e "s/^CALICO_MANIFEST_SHA256=\"[0-9a-f]+\"/CALICO_MANIFEST_SHA256=\"$(printf 'CALICO FIXTURE v1\n' | sha256sum | cut -d' ' -f1)\"/" \
  -e "s/^CERT_MANAGER_MANIFEST_SHA256=\"[0-9a-f]+\"/CERT_MANAGER_MANIFEST_SHA256=\"$(printf 'CERT-MANAGER FIXTURE v1\n' | sha256sum | cut -d' ' -f1)\"/" \
  "$PTEMPLATE/infra/kind/scripts/provision.sh"
make_ptree() { rm -rf "$PTREE" "$PSTATE"; cp -a "$PTEMPLATE" "$PTREE"; mkdir -p "$PSTATE"; }
PROV_COPY="${PTREE}/infra/kind/scripts/provision.sh"

cat > "${PBIN}/kind" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/kind.calls"
case "\$1 \${2:-}" in
  "version "*) printf '%s\n' "\${STUB_KIND_VERSION:-kind v0.33.0 go1.22 linux/amd64}" ;;
  "get clusters")
    [[ -z "\${STUB_KIND_LIST_FAIL:-}" ]] || { echo "kind stub: cannot list" >&2; exit 1; }
    cat "${PSTATE}/clusters" 2>/dev/null || true ;;
  "create cluster")
    [[ "\${STUB_FAIL_AT:-}" != create ]] || { echo "kind stub: create failed" >&2; exit 1; }
    for a in "\$@"; do [[ "\$a" == --name=* ]] && printf '%s\n' "\${a#--name=}" >> "${PSTATE}/clusters"; done
    : > "${MARK}/ran.kind_create"
    [[ -z "\${STUB_MUTATE_ON_CREATE:-}" ]] || printf '# edited mid-build\n' >> "${PTREE}/\${STUB_MUTATE_ON_CREATE}" ;;
  "delete cluster")
    printf '%s\n' "\$*" >> "${MARK}/kind_delete.calls"; : > "${MARK}/ran.kind_delete"
    rm -f "${PSTATE}/clusters" "${PSTATE}/rec.hash" "${PSTATE}/rec.manifest" ;;
  "export kubeconfig") : > "${MARK}/ran.kind_export" ;;
  *) echo "kind stub (P): unmodelled '\$*'" >&2; exit 3 ;;
esac
EOF
cat > "${PBIN}/kubectl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/kubectl.calls"
: > "${MARK}/ran.kubectl"
args=("\$@")
if [[ "\${args[0]:-}" == "--context" ]]; then args=("\${args[@]:2}"); fi
case "\${args[0]} \${args[1]:-}" in
  "get --raw")
    : > "${MARK}/ran.readyz"
    case "\${STUB_READYZ:-}" in
      fail) exit 1 ;;
      hang) sleep 30; exit 0 ;;
    esac
    echo ok; exit 0 ;;
  "get configmap")
    [[ -z "\${STUB_RECORD_READ_FAIL:-}" ]] || { echo "kubectl stub: the server is unreachable" >&2; exit 1; }
    case "\${args[*]}" in
      *'{.data.hash}'*) cat "${PSTATE}/rec.hash" 2>/dev/null || true ;;
      *'{.data.manifest}'*) cat "${PSTATE}/rec.manifest" 2>/dev/null || true ;;
    esac
    exit 0 ;;
  "create configmap")
    [[ "\${STUB_FAIL_AT:-}" != record ]] || { echo "kubectl stub: record failed" >&2; exit 1; }
    for a in "\${args[@]}"; do
      case "\$a" in
        --from-literal=hash=*) printf '%s' "\${a#--from-literal=hash=}" > "${PSTATE}/rec.hash" ;;
        --from-file=manifest=*) cat "\${a#--from-file=manifest=}" > "${PSTATE}/rec.manifest" ;;
      esac
    done
    : > "${MARK}/ran.record"; exit 0 ;;
  "create -f")
    [[ "\${STUB_FAIL_AT:-}" != calico ]] || { echo "kubectl stub: calico failed" >&2; exit 1; }
    # Which pinned manifest this is, by its fixture bytes (the curl stub's).
    case "\$(cat "\${args[2]}" 2>/dev/null)" in
      CERT-MANAGER*)
        [[ "\${STUB_FAIL_AT:-}" != cert-manager ]] || { echo "kubectl stub: cert-manager failed" >&2; exit 1; }
        cp "\${args[2]}" "${MARK}/applied.cert-manager"; : > "${MARK}/ran.cert-manager-create" ;;
      *) cp "\${args[2]}" "${MARK}/applied.calico" 2>/dev/null; : > "${MARK}/ran.calico-create" ;;
    esac
    exit 0 ;;
  "get secret")
    # The bootstrap admin Secret's get-before-create (-o name): present only when a case says so.
    [[ -z "\${STUB_BOOTSTRAP_ADMIN_EXISTS:-}" ]] || echo "secret/ac-bootstrap-admin"
    exit 0 ;;
  "create secret")
    [[ "\${STUB_FAIL_AT:-}" != secret ]] || { echo "kubectl stub: secret failed" >&2; exit 1; }
    printf '%s\n' "\${args[*]}" >> "${MARK}/secrets.calls"
    # A value handed over on stdin (--from-file=KEY=/dev/stdin) is recorded apart from argv.
    case "\${args[*]}" in *=/dev/stdin*) cat > "${MARK}/secret.stdin" ;; esac
    echo "apiVersion: v1"; exit 0 ;;
  "create namespace") echo "apiVersion: v1"; exit 0 ;;
  "apply -f")
    # A platform manifest applied from a file (never stdin) is recorded by name.
    case "\${args[2]:-}" in
      -) cat >/dev/null 2>&1 || true ;;
      *) [[ "\${STUB_FAIL_AT:-}" != "apply:\$(basename "\${args[2]}")" ]] || { printf '%s\n' attempt >> "${MARK}/apply.refused"; echo "kubectl stub: the manifest is invalid" >&2; exit 1; }
         printf '%s\n' "\$(basename "\${args[2]}")" >> "${MARK}/platform.applied" ;;
    esac
    exit 0 ;;
  "wait --for=condition=Ready"|"wait --for=condition=Available") exit 0 ;;
  "get pods") echo "calico-node-x 1/1 Running"; exit 0 ;;
esac
echo "kubectl stub (P): unmodelled invocation: \$*" >&2
exit 91
EOF
cat > "${PBIN}/curl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/curl.calls"
out=""; prev=""
for a in "\$@"; do [[ "\$prev" == "-o" ]] && out="\$a"; prev="\$a"; done
[[ -n "\$out" ]] || { echo "curl stub: no -o" >&2; exit 3; }
case "\$*" in
  *cert-manager*) printf '%s\n' "\${STUB_CERT_MANAGER_BYTES:-CERT-MANAGER FIXTURE v1}" > "\$out" ;;
  *) printf '%s\n' "\${STUB_CALICO_BYTES:-CALICO FIXTURE v1}" > "\$out" ;;
esac
EOF
cat > "${PBIN}/podman" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/podman.calls"
if [[ "\$1" == info ]]; then
  : > "${MARK}/ran.runtime-info"
  case "\${STUB_RUNTIME_INFO:-}" in
    fail) exit 1 ;;
    hang) sleep 30; exit 0 ;;
  esac
fi
if [[ "\$1 \${2:-}" == "image inspect" ]]; then
  [[ -n "\${STUB_NODE_IMAGE:-}" && "\${3:-}" == "\${STUB_NODE_IMAGE}" ]] || exit 125
fi
if [[ "\$1" == run ]]; then
  : > "${MARK}/ran.node-probe"
  case "\${STUB_NODE_RUN:-}" in
    fail) exit 126 ;;
    hang) sleep 30; exit 0 ;;
  esac
fi
exit 0
EOF
chmod +x "${PBIN}"/*

RWORK_P="${WORK}/prender"; mkdir -p "$RWORK_P"
# penv <cmd...>: THE (P) environment (one home for prov, psrc and the hand-run cases): <cmd>
# in a subshell with the P stubs first on PATH, TMPDIR in the render work dir, and
# DT_CLUSTER_NAME=`pcluster` (P_CLUSTER overrides; P_NO_CLUSTER_NAME=1 unsets it). Stub knobs
# are temporary assignments. The caller owns stdin.
penv() {
  ( export PATH="${PBIN}:${PATH}" TMPDIR="$RWORK_P"
    if [[ -n "${P_NO_CLUSTER_NAME:-}" ]]; then unset DT_CLUSTER_NAME; else export DT_CLUSTER_NAME="${P_CLUSTER-pcluster}"; fi
    "$@" )
}
# prov [args...]: run the copy's provision.sh END TO END, stdin /dev/null (AUTO_YES=true, as
# main sees it non-interactively). Sets P_RC / P_OUT.
prov() { P_OUT="$(penv run_main "$PROV_COPY" "$@" 2>&1 </dev/null)"; P_RC=$?; }
# psrc '<snippet>' [args...]: src_run over the copy's provision.sh, in penv, stdin /dev/null.
# Output passes through; the caller captures it.
psrc() { penv src_run "$PROV_COPY" "$@" </dev/null; }
# psrc_rt '<snippet>' [args...]: psrc with the container runtime detected first (what main does
# before anything renders: blueprint_render needs KIND_EXPERIMENTAL_PROVIDER).
psrc_rt() { local snip="$1"; shift; psrc "detect_container_runtime >/dev/null; ${snip}" "$@"; }
# ptrap <fn> [args...]: run ONE provision step the way main does — the real EXIT trap, then
# `pstep <fn>` under the sourced script's set -e. P_CREATED=true models "this run created the
# cluster" (the trap then probes the apiserver). Sets P_RC / P_OUT.
ptrap() {
  P_OUT="$(psrc_rt 'trap __provision_exit_trap EXIT; PROVISION_CLUSTER_CREATED="${P_CREATED:-false}"; pstep "${ARGS[@]}"' "$@" 2>&1)"; P_RC=$?
}
# decide: the real blueprint_decide against the stubbed cluster. Sets P_RC / P_OUT, whose last
# line is `DECIDE REASON=<r> CHANGED=<c> RECORDED=<hash|none>`.
decide() {
  P_OUT="$(psrc_rt 'blueprint_decide; echo "DECIDE REASON=${BP_REASON} CHANGED=${BP_CHANGED} RECORDED=${BP_RECORDED:-none}"' 2>&1)"; P_RC=$?
}
decide_line() { grep -m1 '^DECIDE ' <<< "$P_OUT"; }
# seed_record: a cluster named P_CLUSTER (default pcluster) with the CURRENT tree's blueprint
# recorded, by the real blueprint_decide + record_blueprint; marks reset afterwards.
seed_record() {
  printf '%s\n' "${P_CLUSTER-pcluster}" > "$PSTATE/clusters"
  psrc_rt 'blueprint_decide; record_blueprint' >/dev/null 2>&1
  local rc=$?
  if [[ $rc -ne 0 || ! -s "$PSTATE/rec.hash" ]]; then
    FAIL=$((FAIL + 1)); FAILURES+=("[prov-seed-record] seeding a recorded blueprint failed (rc ${rc}) — every case built on it is unproven")
  fi
  reset_marks
}
# The rendered blueprint of the copy (stdout only). Sets P_RC / P_RENDER.
prender() { P_RENDER="$(psrc_rt 'blueprint_render' 2>/dev/null)"; P_RC=$?; }
# One fingerprint of the whole provision state (the cluster record AND the tree copy).
pstate_sum() {
  (cd "$WORK" && find pstate ptree -type f -print0 | sort -z | xargs -0 sha256sum) | sha256sum | cut -d' ' -f1
}
bp_line() { grep -m1 '^BLUEPRINT ' <<< "$P_OUT"; }
one_failed_line() {  # $1 = label: exactly ONE PROVISION_FAILED line in P_OUT
  assert_rc "$1" 1 "$(grep -c '^PROVISION_FAILED' <<< "$P_OUT")"
}

make_ptree; reset_marks
PRISTINE_STATE="$(pstate_sum)"

# --- (P1) fresh: no cluster -> build, record LAST; the decision line is emitted ------------
prov --yes
assert_rc "prov-fresh-rc" 0 "$P_RC"
assert_status "prov-fresh-decision-line" "BLUEPRINT ACTION=rebuild REASON=missing RECORDED=none CURRENT=" "$P_OUT"
assert_marker "prov-fresh-created" "$MARK" "ran.kind_create"
assert_no_marker "prov-fresh-nothing-to-delete" "$MARK" "ran.kind_delete"
assert_marker "prov-fresh-recorded" "$MARK" "ran.record"
assert_marker "prov-fresh-materialized-certs" "$MARK" "ran.recipe"
assert_rc "prov-fresh-record-is-sha256" 0 "$([[ "$(cat "$PSTATE/rec.hash" 2>/dev/null)" =~ ^[0-9a-f]{64}$ ]] && echo 0 || echo 1)"
# The record is written AFTER every build stage: it is the last kubectl call.
assert_status "prov-fresh-record-is-last-write" "create configmap devloop-blueprint" "$(tail -n1 "${MARK}/kubectl.calls" 2>/dev/null)"
# The AC DATABASE_URL is DERIVED from the Postgres Secret (T1), never a second literal.
# Positive control first: the secret stage was reached at all (a vacuous-pass guard).
assert_rc "prov-fresh-secrets-created" 0 "$([[ -s "${MARK}/secrets.calls" ]] && echo 0 || echo 1)"
pg_pw="$(awk '/^  POSTGRES_PASSWORD:/{print $2}' "$PTREE/infra/services/postgres/secret.yaml")"
assert_status "prov-ac-db-url-derived" "DATABASE_URL=postgresql://darktower:${pg_pw}@postgres" "$(cat "${MARK}/secrets.calls" 2>/dev/null)"
# ADR-0041 §5: the URL asks for TLS with the server verified against the mounted CA bundle.
assert_status "prov-ac-db-url-verify-full" "?sslmode=verify-full&sslrootcert=/etc/internal-ca/ca-bundle.pem" "$(cat "${MARK}/secrets.calls" 2>/dev/null)"
assert_absent "prov-ac-db-url-no-literal-in-script" "dev_password_change_in_production" "$(grep -v '^[[:space:]]*#' "${REPO_ROOT}/infra/kind/scripts/provision.sh")"
# The AC bootstrap admin Secret: created on a fresh cluster, its own Secret, the random value
# handed to kubectl on STDIN (never argv), 64 hex characters, never printed.
assert_status "prov-bootstrap-admin-created" "create secret generic ac-bootstrap-admin --from-literal=AC_BOOTSTRAP_ADMIN_CLIENT_ID=ac-bootstrap-admin --from-file=AC_BOOTSTRAP_ADMIN_CLIENT_SECRET=/dev/stdin" "$(cat "${MARK}/secrets.calls" 2>/dev/null)"
bootstrap_secret="$(cat "${MARK}/secret.stdin" 2>/dev/null)"
assert_rc "prov-bootstrap-admin-secret-is-64-hex" 0 "$([[ "$bootstrap_secret" =~ ^[0-9a-f]{64}$ ]] && echo 0 || echo 1)"
assert_rc "prov-bootstrap-admin-secret-not-in-argv-or-output" 0 "$([[ -n "$bootstrap_secret" ]] && ! grep -qF -- "$bootstrap_secret" "${MARK}/kubectl.calls" "${MARK}/secrets.calls" && ! grep -qF -- "$bootstrap_secret" <<< "$P_OUT" && echo 0 || echo 1)"
first_hash="$(cat "$PSTATE/rec.hash")"

# --- (P1b) the bootstrap admin Secret is created ONLY IF ABSENT ----------------------------
# AC refuses to boot when the configured secret is not the stored one, so an existing Secret
# is never regenerated. Positive control: the step ran (it asked), and create_ac_secrets'
# own Secret was still created.
reset_marks
STUB_BOOTSTRAP_ADMIN_EXISTS=1 psrc 'create_ac_secrets; create_ac_bootstrap_admin_secret' >/dev/null 2>&1
assert_status "prov-bootstrap-admin-existing-was-asked" "get secret ac-bootstrap-admin" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_status "prov-bootstrap-admin-existing-control" "create secret generic ac-service-secrets" "$(cat "${MARK}/secrets.calls" 2>/dev/null)"
assert_absent "prov-bootstrap-admin-existing-untouched" "create secret generic ac-bootstrap-admin" "$(cat "${MARK}/secrets.calls" 2>/dev/null)"

# --- (P2) unchanged -> no-op (no delete, no create, no new record) ------------------------
reset_marks
prov --yes
assert_rc "prov-noop-rc" 0 "$P_RC"
assert_status "prov-noop-decision" "BLUEPRINT ACTION=none REASON=match RECORDED=${first_hash:0:12} CURRENT=${first_hash:0:12} CHANGED=-" "$P_OUT"
assert_no_marker "prov-noop-no-delete" "$MARK" "ran.kind_delete"
assert_no_marker "prov-noop-no-create" "$MARK" "ran.kind_create"
assert_no_marker "prov-noop-no-record" "$MARK" "ran.record"
assert_marker "prov-noop-still-exports-kubeconfig" "$MARK" "ran.kind_export"

# --- (P3, test d) determinism + sensitivity: each section class changed once ---------------
# Determinism compares the render (STDOUT) only: the old combined-stream compare included a
# timestamped log line and flaked whenever the two runs straddled a second.
prender; m1="$P_RENDER"
prender; m2="$P_RENDER"
assert_rc "prov-render-deterministic" 0 "$([[ -n "$m1" && "$m1" == "$m2" ]] && echo 0 || echo 1)"
assert_rc "prov-render-lists-every-input" 0 "$([[ "$(grep -c '^file:' <<< "$m1")" -eq 6 ]] && echo 0 || echo "1 ($(grep -c '^file:' <<< "$m1"))")"
# The render names public certs only — never a key file, never a line of any input — on ANY
# stream (stdout AND stderr).
m_all="$(psrc 'detect_container_runtime; blueprint_render' 2>&1)"; m_all_rc=$?
# Positive control: m_all IS a render (an error line alone would pass every absence below).
assert_rc "prov-render-all-streams-is-a-render" 0 "$([[ $m_all_rc -eq 0 && "$m_all" == *"dt-blueprint v1"* && "$(grep -c ' sha256:' <<< "$m_all")" -eq 9 ]] && echo 0 || echo "1 (rc=${m_all_rc})")"
assert_absent "prov-render-no-key-file" ".key" "$m_all"
assert_absent "prov-render-no-input-lines" "POSTGRES_PASSWORD" "$m_all"
# The secret VALUE (read from the tree copy, never typed), not only its key name.
pg_pw_needle="$(awk '/^  POSTGRES_PASSWORD:/{print $2}' "$PTREE/infra/services/postgres/secret.yaml")"
assert_rc "prov-render-password-needle-read" 0 "$([[ -n "$pg_pw_needle" ]] && echo 0 || echo "1 (no POSTGRES_PASSWORD read from the tree copy's secret.yaml)")"
assert_absent "prov-render-no-postgres-password" "${pg_pw_needle:-<unread-password-needle>}" "$m_all"
# One digest per labelled input, taken BY POSITION from one sha256sum call: every rendered
# digest must equal the per-file `sha256sum < file` of the file its label names (a
# misalignment would pass every other case here).
render_digests_aligned() {  # $1 = render; prints mismatches, empty when every digest is right
  local label val path
  # IFS: this file runs with IFS=$'\n\t'; a render line splits on its SPACE.
  while IFS=' ' read -r label val; do
    [[ "$val" == sha256:* ]] || continue
    case "$label" in
      kind-config) path="$PTREE/infra/kind/kind-config.yaml" ;;
      file:*) path="$PTREE/${label#file:}" ;;
      tls-cert:*) path="$PTREE/infra/docker/certs/${label#tls-cert:}" ;;
      *) echo "unknown-label:${label}"; continue ;;
    esac
    [[ "${val#sha256:}" == "$(sha256sum < "$path" | cut -d' ' -f1)" ]] || echo "misaligned:${label}"
  done <<< "$1"
}
mis="$(render_digests_aligned "$m1")"
assert_rc "prov-render-digest-per-label" 0 "$([[ -z "$mis" && "$(grep -c ' sha256:' <<< "$m1")" -eq 9 ]] && echo 0 || echo "1 (${mis//$'\n'/ } n=$(grep -c ' sha256:' <<< "$m1"))")"
# An ABSENT TLS cert still renders (`missing`, rc 0) and the digests after it stay aligned.
mv "$PTREE/infra/docker/certs/mc-webtransport.crt" "$WORK/mc.crt.aside"
prender
assert_rc "prov-render-absent-cert-rc" 0 "$P_RC"
assert_status "prov-render-absent-cert-missing-line" "tls-cert:mc-webtransport.crt missing" "$P_RENDER"
mis="$(render_digests_aligned "$P_RENDER")"
assert_rc "prov-render-absent-cert-still-aligned" 0 "$([[ -z "$mis" && "$(grep -c ' sha256:' <<< "$P_RENDER")" -eq 8 ]] && echo 0 || echo "1 (${mis})")"
mv "$WORK/mc.crt.aside" "$PTREE/infra/docker/certs/mc-webtransport.crt"
# An input that CANNOT be hashed fails the render — never an empty digest.
mv "$PTREE/infra/services/postgres/secret.yaml" "$WORK/secret.aside"
P_OUT="$(psrc_rt 'blueprint_render' 2>&1)"; P_RC=$?
assert_rc "prov-render-unhashable-input-fails" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-render-unhashable-input-names-file" "infra/services/postgres/secret.yaml" "$P_OUT"
assert_rc "prov-render-unhashable-no-empty-digest" 0 "$(grep -qE ' sha256:$' <<< "$P_OUT" && echo 1 || echo 0)"
# ...end to end: the build fails at the decision (the classified line), destroys and records
# nothing, and prints no decision line; --check fails too. A cluster with a record exists
# first, so a delete WOULD be possible.
mv "$WORK/secret.aside" "$PTREE/infra/services/postgres/secret.yaml"
seed_record
mv "$PTREE/infra/services/postgres/secret.yaml" "$WORK/secret.aside"
prov --yes
assert_rc "prov-unhashable-input-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-unhashable-input-classified" "PROVISION_FAILED REASON=step-failed STEP=blueprint_decide" "$P_OUT"
one_failed_line "prov-unhashable-input-one-line"
assert_absent "prov-unhashable-input-no-decision-line" "BLUEPRINT ACTION=" "$P_OUT"
assert_no_marker "prov-unhashable-input-no-delete" "$MARK" "ran.kind_delete"
assert_no_marker "prov-unhashable-input-no-create" "$MARK" "ran.kind_create"
assert_no_marker "prov-unhashable-input-no-record" "$MARK" "ran.record"
reset_marks; prov --check
assert_rc "prov-unhashable-input-check-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_absent "prov-unhashable-input-check-no-decision-line" "BLUEPRINT ACTION=" "$P_OUT"
mv "$WORK/secret.aside" "$PTREE/infra/services/postgres/secret.yaml"

# Sensitivity: each section class changed once, by the real blueprint_decide against a seeded
# record. Each case starts from a `match` positive control (a failed restore cannot bleed into
# the next case) and restores its mutation. That a CHANGED section rebuilds and deletes is
# main's section-independent mapping, asserted end to end by the kind-config case (P9 below).
make_ptree; reset_marks; seed_record
sens_direct() {  # $1=label $2=expected CHANGED= section; the mutation has been applied by the caller
  decide
  assert_status "prov-sensitive-${1}-changed" "DECIDE REASON=changed" "$(decide_line)"
  assert_rc "prov-sensitive-${1}-names-exactly-that-section" 0 "$([[ "$(decide_line)" == *" CHANGED=${2} RECORDED="* ]] && echo 0 || echo "1 ($(decide_line))")"
}
sens_baseline() {  # $1=label: the positive control — the tree matches the record before mutating
  decide
  assert_status "prov-sensitive-${1}-baseline-match" "DECIDE REASON=match CHANGED=-" "$(decide_line)"
}
sens_baseline kind-version
STUB_KIND_VERSION="kind v0.99.0" sens_direct kind-version "kind-version"
sens_baseline lib-file
cp "$PTREE/infra/kind/scripts/lib/common.sh" "$WORK/common.aside"
printf '# edit\n' >> "$PTREE/infra/kind/scripts/lib/common.sh"; sens_direct lib-file "file:infra/kind/scripts/lib/common.sh"
cp "$WORK/common.aside" "$PTREE/infra/kind/scripts/lib/common.sh"
sens_baseline tls-cert
printf 'MH PUBLIC CERT v2\n' > "$PTREE/infra/docker/certs/mh-webtransport.crt"; sens_direct tls-cert "tls-cert:mh-webtransport.crt"
printf 'MH PUBLIC CERT v1\n' > "$PTREE/infra/docker/certs/mh-webtransport.crt"
sens_baseline provider
# provider: detect_container_runtime prefers podman; with only docker on PATH it is docker.
mv "${PBIN}/podman" "${PBIN}/podman.off"; cp "${PBIN}/podman.off" "${PBIN}/docker"
sens_direct provider "provider"
rm -f "${PBIN}/docker"; mv "${PBIN}/podman.off" "${PBIN}/podman"
# THE POINT OF THE FILE SPLIT: a deploy.sh-only edit leaves the blueprint unchanged.
sens_baseline deploy-only-edit
printf '# edit\n' >> "$PTREE/infra/kind/scripts/deploy.sh"
decide
assert_status "prov-deploy-only-edit-matches" "DECIDE REASON=match CHANGED=-" "$(decide_line)"

# --- (P4, test e) --blueprint is PURE: no recipe run, no cluster write ----------------------
reset_marks; prov --blueprint
assert_rc "prov-blueprint-rc" 0 "$P_RC"
assert_no_marker "prov-blueprint-no-recipe" "$MARK" "ran.recipe"
assert_no_marker "prov-blueprint-no-renewal-probe" "$MARK" "ran.renewal-check"
assert_no_marker "prov-blueprint-no-kubectl" "$MARK" "ran.kubectl"
assert_no_marker "prov-blueprint-no-create" "$MARK" "ran.kind_create"

# --- (P5, test b) a failure at ANY build stage leaves NO record; the next run rebuilds ------
# Each stage failure runs END TO END (main's trap + one-line invariant + "no record"). The
# create stage also runs with a silent apiserver: a PRE-create step never reports
# apiserver-unreachable (there is no apiserver yet), and the trap never even asks.
declare -A STAGE_LINE=([create]="kind stub: create failed" [calico]="kubectl stub: calico failed" [secret]="kubectl stub: secret failed" [record]="kubectl stub: record failed")
declare -A STAGE_STATE=()
for stage in create calico secret record; do
  make_ptree; reset_marks
  if [[ "$stage" == create ]]; then STUB_READYZ=fail STUB_FAIL_AT="$stage" prov --yes; else STUB_FAIL_AT="$stage" prov --yes; fi
  assert_rc "prov-fail-${stage}-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
  # The injected stage was REACHED (not an earlier, unrelated failure).
  assert_status "prov-fail-${stage}-reached" "${STAGE_LINE[$stage]}" "$P_OUT"
  assert_absent "prov-fail-${stage}-no-unmodelled-call" "unmodelled" "$P_OUT"
  # Both probes answer (the stubs' defaults), so the stage failure is the tree's.
  case "$stage" in
    create) want_step=create_cluster ;; calico) want_step=install_calico ;;
    secret) want_step=create_ac_secrets ;; record) want_step=record_blueprint ;;
  esac
  assert_status "prov-fail-${stage}-classified-line" "PROVISION_FAILED REASON=step-failed STEP=${want_step}" "$P_OUT"
  one_failed_line "prov-fail-${stage}-one-line"
  assert_rc "prov-fail-${stage}-no-record" 1 "$([[ -s "$PSTATE/rec.hash" ]] && echo 0 || echo 1)"
  if [[ "$stage" == create ]]; then
    assert_absent "prov-classify-pre-create-no-apiserver-token" "apiserver-unreachable" "$P_OUT"
    assert_no_marker "prov-classify-pre-create-readyz-not-asked" "$MARK" "ran.readyz"
  else
    # After the cluster exists the trap DOES probe the apiserver (main set CLUSTER_CREATED).
    assert_marker "prov-fail-${stage}-post-create-readyz-asked" "$MARK" "ran.readyz"
  fi
  # The next run sees the half-built cluster as MISSING (never `match`)...
  decide
  assert_status "prov-fail-${stage}-next-run-sees-missing" "DECIDE REASON=missing" "$(decide_line)"
  STAGE_STATE[$stage]="$(pstate_sum)"
done
# ...and the state each failure leaves is ONE of two shapes, so one recovery run each proves
# "the next run recovers" for all four. create: nothing was made (== the pristine tree, which
# P1 builds from). calico/secret/record: the cluster exists with no record — asserted
# identical, with a positive control that the state really is "listed, unrecorded".
assert_rc "prov-fail-create-state-equals-pristine" 0 "$([[ "${STAGE_STATE[create]}" == "$PRISTINE_STATE" ]] && echo 0 || echo 1)"
assert_rc "prov-fail-calico-state-equals-record-failure-state" 0 "$([[ "${STAGE_STATE[calico]}" == "${STAGE_STATE[record]}" ]] && echo 0 || echo 1)"
assert_rc "prov-fail-secret-state-equals-record-failure-state" 0 "$([[ "${STAGE_STATE[secret]}" == "${STAGE_STATE[record]}" ]] && echo 0 || echo 1)"
assert_rc "prov-fail-record-state-is-listed-unrecorded" 0 "$([[ "$(cat "$PSTATE/clusters" 2>/dev/null)" == pcluster && ! -e "$PSTATE/rec.hash" ]] && echo 0 || echo 1)"
# (P8) a MISSING record on an existing cluster (half-built / pre-ADR-0038) rebuilds — this IS
# the post-record-failure state, so its recovery run is that case.
reset_marks; prov --yes
assert_rc "prov-fail-record-next-run-recovers" 0 "$P_RC"
assert_status "prov-no-record-rebuilds" "ACTION=rebuild REASON=missing RECORDED=none" "$(bp_line)"
assert_marker "prov-no-record-deletes" "$MARK" "ran.kind_delete"
assert_marker "prov-fail-record-next-run-records" "$MARK" "ran.record"
# An UNPARSEABLE record is missing too — rebuild, never skip.
printf 'not-a-hash' > "$PSTATE/rec.hash"; decide
assert_status "prov-garbage-record-is-missing" "DECIDE REASON=missing" "$(decide_line)"

# --- (P6, test c) a tree edit DURING the build fails loudly and records nothing ------------
make_ptree; reset_marks
STUB_MUTATE_ON_CREATE="infra/kind/scripts/lib/common.sh" prov --yes
assert_rc "prov-midbuild-edit-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-midbuild-edit-says-so" "changed DURING the build" "$P_OUT"
assert_no_marker "prov-midbuild-edit-no-record" "$MARK" "ran.record"

# --- (P6b, SEC-1) the Calico manifest is VERIFIED before it is applied with cluster-admin --
# install_calico directly, under the trap. (A failed calico stage leaving no record is P5.)
make_ptree; reset_marks
P_CREATED=true STUB_CALICO_BYTES="CALICO TAMPERED" ptrap install_calico
assert_rc "prov-calico-tampered-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-calico-tampered-says-so" "Calico manifest integrity check FAILED" "$P_OUT"
assert_no_marker "prov-calico-tampered-not-applied" "$MARK" "ran.calico-create"
reset_marks
P_CREATED=true ptrap install_calico
assert_rc "prov-calico-verified-rc" 0 "$P_RC"
assert_marker "prov-calico-verified-applied" "$MARK" "ran.calico-create"
assert_status "prov-calico-applied-the-verified-bytes" "CALICO FIXTURE v1" "$(cat "${MARK}/applied.calico" 2>/dev/null)"
assert_status "prov-calico-https-only" "--proto =https" "$(cat "${MARK}/curl.calls" 2>/dev/null)"
# The real pin is a 64-hex sha256 in provision.sh itself (so it is part of the blueprint).
assert_rc "prov-calico-real-pin-shape" 0 "$(grep -qE '^CALICO_MANIFEST_SHA256="[0-9a-f]{64}"$' "${REPO_ROOT}/infra/kind/scripts/provision.sh" && echo 0 || echo 1)"

# --- (P6b', ADR-0041 §1) cert-manager is verified the same way, then trust-manager and the
# internal CA are applied from their PROVISION_INPUT files, in that order -------------------
make_ptree; reset_marks
P_CREATED=true STUB_CERT_MANAGER_BYTES="CERT-MANAGER TAMPERED" ptrap install_cert_manager
assert_rc "prov-cert-manager-tampered-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-cert-manager-tampered-says-so" "cert-manager manifest integrity check FAILED" "$P_OUT"
assert_no_marker "prov-cert-manager-tampered-not-applied" "$MARK" "ran.cert-manager-create"
assert_rc "prov-cert-manager-tampered-nothing-else-applied" 0 "$([[ ! -e "$MARK/platform.applied" ]] && echo 0 || echo 1)"
reset_marks
P_CREATED=true ptrap install_cert_manager
assert_rc "prov-cert-manager-verified-rc" 0 "$P_RC"
assert_status "prov-cert-manager-applied-the-verified-bytes" "CERT-MANAGER FIXTURE v1" "$(cat "${MARK}/applied.cert-manager" 2>/dev/null)"
assert_status "prov-platform-manifests-in-order" "trust-manager.yaml internal-ca.yaml" "$(tr '\n' ' ' < "${MARK}/platform.applied" 2>/dev/null)"
assert_status "prov-internal-ca-issuer-awaited" "wait --for=condition=Ready clusterissuer/internal-ca" "$(cat "${MARK}/kubectl.calls")"
# Only a webhook refusal is retried: any other apply failure stops at once, with its error.
reset_marks
P_CREATED=true STUB_FAIL_AT="apply:internal-ca.yaml" ptrap install_cert_manager
assert_rc "prov-platform-apply-failure-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-platform-apply-failure-shows-the-error" "the manifest is invalid" "$P_OUT"
assert_status "prov-platform-apply-failure-not-retried" "1" "$(wc -l < "${MARK}/apply.refused" 2>/dev/null | tr -d ' ')"
assert_rc "prov-cert-manager-real-pin-shape" 0 "$(grep -qE '^CERT_MANAGER_MANIFEST_SHA256="[0-9a-f]{64}"$' "${REPO_ROOT}/infra/kind/scripts/provision.sh" && echo 0 || echo 1)"

# --- (P6c, T9) provision failures are classified at the source by the SHARED bounded probes -
# (lib/common.sh:classify_env_failure), through the real trap. A POST-create step with a
# silent apiserver is the environment; the PRE-create case is in P5 (create stage).
make_ptree; reset_marks
P_CREATED=true STUB_FAIL_AT=calico STUB_READYZ=fail ptrap install_calico
assert_rc "prov-classify-post-create-apiserver-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-classify-post-create-apiserver" "PROVISION_FAILED REASON=apiserver-unreachable STEP=install_calico" "$P_OUT"
one_failed_line "prov-classify-post-create-apiserver-one-line"
assert_marker "prov-classify-post-create-readyz-reached" "$MARK" "ran.readyz"
reset_marks
STUB_FAIL_AT=create STUB_RUNTIME_INFO=fail ptrap create_cluster
assert_rc "prov-classify-runtime-unreachable-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-classify-runtime-unreachable" "PROVISION_FAILED REASON=runtime-unreachable STEP=create_cluster" "$P_OUT"
one_failed_line "prov-classify-runtime-unreachable-one-line"
assert_marker "prov-classify-runtime-info-reached" "$MARK" "ran.runtime-info"
# HANGS: each probe is bounded (DT_ENV_PROBE_TIMEOUT=1 against a 30s stub).
for probe in runtime readyz; do
  reset_marks
  t0=$SECONDS
  if [[ "$probe" == runtime ]]; then
    P_CREATED=true DT_ENV_PROBE_TIMEOUT=1 STUB_FAIL_AT=calico STUB_RUNTIME_INFO=hang ptrap install_calico; want=runtime-unreachable
  else
    P_CREATED=true DT_ENV_PROBE_TIMEOUT=1 STUB_FAIL_AT=calico STUB_READYZ=hang ptrap install_calico; want=apiserver-unreachable
  fi
  took=$(( SECONDS - t0 ))
  assert_rc "prov-classify-${probe}-hang-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "prov-classify-${probe}-hang-token" "PROVISION_FAILED REASON=${want} STEP=install_calico" "$P_OUT"
  one_failed_line "prov-classify-${probe}-hang-one-line"
  assert_rc "prov-classify-${probe}-hang-bounded" 0 "$([[ "$took" -lt 15 ]] && echo 0 || echo "1 (${took}s)")"
done
# (P7, test a) an UNREADABLE record never destroys — directly classified, end to end.
make_ptree; seed_record
STUB_RECORD_READ_FAIL=1 prov --yes
assert_rc "prov-unreadable-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-unreadable-token" "BLUEPRINT ACTION=refuse REASON=unreadable" "$(bp_line)"
assert_status "prov-unreadable-classified" "PROVISION_FAILED REASON=blueprint-unreadable" "$P_OUT"
one_failed_line "prov-unreadable-one-line"
assert_marker "prov-unreadable-kubectl-reached" "$MARK" "ran.kubectl"
assert_no_marker "prov-unreadable-no-delete" "$MARK" "ran.kind_delete"
assert_no_marker "prov-unreadable-no-create" "$MARK" "ran.kind_create"
# `kind get clusters` failing is ALSO unreadable, never "missing" (which would rebuild); main's
# unreadable -> refuse mapping is the case just above.
STUB_KIND_LIST_FAIL=1 decide
assert_status "prov-kind-list-fail-is-unreadable" "DECIDE REASON=unreadable" "$(decide_line)"
# (P9, T4) a non-interactive destroy of an UNNAMED cluster refuses (operator-declined).
make_ptree; printf 'dark-tower\n' > "$PSTATE/clusters"; reset_marks
P_OUT="$(P_NO_CLUSTER_NAME=1 penv run_main "$PROV_COPY" --yes 2>&1 </dev/null)"; P_RC=$?
assert_rc "prov-unnamed-destroy-refused-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-unnamed-destroy-operator-declined" "PROVISION_FAILED REASON=operator-declined" "$P_OUT"
assert_status "prov-unnamed-destroy-refused-says-why" "never falls back to the default name" "$P_OUT"
assert_no_marker "prov-unnamed-destroy-no-delete" "$MARK" "ran.kind_delete"
# ...but CREATING the default cluster (nothing to destroy) still works for the host.
make_ptree; reset_marks
P_OUT="$(P_NO_CLUSTER_NAME=1 penv run_main "$PROV_COPY" --yes 2>&1 </dev/null)"; P_RC=$?
assert_rc "prov-unnamed-create-ok" 0 "$P_RC"

# port-held: a real listener on a host port the kind config maps → the environment, before
# `kind create`. listen <tcp|udp> <addr>: binds <addr>:0 (the kernel picks a free port — no
# pick-then-rebind race), reports the port through a file, and is polled for readiness with a
# BOUND; on timeout it FAILS loudly and returns 1 — a case never runs without its listener.
# Sets LISTENER (pid) and LPORT.
listen() {
  local pf="${WORK}/listener.port" i
  rm -f "$pf" "$pf.tmp"
  python3 -c '
import socket, sys, os, time
proto, addr, pf = sys.argv[1], sys.argv[2], sys.argv[3]
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM if proto == "tcp" else socket.SOCK_DGRAM)
s.bind((addr, 0))
if proto == "tcp":
    s.listen(4)
with open(pf + ".tmp", "w") as f:
    f.write(str(s.getsockname()[1]))
os.rename(pf + ".tmp", pf)
time.sleep(20)' "$1" "$2" "$pf" &
  LISTENER=$!
  for ((i = 0; i < 100; i++)); do [[ -s "$pf" ]] && break; sleep 0.05; done
  if [[ ! -s "$pf" ]]; then
    kill "$LISTENER" 2>/dev/null; wait "$LISTENER" 2>/dev/null
    FAIL=$((FAIL + 1)); FAILURES+=("[prov-listener-${1}-${2}] the ${1} listener on ${2} did not come up within 5s — the port-held cases it serves did NOT run; this is a FAIL, not a skip")
    return 1
  fi
  LPORT="$(cat "$pf")"
}
unlisten() { kill "$LISTENER" 2>/dev/null; wait "$LISTENER" 2>/dev/null; }
port_config() {  # $1=TCP|UDP $2=port: the copy's kind config maps exactly that host port on 127.0.0.1
  printf 'kind: Cluster\nnodes:\n  - role: control-plane\n    extraPortMappings:\n      - containerPort: 30082\n        hostPort: %s\n        listenAddress: "127.0.0.1"\n        protocol: %s\n' "$2" "$1" > "$PTREE/infra/kind/kind-config.yaml"
}
# UNRENDERED kind config (an OLD devloop-helper left `${MH_SLOT_PORT_MAPPINGS}` in it), END TO
# END over a cluster WITH a recorded blueprint: refused with its own reason BEFORE the blueprint
# decision — nothing deleted, nothing created, the remedy names the helper rebuild.
make_ptree; reset_marks; seed_record
printf '${MH_SLOT_PORT_MAPPINGS}\n' >> "$PTREE/infra/kind/kind-config.yaml"
prov --yes
assert_rc "prov-unrendered-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
assert_status "prov-unrendered-classified" "PROVISION_FAILED REASON=kind-config-unrendered STEP=check_kind_config_rendered" "$P_OUT"
one_failed_line "prov-unrendered-one-line"
assert_status "prov-unrendered-names-placeholder" '${MH_SLOT_PORT_MAPPINGS}' "$P_OUT"
assert_status "prov-unrendered-remedy-rebuild-helper" "rebuild devloop-helper on the HOST" "$P_OUT"
assert_status "prov-unrendered-remedy-order-explicit" "with the OLD helper still tears the cluster down" "$P_OUT"
assert_no_marker "prov-unrendered-never-deletes" "$MARK" "ran.kind_delete"
assert_no_marker "prov-unrendered-never-creates" "$MARK" "ran.kind_create"
assert_absent "prov-unrendered-no-decision" "BLUEPRINT ACTION=" "$P_OUT"
# A `${...}` inside a COMMENT is prose, never a placeholder (the static config's header has one):
# positive control that the check does not fire on it, and does on a real one.
printf '# uses ${HOST_GATEWAY_IP}\nkind: Cluster\n' > "${WORK}/kc-comment.yaml"
psrc 'kind_config_unrendered_line "${ARGS[0]}"' "${WORK}/kc-comment.yaml" >/dev/null 2>&1
assert_rc "prov-unrendered-comment-not-a-placeholder" 1 $?
psrc 'kind_config_unrendered_line "${ARGS[0]}"' "$PTREE/infra/kind/kind-config.yaml" >/dev/null 2>&1
assert_rc "prov-unrendered-detector-positive-control" 0 $?
missing_out="$(psrc 'kind_config_unrendered_line "${ARGS[0]}"' "${WORK}/no-such-kind-config.yaml" 2>&1)"; missing_rc=$?
assert_rc "prov-unrendered-missing-file-not-clean" 0 "$missing_rc"
assert_status "prov-unrendered-missing-file-named" "<unreadable: ${WORK}/no-such-kind-config.yaml>" "$missing_out"
assert_rc "prov-unrendered-reason-is-env-lane" 0 "$(grep -q 'CLUSTER_ENV_REASONS=(.*kind-config-unrendered' "${REPO_ROOT}/scripts/layer7.sh" && echo 0 || echo 1)"

# TCP, END TO END: held -> port-held, and main never reaches `kind create`.
make_ptree; reset_marks
if listen tcp 127.0.0.1; then
  port_config TCP "$LPORT"
  prov --yes
  unlisten
  assert_status "prov-port-held-classified" "PROVISION_FAILED REASON=port-held STEP=check_host_ports" "$P_OUT"
  assert_status "prov-port-held-names-port" "127.0.0.1:${LPORT}" "$P_OUT"
  assert_no_marker "prov-port-held-never-creates" "$MARK" "ran.kind_create"
  # ...and the same config with the port free passes the check (positive control).
  reset_marks; ptrap check_host_ports
  assert_rc "prov-port-free-passes-check" 0 "$P_RC"
  assert_absent "prov-port-free-no-failed-line" "PROVISION_FAILED" "$P_OUT"
fi
# UDP host ports, directly: read from the bound-socket table (no connect to observe). A real
# UDP socket on the mapped port is held; one on a NON-overlapping address is not. (That a
# held port stops main before `kind create` is protocol-independent: the TCP case above.)
if listen udp 127.0.0.1; then
  port_config UDP "$LPORT"; reset_marks; ptrap check_host_ports; unlisten
  assert_rc "prov-udp-port-held-rc" 1 "$([[ "$P_RC" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "prov-udp-port-held-classified" "PROVISION_FAILED REASON=port-held STEP=check_host_ports" "$P_OUT"
  assert_status "prov-udp-port-held-names-port" "127.0.0.1:${LPORT}/udp" "$P_OUT"
  one_failed_line "prov-udp-port-held-one-line"
fi
if listen udp 0.0.0.0; then
  port_config UDP "$LPORT"; reset_marks; ptrap check_host_ports; unlisten
  assert_status "prov-udp-wildcard-holder-overlaps" "PROVISION_FAILED REASON=port-held STEP=check_host_ports" "$P_OUT"
fi
if listen udp 127.0.0.2; then
  port_config UDP "$LPORT"; reset_marks; ptrap check_host_ports; unlisten
  assert_absent "prov-udp-other-address-not-held" "port-held" "$P_OUT"
  # (also the positive control: the check lets a non-conflicting config through)
  assert_rc "prov-udp-other-address-passes-check" 0 "$P_RC"
fi

# udp_port_bound over tables that are partly ABSENT (an IPv4-only host has no udp6; mawk
# aborts on an unopenable file, which would read as "not held").
UDP_T="${WORK}/udp-tables"; mkdir -p "$UDP_T"
printf '  sl  local_address rem_address   st\n   0: 0100007F:1F90 00000000:0000 07\n' > "$UDP_T/udp"
udp_bound() {
  T4="$UDP_T/udp" T6="$UDP_T/udp6-absent" psrc 'UDP_SOCKET_TABLES=("$T4" "$T6"); udp_port_bound "${ARGS[@]}"' "$1" "$2"
}
udp_bound 127.0.0.1 8080; assert_rc "udp-table-missing-udp6-still-held" 0 "$?"
udp_bound 127.0.0.2 8080; assert_rc "udp-table-other-address-not-held" 1 "$?"
udp_bound 0.0.0.0 8080;   assert_rc "udp-table-wildcard-want-held" 0 "$?"
udp_bound 127.0.0.1 8081; assert_rc "udp-table-other-port-not-held" 1 "$?"

# runtime-incapable (docs/TODO.md §G): `kind create` fails and the SAME container shape on
# the node image fails too -> the host. The probe keyed on exit status; every other outcome
# stays `step-failed` (the tree's lane — the conservative direction). END TO END once (the
# specific line + the trap's one-line invariant through main); the other outcomes directly.
# The probe runs the PINNED image by its digest reference (a digest-pulled image has no tag).
NODE_PIN="$(sed -n -E 's/^KIND_NODE_IMAGE="(.*)"$/\1/p' "${REPO_ROOT}/infra/kind/scripts/provision.sh")"
assert_rc "prov-node-image-digest-pinned" 0 "$([[ "$NODE_PIN" =~ ^kindest/node:v[0-9]+\.[0-9]+\.[0-9]+@sha256:[0-9a-f]{64}$ ]] && echo 0 || echo 1)"
# The probe uses the digest-only reference (what kind's podman provider pulls).
NODE_IMG="kindest/node@${NODE_PIN##*@}"
# ONE Kubernetes minor: the devloop image's kubectl and the node image.
node_minor="$(sed -E 's/^kindest\/node:v([0-9]+\.[0-9]+)\..*/\1/' <<< "$NODE_PIN")"
kubectl_minor="$(sed -n -E 's/^ARG KUBECTL_VERSION=v([0-9]+\.[0-9]+)\..*/\1/p' "${REPO_ROOT}/infra/devloop/Dockerfile")"
assert_status "prov-kubectl-minor-matches-node-image" "$node_minor" "$kubectl_minor"
make_ptree; reset_marks
STUB_FAIL_AT=create STUB_NODE_IMAGE="$NODE_IMG" STUB_NODE_RUN=fail prov --yes
assert_status "prov-runtime-incapable-classified" "PROVISION_FAILED REASON=runtime-incapable STEP=create_cluster" "$P_OUT"
one_failed_line "prov-runtime-incapable-one-line"
assert_status "prov-runtime-incapable-probe-shape" "run --rm --pull=never --privileged --hostname dt-node-probe --entrypoint /bin/true ${NODE_IMG}" "$(cat "$MARK/podman.calls")"
reset_marks
STUB_FAIL_AT=create STUB_NODE_IMAGE="$NODE_IMG" ptrap create_cluster
assert_status "prov-node-probe-passes-stays-tree" "PROVISION_FAILED REASON=step-failed STEP=create_cluster" "$P_OUT"
one_failed_line "prov-node-probe-passes-one-line"
assert_marker "prov-node-probe-passes-reached" "$MARK" "ran.node-probe"
reset_marks
STUB_FAIL_AT=create STUB_NODE_RUN=fail ptrap create_cluster
assert_status "prov-node-probe-no-image-stays-tree" "PROVISION_FAILED REASON=step-failed STEP=create_cluster" "$P_OUT"
one_failed_line "prov-node-probe-no-image-one-line"
assert_status "prov-node-probe-no-image-warns" "No local kind node image" "$P_OUT"
assert_no_marker "prov-node-probe-no-image-not-run" "$MARK" "ran.node-probe"
reset_marks; t0=$SECONDS
DT_ENV_PROBE_TIMEOUT=1 STUB_FAIL_AT=create STUB_NODE_IMAGE="$NODE_IMG" STUB_NODE_RUN=hang ptrap create_cluster
took=$(( SECONDS - t0 ))
assert_status "prov-node-probe-hang-not-incapable" "PROVISION_FAILED REASON=step-failed STEP=create_cluster" "$P_OUT"
one_failed_line "prov-node-probe-hang-one-line"
assert_rc "prov-node-probe-hang-bounded" 0 "$([[ "$took" -lt 15 ]] && echo 0 || echo "1 (${took}s)")"
# A kind create that SUCCEEDS never runs the probe.
make_ptree; reset_marks
STUB_NODE_IMAGE="$NODE_IMG" STUB_NODE_RUN=fail ptrap create_cluster
assert_rc "prov-node-probe-create-ok-rc" 0 "$P_RC"
assert_no_marker "prov-node-probe-only-on-create-failure" "$MARK" "ran.node-probe"
assert_status "prov-create-passes-the-pinned-node-image" "--image=${NODE_PIN}" "$(cat "$MARK/kind.calls")"
# A kind older than KIND_MIN_VERSION is a named prerequisite failure, before any build.
reset_marks
STUB_KIND_VERSION="kind v0.20.0 go1.20.4 linux/amd64" ptrap provision_check_prerequisites
assert_status "prov-old-kind-prerequisite-missing" "PROVISION_FAILED REASON=prerequisite-missing STEP=provision_check_prerequisites" "$P_OUT"
assert_status "prov-old-kind-names-the-version" "or newer is required on this host (found: 0.20.0)" "$P_OUT"
assert_no_marker "prov-old-kind-never-creates" "$MARK" "ran.kind_create"
# No `kind` on the host: a PATH of ONLY the plain tools (no stubs, no host kind/kubectl/
# runtime), so a real host install cannot leak in and the case always runs.
PNOKIND_BIN="${WORK}/pbin-nokind"; rm -rf "$PNOKIND_BIN"; mkdir -p "$PNOKIND_BIN"
for t in bash awk grep sed sort mktemp cat cut head tail tr sha256sum date dirname basename rm cp mv env realpath wc sleep tee uname ls mkdir chmod jq timeout; do
  ln -sf "$(command -v "$t")" "$PNOKIND_BIN/$t"
done
make_ptree; reset_marks
P_OUT="$(PATH="${PNOKIND_BIN}" TMPDIR="$RWORK_P" DT_CLUSTER_NAME=pcluster "$PNOKIND_BIN/bash" "$PROV_COPY" --yes 2>&1 </dev/null)"; P_RC=$?
assert_rc "prov-prerequisite-missing-rc" 1 "$P_RC"
assert_status "prov-prerequisite-missing-token" "PROVISION_FAILED REASON=prerequisite-missing STEP=provision_check_prerequisites" "$P_OUT"
one_failed_line "prov-prerequisite-missing-one-line"
# ...and no `timeout` is a named prerequisite for provision too (stubs present, timeout absent).
PNOTO_BIN="${WORK}/pbin-notimeout"; rm -rf "$PNOTO_BIN"; mkdir -p "$PNOTO_BIN"
cp "${PBIN}/kind" "${PBIN}/kubectl" "${PBIN}/podman" "${PBIN}/curl" "$PNOTO_BIN/"
for t in bash awk grep sed sort mktemp cat cut head tail tr sha256sum date dirname basename rm cp mv env realpath wc sleep tee uname ls mkdir chmod jq; do
  ln -sf "$(command -v "$t")" "$PNOTO_BIN/$t"
done
make_ptree; reset_marks
P_OUT="$(PATH="${PNOTO_BIN}" TMPDIR="$RWORK_P" DT_CLUSTER_NAME=pcluster "$PNOTO_BIN/bash" "$PROV_COPY" --yes 2>&1 </dev/null)"; P_RC=$?
assert_status "prov-no-timeout-prerequisite-missing" "PROVISION_FAILED REASON=prerequisite-missing STEP=provision_check_prerequisites" "$P_OUT"
assert_status "prov-no-timeout-names-it" "timeout is not installed" "$P_OUT"
assert_absent "prov-no-timeout-never-runtime-unreachable" "runtime-unreachable" "$P_OUT"

# --- (P9, T4) a CHANGED blueprint rebuilds and destroys EXACTLY DT_CLUSTER_NAME, once --------
# END TO END (main's section-independent changed -> rebuild + delete mapping; the per-section
# sensitivity is P3's direct cases).
make_ptree; P_CLUSTER=named-cluster; seed_record
printf '# edit\n' >> "$PTREE/infra/kind/kind-config.yaml"; reset_marks; prov --yes
assert_status "prov-sensitive-kind-config-rebuilds" "ACTION=rebuild REASON=changed" "$(bp_line)"
assert_rc "prov-sensitive-kind-config-names-exactly-that-section" 0 "$([[ "$(bp_line)" == *" CHANGED=kind-config" ]] && echo 0 || echo "1 ($(bp_line))")"
assert_marker "prov-sensitive-kind-config-deleted" "$MARK" "ran.kind_delete"
assert_status "prov-destroy-exact-name" "delete cluster --name named-cluster" "$(cat "${MARK}/kind_delete.calls" 2>/dev/null)"
assert_rc "prov-destroy-exact-name-only-once" 1 "$(wc -l < "${MARK}/kind_delete.calls" 2>/dev/null)"
unset P_CLUSTER

# --- (P10, test a) interactive `N` never destroys ---------------------------------------------
make_ptree; seed_record
printf '# edit\n' >> "$PTREE/infra/kind/kind-config.yaml"; reset_marks
# On a TTY (script(1)), so not through run_main: recorded by hand (whether or not script exists).
e2e_record provision.sh
P_OUT="$(penv script -qec "bash '$PROV_COPY'" /dev/null <<< "n" 2>&1)"; P_RC=$?
if command -v script >/dev/null 2>&1; then
  assert_status "prov-tty-no-refuses" "Not rebuilding" "$P_OUT"
  assert_status "prov-tty-no-operator-declined" "PROVISION_FAILED REASON=operator-declined" "$P_OUT"
  assert_marker "prov-tty-no-kubectl-reached" "$MARK" "ran.kubectl"
  assert_no_marker "prov-tty-no-no-delete" "$MARK" "ran.kind_delete"
else
  FAIL=$((FAIL + 1)); FAILURES+=("[prov-tty-no] util-linux 'script' is not on PATH — the interactive-N case cannot run; this is a FAIL, not a skip")
fi

# --- (P11) TLS renewal: one cause, one CHANGED= token, on BOTH paths ------------------------
make_ptree; seed_record
STUB_RENEWAL_RC=10 prov --check
assert_rc "prov-check-renewal-due-rc" 1 "$P_RC"
for m in ran.kind_create ran.kind_delete ran.record ran.recipe ran.calico-create; do
  assert_no_marker "prov-check-renewal-due-never-writes-${m}" "$MARK" "$m"
done
assert_status "prov-check-renewal-due" "BLUEPRINT ACTION=check REASON=changed" "$(bp_line)"
assert_status "prov-check-renewal-due-token" "tls-renewal-due" "$(bp_line)"
reset_marks
STUB_RENEWAL_RC=10 STUB_RENEW_WRITES=1 prov --yes
assert_status "prov-real-renewal-token" "tls-renewal-due" "$(bp_line)"
assert_status "prov-real-renewal-names-cert" "tls-cert:mc-webtransport.crt" "$(bp_line)"
assert_status "prov-real-renewal-rebuilds" "ACTION=rebuild" "$(bp_line)"

# --- (P12) --check: match rc 0, missing/stale rc 1, never a write ---------------------------
make_ptree; reset_marks; prov --check
assert_rc "prov-check-missing-rc" 1 "$P_RC"
assert_status "prov-check-missing" "BLUEPRINT ACTION=check REASON=missing" "$(bp_line)"
for m in ran.kind_create ran.kind_delete ran.record ran.recipe ran.calico-create; do
  assert_no_marker "prov-check-missing-never-writes-${m}" "$MARK" "$m"
done
seed_record; printf '# edit\n' >> "$PTREE/infra/kind/kind-config.yaml"; reset_marks; prov --check
assert_rc "prov-check-stale-rc" 1 "$P_RC"
assert_status "prov-check-stale" "BLUEPRINT ACTION=check REASON=changed" "$(bp_line)"
for m in ran.kind_create ran.kind_delete ran.record ran.recipe ran.calico-create; do
  assert_no_marker "prov-check-stale-never-writes-${m}" "$MARK" "$m"
done
seed_record; prov --check
assert_rc "prov-check-match-rc" 0 "$P_RC"
assert_status "prov-check-match" "BLUEPRINT ACTION=check REASON=match" "$(bp_line)"
assert_no_marker "prov-check-never-creates" "$MARK" "ran.kind_create"
assert_no_marker "prov-check-never-records" "$MARK" "ran.record"
assert_no_marker "prov-check-never-materializes" "$MARK" "ran.recipe"

# --- (P13, test g) provision reaches NO file except through provision_input -----------------
# Every line that sources/executes/reads a path must go through provision_input (or be one of
# the tagged accessor lines / the two root definitions). Proven able to go red on a fixture.
provision_reach_violations() {
  grep -nE '(^|[;&|[:space:]("])(source|\.)[[:space:]]+[^[:space:]]|(^|[;&|[:space:]("])(bash|sh)[[:space:]]+[^-[:space:]]|\$\{?(PROJECT_ROOT|SCRIPT_DIR)\}?/|\$\(dirname|(^|[[:space:]"(])\./[A-Za-z]' "$1" \
    | grep -vE '^[0-9]+:[[:space:]]*#' \
    | grep -vE 'provision_input|# provision-input-accessor|^[0-9]+:(SCRIPT_DIR|PROJECT_ROOT)=' || true
}
viol="$(provision_reach_violations "${REPO_ROOT}/infra/kind/scripts/provision.sh")"
assert_rc "prov-inputs-only-through-accessor" 0 "$([[ -z "$viol" ]] && echo 0 || echo "1 (${viol})")"
PFIX="${WORK}/provision.fixture.sh"
{ cat "${REPO_ROOT}/infra/kind/scripts/provision.sh"; echo 'source "${SCRIPT_DIR}/unlisted.sh"'; } > "$PFIX"
assert_rc "prov-inputs-pin-can-go-red" 0 "$([[ -n "$(provision_reach_violations "$PFIX")" ]] && echo 0 || echo 1)"
{ cat "${REPO_ROOT}/infra/kind/scripts/provision.sh"; echo 'bash ./helper.sh'; } > "$PFIX"
assert_rc "prov-inputs-pin-catches-bash-exec" 0 "$([[ -n "$(provision_reach_violations "$PFIX")" ]] && echo 0 || echo 1)"
# Positive control: the array is non-empty and every entry exists in the tree.
inputs="$(bash -c 'src="$1"; eval "$(grep -E "^(PROVISION_SH_REL|LIB_COMMON_REL|CERTS_RECIPE_REL|PG_SECRET_REL|TRUST_MANAGER_REL|INTERNAL_CA_REL|PROVISION_INPUTS)=" "$src")"; printf "%s\n" "${PROVISION_INPUTS[@]}"' _ "${REPO_ROOT}/infra/kind/scripts/provision.sh")"
n_inputs="$(grep -c . <<< "$inputs")"
missing_inputs="$(while IFS= read -r f; do [[ -f "${REPO_ROOT}/${f}" ]] || echo "$f"; done <<< "$inputs")"
assert_rc "prov-inputs-nonvacuous-and-exist" 0 "$([[ "$n_inputs" -ge 1 && -z "$missing_inputs" ]] && echo 0 || echo "1 (n=${n_inputs} missing=${missing_inputs})")"
# Every entry but provision.sh itself (hashed as the running implementation) is CONSUMED
# through provision_input — an array entry nothing reads is a dead input, not a pin.
PROV_SRC="${REPO_ROOT}/infra/kind/scripts/provision.sh"
input_vars="$(grep -m1 -E '^PROVISION_INPUTS=\(' "$PROV_SRC" | grep -oE '\$\{[A-Z_]+\}' | tr -d '${}' | grep -vx PROVISION_SH_REL)"
unconsumed="$(while IFS= read -r v; do grep -qF "provision_input \"\${${v}}\"" "$PROV_SRC" || echo "$v"; done <<< "$input_vars")"
assert_rc "prov-inputs-every-entry-consumed" 0 "$([[ -n "$input_vars" && -z "$unconsumed" ]] && echo 0 || echo "1 (vars=${input_vars//$'\n'/ } unconsumed=${unconsumed})")"
# The `# provision-input-accessor` tag is NOT a free-form suppression: exactly the three
# accessor lines carry it (provision_input's printf, KIND_CONFIG, tls_file's printf), each of
# which is rendered as its own blueprint section.
tagged_ok() {  # $1 = file; rc 0 iff the tagged lines are exactly the known three
  local t
  t="$(grep -F '# provision-input-accessor' "$1" | grep -vE '^[[:space:]]*#')"
  [[ "$(grep -c . <<< "$t")" -eq 3 ]] \
    && grep -qE "printf '%s/%s\\\\n' \"\\\$\{PROJECT_ROOT\}\" \"\\\$\{rel\}\"" <<< "$t" \
    && grep -qE '^KIND_CONFIG=' <<< "$t" \
    && grep -qF 'infra/docker/certs/%s.%s' <<< "$t"
}
assert_rc "prov-accessor-tag-exactly-known-lines" 0 "$(tagged_ok "$PROV_SRC" && echo 0 || echo 1)"
{ cat "$PROV_SRC"; echo 'extra="$(cat "${PROJECT_ROOT}/infra/other.yaml")"   # provision-input-accessor'; } > "$PFIX"
assert_rc "prov-accessor-tag-cannot-launder-a-read" 1 "$(tagged_ok "$PFIX" && echo 0 || echo 1)"
# ONE render: exactly one definition, and check/build/deploy all go through it.
assert_rc "prov-one-render-definition" 0 "$([[ "$(grep -c '^blueprint_render()' "${REPO_ROOT}/infra/kind/scripts/provision.sh")" -eq 1 && "$(grep -rl '^blueprint_render()' "${REPO_ROOT}/infra" "${REPO_ROOT}/scripts" 2>/dev/null | grep -vc 'setup.test.sh')" -eq 1 ]] && echo 0 || echo 1)"
assert_status "deploy-guard-uses-provision-check" '"${PROVISION_SH}" --check' "$(cat "${REPO_ROOT}/infra/kind/scripts/deploy.sh")"

# --- (P14) the recipe's --check-renewal is READ-ONLY and uses the one predicate ------------
CR="${WORK}/certrepo"; rm -rf "$CR"; mkdir -p "$CR/scripts"; cp "${REPO_ROOT}/scripts/generate-dev-certs.sh" "$CR/scripts/"
bash "$CR/scripts/generate-dev-certs.sh" --check-renewal >/dev/null 2>&1; cr_rc=$?
assert_rc "certs-check-renewal-due-when-none" 10 "$cr_rc"
assert_rc "certs-check-renewal-writes-nothing" 1 "$([[ -e "$CR/infra/docker/certs" ]] && echo 0 || echo 1)"
if command -v openssl >/dev/null 2>&1; then
  bash "$CR/scripts/generate-dev-certs.sh" >/dev/null 2>&1
  bash "$CR/scripts/generate-dev-certs.sh" --check-renewal >/dev/null 2>&1; cr_rc=$?
  assert_rc "certs-check-renewal-fresh-after-mint" 0 "$cr_rc"
else
  FAIL=$((FAIL + 1)); FAILURES+=("[certs-check-renewal-fresh] openssl not on PATH — cannot mint certs; FAIL, not skip")
fi

# --- (P15) lib/common.sh helpers every Kind script runs ---------------------------------------
# cluster_exists: an exact-LINE match (it decides which cluster a destroy targets). A near-miss
# name must not match, the name is literal (never a glob), the last line matches without a
# trailing newline, and a failed listing is rc 2 — never "absent".
CE_BIN="${WORK}/cebin"; mkdir -p "$CE_BIN"
cat > "${CE_BIN}/kind" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_KIND_LIST_FAIL:-}" ]] || exit 1
printf '%b' "${STUB_CLUSTERS:-}"
STUB
chmod +x "${CE_BIN}/kind"
ce() {  # $1 = listing (printf %b), $2 = CLUSTER_NAME; prints cluster_exists's rc
  local rc=0
  PATH="${CE_BIN}:${PATH}" STUB_CLUSTERS="$1" src_run "$LIB_COMMON" 'CLUSTER_NAME="${ARGS[0]}"; rc=0; cluster_exists || rc=$?; echo "$rc"' "$2" 2>/dev/null || rc=$?
  (( rc == 0 )) || echo "harness-rc-${rc}"
}
assert_rc "cluster-exists-exact" 0 "$(ce 'pcluster\n' pcluster)"
assert_rc "cluster-exists-last-line-no-newline" 0 "$(ce 'other\npcluster' pcluster)"
assert_rc "cluster-exists-near-miss-suffix" 1 "$(ce 'pcluster-2\n' pcluster)"
assert_rc "cluster-exists-near-miss-prefix" 1 "$(ce 'xpcluster\n' pcluster)"
assert_rc "cluster-exists-substring-of-a-line" 1 "$(ce 'a pcluster b\n' pcluster)"
assert_rc "cluster-exists-name-is-literal-not-glob" 1 "$(ce 'pcluster\n' 'p*')"
assert_rc "cluster-exists-empty-listing" 1 "$(ce '' pcluster)"
assert_rc "cluster-exists-list-failure-is-2" 2 "$(STUB_KIND_LIST_FAIL=1 ce 'pcluster\n' pcluster)"
# ...and it is the ONE existence check: every executed `kind get clusters` under infra/ is
# cluster_exists's own, plus devloop.sh's orphan scan (a different query: every cluster of this
# project, by prefix; its listing failure is checked on its own). An inline
# `kind get clusters | grep -q "^name$"` reads a failed listing as "absent". The needle is the
# command wherever it is NOT quoted — with or without a stderr redirect; log messages quote it
# ('kind get clusters' failed). One entry per occurrence, so a second copy in either file shows.
kgc_sites_in() {  # $@ = files or dirs; prints `<path>:` per unquoted, uncommented occurrence
  grep -rnE "(^|[^'])kind get clusters" "$@" --include='*.sh' | grep -v '\.test\.sh:' \
    | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#' | sed -E "s#^${REPO_ROOT}/##; s#^${WORK}/##; s#:[0-9]+:.*#:#" | sort | tr '\n' ' '
}
kgc_sites="$(kgc_sites_in "${REPO_ROOT}/infra")"
assert_rc "cluster-exists-is-the-one-existence-check" 0 "$([[ "$kgc_sites" == "infra/devloop/devloop.sh: infra/kind/scripts/lib/common.sh: " ]] && echo 0 || echo "1 (${kgc_sites})")"
# Positive control: the needle catches the redirect-free inline copy, and not the quoted message.
KGC_FIX="${WORK}/kgc-fixture"; mkdir -p "$KGC_FIX"
cp "${REPO_ROOT}/infra/kind/scripts/teardown.sh" "$KGC_FIX/teardown.sh"
printf '%s\n' 'if kind get clusters | grep -q "^x$"; then :; fi' >> "$KGC_FIX/teardown.sh"
assert_rc "cluster-exists-guard-catches-inline-copy" 0 "$([[ "$(kgc_sites_in "$KGC_FIX")" == "kgc-fixture/teardown.sh: " ]] && echo 0 || echo "1 ($(kgc_sites_in "$KGC_FIX"))")"
# The log line shape (the timestamp is a bash builtin, not a `date` fork): colours stripped,
# `[HH:MM:SS LEVEL] msg`; info/step on stdout, warn/error on STDERR only.
strip_colour() { sed -E $'s/\x1b\\[[0-9;]*m//g'; }
LOG_SHAPE='^\[[0-2][0-9]:[0-5][0-9]:[0-5][0-9] '
log_out="$(src_run "$LIB_COMMON" 'log_info "hello info"; log_step "hello step"' 2>/dev/null | strip_colour)"
assert_rc "log-line-shape-info" 0 "$(grep -qE "${LOG_SHAPE}INFO\] hello info$" <<< "$log_out" && echo 0 || echo "1 (${log_out})")"
assert_rc "log-line-shape-step" 0 "$(grep -qE "${LOG_SHAPE}STEP\] hello step$" <<< "$log_out" && echo 0 || echo "1 (${log_out})")"
log_err="$(src_run "$LIB_COMMON" 'log_warn "hello warn"; log_error "hello error"' 2>&1 >/dev/null | strip_colour)"
log_err_stdout="$(src_run "$LIB_COMMON" 'log_warn "hello warn"; log_error "hello error"' 2>/dev/null)"
assert_rc "log-line-shape-warn-stderr" 0 "$(grep -qE "${LOG_SHAPE}WARN\] hello warn$" <<< "$log_err" && echo 0 || echo "1 (${log_err})")"
assert_rc "log-line-shape-error-stderr" 0 "$(grep -qE "${LOG_SHAPE}ERROR\] hello error$" <<< "$log_err" && echo 0 || echo "1 (${log_err})")"
assert_rc "log-warn-error-never-stdout" 0 "$([[ -z "$log_err_stdout" ]] && echo 0 || echo "1 (${log_err_stdout})")"

# =============================================================================================
# === (D) The environment root + content-addressed ConfigMaps (ADR-0038 devloop 1) =============
# =============================================================================================
# These cases RENDER with the REAL kubectl (its embedded kustomize), never a stub: a stubbed
# render would pass vacuously. kubectl is guaranteed in the devloop image
# (infra/devloop/Dockerfile) and on CI runners; absent, the render cases FAIL loudly here.
REAL_KUBECTL="$(command -v kubectl || true)"
if [[ -z "$REAL_KUBECTL" ]]; then
  FAIL=$((FAIL + 1))
  FAILURES+=("[render-kubectl-present] kubectl not on PATH — the (D) render cases cannot run; this is a FAIL, not a skip")
fi
ROOT_DIR="${REPO_ROOT}/infra/kubernetes/overlays/kind"
RWORK="${WORK}/render"
mkdir -p "$RWORK"
# A devloop-shaped kind config for the gateway cases: the REAL static file with every bind
# moved to the fixture gateway (what the helper renders for DT_HOST_GATEWAY_IP=10.1.2.3).
STATIC_KIND_CONFIG="${REPO_ROOT}/infra/kind/kind-config.yaml"
GW_KIND_CONFIG="${RWORK}/kind-config.gw.yaml"
sed 's/listenAddress: "127.0.0.1"/listenAddress: "10.1.2.3"/' "$STATIC_KIND_CONFIG" > "$GW_KIND_CONFIG"

# render <dir> <out-dir>: kustomize-render <dir> into <out-dir>.yaml and split it into one file
# per document (on the `---` separator kustomize emits), so documents compare byte-for-byte.
render() {
  local src="$1" out="$2"
  rm -rf "$out"; mkdir -p "$out"
  "$REAL_KUBECTL" kustomize "$src" > "${out}.yaml" || return 1
  awk -v d="$out" 'BEGIN{n=0; f=sprintf("%s/%04d", d, n)} /^---$/{close(f); n++; f=sprintf("%s/%04d", d, n); next} {print > f}' "${out}.yaml"
}
# doc_sums <split-dir>: sha256 of every document, sorted.
doc_sums() { local f; for f in "$1"/*; do [[ -f "$f" ]] && sha256sum < "$f" | cut -d' ' -f1; done | sort; }
# cm_names <split-dir>: ConfigMap metadata.name values, sorted.
cm_names() {
  local f
  for f in "$1"/*; do
    grep -q '^kind: ConfigMap$' "$f" && awk '/^metadata:/{m=1;next} /^[^ ]/{m=0} m&&/^  name: /{print $2}' "$f"
  done | sort
}
# kind_docs <split-dir> <kind>: concatenated documents of one kind (for identity checks).
kind_docs() { local f; for f in "$1"/*; do grep -q "^kind: $2\$" "$f" && cat "$f"; done; }

if [[ -n "$REAL_KUBECTL" ]]; then
  render "$ROOT_DIR" "${RWORK}/root"; root_rc=$?
  assert_rc "root-renders" 0 "$root_rc"
  assert_status "root-render-has-deployments" "kind: Deployment" "$(cat "${RWORK}/root.yaml")"
  root_sums="$(doc_sums "${RWORK}/root")"

  # --- (D1) Pre-applied sub-overlays are byte-identical SUBSETS of the root render ------------
  # deploy.sh applies postgres/redis/otel-collector ahead of the root for ordering only; if their
  # render ever differed from the root's, the root apply would flip those objects back and forth.
  # Non-empty + expected kind first, so "every doc of an empty set is in root" cannot pass.
  for pair in "postgres:StatefulSet" "redis:StatefulSet" "otel-collector:Deployment"; do
    sub="${pair%%:*}"; want_kind="${pair#*:}"
    render "${ROOT_DIR}/services/${sub}" "${RWORK}/sub-${sub}"; sub_rc=$?
    assert_rc "subset-${sub}-renders" 0 "$sub_rc"
    assert_status "subset-${sub}-nonempty-has-${want_kind}" "kind: ${want_kind}" "$(cat "${RWORK}/sub-${sub}.yaml")"
    missing="$(comm -23 <(doc_sums "${RWORK}/sub-${sub}") <(printf '%s\n' "$root_sums"))"
    if [[ -z "$missing" ]]; then PASS=$((PASS + 1)); else
      FAIL=$((FAIL + 1)); FAILURES+=("[subset-${sub}-in-root] a document of overlays/kind/services/${sub} is not byte-identical in the root render — the root apply would flip it"); fi
  done

  # The internal CA bundle is pre-applied too (ADR-0041: the migration Job verifies
  # PostgreSQL against it before the root is applied). It lives beside services/, so it
  # gets the same subset check on its own path.
  render "${ROOT_DIR}/internal-pki" "${RWORK}/sub-internal-pki"; sub_rc=$?
  assert_rc "subset-internal-pki-renders" 0 "$sub_rc"
  assert_status "subset-internal-pki-nonempty-has-Bundle" "kind: Bundle" "$(cat "${RWORK}/sub-internal-pki.yaml")"
  missing="$(comm -23 <(doc_sums "${RWORK}/sub-internal-pki") <(printf '%s\n' "$root_sums"))"
  if [[ -z "$missing" ]]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1)); FAILURES+=("[subset-internal-pki-in-root] a document of overlays/kind/internal-pki is not byte-identical in the root render — the root apply would flip it"); fi

  # --- (D2) The devloop wrapper: advertise values land, and ONLY those four ConfigMaps change --
  # Every render needs resolved content-tagged refs (ADR-0038 devloop 2); the fixture ref is
  # a well-formed sha tag, set for exactly the repos the root runs.
  TEST_TAG="sha-0123456789abcdef"
  SET_REFS='for r in $(root_repos); do IMAGE_REFS[$r]="$r:'"${TEST_TAG}"'"; done'
  RUN_RENDER='cache_renders; '"${SET_REFS}"'; render_env_overlay "${ARGS[0]}"'
  WRAP="${RWORK}/wrap"; mkdir -p "$WRAP"
  DT_HOST_GATEWAY_IP=10.1.2.3 MC_0_WEBTRANSPORT_PORT=24433 MC_1_WEBTRANSPORT_PORT=24435 \
    DT_KIND_CONFIG="$GW_KIND_CONFIG" src_run "$DEPLOY" "$RUN_RENDER" "$WRAP" >/dev/null 2>&1
  assert_rc "wrapper-renders" 0 $?
  render "$WRAP" "${RWORK}/wrapped"; assert_rc "wrapper-kustomize-builds" 0 $?
  wrapped="$(cat "${RWORK}/wrapped.yaml")"
  assert_status "wrapper-mc-0-advertise" "MC_WEBTRANSPORT_ADVERTISE_ADDRESS: https://10.1.2.3:24433" "$wrapped"
  assert_status "wrapper-mc-1-advertise" "MC_WEBTRANSPORT_ADVERTISE_ADDRESS: https://10.1.2.3:24435" "$wrapped"
  # Every MH slot ConfigMap carries ITS slot's address and host port, from the slot table
  # (mh_slot_table over the same kind config) — never a retyped K or port.
  gw_slots="$(DT_HOST_GATEWAY_IP=10.1.2.3 DT_KIND_CONFIG="$GW_KIND_CONFIG" src_run "$DEPLOY" 'mh_slot_table')"
  assert_rc "wrapper-slot-table-nonempty" 0 "$([[ "$(grep -c . <<< "$gw_slots")" -ge 2 ]] && echo 0 || echo "1 (${gw_slots})")"
  while IFS=' ' read -r k port addr; do
    assert_status "wrapper-mh-slot-${k}-advertise" "MH_WEBTRANSPORT_ADVERTISE_ADDRESS: ${addr}" "$wrapped"
    assert_status "wrapper-mh-slot-${k}-host-port" "MH_HOST_PORT: \"${port}\"" "$wrapped"
    assert_status "wrapper-mh-slot-${k}-labelled" "dark-tower.io/mh-slot: \"${k}\"" "$wrapped"
    assert_rc "wrapper-mh-slot-${k}-address-on-gateway" 0 "$([[ "$addr" == "https://10.1.2.3:${port}" ]] && echo 0 || echo "1 (${addr})")"
  done <<< "$gw_slots"
  # GC's RegisterMH endpoint allowlists (GC-2) land in the RENDERED gc-service-config, and the
  # GC Deployment references that merged generation. Every expectation is read from the
  # artifact that owns it in THIS run, never typed: hosts = the fixture gateway this case
  # built GW_KIND_CONFIG for; ports = the slot table's. (The internal gRPC endpoint has no
  # allowlist to render: ADR-0041.)
  # gc_allow_case <label> <render-dir> <gateway> <slot-rows> <kind-config>
  gc_allow_case() {
    local label="$1" rdir="$2" gw="$3" rows="$4" kcfg="$5" json cm data dep_refs want_ports key want got
    json="$(src_run "$DEPLOY" 'yaml_docs_to_json' < "${rdir}.yaml")"
    cm="$(jq -r 'select(.kind == "ConfigMap" and (.metadata.name | startswith("gc-service-config-"))) | .metadata.name' <<< "$json")"
    assert_rc "${label}-gc-config-exactly-one" 0 "$([[ "$(grep -c . <<< "$cm")" -eq 1 ]] && echo 0 || echo "1 (${cm})")"
    data="$(jq -c --arg n "$cm" 'select(.kind == "ConfigMap" and .metadata.name == $n) | .data' <<< "$json")"
    want_ports="$(awk '{print $2}' <<< "$rows" | sort -n -u | paste -sd, -)"
    # Input control: the expectation was actually read (non-empty, well-formed).
    assert_rc "${label}-gc-allow-expectations-read" 0 \
      "$([[ "$want_ports" =~ ^[0-9]+(,[0-9]+)+$ ]] && echo 0 || echo "1 (ports='${want_ports}')")"
    for key in GC_MH_WT_ALLOWED_HOSTS GC_MH_WT_ALLOWED_PORTS; do
      case "$key" in
        GC_MH_WT_ALLOWED_HOSTS) want="$gw" ;;
        GC_MH_WT_ALLOWED_PORTS) want="$want_ports" ;;
      esac
      got="$(jq -r --arg k "$key" '.[$k] // "<absent>"' <<< "$data")"
      assert_rc "${label}-gc-${key}" 0 "$([[ -n "$want" && "$got" == "$want" ]] && echo 0 || echo "1 (got '${got}', want '${want}')")"
    done
    # ADR-0041: the internal gRPC endpoint has no allowlist — no scheme, CIDR or port key
    # reaches GC (the dial verifies the MH service's certificate instead).
    assert_rc "${label}-gc-no-internal-endpoint-allowlist" 0 "$(jq -e 'keys | any(startswith("GC_MH_GRPC_ALLOWED"))' <<< "$data" >/dev/null && echo 1 || echo 0)"
    # A merge, not a replace: a base key survives (positive control on the base data).
    assert_rc "${label}-gc-config-base-keys-kept" 0 "$(jq -e '.BIND_ADDRESS // empty | length > 0' <<< "$data" >/dev/null && echo 0 || echo 1)"
    # The GC Deployment's configMapKeyRefs all name THIS generation (the merge rolls GC).
    dep_refs="$(jq -r 'select(.kind == "Deployment" and .metadata.name == "gc-service") | .spec.template.spec.containers[].env[]?.valueFrom.configMapKeyRef.name // empty' <<< "$json" | sort -u)"
    assert_rc "${label}-gc-deployment-refs-merged-config" 0 "$([[ -n "$cm" && "$dep_refs" == "$cm" ]] && echo 0 || echo "1 (refs='${dep_refs}' cm='${cm}')")"
  }
  gc_allow_case "wrapper" "${RWORK}/wrapped" "10.1.2.3" "$gw_slots" "$GW_KIND_CONFIG"
  # Exactly the two MC per-instance ConfigMaps and gc-service-config (the allowlist merge)
  # change (their hash) and the K slot ConfigMaps are added; every other ConfigMap name, e.g.
  # ac-service-config's, is unchanged, which is "rolls exactly those pods".
  changed="$(comm -3 <(cm_names "${RWORK}/root") <(cm_names "${RWORK}/wrapped") | tr -d '\t' \
    | sed -E 's/-[^-]+$//' | sort -u | tr '\n' ' ')"
  want_changed="$( { printf 'gc-service-config\nmc-0-config\nmc-1-config\n'; while IFS=' ' read -r k _ _; do printf 'mh-slot-%s-config\n' "$k"; done <<< "$gw_slots"; } | sort -u | tr '\n' ' ')"
  assert_rc "wrapper-changes-exactly-the-mc-instance-and-slot-configmaps" 0 \
    "$([[ "$changed" == "$want_changed" ]] && echo 0 || echo "1 (changed: ${changed}; want: ${want_changed})")"
  ac_root="$(cm_names "${RWORK}/root" | grep '^ac-service-config-')"
  assert_rc "wrapper-ac-config-present" 0 "$([[ -n "$ac_root" ]] && echo 0 || echo 1)"
  assert_status "wrapper-ac-config-hash-unchanged" "$ac_root" "$(cm_names "${RWORK}/wrapped")"
  # Security 2c: the wrapper must not touch Secrets.
  assert_rc "wrapper-secrets-identical" 0 \
    "$([[ "$(kind_docs "${RWORK}/root" Secret)" == "$(kind_docs "${RWORK}/wrapped" Secret)" ]] && echo 0 || echo 1)"
  # DRY N1: the wrapper's instance set is DERIVED; it must equal the per-instance generators
  # the root actually renders, so a new instance can never miss its override silently.
  inst_wrapper="$(src_run "$DEPLOY" 'advertise_instances' | tr '\n' ' ')"
  inst_root="$(cm_names "${RWORK}/root" | grep -E '^mc-[0-9]+-config-' | sed -E 's/-config-[^-]+$//' | sort | tr '\n' ' ')"
  assert_rc "wrapper-instances-equal-root-generators" 0 \
    "$([[ -n "$inst_root" && "$inst_wrapper" == "$inst_root" ]] && echo 0 || echo "1 (wrapper='${inst_wrapper}' root='${inst_root}')")"
  # Invalid inputs fail the render (the caller then refuses to apply anything).
  bad="$(DT_HOST_GATEWAY_IP=10.1.2.3 MC_0_WEBTRANSPORT_PORT=24433 MC_1_WEBTRANSPORT_PORT=70000 \
    DT_KIND_CONFIG="$GW_KIND_CONFIG" src_run "$DEPLOY" "$RUN_RENDER" "$WRAP" 2>&1)"; bad_rc=$?
  assert_rc "wrapper-bad-port-rejected" 1 "$bad_rc"
  assert_status "wrapper-bad-port-named" "MC_1_WEBTRANSPORT_PORT" "$bad"
  DT_HOST_GATEWAY_IP=10.1.2.3 DT_KIND_CONFIG="$GW_KIND_CONFIG" src_run "$DEPLOY" "$RUN_RENDER" "$WRAP" >/dev/null 2>&1
  assert_rc "wrapper-missing-port-rejected" 1 $?
  # A gateway the cluster was NOT built for: the slot table refuses (static file binds 127.0.0.1).
  bad="$(DT_HOST_GATEWAY_IP=10.1.2.3 MC_0_WEBTRANSPORT_PORT=24433 MC_1_WEBTRANSPORT_PORT=24435 \
    DT_KIND_CONFIG="$STATIC_KIND_CONFIG" src_run "$DEPLOY" "$RUN_RENDER" "$WRAP" 2>&1)"; bad_rc=$?
  assert_rc "wrapper-slot-gateway-mismatch-rejected" 1 "$bad_rc"
  assert_status "wrapper-slot-gateway-mismatch-named" "listenAddress 127.0.0.1 != DT_HOST_GATEWAY_IP 10.1.2.3" "$bad"

  # --- (D2b) Content-tagged images: the wrapper ALWAYS carries the tags (ADR-0038 §2) -------
  STATIC="${RWORK}/static"; mkdir -p "$STATIC"
  src_run -u DT_HOST_GATEWAY_IP -u DT_KIND_CONFIG "$DEPLOY" "$RUN_RENDER" "$STATIC" >/dev/null 2>&1
  assert_rc "static-wrapper-renders" 0 $?
  render "$STATIC" "${RWORK}/static-r"; assert_rc "static-wrapper-kustomize-builds" 0 $?
  static_r="$(cat "${RWORK}/static-r.yaml")"
  for repo in ac-service gc-service mc-service mh-service; do
    assert_status "wrapper-every-repo-tagged-${repo}" "image: localhost/${repo}:${TEST_TAG}" "$static_r"
  done
  # Nothing first-party may survive untagged — neither `:latest` nor the placeholder.
  assert_rc "wrapper-no-latest-survives" 0 "$(grep -q 'localhost/[a-z-]*:latest' <<< "$static_r" && echo 1 || echo 0)"
  assert_absent "wrapper-no-placeholder-survives" ":render-required" "$static_r"
  assert_rc "wrapper-no-latest-survives-gateway" 0 "$(grep -q 'localhost/[a-z-]*:latest' <<< "$wrapped" && echo 1 || echo 0)"
  assert_absent "wrapper-no-placeholder-survives-gateway" ":render-required" "$wrapped"
  # MC advertise merges only with a gateway: the static render carries none of them. Its ONE
  # merge is GC's allowlist (always rendered — the base ships those keys empty).
  static_k="$(cat "${STATIC}/kustomization.yaml")"
  assert_absent "wrapper-advertise-only-with-gateway" "MC_WEBTRANSPORT_ADVERTISE_ADDRESS" "$static_k"
  assert_rc "static-wrapper-only-merge-is-gc-allowlist" 0 \
    "$([[ "$(grep -c 'behavior: merge' <<< "$static_k")" -eq 1 ]] && grep -B2 'behavior: merge' <<< "$static_k" | grep -q 'name: gc-service-config$' && echo 0 || echo 1)"
  static_rows="$(src_run -u DT_HOST_GATEWAY_IP -u DT_KIND_CONFIG "$DEPLOY" 'mh_slot_table')"
  static_host="$(awk '/listenAddress:/ { gsub(/"/, "", $2); print $2 }' "$STATIC_KIND_CONFIG" | sort -u)"
  assert_rc "static-gc-allow-host-read" 0 "$([[ "$(grep -c . <<< "$static_host")" -eq 1 ]] && echo 0 || echo "1 (${static_host})")"
  gc_allow_case "static" "${RWORK}/static-r" "$static_host" "$static_rows" "$STATIC_KIND_CONFIG"
  # S4a: a Kind-loaded first-party image is never pulled.
  pull_policies="$(grep -A1 'image: localhost/' <<< "$static_r" | grep -o 'imagePullPolicy: [A-Za-z]*' | sort -u)"
  assert_rc "wrapper-pullpolicy-never" 0 "$([[ "$pull_policies" == "imagePullPolicy: Never" ]] && echo 0 || echo "1 (${pull_policies})")"
  # The repo set is DERIVED — exactly the four services + the migrations image.
  repos_out="$(src_run "$DEPLOY" 'cache_renders; first_party_repos' 2>/dev/null | tr '\n' ' ')"
  assert_rc "repos-derived-exact-set" 0 "$([[ "$repos_out" == "localhost/ac-service localhost/db-migrate localhost/gc-service localhost/mc-service localhost/mh-service " ]] && echo 0 || echo "1 (${repos_out})")"
  # A render with any root repo lacking a resolved ref refuses (never a placeholder apply).
  NOREF="${RWORK}/noref"; mkdir -p "$NOREF"
  out="$(src_run "$DEPLOY" 'cache_renders; IMAGE_REFS[localhost/ac-service]="localhost/ac-service:sha-0123456789abcdef"; render_env_overlay "${ARGS[0]}"' "$NOREF" 2>&1)"
  assert_rc "wrapper-missing-ref-refused" 1 "$?"
  assert_status "wrapper-missing-ref-named" "no content-tagged ref resolved for localhost/gc-service" "$out"

  # --- (D2c) The migration Job render (ADR-0038 §2 step 3) ------------------------------------
  RUN_JOB='render_migration_job "${ARGS[0]}" "${ARGS[1]}"'
  J1="${RWORK}/job1"; J2="${RWORK}/job2"; J3="${RWORK}/job3"; mkdir -p "$J1" "$J2" "$J3"
  name1="$(src_run "$DEPLOY" "$RUN_JOB" "$J1" "localhost/db-migrate:${TEST_TAG}" 2>/dev/null)"
  name2="$(src_run "$DEPLOY" "$RUN_JOB" "$J2" "localhost/db-migrate:${TEST_TAG}" 2>/dev/null)"
  name3="$(src_run "$DEPLOY" "$RUN_JOB" "$J3" "localhost/db-migrate:sha-fedcba9876543210" 2>/dev/null)"
  assert_rc "job-render-named-by-hash" 0 "$([[ "$name1" =~ ^db-migrate-[0-9a-f]{10}$ ]] && echo 0 || echo "1 (${name1})")"
  assert_rc "job-name-stable-when-unchanged" 0 "$([[ -n "$name1" && "$name1" == "$name2" ]] && echo 0 || echo 1)"
  assert_rc "job-name-changes-with-tag" 0 "$([[ -n "$name3" && "$name1" != "$name3" ]] && echo 0 || echo 1)"
  job_r="$("$REAL_KUBECTL" kustomize "$J1")"
  assert_status "job-render-carries-name" "name: ${name1}" "$job_r"
  assert_status "job-render-carries-tag" "image: localhost/db-migrate:${TEST_TAG}" "$job_r"
  assert_absent "job-render-no-placeholder" ":render-required" "$job_r"
  # S2: no literal credential — only secretKeyRefs into postgres-secret (positive control).
  # The needle is READ from the artifact that owns the value, never typed from memory: a
  # rotated password (or a new spelling) must still be what this looks for.
  pg_password="$(awk '/^  POSTGRES_PASSWORD:/{print $2}' "${REPO_ROOT}/infra/services/postgres/secret.yaml")"
  assert_rc "job-render-password-needle-read" 0 "$([[ -n "$pg_password" ]] && echo 0 || echo "1 (no POSTGRES_PASSWORD read from infra/services/postgres/secret.yaml)")"
  assert_absent "job-render-no-literal-password" "${pg_password:-<unread-password-needle>}" "$job_r"
  assert_absent "job-render-no-literal-user" "$(awk '/^  POSTGRES_USER:/{print "value: "$2}' "${REPO_ROOT}/infra/services/postgres/secret.yaml")" "$job_r"
  assert_rc "job-render-has-secretkeyref" 0 "$(grep -A3 'name: PGPASSWORD' <<< "$job_r" | grep -q 'key: POSTGRES_PASSWORD' && grep -A4 'name: PGPASSWORD' <<< "$job_r" | grep -q 'name: postgres-secret' && echo 0 || echo 1)"
  assert_absent "job-render-url-has-no-userinfo" "@postgres" "$(grep -A1 'name: DATABASE_URL' <<< "$job_r")"
  # ADR-0041 §5: the Job verifies PostgreSQL, against the CA bundle it mounts.
  assert_status "job-render-verify-full" "?sslmode=verify-full&sslrootcert=/etc/internal-ca/ca-bundle.pem" "$(grep -A1 'name: DATABASE_URL' <<< "$job_r")"
  assert_status "job-render-mounts-the-ca-bundle" "name: internal-ca-bundle" "$job_r"
  # A changed Job SPEC renames it too (immutable pod template): copy the tree, edit job.yaml.
  JCP="${RWORK}/jobcopy"; deploy_tree_copy "$JCP"
  sed -i 's/backoffLimit: 1/backoffLimit: 2/' "$JCP/infra/services/db-migrate/job.yaml"
  J4="${RWORK}/job4"; mkdir -p "$J4"
  name4="$(src_run "$JCP/infra/kind/scripts/deploy.sh" "$RUN_JOB" "$J4" "localhost/db-migrate:${TEST_TAG}" 2>/dev/null)"
  assert_rc "job-name-changes-with-spec" 0 "$([[ -n "$name4" && "$name1" != "$name4" ]] && echo 0 || echo "1 (${name1} vs ${name4})")"
  # A placeholder / :latest ref never renders a Job.
  src_run "$DEPLOY" "$RUN_JOB" "${RWORK}/job5" "localhost/db-migrate:latest" >/dev/null 2>&1
  assert_rc "job-render-rejects-latest" 1 $?
  # S3: the postgres ingress rule for the Job is ONE `from` element (AND), not two (OR).
  pg_np="$(awk '/app: db-migrate/{print NR}' "${REPO_ROOT}/infra/services/postgres/network-policy.yaml")"
  pg_from="$(awk -v t="$pg_np" 'NR<t && /^  - from:/{f=NR} NR<t && /^    - /{last=NR} END{print f" "last}' "${REPO_ROOT}/infra/services/postgres/network-policy.yaml")"
  assert_rc "postgres-ingress-db-migrate-single-from-element" 0 "$(sed -n "$(cut -d' ' -f1 <<< "$pg_from"),${pg_np}p" "${REPO_ROOT}/infra/services/postgres/network-policy.yaml" | grep -c '^    - ' | grep -qx 1 && echo 0 || echo 1)"

  # --- (D2d) The MH slot table + the ONE MH template (ADR-0039 §7) --------------------------
  # The slot marker has ONE spelling per language; they must be equal (the helper EMITS it,
  # deploy.sh PARSES it).
  rs_marker="$(sed -nE 's/^pub const MH_SLOT_MARKER: &str = "(.*)";$/\1/p' "${REPO_ROOT}/crates/devloop-helper/src/ports.rs")"
  sh_marker="$(src_run "$DEPLOY" 'printf "%s" "$MH_SLOT_MARKER"')"
  assert_rc "mh-slot-marker-rust-equals-bash" 0 "$([[ -n "$rs_marker" && "$rs_marker" == "$sh_marker" ]] && echo 0 || echo "1 (rust='${rs_marker}' bash='${sh_marker}')")"
  # K from its one home (ports.rs), never retyped here.
  rs_k="$(sed -nE 's/^ *pub const MH_SLOT_COUNT: u16 = ([0-9]+);$/\1/p' "${REPO_ROOT}/crates/devloop-helper/src/ports.rs")"
  static_slots="$(src_run -u DT_HOST_GATEWAY_IP -u DT_KIND_CONFIG "$DEPLOY" 'mh_slot_table' 2>&1)"; st_rc=$?
  assert_rc "mh-slot-table-static-rc" 0 "$st_rc"
  assert_rc "mh-slot-table-static-has-k-rows" 0 "$([[ -n "$rs_k" && "$(grep -c . <<< "$static_slots")" -eq "$rs_k" ]] && echo 0 || echo "1 (K=${rs_k}; rows: ${static_slots})")"
  while IFS=' ' read -r k port addr; do
    assert_rc "mh-slot-table-static-${k}-loopback-literal" 0 "$([[ "$addr" == "https://127.0.0.1:${port}" ]] && echo 0 || echo "1 (${addr})")"
    assert_status "mh-slot-table-static-${k}-port-mapped" "hostPort: ${port}" "$(cat "$STATIC_KIND_CONFIG")"
  done <<< "$static_slots"
  # Every malformed table fails loudly, each with its own message (+ the positive control above).
  slot_fixture() { local name="$1"; shift; sed "$@" "$STATIC_KIND_CONFIG" > "${RWORK}/kc-${name}.yaml"; printf '%s' "${RWORK}/kc-${name}.yaml"; }
  for c in \
    "zero-slots|/dt:mh-slot=/d|no MH slot mappings" \
    "placeholder|\$a \${MH_SLOT_PORT_MAPPINGS}|unsubstituted" \
    "duplicate-slot|s/dt:mh-slot=1$/dt:mh-slot=0/|duplicate slot 0" \
    "duplicate-port|s/: 4441$/: 4440/|duplicate slot port 4440" \
    "not-udp|/dt:mh-slot=0$/,/protocol/ s/protocol: UDP/protocol: TCP/|protocol is 'TCP', not UDP" \
    "node-port-differs|/dt:mh-slot=0$/,/protocol/ s/containerPort: 4440/containerPort: 4999/|containerPort 4999 != hostPort 4440" \
    "wildcard-bind|/dt:mh-slot=0$/,/protocol/ s/127.0.0.1/0.0.0.0/|is not a bound IPv4 address"; do
    IFS='|' read -r cname cexpr cmsg <<< "$c"
    cfile="$(slot_fixture "$cname" -e "$cexpr")"
    cout="$(DT_KIND_CONFIG="$cfile" src_run -u DT_HOST_GATEWAY_IP "$DEPLOY" 'mh_slot_table' 2>&1)"; crc=$?
    assert_rc "mh-slot-table-${cname}-rejected" 1 "$crc"
    assert_status "mh-slot-table-${cname}-named" "$cmsg" "$cout"
  done

  # The template, from the SAME wrapper render deploy applies (D2b's static wrapper).
  docs="$(src_run "$DEPLOY" 'render_env_root_json "${ARGS[0]}"' "$STATIC")"
  assert_rc "mh-template-render-json-nonempty" 0 "$([[ "$(grep -c . <<< "$docs")" -gt 10 ]] && echo 0 || echo 1)"
  tpl="$(jq -c 'select(.kind == "Deployment" and .metadata.name == "mh-template")' <<< "$docs")"
  assert_rc "mh-template-exactly-one" 0 "$([[ "$(grep -c . <<< "$tpl")" -eq 1 ]] && echo 0 || echo "1 ($(grep -c . <<< "$tpl"))")"
  # S1: the pod labels are a SUPERSET of the MH NetworkPolicy's podSelector, read from the
  # rendered policy (network-policy.yaml), non-empty, with a negative control.
  np_sel="$(jq -c 'select(.kind == "NetworkPolicy" and .metadata.name == "mh-service") | .spec.podSelector.matchLabels' <<< "$docs")"
  sel_ok() { jq -e --argjson sel "$1" '. as $t | ($sel | length) > 0 and all($sel | to_entries[]; $t.spec.template.metadata.labels[.key] == .value)' <<< "$2" >/dev/null; }
  assert_rc "mh-template-labels-cover-np-selector" 0 "$(sel_ok "$np_sel" "$tpl" && echo 0 || echo "1 (selector ${np_sel})")"
  assert_rc "mh-template-labels-np-negative-control" 1 "$(sel_ok "$np_sel" "$(jq -c 'del(.spec.template.metadata.labels.component)' <<< "$tpl")" && echo 0 || echo 1)"
  # The advertise ref fails closed: HARD (never optional) and pointing at the never-applied
  # placeholder generator.
  adv="$(jq -c '.spec.template.spec.containers[] | select(.name == "mh-service") | .env[] | select(.name == "MH_WEBTRANSPORT_ADVERTISE_ADDRESS") | .valueFrom.configMapKeyRef' <<< "$tpl")"
  assert_rc "mh-template-advertise-ref-hard" 0 "$(jq -e '(.optional // false) == false and (.name | startswith("mh-slot-template-config-")) and .key == "MH_WEBTRANSPORT_ADVERTISE_ADDRESS"' <<< "$adv" >/dev/null && echo 0 || echo "1 (${adv})")"
  # The apply set through deploy.sh's ONE derivation (env_root_apply_list — what apply_env_root applies).
  applied_set="$(src_run "$DEPLOY" 'env_root_apply_list' <<< "$docs" | jq -c '.items')"
  assert_rc "mh-template-not-applied" 0 "$(jq -e 'all(.[]; (.kind == "Deployment" and .metadata.name == "mh-template") | not)' <<< "$applied_set" >/dev/null && echo 0 || echo 1)"
  assert_rc "mh-template-placeholder-never-applied" 0 "$(jq -e --arg n "$(jq -r .name <<< "$adv")" 'all(.[]; .metadata.name != $n)' <<< "$applied_set" >/dev/null && echo 0 || echo 1)"
  assert_rc "mh-template-inputs-never-applied" 0 "$(jq -e 'all(.[]; ((.metadata.labels // {})["dark-tower.io/mh-template-input"] // "") != "true")' <<< "$applied_set" >/dev/null && echo 0 || echo 1)"
  assert_rc "mh-slot-configmaps-are-applied" 0 "$([[ "$(jq '[.[] | select(.kind == "ConfigMap" and ((.metadata.labels // {})["dark-tower.io/mh-slot"] // "") != "")] | length' <<< "$applied_set")" -eq "$rs_k" ]] && echo 0 || echo 1)"
  # S2: no hostPort in the template (the per-slot Service publishes the port), no hostNetwork.
  assert_rc "mh-template-no-hostport-no-hostnetwork" 0 "$(jq -e '([.. | objects | select(has("hostPort"))] | length) == 0 and (.spec.template.spec.hostNetwork // false) == false' <<< "$tpl" >/dev/null && echo 0 || echo 1)"
  assert_rc "mh-template-strategy-recreate" 0 "$([[ "$(jq -r .spec.strategy.type <<< "$tpl")" == Recreate ]] && echo 0 || echo 1)"
  # S5: refs only — no Secret material inlined.
  assert_absent "mh-template-no-pem" "BEGIN" "$tpl"
  # ADR-0041 §3: MH holds no client secret. Its credential to AC is a projected service
  # account token for the audience AC requires, and it gets no Kubernetes API token.
  assert_rc "mh-template-has-no-client-secret" 0 "$(jq -e '[.spec.template.spec.containers[].env[] | select(.name | test("CLIENT_(ID|SECRET)$"))] | length == 0' <<< "$tpl" >/dev/null && echo 0 || echo 1)"
  assert_rc "mh-template-assertion-token-is-projected" 0 "$(jq -e '.spec.template.spec.serviceAccountName == "mh-service" and .spec.template.spec.automountServiceAccountToken == false and ([.spec.template.spec.volumes[] | select(.name == "ac-client-assertion") | .projected.sources[].serviceAccountToken | select(.audience == "ac-service" and .path == "token")] | length == 1)' <<< "$tpl" >/dev/null && echo 0 || echo 1)"
  # S4: shareProcessNamespace is Kind-only test instrumentation: in the Kind template, absent
  # from the base render.
  assert_rc "mh-template-kind-shares-pid-namespace" 0 "$(jq -e '.spec.template.spec.shareProcessNamespace == true' <<< "$tpl" >/dev/null && echo 0 || echo 1)"
  base_mh="$("$REAL_KUBECTL" kustomize "${REPO_ROOT}/infra/services/mh-service")"
  assert_rc "mh-base-render-ok" 0 "$([[ "$base_mh" == *"name: mh-template"* ]] && echo 0 || echo 1)"
  assert_absent "mh-base-never-shares-pid-namespace" "shareProcessNamespace" "$base_mh"
  # One revision derivation, deterministic, label-valued.
  r1="$(src_run "$DEPLOY" 'mh_template_revision' <<< "$tpl")"; r2="$(src_run "$DEPLOY" 'mh_template_revision' <<< "$tpl")"
  assert_rc "mh-template-revision-deterministic" 0 "$([[ "$r1" =~ ^[0-9a-f]{16}$ && "$r1" == "$r2" ]] && echo 0 || echo "1 (${r1} ${r2})")"
  r3="$(src_run "$DEPLOY" 'mh_template_revision' <<< "$(jq -c '.spec.template.spec.terminationGracePeriodSeconds = 99' <<< "$tpl")")"
  assert_rc "mh-template-revision-changes-with-content" 0 "$([[ -n "$r3" && "$r3" != "$r1" ]] && echo 0 || echo 1)"

  # --- (D3) A data change changes ONLY its consumer's pod template ----------------------------
  # Copy infra/ (the root references bases by relative path), change one key in mc-0's
  # generator source, re-render: the only workload whose document differs must be mc-0.
  CP="${RWORK}/copy"; mkdir -p "$CP"; cp -r "${REPO_ROOT}/infra" "$CP/"
  sed -i -E 's#^(MC_WEBTRANSPORT_ADVERTISE_ADDRESS=).*#\1https://127.0.0.1:1#' "$CP/infra/services/mc-service/mc-0-config.env"
  render "$CP/infra/kubernetes/overlays/kind" "${RWORK}/mutated"; assert_rc "mutated-renders" 0 $?
  wl_changed=""
  for f in "${RWORK}/mutated"/*; do
    grep -qE '^kind: (Deployment|StatefulSet|DaemonSet)$' "$f" || continue
    if ! grep -qxF "$(sha256sum < "$f" | cut -d' ' -f1)" <<< "$root_sums"; then
      wl_changed+="$(awk '/^metadata:/{m=1;next} /^[^ ]/{m=0} m&&/^  name: /{print $2}' "$f") "
    fi
  done
  assert_rc "one-key-change-rolls-only-its-consumer" 0 \
    "$([[ "$wl_changed" == "mc-0 " ]] && echo 0 || echo "1 (changed workloads: '${wl_changed}')")"
fi

# --- (D4) apply_env_root: ONE apply path, ALWAYS the rendered wrapper ------------------------
# A PATH-stubbed kubectl models the cluster reads/writes the converge makes; `kustomize` passes
# through to the REAL kubectl (renders are never stubbed). Knobs (env):
#   STUB_DEPLOYED_TAG        tag every first-party workload runs (default sha-aaaaaaaaaaaaaaaa)
#   STUB_DEPLOYED_OVERRIDE   "<res>=<image>" — one workload runs <image> instead
#   STUB_GET_FAIL=1          workload/job `get` fails (an unreadable cluster)
#   STUB_JOBS                lines `<succeeded> <image>` for `get jobs -l app=db-migrate`
#   STUB_JOB_COND_INITIAL    the migration Job's condition before any apply ("" = absent)
#   STUB_JOB_COND_AFTER_APPLY  its condition once a migration wrapper is applied
#   STUB_ROLLOUT_FAIL        a `<kind>/<name>` whose `rollout status` fails
#   STUB_WAIT_FAIL           a `<kind>/<name>` whose `kubectl wait` fails
#   STUB_NODE_HAS            space-separated refs the Kind node already holds (crictl inspecti)
#   STUB_NODE_IMAGES         `crictl images` output in the node (IMAGE TAG ID lines)
#   STUB_NODE_PULL_FAIL=1    `crictl pull` in the node fails; STUB_NODE_PULL_INVISIBLE=1 it
#                            "succeeds" but the image is still not there (inspecti misses it)
#   STUB_RS_ROWS / STUB_CR_ROWS  `<revision> <owner> <image…>` rows for `get replicasets` /
#                            `get controllerrevisions` (the rollout history the prune keeps by)
#   STUB_APPLY_FAIL=root     the environment-root `apply -k` is rejected by the apiserver
#   STUB_KIND_LIST_FAIL=1    `kind get clusters` fails
#   STUB_READYZ_FAIL=1       the apiserver's `/readyz` does not answer (main's EXIT-trap probe)
#   STUB_KUSTOMIZE_FAIL=<dir>  `kubectl kustomize <dir>` fails (every other render is REAL)
#   STUB_ADMIN_SECRET        the `ac-bootstrap-admin` Secret: absent (kubectl NotFound) | no-secret
#                            (a key missing); default present (D4_ADMIN_ID / D4_ADMIN_SECRET)
#   STUB_GC_INTERVAL_MS / STUB_GC_MULTIPLIER   the two GC registry keys in the ConfigMap generation
#                            the gc-service Deployment references (default 10000 / 3: B = 30s)
#   STUB_GC_BOUND_UNSET=1    the gc-service Deployment sets neither key
# The `curl` stub below is AC and GC over HTTP (lib/ac-clients.sh's calling convention). Knobs:
#   STUB_GC_LISTED_SEQ       what `GET /api/v1/media-handlers/selectable` lists, per read: `|`
#                            separates reads, a space separates addresses; the k-th read returns
#                            the k-th entry, the last repeats (default: the two serving addresses)
#   STUB_GC_FAIL_READS="2 3" those GC reads get no HTTP response;  STUB_GC_DOWN=1  none does
#   STUB_GC_CODE             GC answers that status;  STUB_GC_BODY  that 200 body, verbatim
#   STUB_AC_DOWN=1           AC gives no HTTP response (curl exit 7)
#   STUB_AC_ADMIN_TOKEN_CODE / STUB_AC_CLIENT_TOKEN_CODE / STUB_AC_CREATE_CODE /
#   STUB_AC_NARROW_CODE / STUB_AC_REVOKE_CODE   that AC call answers the given status
#   STUB_AC_CREATED_EPHEMERAL=false   AC creates the client but does not mark it ephemeral
D4_ADMIN_ID="ac-bootstrap-admin"; D4_ADMIN_SECRET="d4-admin-secret-0123456789abcdef"
D4_ADMIN_TOKEN="d4.admin-token.aaaa"; D4_GC_TOKEN="d4.gc-token.bbbb"
D4_CLIENT_UUID="33333333-3333-4333-8333-333333333333"; D4_CLIENT_ID="44444444-4444-4444-8444-444444444444"
D4_CLIENT_SECRET="d4-client-secret-fedcba9876543210"
D4_BIN="${WORK}/d4bin"; mkdir -p "$D4_BIN"
cat > "${D4_BIN}/kubectl" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/kubectl.calls"
args=("\$@")
# Drop a leading --context <ctx>.
if [[ "\${args[0]:-}" == "--context" ]]; then args=("\${args[@]:2}"); fi
# Drop a leading -n <namespace> (lib/ac-clients.sh puts it before the verb).
if [[ "\${args[0]:-}" == "-n" ]]; then args=("\${args[@]:2}"); fi
case "\${args[0]:-}" in
  kustomize)
    [[ -n "\${STUB_KUSTOMIZE_FAIL:-}" && "\${args[1]%/}" == "\${STUB_KUSTOMIZE_FAIL%/}" ]] && { echo "kubectl stub: kustomize of \${args[1]} failed" >&2; exit 1; }
    exec "${REAL_KUBECTL:-/nonexistent-kubectl}" "\${args[@]}" ;;
  annotate)
    # deploy.sh's offline YAML->JSON (--local): no apiserver, so the REAL kubectl.
    exec "${REAL_KUBECTL:-/nonexistent-kubectl}" "\${args[@]}" ;;
  label)
    printf '%s\n' "\${args[*]}" >> "${MARK}/labelled"; exit 0 ;;
  apply)
    if [[ "\${args[1]:-}" == "-f" && "\${args[2]:-}" == "-" ]]; then
      body="\$(cat)"
      if [[ "\$(jq -r '.kind' <<< "\$body")" == "List" ]]; then
        printf '%s\n' "dt-env-root(stdin)" >> "${MARK}/applied"
        [[ "\${STUB_APPLY_FAIL:-}" != root ]] || { echo "kubectl stub: the apiserver rejected a manifest" >&2; exit 1; }
        printf '%s\n' "\$body" > "${MARK}/applied.root.json"
      elif [[ "\$(jq -r '.metadata.name' <<< "\$body")" == "mh-template" ]]; then
        printf '%s\n' "\$body" > "${MARK}/applied.mh-template.json"
        printf 'mh-template-written\n' >> "${MARK}/events"
      fi
      exit 0
    fi
    if [[ "\${args[1]:-}" == "-k" ]]; then
      d="\${args[2]}"; printf '%s\n' "\$d" >> "${MARK}/applied"
      if [[ -f "\$d/kustomization.yaml" ]]; then
        if grep -q 'render_migration_job' "\$d/kustomization.yaml"; then
          cp "\$d/kustomization.yaml" "${MARK}/applied.migration.yaml"
          printf '%s' "\${STUB_JOB_COND_AFTER_APPLY-Complete }" > "${MARK}/jobcond"
        elif grep -q 'render_env_overlay' "\$d/kustomization.yaml"; then
          [[ "\${STUB_APPLY_FAIL:-}" != root ]] || { echo "kubectl stub: the apiserver rejected a manifest" >&2; exit 1; }
          cp "\$d/kustomization.yaml" "${MARK}/applied.kustomization.yaml"
        fi
      fi
    fi
    exit 0 ;;
  delete)
    printf '%s\n' "\${args[*]}" >> "${MARK}/deleted"
    exit 0 ;;
  patch)
    printf '%s\n' "\${args[*]}" >> "${MARK}/patched"
    exit 0 ;;
  rollout)
    case "\${args[1]:-}" in
      restart) printf '%s\n' "\${args[2]}" >> "${MARK}/restarted"; exit 0 ;;
      status)
        printf 'rollout-status %s\n' "\${args[2]:-}" >> "${MARK}/events"
        [[ -n "\${STUB_ROLLOUT_FAIL:-}" && "\${args[2]:-}" == "\${STUB_ROLLOUT_FAIL}" ]] && { echo "kubectl stub: rollout of \${args[2]} timed out" >&2; exit 1; }
        exit 0 ;;
    esac ;;
  create)
    # deploy.sh builds the mh-template ConfigMap with an offline --dry-run=client create.
    [[ "\${args[1]:-}" == configmap ]] && exec "${REAL_KUBECTL:-/nonexistent-kubectl}" "\${args[@]}"
    exit 0 ;;
  wait)
    printf '%s\n' "\${args[*]}" >> "${MARK}/waits"
    [[ -n "\${STUB_WAIT_FAIL:-}" && "\${args[2]:-}" == "\${STUB_WAIT_FAIL}" ]] && { echo "kubectl stub: timed out waiting on \${args[2]}" >&2; exit 1; }
    exit 0 ;;
  describe) exit 0 ;;
  logs) printf 'Applied 20260322000001/migrate add participant tracking (postgres://darktower:hunter2@postgres:5432/x)\n'; exit 0 ;;
  exec) : > "${MARK}/ran.kubectl-exec"; exit 0 ;;
  get)
    if [[ "\${args[1]:-}" == secret && "\${args[2]:-}" == ac-bootstrap-admin ]]; then
      : > "${MARK}/ran.admin-secret-read"
      b64() { printf '%s' "\$1" | base64 | tr -d '\n'; }
      case "\${STUB_ADMIN_SECRET:-present}" in
        absent) echo 'Error from server (NotFound): secrets "ac-bootstrap-admin" not found' >&2; exit 1 ;;
        no-secret) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s"}}\n' "\$(b64 '${D4_ADMIN_ID}')" ;;
        *) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s","AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":"%s"}}\n' "\$(b64 '${D4_ADMIN_ID}')" "\$(b64 '${D4_ADMIN_SECRET}')" ;;
      esac
      exit 0
    fi
    # ADR-0041: the internal CA bundle host tooling verifies AC against.
    if [[ "\${args[1]:-}" == configmap && "\${args[2]:-}" == internal-ca-bundle ]]; then
      : > "${MARK}/ran.ca-bundle-read"
      [[ -z "\${STUB_CA_BUNDLE_ABSENT:-}" ]] || { echo 'Error from server (NotFound): configmaps "internal-ca-bundle" not found' >&2; exit 1; }
      printf -- '-----BEGIN CERTIFICATE-----\nRklYVFVSRQ==\n-----END CERTIFICATE-----\n'
      exit 0
    fi
    # The gc-service Deployment as JSON: its two registry keys come from one ConfigMap generation.
    if [[ "\${args[1]:-}" == deployment/gc-service && "\${args[*]: -2}" == "-o json" ]]; then
      if [[ -n "\${STUB_GC_BOUND_UNSET:-}" ]]; then echo '{"spec":{"template":{"spec":{"containers":[{"env":[]}]}}}}'; exit 0; fi
      jq -cn '{spec: {template: {spec: {containers: [{env: [
        {name: "OTHER", value: "x"},
        {name: "GC_MH_LOAD_REPORT_INTERVAL_MS", valueFrom: {configMapKeyRef: {name: "gc-service-config-stubgen", key: "GC_MH_LOAD_REPORT_INTERVAL_MS"}}},
        {name: "GC_MH_STALENESS_MULTIPLIER", valueFrom: {configMapKeyRef: {name: "gc-service-config-stubgen", key: "GC_MH_STALENESS_MULTIPLIER"}}}]}]}}}}'
      exit 0
    fi
    if [[ "\${args[1]:-}" == configmap && "\${args[2]:-}" == gc-service-config-stubgen ]]; then
      jq -cn --arg i "\${STUB_GC_INTERVAL_MS-10000}" --arg k "\${STUB_GC_MULTIPLIER-3}" \
        '{data: {GC_MH_LOAD_REPORT_INTERVAL_MS: \$i, GC_MH_STALENESS_MULTIPLIER: \$k}}'
      exit 0
    fi
    if [[ "\${args[1]:-}" == "--raw" ]]; then
      : > "${MARK}/ran.readyz"
      [[ -z "\${STUB_READYZ_FAIL:-}" ]] || { echo "kubectl stub: readyz timed out" >&2; exit 1; }
      [[ -z "\${STUB_READYZ_HANG:-}" ]] || { sleep 30; exit 0; }
      echo ok; exit 0
    fi
    # ADR-0041 §3: deploy.sh reads MC's Secret to see whether the retired client-secret key is still there.
    if [[ "\${args[1]:-}" == secret && "\${args[2]:-}" == mc-service-secrets ]]; then
      [[ -z "\${STUB_RETIRED_READ_FAIL:-}" ]] || { echo "kubectl stub: secret read failed" >&2; exit 1; }
      printf '%s' "\${STUB_RETIRED_KEY:-}"; exit 0
    fi
    [[ -n "\${STUB_GET_FAIL:-}" && "\${args[1]:-}" != "events" ]] && { echo "kubectl stub: get failed" >&2; exit 1; }
    case "\${args[1]:-}" in
      configmaps) printf '%b' "\${STUB_SLOT_CMS:-}"; exit 0 ;;
      configmap) [[ -n "\${STUB_MH_TEMPLATE_OLD:-}" ]] && cat "\${STUB_MH_TEMPLATE_OLD}"; exit 0 ;;
      jobs) printf '%b' "\${STUB_JOBS:-}"; exit 0 ;;
      job)
        if [[ -f "${MARK}/jobcond" ]]; then cat "${MARK}/jobcond"; else printf '%s' "\${STUB_JOB_COND_INITIAL:-}"; fi
        printf '\n'; exit 0 ;;
      events) exit 0 ;;
      pods)
        if [[ "\$*" == *"app=mh-service"* ]]; then
          [[ -z "\${STUB_MH_PODS_FAIL:-}" ]] || { echo "kubectl stub: pods read failed" >&2; exit 1; }
          printf '%b' "\${STUB_MH_POD_IMAGES:-}"; exit 0
        fi
        printf 'calico-node-x 1/1 Running\n'; exit 0 ;;
      replicasets) [[ -z "\${STUB_RS_FAIL:-}" ]] || { echo "kubectl stub: rs read failed" >&2; exit 1; }; printf '%b' "\${STUB_RS_ROWS:-}"; exit 0 ;;
      controllerrevisions) printf '%b' "\${STUB_CR_ROWS:-}"; exit 0 ;;
      */*)
        if [[ "\$*" == *go-template* ]]; then printf 'app=%s,' "\${args[1]#*/}"; exit 0; fi
        res="\${args[1]}"
        if [[ -n "\${STUB_DEPLOYED_OVERRIDE:-}" && "\${STUB_DEPLOYED_OVERRIDE%%=*}" == "\$res" ]]; then
          printf '%s\n' "\${STUB_DEPLOYED_OVERRIDE#*=}"; exit 0
        fi
        n="\${res#*/}"
        case "\$n" in
          ac-service|gc-service) svc="\$n" ;;
          mc-*) svc=mc-service ;;
          mh-*) svc=mh-service ;;
          *) printf 'thirdparty/image:1\n'; exit 0 ;;
        esac
        printf 'localhost/%s:%s\n' "\$svc" "\${STUB_DEPLOYED_TAG:-sha-aaaaaaaaaaaaaaaa}"; exit 0 ;;
    esac ;;
esac
echo "kubectl stub (D4): unmodelled invocation: \$*" >&2
exit 91
STUB
for tool in docker podman; do
  cat > "${D4_BIN}/${tool}" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/${tool}.calls"
case "\$1" in
  build)
    shift
    while [[ \$# -gt 0 ]]; do
      if [[ "\$1" == "--iidfile" ]]; then printf '%s' "\${STUB_IID-sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb}" > "\$2"; fi
      shift
    done ;;
  save) for a in "\$@"; do :; done; : > "\${a}" ;;
  image)
    # With STUB_LOCAL_IMAGES set, the local store holds exactly those image IDs.
    if [[ "\$2" == inspect && -n "\${STUB_LOCAL_IMAGES+x}" ]]; then
      for r in \${STUB_LOCAL_IMAGES}; do [[ "\$r" == "\${@: -1}" ]] && { echo "\$r"; exit 0; }; done
      exit 1
    fi ;;
  info)
    : > "${MARK}/ran.runtime-info"
    [[ "\${STUB_RUNTIME_INFO:-}" != fail ]] || exit 1
    [[ "\${STUB_RUNTIME_INFO:-}" != hang ]] || { sleep 30; exit 0; } ;;
  exec)
    # exec <node> crictl <verb> ...
    case "\$4" in
      inspecti) for r in \${STUB_NODE_HAS:-} \$(cat "${MARK}/node-pull" 2>/dev/null); do [[ "\$r" == "\${@: -1}" ]] && exit 0; done; exit 1 ;;
      pull)
        printf '%s\n' "\$5" >> "${MARK}/node-pull.calls"
        [[ -z "\${STUB_NODE_PULL_FAIL:-}" ]] || { echo "crictl stub: pull failed" >&2; exit 1; }
        [[ -n "\${STUB_NODE_PULL_INVISIBLE:-}" ]] || printf '%s\n' "\$5" >> "${MARK}/node-pull"
        exit 0 ;;
      images) printf '%b' "\${STUB_NODE_IMAGES:-}"; exit 0 ;;
      rmi) printf '%s\n' "\$5" >> "${MARK}/node-rmi"; exit 0 ;;
    esac ;;
esac
exit 0
STUB
done
cat > "${D4_BIN}/kind" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/kind.calls"
case "\$1 \$2" in
  "get clusters") [[ -z "\${STUB_KIND_LIST_FAIL:-}" ]] || exit 1; echo "d4cluster" ;;
  "get nodes") echo "d4cluster-control-plane" ;;
esac
exit 0
STUB
# The retired host path must never run: a PATH `sqlx` that records any call.
cat > "${D4_BIN}/sqlx" <<STUB
#!/usr/bin/env bash
: > "${MARK}/ran.host-sqlx"
exit 0
STUB
# AC and GC over HTTP, in lib/ac-clients.sh's calling convention: `-X <METHOD>`, the URL last,
# the Authorization header in the `-K <file>` curl config, the body on stdin, and the answer is
# `<body>\n<http code>`. Every admin call REQUIRES the admin bearer, GC the temporary client's.
# Records: curl.calls (`METHOD url`), curl.argv (whole argv), curl.bodies (`METHOD <stdin>`),
# gc.reads (one line per GC request), ac.revoked (credential ids DELETEd).
cat > "${D4_BIN}/curl" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/curl.argv"
method=GET; cfg=""; prev=""
for a in "\$@"; do
  [[ "\$prev" == "-X" ]] && method="\$a"
  [[ "\$prev" == "-K" ]] && cfg="\$(cat "\$a")"
  prev="\$a"
done
url="\${@: -1}"; path="/\${url#*://*/}"
body="\$(cat)"
printf '%s %s\n' "\$method" "\$url" >> "${MARK}/curl.calls"
printf '%s %s\n' "\$method" "\$body" >> "${MARK}/curl.bodies"
down() { echo "curl: (7) Failed to connect (stub)" >&2; exit 7; }
answer() { printf '%s\n%s' "\$2" "\$1"; exit 0; }
bearer() { [[ "\$cfg" == "header = \"Authorization: Bearer \$1\"" ]] || answer 401 '{"error":"unauthorized"}'; }
case "\$path" in
  /api/v1/media-handlers/*)
    printf '.\n' >> "${MARK}/gc.reads"; n="\$(grep -c . "${MARK}/gc.reads")"
    [[ -z "\${STUB_GC_DOWN:-}" ]] || down
    for k in \${STUB_GC_FAIL_READS:-}; do [[ "\$k" != "\$n" ]] || down; done
    [[ "\$method \$path" == "GET /api/v1/media-handlers/selectable" ]] || answer 404 '{}'
    [[ -z "\${STUB_GC_CODE:-}" ]] || answer "\${STUB_GC_CODE}" '{"error":"x"}'
    bearer '${D4_GC_TOKEN}'
    [[ -z "\${STUB_GC_BODY:-}" ]] || answer 200 "\${STUB_GC_BODY}"
    IFS='|' read -ra seq <<< "\${STUB_GC_LISTED_SEQ-https://127.0.0.1:4440 https://127.0.0.1:4441}"
    (( \${#seq[@]} > 0 )) || seq=("")
    i=\$(( n <= \${#seq[@]} ? n - 1 : \${#seq[@]} - 1 ))
    answer 200 "\$(jq -cn --arg l "\${seq[\$i]:-}" '{handlers: [\$l | split(" ")[] | select(. != "") | {handlerId: ("mh-" + .), webtransportEndpoint: .}]}')" ;;
esac
[[ -z "\${STUB_AC_DOWN:-}" ]] || down
case "\$method \$path" in
  "POST /api/v1/auth/service/token")
    if [[ "\$body" == '{"grantType":"client_credentials","clientId":"${D4_ADMIN_ID}","clientSecret":"${D4_ADMIN_SECRET}"}' ]]; then
      [[ -z "\${STUB_AC_ADMIN_TOKEN_CODE:-}" ]] || answer "\${STUB_AC_ADMIN_TOKEN_CODE}" '{"error":"x"}'
      answer 200 '{"accessToken":"${D4_ADMIN_TOKEN}","tokenType":"Bearer","expiresIn":900}'
    elif [[ "\$body" == '{"grantType":"client_credentials","clientId":"${D4_CLIENT_ID}","clientSecret":"${D4_CLIENT_SECRET}"}' ]]; then
      [[ -z "\${STUB_AC_CLIENT_TOKEN_CODE:-}" ]] || answer "\${STUB_AC_CLIENT_TOKEN_CODE}" '{"error":"x"}'
      answer 200 '{"accessToken":"${D4_GC_TOKEN}","tokenType":"Bearer","expiresIn":900}'
    fi
    answer 401 '{"error":"invalid_client"}' ;;
  "POST /api/v1/admin/clients")
    bearer '${D4_ADMIN_TOKEN}'
    [[ -z "\${STUB_AC_CREATE_CODE:-}" ]] || answer "\${STUB_AC_CREATE_CODE}" '{"error":"x"}'
    [[ "\$body" == '{"serviceType":"media-handler","ephemeral":true}' ]] || answer 400 '{"error":"bad_request"}'
    : > "${MARK}/ac.created"
    answer 200 '{"id":"${D4_CLIENT_UUID}","clientId":"${D4_CLIENT_ID}","clientSecret":"${D4_CLIENT_SECRET}","serviceType":"media-handler","scopes":["service.write.mc","service.write.gc"],"ephemeral":'"\${STUB_AC_CREATED_EPHEMERAL:-true}"'}' ;;
  "PUT /api/v1/admin/clients/${D4_CLIENT_UUID}")
    bearer '${D4_ADMIN_TOKEN}'
    [[ -z "\${STUB_AC_NARROW_CODE:-}" ]] || answer "\${STUB_AC_NARROW_CODE}" '{"error":"x"}'
    [[ "\$body" == '{"scopes":["service.write.gc"]}' ]] || answer 400 '{"error":"bad_request"}'
    answer 200 '{"id":"${D4_CLIENT_UUID}","clientId":"${D4_CLIENT_ID}","serviceType":"media-handler","scopes":["service.write.gc"],"isActive":true}' ;;
  "DELETE /api/v1/admin/clients/"*)
    bearer '${D4_ADMIN_TOKEN}'
    [[ -z "\${STUB_AC_REVOKE_CODE:-}" ]] || answer "\${STUB_AC_REVOKE_CODE}" '{"error":"x"}'
    printf '%s\n' "\${path##*/}" >> "${MARK}/ac.revoked"
    answer 200 '{"deleted":true}' ;;
esac
answer 404 '{"error":"not_found"}'
STUB
chmod +x "${D4_BIN}/kubectl" "${D4_BIN}/docker" "${D4_BIN}/podman" "${D4_BIN}/kind" "${D4_BIN}/sqlx" "${D4_BIN}/curl"
# A stateful mh.sh stub (deploy.sh's DT_MH_SH seam) speaking the --json contract: K=6 slots,
# baseline 2; the first <count> slots hold serving `baseline` MHs. Knobs:
#   STUB_MH_INITIAL=<n>        baseline MHs before this deploy (default 0)
#   STUB_MH_FAIL=<verb>:<tok>  that verb fails with mh.sh token <tok> (slot 3)
#   STUB_MH_BASELINE / STUB_MH_K  override B / K in `list`
#   STUB_MH_REPLACED=<json>    upgrade's `replaced` value (default [] = a no-op upgrade)
#   STUB_MH_EXTRA="<state>..." extra `manual`-owned slots after the baseline ones, in those states
#   STUB_MH_EXTRA_AFTER="<n>:<state>..."  from the n-th `list` call on, those states replace STUB_MH_EXTRA
#   STUB_MH_LIST_FAIL_CALLS="<n> <m>"     those `list` calls fail (mh.sh token kubectl-failed)
# Slot <i>'s address is https://127.0.0.1:<4440 + i>, whatever its state.
D4_MH="${D4_BIN}/mh.sh"
cat > "$D4_MH" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${MARK}/mh.calls"
printf 'mh.sh %s\n' "\$1" >> "${MARK}/events"
verb="\$1"
cnt="\$(cat "${MARK}/mh.count" 2>/dev/null || echo "\${STUB_MH_INITIAL:-0}")"
if [[ -n "\${STUB_MH_FAIL:-}" && "\${STUB_MH_FAIL%%:*}" == "\$verb" ]]; then
  printf '{"ok":false,"reason":"%s","slot":3,"detail":"stub"}\n' "\${STUB_MH_FAIL#*:}"
  echo "MH_RESULT STATUS=FAIL REASON=\${STUB_MH_FAIL#*:} SLOT=3" >&2
  exit 1
fi
case "\$verb" in
  list)
    printf '.\n' >> "${MARK}/mh.list.calls"; ln="\$(grep -c . "${MARK}/mh.list.calls")"
    for f in \${STUB_MH_LIST_FAIL_CALLS:-}; do
      [[ "\$f" != "\$ln" ]] || { echo '{"ok":false,"reason":"kubectl-failed","detail":"stub"}'; exit 1; }
    done
    extra="\${STUB_MH_EXTRA:-}"
    if [[ -n "\${STUB_MH_EXTRA_AFTER:-}" ]] && (( ln >= \${STUB_MH_EXTRA_AFTER%%:*} )); then extra="\${STUB_MH_EXTRA_AFTER#*:}"; fi
    jq -cn --argjson c "\$cnt" --argjson b "\${STUB_MH_BASELINE:-2}" --argjson k "\${STUB_MH_K:-6}" \
      --arg x "\$extra" \
      '(\$x | split(" ") | map(select(. != ""))) as \$ex |
       {ok:true, schema_version:1, template_revision:"r1", baseline:\$b,
        slots:[range(0;\$k) as \$i | {slot:\$i, address:"https://127.0.0.1:\(4440 + \$i)",
               state:(if \$i < \$c then "serving" elif \$i - \$c < (\$ex | length) then \$ex[\$i - \$c] else "free" end),
               owner:(if \$i < \$c then "baseline" elif \$i - \$c < (\$ex | length) then "manual" else null end), stale:false}]}' ;;
  up) echo \$((cnt + 1)) > "${MARK}/mh.count"; echo '{"ok":true,"created":true}' ;;
  drain) echo \$((cnt - 1)) > "${MARK}/mh.count"; echo '{"ok":true,"drained":true}' ;;
  upgrade) printf '{"ok":true,"replaced":%s}\n' "\${STUB_MH_REPLACED:-[]}" ;;
  *) echo '{"ok":true}' ;;
esac
STUB
chmod +x "$D4_MH"
# d4 <cmd...>: THE deploy-test environment — every deploy.sh invocation over the D4 stubs runs
# through it (dep, dstep, res, mig, the apply/contract cases, the hand-run main cases), so no
# vehicle can drift off the stub seal. <cmd> runs in a subshell with DT_HOST_GATEWAY_IP and
# DT_KIND_CONFIG unset (an ambient value must not leak in) and the D4 env exported. Per-call
# variation ONLY through these harness-named overrides (never an ambient name):
#   D4_PATH         replaces "${D4_BIN}:${PATH}" (a stubs-only PATH, or a fake clock in front)
#   D4_CLUSTER      DT_CLUSTER_NAME (default d4cluster)
#   D4_MIN_DISK_GB  DEVLOOP_MIN_DISK_GB (default 0: the disk guard never trips)
#   D4_GATEWAY / D4_KIND_CONFIG   set DT_HOST_GATEWAY_IP / DT_KIND_CONFIG (a devloop cluster)
# Stub knobs (STUB_*) and other deploy inputs are temporary assignments: `STUB_X=1 d4 …`.
d4() {
  ( unset DT_HOST_GATEWAY_IP DT_KIND_CONFIG
    [[ -z "${D4_GATEWAY:-}" ]] || export DT_HOST_GATEWAY_IP="$D4_GATEWAY"
    [[ -z "${D4_KIND_CONFIG:-}" ]] || export DT_KIND_CONFIG="$D4_KIND_CONFIG"
    export PATH="${D4_PATH:-${D4_BIN}:${PATH}}" TMPDIR="$RWORK" DT_CLUSTER_NAME="${D4_CLUSTER:-d4cluster}" \
      DEVLOOP_MIN_DISK_GB="${D4_MIN_DISK_GB:-0}" DT_JOB_POLL_SECONDS=0 DT_MH_SETTLE_POLL_SECONDS=0 \
      DT_MH_SH="$D4_MH"
    "$@" )
}
BUILT_TAG="sha-bbbbbbbbbbbbbbbb"
DEPLOYED_TAG="sha-aaaaaaaaaaaaaaaa"
D4_REFS='for r in $(root_repos); do IMAGE_REFS[$r]="$r:sha-0123456789abcdef"; done'
RUN_APPLY='cache_renders; '"${D4_REFS}"'; apply_env_root'

reset_marks
d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_rc "apply-root-plain-rc" 0 $?
assert_absent "apply-root-plain-never-the-bare-root" "$ROOT_DIR" "$(cat "${MARK}/applied" 2>/dev/null)"
assert_status "apply-root-plain-applied-the-tagged-wrapper" "localhost/mc-service:sha-0123456789abcdef" "$(cat "${MARK}/applied.root.json" 2>/dev/null)"
assert_absent "apply-root-plain-no-advertise-merge" "https://10.1.2.3:" "$(cat "${MARK}/applied.root.json" 2>/dev/null)"
# The retired grafana-sidecar RBAC delete is gone: every cluster is rebuilt by its first
# provision after ADR-0038 step 3 (no blueprint record), so nothing can carry that Role forward.
assert_no_marker "apply-root-deletes-nothing" "$MARK" "deleted"
assert_rc "apply-root-plain-tempdir-removed" 1 "$(compgen -G "${RWORK}/dt-env-root.*" >/dev/null && echo 0 || echo 1)"

reset_marks
D4_GATEWAY=10.1.2.3 MC_0_WEBTRANSPORT_PORT=24433 MC_1_WEBTRANSPORT_PORT=24435 D4_KIND_CONFIG="$GW_KIND_CONFIG" \
  d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_rc "apply-root-gateway-rc" 0 $?
assert_absent "apply-root-gateway-not-the-plain-root" "$ROOT_DIR" "$(cat "${MARK}/applied" 2>/dev/null)"
assert_status "apply-root-gateway-applied-the-wrapper" "https://10.1.2.3:24433" "$(cat "${MARK}/applied.root.json" 2>/dev/null)"
assert_status "apply-root-gateway-wrapper-tagged" "localhost/mc-service:sha-0123456789abcdef" "$(cat "${MARK}/applied.root.json" 2>/dev/null)"
assert_rc "apply-root-gateway-tempdir-removed" 1 "$(compgen -G "${RWORK}/dt-env-root.*" >/dev/null && echo 0 || echo 1)"

reset_marks
out="$(D4_GATEWAY=10.1.2.3 D4_KIND_CONFIG="$GW_KIND_CONFIG" d4 src_run "$DEPLOY" "$RUN_APPLY" 2>&1)"; rc=$?
assert_rc "apply-root-render-failure-aborts" 1 "$rc"
assert_no_marker "apply-root-render-failure-applies-nothing" "$MARK" "applied"
assert_status "apply-root-render-failure-says-no-fallback" "NOT applying" "$out"
assert_rc "apply-root-failure-tempdir-removed" 1 "$(compgen -G "${RWORK}/dt-env-root.*" >/dev/null && echo 0 || echo 1)"

# --- (D4b) deploy.sh PRODUCES exactly the interface mh.sh CONSUMES (mh-sh-contract.txt §4) ------
# Run the produced mh-template and slot ConfigMaps through mh.sh's OWN validators (sourced, not
# copied): proves the contract, not the spelling.
MH_SH_REAL="${REPO_ROOT}/infra/kind/scripts/mh.sh"
reset_marks
d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_rc "contract-apply-rc" 0 $?
assert_marker "contract-mh-template-written" "$MARK" "applied.mh-template.json"
tpl_verdict="$(src_run "$MH_SH_REAL" 'jq -c --arg port "$MH_WT_PORT_NAME" --arg env "$MH_ADDRESS_KEY" --arg lre "$MH_LABEL_VALUE_RE" "$(template_jq)" "${ARGS[0]}"' "${MARK}/applied.mh-template.json" 2>&1)"
assert_rc "contract-template-accepted-by-mh-sh" 0 "$(jq -e 'has("error") | not' <<< "$tpl_verdict" >/dev/null 2>&1 && echo 0 || echo "1 (${tpl_verdict:0:300})")"
fleet_b="$(sed -nE 's/^MH_BASELINE=([0-9]+)$/\1/p' "${ROOT_DIR}/services/mh-service/mh-fleet.env")"
assert_rc "contract-baseline-from-mh-fleet" 0 "$([[ -n "$fleet_b" && "$(jq -r '.baseline' <<< "$tpl_verdict" 2>/dev/null)" == "$fleet_b" ]] && echo 0 || echo "1 (fleet=${fleet_b})")"
jq -c --arg l dark-tower.io/mh-slot '{items: [.items[] | select(.kind == "ConfigMap" and ((.metadata.labels // {})[$l] // "") != "")]}' \
  "${MARK}/applied.root.json" > "${MARK}/slot-cms.json"
slots_verdict="$(src_run "$MH_SH_REAL" 'jq -c --arg ls "$MH_LABEL_SLOT" --arg ak "$MH_ADDRESS_KEY" --arg pk "$MH_HOST_PORT_KEY" --arg sre "$MH_SLOT_RE" "$(slots_jq)" "${ARGS[0]}"' "${MARK}/slot-cms.json" 2>&1)"
static_rows="$(src_run -u DT_HOST_GATEWAY_IP -u DT_KIND_CONFIG "$DEPLOY" 'mh_slot_table')"
assert_rc "contract-slots-accepted-by-mh-sh" 0 "$(jq -e 'type == "array" and length > 0' <<< "$slots_verdict" >/dev/null 2>&1 && echo 0 || echo "1 (${slots_verdict:0:300})")"
assert_rc "contract-slots-equal-the-slot-table" 0 "$([[ "$(jq -r '.[] | "\(.slot) \(.host_port) \(.address)"' <<< "$slots_verdict" 2>/dev/null)" == "$static_rows" ]] && echo 0 || echo 1)"
# A placeholder name reaching a pod is impossible: the applied set never carries it.
assert_absent "contract-placeholder-not-applied" "mh-slot-template-config" "$(jq -c '.items[].metadata.name' "${MARK}/applied.root.json")"
# previous_images: a CHANGED revision records the replaced template's images; the same
# revision carries the recorded set forward.
old_rev="$(jq -r '.data.revision' "${MARK}/applied.mh-template.json")"
jq -c '.data.revision = "0000000000000000" | .data["deployment.json"] = ({spec:{template:{spec:{containers:[{image:"localhost/mh-service:sha-dddddddddddddddd"}]}}}} | tojson)' \
  "${MARK}/applied.mh-template.json" > "${WORK}/old-tpl-changed.json"
reset_marks
STUB_MH_TEMPLATE_OLD="${WORK}/old-tpl-changed.json" d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_rc "contract-prev-images-on-change" 0 "$([[ "$(jq -r '.data.previous_images' "${MARK}/applied.mh-template.json" 2>/dev/null)" == "localhost/mh-service:sha-dddddddddddddddd" ]] && echo 0 || echo 1)"
jq -c --arg r "$old_rev" '.data.revision = $r | .data.previous_images = "localhost/mh-service:sha-eeeeeeeeeeeeeeee"' \
  "${MARK}/applied.mh-template.json" > "${WORK}/old-tpl-same.json"
reset_marks
STUB_MH_TEMPLATE_OLD="${WORK}/old-tpl-same.json" d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_rc "contract-prev-images-carried-forward" 0 "$([[ "$(jq -r '.data.previous_images' "${MARK}/applied.mh-template.json" 2>/dev/null)" == "localhost/mh-service:sha-eeeeeeeeeeeeeeee" ]] && echo 0 || echo 1)"
# A superseded slot generation is UN-LABELLED (mh.sh would see a duplicate), never deleted.
cur_slot_cms="$(jq -r --arg l dark-tower.io/mh-slot '.items[] | select(.kind == "ConfigMap" and ((.metadata.labels // {})[$l] // "") != "") | .metadata.name' "${MARK}/applied.root.json" 2>/dev/null)"
assert_rc "contract-current-slot-cms-known" 0 "$([[ -n "$cur_slot_cms" ]] && echo 0 || echo 1)"
reset_marks
STUB_SLOT_CMS="mh-slot-0-config-oldgen1234\n$(printf '%s\\n' $cur_slot_cms)" d4 src_run "$DEPLOY" "$RUN_APPLY" >/dev/null 2>&1
assert_status "contract-stale-slot-cm-unlabelled" "label configmap mh-slot-0-config-oldgen1234 -n dark-tower dark-tower.io/mh-slot-" "$(cat "${MARK}/labelled" 2>/dev/null)"
for cm in $cur_slot_cms; do
  assert_absent "contract-current-slot-cm-kept-labelled-${cm%-*}" "configmap ${cm} " "$(cat "${MARK}/labelled" 2>/dev/null)"
done
assert_no_marker "contract-stale-slot-cm-never-deleted" "$MARK" "deleted"

# --- (D5) content_tag: the ONE tag derivation (pure) -------------------------------------------
ct() { src_run "$DEPLOY" 'content_tag "${ARGS[0]}"' "$1" 2>/dev/null; }
hex_a="$(printf 'a%.0s' {1..64})"
id_a="sha256:${hex_a}"; id_b="sha256:${hex_a:0:15}b${hex_a:16}"
ta1="$(ct "$id_a")"; ta2="$(ct "$id_a")"; tb="$(ct "$id_b")"
assert_rc "content-tag-same-id-same-tag" 0 "$([[ -n "$ta1" && "$ta1" == "$ta2" ]] && echo 0 || echo 1)"
assert_rc "content-tag-different-id-different-tag" 0 "$([[ -n "$tb" && "$ta1" != "$tb" ]] && echo 0 || echo "1 (${ta1} ${tb})")"
assert_rc "content-tag-shape" 0 "$([[ "$ta1" == "sha-aaaaaaaaaaaaaaaa" ]] && echo 0 || echo "1 (${ta1})")"
assert_rc "content-tag-accepts-bare-id" 0 "$([[ "$(ct "$hex_a")" == "$ta1" ]] && echo 0 || echo 1)"
ct "sha256:not-hex" >/dev/null; assert_rc "content-tag-rejects-non-sha256" 1 $?
ct "" >/dev/null; assert_rc "content-tag-rejects-empty" 1 $?
ct "sha256:abc123" >/dev/null; assert_rc "content-tag-rejects-short" 1 $?

# A derivation called before cache_renders fails LOUDLY, naming the render (never printing it),
# and first_party_repos does not mask it behind the other render's repos.
out="$(src_run "$DEPLOY" 'first_party_repos' 2>&1)"; rc=$?
assert_rc "cache-unprimed-first-party-repos-fails" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "cache-unprimed-names-the-render" "the root render is not cached" "$out"
assert_absent "cache-unprimed-never-prints-the-render" "kind: " "$out"
out="$(src_run "$DEPLOY" 'env_root_workloads' 2>&1)"; rc=$?
assert_rc "cache-unprimed-env-root-workloads-fails" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
out="$(src_run "$DEPLOY" 'cache_renders; first_party_repos' 2>&1)"; rc=$?
assert_rc "cache-primed-first-party-repos-rc" 0 "$rc"
assert_status "cache-primed-first-party-repos-derives" "localhost/db-migrate" "$out"

# --- (D6) Ref resolution: every ref is the one BUILT this run; the deployed one is remembered --
# deploy builds every first-party image, so there is no deployed-ref fallback (the retired
# IMAGE_UNRESOLVED path). The pre-converge ref is still READ — it is the previous generation the
# prune keeps — and an unreadable cluster fails with its own token.
RUN_RES='cache_renders; for r in $(first_party_repos); do [[ "$r" == "${SKIP_REPO:-}" ]] || BUILT_REFS[$r]="$r:'"${BUILT_TAG:-sha-bbbbbbbbbbbbbbbb}"'"; done; resolve_image_refs || exit 1; for r in "${!IMAGE_REFS[@]}"; do echo "$r=${IMAGE_REFS[$r]} prev=${DEPLOYED_REFS[$r]:-none}"; done | sort'
res() { d4 src_run "$DEPLOY" "$RUN_RES" 2>&1; }
JOBS_OK="1 localhost/db-migrate:${DEPLOYED_TAG}\n"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" res)"; rc=$?
assert_rc "resolve-rc" 0 "$rc"
assert_status "resolve-uses-built" "localhost/gc-service=localhost/gc-service:${BUILT_TAG} prev=localhost/gc-service:${DEPLOYED_TAG}" "$out"
assert_status "resolve-remembers-deployed-migration-job" "localhost/db-migrate=localhost/db-migrate:${BUILT_TAG} prev=localhost/db-migrate:${DEPLOYED_TAG}" "$out"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_DEPLOYED_TAG=latest res)"; rc=$?
assert_rc "resolve-deployed-latest-not-remembered-rc" 0 "$rc"
assert_status "resolve-deployed-latest-not-remembered" "localhost/ac-service=localhost/ac-service:${BUILT_TAG} prev=none" "$out"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" SKIP_REPO=localhost/mh-service res)"; rc=$?
assert_rc "resolve-unbuilt-repo-is-a-defect" 1 "$rc"
assert_status "resolve-unbuilt-repo-says-defect" "was not built in this run" "$out"
assert_absent "resolve-no-image-unresolved-left" "IMAGE_UNRESOLVED" "$(grep -v '^[[:space:]]*#' "$DEPLOY")"
reset_marks
out="$(STUB_GET_FAIL=1 res)"; rc=$?
assert_rc "resolve-kubectl-read-failure-rc" 1 "$rc"
assert_status "resolve-kubectl-read-failure-distinct" "REASON=image-ref-read-failed" "$out"

# --- (D7) run_migration_job: fails LOUDLY; an unchanged set is a no-op -----------------------
RUN_MIG='IMAGE_REFS[localhost/db-migrate]="localhost/db-migrate:'"${DEPLOYED_TAG}"'"; run_migration_job'
mig() { d4 src_run "${1:-$DEPLOY}" "$RUN_MIG" 2>&1; }
reset_marks
out="$(mig)"; rc=$?
assert_rc "migrate-complete-rc0" 0 "$rc"
assert_status "migrate-applies-the-job-wrapper" "render_migration_job" "$(cat "${MARK}/applied.migration.yaml" 2>/dev/null)"
assert_status "migrate-success-log-printed" "Applied 20260322000001" "$out"
assert_status "migrate-success-says-applied" "Migrations applied (job/db-migrate-" "$out"
assert_status "migrate-log-redacts-userinfo" "postgres://<redacted>@postgres" "$out"
assert_absent "migrate-log-no-password" "hunter2" "$out"
mig_name="$(grep -o 'value: db-migrate-[0-9a-f]*' "${MARK}/applied.migration.yaml" 2>/dev/null | cut -d' ' -f2)"
assert_rc "migrate-name-captured" 0 "$([[ -n "$mig_name" ]] && echo 0 || echo 1)"
# The interim Succeeded-pod delete is GONE (ADR-0038 step 3): the pod and its logs stay with
# their Job. Positive control: the stubbed kubectl was reached for the Job itself.
assert_absent "migrate-no-succeeded-pod-delete" "delete pods" "$(cat "${MARK}/deleted" 2>/dev/null)"
assert_status "migrate-stub-reached-the-job" "get job db-migrate-" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_status "migrate-prune-excludes-current" "metadata.name!=${mig_name}" "$(grep '^delete jobs' "${MARK}/deleted" 2>/dev/null)"
assert_rc "migrate-prune-never-current" 0 "$(grep '^delete job' "${MARK}/deleted" 2>/dev/null | grep -v "metadata.name!=" | grep -q "${mig_name:-NONE}" && echo 1 || echo 0)"
assert_rc "migrate-tempdir-removed" 1 "$(compgen -G "${RWORK}/dt-migrate.*" >/dev/null && echo 0 || echo 1)"

reset_marks
out="$(STUB_JOB_COND_AFTER_APPLY="Failed BackoffLimitExceeded" mig)"; rc=$?
assert_rc "migrate-failed-rc" 1 "$rc"
assert_rc "migrate-failed-token" 0 "$(grep -Eq '^MIGRATION_FAILURE: job/db-migrate-[0-9a-f]+ failed \(reason=BackoffLimitExceeded\) REASON=migration-failed' <<< "$out" && echo 0 || echo "1 (${out})")"
assert_status "migrate-failed-logs-all-attempts" "--all-containers --prefix --tail=-1" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_status "migrate-failed-logs-dumped" "Applied 20260322000001" "$out"
assert_absent "migrate-failed-log-no-password" "hunter2" "$out"
assert_status "migrate-failed-names-checksum-remedy" "previously applied but has been modified" "$out"
assert_no_marker "migrate-failed-deletes-nothing" "$MARK" "deleted"

# The Job's OWN deadline ends as Failed/DeadlineExceeded — the common timeout path. It is a
# timeout, not a SQL failure: timeout token + unreachable/not-loaded advice, never migration-failed.
reset_marks
out="$(STUB_JOB_COND_AFTER_APPLY="Failed DeadlineExceeded" mig)"; rc=$?
assert_rc "migrate-deadline-exceeded-rc" 1 "$rc"
assert_rc "migrate-deadline-exceeded-is-timeout" 0 "$(grep -Eq '^MIGRATION_FAILURE: .*reason=DeadlineExceeded.* REASON=migration-timeout' <<< "$out" && echo 0 || echo "1 (${out})")"
assert_absent "migrate-deadline-exceeded-not-failed-token" "REASON=migration-failed" "$out"
assert_absent "migrate-deadline-exceeded-not-sqlx-advice" "carry sqlx's error" "$out"
assert_status "migrate-deadline-exceeded-hint" "ErrImageNeverPull" "$out"

# The derived wait: a copy of the tree with a 1s activeDeadlineSeconds and a 0s margin.
MCP="${RWORK}/migcopy"; rm -rf "$MCP"; deploy_tree_copy "$MCP"
sed -i 's/activeDeadlineSeconds: 300/activeDeadlineSeconds: 1/' "$MCP/infra/services/db-migrate/job.yaml"
reset_marks
out="$(STUB_JOB_COND_AFTER_APPLY="" DT_JOB_WAIT_MARGIN_SECONDS=0 mig "$MCP/infra/kind/scripts/deploy.sh")"; rc=$?
assert_rc "migrate-timeout-rc" 1 "$rc"
assert_rc "migrate-timeout-distinct-token" 0 "$(grep -Eq '^MIGRATION_FAILURE: .* REASON=migration-timeout' <<< "$out" && echo 0 || echo "1 (${out})")"
assert_absent "migrate-timeout-not-the-failed-token" "REASON=migration-failed" "$out"
assert_status "migrate-deadline-derived" "within 1s (activeDeadlineSeconds 1 + 0s" "$out"
sed -i '/activeDeadlineSeconds/d' "$MCP/infra/services/db-migrate/job.yaml"
reset_marks
out="$(mig "$MCP/infra/kind/scripts/deploy.sh")"; rc=$?
assert_rc "migrate-no-deadline-fails" 1 "$rc"
assert_status "migrate-no-deadline-says-so" "no activeDeadlineSeconds" "$out"
assert_no_marker "migrate-no-deadline-applies-nothing" "$MARK" "applied"

reset_marks
out="$(STUB_JOB_COND_INITIAL="Failed BackoffLimitExceeded" mig)"; rc=$?
assert_rc "migrate-existing-failed-retried-rc" 0 "$rc"
assert_status "migrate-existing-failed-deleted" "delete job db-migrate-" "$(cat "${MARK}/deleted" 2>/dev/null)"
assert_status "migrate-existing-failed-recreated" "render_migration_job" "$(cat "${MARK}/applied.migration.yaml" 2>/dev/null)"

reset_marks
out="$(STUB_JOB_COND_INITIAL="Complete " mig)"; rc=$?
assert_rc "migrate-existing-complete-noop-rc" 0 "$rc"
assert_no_marker "migrate-existing-complete-no-apply" "$MARK" "applied"
assert_absent "migrate-existing-complete-no-job-delete" "delete job db-migrate-" "$(cat "${MARK}/deleted" 2>/dev/null)"
assert_status "migrate-existing-complete-condition-read" "get job db-migrate-" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_status "migrate-existing-complete-says-so" "Migrations unchanged (job/db-migrate-" "$out"
assert_absent "migrate-existing-complete-never-claims-applied" "Migrations applied" "$out"
assert_rc "migrate-existing-complete-no-log-dump" 0 "$(grep -Eq '(^| )logs ' "${MARK}/kubectl.calls" 2>/dev/null && echo 1 || echo 0)"
assert_absent "migrate-existing-complete-no-pod-delete" "delete pods" "$(cat "${MARK}/deleted" 2>/dev/null)"
assert_status "migrate-existing-complete-still-prunes-older" "metadata.name!=db-migrate-" "$(cat "${MARK}/deleted" 2>/dev/null)"

# --- (D8) deploy.sh main: every run builds everything, applies the one root, restarts nothing --
# main() runs SOURCED with check_blueprint overridden (the guard itself is pinned just below with
# a stubbed provision.sh) — a harness-side override, not a production seam.
# The (P) rule holds here too: a whole converge (dep) ONLY where the assertion is main's
# orchestration (step order, a stop point, the EXIT trap); one step's behaviour goes through
# dstep. Every dep counts against E2E_BUDGET (beside src_run).
builds() { grep '^build ' "${MARK}/podman.calls" 2>/dev/null | grep -o 'infra/docker/[a-z-]*/Dockerfile' | sort | tr '\n' ' '; }
RUN_DEPLOY='check_blueprint() { : > "'"${MARK}"'/ran.blueprint-check"; }; main'
dep() { d4 src_run "$DEPLOY" "$RUN_DEPLOY" 2>&1; }

# dstep <fn> [args...]: ONE deploy.sh step the way main runs it — the real __deploy_exit_trap,
# `step <fn>` under the sourced script's set -e, in d4 — the deploy twin of (P)'s ptrap. The
# cases below that exercise ONE step (the MH pool, the removed-MH settle, the MH prune, the
# debug-image preload) call it; a whole converge (dep) is for main's orchestration only (the
# e2e run budget). What main would have produced upstream is SEEDED, never re-derived:
#   - the render cache (main runs cache_renders before any step): ROOT_RENDER,
#     MIGRATE_BASE_RENDER and RENDERS_CACHED, from files deploy.sh's OWN cache_renders wrote
#     once (below). These are deploy.sh internals; the read-back control turns a rename of
#     any of them into a loud failure.
#   - DSTEP_IMAGE_REFS="<repo>=<ref> ..." -> IMAGE_REFS (what resolve_image_refs sets).
#   - every run is BOUNDED (src_run -t; DSTEP_TIMEOUT, default 60s): a step that never returns
#     (e.g. a settle wait whose deadline check broke) fails its case instead of hanging Layer 3.
# The real hand-offs these seeds stand in for are asserted by the kept e2e cases (deploy-rc).
DSTEP_SEED_ROOT="${RWORK}/dstep-seed-root.yaml"
DSTEP_SEED_MIGRATE="${RWORK}/dstep-seed-migrate-base.yaml"
DSTEP_SEED='ROOT_RENDER="$(<"'"${DSTEP_SEED_ROOT}"'")"; MIGRATE_BASE_RENDER="$(<"'"${DSTEP_SEED_MIGRATE}"'")"; RENDERS_CACHED=true; for kv in ${DSTEP_IMAGE_REFS:-}; do IMAGE_REFS["${kv%%=*}"]="${kv#*=}"; done; '
dstep() {
  d4 src_run -t "${DSTEP_TIMEOUT:-60}" "$DEPLOY" "${DSTEP_SEED}"'trap __deploy_exit_trap EXIT; step "${ARGS[@]}"' "$@" 2>&1
}
reset_marks
d4 src_run "$DEPLOY" 'cache_renders; cached_render root > "${ARGS[0]}"; cached_render migrate-base > "${ARGS[1]}"' \
  "$DSTEP_SEED_ROOT" "$DSTEP_SEED_MIGRATE" >/dev/null 2>&1
assert_rc "dstep-seed-written-by-cache-renders" 0 $?
assert_status "dstep-seed-root-nonempty" "kind: Deployment" "$(cat "$DSTEP_SEED_ROOT" 2>/dev/null)"
assert_status "dstep-seed-migrate-base-nonempty" "kind: Job" "$(cat "$DSTEP_SEED_MIGRATE" 2>/dev/null)"
# Read-back control: a seeded step sees EXACTLY what cache_renders cached. A renamed internal
# (ROOT_RENDER, MIGRATE_BASE_RENDER, RENDERS_CACHED) leaves the seed unread and fails here.
for r in "root|${DSTEP_SEED_ROOT}" "migrate-base|${DSTEP_SEED_MIGRATE}"; do
  got="$(dstep cached_render "${r%%|*}")"
  assert_rc "dstep-seed-${r%%|*}-reads-back" 0 "$([[ -s "${r#*|}" && "$got" == "$(<"${r#*|}")" ]] && echo 0 || echo "1 (${#got} bytes read back)")"
done

# A fake clock for the settle-wait DEADLINE cases: `date +%s` advances 1s per read, so the wait
# reaches its deadline after a fixed number of polls instead of spinning on the wall clock. Its
# own dir under $WORK, put in front of PATH ONLY by those cases (D4_PATH); every other form
# execs the real date by the absolute path captured here (never a PATH lookup: no recursion).
# The counter lives under $MARK (reset per case).
CLOCK_BIN="${WORK}/fakeclock"; mkdir -p "$CLOCK_BIN"
REAL_DATE="$(command -v date)"
assert_rc "fake-clock-real-date-resolved" 0 "$([[ "$REAL_DATE" == /* && "$REAL_DATE" != "${CLOCK_BIN}/"* ]] && echo 0 || echo "1 (${REAL_DATE})")"
cat > "${CLOCK_BIN}/date" <<STUB
#!/usr/bin/env bash
if [[ "\$*" == "+%s" ]]; then
  n="\$(cat "${MARK}/fake-clock" 2>/dev/null || echo 1000000000)"
  echo "\$((n + 1))" > "${MARK}/fake-clock"; echo "\$n"; exit 0
fi
exec "${REAL_DATE}" "\$@"
STUB
chmod +x "${CLOCK_BIN}/date"
# The D4 PATH with the fake clock in front, for D4_PATH= on exactly the deadline cases.
FAKE_CLOCK_PATH="${CLOCK_BIN}:${D4_BIN}:${PATH}"
ALL_DOCKERFILES="infra/docker/ac-service/Dockerfile infra/docker/db-migrate/Dockerfile infra/docker/gc-service/Dockerfile infra/docker/mc-service/Dockerfile infra/docker/mh-service/Dockerfile "
reset_marks
GC_NODE_IMAGES="IMAGE TAG ID\nlocalhost/gc-service ${BUILT_TAG} x\nlocalhost/gc-service ${DEPLOYED_TAG} y\nlocalhost/gc-service sha-cccccccccccccccc z\nlocalhost/mc-service ${BUILT_TAG} w\n"
# gc-service's rollout history: current (BUILT), previous (DEPLOYED), older (cccc).
GC_RS_ROWS="3 gc-service localhost/gc-service:${BUILT_TAG}\n2 gc-service localhost/gc-service:${DEPLOYED_TAG}\n1 gc-service localhost/gc-service:sha-cccccccccccccccc\n"
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$GC_NODE_IMAGES" STUB_RS_ROWS="$GC_RS_ROWS" dep)"; rc=$?
assert_rc "deploy-rc" 0 "$rc"
assert_marker "deploy-runs-the-blueprint-check" "$MARK" "ran.blueprint-check"
assert_rc "deploy-builds-every-repo" 0 "$([[ "$(builds)" == "$ALL_DOCKERFILES" ]] && echo 0 || echo "1 ($(builds))")"
assert_status "deploy-db-migrate-gets-sqlx-version" "SQLX_CLI_VERSION=" "$(cat "${MARK}/podman.calls" 2>/dev/null)"
# EVERY image build carries the reader's RUST_VERSION (none of the Dockerfiles has a default), and
# every SERVICE build its CARGO_CHEF_VERSION — counted per build line against the Dockerfile set,
# so one hit cannot satisfy it and a build path that bypasses image_build_args trips it.
D8_RUST="$(src_run "${REPO_ROOT}/infra/lib/rust-toolchain.sh" 'rust_toolchain_version "${ARGS[0]}"' "${REPO_ROOT}/rust-toolchain.toml")"
d8_builds="$(grep -c '^build ' "${MARK}/podman.calls" 2>/dev/null)"
d8_rust="$(grep '^build ' "${MARK}/podman.calls" 2>/dev/null | grep -c -- "--build-arg RUST_VERSION=${D8_RUST} ")"
d8_chef="$(grep '^build ' "${MARK}/podman.calls" 2>/dev/null | grep -- '-service/Dockerfile' | grep -c -- '--build-arg CARGO_CHEF_VERSION=[0-9]')"
d8_files="$(wc -w <<< "$ALL_DOCKERFILES")"
assert_rc "deploy-every-build-gets-rust-version" 0 "$([[ -n "$D8_RUST" && "$d8_builds" -eq "$d8_files" && "$d8_rust" -eq "$d8_files" ]] && echo 0 || echo "1 (builds=${d8_builds} with-rust=${d8_rust} dockerfiles=${d8_files} rust=${D8_RUST})")"
assert_rc "deploy-every-service-build-gets-cargo-chef" 0 "$([[ "$d8_chef" -eq $((d8_files - 1)) ]] && echo 0 || echo "1 (${d8_chef} service builds with CARGO_CHEF_VERSION)")"
assert_status "deploy-tags-by-content" "tag sha256:bbbb" "$(cat "${MARK}/podman.calls" 2>/dev/null)"
# ONE render of the environment root per converge (cache_renders): the derivations read the
# snapshot, never re-render it (the stub logs every kubectl call; kustomize passes through).
root_renders="$(grep -cE "^kustomize ${ROOT_DIR}/?\$" "${MARK}/kubectl.calls" 2>/dev/null)"
assert_rc "deploy-renders-the-root-once" 0 "$([[ "$root_renders" == 1 ]] && echo 0 || echo "1 (${root_renders} root renders)")"
assert_status "deploy-root-carries-built-tags" "localhost/mc-service:${BUILT_TAG}" "$(cat "${MARK}/applied.root.json" 2>/dev/null)"
assert_no_marker "deploy-restarts-nothing" "$MARK" "restarted"
assert_status "deploy-runs-the-migration-job" "render_migration_job" "$(cat "${MARK}/applied.migration.yaml" 2>/dev/null)"
assert_marker "deploy-seeds-after-migrations" "$MARK" "ran.kubectl-exec"
assert_status "deploy-waits-for-every-root-workload" "statefulset/redis" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
# The collector pre-apply (and its rollout wait) precedes the root apply.
applied_order="$(tr '\n' ' ' < "${MARK}/applied" 2>/dev/null)"
assert_rc "deploy-collector-before-root" 0 "$([[ "$applied_order" =~ services/otel-collector/.*dt-env-root ]] && echo 0 || echo "1 (${applied_order})")"
# Loaded into Kind (the node held none of the built refs).
assert_status "deploy-loads-missing-refs" "save localhost/gc-service:${BUILT_TAG}" "$(cat "${MARK}/podman.calls" 2>/dev/null)"
# Prune keeps TWO generations (this deploy's + the previous one) and evicts only older refs.
assert_status "prune-evicts-older-from-node" "localhost/gc-service:sha-cccccccccccccccc" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
assert_status "prune-evicts-older-from-host" "rmi localhost/gc-service:sha-cccccccccccccccc" "$(cat "${MARK}/podman.calls" 2>/dev/null)"
assert_absent "prune-keeps-previous-generation" "${DEPLOYED_TAG}" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
assert_absent "prune-keeps-current" "${BUILT_TAG}" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
assert_no_marker "deploy-host-sqlx-never-invoked" "$MARK" "ran.host-sqlx"
# PostgreSQL and Redis are waited on by `rollout status`, never a label-selector pod wait
# (which matches the OLD Ready pod on a warm cluster).
assert_status "deploy-postgres-rollout-status" "rollout status statefulset/postgres" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_status "deploy-redis-rollout-status" "rollout status statefulset/redis" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
assert_absent "deploy-no-label-selector-pod-wait" "wait --for=condition=Ready pod -l app=postgres" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
# The MH pool converge runs AFTER every root workload is waited on: upgrade, then top up to B.
assert_rc "deploy-mh-pool-upgrade-then-top-up" 0 "$([[ "$(grep -oE '^(upgrade|up)' "${MARK}/mh.calls" 2>/dev/null | tr '\n' ' ')" == "upgrade up up " ]] && echo 0 || echo "1 ($(tr '\n' ';' < "${MARK}/mh.calls" 2>/dev/null))")"
assert_status "deploy-mh-pool-top-up-owner-baseline" "up --owner baseline --json" "$(cat "${MARK}/mh.calls" 2>/dev/null)"
assert_status "deploy-mh-pool-reported" "MH pool: 2 baseline MHs serving" "$out"
# The hand-offs the dstep pool cases stand in for, from ONE ordered events log the stubs share:
# the MH template is WRITTEN (apply_env_root) and every root workload's rollout is WAITED ON
# (wait_for_env_root) before the pool's first mh.sh call.
ev_line() { grep -n -m1 "$1" "${MARK}/events" 2>/dev/null | cut -d: -f1; }
d8_first_mh="$(ev_line '^mh\.sh ')"; d8_tpl="$(ev_line '^mh-template-written$')"
d8_last_wait="$(grep -n '^rollout-status ' "${MARK}/events" 2>/dev/null | tail -n1 | cut -d: -f1)"
assert_rc "deploy-writes-mh-template-before-pool" 0 "$([[ -n "$d8_tpl" && -n "$d8_first_mh" ]] && (( d8_tpl < d8_first_mh )) && echo 0 || echo "1 (template line ${d8_tpl:-none}, first mh.sh line ${d8_first_mh:-none})")"
assert_rc "deploy-mh-pool-after-root-wait" 0 "$([[ -n "$d8_last_wait" && -n "$d8_first_mh" ]] && (( d8_last_wait < d8_first_mh )) && echo 0 || echo "1 (last rollout wait line ${d8_last_wait:-none}, first mh.sh line ${d8_first_mh:-none})")"
# The MH template is never waited on as a root workload (it is never applied).
assert_absent "deploy-never-waits-on-mh-template" "rollout status deployment/mh-template" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"

# UNCHANGED redeploy (ops F1): current == what ran before (B), rollout history still names A
# as previous. A must be KEPT (it is what `rollout undo` reaches); only older refs go.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_DEPLOYED_TAG="${BUILT_TAG}" STUB_NODE_IMAGES="$GC_NODE_IMAGES" STUB_RS_ROWS="$GC_RS_ROWS" dep)"; rc=$?
assert_rc "prune-unchanged-redeploy-rc" 0 "$rc"
assert_absent "prune-unchanged-redeploy-keeps-rollback-target" "${DEPLOYED_TAG}" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
assert_status "prune-unchanged-redeploy-evicts-only-older" "localhost/gc-service:sha-cccccccccccccccc" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
# An unreadable rollout history never evicts (hygiene must not delete on uncertainty).
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$GC_NODE_IMAGES" STUB_RS_ROWS="$GC_RS_ROWS" STUB_RS_FAIL=1 dep)"; rc=$?
assert_rc "prune-history-unreadable-deploy-still-ok" 0 "$rc"
assert_status "prune-history-unreadable-warns" "PRUNE_WARN REASON=image-prune-failed REF=- WHERE=history" "$out"
assert_absent "prune-history-unreadable-evicts-nothing-of-gc" "localhost/gc-service" "$(cat "${MARK}/node-rmi" 2>/dev/null)"

# The relay regex Layer 7 uses, EXTRACTED from scripts/layer7.sh (never a copy).
L7_RE="$(sed -nE 's/^ *grep -m1 -oE "\$\{prefix\} (.*)" <<<"\$DC_WRITE_OUT".*/\1/p' "${REPO_ROOT}/scripts/layer7.sh")"
L7_REASON_SED="$(sed -nE "s/^ *reason=\"\\\$\(sed -E '(.*)' <<<\"\\\$line\"\)\"$/\1/p" "${REPO_ROOT}/scripts/layer7.sh")"
assert_rc "mh-pool-layer7-relay-regex-extracted" 0 "$([[ -n "$L7_RE" && -n "$L7_REASON_SED" ]] && echo 0 || echo "1 (re='${L7_RE}' sed='${L7_REASON_SED}')")"
# --- (D8b) The MH pool converge: B baseline MHs, every mh.sh failure mapped by the ONE table ----
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_MH_INITIAL=2 dstep converge_mh_pool)"; rc=$?
assert_rc "mh-pool-already-at-baseline-rc" 0 "$rc"
assert_absent "mh-pool-already-at-baseline-no-up" "up --owner" "$(cat "${MARK}/mh.calls" 2>/dev/null)"
# Positive control for the no-wait assertion below: upgrade WAS issued (and replaced nothing).
assert_status "mh-pool-already-at-baseline-upgrade-issued" "upgrade --json" "$(cat "${MARK}/mh.calls" 2>/dev/null)"
# A converge that removed NO MH asks AC and GC nothing (no Secret read, no HTTP request).
assert_no_marker "mh-pool-noop-converge-no-gc-wait" "$MARK" "curl.calls"
assert_no_marker "mh-pool-noop-converge-no-secret-read" "$MARK" "ran.admin-secret-read"
# --- (D8c) A REMOVED MH must be unselectable in GC before deploy returns -----------------------
# The wait asks GC's own `GET /api/v1/media-handlers/selectable` (never a metric) with a token
# for a client it creates through AC's admin API and revokes when the wait ends.
#
# settle [VAR=value ...]: converge a pool that must drain one MH (3 serving, B=2: slot 2 goes)
# with those stub knobs / harness overrides, into $out and $rc. Everything the run printed and
# every argv / request body it produced is ALSO appended to the D8C_* files, for the
# secret-discipline checks at the end of this block (reset_marks wipes the per-case records).
D8C_OUT="${WORK}/d8c.outputs"; D8C_ARGV="${WORK}/d8c.argv"; D8C_BODIES="${WORK}/d8c.bodies"
: > "$D8C_OUT"; : > "$D8C_ARGV"; : > "$D8C_BODIES"
settle() {
  reset_marks
  out="$(for kv in "$@"; do export "${kv?}"; done; STUB_JOBS="$JOBS_OK" STUB_MH_INITIAL="${STUB_MH_INITIAL:-3}" dstep converge_mh_pool)"; rc=$?
  printf '%s\n' "$out" >> "$D8C_OUT"
  cat "${MARK}/curl.argv" "${MARK}/kubectl.calls" "${MARK}/mh.calls" >> "$D8C_ARGV" 2>/dev/null
  cat "${MARK}/curl.bodies" >> "$D8C_BODIES" 2>/dev/null
}
gc_reads() { grep -c . "${MARK}/gc.reads" 2>/dev/null || echo 0; }
# 0 iff the temporary client was revoked exactly once (the stub records every DELETEd id).
revoked_once() { [[ "$(cat "${MARK}/ac.revoked" 2>/dev/null)" == "$D4_CLIENT_UUID" ]] && echo 0 || echo "1 (revoked: '$(tr '\n' ' ' < "${MARK}/ac.revoked" 2>/dev/null)')"; }
# The addresses of the stub pool: the two that keep serving, and the drained slot's.
D8C_SERVING="https://127.0.0.1:4440 https://127.0.0.1:4441"; D8C_REMOVED="https://127.0.0.1:4442"
# Where deploy must find AC and GC: the host port the kind config publishes each Service's
# `http` nodePort on — extracted INDEPENDENTLY here (overlay nodeport.yaml, then the kind config).
host_url_of() {  # <service dir> <kind config>
  local np hp la scheme
  # The NodePort port's NAME is its scheme (deploy.sh:service_host_url).
  scheme="$(sed -nE 's/^ *- name: (https?)$/\1/p' "${ROOT_DIR}/services/$1/nodeport.yaml")"
  np="$(awk '/- name: http/ {h = 1} h && /nodePort:/ {print $2; exit}' "${ROOT_DIR}/services/$1/nodeport.yaml")"
  hp="$(grep -A3 -E "^ *- containerPort: ${np}\$" "$2" | sed -nE 's/^ *hostPort: *([0-9]+)$/\1/p')"
  la="$(grep -A3 -E "^ *- containerPort: ${np}\$" "$2" | sed -nE 's/^ *listenAddress: *"([0-9.]+)"$/\1/p')"
  printf '%s://%s:%s' "$scheme" "$la" "$hp"
}
D8C_AC="$(host_url_of ac-service "$STATIC_KIND_CONFIG")"; D8C_GC="$(host_url_of gc-service "$STATIC_KIND_CONFIG")"
assert_rc "mh-removed-fixture-urls-extracted" 0 "$([[ "$D8C_AC" =~ ^https://127\.0\.0\.1:[0-9]+$ && "$D8C_GC" =~ ^https://127\.0\.0\.1:[0-9]+$ && "$D8C_AC" != "$D8C_GC" ]] && echo 0 || echo "1 (ac='${D8C_AC}' gc='${D8C_GC}')")"
# One poll on the fake clock: B = 1s (deadline = first clock read + 1), bounded like every dstep.
D8C_ONE_POLL=(STUB_GC_INTERVAL_MS=1000 STUB_GC_MULTIPLIER=1 "D4_PATH=${FAKE_CLOCK_PATH}" DSTEP_TIMEOUT=10)
D8C_TOKEN_LINE="DEPLOY_FAILED REASON=mh-removed-still-selectable MH_TOKEN=- SLOT=- WORKLOADS=deployment/gc-service"

# Shrink (drain one). GC lists the drained MH's address for two reads, then no longer: the wait
# polls until it is gone, and the temporary client is revoked.
settle "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}|${D8C_SERVING} ${D8C_REMOVED}|${D8C_SERVING}"
assert_rc "mh-pool-above-baseline-rc" 0 "$rc"
assert_status "mh-pool-above-baseline-drains-highest" "drain 2 --owner baseline --json" "$(cat "${MARK}/mh.calls" 2>/dev/null)"
# B from the ConfigMap generation the gc-service Deployment references (stub: 3 x 10000 ms).
assert_status "mh-removed-shrink-waits" "Waiting for GC to stop listing the 1 removed MH(s) as selectable (serving MH addresses: ${D8C_SERVING}; at most 30s)" "$out"
assert_status "mh-removed-shrink-settles" "GC lists no removed MH as selectable." "$out"
assert_rc "mh-removed-shrink-polled-until-settled" 0 "$([[ "$(gc_reads)" -eq 3 ]] && echo 0 || echo "1 (reads=$(gc_reads))")"
assert_rc "mh-removed-shrink-client-revoked" 0 "$(revoked_once)"
assert_status "mh-removed-shrink-revocation-logged" "Revoked the temporary AC client ${D4_CLIENT_UUID}." "$out"
# Settles at the FIRST read when GC already lists only serving MHs (the normal case: the removed
# MH reported DRAINING). The whole exchange, in order, at the derived addresses: admin token,
# create, narrow, the client's token, ONE GC read, revoke.
settle
assert_rc "mh-removed-first-read-rc" 0 "$rc"
# AC and GC are https (ADR-0041): curl is given the SERVICE name in the URL (what the
# certificate is verified for), the forwarded address in --connect-to, and the CA bundle.
D8C_AC_TLS="https://ac-service.dark-tower.svc.cluster.local:${D8C_AC##*:}"
D8C_GC_TLS="https://gc-service.dark-tower.svc.cluster.local:${D8C_GC##*:}"
want_calls="POST ${D8C_AC_TLS}/api/v1/auth/service/token
POST ${D8C_AC_TLS}/api/v1/admin/clients
PUT ${D8C_AC_TLS}/api/v1/admin/clients/${D4_CLIENT_UUID}
POST ${D8C_AC_TLS}/api/v1/auth/service/token
GET ${D8C_GC_TLS}/api/v1/media-handlers/selectable
DELETE ${D8C_AC_TLS}/api/v1/admin/clients/${D4_CLIENT_UUID}"
assert_rc "mh-removed-first-read-exact-exchange" 0 "$([[ "$(cat "${MARK}/curl.calls" 2>/dev/null)" == "$want_calls" ]] && echo 0 || echo "1 ($(tr '\n' ';' < "${MARK}/curl.calls" 2>/dev/null))")"
# Every AC call is verified: the bundle, and the address the service name is dialled at.
assert_rc "mh-removed-ac-calls-verified-for-the-service" 5 "$(grep -c -- "--cacert /dev/fd/[0-9]* --connect-to ac-service.dark-tower.svc.cluster.local:${D8C_AC##*:}:${D8C_AC#https://} ${D8C_AC_TLS}/" "${MARK}/curl.argv" 2>/dev/null)"
assert_rc "mh-removed-gc-call-verified-for-the-service" 1 "$(grep -c -- "--cacert /dev/fd/[0-9]* --connect-to gc-service.dark-tower.svc.cluster.local:${D8C_GC##*:}:${D8C_GC#https://} ${D8C_GC_TLS}/" "${MARK}/curl.argv" 2>/dev/null)"
# The client is an EPHEMERAL media-handler narrowed to exactly GC's fleet-read scope (the stub
# refuses any other create/narrow body with a 400, which would fail the wait).
assert_status "mh-removed-client-type" 'POST {"serviceType":"media-handler","ephemeral":true}' "$(cat "${MARK}/curl.bodies" 2>/dev/null)"
assert_status "mh-removed-client-narrowed" 'PUT {"scopes":["service.write.gc"]}' "$(cat "${MARK}/curl.bodies" 2>/dev/null)"
# No bundle = no AC call at all (never an unverified one): the wait fails naming it.
settle STUB_CA_BUNDLE_ABSENT=1
assert_rc "mh-removed-no-bundle-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "mh-removed-no-bundle-named" "could not read the internal CA bundle (ConfigMap dark-tower/internal-ca-bundle, key ca-bundle.pem)" "$out"
assert_rc "mh-removed-no-bundle-no-request" 0 "$(cat "${MARK}/curl.calls" 2>/dev/null | grep -c . || true)"
assert_marker "mh-removed-secret-read-from-cluster" "$MARK" "ran.admin-secret-read"
assert_status "mh-removed-secret-read-is-the-shared-reader" "-n dark-tower get secret ac-bootstrap-admin -o json" "$(cat "${MARK}/kubectl.calls" 2>/dev/null)"
# No metric is read: not through the apiserver proxy, not anywhere.
assert_absent "mh-removed-no-metrics-read" "/metrics" "$(cat "${MARK}/kubectl.calls" "${MARK}/curl.calls" 2>/dev/null)"
# GC listing NOTHING is not a removed MH being listed (the predicate is about strays only).
settle "STUB_GC_LISTED_SEQ="
assert_rc "mh-removed-empty-list-settles" 0 "$rc"
# The ceiling is B = multiplier x interval from the deployed ConfigMap, rounded UP to a second.
settle STUB_GC_INTERVAL_MS=5000 STUB_GC_MULTIPLIER=7
assert_status "mh-removed-bound-from-configmap" "at most 35s)" "$out"
settle STUB_GC_INTERVAL_MS=1500 STUB_GC_MULTIPLIER=1
assert_status "mh-removed-bound-rounded-up" "at most 2s)" "$out"
# Upgrade that replaced an MH also waits (its old MH is the removed one).
STUB_MH_INITIAL=2 settle 'STUB_MH_REPLACED=[{"old":0,"new":2}]'
assert_rc "mh-removed-upgrade-rc" 0 "$rc"
assert_status "mh-removed-upgrade-waits" "Waiting for GC to stop listing the 1 removed MH(s) as selectable" "$out"
assert_marker "mh-removed-upgrade-asked-gc" "$MARK" "gc.reads"
# The allowed set is the `serving` slots ONLY: an address held by a draining (or starting) slot
# is not a serving MH's, so GC still listing it is a failure.
settle "STUB_MH_EXTRA=starting draining" "STUB_GC_LISTED_SEQ=${D8C_SERVING} https://127.0.0.1:4443" "${D8C_ONE_POLL[@]}"
assert_status "mh-removed-serving-only-set" "(serving MH addresses: ${D8C_SERVING}; at most 1s)" "$out"
assert_status "mh-removed-draining-slot-address-is-a-stray" "it still lists https://127.0.0.1:4443, which no serving MH holds" "$out"

# The pool is RE-READ on every poll, never judged against the converge's snapshot. Slot 2 is
# `starting` when the wait begins (list calls 1-4 are the converge's, 5 the wait's first) and GC
# already lists its address: a stray on the first poll, a serving MH's on the second (list call
# 6 shows it serving) — the wait converges instead of failing at B.
settle "STUB_MH_EXTRA=starting" "STUB_MH_EXTRA_AFTER=6:serving" "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}"
assert_rc "mh-removed-late-serving-converges-rc" 0 "$rc"
assert_status "mh-removed-late-serving-not-in-first-set" "(serving MH addresses: ${D8C_SERVING}; at most 30s)" "$out"
assert_rc "mh-removed-late-serving-second-poll" 0 "$([[ "$(gc_reads)" -eq 2 && "$(grep -c . "${MARK}/mh.list.calls")" -eq 6 ]] && echo 0 || echo "1 (gc=$(gc_reads) list=$(grep -c . "${MARK}/mh.list.calls" 2>/dev/null))")"
assert_rc "mh-removed-late-serving-client-revoked" 0 "$(revoked_once)"
# A failed pool re-read mid-wait proves nothing yet: retried, and a list that answers again
# settles the wait...
settle "STUB_MH_EXTRA=starting" "STUB_MH_EXTRA_AFTER=7:serving" STUB_MH_LIST_FAIL_CALLS=6 "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}"
assert_rc "mh-removed-list-blip-retried-rc" 0 "$rc"
assert_rc "mh-removed-list-blip-one-line-free" 0 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
# ...while one that never does is the token at the ceiling, naming the list (B = 2s on the fake
# clock: two polls), and the client is revoked. The wait's FIRST list read failing fails at once.
settle "STUB_MH_LIST_FAIL_CALLS=6 7 8" "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}" STUB_GC_INTERVAL_MS=1000 STUB_GC_MULTIPLIER=2 "D4_PATH=${FAKE_CLOCK_PATH}" DSTEP_TIMEOUT=10
assert_status "mh-removed-list-gone-mid-wait-token" "$D8C_TOKEN_LINE" "$out"
assert_rc "mh-removed-list-gone-mid-wait-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_status "mh-removed-list-gone-mid-wait-cause" "the pool could not be re-read (mh.sh list failed (exit 1, reason 'kubectl-failed'))" "$out"
assert_rc "mh-removed-list-gone-mid-wait-client-revoked" 0 "$(revoked_once)"
settle STUB_MH_LIST_FAIL_CALLS=5
assert_status "mh-removed-first-list-unreadable-token" "$D8C_TOKEN_LINE" "$out"
assert_status "mh-removed-first-list-unreadable-cause" "mh.sh list failed (exit 1, reason 'kubectl-failed'); cannot tell a serving MH from a removed one." "$out"
assert_absent "mh-removed-first-list-unreadable-no-wait" "Waiting for GC to stop listing" "$out"
assert_rc "mh-removed-first-list-unreadable-client-revoked" 0 "$(revoked_once)"

# Still listed at the ceiling: a loud failure with its own token, naming the address. On the
# fake clock (one poll). The client is revoked on this path too.
settle "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}" "${D8C_ONE_POLL[@]}"
assert_rc "mh-removed-still-listed-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "mh-removed-still-listed-token" "$D8C_TOKEN_LINE" "$out"
assert_rc "mh-removed-still-listed-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_status "mh-removed-still-listed-bound-named" "After B (1s = GC_MH_STALENESS_MULTIPLIER x GC_MH_LOAD_REPORT_INTERVAL_MS, rounded up)" "$out"
assert_status "mh-removed-still-listed-address-named" "it still lists ${D8C_REMOVED}, which no serving MH holds" "$out"
assert_rc "mh-removed-still-listed-fake-clock-one-poll" 0 "$([[ "$(gc_reads)" -eq 1 && -s "${MARK}/fake-clock" ]] && echo 0 || echo "1 (reads=$(gc_reads))")"
assert_rc "mh-removed-still-listed-client-revoked" 0 "$(revoked_once)"
relayed="$(grep -m1 -oE "DEPLOY_FAILED ${L7_RE}" <<< "$out" || true)"
assert_rc "mh-removed-still-listed-layer7-relays-whole-line" 0 "$([[ "$relayed" == "$D8C_TOKEN_LINE" ]] && echo 0 || echo "1 (relayed='${relayed}')")"

# Every way the question cannot be ASKED is the same token, AT ONCE, with a specific cause — and
# whatever client exists by then is revoked. Columns: name | stub knob | cause | client state
# (none = never created, so nothing to revoke; revoked = created and revoked).
for c in 'secret-absent|STUB_ADMIN_SECRET=absent|Could not read AC'"'"'s bootstrap admin credential from Secret dark-tower/ac-bootstrap-admin (keys AC_BOOTSTRAP_ADMIN_CLIENT_ID, AC_BOOTSTRAP_ADMIN_CLIENT_SECRET): Error from server (NotFound)|none' \
         'secret-key-missing|STUB_ADMIN_SECRET=no-secret|no value under key AC_BOOTSTRAP_ADMIN_CLIENT_SECRET|none' \
         'ac-unreachable|STUB_AC_DOWN=1|Could not get an admin token from AC with the bootstrap admin credential of Secret dark-tower/ac-bootstrap-admin: POST /api/v1/auth/service/token: no HTTP response from '"${D8C_AC}"' (curl exit 7|none' \
         'ac-rejects-admin|STUB_AC_ADMIN_TOKEN_CODE=401|POST /api/v1/auth/service/token: HTTP 401 from '"${D8C_AC}"'|none' \
         'create-refused|STUB_AC_CREATE_CODE=500|Could not create the temporary ephemeral media-handler client (scopes ["service.write.gc"]) the selectable-list read needs: POST /api/v1/admin/clients: HTTP 500|none' \
         'not-marked-ephemeral|STUB_AC_CREATED_EPHEMERAL=false|but the client is not marked ephemeral (asked for "ephemeral": true) (the client it had created, '"${D4_CLIENT_UUID}"', was revoked)|revoked' \
         'narrow-refused|STUB_AC_NARROW_CODE=403|PUT /api/v1/admin/clients/'"${D4_CLIENT_UUID}"': HTTP 403 from '"${D8C_AC}"' (expected 200) (the client it had created, '"${D4_CLIENT_UUID}"', was revoked)|revoked' \
         'client-token-refused|STUB_AC_CLIENT_TOKEN_CODE=401|Could not get a token for the temporary client '"${D4_CLIENT_UUID}"': POST /api/v1/auth/service/token: HTTP 401|revoked' \
         'gc-unreachable|STUB_GC_DOWN=1|Could not read GC'"'"'s selectable MH list; cannot prove the removed MH is unselectable: GET /api/v1/media-handlers/selectable: no HTTP response from '"${D8C_GC}"' (curl exit 7|revoked' \
         'gc-refuses-token|STUB_GC_CODE=403|GET /api/v1/media-handlers/selectable: HTTP 403 from '"${D8C_GC}"'|revoked' \
         'gc-malformed-body|STUB_GC_BODY={"handlers":[{"handlerId":"x"}]}|HTTP 200 from '"${D8C_GC}"', but the body is not {"handlers": [{"webtransportEndpoint": ...}]}|revoked' \
         'gc-not-the-list|STUB_GC_BODY=[]|but the body is not {"handlers": [{"webtransportEndpoint": ...}]}|revoked' \
         'bound-unset|STUB_GC_BOUND_UNSET=1|gc_mh_staleness_bound_seconds: dark-tower/deployment/gc-service does not set GC_MH_LOAD_REPORT_INTERVAL_MS from a value or a ConfigMap key|none' \
         'bound-not-a-number|STUB_GC_MULTIPLIER=three|GC_MH_STALENESS_MULTIPLIER of dark-tower/deployment/gc-service is '"'"'three'"'"', not a positive integer|none'; do
  IFS='|' read -r cname cenv cwant cclient <<< "$c"
  settle "$cenv"
  assert_rc "mh-removed-${cname}-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "mh-removed-${cname}-token" "$D8C_TOKEN_LINE" "$out"
  assert_rc "mh-removed-${cname}-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
  assert_status "mh-removed-${cname}-cause" "$cwant" "$out"
  if [[ "$cclient" == revoked ]]; then
    assert_rc "mh-removed-${cname}-client-revoked" 0 "$(revoked_once)"
  else
    assert_no_marker "mh-removed-${cname}-no-client-created" "$MARK" "ac.created"
    assert_no_marker "mh-removed-${cname}-nothing-revoked" "$MARK" "ac.revoked"
  fi
done
# A cause that precedes the wait never prints the wait's banner.
settle STUB_ADMIN_SECRET=absent
assert_absent "mh-removed-secret-absent-no-wait" "Waiting for GC to stop listing" "$out"
assert_no_marker "mh-removed-secret-absent-no-http" "$MARK" "curl.calls"
# A GC read that fails AFTER the first proves nothing yet: it is retried, and a GC that answers
# again settles the wait...
settle "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}|x|${D8C_SERVING}" STUB_GC_FAIL_READS=2
assert_rc "mh-removed-gc-blip-retried-rc" 0 "$rc"
assert_rc "mh-removed-gc-blip-retried-reads" 0 "$([[ "$(gc_reads)" -eq 3 ]] && echo 0 || echo "1 (reads=$(gc_reads))")"
# ...while one that never does is the token at the ceiling, naming the last fault (B = 2s on the
# fake clock: two polls).
settle "STUB_GC_LISTED_SEQ=${D8C_SERVING} ${D8C_REMOVED}" "STUB_GC_FAIL_READS=2 3" STUB_GC_INTERVAL_MS=1000 STUB_GC_MULTIPLIER=2 "D4_PATH=${FAKE_CLOCK_PATH}" DSTEP_TIMEOUT=10
assert_status "mh-removed-gc-gone-mid-wait-token" "$D8C_TOKEN_LINE" "$out"
assert_status "mh-removed-gc-gone-mid-wait-cause" "the last read failed (GET /api/v1/media-handlers/selectable: no HTTP response" "$out"
assert_rc "mh-removed-gc-gone-mid-wait-client-revoked" 0 "$(revoked_once)"
# An apiserver that dies mid-wait is the ENVIRONMENT (operator lane), never the settle token:
# GC cannot be read AND the readyz probe fails.
settle STUB_GC_DOWN=1 STUB_READYZ_FAIL=1
assert_status "mh-removed-env-down-classified" "DEPLOY_FAILED REASON=apiserver-unreachable MH_TOKEN=- SLOT=- WORKLOADS=deployment/gc-service" "$out"
assert_rc "mh-removed-env-down-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_absent "mh-removed-env-down-not-the-settle-token" "REASON=mh-removed-still-selectable" "$out"
assert_marker "mh-removed-env-down-probed" "$MARK" "ran.readyz"
# The wait PASSED but its client could not be revoked: the step fails (a leftover active
# credential is not a clean deploy), loudly, naming the client — and NOT as the settle token.
settle STUB_AC_REVOKE_CODE=500
assert_rc "mh-removed-revoke-failed-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "mh-removed-revoke-failed-the-wait-had-passed" "GC lists no removed MH as selectable." "$out"
assert_status "mh-removed-revoke-failed-named" "Could not revoke the temporary AC client ${D4_CLIENT_UUID} created for the removed-MH wait: DELETE /api/v1/admin/clients/${D4_CLIENT_UUID}: HTTP 500" "$out"
assert_status "mh-removed-revoke-failed-step-line" "DEPLOY_FAILED REASON=step-failed STEP=converge_mh_pool WORKLOADS=-" "$out"
assert_absent "mh-removed-revoke-failed-not-the-settle-token" "REASON=mh-removed-still-selectable" "$out"
assert_rc "mh-removed-revoke-failed-tried-once" 1 "$(grep -c '^DELETE ' "${MARK}/curl.calls" 2>/dev/null)"
# A script that DIES inside an open wait still revokes its client: main's EXIT trap closes it.
reset_marks
out="$(d4 src_run -t 30 "$DEPLOY" 'trap __deploy_exit_trap EXIT; internal_tls_expect "${ARGS[0]}" "${AC_TLS_NAME}"; MH_SETTLE_AC_URL="${ARGS[0]}"; MH_SETTLE_ADMIN_TOKEN="${ARGS[1]}"; MH_SETTLE_CLIENT_UUID="${ARGS[2]}"; DEPLOY_STEP=converge_mh_pool; exit 3' \
  "$D8C_AC" "$D4_ADMIN_TOKEN" "$D4_CLIENT_UUID" 2>&1)"; rc=$?
assert_rc "mh-removed-exit-trap-keeps-the-failure" 3 "$rc"
assert_rc "mh-removed-exit-trap-revokes-open-client" 0 "$(revoked_once)"
# ...and with no wait open the trap asks AC nothing.
reset_marks
out="$(d4 src_run -t 30 "$DEPLOY" 'trap __deploy_exit_trap EXIT; DEPLOY_STEP=x; exit 3' 2>&1)"; rc=$?
assert_no_marker "mh-removed-exit-trap-idle-no-http" "$MARK" "curl.calls"

# SECRET DISCIPLINE, over EVERY case above: neither secret and neither token appears in anything
# deploy printed, nor in the argv of any command it ran (curl, kubectl, mh.sh). Positive
# controls: both secrets DID travel (on curl's stdin), and the output/argv records are non-empty.
assert_status "mh-removed-admin-secret-sent-on-stdin" "\"clientSecret\":\"${D4_ADMIN_SECRET}\"" "$(cat "$D8C_BODIES")"
assert_status "mh-removed-client-secret-sent-on-stdin" "\"clientSecret\":\"${D4_CLIENT_SECRET}\"" "$(cat "$D8C_BODIES")"
assert_status "mh-removed-outputs-recorded" "$D8C_TOKEN_LINE" "$(cat "$D8C_OUT")"
assert_status "mh-removed-argv-recorded" "/api/v1/media-handlers/selectable" "$(cat "$D8C_ARGV")"
for sec in admin-secret:"$D4_ADMIN_SECRET" client-secret:"$D4_CLIENT_SECRET" admin-token:"$D4_ADMIN_TOKEN" gc-token:"$D4_GC_TOKEN"; do
  assert_absent "mh-removed-${sec%%:*}-never-printed" "${sec#*:}" "$(cat "$D8C_OUT")"
  assert_absent "mh-removed-${sec%%:*}-never-in-an-argv" "${sec#*:}" "$(cat "$D8C_ARGV")"
done
# The reader leaves no temp file behind (its stderr capture is removed on every path).
assert_rc "mh-removed-no-temp-file-left" 1 "$(compgen -G "${RWORK}/dt-ac-admin.*" >/dev/null && echo 0 || echo 1)"

# DRIFT: deploy.sh names GC's route and the scope GC requires on it; both have their home in
# gc-service. Read each from its source (non-vacuous) and compare with what deploy.sh uses.
gc_scope_src="$(sed -nE 's/^pub\(crate\) const REQUIRED_SCOPE: &str = "([^"]+)";$/\1/p' "${REPO_ROOT}/crates/gc-service/src/grpc/auth_layer.rs")"
gc_route_src="$(sed -nE 's|^ *"(/api/v1/media-handlers/selectable)",$|\1|p' "${REPO_ROOT}/crates/gc-service/src/routes/mod.rs")"
deploy_scopes="$(src_run "$DEPLOY" 'printf %s "$MH_SETTLE_SCOPES"')"
deploy_route="$(src_run "$DEPLOY" 'printf %s "$GC_SELECTABLE_PATH"')"
assert_rc "mh-removed-gc-scope-extracted" 0 "$([[ "$gc_scope_src" =~ ^[a-z.]+$ ]] && echo 0 || echo "1 ('${gc_scope_src}')")"
assert_rc "mh-removed-gc-route-extracted" 0 "$([[ "$(grep -c . <<< "$gc_route_src")" -eq 1 && "$gc_route_src" == /api/* ]] && echo 0 || echo "1 ('${gc_route_src}')")"
assert_rc "mh-removed-scope-is-gcs-required-scope" 0 "$([[ -n "$gc_scope_src" && "$deploy_scopes" == "[\"${gc_scope_src}\"]" ]] && echo 0 || echo "1 (deploy='${deploy_scopes}' gc='${gc_scope_src}')")"
assert_rc "mh-removed-route-is-gcs-route" 0 "$([[ -n "$gc_route_src" && "$deploy_route" == "$gc_route_src" ]] && echo 0 || echo "1 (deploy='${deploy_route}' gc='${gc_route_src}')")"

# ADR-0041 §3: the client secrets GC, MC and MH no longer hold are removed from a cluster
# deployed before the change. The two whole Secrets are deleted by name; MC's Secret keeps its
# binding-token key and loses only the retired one; a cluster without the key is patched not at
# all; and a FAILED read fails the step instead of passing as "already gone".
reset_marks
out="$(dstep remove_retired_client_secrets)"; rc=$?
assert_rc "retired-secrets-absent-key-ok" 0 "$rc"
assert_status "retired-secrets-deleted-by-name" "delete secret gc-service-secrets mh-service-secrets -n dark-tower --ignore-not-found" "$(cat "${MARK}/deleted" 2>/dev/null)"
assert_rc "retired-secrets-absent-key-not-patched" 0 "$([[ ! -e "${MARK}/patched" ]] && echo 0 || echo 1)"
reset_marks
out="$(STUB_RETIRED_KEY=c2VjcmV0 dstep remove_retired_client_secrets)"; rc=$?
assert_rc "retired-secrets-present-key-ok" 0 "$rc"
assert_status "retired-secrets-present-key-removed" 'patch secret mc-service-secrets -n dark-tower --type=json -p [{"op":"remove","path":"/data/MC_CLIENT_SECRET"}]' "$(cat "${MARK}/patched" 2>/dev/null)"
reset_marks
out="$(STUB_RETIRED_READ_FAIL=1 dstep remove_retired_client_secrets)"; rc=$?
assert_rc "retired-secrets-read-failure-fails-the-step" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_rc "retired-secrets-read-failure-patches-nothing" 0 "$([[ ! -e "${MARK}/patched" ]] && echo 0 || echo 1)"

# upgrade OK without its contract `replaced` array: cannot tell whether it removed an MH.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_MH_INITIAL=2 STUB_MH_REPLACED=null dstep converge_mh_pool)"; rc=$?
assert_status "mh-removed-upgrade-no-replaced-array" "DEPLOY_FAILED REASON=mh-pool-failed MH_TOKEN=- SLOT=- WORKLOADS=-" "$out"
assert_status "mh-removed-upgrade-no-replaced-array-says-so" "without a 'replaced' array" "$out"

# ADR-0041: the name AC's certificate is verified for is written in four places, one per
# client language plus the Prometheus scrape. They cannot be derived from one another, so
# this is the drift guard: all four agree, and the name is one AC's certificate carries.
ac_tls_names="$(
  sed -nE 's/^AC_TLS_NAME="([^"]+)"$/\1/p' "${REPO_ROOT}/infra/kind/scripts/lib/internal-tls.sh"
  sed -nE 's/^pub const AC_TLS_NAME: &str = "([^"]+)";$/\1/p' "${REPO_ROOT}/crates/env-tests/src/cluster.rs"
  sed -nE "s/^export const AC_TLS_NAME = '([^']+)';\$/\1/p" "${REPO_ROOT}/packages/web-app/vite/internalTls.ts"
  awk "/job_name: 'ac-service'/ {j = 1} j && /server_name:/ {print \$2; exit}" "${REPO_ROOT}/infra/kubernetes/observability/prometheus.yml"
)"
assert_rc "ac-tls-name-four-copies-found" 4 "$(grep -c . <<< "$ac_tls_names")"
assert_rc "ac-tls-name-copies-agree" 1 "$(sort -u <<< "$ac_tls_names" | grep -c .)"
assert_rc "ac-tls-name-is-on-the-certificate" 0 "$(grep -qxF "    - $(head -n1 <<< "$ac_tls_names")" "${REPO_ROOT}/infra/services/ac-service/certificate.yaml" && echo 0 || echo 1)"
gc_tls_names="$(
  sed -nE 's/^GC_TLS_NAME="([^"]+)"$/\1/p' "${REPO_ROOT}/infra/kind/scripts/lib/internal-tls.sh"
  sed -nE 's/^pub const GC_TLS_NAME: &str = "([^"]+)";$/\1/p' "${REPO_ROOT}/crates/env-tests/src/cluster.rs"
  sed -nE "s/^export const GC_TLS_NAME = '([^']+)';\$/\1/p" "${REPO_ROOT}/packages/web-app/vite/internalTls.ts"
  awk "/job_name: 'gc-service'/ {j = 1} j && /server_name:/ {print \$2; exit}" "${REPO_ROOT}/infra/kubernetes/observability/prometheus.yml"
)"
assert_rc "gc-tls-name-four-copies-found" 4 "$(grep -c . <<< "$gc_tls_names")"
assert_rc "gc-tls-name-copies-agree" 1 "$(sort -u <<< "$gc_tls_names" | grep -c .)"
assert_rc "gc-tls-name-is-on-the-certificate" 0 "$(grep -qxF "    - $(head -n1 <<< "$gc_tls_names")" "${REPO_ROOT}/infra/services/gc-service/certificate.yaml" && echo 0 || echo 1)"
# MC and MH are dialled at pod IPs and verified by the name in the DIALLER's config
# (MC_GRPC_TLS_NAME in GC and MH, MH_GRPC_TLS_NAME in MC; the env-tests' copy for MH).
# Each must be a name on the dialled service's certificate, and the copies must agree.
cfg_val() { sed -nE "s/^$2=(.*)\$/\1/p" "${REPO_ROOT}/infra/services/$1/config.env"; }
# Their health/metrics listeners add the Prometheus scrape job's server_name and the
# host tooling's copy (lib/internal-tls.sh).
prom_name() { awk "/job_name: '$1-service'/ {j = 1} j && /server_name:/ {print \$2; exit}" "${REPO_ROOT}/infra/kubernetes/observability/prometheus.yml"; }
sh_name() { sed -nE "s/^$1_TLS_NAME=\"([^\"]+)\"\$/\1/p" "${REPO_ROOT}/infra/kind/scripts/lib/internal-tls.sh"; }
mc_tls_names="$(cfg_val gc-service MC_GRPC_TLS_NAME; cfg_val mh-service MC_GRPC_TLS_NAME; prom_name mc; sh_name MC)"
mh_tls_names="$(cfg_val mc-service MH_GRPC_TLS_NAME; sed -nE 's/^pub const MH_TLS_NAME: &str = "([^"]+)";$/\1/p' "${REPO_ROOT}/crates/env-tests/src/cluster.rs"; prom_name mh; sh_name MH)"
for pair in "mc|${mc_tls_names}" "mh|${mh_tls_names}"; do
  svc="${pair%%|*}"; names="${pair#*|}"
  assert_rc "${svc}-tls-name-four-copies-found" 4 "$(grep -c . <<< "$names")"
  assert_rc "${svc}-tls-name-copies-agree" 1 "$(sort -u <<< "$names" | grep -c .)"
  assert_rc "${svc}-tls-name-is-on-the-certificate" 0 "$(grep -qxF "    - $(head -n1 <<< "$names")" "${REPO_ROOT}/infra/services/${svc}-service/certificate.yaml" && echo 0 || echo 1)"
done

# ADR-0041 §3: service-account authentication restates three facts in places that cannot
# be derived from one another. Guard the drift:
#  - the audience AC requires == the audience of every workload's projected token;
#  - the token path each service reads == where that volume is mounted;
#  - each seeded client record's subject == a ServiceAccount its workloads run as.
sa_audience="$(cfg_val ac-service AC_CLIENT_ASSERTION_AUDIENCE)"
assert_rc "ac-assertion-audience-set" 0 "$([[ -n "$sa_audience" ]] && echo 0 || echo 1)"
for wl in gc-service/deployment.yaml mc-service/mc-0-deployment.yaml mc-service/mc-1-deployment.yaml mh-service/deployment.yaml; do
  svc="${wl%%/*}"; f="${REPO_ROOT}/infra/services/${wl}"
  assert_rc "assertion-audience-matches-ac:${wl}" 0 "$([[ "$(sed -nE 's/^ +audience: (.+)$/\1/p' "$f")" == "$sa_audience" ]] && echo 0 || echo 1)"
  mount="$(awk '/- name: ac-client-assertion$/ {f = 1; next} f && /mountPath:/ {print $2; exit}' "$f")"
  tok="$(awk '/serviceAccountToken:/ {f = 1} f && /path:/ {print $2; exit}' "$f")"
  assert_rc "assertion-path-is-the-mounted-token:${wl}" 0 "$([[ -n "$mount" && "$(cfg_val "$svc" AC_CLIENT_ASSERTION_PATH)" == "${mount}/${tok}" ]] && echo 0 || echo 1)"
  sa="$(sed -nE 's/^ +serviceAccountName: (.+)$/\1/p' "$f")"
  assert_rc "service-account-declared:${wl}" 0 "$(grep -qxF "  name: ${sa}" "${REPO_ROOT}/infra/services/${svc}/serviceaccount.yaml" && echo 0 || echo 1)"
  assert_rc "service-account-is-a-seeded-subject:${wl}" 1 "$(grep -c "'system:serviceaccount:dark-tower:${sa}'" "${REPO_ROOT}/infra/kind/scripts/deploy.sh")"
done
assert_rc "seeded-subjects-are-three" 3 "$(grep -c "'system:serviceaccount:dark-tower:" "${REPO_ROOT}/infra/kind/scripts/deploy.sh")"

# ADR-0041 §5: Redis is TLS only. MC's two Deployments name it with `rediss://`, at a host
# that is on Redis's certificate; the server has no plaintext port.
for wl in mc-0-deployment.yaml mc-1-deployment.yaml; do
  redis_host="$(sed -nE 's#^ +value: "rediss://:\$\(REDIS_PASSWORD\)@([^:"]+):6379"$#\1#p' "${REPO_ROOT}/infra/services/mc-service/${wl}")"
  assert_rc "redis-url-is-tls-to-a-certified-name:${wl}" 0 "$([[ -n "$redis_host" ]] && grep -qxF "    - ${redis_host}" "${REPO_ROOT}/infra/services/redis/certificate.yaml" && echo 0 || echo "1 (host='${redis_host}')")"
done
assert_rc "redis-has-no-plaintext-port" 0 "$(grep -qx 'port 0' "${REPO_ROOT}/infra/services/redis/redis.conf" && grep -qx 'tls-port 6379' "${REPO_ROOT}/infra/services/redis/redis.conf" && echo 0 || echo 1)"

# Redis's local socket and certificate paths are stated in redis.conf and used by the probes
# and the reload sidecar in the StatefulSet: every use must be the path the server was given.
redis_conf="${REPO_ROOT}/infra/services/redis/redis.conf"; redis_sts="${REPO_ROOT}/infra/services/redis/statefulset.yaml"
redis_sock="$(sed -nE 's/^unixsocket (.+)$/\1/p' "$redis_conf")"
assert_rc "redis-socket-path-read" 0 "$([[ -n "$redis_sock" ]] && echo 0 || echo 1)"
assert_rc "redis-socket-uses-match-the-conf" 1 "$(grep -oE 'redis-cli -s [^ ]+' "$redis_sts" | awk '{print $3}' | sort -u | grep -c .)"
assert_rc "redis-socket-use-is-the-conf-path" 0 "$([[ "$(grep -oE 'redis-cli -s [^ ]+' "$redis_sts" | awk '{print $3}' | sort -u)" == "$redis_sock" ]] && echo 0 || echo 1)"
for key in tls-cert-file tls-key-file; do
  conf_path="$(sed -nE "s/^${key} (.+)\$/\1/p" "$redis_conf")"
  assert_rc "redis-${key}-in-sidecar-matches-the-conf" 0 "$([[ -n "$conf_path" ]] && grep -qE "${key} ${conf_path}( |\$)" "$redis_sts" && echo 0 || echo "1 ('${conf_path}')")"
done

# ADR-0041 §5: the OTel collector's OTLP receivers are TLS only. Both receivers name the
# certificate files where the Deployment mounts the collector's certificate, and every
# service names the collector with `https://` at a host that is on that certificate.
otel_dir="${REPO_ROOT}/infra/services/otel-collector"
otel_mount="$(awk '/- name: internal-tls$/ {f = 1; next} f && /mountPath:/ {print $2; exit}' "${otel_dir}/deployment.yaml")"
assert_rc "otel-cert-mount-read" 0 "$([[ -n "$otel_mount" ]] && echo 0 || echo 1)"
assert_rc "otel-receivers-serve-the-mounted-certificate" 2 "$(grep -cxF "          cert_file: ${otel_mount}/tls.crt" "${otel_dir}/collector.yaml")"
assert_rc "otel-receivers-serve-the-mounted-key" 2 "$(grep -cxF "          key_file: ${otel_mount}/tls.key" "${otel_dir}/collector.yaml")"
assert_rc "otel-receivers-are-tls13" 2 "$(grep -cxF '          min_version: "1.3"' "${otel_dir}/collector.yaml")"
assert_rc "otel-mounts-its-own-certificate" 1 "$(grep -cxF '          secretName: otel-collector-internal-tls' "${otel_dir}/deployment.yaml")"
for pair in "ac-service|OTLP_ENDPOINT|4317" "gc-service|OTLP_ENDPOINT|4317" "mc-service|OTLP_ENDPOINT|4317" "gc-service|OTEL_COLLECTOR_ENDPOINT|4318"; do
  IFS='|' read -r svc key port <<<"$pair"
  otel_host="$(cfg_val "$svc" "$key" | sed -nE "s#^https://([^:/]+):${port}\$#\1#p")"
  assert_rc "otel-endpoint-is-tls-to-a-certified-name:${svc}:${key}" 0 "$([[ -n "$otel_host" ]] && grep -qxF "    - ${otel_host}" "${otel_dir}/certificate.yaml" && echo 0 || echo "1 (host='${otel_host}')")"
done

# ADR-0041 §5: the observability stack serves TLS only. Each name host tooling verifies
# (shell, Rust and, for Prometheus, TypeScript) must agree and be on that component's
# certificate; so must the name of every Prometheus scrape job and the host in Promtail's
# and Grafana's URLs. Every file-based server names the certificate where it is mounted.
obs="${REPO_ROOT}/infra/kubernetes/observability"
rs_name() { sed -nE "/^pub const $1_TLS_NAME: &str =/ {N; s/.*\"([^\"]+)\";.*/\1/p}" "${REPO_ROOT}/crates/env-tests/src/cluster.rs"; }
cert_has() { awk -v n="$2" '/^kind: Certificate/ {c = 1} /^---/ {c = 0} c && $0 == "    - " n {f = 1} END {exit f ? 0 : 1}' "$1"; }
for pair in "PROMETHEUS|${obs}/certificates.yaml" "GRAFANA|${REPO_ROOT}/infra/grafana/certificate.yaml" "LOKI|${obs}/certificates.yaml"; do
  key="${pair%%|*}"; cert_file="${pair#*|}"
  names="$(sh_name "$key"; rs_name "$key")"
  [[ "$key" == PROMETHEUS ]] && names+=$'\n'"$(sed -nE "s/^export const PROMETHEUS_TLS_NAME = '([^']+)';\$/\1/p" "${REPO_ROOT}/packages/web-app/vite/internalTls.ts")"
  want=2; [[ "$key" == PROMETHEUS ]] && want=3
  assert_rc "obs-tls-name-copies-found:${key}" "$want" "$(grep -c . <<< "$names")"
  assert_rc "obs-tls-name-copies-agree:${key}" 1 "$(sort -u <<< "$names" | grep -c .)"
  assert_rc "obs-tls-name-is-on-the-certificate:${key}" 0 "$(cert_has "$cert_file" "$(head -n1 <<< "$names")" && echo 0 || echo 1)"
done
job_name_of() { awk "/job_name: '$1'/ {j = 1} j && /server_name:/ {print \$2; exit}" "${obs}/prometheus.yml"; }
for pair in "prometheus|${obs}/certificates.yaml" "kube-state-metrics|${obs}/certificates.yaml" "node-exporter|${obs}/certificates.yaml" "otel-collector|${otel_dir}/certificate.yaml" "otel-collector-telemetry|${otel_dir}/certificate.yaml"; do
  job="${pair%%|*}"; cert_file="${pair#*|}"; n="$(job_name_of "$job")"
  assert_rc "scrape-job-verifies-a-certified-name:${job}" 0 "$([[ -n "$n" ]] && cert_has "$cert_file" "$n" && echo 0 || echo "1 (name='${n}')")"
done
# No scrape job is plaintext, and none turns verification off.
assert_rc "every-scrape-job-is-https" "$(grep -c '^  - job_name:' "${obs}/prometheus.yml")" "$(grep -c '^    scheme: https$' "${obs}/prometheus.yml")"
assert_rc "no-scrape-job-skips-verification" 0 "$(grep -v '^[[:space:]]*#' "${obs}/prometheus.yml" | grep -c 'insecure_skip_verify')"
promtail_host="$(sed -nE 's#^  - url: https://([^:/]+):3100/.*#\1#p' "${obs}/promtail.yaml")"
assert_rc "promtail-pushes-over-tls-to-a-certified-name" 0 "$([[ -n "$promtail_host" ]] && cert_has "${obs}/certificates.yaml" "$promtail_host" && echo 0 || echo "1 (host='${promtail_host}')")"
for pair in "prometheus:9090|${obs}/certificates.yaml" "loki:3100|${obs}/certificates.yaml"; do
  hp="${pair%%|*}"; cert_file="${pair#*|}"
  assert_rc "grafana-datasource-is-tls-to-a-certified-name:${hp}" 0 "$(grep -qxF "    url: https://${hp}" "${REPO_ROOT}/infra/grafana/provisioning/datasources/datasources.yaml" && cert_has "$cert_file" "${hp%%:*}" && echo 0 || echo 1)"
done
assert_rc "grafana-datasources-verify-against-the-ca" 2 "$(grep -c 'tlsCACert: \$__file{/etc/internal-ca/ca-bundle.pem}' "${REPO_ROOT}/infra/grafana/provisioning/datasources/datasources.yaml")"
# web-tls.yml (Prometheus, node-exporter, kube-state-metrics), loki.yaml and Grafana's env
# name the certificate files under the directory each workload mounts its certificate at.
tls_mount_of() { awk '/- name: internal-tls$/ {f = 1; next} f && /mountPath:/ {print $2; exit}' "$1"; }
for wl in "${obs}/prometheus-config.yaml" "${obs}/node-exporter.yaml" "${obs}/kube-state-metrics.yaml"; do
  m="$(tls_mount_of "$wl")"
  assert_rc "web-tls-names-the-mounted-certificate:$(basename "$wl")" 0 "$([[ -n "$m" ]] && grep -qxF "  cert_file: ${m}/tls.crt" "${obs}/web-tls.yml" && grep -qxF "  key_file: ${m}/tls.key" "${obs}/web-tls.yml" && echo 0 || echo 1)"
done
m="$(tls_mount_of "${obs}/loki-config.yaml")"
assert_rc "loki-names-the-mounted-certificate" 0 "$([[ -n "$m" ]] && grep -qxF "    cert_file: ${m}/tls.crt" "${obs}/loki.yaml" && grep -qxF "    key_file: ${m}/tls.key" "${obs}/loki.yaml" && echo 0 || echo 1)"
m="$(tls_mount_of "${REPO_ROOT}/infra/grafana/deployment.yaml")"
assert_rc "grafana-names-the-mounted-certificate" 0 "$([[ -n "$m" ]] && grep -qxF "              value: ${m}/tls.crt" "${REPO_ROOT}/infra/grafana/deployment.yaml" && grep -qxF "              value: ${m}/tls.key" "${REPO_ROOT}/infra/grafana/deployment.yaml" && echo 0 || echo 1)"
# The collector: every listener that leaves the pod names the mounted certificate (two OTLP
# receivers, two Prometheus exporters, the health check), and its own telemetry reader,
# which cannot serve TLS, listens on loopback only.
assert_rc "otel-every-listener-serves-the-mounted-certificate" 5 "$(grep -cE "^ +cert_file: ${otel_mount}/tls.crt\$" "${otel_dir}/collector.yaml")"
assert_rc "otel-no-plaintext-listener-leaves-the-pod" 5 "$(grep -v '^[[:space:]]*#' "${otel_dir}/collector.yaml" | grep -cE '^ +endpoint: 0\.0\.0\.0:')"
assert_rc "otel-own-telemetry-reader-is-loopback" 1 "$(grep -cxF '                host: 127.0.0.1' "${otel_dir}/collector.yaml")"
assert_rc "otel-nothing-else-binds-all-interfaces" 0 "$(grep -v '^[[:space:]]*#' "${otel_dir}/collector.yaml" | grep -cE '^ +host: 0\.0\.0\.0')"
# The NodePorts host tooling reaches are NAMED for their scheme.
for f in "${obs}/prometheus-config.yaml" "${obs}/loki-config.yaml" "${REPO_ROOT}/infra/grafana/service.yaml"; do
  assert_rc "nodeport-is-named-https:$(basename "$f")" 0 "$(grep -B1 -E '^ +port: (9090|3100|3000)$' "$f" | grep -qE '^ +- name: https$' && echo 0 || echo 1)"
done

# ADR-0041 §5: every PostgreSQL client names the CA bundle by path (`sslrootcert=`) in its
# DATABASE_URL. That path restates two facts owned elsewhere — where the workload mounts the
# `internal-ca` volume, and the key the trust-manager Bundle writes. Guard the drift: each
# URL's path must be exactly <that workload's mountPath>/<the Bundle's key>.
ca_key="$(awk '/configMap:/ {f = 1} f && /key:/ {print $2; exit}' "${REPO_ROOT}/infra/kubernetes/overlays/kind/internal-pki/bundle.yaml")"
assert_rc "pg-ca-bundle-key-read" 0 "$([[ -n "$ca_key" ]] && echo 0 || echo 1)"
for pair in "ac-service/statefulset.yaml|infra/kind/scripts/provision.sh" "gc-service/deployment.yaml|infra/services/gc-service/deployment.yaml" "db-migrate/job.yaml|infra/services/db-migrate/job.yaml"; do
  wl="${pair%%|*}"; url_file="${pair#*|}"
  mount="$(awk '/- name: internal-ca$/ {f = 1; next} f && /mountPath:/ {print $2; exit}' "${REPO_ROOT}/infra/services/${wl}")"
  url_path="$(grep -v '^[[:space:]]*#' "${REPO_ROOT}/${url_file}" | sed -nE 's/.*sslmode=verify-full&sslrootcert=([^"&[:space:]]+).*/\1/p' | sort -u)"
  assert_rc "pg-sslrootcert-is-the-mounted-bundle:${wl}" 0 "$([[ -n "$mount" && "$url_path" == "${mount}/${ca_key}" ]] && echo 0 || echo "1 (url='${url_path}' mount='${mount}' key='${ca_key}')")"
done

# service_host_url DERIVES the address (render nodePort -> kind-config host mapping): a devloop
# cluster's config moves it to the gateway, and a config that does not publish the node port is
# a loud failure, never a guessed localhost.
out="$(D4_GATEWAY=10.1.2.3 D4_KIND_CONFIG="$GW_KIND_CONFIG" dstep service_host_url localhost/ac-service)"
assert_rc "service-host-url-follows-the-kind-config" 0 "$([[ "$out" == "$(host_url_of ac-service "$GW_KIND_CONFIG")" && "$out" == https://10.1.2.3:* ]] && echo 0 || echo "1 (${out})")"
sed -E '/^ *- containerPort: 30082$/,/protocol:/d' "$STATIC_KIND_CONFIG" > "${RWORK}/kind-config.no-ac.yaml"
out="$(D4_KIND_CONFIG="${RWORK}/kind-config.no-ac.yaml" dstep service_host_url localhost/ac-service)"; rc=$?
assert_rc "service-host-url-unpublished-fails" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "service-host-url-unpublished-named" "does not publish node port 30082 (localhost/ac-service)" "$out"
out="$(dstep service_host_url localhost/mc-service)"; rc=$?
assert_status "service-host-url-no-http-nodeport-named" "expected exactly one NodePort Service with one 'http' or 'https' port selecting the localhost/mc-service workload" "$out"

for c in "upgrade:mh-rollout-failed|mh-rollout-failed|3" "up:not-available-timeout|mh-rollout-failed|3" \
         "up:mh-no-free-slot|mh-no-free-slot|3" "upgrade:mh-pool-busy|mh-pool-failed|3" \
         "upgrade:kubectl-failed|mh-pool-failed|3" "list:no-template|mh-pool-failed|3" \
         "up:prerequisite-missing|prerequisite-missing|3"; do
  IFS='|' read -r fail want slot <<< "$c"
  tok="${fail#*:}"
  reset_marks
  out="$(STUB_JOBS="$JOBS_OK" STUB_MH_FAIL="$fail" dstep converge_mh_pool)"; rc=$?
  line="DEPLOY_FAILED REASON=${want} MH_TOKEN=${tok} SLOT=${slot} WORKLOADS=mh-s${slot}"
  assert_rc "mh-pool-${fail}-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "mh-pool-${fail}-token" "$line" "$out"
  assert_rc "mh-pool-${fail}-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
  relayed="$(grep -m1 -oE "DEPLOY_FAILED ${L7_RE}" <<< "$out" || true)"
  assert_rc "mh-pool-${fail}-layer7-relays-whole-line" 0 "$([[ "$relayed" == "$line" ]] && echo 0 || echo "1 (relayed='${relayed}')")"
  assert_rc "mh-pool-${fail}-layer7-reads-deploy-reason" 0 "$([[ "$(sed -E "$L7_REASON_SED" <<< "$relayed")" == "$want" ]] && echo 0 || echo 1)"
done
# An UNMAPPED mh.sh token while the apiserver is gone is the ENVIRONMENT (operator lane), never
# a pool fault: deploy classifies it like every other step, keeping mh.sh's token on the line.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_MH_FAIL=upgrade:kubectl-failed STUB_READYZ_FAIL=1 dstep converge_mh_pool)"; rc=$?
assert_status "mh-pool-env-down-classified" "DEPLOY_FAILED REASON=apiserver-unreachable MH_TOKEN=kubectl-failed SLOT=3 WORKLOADS=mh-s3" "$out"
assert_rc "mh-pool-env-down-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_marker "mh-pool-env-down-probed" "$MARK" "ran.readyz"
# B = 0 (or any non-integer) never "converges" to zero MHs: a loud pool failure.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_MH_BASELINE=0 dstep converge_mh_pool)"; rc=$?
assert_status "mh-pool-baseline-zero-token" "DEPLOY_FAILED REASON=mh-pool-failed MH_TOKEN=- SLOT=- WORKLOADS=-" "$out"
assert_rc "mh-pool-baseline-zero-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_absent "mh-pool-baseline-zero-no-upgrade" "upgrade" "$(cat "${MARK}/mh.calls" 2>/dev/null)"
# Headroom: B + 1 > K refuses BEFORE touching any MH (no upgrade/up/drain issued).
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_MH_BASELINE=6 STUB_MH_K=6 dstep converge_mh_pool)"; rc=$?
assert_status "mh-pool-headroom-token" "DEPLOY_FAILED REASON=mh-no-free-slot MH_TOKEN=- SLOT=- WORKLOADS=-" "$out"
assert_rc "mh-pool-headroom-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_rc "mh-pool-headroom-touches-nothing" 0 "$([[ -z "$(grep -vE '^list' "${MARK}/mh.calls" 2>/dev/null)" ]] && echo 0 || echo 1)"
# Prune keep set for MH (ADR-0039 §10): this converge's ref + mh-template's images + its
# previous_images; anything else of the MH repo goes. Unreadable template -> loud skip.
MH_NODE_IMAGES="IMAGE TAG ID\nlocalhost/mh-service ${BUILT_TAG} a\nlocalhost/mh-service sha-dddddddddddddddd b\nlocalhost/mh-service sha-eeeeeeeeeeeeeeee c\nlocalhost/mh-service sha-ffffffffffffffff d\n"
jq -cn '{data: {"deployment.json": ({spec:{template:{spec:{containers:[{image:"localhost/mh-service:sha-dddddddddddddddd"}]}}}} | tojson), revision: "1111111111111111", baseline: "2", previous_images: "localhost/mh-service:sha-eeeeeeeeeeeeeeee"}}' > "${WORK}/prune-tpl.json"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$MH_NODE_IMAGES" STUB_MH_TEMPLATE_OLD="${WORK}/prune-tpl.json" DSTEP_IMAGE_REFS="localhost/mh-service=localhost/mh-service:${BUILT_TAG}" dstep prune_superseded_images)"; rc=$?
assert_rc "prune-mh-rc" 0 "$rc"
assert_status "prune-mh-evicts-outside-keep-set" "localhost/mh-service:sha-ffffffffffffffff" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
for keep in "${BUILT_TAG}" sha-dddddddddddddddd sha-eeeeeeeeeeeeeeee; do
  assert_absent "prune-mh-keeps-${keep}" "localhost/mh-service:${keep}" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
done
# The LIVE-POD arm: an image only a live MH pod runs (an old revision mid-upgrade) is kept.
MH_NODE_IMAGES2="${MH_NODE_IMAGES}localhost/mh-service sha-1111111111111111 e\n"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$MH_NODE_IMAGES2" STUB_MH_TEMPLATE_OLD="${WORK}/prune-tpl.json" \
  STUB_MH_POD_IMAGES="localhost/mh-service:sha-ffffffffffffffff\n" DSTEP_IMAGE_REFS="localhost/mh-service=localhost/mh-service:${BUILT_TAG}" dstep prune_superseded_images)"; rc=$?
assert_absent "prune-mh-keeps-live-pod-image" "localhost/mh-service:sha-ffffffffffffffff" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
assert_status "prune-mh-live-pod-control-evicts-other" "localhost/mh-service:sha-1111111111111111" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
# The live-pod read fails: loud skip, no MH eviction.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$MH_NODE_IMAGES" STUB_MH_TEMPLATE_OLD="${WORK}/prune-tpl.json" STUB_MH_PODS_FAIL=1 DSTEP_IMAGE_REFS="localhost/mh-service=localhost/mh-service:${BUILT_TAG}" dstep prune_superseded_images)"; rc=$?
assert_status "prune-mh-live-pods-unreadable-skips-loudly" "PRUNE_SKIPPED SERVICE=mh REASON=live-pods-unreadable" "$out"
assert_absent "prune-mh-live-pods-unreadable-evicts-no-mh" "localhost/mh-service" "$(cat "${MARK}/node-rmi" 2>/dev/null)"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_IMAGES="$MH_NODE_IMAGES" DSTEP_IMAGE_REFS="localhost/mh-service=localhost/mh-service:${BUILT_TAG}" dstep prune_superseded_images)"; rc=$?
assert_status "prune-mh-template-unreadable-skips-loudly" "PRUNE_SKIPPED SERVICE=mh REASON=template-unreadable" "$out"
assert_absent "prune-mh-template-unreadable-evicts-no-mh" "localhost/mh-service" "$(cat "${MARK}/node-rmi" 2>/dev/null)"

# The environment root cannot be RENDERED: the converge stops at cache_renders with ONE
# classified line, before building or applying anything.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_KUSTOMIZE_FAIL="$ROOT_DIR" dep)"; rc=$?
assert_rc "deploy-root-render-failure-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-root-render-failure-reached" "kubectl stub: kustomize of" "$out"
assert_status "deploy-root-render-failure-token" "DEPLOY_FAILED REASON=step-failed STEP=cache_renders WORKLOADS=-" "$out"
assert_rc "deploy-root-render-failure-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_no_marker "deploy-root-render-failure-applies-nothing" "$MARK" "applied"
assert_rc "deploy-root-render-failure-builds-nothing" 0 "$([[ -z "$(builds)" ]] && echo 0 || echo "1 ($(builds))")"

# A PostgreSQL rollout that does not finish stops deploy BEFORE the migration Job.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_ROLLOUT_FAIL=statefulset/postgres dep)"; rc=$?
assert_rc "deploy-postgres-rollout-failure-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-postgres-rollout-failure-token" "DEPLOY_FAILED REASON=rollout-failed WORKLOADS=dark-tower/statefulset/postgres" "$out"
assert_no_marker "deploy-postgres-rollout-failure-no-migration" "$MARK" "applied.migration.yaml"
assert_rc "deploy-postgres-rollout-failure-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"

# Observability F1: a failure WITHOUT a specific line (the apiserver rejects a manifest) still
# ends with ONE DEPLOY_FAILED line naming the step (main's EXIT trap).
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_APPLY_FAIL=root dep)"; rc=$?
assert_rc "deploy-step-failed-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-step-failed-token" "DEPLOY_FAILED REASON=step-failed STEP=apply_env_root WORKLOADS=-" "$out"
assert_rc "deploy-step-failed-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_marker "deploy-step-failed-probed-the-apiserver" "$MARK" "ran.readyz"
# The same failure while the apiserver does NOT answer is the environment, not the tree.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_APPLY_FAIL=root STUB_READYZ_FAIL=1 dep)"; rc=$?
assert_status "deploy-apiserver-unreachable-token" "DEPLOY_FAILED REASON=apiserver-unreachable STEP=apply_env_root WORKLOADS=-" "$out"
assert_absent "deploy-apiserver-unreachable-not-step-failed" "REASON=step-failed" "$out"
assert_marker "deploy-apiserver-unreachable-probe-reached" "$MARK" "ran.readyz"
# A dead container runtime during the build is the environment, not the tree.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_APPLY_FAIL=root STUB_RUNTIME_INFO=fail dep)"; rc=$?
assert_status "deploy-runtime-unreachable-token" "DEPLOY_FAILED REASON=runtime-unreachable STEP=apply_env_root WORKLOADS=-" "$out"
assert_marker "deploy-runtime-unreachable-probe-reached" "$MARK" "ran.runtime-info"
# Bounded: hung probes still classify within the bound.
for probe in runtime readyz; do
  reset_marks
  t0=$SECONDS
  if [[ "$probe" == runtime ]]; then
    out="$(DT_ENV_PROBE_TIMEOUT=1 STUB_JOBS="$JOBS_OK" STUB_APPLY_FAIL=root STUB_RUNTIME_INFO=hang dep)"; want=runtime-unreachable
  else
    out="$(DT_ENV_PROBE_TIMEOUT=1 STUB_JOBS="$JOBS_OK" STUB_APPLY_FAIL=root STUB_READYZ_HANG=1 dep)"; want=apiserver-unreachable
  fi
  took=$(( SECONDS - t0 ))
  assert_status "deploy-classify-${probe}-hang-token" "DEPLOY_FAILED REASON=${want} " "$out"
  assert_rc "deploy-classify-${probe}-hang-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
  assert_rc "deploy-classify-${probe}-hang-bounded" 0 "$([[ "$took" -lt 20 ]] && echo 0 || echo "1 (${took}s)")"
done
# Environment reasons are classified at the source, each with its own token.
reset_marks
out="$(D4_MIN_DISK_GB=999999999 STUB_JOBS="$JOBS_OK" dep)"; rc=$?
assert_status "deploy-insufficient-disk-token" "DEPLOY_FAILED REASON=insufficient-disk WORKLOADS=-" "$out"
assert_rc "deploy-insufficient-disk-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_GET_FAIL=1 dep)"; rc=$?
assert_status "deploy-image-ref-read-failed-token" "DEPLOY_FAILED REASON=image-ref-read-failed WORKLOADS=-" "$out"
assert_rc "deploy-image-ref-read-failed-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
# No container runtime: a PATH of ONLY the stubs (minus podman/docker) and the plain tools
# deploy.sh needs, so a real host runtime cannot leak in and the case always runs.
NORT_BIN="${WORK}/d4bin-noruntime"; rm -rf "$NORT_BIN"; mkdir -p "$NORT_BIN"
cp "${D4_BIN}/kubectl" "${D4_BIN}/kind" "${D4_BIN}/sqlx" "$NORT_BIN/"
for t in bash awk grep sed sort mktemp cat cut head tail tr sha256sum date dirname basename rm cp mv env realpath wc sleep tee uname ls mkdir chmod jq timeout; do
  ln -sf "$(command -v "$t")" "$NORT_BIN/$t"
done
reset_marks
out="$(D4_PATH="${NORT_BIN}" dep)"; rc=$?
assert_status "deploy-prerequisite-missing-token" "DEPLOY_FAILED REASON=prerequisite-missing WORKLOADS=-" "$out"
assert_rc "deploy-prerequisite-missing-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
assert_status "deploy-prerequisite-missing-names-runtime" "a container runtime (podman or docker) is not installed" "$out"
# No `timeout` (stock macOS): every bounded probe would exit 127 and read as "unreachable".
# It is a named prerequisite, and the classifier itself names it rather than probing.
NOTO_BIN="${WORK}/d4bin-notimeout"; rm -rf "$NOTO_BIN"; mkdir -p "$NOTO_BIN"
cp "${D4_BIN}/kubectl" "${D4_BIN}/kind" "${D4_BIN}/sqlx" "${D4_BIN}/podman" "$NOTO_BIN/"
for t in bash awk grep sed sort mktemp cat cut head tail tr sha256sum date dirname basename rm cp mv env realpath wc sleep tee uname ls mkdir chmod jq; do
  ln -sf "$(command -v "$t")" "$NOTO_BIN/$t"
done
reset_marks
out="$(D4_PATH="${NOTO_BIN}" dep)"; rc=$?
assert_status "deploy-no-timeout-prerequisite-missing" "DEPLOY_FAILED REASON=prerequisite-missing WORKLOADS=-" "$out"
assert_status "deploy-no-timeout-names-it" "timeout is not installed" "$out"
assert_absent "deploy-no-timeout-never-runtime-unreachable" "runtime-unreachable" "$out"
# No `curl`: deploy asks AC and GC over HTTP after a converge that removed an MH — a named
# prerequisite checked at the START of a deploy (deploy_check_prerequisites, main's second
# step), not discovered after the build. Positive control: with curl, the same step passes.
NOCURL_BIN="${WORK}/d4bin-nocurl"; rm -rf "$NOCURL_BIN"; mkdir -p "$NOCURL_BIN"
cp "${D4_BIN}/kubectl" "${D4_BIN}/kind" "${D4_BIN}/sqlx" "${D4_BIN}/podman" "$NOCURL_BIN/"
for t in bash awk grep sed sort mktemp cat cut head tail tr sha256sum date dirname basename rm cp mv env realpath wc sleep tee uname ls mkdir chmod jq timeout; do
  ln -sf "$(command -v "$t")" "$NOCURL_BIN/$t"
done
reset_marks
out="$(D4_PATH="${NOCURL_BIN}" dstep deploy_check_prerequisites)"; rc=$?
assert_rc "deploy-no-curl-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-no-curl-prerequisite-missing" "DEPLOY_FAILED REASON=prerequisite-missing WORKLOADS=-" "$out"
assert_status "deploy-no-curl-names-it" "curl is not installed" "$out"
assert_rc "deploy-no-curl-one-line" 1 "$(grep -c '^DEPLOY_FAILED' <<< "$out")"
out="$(D4_PATH="${NOCURL_BIN}:${D4_BIN}" dstep deploy_check_prerequisites)"; rc=$?
assert_rc "deploy-with-curl-prerequisites-pass" 0 "$rc"
out="$(PATH="${NOTO_BIN}" src_run "$LIB_COMMON" 'classify_env_failure apiserver' 2>&1)"
assert_rc "classify-no-timeout-names-prerequisite" 0 "$([[ "$out" == prerequisite-missing ]] && echo 0 || echo "1 (${out})")"
out="$(PATH="${NOTO_BIN}:$(dirname "$(command -v timeout)")" src_run "$LIB_COMMON" 'classify_env_failure apiserver' 2>&1)"
assert_absent "classify-with-timeout-probes-control" "prerequisite-missing" "$out"
# ...and a migration failure carries BOTH its own banner and the step line.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_JOB_COND_AFTER_APPLY="Failed BackoffLimitExceeded" dep)"; rc=$?
assert_status "deploy-migration-failure-step-line" "DEPLOY_FAILED REASON=step-failed STEP=run_migration_job" "$out"
assert_status "deploy-migration-failure-own-banner" "REASON=migration-failed" "$out"
# `kind get clusters` failing is UNREADABLE, never "missing".
reset_marks
out="$(STUB_KIND_LIST_FAIL=1 d4 run_main "$DEPLOY" 2>&1)"; rc=$?
assert_rc "deploy-kind-list-fail-rc" 1 "$rc"
assert_status "deploy-kind-list-fail-unreadable" "DEPLOY_FAILED REASON=blueprint-unreadable" "$out"
assert_absent "deploy-kind-list-fail-not-missing" "blueprint-missing" "$out"

# An image the node already holds is NOT reloaded (content-addressed: same ref, same bytes).
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_NODE_HAS="localhost/gc-service:${BUILT_TAG}" dep)"; rc=$?
assert_rc "deploy-node-has-ref-rc" 0 "$rc"
assert_absent "deploy-node-has-ref-not-reloaded" "save localhost/gc-service:${BUILT_TAG}" "$(cat "${MARK}/podman.calls" 2>/dev/null)"
assert_status "deploy-node-has-ref-others-still-loaded" "save localhost/mc-service:${BUILT_TAG}" "$(cat "${MARK}/podman.calls" 2>/dev/null)"

# The mh.sh signal debug image (preload_debug_image): ONE home (mh.sh MH_DEBUG_IMAGE), pulled BY
# THE NODE when absent, skipped when present, and FATAL at a named step when it cannot be had.
DEBUG_IMG="$(bash -c 'source "$1" >/dev/null 2>&1; printf %s "$MH_DEBUG_IMAGE"' _ "${REPO_ROOT}/infra/kind/scripts/mh.sh")"
assert_rc "deploy-debug-image-read-non-vacuous" 0 "$([[ "$DEBUG_IMG" =~ @sha256:[0-9a-f]{64}$ ]] && echo 0 || echo "1 (${DEBUG_IMG})")"
# Cold / warm are the step's own behaviour (dstep); the FATAL cases stay end to end: main
# must stop BEFORE the build.
reset_marks
out="$(dstep preload_debug_image)"; rc=$?
assert_rc "deploy-debug-image-cold-rc" 0 "$rc"
assert_rc "deploy-debug-image-cold-node-pulls-the-pinned-ref" "$DEBUG_IMG" "$(cat "${MARK}/node-pull.calls" 2>/dev/null)"
reset_marks
out="$(STUB_NODE_HAS="$DEBUG_IMG" dstep preload_debug_image)"; rc=$?
assert_rc "deploy-debug-image-warm-rc" 0 "$rc"
assert_no_marker "deploy-debug-image-warm-no-pull" "$MARK" "node-pull.calls"
for knob in STUB_NODE_PULL_FAIL STUB_NODE_PULL_INVISIBLE; do
  reset_marks
  out="$(export "${knob}=1"; STUB_JOBS="$JOBS_OK" dep)"; rc=$?
  assert_rc "deploy-debug-image-${knob}-fatal" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "deploy-debug-image-${knob}-named-step" "DEPLOY_FAILED REASON=step-failed STEP=preload_debug_image" "$out"
  assert_rc "deploy-debug-image-${knob}-stops-before-build" "" "$(builds)"
done

# A collector that does not roll out STOPS deploy before the root, naming the collector.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_ROLLOUT_FAIL=deployment/otel-collector dep)"; rc=$?
assert_rc "deploy-collector-failure-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-collector-failure-token" "DEPLOY_FAILED REASON=collector-rollout-failed WORKLOADS=dark-tower/deployment/otel-collector" "$out"
assert_no_marker "deploy-collector-failure-root-not-applied" "$MARK" "applied.kustomization.yaml"
# A root workload that does not roll out: ONE line naming it.
reset_marks
out="$(STUB_JOBS="$JOBS_OK" STUB_ROLLOUT_FAIL=deployment/mc-0 dep)"; rc=$?
assert_rc "deploy-rollout-failure-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-rollout-failure-token" "DEPLOY_FAILED REASON=rollout-failed WORKLOADS=dark-tower/deployment/mc-0" "$out"

# ADR-0041 §1: the internal certificates and the CA bundle are awaited (they are not
# workloads), each by its own condition, derived from the render; one that never becomes
# ready fails deploy by name. The step directly, on the seeded render.
reset_marks
out="$(dstep wait_for_internal_pki)"; rc=$?
assert_rc "deploy-pki-wait-rc" 0 "$rc"
assert_status "deploy-pki-waits-on-a-service-certificate" "--for=condition=Ready certificate/ac-service-internal-tls -n dark-tower" "$(cat "${MARK}/waits" 2>/dev/null)"
assert_status "deploy-pki-waits-on-the-bundle-cluster-scoped" "--for=condition=Synced bundle/internal-ca-bundle --timeout" "$(cat "${MARK}/waits" 2>/dev/null)"
reset_marks
out="$(STUB_WAIT_FAIL=certificate/postgres-internal-tls dstep wait_for_internal_pki)"; rc=$?
assert_rc "deploy-pki-not-ready-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_status "deploy-pki-not-ready-token" "DEPLOY_FAILED REASON=pki-not-ready WORKLOADS=dark-tower/certificate/postgres-internal-tls" "$out"

# (test f) deploy's blueprint guard: a stale/missing platform fails LOUDLY naming provision,
# with ZERO build/apply calls. The guard runs the real check_blueprint against a stub
# provision.sh that answers like provision.sh --check.
PSTUB="${WORK}/provision-stub.sh"
cat > "$PSTUB" <<'STUB'
#!/usr/bin/env bash
[[ "$1" == "--check" ]] || { echo "provision stub: expected --check, got $*" >&2; exit 9; }
echo "BLUEPRINT ACTION=check REASON=${STUB_BP_REASON:-changed} RECORDED=aaaaaaaaaaaa CURRENT=bbbbbbbbbbbb CHANGED=kind-config"
[[ "${STUB_BP_REASON:-changed}" == match ]]
STUB
chmod +x "$PSTUB"
RUN_GUARDED='PROVISION_SH="${ARGS[0]}"; main'
for reason in changed missing unreadable; do
  reset_marks
  # Run as the devloop helper does, so the remedy is the container's command.
  out="$(STUB_BP_REASON="$reason" DT_CALLER=devloop-helper d4 src_run "$DEPLOY" "$RUN_GUARDED" "$PSTUB" 2>&1)"; rc=$?
  assert_rc "deploy-guard-${reason}-rc" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
  assert_status "deploy-guard-${reason}-token" "DEPLOY_FAILED REASON=blueprint-${reason}" "$out"
  assert_status "deploy-guard-${reason}-names-provision" "dev-cluster provision" "$out"
  assert_rc "deploy-guard-${reason}-builds-nothing" 0 "$([[ -z "$(builds)" ]] && echo 0 || echo "1 ($(builds))")"
  assert_no_marker "deploy-guard-${reason}-applies-nothing" "$MARK" "applied"
done
# The same guard run by a person on the host names the host command, not the container's.
reset_marks
out="$(STUB_BP_REASON=changed d4 src_run -u DT_CALLER "$DEPLOY" "$RUN_GUARDED" "$PSTUB" 2>&1)"
assert_status "deploy-guard-host-names-setup" "./infra/kind/scripts/setup.sh" "$out"
assert_absent "deploy-guard-host-not-container-cmd" "dev-cluster provision" "$out"
reset_marks
out="$(STUB_BP_REASON=match STUB_JOBS="$JOBS_OK" d4 src_run "$DEPLOY" "$RUN_GUARDED" "$PSTUB" 2>&1)"; rc=$?
assert_rc "deploy-guard-match-proceeds" 0 "$rc"
# No cluster at all: fails before the check, still naming provision, building nothing.
reset_marks
out="$(D4_CLUSTER=nosuchcluster d4 run_main "$DEPLOY" 2>&1)"; rc=$?
assert_rc "deploy-no-cluster-rc" 1 "$rc"
assert_status "deploy-no-cluster-token" "DEPLOY_FAILED REASON=blueprint-missing" "$out"
assert_rc "deploy-no-cluster-builds-nothing" 0 "$([[ -z "$(builds)" ]] && echo 0 || echo "1 ($(builds))")"
# The retired flags are rejected, never silently ignored.
for f in --only --skip-build --rebuild-all; do
  d4 run_main "$DEPLOY" "$f" >/dev/null 2>&1; assert_rc "deploy-rejects-retired${f}" 1 $?
  bash "$SETUP" "$f" >/dev/null 2>&1; assert_rc "setup-rejects-retired${f}" 1 $?
done

# The imperative Secrets/namespaces (provision.sh) are created as
# `create --dry-run=client -o yaml | apply -f -`: an idempotent shape, so a hand-run of a
# build step on a live cluster cannot fail with AlreadyExists. (A HALF-built cluster is never
# reused at all — provision records its blueprint only after a successful build.)
for obj in "secret generic ac-service-secrets" 'secret tls "${svc}-service-tls"' "namespace dark-tower "; do
  line="$(grep -A5 -F "create ${obj}" "$PROVISION" | tr '\n' ' ')"
  assert_rc "reuse-safe-create-${obj//[ \"\$\{\}]/-}" 0 "$([[ "$line" == *"--dry-run=client -o yaml | \${KUBECTL} apply -f -"* ]] && echo 0 || echo 1)"
done
# deploy never creates, regenerates or overwrites Secret/TLS material.
assert_absent "deploy-creates-no-secret" "create secret" "$(grep -v '^[[:space:]]*#' "$DEPLOY")"
assert_absent "deploy-runs-no-cert-recipe" "generate-dev-certs" "$(grep -v '^[[:space:]]*#' "$DEPLOY")"

# A FAILED migration Job stops deploy BEFORE the seeds and the root apply, and the host sqlx is
# never invoked (the retired host path).
reset_marks
out="$(STUB_JOB_COND_AFTER_APPLY="Failed BackoffLimitExceeded" dep)"; rc=$?
assert_rc "main-migrate-failure-rc" 1 "$rc"
assert_status "main-migrate-failure-token" "REASON=migration-failed" "$out"
assert_status "main-migrate-failure-reached-the-job" "render_migration_job" "$(cat "${MARK}/applied.migration.yaml" 2>/dev/null)"
assert_no_marker "main-migrate-failure-stops-before-seeds" "$MARK" "ran.kubectl-exec"
assert_no_marker "main-migrate-failure-stops-before-root" "$MARK" "applied.kustomization.yaml"
assert_no_marker "main-host-sqlx-never-invoked" "$MARK" "ran.host-sqlx"
for script in "$SETUP" "$DEPLOY" "$PROVISION"; do
  code="$(grep -vE '^[[:space:]]*#' "$script")"
  nm="$(basename "$script" .sh)"
  assert_absent "${nm}-no-sqlx-cli-branch-left" "sqlx-cli not installed" "$code"
  assert_absent "${nm}-no-host-sqlx-migrate-left" "sqlx migrate" "$code"
  assert_absent "${nm}-no-port-forward-migration-left" "run_migrations()" "$code"
  # The imperative ConfigMap patch and apply --prune (which could delete the imperatively-
  # created Secrets) must not come back.
  assert_absent "${nm}-has-no-configmap-patch" "patch configmap" "$code"
  assert_absent "${nm}-has-no-prune" "--prune" "$code"
done
# No unconditional restart anywhere a converge runs (setup.sh's access info still PRINTS the
# host-only "reset runtime state" commands for a human; it runs none).
for script in "$DEPLOY" "$PROVISION"; do
  assert_absent "$(basename "$script" .sh)-no-unconditional-restart" "rollout restart" "$(grep -vE '^[[:space:]]*#' "$script")"
done

# === (E) the cargo parallelism cap reaches every cargo invocation, incl. the IMAGE builds =======
# The image builds' release dependency cook + service build are the heaviest builds on the box
# and ran uncapped (nproc=32 jobs each) while the pipeline was capped — two devloops building
# images at once exhausted the 16GB WSL VM (2026-09-27). The cap now lives ONLY in
# .cargo/config.toml (build.jobs), which cargo reads everywhere in the workspace.

# The config sets a positive build.jobs under [build] (the single home of the number).
cfg_jobs="$(awk '/^\[build\]/{b=1; next} /^\[/{b=0} b && /^jobs[[:space:]]*=/{gsub(/[^0-9]/,""); print}' "${REPO_ROOT}/.cargo/config.toml")"
if [[ "$cfg_jobs" =~ ^[1-9][0-9]*$ ]]; then PASS=$((PASS + 1)); else
  FAIL=$((FAIL + 1)); FAILURES+=("[cargo-config-jobs] .cargo/config.toml must set a positive build.jobs under [build]; got '${cfg_jobs}'"); fi
# ...and nothing else restates it (a second copy of the number is how caps drift).
restated="$(grep -rlE 'CARGO_BUILD_JOBS[:=]-?[0-9]|--build-arg CARGO_BUILD_JOBS' "${REPO_ROOT}/scripts" "${REPO_ROOT}/infra" 2>/dev/null | grep -v '/setup.test.sh$' || true)"
if [ -z "$restated" ]; then PASS=$((PASS + 1)); else
  FAIL=$((FAIL + 1)); FAILURES+=("[cargo-cap-not-restated] the cap is restated outside .cargo/config.toml: ${restated}"); fi

# Every Dockerfile STAGE that compiles copies .cargo/ in BEFORE its first cargo compile (the
# dependency cook runs before `COPY . .`), so a new service's Dockerfile cannot build uncapped.
# `cargo install` counts too (the db-migrate image compiles sqlx-cli; ADR-0038 devloop 2).
df_count=0
for df in "${REPO_ROOT}"/infra/docker/*/Dockerfile; do
  df_count=$((df_count + 1))
  bad="$(awk '
    /^FROM /                        { stage=$0; cfg=0; next }
    /^COPY (\.cargo\/? \.cargo\/?|\. \.)/ { cfg=1 }
    /^RUN cargo (chef cook|build|install)/  { if (!cfg) print stage }
  ' "$df" | sort -u)"
  if [ -z "$bad" ]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1)); FAILURES+=("[dockerfile-cargo-config-copied] ${df#"${REPO_ROOT}"/}: a cargo compile runs in stage '${bad}' before .cargo/ is copied in, so it ignores the build.jobs cap"); fi
done
# Positive control: the loop must have checked the four service Dockerfiles, not zero.
if [ "$df_count" -ge 4 ]; then PASS=$((PASS + 1)); else
  FAIL=$((FAIL + 1)); FAILURES+=("[dockerfile-cap-nonvacuous] expected >=4 service Dockerfiles, found ${df_count}"); fi

# ---- extract_manifest_images: a comment must never become an image ----------------
# Regression for Gate 2 attempt 1: a ConfigMap-literal comment "# image: without this"
# was extracted as an image and `podman pull docker.io/without` broke bring-up.
emi() { src_run "$DEPLOY" 'printf "%s" "${ARGS[0]}" | extract_manifest_images' "$1"; }
# Value-equality check on the extractor's OUTPUT, feeding the shared PASS/FAIL
# counters. An exit code cannot express "extracted nothing" vs "extracted the wrong
# thing", and extracting a wrong thing is precisely the regression.
emi_expect() {
  local label="$1" expected="$2" actual="$3"
  if [[ "$actual" == "$expected" ]]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1)); FAILURES+=("[${label}] expected=${expected@Q} actual=${actual@Q}"); fi
}

emi_out=$(emi $'      containers:\n      - name: c\n        image: otel/opentelemetry-collector-contrib:0.161.0\n')
emi_expect "emi-real-image-key"         "otel/opentelemetry-collector-contrib:0.161.0" "$emi_out"
emi_out=$(emi $'      - image: redis:7.2-alpine\n')
emi_expect "emi-list-item-image-key"    "redis:7.2-alpine" "$emi_out"
emi_out=$(emi $'      # image: without this, the second writer is dropped\n')
emi_expect "emi-comment-never-matches"  "" "$emi_out"
emi_out=$(emi $'    # Measured on the pinned image: without this, the total reads 29\n')
emi_expect "emi-midline-prose-never-matches" "" "$emi_out"
emi_out=$(emi $'  data:\n    note: the image: field is set elsewhere\n')
emi_expect "emi-value-text-never-matches" "" "$emi_out"

# === (F) ADR-0038 devloop 2: shared pins and retired paths ======================================

# --- cargo_lock_version: the ONE Cargo.lock reader (sqlx-cli pin for both images) -----------
LIB="${REPO_ROOT}/infra/lib/cargo-lock-version.sh"
clv() { src_run "$LIB" 'cargo_lock_version "${ARGS[@]}"' "$1" "$2" 2>&1; }
LOCKS="${WORK}/locks"; mkdir -p "$LOCKS"
printf '[[package]]\nname = "sqlx-core"\nversion = "9.9.9"\n\n[[package]]\nname = "sqlx"\nversion = "0.8.6"\n' > "$LOCKS/one.lock"
printf '[[package]]\nname = "sqlx-core"\nversion = "0.8.6"\n' > "$LOCKS/none.lock"
printf '[[package]]\nname = "sqlx"\nversion = "0.7.4"\n\n[[package]]\nname = "sqlx"\nversion = "0.8.6"\n' > "$LOCKS/two.lock"
out="$(clv "$LOCKS/one.lock" sqlx)"; rc=$?
assert_rc "cargo-lock-version-exact-match-rc" 0 "$rc"
emi_expect "cargo-lock-version-exact-match" "0.8.6" "$out"
emi_expect "cargo-lock-version-not-fooled-by-sqlx-core" "0.8.6" "$out"
out="$(clv "$LOCKS/none.lock" sqlx)"; rc=$?
assert_rc "cargo-lock-version-missing-fails" 1 "$rc"
assert_status "cargo-lock-version-missing-says-so" "no \`sqlx\` package" "$out"
out="$(clv "$LOCKS/two.lock" sqlx)"; rc=$?
assert_rc "cargo-lock-version-ambiguous-fails" 1 "$rc"
assert_status "cargo-lock-version-ambiguous-says-so" "more than one version" "$out"
out="$(clv "${REPO_ROOT}/Cargo.lock" sqlx)"; rc=$?
assert_rc "cargo-lock-version-real-lock" 0 "$([[ $rc -eq 0 && "$out" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && echo 0 || echo "1 (${out})")"
# Both images take the pin from that reader — never a hand-typed version.
assert_status "devloop-sh-derives-sqlx-cli-version" 'cargo_lock_version "${script_dir}/../../Cargo.lock" sqlx' "$(cat "${REPO_ROOT}/infra/devloop/devloop.sh")"
assert_status "devloop-dockerfile-pins-sqlx-cli" '--version "=${SQLX_CLI_VERSION}"' "$(cat "${REPO_ROOT}/infra/devloop/Dockerfile")"
assert_status "db-migrate-dockerfile-pins-sqlx-cli" '--version "=${SQLX_CLI_VERSION}"' "$(cat "${REPO_ROOT}/infra/docker/db-migrate/Dockerfile")"

# --- Rust version: rust-toolchain.toml is the ONE source; every site derives from it ----------
# rustup reads the file on every cargo/rustc call (CI, devloop container, host helper build);
# the images take `ARG RUST_VERSION` (no default) from the ONE reader, infra/lib/rust-toolchain.sh,
# via devloop.sh and deploy.sh:image_build_args. These checks prove DERIVATION (a sentinel value
# comes out of every consumer) and that no literal copy is left anywhere it could drift.
RTLIB="${REPO_ROOT}/infra/lib/rust-toolchain.sh"
rtv() { src_run "$RTLIB" 'rust_toolchain_version "${ARGS[@]}"' "$1" 2>&1; }
RTS="${WORK}/rt"; mkdir -p "$RTS"
rt_file() { printf '%b' "$2" > "$RTS/$1.toml"; }
rt_file good      '[toolchain]\nchannel = "9.8.7"\nprofile = "minimal"\ncomponents = ["rustfmt", "clippy"]\n'
rt_file commented '# header\n\n[toolchain]\nchannel = "9.8.7"\n'
rt_file nochannel '[toolchain]\nprofile = "minimal"\n'
rt_file dup       '[toolchain]\nchannel = "9.8.7"\nchannel = "9.8.7"\n'
rt_file stable    '[toolchain]\nchannel = "stable"\n'
rt_file nightly   '[toolchain]\nchannel = "nightly"\n'
rt_file twopart   '[toolchain]\nchannel = "1.99"\n'
rt_file trailing  '[toolchain]\nchannel = "9.8.7" # pinned\n'
rt_file squote    "[toolchain]\nchannel = '9.8.7'\n"
rt_file path      '[toolchain]\nchannel = "9.8.7"\npath = "/tmp/evil"\n'
rt_file unknown   '[toolchain]\nchannel = "9.8.7"\ntargets = ["wasm32-unknown-unknown"]\n'
rt_file twotables '[toolchain]\nchannel = "9.8.7"\n[other]\nchannel = "1.0.0"\n'
rt_file notable   'channel = "9.8.7"\n'
out="$(rtv "$RTS/good.toml")"; rc=$?
assert_rc  "rust-toolchain-exact-rc" 0 "$rc"
emi_expect "rust-toolchain-exact" "9.8.7" "$out"
out="$(rtv "$RTS/commented.toml")"; emi_expect "rust-toolchain-comments-and-blanks-ok" "9.8.7" "$out"
for bad in nochannel dup stable nightly twopart trailing squote path unknown twotables notable; do
  out="$(rtv "$RTS/${bad}.toml")"; rc=$?
  assert_rc "rust-toolchain-${bad}-rejected" 1 "$rc"
  assert_status "rust-toolchain-${bad}-says-why" "ERROR: rust_toolchain_version" "$out"
done
out="$(rtv "$RTS/path.toml")";    assert_status "rust-toolchain-path-names-allow-list" "allow-list" "$out"
out="$(rtv "$RTS/absent.toml")"; rc=$?
assert_rc "rust-toolchain-unreadable-fails" 1 "$rc"
RUST_PIN="$(rtv "${REPO_ROOT}/rust-toolchain.toml")"; rc=$?
assert_rc "rust-toolchain-real-file" 0 "$([[ $rc -eq 0 && "$RUST_PIN" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && echo 0 || echo "1 (${RUST_PIN})")"
# The ONLY toolchain file in the tree is the root rust-toolchain.toml. rustup resolves the
# override by walking UP from the cwd, so a nested `rust-toolchain[.toml]` (e.g. under a fuzz
# crate) or a legacy plain-text root `rust-toolchain` would win for every cargo call made there,
# without ever passing through the reader's allow-list / X.Y.Z check.
toolchain_files() {  # $1 = root; prints every toolchain file, relative to the root
  find "$1" \( -name rust-toolchain -o -name rust-toolchain.toml \) \
    -not -path '*/target/*' -not -path '*/node_modules/*' -not -path '*/.git/*' | sed "s#^$1/##" | sort
}
tf="$(toolchain_files "$REPO_ROOT")"
emi_expect "only-root-rust-toolchain-file" "rust-toolchain.toml" "$tf"
TFROOT="${WORK}/tfroot"; mkdir -p "$TFROOT/crates/x/fuzz"; : > "$TFROOT/rust-toolchain.toml"
: > "$TFROOT/crates/x/fuzz/rust-toolchain.toml"
tf="$(toolchain_files "$TFROOT")"
assert_rc "nested-rust-toolchain-file-trips" 0 "$([[ "$tf" != "rust-toolchain.toml" ]] && echo 0 || echo 1)"
rm "$TFROOT/crates/x/fuzz/rust-toolchain.toml"; : > "$TFROOT/rust-toolchain"
tf="$(toolchain_files "$TFROOT")"
assert_rc "legacy-rust-toolchain-file-trips" 0 "$([[ "$tf" != "rust-toolchain.toml" ]] && echo 0 || echo 1)"

# Derivation, not agreement: deploy.sh:image_build_args against a root whose file says 9.8.7.
RTROOT="${WORK}/rtroot"; mkdir -p "$RTROOT/infra"; cp "$RTS/good.toml" "$RTROOT/rust-toolchain.toml"; cp "${REPO_ROOT}/Cargo.lock" "$RTROOT/"
printf 'cargo-chef 7.6.5\n' > "$RTROOT/infra/cargo-tools.versions"
iba() { src_run "$DEPLOY" 'PROJECT_ROOT="${ARGS[0]}"; image_build_args "${ARGS[1]}"' "$RTROOT" "$1" 2>&1 | tr '\n' ' '; }
out="$(iba localhost/ac-service)"
assert_status "image-build-args-service-derives-rust" "--build-arg RUST_VERSION=9.8.7 " "$out"
assert_status "image-build-args-service-derives-cargo-chef" "--build-arg CARGO_CHEF_VERSION=7.6.5 " "$out"
out="$(iba localhost/db-migrate)"
assert_status "image-build-args-migrate-derives-rust" "--build-arg RUST_VERSION=9.8.7 " "$out"
assert_status "image-build-args-migrate-keeps-sqlx" "--build-arg SQLX_CLI_VERSION=" "$out"
rm "$RTROOT/rust-toolchain.toml"
out="$(src_run "$DEPLOY" 'PROJECT_ROOT="${ARGS[0]}"; image_build_args "${ARGS[1]}"' "$RTROOT" localhost/ac-service 2>&1)"; rc=$?
assert_rc "image-build-args-missing-toolchain-fails" 1 "$rc"
# devloop.sh: ONE build site (build_devloop_image), reached from both the image-only
# `--rebuild` path and the launch path; its RUST_VERSION build-arg is a variable assigned
# from the reader, never a literal.
DLSH="$(cat "${REPO_ROOT}/infra/devloop/devloop.sh")"
assert_status "devloop-sh-derives-rust-version" 'rust_toolchain_version "${script_dir}/../../rust-toolchain.toml"' "$DLSH"
dl_builds="$(grep -c 'podman build ' <<< "$DLSH")"
dl_callers="$(grep -cE '^[[:space:]]+build_devloop_image "\$SCRIPT_DIR" "\$IMAGE"$' <<< "$DLSH")"
dl_rust_var="$(grep -c -- '--build-arg "RUST_VERSION=\${RUST_VERSION}"' <<< "$DLSH")"
dl_rust_any="$(grep -c -- '--build-arg "RUST_VERSION=' <<< "$DLSH")"
dl_rust_set="$(grep -cF 'RUST_VERSION="$(read_rust_version "$script_dir")"' <<< "$DLSH")"
assert_rc "devloop-sh-one-build-site" 0 "$([[ "$dl_builds" -eq 1 && "$dl_callers" -eq 2 && "$dl_rust_var" -eq 1 && "$dl_rust_any" -eq 1 && "$dl_rust_set" -eq 1 ]] && echo 0 || echo "1 (builds=${dl_builds} callers=${dl_callers} var=${dl_rust_var} any=${dl_rust_any} from-reader=${dl_rust_set})")"
assert_rc "devloop-sh-no-literal-rust-assignment" 0 "$(grep -qE '(^|[^_A-Z])RUST_VERSION=["'"'"']?[0-9]' <<< "$DLSH" && echo 1 || echo 0)"
assert_status "devloop-sh-helper-built-from-repo-root" '(cd "$REPO_ROOT" && quiet_unless_fails cargo build --release -p devloop-helper' "$DLSH"

# No literal Rust version anywhere it could drift. Positive controls keep the scans non-vacuous.
rust_literal_sites() {  # $1 = root; prints one line per literal Rust-version site
  local root="$1"
  grep -HnE '^ARG RUST_VERSION=' "${root}"/infra/docker/*/Dockerfile "${root}/infra/devloop/Dockerfile" 2>/dev/null
  grep -HniE '^[[:space:]]*FROM[[:space:]].*rust:[0-9]' "${root}"/infra/docker/*/Dockerfile "${root}/infra/devloop/Dockerfile" 2>/dev/null
  grep -HnE 'rustup (toolchain install|default) [0-9]|rustup default' "${root}"/.github/workflows/*.yml 2>/dev/null
}
rl="$(rust_literal_sites "$REPO_ROOT")"
assert_rc "rust-version-no-literal-sites" 0 "$([[ -z "$rl" ]] && echo 0 || echo "1 (${rl//$'\n'/ | })")"
rv_files="$(ls "${REPO_ROOT}"/infra/docker/*/Dockerfile "${REPO_ROOT}/infra/devloop/Dockerfile" | wc -l)"
rv_from="$(cat "${REPO_ROOT}"/infra/docker/*/Dockerfile "${REPO_ROOT}/infra/devloop/Dockerfile" | grep -cE '^FROM docker\.io/library/rust:\$\{RUST_VERSION\}-')"
rv_arg="$(cat "${REPO_ROOT}"/infra/docker/*/Dockerfile "${REPO_ROOT}/infra/devloop/Dockerfile" | grep -cx 'ARG RUST_VERSION')"
assert_rc "rust-version-dockerfiles-nonvacuous" 0 "$([[ "$rv_files" -ge 6 && "$rv_from" -eq "$rv_files" && "$rv_arg" -eq "$rv_files" ]] && echo 0 || echo "1 (files=${rv_files} from=${rv_from} arg=${rv_arg})")"
rv_install="$(cat "${REPO_ROOT}"/.github/workflows/*.yml | grep -cE '^[[:space:]]+rustup toolchain install$')"
assert_rc "rust-version-workflows-read-the-file" 0 "$([[ "$rv_install" -ge 4 ]] && echo 0 || echo "1 (${rv_install} no-arg installs)")"
# .dockerignore is an allowlist (dt-guard docker-context enforces the dialect):
# rust-toolchain.toml stays out of the build context because `*` excludes it and
# no `!` line re-includes it — the image reads RUST_VERSION as a build-arg only.
assert_rc "dockerignore-excludes-rust-toolchain" 0 "$(grep -qx '\*' "${REPO_ROOT}/.dockerignore" && ! grep -qE '^!rust-toolchain\.toml/?$' "${REPO_ROOT}/.dockerignore" && echo 0 || echo 1)"
# cargo-chef: ONE value (infra/cargo-tools.versions, read by deploy.sh), no Dockerfile default,
# never an unpinned install.
chef_sites="$(cat "${REPO_ROOT}"/infra/docker/*-service/Dockerfile | grep -c 'cargo install cargo-chef --locked --version "=${CARGO_CHEF_VERSION}"')"
chef_files="$(ls "${REPO_ROOT}"/infra/docker/*-service/Dockerfile | wc -l)"
assert_rc "cargo-chef-pinned-in-every-service-image" 0 "$([[ "$chef_files" -ge 4 && "$chef_sites" -eq "$chef_files" ]] && echo 0 || echo "1 (${chef_sites} of ${chef_files})")"
assert_rc "cargo-chef-no-dockerfile-default" 0 "$(grep -qE '^ARG CARGO_CHEF_VERSION=' "${REPO_ROOT}"/infra/docker/*/Dockerfile && echo 1 || echo 0)"
assert_rc "cargo-chef-no-unpinned-install" 0 "$(grep -hE 'cargo install cargo-chef' "${REPO_ROOT}"/infra/docker/*/Dockerfile | grep -qv -- '--version' && echo 1 || echo 0)"
# MSRV (`rust-version`) is deliberately NOT declared: this is an application workspace, so the
# minimum Rust IS the pinned toolchain and a `rust-version` would be a second copy of it with no
# consumer (resolver 2 — not MSRV-aware). See docs/devloop-outputs/2026-10-05-rust-latest-stable/.
# vendor/ is excluded: a vendored crate's manifest is upstream's, kept byte-identical by
# `dt-guard vendor-patches` (vendor/patches/<crate>/PATCH.md), so its `rust-version` is not a
# copy of OUR toolchain pin and cannot be edited away.
msrv="$(find "${REPO_ROOT}" -name Cargo.toml -not -path '*/target/*' -not -path '*/node_modules/*' -not -path "${REPO_ROOT}/vendor/*" -exec grep -lE '^[[:space:]]*rust-version[[:space:]]*=' {} + 2>/dev/null)"
assert_rc "no-rust-version-msrv-declared" 0 "$([[ -z "$msrv" ]] && echo 0 || echo "1 (${msrv//$'\n'/ })")"
# Negative controls: each literal kind trips the scan.
RVROOT="${WORK}/rvroot"; mkdir -p "$RVROOT/infra/docker/x" "$RVROOT/infra/devloop" "$RVROOT/.github/workflows"
printf 'ARG RUST_VERSION\nFROM docker.io/library/rust:${RUST_VERSION}-slim-bookworm\n' > "$RVROOT/infra/devloop/Dockerfile"
printf 'ARG RUST_VERSION=1.99.0\n' > "$RVROOT/infra/docker/x/Dockerfile"
assert_rc "rust-version-arg-default-trips" 0 "$([[ -n "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"
printf 'FROM docker.io/library/rust:1.99.0-slim-bookworm\n' > "$RVROOT/infra/docker/x/Dockerfile"
assert_rc "rust-version-from-literal-trips" 0 "$([[ -n "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"
printf 'from --platform=linux/amd64 docker.io/library/rust:1.99.0-slim-bookworm AS extra\n' > "$RVROOT/infra/docker/x/Dockerfile"
assert_rc "rust-version-from-flag-stage-literal-trips" 0 "$([[ -n "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"
printf 'ARG RUST_VERSION\n' > "$RVROOT/infra/docker/x/Dockerfile"
assert_rc "rust-version-clean-root-passes" 0 "$([[ -z "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"
printf '        run: rustup toolchain install 1.99.0 --profile minimal\n' > "$RVROOT/.github/workflows/w.yml"
assert_rc "rust-version-workflow-install-literal-trips" 0 "$([[ -n "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"
printf '        run: |\n          rustup toolchain install\n          rustup default 1.99.0\n' > "$RVROOT/.github/workflows/w.yml"
assert_rc "rust-version-workflow-default-trips" 0 "$([[ -n "$(rust_literal_sites "$RVROOT")" ]] && echo 0 || echo 1)"

# --- cargo tool pins: infra/cargo-tools.versions is the ONE source (devloop image + every workflow)
# cargo-nextest / cargo-audit / cargo-llvm-cov / cargo-fuzz are read through the ONE reader,
# infra/lib/cargo-tools.sh; sqlx-cli's pin is Cargo.lock's `sqlx` (checked above).
CTLIB="${REPO_ROOT}/infra/lib/cargo-tools.sh"
ctv() { src_run "$CTLIB" 'cargo_tool_version "${ARGS[@]}"' "$@" 2>&1; }
CTS="${WORK}/ct"; mkdir -p "$CTS"
printf '# header\n\ncargo-nextest 9.8.7\ncargo-audit 1.2.3\n' > "$CTS/good"
printf 'cargo-nextest 9.8\n'                         > "$CTS/twopart"
printf 'cargo-nextest 9.8.7 # pinned\n'              > "$CTS/trailing"
printf 'cargo-nextest 9.8.7\ncargo-nextest 9.8.8\n'  > "$CTS/dup"
printf 'cargo-audit 1.2.3\n'                         > "$CTS/absent"
out="$(ctv "$CTS/good" cargo-nextest)"; rc=$?
assert_rc  "cargo-tools-exact-rc" 0 "$rc"
emi_expect "cargo-tools-exact" "9.8.7" "$out"
emi_expect "cargo-tools-second-entry" "1.2.3" "$(ctv "$CTS/good" cargo-audit)"
for bad in twopart trailing dup absent; do
  out="$(ctv "$CTS/${bad}" cargo-nextest)"; rc=$?
  assert_rc     "cargo-tools-${bad}-rejected"  1 "$rc"
  assert_status "cargo-tools-${bad}-says-why"  "ERROR: cargo_tool_version" "$out"
done
out="$(ctv "$CTS/missing-file" cargo-nextest)"; rc=$?
assert_rc "cargo-tools-unreadable-fails" 1 "$rc"
for tool in cargo-nextest cargo-audit cargo-llvm-cov cargo-fuzz cargo-chef; do
  out="$(ctv "${REPO_ROOT}/infra/cargo-tools.versions" "$tool")"; rc=$?
  assert_rc "cargo-tools-real-${tool}" 0 "$([[ $rc -eq 0 && "$out" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && echo 0 || echo "1 (${out})")"
done

# devloop.sh: each image tool pin is read through the reader and passed as its build arg;
# the Dockerfile has no defaults for them and installs exactly those versions.
DLDF="$(cat "${REPO_ROOT}/infra/devloop/Dockerfile")"
for pair in CARGO_NEXTEST_VERSION:cargo-nextest CARGO_LLVM_COV_VERSION:cargo-llvm-cov CARGO_AUDIT_VERSION:cargo-audit; do
  var="${pair%%:*}"; tool="${pair#*:}"
  assert_status "devloop-sh-reads-${tool}"      "${var}=\"\$(read_cargo_tool_version \"\$script_dir\" ${tool})\"" "$DLSH"
  assert_status "devloop-sh-passes-${tool}"     "--build-arg \"${var}=\${${var}}\"" "$DLSH"
  assert_rc     "devloop-dockerfile-no-default-${tool}" 0 "$(grep -qE "^ARG ${var}=" <<< "$DLDF" && echo 1 || echo 0)"
  assert_status "devloop-dockerfile-installs-${tool}" "cargo install ${tool} --locked --version \"=\${${var}}\"" "$DLDF"
done

# --- Playwright pin: pnpm-lock.yaml is the ONE source (devloop image) ------------------------
# The devloop image's baked Chromium must match the `playwright` package the tests run. The
# Dockerfile takes `ARG PLAYWRIGHT_VERSION` (no default) from the ONE reader,
# infra/lib/pnpm-lock-version.sh, via devloop.sh. Reader contract + derivation + the
# package.json pins agreeing with the lockfile.
PLLIB="${REPO_ROOT}/infra/lib/pnpm-lock-version.sh"
plv() { src_run "$PLLIB" 'pnpm_lock_version "${ARGS[@]}"' "$1" "$2" 2>&1; }
PLS="${WORK}/pnpm-locks"; mkdir -p "$PLS"
pl_file() { printf '%b' "$2" > "$PLS/$1.yaml"; }
# importers + snapshots carry DIFFERENT playwright versions (9.9.9): only packages: counts.
pl_file good "lockfileVersion: '9.0'\n\nimporters:\n\n  packages/web-app:\n    devDependencies:\n      playwright:\n        specifier: 9.9.9\n        version: 9.9.9\n\npackages:\n\n  playwright-core@9.9.9:\n    resolution: {integrity: sha512-x}\n\n  playwright@1.62.1:\n    resolution: {integrity: sha512-y}\n\n  '@vitest/browser-playwright@4.1.10':\n    resolution: {integrity: sha512-z}\n\nsnapshots:\n\n  playwright@9.9.9:\n    dependencies:\n      playwright-core: 9.9.9\n\n  '@vitest/browser-playwright@4.1.10(playwright@9.9.9)':\n    dependencies:\n      playwright: 9.9.9\n"
pl_file quoted "packages:\n\n  'playwright@1.62.1':\n    resolution: {integrity: sha512-y}\n"
pl_file peer   "packages:\n\n  playwright@1.62.1(foo@1.0.0):\n    resolution: {integrity: sha512-y}\n"
pl_file pre    "packages:\n\n  playwright@1.63.0-alpha.2:\n    resolution: {integrity: sha512-y}\n"
pl_file two    "packages:\n\n  playwright@1.62.1:\n    resolution: {}\n\n  playwright@1.55.0:\n    resolution: {}\n"
pl_file none   "packages:\n\n  playwright-core@1.62.1:\n    resolution: {}\n\nsnapshots:\n\n  playwright@1.62.1: {}\n"
pl_file badver "packages:\n\n  playwright@1.62.1;rm:\n    resolution: {}\n"
out="$(plv "$PLS/good.yaml" playwright)"; rc=$?
assert_rc  "pnpm-lock-version-exact-rc" 0 "$rc"
emi_expect "pnpm-lock-version-packages-section-only" "1.62.1" "$out"
emi_expect "pnpm-lock-version-not-fooled-by-playwright-core" "9.9.9" "$(plv "$PLS/good.yaml" playwright-core)"
emi_expect "pnpm-lock-version-scoped-quoted-key" "4.1.10" "$(plv "$PLS/good.yaml" @vitest/browser-playwright)"
emi_expect "pnpm-lock-version-quoted-key"  "1.62.1" "$(plv "$PLS/quoted.yaml" playwright)"
emi_expect "pnpm-lock-version-peer-suffix" "1.62.1" "$(plv "$PLS/peer.yaml" playwright)"
emi_expect "pnpm-lock-version-prerelease"  "1.63.0-alpha.2" "$(plv "$PLS/pre.yaml" playwright)"
out="$(plv "$PLS/two.yaml" playwright)"; rc=$?
assert_rc     "pnpm-lock-version-ambiguous-fails" 1 "$rc"
assert_status "pnpm-lock-version-ambiguous-says-so" "more than one version" "$out"
assert_status "pnpm-lock-version-ambiguous-lists-versions" "1.55.0 1.62.1" "$out"
out="$(plv "$PLS/none.yaml" playwright)"; rc=$?
assert_rc     "pnpm-lock-version-missing-fails" 1 "$rc"
assert_status "pnpm-lock-version-missing-says-so" "no \`playwright\` package" "$out"
out="$(plv "$PLS/badver.yaml" playwright)"; rc=$?
assert_rc     "pnpm-lock-version-bad-shape-fails" 1 "$rc"
assert_status "pnpm-lock-version-bad-shape-says-so" "is not X.Y.Z" "$out"
out="$(plv "$PLS/absent.yaml" playwright)"; rc=$?
assert_rc "pnpm-lock-version-unreadable-fails" 1 "$rc"
re_lib="$(sed -n "s/^__PNPM_LOCK_VERSION_RE='\(.*\)'$/\1/p" "$PLLIB")"
PW_PIN="$(plv "${REPO_ROOT}/pnpm-lock.yaml" playwright)"; rc=$?
assert_rc "pnpm-lock-version-real-lock" 0 "$([[ $rc -eq 0 && -n "$re_lib" && "$PW_PIN" =~ $re_lib ]] && echo 0 || echo "1 (${PW_PIN})")"
# Every workspace package declaring `playwright` pins EXACTLY the version the lockfile
# resolves — so the packages agree with each other AND with the image. Set derived by glob;
# non-vacuous (web-app + sdk-svelte today).
pw_pins=0; pw_bad=""
for pj in "${REPO_ROOT}"/packages/*/package.json; do
  pin="$(grep -oE '"playwright"[[:space:]]*:[[:space:]]*"[^"]*"' "$pj" | sed -E 's/.*"([^"]*)"$/\1/')"
  [[ -n "$pin" ]] || continue
  pw_pins=$((pw_pins + 1))
  [[ "$pin" == "$PW_PIN" ]] || pw_bad+=" ${pj#"${REPO_ROOT}/"}=${pin}"
done
assert_rc "playwright-package-pins-match-lock" 0 "$([[ "$pw_pins" -ge 2 && -z "$pw_bad" ]] && echo 0 || echo "1 (pins=${pw_pins} lock=${PW_PIN}${pw_bad})")"
# devloop.sh derives + passes it; the Dockerfile has no default and no literal version.
assert_status "devloop-sh-derives-playwright-version" 'pnpm_lock_version "${script_dir}/../../pnpm-lock.yaml" playwright' "$DLSH"
assert_status "devloop-sh-reads-playwright"  'PLAYWRIGHT_VERSION="$(read_playwright_version "$script_dir")"' "$DLSH"
assert_status "devloop-sh-passes-playwright" '--build-arg "PLAYWRIGHT_VERSION=${PLAYWRIGHT_VERSION}"' "$DLSH"
assert_rc     "devloop-dockerfile-bare-playwright-arg" 0 "$(grep -cx 'ARG PLAYWRIGHT_VERSION' <<< "$DLDF" | grep -qx 1 && echo 0 || echo 1)"
assert_status "devloop-dockerfile-runs-playwright-install" 'playwright-install.sh "${PLAYWRIGHT_VERSION}"' "$DLDF"
pw_lit="$(cat "${REPO_ROOT}/infra/devloop/Dockerfile" "${REPO_ROOT}/infra/devloop/devloop.sh" | grep -nE 'playwright@[0-9]|PLAYWRIGHT_VERSION=[0-9]' || true)"
assert_rc "playwright-no-literal-version" 0 "$([[ -z "$pw_lit" ]] && echo 0 || echo "1 (${pw_lit//$'\n'/ | })")"

# --- playwright-install.sh: bounded + retried browser download (hermetic, stub npx) ----------
PWI="${REPO_ROOT}/infra/devloop/playwright-install.sh"
# Version-shape regex: two byte-identical copies (the image build context can't source the
# reader) — drift guard. Non-vacuous: both extractions must be non-empty.
re_pwi="$(sed -n "s/^__PLAYWRIGHT_VERSION_RE='\(.*\)'$/\1/p" "$PWI")"
assert_rc "playwright-version-regex-copies-identical" 0 "$([[ -n "$re_lib" && "$re_lib" == "$re_pwi" ]] && echo 0 || echo "1 (lib=${re_lib@Q} install=${re_pwi@Q})")"
PWS="${WORK}/pwi"; mkdir -p "$PWS/bin"
# Stub npx: counts invocations in $PWS/count; behaviour from $PWS/mode:
#   ok | fail | hang | hang-ignore-term | fail-then-ok. Each attempt plants a partial browser
#   dir and records whether the previous attempt's dir was still present.
cat > "$PWS/bin/npx" <<'STUB'
#!/usr/bin/env bash
n=$(( $(cat "$PWI_DIR/count" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$PWI_DIR/count"
[[ -e "$PLAYWRIGHT_BROWSERS_PATH/partial" ]] && echo "stale-on-attempt-$n" >> "$PWI_DIR/stale"
mkdir -p "$PLAYWRIGHT_BROWSERS_PATH"; : > "$PLAYWRIGHT_BROWSERS_PATH/partial"
echo "$*" > "$PWI_DIR/args"
case "$(cat "$PWI_DIR/mode")" in
  ok) exit 0 ;;
  fail) exit 3 ;;
  hang) exec sleep 30 ;;
  hang-ignore-term) trap '' TERM; sleep 30 & wait; sleep 30 ;;
  fail-then-ok) [[ "$n" -ge 2 ]] && exit 0 || exit 3 ;;
esac
STUB
chmod +x "$PWS/bin/npx"
pwi_run() {  # $1 = mode, rest = args; sets out/rc/attempts
  rm -rf "$PWS/count" "$PWS/stale" "$PWS/args" "$PWS/browsers"; echo "$1" > "$PWS/mode"; shift
  out="$(PATH="$PWS/bin:$PATH" PWI_DIR="$PWS" PLAYWRIGHT_BROWSERS_PATH="$PWS/browsers" \
    PLAYWRIGHT_INSTALL_TIMEOUT_SECS=0.2 PLAYWRIGHT_INSTALL_KILL_AFTER_SECS=0.2 \
    PLAYWRIGHT_INSTALL_ATTEMPTS=3 PLAYWRIGHT_INSTALL_RETRY_SLEEP_SECS=0 \
    timeout 60 bash "$PWI" "$@" 2>&1)"; rc=$?
  attempts="$(cat "$PWS/count" 2>/dev/null || echo 0)"
}
pwi_run ok 1.62.1
assert_rc  "pwi-ok-rc" 0 "$rc"
emi_expect "pwi-ok-one-attempt" "1" "$attempts"
emi_expect "pwi-ok-pinned-args" "-y playwright@1.62.1 install chromium" "$(cat "$PWS/args")"
pwi_run fail-then-ok 1.62.1
assert_rc  "pwi-retry-rc" 0 "$rc"
emi_expect "pwi-retry-two-attempts" "2" "$attempts"
assert_status "pwi-retry-logs-attempt-rc" "attempt 1/3 rc=3" "$out"
assert_rc "pwi-partial-wiped-between-attempts" 0 "$([[ ! -e "$PWS/stale" ]] && echo 0 || echo "1 ($(cat "$PWS/stale"))")"
pwi_run hang 1.62.1
assert_rc  "pwi-hang-fails" 1 "$rc"
emi_expect "pwi-hang-exactly-n-attempts" "3" "$attempts"
assert_status "pwi-hang-logs-timeout" "rc=124 (124=timeout" "$out"
assert_status "pwi-hang-names-step" "ERROR: devloop image step 'npx playwright@1.62.1 install chromium' failed after 3 attempt(s) (timeout 0.2s each, last rc=124)" "$out"
pwi_run hang-ignore-term 1.62.1
assert_rc  "pwi-term-ignored-still-bounded" 1 "$rc"
emi_expect "pwi-term-ignored-exactly-n-attempts" "3" "$attempts"
assert_status "pwi-term-ignored-killed" "last rc=137" "$out"
pwi_run fail 1.62.1
assert_rc  "pwi-fail-fails" 1 "$rc"
assert_rc "pwi-fail-wipes-final-partial" 0 "$([[ ! -e "$PWS/browsers" ]] && echo 0 || echo 1)"
pwi_run ok '1.62.1;rm -rf /'
assert_rc  "pwi-bad-version-refused" 1 "$rc"
emi_expect "pwi-bad-version-no-npx" "0" "$attempts"
assert_status "pwi-bad-version-says-why" "is not X.Y.Z" "$out"

# No cargo tool install in a workflow or an image may float or carry a literal version:
# `tool: cargo-x` must be `@${{ steps.pins.outputs.cargo-x }}`, and every `cargo install`
# must be --locked with a `--version "=${VAR}"` variable. Scans ALL workflow files and ALL
# Dockerfiles, so the next unpinned install is caught wherever it lands. sqlx-cli is pinned
# by Cargo.lock, not this file, and checked above (db-migrate's install spans two lines).
# Positive controls below.
cargo_tool_pin_violations() {  # $1 = root; prints one line per unpinned/literal install
  local root="$1" f
  for f in "${root}"/.github/workflows/*.yml "${root}/infra/devloop/Dockerfile" "${root}"/infra/docker/*/Dockerfile; do
    [[ -r "$f" ]] || continue
    grep -HnE '^[[:space:]]*tool:[[:space:]]*cargo-' "$f" \
      | grep -vE 'tool:[[:space:]]*(cargo-[a-z0-9-]+)@\$\{\{ steps\.pins\.outputs\.\1 \}\}[[:space:]]*$'
    grep -HnE 'cargo install [a-z]' "$f" \
      | grep -vE 'cargo install sqlx-cli ' \
      | grep -vE 'cargo install [a-z0-9-]+ (.* )?--locked( .*)? --version "=\$\{[A-Za-z_]+\}"' \
      | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#'
  done
  return 0
}
cv="$(cargo_tool_pin_violations "$REPO_ROOT")"
assert_rc "cargo-tool-pins-no-violations" 0 "$([[ -z "$cv" ]] && echo 0 || echo "1 (${cv//$'\n'/ | })")"
# A command substitution inside echo's arguments does not trip `bash -e`, so a failing pin
# reader would write `x=` and pass an empty version on. Assign first, then echo.
ECHO_SUB_RE='^[[:space:]]*echo "[A-Za-z0-9_-]+=\$\('
ct_echo_sub="$(grep -HnE "$ECHO_SUB_RE" "${REPO_ROOT}"/.github/workflows/*.yml)"
assert_rc "workflow-outputs-never-echo-a-substitution" 0 "$([[ -z "$ct_echo_sub" ]] && echo 0 || echo "1 (${ct_echo_sub//$'\n'/ | })")"
assert_rc "workflow-echo-substitution-control-trips" 0 "$(printf '          echo "cargo-audit=$(cargo_tool_version f cargo-audit)" >> "$GITHUB_OUTPUT"\n' | grep -qE "$ECHO_SUB_RE" && echo 0 || echo 1)"
ct_pinned="$(cat "${REPO_ROOT}"/.github/workflows/*.yml | grep -cE 'tool:[[:space:]]*cargo-[a-z0-9-]+@\$\{\{ steps\.pins\.outputs\.')"
assert_rc "cargo-tool-pins-nonvacuous" 0 "$([[ "$ct_pinned" -ge 4 ]] && echo 0 || echo "1 (${ct_pinned} pinned tool: installs)")"
CTROOT="${WORK}/ctroot"; mkdir -p "$CTROOT/.github/workflows" "$CTROOT/infra/devloop"
printf '          tool: cargo-audit\n' > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-unpinned-tool-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
printf '          tool: cargo-audit@0.22.2\n' > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-literal-tool-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
printf '        run: cargo install cargo-fuzz\n' > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-unpinned-install-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
printf '        run: cargo install cargo-fuzz --locked --version =0.13.2\n' > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-literal-install-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
printf 'RUN cargo install cargo-nextest --version "=${V}"\n' > "$CTROOT/infra/devloop/Dockerfile"; : > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-unlocked-image-install-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
mkdir -p "$CTROOT/infra/docker/x"; printf 'RUN cargo install cargo-chef --locked --version "=0.1.78"\n' > "$CTROOT/infra/docker/x/Dockerfile"
assert_rc "cargo-tool-pins-service-image-literal-trips" 0 "$([[ -n "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"
printf 'RUN cargo install cargo-chef --locked --version "=${CARGO_CHEF_VERSION}"\nRUN cargo install sqlx-cli --locked \\\n    --version "=${SQLX_CLI_VERSION}"\n' > "$CTROOT/infra/docker/x/Dockerfile"
printf 'RUN cargo install cargo-nextest --locked --version "=${V}"\n' > "$CTROOT/infra/devloop/Dockerfile"
printf '          tool: cargo-audit@${{ steps.pins.outputs.cargo-audit }}\n' > "$CTROOT/.github/workflows/w.yml"
assert_rc "cargo-tool-pins-clean-root-passes" 0 "$([[ -z "$(cargo_tool_pin_violations "$CTROOT")" ]] && echo 0 || echo 1)"

# --- pnpm pin: the ONE packageManager reader (devloop image + dev-web.sh) ----------------------
PMLIB="${REPO_ROOT}/infra/lib/package-manager.sh"
pmspec() { src_run "$PMLIB" 'pnpm_package_manager_spec "${ARGS[@]}"' "$1" 2>&1; }
pmver()  { src_run "$PMLIB" 'pnpm_version "${ARGS[@]}"' "$1" 2>&1; }
PMS="${WORK}/pm"; mkdir -p "$PMS"
HEX128="$(printf 'a%.0s' {1..128})"
printf '{\n  "name": "x",\n  "packageManager": "pnpm@12.8.1+sha512.%s",\n  "private": true\n}\n' "$HEX128" > "$PMS/hashed.json"
printf '{ "packageManager": "pnpm@12.8.1+sha512.%s", "engines": {} }\n' "$HEX128" > "$PMS/oneline.json"
printf '{ "packageManager": "pnpm@12.8.1" }\n' > "$PMS/nohash.json"
printf '{ "name": "x" }\n' > "$PMS/missing.json"
printf '{ "packageManager": "yarn@4.1.0+sha512.%s" }\n' "$HEX128" > "$PMS/yarn.json"
printf '{ "packageManager": "pnpm@12.8+sha512.%s" }\n' "$HEX128" > "$PMS/malformed.json"
printf '{ "packageManager": "pnpm@12.8.1+sha512.%s",\n  "packageManager": "pnpm@12.8.1+sha512.%s" }\n' "$HEX128" "$HEX128" > "$PMS/dup.json"
out="$(pmspec "$PMS/hashed.json")"; rc=$?
assert_rc     "pm-spec-hashed-rc"            0 "$rc"
emi_expect    "pm-spec-hashed-verbatim"      "pnpm@12.8.1+sha512.${HEX128}" "$out"
out="$(pmver "$PMS/hashed.json")"; rc=$?
assert_rc     "pm-version-hashed-rc"         0 "$rc"
emi_expect    "pm-version-strips-hash"       "12.8.1" "$out"
out="$(pmver "$PMS/oneline.json")";  emi_expect "pm-version-single-line-json" "12.8.1" "$out"
out="$(pmspec "$PMS/nohash.json")"; rc=$?
assert_rc     "pm-missing-hash-fails"        1 "$rc"
assert_status "pm-missing-hash-says-so"      "expected pnpm@X.Y.Z+sha512" "$out"
out="$(pmspec "$PMS/missing.json")"; rc=$?
assert_rc     "pm-missing-field-fails"       1 "$rc"
assert_status "pm-missing-field-says-so"     "found 0" "$out"
out="$(pmspec "$PMS/yarn.json")"; rc=$?
assert_rc     "pm-not-pnpm-fails"            1 "$rc"
out="$(pmspec "$PMS/malformed.json")"; rc=$?
assert_rc     "pm-malformed-version-fails"   1 "$rc"
out="$(pmspec "$PMS/dup.json")"; rc=$?
assert_rc     "pm-duplicate-field-fails"     1 "$rc"
out="$(pmver "$PMS/absent.json")"; rc=$?
assert_rc     "pm-unreadable-fails"          1 "$rc"
out="$(pmver "${REPO_ROOT}/package.json")"; rc=$?
assert_rc     "pm-real-package-json" 0 "$([[ $rc -eq 0 && "$out" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] && echo 0 || echo "1 (${out})")"
# Every consumer takes the pin from that reader — never a hand-typed version or a second parser.
assert_status "devloop-sh-derives-pnpm-spec"     'pnpm_package_manager_spec "${script_dir}/../../package.json"' "$(cat "${REPO_ROOT}/infra/devloop/devloop.sh")"
assert_status "devloop-dockerfile-prepares-spec" 'corepack prepare "${PNPM_PACKAGE_MANAGER}" --activate' "$(cat "${REPO_ROOT}/infra/devloop/Dockerfile")"
assert_absent "devloop-dockerfile-no-pnpm-literal" 'ARG PNPM_VERSION=' "$(cat "${REPO_ROOT}/infra/devloop/Dockerfile")"
assert_status "dev-web-uses-pnpm-reader"         'pnpm_package_manager_spec package.json' "$(cat "${REPO_ROOT}/scripts/dev-web.sh")"
# pnpm/action-setup must carry NO `version:` key (it reads packageManager; it errors only on a
# MISMATCH, so an equal re-added pin would be the duplicate coming back silently). The window
# after `uses:` holds only `with:` / `run_install:`; `node-version-file:` cannot match the anchor.
pnpm_setup_version_keys() { grep -h -A4 'uses: pnpm/action-setup' "$@" | grep -E '^[[:space:]]+version:' || true; }
assert_rc "workflows-no-pnpm-version-input" 0 "$([[ -z "$(pnpm_setup_version_keys "${REPO_ROOT}"/.github/workflows/*.yml)" ]] && echo 0 || echo 1)"
assert_rc "workflows-pnpm-setup-sites-nonvacuous" 0 "$([[ "$(cat "${REPO_ROOT}"/.github/workflows/*.yml | grep -c 'uses: pnpm/action-setup')" -ge 5 ]] && echo 0 || echo 1)"
PMWF="${WORK}/pmwf.yml"
printf "      - uses: pnpm/action-setup@deadbeef # v6.1.0\n        with:\n          version: '12.8.1'\n          run_install: false\n" > "$PMWF"
assert_rc "workflows-pnpm-version-input-trips" 0 "$([[ -n "$(pnpm_setup_version_keys "$PMWF")" ]] && echo 0 || echo 1)"

# --- Builder and runtime on the SAME Debian release (glibc) ----------------------------------
# A binary links its builder's glibc; a builder newer than the runtime fails at exec with
# "GLIBC_2.xx not found" (ADR-0038 devloop 2 Gate 2: `rust:<v>-slim` had floated to trixie
# while the runtime was distroless cc-debian12). Every rust builder must name its release
# explicitly, and every distroless runtime stage must be that release.
declare -A DEBIAN_RELEASE=([bookworm]=12 [trixie]=13)
debian_release_mismatch() {  # prints a reason when Dockerfile $1 drifts; empty when in step
  local df="$1" codename want got
  codename="$(grep -oP '^FROM docker\.io/library/rust:\S*-slim-\K[a-z]+(?= AS )' "$df" | sort -u)"
  if [[ -z "$codename" || "$(grep -c . <<< "$codename")" -ne 1 ]]; then
    grep -q '^FROM docker\.io/library/rust:' "$df" && echo "rust builder does not pin exactly one Debian codename (-slim-<codename>): '${codename}'"
    return 0
  fi
  want="${DEBIAN_RELEASE[$codename]:-}"
  [[ -n "$want" ]] || { echo "unknown Debian codename '${codename}' (extend DEBIAN_RELEASE)"; return 0; }
  for got in $(grep -oP '^FROM gcr\.io/distroless/cc-debian\K[0-9]+' "$df" | sort -u); do
    [[ "$got" == "$want" ]] || echo "builder is ${codename} (debian${want}) but a runtime stage is distroless cc-debian${got}"
  done
}
rel_checked=0
for df in "${REPO_ROOT}"/infra/docker/*/Dockerfile; do
  grep -q '^FROM docker\.io/library/rust:' "$df" || continue
  rel_checked=$((rel_checked + 1))
  why="$(debian_release_mismatch "$df")"
  if [[ -z "$why" ]]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1)); FAILURES+=("[dockerfile-builder-runtime-same-release] ${df#"${REPO_ROOT}"/}: ${why}"); fi
done
assert_rc "dockerfile-builder-runtime-nonvacuous" 0 "$([[ $rel_checked -ge 5 ]] && echo 0 || echo "1 (${rel_checked})")"
# Negative controls: the Gate-2 shape (floating -slim) and a release mismatch both trip.
BADDF="${WORK}/bad.Dockerfile"
printf 'FROM docker.io/library/rust:${RUST_VERSION}-slim AS builder\nFROM gcr.io/distroless/cc-debian12:nonroot AS runtime\n' > "$BADDF"
assert_rc "dockerfile-floating-slim-trips" 0 "$([[ -n "$(debian_release_mismatch "$BADDF")" ]] && echo 0 || echo 1)"
printf 'FROM docker.io/library/rust:${RUST_VERSION}-slim-trixie AS builder\nFROM gcr.io/distroless/cc-debian12:nonroot AS runtime\n' > "$BADDF"
assert_rc "dockerfile-release-mismatch-trips" 0 "$([[ -n "$(debian_release_mismatch "$BADDF")" ]] && echo 0 || echo 1)"

# --- Repo derivation fails loudly (zero repos / a repo with no Dockerfile) --------------------
if [[ -n "$REAL_KUBECTL" ]]; then
  RCP="${WORK}/repocopy"; deploy_tree_copy "$RCP"
  mv "$RCP/infra/docker/gc-service" "$RCP/infra/docker/gc-service.moved"
  out="$(src_run "$RCP/infra/kind/scripts/deploy.sh" 'cache_renders; first_party_repos' 2>&1)"; rc=$?
  assert_rc "repo-without-dockerfile-fails" 1 "$rc"
  assert_status "repo-without-dockerfile-named" "localhost/gc-service has no infra/docker/gc-service/Dockerfile" "$out"
  mv "$RCP/infra/docker/gc-service.moved" "$RCP/infra/docker/gc-service"
  # Zero first-party images anywhere: every localhost/ ref rewritten away.
  grep -rl 'image: localhost/' "$RCP/infra/services" | xargs sed -i 's#image: localhost/#image: example.org/#'
  out="$(src_run "$RCP/infra/kind/scripts/deploy.sh" 'cache_renders; first_party_repos' 2>&1)"; rc=$?
  assert_rc "repos-derived-zero-fails" 1 "$rc"
  assert_status "repos-derived-zero-says-vacuous" "refusing a vacuous converge" "$out"
fi

# --- An empty --iidfile never becomes a guessed tag ------------------------------------------
reset_marks
out="$(STUB_IID="" d4 src_run "$DEPLOY" 'KIND_EXPERIMENTAL_PROVIDER=podman; build_content_tagged_image localhost/gc-service' 2>&1)"; rc=$?
assert_rc "iidfile-empty-fails" 1 "$rc"
assert_status "iidfile-empty-says-so" "wrote no image ID" "$out"
assert_absent "iidfile-empty-never-tags" "tag " "$(cat "${MARK}/podman.calls" 2>/dev/null | grep -v '^build')"

# --- DT_PREBUILT_IMAGES: a bare image ID is taken from the local store, never pulled or built --
LOCAL_IID="sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
PREBUILT="${WORK}/prebuilt-images.txt"
RUN_PREBUILT='KIND_EXPERIMENTAL_PROVIDER=podman; build_content_tagged_image localhost/gc-service && echo "ref=${BUILT_REFS[localhost/gc-service]}"'
printf 'localhost/gc-service %s\n' "$LOCAL_IID" > "$PREBUILT"
reset_marks
out="$(DT_PREBUILT_IMAGES="$PREBUILT" STUB_LOCAL_IMAGES="$LOCAL_IID" d4 src_run "$DEPLOY" "$RUN_PREBUILT" 2>&1)"; rc=$?
assert_rc "prebuilt-local-id-ok" 0 "$rc"
assert_status "prebuilt-local-id-content-tagged" "ref=localhost/gc-service:sha-cccccccccccccccc" "$out"
assert_rc "prebuilt-local-id-never-pulls-or-builds" 0 "$([[ -z "$(grep -sE '^(pull|build)' "${MARK}/podman.calls")" ]] && echo 0 || echo 1)"
reset_marks
out="$(DT_PREBUILT_IMAGES="$PREBUILT" STUB_LOCAL_IMAGES="" d4 src_run "$DEPLOY" "$RUN_PREBUILT" 2>&1)"; rc=$?
assert_rc "prebuilt-local-id-absent-fails" 1 "$rc"
assert_status "prebuilt-local-id-absent-says-so" "is not in the local store" "$out"
assert_rc "prebuilt-local-id-absent-never-pulls-or-builds" 0 "$([[ -z "$(grep -sE '^(pull|build)' "${MARK}/podman.calls")" ]] && echo 0 || echo 1)"
# Anything not pinned to content (a tag, a short ID, a digest without its registry name) is refused.
for bad in "ghcr.io/o/dark-tower-ci/gc-service:git-x" "sha256:cccc" "@${LOCAL_IID}"; do
  printf 'localhost/gc-service %s\n' "$bad" > "$PREBUILT"
  reset_marks
  out="$(DT_PREBUILT_IMAGES="$PREBUILT" STUB_LOCAL_IMAGES="$LOCAL_IID" d4 src_run "$DEPLOY" "$RUN_PREBUILT" 2>&1)"; rc=$?
  assert_rc "prebuilt-unpinned-refused (${bad})" 1 "$rc"
  assert_status "prebuilt-unpinned-says-so (${bad})" "refusing to build or guess" "$out"
done

# --- The devloop container no longer migrates (test.sh is the one owner) ---------------------
entry_code="$(grep -vE '^[[:space:]]*#' "${REPO_ROOT}/infra/devloop/entrypoint.sh")"
assert_absent "entrypoint-has-no-sqlx-migrate" "sqlx migrate" "$entry_code"
assert_absent "entrypoint-has-no-masked-migration" "may already be applied" "$entry_code"

# === (H) the host seal + the e2e run budget (whole-suite invariants) ==========================
# A deploy.sh kubectl call that misses its stub reaches NO kubeconfig: not an ambient
# KUBECONFIG (the devloop container exports a REAL one) and not $HOME/.kube (a decoy here).
assert_rc "kubeconfig-sealed-to-a-missing-file" 0 "$([[ "${KUBECONFIG:-}" == "${WORK}/no-such-kubeconfig" && ! -e "$KUBECONFIG" ]] && echo 0 || echo "1 (KUBECONFIG=${KUBECONFIG:-unset})")"
DECOY_HOME="${WORK}/decoy-home"; mkdir -p "${DECOY_HOME}/.kube"
cat > "${DECOY_HOME}/.kube/config" <<'KCFG'
apiVersion: v1
kind: Config
clusters: [{name: decoy, cluster: {server: "https://127.0.0.1:1"}}]
contexts: [{name: kind-d4cluster, context: {cluster: decoy, user: decoy}}]
current-context: kind-d4cluster
users: [{name: decoy, user: {}}]
KCFG
KCFG_PROBE='${KUBECTL} config view --minify -o jsonpath="{.clusters[0].cluster.server}"'
# Positive control: the SAME probe, unsealed, DOES read a kubeconfig (the decoy) — so kubectl is
# on the sealed PATH, KUBECTL resolves and the probe works; without this, a missing kubectl
# (rc 127, no decoy URL) would read as "sealed". `config view` never contacts the server.
out="$(HOME="$DECOY_HOME" DT_CLUSTER_NAME=d4cluster src_run -u KUBECONFIG "$DEPLOY" "$KCFG_PROBE" 2>&1)"; rc=$?
assert_rc "kubeconfig-probe-positive-control-rc" 0 "$rc"
assert_status "kubeconfig-probe-positive-control-reads-decoy" "https://127.0.0.1:1" "$out"
out="$(HOME="$DECOY_HOME" DT_CLUSTER_NAME=d4cluster src_run "$DEPLOY" "$KCFG_PROBE" 2>&1)"; rc=$?
assert_rc "kubeconfig-sealed-stubless-kubectl-fails-closed" 1 "$([[ "$rc" -ne 0 ]] && echo 1 || echo 0)"
assert_absent "kubeconfig-sealed-decoy-home-not-read" "https://127.0.0.1:1" "$out"

# src_run -t kills the WHOLE process group of a timed-out run: a background child (a stub) must
# not outlive it. A `--foreground` or `setsid` added to the bound would leave it running.
pidf="${WORK}/src-run-t-child.pid"
src_run -t 1 "$LIB_COMMON" 'sleep 30 & echo $! > "${ARGS[0]}"; wait' "$pidf" >/dev/null 2>&1; rc=$?
assert_rc "src-run-t-times-out" 124 "$rc"
child="$(cat "$pidf" 2>/dev/null)"
for _ in $(seq 1 60); do [[ -n "$child" ]] && kill -0 "$child" 2>/dev/null || break; sleep 0.1; done
assert_rc "src-run-t-kills-the-whole-group" 0 "$([[ "$child" =~ ^[0-9]+$ ]] && ! kill -0 "$child" 2>/dev/null && echo 0 || echo "1 (child '${child}' still alive or never started)")"
[[ ! "$child" =~ ^[0-9]+$ ]] || kill "$child" 2>/dev/null

# The e2e run budget (E2E_BUDGET, beside src_run): main runs counted == budget, per script.
for sc in "${!E2E_BUDGET[@]}"; do
  got="$(grep -c . "${E2E_DIR}/${sc}" 2>/dev/null || echo 0)"
  if [[ "$got" == "${E2E_BUDGET[$sc]}" ]]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1))
    FAILURES+=("[e2e-budget-${sc%.sh}] ${got} end-to-end runs of ${sc}'s main, budget ${E2E_BUDGET[$sc]}: e2e is for main's ORCHESTRATION only — call the step directly (dstep / ptrap / psrc). Converted a case? Lower the budget. A NEW orchestration assertion (step order, a stop point, the EXIT trap)? Raise E2E_BUDGET beside src_run, with a comment saying what it orchestrates.")
  fi
done
# A recorded script with NO budget entry is a failure too, not an uncounted run: the tripwire
# covers every script whose main this suite runs, not only the ones listed above.
for rec in "$E2E_DIR"/*; do
  [[ -e "$rec" ]] || continue
  sc="${rec##*/}"
  if [[ -n "${E2E_BUDGET[$sc]+set}" ]]; then PASS=$((PASS + 1)); else
    FAIL=$((FAIL + 1))
    FAILURES+=("[e2e-budget-unbudgeted] ${sc}: $(grep -c . "$rec") end-to-end main run(s), no E2E_BUDGET entry — call the step directly, or add ${sc} to E2E_BUDGET beside src_run with a comment saying what its runs orchestrate.")
  fi
done
# ...and no run escapes the count: every executed `bash` run of a budgeted script goes through
# run_main (a TTY case records itself by hand and is listed here).
# Any spelling: "$DEPLOY", "${DEPLOY}", $DEPLOY, quoted or not.
bypass="$(grep -nE "bash +[\"']?[\$][{]?(DEPLOY|PROV_COPY|PROVISION)([^A-Za-z0-9_]|$)" "${BASH_SOURCE[0]}" | grep -vE 'script -qec' || true)"
assert_rc "e2e-budget-no-unrecorded-bash-run" 0 "$([[ -z "$bypass" ]] && echo 0 || echo "1 (${bypass//$'\n'/; })")"

# === (G) a remedy names the command its caller can run ========================================
# provision.sh/deploy.sh always run on the host; who reads the message differs. The devloop
# helper sets DT_CALLER=devloop-helper (its reader is in a container: `dev-cluster ...`);
# anyone else is on the host (teardown.sh / setup.sh).
LIBC="${REPO_ROOT}/infra/kind/scripts/lib/common.sh"
RUN_REM='sp="$1"; set --; source "$sp" >/dev/null 2>&1; remedy CONTAINER-CMD HOST-CMD'
assert_status "remedy-helper-gets-container" "CONTAINER-CMD" "$(DT_CALLER=devloop-helper bash -c "$RUN_REM" _ "$LIBC")"
assert_status "remedy-setup-gets-host" "HOST-CMD" "$(DT_CALLER=setup.sh bash -c "$RUN_REM" _ "$LIBC")"
assert_status "remedy-person-gets-host" "HOST-CMD" "$(env -u DT_CALLER bash -c "$RUN_REM" _ "$LIBC")"
assert_absent "remedy-person-not-container" "CONTAINER-CMD" "$(env -u DT_CALLER bash -c "$RUN_REM" _ "$LIBC")"
# The helper's value and the scripts' value are one string in two languages: they must match.
rust_val="$(sed -n 's/^const DT_CALLER_DEVLOOP_HELPER: &str = "\([^"]*\)";$/\1/p' "${REPO_ROOT}/crates/devloop-helper/src/commands.rs")"
sh_val="$(sed -n 's/^DT_CALLER_DEVLOOP_HELPER="\([^"]*\)"$/\1/p' "$LIBC")"
assert_rc "dt-caller-value-in-sync" 0 "$([[ -n "$rust_val" && "$rust_val" == "$sh_val" ]] && echo 0 || echo "1 (rust='${rust_val}' sh='${sh_val}')")"

report_results "scripts/setup.test.sh"
