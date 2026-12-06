# Dark Tower - Development Guide

This guide helps you set up your local development environment for Dark Tower.

> The services, their datastores and the observability stack run in a Kind cluster: see [LOCAL_DEVELOPMENT.md](LOCAL_DEVELOPMENT.md). There is no host-run mode and no docker-compose stack (ADR-0041): every internal link is TLS with certificates from the cluster's internal CA. This guide covers the toolchain, building, testing and code quality.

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

### 2. Start the Cluster

PostgreSQL, Redis, the four services and the observability stack (Prometheus, Grafana,
Loki, the OTel collector) all run in a local Kind cluster:

```bash
./infra/kind/scripts/setup.sh
```

[LOCAL_DEVELOPMENT.md](LOCAL_DEVELOPMENT.md) covers prerequisites, what the script creates,
how to reach each component and how to tear it down. Unit and integration tests do not
need the cluster (see [Testing](#testing)).

### 3. Verify the Cluster

```bash
kubectl get pods -n dark-tower
kubectl get pods -n dark-tower-observability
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

### 5. Run the services

The services (AC, GC, MC, MH) run in the Kind cluster, not with `cargo run` on the host:

```bash
./infra/kind/scripts/setup.sh    # first time: cluster, platform, application
./infra/kind/scripts/deploy.sh   # after a change: rolls only what changed
```

See [LOCAL_DEVELOPMENT.md](LOCAL_DEVELOPMENT.md).

### 6. Run the Client

The browser client is `packages/web-app` (pnpm + Nx); see
[packages/web-app/README.md](../packages/web-app/README.md).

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

### Database and Redis

Both run in the cluster and serve TLS only. To connect to PostgreSQL, run migrations or
reset the database, see "Database Operations" in [LOCAL_DEVELOPMENT.md](LOCAL_DEVELOPMENT.md).
Redis is not forwarded to the host; reach it from its own pod:

```bash
kubectl exec -n dark-tower -c redis redis-0 -- redis-cli -s /var/run/redis/redis.sock ping
```

The Rust integration tests use their own throwaway PostgreSQL and Redis
(`docker-compose.test.yml`, started by `scripts/lang/rust/test.sh`), not the cluster's.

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

Open Prometheus: `https://localhost:9090` (TLS only; see `docs/LOCAL_DEVELOPMENT.md` "Access Services" for the certificate)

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

Open Grafana: `https://localhost:3000` (TLS only, as above)
- Username: `admin`
- Password: `admin`

#### Viewing Traces

There is no trace UI. AC, GC and MC export spans to the OTel collector, which writes them
to its own log:

```bash
kubectl logs -n dark-tower deployment/otel-collector --tail=100
```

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

## Configuration

A service's configuration is its environment, and every key is required: a service refuses
to start naming the first key it is missing. The complete, working set for each service is
the one the cluster runs:

| Service | Configuration | What it requires |
|---------|---------------|------------------|
| Auth Controller | `infra/services/ac-service/config.env` | `crates/ac-service/src/config.rs` |
| Global Controller | `infra/services/gc-service/config.env` | `crates/gc-service/src/config.rs` |
| Meeting Controller | `infra/services/mc-service/config.env` | `crates/mc-service/src/config.rs` |
| Media Handler | `infra/services/mh-service/config.env` | `crates/mh-service/src/config.rs` |

The Kind overlay (`infra/kubernetes/overlays/kind/services/`) patches a few keys, and each
workload manifest adds the per-pod values and Secrets. `dt-guard env-config` checks the
manifests against what each service reads. Each service's deployment runbook
(`docs/runbooks/*-deployment.md`) describes its keys.

A service cannot be started on a bare machine (ADR-0041): it needs a certificate from the
cluster's internal CA, that CA's bundle and, for GC, MC and MH, a Kubernetes service account
token that AC validates with the cluster's API server. Iterate by deploying to the Kind
cluster: `./infra/kind/scripts/deploy.sh` rolls only what changed.

### Secrets

`AC_MASTER_KEY` encrypts AC's signing keys at rest (AES-256-GCM; 32 random bytes, base64).
Generate one with `./scripts/generate-master-key.sh` or `openssl rand -base64 32`. Never
commit it, log it or return it from an API. In Kind, `infra/kind/scripts/provision.sh`
creates the Secrets.

### Service Registration

GC, MC and MH are not registered with a client secret (ADR-0041). Each runs in the cluster as its own Kubernetes ServiceAccount and authenticates to Auth Controller with its pod's service account token; AC's client record for each names that service account. In Kind those records are written by `infra/kind/scripts/deploy.sh` (`seed_test_data`).

Clients that are not pods — a test, an operator — are created through AC's admin API with a token for the bootstrap admin client, and do receive a `client_id` and `client_secret`: see `docs/runbooks/ac-service-deployment.md`, "Bootstrap admin client".

## Troubleshooting

### Port Already in Use

```bash
# Find process using port 5432
lsof -i :5432

# Kill process
kill -9 <PID>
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
# Verify PostgreSQL is running, and read its logs
kubectl get pod postgres-0 -n dark-tower
kubectl logs -n dark-tower -c postgres postgres-0 --tail=50

# Verify the server answers
kubectl exec -n dark-tower -c postgres postgres-0 -- sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "SELECT 1"'   # in-pod, local socket (the server is TLS only on the network)
```

### Redis Connection Errors

```bash
# Verify Redis is running, and that it answers (in-pod, local socket; the server is TLS only on the network)
kubectl get pod redis-0 -n dark-tower
kubectl exec -n dark-tower -c redis redis-0 -- redis-cli -s /var/run/redis/redis.sock ping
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
