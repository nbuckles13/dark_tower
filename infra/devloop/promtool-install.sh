#!/usr/bin/env bash
# promtool-install.sh — install ONE pinned promtool from the Prometheus release tarball.
#
# The one installer for both places the validation pipeline runs: the devloop image
# (infra/devloop/Dockerfile COPYs and runs it) and CI (.github/workflows/ci.yml). It lives
# under infra/devloop/ because that directory is the image's build context.
#
# Usage: promtool-install.sh <X.Y.Z> <dest-dir>
#   <X.Y.Z>     the Prometheus version, from infra/lib/prometheus-version.sh (the reader of
#               the Kind Deployment's image tag). Never typed by hand at a call site.
#   <dest-dir>  an existing directory; `promtool` is written there, mode 0755.
#
# Integrity: the tarball's sha256 is checked against the release's own `sha256sums.txt`,
# fetched over HTTPS from the same GitHub release. That detects a truncated or corrupted
# download and a tarball swapped without its checksum file; it is not an independent
# trust root (the same posture as the image's kubectl install). The installed binary must
# then report exactly the requested version, or the install fails.
#
# linux-amd64 only, like every other binary the image fetches.
set -euo pipefail

version="${1:-}"
dest="${2:-}"
if [[ ! "${version}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "ERROR: promtool-install: version must be X.Y.Z (got '${version}') — derive it with infra/lib/prometheus-version.sh" >&2
    exit 2
fi
if [[ -z "${dest}" || ! -d "${dest}" ]]; then
    echo "ERROR: promtool-install: destination directory '${dest}' does not exist" >&2
    exit 2
fi

tarball="prometheus-${version}.linux-amd64.tar.gz"
base="https://github.com/prometheus/prometheus/releases/download/v${version}"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

curl -fsSL --retry 3 -o "${work}/sha256sums.txt" "${base}/sha256sums.txt"
curl -fsSL --retry 3 -o "${work}/${tarball}" "${base}/${tarball}"

# Exactly one checksum line for this tarball, or the check below would verify nothing.
sum_line="$(grep -E "^[0-9a-f]{64}  ${tarball//./\\.}\$" "${work}/sha256sums.txt" || true)"
if [[ "$(grep -c . <<< "${sum_line}" || true)" -ne 1 ]]; then
    echo "ERROR: promtool-install: sha256sums.txt for v${version} has no single line for ${tarball}" >&2
    exit 1
fi
( cd "${work}" && sha256sum -c - <<< "${sum_line}" )

tar -xzf "${work}/${tarball}" -C "${work}" "prometheus-${version}.linux-amd64/promtool"
install -m 0755 "${work}/prometheus-${version}.linux-amd64/promtool" "${dest}/promtool"

got="$("${dest}/promtool" --version 2>&1 | sed -n -E '1s/^promtool, version ([0-9]+\.[0-9]+\.[0-9]+) .*/\1/p')"
if [[ "${got}" != "${version}" ]]; then
    echo "ERROR: promtool-install: installed promtool reports '${got}', expected ${version}" >&2
    exit 1
fi
echo "promtool ${version} installed at ${dest}/promtool"
