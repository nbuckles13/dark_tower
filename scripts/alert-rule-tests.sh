#!/usr/bin/env bash
# alert-rule-tests.sh — run the Prometheus alert-rule unit tests (Layer 3).
#
# Runs `promtool test rules` over every `*.test.yaml` under
# infra/docker/prometheus/rules/tests/. Each test feeds input series to the committed
# rules and asserts which alerts fire and when — the one property neither
# `dt-guard alert-rules-policy` (well-formed) nor env-test 33 (loaded, selectors resolve)
# can show. Static: no cluster, no network, no cargo.
#
# Usage: scripts/alert-rule-tests.sh [--root <repo-root>]
#   --root   run against another tree (the self-test's fixtures). A plain flag, not a
#            sentinel-gated seam: it can only point the step at a different set of files.
#
# What fails it, most specific first (one STATUS line; run_and_emit in layer3.sh adds
# `alert-rule-tests-failed` after it, and the first reason is the one the layer reports):
#
#   PRECONDITION_FAILURE (exit 2 — the tool, not the diff):
#     prometheus-pin-unreadable   the Kind Deployment's image tag could not be read
#     promtool-missing            no `promtool` on PATH
#     promtool-version-mismatch   promtool is not the Prometheus version the cluster runs
#   FAIL (exit 1 — the tree):
#     alert-rule-tests-none-found       no *.test.yaml (the step would otherwise pass on nothing)
#     required-fire-tests-unreadable    the required list is missing or empty
#     fire-test-unknown-alert           the list names an alert no rules file defines
#     fire-test-missing                 a listed alert has no firing case in any test file
#     alert-rule-test-failed            promtool reported a failing test (its diff is above)
#
# promtool is NEVER skipped when absent: a rule test that did not run is not a pass. It
# is baked into the devloop image and installed in CI by infra/devloop/promtool-install.sh,
# at the version infra/lib/prometheus-version.sh reads from the manifest.
#
# Triage: docs/runbooks/devloop-validation.md §6.3.
set -euo pipefail

__here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${__here}/.." && pwd -P)"
if [[ "${1:-}" == "--root" ]]; then
    [[ -n "${2:-}" && -d "$2" ]] || { echo "usage: alert-rule-tests.sh [--root <repo-root>]" >&2; exit 2; }
    ROOT="$(cd "$2" && pwd -P)"
elif [[ $# -gt 0 ]]; then
    echo "usage: alert-rule-tests.sh [--root <repo-root>]" >&2
    exit 2
fi

# The reader always comes from THIS checkout; only the files it reads follow --root.
# shellcheck source=../infra/lib/prometheus-version.sh
source "${__here}/../infra/lib/prometheus-version.sh"

MANIFEST_REL="infra/kubernetes/observability/prometheus-config.yaml"
RULES_REL="infra/docker/prometheus/rules"
TESTS_REL="${RULES_REL}/tests"
REQUIRED_REL="${TESTS_REL}/required-fire-tests.txt"
REBUILD_CMD="infra/devloop/devloop.sh --rebuild, then --recreate <slug> for a live container"

precondition() {  # <reason> <message...>
    local reason="$1"; shift
    echo "PRECONDITION_FAILURE: $*" >&2
    echo "STATUS=PRECONDITION_FAILURE REASON=${reason}"
    exit 2
}
fail() {  # <reason> <message...>
    local reason="$1"; shift
    echo "ERROR: $*" >&2
    echo "STATUS=FAIL REASON=${reason}"
    exit 1
}

# --- the tool: present, and the version the cluster runs ---------------------------
want="$(prometheus_image_version "${ROOT}/${MANIFEST_REL}")" \
    || precondition prometheus-pin-unreadable "cannot derive the Prometheus version from ${MANIFEST_REL} (see the reader's error above)."

command -v promtool >/dev/null 2>&1 \
    || precondition promtool-missing "promtool is not on PATH, so no alert-rule test ran. It ships in the devloop image at Prometheus ${want} — on the host run: ${REBUILD_CMD}. In CI it is installed by the 'Install promtool' step (infra/devloop/promtool-install.sh)."

version_out="$(promtool --version 2>&1 || true)"
got="$(sed -n -E '1s/^promtool, version ([0-9]+\.[0-9]+\.[0-9]+) .*/\1/p' <<< "${version_out}")"
[[ "${got}" == "${want}" ]] \
    || precondition promtool-version-mismatch "promtool on PATH is '${got:-unrecognised}' but ${MANIFEST_REL} deploys Prometheus ${want}; the rule tests must run on the release that evaluates the rules. On the host run: ${REBUILD_CMD}."

# --- the tests exist ---------------------------------------------------------------
tests=()
while IFS= read -r f; do tests+=("$f"); done < <(find "${ROOT}/${TESTS_REL}" -maxdepth 1 -type f -name '*.test.yaml' 2>/dev/null | LC_ALL=C sort)
[[ ${#tests[@]} -gt 0 ]] \
    || fail alert-rule-tests-none-found "no *.test.yaml under ${TESTS_REL}; the step has nothing to run."

# --- every alert listed as needing a fire test has a firing case -------------------
# The list is the alerts whose only proof of firing is these tests. "Has a firing case"
# means: some alert_rule_test entry names the alert and carries a non-empty exp_alerts.
# promtool then enforces that expectation, so a listed alert has at least one passing
# assertion that it FIRES. Entries are read in the key order eval_time, alertname,
# exp_alerts (the order the test files' header asks for); another order reads as "no
# firing case" and fails here, loudly, rather than passing unchecked.
required=()
if [[ -r "${ROOT}/${REQUIRED_REL}" ]]; then
    while IFS= read -r line; do
        line="${line%%#*}"; line="${line//[[:space:]]/}"
        [[ -n "$line" ]] && required+=("$line")
    done < "${ROOT}/${REQUIRED_REL}"
fi
[[ ${#required[@]} -gt 0 ]] \
    || fail required-fire-tests-unreadable "${REQUIRED_REL} is missing or lists no alert."

fired="$(awk '
    /^[[:space:]]*#/ { next }
    /^[[:space:]]*-[[:space:]]*eval_time:/ { cur = ""; open = "" ; next }
    /^[[:space:]]*alertname:[[:space:]]*[^[:space:]]+[[:space:]]*$/ { cur = $2; open = ""; next }
    /^[[:space:]]*exp_alerts:[[:space:]]*$/ { open = cur; next }
    open != "" && /^[[:space:]]*$/ { next }
    open != "" { if ($0 ~ /^[[:space:]]*-[[:space:]]/) print open; open = "" }
' "${tests[@]}" | LC_ALL=C sort -u)"

unknown=() missing=()
for alert in "${required[@]}"; do
    if ! grep -qsE "^[[:space:]]*-[[:space:]]*alert:[[:space:]]*${alert}[[:space:]]*\$" "${ROOT}/${RULES_REL}"/*.yaml; then
        unknown+=("$alert")
    elif ! grep -qxF "$alert" <<< "${fired}"; then
        missing+=("$alert")
    fi
done
[[ ${#unknown[@]} -eq 0 ]] \
    || fail fire-test-unknown-alert "${REQUIRED_REL} names alert(s) no file under ${RULES_REL} defines: ${unknown[*]}. A renamed or deleted rule: update the list and its tests together."
[[ ${#missing[@]} -eq 0 ]] \
    || fail fire-test-missing "no firing case (an alert_rule_test entry with a non-empty exp_alerts) for: ${missing[*]}. Each alert in ${REQUIRED_REL} must be shown to fire by a test under ${TESTS_REL}."

# --- run them ----------------------------------------------------------------------
# One invocation over every file: promtool runs them all and exits non-zero if any failed.
echo "alert-rule-tests: promtool ${got}, ${#tests[@]} test file(s), ${#required[@]} alert(s) required to fire"
promtool test rules "${tests[@]}" \
    || fail alert-rule-test-failed "promtool reported a failing rule test (expected vs got is above). A rule edit that changes when an alert fires needs its test changed in the same diff, deliberately."
