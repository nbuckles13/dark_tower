//! P1 Tests: GC telemetry proxy (`POST /api/v1/telemetry/v1/{metrics,traces}`)
//!
//! Cluster-level env-tests for the GC OTLP telemetry proxy introduced by task
//! #10. The `#[sqlx::test]` handler tests in `crates/gc-service/tests/` cover
//! handler logic against a postgres sidecar; these verify the DEPLOYED
//! configuration end-to-end: real user-auth (via AC), the real per-user rate
//! limit, the real two-tier size cap, the real Content-Type gate, and the real
//! deny-by-default PII filter forwarding to the real in-cluster OTel collector.
//!
//! # Verification of the PII filter (the crux — see devloop-output main.md §R1)
//! The dev OTel collector's debug exporter runs at `verbosity: normal`
//! (`infra/services/otel-collector/collector.yaml`), which logs metric/span
//! names+counts only — never attribute keys/values (a deliberate @security
//! control so PII never lands in the collector pod log). So the forwarded
//! attributes cannot be read from the collector's log. The filter is verified
//! by what IS observable: (1) a **202** is returned only after the handler
//! forwards the filtered bytes and the live collector accepts them
//! (`handlers/telemetry.rs:317-327`) — so 202 ⇔ collector reachable + accepted
//! (this also makes every test fail LOUDLY with a 502 if the collector is down);
//! (2) on the METRICS path, the test reads back ITS OWN series from Prometheus
//! — a gauge point carrying a per-run marker — and asserts the planted
//! attribute left no label on it (see "PII read-back" below for why each
//! planted attribute is one the collector would otherwise have stored).
//! No process-wide counter is read for the metrics path: GC's
//! `gc_telemetry_pii_attributes_dropped_total{kind}` cannot be attributed to
//! one request (its emission per kind is asserted in-process,
//! `crates/gc-service/tests/telemetry_proxy_tests.rs::telemetry_drops_pii_but_forwards_filtered_bytes`).
//! The TRACE path has no query backend (the collector's traces pipeline
//! exports to `debug` only), so a span's attributes cannot be read back here
//! at all: the span-level strip is proven on the forwarded bytes, in-process
//! (same gc-service file,
//! `media_kind_survives_on_a_metric_datapoint_and_is_stripped_from_spans_and_exemplars`,
//! and `gc-service/src/services/telemetry_filter.rs`'s
//! `filter_traces_drops_at_resource_scope_span_event_link`). Its env-test,
//! which could only wait on the counter, was deleted 2026-11-28.
//!
//! # Prerequisites
//! - Kind cluster with AC + GC deployed; AC `devtest` org seeded.
//! - GC telemetry config = the DEPLOYED `gc-service-config` values
//!   (`TELEMETRY_PROXY_MAX_BYTES`, `TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE`,
//!   per-pod in-memory limiter), read from the live GC pods' generation.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::auth_client::{TokenRequest, DEV_TEST_CLIENT_ID, DEV_TEST_CLIENT_SECRET};
use env_tests::fixtures::deployment_config::fetch_configmap;
use env_tests::fixtures::gc_client::GcClient;
use env_tests::fixtures::gc_fleet::{deployed, live_gc_pods};
use env_tests::fixtures::AuthClient;
use prost::Message;
use tokio::sync::OnceCell;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue, KeyValue, KeyValueList};
use opentelemetry_proto::tonic::metrics::v1::{
    metric::Data, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

// PII-filter verification reads Prometheus (the metrics tests their own
// marker series) — only under the `observability` feature (flows-only ⇒ the
// (g)/(h) tests degrade to 202-only).
#[cfg(feature = "observability")]
use env_tests::eventual::ConsistencyCategory;
#[cfg(feature = "observability")]
use env_tests::fixtures::PrometheusClient;

// ============================================================================
// Constants
// ============================================================================

/// The only Content-Type the proxy accepts (else 415).
const PROTOBUF_CT: &str = "application/x-protobuf";

/// The DEPLOYED GC telemetry limits and the serving replica count, read from
/// the live pods and their ONE `gc-service-config` generation (never retyped
/// and never read from the source tree, which can differ from what runs).
struct DeployedTelemetry {
    max_bytes: usize,
    burst: usize,
    replicas: usize,
}

async fn deployed_telemetry() -> DeployedTelemetry {
    let gc = live_gc_pods().await;
    let cm = fetch_configmap(&gc.configmap);
    let as_usize = |key: &str| {
        usize::try_from(deployed(&cm, key))
            .unwrap_or_else(|e| panic!("{key} does not fit usize: {e}"))
    };
    DeployedTelemetry {
        max_bytes: as_usize("TELEMETRY_PROXY_MAX_BYTES"),
        burst: as_usize("TELEMETRY_PROXY_RATE_LIMIT_PER_MINUTE"),
        replicas: gc.serving.len(),
    }
}

/// A body above the handler cap by 1/8 but below the route's `2×`
/// `DefaultBodyLimit` ceiling, so it reaches the HANDLER's load-bearing 413
/// gate rather than being dropped by the tower layer.
fn oversize_bytes(max_bytes: usize) -> usize {
    max_bytes + max_bytes / 8
}

// ============================================================================
// Shared scaffolding (mirrors 24_join_flow.rs)
// ============================================================================

/// Shared cluster connection (initialized once, reused across all tests).
static CLUSTER: OnceCell<ClusterConnection> = OnceCell::const_new();

/// Helper to get a cluster connection, verifying AC + GC are available.
async fn cluster() -> &'static ClusterConnection {
    CLUSTER
        .get_or_init(|| async {
            let cluster = ClusterConnection::new()
                .await
                .expect("Failed to connect to cluster - ensure port-forwards are running");
            cluster
                .check_ac_health()
                .await
                .expect("AC service must be running for telemetry proxy tests");
            cluster
                .check_gc_health()
                .await
                .expect("GC service must be running for telemetry proxy tests");
            cluster
        })
        .await
}

/// A user JWT registered for, and owned by, the calling test. No test here
/// shares a user: GC's telemetry rate limit is per `sub`, so a shared user
/// would let one test's traffic 429 another's.
async fn own_user_token(cluster: &ClusterConnection, display_name: &str) -> String {
    AuthClient::new(&cluster.ac_base_url)
        .register_owned_user(display_name)
        .await
        .token
}

/// A service (client-credentials) token — NOT a user token. The seeded
/// `test-client` credential (`infra/kind/scripts/deploy.sh:seed_test_data`) is the same one
/// `24_join_flow.rs` uses for its service-token rejection test.
async fn service_token(cluster: &ClusterConnection) -> String {
    let auth = AuthClient::new(&cluster.ac_base_url);
    let request =
        TokenRequest::client_credentials(DEV_TEST_CLIENT_ID, DEV_TEST_CLIENT_SECRET, "test:all");
    auth.issue_token(request)
        .await
        .expect("AC should issue a service token")
        .access_token
}

// ============================================================================
// OTLP payload builders (return ENCODED Vec<u8> bodies — mirrors the builder
// shape in crates/gc-service/tests/telemetry_proxy_tests.rs)
// ============================================================================

/// A `KeyValue` carrying a scalar string value.
fn string_attr(key: &str, val: &str) -> KeyValue {
    KeyValue {
        key_strindex: 0,
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(val.to_string())),
        }),
    }
}

/// A minimal, valid OTLP metrics export: one resource (allowlisted `org_id`
/// scalar only — survives the filter) with one gauge datapoint. Encodes, decodes,
/// filters to a no-op, and forwards cleanly → 202.
fn minimal_metrics_payload() -> Vec<u8> {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                entity_refs: vec![],
                attributes: vec![string_attr("org_id", "env-test")],
                dropped_attributes_count: 0,
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics: vec![Metric {
                    data: Some(Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint::default()],
                    })),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
    .encode_to_vec()
}

/// A minimal, valid OTLP traces export: one resource span with one clean span.
fn minimal_traces_payload() -> Vec<u8> {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                entity_refs: vec![],
                attributes: vec![string_attr("org_id", "env-test")],
                dropped_attributes_count: 0,
            }),
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans: vec![Span {
                    trace_id: vec![1u8; 16],
                    span_id: vec![1u8; 8],
                    name: "env-test-span".to_string(),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
    .encode_to_vec()
}

/// The value every planted attribute carries (synthetic, per R6).
const PLANTED_VALUE: &str = "synthetic-pii-marker";

/// A resource key GC's allowlist does NOT admit and that — forwarded — the
/// collector's Prometheus exporter turns into the series' `instance` label
/// (stored as [`PLANTED_RESOURCE_LABEL`]). See "PII read-back".
const PLANTED_RESOURCE_KEY: &str = "service.instance.id";

/// One gauge point of the exported probe metric at 0, stamped now, whose
/// `client_version` is a per-run MARKER (kept and shape-checked by the
/// collector) so the read-back selects this test's own series only.
fn pii_probe_point(marker: &str, extra: Vec<KeyValue>) -> NumberDataPoint {
    let mut attributes = vec![string_attr("client_version", marker)];
    attributes.extend(extra);
    NumberDataPoint {
        attributes,
        time_unix_nano: now_unix_ns(),
        value: Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(0)),
        ..Default::default()
    }
}

fn pii_probe_request(resource: Option<Resource>, data_points: Vec<NumberDataPoint>) -> Vec<u8> {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource,
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics: vec![Metric {
                    name: MEDIA_KIND_PROBE_METRIC.to_string(),
                    data: Some(Data::Gauge(Gauge { data_points })),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
    .encode_to_vec()
}

/// (g) builder: two non-allowlisted attribute keys at RESOURCE level (synthetic
/// values per R6) beside the allowlisted `service.name`, which survives and
/// carries `service` (the read-back's positive control). The one point is
/// `marker`'s.
fn metrics_payload_pii_resource(marker: &str, service: &str) -> Vec<u8> {
    pii_probe_request(
        Some(Resource {
            entity_refs: vec![],
            attributes: vec![
                string_attr("service.name", service), // allowlisted scalar → kept
                string_attr(PLANTED_RESOURCE_KEY, PLANTED_VALUE), // → dropped
                string_attr("dt_not_allowlisted", PLANTED_VALUE), // → dropped
            ],
            dropped_attributes_count: 0,
        }),
        vec![pii_probe_point(marker, vec![])],
    )
}

/// A datapoint key GC admits on metric datapoints, and the scalar value the
/// control point carries on it.
const PLANTED_DATAPOINT_KEY: &str = "reason";
const CONTROL_REASON: &str = "env_test_control";

/// (h) builder: an ALLOWLISTED datapoint key ([`PLANTED_DATAPOINT_KEY`]) whose
/// value is a NON-scalar (`KvlistValue` carrying a synthetic value) on
/// `planted`'s point — the scalar-only rule drops the whole attribute — and
/// the same key with a SCALAR on `control`'s point, which survives. (Not
/// `org_id`: GC stamps that key from the authenticated claim on every
/// datapoint, so what a client sent on it is not readable afterwards.)
fn metrics_payload_pii_nonscalar_datapoint(planted: &str, control: &str) -> Vec<u8> {
    let nested = Value::KvlistValue(KeyValueList {
        values: vec![string_attr("smuggled", PLANTED_VALUE)],
    });
    pii_probe_request(
        None,
        vec![
            pii_probe_point(
                planted,
                vec![KeyValue {
                    key_strindex: 0,
                    key: PLANTED_DATAPOINT_KEY.to_string(),
                    value: Some(AnyValue {
                        value: Some(nested),
                    }),
                }],
            ),
            pii_probe_point(
                control,
                vec![string_attr(PLANTED_DATAPOINT_KEY, CONTROL_REASON)],
            ),
        ],
    )
}

// ============================================================================
// PII read-back (metrics path): the test's OWN marker series, from Prometheus.
//
// "The planted attribute left no label" is only evidence if the pipeline past
// GC would have STORED it. Most planted attributes would not be: the collector
// keeps an explicit datapoint key list (`keep_keys`) and does not copy resource
// attributes onto series (`resource_to_telemetry_conversion: false`), so a
// `dt_not_allowlisted` key is absent from Prometheus whether or not GC dropped
// it. Each test therefore plants an attribute the collector DOES surface, and
// carries a control showing the neighbouring attribute came through:
//
// - RESOURCE: `service.instance.id` (not in GC's allowlist). The collector's
//   Prometheus exporter maps it to the series' `instance`, which Prometheus
//   stores as `exported_instance` — exactly as it maps the allowlisted
//   `service.name` to `exported_job`, the control.
// - DATAPOINT: a non-scalar on `reason` (a key GC admits on datapoints and the
//   collector keeps). Forwarded, the collector's shape rule rewrites it to
//   `reason="invalid"`; dropped by GC, the series has no `reason` at all. The
//   control point's scalar `reason` arrives intact.
//
// Both "would have been stored" facts were observed on the deployed collector
// by posting the same attributes to it directly (2026-11-28); they follow
// from `infra/services/otel-collector/collector.yaml` and are re-proved on
// every run only through their controls.
// ============================================================================

/// The label Prometheus stores a scraped series' own `instance` under (the
/// scrape target's `instance` wins; `honor_labels` is off for the collector
/// job, which is also why the control reads `exported_job`).
#[cfg(feature = "observability")]
const PLANTED_RESOURCE_LABEL: &str = "exported_instance";
#[cfg(feature = "observability")]
const CONTROL_RESOURCE_LABEL: &str = "exported_job";

/// The probe series carrying each of `markers` as `client_version`, once every
/// marker has at least one (the positive control every read-back needs: only
/// then is a label's absence meaningful). Returned grouped in `markers` order.
///
/// # Panics
/// `triage` if a marker's series never reaches Prometheus within the
/// `MetricsScrape` budget.
#[cfg(feature = "observability")]
async fn marker_series(
    cluster: &'static ClusterConnection,
    markers: &[String],
    triage: &str,
) -> Vec<Vec<std::collections::HashMap<String, String>>> {
    let selector = format!(
        "{MEDIA_KIND_PROBE_METRIC}{{client_version=~\"{}\"}}",
        markers.join("|")
    );
    let grouped = |result: &[env_tests::fixtures::metrics::QueryResult]| {
        markers
            .iter()
            .map(|m| {
                result
                    .iter()
                    .filter(|s| s.metric.get("client_version") == Some(m))
                    .map(|s| s.metric.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let arrived =
        env_tests::eventual::assert_eventually(ConsistencyCategory::MetricsScrape, || {
            let prom = PrometheusClient::new(&cluster.prometheus_base_url);
            let (selector, found) = (selector.clone(), std::sync::Arc::clone(&found));
            let grouped = &grouped;
            async move {
                let Ok(r) = prom.query_promql(&selector).await else {
                    return false;
                };
                let by_marker = grouped(&r.data.result);
                let all = by_marker.iter().all(|series| !series.is_empty());
                *found.lock().expect("not poisoned") = by_marker;
                all
            }
        })
        .await;
    assert!(
        arrived.is_ok(),
        "{triage}: the marker series {markers:?} never reached Prometheus via GC -> collector \
         -> scrape. Every assertion on their labels would be vacuous; investigate the collector \
         name filter / scrape first."
    );
    let by_marker = found.lock().expect("not poisoned").clone();
    by_marker
}

// ============================================================================
// Metrics: auth + size + content-type
// ============================================================================

/// (a) Authenticated user POST of a minimal valid OTLP-metrics payload → 202.
///
/// Also the collector-liveness detector (verification-matrix b): a 202 is
/// returned only after the filtered bytes are forwarded AND the live collector
/// accepts them, so a down/unreachable collector surfaces here as a 502.
#[tokio::test]
async fn test_metrics_authed_post_returns_202() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 1").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(token),
            Some(PROTOBUF_CT),
            minimal_metrics_payload(),
        )
        .await
        .expect("network request should succeed");

    let status = resp.status().as_u16();
    assert_eq!(
        status, 202,
        "authed minimal OTLP-metrics POST should be 202 Accepted; got {status} \
         (a 502 here means the GC→collector forward failed — collector down/unreachable)"
    );
}

/// (b) Unauthenticated POST → 401.
#[tokio::test]
async fn test_metrics_unauthenticated_returns_401() {
    let cluster = cluster().await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            None,
            Some(PROTOBUF_CT),
            minimal_metrics_payload(),
        )
        .await
        .expect("network request should succeed");

    assert_eq!(
        resp.status().as_u16(),
        401,
        "unauthenticated telemetry POST should be rejected by require_user_auth (401)"
    );
}

/// (c) Service (client-credentials) token → 401.
///
/// `require_user_auth` validates the token as a USER token (`validate_user`),
/// which rejects a service token — matches `24_join_flow.rs`'s ruling that GC
/// returns 401 (not 403) for a service token on a user-auth route.
#[tokio::test]
async fn test_metrics_service_token_returns_401() {
    let cluster = cluster().await;
    let svc_token = service_token(cluster).await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(&svc_token),
            Some(PROTOBUF_CT),
            minimal_metrics_payload(),
        )
        .await
        .expect("network request should succeed");

    assert_eq!(
        resp.status().as_u16(),
        401,
        "a service token must be rejected by require_user_auth (401)"
    );
}

/// (d) Oversize body (> max_bytes) → 413.
#[tokio::test]
async fn test_metrics_oversize_returns_413() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 2").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    // Above the handler cap, below the 2x layer ceiling, so it exercises the
    // handler's load-bearing 413 gate (not the tower layer).
    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(token),
            Some(PROTOBUF_CT),
            vec![0u8; oversize_bytes(deployed_telemetry().await.max_bytes)],
        )
        .await
        .expect("network request should succeed");

    assert_eq!(
        resp.status().as_u16(),
        413,
        "a body above the configured max_bytes should be rejected with 413"
    );
}

/// (e) Wrong Content-Type → 415.
#[tokio::test]
async fn test_metrics_wrong_content_type_returns_415() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 3").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(token),
            Some("application/json"),
            minimal_metrics_payload(),
        )
        .await
        .expect("network request should succeed");

    assert_eq!(
        resp.status().as_u16(),
        415,
        "a non-protobuf Content-Type should be rejected with 415"
    );
}

// ============================================================================
// Traces: parallel-structure subset (auth)
// ============================================================================

/// (t-a) Authenticated user POST of a minimal valid OTLP-traces payload → 202.
#[tokio::test]
async fn test_traces_authed_post_returns_202() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 4").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry(
            "traces",
            Some(token),
            Some(PROTOBUF_CT),
            minimal_traces_payload(),
        )
        .await
        .expect("network request should succeed");

    let status = resp.status().as_u16();
    assert_eq!(
        status, 202,
        "authed minimal OTLP-traces POST should be 202 Accepted; got {status} \
         (a 502 here means the GC→collector forward failed — collector down/unreachable)"
    );
}

/// (t-b) Unauthenticated traces POST → 401.
#[tokio::test]
async fn test_traces_unauthenticated_returns_401() {
    let cluster = cluster().await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let resp = gc
        .raw_ingest_telemetry("traces", None, Some(PROTOBUF_CT), minimal_traces_payload())
        .await
        .expect("network request should succeed");

    assert_eq!(
        resp.status().as_u16(),
        401,
        "unauthenticated traces POST should be rejected by require_user_auth (401)"
    );
}

// ============================================================================
// Metrics: per-user rate limit (C1′ — ratified by @test)
// ============================================================================

/// (f) Per-user rate limit → at least one 429 under a concurrent burst.
///
/// The telemetry GCRA limiter is per-pod, in-memory (`handlers/telemetry.rs`),
/// and GC runs 2 replicas behind a load-balancing NodePort, so a single user's
/// requests are split across pods. We fire m concurrent POSTs (wall-clock ≪ the
/// 1/sec replenishment window) on a DEDICATED user `sub` so the burst is
/// attributable and isolated from the shared user's window (matrix-d).
#[tokio::test]
async fn test_metrics_rate_limit_returns_429() {
    let cluster = cluster().await;
    let token: std::sync::Arc<str> = own_user_token(cluster, "Telemetry Rate-Limit User")
        .await
        .into();
    let gc = std::sync::Arc::new(GcClient::new(&cluster.gc_base_url));

    // m > serving replicas × telemetry burst ⇒ ≥1 pod exceeds its burst ⇒ ≥1 429
    // guaranteed. Both are read from the live deployment.
    let deployed = deployed_telemetry().await;
    let m = deployed.replicas * deployed.burst + 10;

    let mut set = tokio::task::JoinSet::new();
    for _ in 0..m {
        let gc = gc.clone();
        let token = token.clone();
        set.spawn(async move {
            gc.raw_ingest_telemetry(
                "metrics",
                Some(&token),
                Some(PROTOBUF_CT),
                minimal_metrics_payload(),
            )
            .await
            .map(|r| r.status().as_u16())
        });
    }

    let (mut n_202, mut n_429, mut n_other, mut n_err) = (0u32, 0u32, 0u32, 0u32);
    while let Some(joined) = set.join_next().await {
        match joined.expect("rate-limit request task should not panic") {
            Ok(202) => n_202 += 1,
            Ok(429) => n_429 += 1,
            Ok(_) => n_other += 1,
            Err(_) => n_err += 1, // reqwest network error
        }
    }

    // PRIMARY (collector-independent: the GCRA `check_key` precedes the collector forward).
    assert!(
        n_429 >= 1,
        "expected >=1 of {m} concurrent telemetry POSTs to be rate-limited (429); \
         got n_202={n_202} n_429={n_429} n_other={n_other} n_err={n_err}. \
         m must exceed replicas x burst (both read from the live deployment)."
    );
    // SECONDARY collector-liveness (matrix b): some POSTs were accepted + forwarded.
    // Under a down collector these would be 502 (counted in n_other), failing loudly here.
    assert!(
        n_202 >= 1,
        "expected >=1 accepted (202) among {m} POSTs; got n_202={n_202} n_429={n_429} \
         n_other={n_other} n_err={n_err} (all-non-202 suggests the GC->collector forward is failing)"
    );
}

// ============================================================================
// PII filter (C2′ — ratified). Each test plants at a DISTINCT nesting level.
// Under `flows`-only these degrade to 202-only (filter strips, not rejects);
// under `observability` they ALSO read back their own marker series and assert
// the planted attribute left no label on it.
// ============================================================================

/// (g) Non-allowlisted attribute key (RESOURCE level) → 202 (filtered, not
/// rejected) + this test's own series reached Prometheus without it.
#[tokio::test]
async fn test_metrics_pii_nonallowlisted_key_filtered() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 5").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let run = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let marker = format!("et31-pii-res-{run}");
    let service = format!("et31-pii-svc-{run}");

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(token),
            Some(PROTOBUF_CT),
            metrics_payload_pii_resource(&marker, &service),
        )
        .await
        .expect("network request should succeed");
    assert_eq!(
        resp.status().as_u16(),
        202,
        "a non-allowlisted attribute must be FILTERED (202), not rejected; \
         a 502 here means the GC→collector forward failed (collector down)"
    );

    #[cfg(feature = "observability")]
    {
        let mine = marker_series(cluster, &[marker], "pii-resource-probe-not-stored")
            .await
            .remove(0);
        assert_eq!(
            mine.len(),
            1,
            "pii-resource-filter: one point was posted; got {mine:?}"
        );
        // Control: the allowlisted resource attribute beside the planted one
        // shaped this series, so resource attributes do reach it.
        assert_eq!(
            mine[0].get(CONTROL_RESOURCE_LABEL),
            Some(&service),
            "pii-resource-filter: the allowlisted `service.name` must arrive as \
             {CONTROL_RESOURCE_LABEL}; without it the absence below proves nothing. Got {mine:?}"
        );
        assert!(
            !mine[0].contains_key(PLANTED_RESOURCE_LABEL),
            "pii-resource-filter: the non-allowlisted resource key `{PLANTED_RESOURCE_KEY}` \
             reached the collector and was stored as {PLANTED_RESOURCE_LABEL} — the deployed GC \
             filter did not drop it. Got {mine:?}"
        );
        assert!(
            !mine[0].values().any(|v| v.contains(PLANTED_VALUE)),
            "pii-resource-filter: the planted value was stored on the series: {mine:?}"
        );
    }
}

/// (h) Non-scalar value on an ALLOWLISTED key (DATAPOINT level) → 202 + this
/// test's own series reached Prometheus without that attribute (scalar-only
/// rule), while the control point's scalar on the same key arrived.
#[tokio::test]
async fn test_metrics_pii_nonscalar_value_dropped() {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 6").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let run = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let planted = format!("et31-pii-dp-{run}");
    let control = format!("et31-pii-dpc-{run}");

    let resp = gc
        .raw_ingest_telemetry(
            "metrics",
            Some(token),
            Some(PROTOBUF_CT),
            metrics_payload_pii_nonscalar_datapoint(&planted, &control),
        )
        .await
        .expect("network request should succeed");
    assert_eq!(
        resp.status().as_u16(),
        202,
        "a non-scalar value on an allowlisted key must be FILTERED (202), not rejected; \
         a 502 here means the GC→collector forward failed (collector down)"
    );

    #[cfg(feature = "observability")]
    {
        let series = marker_series(
            cluster,
            &[planted, control],
            "pii-datapoint-probe-not-stored",
        )
        .await;
        let reasons = |i: usize| -> Vec<Option<&String>> {
            series[i]
                .iter()
                .map(|s| s.get(PLANTED_DATAPOINT_KEY))
                .collect()
        };
        // Control: a scalar on the same key, in the same export, is stored.
        assert_eq!(
            reasons(1),
            vec![Some(&CONTROL_REASON.to_string())],
            "pii-datapoint-filter: the control point's scalar `{PLANTED_DATAPOINT_KEY}` must \
             arrive intact; without it the absence below proves nothing. Got {:?}",
            series[1]
        );
        assert_eq!(
            reasons(0),
            vec![None],
            "pii-datapoint-filter: the planted point must arrive as exactly one series with NO \
             `{PLANTED_DATAPOINT_KEY}` label. `invalid` means the non-scalar reached the \
             collector (its shape rule rewrote it) — the deployed GC filter did not drop it. \
             Got {:?}",
            series[0]
        );
        assert!(
            !series[0]
                .iter()
                .any(|s| s.values().any(|v| v.contains(PLANTED_VALUE))),
            "pii-datapoint-filter: the planted value was stored on the series: {:?}",
            series[0]
        );
    }
}

// ============================================================================
// Story 3 R-29 (+ `content_kind`, 2026-10-26): the collector's EXACT kind
// value rules, end to end
// ============================================================================

/// The kind label keys (pinned against `common` in the hygiene kernel).
#[cfg(feature = "observability")]
use env_tests::fixtures::metric_hygiene::{CONTENT_KIND_KEY, MEDIA_KIND_KEY};

/// An EXPORTED, per-kind client name that NO alert selects on, written at
/// value 0 (also the PII read-back's probe metric). Not `frames_received`: that
/// feeds `MCMediaMissingKeyMaterial`, and these probes plant `bogus` and
/// non-string kind values. A gauge also sidesteps `delta_to_cumulative`
/// temporality.
const MEDIA_KIND_PROBE_METRIC: &str = "dt_client_media_send_queue_depth";

/// One gauge datapoint at 0 whose `client_version` is a per-case MARKER (kept
/// and shape-checked by the collector), so the read-back selects only this
/// run's case and a stale series from an earlier run cannot satisfy it.
#[cfg(feature = "observability")]
fn media_kind_probe_point(
    key: &str,
    companion: (&str, &str),
    marker: &str,
    kind: Option<Value>,
) -> NumberDataPoint {
    let mut attributes = vec![
        string_attr("client_version", marker),
        string_attr("key_custody", "operator"),
    ];
    if let Some(v) = kind {
        // The other kind key, valid: a LONE kind key is poisoned to
        // invalid/invalid by the collector's pair rules (all or none), which
        // would mask the value rule under test.
        attributes.push(string_attr(companion.0, companion.1));
        attributes.push(KeyValue {
            key_strindex: 0,
            key: key.to_string(),
            value: Some(AnyValue { value: Some(v) }),
        });
    }
    NumberDataPoint {
        attributes,
        time_unix_nano: now_unix_ns(),
        value: Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(0)),
        ..Default::default()
    }
}

/// (r29) The collector's `media_kind` value rule FIRES and APPLIES: posted
/// through the real GC proxy (user JWT) into the deployed Kind collector, a
/// `video` value reaches Prometheus intact, a `bogus` one arrives as `invalid`
/// (and never as `bogus`), and a non-string one arrives as `invalid`.
///
/// GC deliberately does not value-check `media_kind`, so the collector rule is
/// the only value bound; this is the proof it is live in the deployed config
/// (the Kind overlay loads `infra/services/otel-collector/collector.yaml`
/// verbatim through its content-addressed `configMapGenerator`).
///
/// Observability-only: without Prometheus this proves nothing, so it does not
/// degrade to a 202-only check.
#[cfg(feature = "observability")]
#[tokio::test]
async fn test_metrics_media_kind_value_rule_fires_and_applies() {
    kind_value_rule_fires_and_applies(
        MEDIA_KIND_KEY,
        "video",
        (CONTENT_KIND_KEY, "main"),
        "mk",
        "^(audio|video)$",
    )
    .await;
}

/// (2026-10-26) The `content_kind` twin: same three cases plus `absent`, under
/// the collector's exact `^(main|screen)$` rule. Each probe also carries a
/// valid `media_kind` (a lone key is poisoned by the pair rules); only the
/// probed key is asserted.
#[cfg(feature = "observability")]
#[tokio::test]
async fn test_metrics_content_kind_value_rule_fires_and_applies() {
    kind_value_rule_fires_and_applies(
        CONTENT_KIND_KEY,
        "main",
        (MEDIA_KIND_KEY, "audio"),
        "ck",
        "^(main|screen)$",
    )
    .await;
}

#[cfg(feature = "observability")]
async fn kind_value_rule_fires_and_applies(
    key: &str,
    good: &str,
    companion: (&str, &str),
    tag: &str,
    rule: &str,
) {
    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 8").await;
    let gc = GcClient::new(&cluster.gc_base_url);

    let run = &uuid::Uuid::new_v4().simple().to_string()[..8];
    // (case, sent value, expected stored value). `absent` stands in for the
    // KIND-FREE session series (KEK, roster, capture source): the collector rule
    // is not name-scoped, so a probe sent with NO media_kind proves the
    // `!= nil` conjunct live — it must arrive with no media_kind at all, never
    // `invalid`.
    let cases: [(&str, Option<Value>, Option<&str>); 4] = [
        (good, Some(Value::StringValue(good.into())), Some(good)),
        (
            "bogus",
            Some(Value::StringValue("bogus".into())),
            Some("invalid"),
        ),
        ("int", Some(Value::IntValue(7)), Some("invalid")),
        ("absent", None, None),
    ];
    let markers: Vec<String> = cases
        .iter()
        .map(|(name, _, _)| format!("et31-{tag}-{name}-{run}"))
        .collect();

    let body = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: None,
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics: vec![Metric {
                    name: MEDIA_KIND_PROBE_METRIC.to_string(),
                    data: Some(Data::Gauge(Gauge {
                        data_points: cases
                            .iter()
                            .zip(&markers)
                            .map(|((_, v, _), m)| {
                                media_kind_probe_point(key, companion, m, v.clone())
                            })
                            .collect(),
                    })),
                    ..Default::default()
                }],
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
    .encode_to_vec();

    let resp = gc
        .raw_ingest_telemetry("metrics", Some(token), Some(PROTOBUF_CT), body)
        .await
        .expect("network request should succeed");
    assert_eq!(
        resp.status().as_u16(),
        202,
        "media_kind probe POST must be accepted"
    );

    // Positive control: every marker's series arrived. Only then are the
    // per-case value checks (including "bogus is absent") meaningful.
    let result = marker_series(cluster, &markers, "media-kind-probe-not-stored").await;
    for ((name, _, want), mine) in cases.iter().zip(&result) {
        let kinds: Vec<Option<&String>> = mine.iter().map(|s| s.get(key)).collect();
        assert_eq!(
            kinds,
            vec![want.map(str::to_string).as_ref()],
            "media-kind-value-rule: case `{name}` must arrive as exactly one series with \
             {key}={want:?}; got {kinds:?}. `bogus`/int surviving means the \
             collector's exact `{rule}` rewrite is not in the deployed config; \
             `{good}` rewritten means the rule is over-tight; `absent` acquiring a value \
             means the rule's `!= nil` guard is broken and kind-free series are being \
             stamped `invalid`."
        );
    }
    assert!(
        !result
            .iter()
            .flatten()
            .any(|s| s.get(key).map(String::as_str) == Some("bogus")),
        "media-kind-value-rule: a `{key}=\"bogus\"` series was stored"
    );
}

// ============================================================================
// R-27 / story 3 R-29: the pipe carries the client frame counters intact
// (moved here from the browser e2e read-backs, 2026-11-28)
// ============================================================================

/// The pipe GC -> collector -> Prometheus stores the SDK's sent and received
/// frame counters under their EXACT exported names (the `_total` suffix
/// neither lost nor doubled) with EXACTLY the kind labels they were sent with
/// — `media_kind="audio"|"video"`, `content_kind="main"` — and invents no
/// series of either name without them.
///
/// This test is a simulated client: it posts the same OTLP a browser's SDK
/// exports (DELTA monotonic sums, one datapoint per published kind) through
/// the real GC proxy with a user JWT, marked with a per-TEST `client_version`,
/// and reads back ONLY its own marked series. So the stored set is compared
/// EXACTLY with the posted set: nothing missing (a stripped or rewritten kind
/// label, a renamed metric), nothing extra (a kind-less twin).
///
/// The names and label values are the SDK's
/// (`fixtures::client_frame_series`, pinned to the emitter's source). That the
/// SDK itself emits them so is its own unit test
/// (`packages/sdk-core/src/media/setup/__tests__/mediaMetrics.test.ts`, "the
/// frame counters the export pipe carries").
///
/// Presence and label shape only: no value is compared with anything.
#[cfg(feature = "observability")]
#[tokio::test]
async fn test_client_frame_counters_keep_their_names_and_kind_labels() {
    use env_tests::fixtures::client_frame_series::{FRAMES_RECEIVED, FRAMES_SENT, PUBLISHED_KINDS};
    use std::collections::BTreeSet;

    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 10").await;
    let gc = GcClient::new(&cluster.gc_base_url);
    let marker = format!(
        "et31-fc-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );

    // (name, media_kind, content_kind) of every series posted.
    let posted: BTreeSet<(String, String, String)> = [FRAMES_SENT, FRAMES_RECEIVED]
        .into_iter()
        .flat_map(|name| {
            PUBLISHED_KINDS.map(|k| {
                (
                    name.to_string(),
                    k.media_kind.to_string(),
                    k.content_kind.to_string(),
                )
            })
        })
        .collect();
    let time = now_unix_ns();
    let start = time - 10_000_000_000;
    let metrics: Vec<Metric> = posted
        .iter()
        .map(|(name, media_kind, content_kind)| {
            delta_counter(
                name,
                1,
                vec![
                    string_attr("client_version", &marker),
                    string_attr("key_custody", "operator"),
                    string_attr(MEDIA_KIND_KEY, media_kind),
                    string_attr(CONTENT_KIND_KEY, content_kind),
                ],
                start,
                time,
            )
        })
        .collect();
    let body = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: None,
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
    .encode_to_vec();
    let resp = gc
        .raw_ingest_telemetry("metrics", Some(token), Some(PROTOBUF_CT), body)
        .await
        .expect("network request should succeed");
    assert_eq!(
        resp.status().as_u16(),
        202,
        "the frame-counter POST must be accepted"
    );

    // Everything stored under EITHER name for this test's marker. The regex is
    // anchored by Prometheus, so a name that lost or doubled `_total` does not
    // match — it shows up as a missing series below.
    let selector =
        format!("{{__name__=~\"{FRAMES_SENT}|{FRAMES_RECEIVED}\",client_version=\"{marker}\"}}");
    let stored_now = || async {
        let prom = PrometheusClient::new(&cluster.prometheus_base_url);
        prom.query_promql(&selector).await.ok().map(|r| {
            r.data
                .result
                .iter()
                .map(|s| {
                    let label = |k: &str| s.metric.get(k).cloned();
                    (
                        label("__name__").unwrap_or_default(),
                        label(MEDIA_KIND_KEY),
                        label(CONTENT_KIND_KEY),
                    )
                })
                .collect::<Vec<_>>()
        })
    };
    let want: Vec<(String, Option<String>, Option<String>)> = posted
        .iter()
        .map(|(n, m, c)| (n.clone(), Some(m.clone()), Some(c.clone())))
        .collect();
    // Positive control first: every posted series arrived. Only then is "no
    // other series of this marker exists" meaningful.
    let arrived =
        env_tests::eventual::assert_eventually(ConsistencyCategory::MetricsScrape, || async {
            stored_now()
                .await
                .is_some_and(|stored| want.iter().all(|w| stored.contains(w)))
        })
        .await;
    let mut stored = stored_now()
        .await
        .expect("Prometheus answers the read-back query");
    stored.sort();
    assert!(
        arrived.is_ok(),
        "client-frame-series-not-stored: not every posted frame-counter series reached \
         Prometheus via GC -> collector -> scrape under its exact name with its kind labels. \
         Posted (name, media_kind, content_kind): {want:?}. Stored for this test's marker: \
         {stored:?}. A series stored with `invalid` or without a kind label means a hop rewrote \
         or stripped it (GC MEDIA_DATAPOINT_EXTRA / collector keep_keys and value rules); nothing \
         stored under a name means the name did not survive the export."
    );
    assert_eq!(
        stored, want,
        "client-frame-series-extra: the pipe stored a frame-counter series this test did not \
         post — a twin missing `{MEDIA_KIND_KEY}` or `{CONTENT_KIND_KEY}`, or one with a rewritten \
         kind value"
    );
}

// ============================================================================
// Story 3 OBS-B: FIRE + APPLY for the client video alert rules
// (ClientVideoServerMutedSenderFrames A5, ClientVideoDecodeErrorRatio A6,
// ClientVideoSlotUnfulfilled A9)
// ============================================================================

/// The client alert rules file the FIRE probes derive their expressions from.
#[cfg(feature = "observability")]
const CLIENT_RULES_FILE: &str = "client-alerts.yaml";

fn now_unix_ns() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos(),
    )
    .expect("timestamp fits u64")
}

/// Datapoint attributes for a FIRE post: the per-run marker, the constant
/// custody, the video kind and (when the selector needs it) a reason. Nothing
/// else — no identity of any kind.
#[cfg(feature = "observability")]
fn fire_attrs(marker: &str, reason: Option<&str>) -> Vec<KeyValue> {
    let mut v = vec![
        string_attr("client_version", marker),
        string_attr("key_custody", "operator"),
        string_attr(env_tests::fixtures::metric_hygiene::MEDIA_KIND_KEY, "video"),
        // The video alerts select the camera (`content_kind="main"`) since
        // 2026-10-26 (label-taxonomy.md §query rule).
        string_attr(
            env_tests::fixtures::metric_hygiene::CONTENT_KIND_KEY,
            "main",
        ),
    ];
    if let Some(r) = reason {
        v.push(string_attr("reason", r));
    }
    v
}

/// One DELTA monotonic Sum datapoint, as the SDK exports a counter.
#[cfg(feature = "observability")]
fn delta_counter(name: &str, value: i64, attrs: Vec<KeyValue>, start: u64, time: u64) -> Metric {
    use opentelemetry_proto::tonic::metrics::v1::{number_data_point, AggregationTemporality, Sum};
    Metric {
        name: name.to_string(),
        data: Some(Data::Sum(Sum {
            data_points: vec![NumberDataPoint {
                attributes: attrs,
                start_time_unix_nano: start,
                time_unix_nano: time,
                value: Some(number_data_point::Value::AsInt(value)),
                ..Default::default()
            }],
            aggregation_temporality: AggregationTemporality::Delta as i32,
            is_monotonic: true,
        })),
        ..Default::default()
    }
}

/// One DELTA histogram datapoint with `count` observations of `value` each.
#[cfg(feature = "observability")]
fn delta_histogram(
    name: &str,
    bounds: &[f64],
    value: f64,
    count: u64,
    attrs: Vec<KeyValue>,
    start: u64,
    time: u64,
) -> Metric {
    use opentelemetry_proto::tonic::metrics::v1::{
        AggregationTemporality, Histogram, HistogramDataPoint,
    };
    let idx = bounds
        .iter()
        .position(|b| value <= *b)
        .unwrap_or(bounds.len());
    let mut bucket_counts = vec![0_u64; bounds.len() + 1];
    bucket_counts[idx] = count;
    Metric {
        name: name.to_string(),
        data: Some(Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint {
                attributes: attrs,
                start_time_unix_nano: start,
                time_unix_nano: time,
                count,
                sum: Some(value * count as f64),
                bucket_counts,
                explicit_bounds: bounds.to_vec(),
                ..Default::default()
            }],
            aggregation_temporality: AggregationTemporality::Delta as i32,
        })),
        ..Default::default()
    }
}

/// `SLOT_UNFULFILLED_BUCKETS_MS` read out of the SDK source (its SSoT).
/// COULD-NOT-EVALUATE if the const cannot be found or parsed.
#[cfg(feature = "observability")]
fn sdk_slot_unfulfilled_bounds() -> Vec<f64> {
    use env_tests::fixtures::alert_rules_loaded::{ts_numeric_array_const, SDK_MEDIA_METRICS_TS};
    let path = env_tests::repo_root().join(SDK_MEDIA_METRICS_TS);
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: cannot read {}: {e}", path.display()));
    ts_numeric_array_const(&src, "SLOT_UNFULFILLED_BUCKETS_MS")
        .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: {SDK_MEDIA_METRICS_TS}: {e}"))
}

/// (story 3 OBS-B) The client video alert rules FIRE and APPLY on the deployed
/// pipeline: GC proxy (user JWT) -> collector (`delta_to_cumulative`) ->
/// Prometheus scrape -> the rule's OWN expression.
///
/// For each rule the committed expr is read from `client-alerts.yaml`, and ONE
/// matcher (`client_version="<per-run marker>"`) is added to each `dt_client_*`
/// selector by the span-based kernel — nothing else changes, and the MC gauge
/// selector A9 compares against is untouched. So the marked expr can be
/// satisfied only by THIS run's posts: it must be EMPTY before them and
/// NON-EMPTY after. The `for:` duration is never waited out, and no latency
/// number is asserted: the A9 observation value is derived from the live MC
/// gauge (twice the rule's bound), never a literal.
///
/// Env-tests are Rust, so the "patched client" of A5 (a receiver reporting
/// `sender_server_muted` drops) is this authenticated OTLP post of the
/// counter, the same bytes a browser would send.
///
/// Counters and histograms are DELTA, as the SDK exports them; two posts are
/// sent, the second only after the first is visible in Prometheus (so they land
/// in different scrapes), so `rate()` sees an increase. Two requests, each
/// carrying all four series (A5's drops, A6's decoder errors and accepted
/// frames, A9's histogram), well inside GC's per-user rate limit.
///
/// This is the FIRE of the client pipeline. The client rules' APPLY is carried
/// by `dt-guard client-metrics-export` (names, label keys),
/// `packages/web-app/tests/clientMetricNames.test.ts` (names, label values) and
/// `test_client_frame_counters_keep_their_names_and_kind_labels` (the live pipe).
#[cfg(feature = "observability")]
#[tokio::test]
async fn test_story3_client_video_alerts_fire_and_apply() {
    use env_tests::fixtures::alert_rules_loaded::{committed_alert_expr, inject_marker};
    use env_tests::fixtures::metrics::{
        eventually_returns_series, mc_video_min_keyframe_interval_seconds,
    };

    let cluster = cluster().await;
    let token = &own_user_token(cluster, "Telemetry User 9").await;
    let gc = GcClient::new(&cluster.gc_base_url);
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);

    let run = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let cases = [
        ("ClientVideoServerMutedSenderFrames", "a5"),
        ("ClientVideoDecodeErrorRatio", "a6"),
        ("ClientVideoSlotUnfulfilled", "a9"),
    ];
    let mut marked = Vec::new();
    for (alert, short) in cases {
        let expr = committed_alert_expr(CLIENT_RULES_FILE, alert);
        let marker = format!("et31-fire-{short}-{run}");
        let (m, n) = inject_marker(&expr, "dt_client_", "client_version", &marker)
            .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: marking `{alert}`: {e}"));
        assert!(
            n >= 1,
            "COULD-NOT-EVALUATE: `{alert}` has no dt_client_ selector to mark: {expr}"
        );
        // Precondition: nothing but this run's (not yet sent) posts can match.
        let pre = prom
            .query_promql(&m)
            .await
            .unwrap_or_else(|e| panic!("COULD-NOT-EVALUATE: `{m}` failed: {e}"));
        assert!(
            pre.data.result.is_empty(),
            "FIRE-PRECONDITION-NOT-EMPTY: `{alert}`'s marked expression already returns a \
             series before this run posted anything; the marker is per run, so the probe is \
             not isolated: {m}"
        );
        marked.push((alert, marker, m));
    }

    // A9's observation: twice the rule's bound, derived from the LIVE gauge.
    let interval = mc_video_min_keyframe_interval_seconds(&prom).await;
    let a9_value_ms = 2.0 * 10.0 * 1000.0 * interval;
    let bounds = sdk_slot_unfulfilled_bounds();

    let body = |start: u64, time: u64| -> Vec<u8> {
        let m = |i: usize| marked[i].1.as_str();
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: None,
                scope_metrics: vec![ScopeMetrics {
                    scope: None,
                    metrics: vec![
                        delta_counter(
                            "dt_client_media_frames_dropped_total",
                            10,
                            fire_attrs(m(0), Some("sender_server_muted")),
                            start,
                            time,
                        ),
                        delta_counter(
                            "dt_client_media_decoder_errors_total",
                            10,
                            fire_attrs(m(1), None),
                            start,
                            time,
                        ),
                        delta_counter(
                            "dt_client_media_frames_accepted_total",
                            100,
                            fire_attrs(m(1), None),
                            start,
                            time,
                        ),
                        delta_histogram(
                            "dt_client_media_slot_unfulfilled_duration_ms",
                            &bounds,
                            a9_value_ms,
                            20,
                            fire_attrs(m(2), None),
                            start,
                            time,
                        ),
                    ],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
        .encode_to_vec()
    };

    let t0 = now_unix_ns();
    let first = body(t0.saturating_sub(1_000_000_000), t0);
    let resp = gc
        .raw_ingest_telemetry("metrics", Some(token), Some(PROTOBUF_CT), first)
        .await
        .expect("network request should succeed");
    assert_eq!(resp.status().as_u16(), 202, "FIRE post 1 must be accepted");

    // The first post is visible (so the second lands in a LATER scrape).
    let first_marker = &marked[0].1;
    let visible = eventually_returns_series(
        &prom,
        &format!(r#"dt_client_media_frames_dropped_total{{client_version="{first_marker}"}}"#),
    )
    .await;
    assert!(
        visible,
        "FIRE-NOT-OBSERVED: the first post never reached Prometheus via GC -> collector -> \
         scrape; investigate the pipe before the rules"
    );

    let t1 = now_unix_ns();
    let second = body(t0, t1);
    let resp = gc
        .raw_ingest_telemetry("metrics", Some(token), Some(PROTOBUF_CT), second)
        .await
        .expect("network request should succeed");
    assert_eq!(resp.status().as_u16(), 202, "FIRE post 2 must be accepted");

    for (alert, _, m) in &marked {
        let fired = eventually_returns_series(&prom, m).await;
        assert!(
            fired,
            "FIRE-NOT-OBSERVED: `{alert}` — its committed expression from {CLIENT_RULES_FILE}, \
             with exactly one client_version marker matcher added to each dt_client selector \
             and nothing else, returned no series after two posts of an adverse condition. \
             Either the rule cannot fire on real client data (a selector/label the pipe does not \
             carry, or a threshold the condition cannot reach) or the posts were not stored: \
             {m}"
        );
    }
}
