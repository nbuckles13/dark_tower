# AC Service Deployment Runbook

**Service**: Authentication Controller (ac-service)
**Version**: Phase 4B (Production Ready)
**History**: `git log --follow -- docs/runbooks/ac-service-deployment.md`
**Owner**: Operations Team

---

## Overview

This runbook covers deployment, rollback, and troubleshooting procedures for the Authentication Controller service. The AC service is a critical component responsible for OAuth 2.0 service-to-service authentication, JWT token issuance, and JWKS endpoint for federated authentication.

**Critical Service**: AC downtime impacts all service-to-service authentication. Follow pre-deployment checklist carefully.

> **Calling AC** (ADR-0041): AC serves TLS only, on port 8082 — the API, health, readiness and metrics alike. The `ac …` / `$AC` commands in this runbook use this helper against a port-forward on local 8082 (to `svc/ac-service`, or to one pod where a step says so), verifying AC's certificate for the AC service. Define it once per shell:
>
> ```bash
> kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
> AC=https://ac-service.dark-tower.svc.cluster.local:8082
> ac() { curl -sS --cacert /tmp/dt-ca.pem --connect-to ac-service.dark-tower.svc.cluster.local:8082:localhost:8082 "$@"; }
> ```

---

## Manifest Structure

AC service Kubernetes manifests are managed via Kustomize with a base/overlay pattern:

```
infra/
├── services/ac-service/                    # Base manifests
│   ├── kustomization.yaml                  # Explicit resource list
│   ├── config.env                          # configMapGenerator source (name hash-suffixed)
│   ├── statefulset.yaml
│   ├── service.yaml
│   ├── pdb.yaml
│   ├── network-policy.yaml
│   └── service-monitor.yaml               # Present in dir but not in kustomization.yaml (needs Prometheus Operator CRD)
└── kubernetes/overlays/kind/
    └── services/ac-service/
        └── kustomization.yaml             # Kind overlay — refs base, adds Kind-specific labels
```

- **Base** (`infra/services/ac-service/`): Contains all production manifests. The `kustomization.yaml` explicitly lists each resource. Files like `service-monitor.yaml` are present in the directory but omitted from `kustomization.yaml` when they require CRDs not available in all environments.
- **Kind overlay** (`infra/kubernetes/overlays/kind/services/ac-service/`): References the base and adds Kind-specific labels.
- Deploy with: `kubectl apply -k infra/kubernetes/overlays/kind/services/ac-service/`

---

## Table of Contents

1. [Pre-Deployment Checklist](#pre-deployment-checklist)
2. [Deployment Steps](#deployment-steps)
3. [Rollback Procedure](#rollback-procedure)
4. [Configuration Reference](#configuration-reference)
5. [Common Deployment Issues](#common-deployment-issues)
6. [Smoke Tests](#smoke-tests)
7. [Monitoring and Verification](#monitoring-and-verification)

---

## Pre-Deployment Checklist

Complete ALL items before deploying to production:

### Code Quality

- [ ] **Code review approved** by at least one reviewer
- [ ] **CI tests passing** in GitHub Actions
  ```bash
  # Verify CI status
  gh pr checks <PR-NUMBER>
  ```
- [ ] **Test coverage ≥86%** (targeting 95% for Phase 4B completion)
  ```bash
  # Check coverage report
  cargo llvm-cov --workspace --lcov --output-path lcov.info
  ```
- [ ] **Linting passes** with zero warnings
  ```bash
  cargo clippy --workspace --lib --bins -- -D warnings
  ```
- [ ] **Security scan passes** (Trivy, no CRITICAL vulnerabilities)
  ```bash
  trivy image ac-service:latest --severity CRITICAL
  ```

### Infrastructure

- [ ] **Database migrations reviewed** by Database specialist (if applicable)
  - Check `migrations/` directory for new migration files
  - Review migration rollback plan (DOWN migration)
  - Verify migration idempotency

- [ ] **Config changes documented** in this runbook or ADR
  - New environment variables added to ConfigMap/Secret
  - Default values appropriate for production
  - Breaking changes communicated to dependent services

- [ ] **Rollback plan confirmed**
  - Previous container image available in registry
  - Database migrations reversible (or snapshot taken)
  - Rollback criteria defined (see [Rollback Procedure](#rollback-procedure))

- [ ] **Capacity planning verified**
  - Current resource utilization <70% (CPU/memory)
  - Database connection pool capacity sufficient
  - Rate limiting thresholds appropriate

### Coordination

- [ ] **Maintenance window scheduled** (if downtime expected)
  - Dependent services notified (GC, MC, MH)
  - Users notified if user-facing impact
  - On-call engineer available

- [ ] **Runbook reviewed** by deployment engineer
  - All steps understood
  - Required access verified (kubectl, database, monitoring)

---

## Deployment Steps

### 1. Pre-Deployment Verification

**Verify current state:**

```bash
# Check current deployment status
kubectl get statefulset ac-service -n dark-tower

# Check current pod status
kubectl get pods -n dark-tower -l app=ac-service

# Check current resource utilization
kubectl top pods -n dark-tower -l app=ac-service

# Verify readiness of current pods
kubectl get pods -n dark-tower -l app=ac-service -o json | jq '.items[].status.conditions[] | select(.type=="Ready")'
```

**Expected output:**
- StatefulSet shows desired replicas (2)
- All pods in Running state
- All pods Ready=True
- CPU <70%, Memory <70%

### 2. Database Migration (if required)

**CRITICAL:** Database migrations must complete BEFORE container deployment.

> **Mechanism (ADR-0038 §2):** the dev Kind cluster runs migrations as the pre-rollout
> `db-migrate` Job (`infra/services/db-migrate/`, image `infra/docker/db-migrate/`), which
> `infra/kind/scripts/deploy.sh` (the `dev-cluster deploy` verb) runs to Complete before applying the environment root — that is also the intended
> production shape (a pre-upgrade hook / sync-wave). The operator-shell `sqlx` procedure below
> is the manual fallback for a non-Kind environment; it is **not** how the dev cluster is
> migrated. Dev-cluster failures: `docs/runbooks/devloop-validation.md` §6.7 (`REASON=migration-failed`).

```bash
# Connect to database. PostgreSQL is TLS only (ADR-0041): from a machine outside the
# cluster, fetch the CA bundle and reach the server through a port-forward, dialling the
# forwarded address (hostaddr) while verifying the service's name (the URL's host).
kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
kubectl port-forward -n dark-tower svc/postgres 5432:5432 >/dev/null &
export DATABASE_URL="postgresql://ac_user:<password>@postgres.dark-tower.svc.cluster.local:5432/dark_tower?hostaddr=127.0.0.1&sslmode=verify-full&sslrootcert=/tmp/dt-ca.pem"

# Check current migration status
sqlx migrate info

# Run pending migrations
sqlx migrate run

# Verify migration success
sqlx migrate info
```

**Rollback plan:** If migration fails, manually run DOWN migration:

```bash
# Find the failed migration number
sqlx migrate info

# Manually apply DOWN migration (from migration file comments)
psql $DATABASE_URL -f migrations/<MIGRATION_FILE>.sql
# Then manually execute the DOWN commands from the file
```

**Wait for migration completion** before proceeding. Do NOT deploy containers if migration fails.

### 3. Update Container Image

**Option A: Using kubectl (direct deployment)**

```bash
# Set new image version
export NEW_VERSION="v1.2.3"  # Replace with actual version tag

# Update StatefulSet with new image
kubectl set image statefulset/ac-service \
  ac-service=ac-service:${NEW_VERSION} \
  -n dark-tower

# Verify image updated
kubectl describe statefulset ac-service -n dark-tower | grep Image:
```

**Option B: Using kubectl apply -k (declarative, Kustomize)**

```bash
# Update infra/services/ac-service/statefulset.yaml
# Change image tag: ac-service:latest → ac-service:v1.2.3

# Apply via Kustomize overlay (Kind environment)
kubectl apply -k infra/kubernetes/overlays/kind/services/ac-service/

# Verify change
kubectl describe statefulset ac-service -n dark-tower | grep Image:
```

### 4. Rolling Update Monitoring

StatefulSets update pods **one at a time** in reverse ordinal order (ac-service-1, then ac-service-0).

**Monitor rollout:**

```bash
# Watch pod status (Ctrl+C to exit)
kubectl get pods -n dark-tower -l app=ac-service -w

# Check rollout status
kubectl rollout status statefulset/ac-service -n dark-tower

# Monitor logs from new pod
kubectl logs -f ac-service-1 -n dark-tower
```

**Expected sequence:**
1. ac-service-1 terminates (SIGTERM sent, 30s drain period)
2. ac-service-1 new pod starts
3. ac-service-1 new pod becomes Ready (health check + readiness check pass)
4. ac-service-0 terminates (repeat process)
5. ac-service-0 new pod starts and becomes Ready

**Typical timeline:**
- Pod termination: 30-35 seconds (graceful shutdown)
- Pod startup: 5-15 seconds (database connection + signing key init)
- Total per pod: ~45-50 seconds
- **Total rollout: ~2 minutes for 2 replicas**

### 5. Verify Deployment Success

**Pod health:**

```bash
# All pods Running and Ready
kubectl get pods -n dark-tower -l app=ac-service

# Check pod events for errors
kubectl get events -n dark-tower --field-selector involvedObject.name=ac-service-0
kubectl get events -n dark-tower --field-selector involvedObject.name=ac-service-1
```

**Logs review:**

```bash
# Check for startup errors
kubectl logs ac-service-0 -n dark-tower --tail=50
kubectl logs ac-service-1 -n dark-tower --tail=50

# Look for error patterns
kubectl logs -n dark-tower -l app=ac-service --tail=100 | grep -i "error\|panic\|fatal"
```

**Expected log messages:**
```
Starting Auth Controller
Configuration loaded successfully
Connecting to database...
Database connection established
Initializing signing keys...
Signing keys initialized
Prometheus metrics recorder initialized
Auth Controller listening on 0.0.0.0:8082
```

### 6. Run Smoke Tests

**See [Smoke Tests](#smoke-tests) section below for detailed test procedures.**

Minimum required smoke tests:
- [ ] Health check returns 200 OK
- [ ] Readiness check returns 200 OK
- [ ] JWKS endpoint returns valid JSON
- [ ] Service token issuance succeeds (if test credentials available)

### 7. Monitor Metrics

**Verify metrics collection:**

```bash
# Port-forward to access metrics endpoint
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Fetch metrics
ac $AC/metrics

# Kill port-forward
kill %1
```

**Check key metrics:**
- `ac_db_query_duration_seconds` - Database query latency
- `ac_token_issuance_duration_seconds` - Token issuance latency
- `ac_bcrypt_duration_seconds` - Password hashing time

**Prometheus queries (if Prometheus available):**

```promql
# Error rate (should be near 0%)
increase(ac_http_requests_total{status_code=~"5.."}[5m])

# p99 latency (should be <350ms per ADR-0011)
histogram_quantile(0.99, rate(ac_token_issuance_duration_seconds_bucket[5m]))

# Active database connections
ac_db_connections_active
```

### 8. Traffic Verification

**Confirm service is receiving traffic:**

```bash
# Check Service endpoints
kubectl get endpoints ac-service -n dark-tower

# Verify traffic reaching pods (requires metrics)
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &
ac $AC/metrics | grep ac_http_requests_total
kill %1
```

Expected: `ac_http_requests_total` counter increasing over time.

### 9. Post-Deployment Checklist

- [ ] All pods Running and Ready
- [ ] Smoke tests pass (health, ready, JWKS, token issuance)
- [ ] No errors in logs (last 5 minutes)
- [ ] Metrics available in Prometheus
- [ ] Error rate <1% (if baseline traffic exists)
- [ ] p99 latency <350ms (ADR-0011 SLO)
- [ ] Database connection pool healthy (<80% utilization)
- [ ] Dependent services authenticated successfully (GC, MC, MH)

---

## Rollback Procedure

### When to Rollback

**Immediate rollback criteria** (do not wait):

1. **Pod startup failures**
   - Pods stuck in CrashLoopBackOff >5 minutes
   - Pods failing readiness checks consistently
   - Database connection failures

2. **Critical functionality broken**
   - Token issuance endpoint returning 500 errors
   - JWKS endpoint unavailable
   - Signing key initialization failures

3. **Severe performance degradation**
   - p99 latency >1000ms (3x SLO)
   - Error rate >10%
   - Database connection pool exhausted

4. **Security issues discovered**
   - Vulnerability in new code
   - Credential leakage
   - Authorization bypass

**Monitoring period before declaring success:**
- Minimum: 15 minutes post-deployment
- Recommended: 1 hour for major changes
- Critical changes: 24 hours with on-call monitoring

### How to Rollback

**Step 1: Identify previous version**

```bash
# Find previous image version
kubectl rollout history statefulset/ac-service -n dark-tower

# Get image from previous revision
kubectl rollout history statefulset/ac-service -n dark-tower --revision=<PREVIOUS_REVISION>
```

**Step 2: Rollback StatefulSet**

```bash
# Rollback to previous revision
kubectl rollout undo statefulset/ac-service -n dark-tower

# Or rollback to specific revision
kubectl rollout undo statefulset/ac-service -n dark-tower --to-revision=<REVISION>

# Monitor rollback
kubectl rollout status statefulset/ac-service -n dark-tower
```

**Step 3: Verify rollback success**

```bash
# Check pods running previous version
kubectl get pods -n dark-tower -l app=ac-service -o jsonpath='{.items[*].spec.containers[0].image}'

# Run smoke tests (see Smoke Tests section)
# Verify health, ready, JWKS endpoints
```

**Step 4: Rollback database migration (if applicable)**

**CRITICAL:** Only rollback database if new migration is incompatible with previous code.

```bash
# Connect to database. PostgreSQL is TLS only (ADR-0041): from a machine outside the
# cluster, fetch the CA bundle and reach the server through a port-forward, dialling the
# forwarded address (hostaddr) while verifying the service's name (the URL's host).
kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
kubectl port-forward -n dark-tower svc/postgres 5432:5432 >/dev/null &
export DATABASE_URL="postgresql://ac_user:<password>@postgres.dark-tower.svc.cluster.local:5432/dark_tower?hostaddr=127.0.0.1&sslmode=verify-full&sslrootcert=/tmp/dt-ca.pem"

# Identify migration to rollback
sqlx migrate info

# Option A: Manual rollback (safest)
# Execute DOWN migration commands from migration file comments
psql $DATABASE_URL

# Option B: Restore from backup (if migration is destructive)
# Contact DBA team or use CloudNativePG restore procedure
```

**Step 5: Post-rollback verification**

- [ ] All pods running previous image version
- [ ] Smoke tests pass
- [ ] Error rate returned to baseline
- [ ] Latency returned to baseline
- [ ] No errors in logs

**Step 6: Incident retrospective**

- Document rollback reason
- Create incident report
- Identify root cause
- Update pre-deployment checklist if needed

### Database Rollback Considerations

**Backward-compatible migrations** (safe to rollback code):
- Adding new columns with defaults
- Creating new indexes
- Adding new tables (not used by old code)

**Backward-incompatible migrations** (require coordination):
- Dropping columns or tables
- Changing column types
- Removing indexes (may cause performance issues)
- Modifying constraints

**If migration is backward-incompatible:**
1. **DO NOT** rollback code until migration is rolled back
2. Restore database from snapshot (if available)
3. Or manually execute DOWN migration
4. THEN rollback code

---

## Configuration Reference

### Environment Variables

| Variable | Required | Description | Default | Example |
|----------|----------|-------------|---------|---------|
| `DATABASE_URL` | **Yes** | PostgreSQL connection string with TLS | None | `postgresql://ac_user:password@postgres.dark-tower.svc.cluster.local:5432/dark_tower?sslmode=verify-full&sslrootcert=/etc/internal-ca/ca-bundle.pem` |
| `AC_MASTER_KEY` | **Yes** | Base64-encoded 32-byte AES-256-GCM master key for signing key encryption | None | `base64(random_32_bytes)` |
| `AC_HASH_SECRET` | **Yes** (secret, `ac-service-secrets`; since 2026-11-15) | Base64, at least 32 bytes: the HMAC key for correlation hashes in logs (ADR-0011). MUST differ from `AC_MASTER_KEY`. Before 2026-11-15 an unset key silently became 32 zero bytes. | None | `base64(random_32_bytes)` |
| `BIND_ADDRESS` | **Yes** (no code default since 2026-11-15) | TCP bind address for HTTP server | — (config.env `0.0.0.0:8082`) | `0.0.0.0:8082` |
| `AC_CLUSTER_NAME` | **Yes** (no code default since 2026-11-15) | Prefix of every signing-key `kid` (initial key and rotations). Validated `^[a-z0-9][a-z0-9-]{0,62}$` (it lands in JWT headers and the JWKS). Replaces the former `CLUSTER_NAME` (startup, default `us`) / `AC_CLUSTER_NAME` (rotation, default `default`) split: one key, read once. Existing keys are unaffected (kids are resolved by exact JWKS lookup); only a fresh database's first kid prefix changes. | — (config.env) | `dark-tower-prod` |
| `AC_DRAIN_SECONDS` | **Yes** (no code default since 2026-11-15) | Seconds AC keeps serving in-flight requests after SIGTERM. Bounds `0..=30` (inside `terminationGracePeriodSeconds`, 35); unparseable refuses boot (it used to be masked as 30). | — (config.env `30`) | `0` (local) |
| `JWT_CLOCK_SKEW_SECONDS` | **Yes** (no code default since 2026-11-15) | Token `iat`/`exp` tolerance. Bounds `(0, 600]`; below 60 warns. | — (config.env `300`) | `300` |
| `AC_BOOTSTRAP_ADMIN_CLIENT_ID` | No — optional, **as a pair** with the secret | Client id of the bootstrap admin credential AC ensures at startup. 1-255 bytes. Set with `AC_BOOTSTRAP_ADMIN_CLIENT_SECRET` or not at all: one without the other refuses boot. See [Bootstrap admin client](#bootstrap-admin-client). | Unset (nothing is bootstrapped) | `ac-bootstrap-admin` |
| `AC_BOOTSTRAP_ADMIN_CLIENT_SECRET` | No — optional, **as a pair** with the id (secret) | The bootstrap admin credential's secret, taken verbatim. 32-72 bytes (bcrypt ignores bytes past 72); outside that refuses boot. | Unset | `hex(random_32_bytes)` |
| `BCRYPT_COST` | **Yes** (no code default since 2026-11-15) | Hash cost for client secrets/passwords. Bounds `[10, 14]`; below 12 warns. Affects NEW hashes only. | — (config.env `12`) | `12` |
| `OTEL_ENABLED` | No | Master switch for OpenTelemetry tracing. When `true`, AC initializes the OTLP exporter at startup and **fails readiness if the collector is unreachable** (fail-hard at init, R-54). Default-off keeps AC bootable without a collector. | `false` | `true` (Kind/dev) |
| `OTLP_ENDPOINT` | When `OTEL_ENABLED=true` | OTLP-gRPC collector endpoint. **Must** be an `https://` URL (ADR-0041 §5): the collector serves TLS only and AC verifies its certificate, for the host named here, against `INTERNAL_CA_BUNDLE_PATH`; `http://` or a bare `host:port` fails at init. Consumed only when `OTEL_ENABLED=true`. | `""` | `https://otel-collector.dark-tower:4317` |
| `INTERNAL_CA_BUNDLE_PATH` | **Yes** | The internal CA bundle AC verifies the OTel collector against (ADR-0041 §2): the mounted `internal-ca-bundle` file. PostgreSQL is verified against the same file through `sslrootcert` in `DATABASE_URL`. | — | `/etc/internal-ca/ca-bundle.pem` |
| `OTEL_SAMPLE_RATE` | **Yes** (no code default since 2026-11-15) | Trace sampling ratio in `[0.0, 1.0]`. Parsed at config load; the range is enforced by `init_otel` at startup when enabled (fail-hard). | — (config.env `1.0`) | `0.1` |
| `DEPLOYMENT_ENVIRONMENT` | **Yes** (no code default since 2026-11-15) | Value of the `deployment.environment` OTel resource attribute on emitted spans. | — (config.env) | `production` |
| `RUST_LOG` | No | Logging level | `info` | `info,ac_service=debug` |
| `AC_RATE_LIMIT_WINDOW_MINUTES` | **Yes** (no code default since 2026-11-15) | Login rate limit sliding window (minutes). Range: 1-60 | `15` | `1` (dev/test) |
| `AC_RATE_LIMIT_MAX_ATTEMPTS` | **Yes** (no code default since 2026-11-15) | Login rate limit max failed attempts before lockout. Range: 1-100 | `5` | `100` (dev/test) |
| `AC_REGISTRATION_RATE_LIMIT_WINDOW_MINUTES` | **Yes** (no code default since 2026-11-15) | Registration rate limit sliding window (minutes). Range: 1-1440 | `60` | `1` (dev/test) |
| `AC_REGISTRATION_RATE_LIMIT_MAX_ATTEMPTS` | **Yes** (no code default since 2026-11-15) | Registration rate limit max attempts per IP per window. Range: 1-100 | `5` | `100` (dev/test) |

> **Log targets (since 2026-10-05).** AC's module events (handlers, services, repositories, …)
> carry the lib crate's target, `ac_service::<module>`, now that the `auth-controller` binary
> imports the lib instead of re-compiling its modules; before, they carried
> `auth_controller::<module>`. The binary's own startup / shutdown / drain events still carry
> `auth_controller`, which is why the fallback filter (used when `RUST_LOG` is unset) names both
> (`auth_controller=debug,ac_service=debug,tower_http=debug`, the first derived from
> `CARGO_CRATE_NAME`). A `RUST_LOG` directive or a Loki query keyed on a module target must use
> `ac_service`, not `auth_controller`. Log volume did not change: every AC `debug!` sets an explicit
> target (`crypto`, `org_extraction`, `audit`). Only the JSON `target` field value moved.

> **Enabling OpenTelemetry — fail-hard contract (R-54).** The contract is a property of the shared
> `init_otel` helper (`crates/common/src/observability/otel.rs`), so it holds identically for every
> service that wires it; R-55 is the per-service *wiring* requirement, not the contract.
> `OTEL_ENABLED=true` makes AC initialize the OTLP exporter during startup and **probe the collector eagerly**; if the collector is unreachable, AC fails its readiness probe and serves no traffic. This is deliberate (fail-hard-at-init). Before enabling in any environment confirm: (1) the OTel collector is deployed and Ready; (2) `OTLP_ENDPOINT` carries the `http://` scheme and resolves; (3) AC's NetworkPolicy permits egress to the collector on TCP 4317 (`infra/services/ac-service/network-policy.yaml`). Kind/dev enables this via the overlay patch against the R-59 collector. **Keep `OTEL_ENABLED=false` in production** until the collector has an availability SLO — otherwise a collector outage takes AC, and therefore all service-to-service auth, down.

### Kubernetes Secrets

**Secret: `ac-service-secrets`** (namespace: `dark-tower`)

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: ac-service-secrets
  namespace: dark-tower
type: Opaque
data:
  DATABASE_URL: <base64-encoded-connection-string>
  AC_MASTER_KEY: <base64-encoded-32-byte-key>
  AC_HASH_SECRET: <base64-encoded-32-byte-key>   # REQUIRED; distinct from AC_MASTER_KEY
```

**Creating secrets:**

```bash
# Generate master key and the (distinct) correlation HMAC key (32 random bytes each)
AC_MASTER_KEY=$(openssl rand -base64 32)
AC_HASH_SECRET=$(openssl rand -base64 32)

# Create DATABASE_URL (adjust credentials and host)
DATABASE_URL="postgresql://ac_user:REPLACE_PASSWORD@postgres.dark-tower.svc.cluster.local:5432/dark_tower?sslmode=verify-full&sslrootcert=/etc/internal-ca/ca-bundle.pem"

# Create secret
kubectl create secret generic ac-service-secrets \
  --from-literal=DATABASE_URL="${DATABASE_URL}" \
  --from-literal=AC_MASTER_KEY="${AC_MASTER_KEY}" \
  --from-literal=AC_HASH_SECRET="${AC_HASH_SECRET}" \
  --namespace dark-tower \
  --dry-run=client -o yaml | kubectl apply -f -
```

**Rotating secrets:** `kubectl create secret ... | kubectl apply` REPLACES the secret's whole
`data`: list EVERY key, or the omitted one disappears and the next restart leaves AC in
`CreateContainerConfigError`.

```bash
# Update secret
kubectl create secret generic ac-service-secrets \
  --from-literal=DATABASE_URL="${NEW_DATABASE_URL}" \
  --from-literal=AC_MASTER_KEY="${NEW_AC_MASTER_KEY}" \
  --from-literal=AC_HASH_SECRET="${AC_HASH_SECRET}" \
  --namespace dark-tower \
  --dry-run=client -o yaml | kubectl apply -f -

# Restart pods to pick up new secret
kubectl rollout restart statefulset/ac-service -n dark-tower
```

**CRITICAL:** Master key rotation requires re-encrypting all signing keys in database. See ADR-0008 for key rotation procedure.

Rotating `AC_HASH_SECRET` changes every correlation hash (ADR-0011): hashes logged before and
after the rotation no longer match, so log correlation across the rotation is lost. Nothing
persisted depends on it.

### Bootstrap admin client

`/api/v1/admin/*` (create, list, narrow, revoke, rotate and sweep service clients) requires the
`admin:services` scope, which no service type holds. The one credential that does is the
**bootstrap admin**, which AC ensures at startup from `AC_BOOTSTRAP_ADMIN_CLIENT_ID` and
`AC_BOOTSTRAP_ADMIN_CLIENT_SECRET`
(`crates/ac-service/src/services/registration_service.rs`, `ensure_bootstrap_admin`):

| State at startup | What AC does |
|------------------|--------------|
| Both variables unset | Nothing. No admin credential is created or checked. This is the production base manifests' state: they reference neither variable. |
| One set without the other; id empty or over 255 bytes; secret outside 32-72 bytes | Refuses to boot (`Invalid bootstrap admin configuration: ...`). The secret is never printed, only its length. |
| No row for the client id | Inserts one: `service_type = auth-admin`, scopes exactly `admin:services`, active, the secret bcrypt-hashed at `BCRYPT_COST`. Writes a `service_registered` audit row with `{"bootstrap": true}` and logs `Bootstrap admin credential created`. The insert is `ON CONFLICT DO NOTHING`, so replicas starting together create exactly one row. |
| The row exists | **Never writes it.** Verifies the type, the active flag, the scopes and the secret, logs `Bootstrap admin credential verified`, and refuses to boot on any mismatch (`Bootstrap admin check failed: ...`). |

`auth-admin` is not a service type the admin API knows: the API can neither create a client
of that type nor change the scopes of one, and no service accepts it as a caller type. It
also cannot revoke the **configured** bootstrap admin: `DELETE /api/v1/admin/clients/{id}`
on the row whose client id is `AC_BOOTSTRAP_ADMIN_CLIENT_ID` answers `409` and leaves the
row active (a revoked row would make every later AC start refuse to boot, and nothing
reactivates a client). Only that row is protected: with both variables unset, no row is.
Nor can it rotate that row's secret: `POST /api/v1/admin/clients/{id}/rotate-secret` on it
also answers `409`, because the secret is configuration and a rotated row would make the
next AC start refuse to boot. See **Rotation** below.

**Ephemeral clients.** `POST /api/v1/admin/clients` takes an optional `"ephemeral": true`
(default `false`). It marks a client created for a bounded job — a test run, a deploy-time
check — rather than for a deployed service. The flag is stored at creation
(`service_credentials.ephemeral`, migration `20261129000002`), never changed afterwards, and
reported by the create, detail and list responses. An ephemeral client is otherwise an
ordinary client. `POST /api/v1/admin/clients/revoke-ephemeral` (same `admin:services`
token, no body) deactivates **every active ephemeral client** and answers
`{"revoked": <count>}`; a repeat answers `{"revoked": 0}`. It selects on the flag alone, so
it cannot reach a client created without it — the credentials GC, MC and MH run on — nor
the bootstrap admin, which a schema CHECK (`auth_admin_never_ephemeral`) forbids from
carrying the flag. Each revocation writes one `service_deactivated` audit row with
`metadata.reason = "ephemeral_sweep"`; tokens already issued stay valid until they expire.
This is how test clients are cleaned up: the Rust env-tests, the browser harness and
`deploy.sh`'s removed-MH wait all create their clients ephemeral, and every Layer 7 run
starts with this sweep (`scripts/layer7.sh`, `__revoke_ephemeral_clients`). Never create a
client a service will run on as ephemeral — the next Layer 7 run on that cluster revokes it.
Metric: `ac_credential_operations_total{operation="revoke_ephemeral"}`.

**Changing `AC_BOOTSTRAP_ADMIN_CLIENT_ID` leaves the old row active.** AC creates (or
verifies) the row the new id names and never touches the previous one, so the previous
admin client keeps `admin:services` and its secret still gets tokens. Retire it through
the admin API once AC runs with the new id: get a token with the new credential, find the
old client's `id` with `GET /api/v1/admin/clients`, and `DELETE
/api/v1/admin/clients/{id}`. The old row is no longer the configured bootstrap admin, so
the revoke succeeds. Tokens it was already issued stay valid until they expire.

**AC refuses to boot — `Bootstrap admin check failed`.** The message names the mismatch:

- *`AC_BOOTSTRAP_ADMIN_CLIENT_SECRET is not its secret`* — the configured secret and the
  stored hash diverged (the Secret was regenerated or edited beside a database that kept
  the row). AC does not overwrite the stored secret, because that would silently leave
  whoever changed the configuration in control of the admin credential. Restore the
  previous value in the Secret; or, if it is lost, configure a **new** client id with the
  new secret (AC creates a fresh row) and retire the old row as above. There is deliberately
  no flag that makes AC adopt a new secret for an existing row.
- *`is deactivated`* — the row is inactive. The admin API refuses to revoke the bootstrap
  admin, so this is a row deactivated before that refusal existed or directly in the
  database, or a retired admin row (revoked after the id was changed) that the
  configuration names again. AC never reactivates it. Configure a different client id (a
  new row is created) or unset both variables.
- *`its scopes are [...]`* / *`an existing credential of service_type ...`* — the configured
  id names a row that is not the bootstrap admin AC would have created. Configure another id.

**Rotation.** Rotate the bootstrap admin by changing configuration, never through the admin
API (its rotate-secret answers `409` for the configured row): put a **new** client id and a
new CSPRNG-generated secret in the Secret and roll AC, which creates the new row; then
retire the old row as described under "Changing `AC_BOOTSTRAP_ADMIN_CLIENT_ID`" above.
Running pods are unaffected until rolled, and tokens already issued stay valid until they
expire (1 hour).

**Lockout.** Like every service credential, the bootstrap admin is locked for the
rate-limit window (`AC_RATE_LIMIT_WINDOW_MINUTES`) after `AC_RATE_LIMIT_MAX_ATTEMPTS` failed
token requests, so anyone who knows its client id can deny admin token issuance for that
window. Startup verification is unaffected.

**Kind dev cluster.** `infra/kind/scripts/provision.sh` (`create_ac_bootstrap_admin_secret`)
creates Secret `dark-tower/ac-bootstrap-admin` with a random secret, only if it is absent,
and the Kind overlay
(`infra/kubernetes/overlays/kind/services/ac-service/statefulset-bootstrap-admin-patch.yaml`)
wires both keys into AC. Get an admin token:

```bash
ADMIN_JSON=$(kubectl -n dark-tower get secret ac-bootstrap-admin -o json)
ADMIN_ID=$(jq -r '.data.AC_BOOTSTRAP_ADMIN_CLIENT_ID | @base64d' <<<"$ADMIN_JSON")
ADMIN_SECRET=$(jq -r '.data.AC_BOOTSTRAP_ADMIN_CLIENT_SECRET | @base64d' <<<"$ADMIN_JSON")
unset ADMIN_JSON
ADMIN_TOKEN=$(ac -f -X POST $AC/api/v1/auth/service/token \
  -H 'Content-Type: application/json' \
  -d "{\"grantType\":\"client_credentials\",\"clientId\":\"$ADMIN_ID\",\"clientSecret\":\"$ADMIN_SECRET\"}" \
  | jq -r .accessToken)
```

### Kubernetes ConfigMap

**ConfigMap: `ac-service-config`** (namespace: `dark-tower`). It is **generated** from
`infra/services/ac-service/config.env` by `configMapGenerator`, and the live object's name carries a content
hash (`ac-service-config-<hash>`, ADR-0038 §2). The block below is the rendered shape,
with the hash omitted.

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: ac-service-config
  namespace: dark-tower
data:
  AC_CLUSTER_NAME: "dark-tower-prod"  # Adjust per cluster
```

**Updating ConfigMap:** edit `infra/services/ac-service/config.env` and apply
the environment root. The new content hash changes the StatefulSet's pod
template, so the apply rolls AC by itself; there is no separate restart step.
Do not `kubectl edit` the live ConfigMap. Its name is hash-suffixed, and nothing
references the edited object after the next apply, which overwrites it anyway.

```bash
# Kind / devloop cluster: apply the whole environment root, then wait for every workload
# (from the devloop container: dev-cluster deploy).
./infra/kind/scripts/deploy.sh

# Read the live value through the name the pod template actually references:
kubectl get configmap -n dark-tower -o yaml \
  "$(kubectl get statefulset/ac-service -n dark-tower \
     -o jsonpath='{.spec.template.spec.containers[?(@.name=="ac-service")].env[?(@.name=="AC_CLUSTER_NAME")].valueFrom.configMapKeyRef.name}')"

# Fast rollback: the previous revision still references the previous
# hash-suffixed ConfigMap, which still exists. Nothing prunes old generations,
# and any future pruning must spare ones that retained revisions reference.
kubectl rollout undo statefulset/ac-service -n dark-tower
```

### Resource Limits

**Current configuration** (from `statefulset.yaml`):

```yaml
resources:
  requests:
    cpu: 500m      # 0.5 CPU cores
    memory: 1Gi    # 1 GiB RAM
  limits:
    cpu: 2000m     # 2 CPU cores
    memory: 2Gi    # 2 GiB RAM
```

**Tuning guidance:**
- **requests**: Guaranteed resources, used for scheduling
- **limits**: Maximum resources, pod killed if exceeded
- Increase if pods OOMKilled or CPU throttled
- Decrease if utilization consistently <30%

### Database Configuration

**PostgreSQL connection pool settings** (hardcoded in `main.rs`, ADR-0012):

- **max_connections**: 20 (increased from 5 for production capacity)
- **min_connections**: 2 (warm connections to reduce latency)
- **acquire_timeout**: 5 seconds (fail fast on connection issues)
- **idle_timeout**: 600 seconds (10 minutes)
- **max_lifetime**: 1800 seconds (30 minutes)
- **statement_timeout**: 5 seconds (fail fast on hung queries)

**PostgreSQL TLS requirements** (ADR-0041 §5):
- `DATABASE_URL` **must** set `sslmode=verify-full`, with `sslrootcert` pointing at the mounted internal CA bundle (`/etc/internal-ca/ca-bundle.pem`). AC refuses to start otherwise; there is no weaker mode and no development exception.
- The host in the URL must be a name on PostgreSQL's certificate (`postgres.dark-tower.svc.cluster.local` and its shorter forms).
- The in-cluster PostgreSQL accepts TLS 1.3 only and has no plaintext listener.
- AC reads the CA bundle when it builds its pool: after a CA rotation, restart AC.

---

## Common Deployment Issues

### Issue 1: Database Connection Failures

**Symptoms:**
- Pods stuck in CrashLoopBackOff
- Logs show: `Failed to connect to database: <error>`
- Logs show: `Failed to connect to database: invalid database configuration (detail redacted: may contain credential material; check the DATABASE_URL secret)`. The connection settings were rejected client-side, either while parsing the URL (no network I/O) or by the client during SCRAM authentication (Postgres was reached, and its log may show the connection ending during auth). Network policy, DNS and Postgres availability are NOT the cause; see the checklist below.
- Readiness probe fails

**Causes:**
- `DATABASE_URL` incorrect or missing in Secret
- Database not accessible (network policy, DNS, credentials)
- Database not accepting connections (max_connections reached)
- TLS: the URL lacks `sslmode=verify-full` (refused at startup), `sslrootcert` does not point at the mounted CA bundle, or the host in the URL is not a name on PostgreSQL's certificate

**Redacted "invalid database configuration" checklist** (the error detail is withheld because sqlx can embed password characters in it; check the decoded `DATABASE_URL`):
- the port is numeric;
- `sslmode` is spelled `verify-full` (any other value, or none, is a different error: the service refuses to start with "DATABASE_URL must set sslmode=verify-full");
- reserved characters (`@ : / ? # % [ ]`) in the user and password are percent-encoded;
- the user **and** password contain no characters SASLprep rejects (control characters, private-use or other code points prohibited by RFC 4013; printable ASCII is always accepted). This is the case the redaction exists for.

**Resolution:**

```bash
# Verify Secret exists and is mounted
kubectl get secret ac-service-secrets -n dark-tower
kubectl describe pod ac-service-0 -n dark-tower | grep -A 5 "Mounts:"

# Check Secret contents (base64 decode)
kubectl get secret ac-service-secrets -n dark-tower -o jsonpath='{.data.DATABASE_URL}' | base64 -d

# Test database connectivity from pod
kubectl exec -it ac-service-0 -n dark-tower -- /bin/sh
# (if shell not available, use debug container)
kubectl debug -it ac-service-0 -n dark-tower --image=postgres:15 -- psql $DATABASE_URL

# Check PostgreSQL logs for connection rejections
kubectl logs -n dark-tower postgres-0 --tail=100 | grep -i "connection\|authentication"

# Verify network policy allows traffic
kubectl get networkpolicy -n dark-tower
kubectl describe networkpolicy ac-service -n dark-tower
```

**Fix:**
1. Correct `DATABASE_URL` in Secret
2. Verify PostgreSQL credentials
3. Add TLS certificate to Secret if using `sslmode=verify-full`
4. Adjust network policy to allow AC → PostgreSQL traffic (TCP:5432)

### Issue 2: Migration Failures

**Symptoms:**
- `sqlx migrate run` fails with error
- Logs show: `Failed to initialize signing key: <error>`
- Pods crash during startup after database init

**Causes:**
- Migration SQL syntax error
- Missing database permissions
- Concurrent migrations (multiple instances running migration)
- Schema conflicts (existing tables/columns)

**Resolution:**

```bash
# Check migration status
export DATABASE_URL="postgresql://..."
sqlx migrate info

# Check PostgreSQL logs for migration errors
kubectl logs -n dark-tower postgres-0 --tail=100 | grep -i "error\|failed"

# Verify database permissions
psql $DATABASE_URL -c "\du"  # List roles and permissions
psql $DATABASE_URL -c "\l"   # List databases

# Manually inspect failed migration
psql $DATABASE_URL
# \dt  -- List tables
# \d table_name  -- Describe table
```

**Fix:**
1. Rollback failed migration (execute DOWN migration manually)
2. Fix migration SQL syntax
3. Grant required permissions to `ac_user` role
4. Re-run migration
5. If concurrent execution issue, ensure only one instance runs migrations (use init container or migration job)

### Issue 3: Pod Startup Failures

**Symptoms:**
- Pods remain in Pending or ContainerCreating state
- Pods crash immediately after startup
- Liveness probe fails repeatedly

**Causes:**
- Missing Secret or ConfigMap
- Image pull failures (registry authentication, network)
- Insufficient node resources (CPU/memory)
- `AC_MASTER_KEY` invalid (not 32 bytes, not base64-encoded)
- `CreateContainerConfigError: couldn't find key AC_HASH_SECRET in Secret dark-tower/ac-service-secrets`:
  the cluster's secret predates 2026-11-15 (AC_HASH_SECRET became required). Remedy: re-run
  provisioning (`infra/kind/scripts/provision.sh` writes it) or add the key to the existing secret,
  listing every existing key too (the create|apply pattern replaces the whole secret)
- `Missing required environment variable: <KEY>` in the logs: a required ConfigMap key is
  absent — every AC behaviour key is required since 2026-11-15 (Configuration Reference)
- `CreateContainerConfigError: secret "ac-bootstrap-admin" not found` (Kind): the cluster was
  provisioned before that Secret existed. Re-provision the cluster; do not hand-create the
  Secret beside a database that already holds the bootstrap admin row
  ([Bootstrap admin client](#bootstrap-admin-client))
- `Invalid bootstrap admin configuration` / `Bootstrap admin check failed` in the logs: see
  [Bootstrap admin client](#bootstrap-admin-client)

**Resolution:**

```bash
# Check pod events
kubectl describe pod ac-service-0 -n dark-tower

# Common events to look for:
# - "FailedMount" → Secret/ConfigMap missing
# - "ImagePullBackOff" → Image not available
# - "Insufficient cpu/memory" → Node resources exhausted

# Verify image exists
kubectl describe pod ac-service-0 -n dark-tower | grep "Image:"
docker pull <image-url>  # Test pull manually

# Check node resources
kubectl top nodes
kubectl describe node <node-name>

# Verify master key format
kubectl get secret ac-service-secrets -n dark-tower -o jsonpath='{.data.AC_MASTER_KEY}' | base64 -d | wc -c
# Should output: 32
```

**Fix:**
1. Create missing Secret/ConfigMap
2. Fix image pull credentials (ImagePullSecret)
3. Scale down other pods or add nodes
4. Regenerate `AC_MASTER_KEY` with correct format:
   ```bash
   openssl rand -base64 32
   ```

### Issue 4: Certificate Issues (TLS)

**Symptoms:**
- AC exits at startup with `DATABASE_URL must set sslmode=verify-full ...`
- Database connection fails with a TLS error (`certificate verify failed`, `invalid peer certificate`, a name mismatch)

**How it is meant to work** (ADR-0041 §5): PostgreSQL serves the certificate in Secret `postgres-internal-tls`, issued by cert-manager from ClusterIssuer `internal-ca`. AC verifies it against the bundle trust-manager publishes (ConfigMap `internal-ca-bundle`, mounted at `/etc/internal-ca`). PostgreSQL accepts TLS 1.3 only, and `pg_hba.conf` has no plaintext line.

**Resolution:**

```bash
# 1. The URL: sslmode=verify-full, sslrootcert=/etc/internal-ca/ca-bundle.pem, and a host
#    that is on the certificate (prints the URL with its password: mind your terminal)
kubectl get secret ac-service-secrets -n dark-tower -o jsonpath='{.data.DATABASE_URL}' | base64 -d

# 2. PostgreSQL's certificate: issued, current, and for the name the URL uses
kubectl get certificate postgres-internal-tls -n dark-tower
kubectl get secret postgres-internal-tls -n dark-tower -o jsonpath='{.data.tls\.crt}' | base64 -d \
  | openssl x509 -noout -dates -ext subjectAltName

# 3. The bundle AC verifies against exists in its namespace
kubectl get configmap internal-ca-bundle -n dark-tower

# 4. What the server is actually doing, from inside its own pod (local socket)
kubectl exec -n dark-tower -c postgres postgres-0 -- sh -c \
  'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "SELECT a.client_addr, s.ssl, s.version FROM pg_stat_activity a JOIN pg_stat_ssl s USING (pid) WHERE a.client_addr IS NOT NULL"'
```

**Fix:**
- *URL without `verify-full`, or a wrong `sslrootcert`*: correct the Secret (`provision.sh` builds it) and restart AC.
- *Certificate not Ready*: `kubectl describe certificate postgres-internal-tls -n dark-tower`; cert-manager's own logs say why.
- *Certificate renewed but still the old one served*: the `tls-reload` sidecar in `postgres-0` asks PostgreSQL to reload when the file changes; `kubectl logs postgres-0 -n dark-tower -c tls-reload` shows whether it did. A manual reload: `kubectl exec -n dark-tower -c postgres postgres-0 -- sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "SELECT pg_reload_conf()"'`.
- *CA rotated*: restart AC and GC (they read the bundle when the pool is built).
- *A managed database in production* brings its own certificate: add its CA to the bundle and name its host in the URL. `sslmode=verify-full` stays.

### Issue 5: Signing Key Initialization Failures

**Symptoms:**
- Readiness probe fails with `signing_key: unavailable`
- Logs show: `Failed to initialize signing key`
- Token issuance returns 500 error

**Causes:**
- `AC_MASTER_KEY` invalid (wrong length, not base64)
- Database migration not run (signing_keys table missing)
- Key rotation conflict (active key expired, no new key)

**Resolution:**

```bash
# Check logs for specific error
kubectl logs ac-service-0 -n dark-tower | grep "signing key"

# Verify signing_keys table exists
psql $DATABASE_URL -c "\d signing_keys"

# Check for existing keys
psql $DATABASE_URL -c "SELECT key_id, is_active, valid_from, valid_until FROM signing_keys ORDER BY created_at DESC LIMIT 5;"

# Verify AC_MASTER_KEY format
kubectl get secret ac-service-secrets -n dark-tower -o jsonpath='{.data.AC_MASTER_KEY}' | base64 -d | wc -c
# Should be exactly 32 bytes
```

**Fix:**

1. **Missing table:** Run database migrations
   ```bash
   sqlx migrate run
   ```

2. **Invalid master key:** Regenerate and update Secret
   ```bash
   NEW_MASTER_KEY=$(openssl rand -base64 32)
   kubectl create secret generic ac-service-secrets \
     --from-literal=DATABASE_URL="${DATABASE_URL}" \
     --from-literal=AC_MASTER_KEY="${NEW_MASTER_KEY}" \
     --from-literal=AC_HASH_SECRET="${AC_HASH_SECRET}" \
     --dry-run=client -o yaml | kubectl apply -f -
   kubectl rollout restart statefulset/ac-service -n dark-tower
   ```
   **WARNING:** Changing master key invalidates all existing signing keys. Only do this in disaster recovery.

3. **Expired keys:** Manually trigger key rotation
   ```bash
   # Call key rotation endpoint (requires service token with rotation scope)
   curl -X POST https://ac-service.dark-tower.svc.cluster.local:8082/internal/rotate-keys \
     -H "Authorization: Bearer <service-token-with-rotation-scope>"
   ```

---

## Smoke Tests

Run these tests immediately after deployment to verify core functionality.

### Test 1: Health Check (Liveness)

**Purpose:** Verify process is running and responsive.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Test health endpoint
ac -i $AC/health

# Expected response:
# HTTP/1.1 200 OK
# Content-Length: 2
#
# OK

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- Response body: `OK`
- Response time: <100ms

### Test 2: Readiness Check

**Purpose:** Verify database connectivity and signing key availability.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Test readiness endpoint
ac -i $AC/ready

# Expected response:
# HTTP/1.1 200 OK
# Content-Type: application/json
#
# {"status":"ready","database":"healthy","signingKey":"available"}

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- JSON body with `status: "ready"`
- `database: "healthy"`
- `signing_key: "available"`
- Response time: <500ms

**If readiness fails:**

```bash
# Check readiness response for specific failure
ac $AC/ready | jq .

# Possible failures:
# - database: "unhealthy" → Database connection issue (see Issue 1)
# - signing_key: "unavailable" → No active key (see Issue 5)
# - signing_key: "error" → Key query failed (check logs)
```

### Test 3: JWKS Endpoint

**Purpose:** Verify JWKS endpoint is accessible and returns valid JSON Web Key Set.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Fetch JWKS
ac -i $AC/.well-known/jwks.json

# Expected response:
# HTTP/1.1 200 OK
# Content-Type: application/json
#
# {"keys":[{"kty":"OKP","crv":"Ed25519","x":"...","use":"sig","alg":"EdDSA","kid":"auth-us-2025-01"}]}

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- Content-Type: `application/json`
- JSON array with at least one key
- Each key has: `kty`, `crv`, `x`, `use`, `alg`, `kid`
- `alg: "EdDSA"`, `crv: "Ed25519"`
- Response time: <100ms

**Validate JWKS structure:**

```bash
ac $AC/.well-known/jwks.json | jq .

# Verify fields:
jq '.keys[0].kty' # Should be "OKP"
jq '.keys[0].alg' # Should be "EdDSA"
jq '.keys[0].kid' # Should match pattern: auth-{cluster}-{year}-{seq}
```

### Test 4: Service Token Issuance (Optional)

**Purpose:** Verify end-to-end token issuance flow.

**Prerequisites:**
- A service client's credentials. No test client is seeded: create one through the admin
  API with a bootstrap admin token ([Bootstrap admin client](#bootstrap-admin-client)):
  `ac -f -X POST $AC/api/v1/admin/clients -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' -d '{"serviceType":"media-handler"}'`
  returns `clientId` and `clientSecret` (shown once).

**Test with existing credentials:**

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Request service token (replace credentials). One recipient per token
# (ADR-0041): name exactly ONE of the client's scopes. A client holding several
# that omits `scope`, or names a service.write.* scope with any other, gets
# 400 INVALID_REQUEST.
ac -i -X POST $AC/api/v1/auth/service/token \
  -u "$CLIENT_ID:$CLIENT_SECRET" \
  -H 'Content-Type: application/json' -d '{"grantType":"client_credentials","scope":"service.write.gc"}'

# Expected response:
# HTTP/1.1 200 OK
# Content-Type: application/json
#
# {
#   "accessToken": "eyJhbGc...",
#   "tokenType": "Bearer",
#   "expiresIn": 7200,
#   "scope": "service.write.gc"
# }

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- JSON response with `accessToken`, `tokenType`, `expiresIn`, `scope`
- `tokenType: "Bearer"`
- `accessToken` is valid JWT (3 base64 parts separated by dots)
- Response time: <350ms (p99 SLO per ADR-0011)

**Validate token structure:**

```bash
# Extract accessToken from response
ACCESS_TOKEN=$(ac -X POST $AC/api/v1/auth/service/token \
  -u "$CLIENT_ID:$CLIENT_SECRET" \
  -H 'Content-Type: application/json' -d '{"grantType":"client_credentials","scope":"service.write.gc"}' | jq -r '.accessToken')

# Decode JWT header (without verification)
echo $ACCESS_TOKEN | cut -d. -f1 | base64 -d 2>/dev/null | jq .
# Expected: {"alg":"EdDSA","typ":"JWT","kid":"auth-us-2025-01"}

# Decode JWT payload
echo $ACCESS_TOKEN | cut -d. -f2 | base64 -d 2>/dev/null | jq .
# Expected: {"sub":"service_id","service_type":"...","scopes":[...],"iss":"...","iat":...,"exp":...}
```

### Test 5: Metrics Endpoint

**Purpose:** Verify Prometheus metrics are exposed.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower ac-service-0 8082:8082 &

# Fetch metrics
ac $AC/metrics | head -50

# Expected output (Prometheus text format):
# # HELP ac_http_requests_total Total number of HTTP requests
# # TYPE ac_http_requests_total counter
# ac_http_requests_total{method="GET",endpoint="/health",status_code="200"} 42
# ...

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- Prometheus text format (lines starting with `#` for metadata)
- Metrics present: `ac_http_requests_total`, `ac_db_query_duration_seconds`, `ac_token_issuance_duration_seconds`
- Response time: <1s

---

## Monitoring and Verification

### Key Metrics to Monitor Post-Deployment

**Service health:**

```promql
# Pod restart count (should be 0 after initial deployment)
kube_pod_container_status_restarts_total{namespace="dark-tower",pod=~"ac-service-.*"}

# Pod readiness (should be 1 for all pods)
kube_pod_status_ready{namespace="dark-tower",pod=~"ac-service-.*"}
```

**Error rate:**

```promql
# HTTP 5xx error rate (should be <1%)
sum(rate(ac_http_requests_total{status_code=~"5.."}[5m])) by (status_code)
/ sum(rate(ac_http_requests_total[5m])) * 100

# Database query errors (should be 0)
increase(ac_db_query_errors_total[5m])
```

**Latency:**

```promql
# p99 token issuance latency (SLO: <350ms)
histogram_quantile(0.99, rate(ac_token_issuance_duration_seconds_bucket[5m]))

# p99 database query latency (SLO: <50ms)
histogram_quantile(0.99, rate(ac_db_query_duration_seconds_bucket[5m]))

# p99 HTTP request duration
histogram_quantile(0.99, rate(http_request_duration_seconds_bucket{namespace="dark-tower",service="ac-service"}[5m]))
```

**Resource utilization:**

```promql
# CPU usage (should be <70% sustained)
rate(container_cpu_usage_seconds_total{namespace="dark-tower",pod=~"ac-service-.*"}[5m]) * 100

# Memory usage (should be <70% of limit)
container_memory_working_set_bytes{namespace="dark-tower",pod=~"ac-service-.*"}
/ container_spec_memory_limit_bytes * 100

# Database connection pool utilization (should be <80%)
ac_db_connections_active / ac_db_connections_max * 100
```

### Grafana Dashboards

**Recommended dashboards:**
- **AC Service Overview** - Health, error rate, latency, throughput
- **AC Database Performance** - Query latency, connection pool, slow queries
- **Kubernetes Pod Metrics** - CPU, memory, network, restarts

**Key panels:**
1. Request rate (QPS)
2. Error rate (%)
3. p50/p95/p99 latency
4. Database connection pool utilization
5. Active signing keys count
6. Token issuance success rate

### Alerting Rules

**Critical alerts (page on-call):**

```yaml
- alert: ACServiceDown
  expr: up{job="ac-service"} == 0
  for: 1m
  severity: critical

- alert: ACHighErrorRate
  expr: rate(ac_http_requests_total{status_code=~"5.."}[5m]) / rate(ac_http_requests_total[5m]) > 0.05
  for: 5m
  severity: critical

- alert: ACDatabaseConnectionFailed
  expr: increase(ac_db_connection_errors_total[5m]) > 0
  for: 2m
  severity: critical

- alert: ACNoActiveSigningKey
  expr: ac_active_signing_keys_count == 0
  for: 1m
  severity: critical
```

**Warning alerts (email/Slack):**

```yaml
- alert: ACHighLatency
  expr: histogram_quantile(0.99, rate(ac_token_issuance_duration_seconds_bucket[5m])) > 0.5
  for: 10m
  severity: warning

- alert: ACDatabaseConnectionPoolHigh
  expr: ac_db_connections_active / ac_db_connections_max > 0.8
  for: 5m
  severity: warning

- alert: ACHighMemoryUsage
  expr: container_memory_working_set_bytes{pod=~"ac-service-.*"} / container_spec_memory_limit_bytes > 0.85
  for: 10m
  severity: warning
```

### Logs Analysis

**Useful log queries (if using centralized logging):**

```bash
# Errors in last hour
kubectl logs -n dark-tower -l app=ac-service --since=1h --tail=-1 | grep -i "error"

# Failed token issuance attempts
kubectl logs -n dark-tower -l app=ac-service --since=1h --tail=-1 | grep "token issuance failed"

# Database connection issues
kubectl logs -n dark-tower -l app=ac-service --since=1h --tail=-1 | grep -i "database.*error"

# Slow queries (if logged)
kubectl logs -n dark-tower -l app=ac-service --since=1h --tail=-1 | grep "slow query"
```

**Log aggregation queries (Loki/CloudWatch/Splunk):**

```logql
# Loki query: Error rate by pod
sum by (pod) (rate({namespace="dark-tower",app="ac-service"} |~ "(?i)error" [5m]))

# Loki query: Top error messages
topk(10, sum by (error_message) (rate({namespace="dark-tower",app="ac-service"} | json | level="error" [1h])))
```

---

## Emergency Contacts

**On-Call Rotation:** See PagerDuty schedule

**Escalation:**
1. **L1:** On-call SRE (PagerDuty)
2. **L2:** Backend team lead
3. **L3:** Infrastructure architect

**Related Teams:**
- **Database Team:** For PostgreSQL issues (CloudNativePG, migrations)
- **Security Team:** For cryptographic issues (signing keys, master key rotation)
- **Service Teams:** For integration issues (GC, MC, MH authentication failures)

---

## References

- **ADR-0003:** Service Authentication & Federation
- **ADR-0008:** Key Rotation Strategy
- **ADR-0011:** Observability Framework
- **ADR-0012:** Infrastructure Architecture
- **Source Code:** `crates/ac-service/`
- **Kubernetes Manifests (base):** `infra/services/ac-service/`
- **Kubernetes Manifests (Kind overlay):** `infra/kubernetes/overlays/kind/services/ac-service/`
- **Database Migrations:** `migrations/`

---

**Last Reviewed:** 2026-03-31
**Next Review:** 2026-04-30
