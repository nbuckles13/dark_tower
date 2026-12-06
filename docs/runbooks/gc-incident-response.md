# GC Service Incident Response Runbook

**Service**: Global Controller (gc-service)
**Owner**: SRE Team
**On-Call Rotation**: PagerDuty - Dark Tower GC Team
**History**: `git log --follow -- docs/runbooks/gc-incident-response.md`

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

## Table of Contents

1. [Severity Classification](#severity-classification)
2. [Escalation Paths](#escalation-paths)
3. [Common Failure Scenarios](#common-failure-scenarios)
   - [Scenario 1: Database Connection Failures](#scenario-1-database-connection-failures)
   - [Scenario 2: High Latency / Slow Responses](#scenario-2-high-latency--slow-responses)
   - [Scenario 3: MC Assignment Failures](#scenario-3-mc-assignment-failures)
   - [Scenario 4: Complete Service Outage](#scenario-4-complete-service-outage)
   - [Scenario 5: High Error Rate](#scenario-5-high-error-rate)
   - [Scenario 6: Resource Pressure](#scenario-6-resource-pressure)
   - [Scenario 7: Token Refresh Failures](#scenario-7-token-refresh-failures)
   - [Scenario 8: Meeting Creation Limit Exhaustion](#scenario-8-meeting-creation-limit-exhaustion)
   - [Scenario 9: Meeting Code Collision](#scenario-9-meeting-code-collision)
   - [Scenario 10: Telemetry Proxy High Rejection Rate](#scenario-10-telemetry-proxy-high-rejection-rate)
   - [Scenario 11: Telemetry Ingest Silent](#scenario-11-telemetry-ingest-silent)
   - [Scenario 12: CORS Misconfiguration Post-Deploy](#scenario-12-cors-misconfiguration-post-deploy)
   - [Scenario 13: Telemetry Proxy Unreachable / Rate-Limit Storm](#scenario-13-telemetry-proxy-unreachable--rate-limit-storm)
   - [Scenario 14: Two Live Media Handlers on One Address](#scenario-14-two-live-media-handlers-on-one-address)
   - [Scenario 15: GC Keeps Handing Out a Handler MCs Keep Replacing](#scenario-15-gc-keeps-handing-out-a-handler-mcs-keep-replacing)
   - [Scenario 16: Meeting Release](#scenario-16-meeting-release)
4. [Diagnostic Commands](#diagnostic-commands)
5. [Recovery Procedures](#recovery-procedures)
6. [Postmortem Template](#postmortem-template)
7. [Maintenance and Updates](#maintenance-and-updates)
8. [Additional Resources](#additional-resources)

---

## Severity Classification

Use this table to classify incidents and determine response times:

| Severity | Description | Response Time | Examples | Escalation |
|----------|-------------|---------------|----------|------------|
| **P1 (Critical)** | Service down, complete meeting join failure | **15 minutes** | All meeting joins failing (>95% error rate), Database unreachable, All pods crash-looping, MC assignment completely broken | Immediate page, escalate to Engineering Lead after 30 min |
| **P2 (High)** | Degraded performance, partial failures | **1 hour** | High latency (p95 > 500ms), 10-50% error rate, Single pod failing, MC assignment slow (>100ms) | Page if persists > 15 min, escalate to Service Owner after 2 hours |
| **P3 (Medium)** | Non-critical issue, workaround available | **4 hours** | Single region affected, Metrics unavailable, Non-critical alerts firing, Token refresh intermittent | Slack notification, escalate if not resolved in 8 hours |
| **P4 (Low)** | Minor issue, no immediate impact | **24 hours** | Log noise, Cosmetic dashboard issues, Deprecated endpoint warnings | Normal ticket, review in next on-call handoff |

### Severity Upgrade Triggers

Automatically upgrade severity if:
- P2 persists for > 2 hours → Upgrade to P1
- P3 affects multiple regions → Upgrade to P2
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
| **AC Team** | Token validation failures, JWKS issues, TokenManager problems | #ac-oncall, PagerDuty: AC-Team |
| **MC Team** | MC assignment failures, MC connectivity issues | #mc-oncall, PagerDuty: MC-Team |
| **Security Team** | Suspected breach, authentication bypass, audit log failures | #security-incidents (CRITICAL ONLY) |
| **Client/Web-App Team** | Telemetry silent or rejected after a web-app/SDK rollout, CORS origin misconfiguration, client-side join failures | #client-oncall, PagerDuty: Client-Team |
| **Product/Business** | Customer impact assessment, external communications | Engineering Manager escalates |

### External Dependencies

- **PostgreSQL**: Managed by Database Team (see Database Team escalation)
- **Authentication Controller**: Managed by AC Team (JWKS, token validation)
- **Meeting Controller**: Managed by MC Team (meeting assignment)
- **Kubernetes**: Managed by Infrastructure Team
- **Prometheus/Grafana**: Managed by Observability Team (#observability)

---

## Common Failure Scenarios

### Scenario 1: Database Connection Failures

**Alert**: `GCDatabaseDown`
**Severity**: Critical
**Runbook Section**: `#scenario-1-database-connection-failures`

**Symptoms**:
- 503 Service Unavailable on `/ready` endpoint
- Error logs: `connection refused`, `too many connections`, `authentication failed`
- Metrics: `gc_db_queries_total{status="error"}` spiking
- All meeting join requests failing

**Diagnosis**:

```bash
# 1. Check readiness endpoint
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/ready
kill %1
# Expected if failing: {"status":"not_ready","database":"unhealthy","error":"..."}

# 2. Check pod status
kubectl get pods -n dark-tower -l app=gc-service

# 3. Check recent logs for DB errors
kubectl logs -n dark-tower -l app=gc-service --tail=100 | grep -i "database\|connection\|sqlx"

# 4. Check database connectivity from pod
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c "SELECT 1"

# 5. Check connection pool metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep -E "gc_db_"
kill %1

# 6. Check database service status
kubectl get svc -n dark-tower postgresql
kubectl get endpoints -n dark-tower postgresql
```

**Common Root Causes**:

1. **Database Pod Down**: PostgreSQL pod crashed or evicted
   - Check: `kubectl get pods -n dark-tower -l app=postgresql`
   - Fix: Investigate database pod logs, check resource limits

2. **Connection Pool Exhausted**: Too many concurrent connections
   - Check: `gc_db_queries_total` - look for slow queries holding connections
   - Fix: Identify slow queries, increase pool size (if safe), or scale pods

3. **Network Partition**: Network policy blocking traffic
   - Check: `kubectl get networkpolicies -n dark-tower`
   - Fix: Verify network policies allow gc-service → postgresql traffic

4. **Database Credentials Rotated**: Secret updated but pods not restarted
   - Check: Compare secret with running pod env vars
   - Fix: Restart deployment to pick up new secrets

5. **Database Disk Full**: PostgreSQL out of disk space
   - Check: Database team escalation required
   - Fix: Database team handles disk expansion

6. **Replication Lag High**: Replica falling behind primary
   - Check: `kubectl exec -n dark-tower postgres-0 -- psql -c "SELECT client_addr, state, replay_lag FROM pg_stat_replication;"`
   - Fix: Escalate to Database Team

**Remediation**:

```bash
# Option 1: Restart pods to clear stuck connections (quick fix)
kubectl rollout restart deployment/gc-service -n dark-tower

# Expected recovery time: 30-60 seconds

# Option 2: Scale down and up to force new connections
kubectl scale deployment/gc-service -n dark-tower --replicas=0
sleep 5
kubectl scale deployment/gc-service -n dark-tower --replicas=3

# Expected recovery time: 60-90 seconds

# Option 3: Kill slow database queries
kubectl exec -it -n dark-tower postgres-0 -- psql -c "SELECT pid, now() - query_start AS duration, query FROM pg_stat_activity WHERE state = 'active' AND now() - query_start > interval '100 milliseconds' ORDER BY duration DESC;"

# Kill specific query (get PID from above)
kubectl exec -it -n dark-tower postgres-0 -- psql -c "SELECT pg_terminate_backend(<PID>);"

# Expected recovery time: Immediate

# After remediation, verify recovery
kubectl get pods -n dark-tower -l app=gc-service
gc $GC/ready
gc $GC/metrics | grep gc_db_queries_total
```

**Escalation**: If database is unresponsive for >5 minutes, page Database Team immediately.

---

### Scenario 2: High Latency / Slow Responses

**Alert**: `GCHighLatency`, `GCHighJoinLatency`
**Severity**: Critical
**Runbook Section**: `#scenario-2-high-latency--slow-responses`

**Symptoms**:
- Alert: p95 HTTP latency >200ms for >5 minutes
- Timeouts (30s timeout per ADR-0012)
- Slow meeting joins
- Metrics: `gc_http_request_duration_seconds` histogram skewed right

**Diagnosis**:

```bash
# 1. Check current latency metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_http_request_duration_seconds
kill %1

# 2. Check latency by endpoint (identify slow endpoints)
# In Prometheus:
histogram_quantile(0.95, sum by(endpoint, le) (rate(gc_http_request_duration_seconds_bucket[5m])))

# 3. Check database query performance
histogram_quantile(0.95, sum by(operation, le) (rate(gc_db_query_duration_seconds_bucket[5m])))

# 4. Check MC assignment latency (is MC assignment the bottleneck?)
#    DILUTED since R-6: unfiltered p95 over a bimodal histogram — fast reuse joins vs
#    slow new assignments, no separating label. A healthy p95 here does NOT rule MC
#    assignment out as the bottleneck. Use 4b for the new-assignment path.
histogram_quantile(0.95, sum by(le) (rate(gc_mc_assignment_duration_seconds_bucket[5m])))

# 4b. New-assignment path, undiluted. Both of these are new-assignment-only, so neither
#     is washed out by reuse joins: MH selection (R-6 made it new-assignment-only) and
#     the assign_meeting_with_mh RPC (only ever sent on a new assignment).
histogram_quantile(0.95, sum by(le) (rate(gc_mh_selection_duration_seconds_bucket[5m])))
histogram_quantile(0.95, sum by(le) (rate(gc_grpc_mc_call_duration_seconds_bucket{method="assign_meeting_with_mh"}[5m])))

# 5. Check token refresh latency (is AC the bottleneck?)
histogram_quantile(0.95, sum by(le) (rate(gc_token_refresh_duration_seconds_bucket[5m])))

# 6. Check pod resource utilization
kubectl top pods -n dark-tower -l app=gc-service

# 7. Check for slow queries in logs
kubectl logs -n dark-tower -l app=gc-service --tail=1000 | grep -E "duration_ms|slow"
```

Step 4b decomposes the new-assignment path rather than replacing step 4's number: MH selection and the MC RPC are its two expensive segments, and step 3's `gc_db_query_duration_seconds` covers the final atomic write. Their sum is **not** identical to `gc_mc_assignment_duration_seconds` on the new path — it excludes the candidate-MC query and retry-loop overhead — so treat 4b as "is either expensive segment slow?", not as a drop-in for step 4. Analysis: `docs/observability/metrics/gc-service.md` "Population note (R-6)".

**Common Root Causes**:

1. **Database Query Slow**: Unoptimized queries, missing indexes
   - Check: `gc_db_query_duration_seconds{operation="select"}` p99
   - Fix: Database team investigates slow queries, adds indexes

2. **MC Assignment Slow**: MC selection or gRPC calls slow
   - Check: `gc_mc_assignment_duration_seconds` p95 — diluted since R-6, see Diagnosis step 4 before trusting a healthy value
   - Fix: see Remediation Scenario C below and Scenario 3's Remediation Scenario A. **MC does not scale by replicas** (scaling makes joins fail); the levers are `MC_MAX_MEETINGS` / `MC_MAX_PARTICIPANTS` or another MC instance. Optimize the MC selection query if the DB is the slow part.

3. **Resource Contention**: Insufficient CPU/memory
   - Check: `kubectl top pods` - CPU/memory at limits
   - Fix: Increase resource requests/limits, scale horizontally

4. **High Request Volume**: Unexpected traffic spike
   - Check: `gc_http_requests_total` rate
   - Fix: Scale horizontally, verify not a DDoS attack

5. **Network Latency**: Pod-to-database or pod-to-MC network slow
   - Check: Ping database/MC from pod, check network metrics
   - Fix: Infrastructure team investigates CNI issues

6. **Token Refresh Slow**: AC responding slowly
   - Check: `gc_token_refresh_duration_seconds` p95
   - Fix: Scale AC service, check AC performance

**Remediation**:

```bash
# Scenario A: CPU Bound (CPU >80%)
# Scale horizontally to distribute load
kubectl scale deployment/gc-service -n dark-tower --replicas=5

# Expected recovery time: 30-60 seconds

# Scenario B: Database Slow Queries
# Identify and kill long-running queries
kubectl exec -it -n dark-tower postgres-0 -- psql -c "SELECT pid, now() - query_start AS duration, query FROM pg_stat_activity WHERE state = 'active' ORDER BY duration DESC LIMIT 10;"

# Kill blocking query
kubectl exec -it -n dark-tower postgres-0 -- psql -c "SELECT pg_terminate_backend(<PID>);"

# Expected recovery time: Immediate

# Scenario C: MC Assignment Slow
# Check MC pod health -- BOTH instances. MC is a pair of singleton Deployments
# (mc-0, mc-1); a symptom on one says nothing about the other, and there is no
# `deployment/mc-service`. See docs/runbooks/mc-incident-response.md
# §MC Topology before running any MC command from here.
kubectl get pods -n dark-tower -l app=mc-service
# Do NOT scale MC -- read the block below first.
# WRONG: kubectl scale deployment/mc-0 --replicas=5
# MC DOES NOT SCALE BY REPLICAS -- scaling makes it WORSE, not better, and the
# arithmetic is why. --replicas=5 gives five pods all labelled instance: mc-0:
#   * the mc-service-0 NodePort selects instance: mc-0, so all five become
#     endpoints and arriving QUIC/UDP connections spread across them;
#   * all five read MC_WEBTRANSPORT_ADVERTISE_ADDRESS from the single
#     mc-0-config, so they advertise an IDENTICAL client-facing URL;
#   * but MC_ID and MC_GRPC_ADVERTISE_ADDRESS are generated PER POD.
# So GC registers five distinct MCs advertising one client URL. GC assigns a
# meeting to one; the NodePort then picks an endpoint independently of that
# assignment. That is a 4-in-5 miss -- roughly 80% join failure for every mc-0
# meeting -- and the miss rate RISES with each replica added. An operator
# reaching for `scale` under load gets the exact opposite of what they expect.
# The ADR-0023 session-binding failure is the symptom; the cause is that
# instance identity is per-pod while the advertise address is per-instance.
# Adding MC capacity means adding an INSTANCE (mc-2: its own ConfigMap,
# Deployment, Service and UDP NodePort), not raising a replica count.
# Shed load instead by capping admission -- see MC_MAX_MEETINGS /
# MC_MAX_PARTICIPANTS in docs/runbooks/mc-deployment.md.

# Expected recovery time: NONE from scaling -- it is not an available lever.
# Capping admission (MC_MAX_MEETINGS / MC_MAX_PARTICIPANTS) is a config.env edit
# plus an apply of the environment root: minutes. The ConfigMap is
# content-addressed, so the apply itself rolls both MC pods (see
# docs/runbooks/mc-deployment.md §Config-failure triage). Adding an mc-2
# instance is a manifest change (ConfigMap + Deployment + Service + Kind port
# mapping) and a deploy -- plan it, do not attempt it mid-incident.

# Scenario D: Token Refresh Slow
# Check AC service health
kubectl get pods -n dark-tower -l app=ac-service
kubectl rollout restart deployment/ac-service -n dark-tower

# Expected recovery time: 1-2 minutes

# Scenario E: Memory Pressure (temporary mitigation)
kubectl delete pod <POD_NAME> -n dark-tower
# Pod will be recreated by deployment

# Expected recovery time: 30 seconds

# Verify recovery
histogram_quantile(0.95, sum by(le) (rate(gc_http_request_duration_seconds_bucket[5m])))
# Should return value < 0.200
```

**Escalation**:
- If database queries are slow (>100ms p99), escalate to Database Team
- If CPU/memory issues persist after scaling, escalate to Infrastructure Team
- If appears to be attack, escalate to Security Team

---

### Scenario 3: MC Assignment Failures

**Alert**: `GCMCAssignmentFailures`, `GCMCAssignmentSlow`
**Severity**: Critical (failures >5%) / Warning (latency >20ms — reliable only below ~20 mean participants per meeting; see Symptoms)
**Runbook Section**: `#scenario-3-mc-assignment-failures`

**Symptoms**:
- MC assignment failure rate >5%
- MC assignment p95 latency >20ms — **reliable only below ~20 mean participants per meeting.** Since R-6 the reuse path is much faster and carries no distinguishing label, so above that size new-assignment slowness sits below the p95 cut and `GCMCAssignmentSlow` will not fire. Triage the undiluted failure-rate signals first (`GCMCAssignmentFailures`, `GCHighJoinFailureRate`). Analysis: `docs/observability/metrics/gc-service.md` "Population note (R-6)".
- Users unable to join meetings (stuck on "Joining..." screen)
- Logs: `MC assignment failed`, `No healthy MCs available`, `MC rejected assignment`

**MH pool empty — new meetings fail, existing meetings keep joining (R-6)**:
- **Signature**: joins into brand-new meetings fail with 503 `No media handlers available in this region`, while joins into meetings that already have a healthy MC assignment keep succeeding — same region, same moment. This partial pattern is expected, not a stranger fault: a join into an assigned meeting reuses the meeting's MC and performs no MH selection, so only a new meeting depends on the live MH pool. "MH pool empty" means every MH in the region is draining, dead or at its ceiling; an MH rollout does not cause it (`mh.sh upgrade` starts each new MH before draining the old one), so read it as [`mh-incident-response.md` Scenario 1](mh-incident-response.md#scenario-1-complete-service-outage). **Since story 2 task 8 there is another cause: every MH in the region is at its egress stream ceiling.** MH now reports its real installed egress streams as `current_streams`, so GC excludes a handler at its advertised `max_streams` even when it is healthy. Compare `mh_media_egress_edges` with `mh_media_egress_stream_ceiling` per MH instance: equal values with no live meetings behind them are the ratchet (streams held by meetings whose MC never completed `EndMeeting` — MC calls it for every meeting it ends as of story 2 task 12, so what remains is an MC crash, a kill mid-teardown, a failed release or a rollback to a build without teardown), and the interim recovery is restarting the pod whose `mh_media_egress_edges` sits at its own ceiling, one pod at a time. The procedure is in [`mh-incident-response.md` Scenario 18](mh-incident-response.md#scenario-18-media-egress-budget-exhaustion) Arm B. Replacing every MH at once maximises this 503 window. The mechanism is in `docs/observability/metrics/mh-service.md` §Egress Admission Metrics ("The ratchet") and is not restated here.
- **Distinguishing query**: `gc_mh_selections_total{status="error"}` rising while `gc_mc_assignments_total{status="success"}` stays healthy. `gc_mh_selections_total{status="error"}` is the empty-pool case and, since R-6, can only come from a new meeting.
- **Design, not a bug**: the reuse path deliberately waves a sticky join through without re-checking the MH pool or the per-handler stream ceiling (R-19 enforcement at GC is soft and new-meeting-only), because the meeting's handler SET is MC's own, installed when the meeting is created and never re-read on a join, and every joiner is offered its registered members (ADR-0039 §3/§4; MC routes each pair through a handler both are connected to) — a re-check could only fail the join, never change the set. Over-ceiling growth is bounded by MH admission, the hard backstop. A participant who joins a meeting whose handler is gone gets a 200 from GC but no media; the fix is restoring the MH, not anything in GC.

**A meeting id that ended keeps failing, or one meeting splits across two MCs (story 2 task 12; fenced 2026-11-15)**:
- **How meeting end reaches GC now**: when a meeting's last participant leaves (or nobody joins within MC's join window), MC releases its media handlers and THEN sends `NotifyMeetingEnded` carrying its `controller_id` and the `assignment_id` GC sent with the assignment. GC ends ONLY the live row naming both (ADR-0010 §3), and the next join for that id is a NEW incarnation (`atomic_assign` revives the ended row with a fresh `assignment_id`). A join that arrives while MC is still tearing down finds the row live, reuses it, and gets `meeting_not_found` from MC — normally for milliseconds, at worst for MC's `teardown_fence_hold_max_seconds` startup field.
- **What GC did with each notify**: `sum by(outcome) (increase(gc_meeting_end_notifications_total[5m]))` (gc-overview "Meeting-Ended Notifies by Outcome"). `ended` is normal; `already_ended` is exactly a re-send of THIS incarnation's notify after its row was ended (benign — MC retries every failure, because a fenced notify can end nothing else); `fenced` means no row of this incarnation exists — a revive or failover replaced it, or it was an orphan whose row never committed — and nothing was ended. The WARN `gc.grpc.notify_meeting_ended` "Meeting-ended notify fenced" names `meeting_id`, `mc_id`, `assignment_id` and `caller_sub`.
- **Stuck `meeting_not_found` on one meeting id**: (a) MC cannot deliver the notify — it retries until GC answers; MC's pending-notify signals and Scenario 20 in `mc-incident-response.md` cover it, and an MC that cannot reach GC also stops heartbeating, so its rows go stale and the next join fails them over. (b) A SUSTAINED `fenced` rate alongside it: assignment rows are committing after MC already ended the meeting — the accept->commit budget (`GC_ASSIGN_COMMIT_BUDGET_MS`) is being breached (look for the `gc.repository.assignments` WARN "accept->commit budget exhausted" and `gc_db_queries_total{operation="atomic_assign",status="error"}`; DB latency or pool exhaustion is the usual cause). Such a row names a live MC that no longer holds the meeting and clears only when that MC stops heartbeating.
- **A split meeting** (participants of one meeting id on two MCs) should no longer arise from a notify: a late notify from the MC a row failed over FROM is `fenced`, and so is an orphan's (a lost assignment race). Liveness, not `health_status`, now governs reuse, failover and the cleanup backstop, so a draining or degraded MC that still heartbeats keeps its meetings. If one is reported, check GC's join-time failover logs (the old MC's heartbeat must have gone stale past `MC_STALENESS_THRESHOLD_SECONDS` while it still held participants — a network partition between MC and GC) and the `fenced` WARN lines for that meeting id. Participants rejoining converge on the current assignment.

**Diagnosis**:

```bash
# 1. Check MC assignment metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_mc_assignment
kill %1

# 2. Identify assignment failure reasons
# In Prometheus:
sum by(rejection_reason) (increase(gc_mc_assignments_total{status!="success"}[5m]))

# 3. Check MC pod availability
kubectl get pods -n dark-tower -l app=mc-service

# 4. Check MC registrations in database
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT id, region, capacity, current_sessions, last_heartbeat FROM meeting_controllers WHERE last_heartbeat > NOW() - INTERVAL '30 seconds' ORDER BY last_heartbeat DESC;"

# 5. Check GC→MC gRPC connectivity
kubectl exec -it deployment/gc-service -n dark-tower -- grpcurl -plaintext mc-service.dark-tower.svc.cluster.local:9090 list

# 6. Check GC logs for assignment errors
kubectl logs -n dark-tower -l app=gc-service --tail=100 | grep "mc_assignment"

# 7. Check MC logs for rejections
kubectl logs -n dark-tower -l app=mc-service --tail=100 | grep -i "reject\|capacity\|assignment"
```

<!-- ANCHOR (DRY): rejection_reason values are defined by the terminal match in
     crates/gc-service/src/services/mc_assignment.rs (source of truth). Mirrors — edit
     in lockstep: this legend, docs/observability/metrics/gc-service.md (:74 + cardinality
     table), and docs/observability/alerts.md GCMCAssignmentFailures response. -->
**Common Rejection Reasons** (`rejection_reason` on `gc_mc_assignments_total`; break these down with step 2 above):
- `at_capacity`: MC has reached max concurrent sessions
- `draining`: MC is in graceful shutdown
- `unhealthy`: MC failed health check
- `invalid_request`: GC sent a malformed `AssignMeetingWithMh` (empty MH selection, or an MH with an
  empty `grpc_endpoint`). A **GC-side contract violation, not a fleet health problem** — see the
  invalid_request remediation below; **do NOT scale the MC fleet**.
- `no_mcs_available`: no MC accepted — pool empty **or** all candidates unreachable; check GC logs to
  tell which (see Scenario D).
- `unspecified`: MC returned a reason this GC doesn't recognize; typically a newer MC talking to an
  older GC — finish the GC rollout.
- `commit_budget_exceeded` (`status="error"`): an MC accepted, but GC could not commit the
  assignment row within `GC_ASSIGN_COMMIT_BUDGET_MS` on the last attempt (DB latency or pool
  exhaustion; the accepting MC holds a harmless orphan). **Not an MC fleet problem — do not scale
  MCs**; check GC→database latency and `gc_db_queries_total{operation="atomic_assign",status="error"}`
  (`gc.repository.assignments` WARN "accept->commit budget exhausted" names the meeting).
- `none`: success path.

> **Note**: `rpc_failed` is **not currently emitted** — an all-RPC-failed exhaustion surfaces as
> `no_mcs_available` (see Scenario D and `docs/TODO.md` §Observability Debt).

**Remediation**:

```bash
# Scenario A: No Healthy MCs (all at_capacity or unhealthy)
# MC has NO horizontal-scale option, so "scale up MC" is not an available move.
# at_capacity is a LIVE concurrency limit (since the MC live-meeting admission
# fix; before it, a lifetime total). First check: mc_meetings_active against
# mc_meetings_limit per MC (MC Overview "Admission saturation"), and that
# meeting_controllers.current_meetings here tracks mc_meetings_active -- before
# that fix every MC heartbeat reported 0 meetings, so GC's load-ratio placement
# and its current_meetings < max_meetings filter were blind; they work now.
# See docs/runbooks/mc-incident-response.md Scenario 32.
# If the MCs are UNHEALTHY, fix them (see docs/runbooks/mc-incident-response.md).
# If they are genuinely AT CAPACITY, the levers are: raise MC_MAX_MEETINGS /
# MC_MAX_PARTICIPANTS (ConfigMap edit + roll), or add an mc-2 instance (manifest
# change + deploy -- plan it, do not attempt it mid-incident).
# WRONG: kubectl scale deployment/mc-0 --replicas=5
# MC DOES NOT SCALE BY REPLICAS -- scaling makes it WORSE, not better, and the
# arithmetic is why. --replicas=5 gives five pods all labelled instance: mc-0:
#   * the mc-service-0 NodePort selects instance: mc-0, so all five become
#     endpoints and arriving QUIC/UDP connections spread across them;
#   * all five read MC_WEBTRANSPORT_ADVERTISE_ADDRESS from the single
#     mc-0-config, so they advertise an IDENTICAL client-facing URL;
#   * but MC_ID and MC_GRPC_ADVERTISE_ADDRESS are generated PER POD.
# So GC registers five distinct MCs advertising one client URL. GC assigns a
# meeting to one; the NodePort then picks an endpoint independently of that
# assignment. That is a 4-in-5 miss -- roughly 80% join failure for every mc-0
# meeting -- and the miss rate RISES with each replica added. An operator
# reaching for `scale` under load gets the exact opposite of what they expect.
# The ADR-0023 session-binding failure is the symptom; the cause is that
# instance identity is per-pod while the advertise address is per-instance.
# Adding MC capacity means adding an INSTANCE (mc-2: its own ConfigMap,
# Deployment, Service and UDP NodePort), not raising a replica count.
# Shed load instead by capping admission -- see MC_MAX_MEETINGS /
# MC_MAX_PARTICIPANTS in docs/runbooks/mc-deployment.md.

# Expected recovery time: NONE from scaling -- it is not an available lever.
# Capping admission (MC_MAX_MEETINGS / MC_MAX_PARTICIPANTS) is a config.env edit
# plus an apply of the environment root: minutes. The ConfigMap is
# content-addressed, so the apply itself rolls both MC pods (see
# docs/runbooks/mc-deployment.md §Config-failure triage). Adding an mc-2
# instance is a manifest change (ConfigMap + Deployment + Service + Kind port
# mapping) and a deploy -- plan it, do not attempt it mid-incident.

# Scenario B: MC Pods Down or CrashLoopBackOff
# Check crash reason
kubectl describe pod <MC_POD_NAME> -n dark-tower
kubectl logs <MC_POD_NAME> -n dark-tower --previous

# Force restart
kubectl delete pod <MC_POD_NAME> -n dark-tower

# Expected recovery time: 30-60 seconds

# Scenario C: MC Heartbeats Failing (stale last_heartbeat)
# NOTE: MC does NOT talk to Postgres and has no DATABASE_URL -- its state store
# is Redis, and GC owns the meeting_controllers table that carries
# last_heartbeat. The MC runtime image is distroless with no psql. A
# `psql` exec against an MC pod therefore fails for three independent reasons;
# run the query from GC, which owns both the table and the connection.

# 1. What GC believes about each MC (the authoritative view of last_heartbeat)
kubectl exec -it deployment/gc-service -n dark-tower -- \
  psql $DATABASE_URL -c "SELECT id, status, last_heartbeat FROM meeting_controllers ORDER BY last_heartbeat DESC;"

# 2. What each MC thinks it is doing -- BOTH instances; mc-0 alone is half of MC
kubectl logs deployment/mc-0 -n dark-tower --tail=100 | grep -i "heartbeat\|register"
kubectl logs deployment/mc-1 -n dark-tower --tail=100 | grep -i "heartbeat\|register"

# 3. If MC logs show the heartbeat RPC failing, it is the MC -> GC gRPC path.
#    MC's egress to GC is TCP:50051 (infra/services/mc-service/network-policy.yaml).
kubectl get networkpolicy mc-service -n dark-tower -o yaml | grep -A6 50051

# Restart MC to force re-registration -- BOTH instances
kubectl rollout restart deployment/mc-0 deployment/mc-1 -n dark-tower

# Expected recovery time: 60 seconds

# Scenario D: gRPC Call Failures (all MCs unreachable)
# NOTE: RPC failures are NOT currently emitted as rejection_reason="rpc_failed".
# An all-unreachable exhaustion surfaces as no_mcs_available (see TODO
# §Observability Debt). Confirm this is an unreachability case, not a genuinely
# empty pool, via GC logs BEFORE running the checks below:
kubectl logs -n dark-tower -l app=gc-service --tail=200 | grep "MC RPC failed, will retry"

# Check NetworkPolicy allows GC→MC traffic
kubectl get networkpolicy -n dark-tower -o yaml | grep -A20 "mc-service"

# Verify MC service endpoints are populated
kubectl get endpoints mc-service -n dark-tower

# Expected recovery time: Immediate if config fix

# Scenario E: Database Query Slow (MC selection timeout)
# Check for missing index
kubectl exec -it -n dark-tower postgres-0 -- psql -c "EXPLAIN ANALYZE SELECT * FROM meeting_controllers WHERE last_heartbeat > NOW() - INTERVAL '30 seconds';"

# Add index if missing
kubectl exec -it -n dark-tower postgres-0 -- psql -c "CREATE INDEX CONCURRENTLY idx_mc_last_heartbeat ON meeting_controllers (last_heartbeat);"

# Expected recovery time: Immediate after index creation

# Scenario F: Invalid Assignment Request (invalid_request)
# This is a GC-SIDE CONTRACT VIOLATION, not a fleet problem. GC computed a
# malformed AssignMeetingWithMh and MC rejected it; GC fails fast (one MC tried,
# not the whole pool). *** DO NOT scale the MC fleet (do not run Scenario A). ***
# Scaling MCs fixes nothing — every MC rejects the identical request the same way.
#
# Most likely upstream MH selection produced an empty mh_assignments or an
# assignment with an empty grpc_endpoint; CONFIRM from the GC log line before
# escalating (do not assume):
kubectl logs -n dark-tower -l app=gc-service --tail=200 | grep -i "invalid request"
# Then escalate to the GC owner with that log line — the cause is in GC's request
# construction (MH selection), upstream of the MC.
#
# ONE ROOT CAUSE, NOT TWO: because invalid_request returns HTTP 500, a storm of it
# trips GCHighErrorRate / error-budget-burn AND GCMCAssignmentFailures at the same
# time. These are the SAME incident — do not open two investigations.
#
# Expected recovery time: after the GC fix ships (code change, not a scale/restart).

# Verify recovery
sum(rate(gc_mc_assignments_total{status="success"}[5m])) / sum(rate(gc_mc_assignments_total[5m]))
# Should return value > 0.99
```

**Escalation**:
- If MC pods crashing repeatedly, escalate to MC Team
- If database connection failures from MC, escalate to Database Team
- If NetworkPolicy issues, escalate to Infrastructure Team

---

### Scenario 4: Complete Service Outage

**Alert**: `GCDown`, `GCPodRestartingFrequently`
**Severity**: Critical
**Runbook Section**: `#scenario-4-complete-service-outage`

**Symptoms**:
- All GC pods in CrashLoopBackOff or Pending state
- 503 Service Unavailable on all endpoints
- No healthy pods in `kubectl get pods -l app=gc-service`
- Alert: `GCDown` firing

**Diagnosis**:

```bash
# 1. Check pod status
kubectl get pods -n dark-tower -l app=gc-service

# 2. Check pod events
kubectl describe pods -n dark-tower -l app=gc-service

# 3. Check recent logs before crash
kubectl logs -n dark-tower -l app=gc-service --previous --tail=100

# 4. Check deployment status
kubectl describe deployment gc-service -n dark-tower

# 5. Check resource quotas
kubectl describe resourcequota -n dark-tower

# 6. Check node status
kubectl get nodes
kubectl describe node <node-name>

# 7. Check for recent deployments
kubectl rollout history deployment/gc-service -n dark-tower
```

**Common Root Causes**:

1. **Bad Deployment**: Recent deployment introduced panic/crash
   - Check: Deployment history, recent changes
   - Fix: Rollback to previous version

2. **Out of Memory**: Pods OOMKilled due to memory limits
   - Check: Pod events show "OOMKilled"
   - Fix: Increase memory limits, investigate memory leak

3. **Missing Secret**: Required secret deleted or corrupted
   - Check: `kubectl get secret -n dark-tower postgres-secret gc-service-internal-tls` (GC has no Secret of its own: the database credential is `postgres-secret`, the certificate is cert-manager's, and its AC credential is its service account token)
   - Fix: Restore `postgres-secret`; cert-manager re-issues the certificate

4. **Missing ConfigMap**: Required ConfigMap deleted
   - Check: `kubectl describe pod -n dark-tower -l app=gc-service` (the pod shows `CreateContainerConfigError` naming the missing ConfigMap). The ConfigMap's name is content-hash-suffixed (`gc-service-config-<hash>`), so `kubectl get configmap -n dark-tower -l app=gc-service` lists every generation.
   - Fix: re-apply the environment root, which re-creates the exact generation the pod template references. Or run `kubectl rollout undo deployment/gc-service -n dark-tower` if the reference itself is the regression.

5. **ImagePullBackOff**: Cannot pull container image
   - Check: Pod events show image pull errors
   - Fix: Verify image registry credentials, image exists

6. **Node Failure**: All nodes where pods were scheduled failed
   - Check: `kubectl get nodes` - nodes NotReady
   - Fix: Infrastructure team handles node recovery

7. **Database Unavailable**: Cannot connect to database at startup
   - Check: Database connectivity
   - Fix: See Scenario 1

8. **AC Service Unavailable**: Cannot fetch JWKS at startup
   - Check: AC service health
   - Fix: See Scenario 7

**Remediation**:

```bash
# Option 1: Rollback deployment to last known good version
kubectl rollout undo deployment/gc-service -n dark-tower
kubectl rollout status deployment/gc-service -n dark-tower

# Expected recovery time: 2-3 minutes

# Option 2: Force reschedule pods
kubectl delete pods -n dark-tower -l app=gc-service
# Deployment will recreate them

# Expected recovery time: 30-60 seconds

# Option 3: Manually scale up from zero (if scaled down accidentally)
kubectl scale deployment/gc-service -n dark-tower --replicas=3

# Expected recovery time: 30-60 seconds

# Option 4: Check and restore missing secrets
kubectl get secret -n dark-tower postgres-secret gc-service-internal-tls
# postgres-secret: recreate from secure backup. The certificate: cert-manager re-issues it.

# Option 5: Bypass resource limits (emergency only)
kubectl patch deployment/gc-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"gc-service","resources":{"limits":{"memory":"1Gi"}}}]}}}}'

# Expected recovery time: 2-3 minutes

# Verify recovery
kubectl get pods -n dark-tower -l app=gc-service
kubectl logs -n dark-tower -l app=gc-service --tail=50
gc $GC/ready
```

**Escalation**:
- If rollback fails, escalate to Engineering Lead immediately
- If node issues, escalate to Infrastructure Team
- If secret/config issues, escalate to Operations Team

---

### Scenario 5: High Error Rate

**Alert**: `GCHighErrorRate`, `GCErrorBudgetBurnRateCritical`, `GCErrorBudgetBurnRateWarning`
**Severity**: Critical
**Runbook Section**: `#scenario-5-high-error-rate`

**Symptoms**:
- Error rate >1% for >5 minutes
- Error budget burning at >10x sustainable rate
- Mix of 4xx and 5xx errors
- Metrics: `gc_http_requests_total{status_code=~"[45].."}` increasing

> **Do not roll back on a `500 ORGANIZATION_NOT_PROVISIONED` spike.** That error is
> data-caused, not code-caused: a valid token naming an organization row GC cannot
> see. A rollback cannot fix it and burns a deploy cycle mid-incident. The trap is
> specific and well-timed — the `org_not_provisioned` series first appears when the
> 2026-08-14 change deploys, so the deploy-correlation heuristic in Step 2 below
> will fire with maximum apparent confidence on the one cause it cannot address.
> Check `gc_meeting_creation_failures_total{error_type="org_not_provisioned"}`
> first; if it is non-zero, go to
> [Scenario 8](#scenario-8-meeting-creation-limit-exhaustion) instead.

**Diagnosis**:

```bash
# 1. Check error rate and breakdown by status code
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_http_requests_total
kill %1

# In Prometheus:
# Overall error rate
sum(rate(gc_http_requests_total{status_code=~"[45].."}[5m])) / sum(rate(gc_http_requests_total[5m]))

# Error breakdown by status code
sum by(status_code) (increase(gc_http_requests_total{status_code=~"[45].."}[5m]))

# Error breakdown by endpoint (now includes guest-token path)
sum by(endpoint, status_code) (increase(gc_http_requests_total{status_code=~"[45].."}[5m]))
# Note: /api/v1/meetings/{code}/guest-token contributes to gc_meeting_join_*
# time series alongside /api/v1/meetings/{code} (since ADR-0032 Step 5,
# 2026-04-27). To distinguish authenticated-vs-guest failures: filter by
# `participant=user|guest` on gc_meeting_join_failures_total, or by `endpoint`
# on gc_http_requests_total, then cross-reference error_type counts.
#
# Note: `error_type=guests_disabled` and `error_type=bad_request` are new label
# values introduced in ADR-0032 Step 5 (2026-04-27). Expect them to first appear
# on error_type-breakdown panels when guest-flow traffic hits production. A new
# time series with no historical baseline does NOT indicate an incident on its
# own — cross-reference with catalog (`docs/observability/metrics/gc-service.md`)
# for the bounded set.

# Error breakdown by participant (user-vs-guest triage)
sum by(participant, error_type) (increase(gc_meeting_join_failures_total[5m]))

# 2. Check error types in metrics
gc $GC/metrics | grep gc_errors_total

# 3. Check logs for error patterns
kubectl logs -n dark-tower -l app=gc-service --tail=200 | grep -i "error\|failed\|panic"

# 4. Check recent deployments
kubectl rollout history deployment/gc-service -n dark-tower

# 5. Check dependency health
ac $AC/ready
# MC is NOT checkable this way: its health port is 8081, and its NetworkPolicy
# admits 8081 from Prometheus only, so a curl from here is DROPPED and times out
# -- which reads as "MC is down" when it may be perfectly healthy. The AC line
# above genuinely works (AC admits 8082 from gc/mc/mh); MC is not symmetric.
# Ask the question a different way:
kubectl get endpoints mc-service -n dark-tower
kubectl get pods -n dark-tower -l app=mc-service
# and, from the operator's machine, per instance:
#   kubectl port-forward -n dark-tower deployment/mc-0 8080:8081 &
#   curl -i --cacert /tmp/dt-ca.pem --connect-to mc-service.dark-tower.svc.cluster.local:8080:localhost:8080 \
#     https://mc-service.dark-tower.svc.cluster.local:8080/ready   # TLS only (ADR-0041); repeat for mc-1
# See docs/runbooks/mc-incident-response.md §MC Topology.
```

**Common Root Causes**:

1. **Bad Deployment**: Code regression in recent deployment
   - Check: Deployment history, error logs for stack traces
   - Fix: Rollback deployment

2. **Database Failures**: Intermittent database connectivity
   - Check: `gc_db_queries_total{status="error"}` rate
   - Fix: See Scenario 1

3. **AC Service Failures**: Token validation or JWKS failures
   - Check: 401 errors on authenticated endpoints
   - Fix: See Scenario 7

4. **MC Assignment Failures**: MC assignment returning errors
   - Check: 503 errors on meeting join endpoints
   - Fix: See Scenario 3

5. **Invalid Requests**: Clients sending malformed requests
   - Check: High 400 error rate, request validation errors in logs
   - Fix: Client-side fix required, document issue

6. **Rate Limiting**: Legitimate traffic triggering rate limits
   - Check: 429 error rate, rate limit metrics
   - Fix: Adjust rate limits or scale service

**Remediation**:

```bash
# Step 1: Identify if it's 4xx or 5xx errors
sum by(status_code) (increase(gc_http_requests_total{status_code=~"[45].."}[5m]))

# If mostly 5xx: Service-side issue
# If mostly 4xx: Likely client-side or invalid requests

# Step 2: For 5xx errors - check for recent deployments
kubectl rollout history deployment/gc-service -n dark-tower

# BEFORE rolling back, rule out ORGANIZATION_NOT_PROVISIONED — see the note below.
sum(increase(gc_meeting_creation_failures_total{error_type="org_not_provisioned"}[15m]))

# If recent deployment correlates with error spike AND the query above is 0:
kubectl rollout undo deployment/gc-service -n dark-tower

# Expected recovery time: 2-3 minutes

# Step 3: For 5xx errors - check dependency health
# Database
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c "SELECT 1"

# AC Service
ac $AC/ready

# MC Service -- NOT checkable by curl from a GC pod. Health is 8081 and MC's
# NetworkPolicy admits it from Prometheus only, so this DROPS and times out,
# reading as "MC is down". The AC line above works; MC is not symmetric.
kubectl get endpoints mc-service -n dark-tower
kubectl get pods -n dark-tower -l app=mc-service
# Per-instance health, from the operator's machine:
#   kubectl port-forward -n dark-tower deployment/mc-0 8080:8081 &
#   curl -i --cacert /tmp/dt-ca.pem --connect-to mc-service.dark-tower.svc.cluster.local:8080:localhost:8080 \
#     https://mc-service.dark-tower.svc.cluster.local:8080/ready   # TLS only (ADR-0041); repeat for mc-1
# See docs/runbooks/mc-incident-response.md §MC Topology.

# Step 4: For 4xx errors - analyze request patterns
# Check logs for validation errors
kubectl logs -n dark-tower -l app=gc-service --tail=200 | grep "400\|validation\|invalid"

# Step 5: Scale up if under load
kubectl scale deployment/gc-service -n dark-tower --replicas=5

# Verify recovery
sum(rate(gc_http_requests_total{status_code=~"[45].."}[5m])) / sum(rate(gc_http_requests_total[5m]))
# Should return value < 0.01
```

**Escalation**:
- If recent deployment is cause, escalate to GC Team for root cause analysis
- If database errors, escalate to Database Team
- If AC/MC errors, escalate to respective teams
- If appears to be attack, escalate to Security Team

---

### Scenario 6: Resource Pressure

**Alert**: `GCHighMemory`, `GCHighCPU`
**Severity**: Warning
**Runbook Section**: `#scenario-6-resource-pressure`

**Symptoms**:
- Memory usage >85% for >10 minutes
- CPU usage >80% for >5 minutes
- Increased latency (secondary symptom)
- Pod OOMKilled events (if limit reached)

**Diagnosis**:

```bash
# 1. Check current resource usage
kubectl top pods -n dark-tower -l app=gc-service

# 2. Check resource limits
kubectl describe deployment gc-service -n dark-tower | grep -A 10 "Limits:"

# 3. Check for OOMKilled events
kubectl get events -n dark-tower --field-selector involvedObject.kind=Pod | grep -i "oom\|killed"

# 4. Check memory usage trend in Prometheus
container_memory_working_set_bytes{pod=~"gc-service-.*"}
container_spec_memory_limit_bytes{pod=~"gc-service-.*"}

# 5. Check CPU usage trend
rate(container_cpu_usage_seconds_total{pod=~"gc-service-.*"}[5m])

# 6. Check request rate (is load increasing?)
sum(increase(gc_http_requests_total[5m]))

# 7. Check for memory leaks (memory continuously growing)
# Look at memory over last 24h - if steadily increasing, may be leak
```

**Common Root Causes**:

1. **Traffic Spike**: Legitimate traffic increase
   - Check: Request rate increasing
   - Fix: Scale horizontally

2. **Memory Leak**: Memory continuously growing (rare in Rust)
   - Check: Memory usage over time, never decreasing
   - Fix: Investigate with profiling, restart pods as temporary fix

3. **Insufficient Limits**: Resource limits too low for workload
   - Check: Consistent high utilization even at normal load
   - Fix: Increase resource limits

4. **Slow Queries**: Database queries holding connections
   - Check: High connection pool usage, slow queries
   - Fix: Optimize queries, kill long-running queries

5. **Goroutine/Task Leak**: Async tasks not completing
   - Check: Increasing number of active tasks (if metric available)
   - Fix: Investigate task lifecycle, restart pods

**Remediation**:

```bash
# Option 1: Scale horizontally to distribute load
kubectl scale deployment/gc-service -n dark-tower --replicas=5

# Expected recovery time: 30-60 seconds

# Option 2: Increase resource limits
kubectl patch deployment/gc-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"gc-service","resources":{"limits":{"cpu":"2000m","memory":"1Gi"},"requests":{"cpu":"500m","memory":"512Mi"}}}]}}}}'

# Expected recovery time: 2-3 minutes (rolling update)

# Option 3: Restart pods (temporary fix for memory issues)
kubectl rollout restart deployment/gc-service -n dark-tower

# Expected recovery time: 2-3 minutes

# Option 4: Delete specific high-memory pod (if one pod affected)
kubectl delete pod <POD_NAME> -n dark-tower

# Expected recovery time: 30 seconds

# Verify recovery
kubectl top pods -n dark-tower -l app=gc-service
# CPU should be <70%, memory should be <70%
```

**Escalation**:
- If memory leak suspected, escalate to GC Team for profiling
- If infrastructure resource constraints, escalate to Infrastructure Team
- If traffic spike is attack, escalate to Security Team

---

### Scenario 7: Token Refresh Failures

**Alert**: `GCTokenRefreshFailures`
**Severity**: Warning
**Runbook Section**: `#scenario-7-token-refresh-failures`

**Symptoms**:
- Token refresh failure rate >10% for >5 minutes
- GC → MC/MH calls failing with 401
- Logs: `TokenManager: Failed to refresh token`
- Metrics: `gc_token_refresh_total{status="error"}` increasing

**Diagnosis**:

```bash
# 1. Check token refresh metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_token_refresh
kill %1

# 2. Check TokenManager logs
kubectl logs deployment/gc-service -n dark-tower --tail=100 | grep -i "token"

# 3. Check AC service health
kubectl get pods -n dark-tower -l app=ac-service
ac $AC/ready

# 4. Test the token endpoint as GC
# Obtain a token the way gc-service does (from a machine with cluster access; `ac` is the
# helper at the top of this runbook). One recipient per token (ADR-0041): GC holds one for MCs and one for AC — repeat with scope internal:meeting-token.
SA_TOKEN=$(kubectl create token gc-service -n dark-tower --audience ac-service)
ac -i -X POST $AC/api/v1/auth/service/token -H 'Content-Type: application/json' \
  -d "{\"grantType\":\"client_credentials\",\"clientAssertionType\":\"urn:ietf:params:oauth:client-assertion-type:jwt-bearer\",\"clientAssertion\":\"$SA_TOKEN\",\"scope\":\"service.write.mc\"}"
# 200: the path works end to end. 401: see ac-service-incident-response.md
# "Service account authentication". 503: AC cannot reach the cluster's TokenReview API.

# 5. Check AC logs for rejection reasons
kubectl logs deployment/ac-service -n dark-tower --tail=100 | grep -i "rejected\|invalid\|failed"

# 6. Verify GC's identity: the pod's ServiceAccount, and the subject AC has for GC
kubectl get deployment gc-service -n dark-tower -o jsonpath='{.spec.template.spec.serviceAccountName}{"\n"}'
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT client_id, subject, is_active FROM service_credentials WHERE client_id = 'global-controller';"
# subject must be system:serviceaccount:dark-tower:<that ServiceAccount>
```

**Common Root Causes**:

1. **AC Service Down**: AC not running or not healthy
   - Check: `kubectl get pods -l app=ac-service`
   - Fix: Scale/restart AC service

2. **Identity refused**: GC's service account token is not accepted (GC holds no client secret, ADR-0041)
   - Check: Token request returns 401; AC's `ac_client_assertions_total{outcome}` names why
   - Fix: `ac-service-incident-response.md`, "Service account authentication"

2a. **AC cannot review tokens**: token request returns 503
   - Check: alert `ACClientAssertionReviewUnavailable`
   - Fix: same runbook section (API server reachability, AC's RBAC)

3. **Network Connectivity**: Cannot reach AC token endpoint
   - Check: NetworkPolicy, service endpoints
   - Fix: Adjust NetworkPolicy

4. **AC Rate Limiting**: AC rate limiting GC token requests
   - Check: AC logs for rate limit rejections
   - Fix: Adjust rate limits or reduce refresh frequency

5. **Clock Skew**: JWT validation failing due to time mismatch
   - Check: Compare times on GC and AC pods
   - Fix: Verify NTP, restart pods

**Remediation**:

```bash
# Option 1: Restart AC service if unhealthy
kubectl get pods -n dark-tower -l app=ac-service
kubectl rollout restart deployment/ac-service -n dark-tower

# Expected recovery time: 1-2 minutes

# Option 2: There is no GC credential to fix by hand: the kubelet issues and
# rotates GC's service account token. If AC's record names the wrong subject,
# correct the record (step 6 above shows both sides).

# Option 3: Verify AC client registration
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT client_id, is_active FROM service_credentials WHERE client_id = 'global-controller';"

# If not found or inactive, create/activate (requires admin access)

# Option 4: Check and fix NetworkPolicy
kubectl get networkpolicy -n dark-tower
kubectl describe networkpolicy gc-service -n dark-tower

# Ensure egress to ac-service:8082 is allowed

# Verify recovery
gc $GC/metrics | grep 'gc_token_refresh_total{status="success"}'
# Should be incrementing
```

**Escalation**:
- If AC service issue, escalate to AC Team
- If credentials compromised, escalate to Security Team
- If NetworkPolicy issue, escalate to Infrastructure Team

---

### Scenario 8: Meeting Creation Limit Exhaustion

**Alert**: `GCMeetingCreationFailureRate`, `GCMeetingCreationOrgStateInvalid`
**Severity**: Warning
**Runbook Section**: `#scenario-8-meeting-creation-limit-exhaustion`

> **Section title retained deliberately.** Since 2026-08-14 this scenario covers
> three distinct refusal causes, only one of which is limit exhaustion. The
> heading is unchanged because both alert rules bind their `runbook_url` to the
> `#scenario-8-meeting-creation-limit-exhaustion` anchor — this is anchor
> stability, not stale prose.

**Symptoms**:
- 403 or 500 responses on `POST /api/v1/meetings`
- Users unable to create new meetings despite valid authentication
- Metrics: `gc_meeting_creation_failures_total` spiking on one of the three
  organization-refusal values below

**Which cause fired.** Creation refusals split three ways. Match on the response
`error.code` or the metric `error_type` — never on the message prose:

| `error_type` | HTTP | `error.code` | Log message (verbatim) |
|---|---|---|---|
| `org_limit` | 403 | `ORGANIZATION_MEETING_LIMIT_EXCEEDED` | `Meeting creation refused: organization concurrent-meeting limit reached` |
| `org_inactive` | 403 | `ORGANIZATION_INACTIVE` | `Meeting creation refused: organization is not active` |
| `org_not_provisioned` | 500 | `ORGANIZATION_NOT_PROVISIONED` | `Meeting creation refused: organization referenced by a valid token does not exist` |

> **`error_type="forbidden"` did not disappear — it changed meaning.** It now
> denotes **role denial only** (the caller lacks `user`/`admin`/`org_admin`).
> Before 2026-08-14 it also carried cap exhaustion, so an oncall carrying the old
> association will keep producing confident wrong reads: nothing breaks, the
> selector still matches, and it is simply answering a different question. Cap
> exhaustion is now `org_limit`.

The "Meeting Creation Failures by Type" panel in `gc-overview.json` groups by
`error_type` rather than enumerating values, so it shows all four with no edit
(since present-at-zero, all four series are always drawn; a non-zero value is the
signal, not the presence of a series).

> **`org_inactive` and `org_not_provisioned` are expected to read a permanent
> zero.** A `0` on those series is healthy; *absence* is not — they are
> present-at-zero from process start, so a missing series means a scrape or export
> fault, not calm. Neither state is reachable through any application flow (AC's
> `org_extraction` resolves the org by subdomain filtered on `is_active = true`
> and fails closed, so no token is minted for a missing or inactive org). They are
> reachable only inside the ~1h token TTL after the row changes underneath a
> credential that was already issued.
>
> **`GCMeetingCreationOrgStateInvalid` has no automated exerciser**: it is
> expected never to fire in production, it is not reliably exercised in
> development, and this repository has no alert-rule unit-test harness
> (`validate-alert-rules.sh` checks that rules are *well-formed*, never that they
> *fire*). **The fact that it has never fired is not evidence that it works.** If
> it fires, treat the signal as real and follow the cause table below; do not
> assume a misconfigured rule.
>
> All three values are new as of 2026-08-14 on a metric previously documented as
> carrying six. A series appearing for the first time has no historical baseline,
> so a first occurrence is not on its own an incident — the same caveat as
> Scenario 5's new-label note.

**Diagnosis**:

```bash
# 1. Check meeting creation failure metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_meeting_creation
kill %1

# 2. Check failure rate by error type in Prometheus
sum by(error_type) (increase(gc_meeting_creation_failures_total[5m]))

# 3. Identify the affected organization(s)
#    Every refusal logs a structured `org_id` field — this is where the <ORG_ID>
#    that steps 4-6 need comes from. Before 2026-08-14 the refusal path emitted
#    no log at all, so those steps had no way to obtain it.
kubectl logs -n dark-tower -l app=gc-service --tail=200 | grep "Meeting creation refused"

# 3b. Narrow to one cause (substitute the log message from the table above)
kubectl logs -n dark-tower -l app=gc-service --tail=200 \
  | grep "Meeting creation refused: organization is not active"

# 4. Check active and scheduled meeting counts for the org
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT org_id, COUNT(*) AS active_meetings
   FROM meetings
   WHERE status IN ('scheduled', 'active')
   GROUP BY org_id
   ORDER BY active_meetings DESC
   LIMIT 20;"

# 5. Check the org's concurrent meeting limit
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT org_id, display_name, max_concurrent_meetings
   FROM organizations
   WHERE org_id = '<ORG_ID>';"

# 6. Is the meeting-release sweep running, and what has it released?
#    (Scenario 16.) Step age per replica must be < 3 x interval:
#      max by(instance, step) (time() - gc_cleanup_step_last_success_timestamp_seconds)
#      max(gc_cleanup_interval_seconds)
#    Releases by path (notify | orphaned | unstarted_expired):
#      sum by(path) (increase(gc_meeting_releases_total[1h]))
#    The config bounds in effect:
#      max(gc_meeting_orphan_grace_seconds), max(gc_meeting_unstarted_expiry_seconds),
#      max(gc_meeting_max_schedule_ahead_seconds)

# 7. Which of the org's counted meetings are really running? A counted
#    meeting with a live-MC assignment is NOT stuck and no sweep releases it.
# GC's image is distroless (no psql): query the cluster Postgres directly.
kubectl exec -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT m.meeting_id, m.status, m.created_at, m.scheduled_start_time, m.updated_at,
          EXISTS (SELECT 1 FROM meeting_assignments ma
                  JOIN meeting_controllers mc ON mc.controller_id = ma.meeting_controller_id
                  WHERE ma.meeting_id = m.meeting_id::text AND ma.ended_at IS NULL
                    AND mc.last_heartbeat_at >= NOW() - INTERVAL '30 seconds') AS live_mc
   FROM meetings m
   WHERE m.org_id = '<ORG_ID>' AND m.status IN ('scheduled', 'active')
   ORDER BY m.created_at ASC;"
#    (30 s = MC_STALENESS_THRESHOLD_SECONDS; use the deployed value.)
```

**Common Root Causes**:

1. **Org Hitting Concurrent Meeting Limit**: Count of scheduled + active meetings >= max_concurrent_meetings
   - Check: Active meeting count vs org limit (queries above). Meetings with `live_mc = true` are
     running; the cap is genuinely full.
   - Fix: raise org limit (business approval). Do NOT hand-cancel meetings.

2. **Counted meetings that should already have been released**: GC releases them automatically
   (ADR-0010 §3 meeting release; Scenario 16). An `active` meeting with no live MC is `ended`
   within `GC_MEETING_ORPHAN_GRACE_SECONDS` + interval. A never-joined `scheduled` meeting is
   `cancelled` within `GC_MEETING_UNSTARTED_EXPIRY_SECONDS` + interval of its (clamped)
   scheduled start or creation. A future `scheduled_start_time` legitimately counts until then,
   up to `GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS`.
   - Check: step 6 (is the sweep running? see [Cleanup stalled](#cleanup-stalled)); step 7 (rows
     past their bound with `live_mc = false`).
   - Fix: if the sweep is stalled, fix the sweep (Scenario 16). A row past its bound while the
     sweep is healthy is a GC defect: escalate to GC Team. Do not cancel rows by hand.

3. **Org Limit Misconfigured**: max_concurrent_meetings set too low for org usage
   - Check: Compare org limit to typical concurrent meeting volume
   - Fix: Adjust org limit after business approval

4. **Intentional Resource Exhaustion**: A user or automated process repeatedly creating and abandoning meetings to consume the org's concurrent meeting slots, blocking legitimate users from creating meetings
   - Check: a rising `gc_meeting_releases_total{path="unstarted_expired"}` share; a single
     `created_by_user_id` on many never-joined `scheduled` meetings. Each slot frees itself
     within the unstarted bound (worst case horizon + expiry + interval).
   - Fix: identify the offending user; consider per-user meeting creation rate limits; escalate to Security Team if abuse is confirmed

> **Lock contention, not a refusal.** Create, and a member's re-join of an `ended` meeting,
> serialise on the organization row (`FOR NO KEY UPDATE`). A wait past
> `GC_MEETING_LOCK_TIMEOUT_MS` (or a deadlock) is a retryable `503 RETRY_LATER`, counted as
> `error_type="lock_contention"` on `gc_meeting_creation_failures_total` and
> `gc_meeting_join_failures_total`. It is never `org_limit`. A sustained rate on one org means
> that org is being hammered at its cap. That is intra-tenant only: it slows that org's own
> members.

Causes 1-4 above are all `error_type="org_limit"`. The two organization-state
causes are different problems with different fixes:

5. **`org_inactive`** — the organization row exists with `is_active = false`, and a
   token issued before the flag flipped is still being used.
   - Check: `SELECT org_id, subdomain, is_active FROM organizations WHERE org_id = '<ORG_ID>';`
   - Expect self-clearing within the token TTL (1h), because AC will not mint a
     replacement token for an inactive org.
   - Fix: none at the GC layer. If the deactivation was unintended, restore
     `is_active`; if intended, the errors are correct and will stop on their own.

6. **`org_not_provisioned`** — a validly-signed token names an organization with no
   row. **This one has a duration discriminator, and it decides your next move.**

   *Bounded regime* (self-clearing, ≤1h): the credential outlives the row. AC
   cannot mint replacements, so the rate decays to zero within the token TTL.
   Usually a test-manufactured blip of seconds to minutes — layer-7 exercises these
   paths and provisions a per-run organization.

   *Unbounded regime* (fires indefinitely): AC's row is healthy and AC keeps
   minting valid tokens forever, **behaving correctly throughout**. GC is the side
   that cannot see the row.

   **Discriminator**: still firing beyond ~1h15m (1h TTL + the 15m rate window)
   means the unbounded regime. In that case, in this order:

   1. **The database was reset or restored.** Highest-likelihood cause and the
      cheapest to check. `infra/kind/scripts/deploy.sh` (`seed_test_data`) seeds the dev org with
      no explicit `org_id`, so it takes `DEFAULT gen_random_uuid()` — every volume
      wipe mints a *new* `org_id` while previously-issued tokens still carry the
      old one. Zero manual SQL required; the most routine dev action there is.
      (A restart against a surviving volume is fine: `ON CONFLICT (subdomain) DO
      NOTHING` preserves the existing row. This is specifically a *reset*.)
   2. **GC and AC pointed at different databases.** `ac-service` and `gc-service`
      carry independently-authored `DATABASE_URL` values in separate Secrets, with
      nothing enforcing agreement. Compare both targets — same host, same database
      name — before anything else.
   3. **Restore-from-backup timing**: a restore landing between token issuance and
      token use.
   4. **Out-of-band SQL mutation**: real, but no tooling in this repository deletes
      organizations, so this is the last hypothesis rather than the first.

   Only if all four are clean should you suspect AC's fail-closed filter, and page
   `@auth-controller` at that point — not before.

   Note on the alert's `for: 15m`: it buys debounce and a settle window, but it
   does **not** filter single events. `increase(...[1h]) > 0` stays true for an
   hour after one occurrence, so a fired alert implies *at least* one event, not
   several. Sizing the incident on the wrong reading is a real failure mode here.

**Remediation**:

> **Check which cause fired before running anything below.** This scenario serves
> three causes; the command that follows remediates **only** `org_limit`. It is a
> `psql` write issued against the cluster Postgres (`kubectl exec ... postgres-0 -- psql`), and it
> cannot fix an organization row GC cannot see.
>
> - **`org_inactive`** — do **not** run these. Nothing about meetings or caps is
>   involved. Establish whether the deactivation was intended; if it was not, the
>   remedy is restoring `is_active` on the organization row. If it was intended,
>   the errors are correct and stop on their own within the token TTL.
> - **`org_not_provisioned`** — do **not** run these, **and do not write to any
>   database until you have confirmed which database `$DATABASE_URL` resolves to.**
>   The second-ranked cause for this error *is* "GC and AC are pointed at different
>   databases," so an operator working it is by definition uncertain of the target,
>   and the write below goes to the cluster Postgres, which may not be the database GC's
>   `DATABASE_URL` names. The remedy lives in
>   Diagnosis: reconcile the two `DATABASE_URL` values, or address the database
>   reset/restore. Nothing here.
>
> This is the Scenario 5 rollback trap one step further down — the wrong
> *remediation* rather than the wrong *diagnosis* — and the more expensive of the
> two, because a rollback is recoverable and an `UPDATE` against the wrong database
> may not be.

**Remediation for `org_limit` (capacity exhaustion) only:**

Stale meetings are released automatically. There is no manual "cancel orphaned meetings"
step any more. First confirm the sweep is running and inside its bounds (Diagnosis step 6,
Scenario 16). If it is stalled, fix that ([Cleanup stalled](#cleanup-stalled)) and the backlog
clears in LIMIT-sized batches over the next ticks.

```bash
# Raise org concurrent meeting limit (requires business approval)
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "UPDATE organizations
   SET max_concurrent_meetings = <NEW_LIMIT>, updated_at = NOW()
   WHERE org_id = '<ORG_ID>';"

# Expected recovery time: Immediate after limit change or meeting cleanup

# Verify recovery - meeting creation should succeed
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep 'gc_meeting_creation_failures_total'
kill %1
# org_limit error_type rate should drop to 0.
# NOT forbidden — that is role denial and was never going to move here, so
# watching it confirms recovery whether or not the remediation worked.
```

**Escalation**:
- If multiple orgs affected simultaneously, escalate to GC Team for systemic investigation
- If counted meetings stay past their release bound while the sweep is healthy, escalate to GC Team (meeting lifecycle defect)
- If limit changes require business approval, escalate to Product/Business team
- If intentional resource exhaustion suspected (single user creating many abandoned meetings), escalate to Security Team

---

### Scenario 9: Meeting Code Collision

**Alert**: `GCMeetingCreationFailureRate` (elevated error rate may indicate collisions)
**Severity**: Warning → Critical if persistent
**Runbook Section**: `#scenario-9-meeting-code-collision`

> **Important**: Meeting codes use 12 base62 characters with 72-bit CSPRNG entropy and a database unique constraint with 3 retry attempts. Code collisions are extremely unlikely under normal operation. If this scenario occurs, it warrants serious investigation — it may indicate a CSPRNG failure, database corruption, or an extraordinary creation volume anomaly.

**Symptoms**:
- 500 Internal Server Error responses on `POST /api/v1/meetings` after retry exhaustion
- Metrics: `gc_meeting_creation_failures_total{error_type="code_collision"}` incrementing
- Logs: `meeting code collision after 3 retries` or `unique constraint violation on meeting_code`
- May co-occur with elevated `gc_meeting_creation_duration_seconds` (retries add latency)

**Diagnosis**:

```bash
# 1. Check code collision metrics
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_meeting_creation
kill %1

# 2. Check collision rate in Prometheus
sum(increase(gc_meeting_creation_failures_total{error_type="code_collision"}[5m]))

# 3. Check logs for collision details
kubectl logs -n dark-tower -l app=gc-service --tail=500 | grep -i "collision\|unique constraint"

# 4. Check total meeting count (high volume increases collision probability)
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT COUNT(*) AS total_meetings FROM meetings;"

# 5. Check meeting creation rate (is there an unusual spike?)
# In Prometheus:
sum(increase(gc_meeting_creation_total[5m]))

# 6. Verify database unique constraint is intact
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT indexname, indexdef
   FROM pg_indexes
   WHERE tablename = 'meetings' AND indexdef LIKE '%meeting_code%';"

# 7. Check for duplicate meeting codes within an org (should be impossible if constraint is intact)
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT org_id, meeting_code, COUNT(*) AS cnt
   FROM meetings
   GROUP BY org_id, meeting_code
   HAVING COUNT(*) > 1;"
```

**Common Root Causes**:

1. **CSPRNG Failure**: `ring::SystemRandom` not producing sufficient entropy
   - Check: Multiple collisions in rapid succession — statistically near-impossible with healthy CSPRNG
   - Fix: Restart pods to reinitialize CSPRNG; if persistent, investigate OS entropy source (`/dev/urandom`)
   - **Security**: Persistent CSPRNG failures should be treated as a potential security incident — a compromised node entropy source could affect all cryptographic operations (JWT signing, token generation, TLS). Escalate to Security Team immediately if collisions persist after pod restart

2. **Extremely High Creation Volume**: Massive spike in meeting creation increasing collision probability
   - Check: Meeting creation rate and total meeting count
   - Fix: Scale service horizontally; collisions should resolve as retries succeed

3. **Database Unique Constraint Corruption**: Constraint dropped or not enforced
   - Check: Verify unique index exists on `meeting_code` column
   - Fix: Recreate unique constraint (requires database team coordination)

4. **Code Generation Bug**: Code generation producing non-uniform or reduced-entropy output
   - Check: Review recent code changes to meeting code generation
   - Fix: Rollback deployment if recent change introduced bug

**Remediation**:

```bash
# Option 1: Restart pods to reinitialize CSPRNG
kubectl rollout restart deployment/gc-service -n dark-tower
kubectl rollout status deployment/gc-service -n dark-tower

# Expected recovery time: 2-3 minutes

# Option 2: Verify and recreate unique constraint (requires Database Team)
# Check if constraint exists
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT conname, contype
   FROM pg_constraint
   WHERE conrelid = 'meetings'::regclass AND contype = 'u';"

# If missing, recreate (Database Team should execute this)
kubectl exec -it -n dark-tower postgres-0 -- psql -c \
  "ALTER TABLE meetings ADD CONSTRAINT meetings_org_code_unique UNIQUE (org_id, meeting_code);"

# Expected recovery time: Immediate after constraint recreation

# Option 3: Rollback if recent deployment introduced code generation bug
kubectl rollout undo deployment/gc-service -n dark-tower
kubectl rollout status deployment/gc-service -n dark-tower

# Expected recovery time: 2-3 minutes

# Verify recovery
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep 'gc_meeting_creation_failures_total'
kill %1
# Rate should drop to 0
```

**Escalation**:
- **Any** code collision occurrence should be reported to GC Team for investigation — this is not expected under normal operation
- If CSPRNG failure suspected, escalate to Security Team immediately — persistent entropy failures may indicate a compromised node and affect all cryptographic operations across services on that node
- If database constraint issues, escalate to Database Team
- If collisions persist after pod restart, escalate to Engineering Lead and Security Team — may require emergency code length increase and node-level investigation

---

### Scenario 10: Telemetry Proxy High Rejection Rate

**Alert**: `GCTelemetryProxyHighRejectionRate`
**Severity**: Warning
**Runbook Section**: `#scenario-10-telemetry-proxy-high-rejection-rate`

**Symptoms**:
- Rejection rate above 10% of telemetry ingest for 10+ minutes
- Metrics: `gc_telemetry_ingest_total{status=~"rejected_.*|error"}` elevated relative to total ingest
- Client telemetry (browser metrics/traces) partially or fully missing from the collector
- Possible client-side console errors on `POST /api/v1/telemetry/v1/{metrics,traces}` (413/429/400/415/502/503)

**Diagnosis**:

```bash
# 1. FIRST: split fault direction on the telemetry counter's own status values
# In Prometheus:
sum by(status) (rate(gc_telemetry_ingest_total{status=~"rejected_.*|error"}[10m]))
#   rejected_size / rejected_rate dominating -> CLIENT fault (broken or abusive client) -> continue here
#   error dominating -> could be client fault (400/415) OR collector fault (502/503) -> step 2
#   If collector fault confirmed in step 2 -> treat as a server-side error condition;
#   follow Scenario 5 (High Error Rate) practices for the forwarding path

# 2. Split the aggregated `error` status via paired HTTP status codes.
# The telemetry routes have their own endpoint values; endpoint="/other" now
# holds only genuinely unrecognized paths (404s, scanners, typos) — telemetry,
# /ready and all routed paths are labelled individually.
sum by(status_code) (rate(gc_http_requests_total{endpoint=~"/api/v1/telemetry/v1/(metrics|traces)", status_code=~"400|413|415|429|502|503"}[10m]))
#   400/415 -> client sending malformed OTLP or wrong Content-Type (bad SDK rollout?)
#   502/503 -> collector unreachable or telemetry disabled -> collector path, step 5

# 3. Confirm via GC logs (authoritative, not conflated)
kubectl logs -n dark-tower -l app=gc-service --tail=500 | grep -i "telemetry"

# 4. If rejected_rate dominates: check rate-limit rejections by reason
# In Prometheus:
sum by(reason) (rate(gc_telemetry_rate_limited_total[10m]))
# per_user -> one or few users hammering (client retry loop? abuse?) — check logs for user context

# 5. If 502/503: check collector health and GC->collector connectivity
kubectl get pods -n dark-tower -l app=otel-collector
kubectl logs -n dark-tower -l app=otel-collector --tail=100

# 6. Check payload sizes if rejected_size dominates (oversize client batches)
# In Prometheus:
histogram_quantile(0.99, sum by(payload_kind, le) (rate(gc_telemetry_payload_bytes_bucket[10m])))
# NOTE: bodies above 2x the configured max are rejected PRE-handler (DoS backstop)
# and appear only as gc_http 413s (step 2), never on the telemetry counter.
```

**Common Root Causes**:

1. **Bad client/SDK rollout**: a web-app or SDK deploy started sending oversized batches, malformed OTLP, or wrong Content-Type
   - Check: correlate rejection onset with web-app/SDK deploy timeline; 400/415 in step 2
   - Fix: roll back the client release; escalate to Client/Web-App Team

2. **Client retry loop hitting the rate limit**: a client bug retrying failed sends without backoff, tripping `per_user` limits
   - Check: `gc_telemetry_rate_limited_total{reason="per_user"}` in step 4; GC logs for repeated users
   - Fix: client-side fix (backoff); consider temporarily raising `telemetry_proxy_rate_limit_per_minute` only if legitimate traffic is being dropped

3. **Collector path failing (502/503)**: OTel collector down, unreachable, or telemetry disabled in config
   - Check: step 5; `error` status + 502/503 in step 2
   - Fix: restore collector (see infra runbooks); if intentional (telemetry disabled), silence the alert for the maintenance window

4. **Abusive/oversize sender**: a single origin pushing large payloads (rejected_size) — possible probing
   - Check: step 6 payload p99 vs the 256 KiB bucket ceiling; GC logs for user context
   - Fix: rate-limit or block at ingress; escalate to Security Team if abuse suspected

**Remediation**:

```bash
# Option 1: Roll back a bad client release (Client/Web-App Team executes)
# Expected recovery time: minutes after rollout completes; rejection rate drops as clients reload

# Option 2: Restore the collector path
kubectl rollout restart deployment/otel-collector -n dark-tower
kubectl rollout status deployment/otel-collector -n dark-tower
# Expected recovery time: 1-2 minutes; error-status rate drops immediately after

# Verify recovery — rejection share should fall back under 10%
# In Prometheus:
sum(rate(gc_telemetry_ingest_total{status=~"rejected_.*|error"}[10m]))
  / sum(rate(gc_telemetry_ingest_total[10m]))
```

**Escalation**:
- If rejections correlate with a client release, escalate to Client/Web-App Team for rollback
- If collector infrastructure is down, escalate to Infrastructure/SRE
- If abuse suspected (rate-limit or oversize probing from few users), escalate to Security Team
- If rejection taxonomy looks wrong (e.g., legitimate payloads rejected as oversize), escalate to GC Team

---

### Scenario 11: Telemetry Ingest Silent

**Alert**: `GCTelemetryProxySilent`
**Severity**: Page
**Runbook Section**: `#scenario-11-telemetry-ingest-silent`

> **Why this pages**: total loss of client-side observability, and possibly the
> leading indicator of client-facing breakage (CORS, ingress, auth) that the
> server cannot otherwise see. Expected detection delay is ~20 minutes for the
> flat-counter shape (15m rate window + 5m for clause).

> **Auto-resolve is NOT recovery**: after ~1h15m of continuous silence the 1h
> baseline window drains and the alert resolves on its own while ingest may
> still be dead. Before closing any incident, verify
> `sum(rate(gc_telemetry_ingest_total[15m])) > 0`.

**Symptoms**:
- No `gc_telemetry_ingest_total` events for 15+ minutes despite traffic in the prior hour
- Telemetry Ingest dashboard row flat or empty
- Client dashboards fed by the collector stop updating

**Diagnosis**:

```bash
# 1. FIRST: is this user-impacting? Check user-facing traffic and error rate.
# In Prometheus:
sum(rate(gc_http_requests_total[5m]))
sum(rate(gc_http_requests_total{status_code=~"[45].."}[5m])) / sum(rate(gc_http_requests_total[5m]))
#   ALL GC traffic near-zero -> whole-service problem -> go to Scenario 4 (Complete Service Outage)
#   Traffic normal, only telemetry silent -> telemetry-scoped, continue here

# 2. Check CORS preflight outcomes — a CORS misconfiguration blocks browser
# telemetry (and possibly all browser API calls) before requests reach handlers
# In Prometheus:
sum by(origin_class, status) (rate(gc_cors_preflight_total[15m]))
#   denied/403 spiking -> CORS misconfig or unexpected origin -> check GC config
#   (denied-preflight warn logs carry the structured requested_origin field)

# 3. Which silence shape fired? Run the two alert branches separately.
# Flat shape (pod alive, traffic stopped):
sum(rate(gc_telemetry_ingest_total[15m])) == 0
# Absent shape (series gone — pod restarted, nothing arrived since):
absent_over_time(gc_telemetry_ingest_total[15m])
#   Absent shape -> check the deploy/restart timeline FIRST:
kubectl get pods -n dark-tower -l app=gc-service -o wide   # look at pod AGE
#   A rolling restart in a low-traffic environment is a known benign trigger —
#   the counter registers lazily on the first request after restart.

# 4. Check 401s — an auth regression rejects telemetry at the route layer,
# BEFORE the handler, so it produces silence on the telemetry counter (the
# declared rejected_auth status is never emitted; 401s land on gc_http only).
sum(rate(gc_http_requests_total{endpoint=~"/api/v1/telemetry/v1/(metrics|traces)", status_code="401"}[15m]))
# GC logs are the AUTHORITATIVE user-token 401 diagnosis (not conflated):
kubectl logs -n dark-tower -l app=gc-service --tail=500 | grep -i "unauthorized\|401"
# Corroboration ONLY — the following counter covers the gRPC SERVICE-token path
# exclusively (user/guest HTTP tokens are never recorded on it), so a failure
# spike here is meaningful when the root cause is shared (JWKS/AC-side key
# regression hits both paths), but a healthy series does NOT clear the HTTP
# user-token path that telemetry uses:
sum by(result, failure_reason) (rate(gc_jwt_validations_total[15m]))

# 5. Check for a client rollout that disabled or sampled-down telemetry
# (benign): recent web-app/SDK deploys, telemetry flag/sampling config changes

# 6. Natural traffic trough check (benign): if gc_http traffic is also near-zero
# AND the error rate is normal, this is likely just no users online — not an
# incident. NOTE: recurring trough pages are an Alertmanager time-of-day routing
# concern, not a rule-threshold change (GCMeetingCreationStopped precedent).
```

**Common Root Causes**:

1. **Whole-service or ingress outage**: GC itself is down or unreachable
   - Check: step 1
   - Fix: go to Scenario 4 (Complete Service Outage)

2. **CORS misconfiguration**: allowed-origins list regressed; browsers blocked at preflight. NOTE: the allowlist is fail-closed — an EMPTY `CORS_ALLOWED_ORIGINS` blocks ALL cross-origin browser requests, which is exactly the misconfig shape that produces total telemetry silence
   - Check: step 2 denied/403 spike; then the knob itself:
     `kubectl get configmap -n dark-tower -o yaml "$(kubectl get deployment/gc-service -n dark-tower -o jsonpath='{.spec.template.spec.containers[?(@.name=="gc-service")].env[?(@.name=="CORS_ALLOWED_ORIGINS")].valueFrom.configMapKeyRef.name}')" | grep CORS`
     (the ConfigMap name is content-hash-suffixed; this resolves the one the pods actually use)
     (`CORS_ALLOWED_ORIGINS`, comma-separated explicit origins, never `*` —
     set in `infra/services/gc-service/config.env` + env overlays, read by
     `crates/gc-service/src/config.rs`)
   - Fix: correct `CORS_ALLOWED_ORIGINS` in `infra/services/gc-service/config.env` and apply the environment root. The content-addressed ConfigMap rolls GC on apply. Expected recovery 2-3 minutes

3. **Auth regression on the telemetry route**: clients getting 401s pre-handler
   - Check: step 4
   - Fix: identify the auth change (JWKS, token validation); see Scenario 7 for AC-side token issues

4. **Rolling restart in a low-traffic environment (benign)**: absent-series shape; counter registers lazily on first post-restart request
   - Check: step 3 pod AGE vs alert firing time
   - Fix: none needed if the first real telemetry request lands; verify with the recovery query

5. **Client rollout disabled/sampled-down telemetry (benign-ish)**: web-app deploy turned telemetry off or sampling to ~0
   - Check: step 5 deploy timeline
   - Fix: confirm intent with Client/Web-App Team; if unintended, roll back the client release

6. **Natural traffic trough (benign)**: nobody online
   - Check: step 6
   - Fix: none; close as non-incident after the recovery-verification query is understood

**Remediation**:

```bash
# Option 1: Fix CORS origin allowlist — edit CORS_ALLOWED_ORIGINS in the
# gc-service ConfigMap (infra/services/gc-service/config.env / env overlay;
# comma-separated explicit origins, never "*"; empty = fail-closed, ALL
# cross-origin browser requests blocked), then:
kubectl rollout restart deployment/gc-service -n dark-tower
kubectl rollout status deployment/gc-service -n dark-tower
# Expected recovery time: 2-3 minutes + client page reloads

# Option 2: Roll back a client release that broke/disabled telemetry (Client/Web-App Team)
# Expected recovery time: minutes after rollout; ingest resumes as clients reload

# Option 3: Whole-service outage -> Scenario 4 procedures

# Verify recovery (REQUIRED before closing — the alert can auto-resolve while still broken):
# In Prometheus:
sum(rate(gc_telemetry_ingest_total[15m])) > 0
```

**Escalation**:
- If whole-service outage, follow Scenario 4 escalation (Engineering Lead after 30 min)
- If CORS/auth regression from a GC config or code change, escalate to GC Team; auth-side to AC Team
- If a client release disabled or broke telemetry, escalate to Client/Web-App Team
- If silence persists with no identified cause, escalate to Observability Team (#observability) — collector-side ingestion may be masking a deeper issue

---

### Scenario 12: CORS Misconfiguration Post-Deploy

**Alert**: none dedicated — surfaces via `GCTelemetryProxySilent` (Scenario 11) when browser telemetry stops, or via user reports of blocked browser API calls
**Severity**: P2 (High) — browser clients broken while server health is normal
**Runbook Section**: `#scenario-12-cors-misconfiguration-post-deploy`
**Trigger context**: a gc-service config or image rollout that changed `CORS_ALLOWED_ORIGINS`

**Symptoms**:
- Spike in `gc_cors_preflight_total{origin_class="denied",status="403"}` immediately after a gc-service rollout
- Browser console errors on cross-origin `/api/v1/*` calls ("blocked by CORS policy", missing `Access-Control-Allow-Origin`)
- Frequently arrives first as Scenario 11 (Telemetry Ingest Silent) — browser telemetry POSTs are blocked at preflight before reaching the handler
- Server-side health (`gc_http_requests_total` overall rate + error rate, `/health`, `/ready`) is normal — the breakage is browser-only

A `denied`/`403` climb while `allowed` drops right after a deploy signals a CORS regression — run the `gc_cors_preflight_total` preflight query from **Scenario 11 step 2** (not restated here, single source).

**Diagnosis**:

```bash
# 1. Confirm the denial pattern and the requested origins. Denied-preflight warn
#    logs carry the structured requested_origin field (never string-interpolated).
kubectl logs -n dark-tower -l app=gc-service --tail=500 | grep -i "CORS preflight denied"

# 2. Inspect the live allowlist knob. The ConfigMap name is content-hash-suffixed
#    (ADR-0038); resolve the one the running pod template references.
kubectl get configmap -n dark-tower -o yaml \
  "$(kubectl get deployment/gc-service -n dark-tower \
     -o jsonpath='{.spec.template.spec.containers[?(@.name=="gc-service")].env[?(@.name=="CORS_ALLOWED_ORIGINS")].valueFrom.configMapKeyRef.name}')" \
  | grep CORS_ALLOWED_ORIGINS
#   Empty value            -> fail-closed: ALL cross-origin browser requests blocked
#   Missing the real origin -> that origin specifically blocked
#   Value "*"               -> does NOT widen: config keeps "*" verbatim, and "*" parses
#                              as a valid HeaderValue, so it reaches AllowOrigin::list,
#                              which PANICS on a wildcard (tower-http 0.5.2) -> gc-service
#                              crashes at startup (pod CrashLoopBackOff / rollout never
#                              Ready). Net effect: "*" never widens the allowlist, but via
#                              a hard startup crash, not a silent ignore.

# 3. Diff against last-good to pinpoint the regression. The ConfigMap + overlay are
#    the single source; crates/gc-service/src/config.rs parses CORS_ALLOWED_ORIGINS.
git log -p --oneline -- infra/services/gc-service/config.env \
  infra/kubernetes/overlays/*/services/gc-service/ | head -80
```

For the shared `gc_cors_preflight_total` allowlist query and the fail-closed semantics, cross-reference **Scenario 11 step 2** (do not re-run both paths). This scenario adds only the deploy-time entry point.

**Common Root Causes**:

1. **Allowlist emptied by a bad config merge**: an overlay/ConfigMap change dropped `CORS_ALLOWED_ORIGINS` to empty → fail-closed, every browser origin blocked
   - Check: step 2 (empty value)
   - Fix: restore the correct explicit origins
2. **New client origin not added**: the web-app moved to a new origin (host/port/scheme) never added to the allowlist
   - Check: step 1 (the blocked origin appears in the warn logs) + step 2
   - Fix: add that specific origin
3. **Someone "fixed" it with `*`**: a `*` in `CORS_ALLOWED_ORIGINS` does NOT allow-all — it panics `AllowOrigin::list` at router build (tower-http 0.5.2), so gc-service crashes at startup and the symptom flips from browser-only breakage to gc-service not coming up (CrashLoopBackOff / rollout stuck)
   - Check: step 2 shows `*` AND the pod is crashlooping / the rollout is stuck (not Ready)
   - Fix: replace `*` with the explicit origin(s)

**Remediation**:

```bash
# Add the SPECIFIC missing origin(s) to CORS_ALLOWED_ORIGINS — comma-separated,
# explicit, NEVER "*" and never allow-all (the layer is fail-closed by design and
# runs with allow_credentials(false); a "*" entry does NOT allow-all — it panics
# AllowOrigin::list and crashes gc-service at startup).
# Edit infra/services/gc-service/config.env (or the env overlay), then apply the
# environment root (Kind: ./infra/kind/scripts/deploy.sh, or `dev-cluster deploy`).
# The content-addressed ConfigMap rolls GC on apply; no restart step:
kubectl rollout status deployment/gc-service -n dark-tower

# Alternatively, if the regression came from a specific deploy, roll that back:
kubectl rollout undo deployment/gc-service -n dark-tower
```

**Verify** with the deploy smoke stanzas (gc-deployment.md §6, "CORS + Telemetry Proxy Smoke Tests"): stanza (a) — the real client origin now returns 200 + `Access-Control-Allow-Origin`; stanza (b) — a disallowed origin still returns 403. Confirm `gc_cors_preflight_total{origin_class="denied"}` falls back to baseline. Expected recovery: 2-3 minutes + client page reloads.

**Escalation**:
- Regression from a GC config/image change → GC Team; client changed origin without coordination → Client/Web-App Team
- If total telemetry silence accompanied it, resolving CORS should clear Scenario 11 — re-verify `sum(rate(gc_telemetry_ingest_total[15m])) > 0`

---

### Scenario 13: Telemetry Proxy Unreachable / Rate-Limit Storm

**Alert**: `GCTelemetryProxyHighRejectionRate` (warning); may co-fire with `GCTelemetryProxySilent` (page) if accepted ingest also stops
**Severity**: P2 (High) — degraded client-side observability
**Runbook Section**: `#scenario-13-telemetry-proxy-unreachable--rate-limit-storm`
**Related**: focused companion to **Scenario 10** (Telemetry Proxy High Rejection Rate) and **Scenario 11** (Telemetry Ingest Silent). Use their diagnosis for the rejection-rate taxonomy and the silence shapes; this scenario adds only the two angles they do not fully cover: (i) distinguishing a broken GC→collector network path from a collector-pod outage, and (ii) a burst-shaped per-user rate-limit storm.

> **Do not restate 10/11.** For the `status`-value fault split (`rejected_size` / `rejected_rate` / `error`), and the `error`→502/503 collector branch (with the per-route telemetry `endpoint` split), follow **Scenario 10 → Diagnosis**. For the silent-ingest branches (flat vs absent series, auth-401 pre-handler), follow **Scenario 11 → Diagnosis**. The alert PromQL/thresholds live in `docs/observability/alerts.md` and `infra/docker/prometheus/rules/gc-alerts.yaml` — not repeated here.

#### 13a. Collector unreachable (502 storm)

**Symptoms**:
- `GCTelemetryProxyHighRejectionRate` firing with the `error` status dominating (Scenario 10 step 1), paired with 502s on the telemetry path
- 502 body code `BAD_GATEWAY` ("Telemetry collector is unavailable"); GC logs a `gc.telemetry` warn "Telemetry collector unreachable"
- If accepted ingest degrades to zero, `GCTelemetryProxySilent` also fires (Scenario 11)

**Diagnosis** (added angle — separate the two 502 causes):

First confirm collector-pod health per **Scenario 10 step 5** (`kubectl get pods` / `logs -l app=otel-collector`) — not restated here. If the pod is healthy but GC still 502s, this scenario's added angle is a broken GC→collector **network path**:

```bash
# Path check — DNS + reachability + config from a GC pod to the configured endpoint.
# OTEL_COLLECTOR_ENDPOINT is the BARE base (scheme+host+port, no path); GC appends
# /v1/metrics|/v1/traces itself (crates/gc-service/src/config.rs).
kubectl get configmap -n dark-tower -o yaml \
  "$(kubectl get deployment/gc-service -n dark-tower \
     -o jsonpath='{.spec.template.spec.containers[?(@.name=="gc-service")].env[?(@.name=="OTEL_COLLECTOR_ENDPOINT")].valueFrom.configMapKeyRef.name}')" \
  | grep OTEL_COLLECTOR_ENDPOINT
kubectl exec -n dark-tower deployment/gc-service -- \
  sh -c 'getent hosts otel-collector.dark-tower.svc.cluster.local'
# Confirm no NetworkPolicy blocks GC egress -> collector
# (infra/services/gc-service/network-policy.yaml).
kubectl get networkpolicy -n dark-tower

# Distinguish 502 (unreachable) from 503 (disabled): an EMPTY OTEL_COLLECTOR_ENDPOINT
# disables the proxy and returns 503, not 502.

# The collector serves TLS only (ADR-0041 §5) and GC verifies its certificate. A
# certificate that is missing, expired or for another name is a 502 too:
kubectl get certificate/otel-collector-internal-tls -n dark-tower
# GC logs the cause of each failed forward in the `cause` field:
kubectl logs -n dark-tower deployment/gc-service --tail=200 | grep 'Telemetry forward to collector failed'
```

- Collector pod healthy but GC still 502s → **network-path** fault (DNS, netpol egress, wrong endpoint) — the angle beyond Scenario 10.
- Collector pod down/crashlooping → collector outage — hand off per Scenario 10 remediation.

**Remediation**:
- **Collector outage:** restore it per **Scenario 10 → Remediation Option 2** (`kubectl rollout restart deployment/otel-collector`) — not restated here.
- **Network-path fault (this scenario's angle):** fix the broken piece — correct `OTEL_COLLECTOR_ENDPOINT` to the bare base, restore the GC egress NetworkPolicy, or fix DNS — then restart GC if config changed:

```bash
kubectl rollout restart deployment/gc-service -n dark-tower
```

Verify with deploy smoke stanza (c): an authenticated OTLP POST returns 202 (not 502). Then confirm the error share falls under 10% (Scenario 10 recovery query).

#### 13b. Rate-limit storm (429 burst)

**Symptoms**:
- `GCTelemetryProxyHighRejectionRate` firing with `rejected_rate` dominating (Scenario 10 step 1)
- Sharp spike in `gc_telemetry_rate_limited_total{reason="per_user"}`
- Client console shows repeated 429 (`RATE_LIMIT_EXCEEDED`) on `POST /api/v1/telemetry/v1/{metrics,traces}`

**Diagnosis** (added angle — storm shape):

Run the per-user rate-limit query from **Scenario 10 step 4** (`gc_telemetry_rate_limited_total` by `reason`) — not restated here. Two additive notes for the storm shape:

- **Cardinality:** `reason` is the ONLY label — the `sub` is deliberately NOT a label (bounded cardinality), so the metric shows the storm but not which user. To identify the offending `sub`, correlate with ingress/gateway access logs or the client fleet.
- **Quota:** the limiter is per-JWT-`sub` GCRA at `TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE` (default 60/min, burst 60): one hot `sub` ⇒ a client retry loop without backoff; broad across many `sub`s ⇒ a fleet-wide client bug or a genuine surge past the quota.

**Remediation**:
- Single-sub retry loop → fix the client (backoff/jitter); escalate to Client/Web-App Team. Do NOT raise the limit to paper over a retry bug.
- Broad, legitimate surge that outgrew the quota → raise `TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE` in the gc-service ConfigMap (config over hardcoding; must be > 0), then `kubectl rollout restart deployment/gc-service -n dark-tower`.
- Never disable per-user rate limiting — it is the abuse/DoS guard on the browser-facing telemetry surface.

Verify with deploy smoke stanza (f): a fresh-`sub` 70-burst still shows the intended 202→429 transition (the limiter works), and legitimate single-request traffic returns 202.

**Escalation**:
- Collector infrastructure down or network-path broken beyond a config fix → Infrastructure/SRE
- Client retry-loop or fleet-wide client bug → Client/Web-App Team
- Suspected abuse (a single origin storming the limiter or oversize probing) → Security Team

---

### Scenario 14: Two Live Media Handlers on One Address

**Alert**: `GCMhRegistrationPingPong` (PAGE; `sum(increase(gc_mh_registrations_total{outcome="superseded"}[10m])) >= 20 and sum(increase(gc_mh_load_reports_total{outcome="unknown_handler"}[10m])) >= 3`, `for: 10m`). Related warnings: `GCMhAddressConflictPersisting` (`gc_mh_registrations_total{outcome="address_conflict"}` still increasing past the MH staleness bound plus one MH registration retry, plus the expr window and sampling; the current `for:` is in `gc-alerts.yaml` / `alerts.md`); `GCMhUnknownHandlerLoadReports` (`gc_mh_load_reports_total{outcome="unknown_handler"}` increase > 0); `GCMhRegistrationEndpointRejected` (`outcome=~"endpoint_changed|invalid_endpoint"` increase > 0, an MH config or allowlist defect). Handler identity is self-asserted (shared MH OAuth client), so a "duplicate" may be a second process presenting the MH credential, not only a misconfiguration.
**Severity**: Critical (page) for the ping-pong; Warning for the other three
**Runbook Section**: `#scenario-14-two-live-media-handlers-on-one-address`

**What this is.** ADR-0039 §7: no two live MH processes may share a client-facing address. GC's
registration rule enforces it on its side (per address: both endpoints match another row →
supersede that row; one matches and that row is draining, unhealthy or stale → supersede; one
matches and that row is fresh and serving → reject `address_conflict`, and the MH retries until the
row goes stale). **A live serving MH is never displaced by a one-sided match.** A both-endpoint
match supersedes unconditionally (the in-place restart case), so two live processes on the same
address evict each other: the ping-pong. These signals mean provisioning broke the
one-process-per-address rule anyway.

**A superseded registration alone is routine.** Every in-place MH crash restart supersedes its dead
predecessor's row (`match="both"`): same slot, same pod IP, new `handler_id`. A dead process never
load-reports, so `unknown_handler` stays at 0 however high `superseded` climbs. **The discriminator is
`unknown_handler`**: a load report from a process GC has no row for means that process is ALIVE —
a live duplicate on one address (the evicted side of a ping-pong), or a lost registry.

**Diagnosis**

```promql
sum by (outcome, match) (increase(gc_mh_registrations_total[10m]))
sum by (outcome) (increase(gc_mh_load_reports_total[10m]))
max(gc_mh_staleness_threshold_seconds)          # B = k x load-report interval (30 s shipped)
max(gc_mh_load_report_interval_seconds)
```

```bash
# GC's forensic trail: both sides of every eviction, and the rejected registrations
kubectl logs -n dark-tower -l app=gc-service --tail=2000 --prefix \
  | grep -E "superseding prior registry row|endpoint is held by a fresh serving MH|Load report for unknown handler"
# Fields per line (target gc.grpc.mh_service):
#   "MH registered, superseding prior registry row(s)"        -> handler_id, region, superseded_handler_ids, match
#   "...endpoint is held by a fresh serving MH" (address_conflict) -> handler_id, conflicting_handler_ids,
#                                                                   webtransport_endpoint, grpc_endpoint
#   "Load report for unknown handler"                          -> handler_id only
# The ping-pong page gives only the first and last: no address. Map handler_id -> address from the
# registry (READ-ONLY; at any instant one side of a ping-pong holds the row):
kubectl exec -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT handler_id, webtransport_endpoint, health_status, last_heartbeat_at FROM media_handlers WHERE handler_id IN ('<id1>','<id2>');"

# Duplicates: mh.sh list shows ONE pod per slot (the oldest), so it can never show two. List pods:
kubectl get pods -n dark-tower -l app=mh-service -L dark-tower.io/mh-slot,dark-tower.io/mh-owner -o wide
kubectl get pods -n dark-tower -l app=mh-service \
  -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.metadata.ownerReferences[0].name}{"\n"}{end}'   # owning ReplicaSet (-> mh-s<k>?)
# Slot -> address map and any pod stuck terminating
./infra/kind/scripts/mh.sh list --json | jq -c '.slots[] | {slot, address, state, pod, pod_uid, restart_count, terminating_past_grace}'
```

**Cause** is almost always **the hostPort slot lock defeated by a zero-grace force delete**
(`kubectl delete pod --force --grace-period=0` on an MH pod): the API object went while the process
kept running, and the scheduler let a new MH take the same slot. Otherwise: the spike's fallback
topology (StatefulSet-per-slot behind NodePorts) is in use, or two slot ConfigMaps carry one address.

**Resolution**
1. Map the address to a slot (`address` in `mh.sh list --json`): the `webtransport_endpoint` of an
   `address_conflict` line, or, for the ping-pong, of the registry row found by `handler_id` above.
2. **Find the duplicate MH on that address and retire it** (never `mh.sh drain <k>` of the slot by
   reflex: it deletes Deployment `mh-s<k>`, the LEGITIMATE MH, and leaves the stray one):
   - **A second API pod on that address not owned by `mh-s<k>`** (a hand-made or applied
     Deployment): remove it gracefully with `kubectl delete deployment <its owner> -n dark-tower`
     (no `--force`, no `--grace-period`).
   - **The duplicate IS an `mh-s<j>` on another slot whose ConfigMap carries the same address** (two
     slot ConfigMaps, one address): `mh.sh drain <j> --owner <owner>`, then escalate to
     `infrastructure` for the slot ConfigMaps.
   - **Only one pod on that address, but GC still sees two handlers**: the other is an **orphaned
     process of a force-deleted pod** with no API object: escalate to `infrastructure` to stop that
     container on the node.
3. **Never touch GC's `media_handlers` rows by hand.** Once only one process holds the address, the
   survivor's next registration and the loser's staleness settle the registry by themselves.
4. Find who force-deleted (cluster audit log, shell history) and stop it; `mh-deployment.md`
   §Never force-delete an MH pod.

**Escalation**: `infrastructure` (orphaned container, slot ConfigMaps, fallback topology),
`global-controller` (registry behaving against the rule above), `security` (a duplicate that nobody
provisioned: handler identity is self-asserted).

---

### Scenario 15: GC Keeps Handing Out a Handler MCs Keep Replacing

**Alert**: none — dashboard only, by design (known gap, ADR-0039 §3). Evidence:
`gc_mh_replacement_requests_total{trigger, outcome, gc_view}` (GC Overview) and the
`gc.mh.replacement_report` INFO event. Related warning: `GCMhReplacementNoCapacity`
(`gc_mh_replacement_requests_total{outcome="no_capacity"}` sustained; its runbook is
[`mc-incident-response.md` Scenario 25](mc-incident-response.md#scenario-25-meetings-awaiting-a-media-handler)).
**Severity**: Warning (manual investigation)
**Runbook Section**: `#scenario-15-gc-keeps-handing-out-a-handler-mcs-keep-replacing`

**What this is.** A **gray-failed** MH: GC can reach it (its load reports keep it fresh and
healthy, so it stays selectable), but MCs or clients cannot. Every meeting placed on it heals
through MC detection and `AcquireMediaHandler`, at the cost of one migration per bad placement.
There is no automatic quarantine yet (`docs/TODO.md`, the gray-failure quarantine entry), so this
procedure is the manual form.

**Diagnosis**

```promql
# Replacement requests by trigger, outcome and GC's view of the replaced handler at request time
sum by (trigger, outcome, gc_view) (increase(gc_mh_replacement_requests_total[1h]))
max(gc_mh_staleness_threshold_seconds)
```

`gc_view` is GC's view **at request time, which lags MC by design** (MC declares at about N; GC goes
stale only at k × the load-report interval), so a real death is usually requested while GC still
says `healthy`. **`gc_view` alone is not the gray-failure signal.**

```bash
# One INFO per replacement request naming a replaced handler (ids are in logs only)
# GC logs JSON (one object per line; fields under .fields).
kubectl logs -n dark-tower -l app=gc-service --since=1h --tail=-1 --max-log-requests=10 \
  | grep '"target":"gc.mh.replacement_report"' \
  | jq -c '.fields | select(.trigger=="heartbeat_timeout" or .trigger=="apply_lag")
           | select(.outcome=="granted" or .outcome=="no_capacity" or (.outcome=="error" and .gc_view!="unevaluated"))
           | {handler_id, webtransport_endpoint, controller_id, trigger, gc_view, outcome}' \
  | jq -s 'group_by(.handler_id) | map({handler_id: .[0].handler_id, endpoint: .[0].webtransport_endpoint,
           distinct_controllers: (map(.controller_id) | unique | length), reports: length})'
# Event fields: handler_id (the REPLACED handler), webtransport_endpoint (only while GC still has
#   its row), controller_id, caller_sub, trigger, gc_view, outcome. The filters above apply steps 1-2.
```

**Procedure**
1. **Keep only events that count as evidence**: `trigger` = `heartbeat_timeout` | `apply_lag`
   (`planned_transfer` is a drain, never evidence), AND `outcome` = `granted` | `no_capacity`, or
   `outcome="error"` with `gc_view` ≠ `unevaluated`. Drop `not_owner`, `invalid_request` and
   `error`+`unevaluated`: any MC-token holder can emit those naming any handler.
2. **Group by `handler_id` over the window** and count **distinct `controller_id`s**. Never count
   by `caller_sub`: today it is the shared MC client id, identical for every MC.
3. **≥ 2 distinct `controller_id`s AND the handler is still load-reporting healthy past the GC
   staleness bound** = a likely gray failure. "Still load-reporting healthy" is **GC's** freshness,
   not `mh.sh`'s `stale` (that field means "revision ≠ template", unrelated):
   ```bash
   # GC's image is distroless (no psql): query the cluster Postgres directly (identity: lib/cluster-db.sh dt_psql)
   kubectl exec -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
     "SELECT handler_id, webtransport_endpoint, health_status, last_heartbeat_at FROM media_handlers WHERE handler_id = '<handler_id>';"
   # healthy, and last_heartbeat_at within gc_mh_staleness_threshold_seconds of now, well AFTER the reports
   ```
   READ-ONLY: never update these rows. Then find its slot by address
   (`./infra/kind/scripts/mh.sh list --json | jq '.slots[] | select(.address=="<webtransport_endpoint>")'`,
   expect `state="serving"`) and **drain it: `./infra/kind/scripts/mh.sh drain <k> --owner <owner>`**
   (`mh.sh up --owner <owner>` first if it is the last serving MH). Its meetings migrate; GC stops
   selecting it at its DRAINING report. **Then restore capacity** (`mh.sh up --owner <owner>`, or
   re-run `deploy.sh` for a `baseline` slot), or the pool sits at B−1.
4. **Only one `controller_id`** → suspect **that MC's path** to the handler
   ([`mc-incident-response.md` Scenario 27](mc-incident-response.md#scenario-27-several-media-handlers-declared-dead-by-one-mc));
   **leave the handler alone**.
5. **The handler went stale (or its row is gone)** → it is really dead and already unselectable:
   nothing to drain.

**Caveats.** `controller_id` is **self-asserted**: fine for a human decision, not yet for automation
(automatic quarantine needs authenticated per-instance MC identity and state shared across GC
replicas; `docs/TODO.md`). GC runs 2+ replicas, so read the logs of **every** GC pod (the
`-l app=gc-service` selector does).

**Escalation**: `media-handler` for the drained handler's root cause (what clients/MCs could not
reach), `infrastructure` for the network path, `global-controller` if GC keeps selecting a drained
(DRAINING) handler.

---

### Scenario 16: Meeting Release

**Alert**: `GCCleanupStepStalled`
**Severity**: Warning
**Runbook Section**: `#scenario-16-meeting-release` (the alert links `#cleanup-stalled`)

**What it is** (ADR-0010 §3 meeting status lifecycle). The org cap counts meetings in
`scheduled|active`. GC moves each one to an uncounted state within a stated, config-driven
bound. Rows are marked, never deleted:

| Path (`gc_meeting_releases_total{path}`) | Transition | Bound |
|---|---|---|
| `notify` | `active -> ended` when MC's fenced `NotifyMeetingEnded` ends the meeting's last live assignment | on the notify |
| `orphaned` | `active -> ended`, no live-MC assignment (dead MC, or an admission whose assignment failed) | <= grace + interval after the later of the MC's last heartbeat and the meeting's last write (admission, assignment, or host settings PATCH) |
| `unstarted_expired` | `scheduled -> cancelled` (terminal, join 404) | <= expiry + interval after `LEAST(COALESCE(scheduled_start_time, created_at), created_at + horizon)` |

Grace = `GC_MEETING_ORPHAN_GRACE_SECONDS`, expiry = `GC_MEETING_UNSTARTED_EXPIRY_SECONDS`,
horizon = `GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS`, interval = `GC_CLEANUP_INTERVAL_SECONDS`. All are
readable from the pod as gauges. `orphaned` and `unstarted_expired` are steps of the
cleanup task (`gc.task.assignment_cleanup`). No sweep ever touches a meeting whose MC still
heartbeats. A same-org member's join of an `ended` meeting re-admits it (cap-gated,
`gc_meeting_readmissions_total`). Guests and external users get 404.

Each release logs one line: `target: gc.meeting.lifecycle`, message `Meeting released`,
fields `meeting_id` and `path`.

#### Cleanup stalled

`GCCleanupStepStalled` fires when one GC replica's cleanup step (`step` label:
`assignment_backstop`, `assignment_retention`, `meeting_orphaned`, `meeting_unstarted`) has not
succeeded for more than 3 x `gc_cleanup_interval_seconds` (for 10m). The gauge is seeded to the
task's start time, so a step that has never succeeded also fires.

- It is **per replica**. Every GC replica runs the task, so the other replica keeps sweeping and
  releases still happen. A replica-wide stall is a slow-burn cap leak, not an outage.
- Check that replica's logs for target `gc.task.assignment_cleanup` errors (field `step`).
- Check the DB-query errors for the step's operation:
  `sum by(operation) (increase(gc_db_queries_total{status="error",operation=~"sweep_orphaned_meetings|sweep_unstarted_meetings|end_stale_assignments|cleanup_old_assignments"}[30m]))`,
  and `gc_cleanup_step_errors_total{step=...}`.
- If the database is healthy, restart that pod:
  `kubectl delete pod -n dark-tower <gc-pod>` (the Deployment replaces it).
- If the database is not healthy, go to [Scenario 1](#scenario-1-database-connection-failures).
- A WARN `Meeting release step hit its per-tick batch cap` means a backlog larger than
  `GC_MEETING_SWEEP_BATCH_SIZE` x `GC_MEETING_SWEEP_MAX_BATCHES_PER_TICK`. It clears over the next
  ticks, but the stated bound is exceeded meanwhile. Expected once after the first deploy of
  meeting release.

#### Meetings released wrongly

The safety property does not depend on configuration: a meeting with a live-MC assignment is
never released by a sweep. If a sweep nonetheless appears to end meetings that are in use:

1. **Lever (no image rollback)**: raise `GC_MEETING_ORPHAN_GRACE_SECONDS` and/or
   `GC_MEETING_UNSTARTED_EXPIRY_SECONDS` (within their validated ranges) in
   `infra/services/gc-service/config.env` (Kind: the overlay patch
   `infra/kubernetes/overlays/kind/services/gc-service/configmap-meeting-release-patch.yaml`)
   and re-apply. Do **not** edit the live `gc-service-config-<hash>` object: it is generated
   (ADR-0038 §2), so an in-place edit is drift the next deploy silently reverts. The new content
   hash rolls GC by itself; no `rollout restart` is needed. Procedure:
   [gc-deployment.md §Kubernetes ConfigMap](gc-deployment.md#kubernetes-configmap).
2. **Reverse specific rows only**, by `meeting_id` taken from the `gc.meeting.lifecycle`
   `Meeting released` lines. **Never** run an unfiltered `UPDATE`. Scenario 8's warning about
   confirming the target database applies:

   ```bash
   # cancelled -> scheduled (path unstarted_expired); scheduled_start_time = NOW()
   # gives the row a fresh expiry window, or the next tick re-cancels it
   kubectl exec -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
     "UPDATE meetings SET status = 'scheduled', actual_end_time = NULL, scheduled_start_time = NOW()
      WHERE meeting_id = '<MEETING_ID>' AND status = 'cancelled';"
   # ended -> active (path notify | orphaned)
   kubectl exec -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
     "UPDATE meetings SET status = 'active', actual_end_time = NULL
      WHERE meeting_id = '<MEETING_ID>' AND status = 'ended';"
   ```

   - **cancelled -> scheduled sticks only inside the clamp.** The unstarted sweep keys on
     `LEAST(COALESCE(scheduled_start_time, created_at), created_at + horizon)`, not on
     `updated_at`. A row whose `created_at + GC_MEETING_MAX_SCHEDULE_AHEAD_SECONDS` is already
     older than `NOW() - GC_MEETING_UNSTARTED_EXPIRY_SECONDS` is still clamped and is re-cancelled
     on the next tick (<= `GC_CLEANUP_INTERVAL_SECONDS`) despite the fresh start time: for such a
     row, apply step 1's expiry lever FIRST.
   - **ended -> active is temporary without a join.** The update bumps `updated_at` (trigger),
     but with no live-MC assignment the orphan sweep re-ends the row after
     `GC_MEETING_ORPHAN_GRACE_SECONDS` + `GC_CLEANUP_INTERVAL_SECONDS`. The durable path is that a
     member simply re-joins the `ended` meeting (re-admitted if the cap has room, a new
     incarnation on a live MC).
3. Escalate to GC Team with the `meeting_id`s and the `path` values.

---

<a id="internal-tls"></a>

### Internal TLS (certificate, reload, handshakes)

GC's internal listeners (HTTP 8080 and gRPC 50051) serve TLS only (ADR-0041): the certificate is Secret `gc-service-internal-tls`, issued by cert-manager from ClusterIssuer `internal-ca`, mounted at `/etc/internal-tls` and re-read by GC when it changes. Callers verify it against ConfigMap `internal-ca-bundle`, which GC also mounts (`/etc/internal-ca`) to verify the internal servers it dials.

**Alerts** (`infra/docker/prometheus/rules/gc-alerts.yaml`):

| Alert | Means |
|---|---|
| `GCTlsCertificateExpiringSoon` | A pod's loaded certificate has under 14 days left. Renewal (30 days ahead) or reload did not happen. |
| `GCTlsReloadFailures` | Changed certificate or bundle files could not be loaded; the previous material is still in use. |
| `GCTlsHandshakeFailures` | A steady rate of refused inbound handshakes, by `reason` (not `io` / `timeout`). |

**Triage**:

1. **Is the certificate being renewed?** `kubectl get certificate -n dark-tower gc-service-internal-tls` — `READY` must be `True`. Not Ready: `kubectl -n cert-manager logs deploy/cert-manager`, and check ClusterIssuer `internal-ca` is Ready.
2. **Renewed but not loaded** (`GCTlsReloadFailures`, or the expiry alert with a Ready Certificate): GC logs `TLS reload failed` with the file and reason. A restart loads the new files at startup (`kubectl rollout restart deployment/gc-service -n dark-tower`) — or fails loudly if they are genuinely unusable.
3. **Inbound handshake failures** (`gc_tls_handshake_failures_total{side="server"}`):
   - `not_tls`: a caller is speaking plaintext to a TLS port — a client or probe still configured with a plaintext URL.
   - `peer_alert`: a caller refused GC's certificate — its CA bundle is stale, or it expects a different service name.
   - `timeout` / `io`: connections opened and closed without a handshake (TCP reachability checks, scanners, a restarting caller). Expected background; the alert excludes them.
4. **Outbound handshake failures** (`side="client"`): GC refused a server it dialled. `wrong_name` = the address answered with another service's certificate (a stale or wrong registered endpoint); `unknown_ca` = the server's certificate is not from a CA in GC's bundle (`kubectl get configmap -n dark-tower internal-ca-bundle`); `expired` = the server is serving an expired certificate (see its own TLS alerts).

```bash
kubectl get certificate,certificaterequest -n dark-tower
kubectl get bundle internal-ca-bundle
kubectl logs -n dark-tower deployment/gc-service --tail=500 | grep -i tls
```

**Escalation**: Infrastructure for cert-manager / trust-manager faults; Security if a certificate was issued that should not have been, or a `wrong_name` failure cannot be explained by a stale endpoint.

---

## Diagnostic Commands

### Quick Health Check

```bash
# Check service health
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/health      # Liveness (should always return "OK")
gc $GC/ready       # Readiness (checks DB + JWKS)
kill %1

# Check pod status
kubectl get pods -n dark-tower -l app=gc-service

# Check recent errors in logs
kubectl logs -n dark-tower -l app=gc-service --tail=100 | grep -i error
```

### Metrics Analysis

```bash
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &

# Get all metrics
gc $GC/metrics

# HTTP request metrics
gc $GC/metrics | grep gc_http_request

# MC assignment metrics
gc $GC/metrics | grep gc_mc_assignment

# Database metrics
gc $GC/metrics | grep gc_db_

# Token refresh metrics
gc $GC/metrics | grep gc_token_refresh

# Error metrics
gc $GC/metrics | grep gc_errors_total

kill %1
```

### Database Queries

```bash
# Connect to database from pod
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower

# Check healthy MC registrations
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT id, region, capacity, current_sessions, last_heartbeat FROM meeting_controllers WHERE last_heartbeat > NOW() - INTERVAL '30 seconds' ORDER BY last_heartbeat DESC;"

# Check active meetings (if applicable)
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c \
  "SELECT COUNT(*) FROM meetings WHERE status = 'active';"

# Check for slow queries (requires pg_stat_statements)
# Escalate to Database Team for this analysis
```

### Log Analysis

```bash
# Stream logs in real-time
kubectl logs -n dark-tower -l app=gc-service -f

# Get logs from all pods
kubectl logs -n dark-tower -l app=gc-service --all-containers --tail=200

# Get logs from previous pod instance (after crash)
kubectl logs -n dark-tower <pod-name> --previous

# Search for specific errors
kubectl logs -n dark-tower -l app=gc-service --tail=1000 | grep -E "error|panic|fatal"

# Search for HTTP errors
kubectl logs -n dark-tower -l app=gc-service --tail=1000 | grep -E "status.*[45][0-9][0-9]"

# Search for database errors
kubectl logs -n dark-tower -l app=gc-service --tail=1000 | grep -i "database\|sqlx"

# Search for MC assignment errors
kubectl logs -n dark-tower -l app=gc-service --tail=1000 | grep -i "mc_assignment\|meeting_controller"
```

### Resource Utilization

```bash
# Check CPU and memory usage
kubectl top pods -n dark-tower -l app=gc-service

# Check node resources
kubectl top nodes

# Check resource limits
kubectl describe deployment gc-service -n dark-tower | grep -A 5 "Limits:"

# Check events for resource issues
kubectl get events -n dark-tower --field-selector involvedObject.name=gc-service --sort-by='.lastTimestamp'
```

### Network Debugging

```bash
# Test service connectivity
kubectl run -it --rm debug --image=nicolaka/netshoot --restart=Never -- /bin/bash
# From debug pod:
gc $GC/health
nslookup gc-service.dark-tower.svc.cluster.local
ping gc-service.dark-tower.svc.cluster.local

# Check service endpoints
kubectl get endpoints -n dark-tower gc-service

# Check network policies
kubectl get networkpolicies -n dark-tower

# Test database connectivity
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c "SELECT 1"

# Test AC connectivity
kubectl exec -it deployment/gc-service -n dark-tower -- curl -i $AC_JWKS_URL

# Test MC connectivity
kubectl exec -it deployment/gc-service -n dark-tower -- grpcurl -plaintext mc-service.dark-tower.svc.cluster.local:9090 list
```

---

## Recovery Procedures

### Service Restart Procedure

**When to use**: Minor issues, stuck connections, state corruption

```bash
# 1. Verify current state
kubectl get pods -n dark-tower -l app=gc-service
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_http_requests_total
kill %1

# 2. Perform rolling restart (zero downtime)
kubectl rollout restart deployment/gc-service -n dark-tower

# 3. Monitor rollout
kubectl rollout status deployment/gc-service -n dark-tower

# 4. Verify recovery
kubectl get pods -n dark-tower -l app=gc-service
gc $GC/ready

# 5. Check logs for startup errors
kubectl logs -n dark-tower -l app=gc-service --tail=50
```

**Rollback on failure**:
```bash
kubectl rollout undo deployment/gc-service -n dark-tower
```

---

### Database Failover Procedure

**When to use**: Primary database failure, planned maintenance

**WARNING**: This procedure requires coordination with Database Team. Do NOT execute without Database Team approval.

```bash
# 1. Verify database status
# Escalate to Database Team - they handle failover

# 2. After Database Team completes failover, verify new connection
kubectl exec -it -n dark-tower -c postgres postgres-0 -- psql -U darktower -d dark_tower -c "SELECT 1"

# 3. If pods have stale connections, restart them
kubectl rollout restart deployment/gc-service -n dark-tower

# 4. Verify recovery
gc $GC/ready
# Should show database: "healthy"

# 5. Monitor metrics for 15 minutes
# (a loop in THIS shell: `watch` runs its command in a new shell, where the `gc` helper does not exist)
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 >/dev/null &
while sleep 10; do clear; gc $GC/metrics | grep -E "gc_http_request|gc_db_query|gc_errors"; done
```

---

### Load Shedding / Traffic Control

**When to use**: Overwhelming traffic, DDoS attack, protecting service from cascading failure

```bash
# Option 1: Scale horizontally (handles legitimate traffic increases)
kubectl scale deployment/gc-service -n dark-tower --replicas=10

# Option 2: Increase resource limits (if CPU/memory constrained)
kubectl patch deployment/gc-service -n dark-tower -p '{"spec":{"template":{"spec":{"containers":[{"name":"gc-service","resources":{"limits":{"cpu":"2000m","memory":"1Gi"}}}]}}}}'

# Option 3: Emergency IP blocking (Infrastructure Team)
# If under attack, provide attacker IPs to Infrastructure Team
# They update ingress rules or network policies

# Verify traffic levels
kubectl port-forward -n dark-tower deployment/gc-service 8080:8080 &
gc $GC/metrics | grep gc_http_requests_total
kill %1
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
- Number of affected meeting joins: [metric]
- Error rate: X% (normal: Y%)
- Affected users: [estimate or "all users"]
- Duration of impact: [X minutes/hours]

**Business Impact**:
- Revenue impact: $[estimate] or N/A
- Reputation impact: [description]
- SLA breach: Yes/No - [details]

**Metrics**:
- Peak error rate: [from gc_http_requests_total]
- Peak latency: [from gc_http_request_duration_seconds]
- Total failed requests: [from metrics]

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
- Component: [e.g., gc-service, database, mc-service]
- Failure mode: [e.g., connection pool exhaustion, OOMKill, MC assignment stuck]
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

**What could be improved**:
- [e.g., Alert threshold too high]

---

## Response

**What went well**:
- [e.g., Diagnostic commands in runbook were accurate]
- [e.g., Rollback completed quickly]

**What could be improved**:
- [e.g., Escalation was delayed]
- [e.g., Runbook missing steps for X scenario]

**Lessons Learned**:
- [Lesson 1]
- [Lesson 2]

---

## Action Items

| Action | Owner | Due Date | Priority | Status |
|--------|-------|----------|----------|--------|
| [Fix root cause: ...] | [Name] | YYYY-MM-DD | P0 | Open |
| [Update runbook: ...] | [Name] | YYYY-MM-DD | P1 | Open |
| [Add alert: ...] | [Name] | YYYY-MM-DD | P1 | Open |

---

## Supporting Information

**Dashboards**:
- [Link to GC Overview dashboard during incident timeframe]
- [Link to GC SLOs dashboard]

**Logs**:
- [Link to log aggregator with relevant query]

**Metrics**:
- [Prometheus query showing incident impact]

**Communication**:
- [Slack #incidents thread]
- [PagerDuty incident link]
```

---

## Maintenance and Updates

**Runbook Ownership**:
- **Primary**: Observability Specialist
- **Reviewers**: GC Service Owner, On-call rotation members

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

- **ADR-0010**: Global Controller Architecture
- **ADR-0011**: Observability Framework
- **ADR-0012**: Infrastructure Architecture
- **Metrics Catalog**: `docs/observability/metrics/gc-service.md`
- **SLO Definitions**: `docs/observability/slos.md` — authoritative for SLO targets (ADR-0011:40)
- **GC Service Architecture**: `docs/ARCHITECTURE.md` (GC section)
- **Database Schema**: `docs/DATABASE_SCHEMA.md`
- **On-call Rotation**: PagerDuty schedule "Dark Tower GC Team"
- **Slack Channels**:
  - `#incidents` - Active incident coordination
  - `#dark-tower-ops` - Operational discussions
  - `#gc-service` - Service-specific channel
  - `#database-oncall` - Database team escalation
  - `#infra-oncall` - Infrastructure team escalation
  - `#ac-oncall` - AC team escalation
  - `#mc-oncall` - MC team escalation
  - `#security-incidents` - Security team (CRITICAL ONLY)

---

**Remember**: When in doubt, escalate. It's better to involve specialists early than to struggle alone during an incident.
