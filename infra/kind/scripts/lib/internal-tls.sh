#!/usr/bin/env bash
#
# internal-tls.sh — how HOST-SIDE tooling talks to an internal service over TLS
# (ADR-0041 §2, §4). Sourced, never executed.
#
# A host-side client reaches a service through a forwarded address (a kind
# hostPort, a port-forward): `https://127.0.0.1:8443`. The service's certificate
# does not name that address — it names the SERVICE
# (`ac-service.dark-tower.svc.cluster.local`). So the client follows the same
# rule as an in-cluster client dialling a pod IP: DIAL the address, VERIFY the
# service. Verification is never switched off and there is no `localhost` SAN.
#
# With curl that is: the URL names the service, `--connect-to` supplies the
# address, `--cacert` is the internal CA bundle. This file is the one home of
# that translation, of the bundle's location in the cluster and of the service
# names host tooling expects.
#
# Usage:
#   internal_tls_expect "https://127.0.0.1:8443" "${AC_TLS_NAME}"   # once per address
#   internal_tls_plan "https://127.0.0.1:8443/health"                # per request
#     -> INTERNAL_TLS_URL, INTERNAL_TLS_CONNECT_TO (empty for a non-https URL)
#   internal_ca_bundle_pem                                           # -> INTERNAL_CA_BUNDLE_PEM
#
# These set variables and so must NOT be called in a command substitution.
# kubectl is the caller's: the array INTERNAL_TLS_KUBECTL if set, else
# `${KUBECTL:-kubectl}` (which may carry a --context argument).

# Sourced more than once (directly, and through lib/ac-clients.sh): the state
# below must survive a second source, so everything after this line runs once.
[[ -z "${__INTERNAL_TLS_SH_LOADED:-}" ]] || return 0
__INTERNAL_TLS_SH_LOADED=1

# The CA bundle trust-manager publishes (infra/kubernetes/overlays/kind/internal-pki/bundle.yaml).
INTERNAL_CA_NAMESPACE="dark-tower"
INTERNAL_CA_CONFIGMAP="internal-ca-bundle"
INTERNAL_CA_KEY="ca-bundle.pem"

# The DNS name each service's certificate is verified for. One per service
# class, added in the ADR-0041 row that puts the service on TLS.
# The same name is written once per client language (crates/env-tests/src/cluster.rs,
# packages/web-app/vite/internalTls.ts) and in the Prometheus scrape job;
# scripts/setup.test.sh fails if they or the service's certificate disagree.
AC_TLS_NAME="ac-service.dark-tower.svc.cluster.local"
GC_TLS_NAME="gc-service.dark-tower.svc.cluster.local"
MC_TLS_NAME="mc-service.dark-tower.svc.cluster.local"
MH_TLS_NAME="mh-service.dark-tower.svc.cluster.local"
PROMETHEUS_TLS_NAME="prometheus.dark-tower-observability.svc.cluster.local"
GRAFANA_TLS_NAME="grafana.dark-tower-observability.svc.cluster.local"
LOKI_TLS_NAME="loki.dark-tower-observability.svc.cluster.local"

# "<host>:<port>" of a forwarded address -> the service name expected there.
declare -gA INTERNAL_TLS_EXPECT=()
INTERNAL_CA_BUNDLE_PEM=""
INTERNAL_TLS_URL=""
INTERNAL_TLS_CONNECT_TO=""
INTERNAL_TLS_FAULT=""

# "<host>:<port>" of an http(s) URL, or nothing if it has no explicit port.
__internal_tls_authority() {
    local rest="${1#*://}"
    rest="${rest%%/*}"
    # Always status 0 (prints nothing when there is no port): a caller assigns
    # from this under `set -e` and reports the missing port itself.
    [[ "${rest}" != *:* ]] || printf '%s' "${rest}"
}

# Declare which service answers at a forwarded https address.
#   internal_tls_expect <address url> <service DNS name>
internal_tls_expect() {
    local authority
    authority="$(__internal_tls_authority "$1")"
    if [[ "$1" != https://* || -z "${authority}" || -z "${2:-}" ]]; then
        echo "internal_tls_expect: need an https://host:port address and a service name (got '$1' '${2:-}')" >&2
        return 2
    fi
    INTERNAL_TLS_EXPECT["${authority}"]="$2"
}

# Fetch the internal CA bundle into INTERNAL_CA_BUNDLE_PEM (once per process).
# Returns 1 with INTERNAL_TLS_FAULT set when it cannot be read or is empty.
internal_ca_bundle_pem() {
    [[ -z "${INTERNAL_CA_BUNDLE_PEM}" ]] || return 0
    local pem
    local -a kubectl
    if [[ -n "${INTERNAL_TLS_KUBECTL[*]:-}" ]]; then
        kubectl=("${INTERNAL_TLS_KUBECTL[@]}")
    else
        IFS=' ' read -r -a kubectl <<< "${KUBECTL:-kubectl}"
    fi
    if ! pem="$("${kubectl[@]}" get configmap "${INTERNAL_CA_CONFIGMAP}" -n "${INTERNAL_CA_NAMESPACE}" \
        -o "jsonpath={.data.${INTERNAL_CA_KEY//./\\.}}" 2>/dev/null)" || [[ "${pem}" != *"BEGIN CERTIFICATE"* ]]; then
        INTERNAL_TLS_FAULT="could not read the internal CA bundle (ConfigMap ${INTERNAL_CA_NAMESPACE}/${INTERNAL_CA_CONFIGMAP}, key ${INTERNAL_CA_KEY})"
        return 1
    fi
    INTERNAL_CA_BUNDLE_PEM="${pem}"
}

# Plan one request. For an https URL: INTERNAL_TLS_URL names the expected service
# and INTERNAL_TLS_CONNECT_TO is curl's --connect-to value; the bundle is loaded.
# For any other URL: INTERNAL_TLS_URL is the URL unchanged and
# INTERNAL_TLS_CONNECT_TO is empty. Returns 1 with INTERNAL_TLS_FAULT set when an
# https address has no expected service (never guessed) or the bundle is unreadable.
#   internal_tls_plan <url>
internal_tls_plan() {
    local url="$1" authority name
    INTERNAL_TLS_URL="${url}" INTERNAL_TLS_CONNECT_TO="" INTERNAL_TLS_FAULT=""
    [[ "${url}" == https://* ]] || return 0
    authority="$(__internal_tls_authority "${url}")"
    # Checked before the lookup: an empty key is a bad array subscript.
    name=""
    [[ -z "${authority}" ]] || name="${INTERNAL_TLS_EXPECT[${authority}]:-}"
    if [[ -z "${authority}" || -z "${name}" ]]; then
        INTERNAL_TLS_FAULT="no expected service name is declared for ${authority:-${url}} (internal_tls_expect)"
        return 1
    fi
    internal_ca_bundle_pem || return 1
    local port="${authority##*:}" rest="${url#https://}"
    INTERNAL_TLS_CONNECT_TO="${name}:${port}:${authority}"
    INTERNAL_TLS_URL="https://${name}:${port}${rest#"${authority}"}"
}

# curl against an internal service: verified for the expected service when the
# URL is https, unchanged otherwise. The curl command is the caller's array
# INTERNAL_TLS_CURL (default `curl`), so a test seam can swap it.
#   internal_tls_curl <url> [curl args...]      (stdin passes through)
# Returns curl's status; 2 with a line on stderr when the request cannot be planned.
internal_tls_curl() {
    local url="$1"
    shift
    local -a cmd=("${INTERNAL_TLS_CURL[@]:-curl}")
    if ! internal_tls_plan "${url}"; then
        echo "internal_tls_curl: ${INTERNAL_TLS_FAULT}" >&2
        return 2
    fi
    if [[ -n "${INTERNAL_TLS_CONNECT_TO}" ]]; then
        "${cmd[@]}" "$@" --cacert <(printf '%s\n' "${INTERNAL_CA_BUNDLE_PEM}") \
            --connect-to "${INTERNAL_TLS_CONNECT_TO}" "${INTERNAL_TLS_URL}"
    else
        "${cmd[@]}" "$@" "${url}"
    fi
}
