//! The marked client probe series: one exported `dt_client_*` gauge point a
//! test POSTS through GC's telemetry proxy under a per-run marker, and then
//! reads back from Prometheus BY THAT MARKER.
//!
//! The ONE home of the post-and-read-back mechanism, shared by
//! `tests/31_gc_telemetry.rs` (the PII filter and the collector's kind value
//! rules: what labels the stored series does and does not carry) and
//! `tests/32_media_metric_hygiene.rs` (the client leg's positive control: the
//! GC -> collector -> scrape path delivered a client series THIS run).
//!
//! # Why this is owned evidence
//!
//! The marker travels as `client_version`, which the collector keeps and
//! shape-checks. No other test and no browser can write a caller's marker, so
//! a series selected by it is the caller's own post and nothing else: its
//! presence and its labels cannot be moved by concurrent traffic. Only
//! presence and labels are read; the sample value (always 0) is not.

use std::collections::HashMap;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric::Data, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;

use crate::cluster::ClusterConnection;
use crate::eventual::{assert_eventually, ConsistencyCategory};
use crate::fixtures::metrics::{PrometheusClient, QueryResult};

/// The only Content-Type GC's telemetry proxy accepts (else 415).
pub const PROTOBUF_CT: &str = "application/x-protobuf";

/// The probe metric: an EXPORTED (on the collector's curated name list),
/// per-kind client name that NO alert selects on, written at value 0. Not
/// `frames_received`: that feeds `MCMediaMissingKeyMaterial`, and test 31's
/// probes plant `bogus` and non-string kind values. A gauge also sidesteps
/// `delta_to_cumulative` temporality.
pub const CLIENT_PROBE_METRIC: &str = "dt_client_media_send_queue_depth";

/// The datapoint attribute that carries a caller's per-run marker.
pub const MARKER_KEY: &str = "client_version";

/// A `KeyValue` carrying a scalar string value.
#[must_use]
pub fn string_attr(key: &str, val: &str) -> KeyValue {
    KeyValue {
        key_strindex: 0,
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(val.to_string())),
        }),
    }
}

/// Now, as OTLP `time_unix_nano`.
///
/// # Panics
/// The clock is before the epoch or past `u64` nanoseconds.
#[must_use]
pub fn now_unix_ns() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos(),
    )
    .expect("timestamp fits u64")
}

/// One gauge point of [`CLIENT_PROBE_METRIC`] at 0, stamped now, whose
/// [`MARKER_KEY`] is a per-run MARKER (kept and shape-checked by the
/// collector) so the read-back selects the caller's own series only. `extra`
/// is appended to the point's attributes.
#[must_use]
pub fn probe_point(marker: &str, extra: Vec<KeyValue>) -> NumberDataPoint {
    let mut attributes = vec![string_attr(MARKER_KEY, marker)];
    attributes.extend(extra);
    NumberDataPoint {
        attributes,
        time_unix_nano: now_unix_ns(),
        value: Some(number_data_point::Value::AsInt(0)),
        ..Default::default()
    }
}

/// An ENCODED OTLP metrics export of [`CLIENT_PROBE_METRIC`] as one gauge
/// with `data_points`, under `resource`.
#[must_use]
pub fn probe_request(resource: Option<Resource>, data_points: Vec<NumberDataPoint>) -> Vec<u8> {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource,
            scope_metrics: vec![ScopeMetrics {
                scope: None,
                metrics: vec![Metric {
                    name: CLIENT_PROBE_METRIC.to_string(),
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

/// The stored probe series carrying each of `markers` as [`MARKER_KEY`], once
/// every marker has at least one (the positive control every read-back needs:
/// only then is a label's absence meaningful). Returned as label maps
/// (`__name__` included), grouped in `markers` order.
///
/// # Panics
/// `triage` if a marker's series never reaches Prometheus within the
/// `MetricsScrape` budget.
pub async fn marker_series(
    cluster: &ClusterConnection,
    markers: &[String],
    triage: &str,
) -> Vec<Vec<HashMap<String, String>>> {
    let selector = format!(
        "{CLIENT_PROBE_METRIC}{{{MARKER_KEY}=~\"{}\"}}",
        markers.join("|")
    );
    let grouped = |result: &[QueryResult]| {
        markers
            .iter()
            .map(|m| {
                result
                    .iter()
                    .filter(|s| s.metric.get(MARKER_KEY) == Some(m))
                    .map(|s| s.metric.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let arrived = assert_eventually(ConsistencyCategory::MetricsScrape, || {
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
