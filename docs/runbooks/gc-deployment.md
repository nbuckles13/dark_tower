# GC Service Deployment Runbook

**Service**: Global Controller (gc-service)
**Version**: Phase 4 (ADR-0010 Implementation)
**History**: `git log --follow -- docs/runbooks/gc-deployment.md`
**Owner**: Operations Team

---

> **Calling AC** (ADR-0041): AC serves TLS only, on port 8082. The `ac …` / `$AC` commands in this runbook use this helper, which port-forwards and verifies AC's certificate for the AC service. Define it once per shell:
>
> ```bash
> kubectl port-forward -n dark-tower svc/ac-service 8082:8082 >/dev/null &
> kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
> AC=https://ac-service.dark-tower.svc.cluster.local:8082
> ac() { curl -sS --cacert /tmp/dt-ca.pem --connect-to ac-service.dark-tower.svc.cluster.local:8082:localhost:8082 "$@"; }
> ```
>
> **Calling GC** (ADR-0041): GC serves TLS only, on HTTP port 8080 and gRPC port 50051. The `gc …` / `$GC` commands use this helper against a port-forward on local 8080 (`kubectl port-forward -n dark-tower svc/gc-service 8080:8080 &`, or to one pod where a step says so), verifying GC's certificate for the GC service:
>
> ```bash
> GC=https://gc-service.dark-tower.svc.cluster.local:8080
> gc() { curl -sS --cacert /tmp/dt-ca.pem --connect-to gc-service.dark-tower.svc.cluster.local:8080:localhost:8080 "$@"; }
> ```

## Overview

This runbook covers deployment, rollback, and troubleshooting procedures for the Global Controller service. The GC service is the HTTP/3 API gateway responsible for meeting join orchestration, MC assignment, and geographic routing.

**Critical Service**: GC downtime impacts all meeting join operations. Follow pre-deployment checklist carefully.

---

## Manifest Structure

GC service Kubernetes manifests are managed via Kustomize with a base/overlay pattern:

```
infra/
├── services/gc-service/                    # Base manifests
│   ├── kustomization.yaml                  # Explicit resource list
│   ├── config.env                          # configMapGenerator source (name hash-suffixed)
│   ├── deployment.yaml
│   ├── service.yaml
│   ├── secret.yaml
│   ├── pdb.yaml
│   ├── network-policy.yaml
│   └── service-monitor.yaml               # Present in dir but not in kustomization.yaml (needs Prometheus Operator CRD)
└── kubernetes/overlays/kind/
    └── services/gc-service/
        └── kustomization.yaml             # Kind overlay — refs base, adds Kind-specific labels
```

- **Base** (`infra/services/gc-service/`): Contains all production manifests. The `kustomization.yaml` explicitly lists each resource. Files like `service-monitor.yaml` are present in the directory but omitted from `kustomization.yaml` when they require CRDs not available in all environments.
- **Kind overlay** (`infra/kubernetes/overlays/kind/services/gc-service/`): References the base and adds Kind-specific labels.
- Deploy with: `kubectl apply -k infra/kubernetes/overlays/kind/services/gc-service/`

---

## Table of Contents

1. [Pre-Deployment Checklist](#pre-deployment-checklist)
2. [Deployment Steps](#deployment-steps)
3. [Rollback Procedure](#rollback-procedure)
4. [Configuration Reference](#configuration-reference)
5. [Common Deployment Issues](#common-deployment-issues)
6. [Smoke Tests](#smoke-tests)
7. [Monitoring and Verification](#monitoring-and-verification)
8. [OTel Collector Upgrade Discipline](#otel-collector-upgrade-discipline)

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
- [ ] **Test coverage meets minimum** (targeting 90%+ for critical paths)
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
  trivy image gc-service:latest --severity CRITICAL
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
  - MC pod capacity sufficient for expected load

### Coordination

- [ ] **Story 2 task 12: this GC release is a PREREQUISITE of MC's, not an
      independent change.** GC now revives an ENDED meeting assignment on the
      next join (`atomic_assign`), so `assign_meeting` is called once per
      meeting INCARNATION. The MC release that ships alongside it ends a meeting
      when its last participant leaves and calls `NotifyMeetingEnded`; against a
      GC without this fix, every later join to that meeting id fails until the
      retention cleanup removes the row (`GC_RETENTION_DAYS`, 7 days by default).
      **Order: forward GC → MC → MH; rollback MH → MC → GC.** GC is first
      forward and last back. The same total order, and why MC/MH's own
      sender_id rule wins where the two appear to conflict, is recorded in
      `mc-deployment.md` §Coordination; a one-sided note is how the pair gets
      separated. The change is query-only
      (no migration), so rolling GC's image back is clean once MC is back.

- [ ] **Maintenance window scheduled** (if downtime expected)
  - Dependent services notified (AC, MC, MH, Client)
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
kubectl get deployment gc-service -n dark-tower

# Check current pod status
kubectl get pods -n dark-tower -l app=gc-service

# Check current resource utilization
kubectl top pods -n dark-tower -l app=gc-service

# Verify readiness of current pods
kubectl get pods -n dark-tower -l app=gc-service -o json | jq '.items[].status.conditions[] | select(.type=="Ready")'
```

**Expected output:**
- Deployment shows desired replicas (2+)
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
export DATABASE_URL="postgresql://gc_user:<password>@postgres.dark-tower.svc.cluster.local:5432/dark_tower?hostaddr=127.0.0.1&sslmode=verify-full&sslrootcert=/tmp/dt-ca.pem"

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

# Update Deployment with new image
kubectl set image deployment/gc-service \
  gc-service=gc-service:${NEW_VERSION} \
  -n dark-tower

# Verify image updated
kubectl describe deployment gc-service -n dark-tower | grep Image:
```

**Option B: Using kubectl apply -k (declarative, Kustomize)**

```bash
# Update infra/services/gc-service/deployment.yaml
# Change image tag: gc-service:latest → gc-service:v1.2.3

# Apply via Kustomize overlay (Kind environment)
kubectl apply -k infra/kubernetes/overlays/kind/services/gc-service/

# Verify change
kubectl describe deployment gc-service -n dark-tower | grep Image:
```

### 4. Rolling Update Monitoring

Deployments update pods via rolling strategy (maxSurge=1, maxUnavailable=0 for zero-downtime).

**Monitor rollout:**

```bash
# Watch pod status (Ctrl+C to exit)
kubectl get pods -n dark-tower -l app=gc-service -w

# Check rollout status
kubectl rollout status deployment/gc-service -n dark-tower

# Monitor logs from new pod
kubectl logs -f deployment/gc-service -n dark-tower
```

**Expected sequence:**
1. New pod created (beyond current replica count)
2. New pod starts and becomes Ready (health check + readiness check pass)
3. Old pod terminates (SIGTERM sent, 30s drain period)
4. Repeat for all pods

**Typical timeline:**
- Pod startup: 5-15 seconds (database connection + JWKS fetch + TokenManager init)
- Pod termination: 30-35 seconds (graceful shutdown)
- Total per pod: ~45 seconds
- **Total rollout: ~3-4 minutes for 3 replicas**

### 5. Verify Deployment Success

**Pod health:**

```bash
# All pods Running and Ready
kubectl get pods -n dark-tower -l app=gc-service

# Check pod events for errors
kubectl get events -n dark-tower --field-selector involvedObject.kind=Pod,involvedObject.name=gc-service-<pod-suffix>
```

**Logs review:**

```bash
# Check for startup errors
kubectl logs deployment/gc-service -n dark-tower --tail=50

# Look for error patterns
kubectl logs -n dark-tower -l app=gc-service --tail=100 | grep -i "error\|panic\|fatal"
```

**Expected log messages:**
```
Starting Global Controller
Configuration loaded successfully
Connecting to database...
Database connection established
Fetching JWKS from AC service...
JWKS cache initialized
TokenManager started (background refresh)
Prometheus metrics recorder initialized
Global Controller listening on 0.0.0.0:8080
```

### 6. Run Smoke Tests

**See [Smoke Tests](#smoke-tests) section below for detailed test procedures.**

Minimum required smoke tests:
- [ ] Health check returns 200 OK
- [ ] Readiness check returns 200 OK
- [ ] Metrics endpoint returns Prometheus format
- [ ] Authenticated endpoint works (with valid token)
- [ ] CORS preflight from an allowed origin returns 200 + `Access-Control-Allow-Origin` (stanza a)
- [ ] CORS preflight from a disallowed origin returns 403 with no `Access-Control-Allow-Origin` (stanza b)
- [ ] Telemetry proxy accepts an authenticated OTLP POST — 202 (stanza c)
- [ ] Telemetry proxy rejects an unauthenticated POST — 401 (stanza d)
- [ ] Telemetry proxy rejects an oversize body — 413 (stanza e)
- [ ] Telemetry proxy rate-limits a per-user burst — 202s then 429s (stanza f)

#### CORS + Telemetry Proxy Smoke Tests (R-1 / R-2)

**Purpose:** Verify the browser-facing CORS allowlist (`crates/gc-service/src/middleware/cors_observer.rs`, `crates/gc-service/src/routes/mod.rs::build_cors_layer`) and the sanitizing OTLP telemetry proxy (`crates/gc-service/src/handlers/telemetry.rs::ingest`) behave correctly after deploy.

**Prerequisites (shared by every stanza below):**

```bash
# Port-forward to a GC pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
```

- An allowed origin must be configured in `CORS_ALLOWED_ORIGINS` (this runbook assumes `http://localhost:5173`; confirm the live value with `kubectl get deployment/gc-service -n dark-tower -o jsonpath='{.spec.template.spec.containers[?(@.name=="gc-service")].env[?(@.name=="CORS_ALLOWED_ORIGINS")].valueFrom.configMapKeyRef.name}'`, which gives the content-hash-suffixed ConfigMap name, then `kubectl get configmap <that-name> -n dark-tower -o yaml | grep CORS_ALLOWED_ORIGINS`). The allowlist is fail-closed (empty ⇒ no origin allowed) and never `*`.
- A user access token is needed for the authenticated telemetry stanzas. Obtain one with the AC-login pattern from Test 5 (camelCase `accessToken` per the API contract):

```bash
USER_TOKEN=$(ac -X POST $AC/api/v1/auth/user/token \
  -H "Content-Type: application/json" \
  -d "{\"email\":\"$SMOKE_EMAIL\",\"password\":\"$SMOKE_PASSWORD\"}" \
  | jq -r '.accessToken')
```

- The telemetry stanzas POST the canned fixture `infra/smoke/empty-otlp-metrics.bin` (a valid `ExportMetricsServiceRequest` with zero data points) with `Content-Type: application/x-protobuf`. Stanzas expecting **202** additionally require the in-cluster OTel collector to be reachable (an unreachable collector yields 502; an empty `OTEL_COLLECTOR_ENDPOINT` yields 503).

**(a) CORS preflight from an ALLOWED origin → 200 + ACAO**

```bash
gc -i -X OPTIONS $GC/api/v1/meetings \
  -H "Origin: http://localhost:5173" \
  -H "Access-Control-Request-Method: POST" \
  -H "Access-Control-Request-Headers: authorization,content-type"
```

Expected:

```
HTTP/1.1 200 OK
Access-Control-Allow-Origin: http://localhost:5173
```

> **NOTE (behavior vs. expectation):** an allowed preflight returns **200 OK, NOT 204**. `tower_http`'s `CorsLayer` short-circuits a genuine preflight with 200, and `cors_preflight_observer` passes that 200 through untouched — see the unit test `allowed_preflight_passes_through_200_with_acao`, which asserts `StatusCode::OK`. The echoed `Access-Control-Allow-Origin` is the exact configured origin, never `*` (the layer is built explicit-origins-only with `allow_credentials(false)`).

**(b) CORS preflight from a DISALLOWED origin → 403, no ACAO**

```bash
gc -i -X OPTIONS $GC/api/v1/meetings \
  -H "Origin: https://evil.example.com" \
  -H "Access-Control-Request-Method: POST"
```

Expected: `HTTP/1.1 403 Forbidden`, with **no** `Access-Control-Allow-Origin` header, no `Access-Control-Allow-Credentials`, and an empty body. `cors_preflight_observer` rewrites the layer's denied 200-no-ACAO into a fresh 403 and records `gc_cors_preflight_total{origin_class="denied",status="403"}` (the denied-preflight warn log carries the structured `requested_origin` field).

**(c) Telemetry proxy — AUTHENTICATED OTLP POST → 202**

```bash
gc -i -X POST $GC/api/v1/telemetry/v1/metrics \
  -H "Authorization: Bearer $USER_TOKEN" \
  -H "Content-Type: application/x-protobuf" \
  --data-binary @infra/smoke/empty-otlp-metrics.bin
```

Expected: `HTTP/1.1 202 Accepted`. The proxy decodes the OTLP request, applies the deny-by-default PII filter (a no-op for the empty fixture), re-encodes, and forwards to the collector. A 502 means the collector is unreachable (`GcError::BadGateway`); a 503 means the proxy is disabled (empty `OTEL_COLLECTOR_ENDPOINT`).

**(d) Telemetry proxy — UNAUTHENTICATED → 401**

```bash
gc -i -X POST $GC/api/v1/telemetry/v1/metrics \
  -H "Content-Type: application/x-protobuf" \
  --data-binary @infra/smoke/empty-otlp-metrics.bin
```

Expected:

```
HTTP/1.1 401 Unauthorized
WWW-Authenticate: Bearer realm="dark-tower-api", error="invalid_token"
```

The route sits behind `require_user_auth`; a missing Bearer token is rejected before the handler runs.

**(e) Telemetry proxy — OVERSIZE body (> 256 KiB) → 413**

```bash
# 300000 bytes (~293 KiB): above the 256 KiB user-facing limit, below the 512 KiB
# (2x) layer ceiling, so it hits the handler's exact-limit gate (status="rejected_size").
head -c 300000 /dev/zero > /tmp/oversize-otlp.bin

gc -i -X POST $GC/api/v1/telemetry/v1/metrics \
  -H "Authorization: Bearer $USER_TOKEN" \
  -H "Content-Type: application/x-protobuf" \
  --data-binary @/tmp/oversize-otlp.bin

rm -f /tmp/oversize-otlp.bin
```

Expected: `HTTP/1.1 413 Payload Too Large` with body code `PAYLOAD_TOO_LARGE`. The size check (`body.len() > telemetry_proxy_max_bytes`; `TELEMETRY_PROXY_MAX_BYTES` in config.env, reference 262144) runs FIRST — before content-type and before OTLP decode — so the oversize body is rejected regardless of content. A body above 512 KiB (2×) is instead rejected by the route `DefaultBodyLimit` layer (still 413, but no `rejected_size` metric).

**(f) Telemetry proxy — per-user RATE-LIMIT burst → 202s then 429s**

```bash
# Use a token whose `sub` has an unspent budget (a dedicated smoke account is
# cleanest: the GCRA cell is keyed on JWT `sub`, so re-logging the same user
# does NOT reset it). Acquire it from a SEPARATE account than $USER_TOKEN:
BURST_TOKEN=$(ac -X POST $AC/api/v1/auth/user/token \
  -H "Content-Type: application/json" \
  -d "{\"email\":\"$SMOKE_BURST_EMAIL\",\"password\":\"$SMOKE_BURST_PASSWORD\"}" \
  | jq -r '.accessToken')

# Fire 70 rapid sequential POSTs.
for i in $(seq 1 70); do
  gc -o /dev/null -w "%{http_code}\n" -X POST \
    $GC/api/v1/telemetry/v1/metrics \
    -H "Authorization: Bearer $BURST_TOKEN" \
    -H "Content-Type: application/x-protobuf" \
    --data-binary @infra/smoke/empty-otlp-metrics.bin
done | sort | uniq -c
```

Expected: a mix of `202` then `429` — roughly the first ~60 return **202** and the remainder return **429** (`RATE_LIMIT_EXCEEDED`). The per-user limiter is a `governor` GCRA quota of `TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE` (config.env, reference 60) requests/minute keyed on JWT `sub`, so burst capacity is 60 and cells replenish at ~1/second — the exact 202/429 split depends on how long the loop takes. The 429 rejection (`status="rejected_rate"`, and `gc_telemetry_rate_limited_total{reason="per_user"}`) fires before OTLP decode/forward.

### 7. Monitor Metrics

**Verify metrics collection:**

```bash
# Port-forward to access metrics endpoint
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Fetch metrics
gc $GC/metrics

# Kill port-forward
kill %1
```

**Check key metrics:**
- `gc_http_request_duration_seconds` - HTTP request latency (p95 <200ms SLO)
- `gc_mc_assignment_duration_seconds` - MC assignment latency (p95 <20ms SLO)
- `gc_db_query_duration_seconds` - Database query latency (p99 <50ms)

**Prometheus queries (if Prometheus available):**

```promql
# Error rate (should be near 0%)
sum(rate(gc_http_requests_total{status_code=~"5.."}[5m])) / sum(rate(gc_http_requests_total[5m]))

# p95 latency (should be <200ms per ADR-0010)
histogram_quantile(0.95, sum by(le) (rate(gc_http_request_duration_seconds_bucket[5m])))

# MC assignment success rate
sum(rate(gc_mc_assignments_total{status="success"}[5m])) / sum(rate(gc_mc_assignments_total[5m]))
```

### 8. Traffic Verification

**Confirm service is receiving traffic:**

```bash
# Check Service endpoints
kubectl get endpoints gc-service -n dark-tower

# Verify traffic reaching pods (requires metrics)
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_http_requests_total
kill %1
```

Expected: `gc_http_requests_total` counter increasing over time.

### 9. Post-Deployment Checklist

- [ ] All pods Running and Ready
- [ ] Smoke tests pass (health, ready, metrics, authenticated endpoint)
- [ ] No errors in logs (last 5 minutes)
- [ ] Metrics available in Prometheus
- [ ] Error rate <1% (if baseline traffic exists)
- [ ] p95 latency <200ms (ADR-0010 SLO)
- [ ] MC assignment success rate >99%
- [ ] Database connection pool healthy (<80% utilization)
- [ ] TokenManager refreshing tokens successfully

---

## Rollback Procedure

### When to Rollback

**Immediate rollback criteria** (do not wait):

1. **Pod startup failures**
   - Pods stuck in CrashLoopBackOff >5 minutes
   - Pods failing readiness checks consistently
   - Database connection failures
   - AC JWKS fetch failures

2. **Critical functionality broken**
   - Meeting join endpoint returning 500 errors
   - MC assignment failures >10%
   - Token validation failures (401 on valid tokens)

3. **Severe performance degradation**
   - p95 latency >500ms (2.5x SLO)
   - Error rate >5%
   - Database connection pool exhausted

4. **Security issues discovered**
   - Vulnerability in new code
   - Token validation bypass
   - Authorization failures

**Monitoring period before declaring success:**
- Minimum: 15 minutes post-deployment
- Recommended: 1 hour for major changes
- Critical changes: 24 hours with on-call monitoring

### How to Rollback

**Rollback floor: `max_exclude_handler_ids` (Story 4 GC-3).** GC-3 added
`RegisterMCResponse.max_exclude_handler_ids` (from `GC_MH_MAX_EXCLUDE_HANDLER_IDS`), and
MC-C makes an MC refuse to register when it is zero or absent. **Once MC-C is deployed, do not
roll GC back past GC-3 (the commit that adds `max_exclude_handler_ids`) without first rolling MC
back past MC-C.** An older GC sends 0, so every MC (re)registration fails fleet-wide and no new
meeting gets an MC. An older GC also answers `AcquireMediaHandler` with `UNIMPLEMENTED`. Before
MC-C is deployed, GC rollback past GC-3 is safe (the field and rpc are additive and unused).

**Rollback floor: incarnation fence (2026-11-15 meeting-end-safety; migration
`20261115000001_meeting_assignment_id.sql`).** GC, MC and the proto changed together: MC refuses an
`AssignMeetingWithMh` without a valid `assignment_id`, and GC refuses a `NotifyMeetingEnded` without
`controller_id` + `assignment_id` (and answers with `outcome`, not `acknowledged`). **Roll GC and MC
forward and back TOGETHER, never one across this change without the other.** An older GC sends no
`assignment_id`, so every new meeting assignment is refused fleet-wide; an older MC's notify is
refused as `INVALID_ARGUMENT` (and an older MC reads the new response as "not acknowledged"). The
schema half is below (§Database Rollback Considerations): the new column is `NOT NULL` with no
default, so an older GC image cannot insert assignments until the column is relaxed.

**Step 1: Identify previous version**

```bash
# Find previous image version
kubectl rollout history deployment/gc-service -n dark-tower

# Get image from previous revision
kubectl rollout history deployment/gc-service -n dark-tower --revision=<PREVIOUS_REVISION>
```

**Step 2: Rollback Deployment**

```bash
# Rollback to previous revision
kubectl rollout undo deployment/gc-service -n dark-tower

# Or rollback to specific revision
kubectl rollout undo deployment/gc-service -n dark-tower --to-revision=<REVISION>

# Monitor rollback
kubectl rollout status deployment/gc-service -n dark-tower
```

**Step 3: Verify rollback success**

```bash
# Check pods running previous version
kubectl get pods -n dark-tower -l app=gc-service -o jsonpath='{.items[*].spec.containers[0].image}'

# Run smoke tests (see Smoke Tests section)
# Verify health, ready, metrics endpoints
```

**Step 4: Rollback database migration (if applicable)**

**CRITICAL:** Only rollback database if new migration is incompatible with previous code.

```bash
# Connect to database. PostgreSQL is TLS only (ADR-0041): from a machine outside the
# cluster, fetch the CA bundle and reach the server through a port-forward, dialling the
# forwarded address (hostaddr) while verifying the service's name (the URL's host).
kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
kubectl port-forward -n dark-tower svc/postgres 5432:5432 >/dev/null &
export DATABASE_URL="postgresql://gc_user:<password>@postgres.dark-tower.svc.cluster.local:5432/dark_tower?hostaddr=127.0.0.1&sslmode=verify-full&sslrootcert=/tmp/dt-ca.pem"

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

**`20261115000001_meeting_assignment_id.sql` is backward-INCOMPATIBLE for an older GC image** (the
`assignment_id UUID NOT NULL` column has no default, so a pre-fence GC's `INSERT` fails with
SQLSTATE 23502 and no new meeting can be assigned). Migrations roll FORWARD only (sqlx keeps no
down-migrations here). To run an older GC image, first apply a follow-up migration that relaxes the
column — `ALTER TABLE meeting_assignments ALTER COLUMN assignment_id SET DEFAULT gen_random_uuid();`
(or `DROP COLUMN assignment_id`) — and only THEN roll the GC (and, per the rollback floor above, MC)
image back. Re-rolling forward to the fence: drop that default again in a further migration, so a
writer that forgets the id fails loudly instead of minting one no MC knows.

**Meeting release rollout note (ADR-0010 §3 meeting release; no migration).** Before this change GC
never wrote `active`, so every legacy meeting is still `scheduled`. After the first deploy, legacy
`scheduled` rows whose `COALESCE(scheduled_start_time, created_at)` is older than
`GC_MEETING_UNSTARTED_EXPIRY_SECONDS` and that have no live-MC assignment are **cancelled**. Cancelled
is terminal (join 404), so those old meeting links stop working rather than becoming re-joinable.
The same applies to a meeting joined and ended through an old replica during the roll. This is
accepted: there is no production data. In Kind, a seeded meeting such as `dev-test-123` (status
`active`, no assignment) is swept to `ended` and stays re-joinable by a member. Expect a one-time
burst of `gc_meeting_releases_total{path=orphaned|unstarted_expired}` and `gc.meeting.lifecycle`
"Meeting released" lines, in `GC_MEETING_SWEEP_BATCH_SIZE`-sized batches over several ticks, and
possibly the "hit its per-tick batch cap" WARN. This is expected, not a bug.

---

## Configuration Reference

### Environment Variables

| Variable | Required | Description | Default | Example |
|----------|----------|-------------|---------|---------|
| `DATABASE_URL` | **Yes** | PostgreSQL connection string with TLS | None | `postgresql://gc_user:password@postgres.dark-tower.svc.cluster.local:5432/dark_tower?sslmode=verify-full&sslrootcert=/etc/internal-ca/ca-bundle.pem` |
| `AC_JWKS_URL` | **Yes** | Authentication Controller JWKS endpoint. Must be `https://` (ADR-0041): a plaintext URL stops startup. | None | `https://ac-service.dark-tower:8082/.well-known/jwks.json` |
| `AC_INTERNAL_URL` | **Yes** | Authentication Controller base URL (service token + meeting/guest token requests). Must be `https://` (ADR-0041). | None | `https://ac-service.dark-tower:8082` |
| `INTERNAL_CA_BUNDLE_PATH` | **Yes** | The internal CA bundle GC verifies internal servers against (ADR-0041): the mounted `internal-ca-bundle` ConfigMap. Re-read when it changes. | None | `/etc/internal-ca/ca-bundle.pem` |
| `INTERNAL_TLS_CERT_PATH` / `INTERNAL_TLS_KEY_PATH` | **Yes** | The certificate and key GC's HTTP and gRPC listeners serve (ADR-0041): the mounted `gc-service-internal-tls` Secret. There is no plaintext listener; missing or unusable files stop startup. Re-read on renewal. | None | `/etc/internal-tls/tls.crt`, `/etc/internal-tls/tls.key` |
| `INTERNAL_TLS_RELOAD_INTERVAL_SECONDS` | **Yes** | How often the mounted TLS files are checked for a renewal or rotation. 1..3600. | None | `30` |
| `MC_GRPC_TLS_NAME` | **Yes** | The DNS name every registered MC gRPC endpoint must present a certificate for (ADR-0041 §2). MC endpoints are pod IPs; GC sends nothing, its bearer included, to one that does not prove to be an MC. | None | `mc-service.dark-tower.svc.cluster.local` |
| `AC_CLIENT_ASSERTION_PATH` | **Yes** | GC's credential to AC (ADR-0041 §3): the path of the pod's projected Kubernetes service account token (audience `ac-service`, the `ac-client-assertion` volume), sent to AC as a client assertion and re-read on every refresh. There is no client id or secret. A missing or empty file stops startup. | None | `/var/run/secrets/ac-service/token` |
| `BIND_ADDRESS` | **Yes** | TCP bind address for the HTTP server | Reference `0.0.0.0:8080` (config.env) | `0.0.0.0:8080` |
| `GC_GRPC_BIND_ADDRESS` | **Yes** | TCP bind address for the gRPC server (MC/MH registration, heartbeats, `NotifyMeetingEnded`) | Reference `0.0.0.0:50051` | `0.0.0.0:50051` |
| `GC_REGION` | **Yes** | This GC's deployment region (MC/MH placement, MH availability gauge) | Reference `local` (Kind) | `us-east-1` |
| `JWT_CLOCK_SKEW_SECONDS` | **Yes** | Allowed clock skew for JWT validation, seconds; range [1, 600] | Reference `300` | `300` |
| `RATE_LIMIT_RPM` | **Yes** | Per-client HTTP API rate limit, requests/minute; > 0 | Reference `100` | `100` |
| `MC_STALENESS_THRESHOLD_SECONDS` | **Yes** | THE MC liveness threshold: the health checker marks MCs stale with it, and join reuse, join failover and the assignment-cleanup backstop all treat an MC whose heartbeat is younger as ALIVE, whatever its `health_status` (ADR-0010 §3). Must exceed the 10 s fast-heartbeat interval GC pushes to MCs, else startup fails. Raising it delays failover of a dead MC's meetings; lowering it toward the heartbeat interval risks failing over meetings of a live MC (a split meeting). | Reference `30` | `30` |
| `GC_ASSIGN_COMMIT_BUDGET_MS` | **Yes** | Accept->commit budget: how long after GC sends `AssignMeetingWithMh` the assignment row may still commit; past it no row is written and the next MC is tried. Range [1, 2500] (half of MC's shortest join window, `common::meeting_lifecycle::MIN_MEETING_JOIN_WINDOW`). A breach the budget cannot stop shows as `gc_meeting_end_notifications_total{outcome="fenced"}` (`gc-incident-response.md`, Scenario 3). | Reference `2000` | `2000` |
| `GC_CLEANUP_INTERVAL_SECONDS` | **Yes** | Cleanup task interval; >= 1. One tick runs four steps: the assignment backstop, assignment retention, and the two meeting-release sweeps (ADR-0010 §3). It is the `interval` term of the meeting-release bounds and the unit of `GCCleanupStepStalled`. Lowered from 3600 to 300 with meeting release: the steps are LIMIT-bounded and idempotent across replicas | Reference `300` (Kind overlay `10`) | `300` |
| `GC_DRAIN_SECONDS` | **Yes** | Seconds GC keeps serving in-flight requests after SIGTERM; `0..=30`, must stay below `terminationGracePeriodSeconds` (35; a gc-test-utils test pins both). Missing, unparseable or out of range refuses boot (it used to be read with `unwrap_or(30)` and supplied by no manifest) | Reference `30` | `30` |
| `GC_INACTIVITY_HOURS` | **Yes** | Backstop age floor: a row is ended only when its MC is no longer alive AND the row is older than this; >= 1 | Reference `1` | `1` |
| `GC_RETENTION_DAYS` | **Yes** | Ended assignment rows are hard-deleted after this; >= 1 | Reference `7` | `7` |
| `GC_MEETING_UNSTARTED_EXPIRY_SECONDS` | **Yes** | Path 3 of meeting release: a `scheduled` meeting never activated is `cancelled` (terminal) <= expiry + interval after `LEAST(COALESCE(scheduled_start_time, created_at), created_at + horizon)`. Also the earliest `scheduled_start_time` create accepts (now - expiry). Range [60, 2592000]. Kind keeps the reference value, so other suites' and demos' meetings are never cancelled between create and join | Reference `86400` | `86400` |
| `GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS` | **Yes** | Scheduling horizon: create rejects a later `scheduled_start_time` (400), and the path-3 sweep clamps every row to `created_at + horizon`. Worst-case cap hold for a never-joined meeting = horizon + expiry + interval. Range [0, 31536000] (hard ceiling) | Reference `2592000` | `2592000` |
| `GC_MEETING_ORPHAN_GRACE_SECONDS` | **Yes** | Path 2 of meeting release: an `active` meeting with no live-MC assignment is `ended` <= grace + interval after the later of the MC's last heartbeat and the meeting's last write (admission, assignment, or host settings PATCH). Range [`MC_STALENESS_THRESHOLD_SECONDS`, 86400], cross-validated at startup | Reference `600` (Kind overlay `45`) | `600` |
| `GC_MEETING_SWEEP_BATCH_SIZE` | **Yes** | Rows per meeting-release sweep batch; [1, 10000] | Reference `500` | `500` |
| `GC_MEETING_SWEEP_MAX_BATCHES_PER_TICK` | **Yes** | Batches per meeting-release step per tick; [1, 1000]. Exiting at the cap with a full last batch logs a WARN (backlog carried over, bound at risk) | Reference `20` | `20` |
| `GC_MEETING_LOCK_TIMEOUT_MS` | **Yes** | `lock_timeout` for the meeting-lifecycle transactions (create, member re-admission, meeting end, sweep); [1, 30000]. A timeout is a retryable 503 `RETRY_LATER` (`error_type="lock_contention"`), never an org-limit refusal | Reference `2000` | `2000` |
| `OTEL_COLLECTOR_ENDPOINT` | **Yes** | Telemetry-proxy forward base (bare `scheme://host:port`); an explicitly EMPTY value disables the proxy (503). Otherwise it must be `https://` (ADR-0041 §5) or GC refuses to start: the collector serves TLS only and GC verifies it against the internal CA bundle | Reference `https://otel-collector.dark-tower:4318` | |
| `TELEMETRY_PROXY_MAX_BYTES` | **Yes** | Telemetry proxy payload cap, bytes; > 0. env-test 31 reads the deployed value | Reference `262144` | `262144` |
| `TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE` | **Yes** | Per-user (per pod) telemetry limit; > 0. env-test 31 reads the deployed value | Reference `60` | `60` |
| `OTEL_SAMPLE_RATE` | **Yes** | Head-sampling ratio [0.0, 1.0] (validated by `init_otel` when OTel is enabled) | Reference `1.0` | `1.0` |
| `DEPLOYMENT_ENVIRONMENT` | **Yes** | `deployment.environment` OTel resource attribute | Reference `development` | `production` |
| `OTEL_ENABLED` / `OTLP_ENDPOINT` | No (modes) | GC's own span export; unset = off | `false` / empty | |
| `CORS_ALLOWED_ORIGINS` | No (mode) | Browser CORS allowlist; unset or empty = fail-closed (no origin allowed). An entry that is not a valid header value fails startup naming it | empty | `http://localhost:5173` |
| `RUST_LOG` | No | Logging level | `info` | `info,gc_service=debug` |
| `GC_MH_LOAD_REPORT_INTERVAL_MS` | **Yes** | Load-report interval (ms) GC pushes to every MH in `RegisterMHResponse`; range [1000, 60000]. The MH staleness bound is derived from it: B = `GC_MH_STALENESS_MULTIPLIER` × this. Published as `gc_mh_load_report_interval_seconds` (GC's configured value, not the cadence running MHs use). **Not a one-step change**: an MH adopts the interval only when it registers, but a new B applies fleet-wide as soon as GC rolls, and every MH's live cadence must stay well below every GC replica's B. To lower it: roll GC, then roll the MH fleet so every MH re-registers and adopts the new interval (each new pod is a new incarnation): replace each MH with `./infra/kind/scripts/mh.sh up --owner <owner>` then `./infra/kind/scripts/mh.sh drain <k> --owner <owner>` (`<owner>` = the slot's owner in `mh.sh list`, normally `baseline`), one at a time (MH is a per-slot pool; never `rollout restart` an `mh-s<k>`). Rolling the MH fleet drains each replaced MH and MC moves its meetings (a small blip per meeting; only what is not moved by the drain deadline is shed), so schedule it like any MH roll ([`mh-deployment.md` §Rollout With Media Flowing](mh-deployment.md#rollout-with-media-flowing)); `./infra/kind/scripts/mh.sh upgrade` does not help here (it replaces only revision-stale MHs). Do the lowering in one step only if k × new interval stays comfortably above the old interval; otherwise raise the multiplier first, in a separate rollout. To raise it: keep the new interval well below the current B (k × old interval), or raise the multiplier first. **Alert derivation that cites it:** `GCMhRegistrationPingPong` (`gc-alerts.yaml`; `gc-incident-response.md` Scenario 14; holds while the interval is <= ~30 s, checked by env-test 33) assumes two live MHs on one address evict each other at this cadence (~2 supersedes per 10 s at the default, ~120 per 10 m against its `superseded >= 20` floor), and the `address_conflict` warning's `for:` is anchored to B; re-derive both if this value or k changes. | Reference `10000` (config.env) | `10000` |
| `GC_MH_STALENESS_MULTIPLIER` | **Yes** | k in B = k × `GC_MH_LOAD_REPORT_INTERVAL_MS`, the ONE MH freshness bound (selection, stale sweep incl. draining, `gc_mh_available`); range [2, 10]. Published as `gc_mh_staleness_threshold_seconds`. Takes effect when GC rolls. Raising k is always safe; lowering k shrinks B immediately and follows the same cadence-below-every-replica's-B rule as the interval. | Reference `3` | `3` |
| `GC_MH_REGISTRY_RETENTION_SECONDS` | **Yes** | Registry rows with no load report for this long are deleted on the MH health-checker tick (rows are per MH incarnation). Must exceed B (compared in ms) and be at most `2592000` (30 d); otherwise startup fails. | Reference `3600` | `3600` |
| `GC_MH_INITIAL_HANDLERS_PER_MEETING` | **Yes** | MHs selected for a NEW meeting (fewer if fewer are selectable); range [1, 4]. Existing meetings are unaffected. | Reference `2` | `2` |
| `GC_MH_MAX_EXCLUDE_HANDLER_IDS` | **Yes** | Cap on `AcquireMediaHandlerRequest.exclude_handler_ids` (ADR-0039 §3): pushed to every MC in `RegisterMCResponse.max_exclude_handler_ids` and enforced by `AcquireMediaHandler` (longer lists are `INVALID_ARGUMENT`, `gc_mh_replacement_requests_total{outcome="invalid_request"}`). Range [4, 64]; startup refuses a value ≤ `GC_MH_INITIAL_HANDLERS_PER_MEETING`. MC derives its per-meeting attempt bound as cap − current set size, and removed handlers stay excluded for the meeting's life, so a meeting gets about 14 lifetime replacements at the default (16 − 2 initial), then MC stops acquiring (`rate_limited`). **Changes reach an MC only when it re-registers.** Raising is safe: roll GC, then roll MC so each MC adopts the new cap. Lowering: roll GC, then roll MC right after; until each MC re-registers, its replacement requests whose exclude list is longer than the new cap fail, visible as `gc_mh_replacement_requests_total{outcome="invalid_request"}` rising after the GC roll. | Reference `16` | `16` |
| `GC_MH_WT_ALLOWED_HOSTS` | **Yes** | RegisterMH arm 0, client-facing zone: hosts an MH may advertise in `webtransport_endpoint` (scheme is `https`, fixed in code). Comma-separated exact hosts (DNS name or IP literal) or `.suffix` entries (label boundary, never the apex, never an IP host). Empty, `*`, `.` or a malformed entry fails startup naming the key. Narrowing it does NOT evict registered MHs (existing rows are not re-validated); it affects new registrations only. To change Kind's value change the kind-config / helper port table and redeploy; never edit `config.env`. | **Rendered per environment** (base `config.env` is EMPTY: GC refuses to start without the render). Kind: `deploy.sh` (`gc_mh_allowlist_literals`), from the MH slot table's advertised hosts | host-mode `127.0.0.1` (devloop: the cluster's `DT_HOST_GATEWAY_IP`). Live values: see the command under this table. |
| `GC_MH_WT_ALLOWED_PORTS` | **Yes** | RegisterMH arm 0, client-facing ports (1–65535; explicit port required in the endpoint). Same change and re-validation rules as the hosts key. | **Rendered per environment** (base `config.env` is EMPTY: GC refuses to start without the render). Kind: `deploy.sh` (`gc_mh_allowlist_literals`), from the slot table's host ports | host-mode `4440`–`4445` (devloop: the helper's per-slug slot ports) |

**Live allowlist values** (the ConfigMap generation the running Deployment references; old hash-named
generations are never pruned, so a label-selector listing would mix stale and live values):

```bash
kubectl get cm -n dark-tower "$(kubectl get deploy gc-service -n dark-tower -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="GC_MH_WT_ALLOWED_HOSTS")].valueFrom.configMapKeyRef.name}')" -o yaml | grep GC_MH_
```

Every key marked **Yes** has no compiled-in default (2026-11-15: no setting
silently substitutes a value); a missing one fails startup as in the table below.
The `GC_MH_*` registry and allowlist keys have no compiled-in default. The five registry keys' reference
values live in `infra/services/gc-service/config.env`; the two allowlist keys
(`GC_MH_WT_ALLOWED_HOSTS`, `GC_MH_WT_ALLOWED_PORTS` — the client-facing zone; the internal gRPC
endpoint has no list since ADR-0041, only "canonical `https`, an IP literal that is not loopback, link-local or unspecified") are EMPTY there by design (a converge that skips
the deploy render leaves the new GC ReplicaSet in `CrashLoopBackOff` naming the key while the old pods keep
serving; remedy: re-run `./infra/kind/scripts/deploy.sh` / `dev-cluster deploy`, never hand-fill `config.env`).

A bad key fails the new GC pods in one of two ways, and in both the old ReplicaSet keeps serving. Fix the key
at its source, then re-apply: `config.env` for the registry keys; for the two
rendered allowlist keys, the render input (kind-config / helper port table), then re-run
`./infra/kind/scripts/deploy.sh`:

| Cause | Signal | Where the answer is |
|---|---|---|
| Key absent from the `gc-service-config` ConfigMap (the Deployment's `configMapKeyRef` is hard) | `CreateContainerConfigError`: no container ever runs | `kubectl describe pod -n dark-tower -l app=gc-service` names the missing key. `kubectl logs` is **empty** |
| Key present but out of range, non-numeric, or retention ≤ the staleness bound; or an allowlist key EMPTY (render skipped) or malformed; or a malformed `CORS_ALLOWED_ORIGINS` entry | `CrashLoopBackOff` | `kubectl logs --previous -n dark-tower -l app=gc-service --tail=-1`: the `ConfigError` names the key |

The shared explanation of why the `kubectl logs` reflex misleads here is `mc-deployment.md`
[§Config-failure triage](mc-deployment.md#config-failure-triage-three-signals-and-kubectl-logs-is-wrong-for-all-three).

**RegisterMH rejects (`gc_mh_registrations_total{outcome="invalid_endpoint"|"address_conflict"|"endpoint_changed"}`).**
A rejected MH keeps running and retries `RegisterMH` with backoff forever; it is never selectable (it reports
not-ready, so `mh.sh up` fails `not-available-timeout`). Triage: the GC `warn` line (`MH registration rejected:
...`) names the `handler_id`, the field (`webtransport_endpoint`/`grpc_endpoint`) and the failed component
(`scheme`/`host`/`port`/`syntax`), with the endpoint. `invalid_endpoint` on a fresh Kind cluster = the rendered
allowlist does not match the slot addresses (render drift; re-run deploy). `address_conflict` = a fresh serving
row holds one of the endpoints: it resolves by itself once that row goes stale (after the staleness bound), so
persistence beyond the bound means two live holders of one address — check `mh.sh list` and drain the
conflicting slot. A single `superseded{match="both"}` is a routine in-place crash restart.

**Rolling update window.** During a GC roll, old replicas still run the pre-rule registration (silent endpoint
rewrite, no lock); the rule is guaranteed only once every replica runs the new code. Until the roll completes,
an old replica can INSERT a new row whose endpoint overlaps a live one, or rewrite its own row's endpoints,
outside both the registry lock and the new rule (a new replica's row locks cannot cover a row that does not
exist yet). A failed registration (database failure, or a registry-invariant breach observed under the lock — a GC bug,
report it) answers INTERNAL `Registration failed`, shows as
`gc_db_queries_total{operation="register_mh_txn",status="error"}`, and the MH retries; the GC error log line
says which. Rollback = converge from the previous checkout (no schema change; an old GC ignores the extra keys).

**Expected recovery after a GC or database outage longer than `GC_MH_REGISTRY_RETENTION_SECONDS`:** the
first MH health-checker tick after recovery deletes every MH row (all are older than retention). Each MH's
next load report gets NOT_FOUND, and it re-registers on its own within about one load-report interval.
Until then there are no selectable MHs, so expect a brief burst of meeting refusals and of
`gc_mh_load_reports_total{outcome="unknown_handler"}` (= MH alive, row gone). This self-heals; do not chase it.

### Kubernetes Secrets

GC has **no Secret of its own**.

- **Database**: `deployment.yaml` composes `DATABASE_URL` from `postgres-secret` (the credential's one owner), so there is no second copy to drift.
- **AC credential**: none is stored. GC runs as ServiceAccount `gc-service` and authenticates to AC with its pod's projected service account token (ADR-0041 §3; `AC_CLIENT_ASSERTION_PATH`). The kubelet issues and rotates it; there is nothing to create or rotate by hand. AC's client record for GC names that service account (`subject`).
- **TLS**: `gc-service-internal-tls`, issued and renewed by cert-manager (see "Internal TLS").

### Kubernetes ConfigMap

**ConfigMap: `gc-service-config`** (namespace: `dark-tower`). It is **generated** from
`infra/services/gc-service/config.env` by `configMapGenerator`, and the live object's name carries a content
hash (`gc-service-config-<hash>`, ADR-0038 §2). The block below is the rendered shape,
with the hash omitted.

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: gc-service-config
  namespace: dark-tower
data:
  AC_JWKS_URL: "https://ac-service.dark-tower:8082/.well-known/jwks.json"
  AC_TOKEN_URL: "https://ac-service.dark-tower.svc.cluster.local:8082/api/v1/auth/service/token"
  JWT_CLOCK_SKEW_SECONDS: "60"
```

### Resource Limits

**Current configuration** (from `deployment.yaml`):

```yaml
resources:
  requests:
    cpu: 250m      # 0.25 CPU cores
    memory: 256Mi  # 256 MiB RAM
  limits:
    cpu: 1000m     # 1 CPU core
    memory: 512Mi  # 512 MiB RAM
```

**Tuning guidance:**
- **requests**: Guaranteed resources, used for scheduling
- **limits**: Maximum resources, pod killed if exceeded
- Increase if pods OOMKilled or CPU throttled
- Decrease if utilization consistently <30%

### Database Configuration

**PostgreSQL connection pool settings** (configured in code per ADR-0012):

- **max_connections**: 10 (default, adjust for production)
- **min_connections**: 2 (warm connections to reduce latency)
- **acquire_timeout**: 5 seconds (fail fast on connection issues)
- **idle_timeout**: 600 seconds (10 minutes)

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
# GC composes DATABASE_URL from postgres-secret: verify it exists
kubectl get secret postgres-secret -n dark-tower
kubectl describe pod <gc-pod> -n dark-tower | grep -A 5 "Mounts:"

# Test database connectivity from pod
kubectl exec -it <gc-pod> -n dark-tower -- psql $DATABASE_URL -c "SELECT 1"

# Check PostgreSQL logs for connection rejections
kubectl logs -n dark-tower postgres-0 --tail=100 | grep -i "connection\|authentication"

# Verify network policy allows traffic
kubectl get networkpolicy -n dark-tower
kubectl describe networkpolicy gc-service -n dark-tower
```

**Fix:**
1. Correct `DATABASE_URL` in Secret
2. Verify PostgreSQL credentials
3. Adjust network policy to allow GC → PostgreSQL traffic (TCP:5432)

### Issue 2: AC JWKS Fetch Failures

**Symptoms:**
- Pods failing readiness checks
- Logs show: `Failed to fetch JWKS` or `JWKS cache unavailable`
- All authenticated endpoints returning 401

**Causes:**
- AC service not running or not ready
- `AC_JWKS_URL` incorrect in ConfigMap
- NetworkPolicy blocking GC → AC traffic
- AC service returning invalid JWKS

**Resolution:**

```bash
# Check AC service is running
kubectl get pods -n dark-tower -l app=ac-service

# Test JWKS endpoint directly
kubectl exec -it <gc-pod> -n dark-tower -- curl -i --cacert /etc/internal-ca/ca-bundle.pem $AC_JWKS_URL

# Check GC logs for JWKS errors
kubectl logs deployment/gc-service -n dark-tower --tail=100 | grep -i "jwks"

# Verify AC_JWKS_URL in ConfigMap
# (the ConfigMap name is content-hash-suffixed; resolve it through the Deployment)
kubectl get configmap -n dark-tower -o yaml \
  "$(kubectl get deployment/gc-service -n dark-tower \
     -o jsonpath='{.spec.template.spec.containers[?(@.name=="gc-service")].env[?(@.name=="AC_JWKS_URL")].valueFrom.configMapKeyRef.name}')" \
  | grep AC_JWKS_URL
```

**Fix:**
1. Ensure AC service is running and ready
2. Correct `AC_JWKS_URL` in ConfigMap
3. Adjust NetworkPolicy to allow GC → AC traffic (TCP:8082)

### Issue 3: TokenManager Refresh Failures

**Symptoms:**
- Logs show: `TokenManager: Failed to refresh token`
- Metrics: `gc_token_refresh_total{status="error"}` incrementing
- GC → MC calls failing with authentication errors

**Causes:**
- AC service rejecting token requests
- GC's service account token is refused: wrong ServiceAccount, wrong token audience, or AC's client record for GC names another subject
- AC cannot reach the cluster's TokenReview API (AC answers 503)
- AC rate limiting GC requests
- Network connectivity issues to AC token endpoint

**Resolution:**

```bash
# Check TokenManager logs
kubectl logs deployment/gc-service -n dark-tower --tail=100 | grep -i "token"

# Obtain a token the way gc-service does (from a machine with cluster access; `ac` is the
# helper at the top of this runbook). One recipient per token (ADR-0041): GC holds one for MCs and one for AC — repeat with scope internal:meeting-token.
SA_TOKEN=$(kubectl create token gc-service -n dark-tower --audience ac-service)
ac -i -X POST $AC/api/v1/auth/service/token -H 'Content-Type: application/json' \
  -d "{\"grantType\":\"client_credentials\",\"clientAssertionType\":\"urn:ietf:params:oauth:client-assertion-type:jwt-bearer\",\"clientAssertion\":\"$SA_TOKEN\",\"scope\":\"service.write.mc\"}"
# 200: the path works end to end. 401: see ac-service-incident-response.md
# "Service account authentication". 503: AC cannot reach the cluster's TokenReview API.

# Check AC service logs for rejection reasons
kubectl logs deployment/ac-service -n dark-tower --tail=100 | grep -i "rejected\|invalid"
```

**Fix:**
1. Verify the pod runs as ServiceAccount `gc-service` and mounts the `ac-client-assertion` volume (`kubectl describe pod`)
2. Check AC service credentials table for GC service registration
3. Review AC rate limiting configuration

### Issue 4: Pod Startup Failures

**Symptoms:**
- Pods remain in Pending or ContainerCreating state
- Pods crash immediately after startup
- Liveness probe fails repeatedly

**Causes:**
- Missing Secret or ConfigMap
- Image pull failures (registry authentication, network)
- Insufficient node resources (CPU/memory)

**Resolution:**

```bash
# Check pod events
kubectl describe pod <gc-pod> -n dark-tower

# Common events to look for:
# - "FailedMount" → Secret/ConfigMap missing
# - "ImagePullBackOff" → Image not available
# - "Insufficient cpu/memory" → Node resources exhausted

# Verify image exists
kubectl describe pod <gc-pod> -n dark-tower | grep "Image:"
docker pull <image-url>  # Test pull manually

# Check node resources
kubectl top nodes
kubectl describe node <node-name>
```

**Fix:**
1. Create missing Secret/ConfigMap
2. Fix image pull credentials (ImagePullSecret)
3. Scale down other pods or add nodes

### Issue 5: MC Assignment Slow or Failing

**Symptoms:**
- Meeting join latency high (>500ms)
- Logs show: `MC assignment timeout` or `No healthy MCs available`
- Metrics: `gc_mc_assignment_duration_seconds` p95 >20ms

**Causes:**
- No healthy MC pods registered
- MC heartbeats stale in database
- GC → MC gRPC connectivity issues
- Database query for MC selection slow

**Resolution:**

```bash
# Check MC pods are running
kubectl get pods -n dark-tower -l app=mc-service

# Check MC registrations in database
kubectl exec -it <gc-pod> -n dark-tower -- psql $DATABASE_URL -c \
  "SELECT id, region, capacity, current_sessions, last_heartbeat FROM meeting_controllers WHERE last_heartbeat > NOW() - INTERVAL '30 seconds';"

# Test gRPC connectivity to MC
kubectl exec -it <gc-pod> -n dark-tower -- grpcurl -plaintext mc-service.dark-tower.svc.cluster.local:9090 list

# Check database query latency
kubectl logs deployment/gc-service -n dark-tower --tail=100 | grep "select_mc\|mc_assignment"
```

**Fix:**
1. If an MC instance (`mc-0` / `mc-1`) has no running pod, restore that singleton Deployment to `replicas: 1` — **MC does not scale by replicas** (extra replicas make joins fail; see `docs/runbooks/gc-incident-response.md` Scenario 3, Remediation Scenario A, for the capacity levers)
2. Verify MC heartbeat mechanism is working
3. Check NetworkPolicy allows GC → MC gRPC traffic (TCP:9090)
4. Add database index on `last_heartbeat` column if query slow

---

## Smoke Tests

Run these tests immediately after deployment to verify core functionality.

### Test 1: Health Check (Liveness)

**Purpose:** Verify process is running and responsive.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Test health endpoint
gc -i $GC/health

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

**Purpose:** Verify database connectivity and JWKS availability.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Test readiness endpoint
gc -i $GC/ready

# Expected response:
# HTTP/1.1 200 OK
# Content-Type: application/json
#
# {"status":"ready","database":"healthy","acJwks":"available"}

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- JSON body with `status: "ready"`
- `database: "healthy"`
- `acJwks: "available"`
- Response time: <500ms

### Test 3: Metrics Endpoint

**Purpose:** Verify Prometheus metrics are exposed.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Fetch metrics
gc $GC/metrics | head -50

# Expected output (Prometheus text format):
# # HELP gc_http_requests_total Total number of HTTP requests
# # TYPE gc_http_requests_total counter
# gc_http_requests_total{method="GET",endpoint="/health",status_code="200"} 42
# ...

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status
- Prometheus text format (lines starting with `#` for metadata)
- Metrics present: `gc_http_requests_total`, `gc_http_request_duration_seconds`
- Response time: <1s

### Test 4: Authenticated Endpoint

**Purpose:** Verify JWT validation and authenticated endpoints work.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Get a service token from AC. No test client is seeded: create one through AC's admin API
# first (docs/runbooks/ac-service-deployment.md, "Bootstrap admin client") and export its
# CLIENT_ID / CLIENT_SECRET. Name ONE of its scopes (ADR-0041: one recipient per
# token; a meeting-controller or media-handler client holds service.write.gc).
TOKEN=$(ac -X POST $AC/api/v1/auth/service/token \
  -u "$CLIENT_ID:$CLIENT_SECRET" \
  -H 'Content-Type: application/json' -d '{"grantType":"client_credentials","scope":"service.write.gc"}' | jq -r '.accessToken')

# Test authenticated endpoint
gc -i $GC/api/v1/me \
  -H "Authorization: Bearer $TOKEN"

# Expected response:
# HTTP/1.1 200 OK
# Content-Type: application/json
#
# {"sub":"<client id>","scopes":[...],"serviceType":"..."}

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status with valid token
- HTTP 401 with invalid/missing token
- Response time: <200ms

### Test 5: Meeting Join Endpoint

**Purpose:** Verify meeting join flow end-to-end — token validation, meeting lookup, MC assignment, and join token issuance.

**Prerequisites:** A valid meeting must exist. Use smoke test 6 (Meeting Creation) first, or use a known test meeting code.

```bash
# Port-forward to pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Step 1: Obtain a user token (reuse from test 6 or get fresh)
USER_TOKEN=$(ac -X POST $AC/api/v1/auth/user/token \
  -H "Content-Type: application/json" \
  -d '{"email":"smoke-test@example.com","password":"SmokeTest123!"}' \
  | jq -r '.accessToken')

# Step 2: Join the meeting
MEETING_CODE="REPLACE_WITH_VALID_CODE"  # From test 6 output
JOIN_RESPONSE=$(gc -w "\n%{http_code}" $GC/api/v1/meetings/${MEETING_CODE} \
  -H "Authorization: Bearer $USER_TOKEN")

HTTP_CODE=$(echo "$JOIN_RESPONSE" | tail -1)
BODY=$(echo "$JOIN_RESPONSE" | sed '$d')

echo "HTTP Status: $HTTP_CODE"
echo "Response: $BODY"

# Step 3: Verify response structure
MEETING_ID=$(echo "$BODY" | jq -r '.meetingId')
MC_ID=$(echo "$BODY" | jq -r '.mcAssignment.mcId')
MC_URL=$(echo "$BODY" | jq -r '.mcAssignment.mcUrl')
JOIN_TOKEN=$(echo "$BODY" | jq -r '.token')

echo "Meeting ID: $MEETING_ID"
echo "MC ID: $MC_ID"
echo "MC URL: $MC_URL"
echo "Join token present: $([ -n "$JOIN_TOKEN" ] && [ "$JOIN_TOKEN" != "null" ] && echo 'yes' || echo 'no')"

# Step 4: Verify MC assignment is a healthy MC
kubectl exec -it deployment/gc-service -n dark-tower -- \
  psql $DATABASE_URL -c "SELECT id, status, last_heartbeat FROM meeting_controllers WHERE id = '${MC_ID}';"

# Step 5: Verify invalid meeting code returns 404
INVALID_RESPONSE=$(gc -o /dev/null -w "%{http_code}" \
  $GC/api/v1/meetings/INVALID-CODE-999 \
  -H "Authorization: Bearer $USER_TOKEN")
echo "Invalid code HTTP status: $INVALID_RESPONSE (expect 404)"

# Step 6: Verify unauthenticated request returns 401
UNAUTH_RESPONSE=$(gc -o /dev/null -w "%{http_code}" \
  $GC/api/v1/meetings/${MEETING_CODE})
echo "Unauthenticated HTTP status: $UNAUTH_RESPONSE (expect 401)"

# Step 7: Verify join metrics incremented
gc $GC/metrics | grep -E "gc_meeting_join_total|gc_meeting_join_duration"

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 200 status for valid meeting code with valid token
- Response contains `meetingId` (non-empty UUID)
- Response contains `mcAssignment` with `mcId` and `mcUrl` (assigned MC is healthy/active)
- Response contains `token` (join token for MC WebTransport session)
- HTTP 404 for invalid meeting code
- HTTP 401 for missing/invalid token
- `gc_meeting_join_total` counter incremented
- Response time: <200ms (SLO)

### Test 6: Meeting Creation

**Purpose:** Verify meeting creation endpoint creates meetings with valid codes and secure defaults.

```bash
# Port-forward to GC pod
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Step 1: Obtain a user JWT via AC register endpoint
USER_TOKEN=$(ac -X POST $AC/api/v1/auth/register \
  -H "Content-Type: application/json" \
  -d '{"email":"smoke-test@example.com","password":"SmokeTest123!","displayName":"Smoke Test"}' \
  | jq -r '.accessToken')

# If user already exists, login instead
if [ -z "$USER_TOKEN" ] || [ "$USER_TOKEN" = "null" ]; then
  USER_TOKEN=$(ac -X POST $AC/api/v1/auth/user/token \
    -H "Content-Type: application/json" \
    -d '{"email":"smoke-test@example.com","password":"SmokeTest123!"}' \
    | jq -r '.accessToken')
fi

# Step 2: Create a meeting
RESPONSE=$(gc -w "\n%{http_code}" -X POST $GC/api/v1/meetings \
  -H "Authorization: Bearer $USER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"displayName":"Smoke Test Meeting"}')

HTTP_CODE=$(echo "$RESPONSE" | tail -1)
BODY=$(echo "$RESPONSE" | sed '$d')

echo "HTTP Status: $HTTP_CODE"
echo "Response: $BODY"

# Step 3: Verify response
MEETING_ID=$(echo "$BODY" | jq -r '.meetingId')
MEETING_CODE=$(echo "$BODY" | jq -r '.meetingCode')

echo "Meeting ID: $MEETING_ID"
echo "Meeting Code: $MEETING_CODE"

# Step 4: Verify meeting code format (12 alphanumeric characters)
if echo "$MEETING_CODE" | grep -qE '^[A-Za-z0-9]{12}$'; then
  echo "PASS: Meeting code is 12 alphanumeric characters"
else
  echo "FAIL: Meeting code format invalid: $MEETING_CODE"
fi

# Step 5: Verify response does NOT leak sensitive fields (neither snake_case nor camelCase form)
if echo "$BODY" | jq -e '.join_token_secret, .joinTokenSecret | select(. != null)' > /dev/null 2>&1; then
  echo "FAIL: Response contains joinTokenSecret/join_token_secret — sensitive data leak"
else
  echo "PASS: Response does not contain joinTokenSecret/join_token_secret"
fi

# Kill port-forward
kill %1
```

**Success criteria:**
- HTTP 201 status
- Response body contains `meetingId` (non-empty UUID)
- Response body contains `meetingCode` (12 alphanumeric characters)
- Response includes secure defaults (e.g., meeting status)
- Response does NOT contain `join_token_secret` or other sensitive fields
- Response time: <500ms

---

## Monitoring and Verification

### Key Metrics to Monitor Post-Deployment

**Service health:**

```promql
# Pod restart count (should be 0 after initial deployment)
kube_pod_container_status_restarts_total{namespace="dark-tower",pod=~"gc-service-.*"}

# Pod readiness (should be 1 for all pods)
kube_pod_status_ready{namespace="dark-tower",pod=~"gc-service-.*"}
```

**Error rate:**

```promql
# HTTP 5xx error rate (should be <1%)
sum(rate(gc_http_requests_total{status_code=~"5.."}[5m]))
/ sum(rate(gc_http_requests_total[5m])) * 100

# MC assignment failure rate (should be <1%)
sum(rate(gc_mc_assignments_total{status!="success"}[5m]))
/ sum(rate(gc_mc_assignments_total[5m])) * 100
```

**Latency:**

```promql
# p95 HTTP latency (SLO: <200ms)
histogram_quantile(0.95, sum by(le) (rate(gc_http_request_duration_seconds_bucket[5m])))

# p95 MC assignment latency (SLO: <20ms)
histogram_quantile(0.95, sum by(le) (rate(gc_mc_assignment_duration_seconds_bucket[5m])))

# p99 database query latency (SLO: <50ms)
histogram_quantile(0.99, sum by(le) (rate(gc_db_query_duration_seconds_bucket[5m])))
```

**Resource utilization:**

```promql
# CPU usage (should be <70% sustained)
rate(container_cpu_usage_seconds_total{namespace="dark-tower",pod=~"gc-service-.*"}[5m])

# Memory usage (should be <70% of limit)
container_memory_working_set_bytes{namespace="dark-tower",pod=~"gc-service-.*"}
/ container_spec_memory_limit_bytes * 100
```

### Grafana Dashboards

**Recommended dashboards:**
- **GC Overview** - Request rate, error rate, latency, MC assignments
- **GC SLOs** - Error budget, availability, latency compliance

See `infra/grafana/dashboards/gc-overview.json` and `gc-slos.json`.

### Alerting Rules

**Critical alerts (page on-call):**
- `GCDown` - No GC pods running for >1 minute
- `GCHighErrorRate` - Error rate >1% for >5 minutes
- `GCHighLatency` - p95 latency >200ms for >5 minutes
- `GCMCAssignmentSlow` - MC assignment p95 >20ms for >5 minutes
- `GCDatabaseDown` - Database error rate >50% for >1 minute

See `infra/docker/prometheus/rules/gc-alerts.yaml` for full list.

### Post-Deploy Monitoring Checklist: Meeting Creation

Use this checklist after any deployment that touches meeting creation code (handler, repository, migrations, or meeting-related configuration). For routine deployments that do not affect meeting creation, the general monitoring section above is sufficient.

**1-hour observation window** (mandatory for meeting creation changes):

Monitor continuously for the first hour after deployment. Do not declare success until 1 hour has passed without anomalies.

**30-minute check:**

```promql
# Meeting creation rate > 0 (traffic is flowing)
sum(increase(gc_meeting_creation_total[5m])) > 0

# Meeting creation error rate < 1%
sum(rate(gc_meeting_creation_total{status="error"}[5m]))
/ sum(rate(gc_meeting_creation_total[5m])) < 0.01

# Meeting creation p95 latency < 500ms
histogram_quantile(0.95,
  sum by(le) (rate(gc_meeting_creation_duration_seconds_bucket[5m]))
) < 0.500
```

- [ ] Meeting creation rate > 0 (confirms endpoint is receiving traffic)
- [ ] Meeting creation error rate < 1%
- [ ] Meeting creation p95 latency < 500ms
- [ ] No `code_collision` errors in `gc_meeting_creation_failures_total{error_type="code_collision"}`
- [ ] No unexpected capacity exhaustion in `gc_meeting_creation_failures_total{error_type="org_limit"}`
- [ ] **Zero** `gc_meeting_creation_failures_total{error_type=~"org_inactive|org_not_provisioned"}` (see note below)
- [ ] No unexpected role denials in `gc_meeting_creation_failures_total{error_type="forbidden"}`

> **`error_type="forbidden"` changed meaning.** Before the meeting-refusal-cause split it covered
> both org capacity exhaustion and role denial; it now means **role denial only**. Capacity
> exhaustion is `org_limit`. A checklist or dashboard query still selecting `forbidden` for
> capacity will report clean *during a real cap exhaustion*. If you are carrying the old
> association, re-read the four selectors above.
>
> **`org_inactive` and `org_not_provisioned` are expected to read a permanent zero** — a `0` is
> healthy (they are present-at-zero from process start); *absence* of the series is a scrape/export
> fault, not calm. They are organization-state faults with no legitimate cause in this system, so any
> non-zero value is the signal. It is most likely right after a deploy, which makes this checklist the
> highest-signal place to catch them.
> If either is non-zero, do **not** treat it as a code regression and do **not** roll back on that
> basis: check first whether GC and AC are pointed at the same database (`gc-service-secrets` and
> `ac-service-secrets` each carry an independent `DATABASE_URL`, and nothing enforces that they
> agree), and whether the database was reset or restored. Alert `GCMeetingCreationOrgStateInvalid`
> covers the same condition; triage is
> `gc-incident-response.md#scenario-8-meeting-creation-limit-exhaustion`.

**2-hour check:**

- [ ] No `GCMeetingCreationStopped` alert firing
- [ ] Meeting creation failure rate trend is stable (not increasing)
- [ ] No pod restarts since deployment completed
- [ ] Logs show no repeated error patterns related to meeting creation

**4-hour check:**

- [ ] No limit exhaustion patterns (no spike in `error_type="org_limit"`)
- [ ] `error_type=~"org_inactive|org_not_provisioned"` still zero
- [ ] Code collision count = 0 (`gc_meeting_creation_failures_total{error_type="code_collision"}`)
- [ ] Meeting creation latency trend is stable
- [ ] Database query latency for meeting operations is within baseline

**24-hour check:**

- [ ] All meeting creation alerts clear (no `GCMeetingCreationStopped`, `GCMeetingCreationFailureRate`, `GCMeetingCreationLatencyHigh`, `GCMeetingCreationOrgStateInvalid`)
- [ ] Daily meeting creation volume matches pre-deployment baseline expectations
- [ ] No anomalous patterns in error type distribution
- [ ] Remove any temporary monitoring overrides or escalation holds

**Rollback criteria** (trigger immediate rollback if any):
- Meeting creation error rate > 5% for 10 minutes
- Meeting creation p95 latency > 500ms for 5 minutes (aligned with `GCMeetingCreationLatencyHigh` alert threshold)
- Pod restart rate > 1/hour
- Any `code_collision` errors (investigate before rollback — may indicate deeper issue)

```bash
# Rollback command
kubectl rollout undo deployment/gc-service -n dark-tower

# Note: Created meetings remain as inert rows in the database.
# No data cleanup is required after rollback.
```

### Post-Deploy Monitoring Checklist: Join Flow

Use this checklist after any deployment that touches meeting join code (join handler, MC assignment, join token issuance, or join-related configuration). For routine deployments that do not affect the join path, the general monitoring section above is sufficient.

**15-minute check:**

```promql
# Join rate (should be > 0 if traffic is flowing)
sum(increase(gc_meeting_join_total[5m]))

# Join failure rate (should be < 1%)
sum(rate(gc_meeting_join_failures_total[5m]))
/ sum(rate(gc_meeting_join_total[5m]))

# Join latency p95 (SLO: < 200ms)
histogram_quantile(0.95,
  sum by(le) (rate(gc_meeting_join_duration_seconds_bucket[5m]))
)
```

- [ ] `gc_meeting_join_total` rate stable (confirms join traffic is flowing)
- [ ] `gc_meeting_join_duration_seconds` p95 within SLO (<200ms)
- [ ] `gc_meeting_join_failures_total` not spiking (failure rate <1%)
- [ ] No new `GCHighJoinFailureRate` or `GCHighJoinLatency` alerts firing

**1-hour check:**

- [ ] Join success rate trend is stable (not degrading)
- [ ] No pod restarts since deployment completed
- [ ] MC assignment latency within baseline (`gc_mc_assignment_duration_seconds` p95 <20ms)
- [ ] Logs show no repeated error patterns related to join flow

**4-hour check:**

- [ ] All join flow alerts clear
- [ ] Join latency trend is stable (no drift toward SLO boundary)
- [ ] No anomalous patterns in join failure reasons
- [ ] Database query latency for join operations within baseline

**Rollback criteria** (trigger immediate rollback if any):

- `gc_meeting_join_failures_total` rate >5% for 10 minutes
- `gc_meeting_join_duration_seconds` p95 >500ms for 5 minutes (2.5x SLO)
- `GCHighJoinFailureRate` or `GCHighJoinLatency` alert fires and does not resolve within 5 minutes

```bash
# Rollback command
kubectl rollout undo deployment/gc-service -n dark-tower

# Note: In-flight join requests will fail; clients will retry.
# No data cleanup is required after rollback.
```

### Logs Analysis

**Useful log queries:**

```bash
# Errors in last hour
kubectl logs -n dark-tower -l app=gc-service --tail=-1 --since=1h | grep -i "error"

# Failed meeting joins
kubectl logs -n dark-tower -l app=gc-service --tail=-1 --since=1h | grep "join.*failed"

# Database connection issues
kubectl logs -n dark-tower -l app=gc-service --tail=-1 --since=1h | grep -i "database.*error"

# MC assignment failures
kubectl logs -n dark-tower -l app=gc-service --tail=-1 --since=1h | grep -i "mc_assignment.*error"
```

---

## OTel Collector Upgrade Discipline

The dev OTel collector (`infra/services/otel-collector/`) is the in-cluster sink
for AC/GC/MC/MH OTLP-gRPC traces and the GC `/api/v1/telemetry` OTLP-HTTP proxy
path (R-2). This section is the upgrade discipline for it and the triage home for
the `OTelExportFailureRate` alert.

> **"A collector change" means one of TWO things, and since ADR-0038 they differ
> ONLY for acceptance testing.** An IMAGE change (a tag bump, alone or with its
> ConfigMap) and a CONFIG-ONLY change (just `collector.yaml` — e.g. a metric-name
> allowlist addition) BOTH roll the collector pod on apply: the config is a
> content-addressed `configMapGenerator`, so a config edit renames the ConfigMap,
> which changes the pod template. They are one hazard class for rollout and for
> the change window (§Mitigation). What still differs: pre-upgrade checklist steps
> 2 and 5 (component presence, running `imageID`) apply to image changes only.
> When you add a statement below about changing or reverting the collector, say
> which kind it is scoped to if it is scoped at all.

### Blast radius (read this first): THREE of four services, live now

**The hazard is ACTIVE on this branch. Do not discount it.** An earlier revision of
this section said no service called `init_otel` yet and that a collector
outage had "no service impact" — that was true before R-55 and is false now. It is
recorded here rather than silently deleted because a runbook that *understates* a
hazard is the failure mode this section exists to prevent.

**Which services actually probe the collector, and which does not:**

| Service | Probes the collector at init? | Why |
|---|---|---|
| AC | **Yes** | `OTEL_ENABLED: "true"` in the Kind overlay + egress rule on 4317 |
| GC | **Yes** | same |
| MC | **Yes** | same |
| MH | **No** | no `OTEL_ENABLED`, no `OTLP_ENDPOINT`, **and no 4317 egress rule** |

MH's `main.rs` *does* call `init_otel`, but `Config::from_env` defaults
`otel_enabled` to false and nothing in `infra/services/mh-service/` or the Kind
overlay turns it on, so it never opens a connection to the collector.

**Say "three of four", never "all four".** Two practical consequences:

- A verification run that brings the stack up against a new collector exercises
  **AC, GC and MC**. MH's leg passes because it never runs — reporting it as
  four-of-four coverage is a vacuous green.
- **MH carries a trap for whoever enables it.** Setting `OTEL_ENABLED=true` for MH
  without first adding the collector egress rule to
  `infra/services/mh-service/network-policy.yaml` will CrashLoop MH on the
  **NetworkPolicy**, not on the collector — and the symptom (fail-hard at init,
  collector unreachable) looks identical to a collector problem. Add the egress
  rule first.

### Causal chain

R-54 OTel init is **fail-hard at init**: if `init_otel` cannot reach the collector
at startup, the service exits non-zero. So a botched collector image/config
upgrade makes AC, GC and MC fail init *simultaneously* → `CrashLoopBackoff` across
three of the four services. A bad collector change is a multi-service outage
trigger, not a localized observability issue.

**What `init_otel` actually probes, because it changes which failures matter.**
The probe is a `tonic::transport::Endpoint::connect` with a short connect timeout
(`crates/common/src/observability/otel.rs`) — a **connection** probe, not a data
export. So:

- A collector that is **gone** (OOMKilled, CrashLooping, evicted, not yet Ready)
  fails the probe → services fail init.
- A collector that is **up but refusing or dropping data** (the `memory_limiter`
  shedding under pressure, a filter discarding datapoints) still accepts the
  connection → services start normally and lose telemetry instead.

That asymmetry is deliberate and is why `memory_limiter` is first on both
pipelines: it converts what would be an OOMKill — and therefore a three-service
init outage — into bounded telemetry loss. **Do not remove it** to "let the
collector use all its memory."

### Mitigation: upgrade in a separate change window

- Change the collector — **image, config, or both** — in a **separate change
  window** from any service deploy. Never bundle it with an AC/GC/MC/MH rollout.
- Verify the collector is `Ready` **independently** (its readiness gate / the
  cluster-health env-test) *before* and *without* rolling any service.

**Why config-only changes are no longer exempt** (operations ruling, ADR-0038 step 3 —
do not re-litigate without re-reading all three):

- (a) The old exemption rested on "a rejected config stalls the rollout with the old
  pod still Ready". That is still true (default RollingUpdate, `replicas: 1` ⇒
  `maxSurge 1 / maxUnavailable 0`; the old pod keeps mounting its own old-hash
  ConfigMap) — but it is equally true of a bad IMAGE, so it never distinguished the
  two and the image rule never rested on it.
- (b) The real R-54 hazard is a collector that **passes readiness and dies after the
  old pod is gone**: `health_check` on `:13133` reports up once components start, so
  it cannot catch an OOM or a processor failing on live data. Config reaches that
  failure as easily as an image does (`memory_limiter` limits and
  `delta_to_cumulative` `max_streams` are config keys). Any AC/GC/MC pod starting in
  that window fails init; bundled with a service rollout it reads as a three-service
  CrashLoop with the collector cause hidden.
- (c) A restart is not free even when it succeeds: it resets `delta_to_cumulative`
  state — a counter reset and a gap on every `dt_client_*` series.

**The dev-cluster form of the window.** `deploy` (`dev-cluster deploy` /
`infra/kind/scripts/deploy.sh`) applies ONE environment root, so in a devloop a
collector change and a service change can land in the same apply — acceptable,
because the Kind cluster is disposable. What it does guarantee: `deploy_otel_collector`
pre-applies the collector and waits (`rollout status`, 180s) **before** the root, and a
failed/timed-out collector rollout STOPS deploy before any service rolls
(`DEPLOY_FAILED REASON=collector-rollout-failed`). Residual: that gate catches a
rejected or never-Ready config, **not** one that goes Ready and dies later — which is
exactly why the window rule binds in any environment carrying live traffic.

### Pre-upgrade checklist

Run these **before** committing a new tag. Steps 1-3 are executable; do not
substitute release notes for any of them — the previously pinned 0.103.1 is the
standing proof that a component's presence is not derivable from its version
number.

1. **Acceptance suite against the candidate image, reading the committed config.**

   ```bash
   scripts/otel-collector/acceptance.sh <candidate-image>
   ```

   It extracts `config.yaml` from the committed
   `infra/services/otel-collector/collector.yaml` (so it cannot drift from what
   ships) and runs the two-writer, single-writer-idle, clock-skew,
   concurrent-writer (same-stream exports racing into `delta_to_cumulative`), staleness and
   filtering cases. On a readiness failure it prints the `components` hint.

2. **Component presence, from the image itself** — if step 1 fails at startup:

   ```bash
   kubectl run comp --rm -i --restart=Never \
     --image=<candidate-image> -- components
   ```

   `delta_to_cumulative`, `batch`, `filter`, `transform`, `memory_limiter`, `health_check`,
   the `otlp` receiver and the `prometheus` exporter must all be listed.

3. **Readiness surface still answers.** The probes and the cluster-setup gate both
   hit the `health_check` extension at `/` on `:13133`. If a future image drops or
   renames that extension, the liveness probe, the readiness probe,
   `deploy_otel_collector()`'s `rollout status` in `infra/kind/scripts/deploy.sh`, and
   `crates/env-tests/tests/00_cluster_health.rs` all break **together** and the
   symptom is a collector that never goes Ready.

4. **Confirm no service deploy is scheduled in the same window.**

5. **After rollout, verify the running image is the one that was tested.** The
   deployment pins by *tag*, not `tag@sha256` (see §Rollback for why), so the tag
   alone does not prove which bytes are running:

   ```bash
   kubectl get pod -n dark-tower -l app=otel-collector \
     -o jsonpath='{.items[*].status.containerStatuses[*].imageID}'
   ```

   Compare against the verified digest recorded in the comment on the `image:`
   line in `infra/services/otel-collector/deployment.yaml`.

### Config-only changes (ConfigMap edit, no image change)

Steps 1-5 above assume an image change. A change to
`infra/services/otel-collector/collector.yaml` alone (a new allowlisted metric
name, a label rule, a processor setting) follows this path — and §Mitigation's
change window applies to it all the same.

**Rolling is automatic.** The config is a content-addressed `configMapGenerator`:
an edit renames the ConfigMap, which changes the pod template, so ANY apply of the
environment root rolls the collector — `dev-cluster deploy` (devloop container) or
`./infra/kind/scripts/deploy.sh` (host). There is no manual restart step. A
`kubectl edit` of the live ConfigMap is out-of-band: it does not roll the pod, and
the next `deploy` reverts it.

1. **Run the acceptance suite against the committed config.** It extracts the
   committed ConfigMap, so it validates what actually ships:

   ```bash
   scripts/otel-collector/acceptance.sh
   ```

2. **Deploy**, and let `deploy`'s collector gate wait for the rollout.

3. **Verify the name binding.** The ConfigMap name the pod mounts must be the one the
   tree renders — a new-name pod can only have mounted the new content:

   ```bash
   # the name the tree renders
   kubectl kustomize infra/kubernetes/overlays/kind \
     | awk '/^kind: ConfigMap/{c=1} c && /^  name: otel-collector-config-/{print $2; exit}'
   # the name the Deployment's pod template references
   kubectl get deploy/otel-collector -n dark-tower \
     -o jsonpath='{.spec.template.spec.volumes[*].configMap.name}'
   # the name the RUNNING pod mounts
   kubectl get pod -l app=otel-collector -n dark-tower \
     -o jsonpath='{.items[*].spec.volumes[*].configMap.name}'
   # then, once the new generation is observed, the rollout itself
   kubectl rollout status deployment/otel-collector -n dark-tower --timeout=180s
   ```

   All three names must be identical. Because the name carries the content hash, the
   two residuals of the retired uid/startTime/managedFields procedure collapse: there
   is no in-place resync of a subPath-less mount to be fail-open about (a changed
   config is a different ConfigMap, never an updated one), and no kubelet-cache-lag
   window (a new pod mounts a new name, so it cannot mount a pre-apply version of it).

   **A residual no config-inspection check closes.** A config that is valid YAML but
   semantically wrong passes every leg above: the collector starts cleanly, goes Ready,
   mounts the right name, and serves the wrong filter list. The only control that
   closes it is BEHAVIOURAL: observe a new name actually traverse the deployed pipeline
   to Prometheus. `scripts/otel-collector/acceptance.sh` runs that traversal against a
   scratch collector, which is the safe default.

   **Do NOT run that behavioural check casually against the deployed
   collector.** An injected datapoint lands in the cluster's real Prometheus,
   survives `metric_expiration` plus retention, and is indistinguishable from
   browser traffic. Worse, a name inside any loaded alert rule's selector can
   distort that alert — and the dangerous direction is the SILENT one. For a
   ratio alert such as `MCMediaMissingKeyMaterial`, injecting into the
   DENOMINATOR dilutes the ratio and can hold a genuinely firing alert below its
   threshold. (Injecting only into the numerator does not page anyone: with no
   denominator series the `sum(rate(...))` is an empty vector, the division is
   empty, and the rule's non-zero-denominator guard already contains that case.)
   A "synthetic" `org_id` does not contain either effect: the rule's `sum()`s
   are unqualified, so there is no `org_id` selector for the marking to fall
   outside — it helps whoever reads the series later and protects nothing. The
   probe name must appear in NO loaded rule's selector ON EITHER SIDE of any ratio
   (re-checked against `infra/docker/prometheus/rules/` each time, never assumed).

**Rollback:** see §Rollback — the atomic-unit rule binds config changes too.

### Triage: which failure mode am I looking at?

The key triage step is distinguishing the two modes:

- **Runtime degradation** — the `OTelExportFailureRate` warning alert fires.
  Spans/metrics are dropping, but the **data plane is UP** and users are
  unaffected. This is fail-soft: the export pipeline is degraded, the services
  are healthy.
- **Init-time collector failure** — pod `Unready` / `CrashLoopBackoff` across
  AC/GC/MC (not MH — see §Blast radius). The **services are DOWN**. This is the
  fail-hard path: the collector is unreachable at service init.

  > **`OTelExportFailureRate` is still dormant, and the reason is NOT the one this
  > runbook used to give.** It previously said "dormant until R-55". R-55 has
  > landed; the alert is dormant because `dt_otel_export_failures_total` **has no
  > emitter anywhere in `crates/`** — nothing increments it. So it cannot fire, and
  > its silence says nothing about export health. Do not chase a non-firing alert,
  > and do not read its silence as a healthy export path. Same note is carried at
  > the rule itself in `infra/docker/prometheus/rules/otel-alerts.yaml`.

- **Client metrics stopped arriving, but the services are fine.** The collector is
  up and the data plane is healthy, but `dt_client_*` series are absent. This mode
  did not exist before R-27 and is the most likely one you will actually meet — see
  §When the client series go quiet below, because **absence is the designed
  behaviour of five different controls** and is indistinguishable from "no browser
  is running" unless you check.

### Rollback

> **THE IMAGE TAG AND THE ConfigMap ARE ONE ATOMIC UNIT. REVERTING THE TAG ALONE
> IS A CRASHLOOP.**
>
> `infra/services/otel-collector/collector.yaml` references the
> `delta_to_cumulative` processor, which **does not exist in 0.103.1**. Reverting
> the image without reverting the ConfigMap gives the collector a config naming a
> component it does not have: it fails at startup, every time, immediately. And a
> collector that is genuinely down takes AC, GC and MC with it on their next
> restart — so the "safe" half of a rollback is the half that causes the outage.

**Procedure (primary): git revert + deploy.** The tree is the source of truth.
Revert `deployment.yaml` (tag) and `collector.yaml` **in the same change**, then run
`deploy` (`dev-cluster deploy` / `./infra/kind/scripts/deploy.sh`). An image or a
config revert alike changes the pod template (content-tagged image, content-addressed
ConfigMap), so the rollout happens on its own and that is the whole rollback. Verify
with the `imageID` check in the pre-upgrade checklist (image changes) and the
name-binding check in §Config-only changes that the pod runs what you think it does.

**`kubectl rollout undo deployment/otel-collector` is EMERGENCY-ONLY.** The next
`deploy` overwrites it (the tree wins). It works only while the previous hash-suffixed
ConfigMap still exists (ConfigMap generations are never pruned by `deploy`), and it
reaches back **one generation only**: `deploy`'s image prune keeps exactly the current
image and the one the workload's rollout history names as previous (the newest
non-current ReplicaSet / ControllerRevision — what `undo` reaches, even after an unchanged
redeploy) of each first-party image, and a Kind node only holds what was loaded into it.
(The collector image itself is third-party and never pruned.)

**Rollout mechanics are on your side — do not "fix" them.** The Deployment has
`replicas: 1` and **no `strategy:` block**, so the defaults apply (`maxUnavailable`
25% → 0, `maxSurge` 25% → 1): a new pod must pass readiness on `:13133` before the
old one is terminated. A bad image therefore **stalls** the rollout with the old
collector still serving, and `kubectl rollout status` hangs rather than the fleet
falling over. Do not add `strategy: Recreate` or `maxUnavailable: 1`. The windows
that *are* genuinely exposed are a fresh cluster bring-up (`provision` + `deploy`) and a
node/pod reschedule, because in both cases there is no old pod to keep serving.

#### The rollback has a one-way floor, and a browser is what sets it

**Once a delta-emitting SDK bundle has been served to any browser, the collector
can never be reverted below the tag that introduced `delta_to_cumulative`.**

The SDK exports **delta** temporality so that summing across browsers happens in
the collector and no per-browser identity label is needed. A delta-emitting browser
against a collector without `delta_to_cumulative` is the failure this whole design
exists to fix: same-identity deltas are not summed, the counter oscillates between
writers' raw per-interval values, `rate()` reads ≈ 0, and delta histogram points are
dropped outright. It is silent — the series still exists and still has plausible
values.

**Nothing in the cluster will tell you a browser is what makes the revert unsafe.**
A browser runs whatever bundle its tab loaded; you cannot roll the client fleet
forward atomically and you cannot roll it back at all. There is no per-browser `up`
signal and there structurally cannot be one (a per-session `service.instance.id` is
barred as a participant dimension, ADR-0036 §11), so you cannot even enumerate which
bundles are live.

**The floor rests on tag immutability, and that is an assumption, not a guarantee.**
`deployment.yaml` pins by tag rather than `tag@sha256`, because `deploy.sh`'s preload
path (`kustomize | grep image:` → `podman save` → `kind load image-archive`) is
unproven with a digest reference, and a broken preload breaks whole-cluster
bring-up — a worse failure than the one immutability would prevent. The mitigation
is the `imageID`-against-digest check in the pre-upgrade checklist. If an upstream
tag is ever re-pushed, that check is what catches it.

#### During a temporality transition the fleet is mixed, and the metric is wrong

Recorded, not fixed — there is no clean remedy that does not reach for the barred
per-instance identity label.

While a temporality change is rolling out, some tabs still emit the old bundle's
**cumulative** datapoints while new tabs emit **delta**. Because every browser at a
given `{client_version, org_id, key_custody}` deliberately shares one stream
identity, both would write to the *same* stream: `delta_to_cumulative` accumulates
the delta writers and passes the cumulative writers through untouched, and the
exporter then interleaves two unrelated cumulative series under one identity —
spurious resets and wrong totals that **look live**.

The collector's `filter/client_metric_temporality` closes this by **dropping**
non-delta sums and histograms, so the stale-bundle case reads as *missing* data
rather than as plausible *wrong* data. That is the right trade, and it is the
reason the next section exists: a dropped fleet and a quiet fleet look the same
from the dashboard.

In dev the window is bounded by the env-test reloading its browsers. It is written
down because it is a standing property of *no per-instance label + an uncontrolled
client + a temporality change*, and it does not go away when this design meets a
real fleet.

### When the client series go quiet

**Absence is the designed behaviour of five separate controls on the metrics path,
and on a deployed cluster all five are indistinguishable from "no browser is
running".** Because the presence of a client series is the **only** liveness signal
the browser fleet has (no per-browser `up`, §11), you cannot infer anything from
quiet without checking. The drops are:

| Control | Drops |
|---|---|
| `filter/client_metric_names` | any metric outside the media-metric allowlist |
| `filter/client_metric_temporality` | non-delta sums/histograms (a stale browser bundle) |
| `transform/client_metric_labels` (`keep_keys`) | any label key outside the curated set |
| `delta_to_cumulative` (`max_streams`) | streams beyond the cap |
| `memory_limiter` | everything, while shedding under memory pressure |

**Triage ladder, cheapest first:**

1. `up{job="otel-collector"}` — is the client-series endpoint being scraped at all?
   If `0`, nothing below matters; the collector or the scrape is the problem.
2. `up{job="otel-collector-telemetry"}` — is the collector's *own* telemetry being
   scraped? This is a **separate job on purpose**, so that `up{job="otel-collector"}`
   keeps meaning "the client-series endpoint".
3. The `otelcol_*` drop counters on that second job. This is the **only** channel
   through which the five drops above are observable; without it a dropped fleet and
   a quiet Sunday are the same picture. Read the family names off the running pod on
   the committed tag — they have moved between collector versions, and some of them
   are healthy-non-zero (the name allowlist discards non-media metrics on **every**
   batch, by design), so a naive "points dropped > 0" reading is always true.
4. If the quiet series is a **recently allowlisted** name, check the name binding
   (§Config-only changes, step 3): the ConfigMap the running collector pod mounts must
   be the one the tree renders. An un-deployed change passes 1-3 cleanly.
5. Only if 1-4 are clean does quiet mean "no browser is emitting".

#### Reading client series after a collector outage: timestamps are ARRIVAL time

`transform/client_metric_clock` restamps every delta datapoint's `time` and
`start_time` to the collector's own clock on arrival. This is load-bearing — without
it, browsers with skewed clocks sharing one stream identity make
`delta_to_cumulative` decide "out of order" across machines, and a single browser
stamped far in the future silently stops an honest fleet's accumulation. But it
means **stored timestamps are collector-arrival time, not browser-event time**, and
that changes how you read an incident:

1. **Onset is misattributed.** Browsers buffer while the collector is unreachable and
   flush on recovery; every buffered point is stamped at *arrival*. So "when did the
   drops start", read from `dt_client_media_frames_dropped_total`, returns the
   **recovery moment**, not the true onset — and correlating client drops against
   MC-side events will be off by the full outage duration. This is the trap in
   `mc-incident-response.md` Scenario 16, whose entire triage is that correlation.
2. **Ratio-shaped alerts survive this; absolute-rate ones do not.**
   `MCMediaMissingKeyMaterial` is a ratio, and the browser buffered numerator and
   denominator in the same batch, so both compress equally and the ratio is
   preserved. That is a property worth keeping deliberately: an absolute-rate
   threshold on a `dt_client_*` series would fire on the recovery artefact alone. The
   convention is recorded in `docs/observability/alert-conventions.md`.
3. **The artefact is distinguishable, via `up`.** If you see a client-series spike,
   check whether `up{job="otel-collector"} == 0` anywhere in the preceding window. If
   it was, the spike is a flush artefact and the true onset is somewhere inside the
   gap. (This is a second reason the exporter is *pull*, not remote-write: collector
   loss becomes `up == 0` on a job, which turns out to be load-bearing for reading
   the data correctly and not merely for liveness.)
4. **A long outage loses the oldest data outright.** The browser's OTLP exporter queue
   is bounded, so a sufficiently long outage yields a *partial* re-dated burst: the
   visible spike understates what was lost, and the gap is not recoverable.

### Break-glass / escape hatch

If a collector problem is blocking a service deploy that cannot wait for a
separate window, disable per-service OTel init so the service can boot without the
collector:

- **AC (R-55 landed, task #25):** OTel init is gated by the explicit `OTEL_ENABLED` flag.
  Break-glass = set `OTEL_ENABLED=false` in AC's ConfigMap (or drop the Kind overlay's
  `OTEL_ENABLED=true` patch) and restart AC; it boots with the OTel layer off and no collector
  dependency. Blanking `OTLP_ENDPOINT` is no longer the lever — presence-gating was replaced by
  the boolean.
- **GC (R-55 landed, task #26):** OTel init is gated by the explicit `OTEL_ENABLED` flag.
  Break-glass = set `OTEL_ENABLED=false` in GC's ConfigMap (or drop the Kind overlay's
  `OTEL_ENABLED=true` patch) and restart GC; it boots with the OTel layer off and no collector
  dependency. GC is a 2-replica `Deployment` (`maxUnavailable: 0`, PDB `minAvailable: 1`) —
  unlike AC's StatefulSet, a bad `OTEL_ENABLED=true` rollout does **not** cause an outage: new
  pods CrashLoop before ever binding their HTTP/gRPC ports, so they never pass readiness and the
  rollout stalls with the old ReplicaSet still serving all traffic. It also does **not**
  self-heal — `kubectl rollout status` hangs indefinitely until an operator intervenes
  (`kubectl rollout undo`, or flip the break-glass lever above).
- **MC (landed):** OTel init is gated by the explicit `OTEL_ENABLED` flag, same as AC and GC.
  Break-glass = set `OTEL_ENABLED=false` in MC's ConfigMap (or drop the Kind overlay's
  `infra/kubernetes/overlays/kind/services/mc-service/configmap-otel-patch.yaml`, which is what
  flips it to `"true"` for dev) and restart MC; it boots with the OTel layer off and no collector
  dependency.
- **MH: no lever is needed, because MH has no collector dependency to break.** It has no
  `OTEL_ENABLED` and no `OTLP_ENDPOINT` in `infra/services/mh-service/` or the Kind overlay, so
  `otel_enabled` defaults false and `init_otel` is never called. **Do not "enable OTel on MH" as a
  break-glass step or as a convenience** — it has no 4317 egress rule either, so turning it on
  CrashLoops MH on the NetworkPolicy while presenting the same symptom as a collector outage. Add
  the egress rule to `infra/services/mh-service/network-policy.yaml` first.

### Escalation / ownership

The collector is owned by **infrastructure**. A fleet-wide `CrashLoop` caused by a
collector change is a **deployment-discipline incident** (a bundled/botched
upgrade), not a service bug — route it accordingly and restore the collector
before investigating individual services.

---

## Emergency Contacts

**On-Call Rotation:** See PagerDuty schedule

**Escalation:**
1. **L1:** On-call SRE (PagerDuty)
2. **L2:** GC service owner / Backend team lead
3. **L3:** Infrastructure architect

**Related Teams:**
- **Database Team:** For PostgreSQL issues (CloudNativePG, migrations)
- **AC Team:** For authentication/token issues
- **MC Team:** For MC assignment and connectivity issues
- **Infrastructure Team:** For Kubernetes, network, resource issues

---

## References

- **ADR-0010:** Global Controller Architecture
- **ADR-0011:** Observability Framework
- **ADR-0012:** Infrastructure Architecture
- **Source Code:** `crates/gc-service/`
- **Kubernetes Manifests (base):** `infra/services/gc-service/`
- **Kubernetes Manifests (Kind overlay):** `infra/kubernetes/overlays/kind/services/gc-service/`
- **Database Migrations:** `migrations/`

---

**Last Reviewed:** 2026-03-31
**Next Review:** 2026-04-30
