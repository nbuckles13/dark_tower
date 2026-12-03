# Dark Tower Dev-Loop Container
#
# Pre-built image with full Rust toolchain and development tools.
# Used by devloop.sh for isolated Claude Code execution.
#
# Build:  ./infra/devloop/devloop.sh --rebuild   (reads rust-toolchain.toml, .nvmrc, package.json
#         packageManager, Cargo.lock, pnpm-lock.yaml, infra/cargo-tools.versions and the Kind
#         Prometheus Deployment's image tag; passes RUST_VERSION, NODE_VERSION,
#         PNPM_PACKAGE_MANAGER, SQLX_CLI_VERSION, PLAYWRIGHT_VERSION, PROMETHEUS_VERSION
#         and the CARGO_*_VERSION tool pins)
# Rebuild weekly or when toolchain/dependencies change.
# NOTE: none of those pins has a default; the build FAILS without them.

# RUST_VERSION is the repo's ONE Rust version, derived from rust-toolchain.toml by
# infra/lib/rust-toolchain.sh (the build context, infra/devloop/, cannot COPY the file).
# The image installs it as toolchain `<RUST_VERSION>-<host>`, the same name rustup resolves
# from the mounted rust-toolchain.toml, so a current image never downloads a toolchain.
# Unset yields `rust:-slim-bookworm`, an invalid reference.
ARG RUST_VERSION
FROM docker.io/library/rust:${RUST_VERSION}-slim-bookworm

# System packages required for building (ring, bcrypt, protobuf), guards (jq, bc),
# and database tools (postgresql-client for pg_isready used by entrypoint + test.sh).
# libprotobuf-dev ships the WKTs (e.g., google/protobuf/timestamp.proto) at
# /usr/include/google/protobuf/, which tonic-build's protoc invocation needs
# to resolve `import "google/protobuf/timestamp.proto"` in proto/signaling.proto.
#
# `python3-yaml` removed per ADR-0034 §10 Wave 3 — the guard pipeline migrated
# off Python entirely (validate-infrastructure-metrics.sh and 7 other guards
# now invoke `dt-guard <subcommand>` via shell wrappers; serde_norway does the
# YAML parsing in `crates/dt-guard/src/infrastructure_metrics.rs`).
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    protobuf-compiler \
    libprotobuf-dev \
    git \
    curl \
    ca-certificates \
    jq \
    bc \
    postgresql-client \
    socat \
    && rm -rf /var/lib/apt/lists/*

# buf: NO standalone binary is installed here (ADR-0037 §D7 COLLAPSE, human 2026-09-20). The proto
# pipeline wrappers (scripts/lang/proto/{compile,lint,breaking,fmt}.sh) invoke buf via `pnpm exec buf`,
# so buf is the lockfile-pinned `@bufbuild/buf` (single installer, one version — writer==checker by
# construction). A separately-pinned bare buf here would re-create the version split this collapse
# removed. buf therefore depends on `pnpm install` (see entrypoint.sh); the proto wrappers' preflight
# (scripts/lang/proto/_buf.sh) fails loud if node_modules is absent or stale.

# Nightly toolchain (required by guards/strip-test-code.sh)
RUN rustup toolchain install nightly --profile minimal

# Additional components for stable toolchain
RUN rustup component add llvm-tools-preview rustfmt clippy

# Cargo extensions for validation pipeline.
# sqlx-cli is pinned to the workspace's `sqlx` (Cargo.lock) so the CLI that
# migrates the unit-test DB (scripts/lang/rust/test.sh) writes the
# `_sqlx_migrations` shape the library reads. devloop.sh derives the value
# (infra/lib/cargo-lock-version.sh — the same reader the db-migrate image uses).
# cargo-nextest (Layer 4's test runner), cargo-llvm-cov and cargo-audit are pinned
# in infra/cargo-tools.versions — the ONE pin CI also installs from — and devloop.sh
# passes them through infra/lib/cargo-tools.sh. No defaults: an unset ARG fails the
# build instead of floating. All `--locked` (their own lockfiles): unlocked,
# `cargo install` resolves the newest dependencies, which can require a newer rustc.
ARG SQLX_CLI_VERSION
ARG CARGO_NEXTEST_VERSION
ARG CARGO_LLVM_COV_VERSION
ARG CARGO_AUDIT_VERSION
RUN : "${SQLX_CLI_VERSION:?SQLX_CLI_VERSION build-arg is required — derived from Cargo.lock; build via devloop.sh --rebuild}" && \
    : "${CARGO_NEXTEST_VERSION:?CARGO_NEXTEST_VERSION build-arg is required — from infra/cargo-tools.versions; build via devloop.sh --rebuild}" && \
    : "${CARGO_LLVM_COV_VERSION:?CARGO_LLVM_COV_VERSION build-arg is required — from infra/cargo-tools.versions; build via devloop.sh --rebuild}" && \
    : "${CARGO_AUDIT_VERSION:?CARGO_AUDIT_VERSION build-arg is required — from infra/cargo-tools.versions; build via devloop.sh --rebuild}" && \
    cargo install cargo-nextest --locked --version "=${CARGO_NEXTEST_VERSION}" && \
    cargo install cargo-llvm-cov --locked --version "=${CARGO_LLVM_COV_VERSION}" && \
    cargo install sqlx-cli --locked --no-default-features --features postgres --version "=${SQLX_CLI_VERSION}" && \
    cargo install cargo-audit --locked --version "=${CARGO_AUDIT_VERSION}"

# GitHub CLI (for reading PRs, issues — read-only use)
RUN curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
    | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg && \
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
    | tee /etc/apt/sources.list.d/github-cli.list > /dev/null && \
    apt-get update && apt-get install -y --no-install-recommends gh && \
    rm -rf /var/lib/apt/lists/*

# kubectl for Kind cluster access (ADR-0030)
# Version pinned to the cluster's Kubernetes minor (KIND_NODE_IMAGE in
# infra/kind/scripts/provision.sh; scripts/setup.test.sh fails on drift); sha256
# verified at build time.
ARG KUBECTL_VERSION=v1.35.8
RUN curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/amd64/kubectl" \
        -o /usr/local/bin/kubectl \
    && curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/amd64/kubectl.sha256" \
        -o /tmp/kubectl.sha256 \
    && echo "$(cat /tmp/kubectl.sha256)  /usr/local/bin/kubectl" | sha256sum -c - \
    && chmod +x /usr/local/bin/kubectl \
    && rm -f /tmp/kubectl.sha256

# promtool for the alert-rule unit tests (Layer 3, scripts/alert-rule-tests.sh).
# Version contract: PROMETHEUS_VERSION is DERIVED, never typed here — devloop.sh reads the
# Kind Deployment's `image: prom/prometheus:vX.Y.Z` (infra/kubernetes/observability/
# prometheus-config.yaml) through infra/lib/prometheus-version.sh, so the promtool that
# tests a rule is the release the cluster evaluates it with. No ARG default: an unset
# value fails the build. The installer checks the tarball against the release's
# sha256sums.txt and the installed binary's reported version; CI runs the same script.
# The step itself re-checks the version at run time, so an image older than the manifest
# reds Layer 3 with REASON=promtool-version-mismatch until the host rebuilds.
ARG PROMETHEUS_VERSION
COPY promtool-install.sh /usr/local/lib/devloop/promtool-install.sh
RUN : "${PROMETHEUS_VERSION:?PROMETHEUS_VERSION build-arg is required — derived from infra/kubernetes/observability/prometheus-config.yaml; build via devloop.sh --rebuild}" \
 && bash /usr/local/lib/devloop/promtool-install.sh "${PROMETHEUS_VERSION}" /usr/local/bin

# Node.js + Claude Code CLI.
# Version contract: NODE_VERSION is derived from the repo-root `.nvmrc` — the SINGLE
# SOURCE for the Node pin across .nvmrc / this Dockerfile / the workspace lockfile
# engines floor. devloop.sh reads .nvmrc and passes --build-arg NODE_VERSION=<pin> at
# BOTH of its `podman build` sites. There is deliberately NO ARG default: the build
# context is infra/devloop/ (SCRIPT_DIR), which cannot COPY the repo-root .nvmrc, so a
# bare `podman build infra/devloop/` with no --build-arg MUST fail loudly rather than
# float an unpinned "latest 22.x" and re-introduce the three-way pin drift that caused
# the 2026-08-05 host dev-env failure (see docs/runbooks/client-dev-local.md F11 and
# the drift-guard TODO under §Developer Experience).
#
# `setup_22.x | bash -` adds NodeSource's GPG-signed apt repo for the 22.x line (same
# trust posture as the previous floating install — apt verifies package signatures);
# the exact patch is then pinned via the apt version string `<ver>-1nodesource1`. The
# `node --version` assertion fails the build if apt resolved a different version than
# the pin (e.g. NodeSource dropped that patch), so drift can't ride along silently.
ARG NODE_VERSION
RUN : "${NODE_VERSION:?NODE_VERSION build-arg is required — derive it from repo-root .nvmrc; build via devloop.sh --rebuild}" && \
    curl -fsSL https://deb.nodesource.com/setup_22.x | bash - && \
    apt-get install -y --no-install-recommends "nodejs=${NODE_VERSION}-1nodesource1" && \
    test "$(node --version)" = "v${NODE_VERSION}" && \
    npm install -g @anthropic-ai/claude-code && \
    rm -rf /var/lib/apt/lists/*

# === Browser-client toolchain (R-35) ===
# Measured size delta: ~970 MB additional vs. prior image (2026-05-03 build).
# Story §139 estimated ~330 MB; the actual delta is ~3x the planning-time
# estimate because `npx playwright install chromium` pulls THREE blobs, not
# one: Chromium (~280 MB), Chromium Headless Shell (~280 MB, used in some
# Playwright headless modes), and ffmpeg (~50 MB), plus apt deps and fonts
# (~50 MB) and npm cache layers from the smoke step.
# A future cleanup pass could drop chromium_headless_shell-* and ffmpeg-*
# from /opt/ms-playwright if size becomes a constraint — see TODO.md.
# Measure: podman image inspect darktower-dev:latest --format '{{.Size}}'.

# pnpm via Corepack (Node 22 ships corepack; no apt install needed). pnpm >= 12's npm package is a
# launcher that fetches the native `@pnpm/exe.<platform>` binary on first run (verifying npm registry
# signatures); the `pnpm --version` below does that at build time so the binary is baked.
# COREPACK_ENABLE_DOWNLOAD_PROMPT=0 is persistent — without it, every first-use
# of pnpm in a running container prompts interactively to download the tarball.
# COREPACK_HOME pins the activation state to a system path. Without this,
# `corepack prepare --activate` writes to $HOME/.cache/node/corepack at build
# time (HOME=/root) but the runtime HOME is /home/dev (set below) — the
# activation is then unreachable and pnpm falls back to Corepack's built-in
# default version. /opt/corepack mirrors the shared-path pattern used for
# PLAYWRIGHT_BROWSERS_PATH below.
# `corepack prepare ... --activate` only registers the version; the actual
# download is lazy. The `pnpm --version` line forces the download into the
# image so containers ship with pnpm fully resolved.
# Version contract: PNPM_PACKAGE_MANAGER is DERIVED from `packageManager` in the
# repo-root package.json (the full `pnpm@X.Y.Z+sha512.<hex>` spec) by devloop.sh,
# via infra/lib/package-manager.sh. Corepack verifies the tarball against that hash.
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0 \
    COREPACK_HOME=/opt/corepack
ARG PNPM_PACKAGE_MANAGER
RUN : "${PNPM_PACKAGE_MANAGER:?PNPM_PACKAGE_MANAGER build-arg is required — derive it from repo-root package.json packageManager; build via devloop.sh --rebuild}" \
 && mkdir -p /opt/corepack \
 && corepack enable \
 && corepack prepare "${PNPM_PACKAGE_MANAGER}" --activate \
 && pnpm --version \
 && chmod -R a+rX /opt/corepack

# Playwright Chromium system deps.
# Story (R-35) §139 / §464 verbatim list, in the order given there:
#   libnss3 libatk-bridge2.0-0 libdrm2 libxkbcommon0 libxcomposite1
#   libxdamage1 libxfixes3 libxrandr2 libgbm1 libpango-1.0-0 libcairo2
#   libasound2 fonts-liberation fonts-noto-color-emoji
# Plus two additions (libatk1.0-0, libcups2) that Playwright's `--with-deps`
# pulls in for headless Chromium on Debian bookworm but the story list omits
# (canonical source: playwright/lib/server/registry/dependencies.ts). Without
# these the build-time Chromium smoke fails with missing-symbol errors.
# We install the explicit list rather than `playwright install --with-deps` so
# the apt set is auditable here and installed under our own cache discipline.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libnss3 libatk-bridge2.0-0 libatk1.0-0 libcups2 libdrm2 \
    libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
    libgbm1 libpango-1.0-0 libcairo2 libasound2 \
    fonts-liberation fonts-noto-color-emoji \
 && rm -rf /var/lib/apt/lists/*

# Build-time: Layer below writes Chromium under PLAYWRIGHT_BROWSERS_PATH.
# Runtime:    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 stops downstream `pnpm install`
#             inside the running container from re-downloading Chromium —
#             it must use the image-baked browser at /opt/ms-playwright.
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright \
    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1

# Pre-cache Chromium. Load-bearing: PLAYWRIGHT_VERSION is the contract version
# between this image (which bakes Chromium at /opt/ms-playwright) and the
# `playwright` devDep pinned in packages/sdk-svelte + packages/web-app — Playwright
# refuses to launch a Chromium revision that does not match its npm-package's recorded
# revision. It is DERIVED, never typed here: devloop.sh reads the one version pnpm-lock.yaml
# resolves (infra/lib/pnpm-lock-version.sh; >1 resolved version fails the build) and passes
# it as a build arg with no default. A package bump therefore needs only the host-side image
# rebake (devloop.sh --rebuild). Drift manifests as a phantom "Executable doesn't exist at
# .../chromium_headless_shell-<rev>/..." at test-run, NOT at build — which is how a
# 1.49.0-image / 1.55.1-package skew rode along after commit 16fb5e6 bumped the packages
# but not the then hand-typed ARG.
# Trust chain: the Chromium browser blob is fetched from Playwright's HTTPS CDN.
# Integrity is established transitively through the version-pinned `playwright`
# npm tarball, which carries the Chromium revision and download manifest. npx fetches it
# without a lockfile, so the tarball is version-pinned but not integrity-pinned, and
# Playwright publishes no per-version sha256 for the browser blob (docs/TODO.md tracks
# hash-pinning) — the same trust posture as official mcr.microsoft.com/playwright images,
# acceptable inside the devloop sandbox per ADR-0025.
# The install is BOUNDED and retried by playwright-install.sh (timeout --kill-after per
# attempt, a small fixed attempt count, partial state wiped between attempts, a loud final
# error naming the step); it also makes the cache world-readable + dir-traversable
# (`chmod -R a+rX`, least-privilege) so --userns=keep-id mapped users can read it. The
# cache is intentionally read-only at runtime; mutating the baked browser requires an
# image rebuild.
ARG PLAYWRIGHT_VERSION
COPY playwright-install.sh /usr/local/lib/devloop/playwright-install.sh
RUN : "${PLAYWRIGHT_VERSION:?PLAYWRIGHT_VERSION build-arg is required — derived from pnpm-lock.yaml; build via devloop.sh --rebuild}" \
 && bash /usr/local/lib/devloop/playwright-install.sh "${PLAYWRIGHT_VERSION}"

# Build-time smoke: catches missing shared libs (e.g., libnspr4, libcups2,
# libatk1.0-0) that Playwright's install step does NOT detect (extraction !=
# dlopen). We LOCATE the chrome binary by searching the baked browser root, not
# by parsing `playwright install --dry-run`: that output is NOT a stable
# contract. The 1.55 -> 1.62 bump broke BOTH the old dry-run header parse (line
# changed from `browser: chromium ...` to `Chrome for Testing ... (playwright
# chromium v<rev>)`) AND the on-disk layout (Chrome-for-Testing moved the binary
# from chrome-linux/chrome to chrome-linux64/chrome). The glob below matches
# either layout so a future rename won't silently break the build; `-name chrome`
# excludes the (also-renamed) headless-shell binary, and an empty result fails
# loud via `test -n`. Runtime browser resolution is Playwright's own job through
# the version-pinned package; this step only proves the baked blob can dlopen.
RUN CHROME="$(find "$PLAYWRIGHT_BROWSERS_PATH" -type f -name chrome -path '*/chrome-linux*/chrome' | head -1)" \
 && test -n "$CHROME" && test -x "$CHROME" \
 && "$CHROME" --version

# Rollback: rebuild from prior commit (no state migration; named volumes are
# toolchain-agnostic).

# Home directory for the mapped user (--userns=keep-id).
# Without this, HOME defaults to WORKDIR (/work) and Claude writes
# state files (.claude/, .claude.json) into the git checkout.
RUN mkdir -p /home/dev && chmod 777 /home/dev
ENV HOME=/home/dev

# Pre-create CARGO_HOME with open permissions so --userns=keep-id users can write.
# Named volumes mount over registry/ and git/ subdirs, but cargo audit and other
# tools write directly to CARGO_HOME (e.g., advisory-db/).
RUN mkdir -p /tmp/cargo-home && chmod 777 /tmp/cargo-home

# Pre-create the XDG cache dir with open permissions for the same --userns=keep-id
# reason: buf/proto codegen and TS tooling write $HOME/.cache. Without this the
# cache lands root-owned and every proto/TS gate fails in the container (surfaced
# 2026-09-17 at the ADR-0037 D2 devloop, worked around there via BUF_CACHE_DIR).
RUN mkdir -p /home/dev/.cache && chmod -R 777 /home/dev/.cache

# Add the in-clone tooling directory to PATH at the image level. `podman exec`
# does NOT run the entrypoint, so PATH exports inside entrypoint.sh are scoped
# to that one shell and invisible to exec'd processes (the claude session,
# `podman exec -it bash`, host-orchestrated `podman exec ... dev-cluster`).
# Hoisting to image ENV means every container surface sees the same PATH and
# `dev-cluster <cmd>` works as a bare command everywhere.
ENV PATH=/work/infra/devloop:/usr/local/cargo/bin:$PATH

# Entrypoint script
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

WORKDIR /work

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
