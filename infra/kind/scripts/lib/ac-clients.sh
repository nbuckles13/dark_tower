# shellcheck shell=bash
#
# AC's admin API on a Kind cluster: how the bootstrap admin credential is read,
# and the calls built on it — a token, an EPHEMERAL client (AC's marker for a
# client made for a bounded job), and the sweep that revokes every ephemeral
# client. DEFINITIONS ONLY (sourcing runs nothing). Sourced by
# infra/kind/scripts/deploy.sh (the removed-MH wait's short-lived client) and
# scripts/layer7.sh (the credential export, and the pre-suite sweep of the
# clients earlier runs left behind).
#
# NOT part of the provision blueprint (ADR-0038 step 3): an edit here must never
# rebuild a cluster. Needs `jq` and `curl`; the caller supplies kubectl.
#
# SECRET DISCIPLINE (every function below): a client secret or a token lives only
# in shell variables. It is never printed, never written to a file, and never an
# argument of an external command — kubectl's stdout is decoded by jq through a
# pipe, request bodies reach curl on stdin, the Authorization header through a
# curl config on a process-substitution pipe (`-K <(...)`), and every split is
# pure parameter expansion (no here-string: bash may back those with a temp
# file). Faults (AC_FAULT) name a method, a path and an HTTP status — never a
# response body, since two of the bodies carry a secret.
#
# TLS (ADR-0041): AC is https. Every request goes through lib/internal-tls.sh,
# which verifies AC's certificate for the service name the caller declared for
# the address (`internal_tls_expect <url> "${AC_TLS_NAME}"`); an https address
# with no declaration is refused, never dialled unverified.

# shellcheck source=internal-tls.sh
source "$(dirname "${BASH_SOURCE[0]}")/internal-tls.sh"

# --- The bootstrap admin credential -------------------------------------------
#
# The Secret holding AC's bootstrap admin client (the one `admin:services`
# credential) and its two keys — AC's own variable names. Created by
# infra/kind/scripts/provision.sh:create_ac_bootstrap_admin_secret and wired
# into AC by the Kind overlay (scripts/layer7.test.sh pins the three names
# equal; provision.sh keeps its own spelling because it is a blueprint input).
AC_BOOTSTRAP_ADMIN_NAMESPACE="dark-tower"
AC_BOOTSTRAP_ADMIN_SECRET="ac-bootstrap-admin"
AC_BOOTSTRAP_ADMIN_ID_KEY="AC_BOOTSTRAP_ADMIN_CLIENT_ID"
AC_BOOTSTRAP_ADMIN_SECRET_KEY="AC_BOOTSTRAP_ADMIN_CLIENT_SECRET"

# Read the bootstrap admin client id + secret from the cluster into the SHELL
# variables AC_ADMIN_CLIENT_ID / AC_ADMIN_CLIENT_SECRET (not exported; the
# caller decides).
#   ac_bootstrap_admin_read <stderr file> <kubectl> [kubectl args...]
# Returns 1 when the Secret cannot be read or a key is missing/empty/holds a
# line break (kubectl's and jq's stderr — which carry no Secret data — are in
# <stderr file>), 2 when the read did not yield exactly one single-line value
# per key. Both leave the two variables empty.
ac_bootstrap_admin_read() {
    local err="$1"; shift
    local pair
    # The pipeline's verdict must not depend on the caller's shell options.
    local -; set -o pipefail
    AC_ADMIN_CLIENT_ID="" AC_ADMIN_CLIENT_SECRET=""
    # Two lines out of jq: the id, then the secret. A missing/empty/non-string
    # key makes jq FAIL (error()), never print a blank line that could be
    # mistaken for a value. So does a value holding a line break ANYWHERE,
    # decided inside jq: $(...) strips trailing newlines, so a Secret made from
    # a file ending in one would otherwise be read one byte short of what AC
    # hashed, and every admin login would be a 401.
    pair="$("$@" -n "${AC_BOOTSTRAP_ADMIN_NAMESPACE}" get secret "${AC_BOOTSTRAP_ADMIN_SECRET}" -o json 2>"${err}" \
        | jq -r --arg ik "${AC_BOOTSTRAP_ADMIN_ID_KEY}" --arg sk "${AC_BOOTSTRAP_ADMIN_SECRET_KEY}" '.data as $d
            | [$ik, $sk][]
            | ($d[.] // "") as $v
            | (if ($v | type) == "string" and ($v | length) > 0 then ($v | @base64d) else error("no value under key " + .) end) as $plain
            | if ($plain | test("[\\r\\n]")) then error("the value under key " + . + " contains a line break") else $plain end' \
            2>>"${err}")" || return 1
    local id="${pair%%$'\n'*}" secret="${pair#*$'\n'}"
    if [[ "${pair}" != *$'\n'* || -z "${id}" || -z "${secret}" || "${secret}" == *$'\n'* ]]; then
        return 2
    fi
    AC_ADMIN_CLIENT_ID="${id}" AC_ADMIN_CLIENT_SECRET="${secret}"
}

# --- HTTP ----------------------------------------------------------------------
#
# The curl command (an array, so a caller's test seam can swap it) and the
# per-request ceiling. AC's token and create-client paths each run bcrypt at
# cost 12, CPU-bound on a possibly throttled Kind node — hence a generous
# default, and a knob.
AC_CURL=(curl)
AC_HTTP_TIMEOUT="${DT_AC_HTTP_TIMEOUT:-30}"

# The curl config carrying the Authorization header (nothing for an empty token).
__ac_auth_config() {
    [[ -z "$1" ]] || printf 'header = "Authorization: Bearer %s"\n' "$1"
}

# A bearer token is only ever interpolated into the curl config above, so it
# must not be able to close the quoted string or start a new directive.
__ac_token_shape_ok() {
    [[ "$1" =~ ^[A-Za-z0-9._~+/=-]+$ ]]
}

# One request. Sets AC_HTTP_STATUS (three digits; 000 = no HTTP response) and
# AC_HTTP_BODY. Returns curl's exit status (non-zero = transport failure; curl's
# own one-line error goes to the caller's stderr and carries no header or body).
# Must NOT be called in a command substitution (it returns through variables).
#   ac_http <METHOD> <url> <bearer token or ""> [<json body>]
ac_http() {
    local method="$1" url="$2" bearer="$3" out rc=0
    local -a args=(-q -sS --max-time "${AC_HTTP_TIMEOUT}" -X "${method}" -w '\n%{http_code}')
    AC_HTTP_STATUS="000" AC_HTTP_BODY=""
    if [[ -n "${bearer}" ]] && ! __ac_token_shape_ok "${bearer}"; then
        echo "ac_http: refusing a bearer token with characters outside the token alphabet" >&2
        return 2
    fi
    # AC is TLS only (ADR-0041). A non-https URL is refused here, before any
    # credential is put on a request: the plan below passes one through as-is.
    if [[ "${url}" != https://* ]]; then
        echo "ac_http: refusing a non-https AC URL (${url%%\?*}); AC serves TLS only (ADR-0041)" >&2
        return 2
    fi
    # Planned HERE, not inside the substitution below: the plan sets variables.
    # An https URL is verified for the service declared for its address
    # (lib/internal-tls.sh); a plan that cannot be made is a transport failure.
    if ! internal_tls_plan "${url}"; then
        echo "ac_http: ${INTERNAL_TLS_FAULT}" >&2
        return 2
    fi
    local -a INTERNAL_TLS_CURL=("${AC_CURL[@]}")
    if (( $# >= 4 )); then
        out="$(printf '%s' "$4" | internal_tls_curl "${url}" "${args[@]}" -K <(__ac_auth_config "${bearer}") \
            -H 'Content-Type: application/json' --data-binary @-)" || rc=$?
    else
        out="$(internal_tls_curl "${url}" "${args[@]}" -K <(__ac_auth_config "${bearer}") </dev/null)" || rc=$?
    fi
    if [[ "${out}" == *$'\n'* && "${out##*$'\n'}" =~ ^[0-9]{3}$ ]]; then
        AC_HTTP_STATUS="${out##*$'\n'}"
        AC_HTTP_BODY="${out%$'\n'*}"
    fi
    return "${rc}"
}

# ac_http, with anything but <expected status> turned into a fault: sets
# AC_FAULT (`<METHOD> <path>: <what happened>`) and returns 1.
#   ac_call <expected status> <METHOD> <base url> <path> <bearer> [<json body>]
ac_call() {
    local want="$1" method="$2" base="$3" path="$4" rc=0
    shift 4
    AC_FAULT=""
    ac_http "${method}" "${base}${path}" "$@" || rc=$?
    if (( rc != 0 )); then
        AC_FAULT="${method} ${path}: no HTTP response from ${base} (curl exit ${rc}; 7 = connection refused, 28 = no answer within ${AC_HTTP_TIMEOUT}s)"
        return 1
    fi
    if [[ "${AC_HTTP_STATUS}" != "${want}" ]]; then
        AC_FAULT="${method} ${path}: HTTP ${AC_HTTP_STATUS} from ${base} (expected ${want})"
        return 1
    fi
}

# A JSON string literal for $1, in pure bash (jq --arg would put a secret in an
# external command's argv). Refuses a control character.
__ac_json_string() {
    local s="$1"
    [[ "${s}" != *[[:cntrl:]]* ]] || return 1
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    printf '"%s"' "${s}"
}

# A service token for <client id> / <client secret>, into AC_ACCESS_TOKEN.
# Returns 1 with AC_FAULT set.
#   ac_issue_token <AC base url> <client id> <client secret>
ac_issue_token() {
    local base="$1" id_json secret_json
    AC_ACCESS_TOKEN="" AC_FAULT=""
    if ! id_json="$(__ac_json_string "$2")" || ! secret_json="$(__ac_json_string "$3")"; then
        AC_FAULT="POST /api/v1/auth/service/token: the client id or secret holds a control character; not sent"
        return 1
    fi
    ac_call 200 POST "${base}" /api/v1/auth/service/token "" \
        "{\"grant_type\":\"client_credentials\",\"client_id\":${id_json},\"client_secret\":${secret_json}}" || return 1
    AC_ACCESS_TOKEN="$(printf '%s' "${AC_HTTP_BODY}" | jq -r '.accessToken | strings' 2>/dev/null)" || AC_ACCESS_TOKEN=""
    AC_HTTP_BODY=""
    if ! __ac_token_shape_ok "${AC_ACCESS_TOKEN}"; then
        AC_ACCESS_TOKEN=""
        AC_FAULT="POST /api/v1/auth/service/token: HTTP 200 from ${base} without a usable accessToken"
        return 1
    fi
}

# AC's credential ids are UUIDs; one is interpolated into a URL path.
__ac_uuid_ok() {
    [[ "$1" =~ ^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$ ]]
}

# Revoke (deactivate) one client: DELETE /api/v1/admin/clients/{id}. Idempotent
# at AC. Returns 1 with AC_FAULT set.
#   ac_revoke_client <AC base url> <admin token> <credential uuid>
ac_revoke_client() {
    if ! __ac_uuid_ok "$3"; then
        AC_FAULT="DELETE /api/v1/admin/clients/{id}: '$3' is not a credential id; not sent"
        return 1
    fi
    ac_call 200 DELETE "$1" "/api/v1/admin/clients/$3" "$2"
}

# Create an EPHEMERAL service client of <service type> and narrow it to <scopes>
# (a JSON array of strings, each within the type's default scopes) — the shape
# of crates/env-tests/src/fixtures/auth_client.rs::create_owned_client. Always
# `"ephemeral": true`: whatever this leaves behind (a killed script, a failed
# revocation) the next ac_revoke_ephemeral revokes, and nothing a service runs
# on can carry the flag. Sets AC_CLIENT_UUID (the credential id DELETE takes),
# AC_CLIENT_ID and AC_CLIENT_SECRET. Returns 1 with AC_FAULT set; a client that
# was created but is not confirmed ephemeral AND narrowed is revoked before
# returning (AC_CLIENT_UUID stays set only if that revocation failed too, and
# the fault says so).
#   ac_create_ephemeral_client <AC base url> <admin token> <service type> <scopes json>
ac_create_ephemeral_client() {
    local base="$1" token="$2" type_json triple rest narrowed ephemeral id_only
    AC_CLIENT_UUID="" AC_CLIENT_ID="" AC_CLIENT_SECRET=""
    type_json="$(__ac_json_string "$3")" || { AC_FAULT="POST /api/v1/admin/clients: bad service type; not sent"; return 1; }
    ac_call 200 POST "${base}" /api/v1/admin/clients "${token}" "{\"service_type\":${type_json},\"ephemeral\":true}" || return 1
    # Three lines out of jq (id, client_id, client_secret), or a jq failure.
    triple="$(printf '%s' "${AC_HTTP_BODY}" | jq -r '[.id, .client_id, .client_secret]
        | if all(.[]; type == "string" and length > 0 and (test("[\\r\\n]") | not)) then .[] else error("incomplete") end' 2>/dev/null)" || triple=""
    ephemeral="$(printf '%s' "${AC_HTTP_BODY}" | jq -r 'if .ephemeral == true then "yes" else "no" end' 2>/dev/null)" || ephemeral="no"
    # The id on its own, so a 200 whose OTHER fields are unusable can still be revoked.
    id_only="$(printf '%s' "${AC_HTTP_BODY}" | jq -r 'if (.id | type) == "string" then .id else "" end' 2>/dev/null)" || id_only=""
    AC_HTTP_BODY=""
    AC_CLIENT_UUID="${triple%%$'\n'*}"
    rest="${triple#*$'\n'}"
    AC_CLIENT_ID="${rest%%$'\n'*}"
    AC_CLIENT_SECRET="${rest#*$'\n'}"
    if [[ "${triple}" != *$'\n'*$'\n'* || "${AC_CLIENT_SECRET}" == *$'\n'* ]] || ! __ac_uuid_ok "${AC_CLIENT_UUID}"; then
        AC_CLIENT_UUID="" AC_CLIENT_ID="" AC_CLIENT_SECRET=""
        AC_FAULT="POST /api/v1/admin/clients: HTTP 200 from ${base} without id, client_id and client_secret"
        # No usable id: nothing can be revoked. With one, AC DID create a client
        # (active, default scopes): fall through to the revoke below.
        __ac_uuid_ok "${id_only}" || return 1
        AC_CLIENT_UUID="${id_only}"
    elif [[ "${ephemeral}" != "yes" ]]; then
        AC_FAULT="POST /api/v1/admin/clients: HTTP 200 from ${base}, but the client is not marked ephemeral (asked for \"ephemeral\": true)"
    elif ac_call 200 PUT "${base}" "/api/v1/admin/clients/${AC_CLIENT_UUID}" "${token}" "{\"scopes\":$4}"; then
        narrowed="$(printf '%s' "${AC_HTTP_BODY}" | jq -r --argjson want "$4" 'if (.scopes | sort) == ($want | sort) then "yes" else "no" end' 2>/dev/null)" || narrowed="no"
        [[ "${narrowed}" == "yes" ]] && return 0
        AC_FAULT="PUT /api/v1/admin/clients/{id}: HTTP 200 from ${base}, but the client's scopes are not the requested $4"
    fi
    # Created but not confirmed ephemeral and narrowed: no sweep would revoke it,
    # or it still holds the type's DEFAULT scopes. Revoke it.
    local fault="${AC_FAULT}" uuid="${AC_CLIENT_UUID}"
    AC_CLIENT_ID="" AC_CLIENT_SECRET=""
    if ac_revoke_client "${base}" "${token}" "${uuid}"; then
        AC_CLIENT_UUID=""
        AC_FAULT="${fault} (the client it had created, ${uuid}, was revoked)"
    else
        AC_FAULT="${fault}; AND revoking the client it had created (${uuid}) failed: ${AC_FAULT}"
    fi
    return 1
}

# Revoke EVERY active ephemeral client (POST
# /api/v1/admin/clients/revoke-ephemeral) and set AC_REVOKED_COUNT to how many
# AC deactivated. AC selects on the flag alone, so a client a service runs on
# and the bootstrap admin cannot be reached; idempotent. Returns 1 with AC_FAULT
# set — also when the answer is not `{"revoked": <non-negative integer>}`, so a
# malformed answer never reads as "nothing to revoke".
#   ac_revoke_ephemeral <AC base url> <admin token>
ac_revoke_ephemeral() {
    AC_REVOKED_COUNT=""
    ac_call 200 POST "$1" /api/v1/admin/clients/revoke-ephemeral "$2" "" || return 1
    AC_REVOKED_COUNT="$(printf '%s' "${AC_HTTP_BODY}" | jq -r '.revoked | numbers | tostring' 2>/dev/null)" || AC_REVOKED_COUNT=""
    AC_HTTP_BODY=""
    if [[ ! "${AC_REVOKED_COUNT}" =~ ^(0|[1-9][0-9]*)$ ]]; then
        AC_REVOKED_COUNT=""
        AC_FAULT="POST /api/v1/admin/clients/revoke-ephemeral: HTTP 200 from $1, but the body is not {\"revoked\": <count>}"
        return 1
    fi
}
