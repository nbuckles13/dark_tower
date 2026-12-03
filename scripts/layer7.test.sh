#!/usr/bin/env bash
# layer7.test.sh — self-test for scripts/layer7.sh (task #56).
#
# Layer 7 runs the env-test suite against a live Kind cluster, so its happy path needs a
# cluster — but its LANE LOGIC (the four terminal STATUS lines + exit codes) is pure
# control flow we can pin hermetically with a fake `dev-cluster` on PATH + a minted unix
# socket, WITHOUT a cluster. This drives every branch a healthy Gate-2 run won't reach:
#   - env gate, absent socket + CI (GITHUB_ACTIONS)    → SKIPPED-NO-CLUSTER, exit 0 (the ONLY skip)
#   - env gate, absent socket + LOCAL                  → PRECONDITION_FAILURE, exit 2 (regression-closer)
#   - env gate, dead socket (present, unconnectable)   → PRECONDITION_FAILURE helper-unreachable, exit 2
#   - Phase-1 precondition failure (provision/deploy fails) → PRECONDITION_FAILURE, exit 2 (operator)
#   - Phase-1f Prometheus HARD not-ready              → PRECONDITION_FAILURE observability-prometheus-not-ready, exit 2
#   - Phase-1f Loki SOFT not-ready                    → loud WARN + PROCEED → OK, exit 0 (never blocks)
#   - Phase-2 green                                   → OK, exit 0
#   - Phase-2 non-zero                                → FAIL, exit 1 (implementer)
#   - Phase-2 non-zero whose output CONTAINS infra words → STILL FAIL (the retired-grep proof)
#   - Browser E2E (task #19; always-run since 2026-08-20 — the diff-trigger was retired):
#     both-green → OK with BOTH -passed REASONs (the browser suite ran with NO trigger, the
#     always-run proof); browser suite non-zero → FAIL browser-e2e-failed (exit 1);
#     fingerprints missing / Chromium missing → the two Phase-1g PRECONDITION_FAILURE tokens
#     (exit 2, BEFORE any suite runs, now unconditional); env-tests red → browser suite NOT
#     run that attempt (greppable `browser-e2e-not-run:` stderr note, NO browser STATUS line).
#   - PARSE-PATH INTEGRITY: the operator lane's emitted STATUS survives the SHARED parse/
#     aggregate helpers layer-all.sh will later run on it (parse_status_line /
#     aggregate_worst_status / status_to_exit_code) → PRECONDITION_FAILURE, not UNKNOWN/FAIL.
#     This is the layer7-DIRECT seam check; it does NOT run layer-all.sh. The true
#     orchestrator-integrity test (final_exit aggregation / exit-2-not-collapsed) is
#     scripts/layer-all.test.sh (Test B, @test-owned).
#
# Wired into scripts/layer3.sh (there is no *.test.sh auto-runner), so it runs every
# devloop + CI. Consumes scripts/lang/_test_helpers.sh (assert_status/assert_exit/
# report_results) + sources _common.sh for the parse-path seam assertions.
set -euo pipefail
IFS=$'\n\t'

__here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${__here}/.." && pwd)"
# shellcheck source=lang/_test_helpers.sh
source "${__here}/lang/_test_helpers.sh"
# shellcheck source=lang/_common.sh
source "${__here}/lang/_common.sh"  # parse_status_line, aggregate_worst_status, status_to_exit_code

# The check deliberately exits non-zero on the FAIL/PRECONDITION lanes; capture those
# rc/output, so set -e must NOT abort the harness. report_results sets the final code.
set +e

LAYER7="${REPO_ROOT}/scripts/layer7.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# --- Fixtures -----------------------------------------------------------------

# Fake dev-cluster: behavior controlled by FAKE_* env. `status` prints the health lines
# the real client emits on stderr; write verbs honor injected exit codes.
FAKE_DC="${WORK}/dev-cluster"
cat > "$FAKE_DC" <<'EOF'
#!/usr/bin/env bash
# Marker dir (recreate/restore counters + the post-fix health-flip). Set by
# run_layer7 to $MARKERS so reset_case's `rm -rf $MARKERS` clears it per case.
M="${FAKE_DC_MARKERS:-/tmp}"
case "$1" in
  status)
    # An optional sleep lets a case drive a REAL timeout(124) at the self-heal's
    # `timeout`-wrapped status probe (distinct from FAKE_STATUS_RC's plain rc≠0).
    if [[ "${FAKE_STATUS_SLEEP:-0}" != "0" ]]; then sleep "${FAKE_STATUS_SLEEP}"; fi
    # FAKE_STATUS_RC != 0 simulates a DEAD helper (connection refused on a stale socket):
    # the real client prints an error to stderr and exits non-zero WITHOUT health lines.
    if [[ "${FAKE_STATUS_RC:-0}" != "0" ]]; then
      echo "ERROR: Cannot connect to helper socket (simulated dead helper)" >&2
      exit "${FAKE_STATUS_RC}"
    fi
    # After a successful fix (recreate/restore touched the flip marker), the
    # cluster is healthy on re-verify — this is what makes RESULT=recovered
    # reachable while the INITIAL status (below) is unhealthy enough to trip the
    # self-heal in the first place.
    #
    # FAKE_PODS_FLIP_AFTER models the A7 "initially-not-ready → then-green" race
    # the kubeconfig-stale arm requires: __cluster_ready (which checks pods
    # healthy) must FAIL so the self-heal runs, but the self-heal's own probe
    # must then see pods HEALTHY + apiserver reachable. A per-call counter flips
    # to healthy once the count EXCEEDS the threshold, so an earlier
    # __wait_cluster_ready poll sees not-ready while the later self-heal
    # classification poll sees ready.
    n=0
    if [[ "${FAKE_PODS_FLIP_AFTER:-0}" != "0" ]]; then
      n=$(( $(cat "$M/status.count" 2>/dev/null || echo 0) + 1 ))
      echo "$n" > "$M/status.count"
    fi
    if [[ -f "$M/healthy" || ( "${FAKE_PODS_FLIP_AFTER:-0}" != "0" && "$n" -gt "${FAKE_PODS_FLIP_AFTER}" ) ]]; then
      echo "  Cluster exists:     true" >&2
      echo "  Pods healthy:       true" >&2
      echo "  Cluster write in progress:  false" >&2
      echo "  Apiserver reachable: ${FAKE_APISERVER_REACHABLE:-reachable}" >&2
      exit 0
    fi
    echo "  Cluster exists:     ${FAKE_CLUSTER_EXISTS:-true}" >&2
    echo "  Pods healthy:       ${FAKE_PODS_HEALTHY:-true}" >&2
    echo "  Cluster write in progress:  ${FAKE_WRITE_IN_PROGRESS:-false}" >&2
    # 4th COUPLED line (self-heal input). Tail-anchored value; three-valued.
    echo "  Apiserver reachable: ${FAKE_APISERVER_REACHABLE:-reachable}" >&2
    exit 0 ;;
  # ADR-0038: Phase 1 is exactly `provision` then `deploy` — each call is logged in order
  # (dc.calls) so a case can assert the sequence. *_OUT is printed first (the relayed
  # helper output: an invalid_command from an old helper, a DEPLOY_FAILED line, ...).
  provision)
    echo "provision" >> "$M/dc.calls"
    [[ -z "${FAKE_DC_PROVISION_OUT:-}" ]] || printf '%b\n' "${FAKE_DC_PROVISION_OUT}" >&2
    exit "${FAKE_DC_PROVISION_RC:-0}" ;;
  deploy)
    echo "deploy" >> "$M/dc.calls"
    [[ -z "${FAKE_DC_DEPLOY_OUT:-}" ]] || printf '%b\n' "${FAKE_DC_DEPLOY_OUT}" >&2
    exit "${FAKE_DC_DEPLOY_RC:-0}" ;;
  recreate)
    # Append-counter (one line per invocation) so a case can assert EXACTLY one
    # recreate — the once-per-helper-lifetime bound proof at the shell level.
    echo "recreate" >> "$M/recreate.count"
    outcome="${FAKE_RECREATE_OUTCOME:-recreated}"
    # Only a `recreated` outcome flips the cluster healthy for the re-verify —
    # unless FAKE_RECREATE_NO_FLIP=1 (helper claimed recreated but the cluster is
    # still sick on re-verify ⇒ RESULT=failed DETAIL=recreate-failed).
    [[ "$outcome" == "recreated" && "${FAKE_RECREATE_NO_FLIP:-0}" != "1" ]] && touch "$M/healthy"
    # Evidence leaf mirrors the real helper: a bundle is captured only when a
    # destroy is actually attempted (recreated / recreate-failed); refused and
    # already-attempted carry `none` (no bundle).
    case "$outcome" in
      recreate-refused-cluster-alive|recreate-refused-inconclusive|recreate-already-attempted-this-helper-lifetime) ev="none" ;;
      *) ev="${FAKE_RECREATE_EVIDENCE:-self-heal-evidence-20260922T00-00-00Z}" ;;
    esac
    # The helper's structured transport line (client renders it from data.self_heal).
    echo "SELF_HEAL HELPER_OUTCOME=${outcome} ATTEMPT=${FAKE_RECREATE_ATTEMPT:-1/1} EVIDENCE_LEAF=${ev}" >&2
    exit "${FAKE_RECREATE_RC:-0}" ;;
  restore-kubeconfig)
    echo "restore" >> "$M/restore.count"
    outcome="${FAKE_RESTORE_OUTCOME:-restored}"
    [[ "$outcome" == "restored" ]] && touch "$M/healthy"
    echo "SELF_HEAL HELPER_OUTCOME=${outcome} ATTEMPT=${FAKE_RESTORE_ATTEMPT:-0/1} EVIDENCE_LEAF=none" >&2
    exit "${FAKE_RESTORE_RC:-0}" ;;
  # LOUD on any unrecognized verb — NOT `exit 0`. A permissive catch-all here is a
  # vacuous-pass generator, and it was a real one: with `*) exit 0`, a MISSPELLED or
  # SILENTLY DROPPED dev-cluster verb in layer7.sh still produced a green suite, because
  # the fake succeeded at whatever it was asked. Every case asserting STATUS=OK would keep
  # passing while the cluster call it depends on had stopped happening. Naming the verb on
  # stderr means the diagnostic points at the drift instead of at the assertion that
  # noticed it. (Lead-confirmed in-scope hazard, story R-7 / task #3.)
  *)
    echo "FAKE dev-cluster: unrecognized verb '$1' — layer7.sh called a verb this fixture does not model. Add a case here (or fix the caller); do NOT restore a permissive catch-all." >&2
    exit 97 ;;
esac
EOF
chmod +x "$FAKE_DC"

# ports.json fixture (all five container_urls, incl. optional Loki, plus the cluster_name
# Phase-1h reads to address the provisioning target).
PORTS="${WORK}/ports.json"
cat > "$PORTS" <<'EOF'
{"cluster_name":"devloop-fixture","container_urls":{"ac":"http://ac:8082","gc":"http://gc:8080","prometheus":"http://prom:9090","grafana":"http://graf:3000","loki":"http://loki:3100"}}
EOF

# Fake kubectl (injected via DEVLOOP_KUBECTL) for the Phase-1g media-codec-profile resolution
# and the Phase-1h bootstrap admin Secret read.
# The fixture bootstrap admin credential the fake Secret holds (FAKE_ADMIN_SECRET=present).
# Substituted into the fake below (its heredoc is quoted), so there is one copy of each.
FIXTURE_ADMIN_ID="ac-bootstrap-admin"
FIXTURE_ADMIN_SECRET="fixture-admin-secret-0123456789abcdef0123"
FAKE_KUBECTL="${WORK}/fake-kubectl"
cat > "$FAKE_KUBECTL" <<'EOF'
#!/usr/bin/env bash
args="$*"
case "$args" in
  # Story 3 R-28: the deployed media-codec-profile resolution (Phase 1g). The mc-service pods
  # reference FAKE_PROFILE_GENERATIONS generations (default 1; `bare` = the unhashed name). A
  # TERMINATING pod referencing an OLD generation is always listed too: it must be skipped.
  *" get pods -l app=mc-service "*)
    [[ "${FAKE_PROFILE_PODS_RC:-0}" == "0" ]] || { echo 'error: You must be logged in to the server (Unauthorized)' >&2; exit 1; }
    [[ "${FAKE_PROFILE_PODS_GARBAGE:-0}" == "0" ]] || { echo 'this is not JSON'; exit 0; }
    old='{"metadata":{"name":"mc-0-old","deletionTimestamp":"2026-10-21T00:00:00Z"},"spec":{"containers":[{"env":[{"valueFrom":{"configMapKeyRef":{"name":"media-codec-profile-z0y9x8w7v6"}}}]}]}}'
    live() { printf '{"metadata":{"name":"mc-%s"},"spec":{"containers":[{"env":[{"name":"X","value":"y"},{"valueFrom":{"configMapKeyRef":{"name":"%s"}}}],"envFrom":[{"configMapRef":{"name":"mc-service-config-abc"}}]}]}}' "$1" "$2"; }
    case "${FAKE_PROFILE_GENERATIONS:-1}" in
      0)    items="${old},$(live 0 mc-service-config-abc)" ;;
      2)    items="${old},$(live 0 media-codec-profile-k7m2p9x4qa),$(live 1 media-codec-profile-b3c8d1f6gh)" ;;
      bare) items="${old},$(live 0 media-codec-profile)" ;;
      # Kube.rs parity: a generation referenced ONLY through a projected volume resolves;
      # a wrong-length hash is not a generation (so: zero generations).
      projected) items="${old},$(printf '{"metadata":{"name":"mc-0"},"spec":{"containers":[{"env":[{"name":"X","value":"y"}]}],"volumes":[{"projected":{"sources":[{"configMap":{"name":"media-codec-profile-k7m2p9x4qa"}}]}}]}}')" ;;
      badlen) items="${old},$(live 0 media-codec-profile-abc123)" ;;
      *)    items="${old},$(live 0 media-codec-profile-k7m2p9x4qa),$(live 1 media-codec-profile-k7m2p9x4qa)" ;;
    esac
    printf '{"items":[%s]}\n' "$items"
    ;;
  # ADR-0041: the internal CA bundle host tooling verifies AC against. FAKE_CA_BUNDLE=absent
  # = the ConfigMap is not there (kubectl NotFound).
  *"get configmap internal-ca-bundle "*)
    [[ "${FAKE_CA_BUNDLE:-present}" == "present" ]] || { echo 'Error from server (NotFound)' >&2; exit 1; }
    printf -- '-----BEGIN CERTIFICATE-----\nRklYVFVSRQ==\n-----END CERTIFICATE-----\n'
    ;;
  *" get configmap media-codec-profile-"*)
    [[ "${FAKE_PROFILE_CM_RC:-0}" == "0" ]] || { echo 'Error from server (NotFound)' >&2; exit 1; }
    printf '{"data":{"MEDIA_VIDEO_CODEC":"vp8","MEDIA_VIDEO_WIDTH":"320","MEDIA_VIDEO_HEIGHT":"180","MEDIA_AUDIO_CODEC":"opus"}}\n'
    ;;
  # Phase 1h: AC's bootstrap admin Secret. FAKE_ADMIN_SECRET picks the shape (default
  # `present`): absent (kubectl NotFound), no-id / no-secret (a key missing), empty-secret
  # (a key present but empty), garbage (not JSON), silent (rc 0, no output).
  *" get secret ac-bootstrap-admin "*)
    b64() { printf '%s' "$1" | base64 | tr -d '\n'; }
    id_b64="$(b64 '@FIXTURE_ADMIN_ID@')"; secret_b64="$(b64 '@FIXTURE_ADMIN_SECRET@')"
    case "${FAKE_ADMIN_SECRET:-present}" in
      absent) echo 'Error from server (NotFound): secrets "ac-bootstrap-admin" not found' >&2; exit 1 ;;
      no-id) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":"%s"}}\n' "$secret_b64" ;;
      no-secret) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s"}}\n' "$id_b64" ;;
      empty-secret) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s","AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":""}}\n' "$id_b64" ;;
      trailing-newline) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s","AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":"%s"}}\n' "$id_b64" "$(printf '%s\n' '@FIXTURE_ADMIN_SECRET@' | base64 | tr -d '\n')" ;;
      inner-newline) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s","AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":"%s"}}\n' "$(printf 'ad\nmin' | base64 | tr -d '\n')" "$secret_b64" ;;
      garbage) echo 'this is not JSON' ;;
      silent) ;;
      *) printf '{"data":{"AC_BOOTSTRAP_ADMIN_CLIENT_ID":"%s","AC_BOOTSTRAP_ADMIN_CLIENT_SECRET":"%s"}}\n' "$id_b64" "$secret_b64" ;;
    esac
    ;;
  *) exit 0 ;;
esac
EOF
sed -i -e "s/@FIXTURE_ADMIN_ID@/${FIXTURE_ADMIN_ID}/" -e "s/@FIXTURE_ADMIN_SECRET@/${FIXTURE_ADMIN_SECRET}/" "$FAKE_KUBECTL"
chmod +x "$FAKE_KUBECTL"

# Fake AC for the Phase-1h ephemeral-client sweep (injected via DEVLOOP_AC_CURL — the curl of
# infra/kind/scripts/lib/ac-clients.sh). It speaks the lib's calling convention: `-X <METHOD>`,
# the URL last, the Authorization header in the `-K <file>` curl config, the request body on
# stdin, and it answers `<body>\n<http code>` (the lib's `-w '\n%{http_code}'`). It REQUIRES
# the bearer it issued on the admin call (401 otherwise), so a broken header path fails.
# Records, per case: AC_CALLS (`METHOD path`), AC_ARGV (every argv, whole), AC_BODIES (stdin).
# Knobs:
#   FAKE_AC_REVOKED     the count the sweep answers (default 0)
#   FAKE_AC_SWEEP_BODY  the sweep's 200 body, verbatim (a malformed answer)
#   FAKE_AC_TOKEN_CODE / FAKE_AC_SWEEP_CODE   that endpoint's status (default 200)
#   FAKE_AC_CURL_RC     exit with this status and no output (transport failure)
AC_CALLS="${WORK}/ac.calls"; AC_ARGV="${WORK}/ac.argv"; AC_BODIES="${WORK}/ac.bodies"
FIXTURE_ADMIN_TOKEN="fixture.admin-token.0123456789"
FAKE_AC_CURL="${WORK}/fake-ac-curl"
cat > "$FAKE_AC_CURL" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${AC_ARGV}"
method=GET; cfg=""; prev=""
for a in "\$@"; do
  [[ "\$prev" == "-X" ]] && method="\$a"
  [[ "\$prev" == "-K" ]] && cfg="\$(cat "\$a")"
  prev="\$a"
done
url="\${@: -1}"; path="/\${url#*://*/}"
body="\$(cat)"
printf '%s %s\n' "\$method" "\$path" >> "${AC_CALLS}"
printf '%s\n' "\$body" >> "${AC_BODIES}"
[[ -z "\${FAKE_AC_CURL_RC:-}" ]] || { echo "curl: (\${FAKE_AC_CURL_RC}) fake transport failure" >&2; exit "\${FAKE_AC_CURL_RC}"; }
answer() { printf '%s\n%s' "\$2" "\$1"; exit 0; }
case "\$method \$path" in
  "POST /api/v1/auth/service/token")
    [[ "\${FAKE_AC_TOKEN_CODE:-200}" == 200 ]] || answer "\${FAKE_AC_TOKEN_CODE}" '{"error":"x"}'
    [[ "\$body" == '{"grant_type":"client_credentials","client_id":"${FIXTURE_ADMIN_ID}","client_secret":"${FIXTURE_ADMIN_SECRET}"}' ]] || answer 401 '{"error":"invalid_client"}'
    answer 200 '{"accessToken":"${FIXTURE_ADMIN_TOKEN}","tokenType":"Bearer","expiresIn":900}' ;;
  "POST /api/v1/admin/clients/revoke-ephemeral")
    [[ "\$cfg" == 'header = "Authorization: Bearer ${FIXTURE_ADMIN_TOKEN}"' ]] || answer 401 '{"error":"unauthorized"}'
    [[ "\${FAKE_AC_SWEEP_CODE:-200}" == 200 ]] || answer "\${FAKE_AC_SWEEP_CODE}" '{"error":"x"}'
    [[ -z "\${FAKE_AC_SWEEP_BODY:-}" ]] || answer 200 "\${FAKE_AC_SWEEP_BODY}"
    answer 200 "{\"revoked\":\${FAKE_AC_REVOKED:-0}}" ;;
esac
answer 404 '{"error":"not_found"}'
EOF
chmod +x "$FAKE_AC_CURL"
AC_CLIENTS_LIB="${REPO_ROOT}/infra/kind/scripts/lib/ac-clients.sh"

# Same file with `.cluster_name` ABSENT — drives Phase-1h's fail-closed context check.
# A separate fixture rather than a FAKE_* flag: the condition IS the file's content.
PORTS_NO_CLUSTER="${WORK}/ports-no-cluster.json"
cat > "$PORTS_NO_CLUSTER" <<'EOF'
{"container_urls":{"ac":"http://ac:8082","gc":"http://gc:8080","prometheus":"http://prom:9090","grafana":"http://graf:3000","loki":"http://loki:3100"}}
EOF

# Fake HTTP readiness probe for Phase-1f (injected via DEVLOOP_HTTP_PROBE so the obs gate is
# hermetic — no real curl/cluster). Last arg is the URL; Prometheus uses `/-/ready`, Loki uses
# `/ready`. Honors FAKE_PROM_READY / FAKE_LOKI_READY (default 1=ready). Exit 0=2xx-ready, 1=not.
FAKE_PROBE="${WORK}/http-probe"
cat > "$FAKE_PROBE" <<'EOF'
#!/usr/bin/env bash
url="${@: -1}"
case "$url" in
  */-/ready) [[ "${FAKE_PROM_READY:-1}" == "1" ]] ;;
  # AC's /health, probed in Phase 1h BEFORE the org-resolution probe so "AC is down" and
  # "the org is not there" land on different tokens. Must be matched before */ready.
  */health)  [[ "${FAKE_AC_READY:-1}" == "1" ]] ;;
  */ready)   [[ "${FAKE_LOKI_READY:-1}" == "1" ]] ;;
  *)         true ;;
esac
EOF
chmod +x "$FAKE_PROBE"

# --- Phase-1h (per-run organization, R-7) fixtures ----------------------------
# Markers dir: stubs touch a file when they run, so a case can prove the path it names
# ACTUALLY executed — and, for the precondition lanes, that the SUITES did not. An
# exit-code-only assertion cannot tell "the branch I meant to test ran" from "some other
# branch produced the same status", and every broken harness also exits non-zero.
MARKERS="${WORK}/markers"
# One line per --provision-org invocation, holding the subdomain ACTUALLY passed. The
# Nth-run case reads this file: "an organization got created" does not pin R-7; "run 2
# asked for a DIFFERENT subdomain than run 1" does.
PROVISIONED="${WORK}/provisioned"
# The Host header the AC org-resolution probe was given, one per line.
PROBED_HOSTS="${WORK}/probed-hosts"

# Fake setup.sh, installed through the DEVLOOP_SETUP_SH seam. Stands in for
# `infra/kind/scripts/setup.sh --provision-org <sub>`; the REAL script is exercised
# against PATH-stubbed kubectl/psql in scripts/setup.test.sh, which is the tier that can
# reach it (setup.sh is by construction stubbed out here).
FAKE_SETUP="${WORK}/setup.sh"
cat > "$FAKE_SETUP" <<EOF
#!/usr/bin/env bash
touch "${MARKERS}/ran.setup-sh"
sub=""
while [[ \$# -gt 0 ]]; do
  case "\$1" in
    --provision-org) sub="\${2:-}"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s\n' "\$sub" >> "${PROVISIONED}"
# Recorded BEFORE the optional sleep so the timeout case still yields its argument.
if [[ "\${FAKE_PROVISION_SLEEP:-0}" != "0" ]]; then sleep "\${FAKE_PROVISION_SLEEP}"; fi
# The stable machine-readable line layer7.sh POSITIVE-matches (fail-closed: absence is a
# failure, since setup.sh interleaves log_step/log_info on stdout and there is no
# "last line" to trust). FAKE_PROVISION_TOKEN=0 omits it while still exiting 0 — the
# success-looking no-op that a pure exit-code check would wave through.
if [[ "\${FAKE_PROVISION_TOKEN:-1}" == "1" ]]; then
  printf 'PROVISIONED_ORG org_id=11111111-2222-3333-4444-555555555555 subdomain=%s\n' "\$sub"
fi
exit "\${FAKE_PROVISION_RC:-0}"
EOF
chmod +x "$FAKE_SETUP"

# Fake AC org-resolution probe (DEVLOOP_ORG_PROBE). Must print an HTTP STATUS CODE on
# stdout: Phase 1h discriminates 401 (org resolved, credentials rejected — PASS) from 404
# (org_extraction failed closed — unverified) from 429 (AC cannot answer). A pass/fail
# probe could not express that, which is why this seam is separate from HTTP_PROBE.
FAKE_ORG_PROBE_BIN="${WORK}/org-probe"
cat > "$FAKE_ORG_PROBE_BIN" <<EOF
#!/usr/bin/env bash
touch "${MARKERS}/ran.org-probe"
printf '%s\n' "\$*" >> "${WORK}/org-probe.argv"
prev=""
for a in "\$@"; do
  if [[ "\$prev" == "-H" && "\$a" == Host:* ]]; then printf '%s\n' "\${a#Host: }" >> "${PROBED_HOSTS}"; fi
  prev="\$a"
done
printf '%s' "\${FAKE_PROBE_CODE:-401}"
EOF
chmod +x "$FAKE_ORG_PROBE_BIN"

# Marker-dropping suite stubs. The Rust one also records the ENV_TEST_ORG_SUBDOMAIN it was
# handed and the browser one records E2E_ORG_SUBDOMAIN — end-to-end consumption is the
# whole point of the feature, and one export reaching only the Rust suite would leave the
# BROWSER suite (the one that actually exhausts the cap at ~7 meetings/run) on a stale org.
SUITE_STUB="${WORK}/suite-env.sh"
cat > "$SUITE_STUB" <<EOF
#!/usr/bin/env bash
touch "${MARKERS}/ran.env-suite"
printf '%s\n' "\${ENV_TEST_ORG_SUBDOMAIN-<unset>}" > "${WORK}/seen-env-test-subdomain"
printf '%s\n' "\${ENV_TEST_AC_URL-<unset>}" > "${WORK}/seen-env-test-ac-url"
printf '%s\n' "\${ENV_TEST_GC_URL-<unset>}" > "${WORK}/seen-env-test-gc-url"
printf '%s\n' "\${ENV_TEST_ADMIN_CLIENT_ID-<unset>}" > "${WORK}/seen-env-test-admin-id"
printf '%s\n' "\${ENV_TEST_ADMIN_CLIENT_SECRET-<unset>}" > "${WORK}/seen-env-test-admin-secret"
exit "\${FAKE_SUITE_RC:-0}"
EOF
chmod +x "$SUITE_STUB"

# layer7.sh takes its env-test units from the BUILD's own artifact stream
# (`cargo test --no-run --message-format=json…`) and runs each test executable directly, so a
# fake `cargo test` must (1) print a compiler-artifact line per fake executable when handed
# --no-run and (2) be the doctest unit when handed --doc. artifact_line prints one such line.
artifact_line() {  # $1 = kind (lib|test)  $2 = target name  $3 = executable path
  printf '{"reason":"compiler-artifact","profile":{"test":true},"target":{"kind":["%s"],"name":"%s"},"executable":"%s"}\n' "$1" "$2" "$3"
}
# fake_cargo_for <suite command>: prints the path of a fake `cargo test` whose build names
# <suite command> as its ONE test executable (unit `00_suite`) and whose doctest unit passes.
# Lets a case keep describing "the suite" as one command (true, false, a marker stub).
fake_cargo_for() {
  local exe; exe="$(command -v "$1")"
  local stub="${WORK}/fake-cargo-$(printf '%s' "$exe" | cksum | cut -d' ' -f1).sh"
  cat > "$stub" <<EOF
#!/usr/bin/env bash
case "\${1:-}" in
  --no-run) printf '%s\n' '$(artifact_line test 00_suite "$exe")' ;;
  --doc) ;;
  *) echo "fake cargo: unexpected arguments: \$*" >&2; exit 97 ;;
esac
EOF
  chmod +x "$stub"; printf '%s' "$stub"
}
# The value run_layer7 hands to DEVLOOP_ENV_TEST_CMD: unset stays unset, a unit_stub (already
# a fake cargo) passes through, anything else is one suite command to wrap.
envcmd_as_cargo() {
  case "${ENVCMD:-}" in
    "") ;;
    "${WORK}"/unit-stub-*) printf '%s' "$ENVCMD" ;;
    *) fake_cargo_for "$ENVCMD" ;;
  esac
}

BROWSER_STUB="${WORK}/suite-browser.sh"
cat > "$BROWSER_STUB" <<EOF
#!/usr/bin/env bash
touch "${MARKERS}/ran.browser-suite"
printf '%s\n' "\${E2E_ORG_SUBDOMAIN-<unset>}" > "${WORK}/seen-e2e-subdomain"
printf '%s\n' "\${E2E_ADMIN_CLIENT_ID-<unset>}" > "${WORK}/seen-e2e-admin-id"
printf '%s\n' "\${E2E_ADMIN_CLIENT_SECRET-<unset>}" > "${WORK}/seen-e2e-admin-secret"
exit 0
EOF
chmod +x "$BROWSER_STUB"

# Mint a real unix socket so `[[ -S ]]` is true without a running helper.
PRESENT_SOCK="${WORK}/helper.sock"
python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.close()' "$PRESENT_SOCK"
ABSENT_SOCK="${WORK}/does-not-exist.sock"

# Browser-E2E fixtures (task #19): a complete fingerprints file + a fake Playwright
# browsers dir containing a chromium-* entry — the two Phase-1g preconditions. Cases flip
# them to the "missing" variants to drive the PRECONDITION_FAILURE tokens.
GOOD_FP="${WORK}/fingerprints.json"
printf '{"MC_CERT_SHA256":"fake-mc-hash","MH_CERT_SHA256":"fake-mh-hash"}\n' > "$GOOD_FP"
INCOMPLETE_FP="${WORK}/fingerprints-incomplete.json"
printf '{"MC_CERT_SHA256":"fake-mc-hash"}\n' > "$INCOMPLETE_FP"
GOOD_PW_DIR="${WORK}/ms-playwright"
mkdir -p "${GOOD_PW_DIR}/chromium-1234"
EMPTY_PW_DIR="${WORK}/ms-playwright-empty"
mkdir -p "$EMPTY_PW_DIR"

# Run layer7.sh under a scrubbed env (env -i so an ambient GITHUB_ACTIONS cannot flip the
# CI-skip discriminator, and no ambient DEVLOOP_* override leaks in) with the given overrides. Writes stdout→$1, stderr→$2.
# Caller exports SOCK + optional ENVCMD + FAKE_* before calling. Sets global RC.
run_layer7() {
  local out_f="$1" err_f="$2"
  ( cd "$REPO_ROOT" && env -i \
      PATH="$PATH" HOME="$HOME" \
      ${CI_FLAG:+GITHUB_ACTIONS="$CI_FLAG"} \
      ${SUITE_SEL:+DEVLOOP_LAYER7_SUITE="$SUITE_SEL"} \
      ${FMT_CHECK_ONLY:+DEVLOOP_FMT_CHECK_ONLY="$FMT_CHECK_ONLY"} \
      ${BINARY_BUDGET:+DEVLOOP_ENV_TEST_BINARY_BUDGET="$BINARY_BUDGET"} \
      ${SUITE_TIMEOUT:+DEVLOOP_ENV_TEST_TIMEOUT="$SUITE_TIMEOUT"} \
      DEVLOOP_TEST=1 \
      DEVLOOP_TMP="${WORK}/devloop-tmp" \
      DEVLOOP_HELPER_SOCKET="${SOCK}" \
      DEVLOOP_DEV_CLUSTER_BIN="${FAKE_DC}" \
      DEVLOOP_PORTS_JSON="${PORTS_JSON_OVERRIDE:-$PORTS}" \
      DEVLOOP_ENV_TEST_CMD="$(envcmd_as_cargo)" \
      DEVLOOP_HTTP_PROBE="${FAKE_PROBE}" \
      DEVLOOP_HEALTH_BUDGET=0 \
      DEVLOOP_SETUP_SH="${SETUP_SH_OVERRIDE:-$FAKE_SETUP}" \
      DEVLOOP_ORG_PROBE="${ORG_PROBE_OVERRIDE:-$FAKE_ORG_PROBE_BIN}" \
      DEVLOOP_ORG_PROVISION_TIMEOUT="${PROVISION_TIMEOUT:-120}" \
      FAKE_PROVISION_RC="${FAKE_PROVISION_RC:-0}" \
      FAKE_PROVISION_TOKEN="${FAKE_PROVISION_TOKEN:-1}" \
      FAKE_PROVISION_SLEEP="${FAKE_PROVISION_SLEEP:-0}" \
      FAKE_PROBE_CODE="${FAKE_PROBE_CODE:-401}" \
      FAKE_AC_READY="${FAKE_AC_READY:-1}" \
      FAKE_SUITE_RC="${FAKE_SUITE_RC:-0}" \
      DEVLOOP_BROWSER_E2E_CMD="${BROWSER_CMD:-true}" \
      DEVLOOP_FINGERPRINTS_JSON="${FP_JSON:-$GOOD_FP}" \
      PLAYWRIGHT_BROWSERS_PATH="${PW_DIR:-$GOOD_PW_DIR}" \
      FAKE_PROM_READY="${FAKE_PROM_READY:-1}" \
      FAKE_LOKI_READY="${FAKE_LOKI_READY:-1}" \
      FAKE_CLUSTER_EXISTS="${FAKE_CLUSTER_EXISTS:-true}" \
      FAKE_PODS_HEALTHY="${FAKE_PODS_HEALTHY:-true}" \
      FAKE_WRITE_IN_PROGRESS="${FAKE_WRITE_IN_PROGRESS:-false}" \
      FAKE_STATUS_RC="${FAKE_STATUS_RC:-0}" \
      FAKE_STATUS_SLEEP="${FAKE_STATUS_SLEEP:-0}" \
      FAKE_DC_PROVISION_RC="${FAKE_DC_PROVISION_RC:-0}" \
      FAKE_DC_PROVISION_OUT="${FAKE_DC_PROVISION_OUT:-}" \
      FAKE_DC_DEPLOY_RC="${FAKE_DC_DEPLOY_RC:-0}" \
      FAKE_DC_DEPLOY_OUT="${FAKE_DC_DEPLOY_OUT:-}" \
      FAKE_APISERVER_REACHABLE="${FAKE_APISERVER_REACHABLE:-reachable}" \
      FAKE_PODS_FLIP_AFTER="${FAKE_PODS_FLIP_AFTER:-0}" \
      FAKE_RECREATE_OUTCOME="${FAKE_RECREATE_OUTCOME:-recreated}" \
      FAKE_RECREATE_NO_FLIP="${FAKE_RECREATE_NO_FLIP:-0}" \
      FAKE_RECREATE_RC="${FAKE_RECREATE_RC:-0}" \
      FAKE_RECREATE_EVIDENCE="${FAKE_RECREATE_EVIDENCE:-self-heal-evidence-20260922T00-00-00Z}" \
      FAKE_RECREATE_ATTEMPT="${FAKE_RECREATE_ATTEMPT:-1/1}" \
      FAKE_RESTORE_OUTCOME="${FAKE_RESTORE_OUTCOME:-restored}" \
      FAKE_RESTORE_RC="${FAKE_RESTORE_RC:-0}" \
      FAKE_RESTORE_ATTEMPT="${FAKE_RESTORE_ATTEMPT:-0/1}" \
      FAKE_DC_MARKERS="${MARKERS}" \
      DEVLOOP_SELF_HEAL_STATUS_TIMEOUT="${STATUS_TIMEOUT:-20}" \
      DEVLOOP_KUBECTL="${FAKE_KUBECTL}" \
      DEVLOOP_AC_CURL="${FAKE_AC_CURL}" \
      FAKE_AC_REVOKED="${FAKE_AC_REVOKED:-0}" \
      FAKE_AC_SWEEP_BODY="${FAKE_AC_SWEEP_BODY:-}" \
      FAKE_AC_TOKEN_CODE="${FAKE_AC_TOKEN_CODE:-200}" \
      FAKE_AC_SWEEP_CODE="${FAKE_AC_SWEEP_CODE:-200}" \
      FAKE_AC_CURL_RC="${FAKE_AC_CURL_RC:-}" \
      FAKE_ADMIN_SECRET="${FAKE_ADMIN_SECRET:-present}" \
      FAKE_CA_BUNDLE="${FAKE_CA_BUNDLE:-present}" \
      FAKE_PROFILE_GENERATIONS="${FAKE_PROFILE_GENERATIONS:-1}" \
      FAKE_PROFILE_CM_RC="${FAKE_PROFILE_CM_RC:-0}" \
      FAKE_PROFILE_PODS_RC="${FAKE_PROFILE_PODS_RC:-0}" \
      FAKE_PROFILE_PODS_GARBAGE="${FAKE_PROFILE_PODS_GARBAGE:-0}" \
      bash "$LAYER7" ) >"$out_f" 2>"$err_f"
  RC=$?
}

# Reset per-case FAKE_* / ENVCMD / browser-E2E overrides to defaults.
# NB (2026-08-20): the browser suite ALWAYS runs now (the diff-trigger was retired), so
# there is no BROWSER_TRIGGER knob — every flow case that reaches Phase 2 runs the browser
# suite (a `true` BROWSER_CMD keeps it hermetically green when a case only cares about the
# env-test lane; BROWSER_CMD defaults to a green stub via BROWSER_STUB below).
reset_case() {
  unset FAKE_CLUSTER_EXISTS FAKE_PODS_HEALTHY FAKE_WRITE_IN_PROGRESS FAKE_STATUS_RC \
        FAKE_DC_PROVISION_RC FAKE_DC_PROVISION_OUT FAKE_DC_DEPLOY_RC FAKE_DC_DEPLOY_OUT \
        FAKE_PROM_READY FAKE_LOKI_READY \
        ENVCMD CI_FLAG SUITE_SEL FMT_CHECK_ONLY BROWSER_CMD FP_JSON PW_DIR \
        BINARY_BUDGET SUITE_TIMEOUT \
        FAKE_PROVISION_RC FAKE_PROVISION_TOKEN FAKE_PROVISION_SLEEP FAKE_PROBE_CODE \
        FAKE_AC_READY FAKE_SUITE_RC PORTS_JSON_OVERRIDE SETUP_SH_OVERRIDE FAKE_CA_BUNDLE \
        ORG_PROBE_OVERRIDE PROVISION_TIMEOUT \
        FAKE_STATUS_SLEEP FAKE_APISERVER_REACHABLE FAKE_PODS_FLIP_AFTER FAKE_RECREATE_OUTCOME \
        FAKE_RECREATE_NO_FLIP FAKE_RECREATE_RC FAKE_RECREATE_EVIDENCE FAKE_RECREATE_ATTEMPT \
        FAKE_RESTORE_OUTCOME FAKE_RESTORE_RC FAKE_RESTORE_ATTEMPT STATUS_TIMEOUT \
        FAKE_PROFILE_GENERATIONS FAKE_PROFILE_CM_RC FAKE_PROFILE_PODS_RC FAKE_PROFILE_PODS_GARBAGE \
        FAKE_ADMIN_SECRET \
        FAKE_AC_REVOKED FAKE_AC_SWEEP_BODY FAKE_AC_TOKEN_CODE FAKE_AC_SWEEP_CODE FAKE_AC_CURL_RC
  rm -f "$AC_CALLS" "$AC_ARGV" "$AC_BODIES"
  # Markers are per-case evidence; a stale one from the previous case would make
  # assert_no_marker report a stub that never ran (and assert_marker pass vacuously).
  rm -rf "$MARKERS"; mkdir -p "$MARKERS"
  rm -f "$PROVISIONED" "$PROBED_HOSTS"
}

OUT="${WORK}/out"; ERR="${WORK}/err"

# === environment discriminator (fail-closed; socket-present-FIRST; silent-skip closer) ==
# The skip lane (exit 0) is reachable ONLY when the socket is ABSENT *and* GITHUB_ACTIONS is
# set (CI). Socket PRESENT → proceed regardless of CI; local absent → loud PRECONDITION.

# (1) absent socket + CI (GITHUB_ACTIONS) → SKIPPED-NO-CLUSTER, exit 0 (the ONLY skip case).
reset_case
SOCK="$ABSENT_SOCK"; export CI_FLAG=true
run_layer7 "$OUT" "$ERR"
assert_exit   "ci-no-cluster-exit0"   0 "$RC"
assert_status "ci-no-cluster-status"  "STATUS=SKIPPED-NO-CLUSTER" "$(cat "$OUT")"
assert_status "ci-no-cluster-reason"  "REASON=no-cluster-ci" "$(cat "$OUT")"
reset_case

# (1b) FORWARD-COMPAT: present socket + CI → RUNS (does NOT skip). Socket-present is checked
#      before GITHUB_ACTIONS, so a future CI that provisions a helper+cluster runs env-tests
#      with zero code change (team-lead's "+ no usable cluster" qualifier).
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_exit   "ci-with-cluster-runs-exit0" 0 "$RC"
assert_status "ci-with-cluster-runs-ok"    "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_status "ci-with-cluster-not-skip"   "STATUS=OK" "$(cat "$OUT")"  # NOT SKIPPED-NO-CLUSTER
reset_case

# (2) absent socket + LOCAL (no GITHUB_ACTIONS) → PRECONDITION_FAILURE, exit 2 (LOUD).
#     THE REGRESSION-CLOSER: a local devloop that forgot to start the helper must NOT
#     silently skip env-tests (the exact exit-0 hole this task closes).
reset_case
SOCK="$ABSENT_SOCK"
run_layer7 "$OUT" "$ERR"
assert_exit   "local-no-helper-exit2"  2 "$RC"
assert_status "local-no-helper-status" "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "local-no-helper-token"  "REASON=local-helper-not-running" "$(cat "$OUT")"
reset_case

# (3) DEAD socket: present but unconnectable → PRECONDITION_FAILURE, NOT skip ====
# (Locks @team-lead/@operations' safety case: a crashed helper leaving a stale socket
#  must surface loud as the operator lane — it must NOT silently skip like absent-socket.)
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_STATUS_RC=1
run_layer7 "$OUT" "$ERR"
assert_exit   "dead-socket-exit2"   2 "$RC"
assert_status "dead-socket-status"  "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "dead-socket-token"   "REASON=helper-unreachable" "$(cat "$OUT")"
assert_status "dead-socket-not-skip" "PRECONDITION_FAILURE:" "$(cat "$ERR")"
reset_case

# === seam gate-inertness: the DEVLOOP_HELPER_SOCKET override is INERT without DEVLOOP_TEST =====
# @security-required pin (task #56). The three cluster-machinery seams (socket / dev-cluster
# binary / ports.json) are silent-validation-disable levers if honored in production: a forged
# DEVLOOP_HELPER_SOCKET pointing at an attacker-minted LIVE socket would let a CI/devloop run
# pass the gate against a fake cluster. layer7.sh consults them ONLY under DEVLOOP_TEST=1;
# otherwise it pins the ADR-0030 canonical /tmp/devloop/helper.sock. We assert that gating at
# the VARIABLE level rather than behaviorally on purpose: the canonical socket is PRESENT in a
# dev container, so a full behavioral run with DEVLOOP_TEST unset would proceed to the REAL
# cluster — the exact production mutation the gate exists to prevent. Sourcing layer7.sh (its
# `BASH_SOURCE==$0` guard suppresses __layer7_main, and nothing cluster- or git-touching runs
# at source time) lets us read the RESOLVED path without running a single cluster verb.
# The behavioral consequence (canonical-absent → PRECONDITION / SKIPPED) is already pinned by
# the four-way discriminator cases above.
#
# GENERALIZED from the socket-only version (@test-reviewer F1). `DEVLOOP_SETUP_SH` and
# `DEVLOOP_ORG_PROBE` are Phase-1h's two seams and BOTH EXECUTE A COMMAND, which is a strictly
# larger lever than the socket path — layer7.sh's own comment says pointing SETUP_SH at a stub
# "would fake the per-run organization … with every gate still green". Their inertness was NOT
# pinned, and the gap was measured: moving the `${DEVLOOP_SETUP_SH:-…}` / `${DEVLOOP_ORG_PROBE:-…}`
# expansions into the PRODUCTION half left the suite at 141/0. The seam-symmetry case at the end
# of this file cannot catch that — it compares variable NAMES across the two branches, and the
# name is present either way; it catches unbound-variable-in-production, a different bug. Both
# cases are needed and neither subsumes the other.
resolve_seam_var() {  # $1 = variable name  $2 = DEVLOOP_TEST value ("" leaves it unset)
  ( cd "$REPO_ROOT" && env -i PATH="$PATH" HOME="$HOME" \
      ${2:+DEVLOOP_TEST="$2"} \
      DEVLOOP_TMP="${WORK}/devloop-tmp" \
      DEVLOOP_HELPER_SOCKET="$PRESENT_SOCK" \
      DEVLOOP_DEV_CLUSTER_BIN="${FAKE_DC}" \
      DEVLOOP_SETUP_SH="${FAKE_SETUP}" \
      DEVLOOP_ORG_PROBE="${FAKE_ORG_PROBE_BIN}" \
      bash -c 'source "'"$LAYER7"'" >/dev/null 2>&1; printf "%s" "${!1}"' _ "$1" )
}
reset_case
assert_status "socket-seam-inert-without-devloop-test" \
  "/tmp/devloop/helper.sock" "$(resolve_seam_var DEVLOOP_HELPER_SOCKET "")"
assert_status "socket-seam-honored-under-devloop-test" \
  "$PRESENT_SOCK" "$(resolve_seam_var DEVLOOP_HELPER_SOCKET 1)"
# SETUP_SH — the executed provisioning script. Inert ⇒ the canonical in-repo path.
assert_status "setup-sh-seam-inert-without-devloop-test" \
  "${REPO_ROOT}/infra/kind/scripts/setup.sh" "$(resolve_seam_var SETUP_SH "")"
assert_status "setup-sh-seam-honored-under-devloop-test" \
  "$FAKE_SETUP" "$(resolve_seam_var SETUP_SH 1)"
# ORG_PROBE — the executed AC probe. Inert ⇒ the canonical curl invocation.
assert_status "org-probe-seam-inert-without-devloop-test" \
  "curl -s -o /dev/null -w %{http_code} --max-time 10" "$(resolve_seam_var ORG_PROBE "")"
assert_status "org-probe-seam-honored-under-devloop-test" \
  "$FAKE_ORG_PROBE_BIN" "$(resolve_seam_var ORG_PROBE 1)"
reset_case

# === Phase-1 precondition failure: provision fails ==============================
# This doubles as the PARSE-PATH case: the operator lane survives the shared parse/aggregate
# helpers (not the orchestrator itself — that's layer-all.test.sh / Test B, @test-owned).
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_DC_PROVISION_RC=1
run_layer7 "$OUT" "$ERR"
assert_exit   "provision-fail-exit2"          2 "$RC"
assert_status "provision-fail-status"         "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "provision-fail-token"          "REASON=cluster-provision-failed" "$(cat "$OUT")"
assert_status "provision-fail-banner"         "PRECONDITION_FAILURE:" "$(cat "$ERR")"
# A failed provision stops Phase 1: no deploy, no suite.
assert_rc     "provision-fail-no-deploy" 0 "$([[ "$(cat "${MARKERS}/dc.calls" 2>/dev/null)" == "provision" ]] && echo 0 || echo "1 ($(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null))")"
assert_no_marker "provision-fail-no-suite" "$MARKERS" "ran.env-suite"
# The exact seams layer-all.sh uses to render the summary + derive the exit code:
ps="$(parse_status_line "$OUT")"
assert_status "orch-parse_status_line"    "PRECONDITION_FAILURE" "$ps"
assert_status "orch-aggregate-survives"   "PRECONDITION_FAILURE" "$(aggregate_worst_status OK "$ps")"
assert_exit   "orch-status_to_exit_code"  2 "$(status_to_exit_code "$ps")"
reset_case

# === Phase-1 provision/deploy failures are ROUTED by their <VERB>_FAILED REASON (T9) =========
# ONE list (layer7.sh:CLUSTER_ENV_REASONS) and ONE function (__cluster_failure_lane) for both
# verbs: ENVIRONMENT reasons → PRECONDITION_FAILURE cluster-<verb>-failed, exit 2; EVERYTHING else
# (step-failed at any step, rollout failures, an unknown reason — fail-closed) → FAIL
# <verb>-failed, exit 1; NO line at all → exit 2 with its own wording. Nothing after runs.
run_cluster_failure() {  # $1 = provision|deploy  $2 = the <VERB>_FAILED line ("" = none)
  reset_case
  SOCK="$PRESENT_SOCK"; export ENVCMD="${SUITE_STUB}"
  local out="relayed ${1} output"; [[ -z "$2" ]] || out="${out}\n$2"
  if [[ "$1" == provision ]]; then
    export FAKE_DC_PROVISION_RC=1 FAKE_DC_PROVISION_OUT="$out"
  else
    export FAKE_DC_DEPLOY_RC=1 FAKE_DC_DEPLOY_OUT="$out"
  fi
  run_layer7 "$OUT" "$ERR"
}
expect_route() {  # $1 = verb  $2 = label  $3 = line  $4 = env|tree|none
  local verb="$1" l="$1-$2"
  run_cluster_failure "$verb" "$3"
  case "$4" in
    env)
      assert_exit   "route-${l}-exit2" 2 "$RC"
      assert_status "route-${l}-token" "STATUS=PRECONDITION_FAILURE REASON=cluster-${verb}-failed" "$(cat "$OUT")"
      assert_status "route-${l}-names-line" "$3" "$(grep '^PRECONDITION_FAILURE:' "$ERR")" ;;
    tree)
      assert_exit   "route-${l}-exit1" 1 "$RC"
      assert_status "route-${l}-token" "STATUS=FAIL REASON=${verb}-failed" "$(cat "$OUT")"
      assert_absent "route-${l}-not-operator" "cluster-${verb}-failed" "$(cat "$OUT")"
      assert_status "route-${l}-names-line" "$3" "$(grep '^FAIL:' "$ERR")" ;;
    none)
      assert_exit   "route-${l}-exit2" 2 "$RC"
      assert_status "route-${l}-token" "STATUS=PRECONDITION_FAILURE REASON=cluster-${verb}-failed" "$(cat "$OUT")"
      assert_status "route-${l}-wording" "produced no ${verb^^}_FAILED line" "$(cat "$ERR")" ;;
  esac
  local want="provision"; [[ "$verb" == deploy ]] && want="provision deploy"
  assert_rc "route-${l}-stops-there" 0 "$([[ "$(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null)" == "${want} " ]] && echo 0 || echo "1 ($(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null))")"
  assert_no_marker "route-${l}-no-suite" "$MARKERS" "ran.env-suite"
}
expect_route deploy rollout "DEPLOY_FAILED REASON=rollout-failed WORKLOADS=dark-tower-observability/deployment/prometheus" tree
expect_route deploy collector "DEPLOY_FAILED REASON=collector-rollout-failed WORKLOADS=dark-tower/deployment/otel-collector" tree
expect_route deploy step-apply "DEPLOY_FAILED REASON=step-failed STEP=apply_env_root WORKLOADS=-" tree
expect_route deploy step-build "DEPLOY_FAILED REASON=step-failed STEP=build_first_party_images WORKLOADS=-" tree
expect_route deploy step-migrate "DEPLOY_FAILED REASON=step-failed STEP=run_migration_job WORKLOADS=-" tree
expect_route deploy invented "DEPLOY_FAILED REASON=a-reason-nobody-classified WORKLOADS=-" tree
assert_status "route-deploy-invented-says-unclassified" "not in CLUSTER_ENV_REASONS" "$(cat "$ERR")"
expect_route deploy no-line "" none
expect_route provision step-create "PROVISION_FAILED REASON=step-failed STEP=create_cluster" tree
expect_route provision step-calico "PROVISION_FAILED REASON=step-failed STEP=install_calico" tree
expect_route provision step-secrets "PROVISION_FAILED REASON=step-failed STEP=create_ac_secrets" tree
expect_route provision invented "PROVISION_FAILED REASON=a-reason-nobody-classified STEP=create_cluster" tree
expect_route provision no-line "" none
# A provision line must never be read as deploy's, and vice versa (the prefix is the verb).
expect_route deploy other-verbs-line "PROVISION_FAILED REASON=port-held STEP=check_host_ports" none

# DRIFT: every REASON either script can emit — EXTRACTED from the SOURCE of deploy.sh,
# provision.sh and lib/common.sh (the emitter call sites, the literal lines, the shared
# classifier's tokens; deploy's dynamic `blueprint-${reason}` expanded from provision.sh's
# REASON vocabulary) — routes as CLUSTER_ENV_REASONS (read from layer7.sh) says, for the verb
# whose script emits it.
KIND_SCRIPTS_DIR="${REPO_ROOT}/infra/kind/scripts"
lib_reasons="$(sed -n '/^classify_env_failure() {/,/^}/p' "${KIND_SCRIPTS_DIR}/lib/common.sh" | grep -oE 'echo "[a-z]+-[a-z-]+"' | sed -E 's/echo "(.*)"/\1/' | sort -u)"
deploy_reasons="$( {
  grep -oE 'deploy_failed "?[a-z][a-z-]+' "${KIND_SCRIPTS_DIR}/deploy.sh" | sed -E 's/deploy_failed "?//'
  grep -oE 'DEPLOY_FAILED REASON=[a-z][a-z-]+' "${KIND_SCRIPTS_DIR}/deploy.sh" | sed 's/DEPLOY_FAILED REASON=//'
  grep -oE 'REASON=\$\{env_reason:-[a-z-]+\}' "${KIND_SCRIPTS_DIR}/deploy.sh" | sed -E 's/.*:-([a-z-]+)\}/\1/'
  if grep -qF 'deploy_failed "blueprint-${reason' "${KIND_SCRIPTS_DIR}/deploy.sh"; then
    grep -m1 -oE 'REASON=match\|[a-z|]+' "${KIND_SCRIPTS_DIR}/provision.sh" | sed 's/REASON=//' | tr '|' '\n' | grep -vx match | sed 's/^/blueprint-/'
  fi
  grep -q 'classify_env_failure' "${KIND_SCRIPTS_DIR}/deploy.sh" && printf '%s\n' "$lib_reasons"
} | grep -vxE 'blueprint-?' | sort -u)"
provision_reasons="$( {
  grep -oE 'provision_failed [a-z][a-z-]+' "${KIND_SCRIPTS_DIR}/provision.sh" | sed 's/provision_failed //'
  grep -oE 'REASON=\$\{env_reason:-[a-z-]+\}' "${KIND_SCRIPTS_DIR}/provision.sh" | sed -E 's/.*:-([a-z-]+)\}/\1/'
  grep -q 'classify_env_failure' "${KIND_SCRIPTS_DIR}/provision.sh" && printf '%s\n' "$lib_reasons"
} | sort -u)"
env_list="$(bash -c 'eval "$(grep -E "^readonly CLUSTER_ENV_REASONS=" "$1")"; printf "%s\n" "${CLUSTER_ENV_REASONS[@]}"' _ "$LAYER7" | sort -u)"
assert_rc "drift-lib-reasons-nonvacuous" 0 "$([[ "$(grep -c . <<< "$lib_reasons")" -ge 2 ]] && echo 0 || echo "1 (${lib_reasons})")"
assert_rc "drift-deploy-reasons-nonvacuous" 0 "$([[ "$(grep -c . <<< "$deploy_reasons")" -ge 8 ]] && echo 0 || echo "1 ($(tr '\n' ' ' <<< "$deploy_reasons"))")"
assert_rc "drift-provision-reasons-nonvacuous" 0 "$([[ "$(grep -c . <<< "$provision_reasons")" -ge 5 ]] && echo 0 || echo "1 ($(tr '\n' ' ' <<< "$provision_reasons"))")"
# Every listed ENV reason is one some script can actually emit (no dead entries).
dead_env="$(comm -23 <(printf '%s\n' "$env_list") <(printf '%s\n%s\n' "$deploy_reasons" "$provision_reasons" | sort -u))"
assert_rc "drift-env-list-has-no-dead-entries" 0 "$([[ -z "$dead_env" ]] && echo 0 || echo "1 (${dead_env})")"
for verb in deploy provision; do
  if [[ "$verb" == deploy ]]; then toks="$deploy_reasons"; else toks="$provision_reasons"; fi
  while IFS= read -r tok; do
    [[ -n "$tok" ]] || continue
    if grep -qx "$tok" <<< "$env_list"; then want=env; else want=tree; fi
    if [[ "$verb" == deploy ]]; then line="DEPLOY_FAILED REASON=${tok} STEP=apply_env_root WORKLOADS=-"
    else line="PROVISION_FAILED REASON=${tok} STEP=install_calico"; fi
    expect_route "$verb" "extracted-${tok}" "$line" "$want"
  done <<< "$toks"
done
reset_case

# === Phase-1: a host helper older than this tree (unknown verb) → its own token ===========
for verb in provision deploy; do
  reset_case
  SOCK="$PRESENT_SOCK"
  if [[ "$verb" == provision ]]; then
    export FAKE_DC_PROVISION_RC=1 FAKE_DC_PROVISION_OUT="ERROR: invalid command: provision (invalid_command)"
  else
    export FAKE_DC_DEPLOY_RC=1 FAKE_DC_DEPLOY_OUT="ERROR: invalid command: deploy (invalid_command)"
  fi
  run_layer7 "$OUT" "$ERR"
  assert_exit   "old-helper-${verb}-exit2" 2 "$RC"
  assert_status "old-helper-${verb}-token" "REASON=helper-verb-unsupported" "$(cat "$OUT")"
  assert_status "old-helper-${verb}-remedy" "rebuild and restart the helper on the HOST" "$(cat "$ERR")"
  assert_absent "old-helper-${verb}-not-misfiled" "cluster-${verb}-failed" "$(cat "$OUT")"
done
reset_case

# === Phase-1 green order: exactly provision, then deploy — nothing else, once each =========
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_exit "phase1-order-exit0" 0 "$RC"
assert_rc   "phase1-order-provision-then-deploy" 0 "$([[ "$(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null)" == "provision deploy " ]] && echo 0 || echo "1 ($(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null))")"
assert_status "phase1-step-provision-timed" "LAYER=7 STEP=provision DURATION=" "$(cat "$ERR" "$OUT")"
assert_status "phase1-step-deploy-timed" "LAYER=7 STEP=deploy DURATION=" "$(cat "$ERR" "$OUT")"
reset_case

# === Phase-1 precondition: ports.json missing → PRECONDITION_FAILURE ==========
reset_case
SOCK="$PRESENT_SOCK"
# NB: DEVLOOP_TEST=1 is MANDATORY — the layer7 path/socket/binary seams are now gated behind
# it (security), so without the sentinel the fixture overrides are IGNORED and layer7 would
# hit the REAL dev-cluster/socket/ports.json (a real-cluster mutation + hang). `env -i` keeps
# GITHUB_ACTIONS unset (so it's the local, not CI, branch).
( cd "$REPO_ROOT" && env -i PATH="$PATH" HOME="$HOME" DEVLOOP_TEST=1 \
    DEVLOOP_TMP="${WORK}/devloop-tmp" DEVLOOP_HELPER_SOCKET="$SOCK" \
    DEVLOOP_DEV_CLUSTER_BIN="$FAKE_DC" DEVLOOP_PORTS_JSON="${WORK}/nope.json" \
    bash "$LAYER7" ) >"$OUT" 2>"$ERR"; RC=$?
assert_exit   "ports-missing-exit2" 2 "$RC"
assert_status "ports-missing-token" "REASON=ports-json-missing" "$(cat "$OUT")"
reset_case

# === Phase 2 green → OK =======================================================
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_exit   "phase2-ok-exit0"  0 "$RC"
assert_status "phase2-ok-status" "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
reset_case

# === Retired Phase-1i (story 4 T-0): Layer 7 starts NO MH gRPC forwards ======
# The env-test fixture (crates/env-tests/src/fixtures/mh_grpc.rs) discovers MH pods by label
# and owns its per-test forwards on local port 0. Layer 7 must export none of the retired
# ENV_TEST_MH_* variables. Positive control: the suite stub DID run (its marker), so the
# all-<unset> record is evidence rather than an empty file from a suite that never started.
MH_SUITE_STUB="${WORK}/suite-env-mh.sh"
cat > "$MH_SUITE_STUB" <<EOF
#!/usr/bin/env bash
touch "${MARKERS}/ran.env-suite"
printf '%s|%s|%s|%s\n' "\${ENV_TEST_MH_0_GRPC_URL-<unset>}" "\${ENV_TEST_MH_1_GRPC_URL-<unset>}" \
  "\${ENV_TEST_MH_0_POD_IP-<unset>}" "\${ENV_TEST_MH_1_POD_IP-<unset>}" > "${WORK}/seen-mh-env"
printf '%s|%s\n' "\${DT_MH_SH-<unset>}" "\${DT_CLUSTER_NAME-<unset>}" > "${WORK}/seen-mh-pool-env"
exit 0
EOF
chmod +x "$MH_SUITE_STUB"

reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$MH_SUITE_STUB"
rm -f "${WORK}/seen-mh-env"
run_layer7 "$OUT" "$ERR"
assert_exit   "mh-env-retired-exit0" 0 "$RC"
assert_marker "mh-env-retired-suite-ran" "$MARKERS" "ran.env-suite"
assert_rc     "mh-env-retired-all-unset" 0 \
  "$([[ "$(cat "${WORK}/seen-mh-env" 2>/dev/null)" == "<unset>|<unset>|<unset>|<unset>" ]] && echo 0 || echo "1 ($(cat "${WORK}/seen-mh-env" 2>/dev/null || echo 'no record'))")"
# The MH pool tool IS exported (story 4 I-2): DT_MH_SH absolute + existing, and
# DT_CLUSTER_NAME == ports.json's cluster_name (mh.sh targets kind-<DT_CLUSTER_NAME>).
seen_pool="$(cat "${WORK}/seen-mh-pool-env" 2>/dev/null || echo 'no record')"
seen_sh="${seen_pool%%|*}"; seen_cluster="${seen_pool#*|}"
assert_rc     "mh-pool-env-dt-mh-sh-absolute-existing" 0 \
  "$([[ "$seen_sh" == /* && -f "$seen_sh" && "$seen_sh" == */infra/kind/scripts/mh.sh ]] && echo 0 || echo "1 (${seen_pool})")"
assert_rc     "mh-pool-env-cluster-name-from-ports-json" 0 \
  "$([[ "$seen_cluster" == "$(jq -r '.cluster_name' "$PORTS" 2>/dev/null)" && -n "$seen_cluster" && "$seen_cluster" != "<unset>" ]] && echo 0 || echo "1 (${seen_pool}; ports.json cluster_name=$(jq -r '.cluster_name' "$PORTS" 2>/dev/null))")"
# Positive control for the absence below: this run DOES emit step-duration lines to $ERR.
assert_status "mh-env-retired-steps-timed" "LAYER=7 STEP=" "$(cat "$ERR")"
assert_absent "mh-env-retired-no-step" "STEP=mh-grpc-forwards" "$(cat "$ERR")"
reset_case

# STATIC drift guard on the retirement: none of the Phase-1i machinery, seams, tokens or
# exports is left in layer7.sh (comments included: a stale mention misleads triage).
# Positive controls: the file was read, and a needle that MUST hit does.
assert_rc     "mh-1i-retired-layer7-readable" 0 "$([[ -s "$LAYER7" ]] && echo 0 || echo 1)"
assert_status "mh-1i-retired-control-needle" "KUBECTL_BIN" "$(cat "$LAYER7")"
for needle in ENV_TEST_MH_ mh-grpc mh-pod-unresolved MH_FORWARD __start_mh_grpc_forward __reap_stale_mh_forwards mh_0_grpc mh_1_grpc; do
  assert_absent "mh-1i-retired-${needle}" "$needle" "$(cat "$LAYER7")"
done

# === Phase-1f observability readiness (user ruling (a) — per-probe hard/soft) =========
# Prometheus HARD: not-ready → PRECONDITION_FAILURE (exit 2, operator lane), BEFORE the suite.
# The metrics tests one-shot-query Prometheus, so a cold Prometheus must block, not flake.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" FAKE_PROM_READY=0
run_layer7 "$OUT" "$ERR"
assert_exit   "prom-not-ready-exit2"  2 "$RC"
assert_status "prom-not-ready-status" "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "prom-not-ready-token"  "REASON=observability-prometheus-not-ready" "$(cat "$OUT")"
reset_case

# Loki SOFT: not-ready → loud WARN + PROCEED to the suite (→ OK). Never blocks (optional-Loki
# semantics); the WARN pre-attributes the eventual Phase-2 Loki test failure to the obs stack.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" FAKE_LOKI_READY=0
run_layer7 "$OUT" "$ERR"
assert_exit   "loki-not-ready-exit0"  0 "$RC"
assert_status "loki-not-ready-ok"     "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_status "loki-not-ready-warn"   "WARN LOKI_NOT_READY_AFTER" "$(cat "$ERR")"
assert_status "loki-not-ready-attrib" "NOT your diff" "$(cat "$ERR")"
reset_case

# === Phase 2 non-zero → FAIL (implementer lane) ===============================
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="false"
run_layer7 "$OUT" "$ERR"
assert_exit   "phase2-fail-exit1"  1 "$RC"
assert_status "phase2-fail-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
reset_case

# === Phase 2 runs ONE BINARY AT A TIME, each under one per-binary budget =======================
# A fake `cargo test` whose build reports the lib unit tests plus three test executables
# (deliberately NOT in name order), each a script that records its unit name, sleeps if it is
# the named slow one and exits 1 if it is the named red one.
UNIT_CALLS="${WORK}/unit.calls"
unit_stub() {  # $1 = slow unit ('' = none)  $2 = red unit ('' = none) -> prints the stub path
  local tag="${1:-none}-${2:-none}" u kind
  local stub="${WORK}/unit-stub-${tag}.sh" lines=""
  for u in 02_c lib 00_a 01_b; do
    kind=test; [[ "$u" == lib ]] && kind=lib
    cat > "${WORK}/unit-exe-${tag}-${u}.sh" <<EOF
#!/usr/bin/env bash
printf '%s\n' "$u" >> "${UNIT_CALLS}"
if [[ "$u" == "$1" ]]; then sleep 20; fi
if [[ "$u" == "$2" ]]; then exit 1; fi
exit 0
EOF
    chmod +x "${WORK}/unit-exe-${tag}-${u}.sh"
    # The real target name of the lib unit tests is the crate's, never "lib".
    lines+="$(artifact_line "$kind" "$([[ "$u" == lib ]] && echo env_tests || echo "$u")" "${WORK}/unit-exe-${tag}-${u}.sh")"$'\n'
  done
  cat > "$stub" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$1" >> "${UNIT_CALLS}"
if [[ "\$1" == "--no-run" ]]; then printf '%s' '${lines}'; fi
exit 0
EOF
  chmod +x "$stub"; printf '%s' "$stub"
}

# (a) all green: built once FIRST, then the lib unit tests, every test executable the build
#     reported in NAME order, then doc — and a per-binary DURATION line for each.
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub "" "")"; export ENVCMD
run_layer7 "$OUT" "$ERR"
assert_exit   "units-ok-exit0"   0 "$RC"
assert_status "units-ok-status"  "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_rc "units-ok-order" 0 "$([[ "$(tr '\n' '|' < "$UNIT_CALLS")" == "--no-run|lib|00_a|01_b|02_c|--doc|" ]] && echo 0 || echo "1 ($(tr '\n' '|' < "$UNIT_CALLS"))")"
assert_status "units-ok-duration-line" "STEP=env-test:01_b DURATION=" "$(cat "$ERR")"

# (b) one binary over the budget: KILLED at the budget, named, its own FAIL reason — and the
#     binaries after it still run.
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub 01_b "")"; export ENVCMD BINARY_BUDGET=1
t0=$SECONDS; run_layer7 "$OUT" "$ERR"; took=$(( SECONDS - t0 ))
assert_exit   "budget-exit1"   1 "$RC"
assert_status "budget-status"  "STATUS=FAIL REASON=env-test-budget-exceeded" "$(cat "$OUT")"
assert_absent "budget-one-status-line" "REASON=env-tests-" "$(cat "$OUT")"
assert_status "budget-names-the-var"    "DEVLOOP_ENV_TEST_BINARY_BUDGET=1s" "$(cat "$ERR")"
assert_status "budget-names-the-binary" "  - 01_b" "$(cat "$ERR")"
assert_status "budget-later-binaries-still-run" "02_c" "$(cat "$UNIT_CALLS")"
assert_absent "budget-not-a-suite-timeout" "hit DEVLOOP_ENV_TEST_TIMEOUT=" "$(cat "$ERR")"
assert_rc "budget-killed-not-waited-out" 0 "$(( took < 15 ? 0 : 1 ))"

# (c) one red binary: the ordinary FAIL reason, named, later binaries still run (the
#     no-fail-fast ruling), and no budget claim.
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub "" 00_a)"; export ENVCMD
run_layer7 "$OUT" "$ERR"
assert_exit   "red-unit-exit1"  1 "$RC"
assert_status "red-unit-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "red-unit-named"  "  - 00_a (rc 1)" "$(cat "$ERR")"
assert_status "red-unit-later-binaries-still-run" "--doc" "$(cat "$UNIT_CALLS")"
assert_absent "red-unit-no-budget-claim" "DEVLOOP_ENV_TEST_BINARY_BUDGET" "$(cat "$ERR")"
assert_absent "red-unit-no-suite-timeout-claim" "hit DEVLOOP_ENV_TEST_TIMEOUT=" "$(cat "$ERR")"

# (c2) a binary that dies with 137 (SIGKILL — e.g. the OOM killer) or 124 LONG BEFORE its limit
#      is a crash, never a budget overrun: the exit code alone must not be read as one.
for code in 137 124; do
  CRASH_EXE="${WORK}/unit-exe-crash-${code}.sh"
  printf '#!/usr/bin/env bash\nexit %s\n' "$code" > "$CRASH_EXE"; chmod +x "$CRASH_EXE"
  reset_case; rm -f "$UNIT_CALLS"
  SOCK="$PRESENT_SOCK"; export ENVCMD="$CRASH_EXE"
  run_layer7 "$OUT" "$ERR"
  assert_status "crash-${code}-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
  assert_status "crash-${code}-named"  "  - 00_suite (rc ${code})" "$(cat "$ERR")"
  assert_absent "crash-${code}-no-budget-claim" "DEVLOOP_ENV_TEST_BINARY_BUDGET" "$(cat "$ERR")"
done

# (d) the SUITE budget still bounds the sum: a binary killed by the clamped limit and every
#     binary that never started are named; the ordinary FAIL reason, plus the suite line.
reset_case; rm -f "$UNIT_CALLS"
# Deterministic: the units before 01_b are instant stubs (far inside 6s), and 01_b sleeps 20s.
SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub 01_b "")"; export ENVCMD SUITE_TIMEOUT=6
run_layer7 "$OUT" "$ERR"
assert_exit   "suite-timeout-exit1"   1 "$RC"
assert_status "suite-timeout-status"  "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "suite-timeout-line"    "hit DEVLOOP_ENV_TEST_TIMEOUT=6s" "$(cat "$ERR")"
assert_status "suite-timeout-names-killed" "  - 01_b (killed mid-run)" "$(cat "$ERR")"
assert_status "suite-timeout-names-not-run" "  - 02_c" "$(cat "$ERR")"
assert_absent "suite-timeout-later-not-run" "02_c" "$(cat "$UNIT_CALLS")"

# (e) a build that reports no test executables, or whose artifact stream is unreadable, is a
#     FAIL — never a green suite that ran nothing.
NO_UNITS_CARGO="${WORK}/unit-stub-empty.sh"; printf '#!/usr/bin/env bash\nexit 0\n' > "$NO_UNITS_CARGO"; chmod +x "$NO_UNITS_CARGO"
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; export ENVCMD="$NO_UNITS_CARGO"
run_layer7 "$OUT" "$ERR"
assert_exit   "no-units-exit1"  1 "$RC"
assert_status "no-units-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "no-units-loud"   "produced no test executables" "$(cat "$ERR")"
BAD_JSON_CARGO="${WORK}/unit-stub-badjson.sh"; printf '#!/usr/bin/env bash\necho "not json {"\n' > "$BAD_JSON_CARGO"; chmod +x "$BAD_JSON_CARGO"
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; export ENVCMD="$BAD_JSON_CARGO"
run_layer7 "$OUT" "$ERR"
assert_exit   "unlistable-exit1"  1 "$RC"
assert_status "unlistable-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "unlistable-loud"   "could not read the env-test executables" "$(cat "$ERR")"
# ... and a failed BUILD is the ordinary FAIL with nothing run.
BUILD_RED_CARGO="${WORK}/unit-stub-buildred.sh"; printf '#!/usr/bin/env bash\necho "error[E0425]: nope" >&2; exit 101\n' > "$BUILD_RED_CARGO"; chmod +x "$BUILD_RED_CARGO"
reset_case; rm -f "$UNIT_CALLS"
SOCK="$PRESENT_SOCK"; export ENVCMD="$BUILD_RED_CARGO"
run_layer7 "$OUT" "$ERR"
assert_exit   "build-red-exit1"  1 "$RC"
assert_status "build-red-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "build-red-loud"   "env-test build" "$(cat "$ERR")"
assert_status "build-red-shows-compiler-error" "error[E0425]" "$(cat "$ERR")"

# (f) a budget that is not a positive integer is refused BEFORE any cluster work (operator
#     lane): a unit suffix would die in arithmetic mid-suite, and 0 means "no limit" to timeout.
for bad in 30m 0; do
  reset_case; rm -f "$UNIT_CALLS"
  SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub "" "")"; export ENVCMD BINARY_BUDGET="$bad"
  run_layer7 "$OUT" "$ERR"
  assert_exit   "bad-binary-budget-${bad}-exit2"  2 "$RC"
  assert_status "bad-binary-budget-${bad}-status" "STATUS=PRECONDITION_FAILURE REASON=env-test-budget-invalid" "$(cat "$OUT")"
  assert_status "bad-binary-budget-${bad}-names-var" "DEVLOOP_ENV_TEST_BINARY_BUDGET=${bad}" "$(cat "$ERR")"
  reset_case; rm -f "$UNIT_CALLS"
  SOCK="$PRESENT_SOCK"; ENVCMD="$(unit_stub "" "")"; export ENVCMD SUITE_TIMEOUT="$bad"
  run_layer7 "$OUT" "$ERR"
  assert_status "bad-suite-timeout-${bad}-status" "STATUS=PRECONDITION_FAILURE REASON=env-test-budget-invalid" "$(cat "$OUT")"
  assert_rc "bad-suite-timeout-${bad}-ran-nothing" 0 "$([[ -s "$UNIT_CALLS" ]] && echo 1 || echo 0)"
done
reset_case

# === LOAD-BEARING: a test FAIL whose output contains infra words STILL FAILs ===
# (Proves the retired log-grep no longer swallows a real failure as infra — the
#  reverse-masking bug ruling #3 closes.)
reset_case
FAKE_SUITE="${WORK}/fake-suite.sh"
cat > "$FAKE_SUITE" <<'EOF'
#!/usr/bin/env bash
echo "test gc_telemetry_proxy ... FAILED: connection refused (and: connection reset, broken pipe, timed out)"
exit 1
EOF
chmod +x "$FAKE_SUITE"
SOCK="$PRESENT_SOCK"; export ENVCMD="$FAKE_SUITE"
run_layer7 "$OUT" "$ERR"
assert_exit   "infra-words-still-fail-exit1"  1 "$RC"
assert_status "infra-words-still-fail-status" "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
reset_case

# === Browser E2E lanes (task #19, R-48) ========================================

# (B2) ALWAYS-RUN PROOF: no trigger knob exists — the browser suite runs whenever Layer 7
#      runs. Both suites green → OK with BOTH -passed REASONs, exit 0. The explicit
#      browser-e2e-passed assertion is the proof the browser suite RAN independent of any
#      diff (this replaces the old trigger-off SKIPPED-NO-DIFF case, which no longer exists).
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="true"
run_layer7 "$OUT" "$ERR"
assert_exit   "browser-ok-exit0"       0 "$RC"
assert_status "browser-ok-env"         "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_status "browser-ok-browser"     "STATUS=OK REASON=browser-e2e-passed" "$(cat "$OUT")"
# And no SKIPPED-NO-DIFF / no-diff lane for the browser suite survives.
if ! grep -q 'browser-e2e-no-diff' "$OUT"; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1)); FAILURES+=("[browser-ok-no-skip-lane] retired browser-e2e-no-diff lane still emitted"); fi
reset_case

# (B3) browser suite non-zero → FAIL browser-e2e-failed (implementer lane, exit 1) — the
#      Rust suite's OK must not mask the browser failure.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="false"
run_layer7 "$OUT" "$ERR"
assert_exit   "browser-fail-exit1"     1 "$RC"
assert_status "browser-fail-env-ok"    "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_status "browser-fail-status"    "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_status "browser-fail-artifacts" "test-results" "$(cat "$ERR")"
reset_case

# (B4) fingerprints incomplete → PRECONDITION_FAILURE dev-certs-missing (exit 2, operator
#      lane) — surfaced in PHASE 1, i.e. BEFORE either suite runs, so a missing cert can
#      never masquerade as a spec-timeout test FAIL. NOW UNCONDITIONAL: the browser
#      preconditions run on every Layer-7 (no trigger gate), so a backend-only diff on a
#      workstation without dev-certs reds here — intended per always-run.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="true" FP_JSON="$INCOMPLETE_FP"
run_layer7 "$OUT" "$ERR"
assert_exit   "certs-missing-exit2"    2 "$RC"
assert_status "certs-missing-status"   "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "certs-missing-token"    "REASON=dev-certs-missing" "$(cat "$OUT")"
if ! grep -q 'REASON=env-tests' "$OUT"; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1)); FAILURES+=("[certs-missing-before-suites] env-test suite ran despite a Phase-1g precondition failure"); fi
reset_case

# (B5) no chromium under the browsers dir → PRECONDITION_FAILURE playwright-browser-missing
#      (exit 2, operator lane). Also unconditional now.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="true" PW_DIR="$EMPTY_PW_DIR"
run_layer7 "$OUT" "$ERR"
assert_exit   "pw-missing-exit2"       2 "$RC"
assert_status "pw-missing-status"      "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
assert_status "pw-missing-token"       "REASON=playwright-browser-missing" "$(cat "$OUT")"
reset_case

# (B6) env-tests red → browser suite NOT run this attempt: greppable stderr token, NO
#      browser STATUS line of any kind (Gate-1 Q1 — the layer is already FAIL; a browser
#      enum would misattribute the cause). Exit stays 1 (implementer lane). This
#      env-red-skips-browser-this-attempt discipline is preserved under always-run.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="false" BROWSER_CMD="true"
run_layer7 "$OUT" "$ERR"
assert_exit   "env-red-exit1"          1 "$RC"
assert_status "env-red-env-fail"       "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status "env-red-not-run-note"   "browser-e2e-not-run:" "$(cat "$ERR")"
if ! grep -q 'REASON=browser-e2e' "$OUT"; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1)); FAILURES+=("[env-red-no-browser-status] browser STATUS line emitted despite env-tests FAIL"); fi
reset_case

# === Story 3 R-28: the VP8 substrate probe's routing (verdict file) + deployed profile ===
# global-setup (inside the browser suite) writes the verdict file ONLY on an unsupported verdict;
# layer7.sh routes it, fail-closed, from the FILE — never from output, never from exit status
# alone. The stubs below stand in for the browser suite: each writes (or does not write) the file
# layer7.sh exported, then exits as named.
VP8_TMP="${WORK}/devloop-tmp"
VP8_FILE="${VP8_TMP}/layer-7-vp8-verdict"
mk_browser_stub() {  # $1 = path  $2 = file body ("" = write nothing)  $3 = exit code
  printf '#!/usr/bin/env bash\nprintf "%%s" "$E2E_MEDIA_CODEC_PROFILE_ENV" > "%s/browser.profile-path"\ncp "$E2E_MEDIA_CODEC_PROFILE_ENV" "%s/browser.profile" 2>/dev/null\nprintf "%%s" "$E2E_VP8_VERDICT_FILE" > "%s/browser.verdict-path"\n%s\nexit %s\n' \
    "$MARKERS" "$MARKERS" "$MARKERS" \
    "$([[ -n "$2" ]] && printf 'printf %q > "$E2E_VP8_VERDICT_FILE"' "$2")" "$3" > "$1"
  chmod +x "$1"
}
VP8_UNSUP="${WORK}/browser-vp8-unsupported.sh";   mk_browser_stub "$VP8_UNSUP"   $'browser-vp8-unsupported\nencode_timeout\n' 1
VP8_NOFILE="${WORK}/browser-fail-nofile.sh";      mk_browser_stub "$VP8_NOFILE"  "" 1
VP8_GARBAGE="${WORK}/browser-garbage-token.sh";   mk_browser_stub "$VP8_GARBAGE" $'browser-vp8-unsupported-ish\nencode_failed\n' 1
VP8_PROFTOK="${WORK}/browser-profile-token.sh";   mk_browser_stub "$VP8_PROFTOK" $'media-codec-profile-unresolved\nencode_failed\n' 1
VP8_EMPTY="${WORK}/browser-empty-file.sh";        mk_browser_stub "$VP8_EMPTY"   $'\n' 1
VP8_BADSUB="${WORK}/browser-bad-subcheck.sh";     mk_browser_stub "$VP8_BADSUB"  $'browser-vp8-unsupported\n$(rm -rf /) encode_failed\n' 1
VP8_GREEN="${WORK}/browser-green-with-file.sh";   mk_browser_stub "$VP8_GREEN"   $'browser-vp8-unsupported\nencode_failed\n' 0
VP8_PASS="${WORK}/browser-green.sh";              mk_browser_stub "$VP8_PASS"    "" 0

# (V1) an unsupported verdict (token + valid sub-check) and a failed suite → the OPERATOR lane:
#      PRECONDITION_FAILURE browser-vp8-unsupported, exit 2, the sub-check named in the banner.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_UNSUP"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-unsupported-exit2"     2 "$RC"
assert_status "vp8-unsupported-status"    "STATUS=PRECONDITION_FAILURE REASON=browser-vp8-unsupported" "$(cat "$OUT")"
assert_status "vp8-unsupported-subcheck"  "failed sub-check: encode_timeout" "$(cat "$ERR")"
assert_status "vp8-unsupported-fix-diff"  "infra/services/media-codec-profile/" "$(cat "$ERR")"
assert_absent "vp8-unsupported-not-fail"  "REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_marker "vp8-unsupported-suite-ran" "$MARKERS" "browser.verdict-path"
assert_status "vp8-verdict-path-exported" "$VP8_FILE" "$(cat "${MARKERS}/browser.verdict-path" 2>/dev/null)"
reset_case

# (V2) NEGATIVE CONTROL: the suite fails and writes nothing → today's FAIL (implementer lane).
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_NOFILE"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-nofile-exit1"     1 "$RC"
assert_status "vp8-nofile-fail"      "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_absent "vp8-nofile-no-precon" "REASON=browser-vp8-unsupported" "$(cat "$OUT")"
reset_case

# (V3) STALE: a verdict file left by an earlier run, and this run's suite fails WITHOUT writing
#      → FAIL. Proves Phase 1g removes the file before the suite can run.
reset_case
mkdir -p "$VP8_TMP"; printf 'browser-vp8-unsupported\nencode_failed\n' > "$VP8_FILE"
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_NOFILE"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-stale-exit1"     1 "$RC"
assert_status "vp8-stale-fail"      "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_absent "vp8-stale-no-precon" "REASON=browser-vp8-unsupported" "$(cat "$OUT")"
reset_case

# (V4) line 1 not EXACTLY the one routable token — a near-miss, the Phase-1g-only profile token,
#      or an empty file → FAIL, never PRECONDITION. The list is exactly one token.
for stub in "$VP8_GARBAGE" "$VP8_PROFTOK" "$VP8_EMPTY"; do
  reset_case
  SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$stub"
  run_layer7 "$OUT" "$ERR"
  assert_exit   "vp8-badtoken-exit1-${stub##*/}"     1 "$RC"
  assert_status "vp8-badtoken-fail-${stub##*/}"      "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
  assert_absent "vp8-badtoken-no-precon-${stub##*/}" "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
  assert_status "vp8-badtoken-note-${stub##*/}"      "line 1 is not a routable token" "$(cat "$ERR")"
done
reset_case

# (V5) the token with a sub-check NOT in the fixed list → FAIL with a fixed cause; the file's
#      line 2 is never echoed into the output (security P2).
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_BADSUB"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-badsub-exit1"     1 "$RC"
assert_status "vp8-badsub-fail"      "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_status "vp8-badsub-note"      "line 2 is not a known probe sub-check" "$(cat "$ERR")"
assert_absent "vp8-badsub-not-echoed" 'rm -rf' "$(cat "$OUT" "$ERR")"
reset_case

# (V6) a valid verdict file but a GREEN suite → contradictory evidence is a LOUD FAIL, never a
#      silent green.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_GREEN"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-green-with-file-exit1" 1 "$RC"
assert_status "vp8-green-with-file-fail"  "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
assert_absent "vp8-green-with-file-no-ok" "REASON=browser-e2e-passed" "$(cat "$OUT")"
assert_status "vp8-green-with-file-note"  "contradictory" "$(cat "$ERR")"
reset_case

# (V7) the DEPLOYED profile reaches the suite: the resolved generation's data, every key, as
#      KEY=value at the exported path (the terminating pod's old generation skipped); a probe pass
#      writes nothing and the suite proceeds green.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_PASS"
run_layer7 "$OUT" "$ERR"
assert_exit   "vp8-profile-exit0"       0 "$RC"
assert_status "vp8-profile-browser-ok"  "STATUS=OK REASON=browser-e2e-passed" "$(cat "$OUT")"
assert_status "vp8-profile-path"        "${VP8_TMP}/layer-7-media-codec-profile.env" "$(cat "${MARKERS}/browser.profile-path" 2>/dev/null)"
assert_status "vp8-profile-codec"       "MEDIA_VIDEO_CODEC=vp8" "$(cat "${MARKERS}/browser.profile" 2>/dev/null)"
assert_status "vp8-profile-width"       "MEDIA_VIDEO_WIDTH=320" "$(cat "${MARKERS}/browser.profile" 2>/dev/null)"
assert_status "vp8-profile-all-keys"    "MEDIA_AUDIO_CODEC=opus" "$(cat "${MARKERS}/browser.profile" 2>/dev/null)"
reset_case

# (V8) the deployed profile cannot be resolved — two generations (rollout in flight), none,
#      the BARE name, or an unreadable ConfigMap → PRECONDITION_FAILURE
#      media-codec-profile-unresolved, exit 2, decided in Phase 1g: NEITHER suite runs.
for variant in gens2 gens0 bare badlen cm-unreadable pods-unlistable pods-garbage; do
  reset_case
  case "$variant" in
    gens2) export FAKE_PROFILE_GENERATIONS=2 ;;
    gens0) export FAKE_PROFILE_GENERATIONS=0 ;;
    bare)  export FAKE_PROFILE_GENERATIONS=bare ;;
    badlen) export FAKE_PROFILE_GENERATIONS=badlen ;;
    cm-unreadable) export FAKE_PROFILE_CM_RC=1 ;;
    pods-unlistable) export FAKE_PROFILE_PODS_RC=1 ;;
    pods-garbage) export FAKE_PROFILE_PODS_GARBAGE=1 ;;
  esac
  SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_PASS"
  run_layer7 "$OUT" "$ERR"
  assert_exit      "profile-unresolved-exit2-${variant}"   2 "$RC"
  assert_status    "profile-unresolved-status-${variant}"  "STATUS=PRECONDITION_FAILURE REASON=media-codec-profile-unresolved" "$(cat "$OUT")"
  assert_absent    "profile-unresolved-no-suite-${variant}" "REASON=env-tests" "$(cat "$OUT")"
  assert_no_marker "profile-unresolved-no-browser-${variant}" "$MARKERS" "browser.profile-path"
done
reset_case
# The two pod-list failures name THEIR cause — never "0 generation(s) ... not wired".
reset_case
export FAKE_PROFILE_PODS_RC=1
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_PASS"
run_layer7 "$OUT" "$ERR"
assert_status "profile-pods-unlistable-cause" "could not list the mc-service pods" "$(cat "$ERR")"
reset_case
export FAKE_PROFILE_PODS_GARBAGE=1
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_PASS"
run_layer7 "$OUT" "$ERR"
assert_status "profile-pods-garbage-cause" "could not parse the mc-service pod list" "$(cat "$ERR")"
assert_absent "profile-pods-garbage-not-wiring" "generation(s) of the media-codec-profile" "$(cat "$ERR")"
reset_case

# (V9) kube.rs parity, POSITIVE: a generation referenced only through a projected volume
#      resolves (the suite runs and sees the dumped profile).
reset_case
export FAKE_PROFILE_GENERATIONS=projected
SOCK="$PRESENT_SOCK"; export ENVCMD="true" BROWSER_CMD="$VP8_PASS"
run_layer7 "$OUT" "$ERR"
assert_exit   "profile-projected-exit0"   0 "$RC"
assert_status "profile-projected-dumped"  "MEDIA_VIDEO_CODEC=vp8" "$(cat "${MARKERS}/browser.profile" 2>/dev/null)"
reset_case

# === busy-tolerant cluster writes (@operations condition 4) ===========================
# `__dev_cluster_write` must RETRY a `(busy)` result (another write holds the helper mutex —
# e.g. devloop.sh's eager provision+deploy), not short-circuit it to PRECONDITION_FAILURE.
# Exercise the function directly (sourced; the BASH_SOURCE guard keeps __layer7_main from
# running). Status reports "Cluster write in progress: false" so __poll_write_idle returns
# immediately.
BUSY_CNT="${WORK}/write-count"
mk_busy_dc() { # $1=path  $2=always-busy(1) | busy-then-ok(0)
  cat > "$1" <<EOF
#!/usr/bin/env bash
case "\$1" in
  status) echo "  Cluster write in progress:  false" >&2; exit 0 ;;
  provision|deploy)
    n=\$(( \$(cat "$BUSY_CNT" 2>/dev/null || echo 0) + 1 )); echo "\$n" > "$BUSY_CNT"
    if [[ "$2" -eq 1 || "\$n" -eq 1 ]]; then echo "ERROR: cluster busy: in-flight write (busy)" >&2; exit 1; fi
    exit 0 ;;
  *) exit 0 ;;
esac
EOF
  chmod +x "$1"
}
# busy-then-success → retry yields rc 0 (NOT precondition), for BOTH verbs.
# NB: `set +e` after sourcing — layer7.sh enables set -e; in the real flow the write is called
# in an `if !` condition (set -e suppressed in the function body), so we mirror that here to
# exercise its rc contract without an internal command-sub abort.
for verb in provision deploy; do
  mk_busy_dc "${WORK}/dc-busy-ok" 0; : > "$BUSY_CNT"
  rc=$( source "$LAYER7" >/dev/null 2>&1; set +e; DEV_CLUSTER="${WORK}/dc-busy-ok" DEVLOOP_SETUP_POLL_BUDGET=0 __dev_cluster_write "$verb" >/dev/null 2>&1; echo $? )
  assert_exit "busy-${verb}-retries-to-success" 0 "$rc"
  assert_rc "busy-${verb}-retried-once" 2 "$(cat "$BUSY_CNT")"
  # persistent busy → non-zero (so the caller preconditions — never a silent pass).
  mk_busy_dc "${WORK}/dc-busy-always" 1; : > "$BUSY_CNT"
  rc=$( source "$LAYER7" >/dev/null 2>&1; set +e; DEV_CLUSTER="${WORK}/dc-busy-always" DEVLOOP_SETUP_POLL_BUDGET=0 __dev_cluster_write "$verb" >/dev/null 2>&1; echo $? )
  [[ "$rc" -ne 0 ]] && PASS=$((PASS+1)) || { FAIL=$((FAIL+1)); FAILURES+=("[busy-${verb}-persistent-nonzero] persistent (busy) returned 0"); }
done

# === Layer 7 inspects NO diff (ADR-0038) — runtime proof first, grep second =================
# RUNTIME (primary): run layer7.sh from a scratch git repo whose tree has STAGED changes under
# every path the retired arms keyed on (infra/kind/, a service's manifests, the observability
# overlay), with a PATH `git` stub that records every invocation. Phase 1 must still be exactly
# provision+deploy, and git must never be asked for a merge-base or a diff.
DIFFREPO="${WORK}/diffrepo"; GITSTUB="${WORK}/gitstub"
rm -rf "$DIFFREPO" "$GITSTUB"; mkdir -p "$DIFFREPO" "$GITSTUB"
cp -r "${REPO_ROOT}/scripts" "$DIFFREPO/"
mkdir -p "${DIFFREPO}/crates/env-tests"  # layer7.sh runs each test executable from the crate dir
# layer7.sh sources the AC-client lib it shares with deploy.sh from the tree it runs in.
mkdir -p "${DIFFREPO}/infra/kind/scripts/lib" \
  && cp "$AC_CLIENTS_LIB" "$(dirname "$AC_CLIENTS_LIB")/internal-tls.sh" "${DIFFREPO}/infra/kind/scripts/lib/"
REAL_GIT="$(command -v git)"
cat > "${GITSTUB}/git" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "${WORK}/git.calls"
exec "$REAL_GIT" "\$@"
EOF
chmod +x "${GITSTUB}/git"
( cd "$DIFFREPO" && "$REAL_GIT" init -q && "$REAL_GIT" -c user.email=t@t -c user.name=t add -A \
    && "$REAL_GIT" -c user.email=t@t -c user.name=t commit -qm base \
    && "$REAL_GIT" update-ref refs/remotes/origin/main HEAD \
    && mkdir -p infra/kind infra/services/mc-service infra/kubernetes/overlays/kind/observability \
    && echo x > infra/kind/kind-config.yaml && echo x > infra/services/mc-service/config.env \
    && echo x > infra/kubernetes/overlays/kind/observability/kustomization.yaml && "$REAL_GIT" add -A )
reset_case; rm -f "${WORK}/git.calls"
SOCK="$PRESENT_SOCK"; export ENVCMD="true"
# The fake env-test suite itself calls git THROUGH the run's PATH — the positive control that
# the stub was live DURING the layer7 run (not merely reachable afterwards).
GIT_PROBE_SUITE="${WORK}/suite-git-probe.sh"
printf '#!/usr/bin/env bash\ngit rev-parse HEAD >/dev/null\n' > "$GIT_PROBE_SUITE"; chmod +x "$GIT_PROBE_SUITE"
( cd "$DIFFREPO" && env -i PATH="${GITSTUB}:$PATH" HOME="$HOME" DEVLOOP_TEST=1 \
    DEVLOOP_TMP="${WORK}/devloop-tmp" DEVLOOP_HELPER_SOCKET="$SOCK" DEVLOOP_DEV_CLUSTER_BIN="$FAKE_DC" \
    DEVLOOP_PORTS_JSON="$PORTS" DEVLOOP_ENV_TEST_CMD="$(fake_cargo_for "$GIT_PROBE_SUITE")" DEVLOOP_HTTP_PROBE="$FAKE_PROBE" \
    DEVLOOP_HEALTH_BUDGET=0 DEVLOOP_SETUP_SH="$FAKE_SETUP" DEVLOOP_ORG_PROBE="$FAKE_ORG_PROBE_BIN" \
    FAKE_PROBE_CODE=401 FAKE_AC_READY=1 FAKE_PROM_READY=1 FAKE_LOKI_READY=1 \
    DEVLOOP_BROWSER_E2E_CMD=true DEVLOOP_FINGERPRINTS_JSON="$GOOD_FP" PLAYWRIGHT_BROWSERS_PATH="$GOOD_PW_DIR" \
    FAKE_DC_MARKERS="$MARKERS" DEVLOOP_KUBECTL="$FAKE_KUBECTL" \
    DEVLOOP_AC_CURL="$FAKE_AC_CURL" \
    bash "${DIFFREPO}/scripts/layer7.sh" ) >"$OUT" 2>"$ERR"; RC=$?
assert_exit "no-diff-staged-infra-exit0" 0 "$RC"
assert_rc "no-diff-staged-infra-exactly-provision-deploy" 0 "$([[ "$(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null)" == "provision deploy " ]] && echo 0 || echo "1 ($(tr '\n' ' ' < "${MARKERS}/dc.calls" 2>/dev/null))")"
assert_absent "no-diff-git-never-asked-merge-base" "merge-base" "$(cat "${WORK}/git.calls" 2>/dev/null)"
assert_absent "no-diff-git-never-asked-diff" "diff" "$(cat "${WORK}/git.calls" 2>/dev/null)"
# Positive control: the stub was live INSIDE the run (the fake suite's own `git rev-parse`
# reached it), so the absent merge-base/diff calls are evidence, not an unreachable stub.
assert_status "no-diff-git-stub-live-during-the-run" "rev-parse HEAD" "$(cat "${WORK}/git.calls" 2>/dev/null)"
reset_case
# STATIC (secondary): none of the retired machinery is left in layer7.sh.
l7_code="$(grep -vE '^[[:space:]]*#' "$LAYER7")"
for needle in diff_touches_path _get_base_ref _changed_helpers rebuild-all __apply_observability_overlay "observability-apply-failed"; do
  assert_absent "no-diff-machinery-left-${needle}" "$needle" "$l7_code"
done

# === Phase-1f probe is IFS-immune (regression for the 2026-06-30 root-cause) ==========
# layer7.sh runs under `IFS=$'\n\t'` (no space). __wait_http_ready must split the multi-word
# $HTTP_PROBE ("curl -fsS …") into an ARRAY — an unquoted `$HTTP_PROBE` would NOT word-split
# under that IFS, so the whole string becomes one command name → exit 127 → a phantom
# observability-*-not-ready against a perfectly HEALTHY endpoint. (The fake probe used by the
# flow tests above is single-token, which never exercised this — the gap that hid the bug.)
# A multi-word probe that returns 0 ONLY if argv-split correctly: `true` ignores its args and
# exits 0; unsplit, "true --max-time 5" is command-not-found (127). budget=0 ⇒ one probe only.
rc=$( source "$LAYER7" >/dev/null 2>&1; set +e; HTTP_PROBE="true --max-time 5"; __wait_http_ready "http://endpoint/-/ready" 0 >/dev/null 2>&1; echo $? )
assert_exit "wait-http-ready-splits-multiword-probe-under-strict-IFS" 0 "$rc"

# NOTE: orchestrator integrity (does PRECONDITION_FAILURE/SKIPPED-NO-CLUSTER survive
# layer-all.sh's loop → LAYER_ALL_EXIT + summary cell + gate2 verdict + the rc FLOOR) is
# covered comprehensively by scripts/layer-all.test.sh (@test-owned, also wired into
# layer3.sh) — not duplicated here. This file stays focused on layer7.sh's own behavior.

# =============================================================================================
# === Phase 1h — per-run organization provisioning (R-7, story task #3) ========================
# =============================================================================================
# Everything below is hermetic: the provisioning transport is `setup.sh --provision-org <sub>`
# reached through the DEVLOOP_SETUP_SH seam, and the AC org-resolution probe through
# DEVLOOP_ORG_PROBE. No case needs a cluster, a database or a network.
#
# CASE COMMENTS DESCRIBE THE SHIPPED FORM: setup.sh passes values to psql as SQL on STDIN with
# `--set`, via `kubectl exec -i`. It is NOT `psql -c` with `:'var'` interpolation — verified on
# the live pod that `psql -v sub=abc -tAc "SELECT :'sub'"` fails with `syntax error at or near
# ":"`, i.e. `-c` performs no variable interpolation at all. A comment claiming :'sub' quoting
# as the control under a `-c` invocation would be naming a control that is not there.

# Shared lane assertions for a Phase-1h operator-lane failure. Every token gets all six:
# the exit code, the STATUS line, its own REASON, the stderr banner, and BOTH halves of the
# not-run proof.
#
# The not-run proof is the load-bearing half. R-7's hard requirement is that a provisioning
# failure reports on the OPERATOR lane and NEVER as a suite failure; asserting exit 2 alone
# does not show that, because a run which provisioned badly, ran the suites anyway, and then
# preconditioned would produce the same code. The STATUS-line grep proves no suite verdict was
# recorded; the markers prove neither suite BINARY was executed. Neither implies the other:
# a suite could run and have its status swallowed, or a status could be emitted without a run.
assert_org_precondition_lane() {  # $1=label  $2=expected REASON token
  local label="$1" token="$2"
  assert_exit   "${label}-exit2"   2 "$RC"
  assert_status "${label}-status"  "STATUS=PRECONDITION_FAILURE" "$(cat "$OUT")"
  assert_status "${label}-token"   "REASON=${token}" "$(cat "$OUT")"
  assert_status "${label}-banner"  "PRECONDITION_FAILURE:" "$(cat "$ERR")"
  if ! grep -q 'REASON=env-tests' "$OUT"; then PASS=$((PASS+1)); else
    FAIL=$((FAIL+1))
    FAILURES+=("[${label}-no-suite-status] an env-tests STATUS line was emitted despite a Phase-1h PRECONDITION_FAILURE — the operator lane must terminate BEFORE any suite verdict exists")
  fi
  assert_no_marker "${label}-env-suite-not-run"     "$MARKERS" 'ran.env-suite'
  assert_no_marker "${label}-browser-suite-not-run" "$MARKERS" 'ran.browser-suite'
}

# (P1) THE CASE THAT PINS R-7 — the Nth run does not reuse the (N-1)th run's organization.
#      layer7.sh is invoked TWICE in this one test process; the setup.sh stub appends the
#      subdomain it was actually passed to $PROVISIONED. Two non-empty lines, and they DIFFER.
#
#      A case asserting merely "an organization was provisioned" would pass on the pre-fix
#      code path too, since the defect was never "no org exists" — it was "the SAME org is
#      reused until its concurrent-meeting cap fills and run 2 gets a 403 attributed to the
#      diff". Distinctness across runs is the property, so distinctness is what is asserted.
#      Deliberately NOT reset_case'd between the two runs: the accumulation IS the fixture.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit "org-nth-run-first-exit0"  0 "$RC"
run_layer7 "$OUT" "$ERR"
assert_exit "org-nth-run-second-exit0" 0 "$RC"
mapfile -t PROVISIONED_SUBS < "$PROVISIONED"
assert_exit "org-nth-run-two-invocations" 2 "${#PROVISIONED_SUBS[@]}"
if [[ -n "${PROVISIONED_SUBS[0]:-}" && -n "${PROVISIONED_SUBS[1]:-}" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-nth-run-non-empty] setup.sh --provision-org was invoked with an EMPTY subdomain (got: '${PROVISIONED_SUBS[0]:-}' / '${PROVISIONED_SUBS[1]:-}')")
fi
if [[ "${PROVISIONED_SUBS[0]:-x}" != "${PROVISIONED_SUBS[1]:-x}" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-nth-run-distinct] run 2 provisioned the SAME organization as run 1 ('${PROVISIONED_SUBS[0]:-}') — R-7 is un-fixed: the per-run org would accumulate meetings toward its cap exactly as the shared 'demo' org did")
fi

# (P2) DNS-LABEL VALIDITY of the subdomain that was actually handed to setup.sh.
#      With `e2e-<16 hex>` (20 chars) this is a CONSTRUCTION check, not a sanitizer check —
#      there is no slug and no sanitizer to test. It still earns its place: the value crosses
#      into a SQL boundary and into packages/web-app/e2e/env.ts's required-var check, which
#      throws at Playwright CONFIG-LOAD time. A malformed subdomain would therefore surface as
#      `FAIL browser-e2e-failed`, exit 1, IMPLEMENTER lane — a provisioning-input defect billed
#      to the diff, the exact misattribution R-7 forbids.
#      Pattern copied VERBATIM from migrations/20250118000001_initial_schema.sql:16, and
#      byte-identity across all six encodings is enforced by
#      scripts/guards/simple/validate-subdomain-regex-sync.sh.
sub1="${PROVISIONED_SUBS[0]:-}"
if [[ "$sub1" =~ ^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$ ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-subdomain-dns-label] provisioned subdomain '${sub1}' does not match the schema's subdomain_format CHECK — the INSERT would be rejected and env.ts would throw at Playwright config-load")
fi
if (( ${#sub1} <= 63 )); then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-subdomain-varchar63] provisioned subdomain is ${#sub1} chars, over the schema's VARCHAR(63)")
fi
# CHARSET, pinned under LC_ALL=C and therefore INDEPENDENT of the `[[ =~ ]]` check above:
# bracket ranges in a bash regex are collation-dependent, so under a UTF-8 locale `[a-z]`
# does not reliably mean ASCII a-z and the pattern LOOKS structural without being so. Deleting
# every ASCII-legal character must leave nothing — uppercase, whitespace and non-ASCII
# (e.g. Cyrillic `а` U+0430) all survive that deletion and fail here.
sub1_residue="$(printf '%s' "$sub1" | LC_ALL=C tr -d 'a-z0-9-')"
if [[ -z "$sub1_residue" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-subdomain-charset-ascii] provisioned subdomain '${sub1}' contains characters outside ASCII [a-z0-9-] (residue: '${sub1_residue}') — AC lowercases nothing and the schema CHECK would reject the row")
fi

# (P3) STUB-CONSULTED on the SUCCESS path. Pairs with the loud `*)` catch-all in the fake
#      dev-cluster above: together they close the "green because nothing ran" hole from both
#      ends. Without this marker, DELETING Phase 1h entirely leaves every OK case green.
assert_marker "org-provision-setup-sh-consulted" "$MARKERS" 'ran.setup-sh'
assert_marker "org-provision-ac-probe-consulted" "$MARKERS" 'ran.org-probe'
# The probe asked about the org that was actually provisioned — not a regenerated one.
assert_status "org-probe-host-carries-run-org" "${sub1}." "$(cat "$PROBED_HOSTS")"
reset_case

# (P4) END-TO-END CONSUMPTION — the change is INERT unless BOTH suites receive the value.
#      Same-value-in-both is the assertion: an export reaching only the Rust suite would leave
#      the BROWSER suite on the stale org, and the browser suite is the one that actually
#      exhausts the cap (~7 meetings/run against 10).
reset_case
SOCK="$PRESENT_SOCK"
export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit "org-consumption-exit0" 0 "$RC"
mapfile -t CONSUMED_SUBS < "$PROVISIONED" 2>/dev/null || true
consumed="${CONSUMED_SUBS[0]:-}"
# NON-EMPTY GUARD — without it this whole case SELF-NEUTRALIZES (@test-reviewer F3, measured).
# Deleting Phase 1h entirely made 44 assertions red and NONE of them were this case's: the
# `mapfile` fails on the now-absent $PROVISIONED under the harness's `set +e`, `consumed`
# becomes "", `assert_status` is a SUBSTRING check so the empty needle matches anything, and
# both stubs write "<unset>" so the equality check compares two equal strings. The case whose
# entire job is "both suites received the value" reported success when neither did.
# Same shape as P1's org-nth-run-non-empty guard, and required for the same reason.
if [[ -n "$consumed" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-consumption-subdomain-captured] no subdomain was recorded by the setup.sh stub, so every assertion below compares against an EMPTY needle and passes vacuously — Phase 1h did not run at all")
fi
# Independent of the file read: prove the provisioning seam was consulted in this very case.
assert_marker "org-consumption-setup-sh-ran"      "$MARKERS" 'ran.setup-sh'
assert_marker "org-consumption-env-suite-ran"     "$MARKERS" 'ran.env-suite'
assert_marker "org-consumption-browser-suite-ran" "$MARKERS" 'ran.browser-suite'
assert_status "org-consumption-rust-var" "$consumed" "$(cat "${WORK}/seen-env-test-subdomain")"
assert_status "org-consumption-browser-var" "$consumed" "$(cat "${WORK}/seen-e2e-subdomain")"
# Both halves of one value, never two knobs that happen to agree.
if [[ "$(cat "${WORK}/seen-env-test-subdomain")" == "$(cat "${WORK}/seen-e2e-subdomain")" ]]; then
  PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-consumption-both-equal] ENV_TEST_ORG_SUBDOMAIN and E2E_ORG_SUBDOMAIN disagree — the two suites would run against DIFFERENT organizations")
fi
reset_case

# (P5) LANE: `.cluster_name` absent from ports.json → org-provision-context-unresolved.
#      Fail-closed and PROBED, not assumed: the socket⇒kubeconfig coupling at
#      devloop.sh:519-520 is emergent, not guaranteed. Refusing to provision against an
#      unresolved context is what stops a silent write to the WRONG database, which would
#      surface much later as an unattributable auth failure in Phase 2.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" PORTS_JSON_OVERRIDE="$PORTS_NO_CLUSTER"
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-context-unresolved" "org-provision-context-unresolved"
# Nothing was provisioned: the check runs BEFORE the call, not after it.
assert_no_marker "org-context-unresolved-no-provision" "$MARKERS" 'ran.setup-sh'
reset_case

# (A1) BOOTSTRAP ADMIN — END-TO-END CONSUMPTION, NEVER ECHOED. Both suites receive the id and
#      the secret the cluster's Secret holds (base64-decoded), and the secret appears NOWHERE
#      in layer7.sh's own stdout, stderr or DEVLOOP_TMP files.
reset_case
rm -f "${WORK}"/seen-*-admin-*
SOCK="$PRESENT_SOCK"
export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit   "admin-consumption-exit0" 0 "$RC"
assert_marker "admin-consumption-env-suite-ran"     "$MARKERS" 'ran.env-suite'
assert_marker "admin-consumption-browser-suite-ran" "$MARKERS" 'ran.browser-suite'
for seen in env-test-admin-id:"$FIXTURE_ADMIN_ID" env-test-admin-secret:"$FIXTURE_ADMIN_SECRET" \
            e2e-admin-id:"$FIXTURE_ADMIN_ID" e2e-admin-secret:"$FIXTURE_ADMIN_SECRET"; do
  # EXACT equality on a non-empty expected value (assert_status is a substring check, which
  # an empty or truncated export would pass).
  if [[ "$(cat "${WORK}/seen-${seen%%:*}" 2>/dev/null)" == "${seen#*:}" ]]; then PASS=$((PASS+1)); else
    FAIL=$((FAIL+1))
    FAILURES+=("[admin-consumption-${seen%%:*}] the suite stub did not receive the bootstrap admin value the fake Secret holds for '${seen%%:*}'")
  fi
done
assert_absent "admin-secret-never-echoed-stdout" "$FIXTURE_ADMIN_SECRET" "$(cat "$OUT")"
assert_absent "admin-secret-never-echoed-stderr" "$FIXTURE_ADMIN_SECRET" "$(cat "$ERR")"
assert_absent "admin-secret-not-in-devloop-tmp"  "$FIXTURE_ADMIN_SECRET" "$(grep -rl -- "$FIXTURE_ADMIN_SECRET" "${WORK}/devloop-tmp" 2>/dev/null || true)"
reset_case

# (A2) LANE: the bootstrap admin credential cannot be read → bootstrap-admin-secret-missing,
#      exit 2, decided in Phase 1h BEFORE anything is provisioned: no organization is created
#      and neither suite runs. One token for every shape of "unavailable".
#      A value holding a line break (a Secret made from a file ending in a newline) is one
#      of those shapes: $(...) would strip it and export one byte less than AC hashed.
for variant in absent no-id no-secret empty-secret garbage silent trailing-newline inner-newline; do
  reset_case
  SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB" FAKE_ADMIN_SECRET="$variant"
  run_layer7 "$OUT" "$ERR"
  assert_org_precondition_lane "admin-secret-${variant}" "bootstrap-admin-secret-missing"
  assert_no_marker "admin-secret-${variant}-no-provision" "$MARKERS" 'ran.setup-sh'
  assert_status    "admin-secret-${variant}-names-secret" "dark-tower/ac-bootstrap-admin" "$(cat "$ERR")"
  assert_absent    "admin-secret-${variant}-never-echoed" "$FIXTURE_ADMIN_SECRET" "$(cat "$OUT" "$ERR")"
done
reset_case
# DRIFT: the Secret's name has three homes — the provisioner that creates it, the Kind
# overlay that mounts it into AC, and the reader layer7.sh and deploy.sh share
# (infra/kind/scripts/lib/ac-clients.sh). They must agree.
__admin_name_l7="$(sed -n 's/^AC_BOOTSTRAP_ADMIN_SECRET="\(.*\)"$/\1/p' "$AC_CLIENTS_LIB")"
__admin_name_prov="$(sed -n 's/^AC_BOOTSTRAP_ADMIN_SECRET_NAME="\(.*\)"$/\1/p' "${REPO_ROOT}/infra/kind/scripts/provision.sh")"
__admin_names_overlay="$(sed -n 's/^ *name: \(ac-bootstrap-admin.*\|.*bootstrap.*\)$/\1/p' "${REPO_ROOT}/infra/kubernetes/overlays/kind/services/ac-service/statefulset-bootstrap-admin-patch.yaml" | sort -u | tr '\n' ' ')"
assert_status "admin-secret-name-layer7-nonempty" "ac-" "$__admin_name_l7"
assert_status "admin-secret-name-provision-agrees" "x${__admin_name_l7}x" "x${__admin_name_prov}x"
assert_status "admin-secret-name-overlay-agrees" "x${__admin_name_l7} x" "x${__admin_names_overlay}x"
# The absent case relays kubectl's own cause.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_ADMIN_SECRET=absent
run_layer7 "$OUT" "$ERR"
assert_status "admin-secret-absent-cause" "NotFound" "$(cat "$ERR")"
reset_case

# (E1) EPHEMERAL SWEEP — ZERO REVOKED: AC is asked (an admin token, then the sweep, with the
#      issued bearer), the count is logged, and both suites run. Nothing but those two
#      requests is sent: layer7 selects no client itself.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit   "ephemeral-zero-exit0" 0 "$RC"
assert_rc     "ephemeral-zero-exactly-token-then-sweep" 0 "$([[ "$(tr '\n' ' ' < "$AC_CALLS" 2>/dev/null)" == "POST /api/v1/auth/service/token POST /api/v1/admin/clients/revoke-ephemeral " ]] && echo 0 || echo "1 ($(tr '\n' ' ' < "$AC_CALLS" 2>/dev/null))")"
assert_status "ephemeral-zero-count-logged" "Layer7: AC revoked 0 ephemeral service client(s) left active by earlier runs" "$(cat "$ERR")"
assert_status "ephemeral-zero-step-timed" "STEP=revoke-ephemeral-clients" "$(cat "$OUT" "$ERR")"
assert_marker "ephemeral-zero-env-suite-ran" "$MARKERS" 'ran.env-suite'
assert_marker "ephemeral-zero-browser-suite-ran" "$MARKERS" 'ran.browser-suite'
# The phase runs AFTER the org probe (AC has answered).
assert_marker "ephemeral-zero-after-org-probe" "$MARKERS" 'ran.org-probe'
# Secret discipline: the admin secret reached AC on STDIN (positive control) and neither it nor
# the issued token is in any argv, stdout, stderr or DEVLOOP_TMP file.
assert_status "ephemeral-secret-sent-on-stdin" "\"client_secret\":\"${FIXTURE_ADMIN_SECRET}\"" "$(cat "$AC_BODIES" 2>/dev/null)"
assert_absent "ephemeral-secret-not-in-argv" "$FIXTURE_ADMIN_SECRET" "$(cat "$AC_ARGV" 2>/dev/null)"
assert_absent "ephemeral-token-not-in-argv" "$FIXTURE_ADMIN_TOKEN" "$(cat "$AC_ARGV" 2>/dev/null)"
assert_absent "ephemeral-token-never-echoed" "$FIXTURE_ADMIN_TOKEN" "$(cat "$OUT" "$ERR")"
assert_absent "ephemeral-secret-never-echoed" "$FIXTURE_ADMIN_SECRET" "$(cat "$OUT" "$ERR")"
assert_absent "ephemeral-secret-not-in-devloop-tmp" "$FIXTURE_ADMIN_SECRET" "$(grep -rl -- "$FIXTURE_ADMIN_SECRET" "${WORK}/devloop-tmp" 2>/dev/null || true)"
reset_case

# (E2) N REVOKED: the count AC answers is the count logged; the suites run.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB" FAKE_AC_REVOKED=17
run_layer7 "$OUT" "$ERR"
assert_exit   "ephemeral-n-exit0" 0 "$RC"
assert_status "ephemeral-n-count-logged" "Layer7: AC revoked 17 ephemeral service client(s) left active by earlier runs" "$(cat "$ERR")"
assert_marker "ephemeral-n-env-suite-ran" "$MARKERS" 'ran.env-suite'
assert_marker "ephemeral-n-browser-suite-ran" "$MARKERS" 'ran.browser-suite'
reset_case

# (E3) LANE: every way the sweep cannot finish → ephemeral-clients-not-revoked, exit 2, no
#      suite. No admin token (401); AC unreachable (curl exit 7); the sweep refused (403, 500)
#      or unknown to the deployed AC (404); an answer that is not a count (never read as
#      "nothing to revoke").
for c in 'token-401|FAKE_AC_TOKEN_CODE=401|POST /api/v1/auth/service/token: HTTP 401' \
         'ac-unreachable|FAKE_AC_CURL_RC=7|POST /api/v1/auth/service/token: no HTTP response' \
         'sweep-403|FAKE_AC_SWEEP_CODE=403|POST /api/v1/admin/clients/revoke-ephemeral: HTTP 403' \
         'sweep-500|FAKE_AC_SWEEP_CODE=500|POST /api/v1/admin/clients/revoke-ephemeral: HTTP 500' \
         'sweep-404|FAKE_AC_SWEEP_CODE=404|POST /api/v1/admin/clients/revoke-ephemeral: HTTP 404' \
         'sweep-no-count|FAKE_AC_SWEEP_BODY={"deleted":true}|but the body is not {"revoked": <count>}' \
         'sweep-count-not-a-number|FAKE_AC_SWEEP_BODY={"revoked":"all"}|but the body is not {"revoked": <count>}' \
         'sweep-negative-count|FAKE_AC_SWEEP_BODY={"revoked":-1}|but the body is not {"revoked": <count>}'; do
  IFS='|' read -r cname cenv cwant <<<"$c"
  reset_case
  SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
  export "${cenv?}"
  run_layer7 "$OUT" "$ERR"
  assert_org_precondition_lane "ephemeral-${cname}" "ephemeral-clients-not-revoked"
  assert_status "ephemeral-${cname}-cause" "$cwant" "$(cat "$ERR")"
  assert_absent "ephemeral-${cname}-no-count-logged" "Layer7: AC revoked" "$(cat "$ERR")"
  assert_absent "ephemeral-${cname}-secret-never-echoed" "$FIXTURE_ADMIN_SECRET" "$(cat "$OUT" "$ERR")"
  assert_absent "ephemeral-${cname}-token-never-echoed" "$FIXTURE_ADMIN_TOKEN" "$(cat "$OUT" "$ERR")"
done
reset_case

# (P6) LANE: the provisioning call exceeds its budget → org-provision-timeout.
#      A REAL `timeout` expiry (budget 1s, stub sleeps 3s), not a stub returning 124 directly:
#      that also pins that the bounded-call wrapper is actually present. Deterministic — the
#      stub cannot finish early. Before this budget existed a wedged `kubectl exec … psql`
#      hung the devloop with no lane at all, and under run-story hung the whole story.
reset_case
SOCK="$PRESENT_SOCK"
export ENVCMD="$SUITE_STUB" PROVISION_TIMEOUT=1 FAKE_PROVISION_SLEEP=3
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-timeout" "org-provision-timeout"
reset_case

# (P7) LANE: setup.sh exits non-zero → org-provision-failed.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROVISION_RC=1
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-failed" "org-provision-failed"
reset_case

# (P8) LANE: setup.sh exits ZERO but emits no `PROVISIONED_ORG ` line → still
#      org-provision-failed. The positive-match, fail-closed half of the same token, and the
#      one an exit-code-only check would wave straight through. setup.sh interleaves
#      log_step/log_info on stdout, so there is no "last line" to trust and absence of the
#      token must count as failure.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROVISION_TOKEN=0
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-no-token-line" "org-provision-failed"
# The distinguishing evidence: setup.sh DID run and DID exit 0 — this is not the P7 path.
assert_marker "org-no-token-line-setup-ran" "$MARKERS" 'ran.setup-sh'
reset_case

# (P9) LANE: AC not answering /health → ac-unreachable, ordered BEFORE the org probe.
#      The separation is the point: "AC is down" and "the org is not there" are different
#      operator actions, and collapsing them into one token would send someone hunting a
#      provisioning fault that does not exist.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_AC_READY=0
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-ac-unreachable" "ac-unreachable"
# Ordering proof: the org-resolution probe was never reached, so its result cannot be the
# thing being reported.
assert_no_marker "org-ac-unreachable-probe-not-reached" "$MARKERS" 'ran.org-probe'
reset_case

# (P9b, ADR-0041) AC serves TLS only. The helper's ports.json still carries the ADDRESS with
#      whatever scheme the helper wrote (the fixture says http://ac:8082); layer7 applies the
#      scheme the TREE knows, dials that address and verifies the AC SERVICE — for its own
#      probes, and the suites get the https address.
reset_case; rm -f "${WORK}/org-probe.argv"
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit   "ac-tls-exit0" 0 "$RC"
assert_status "ac-tls-suite-gets-the-https-address" "https://ac:8082" "$(cat "${WORK}/seen-env-test-ac-url" 2>/dev/null)"
assert_status "gc-tls-suite-gets-the-https-address" "https://gc:8080" "$(cat "${WORK}/seen-env-test-gc-url" 2>/dev/null)"
assert_status "ac-tls-probe-verifies-the-service" "--connect-to ac-service.dark-tower.svc.cluster.local:8082:ac:8082 https://ac-service.dark-tower.svc.cluster.local:8082/api/v1/auth/user/token" "$(cat "${WORK}/org-probe.argv" 2>/dev/null)"
assert_status "ac-tls-probe-has-the-bundle" "--cacert /dev/fd/" "$(cat "${WORK}/org-probe.argv" 2>/dev/null)"
if grep -qE -- '(^| )(-k|--insecure)( |$)' "${WORK}/org-probe.argv" 2>/dev/null; then
  FAIL=$((FAIL+1)); FAILURES+=("[ac-tls-probe-never-unverified] the AC probe was run with verification off")
else PASS=$((PASS+1)); fi
reset_case

# (P9c) No CA bundle: nothing can be asked of AC. Its OWN token, before the health probe —
#      not ac-unreachable (AC may be perfectly healthy), and no unverified request is made.
reset_case; rm -f "${WORK}/org-probe.argv"
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_CA_BUNDLE=absent
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "ac-tls-no-bundle" "internal-ca-bundle-unreadable"
assert_status "ac-tls-no-bundle-names-it" "could not read the internal CA bundle (ConfigMap dark-tower/internal-ca-bundle, key ca-bundle.pem)" "$(cat "$ERR")"
assert_no_marker "ac-tls-no-bundle-probe-not-reached" "$MARKERS" 'ran.org-probe'
reset_case

# (P10) LANE: AC healthy but returns 404 for the new subdomain's Host →
#       org-provision-unverified. 404 means AC's org_extraction fell through
#       organizations::get_by_subdomain's `WHERE subdomain = $1 AND is_active = true`, i.e.
#       provisioning reported success and the row is not usable. A provisioning fault, not a
#       flake — re-running cannot change it, which is why it is its own token.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=404
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-unverified" "org-provision-unverified"
assert_marker "org-unverified-probe-ran" "$MARKERS" 'ran.org-probe'
reset_case

# (P10b-d) LANE: every probe outcome that is NEITHER 401 nor 404 → ac-unreachable, NOT
#          org-provision-unverified. These three pin the discrimination P10 depends on: without
#          them a future `!= 401 → org-provision-unverified` simplification restores the bug
#          with the suite still green (measured — the branches had zero coverage).
#
#          Each of these once told the operator "this is a PROVISIONING fault, not a flake —
#          re-running will not change it" and sent them to inspect a row that was fine.

# 000 — curl transport failure or the probe's own --max-time 10 expiry. THE reachable one: the
# probe is a POST with its own budget, and /health passing milliseconds earlier does not bound
# the token path's latency (/health does not touch the database; this endpoint does).
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=000
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-no-response" "ac-unreachable"
assert_status "org-probe-no-response-cause" "NO HTTP RESPONSE" "$(cat "$ERR")"
# The claim that must NOT appear: this is precisely the wrong instruction for a timeout.
assert_absent "org-probe-no-response-not-blamed-on-provisioning" \
  "re-running will not change it" "$(cat "$ERR")"
reset_case

# 503 — AC answered but failed internally. org_extraction returns 404 when an org does not
# resolve, so a 5xx says nothing about the row.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=503
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-5xx" "ac-unreachable"
assert_status "org-probe-5xx-cause" "failed INTERNALLY" "$(cat "$ERR")"
reset_case

# 429 — NOT reachable from this probe today (issue_user_token's limiter is inside
# `if let Some(ref u) = user`, token_service.rs:226-246, and a non-existent email never reaches
# it; the other 429 sources are the service-credential and registration paths). There is
# deliberately no dedicated 429 ARM in layer7.sh — a branch that cannot fire is the dead-code
# defect this story refused to commit for the two dead REASON tokens. This case pins that the
# CATCH-ALL covers it anyway, which is what preserves the forward-compatible fail-safe: if AC
# ever gains an IP or endpoint limiter, it lands on the operator lane naming the code rather
# than as a phantom provisioning fault.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=429
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-rate-limited" "ac-unreachable"
assert_marker "org-probe-rate-limited-probe-ran" "$MARKERS" 'ran.org-probe'
assert_status "org-probe-rate-limited-cause" "no AC limiter counts this request today" "$(cat "$ERR")"
reset_case

# 200 — the "should be impossible" code, and the one non-401 status that gets its OWN lane
# (@security F4, @operations Gate 3). AC ANSWERED and authenticated an account that cannot
# exist, so `ac-unreachable` — whose cause line closes "AC simply could not be asked" — would be
# false in the most load-bearing way available. This case therefore pins the SPLIT, not the
# catch-all: 2xx must NOT land on ac-unreachable.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=200
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-unexpected-200" "ac-auth-bypass-signature"
assert_status "org-probe-unexpected-200-cause" "authentication-bypass signature" "$(cat "$ERR")"
# The two claims that must NOT appear: re-running is never the response to a bypass signature,
# and this lane must not inherit ac-unreachable's "could not be asked" framing. Without these
# the case passes on a message that says the opposite of what it should.
assert_absent "org-probe-unexpected-200-not-framed-as-unreachable" \
  "AC simply could not be asked" "$(cat "$ERR")"
assert_absent "org-probe-unexpected-200-not-told-to-rerun" \
  "re-running Layer 7 is a reasonable action" "$(cat "$ERR")"
reset_case

# 204 — the arm is the GLOB `2??`, NOT an equality on 200. A single 200 case cannot tell those
# apart, and an `== "200"` regression would silently reroute every OTHER 2xx into
# `ac-unreachable` — filing an authentication-bypass signature under a token that says the
# service could not be reached and tells the operator to re-run. That is the exact
# misattribution @security F4 split this lane to prevent, surviving in the one status nobody
# thought to try.
# (Driven by the 201 case below — @test and @security wrote this case concurrently at Gate 3
# and the duplicate 204 was collapsed into it rather than left as two spellings of one
# assertion. The reasoning is kept here because it is the longer form.)

# 302 — THE CATCH-ALL IS A GENUINE DEFAULT rather than an enumeration of the codes someone
# happened to think of. The 200 case carried this property until the 2xx lane split took it
# away, and nothing else replaced it: 000, 5xx and 429 all hit NAMED `case` arms, so with 200
# gone every remaining probe case matched an arm by name and deleting the `*)` default would
# have red'd nothing. Restored here on a code that matches no arm.
#
# Recorded rather than quietly re-pointed, because the mechanism generalises: a lane split can
# silently drop a property the split case was pinning WITHOUT any test being deleted or any
# assertion turning red. The suite stays green and the coverage is simply gone — the same
# vacuous-pass class as the `*) exit 0` catch-all this file already fixed, one level up.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=302
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-unexpected-302" "ac-unreachable"
assert_status "org-probe-unexpected-302-cause" "the unexpected status 302" "$(cat "$ERR")"
reset_case

# 201 — the SECOND 2xx, pinning that the lane is a PATTERN (2??) and not an equality test on
# 200. A bypass that returns 201 is the same finding; an `== "200"` arm would file it under
# ac-unreachable and tell the operator to re-run.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" FAKE_PROBE_CODE=201
run_layer7 "$OUT" "$ERR"
assert_org_precondition_lane "org-probe-unexpected-201" "ac-auth-bypass-signature"
reset_case

# NO CASES for `helper-verb-unsupported` or `org-provision-helper-busy`, deliberately. Those
# were Design-A (dev-cluster helper verb) tokens for stale-helper / write-mutex conditions that
# CANNOT occur here: Phase 1h makes no socket call at all. A test for an unreachable failure
# mode is drift in the same way a missing test is, and worse — it documents a lane that does
# not exist and will be cited as evidence the lane was considered.

# (P11) GENERATOR — called directly on the sourced helper, the way :446-451/:461 already call
#       __dev_cluster_setup / __wait_http_ready. Structural assertions only.
#
#       COLLISION ARITHMETIC (why there is no 1000-draw statistical case): with a k-draw
#       birthday bound P ≈ k²/2^(2n) for an n-bit suffix, an 8-hex (32-bit) suffix gives
#       P ≈ 1000²/2^33 ≈ 1.2e-4 — roughly one unattributable red per 8500 runs, in a file that
#       runs on EVERY devloop and CI run, under ADR-0028's zero-retry policy. That is a test
#       that manufactures the flake class it exists to prevent. Resolved twice over: the suffix
#       is 16 hex (64 bits, `od -N8`), giving ≈ 1000²/2^65 ≈ 2.7e-14, AND the statistical
#       assertion is replaced by the structural ones below. Two-draws-distinct costs nothing
#       and cannot flake at that bound; the end-to-end distinctness property is pinned by P1.
gen1=$( source "$LAYER7" >/dev/null 2>&1; set +e; __generate_org_subdomain )
gen2=$( source "$LAYER7" >/dev/null 2>&1; set +e; __generate_org_subdomain )
# Shape: the `e2e-` prefix (which is ALSO what makes a collision with `devtest`/`demo`
# impossible by construction) plus exactly 16 lowercase hex characters. Anchored: an
# unanchored match would accept a longer value with a valid prefix.
if [[ "$gen1" =~ ^e2e-[0-9a-f]{16}$ ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-generator-shape] __generate_org_subdomain produced '${gen1}', expected e2e- followed by exactly 16 chars from [0-9a-f]")
fi
assert_exit "org-generator-length-20" 20 "${#gen1}"
if [[ "$gen1" != "$gen2" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-generator-two-draws-distinct] two consecutive draws returned the same value ('${gen1}') — the generator is not drawing fresh entropy")
fi
# ENTROPY SOURCE, asserted structurally on the source text. A behavioural test cannot tell
# /dev/urandom from a seeded PRNG, but the distinction is exactly what matters: a predictable
# source (PID, $RANDOM, second-resolution time) collides with a concurrent devloop or a fast
# re-run, which reintroduces the cross-run org reuse R-7 removes.
if grep -q '/dev/urandom' "$LAYER7"; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-generator-urandom-source] layer7.sh no longer reads /dev/urandom — the subdomain suffix must not come from \$RANDOM, the PID or the clock")
fi
# `od -An -tx1 -N8` reads EXACTLY 8 bytes and exits. The idiomatic
# `tr -dc 'a-z0-9' </dev/urandom | head -c N` is a landmine under this script's
# `set -euo pipefail`: head closes the pipe, tr takes SIGPIPE (measured rc 141), pipefail
# propagates and set -e kills layer7.sh with NO STATUS line and NO lane.
if grep -q 'od -An -tx1 -N8 /dev/urandom' "$LAYER7"; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-generator-od-form] the generator no longer uses 'od -An -tx1 -N8 /dev/urandom'; a 'tr -dc … | head -c N' pipeline takes SIGPIPE under pipefail and exits layer7.sh with no lane")
fi

# (P11b) STATIC: the generator's locale pin is present. Mirrors setup.test.sh's
#        `provision-locale-pin` case and exists for the same reason — a harness cannot prove a
#        script pins its own locale, because the harness's own locale is whatever it inherits.
#        Bracket ranges in a bash regex are collation-dependent, so an unpinned `[0-9a-f]{16}`
#        LOOKS structural without being so. Not exploitable today (the input is `od -tx1`
#        output, ASCII by construction) — but that is PROVENANCE, and this postcondition exists
#        precisely because "valid by construction" can silently stop holding. A check that
#        catches provenance breaking must not itself be environment-dependent. Asserted
#        textually so it cannot be deleted as apparently-redundant. (@security F1)
#        EXTRACTOR SCOPED TO THE FUNCTION BODY AND TO STATEMENT LINES ONLY. The first version
#        of this case was `grep -A6 -F '__generate_org_subdomain() {' | grep -c 'local LC_ALL=C'`
#        and it asserted on a COMMENT: the pin sits ~9 lines below the opener behind its own
#        docstring, outside the -A6 window, while the docstring's own prose cites
#        "`local LC_ALL=C` above `subdomain_re`" and satisfied the count. Measured — deleting
#        the real statement left the suite at 182/0. A fixed -A<n> window is a line-count
#        coupling to a docstring, and the `^[[:space:]]*local LC_ALL=C$` anchor is what makes a
#        prose mention of the control stop counting as the control.
gen_locale_pin="$(awk '
  /^__generate_org_subdomain\(\) \{/            { f=1 }
  f && /^[[:space:]]*local LC_ALL=C$/           { c++ }
  f && /^\}$/                                   { exit }
  END                                           { print c+0 }
' "$LAYER7")"
if [[ "$gen_locale_pin" -ge 1 ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-generator-locale-pin] __generate_org_subdomain no longer pins 'local LC_ALL=C', so its [0-9a-f] postcondition becomes collation-dependent and stops meaning ASCII")
fi

# (P12) NON-REGRESSION: max_participants_per_meeting stays the schema default of 100.
#       Grounded SOLELY on setup.sh's INSERT column list not naming the column — that is the
#       whole mechanism. GC computes LEAST($6, o.max_participants_per_meeting)
#       (gc-service/src/repositories/meetings.rs), so an INSERT that set the column to
#       anything lower would SILENTLY cap the response and red
#       crates/env-tests/tests/23_meeting_creation.rs:116 with a message pointing nowhere near
#       the cause. Static, textual and cheap; the live assertion stays where it already is.
#       EXTRACTOR SCOPED TO provision_run_org AND MATCHED ON A PREFIX, NOT ON THE FULL COLUMN
#       LIST. The first version of this case matched
#       `^INSERT INTO organizations \(subdomain, display_name, plan_tier, max_concurrent_meetings\)$`
#       and then asserted the forbidden column was absent from what it matched — a TAUTOLOGY.
#       Adding the column removes the line from the match set instead of showing up in it, so
#       the regression this case exists to catch was invisible BY CONSTRUCTION. It was doubly
#       blind: the pattern also matched seed_test_data's byte-identical column list at
#       setup.sh:709, so whichever site was mutated, the other stayed behind as a clean witness
#       and even the zero-match extractor guard never fired. Measured: mutating
#       provision_run_org's INSERT alone left the suite at 182/0; mutating seed_test_data's
#       alone, 182/0; only mutating BOTH red anything, and then it red the extractor guard
#       rather than the column assertion. The prefix match is what keeps a widened column list
#       INSIDE the haystack, and the function scope is what makes the case about the right
#       INSERT. setup.test.sh's `provision-happy-omits-max-participants` had it right — it reads
#       the SQL the psql stub actually received — which is why this slip was survivable.
SETUP_REAL="${REPO_ROOT}/infra/kind/scripts/setup.sh"
provision_insert="$(awk '
  /^provision_run_org\(\) \{/          { f=1 }
  f && /^INSERT INTO organizations /   { print }
  f && /^\}$/                          { exit }
' "$SETUP_REAL")"
if [[ -n "$provision_insert" ]]; then PASS=$((PASS+1)); else
  FAIL=$((FAIL+1))
  FAILURES+=("[org-insert-column-list-extractor] could not find the organizations INSERT column list in setup.sh — this case is VACUOUS until the extractor is repaired (a zero-match grep that then finds no forbidden column would pass trivially)")
fi
assert_absent "org-insert-omits-max-participants" "max_participants_per_meeting" "$provision_insert"

# =============================================================================================
# === Self-heal (Phase-1e cluster-unhealthy → __self_heal_cluster) — Deltas 1 & 2, R3-final ====
# =============================================================================================
# Reached whenever __wait_cluster_ready times out at the health-confirm gate (run_layer7 pins
# DEVLOOP_HEALTH_BUDGET=0). FAKE_PODS_HEALTHY=false makes __cluster_ready fail so the self-heal
# runs; the classification then keys on FAKE_APISERVER_REACHABLE. The fake `dev-cluster
# recreate`/`restore-kubeconfig` verbs replay FAKE_RECREATE_OUTCOME/FAKE_RESTORE_OUTCOME and (on
# a success outcome) flip a `$MARKERS/healthy` file so the shell's re-verify sees health.

# Recreate append-counter (lines = invocations). Absent ⇒ 0.
__recreate_count() { local c; c=$(wc -l < "${MARKERS}/recreate.count" 2>/dev/null || echo 0); echo "${c//[[:space:]]/}"; }

# (SH1) apiserver-unreachable → recreate fires EXACTLY once → re-verify green → recovered → OK.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=recreated ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_status "sh1-case"        "SELF_HEAL CASE=apiserver-unreachable ACTION=recreate" "$(cat "$ERR")"
assert_status "sh1-helper-line" "SELF_HEAL HELPER_OUTCOME=recreated ATTEMPT=1/1" "$(cat "$ERR")"
assert_status "sh1-result"      "SELF_HEAL RESULT=recovered ACTION=recreate ATTEMPT=1/1 EVIDENCE=${WORK}/devloop-tmp/self-heal-evidence-" "$(cat "$ERR")"
assert_marker "sh1-recreate-ran"  "$MARKERS" "recreate.count"
assert_exit   "sh1-recreate-once" 1 "$(__recreate_count)"
assert_exit   "sh1-exit0"       0 "$RC"
assert_status "sh1-ok"          "STATUS=OK" "$(cat "$OUT")"
reset_case

# (SH2) kubeconfig-stale → restore-kubeconfig → recovered. A7 flip: initially-not-ready so the
# self-heal runs, then the self-heal's own probe sees pods healthy + apiserver reachable.
# FLIP_AFTER=2 = top-liveness(1) + Phase-1e poll(1) (Phase 1a/1b — provision, deploy — make no
# status call since ADR-0038 step 3); the self-heal classification poll (3rd) then reads
# healthy ⇒ kubeconfig-stale.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=reachable \
  FAKE_PODS_FLIP_AFTER=2 FAKE_RESTORE_OUTCOME=restored ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_status "sh2-case"      "SELF_HEAL CASE=kubeconfig-stale ACTION=restore-kubeconfig" "$(cat "$ERR")"
assert_status "sh2-recovered" "SELF_HEAL RESULT=recovered ACTION=restore-kubeconfig" "$(cat "$ERR")"
assert_marker    "sh2-restore-ran"   "$MARKERS" "restore.count"
assert_no_marker "sh2-no-recreate"   "$MARKERS" "recreate.count"
assert_exit   "sh2-exit0"     0 "$RC"
reset_case

# (SH3) recreate re-verify FAILS (helper claimed recreated, cluster still sick) → escalate loud.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=recreated FAKE_RECREATE_NO_FLIP=1
run_layer7 "$OUT" "$ERR"
assert_status "sh3-case"    "SELF_HEAL CASE=apiserver-unreachable ACTION=recreate" "$(cat "$ERR")"
assert_status "sh3-failed"  "SELF_HEAL RESULT=failed ACTION=recreate" "$(cat "$ERR")"
assert_status "sh3-detail"  "DETAIL=recreate-failed" "$(cat "$ERR")"
assert_status "sh3-token"   "REASON=cluster-self-heal-failed" "$(cat "$OUT")"
assert_status "sh3-banner"  "PRECONDITION_FAILURE:" "$(cat "$ERR")"
assert_exit   "sh3-once"    1 "$(__recreate_count)"
assert_exit   "sh3-exit2"   2 "$RC"
assert_no_marker "sh3-no-suite" "$MARKERS" "ran.env-suite"
reset_case

# (SH4) rollout-wedged (apiserver LISTENING but pods not ready) → bare cluster-unhealthy, NO recreate.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=reachable
run_layer7 "$OUT" "$ERR"
assert_status    "sh4-case"      "SELF_HEAL CASE=rollout-wedged ACTION=none" "$(cat "$ERR")"
assert_status    "sh4-unhealthy" "REASON=cluster-unhealthy" "$(cat "$OUT")"
assert_no_marker "sh4-no-recreate" "$MARKERS" "recreate.count"
assert_no_marker "sh4-no-restore"  "$MARKERS" "restore.count"
assert_exit      "sh4-exit2"     2 "$RC"
reset_case

# (SH5) probe-inconclusive (reachable=unknown) → fail closed, NO destroy on either verb.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unknown
run_layer7 "$OUT" "$ERR"
assert_status    "sh5-case"   "SELF_HEAL CASE=probe-inconclusive ACTION=none" "$(cat "$ERR")"
assert_status    "sh5-token"  "REASON=cluster-self-heal-probe-inconclusive" "$(cat "$OUT")"
assert_no_marker "sh5-no-recreate" "$MARKERS" "recreate.count"
assert_no_marker "sh5-no-restore"  "$MARKERS" "restore.count"
assert_exit      "sh5-exit2"  2 "$RC"
reset_case

# (SH6) recreate REFUSED by the host re-confirm (cluster alive) → probe-inconclusive, ATTEMPT=0/1.
# The refusal DETAIL routing (recreate-refused-cluster-alive → probe-inconclusive, NOT
# self-heal-failed) is the shell half; the Rust cmd_recreate gate tests prove no destroy happens.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=recreate-refused-cluster-alive FAKE_RECREATE_ATTEMPT=0/1
run_layer7 "$OUT" "$ERR"
assert_status "sh6-detail"  "DETAIL=recreate-refused-cluster-alive" "$(cat "$ERR")"
assert_status "sh6-attempt" "ATTEMPT=0/1 EVIDENCE=none DETAIL=recreate-refused-cluster-alive" "$(cat "$ERR")"
assert_status "sh6-token"   "REASON=cluster-self-heal-probe-inconclusive" "$(cat "$OUT")"
assert_exit   "sh6-exit2"   2 "$RC"
reset_case

# (SH6b) recreate REFUSED-INDETERMINATE (host couldn't determine — runtime down) → probe-inconclusive,
# ATTEMPT=0/1, and the fix text points at the container RUNTIME, not the kubeconfig (Security F2).
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=recreate-refused-inconclusive FAKE_RECREATE_ATTEMPT=0/1
run_layer7 "$OUT" "$ERR"
assert_status "sh6b-attempt" "ATTEMPT=0/1 EVIDENCE=none DETAIL=recreate-refused-inconclusive" "$(cat "$ERR")"
assert_status "sh6b-token"   "REASON=cluster-self-heal-probe-inconclusive" "$(cat "$OUT")"
assert_status "sh6b-runtime" "HOST CONTAINER RUNTIME" "$(cat "$ERR")"
assert_exit   "sh6b-exit2"   2 "$RC"
reset_case

# (SH6c) DRIFT DETECTOR: the helper reports a HELPER_OUTCOME the shell has no arm for → loud
# cluster-self-heal-failed with DETAIL=recreate-unrecognized-outcome (dry-F2), NOT a silent
# misclassification as recreate-failed. Symmetric with capture-failed:unrecognized-reason.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=some-future-variant-the-shell-does-not-know
run_layer7 "$OUT" "$ERR"
assert_status "sh6c-detail" "DETAIL=recreate-unrecognized-outcome" "$(cat "$ERR")"
assert_status "sh6c-names"  "some-future-variant-the-shell-does-not-know" "$(cat "$ERR")"
assert_status "sh6c-token"  "REASON=cluster-self-heal-failed" "$(cat "$OUT")"
assert_exit   "sh6c-exit2"  2 "$RC"
reset_case

# (SH7) recreate ALREADY-ATTEMPTED this helper lifetime (bound spent) → escalate, ATTEMPT=1/1.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_RECREATE_OUTCOME=recreate-already-attempted-this-helper-lifetime FAKE_RECREATE_ATTEMPT=1/1
run_layer7 "$OUT" "$ERR"
assert_status "sh7-detail"  "DETAIL=recreate-already-attempted-this-helper-lifetime" "$(cat "$ERR")"
# One combined needle (symmetric with SH6) proves ATTEMPT/EVIDENCE/DETAIL are CO-LOCATED on
# one line — the designated guard for the compare_exchange placement.
assert_status "sh7-attempt" "ATTEMPT=1/1 EVIDENCE=none DETAIL=recreate-already-attempted-this-helper-lifetime" "$(cat "$ERR")"
assert_status "sh7-token"   "REASON=cluster-self-heal-failed" "$(cat "$OUT")"
assert_exit   "sh7-exit2"   2 "$RC"
reset_case

# (SH8) restore-failed → escalate cluster-self-heal-failed. Reach kubeconfig-stale via the flip,
# then the restore verb reports restore-failed.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=reachable \
  FAKE_PODS_FLIP_AFTER=2 FAKE_RESTORE_OUTCOME=restore-failed
run_layer7 "$OUT" "$ERR"
assert_status "sh8-case"   "SELF_HEAL CASE=kubeconfig-stale ACTION=restore-kubeconfig" "$(cat "$ERR")"
assert_status "sh8-detail" "DETAIL=restore-failed" "$(cat "$ERR")"
assert_status "sh8-token"  "REASON=cluster-self-heal-failed" "$(cat "$OUT")"
assert_marker "sh8-restore-ran" "$MARKERS" "restore.count"
assert_exit   "sh8-exit2"  2 "$RC"
reset_case

# (SH9) ABSENCE-ROUTING: `Cluster exists: false` routes to CASE=apiserver-unreachable → recreate.
# This proves ROUTING ONLY — that dispatch row 1's `Cluster exists: false` OR-clause reaches the
# verb — NOT license: the fake recreate replays FAKE_RECREATE_OUTCOME and does not model the
# host-side two-armed gate. The LICENSE proof (cluster_already_exists()==Ok(false) proceeds,
# ==Err refuses) lives in the Rust cmd_recreate unit tests; do NOT cut those as "redundant" with
# this green shell case.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_CLUSTER_EXISTS=false FAKE_PODS_HEALTHY=false \
  FAKE_APISERVER_REACHABLE=unknown FAKE_RECREATE_OUTCOME=recreated ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_status "sh9-case"      "SELF_HEAL CASE=apiserver-unreachable ACTION=recreate" "$(cat "$ERR")"
assert_status "sh9-recovered" "SELF_HEAL RESULT=recovered ACTION=recreate" "$(cat "$ERR")"
assert_marker "sh9-recreate-ran" "$MARKERS" "recreate.count"
assert_exit   "sh9-exit0"     0 "$RC"
reset_case

# (SH10) helper-unreachable AT THE SELF-HEAL via a REAL timeout(124): the self-heal's
# `timeout`-wrapped `dev-cluster status` times out (proves the wrapper exists). NOTE a plain
# rc≠0 status is caught EARLIER by the top liveness gate (the dead-socket case above), so the
# self-heal's helper-unreachable arm is only reachable via a mid-run timeout — which is exactly
# what this pins. STATUS_TIMEOUT=1 + FAKE_STATUS_SLEEP=2 ⇒ the wrapped probe hits rc 124.
reset_case
SOCK="$PRESENT_SOCK"; export FAKE_PODS_HEALTHY=false FAKE_APISERVER_REACHABLE=unreachable \
  FAKE_STATUS_SLEEP=2 STATUS_TIMEOUT=1
run_layer7 "$OUT" "$ERR"
assert_status    "sh10-case"   "SELF_HEAL CASE=helper-unreachable ACTION=none" "$(cat "$ERR")"
assert_status    "sh10-token"  "REASON=helper-unreachable" "$(cat "$OUT")"
assert_no_marker "sh10-no-recreate" "$MARKERS" "recreate.count"
assert_exit      "sh10-exit2"  2 "$RC"
reset_case

# === SEAM SYMMETRY: both branches of the DEVLOOP_TEST block define the SAME variable set ======
# STATIC analysis of layer7.sh, not an execution case — which is the whole point. layer7.test.sh
# runs exclusively under DEVLOOP_TEST=1, so every flow case above takes the branch where the seam
# variables ARE bound. The file is therefore structurally INCAPABLE of catching a variable that
# was added to the test half and forgotten in the production `else` half: the suite goes green
# while every production run dies with `<VAR>: unbound variable` under `set -euo pipefail` — a
# bare non-zero exit with NO STATUS line and NO lane. That happened for real in this diff
# (SETUP_SH + ORG_PROBE, caught in review by @security, not by this suite).
#
# Same vacuous-pass class as the `*) exit 0` catch-all above, but living in the seam MECHANISM
# rather than in a case — so no gated case could ever fix it. A set-equality assertion covers
# every seam at once, including the next one someone adds, and subsumes the per-seam inertness
# pattern at :222-234 (which pins DEVLOOP_HELPER_SOCKET alone).
#
# SCOPE (@test ruling): this fixes the site THIS diff widened. The `DEVLOOP_TEST` sentinel idiom
# is NOT layer7-specific — scripts/workflow/run-story.sh, scripts/layer-all.sh,
# scripts/lang/_audit_gate.sh and scripts/audit-suppressions-check.sh all carry one (three with
# an `else`). A guard parsing bash branch structure across all four is a new guard with real
# surface, owned by whoever owns the seam convention; those four paths are named in docs/TODO.md
# so the class is picked up rather than re-discovered.
seam_vars_in_branch() {  # $1 = 'test' | 'prod'; echoes the sorted variable names
  awk -v want="$1" '
    /^if \[\[ "\$\{DEVLOOP_TEST:-\}" == "1" \]\]; then$/ { br="test"; next }
    br=="test" && /^else$/                               { br="prod"; next }
    (br=="test" || br=="prod") && /^fi$/                 { br=""; exit }
    br==want && /^[[:space:]]+[A-Z_][A-Z0-9_]*=/ {
      line=$0; sub(/^[[:space:]]+/,"",line); sub(/=.*/,"",line); print line
    }
  ' "$LAYER7" | sort -u
}
seam_test="$(seam_vars_in_branch test)"
seam_prod="$(seam_vars_in_branch prod)"
# Guard against the extractor itself silently matching nothing (the bug this case exists to stop,
# reappearing inside the case). Both branches must be non-empty before the comparison means anything.
if [[ -z "$seam_test" || -z "$seam_prod" ]]; then
  FAIL=$((FAIL+1)); FAILURES+=("[seam-symmetry-extractor] extracted no variables from one or both DEVLOOP_TEST branches of layer7.sh — the awk branch matcher has drifted from the file's structure; this case is vacuous until fixed")
elif [[ "$seam_test" == "$seam_prod" ]]; then
  PASS=$((PASS+1))
else
  FAIL=$((FAIL+1))
  FAILURES+=("[seam-symmetry] layer7.sh's DEVLOOP_TEST branches define DIFFERENT variable sets — a variable bound only in the test half aborts every PRODUCTION run with 'unbound variable' under set -u, with no STATUS line and no lane. Only in test half: [$(comm -23 <(printf '%s\n' "$seam_test") <(printf '%s\n' "$seam_prod") | tr '\n' ' ')] Only in prod half: [$(comm -13 <(printf '%s\n' "$seam_test") <(printf '%s\n' "$seam_prod") | tr '\n' ' ')]")
fi

# === Test runners never stop at the first failure (user ruling, ADR-0038 devloop 2) ===========
# ONE place pins it for every layer's test runner: a run that stops at the first red hides every
# later failure, so a fix-and-rerun loop pays one full run PER failure. (layer-all.sh's
# cross-LAYER interactive fail-fast is a different, intentional mechanism and is not covered.)
#   - cargo (Rust L4 doctests): cargo test STOPS at the first failing test binary by
#     default, so the invocation must carry --no-fail-fast.
#   - L7 env-tests: layer7.sh runs one binary per cargo invocation and its loop never stops
#     early — pinned by BEHAVIOUR above (red-unit-/budget-later-binaries-still-run).
#   - cargo-nextest (Rust L4): fail-fast by default too; the ONE home of its policy is the
#     `layer4` profile in .config/nextest.toml, which must say `fail-fast = false`, and the
#     L4 invocation must select that profile.
#   - nx run-many + vitest (TS L4) and Playwright (L7 browser): run everything by default; pin
#     that no bail / max-failures option is introduced.
RUST_TEST_SH="${REPO_ROOT}/scripts/lang/rust/test.sh"
TS_TEST_SH="${REPO_ROOT}/scripts/lang/ts/test.sh"
PW_CONFIG="${REPO_ROOT}/packages/web-app/playwright.config.ts"
code_of() { grep -vE '^[[:space:]]*(#|//)' "$1"; }
NEXTEST_TOML="${REPO_ROOT}/.config/nextest.toml"
assert_status "no-fail-fast-rust-l4-doctest" 'cargo test --doc --no-fail-fast' "$(code_of "$RUST_TEST_SH" | grep 'run_and_emit "cargo-doctest"')"
assert_status "no-fail-fast-rust-l4-nextest-profile" 'cargo nextest run --profile layer4' "$(code_of "$RUST_TEST_SH" | grep 'run_and_emit "cargo-nextest"')"
assert_status "no-fail-fast-nextest-layer4-profile" 'fail-fast = false' "$(code_of "$NEXTEST_TOML" | sed -n '/^\[profile\.layer4\]/,/^\[/p')"
# ADR-0028 zero-retry: a flaky test must red, never retry to green. Pinned at the one home of
# the runner policy, and no `--retries` may be added at the call site.
assert_status "zero-retries-nextest-layer4-profile" 'retries = 0' "$(code_of "$NEXTEST_TOML" | sed -n '/^\[profile\.layer4\]/,/^\[/p')"
assert_rc "zero-retries-no-cli-override" 0 "$(code_of "$RUST_TEST_SH" | grep -qE -- '--retries|NEXTEST_RETRIES' && echo 1 || echo 0)"
assert_status "env-tests-l7-real-command" 'base=(cargo test -p env-tests --features all)' "$(code_of "$LAYER7")"
# ... and the test executables are run directly, never through a per-binary `cargo test`
# (cargo's build lock / a mid-run rebuild must not be billed to a binary's budget).
assert_absent "env-tests-l7-no-per-binary-cargo" '--test "' "$(code_of "$LAYER7")"
# Non-vacuous: each file actually carries the runner being pinned.
assert_status "runner-present-ts-l4" 'nx run-many -t test:unit' "$(code_of "$TS_TEST_SH")"
assert_status "runner-present-pw-l7" 'defineConfig' "$(code_of "$PW_CONFIG")"
for f in "$TS_TEST_SH" "$LAYER7"; do
  for flag in --nxBail --nx-bail --bail --max-failures; do
    assert_absent "no-bail-${flag#--}-${f##*/}" "$flag" "$(code_of "$f")"
  done
done
for f in "$PW_CONFIG" "${REPO_ROOT}"/packages/*/vitest*.config.ts "${REPO_ROOT}"/packages/*/vitest.config.*.ts; do
  [[ -f "$f" ]] || continue
  assert_absent "no-maxfailures-${f#"${REPO_ROOT}"/}" "maxFailures" "$(code_of "$f")"
  assert_absent "no-bail-config-${f#"${REPO_ROOT}"/}" "bail:" "$(code_of "$f")"
done

# === Suite selector — DEVLOOP_LAYER7_SUITE (layer7.sh header §SUITE SELECTOR) =================
# CI may run Layer 7 one suite per job, each job on its own cluster (never both suites
# concurrently on one cluster — see the header). These cases pin: the default is unchanged; a
# subset is VISIBLE (a leading `subset-<suite>-only` STATUS that the LAYER= line inherits) and
# skips ONLY the unselected suite's Phase-1 preconditions and run; outside CI it is refused; an
# unknown value is refused; and the subset OK can never out-rank the CI clean skip.
DUMP_FILE="${WORK}/devloop-tmp/layer-7-media-codec-profile.env"
# The last STATUS= line on stdout is the lifecycle's own layer summary.
last_status() { grep '^STATUS=' "$1" | tail -n1; }

# (S1) DEFAULT UNCHANGED: no selector -> both suites run, both suites' Phase-1 steps run, and
#      no subset token / LAYER7_SUITE note is emitted anywhere.
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
rm -f "$DUMP_FILE"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-default-exit0"            0 "$RC"
assert_marker    "sel-default-env-ran"          "$MARKERS" "ran.env-suite"
assert_marker    "sel-default-browser-ran"      "$MARKERS" "ran.browser-suite"
assert_status    "sel-default-env-status"       "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_status    "sel-default-browser-status"   "STATUS=OK REASON=browser-e2e-passed" "$(cat "$OUT")"
assert_status    "sel-default-1g-ran"           "STEP=browser-e2e-preconditions" "$(cat "$ERR")"
assert_absent    "sel-default-no-1i"            "STEP=mh-grpc-forwards" "$(cat "$ERR")"
assert_rc        "sel-default-profile-dumped"   0 "$([[ -s "$DUMP_FILE" ]] && echo 0 || echo 1)"
assert_absent    "sel-default-no-subset-token"  "subset-" "$(cat "$OUT")"
assert_absent    "sel-default-no-suite-note"    "LAYER7_SUITE" "$(cat "$ERR")"
reset_case

# (S2) env-tests ONLY (CI): visible subset token FIRST, env suite runs, browser suite does not,
#      and the browser-only Phase-1g preconditions do NOT fire — both are broken here (incomplete
#      fingerprints, no Chromium), which would be PRECONDITION_FAILURE on a default run.
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=env-tests ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB" \
  FP_JSON="$INCOMPLETE_FP" PW_DIR="$EMPTY_PW_DIR"
rm -f "$DUMP_FILE"  # DEVLOOP_TMP persists across cases: a dump from an earlier case would make the absence check vacuous
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-env-exit0"                0 "$RC"
assert_rc        "sel-env-subset-first"         0 "$([[ "$(grep -m1 '^STATUS=' "$OUT")" == "STATUS=OK REASON=subset-env-tests-only" ]] && echo 0 || echo "1 ($(grep -m1 '^STATUS=' "$OUT"))")"
assert_status    "sel-env-env-passed"           "STATUS=OK REASON=env-tests-passed" "$(cat "$OUT")"
assert_absent    "sel-env-no-browser-status"    "REASON=browser-e2e" "$(cat "$OUT")"
assert_marker    "sel-env-env-ran"              "$MARKERS" "ran.env-suite"
assert_no_marker "sel-env-browser-not-run"      "$MARKERS" "ran.browser-suite"
assert_status    "sel-env-layer-line-names-it"  "RESULT=OK REASON=subset-env-tests-only" "$(grep '^LAYER=7 START=' "$ERR")"
assert_status    "sel-env-stderr-note"          "LAYER7_SUITE=env-tests" "$(cat "$ERR")"
assert_absent    "sel-env-1g-not-run"           "STEP=browser-e2e-preconditions" "$(cat "$ERR")"
assert_rc        "sel-env-no-profile-dump"      0 "$([[ ! -e "$DUMP_FILE" ]] && echo 0 || echo 1)"
assert_absent    "sel-env-no-1i"                "STEP=mh-grpc-forwards" "$(cat "$ERR")"
assert_absent    "sel-env-no-after-pass-note"   "browser-e2e-not-run:" "$(cat "$ERR")"
reset_case

# (S3) env-tests ONLY, red suite -> FAIL env-tests-failed (exit 1); the subset token does not
#      soften it.
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=env-tests ENVCMD="false"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-env-red-exit1"            1 "$RC"
assert_status    "sel-env-red-status"           "STATUS=FAIL REASON=env-tests-failed" "$(cat "$OUT")"
assert_status    "sel-env-red-summary"          "STATUS=FAIL REASON=layer7-summary" "$(last_status "$OUT")"
reset_case

# (S4) env-tests ONLY still requires EVERY shared precondition the env suite needs (health,
#      observability).
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=env-tests ENVCMD="$SUITE_STUB" FAKE_PROM_READY=0
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-env-needs-prom-exit2"     2 "$RC"
assert_status    "sel-env-needs-prom-token"     "REASON=observability-prometheus-not-ready" "$(cat "$OUT")"
reset_case

# (S5) browser-e2e ONLY (CI): the browser suite runs with no Rust result to gate it, the env
#      suite does not.
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=browser-e2e ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
rm -f "${WORK}/seen-e2e-subdomain"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-browser-exit0"            0 "$RC"
assert_rc        "sel-browser-subset-first"     0 "$([[ "$(grep -m1 '^STATUS=' "$OUT")" == "STATUS=OK REASON=subset-browser-e2e-only" ]] && echo 0 || echo "1 ($(grep -m1 '^STATUS=' "$OUT"))")"
assert_status    "sel-browser-passed"           "STATUS=OK REASON=browser-e2e-passed" "$(cat "$OUT")"
assert_absent    "sel-browser-no-env-status"    "REASON=env-tests" "$(cat "$OUT")"
assert_marker    "sel-browser-ran"              "$MARKERS" "ran.browser-suite"
assert_no_marker "sel-browser-env-not-run"      "$MARKERS" "ran.env-suite"
assert_status    "sel-browser-1g-ran"           "STEP=browser-e2e-preconditions" "$(cat "$ERR")"
assert_status    "sel-browser-org-exported"     "e2e-" "$(cat "${WORK}/seen-e2e-subdomain" 2>/dev/null)"
assert_status    "sel-browser-layer-line"       "RESULT=OK REASON=subset-browser-e2e-only" "$(grep '^LAYER=7 START=' "$ERR")"
reset_case

# (S6) browser-e2e ONLY still requires its own Phase-1g preconditions, and a red browser suite
#      is FAIL browser-e2e-failed.
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=browser-e2e PW_DIR="$EMPTY_PW_DIR"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-browser-needs-pw-exit2"   2 "$RC"
assert_status    "sel-browser-needs-pw-token"   "REASON=playwright-browser-missing" "$(cat "$OUT")"
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=browser-e2e FP_JSON="$INCOMPLETE_FP"
run_layer7 "$OUT" "$ERR"
assert_status    "sel-browser-needs-certs-token" "REASON=dev-certs-missing" "$(cat "$OUT")"
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL=browser-e2e BROWSER_CMD="false"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-browser-red-exit1"        1 "$RC"
assert_status    "sel-browser-red-status"       "STATUS=FAIL REASON=browser-e2e-failed" "$(cat "$OUT")"
reset_case

# (S7) REFUSED OUTSIDE CI — and inside an attesting (DEVLOOP_FMT_CHECK_ONLY) run even under
#      CI: PRECONDITION_FAILURE layer7-suite-outside-ci, exit 2, BEFORE any cluster work.
for sel in env-tests browser-e2e; do
  reset_case
  SOCK="$PRESENT_SOCK"; export SUITE_SEL="$sel" ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
  run_layer7 "$OUT" "$ERR"
  assert_exit      "sel-local-${sel}-exit2"       2 "$RC"
  assert_status    "sel-local-${sel}-token"       "STATUS=PRECONDITION_FAILURE REASON=layer7-suite-outside-ci" "$(cat "$OUT")"
  assert_no_marker "sel-local-${sel}-no-cluster"  "$MARKERS" "dc.calls"
  assert_no_marker "sel-local-${sel}-no-suite"    "$MARKERS" "ran.*-suite"
done
reset_case
SOCK="$PRESENT_SOCK"; export CI_FLAG=true FMT_CHECK_ONLY=1 SUITE_SEL=env-tests ENVCMD="$SUITE_STUB"
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-attesting-exit2"          2 "$RC"
assert_status    "sel-attesting-token"          "REASON=layer7-suite-outside-ci" "$(cat "$OUT")"
assert_no_marker "sel-attesting-no-cluster"     "$MARKERS" "dc.calls"
reset_case

# (S8) AN UNKNOWN VALUE FAILS LOUDLY (never a silent "run both" or "run none"), before any
#      cluster work — including the plausible-looking list and case variants.
for bad in bogus all "env-tests,browser-e2e" Env-Tests " env-tests"; do
  reset_case
  SOCK="$PRESENT_SOCK"; export CI_FLAG=true SUITE_SEL="$bad" ENVCMD="$SUITE_STUB" BROWSER_CMD="$BROWSER_STUB"
  run_layer7 "$OUT" "$ERR"
  lbl="${bad//[^a-zA-Z0-9]/_}"
  assert_exit      "sel-invalid-${lbl}-exit2"      2 "$RC"
  assert_status    "sel-invalid-${lbl}-token"      "STATUS=PRECONDITION_FAILURE REASON=layer7-suite-invalid" "$(cat "$OUT")"
  assert_no_marker "sel-invalid-${lbl}-no-cluster" "$MARKERS" "dc.calls"
  assert_no_marker "sel-invalid-${lbl}-no-suite"   "$MARKERS" "ran.*-suite"
done
reset_case

# (S9) The subset OK must NEVER out-rank the CI clean skip: CI + no cluster + a selector is
#      still SKIPPED-NO-CLUSTER (exit 0) with no subset STATUS line (OK ranks above the skip,
#      so emitting it before the gate would turn every no-cluster CI run into a fake OK).
reset_case
SOCK="$ABSENT_SOCK"; export CI_FLAG=true SUITE_SEL=env-tests
run_layer7 "$OUT" "$ERR"
assert_exit      "sel-skip-exit0"               0 "$RC"
assert_status    "sel-skip-summary"             "STATUS=SKIPPED-NO-CLUSTER REASON=layer7-summary" "$(last_status "$OUT")"
assert_absent    "sel-skip-no-subset-ok"        "subset-" "$(cat "$OUT")"
reset_case

# (S10) ONE HOME for the suite list: the selector validates against lang/_common.sh's
#       LAYER7_SUITES (never a private copy), and the subset tokens are derived from it.
# shellcheck disable=SC2016  # a literal code needle, deliberately unexpanded
assert_status "sel-validates-against-ssot"  'layer7_suite_known "$sel"' "$(code_of "$LAYER7")"
# shellcheck disable=SC2016  # a literal code needle, deliberately unexpanded
assert_status "sel-token-derived"           'emit_status OK "subset-${__LAYER7_SUITE}-only"' "$(code_of "$LAYER7")"
assert_absent "sel-no-private-suite-list"   'LAYER7_SUITES=(' "$(code_of "$LAYER7")"

# === Per-suite wall-clock defaults: ONE home, one pinned restatement ==========================
# scripts/layer7.sh owns DEVLOOP_ENV_TEST_TIMEOUT / DEVLOOP_ENV_TEST_BINARY_BUDGET /
# DEVLOOP_BROWSER_E2E_TIMEOUT defaults; the
# devloop-validation runbook (§6.7) restates them for operators. Drift guard: the restatement
# must name exactly the script's values (a raised budget with a stale runbook misleads triage).
RUNBOOK_DV="${REPO_ROOT}/docs/runbooks/devloop-validation.md"
env_test_default="$(code_of "$LAYER7" | sed -nE 's/^ENV_TEST_TIMEOUT="\$\{DEVLOOP_ENV_TEST_TIMEOUT:-([0-9]+)\}"$/\1/p')"
browser_default="$(code_of "$LAYER7" | sed -nE 's/^BROWSER_E2E_TIMEOUT="\$\{DEVLOOP_BROWSER_E2E_TIMEOUT:-([0-9]+)\}"$/\1/p')"
# Non-vacuous: both defaults were actually extracted.
assert_rc "env-test-timeout-default-extracted" 1 "$([[ "$env_test_default" =~ ^[0-9]+$ ]] && echo 1 || echo 0)"
assert_rc "browser-timeout-default-extracted" 1 "$([[ "$browser_default" =~ ^[0-9]+$ ]] && echo 1 || echo 0)"
binary_budget_default="$(code_of "$LAYER7" | sed -nE 's/^ENV_TEST_BINARY_BUDGET="\$\{DEVLOOP_ENV_TEST_BINARY_BUDGET:-([0-9]+)\}"$/\1/p')"
assert_rc "env-test-binary-budget-default-extracted" 1 "$([[ "$binary_budget_default" =~ ^[0-9]+$ ]] && echo 1 || echo 0)"
assert_status "runbook-env-test-binary-budget-default" "\`DEVLOOP_ENV_TEST_BINARY_BUDGET\` default ${binary_budget_default}s" "$(cat "$RUNBOOK_DV")"
assert_status "runbook-env-test-timeout-default" "\`DEVLOOP_ENV_TEST_TIMEOUT\` default ${env_test_default}s" "$(cat "$RUNBOOK_DV")"
assert_status "runbook-browser-timeout-default" "\`DEVLOOP_BROWSER_E2E_TIMEOUT\` default ${browser_default}s" "$(cat "$RUNBOOK_DV")"

# === Browser suite runs through the Nx task graph (codegen dependency) ========================
# The generated `packages/sdk-core/src/proto/**` is gitignored; only an nx invocation honours the
# web-app `test:e2e` target's `dependsOn: proto-gen:codegen`. A `pnpm --filter … test:e2e` run on a
# clean checkout failed on a missing `_pb.js` (CI spike on a fresh runner). Pin both halves: the
# call site goes through nx, and the target it names still declares the dependency (and is never
# cached — a live-cluster suite replayed from cache would be a green that tested nothing).
WEB_APP_PROJECT_JSON="${REPO_ROOT}/packages/web-app/project.json"
assert_status "browser-e2e-via-nx" \
  'browser_cmd=(pnpm exec nx run web-app:test:e2e "$NX_PIPELINE_OUTPUT_STYLE")' "$(code_of "$LAYER7")"
assert_absent "browser-e2e-no-pnpm-filter-bypass" 'pnpm --filter @darktower/web-app test:e2e' "$(code_of "$LAYER7")"
# Same contract for the opt-in capacity-evidence run (it shares playwright.config.ts's harness).
for tgt in test:e2e test:capacity-evidence; do
  assert_status "browser-target-codegen-dep-${tgt#test:}" 'codegen-dep-ok cache-off' "$(python3 -c '
import json, sys
t = json.load(open(sys.argv[1]))["targets"][sys.argv[2]]
dep = {"projects": ["proto-gen"], "target": "codegen"} in t.get("dependsOn", [])
print(("codegen-dep-ok" if dep else "codegen-dep-MISSING") + (" cache-off" if t.get("cache") is False else " cache-NOT-off"))
' "$WEB_APP_PROJECT_JSON" "$tgt")"
done

# === Lifecycle normal-end mark at each deliberate exit (devloop 2026-11-21-killed-run-gate2-pass) ===
# layer7.sh calls layer_lifecycle_done at its three deliberate `exit 0` sites and after
# __layer7_main; a missing call renders the layer STATUS=UNKNOWN REASON=layer-incomplete (exit
# 2). One named case per site, each pinning the lifecycle's OWN summary line (the last STATUS=),
# so deleting any one call reds exactly its case.
reset_case
SOCK="$ABSENT_SOCK"; export CI_FLAG=true
run_layer7 "$OUT" "$ERR"
assert_status "l7-done-skipped-no-cluster" "STATUS=SKIPPED-NO-CLUSTER REASON=layer7-summary" "$(last_status "$OUT")"
assert_exit   "l7-done-skipped-no-cluster-exit" 0 "$RC"
reset_case
SOCK="$ABSENT_SOCK"
run_layer7 "$OUT" "$ERR"
assert_status "l7-done-precondition-fail" "STATUS=PRECONDITION_FAILURE REASON=layer7-summary" "$(last_status "$OUT")"
assert_exit   "l7-done-precondition-fail-exit" 2 "$RC"
run_cluster_failure provision "PROVISION_FAILED REASON=step-failed STEP=kind-create"
assert_status "l7-done-implementer-fail" "STATUS=FAIL REASON=layer7-summary" "$(last_status "$OUT")"
assert_exit   "l7-done-implementer-fail-exit" 1 "$RC"
reset_case
SOCK="$PRESENT_SOCK"; export ENVCMD="true"
run_layer7 "$OUT" "$ERR"
assert_status "l7-done-normal-end" "STATUS=OK REASON=layer7-summary" "$(last_status "$OUT")"
assert_exit   "l7-done-normal-end-exit" 0 "$RC"
reset_case

report_results "scripts/layer7.test.sh"
