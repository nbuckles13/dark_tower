# Dark Tower - Development Guide

This guide helps you set up your local development environment for Dark Tower.

> **Recommended**: For full local development with a kind cluster, Prometheus, Grafana, and Loki, see [LOCAL_DEVELOPMENT.md](LOCAL_DEVELOPMENT.md). This provides production parity and the `iterate.sh` workflow for fast development.

## Prerequisites

### Required Software

- **Rust**: 1.75+ (install via [rustup](https://rustup.rs/))
- **Rust Nightly**: Required for code guards (see [Guards](#guards))
- **C Compiler Toolchain**: gcc (Linux), clang (macOS), or MSVC (Windows)
- **Protocol Buffer Compiler**: `protoc` 3.0+
- **Node.js**: 20+ (for client development)
- **Docker**: 24+ and Docker Compose
- **Git**: Latest version

#### Installing Rust Nightly

Guards use the Rust compiler to reliably detect test code. Install nightly alongside stable:

```bash
rustup toolchain install nightly

# Verify installation
rustup run nightly rustc --version
```

> **Note**: You don't need to use nightly as your default toolchain. Guards invoke it explicitly via `rustup run nightly`.

### System Build Tools

**⚠️ CRITICAL**: Dark Tower requires a C compiler and build tools for native dependencies. The project uses cryptography libraries (`ring`, `rustls`, `bcrypt`) and Protocol Buffers that compile native code during the build process.

#### Ubuntu/Debian (including WSL2)

```bash
sudo apt update
sudo apt install -y build-essential pkg-config protobuf-compiler
```

This installs:
- **gcc/g++**: C/C++ compilers (required by `ring`, `bcrypt`, and many dependencies)
- **make**: Build automation tool
- **libc-dev**: C standard library headers
- **pkg-config**: Build configuration tool
- **protoc**: Protocol Buffer compiler (required for `proto-gen` crate)

**Verify installation**:
```bash
gcc --version       # Should show version 7.0+
protoc --version    # Should show version 3.0+
pkg-config --version
```

#### macOS

```bash
# Xcode Command Line Tools (includes clang/gcc)
xcode-select --install

# Protocol Buffer compiler and pkg-config
brew install protobuf pkg-config
```

**Verify installation**:
```bash
gcc --version       # Uses clang (symlinked as gcc)
protoc --version    # Should show version 3.0+
```

#### Fedora/RHEL/CentOS

```bash
# Fedora/RHEL 8+/CentOS Stream
sudo dnf groupinstall "Development Tools"
sudo dnf install pkg-config protobuf-compiler

# RHEL 7/CentOS 7
sudo yum groupinstall "Development Tools"
sudo yum install pkg-config protobuf-compiler
```

#### Windows

**Option 1 (Recommended): WSL2**
```bash
# Use Ubuntu on WSL2 - follow Ubuntu instructions above
sudo apt update && sudo apt install -y build-essential pkg-config protobuf-compiler
```

**Option 2: Native Windows**
1. Install Visual Studio 2019 or later with "Desktop development with C++" workload
2. Install Protocol Buffer compiler:
   ```powershell
   choco install protoc
   ```
   Or download from [GitHub releases](https://github.com/protocolbuffers/protobuf/releases)

**Option 3: MSYS2/MinGW**
```bash
pacman -S mingw-w64-x86_64-gcc mingw-w64-x86_64-pkg-config mingw-w64-x86_64-protobuf
```

### Optional Tools

- **GitHub CLI (`gh`)**: Create PRs, manage issues from terminal
  ```bash
  # Ubuntu/Debian
  sudo apt install gh

  # macOS
  brew install gh

  # Windows
  winget install --id GitHub.cli

  # Authenticate (one-time setup)
  gh auth login
  ```

- **Cargo Audit**: Check dependencies for known vulnerabilities
  ```bash
  cargo install cargo-audit
  ```
- **Cargo Watch**: Auto-rebuild on file changes
  ```bash
  cargo install cargo-watch
  ```
- **sccache**: Faster incremental builds
  ```bash
  cargo install sccache
  export RUSTC_WRAPPER=sccache
  ```
- **mold linker** (Linux only): Much faster linking
  ```bash
  sudo apt install mold
  export RUSTFLAGS="-C link-arg=-fuse-ld=mold"
  ```

## Quick Start

### 1. Clone the Repository

```bash
git clone https://github.com/nbuckles13/dark_tower.git
cd dark_tower
```

### 2. Start Infrastructure Services

Start PostgreSQL, Redis, and observability tools:

```bash
docker-compose up -d
```

This starts:
- **PostgreSQL** (port 5432): Main database
- **Redis** (port 6379): Ephemeral storage
- **pgAdmin** (port 8080): PostgreSQL web UI
- **Redis Commander** (port 8081): Redis web UI
- **Prometheus** (port 9090): Metrics collection
- **Grafana** (port 3000): Metrics visualization
- **Jaeger** (port 16686): Distributed tracing

### 3. Verify Services

```bash
# Check all services are running
docker-compose ps

# Check service health
docker-compose logs postgres | grep "ready to accept connections"
docker-compose logs redis | grep "Ready to accept connections"
```

### 4. Build the Rust Workspace

```bash
# Build all components
cargo build

# Run tests
cargo test

# Run with pedantic linting
cargo clippy -- -W clippy::pedantic
```

### 5. Run Individual Components

```bash
# Global Controller
cargo run --bin global-controller

# Meeting Controller
cargo run --bin meeting-controller

# Media Handler
cargo run --bin media-handler
```

### 6. Set Up the Client

```bash
cd client
npm install
npm run dev
```

The client will be available at `http://localhost:5173`.

## Development Workflow

### Auto-Rebuild on Changes

Use `cargo-watch` for automatic rebuilding:

```bash
# Watch and rebuild global-controller
cargo watch -x 'run --bin global-controller'

# Watch and run tests
cargo watch -x test

# Watch and run clippy
cargo watch -x 'clippy -- -W clippy::pedantic'
```

### Database Management

#### Accessing the Database

Using `psql`:
```bash
docker-compose exec postgres psql -U darktower -d dark_tower
```

Using pgAdmin:
1. Open `http://localhost:8080`
2. Login: `admin@darktower.dev` / `admin`
3. Add server:
   - Host: `postgres`
   - Port: `5432`
   - Database: `dark_tower`
   - Username: `darktower`
   - Password: `dev_password_change_in_production`

#### Running Migrations

```bash
# Apply migrations (to be implemented)
cargo run --bin migrate -- up

# Rollback migrations
cargo run --bin migrate -- down
```

#### Resetting the Database

```bash
# Stop and remove containers
docker-compose down

# Remove volumes (WARNING: deletes all data)
docker-compose down -v

# Start fresh
docker-compose up -d
```

### Redis Management

#### Using redis-cli

```bash
# Connect to Redis
docker-compose exec redis redis-cli -a dev_password_change_in_production

# Common commands
> KEYS *                    # List all keys
> GET key                   # Get value
> HGETALL meeting:*        # Get all hash fields
> FLUSHALL                 # Clear all data (use with caution!)
```

#### Using Redis Commander

Open `http://localhost:8081` in your browser.

### Protocol Buffer Development

After modifying `.proto` files:

```bash
# Rebuild proto-gen crate
cargo build -p proto-gen

# The generated code will be in:
# crates/proto-gen/src/generated/
```

### Testing

#### Unit Tests

```bash
# Run all tests
cargo test

# Run tests for a specific crate
cargo test -p global-controller

# Run with output
cargo test -- --nocapture

# Run specific test
cargo test test_name
```

#### Integration Tests

```bash
# Run integration tests
cargo test --test integration

# With logging
RUST_LOG=debug cargo test --test integration -- --nocapture
```

#### Load Testing

```bash
# To be implemented
cargo run --bin load-test -- --concurrent 100 --duration 60s
```

### Observability

#### Viewing Metrics

Open Prometheus: `http://localhost:9090`

Example queries:
```promql
# Request rate
rate(http_requests_total[5m])

# Active meetings
dark_tower_active_meetings

# P95 latency
histogram_quantile(0.95, rate(http_request_duration_seconds_bucket[5m]))
```

#### Viewing Dashboards

Open Grafana: `http://localhost:3000`
- Username: `admin`
- Password: `admin`

#### Viewing Traces

Open Jaeger: `http://localhost:16686`

Select service and explore traces.

### Code Quality

#### Linting

```bash
# Run clippy with pedantic warnings
cargo clippy --all-targets -- -W clippy::pedantic

# Auto-fix some issues
cargo clippy --fix --all-targets -- -W clippy::pedantic
```

#### Formatting

```bash
# Check formatting
cargo fmt --all -- --check

# Apply formatting
cargo fmt --all
```

#### Pre-commit Checks

Create `.git/hooks/pre-commit`:

```bash
#!/bin/bash
set -e

echo "Running pre-commit checks..."

# Format check
cargo fmt --all -- --check

# Clippy
cargo clippy --all-targets -- -W clippy::pedantic -D warnings

# Tests
cargo test

echo "All checks passed!"
```

Make it executable:
```bash
chmod +x .git/hooks/pre-commit
```

### Guards

Guards are automated checks that detect security and code quality issues beyond what linting catches. They use a layered approach:

1. **Simple Guards**: Fast grep/pattern-based checks (~100ms)
2. **Semantic Guards**: LLM-based deep analysis for subtle issues

#### Running Guards

```bash
# Run all simple guards (fast, no API calls)
./scripts/guards/run-guards.sh

# Run on specific path
./scripts/guards/run-guards.sh crates/ac-service/src/

# Include semantic guards (requires Claude CLI)
./scripts/guards/run-guards.sh --semantic

# Verbose output
./scripts/guards/run-guards.sh --verbose
```

#### Available Guards

| Guard | Type | Description |
|-------|------|-------------|
| `no-secrets-in-logs` | Simple | Detects potential credential leaks in logging statements |
| `credential-leak` | Semantic | Deep analysis for subtle credential exposure |

#### Guard Behavior

- Guards automatically **exclude test code** using the Rust compiler
- Exit code 0 means no violations, exit code 1 means violations found
- Semantic guards require `claude` CLI to be installed and authenticated

#### Fixing Violations

When guards find violations, they'll suggest fixes:

```bash
# Example: #[instrument] missing skip for password
#[instrument(skip(password))]  # Add skip for secret params

# Example: Secret in log macro
info!("Login attempt for user {}", user_id);  # Don't log password

# Example: Mark as false positive
info!("Key rotation complete");  // guard:ignore
```

#### Adding New Guards

See guard script comments and `docs/specialist-knowledge/security/` for the standards that guards enforce. Each guard script documents:
- What counts as a violation
- Acceptable patterns
- False positive handling (`guard:ignore`)

## Environment Variables

> **Since ADR-0041 a service cannot run without a cluster behind it.** Every internal listener serves TLS with a certificate from the cluster's internal CA, every internal client verifies against that CA's bundle, and GC, MC and MH authenticate to AC with a Kubernetes service account token that AC has the cluster's API server validate. None of that exists on a bare machine. The supported way to run one service from source is `infra/kind/scripts/iterate.sh <service>` against a Kind cluster: it copies the class certificate and CA bundle out of the cluster, obtains a service account token with `kubectl create token`, and points the keys below at them. The blocks below list what each service reads; the `INTERNAL_TLS_*`, `INTERNAL_CA_BUNDLE_PATH`, `AC_TOKEN_REVIEW_*` and `AC_CLIENT_ASSERTION_PATH` values in them only work with material from a cluster.

<!-- ANCHOR (DRY): the required-variable set in the per-service blocks below
     mirrors crates/<svc>/src/config.rs::Config::from_vars() — specifically its
     ConfigError::MissingEnvVar(...) set, which is the source of truth for what
     each service refuses to start without.

     The mirror is one-directional: every MissingEnvVar must appear here, but
     these blocks also legitimately carry non-required vars (RUST_LOG,
     OTEL_ENABLED, OTLP_ENDPOINT). This is NOT a set-equality contract — a
     future guard asserting equality will red on correct docs.

     STATUS, PER SERVICE — stated per service on purpose, not as one count,
     so correcting one block cannot silently falsify a total. NOTHING CHECKS
     ANY OF THESE; the status is as true as the date on it. Tracked in
     docs/TODO.md § Cross-Service Duplication (DRY).
       - MH: CORRECTED 2026-09-23, extended 2026-10-20 (story 3) — complete
         against its required set, plus the story-3 keys MH-A1/MH-A2 make
         required (MH-B adds none).
       - MC: CORRECTED 2026-10-22 (story 3 MC-A) — complete against its
         required set as of that date; the retired MC_MAX_RECEIVE_SLOTS and
         MC_AUDIO_* keys removed (no longer read).
       - GC: INCOMPLETE (measured 2026-08-28; re-read 2026-12-04) — the block
         predates GC's required set (AC_CLIENT_ASSERTION_PATH, the internal TLS
         keys, …) and still shows AC_CLIENT_ID / AC_CLIENT_SECRET, which GC
         does not read.
       - AC: complete (measured 2026-08-28).
     Do not read the MC or GC block as a working local configuration. -->

### Auth Controller

```bash
export DATABASE_URL="postgresql://darktower:dev_password_change_in_production@localhost:5432/dark_tower"
export REDIS_URL="redis://:dev_password_change_in_production@localhost:6379"
export AC_MASTER_KEY="<generated-base64-key>"  # Generate with: ./scripts/generate-master-key.sh
export RUST_LOG="info,ac_service=debug"
export BIND_ADDRESS="0.0.0.0:8082"
export OTLP_ENDPOINT="http://localhost:4317"
export OTEL_ENABLED="false"  # OTel span export is gated on the explicit boolean OTEL_ENABLED, NOT on OTLP_ENDPOINT being set;
# leaving this "false" means OTLP_ENDPOINT above has no effect. Enabling needs a reachable collector
# (init_otel probes eagerly and fails hard at startup).
```

**⚠️ CRITICAL**: Never commit `AC_MASTER_KEY` to git. Store in `.env` file (git-ignored).

#### Generating Master Encryption Key

The Auth Controller uses `AC_MASTER_KEY` to encrypt signing keys at rest using AES-256-GCM. This key must be cryptographically secure (32 bytes, base64-encoded).

**Generate a secure key**:
```bash
./scripts/generate-master-key.sh
```

Or manually with OpenSSL:
```bash
openssl rand -base64 32
```

**Security requirements**:
- ✅ Use OpenSSL or equivalent CSPRNG
- ✅ Store in `.env` file (never commit)
- ❌ Never log the key
- ❌ Never expose in API responses
- ❌ Never use weak/predictable values

#### TLS Certificates for Local Development

Auth Controller requires TLS for HTTPS and services need AC's certificate for JWKS certificate pinning (MITM protection).

**Generate self-signed certificates**:
```bash
./scripts/generate-dev-certs.sh
```

This creates:
- `infra/docker/certs/auth-localhost.key` - Private key
- `infra/docker/certs/auth-localhost.crt` - Certificate (services pin this)

**Start Auth Controller with TLS**:
```bash
export TLS_CERT_PATH="infra/docker/certs/auth-localhost.crt"
export TLS_KEY_PATH="infra/docker/certs/auth-localhost.key"
cargo run --bin auth-controller
```

#### Service Registration Workflow

Before other services (GC, MC, MH) can authenticate, they must be registered with Auth Controller to receive OAuth 2.0 credentials.

**1. Start Auth Controller**:
```bash
cargo run --bin auth-controller
```

**2. Register a service** through the admin API, with a token for the bootstrap admin
client (start AC with `AC_BOOTSTRAP_ADMIN_CLIENT_ID` and `AC_BOOTSTRAP_ADMIN_CLIENT_SECRET`
set; the secret is 32-72 bytes — see `docs/runbooks/ac-service-deployment.md`, "Bootstrap
admin client"):
```bash
ADMIN_TOKEN=$(curl -sf -X POST http://localhost:8082/api/v1/auth/service/token \
  -H 'Content-Type: application/json' \
  -d "{\"grant_type\":\"client_credentials\",\"client_id\":\"$AC_BOOTSTRAP_ADMIN_CLIENT_ID\",\"client_secret\":\"$AC_BOOTSTRAP_ADMIN_CLIENT_SECRET\"}" \
  | jq -r .accessToken)
curl -sf -X POST http://localhost:8082/api/v1/admin/clients \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' \
  -d '{"service_type":"global-controller","region":"us-west-1"}'
```

This returns `client_id` and `client_secret`. Save these to the service's `.env`:
```bash
# Global Controller .env
AC_CLIENT_ID=<generated-client-id>
AC_CLIENT_SECRET=<generated-client-secret>
AC_URL=http://localhost:8082
```

**3. Start the service**:
```bash
# Service automatically acquires token on startup using client credentials
cargo run --bin global-controller
```

**Manual registration** (without script):
```bash
curl -X POST http://localhost:8082/api/v1/admin/services/register \
  -H "Content-Type: application/json" \
  -d '{"service_type": "meeting-controller", "region": "us-west-1"}'
```

### Global Controller

```bash
export DATABASE_URL="postgresql://darktower:dev_password_change_in_production@localhost:5432/dark_tower"
export REDIS_URL="redis://:dev_password_change_in_production@localhost:6379"
export RUST_LOG="info,global_controller=debug"
export AC_CLIENT_ID="<from-service-registration>"
export AC_CLIENT_SECRET="<from-service-registration>"
export AC_URL="http://localhost:8082"
export OTLP_ENDPOINT="http://localhost:4317"
export OTEL_ENABLED="false"  # OTel span export is gated on the explicit boolean OTEL_ENABLED, NOT on OTLP_ENDPOINT being set;
# leaving this "false" means OTLP_ENDPOINT above has no effect. Enabling needs a reachable collector
# (init_otel probes eagerly and fails hard at startup).
# GC also reads OTEL_COLLECTOR_ENDPOINT (the :4318 OTLP-HTTP endpoint its /api/v1/telemetry
# proxy forwards browser spans to). Its compiled-in default points at the in-cluster
# otel-collector, unresolvable bare-metal, so set it for a local run. Write the BARE base with
# NO /v1/... suffix -- GC appends the per-signal path itself; a suffixed value double-appends
# and 502s (see docs/TODO.md OTEL_COLLECTOR_ENDPOINT double-suffix entry).
export OTEL_COLLECTOR_ENDPOINT="http://localhost:4318"
```

### Meeting Controller

<!-- ANCHOR (DRY): this block is COMPLETE against MC's required set as of
     2026-10-22 (story 3 MC-A) — every ConfigError::MissingEnvVar in
     crates/mc-service/src/config.rs::Config::from_vars(). VALUES mirror
     infra/services/mc-service/config.env (MC-only knobs, including the
     minimum keyframe interval) and
     infra/services/media-codec-profile/profile.env (the eight shared MEDIA_*
     encoding keys, also read by MH); those files are the single homes — if
     they disagree, they win. The four RETIRED keys (MC_MAX_RECEIVE_SLOTS,
     MC_AUDIO_*) are no longer read and are deliberately absent here. MC logs
     the effective values at startup (max_audio_receive_slots,
     max_video_receive_slots, audio_*, video_* fields). -->

```bash
export REDIS_URL="redis://:dev_password_change_in_production@localhost:6379"
# The log target is the crate name, mc_service (not "meeting_controller").
export RUST_LOG="info,mc_service=debug"
# MC reads MC_WEBTRANSPORT_BIND_ADDRESS, not the unprefixed BIND_ADDRESS (which it ignores).
export MC_WEBTRANSPORT_BIND_ADDRESS="0.0.0.0:4433"
# Advertised addresses (required). gRPC is what GC dials; WebTransport is what clients dial.
export MC_GRPC_ADVERTISE_ADDRESS="https://localhost:50052"
export MC_WEBTRANSPORT_ADVERTISE_ADDRESS="https://localhost:4433"
# TLS for WebTransport (required). Generate with ./scripts/generate-dev-certs.sh.
export MC_TLS_CERT_PATH="infra/docker/certs/mc-webtransport.crt"
export MC_TLS_KEY_PATH="infra/docker/certs/mc-webtransport.key"
# Credential to AC (required): a Kubernetes service account token for ServiceAccount
# mc-service, audience ac-service (ADR-0041). There is no client id or secret.
#   kubectl create token mc-service -n dark-tower --audience ac-service > /tmp/mc-sa-token
export AC_CLIENT_ASSERTION_PATH="/tmp/mc-sa-token"
# Session binding token secret (required; base64).
export MC_BINDING_TOKEN_SECRET="<generate: openssl rand -base64 32>"
# AC endpoints (required). MC reads AC_ENDPOINT, NOT AC_URL.
export AC_ENDPOINT="https://ac-service.dark-tower:8082"   # TLS only (ADR-0041); verified against the internal CA bundle
export AC_JWKS_URL="https://ac-service.dark-tower:8082/.well-known/jwks.json"
# Client-facing media signalling (required).
export MC_MAX_RECEIVE_CAPABILITY_DECLARATIONS="64"
export MC_KEK_ROTATION_DEBOUNCE_SECONDS="60"
export MC_MEDIA_CONNECT_SETTLE_MS="1500"
# Capacity caps (required since story 4 MC-A, R-37): missing, unparseable or 0 refuses boot.
export MC_MAX_MEETINGS="1000"
export MC_MAX_PARTICIPANTS="10000"
# Story 3 per-kind receive-slot caps (required). Video 0 is the video-off lever.
export MC_MAX_AUDIO_RECEIVE_SLOTS="8"
export MC_MAX_VIDEO_RECEIVE_SLOTS="4"
# Story 3 minimum keyframe interval MC directs (required; MC-only, not a profile key).
export MC_VIDEO_MIN_KEYFRAME_INTERVAL_MS="500"
# Story 3 shared media codec profile (required). Home: infra/services/media-codec-profile/profile.env.
export MEDIA_VIDEO_CODEC="vp8"
export MEDIA_VIDEO_WIDTH="640"
export MEDIA_VIDEO_HEIGHT="360"
export MEDIA_VIDEO_FRAME_RATE_HZ="30"
export MEDIA_VIDEO_MAX_BITRATE_BPS="800000"
export MEDIA_AUDIO_CODEC="opus"
export MEDIA_AUDIO_MAX_BITRATE_BPS="48000"
export MEDIA_AUDIO_FRAME_RATE_HZ="50"
export OTLP_ENDPOINT="http://localhost:4317"
export OTEL_ENABLED="false"  # OTel span export is gated on the explicit boolean OTEL_ENABLED, NOT on OTLP_ENDPOINT being set;
# leaving this "false" means OTLP_ENDPOINT above has no effect. Enabling needs a reachable collector
# (init_otel probes eagerly and fails hard at startup).
```

### Media Handler

<!-- ANCHOR (DRY): this block is COMPLETE against MH's required set as of
     2026-09-23 — every ConfigError::MissingEnvVar in
     crates/mh-service/src/config.rs::Config::from_vars() (which since story 2
     task 8 includes the four egress-budget keys and the four ADR-0036 §8
     bounds), plus MH_MAX_REGISTERED_MEETINGS and
     MH_MAX_SOURCE_STREAMS_PER_MEETING (both required), plus the story-3
     stream keys MH-A1/MH-A2 make required (MH-B adds none: keyframe and
     recovery requests have no keys). VALUES
     mirror infra/services/mh-service/config.env (the budget mirrors the Kind
     overlay's, so a local run is not starved) and, for the four MEDIA_* keys,
     infra/services/media-codec-profile/profile.env; those files are the
     single homes — if they disagree, they win. MH_POD_MEMORY_LIMIT_BYTES is
     injected in-cluster by the downward API from resources.limits.memory (no
     ConfigMap key); set it by hand for a local run. MH_MAX_STREAMS is
     deliberately absent: it is retired and no longer read, as are
     MH_STREAM_COST_* and MH_MAX_MUTED_SOURCES_PER_MEETING (both stream costs are
     derived from the MEDIA_* profile keys above). -->

```bash
# The log target is the crate name, mh_service (not "media_handler").
export RUST_LOG="info,mh_service=debug"
# MH reads MH_WEBTRANSPORT_BIND_ADDRESS, not the unprefixed BIND_ADDRESS (which it ignores).
export MH_WEBTRANSPORT_BIND_ADDRESS="0.0.0.0:4434"
# Advertised addresses (required). gRPC is what MC dials; WebTransport is what clients dial.
export MH_GRPC_ADVERTISE_ADDRESS="https://127.0.0.1:50053"   # an IP literal: GC refuses a hostname here
export MH_WEBTRANSPORT_ADVERTISE_ADDRESS="https://localhost:4434"
# TLS for WebTransport (required). Generate with ./scripts/generate-dev-certs.sh.
export MH_TLS_CERT_PATH="infra/docker/certs/mh-webtransport.crt"
export MH_TLS_KEY_PATH="infra/docker/certs/mh-webtransport.key"
# OAuth client credentials (required). MH reads MH_-prefixed names, NOT AC_CLIENT_ID/AC_CLIENT_SECRET.
# Credential to AC: a Kubernetes service account token for ServiceAccount mh-service,
# audience ac-service (ADR-0041). There is no client id or secret.
#   kubectl create token mh-service -n dark-tower --audience ac-service > /tmp/mh-sa-token
export AC_CLIENT_ASSERTION_PATH="/tmp/mh-sa-token"
# AC endpoints (required). MH reads AC_ENDPOINT, NOT AC_URL.
export AC_ENDPOINT="https://ac-service.dark-tower:8082"   # TLS only (ADR-0041); verified against the internal CA bundle
export AC_JWKS_URL="https://ac-service.dark-tower:8082/.well-known/jwks.json"
# QUIC transport parameters (required; ADR-0036 §1).
export MH_MAX_CONCURRENT_UNI_STREAMS="64"
export MH_DATAGRAM_BUFFER_AUDIO_FRAMES="32"
export MH_KEEPALIVE_INTERVAL_MS="2000"
# QUIC idle timeout (required; >= 3 x keepalive, sized to MC's MC_MH_HEARTBEAT_TIMEOUT_MS).
export MH_MAX_IDLE_TIMEOUT_MS="6000"
export MH_MAX_CONNECTIONS="500"
# Drain budget (required): MH drains for grace - 5 s on SIGTERM. In-cluster this is derived from the
# pod's grace period; locally, set it.
export MH_TERMINATION_GRACE_SECONDS="35"
# Owner-silence release (required, 300..=3600).
export MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS="900"
# Egress-budget chain (required).
export MH_EGRESS_BUDGET_BPS="82640000"
export MH_EGRESS_REJECTION_RATIO_THRESHOLD="0.05"
export MH_MAX_REGISTERED_MEETINGS="8192"
# ADR-0036 §8 policy bounds (required).
export MH_MAX_EGRESS_STREAMS_PER_MEETING="512"
export MH_MAX_CANDIDATE_SOURCES_PER_EGRESS="16"
export MH_MAX_TOTAL_EGRESS_EDGES="65536"
export MH_POLICY_APPLY_TIMEOUT_MS="1000"
# Story 3 stream keys (required since MH-A1 / MH-A2).
export MH_MAX_SOURCE_STREAMS_PER_MEETING="1024"
export MH_STREAM_OPENS_PER_CONNECTION_PER_SEC="10"
export MH_EGRESS_STREAM_BACKLOG_BYTES="262144"
export MH_STREAM_MID_FRAME_STALL_MS="1000"
# Pod memory limit in bytes (required once MH-A2 lands). In-cluster: downward API from
# resources.limits.memory, never a ConfigMap key. Locally: the memory you allow the process.
export MH_POD_MEMORY_LIMIT_BYTES="1073741824"
# Story 3 shared media codec profile, the four keys MH reads (required since MH-A1).
# Home: infra/services/media-codec-profile/profile.env.
export MEDIA_VIDEO_MAX_BITRATE_BPS="800000"
export MEDIA_VIDEO_FRAME_RATE_HZ="30"
export MEDIA_AUDIO_MAX_BITRATE_BPS="48000"
export MEDIA_AUDIO_FRAME_RATE_HZ="50"
export OTLP_ENDPOINT="http://localhost:4317"
export OTEL_ENABLED="false"  # OTel span export is gated on the explicit boolean OTEL_ENABLED, NOT on OTLP_ENDPOINT being set;
# leaving this "false" means OTLP_ENDPOINT above has no effect. Enabling needs a reachable collector
# (init_otel probes eagerly and fails hard at startup).
```

### Using .env File

Create `.env` in project root (use `.env.example` as template):

```bash
# Database
DATABASE_URL=postgresql://darktower:dev_password_change_in_production@localhost:5432/dark_tower

# Redis
REDIS_URL=redis://:dev_password_change_in_production@localhost:6379

# Auth Controller - Master key (GENERATE with: ./scripts/generate-master-key.sh)
AC_MASTER_KEY=<generated-key>

# Service credentials (generated by Auth Controller registration)
AC_CLIENT_ID=<from-registration>
AC_CLIENT_SECRET=<from-registration>
AC_URL=http://localhost:8082

# Logging
RUST_LOG=info

# Observability
OTLP_ENDPOINT=http://localhost:4317
# OTel span export is OFF unless OTEL_ENABLED=true; setting OTLP_ENDPOINT alone does nothing.
# Enabling requires a reachable collector (init_otel fails hard at startup if it is not).
OTEL_ENABLED=false
# GC only: bare base, NO /v1/... suffix (GC appends the per-signal path itself).
OTEL_COLLECTOR_ENDPOINT=http://localhost:4318
```

**⚠️ WARNING**: `.env` is git-ignored and contains secrets. Never commit it.

Load with:
```bash
set -a; source .env; set +a
```

`set -a` is required, not cosmetic. The template uses bare `KEY=value`, so a plain
`source .env` creates **shell** variables — child processes (`cargo run`) inherit only
*exported* ones and would see none of them. The failure is silent and easy to miss:
assigning to a name that is already exported in your shell preserves that export
attribute, so `source .env` appears to work for whichever variables your environment
happened to already carry, and quietly does nothing for the rest. In a clean shell it
exports nothing at all. `OTEL_ENABLED` is exactly the kind of new variable that will
not be in anyone's ambient environment.

Or use `.env` file automatically with tools like `direnv` or `cargo-watch`.

## Troubleshooting

### Port Already in Use

```bash
# Find process using port 5432
lsof -i :5432

# Kill process
kill -9 <PID>

# Or change port in docker-compose.yml
```

### Docker Permission Issues

```bash
# Add user to docker group (Linux)
sudo usermod -aG docker $USER
newgrp docker
```

### Build Error: Missing C Compiler

**Error**:
```
error: linker `cc` not found
  |
  = note: No such file or directory (os error 2)

error: could not compile `ring` due to 1 previous error
```

**Cause**: Missing C compiler toolchain. Dark Tower's cryptography libraries (`ring`, `rustls`, `bcrypt`) require a C compiler to build native code.

**Solution**:
```bash
# Ubuntu/Debian/WSL2
sudo apt install build-essential

# macOS
xcode-select --install

# Fedora/RHEL
sudo dnf groupinstall "Development Tools"

# Windows: Use WSL2 or install Visual Studio with C++ workload
```

After installing, run `cargo clean && cargo build` to rebuild from scratch.

### Build Error: Missing Protocol Buffer Compiler

**Error**:
```
error: failed to run custom build command for `proto-gen`
--- stderr
Error: Custom { kind: NotFound, error: "protoc failed: No such file or directory" }
```

**Cause**: The `proto-gen` crate requires the Protocol Buffer compiler (`protoc`) to generate Rust code from `.proto` files.

**Solution**:
```bash
# Ubuntu/Debian
sudo apt install protobuf-compiler

# macOS
brew install protobuf

# Verify installation
protoc --version  # Should show version 3.0+
```

### Rust Build Errors

```bash
# Update Rust
rustup update

# Clean build cache
cargo clean

# Rebuild
cargo build
```

### Database Connection Errors

```bash
# Verify PostgreSQL is running
docker-compose ps postgres

# Check logs
docker-compose logs postgres

# Verify connection string
psql "postgresql://darktower:dev_password_change_in_production@localhost:5432/dark_tower" -c "SELECT 1"
```

### Redis Connection Errors

```bash
# Verify Redis is running
docker-compose ps redis

# Test connection
redis-cli -h localhost -p 6379 -a dev_password_change_in_production ping
```

## Performance Tips

### Faster Builds

```bash
# Use sccache for caching
cargo install sccache
export RUSTC_WRAPPER=sccache

# Use mold linker (Linux)
sudo apt install mold
export RUSTFLAGS="-C link-arg=-fuse-ld=mold"
```

### Parallel Compilation

Add to `~/.cargo/config.toml`:

```toml
[build]
jobs = 8  # Number of CPU cores
```

### Release Builds for Performance Testing

```bash
# Build with optimizations
cargo build --release

# Run optimized binary
./target/release/global-controller
```

## IDE Setup

### VS Code

Recommended extensions:
- `rust-analyzer`: Rust language server
- `CodeLLDB`: Debugging support
- `Even Better TOML`: TOML syntax highlighting
- `Crates`: Dependency management
- `TODO Highlight`: Track TODOs

### IntelliJ IDEA / CLion

- Install Rust plugin
- Configure Rust toolchain
- Enable Clippy and rustfmt

## Contributing

See `CONTRIBUTING.md` for:
- Code style guidelines
- Pull request process
- Issue reporting
- Communication channels

## Resources

- [Rust Book](https://doc.rust-lang.org/book/)
- [Tokio Tutorial](https://tokio.rs/tokio/tutorial)
- [Quinn Documentation](https://docs.rs/quinn/)
- [Protocol Buffers Guide](https://protobuf.dev/)
- [WebTransport Explainer](https://w3c.github.io/webtransport/)

## Getting Help

- Check existing [issues](https://github.com/nbuckles13/dark_tower/issues)
- Read the [documentation](docs/)
- Ask in discussions

## Next Steps

Once your environment is set up:

1. Read [ARCHITECTURE.md](ARCHITECTURE.md) to understand the system
2. Review [API_CONTRACTS.md](API_CONTRACTS.md) for API details
3. Check the [Project Board](https://github.com/nbuckles13/dark_tower/projects) for tasks
4. Pick an issue labeled `good-first-issue` to start contributing

Happy coding!
