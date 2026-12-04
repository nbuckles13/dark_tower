#!/bin/bash
#
# iterate.sh - Telepresence-based local development for Dark Tower services
#
# This script allows you to run a service locally while connected to the kind cluster.
# Traffic that would go to the in-cluster service is routed to your local process.
#
# Usage: ./scripts/dev/iterate.sh <service>
#
# Services:
#   ac  - Auth Controller (port 8082)
#   gc  - Global Controller (port 8080)  [future]
#   mc  - Meeting Controller (port 8081) [future]
#   mh  - Media Handler (port 8083)      [future]
#

set -euo pipefail

# Logging (lib/common.sh is definitions-only).
# shellcheck source=lib/common.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/common.sh"

# Service configuration: key="statefulset:binary:port"
declare -A SERVICES=(
    ["ac"]="ac-service:auth-controller:8082"
    ["gc"]="gc-service:gc-service:8080"
    ["mc"]="mc-service:mc-service:8081"
    ["mh"]="mh-service:mh-service:8083"
)

NAMESPACE="dark-tower"
ORIGINAL_REPLICAS=2
STATEFULSET=""
BINARY=""
PORT=""
TELEPRESENCE_CONNECTED=false
# Seconds past the workload's terminationGracePeriodSeconds to wait for its pods
# to be gone after scale-to-0 (kubelet teardown after the grace expires).
POD_TEARDOWN_MARGIN_SECONDS=30

# Find project root (where Cargo.toml lives)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"

usage() {
    echo "Usage: $0 <service>"
    echo ""
    echo "Run a Dark Tower service locally while connected to the kind cluster."
    echo "Traffic to the in-cluster service is routed to your local process."
    echo ""
    echo "Services:"
    echo "  ac  - Auth Controller (port 8082)"
    echo "  gc  - Global Controller (port 8080)  [skeleton]"
    echo "  mc  - Meeting Controller (port 8081) [skeleton]"
    echo "  mh  - Media Handler (port 8083)      [skeleton]"
    echo ""
    echo "Example:"
    echo "  $0 ac"
    echo ""
    echo "Prerequisites:"
    echo "  1. kind cluster running: ./infra/kind/scripts/setup.sh"
    echo "  2. Telepresence CLI installed: https://www.telepresence.io/docs/latest/install/"
    echo ""
    exit 1
}

cleanup() {
    local exit_code=$?
    [[ -z "${INTERNAL_TLS_DIR}" ]] || rm -rf "${INTERNAL_TLS_DIR}"
    echo ""
    log_step "Cleaning up..."

    # Leave telepresence intercept if connected
    if [[ "${TELEPRESENCE_CONNECTED}" == "true" ]]; then
        log_info "Leaving Telepresence intercept..."
        telepresence leave "${STATEFULSET}" 2>/dev/null || true
        telepresence quit 2>/dev/null || true
    fi

    # Scale statefulset back up
    if [[ -n "${STATEFULSET}" ]]; then
        log_info "Scaling ${STATEFULSET} back to ${ORIGINAL_REPLICAS} replicas..."
        kubectl scale statefulset/"${STATEFULSET}" -n "${NAMESPACE}" --replicas="${ORIGINAL_REPLICAS}" 2>/dev/null || true

        # Wait briefly for pods to start
        sleep 2
        log_info "Cluster state restored."
    fi

    if [[ ${exit_code} -eq 0 ]]; then
        log_info "Cleanup complete."
    else
        log_warn "Exited with code ${exit_code}. Cluster state has been restored."
    fi
}

check_iterate_prerequisites() {
    log_step "Checking prerequisites..."

    # Check telepresence CLI
    if ! command -v telepresence &> /dev/null; then
        log_error "Telepresence CLI not installed."
        echo ""
        echo "Install Telepresence from: https://www.telepresence.io/docs/latest/install/"
        echo ""
        echo "Quick install (Linux):"
        echo "  curl -fsSL https://app.getambassador.io/download/tel2/linux/amd64/latest/telepresence -o /tmp/telepresence"
        echo "  sudo install -m 755 /tmp/telepresence /usr/local/bin/telepresence"
        echo ""
        exit 1
    fi

    # Check kubectl
    if ! command -v kubectl &> /dev/null; then
        log_error "kubectl not installed."
        exit 1
    fi

    # Check kind cluster is running
    if ! kubectl cluster-info &> /dev/null; then
        log_error "Cannot connect to Kubernetes cluster."
        echo ""
        echo "Make sure the kind cluster is running:"
        echo "  ./infra/kind/scripts/setup.sh"
        echo ""
        exit 1
    fi

    # Check statefulset exists
    if ! kubectl get statefulset/"${STATEFULSET}" -n "${NAMESPACE}" &> /dev/null; then
        log_error "StatefulSet ${STATEFULSET} not found in namespace ${NAMESPACE}."
        echo ""
        echo "Make sure AC service is deployed:"
        echo "  ./infra/kind/scripts/setup.sh"
        echo ""
        exit 1
    fi

    log_info "Prerequisites OK."
}

# ADR-0041: a host-run service is the same service class as the pods it stands
# in for, so it serves the class's certificate and trusts the same CA bundle.
# Both are copied out of the cluster into a private temp directory (removed on
# exit) and the path keys every service reads are pointed at them, overriding
# the in-pod mount paths from config.env.
INTERNAL_TLS_DIR=""
load_internal_tls_material() {
    INTERNAL_TLS_DIR="$(mktemp -d "${TMPDIR:-/tmp}/dt-internal-tls.XXXXXX")"
    chmod 700 "${INTERNAL_TLS_DIR}"
    local secret="${STATEFULSET}-internal-tls" key
    for key in tls.crt tls.key; do
        if ! (umask 077; kubectl get secret "${secret}" -n "${NAMESPACE}" \
            -o "jsonpath={.data.${key//./\\.}}" | base64 -d > "${INTERNAL_TLS_DIR}/${key}") \
            || [[ ! -s "${INTERNAL_TLS_DIR}/${key}" ]]; then
            log_error "could not read ${key} of Secret ${NAMESPACE}/${secret} (the ${STATEFULSET} internal certificate; ADR-0041)"
            exit 1
        fi
    done
    if ! kubectl get configmap internal-ca-bundle -n "${NAMESPACE}" \
        -o 'jsonpath={.data.ca-bundle\.pem}' > "${INTERNAL_TLS_DIR}/ca-bundle.pem" \
        || [[ ! -s "${INTERNAL_TLS_DIR}/ca-bundle.pem" ]]; then
        log_error "could not read the internal CA bundle (ConfigMap ${NAMESPACE}/internal-ca-bundle; ADR-0041)"
        exit 1
    fi
    export INTERNAL_TLS_CERT_PATH="${INTERNAL_TLS_DIR}/tls.crt"
    export INTERNAL_TLS_KEY_PATH="${INTERNAL_TLS_DIR}/tls.key"
    export INTERNAL_CA_BUNDLE_PATH="${INTERNAL_TLS_DIR}/ca-bundle.pem"
}

# ADR-0041 §3: a host-run service has no pod, so no kubelet-mounted service
# account token. It gets the same thing from the cluster by name: a token for
# the ServiceAccount its pods run as (`kubectl create token`), written beside
# the TLS material and pointed at by the keys the service reads. Valid for 8
# hours (the API server may cap it lower): restart the run when it expires.
#  - AC: its own token and the cluster CA, with which it asks the API server
#    for TokenReviews (`kubernetes.default.svc` resolves through Telepresence).
#  - GC, MC, MH: a token for the audience AC requires, their credential to AC.
load_service_account_material() {
    local token_file="${INTERNAL_TLS_DIR}/service-account-token"
    if [[ -n "${AC_TOKEN_REVIEW_TOKEN_PATH:-}" ]]; then
        if ! (umask 077; kubectl create token "${STATEFULSET}" -n "${NAMESPACE}" --duration 8h > "${token_file}") \
            || [[ ! -s "${token_file}" ]]; then
            log_error "could not create a token for ServiceAccount ${NAMESPACE}/${STATEFULSET} (AC's TokenReview credential; ADR-0041)"
            exit 1
        fi
        if ! kubectl get configmap kube-root-ca.crt -n "${NAMESPACE}" \
            -o 'jsonpath={.data.ca\.crt}' > "${INTERNAL_TLS_DIR}/cluster-ca.crt" \
            || [[ ! -s "${INTERNAL_TLS_DIR}/cluster-ca.crt" ]]; then
            log_error "could not read the cluster CA (ConfigMap ${NAMESPACE}/kube-root-ca.crt; ADR-0041)"
            exit 1
        fi
        export AC_TOKEN_REVIEW_TOKEN_PATH="${token_file}"
        export AC_TOKEN_REVIEW_CA_PATH="${INTERNAL_TLS_DIR}/cluster-ca.crt"
    fi
    if [[ -n "${AC_CLIENT_ASSERTION_PATH:-}" ]]; then
        local audience
        audience="$(sed -nE 's/^AC_CLIENT_ASSERTION_AUDIENCE=(.+)$/\1/p' "${PROJECT_ROOT}/infra/services/ac-service/config.env")"
        if [[ -z "${audience}" ]] || ! (umask 077; kubectl create token "${STATEFULSET}" -n "${NAMESPACE}" \
            --audience "${audience}" --duration 8h > "${token_file}") || [[ ! -s "${token_file}" ]]; then
            log_error "could not create a token for ServiceAccount ${NAMESPACE}/${STATEFULSET} with AC's audience '${audience}' (the service's credential to AC; ADR-0041)"
            exit 1
        fi
        export AC_CLIENT_ASSERTION_PATH="${token_file}"
    fi
}

run_local_service() {
    log_step "Starting local ${BINARY}..."
    echo ""
    log_info "============================================"
    log_info "Telepresence intercept active!"
    log_info "Service: ${BINARY} on port ${PORT}"
    log_info "Press Ctrl+C to stop and restore cluster"
    log_info "============================================"
    echo ""

    # The service's BASE config.env first: every behaviour/topology key is
    # REQUIRED in code (no Rust defaults since the meeting-end-safety devloop),
    # so a local run takes the same values the cluster does; the local
    # overrides below win. A missing file is fatal, never skipped.
    # Keyed by the SERVICE directory (the workload name), not the binary name:
    # AC's binary is `auth-controller`, its directory `ac-service`.
    local base_env="${PROJECT_ROOT}/infra/services/${STATEFULSET}/config.env"
    if [[ ! -f "${base_env}" ]]; then
        log_error "missing ${base_env}: cannot supply ${BINARY}'s required configuration"
        exit 1
    fi
    set -a
    # shellcheck disable=SC1090
    source "${base_env}"
    set +a

    # Export environment variables that the service needs
    local pg_secret="${PROJECT_ROOT}/infra/services/postgres/secret.yaml"
    export DATABASE_URL
    DATABASE_URL="postgresql://$(pg_secret_value POSTGRES_USER "${pg_secret}"):$(pg_secret_value POSTGRES_PASSWORD "${pg_secret}")@localhost:5432/$(pg_secret_value POSTGRES_DB "${pg_secret}")"
    export AC_MASTER_KEY="AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="
    # Distinct from AC_MASTER_KEY (key separation); same value as provision.sh.
    export AC_HASH_SECRET="ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8="
    export RUST_LOG="info,${BINARY//-/_}=debug"
    export BIND_ADDRESS="0.0.0.0:${PORT}"
    load_internal_tls_material
    load_service_account_material
    # Disable drain period for fast local shutdown (production uses 30s)
    export AC_DRAIN_SECONDS=0

    # Note: We use localhost:5432 because port-forward is already set up by setup.sh
    # The in-cluster URL would be postgres.dark-tower.svc.cluster.local but that
    # requires DNS resolution through Telepresence which adds complexity.

    log_info "Environment:"
    log_info "  DATABASE_URL=${DATABASE_URL}"
    log_info "  BIND_ADDRESS=${BIND_ADDRESS}"
    log_info "  RUST_LOG=${RUST_LOG}"
    echo ""

    # Run the service
    cd "${PROJECT_ROOT}"
    cargo run --bin "${BINARY}"
}

main() {
    if [[ $# -lt 1 ]]; then
        usage
    fi

    local SERVICE_KEY="$1"

    # Check if service key is valid
    if [[ ! -v "SERVICES[$SERVICE_KEY]" ]]; then
        log_error "Unknown service: ${SERVICE_KEY}"
        echo ""
        usage
    fi

    # Parse service config
    IFS=':' read -r STATEFULSET BINARY PORT <<< "${SERVICES[$SERVICE_KEY]}"

    echo ""
    log_info "============================================"
    log_info "Dark Tower Local Development"
    log_info "Service: ${BINARY}"
    log_info "============================================"
    echo ""

    # Check prerequisites
    check_iterate_prerequisites

    # Get current replica count for restoration
    ORIGINAL_REPLICAS=$(kubectl get statefulset/"${STATEFULSET}" -n "${NAMESPACE}" -o jsonpath='{.spec.replicas}')
    log_info "Current replicas: ${ORIGINAL_REPLICAS}"

    # Set up cleanup trap
    trap cleanup EXIT INT TERM

    # Kill any existing port-forwards on our port
    log_info "Killing any existing processes on port ${PORT}..."
    fuser -k "${PORT}/tcp" 2>/dev/null || true

    # The wait bound is DERIVED from the workload's own grace period (its one
    # home is the manifest; the apiserver defaults it when unset), plus a margin
    # for the kubelet to finish teardown after the grace expires.
    local grace wait_s remaining
    if ! grace="$(kubectl get statefulset/"${STATEFULSET}" -n "${NAMESPACE}" -o jsonpath='{.spec.template.spec.terminationGracePeriodSeconds}')" \
        || [[ ! "${grace}" =~ ^[0-9]+$ ]]; then
        log_error "Cannot read ${STATEFULSET}'s terminationGracePeriodSeconds (got '${grace}'); check the cluster connection."
        exit 1
    fi
    wait_s=$((grace + POD_TEARDOWN_MARGIN_SECONDS))

    # Scale down in-cluster service
    log_step "Scaling down ${STATEFULSET} in cluster..."
    kubectl scale statefulset/"${STATEFULSET}" -n "${NAMESPACE}" --replicas=0

    # Scaling to 0 deletes the pods GRACEFULLY; wait until they are gone. Never
    # force-delete a pod (`--force`, with or without --grace-period=0): it removes
    # the API object while the process may still run (ADR-0039 §9; enforced for
    # every script by `dt-guard force-delete-ban`).
    log_info "Waiting up to ${wait_s}s for ${STATEFULSET} pods to terminate gracefully..."
    if ! kubectl wait --for=delete pod -l app="${STATEFULSET}" -n "${NAMESPACE}" --timeout="${wait_s}s" 2>/dev/null; then
        # `wait` also fails when no pod matched (already gone); only a pod that is
        # still there is a failure — and a listing that FAILS is not "gone".
        if ! remaining="$(kubectl get pod -l app="${STATEFULSET}" -n "${NAMESPACE}" -o name)"; then
            log_error "Cannot list ${STATEFULSET} pods after the wait failed; check the cluster connection."
            exit 1
        fi
        if [[ -n "${remaining}" ]]; then
            log_error "${STATEFULSET} pods did not terminate within ${wait_s}s (grace ${grace}s + ${POD_TEARDOWN_MARGIN_SECONDS}s); investigate (kubectl describe pod -l app=${STATEFULSET} -n ${NAMESPACE}) — do not force-delete."
            exit 1
        fi
    fi

    # Connect to cluster via Telepresence
    log_step "Connecting to cluster via Telepresence..."
    telepresence connect
    TELEPRESENCE_CONNECTED=true

    # Run the local service
    run_local_service
}

main "$@"
