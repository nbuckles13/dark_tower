#!/usr/bin/env bash
# alert-rule-tests.test.sh — self-test for scripts/alert-rule-tests.sh (Layer 3).
#
# On the real tree the step passes, which exercises none of the branches that give it
# its value: refusing to run without promtool, refusing a promtool that is not the
# version the cluster deploys, failing on an empty test directory, and failing when an
# alert listed as needing a fire test has no firing case. This drives each of them
# against throwaway roots (the step's own `--root` flag) with a PATH-stubbed promtool
# that records whether `test rules` was reached.
#
# Two cases use the REAL tree instead:
#   - the committed test files satisfy the required-fire-tests check (stub promtool at
#     the manifest's version, so this holds without promtool installed);
#   - with the real promtool, a COPY of the tree whose MHVideoEdgeStuckPending comparison
#     is inverted must fail the step. That is the positive control for the whole chain:
#     the tests are sensitive to the rule and promtool's exit code reaches the STATUS
#     line. It needs promtool, and its absence is a FAILURE here, not a skip — the same
#     precondition the step itself enforces.
#
# Hermetic: mktemp roots, no cluster, no network, no cargo; nothing in the real tree is
# written.
set -euo pipefail
IFS=$'\n\t'

__here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${__here}/.." && pwd -P)"
# shellcheck source=lang/_test_helpers.sh
source "${__here}/lang/_test_helpers.sh"
# shellcheck source=../infra/lib/prometheus-version.sh
source "${REPO_ROOT}/infra/lib/prometheus-version.sh"
set +e

STEP="${REPO_ROOT}/scripts/alert-rule-tests.sh"
MANIFEST_REL="infra/kubernetes/observability/prometheus-config.yaml"
RULES_REL="infra/docker/prometheus/rules"
REAL_PROMTOOL="$(command -v promtool || true)"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/alert-rule-tests-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# A promtool stub: `--version` answers STUB_PROMTOOL_VERSION; anything else is logged
# (one line per invocation) and exits STUB_PROMTOOL_RC.
STUB="${WORK}/stub"; NOTOOL="${WORK}/notool"
mkdir -p "$STUB" "$NOTOOL"
cat >"${STUB}/promtool" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = "--version" ]; then
  echo "promtool, version ${STUB_PROMTOOL_VERSION} (branch: HEAD, revision: stub)"
  exit 0
fi
printf '%s\n' "$*" >>"$STUB_LOG"
exit "${STUB_PROMTOOL_RC:-0}"
EOF
chmod +x "${STUB}/promtool"

# new_root — a minimal tree the step accepts: a 9.8.7 manifest, one rules file with
# AlertA and AlertB, one test file with a firing case for each, both names required.
new_root() {
  local r
  r="$(mktemp -d "${WORK}/root.XXXXXX")"
  mkdir -p "${r}/infra/kubernetes/observability" "${r}/${RULES_REL}/tests"
  printf '          image: prom/prometheus:v9.8.7\n          image: prom/node-exporter:v1.7.0\n' >"${r}/${MANIFEST_REL}"
  cat >"${r}/${RULES_REL}/x-alerts.yaml" <<'EOF'
groups:
  - name: x
    rules:
      - alert: AlertA
        expr: a > 0
      - alert: AlertB
        expr: b > 0
EOF
  cat >"${r}/${RULES_REL}/tests/x-alerts.test.yaml" <<'EOF'
tests:
  - name: a
    alert_rule_test:
      - eval_time: 1m
        alertname: AlertA
      - eval_time: 2m
        alertname: AlertA
        exp_alerts:
          # a firing case
          - exp_labels:
              severity: warning
      - eval_time: 3m
        alertname: AlertB
        exp_alerts:
          - exp_labels:
              severity: warning
EOF
  printf '# comment\nAlertA\nAlertB  # trailing comment\n' >"${r}/${RULES_REL}/tests/required-fire-tests.txt"
  printf '%s' "$r"
}

# run_step <root> [VAR=value...] — the step under the stub promtool; sets OUT, RC, LOG.
run_step() {
  local root="$1"; shift
  LOG="$(mktemp "${WORK}/log.XXXXXX")"
  OUT="$(env "PATH=${STUB}:/usr/bin:/bin" STUB_PROMTOOL_VERSION=9.8.7 "STUB_LOG=${LOG}" "$@" "$STEP" --root "$root" 2>&1)"
  RC=$?
}
ran() { [[ -s "$LOG" ]] && echo 1 || echo 0; }

# --- happy path: every file handed to ONE promtool run, no failure line -------------
r="$(new_root)"
cp "${r}/${RULES_REL}/tests/x-alerts.test.yaml" "${r}/${RULES_REL}/tests/y-alerts.test.yaml"
run_step "$r"
assert_rc "ok-rc" 0 "$RC"
assert_absent "ok-no-status-line" "STATUS=" "$OUT"
assert_rc "ok-one-promtool-run" 1 "$(wc -l <"$LOG" | tr -d ' ')"
assert_status "ok-runs-test-rules" "test rules " "$(cat "$LOG")"
assert_status "ok-passes-first-file" "tests/x-alerts.test.yaml" "$(cat "$LOG")"
assert_status "ok-passes-second-file" "tests/y-alerts.test.yaml" "$(cat "$LOG")"

# --- promtool absent: loud precondition, never a skip --------------------------------
r="$(new_root)"
LOG="$(mktemp "${WORK}/log.XXXXXX")"
OUT="$(env "PATH=${NOTOOL}:/usr/bin:/bin" "STUB_LOG=${LOG}" "$STEP" --root "$r" 2>&1)"; RC=$?
if PATH="${NOTOOL}:/usr/bin:/bin" command -v promtool >/dev/null 2>&1; then
  # A promtool in /usr/bin or /bin would make this case test nothing.
  FAIL=$((FAIL + 1)); FAILURES+=("[missing-fixture] a promtool is installed under /usr/bin or /bin; the absent-tool case cannot run")
else
  assert_rc "missing-rc" 2 "$RC"
  assert_status "missing-status" "STATUS=PRECONDITION_FAILURE REASON=promtool-missing" "$OUT"
  assert_status "missing-anchored-line" "PRECONDITION_FAILURE: promtool is not on PATH" "$OUT"
  assert_status "missing-names-pinned-version" "Prometheus 9.8.7" "$OUT"
  assert_status "missing-names-remedy" "infra/devloop/devloop.sh --rebuild" "$OUT"
fi

# --- promtool at another version: refused before any test runs -----------------------
r="$(new_root)"
run_step "$r" STUB_PROMTOOL_VERSION=9.8.6
assert_rc "mismatch-rc" 2 "$RC"
assert_status "mismatch-status" "STATUS=PRECONDITION_FAILURE REASON=promtool-version-mismatch" "$OUT"
assert_status "mismatch-names-both" "is '9.8.6' but ${MANIFEST_REL} deploys Prometheus 9.8.7" "$OUT"
assert_rc "mismatch-no-tests-ran" 0 "$(ran)"

# --- the pin itself: unreadable, floating, ambiguous ---------------------------------
r="$(new_root)"; rm "${r}/${MANIFEST_REL}"
run_step "$r"
assert_rc "pin-missing-rc" 2 "$RC"
assert_status "pin-missing-status" "STATUS=PRECONDITION_FAILURE REASON=prometheus-pin-unreadable" "$OUT"
r="$(new_root)"; printf '          image: prom/prometheus:latest\n' >"${r}/${MANIFEST_REL}"
run_step "$r"
assert_status "pin-floating-status" "REASON=prometheus-pin-unreadable" "$OUT"
r="$(new_root)"; printf '  image: prom/prometheus:v9.8.7\n  image: prom/prometheus:v9.8.6\n' >"${r}/${MANIFEST_REL}"
run_step "$r"
assert_status "pin-ambiguous-status" "REASON=prometheus-pin-unreadable" "$OUT"
assert_status "pin-ambiguous-names-both" "9.8.6 9.8.7" "$OUT"
assert_rc "pin-no-tests-ran" 0 "$(ran)"

# --- no test files: a vacuous run is a failure ----------------------------------------
r="$(new_root)"; rm "${r}/${RULES_REL}/tests/x-alerts.test.yaml"
run_step "$r"
assert_rc "none-found-rc" 1 "$RC"
assert_status "none-found-status" "STATUS=FAIL REASON=alert-rule-tests-none-found" "$OUT"

# --- the required list: missing, empty, naming an alert no rule defines ---------------
r="$(new_root)"; rm "${r}/${RULES_REL}/tests/required-fire-tests.txt"
run_step "$r"
assert_status "required-missing-status" "STATUS=FAIL REASON=required-fire-tests-unreadable" "$OUT"
r="$(new_root)"; printf '# only a comment\n\n' >"${r}/${RULES_REL}/tests/required-fire-tests.txt"
run_step "$r"
assert_status "required-empty-status" "STATUS=FAIL REASON=required-fire-tests-unreadable" "$OUT"
r="$(new_root)"; printf 'AlertA\nAlertGone\n' >"${r}/${RULES_REL}/tests/required-fire-tests.txt"
run_step "$r"
assert_rc "unknown-rc" 1 "$RC"
assert_status "unknown-status" "STATUS=FAIL REASON=fire-test-unknown-alert" "$OUT"
assert_status "unknown-names-it" "defines: AlertGone." "$OUT"
assert_rc "unknown-no-tests-ran" 0 "$(ran)"

# --- a listed alert with no FIRING case ------------------------------------------------
# AlertB keeps test entries, but none expects it to fire: one has no exp_alerts, one an
# explicit empty list. AlertA's firing case must not count for AlertB.
r="$(new_root)"
cat >"${r}/${RULES_REL}/tests/x-alerts.test.yaml" <<'EOF'
tests:
  - name: a
    alert_rule_test:
      - eval_time: 2m
        alertname: AlertA
        exp_alerts:
          - exp_labels:
              severity: warning
      - eval_time: 3m
        alertname: AlertB
      - eval_time: 4m
        alertname: AlertB
        exp_alerts: []
      - eval_time: 5m
        alertname: AlertB
        exp_alerts:
    input_series:
      - series: 'b'
        values: '1'
EOF
run_step "$r"
assert_rc "fire-missing-rc" 1 "$RC"
assert_status "fire-missing-status" "STATUS=FAIL REASON=fire-test-missing" "$OUT"
assert_status "fire-missing-names-only-b" "for: AlertB. Each" "$OUT"
assert_rc "fire-missing-no-tests-ran" 0 "$(ran)"

# --- promtool reports a failing test ----------------------------------------------------
r="$(new_root)"
run_step "$r" STUB_PROMTOOL_RC=1
assert_rc "test-failed-rc" 1 "$RC"
assert_status "test-failed-status" "STATUS=FAIL REASON=alert-rule-test-failed" "$OUT"
assert_rc "test-failed-promtool-ran" 1 "$(ran)"

# --- a bad argument is not a pass --------------------------------------------------------
OUT="$("$STEP" --bogus 2>&1)"; RC=$?
assert_rc "bad-arg-rc" 2 "$RC"

# --- the REAL tree satisfies the required-fire-tests check ------------------------------
# Stub promtool at the manifest's version: holds with no promtool installed.
real_v="$(prometheus_image_version "${REPO_ROOT}/${MANIFEST_REL}")"
assert_rc "real-pin-readable" 0 "$?"
run_step "$REPO_ROOT" "STUB_PROMTOOL_VERSION=${real_v}"
assert_rc "real-tree-required-check-rc" 0 "$RC"
assert_rc "real-tree-promtool-reached" 1 "$(ran)"
real_required="$(grep -cvE '^[[:space:]]*(#|$)' "${REPO_ROOT}/${RULES_REL}/tests/required-fire-tests.txt")"
assert_status "real-tree-reports-required-count" "${real_required} alert(s) required to fire" "$OUT"

# --- positive control, REAL promtool: an inverted comparison fails the step -------------
if [[ -z "$REAL_PROMTOOL" ]]; then
  FAIL=$((FAIL + 1)); FAILURES+=("[mutation-control] promtool is not on PATH — the control did not run (host: infra/devloop/devloop.sh --rebuild)")
else
  m="${WORK}/mutant"
  mkdir -p "${m}/infra/kubernetes/observability" "${m}/${RULES_REL}"
  cp "${REPO_ROOT}/${MANIFEST_REL}" "${m}/${MANIFEST_REL}"
  cp -r "${REPO_ROOT}/${RULES_REL}/tests" "${m}/${RULES_REL}/tests"
  cp "${REPO_ROOT}/${RULES_REL}"/*.yaml "${m}/${RULES_REL}/"
  OUT="$(env "PATH=$(dirname "$REAL_PROMTOOL"):/usr/bin:/bin" "$STEP" --root "$m" 2>&1)"; RC=$?
  assert_rc "control-unmutated-copy-passes" 0 "$RC"
  sed -i 's/max(mh_media_edge_pending_oldest_seconds) > 10/max(mh_media_edge_pending_oldest_seconds) < 10/' "${m}/${RULES_REL}/mh-alerts.yaml"
  assert_rc "control-mutation-applied" 1 "$(cmp -s "${m}/${RULES_REL}/mh-alerts.yaml" "${REPO_ROOT}/${RULES_REL}/mh-alerts.yaml"; echo $?)"
  OUT="$(env "PATH=$(dirname "$REAL_PROMTOOL"):/usr/bin:/bin" "$STEP" --root "$m" 2>&1)"; RC=$?
  assert_rc "control-mutant-rc" 1 "$RC"
  assert_status "control-mutant-status" "STATUS=FAIL REASON=alert-rule-test-failed" "$OUT"
  assert_status "control-mutant-names-alert" "alertname: MHVideoEdgeStuckPending" "$OUT"
fi

report_results "scripts/alert-rule-tests.test.sh"
