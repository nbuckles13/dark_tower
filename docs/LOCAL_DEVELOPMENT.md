# Local Development Guide

This guide covers setting up and using the Dark Tower local development environment.

## Overview

Dark Tower uses a **single-tier local development environment** with full production parity (see [ADR-0013](decisions/adr-0013-local-development-environment.md)).

**Key features:**
- kind cluster with Calico CNI (NetworkPolicy enforcement)
- Full observability: Prometheus, Grafana (pre-configured), Loki
- PostgreSQL and Redis
- Same environment for development and CI
- ~2-3 minute one-time setup per session

## Prerequisites

### Required Tools

```bash
# kind - Kubernetes in Docker
# macOS
brew install kind

# Linux (via go install)
go install sigs.k8s.io/kind@latest

# Or download binary
# (v0.33.0 or newer: provision.sh pins a Kubernetes 1.35 node image)
curl -Lo ./kind https://kind.sigs.k8s.io/dl/v0.33.0/kind-linux-amd64
chmod +x ./kind
sudo mv ./kind /usr/local/bin/kind

# kubectl - Kubernetes CLI
# macOS
brew install kubectl

# Linux
curl -LO "https://dl.k8s.io/release/$(curl -L -s https://dl.k8s.io/release/stable.txt)/bin/linux/amd64/kubectl"
chmod +x kubectl
sudo mv kubectl /usr/local/bin/

# Verify installations
kind version
kubectl version --client
```

### Container Runtime

The setup script uses **Podman** (preferred) or Docker:

#### Installing Podman (Recommended)

```bash
# Ubuntu/Debian
sudo apt-get update
sudo apt-get install -y podman

# Fedora
sudo dnf install -y podman

# macOS
brew install podman

# Verify
podman --version

# Recommended: Create docker alias for compatibility
alias docker='podman'
alias docker-compose='podman-compose'
echo "alias docker='podman'" >> ~/.bashrc
echo "alias docker-compose='podman-compose'" >> ~/.bashrc
```

> **Note**: The docker alias is recommended because Claude agents will frequently use `docker` commands instead of `podman`. Without this alias, you'll encounter permission prompts or failed commands during AI-assisted development.

**Why Podman?**
- **Rootless**: Better security, no daemon running as root
- **Daemonless**: No background daemon required
- **Docker-compatible**: Drop-in replacement for Docker CLI
- **Production-aligned**: Same container runtime concepts

#### Using Docker (Alternative)

If you prefer Docker, the setup script will detect and use it automatically:

```bash
# macOS
brew install --cask docker

# Linux (Ubuntu/Debian)
curl -fsSL https://get.docker.com -o get-docker.sh
sudo sh get-docker.sh

# Verify
docker --version
```

### System Limits (Linux/WSL2)

Running Kind clusters (especially multiple concurrent clusters for devloop) requires increased system limits:

```bash
# Check current limits
sysctl fs.inotify.max_user_instances fs.inotify.max_user_watches
sysctl kernel.keys.maxkeys kernel.keys.maxbytes

# Increase (immediate)
sudo sysctl fs.inotify.max_user_instances=1024
sudo sysctl fs.inotify.max_user_watches=1048576
sudo sysctl kernel.keys.maxkeys=5000
sudo sysctl kernel.keys.maxbytes=5000000

# Persist across reboots
cat <<EOF | sudo tee /etc/sysctl.d/99-kind.conf
fs.inotify.max_user_instances=1024
fs.inotify.max_user_watches=1048576
kernel.keys.maxkeys=5000
kernel.keys.maxbytes=5000000
EOF
```

> **inotify**: Without increased limits, kube-proxy CrashLoopBackOff with "too many open files," Calico init fails, all pods stuck in Pending.
>
> **kernel keyrings**: Container runtimes (runc) create a session keyring per container for credential isolation. With multiple Kind clusters (~50-80+ containers), the default per-user limit of 200 keys is exhausted. Symptom: pods stuck in ContainerCreating/CrashLoopBackOff with `unable to create session key: disk quota exceeded`.

### Optional Tools

```bash
# sqlx-cli - only for AUTHORING migrations and the unit-test DB. The Kind
# cluster does NOT need it: deploy.sh runs migrations in-cluster (the db-migrate
# Job, ADR-0038). Match the workspace's sqlx version (Cargo.lock):
cargo install sqlx-cli --locked --no-default-features --features postgres --version "=$(source infra/lib/cargo-lock-version.sh && cargo_lock_version Cargo.lock sqlx)"

# psql - PostgreSQL client (for direct database access)
# macOS
brew install postgresql

# Ubuntu/Debian
sudo apt-get install postgresql-client

# Fedora
sudo dnf install postgresql

# Verify
psql --version
```

## Quick Start

### 1. Create the Cluster

```bash
# Bring the cluster up to date (provision, then deploy, then port-forwards)
./infra/kind/scripts/setup.sh
```

The dev cluster has two layers with different lifecycles (ADR-0038), and `setup.sh` runs both:

1. **Provision** (`./infra/kind/scripts/provision.sh`) — the PLATFORM: the kind cluster
   (Calico CNI, namespaces) and its Secret/TLS material (dev certs, the AC and MC/MH TLS
   Secrets). It is rebuilt ONLY when its **blueprint** changed — a content hash of the kind
   config, the kind version, the provisioning scripts and the public TLS leaf certs, recorded
   in the cluster (`kube-system/configmap/devloop-blueprint`) after a successful build. Every
   run prints one `BLUEPRINT ACTION=… REASON=…` line; `./infra/kind/scripts/provision.sh
   --blueprint` prints the render itself. A renewed 14-day WebTransport leaf changes the
   blueprint, so a long-lived cluster rebuilds about every 13 days.
2. **Deploy** (`./infra/kind/scripts/deploy.sh`) — the APPLICATION, converged on every run:
   build every first-party image (AC, GC, MC, MH and the `db-migrate` migrations image), tag
   each by its own content (`localhost/<name>:sha-<image id>`) and load it into kind when the
   node lacks it; PostgreSQL and Redis; database migrations as an in-cluster Job
   (`db-migrate-<hash>`); seed the test + demo organizations; the OTel collector; the ONE
   environment root (services, collector, observability stack); wait for every rollout.
3. Port-forwarding and the access summary (host conveniences).

**To deploy code or config changes: `./infra/kind/scripts/deploy.sh`** (from the devloop
container: `dev-cluster deploy`). Only workloads whose image or configuration actually changed
roll; nothing is restarted unconditionally. `deploy.sh` refuses a cluster whose platform is
missing, half-built or stale, naming `provision.sh`. Out-of-band `kubectl` edits are
overwritten by the next deploy — the tree is the source of truth.

**Note**: the services run in-cluster, deployed by deploy.sh. Running a service from source
outside the cluster is not supported (ADR-0041: every service needs the cluster's internal CA,
a certificate issued by it, and — for GC, MC and MH — a Kubernetes service account token).

> Running the **browser client** against this cluster has its own runbook:
> `docs/runbooks/client-dev-local.md` (two-machine Windows/WSL2 topology, first-run failure modes).

**First-time setup takes ~2-3 minutes.** The infrastructure stays up, so you only do this once per session.

### 2. Access Services

After setup completes, services are available at:

| Service | URL | Credentials |
|---------|-----|-------------|
| **Grafana** | https://localhost:3000 (TLS only; see below) | admin / admin |
| **Prometheus** | https://localhost:9090 (TLS only; see below) | - |
| **Loki** | https://localhost:3100 (TLS only; see below) | (via Grafana Explore) |
| **PostgreSQL** | localhost:5432 (TLS only; see "Connecting to Database") | darktower / dev_password_change_in_production |
| **Redis** | not forwarded (TLS only, in-cluster): `kubectl exec -n dark-tower -c redis redis-0 -- redis-cli -s /var/run/redis/redis.sock ping` | from the pod's own environment |

**The observability stack serves TLS only** (ADR-0041 §5), with certificates from the
cluster's internal CA issued for the in-cluster service names. A browser at `localhost`
therefore warns about the certificate — accept it for local use. From a shell, verify
properly: trust the internal CA bundle and name the service the certificate is for.

```bash
kubectl get configmap internal-ca-bundle -n dark-tower \
  -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/internal-ca.pem
PROM=prometheus.dark-tower-observability.svc.cluster.local
curl --cacert /tmp/internal-ca.pem --connect-to "$PROM:9090:localhost:9090" \
  "https://$PROM:9090/api/v1/query?query=up"
```

The same works for `grafana.dark-tower-observability.svc.cluster.local` (port 3000) and
`loki.dark-tower-observability.svc.cluster.local` (port 3100).

**Grafana is pre-configured** with:
- Prometheus datasource
- Loki datasource
- AC Service dashboard

### 3. Iterate on a service

The services run in the cluster. After a code or config change:

```bash
./infra/kind/scripts/deploy.sh
```

Only the workloads whose image or configuration changed roll; logs land in Loki and metrics in
Prometheus. There is no host-run mode: a service cannot start without the cluster's internal
CA, a certificate issued by it and (for GC, MC and MH) a Kubernetes service account token
(ADR-0041). (Skaffold was retired by ADR-0038, and the Telepresence `iterate.sh` by ADR-0041.)

### 4. View Logs and Metrics

**Grafana (recommended):**
```bash
# Open Grafana
open https://localhost:3000  # macOS
xdg-open https://localhost:3000  # Linux

# Navigate to:
# - Dashboards > AC Service Dashboard (metrics)
# - Explore > Loki (logs)
```

**kubectl (direct):**
```bash
# View AC service logs
kubectl logs -f -n dark-tower -l app=ac-service

# View all pods
kubectl get pods -A

# Describe a pod
kubectl describe pod -n dark-tower <pod-name>
```

### 5. Teardown

When you're done:

```bash
./infra/kind/scripts/teardown.sh
```

This deletes the cluster and cleans up port-forwards.

## Development Workflow

### Unit Tests (No Cluster Required)

For unit and integration tests, only the test database is needed:

```bash
# Start test database
podman-compose -f docker-compose.test.yml up -d
# Or with Docker: docker-compose -f docker-compose.test.yml up -d

# Run tests
export DATABASE_URL="postgresql://postgres:postgres@localhost:5433/dark_tower_test"
cargo test --workspace

# Run with coverage
cargo llvm-cov --workspace --lcov --output-path lcov.info

# Stop test database
podman-compose -f docker-compose.test.yml down
```

### Cluster Tests (env-tests)

The `env-tests` crate contains tests that run against a deployed cluster:

```bash
# 1. Start the cluster (once per session)
./infra/kind/scripts/setup.sh

# 2. Run env-tests
cargo test -p env-tests --features smoke        # Quick health checks (~30s)
cargo test -p env-tests --features flows        # Auth flow tests (~2-3min)
cargo test -p env-tests --features observability # Metrics/logs validation
cargo test -p env-tests --features all          # Everything

# 3. When done, teardown
./infra/kind/scripts/teardown.sh
```

**Feature flags:**
| Feature | Purpose | Duration |
|---------|---------|----------|
| `smoke` | Basic health checks | ~30s |
| `flows` | Service flow validation | ~2-3min |
| `observability` | Metrics and logs | ~30s |
| `resilience` | Pod restarts, chaos | ~5min |
| `all` | All of the above | ~10min |

**Service clients:** none is seeded for tests. Each env-test creates its own through AC's
admin API with the cluster's bootstrap admin credential (Secret
`dark-tower/ac-bootstrap-admin`, exported to the suite by `scripts/layer7.sh` as
`ENV_TEST_ADMIN_CLIENT_ID` / `ENV_TEST_ADMIN_CLIENT_SECRET`). See
`crates/env-tests/README.md`, "Service Credentials".

**Why separate test database?**
- Different port (5433 vs 5432) avoids conflicts with dev cluster
- Isolated data for tests
- Can run tests while dev cluster is running

### Database Operations

#### Running Migrations

The Kind cluster's database is migrated by an in-cluster Job, never from the host
(ADR-0038 §2): every `deploy.sh` run builds the
`db-migrate` image from `migrations/` and runs `job/db-migrate-<hash>` to Complete BEFORE
any service rolls. An unchanged migration set keeps the same Job name, so it is a no-op.

```bash
# What ran (the deploy output also prints it):
kubectl get jobs -n dark-tower -l app=db-migrate
kubectl logs -n dark-tower -l app=db-migrate --prefix --tail=-1   # the Job's pod stays until a newer Job replaces it
```

A failed Job fails deploy loudly (`MIGRATION_FAILURE: … REASON=migration-failed`) with its
logs. "previously applied but has been modified" means an applied migration file was edited:
restore it, or recreate the cluster (`teardown.sh`, then `setup.sh`) — there are no down-migrations;
never hand-edit `_sqlx_migrations`. See `docs/runbooks/devloop-validation.md` §6.7.

#### Creating Migrations

```bash
# Create a new migration
sqlx migrate add <name>

# Example:
sqlx migrate add add_user_sessions_table

# Edit the generated file in migrations/
# Then apply it to the dev cluster (runs the migration Job):
./infra/kind/scripts/deploy.sh
```

#### Connecting to Database

The in-cluster PostgreSQL serves TLS only (ADR-0041). From inside its pod, over the local socket:

```bash
kubectl exec -it -n dark-tower -c postgres postgres-0 -- sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB"'
```

From the host through the port-forward `setup.sh` starts, dial the forwarded address and verify the service's name (`setup.sh` prints the complete URL):

```bash
kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
psql "host=postgres.dark-tower.svc.cluster.local hostaddr=127.0.0.1 port=5432 user=darktower dbname=dark_tower sslmode=verify-full sslrootcert=/tmp/dt-ca.pem"
```

## Observability

### Metrics (Prometheus)

```bash
# Access Prometheus
open https://localhost:9090

# Example queries:
# - rate(http_requests_total[5m])
# - histogram_quantile(0.95, rate(http_request_duration_seconds_bucket[5m]))
```

### Dashboards (Grafana)

```bash
# Access Grafana
open https://localhost:3000  # admin/admin

# Pre-loaded dashboards:
# - AC Service Dashboard: Request rates, latency, token issuance, errors
```

Grafana is **fully provisioned** on startup with:
- Prometheus datasource
- Loki datasource
- AC service dashboard

No manual configuration needed!

### Logs (Loki)

```bash
# View logs in Grafana
open https://localhost:3000

# Navigate to Explore > Loki
# Example LogQL queries:
# - {namespace="dark-tower", app="ac-service"}
# - {namespace="dark-tower"} |= "error"
# - {namespace="dark-tower"} | json | level="error"
```

**Why Loki over kubectl logs?**
- Historical logs (survives pod restarts)
- Powerful filtering and search
- Correlation with metrics in same UI
- Same experience as production

## Environment Parity

The local environment matches CI and production:

```
Dev (kind + Podman)     CI (kind + Docker)     Production (EKS/GKE)
───────────────────     ──────────────────     ────────────────────
Calico CNI              Calico CNI             Calico (or similar)
Prometheus + Grafana    Prometheus + Grafana   Prometheus + Grafana
Loki                    Loki                   Loki
NetworkPolicy enforced  NetworkPolicy enforced NetworkPolicy enforced

Same manifests, same observability, same network policies
```

**Benefits:**
- Catch NetworkPolicy issues in development
- Reproduce CI failures locally
- Same debugging experience everywhere

## Troubleshooting

### Cluster Won't Start

```bash
# Check if cluster exists
kind get clusters

# Check cluster status
kubectl cluster-info --context kind-dark-tower

# View all pods
kubectl get pods -A

# Delete and recreate
./infra/kind/scripts/teardown.sh
./infra/kind/scripts/setup.sh
```

### kube-proxy CrashLoopBackOff / "too many open files"

This happens when inotify limits are too low, especially with multiple Kind clusters:

```bash
# Check if this is the issue
kubectl logs -n kube-system -l k8s-app=kube-proxy | grep "too many open files"

# Fix: increase inotify limits (see Prerequisites > System Limits above)
sudo sysctl fs.inotify.max_user_instances=1024

# Existing pods should self-heal after the limit increase
```

### Pods stuck with "disk quota exceeded" / session keyring errors

This happens when kernel keyring limits are exhausted by many containers:

```bash
# Check if this is the issue
kubectl describe pod -n <namespace> <pod> | grep "disk quota exceeded"

# Fix: increase keyring limits (see Prerequisites > System Limits above)
sudo sysctl kernel.keys.maxkeys=5000 kernel.keys.maxbytes=5000000

# Existing pods should self-heal after the limit increase
```

### Pods Not Ready

```bash
# Check pod status
kubectl get pods -A

# Describe pod to see events
kubectl describe pod -n dark-tower <pod-name>

# Check logs
kubectl logs -n dark-tower <pod-name>

# Check Calico
kubectl get pods -n kube-system -l k8s-app=calico-node
```

### Port-Forward Not Working

```bash
# Kill existing port-forwards
pkill -f "kubectl port-forward"

# Manually set up port-forwards
kubectl port-forward -n dark-tower svc/postgres 5432:5432 &
kubectl port-forward -n dark-tower-observability svc/grafana 3000:3000 &
kubectl port-forward -n dark-tower-observability svc/prometheus 9090:9090 &
kubectl port-forward -n dark-tower-observability svc/loki 3100:3100 &
```

### Database Connection Issues

```bash
# Check PostgreSQL pod
kubectl get pods -n dark-tower -l app=postgres

# Check PostgreSQL logs
kubectl logs -n dark-tower -l app=postgres

# Verify port-forward
ps aux | grep "kubectl port-forward.*postgres"

# Test connection
psql -h localhost -p 5432 -U darktower -d dark_tower
```

### Migrations Fail

```bash
# Check DATABASE_URL
echo $DATABASE_URL

# Verify database is accessible
psql $DATABASE_URL -c "SELECT 1"

# Check migration status (host sqlx-cli, against a DATABASE_URL you point it at)
sqlx migrate info

# Dev cluster: the migration Job's record
kubectl get jobs -n dark-tower -l app=db-migrate
```

### Grafana Not Showing Dashboards

Dashboards are content-addressed ConfigMaps mounted into the Grafana pod
(`docs/observability/dashboards.md` §Kubernetes), so applying the environment root
rolls Grafana whenever a dashboard changes. A restart is never the fix.

```bash
# Is every dashboard file mounted? Compare against infra/grafana/dashboards/*.json
kubectl exec -n dark-tower-observability deploy/grafana -- ls /var/lib/grafana/dashboards

# Is the running pod on the current render? (Should print nothing.)
kubectl diff -k infra/kubernetes/overlays/kind/observability/

# Check Grafana logs (provisioning errors name the offending file)
kubectl logs -n dark-tower-observability -l app=grafana
```

### Container Runtime Issues

**Podman:**
```bash
# Enable rootless mode
podman system migrate

# Check Podman info
podman info

# Test Podman
podman run hello-world
```

**Docker:**
```bash
# Check Docker daemon
docker info

# Restart Docker Desktop (macOS)
# Or restart Docker service (Linux)
sudo systemctl restart docker
```

## Advanced Usage

### Using NetworkPolicies

NetworkPolicies are enforced via Calico. Test them locally:

```bash
# Apply network policies
kubectl apply -f infra/services/ac-service/network-policy.yaml

# Test connectivity
kubectl run test-pod --rm -it --image=busybox -- sh

# Inside test-pod:
wget -O- http://ac-service.dark-tower:8082/health
```

### Chaos Testing Locally

LitmusChaos can be installed for local chaos testing:

```bash
# Install LitmusChaos
kubectl apply -f https://litmuschaos.github.io/litmus/litmus-operator-v3.0.0.yaml

# Run a chaos experiment
kubectl apply -f infra/chaos/pod-delete.yaml
```

### Performance Profiling

```bash
# Use Grafana to identify bottlenecks
# - Check p95/p99 latency in AC Service Dashboard
# - Identify slow queries in Loki
# - Correlate metrics with logs

# Use Rust profiling tools
cargo build --release
perf record -g ./target/release/auth-controller
perf report
```

## Common Commands

```bash
# === Cluster Management ===
./infra/kind/scripts/setup.sh          # Provision + deploy (+ port-forwards)
./infra/kind/scripts/provision.sh      # Platform only (rebuilds only on a blueprint change)
./infra/kind/scripts/deploy.sh         # Application only (converge to the tree)
./infra/kind/scripts/teardown.sh       # Delete cluster
kind get clusters                       # List clusters
kubectl cluster-info                    # Cluster info

# === Pod Management ===
kubectl get pods -A                     # All pods
kubectl get pods -n dark-tower          # Dark Tower pods
kubectl logs -f -n dark-tower -l app=ac-service  # AC logs
kubectl describe pod -n dark-tower <pod>  # Pod details
kubectl delete pod -n dark-tower <pod>  # Delete pod

# === Service Management ===
kubectl get svc -A                      # All services
kubectl rollout restart statefulset/ac-service -n dark-tower  # Reset AC's runtime state (does NOT pick up new code)

# === Database ===
sqlx migrate add <name>                 # Create migration
./infra/kind/scripts/deploy.sh         # Apply it to the dev cluster (migration Job)
psql $DATABASE_URL                      # Connect to DB

# === Development ===
./infra/kind/scripts/deploy.sh         # Build + converge (rolls only what changed)
cargo test --workspace                  # Run tests
cargo llvm-cov --workspace              # Coverage
```

## See Also

- [ADR-0013: Local Development Environment](decisions/adr-0013-local-development-environment.md) - Single-tier architecture decision
- [ADR-0012: Infrastructure Architecture](decisions/adr-0012-infrastructure-architecture.md) - Overall infrastructure design
- [AC Service Tests README](../crates/ac-service/tests/README.md) - Testing guide
- [Podman Installation Guide](https://podman.io/getting-started/installation) - Podman setup
- [kind Documentation](https://kind.sigs.k8s.io/) - kind reference
- [Calico Documentation](https://docs.projectcalico.org/) - NetworkPolicy guide
