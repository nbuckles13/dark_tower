# prometheus-version.sh — sourced library; the ONE reader of the Prometheus version the
# Kind cluster deploys, from the Deployment's `image: prom/prometheus:vX.Y.Z` line in
# infra/kubernetes/observability/prometheus-config.yaml.
#
# Consumers: infra/devloop/devloop.sh (the devloop image's promtool), .github/workflows/
# ci.yml (CI's promtool) and scripts/alert-rule-tests.sh (the version check before the
# rule tests run). All three pin promtool to the server that evaluates the rules, so a
# rule test passes or fails on the PromQL semantics the cluster actually runs. Bumping
# the image tag in the manifest is the whole upgrade; do not re-derive or restate the
# version anywhere else.
#
# Usage: prometheus_image_version <prometheus-config.yaml>
# Prints `X.Y.Z` (no `v`) on stdout. Fails (non-zero, message on stderr) when the file is
# unreadable, no line is exactly `image: prom/prometheus:vX.Y.Z` (so `latest`, a digest
# pin or a registry prefix must be handled here, deliberately, before it resolves), or
# more than one distinct version appears — an ambiguous pin never silently picks one.
# The match is anchored on the whole image name, so `prom/node-exporter` never matches.

prometheus_image_version() {
    local file="$1" versions count
    if [[ ! -r "${file}" ]]; then
        echo "ERROR: prometheus_image_version: cannot read ${file}" >&2
        return 1
    fi
    versions="$(sed -n -E 's/^[[:space:]]*image:[[:space:]]*prom\/prometheus:v([0-9]+\.[0-9]+\.[0-9]+)[[:space:]]*$/\1/p' "${file}" | sort -u)"
    count="$(grep -c . <<< "${versions}" || true)"
    if [[ "${count}" -eq 0 ]]; then
        echo "ERROR: prometheus_image_version: no \`image: prom/prometheus:vX.Y.Z\` line in ${file}" >&2
        return 1
    fi
    if [[ "${count}" -gt 1 ]]; then
        echo "ERROR: prometheus_image_version: more than one prom/prometheus version in ${file}: $(tr '\n' ' ' <<< "${versions}")" >&2
        return 1
    fi
    printf '%s\n' "${versions}"
}
