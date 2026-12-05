# AC Service Metrics Catalog

**Service**: Authentication Controller (ac-service)
**Implementation**: `crates/ac-service/src/observability/metrics.rs`
**Job Label**: `ac-service-local` (local development), `ac-service` (production)

All AC service metrics follow ADR-0011 naming conventions with the `ac_` prefix.

---

## Token Issuance Metrics

### `ac_token_issuance_total`
- **Type**: Counter
- **Description**: Total number of token issuance attempts
- **Labels**:
  - `grant_type`: OAuth 2.0 grant type (`client_credentials`, `authorization_code`, etc.)
  - `status`: Outcome of the attempt (`success`, `error`)
- **Cardinality**: Low (4 grant types × 2 statuses = 8 series)
- **Usage**: Track token issuance rate and success/failure ratio
- **Related Metric**: `ac_token_issuance_duration_seconds`

### `ac_token_issuance_duration_seconds`
- **Type**: Histogram
- **Description**: Duration of token issuance operations
- **Labels**:
  - `grant_type`: OAuth 2.0 grant type
  - `status`: Outcome of the attempt (`success`, `error`)
- **Buckets**: Default Prometheus buckets
- **SLO Target**: p99 < 350ms
- **Cardinality**: Low (4 grant types × 2 statuses = 8 series)
- **Usage**: Monitor token issuance latency, calculate p50/p95/p99

### `ac_meeting_token_display_name_total`
- **Type**: Counter
- **Description**: Outcome of the display-name lookup performed while issuing a USER meeting token (the registered `users.display_name` is stamped into the token so the roster shows real names). Issuance is FAIL-CLOSED: a missing `users` row refuses the token rather than minting a nameless one.
- **Labels**:
  - `outcome`: Closed enum, exactly three values:
    - `resolved` — user row found; `display_name` stamped into the token.
    - `user_not_found` — no `users` row for the subject; token refused (HTTP 404).
    - `lookup_error` — the `users` SELECT itself failed (DB error); token refused.
- **Cardinality**: Low (1 label × 3 fixed values = 3 series)
- **PII**: None. `outcome` is a fixed enum; no `user_id`/`display_name`/email is ever a label (ADR-0011).
- **Usage**: Distinguish the fail-closed data-integrity path (`user_not_found`) from a transient DB path (`lookup_error`) and track healthy `resolved` rate. `user_not_found` and `lookup_error` also surface as token-issuance errors via the existing issuance-error SLO.
- **Related Metric**: `ac_token_issuance_total`

### `ac_token_validations_total`
- **Type**: Counter
- **Description**: Total number of token validation attempts
- **Labels**:
  - `status`: Validation result (`success`, `error`)
  - `error_category`: Category of validation error (`authentication`, `authorization`, `cryptographic`, `internal`, `clock_skew`, `validation`, `none`)
- **Cardinality**: Low (2 statuses × 7 categories = 14 series)
- **Status**: Defined but not currently used (future)
- **Usage**: Track validation rate and error types. `clock_skew` is the only category currently emitted from production (via `crypto::verify_jwt` / `verify_user_jwt` iat-skew branches); the others are forward-looking reservations bounded by the `ErrorCategory` enum in `crates/ac-service/src/observability/mod.rs`.

---

## JWKS Metrics

### `ac_jwks_requests_total`
- **Type**: Counter
- **Description**: Total number of JWKS endpoint requests
- **Labels**:
  - `cache_status`: Cache behavior (`hit`, `miss`, `bypass`)
- **Cardinality**: Low (3 cache statuses = 3 series)
- **Usage**: Monitor JWKS cache effectiveness, detect excessive cache misses

---

## Internal TLS Metrics (ADR-0041 §7)

Recorded by `observability::metrics::record_tls_event` from the events of the shared TLS
stack (`common::tls`). Every label value is a variant of a closed enum there.

### `ac_tls_handshake_failures_total`
- **Type**: Counter
- **Description**: TLS handshakes on an internal link that failed
- **Labels**:
  - `side`: which end AC was (`server` = an inbound connection to AC's listener, `client` = AC dialling)
  - `reason`: `unknown_ca`, `wrong_name`, `expired`, `bad_certificate`, `not_tls`, `peer_alert`, `no_common_parameters`, `timeout`, `io`, `other`
- **Cardinality**: Low (2 sides × 10 reasons = 20 series)
- **Usage**: `side="server", reason="not_tls"` is a plaintext client of AC (a caller or probe not yet on TLS); `reason="peer_alert"` on the server side is a caller refusing AC's certificate (wrong CA bundle or expected name). Alert: `ACTlsHandshakeFailures`
- **Call Sites**: `common::tls::TlsListener` (server side)

### `ac_tls_reloads_total`
- **Type**: Counter
- **Description**: Loads of TLS material from its mounted files: once at startup and once per change
- **Labels**:
  - `material`: `certificate` (AC's server certificate and key), `ca_bundle` (the cluster CA AC verifies the Kubernetes API server against for TokenReview, ADR-0041 §3 — the only bundle AC loads)
  - `outcome`: `success`, `error` (the changed files could not be loaded; the previous material stays in use)
- **Cardinality**: Low (2 × 2 = 4 series)
- **Usage**: `outcome="error"` means a renewed certificate is not being served. Alert: `ACTlsReloadFailures`
- **Call Sites**: `common::tls::ServerIdentity`

### `ac_tls_certificate_not_after_seconds`
- **Type**: Gauge
- **Description**: Expiry of the server certificate this process has loaded, in seconds since the Unix epoch
- **Labels**: None
- **Usage**: `ac_tls_certificate_not_after_seconds - time()` is the time left. cert-manager renews 30 days before expiry, so less than 14 days left means renewal or reload is broken. Alert: `ACTlsCertificateExpiringSoon`
- **Call Sites**: `common::tls::ServerIdentity` (startup and each reload)

---

## Client Assertion Metrics (ADR-0041 §3)

### `ac_client_assertions_total`
- **Type**: Counter
- **Description**: Outcomes of client assertions: a deployed service (GC, MC, MH) authenticating with its pod's Kubernetes service account token instead of a client secret
- **Labels**:
  - `outcome`: `accepted`; `malformed` (not a token); `unknown_subject` (does not claim a registered service account; no review was asked for); `not_authenticated` (the cluster does not vouch for it: signature, expiry, audience, or its pod is gone); `subject_mismatch` (the cluster vouches for it as a different account than it claims); `inactive` (the client is deactivated); `review_unavailable` (the cluster's TokenReview API could not be asked; says nothing about the token); `rate_limited` (this source address was refused `AC_RATE_LIMIT_MAX_ATTEMPTS` times within `AC_RATE_LIMIT_WINDOW_MINUTES`; nothing was reviewed or audited)
- **Cardinality**: Low (8 series)
- **Usage**: `review_unavailable` means AC cannot reach or is refused by the Kubernetes API server, and no deployed service can obtain or refresh a token until it clears. Alert: `ACClientAssertionReviewUnavailable`. `not_authenticated` at a steady rate from one service means its token mount or audience is wrong.
- **Call Sites**: `token_service::issue_service_token_for_assertion`
- **Zero-init**: yes, every outcome

---

## Key Management Metrics

### `ac_key_rotation_total`
- **Type**: Counter
- **Description**: Total number of key rotation attempts
- **Labels**:
  - `status`: Rotation outcome (`success`, `error`)
- **Cardinality**: Low (2 statuses = 2 series)
- **Usage**: Track key rotation frequency and failures

### `ac_signing_key_age_days`
- **Type**: Gauge
- **Description**: Age of the current signing key in days
- **Labels**: None
- **Usage**: Alert when key age exceeds threshold (e.g., 90 days)
- **Call Sites**: `key_management_service::init_key_metrics` (startup), `initialize_signing_key`, `rotate_signing_key`, `handle_rotate_keys`

### `ac_active_signing_keys`
- **Type**: Gauge
- **Description**: Number of active signing keys in the keystore
- **Labels**: None
- **Usage**: Ensure key rotation doesn't leave orphaned keys
- **Call Sites**: `key_management_service::init_key_metrics` (startup), `initialize_signing_key`, `rotate_signing_key`, `handle_rotate_keys`

### `ac_key_rotation_last_success_timestamp`
- **Type**: Gauge
- **Description**: Unix timestamp of the last successful key rotation
- **Labels**: None
- **Usage**: Alert when time since last rotation exceeds threshold
- **Call Sites**: `key_management_service::init_key_metrics` (startup), `initialize_signing_key`, `rotate_signing_key`, `handle_rotate_keys`

---

## Rate Limiting Metrics

### `ac_rate_limit_decisions_total`
- **Type**: Counter
- **Description**: Total number of rate limiting decisions
- **Labels**:
  - `action`: Rate limit decision (`allowed`, `rejected`)
- **Cardinality**: Low (2 actions = 2 series)
- **Usage**: Monitor rate limiting effectiveness, detect abuse patterns
- **Call Sites**: `token_service::issue_service_token`, `token_service::issue_user_token`, `user_service::register_user`

---

## Database Metrics

### `ac_db_queries_total`
- **Type**: Counter
- **Description**: Total number of database queries executed
- **Labels**:
  - `operation`: SQL operation type (`select`, `insert`, `update`, `delete`)
  - `table`: Database table name (`service_credentials`, `signing_keys`, `auth_events`, `organizations`,
    `users`, `user_roles`)
  - `status`: Query outcome (`success`, `error`) — the binary `if is_ok()` result.
- **Cardinality**: a CLOSED OBSERVED `(operation, table)` **PAIR-SET** of 12 real combinations, each ×
  `{success, error}` = 24 series — NOT the `operation × table × status` cross-product. Most `(operation, table)`
  cells never occur (e.g. `delete/organizations`), so a domain check must compare the observed pair-set and
  must NOT expand the per-label `operation`/`table` lists into a product (that would fabricate ~10 impossible
  always-zero series). The 12 pairs are `AC_DB_QUERY_PAIRS` in `observability/metrics.rs` (source of truth,
  closed at the emit sites). Zero-initialized (present-at-zero) — the rare error series were previously masked.
- **Usage**: Track database query rates and failures by table and operation
- **Call Sites**: All repository functions in `users.rs`, `organizations.rs`, `service_credentials.rs`, `signing_keys.rs`, `auth_events.rs`

### `ac_db_query_duration_seconds`
- **Type**: Histogram
- **Description**: Duration of database queries
- **Labels**:
  - `operation`: SQL operation type
  - `table`: Database table name
- **Buckets**: Default Prometheus buckets
- **Cardinality**: Low (4 operations × ~7 tables = ~28 series)
- **Usage**: Monitor database query latency, identify slow queries

---

## Cryptographic Metrics

### `ac_bcrypt_duration_seconds`
- **Type**: Histogram
- **Description**: Duration of bcrypt operations (hash, verify)
- **Labels**:
  - `operation`: Bcrypt operation type (`hash`, `verify`)
- **Buckets**: [0.050, 0.100, 0.150, 0.200, 0.250, 0.300, 0.400, 0.500, 1.000]
- **Cardinality**: Low (2 operations = 2 series)
- **Usage**: Monitor bcrypt performance, ensure cost factor remains appropriate
- **Call Sites**: `crypto::hash_client_secret`, `crypto::verify_client_secret`

---

## Audit Metrics

### `ac_audit_log_failures_total`
- **Expected-empty**: yes — any audit-log write failure is compliance-critical, zero when healthy
- **Type**: Counter
- **Description**: Total number of audit log write failures (compliance-critical)
- **Labels**:
  - `event_type`: Type of audit event that failed to log — the `AuthEventType::as_str()` value, identical
    to the `auth_events.event_type` the lost row would have carried (`key_generated`, `key_rotated`,
    `key_expired`, `user_registered`, `user_registration_failed`, `service_registered`,
    `service_scopes_updated`, `service_deactivated`, `service_secret_rotated`, `service_token_issued`,
    `service_token_failed`, `user_login`, `user_login_failed`). `record_audit_log_failure` takes the enum, so
    no label string exists without a variant.
  - `reason`: Reason for failure (`db_write_failed` at every production site)
- **Cardinality**: a CLOSED **pair set** of 13 real `(event_type, reason)` combinations, NOT the
  `event_type × reason` cross-product — most cells never occur (e.g. `key_generated/encryption_failed` does
  not). Zero-init touches only the 13 real pairs (`AUDIT_LOG_FAILURE_PAIRS` in `observability/metrics.rs`,
  typed as `AuthEventType` and pinned to every emitting variant by a unit test); a check comparing this
  metric's domain must compare PAIRS, not expand the two per-label lists into a cross-product (which would
  fabricate impossible always-zero series around an any-value alert).
- **Alert**: `ACAuditLogWriteFailures` (warning) fires on any increase in 10m — see
  `infra/docker/prometheus/rules/ac-alerts.yaml` and the runbook anchor
  `docs/runbooks/ac-service-incident-response.md#audit-log-write-failures`. Audit writes are best-effort
  (ADR-0032): the operation succeeded, its audit row was lost.
- **Usage**: Detect audit log failures that could impact compliance
- **Call Sites**: `token_service`, `user_service`, `key_management_service`, `registration_service`

---

## Error Metrics

### `ac_errors_total`
- **Zero-init**: exempt — unbounded domain: operation is free-form and status_code is a raw u16
- **Type**: Counter
- **Description**: Total number of errors by category
- **Labels**:
  - `operation`: Operation that failed (`token_issuance`, `key_rotation`, `db_query`, etc.)
  - `error_category`: Error classification — what `From<&AcError> for ErrorCategory` produces:
    `authentication`, `authorization`, `cryptographic`, `internal`, `validation` (`validation` = a
    client-attributable rejection: `AcError::BadRequest` → 400, `AcError::Conflict` → 409)
  - `status_code`: HTTP status code (e.g., `400`, `401`, `403`, `409`, `500`)
- **Cardinality**: Medium (bounded by operations, 5 categories, and common status codes)
- **Usage**: Track error rates by type, identify patterns in failures

---

## Credential Operations Metrics

### `ac_credential_operations_total`
- **Type**: Counter
- **Description**: Total number of service credential management operations
- **Labels**:
  - `operation`: Credential operation type (`list`, `get`, `create`, `update`, `delete`, `rotate_secret`, `revoke_ephemeral`)
  - `status`: Operation outcome (`success`, `error`)
- **Cardinality**: Low (7 operations x 2 statuses = 14 series)
- **Usage**: Track credential management API usage patterns and failure rates
- **Call Sites**: `admin_handler::handle_register_service`, `handle_list_clients`, `handle_get_client`, `handle_create_client`, `handle_update_client`, `handle_delete_client`, `handle_rotate_client_secret`, `handle_revoke_ephemeral_clients`

---

## HTTP Request Metrics

### `ac_http_requests_total`
- **Zero-init**: exempt — unbounded domain: status_code is a raw u16 (endpoint is bounded via normalize_path but status_code is not)
- **Type**: Counter
- **Description**: Total HTTP requests received across all endpoints
- **Labels**:
  - `method`: HTTP method (GET, POST, DELETE, etc.)
  - `endpoint`: Normalized request path (e.g., `/api/v1/auth/service/token`, `/api/v1/admin/clients/{id}`)
  - `status_code`: HTTP response status code (200, 400, 401, 404, 415, 500, etc.)
- **Cardinality**: Medium (~50 combinations, bounded by known paths and status codes)
- **Usage**: Track total request rate, error distribution by endpoint and status code
- **Note**: Captures ALL HTTP responses including framework-level errors (415, 400, 404, 405)

### `ac_http_request_duration_seconds`
- **Type**: Histogram
- **Description**: HTTP request duration across all endpoints
- **Labels**:
  - `method`: HTTP method
  - `endpoint`: Normalized request path
  - `status_code`: HTTP response status code
- **Buckets**: [0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000, 10.000]
- **SLO Target**: p95 < 200ms
- **Cardinality**: Medium (~50 combinations)
- **Usage**: Monitor request latency by endpoint, calculate percentiles for SLO tracking

---

## Prometheus Query Examples

### Request Rate (Total)
```promql
sum(rate(ac_token_issuance_total{job="ac-service-local"}[5m])) +
sum(rate(ac_jwks_requests_total{job="ac-service-local"}[5m]))
```

### Error Rate
```promql
sum(rate(ac_errors_total{job="ac-service-local"}[5m])) /
(sum(rate(ac_token_issuance_total{job="ac-service-local"}[5m])) +
 sum(rate(ac_jwks_requests_total{job="ac-service-local"}[5m])))
```

### Token Issuance p95 Latency
```promql
histogram_quantile(0.95,
  sum(rate(ac_token_issuance_duration_seconds_bucket{job="ac-service-local"}[5m])) by (le)
) * 1000
```

### Token Issuance Rate by Grant Type
```promql
sum(rate(ac_token_issuance_total{job="ac-service-local"}[5m])) by (grant_type)
```

### JWKS Cache Hit Rate
```promql
sum(rate(ac_jwks_requests_total{job="ac-service-local", cache_status="hit"}[5m])) /
sum(rate(ac_jwks_requests_total{job="ac-service-local"}[5m]))
```

---

## Dashboard Panels

The AC service Grafana dashboard (`infra/grafana/dashboards/ac-service.json`) includes:

1. **Request Rate**: Combined token issuance + JWKS requests
2. **Error Rate**: Errors / Total requests
3. **p95 Latency**: Token issuance latency at 95th percentile
4. **Tokens Issued (1h)**: Total tokens issued in the last hour
5. **Request Rate by Endpoint**: Token issuance (by grant type) and JWKS (by cache status)
6. **Request Rate by Status Code**: Token issuance by success/error status
7. **Request Latency Percentiles**: p50, p95, p99 latency over time
8. **Token Issuance Rate by Grant Type**: Breakdown by OAuth 2.0 grant type
9. **Authentication Attempts**: Success vs failure rates

---

## SLO Definitions

### Token Issuance Latency
- **SLI**: p99 token issuance duration
- **Threshold**: < 350ms
- **Window**: 30 days
- **Objective**: 99% of requests under threshold

### Token Validation Availability
- **SLI**: Successful validations / Total validations
- **Threshold**: 99.99%
- **Window**: 30 days
- **Note**: Currently not enforced (validation metrics not yet exported)

---

## Cardinality Management

All AC service metrics follow strict cardinality bounds per ADR-0011:

| Label | Bound | Values |
|-------|-------|--------|
| `grant_type` | 4 max | `client_credentials`, `authorization_code`, `refresh_token`, `password` |
| `status` | 2 | `success`, `error` |
| `error_category` | 7 | `authentication`, `authorization`, `cryptographic`, `internal`, `clock_skew`, `validation`, `none` (bounded by the `ErrorCategory` enum) |
| `operation` | Bounded by code | `select`, `insert`, `update`, `delete`, etc. |
| `table` | Bounded by schema | ~7 tables (`service_credentials`, `signing_keys`, `auth_events`, `users`, `user_roles`, `organizations`, etc.) |
| `cache_status` | 3 | `hit`, `miss`, `bypass` |
| `action` | 2 | `allowed`, `rejected` |

**Total Estimated Cardinality**: ~100 time series (well within Prometheus limits)

---

## References

- **ADR-0011**: Observability standards and metric naming conventions
- **Implementation**: `crates/ac-service/src/observability/metrics.rs`
- **Dashboard**: `infra/grafana/dashboards/ac-service.json`
- **PRR-0001**: Post-release review identifying dashboard metric name mismatches
