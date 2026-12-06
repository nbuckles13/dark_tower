# AC Service Incident Response Runbook

**Service**: Authentication Controller (ac-service)
**Owner**: Security Team
**On-Call Rotation**: PagerDuty - Dark Tower Auth Team
**History**: `git log --follow -- docs/runbooks/ac-service-incident-response.md`

---

> **Commands**: `ac …` and `$AC` throughout this runbook are the helper defined under [Quick Health Check](#quick-health-check) — AC serves TLS only, on port 8082, and the helper verifies it. Define it once per shell before running any example.

## Table of Contents

1. [Severity Classification](#severity-classification)
2. [Escalation Paths](#escalation-paths)
3. [Common Failure Scenarios](#common-failure-scenarios)
4. [Diagnostic Commands](#diagnostic-commands)
5. [Recovery Procedures](#recovery-procedures)
6. [Postmortem Template](#postmortem-template)

---

## Severity Classification

Use this table to classify incidents and determine response times:

| Severity | Description | Response Time | Examples | Escalation |
|----------|-------------|---------------|----------|------------|
| **P1 (Critical)** | Service down, complete auth failure | **15 minutes** | All token issuance failing (>95% error rate), Database unreachable, All pods crash-looping, JWKS endpoint returning 500s | Immediate page, escalate to Engineering Lead after 30 min |
| **P2 (High)** | Degraded performance, partial failures | **1 hour** | High latency (p99 > 1s), 10-50% error rate, Single pod failing, Rate limiting blocking legitimate traffic | Page if persists > 15 min, escalate to Service Owner after 2 hours |
| **P3 (Medium)** | Non-critical issue, workaround available | **4 hours** | Single client affected, JWKS cache issues, Metrics unavailable, Non-critical alerts firing | Slack notification, escalate if not resolved in 8 hours |
| **P4 (Low)** | Minor issue, no immediate impact | **24 hours** | Log noise, Cosmetic dashboard issues, Deprecated endpoint warnings | Normal ticket, review in next on-call handoff |

### Severity Upgrade Triggers

Automatically upgrade severity if:
- P2 persists for > 2 hours → Upgrade to P1
- P3 affects multiple clients → Upgrade to P2
- Any security breach suspected → Upgrade to P1 + notify Security Team immediately

---

## Escalation Paths

### Initial Response

**On-Call Engineer** (First Responder):
1. Acknowledge alert within 5 minutes
2. Assess severity using table above
3. Post incident notice in `#incidents` Slack channel
4. Begin investigation using diagnostic commands
5. Engage additional specialists as needed

### Escalation Chain

```
On-Call Engineer (0-15 min)
    ↓ (if not resolved in 30 min for P1, 2h for P2)
Service Owner / Tech Lead
    ↓ (if architectural decision needed)
Engineering Manager
    ↓ (if multi-service impact)
Infrastructure Team / SRE Lead
```

### Specialist Contacts

| Team | When to Engage | Contact |
|------|----------------|---------|
| **Database Team** | Database connectivity issues, migration failures, query performance | #database-oncall, PagerDuty: DB-Team |
| **Infrastructure/SRE** | Kubernetes issues, network problems, resource constraints | #infra-oncall, PagerDuty: SRE |
| **Security Team** | Suspected breach, key compromise, audit log failures | #security-incidents (CRITICAL ONLY) |
| **Global Controller Team** | Cross-service auth issues, federation problems | #gc-oncall |
| **Product/Business** | Customer impact assessment, external communications | Engineering Manager escalates |

### External Dependencies

- **PostgreSQL**: Managed by Database Team (see Database Team escalation)
- **Redis** (future): Managed by Infrastructure Team
- **Kubernetes**: Managed by Infrastructure Team
- **Prometheus/Grafana**: Managed by Observability Team (#observability)

---

## Common Failure Scenarios

### Scenario 1: Database Connection Failures

**Symptoms**:
- 503 Service Unavailable on `/ready` endpoint
- Error logs: `connection refused`, `too many connections`, `authentication failed`
- Metrics: `ac_db_queries_total{status="error"}` spiking
- All token issuance requests failing

**Diagnosis**:

```bash
# 1. Check readiness endpoint
ac $AC/ready
# Expected: {"status":"not_ready","database":"unhealthy","error":"..."}

# 2. Check pod status
kubectl get pods -n dark-tower -l app=ac-service

# 3. Check recent logs for DB errors
kubectl logs -n dark-tower -l app=ac-service --tail=100 | grep -i "database\|connection\|sqlx"

# 4. Check database connectivity from pod
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT 1"'

# 5. Check connection pool metrics
ac $AC/metrics | grep -E "sqlx_|ac_db_"

# 6. Check database service status
kubectl get svc -n dark-tower postgresql
kubectl get endpoints -n dark-tower postgresql
```

**Common Root Causes**:

1. **Database Pod Down**: PostgreSQL pod crashed or evicted
   - Check: `kubectl get pods -n dark-tower -l app=postgresql`
   - Fix: Investigate database pod logs, check resource limits

2. **Connection Pool Exhausted**: Too many concurrent connections
   - Check: `ac_db_queries_total` - look for slow queries holding connections
   - Fix: Identify slow queries, increase pool size (if safe), or scale pods

3. **Network Partition**: Network policy blocking traffic
   - Check: `kubectl get networkpolicies -n dark-tower`
   - Fix: Verify network policies allow ac-service → postgresql traffic

4. **Database Credentials Rotated**: Secret updated but pods not restarted
   - Check: Compare secret with running pod env vars
   - Fix: Restart deployment to pick up new secrets

5. **Database Disk Full**: PostgreSQL out of disk space
   - Check: Database team escalation required
   - Fix: Database team handles disk expansion

**Remediation**:

```bash
# Option 1: Restart pods to clear stuck connections (quick fix)
kubectl rollout restart deployment/ac-service -n dark-tower

# Option 2: Scale down and up to force new connections
kubectl scale deployment/ac-service -n dark-tower --replicas=0
sleep 5
kubectl scale deployment/ac-service -n dark-tower --replicas=3

# Option 3: Emergency: Bypass readiness probe to restore partial service
# (ONLY if DB is actually healthy and it's a false positive)
kubectl patch deployment/ac-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"ac-service","readinessProbe":null}]}}}}'
# WARNING: This will route traffic to unhealthy pods. Revert ASAP.

# After remediation, verify recovery
kubectl get pods -n dark-tower -l app=ac-service
ac $AC/ready
ac $AC/metrics | grep ac_token_issuance_total
```

**Escalation**: If database is unresponsive for >5 minutes, page Database Team immediately.

---

### Scenario 2: Key Rotation Stuck

**Symptoms**:
- Alert: `AC-003: Key rotation failed`
- Old keys not expiring (check `signing_keys` table)
- JWKS endpoint returning outdated keys
- Metrics: `ac_key_rotation_total{status="error"}` incrementing
- Logs: Key rotation errors, encryption failures

**Diagnosis**:

```bash
# 1. Check current signing keys in database
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT key_id, is_active, created_at, activated_at, expires_at FROM signing_keys ORDER BY created_at DESC LIMIT 5;"'

# 2. Check JWKS endpoint
ac $AC/.well-known/jwks.json | jq '.keys[] | {kid, use, alg}'

# 3. Check key rotation metrics
ac $AC/metrics | grep ac_key_rotation

# 4. Check key rotation logs
kubectl logs -n dark-tower -l app=ac-service --tail=500 | grep -i "key_rotation\|signing_key"

# 5. Check last successful rotation timestamp
ac $AC/metrics | grep ac_key_rotation_last_success_timestamp
```

**Common Root Causes**:

1. **Master Key Unavailable**: Encryption key secret missing or corrupted
   - Check: `kubectl get secret -n dark-tower ac-master-key`
   - Fix: Restore secret from backup, restart pods

2. **Database Constraint Violation**: Race condition during rotation
   - Check: Database logs for constraint errors
   - Fix: Clean up partial rotation state, retry

3. **Clock Skew**: System clocks out of sync causing expiration logic errors
   - Check: `date` on pod vs actual time
   - Fix: Verify NTP configuration, restart affected pods

4. **Insufficient Permissions**: Database user lacks INSERT/UPDATE permissions
   - Check: Database grants for ac-service user
   - Fix: Database team grants permissions

**Remediation**:

```bash
# Option 1: Trigger manual key rotation (requires admin token)
# First, get an admin token
export ADMIN_TOKEN=$(ac -X POST $AC/api/v1/auth/service/token \
  -H "Content-Type: application/json" \
  -d '{"clientId":"admin-client","clientSecret":"<admin-secret>","grantType":"client_credentials","scope":"admin:keys"}' \
  | jq -r '.accessToken')

# Trigger rotation
ac -X POST $AC/internal/rotate-keys \
  -H "Authorization: Bearer $ADMIN_TOKEN"

# Option 2: Force activate a specific key (emergency only)
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "UPDATE signing_keys SET is_active = true, activated_at = NOW() WHERE key_id = '\''<key_id>'\'';"'

# Option 3: Clean up stuck rotation and retry
# WARNING: Only do this if you understand the state
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "DELETE FROM signing_keys WHERE is_active = false AND created_at > NOW() - interval '\''1 hour'\'';"'
# Then trigger rotation again

# Verify recovery
ac $AC/.well-known/jwks.json | jq '.keys | length'
ac $AC/metrics | grep ac_active_signing_keys
```

**Escalation**: If master key is lost, escalate to Security Team immediately. Key recovery requires secure backup access.

---

### Scenario 3: High Latency / Slow Responses

**Symptoms**:
- Alert: `AC-001: Token issuance latency SLO breach`
- p99 latency > 350ms (target), possibly > 1s
- Timeouts (30s timeout per ADR-0012)
- Metrics: `ac_token_issuance_duration_seconds` histogram skewed right

**Diagnosis**:

```bash
# 1. Check current latency metrics
ac $AC/metrics | grep ac_token_issuance_duration_seconds

# 2. Check database query performance
ac $AC/metrics | grep ac_db_query_duration_seconds

# 3. Check bcrypt performance (should be ~250ms)
ac $AC/metrics | grep ac_bcrypt_duration_seconds

# 4. Check pod resource utilization
kubectl top pods -n dark-tower -l app=ac-service

# 5. Check for slow queries in logs
kubectl logs -n dark-tower -l app=ac-service --tail=1000 | grep -E "duration_ms|slow"

# 6. Check database performance (escalate to DB team if needed)
# Database team has tools for pg_stat_statements analysis
```

**Common Root Causes**:

1. **Database Query Slow**: Unoptimized queries, missing indexes
   - Check: `ac_db_query_duration_seconds{operation="select"}` p99
   - Fix: Database team investigates slow queries, adds indexes

2. **Bcrypt Cost Too High**: Cost factor too high for pod CPU
   - Check: `ac_bcrypt_duration_seconds` - should be 150-250ms
   - Fix: Currently cost=12 (hardcoded). If consistently >300ms, consider reducing to cost=11 (security team approval required)

3. **Resource Contention**: Insufficient CPU/memory
   - Check: `kubectl top pods` - CPU/memory at limits
   - Fix: Increase resource requests/limits, scale horizontally

4. **High Request Volume**: Unexpected traffic spike
   - Check: `ac_token_issuance_total` rate
   - Fix: Scale horizontally, verify not a DDoS attack

5. **Network Latency**: Pod-to-database network slow
   - Check: Ping database from pod, check network metrics
   - Fix: Infrastructure team investigates CNI issues

**Remediation**:

```bash
# Option 1: Scale horizontally to distribute load
kubectl scale deployment/ac-service -n dark-tower --replicas=6

# Option 2: Increase resource limits (requires manifest update)
kubectl patch deployment/ac-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"ac-service","resources":{"limits":{"cpu":"2000m","memory":"1Gi"},"requests":{"cpu":"1000m","memory":"512Mi"}}}]}}}}'

# Option 3: Restart pods to clear any memory leaks (unlikely with Rust, but possible)
kubectl rollout restart deployment/ac-service -n dark-tower

# Option 4: Emergency load shedding (future feature)
# When implemented, increase rate limits to drop low-priority traffic

# Verify recovery
ac $AC/metrics | grep -A 20 ac_token_issuance_duration_seconds_bucket
# Check p99 is back under 350ms
```

**Escalation**:
- If database queries are slow (>100ms p99), escalate to Database Team
- If CPU/memory issues persist after scaling, escalate to Infrastructure Team
- If appears to be attack, escalate to Security Team

---

### Scenario 4: Rate Limiting Issues

**Symptoms**:
- Legitimate clients receiving 429 Too Many Requests
- Customer complaints about authentication failures
- Metrics: `ac_rate_limit_decisions_total{action="rejected"}` high
- Logs: Rate limit rejections for known good clients

**Diagnosis**:

```bash
# 1. Check rate limit metrics
ac $AC/metrics | grep ac_rate_limit_decisions_total

# 2. Check which clients are being rate limited
kubectl logs -n dark-tower -l app=ac-service --tail=500 | grep "rate_limit.*rejected"

# 3. Check error metrics by status code
ac $AC/metrics | grep 'ac_errors_total.*status_code="429"'

# 4. Check recent traffic patterns
ac $AC/metrics | grep ac_token_issuance_total
```

**Common Root Causes**:

1. **Legitimate Traffic Spike**: Expected high load (e.g., product launch)
   - Check: Coordinate with product team on expected traffic
   - Fix: Temporarily increase rate limits, scale service

2. **Client Retry Storm**: Client library retrying aggressively
   - Check: Logs showing same client_id repeatedly
   - Fix: Contact client team to fix retry backoff logic

3. **Rate Limit Too Restrictive**: Limits set too low for normal use
   - Check: Historical traffic patterns vs current limits
   - Fix: Adjust rate limits in configuration

4. **DDoS Attack**: Malicious traffic overwhelming service
   - Check: Unusual traffic patterns, unknown client IDs
   - Fix: Escalate to Security Team, implement IP-based blocking

**Remediation**:

```bash
# Option 1: Temporarily increase rate limits (config change; the apply rolls AC)
# Edit the AC_RATE_LIMIT_* values in infra/services/ac-service/config.env, then
# apply the environment root (Kind: ./infra/kind/scripts/deploy.sh, or `dev-cluster deploy`).
# The ConfigMap is content-addressed (ADR-0038), so the apply itself rolls the
# StatefulSet. Do not `kubectl edit` the live ConfigMap: its name is
# hash-suffixed and the next apply overwrites the edit.
kubectl rollout status statefulset/ac-service -n dark-tower
# Fast rollback if the change made things worse (the previous revision still
# references the previous hash-suffixed ConfigMap, which is not pruned):
kubectl rollout undo statefulset/ac-service -n dark-tower

# Option 2: Whitelist specific client (emergency - requires code change or future feature)
# Currently not supported - escalate to engineering team

# Option 3: Scale service to handle more concurrent requests
kubectl scale deployment/ac-service -n dark-tower --replicas=8

# Option 4: If under attack, implement emergency IP blocking
# Requires infrastructure team to update ingress rules
# Escalate to Security + Infrastructure teams

# Verify recovery
kubectl logs -n dark-tower -l app=ac-service --tail=100 | grep "429"
ac $AC/metrics | grep 'ac_errors_total.*status_code="429"'
```

**Escalation**:
- If attack suspected, page Security Team immediately
- If widespread client impact, notify Engineering Manager for customer communication

---

### Scenario 5: Token Validation Failures

**Symptoms**:
- Valid tokens being rejected by downstream services
- Logs: Signature verification failures, expired tokens being issued
- Metrics: `ac_token_validations_total{status="error"}` high (in downstream services)
- JWKS endpoint issues

**Diagnosis**:

```bash
# 1. Check JWKS endpoint is responding
ac $AC/.well-known/jwks.json
# Should return JSON with "keys" array

# 2. Verify keys in JWKS match database
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT key_id, is_active FROM signing_keys WHERE is_active = true;"'

# 3. Check for clock skew issues
kubectl exec -it -n dark-tower deployment/ac-service -- date
# Compare with actual time - should be within 1 second

# 4. Test token issuance and immediate validation
# Issue a token (SCOPE: exactly one of the client's scopes — ADR-0041, one
# recipient per token; omitting it is 400 for a client that holds several)
TOKEN=$(ac -X POST $AC/api/v1/auth/service/token \
  -H "Content-Type: application/json" \
  -d "{\"clientId\":\"$CLIENT_ID\",\"clientSecret\":\"$CLIENT_SECRET\",\"grantType\":\"client_credentials\",\"scope\":\"$SCOPE\"}" \
  | jq -r '.accessToken')

# Decode token (use jwt.io or jwt-cli)
echo $TOKEN | jwt decode -

# 5. Check JWKS cache metrics (if implemented)
ac $AC/metrics | grep ac_jwks_requests_total
```

**Common Root Causes**:

1. **Clock Skew**: System clocks out of sync
   - Check: `date` on ac-service pods vs actual time
   - Fix: Verify NTP, restart pods

2. **Key Rotation Mid-Flight**: Token signed with old key, JWKS updated
   - Check: Token `kid` header vs JWKS key IDs
   - Fix: This is normal - clients should retry. If persistent, key rotation interval may be too short

3. **JWKS Caching Issues**: Clients caching old JWKS too long
   - Check: JWKS cache headers (future feature)
   - Fix: Document recommended client cache TTL (5 minutes)

4. **Corrupted Key**: Signing key corrupted in database
   - Check: Try signing operation, check for crypto errors
   - Fix: Force key rotation to generate new key

5. **Wrong Algorithm**: Token signed with different algorithm than advertised
   - Check: Token header `alg` field vs JWKS `alg` field
   - Fix: This indicates a code bug - escalate to engineering

**Remediation**:

```bash
# Option 1: Force key rotation to regenerate keys
# (See Scenario 2 for key rotation commands)

# Option 2: Verify and fix clock skew
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'ntpdate -q pool.ntp.org'
# If skew detected, restart pods to sync time

# Option 3: Clear any stale JWKS caches (client-side)
# Contact affected service teams to restart their services

# Option 4: Emergency - manually verify token is valid
# Use https://jwt.io or jwt-cli to decode and verify signature
# This helps determine if issue is with AC or downstream service

# Verify recovery
# Issue new token and have downstream service validate it
curl -X POST http://downstream-service:8080/validate-token \
  -H "Authorization: Bearer $TOKEN"
```

**Escalation**:
- If algorithm mismatch detected, escalate to Engineering Lead immediately (potential security issue)
- If widespread validation failures, escalate to Service Owner

---

### Scenario 6: Complete Service Outage (All Pods Down)

**Symptoms**:
- All ac-service pods in CrashLoopBackOff or Pending state
- 503 Service Unavailable on all endpoints
- No healthy pods in `kubectl get pods -l app=ac-service`

**Diagnosis**:

```bash
# 1. Check pod status
kubectl get pods -n dark-tower -l app=ac-service

# 2. Check pod events
kubectl describe pods -n dark-tower -l app=ac-service

# 3. Check recent logs before crash
kubectl logs -n dark-tower -l app=ac-service --previous --tail=100

# 4. Check deployment status
kubectl describe deployment ac-service -n dark-tower

# 5. Check resource quotas
kubectl describe resourcequota -n dark-tower

# 6. Check node status
kubectl get nodes
kubectl describe node <node-name>
```

**Common Root Causes**:

1. **Bad Deployment**: Recent deployment introduced panic/crash
   - Check: Deployment history, recent changes
   - Fix: Rollback to previous version

2. **Out of Memory**: Pods OOMKilled due to memory limits
   - Check: Pod events show "OOMKilled"
   - Fix: Increase memory limits, investigate memory leak

3. **Missing Secret**: Required secret deleted or corrupted
   - Check: `kubectl get secret -n dark-tower ac-master-key`
   - Fix: Restore secret from backup

4. **ImagePullBackOff**: Cannot pull container image
   - Check: Pod events show image pull errors
   - Fix: Verify image registry credentials, image exists

5. **Node Failure**: All nodes where pods were scheduled failed
   - Check: `kubectl get nodes` - nodes NotReady
   - Fix: Infrastructure team handles node recovery

**Remediation**:

```bash
# Option 1: Rollback deployment to last known good version
kubectl rollout undo deployment/ac-service -n dark-tower
kubectl rollout status deployment/ac-service -n dark-tower

# Option 2: Force reschedule pods
kubectl delete pods -n dark-tower -l app=ac-service
# Deployment will recreate them

# Option 3: Manually scale up from zero (if scaled down accidentally)
kubectl scale deployment/ac-service -n dark-tower --replicas=3

# Option 4: Check and restore missing secrets
kubectl get secret -n dark-tower ac-master-key
# If missing, restore from secure backup (Security team escalation)

# Option 5: Bypass resource limits (emergency only)
kubectl patch deployment/ac-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"ac-service","resources":{"limits":{"memory":"2Gi"}}}]}}}}'

# Verify recovery
kubectl get pods -n dark-tower -l app=ac-service
kubectl logs -n dark-tower -l app=ac-service --tail=50
ac $AC/ready
```

**Escalation**:
- If rollback fails, escalate to Engineering Lead immediately
- If node issues, escalate to Infrastructure Team
- If secret compromise suspected, escalate to Security Team

---

<a id="audit-log-write-failures"></a>

### Scenario 7: Audit Log Write Failures

**Alert**: `ACAuditLogWriteFailures` (warning) — `sum by (event_type) (increase(ac_audit_log_failures_total{job="ac-service"}[10m])) > 0` for 1m (`infra/docker/prometheus/rules/ac-alerts.yaml`).

**What it means**: AC audit writes are best-effort (ADR-0032). The operation itself — token issuance, user registration, an admin credential change — **succeeded**, but its `auth_events` row was not written. Every lost row is a forensic gap. For `user_registered` / `user_registration_failed` the per-IP registration limiter also undercounts, because it counts those rows.

**Triage** (AC owner's steps):

1. **Identify the write site.** The `event_type` label is the `AuthEventType` of the lost row (it equals the `auth_events.event_type` value), so it names the code path that failed.
2. **Correlate with database health.** Check AC DB error metrics and pool saturation (`ac_db_queries_total{table="auth_events",status="error"}`, connection-pool metrics). If those spiked too, this is a database outage: follow [Scenario 1: Database Connection Failures](#scenario-1-database-connection-failures).
3. **Database healthy? Look for a CHECK violation.** Grep AC warn logs for `Failed to log auth event` carrying a constraint error (`valid_event_type` / `event_has_subject`). That means code emitting a new event type was deployed ahead of its migration. **Remediate by applying the migration** (re-run the db-migrate Job) — not by rolling back the code.
4. **Recover the lost rows from the log stream.** The handlers also emit `target: "audit"` tracing events for admin operations. Export the alert window's audit log events before log retention expires; they are the only record of what the missing rows held.
5. **Admin-event gaps are admin-action forensics loss.** If the gap is `service_secret_rotated`, `service_deactivated` or `service_scopes_updated`, identify the `admin:services` token holders active in the window and confirm the changes were intended.

```bash
# Which event types are failing
ac $AC/metrics | grep ac_audit_log_failures_total

# Failed-write warnings and constraint errors
kubectl logs -n dark-tower -l app=ac-service --tail=2000 | grep -i "failed to log"
```

**Escalation**: Security Team for any admin-event gap (step 5); Database Team when step 2 shows a DB fault.

**Deploy/revert note (registration limiter)**: during a rollout or a revert across the 2026-10-04 web-stack/OTel upgrade, the per-IP registration limiter undercounts for up to one `registration_rate_limit_window_minutes`: the old binary counts `user_login` rows, the new one counts `user_registered` + `user_registration_failed`, and each ignores the other's rows. A short burst of registrations passing right after a deploy or revert is expected, not an incident.

<a id="internal-tls"></a>

### Scenario 8: Internal TLS (certificate, reload, handshakes)

AC's listener serves TLS only (ADR-0041): its certificate is Secret `ac-service-internal-tls`, issued by cert-manager from ClusterIssuer `internal-ca`, mounted at `/etc/internal-tls` and re-read by AC when it changes. Callers (GC, MC, MH, Prometheus, probes) verify it against ConfigMap `internal-ca-bundle`.

**Alerts** (`infra/docker/prometheus/rules/ac-alerts.yaml`):

| Alert | Means |
|---|---|
| `ACTlsCertificateExpiringSoon` | A pod's loaded certificate has under 14 days left. Renewal (30 days ahead) or reload did not happen. |
| `ACTlsReloadFailures` | Changed certificate or bundle files could not be loaded; the previous material is still served. |
| `ACTlsHandshakeFailures` | A steady rate of refused inbound handshakes, by `reason` (not `io` / `timeout`). |

**Triage**:

1. **Is the certificate being renewed?** `kubectl get certificate -n dark-tower ac-service-internal-tls` — `READY` must be `True` and `kubectl describe` shows the renewal time. Not Ready: check `kubectl -n cert-manager logs deploy/cert-manager` and that ClusterIssuer `internal-ca` is Ready.
2. **Renewed but not loaded** (`ACTlsReloadFailures`, or expiry alert with a Ready Certificate): AC logs `TLS reload failed` with the file and reason. A pod that cannot load the new files is fixed by a restart (`kubectl rollout restart statefulset/ac-service -n dark-tower`), which loads them at startup — or fails loudly if they are genuinely unusable.
3. **Handshake failures by reason** (`ac_tls_handshake_failures_total{side="server"}`):
   - `not_tls`: a caller is speaking plaintext to 8082 — a client or probe still configured with `http://`.
   - `peer_alert`: a caller refused AC's certificate — its CA bundle is stale (`kubectl get configmap -n <ns> internal-ca-bundle`) or it expects a different service name.
   - `timeout` / `io`: connections opened and closed without a handshake — TCP reachability checks (load balancer health checks, test port probes), scanners, a restarting caller. Expected background; the alert excludes them.
4. **Callers failing** show it on their side as JWKS-fetch or token-refresh errors; the handshake reason on AC's side names the cause.

```bash
kubectl get certificate,certificaterequest -n dark-tower
kubectl get bundle internal-ca-bundle
# What a client sees (from a pod with the bundle mounted):
openssl s_client -connect ac-service.dark-tower:8082 -servername ac-service.dark-tower \
  -CAfile /etc/internal-ca/ca-bundle.pem </dev/null
```

**Escalation**: Infrastructure for cert-manager / trust-manager faults; Security if a certificate was issued that should not have been.

<a id="service-account-authentication"></a>

### Scenario 9: Service account authentication (TokenReview)

GC, MC and MH hold no client secret (ADR-0041 §3). Each sends its pod's Kubernetes service account token (audience `ac-service`) to AC as a client assertion; AC asks this cluster's API server to validate it (TokenReview) and issues a service token to the client record whose `subject` is that service account. `ac_client_assertions_total{outcome}` counts every attempt.

| Symptom | Means | Do |
|---|---|---|
| `ACClientAssertionReviewUnavailable`; services log 503 from AC | AC cannot complete a TokenReview | AC logs `The cluster could not review a client assertion` with a `reason`. *could not be reached*: the API server is down, or AC's NetworkPolicy has no egress rule to it (Kind: `network-policy-apiserver-patch.yaml`). *refused the review request*: AC's ServiceAccount lost its TokenReview role or binding (`kubectl get clusterrole,clusterrolebinding dark-tower-ac-service-create-token-reviews`), or its own token is unreadable. |
| `outcome="not_authenticated"` from one service | The cluster does not vouch for that service's token | The pod's `ac-client-assertion` volume has the wrong `audience` (must equal AC's `AC_CLIENT_ASSERTION_AUDIENCE`), or the token is stale (a pod that was deleted). `kubectl describe pod` shows the projected volume. |
| `outcome="unknown_subject"` | The token names a service account no client record has | The service runs as the wrong ServiceAccount (`default` is never accepted), or its record's `subject` is wrong: `SELECT client_id, subject FROM service_credentials WHERE subject IS NOT NULL;` |
| `outcome="rate_limited"`; a service gets 429 | That address, claiming that service account, was refused by the cluster `AC_RATE_LIMIT_MAX_ATTEMPTS` times within `AC_RATE_LIMIT_WINDOW_MINUTES`, so AC stopped reviewing its tokens | Fix what was refusing it (the rows above), then wait out the window or replace the pod (a new pod has a new address). The count is per AC pod, in memory: restarting AC clears it. From an address that is not a service: something is probing the token endpoint. |
| `outcome="inactive"` | The client record was deactivated | Reactivation is not offered by the admin API; restore the row deliberately. |

Tokens already issued keep working until they expire (1 hour), so an API server outage shorter than a service's remaining token lifetime is invisible to meetings. There is no secret to rotate for these clients: `POST /api/v1/admin/clients/{id}/rotate-secret` answers 409 for them.

To obtain a token as a service, from a machine with cluster access:

```bash
SA_TOKEN=$(kubectl create token mc-service -n dark-tower --audience ac-service)
ac -X POST $AC/api/v1/auth/service/token -H 'Content-Type: application/json' \
  -d "{\"grantType\":\"client_credentials\",\"clientAssertionType\":\"urn:ietf:params:oauth:client-assertion-type:jwt-bearer\",\"clientAssertion\":\"$SA_TOKEN\",\"scope\":\"service.write.mh\"}"
```

---

## Diagnostic Commands

### Quick Health Check

AC serves TLS only (ADR-0041), on **port 8082** — the API, health, readiness and metrics alike. Every `ac …` command in this runbook uses the helper below: it dials a port-forward and verifies AC's certificate for the AC service against the internal CA bundle. Run this once per shell:

```bash
kubectl port-forward -n dark-tower svc/ac-service 8082:8082 >/dev/null &
kubectl get configmap internal-ca-bundle -n dark-tower -o jsonpath='{.data.ca-bundle\.pem}' > /tmp/dt-ca.pem
AC=https://ac-service.dark-tower.svc.cluster.local:8082
ac() { curl -sS --cacert /tmp/dt-ca.pem --connect-to ac-service.dark-tower.svc.cluster.local:8082:localhost:8082 "$@"; }
```

From inside a pod that mounts the bundle (GC, MC, MH) the equivalent is `curl --cacert /etc/internal-ca/ca-bundle.pem https://ac-service.dark-tower:8082/…`.

```bash
# Check service health
ac $AC/health      # Liveness (should always return "OK")
ac $AC/ready       # Readiness (checks DB + signing keys)

# Check pod status
kubectl get pods -n dark-tower -l app=ac-service

# Check recent errors in logs
kubectl logs -n dark-tower -l app=ac-service --tail=100 | grep -i error
```

### Metrics Analysis

```bash
# Get all metrics
ac $AC/metrics

# Token issuance metrics
ac $AC/metrics | grep ac_token_issuance

# Database metrics
ac $AC/metrics | grep ac_db_

# Error metrics
ac $AC/metrics | grep ac_errors_total

# Key rotation metrics
ac $AC/metrics | grep ac_key_rotation

# Rate limiting metrics
ac $AC/metrics | grep ac_rate_limit
```

### Database Queries

```bash
# Connect to database from pod
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL'

# Check active signing keys
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT key_id, is_active, created_at, activated_at, expires_at FROM signing_keys ORDER BY created_at DESC LIMIT 5;"'

# Check recent service credentials (for authentication debugging)
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT client_id, created_at, is_active FROM service_credentials ORDER BY created_at DESC LIMIT 10;"'

# Check audit log recent entries
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT event_type, result, created_at FROM audit_logs ORDER BY created_at DESC LIMIT 20;"'

# Check for slow queries (requires pg_stat_statements extension)
# Escalate to Database Team for this analysis
```

### Log Analysis

```bash
# Stream logs in real-time
kubectl logs -n dark-tower -l app=ac-service -f

# Get logs from all pods
kubectl logs -n dark-tower -l app=ac-service --all-containers --tail=200

# Get logs from previous pod instance (after crash)
kubectl logs -n dark-tower <pod-name> --previous

# Search for specific errors
kubectl logs -n dark-tower -l app=ac-service --tail=1000 | grep -E "error|panic|fatal"

# Search for authentication failures
kubectl logs -n dark-tower -l app=ac-service --tail=1000 | grep -i "auth.*fail"

# Search for database errors
kubectl logs -n dark-tower -l app=ac-service --tail=1000 | grep -i "database\|sqlx"
```

### Resource Utilization

```bash
# Check CPU and memory usage
kubectl top pods -n dark-tower -l app=ac-service

# Check node resources
kubectl top nodes

# Check resource limits
kubectl describe deployment ac-service -n dark-tower | grep -A 5 "Limits:"

# Check events for resource issues
kubectl get events -n dark-tower --field-selector involvedObject.name=ac-service --sort-by='.lastTimestamp'
```

### Network Debugging

```bash
# Test service connectivity
kubectl run -it --rm debug --image=nicolaka/netshoot --restart=Never -- /bin/bash
# From debug pod:
ac $AC/health
nslookup ac-service.dark-tower.svc.cluster.local
ping ac-service.dark-tower.svc.cluster.local

# Check service endpoints
kubectl get endpoints -n dark-tower ac-service

# Check network policies
kubectl get networkpolicies -n dark-tower
```

---

## Recovery Procedures

### Service Restart Procedure

**When to use**: Minor issues, stuck connections, memory leaks (rare in Rust)

```bash
# 1. Verify current state
kubectl get pods -n dark-tower -l app=ac-service
ac $AC/metrics | grep ac_token_issuance_total

# 2. Perform rolling restart (zero downtime)
kubectl rollout restart deployment/ac-service -n dark-tower

# 3. Monitor rollout
kubectl rollout status deployment/ac-service -n dark-tower

# 4. Verify recovery
kubectl get pods -n dark-tower -l app=ac-service
ac $AC/ready
ac $AC/metrics | grep ac_errors_total

# 5. Check logs for startup errors
kubectl logs -n dark-tower -l app=ac-service --tail=50
```

**Rollback on failure**:
```bash
kubectl rollout undo deployment/ac-service -n dark-tower
```

---

### Database Failover Procedure

**When to use**: Primary database failure, planned maintenance

**WARNING**: This procedure requires coordination with Database Team. Do NOT execute without Database Team approval.

```bash
# 1. Verify database status
# Escalate to Database Team - they handle failover

# 2. After Database Team completes failover, verify new connection
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT 1"'

# 3. If pods have stale connections, restart them
kubectl rollout restart deployment/ac-service -n dark-tower

# 4. Verify recovery
ac $AC/ready
# Should show database: "healthy"

# 5. Monitor metrics for 15 minutes
# (a loop in THIS shell: `watch` runs its command in a new shell, where the `ac` helper does not exist)
while sleep 10; do clear; ac $AC/metrics | grep -E "ac_token_issuance|ac_db_query|ac_errors"; done
```

---

### Emergency Key Rotation

**When to use**: Key compromise suspected, security incident, corrupted key

**WARNING**: This is a security-critical operation. Coordinate with Security Team.

```bash
# 1. Assess situation
# - Is current key compromised? (Security Team determines)
# - Are tokens currently being issued? (Check metrics)
# - Can we tolerate brief downtime? (Check with on-call lead)

# 2. Backup current state
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "COPY signing_keys TO STDOUT CSV HEADER;"' > /tmp/signing_keys_backup.csv

# 3. Generate admin token for rotation
export ADMIN_TOKEN=$(ac -X POST $AC/api/v1/auth/service/token \
  -H "Content-Type: application/json" \
  -d '{"clientId":"admin-client","clientSecret":"'"$ADMIN_SECRET"'","grantType":"client_credentials","scope":"admin:keys"}' \
  | jq -r '.accessToken')

# 4. Trigger emergency rotation
ac -X POST $AC/internal/rotate-keys \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"force":true}'

# 5. Verify new key is active
kubectl exec -it -n dark-tower deployment/ac-service -- sh -c 'psql $DATABASE_URL -c "SELECT key_id, is_active, created_at FROM signing_keys ORDER BY created_at DESC LIMIT 3;"'

# 6. Verify JWKS updated
ac $AC/.well-known/jwks.json | jq '.keys[] | {kid, use, alg}'

# 7. If compromise confirmed, invalidate old tokens
# (Requires token blacklist feature - future implementation)
# For now, wait for old tokens to expire (default 1 hour)

# 8. Notify downstream services
# Services should refresh JWKS within 5 minutes (recommended cache TTL)

# 9. Monitor for validation failures
# Check downstream service logs for signature verification errors
# This is expected for ~5 minutes during JWKS cache refresh

# 10. Document incident
# Create postmortem using template below
```

**Rollback**: If new key is corrupt, manually reactivate previous key (requires database access).

---

### Load Shedding / Traffic Control

**When to use**: Overwhelming traffic, DDoS attack, protecting service from cascading failure

```bash
# Option 1: Scale horizontally (handles legitimate traffic increases)
kubectl scale deployment/ac-service -n dark-tower --replicas=10

# Option 2: Increase resource limits (if CPU/memory constrained)
kubectl patch deployment/ac-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"ac-service","resources":{"limits":{"cpu":"2000m","memory":"1Gi"}}}]}}}}'

# Option 3: Rate limiting (future feature - config-based)
# Reduce the rate limits in infra/services/ac-service/config.env
# (e.g. token_issuance_rate_limit: 10, down from 100), then apply the environment
# root. The content-addressed ConfigMap rolls the StatefulSet on apply.
kubectl rollout status statefulset/ac-service -n dark-tower

# Option 4: Emergency IP blocking (Infrastructure Team)
# If under attack, provide attacker IPs to Infrastructure Team
# They update ingress rules or network policies

# Option 5: Circuit breaker (future feature)
# Automatically reject requests when error rate > threshold
# Not yet implemented - manual intervention required

# Verify traffic levels
ac $AC/metrics | grep ac_token_issuance_total
```

---

## Postmortem Template

Use this template for all P1 and P2 incidents:

```markdown
# Postmortem: [Incident Title]

**Date**: YYYY-MM-DD
**Severity**: P1/P2/P3
**Duration**: [Start time] - [End time] (Total: X hours Y minutes)
**Status**: Resolved / Mitigated / Investigating
**Author**: [On-call engineer name]
**Reviewers**: [Tech Lead, Engineering Manager]

---

## Executive Summary

[1-2 sentences describing what happened and impact]

---

## Impact

**User Impact**:
- Number of affected requests: [metric]
- Error rate: X% (normal: Y%)
- Affected customers: [list if known, or "all customers"]
- Duration of impact: [X minutes/hours]

**Business Impact**:
- Revenue impact: $[estimate] or N/A
- Reputation impact: [description]
- SLA breach: Yes/No - [details]

**Metrics**:
- Peak error rate: [from ac_errors_total]
- Peak latency: [from ac_token_issuance_duration_seconds]
- Total failed requests: [from ac_token_issuance_total{status="error"}]

---

## Timeline

All times in UTC. Link to relevant Slack threads, PagerDuty incidents, and dashboards.

| Time (UTC) | Event |
|------------|-------|
| HH:MM | [First alert fired / User report received] |
| HH:MM | [On-call engineer acknowledged] |
| HH:MM | [Investigation began - diagnostic commands run] |
| HH:MM | [Root cause identified: ...] |
| HH:MM | [Remediation started: ...] |
| HH:MM | [Service recovered to baseline] |
| HH:MM | [Incident declared resolved] |
| HH:MM | [Postmortem review completed] |

---

## Root Cause

[Detailed explanation of what caused the incident]

**Technical Details**:
- Component: [e.g., ac-service, database, Kubernetes]
- Failure mode: [e.g., connection pool exhaustion, OOMKill, key rotation stuck]
- Why it happened: [e.g., traffic spike exceeded capacity, bug in X, config change Y]

**Contributing Factors**:
- [Factor 1: e.g., Insufficient monitoring of X]
- [Factor 2: e.g., Lack of rate limiting]
- [Factor 3: e.g., Missing alert for Y]

---

## Detection

**How was the incident detected?**
- [ ] Automated alert (name: [alert name])
- [ ] Customer report
- [ ] Manual monitoring
- [ ] Other: [describe]

**Time to detect**: [X minutes from start of issue to detection]

**What went well**:
- [e.g., Alert fired within SLA (15 min for P1)]
- [e.g., Clear error messages in logs]

**What could be improved**:
- [e.g., Alert threshold too high, missed early warning signs]
- [e.g., No alert for specific condition]

---

## Response

**What went well**:
- [e.g., Diagnostic commands in runbook were accurate]
- [e.g., Rollback completed quickly]
- [e.g., Clear communication in #incidents channel]

**What could be improved**:
- [e.g., Escalation to Database Team was delayed]
- [e.g., Runbook missing steps for X scenario]
- [e.g., Unclear who had authority to execute Y]

**Lessons Learned**:
- [Lesson 1]
- [Lesson 2]
- [Lesson 3]

---

## Action Items

All action items must have an owner and due date. Track in issue tracker.

| Action | Owner | Due Date | Priority | Status |
|--------|-------|----------|----------|--------|
| [Fix root cause: ...] | [Name] | YYYY-MM-DD | P0 | Open |
| [Update runbook: ...] | [Name] | YYYY-MM-DD | P1 | Open |
| [Add alert: ...] | [Name] | YYYY-MM-DD | P1 | Open |
| [Improve monitoring: ...] | [Name] | YYYY-MM-DD | P2 | Open |
| [Update documentation: ...] | [Name] | YYYY-MM-DD | P2 | Open |

**Prevention**:
- [How will we prevent this class of failure in the future?]

**Detection**:
- [How will we detect this faster next time?]

**Mitigation**:
- [How will we reduce impact if it happens again?]

---

## Supporting Information

**Dashboards**:
- [Link to Grafana dashboard during incident timeframe]

**Logs**:
- [Link to log aggregator with relevant query]

**Metrics**:
- [Prometheus query showing incident impact]

**Related Incidents**:
- [Links to similar past incidents]

**Communication**:
- [Slack #incidents thread]
- [PagerDuty incident link]
- [Customer communication (if applicable)]

---

## Appendix

[Any additional context, graphs, logs, or technical details]
```

---

## Maintenance and Updates

**Runbook Ownership**:
- **Primary**: Operations Specialist
- **Reviewers**: Service Owner (Auth Controller), On-call rotation members

**Review Schedule**:
- After every P1/P2 incident (update within 24 hours)
- Monthly review during on-call handoff
- Quarterly comprehensive review

**Change Process**:
1. Create pull request with runbook updates
2. Review by on-call rotation members
3. Test new diagnostic commands in staging
4. Merge and notify team in #dark-tower-ops channel

---

## Additional Resources

- **ADR-0011**: Observability Framework
- **ADR-0012**: Operational Readiness Requirements
- **Metrics Catalog**: `/docs/observability/metrics/ac-service.md`
- **SLO Definitions**: `/docs/observability/slos.md`
- **AC Service Architecture**: `/docs/ARCHITECTURE.md` (AC section)
- **Database Schema**: `/docs/DATABASE_SCHEMA.md`
- **On-call Rotation**: PagerDuty schedule "Dark Tower Auth Team"
- **Slack Channels**:
  - `#incidents` - Active incident coordination
  - `#dark-tower-ops` - Operational discussions
  - `#ac-service` - Service-specific channel
  - `#database-oncall` - Database team escalation
  - `#infra-oncall` - Infrastructure team escalation
  - `#security-incidents` - Security team (CRITICAL ONLY)

---

**Remember**: When in doubt, escalate. It's better to involve specialists early than to struggle alone during an incident.
