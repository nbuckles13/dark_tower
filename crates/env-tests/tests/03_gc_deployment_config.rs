//! P0 Smoke Tests: GC Deployment Configuration (story 4 GC-1: R-24, R-26; GC-2: R-25 wiring; GC-3: R-23 cap wiring)
//!
//! The GC counterpart of `02_mc_deployment_config.rs`, run against the LIVE
//! cluster, never a local render. GC has one Deployment with N replicas and no
//! `instance` label, so pods are found by `gc_fleet::GC_SELECTOR` and EVERY serving
//! replica is checked (per pod, never one pod standing in for all):
//!
//! - **Wiring.** Each key in `gc_fleet::MH_REGISTRY_KEYS` (a drift-tested
//!   mirror of GC's list, including GC-3's `GC_MH_MAX_EXCLUDE_HANDLER_IDS`) is a HARD
//!   `configMapKeyRef`, with `key` == env name, to the ONE live generation of
//!   `gc-service-config` that every GC pod resolves, and its value parses. For
//!   retention, the initial handler count and the exclude cap this is the only in-cluster
//!   evidence (they have no gauge). The GC-2 endpoint-allowlist keys
//!   (`gc_fleet::MH_ENDPOINT_ALLOWLIST_KEYS`) are hard refs with non-empty
//!   values; `44_gc_mh_registration.rs` proves the values admit real slots.
//! - **Config gauges.** What the RUNNING process loaded equals that
//!   generation: `gc_mh_load_report_interval_seconds` equals
//!   `GC_MH_LOAD_REPORT_INTERVAL_MS`, and `gc_mh_staleness_threshold_seconds`
//!   equals deployed `GC_MH_STALENESS_MULTIPLIER` × deployed interval. Both
//!   expectations are READ from the live ConfigMap; no deployed number appears
//!   in this file.
//! - **Selectability.** The client-facing address of every live, serving MH
//!   slot (`mh.sh list`, path from `DT_MH_SH`) is in GC's own answer to "which
//!   handlers can placement select right now",
//!   `GET /api/v1/media-handlers/selectable`. GC evaluates its placement
//!   predicate against the shared registry at request time, so one answer is
//!   authoritative for every replica. No availability gauge is read
//!   (`gc_mh_available` is a fleet state every other suite's MHs move; that
//!   it is recomputed from the registry is asserted in-process, in
//!   `crates/gc-service/tests/mh_registry_metrics_integration.rs`).
//!
//! # Vacuity controls
//!
//! The key table is non-empty. The GC pod set is non-empty
//! (`require_all_serving` refuses zero pods). The serving MH slot set is
//! asserted non-empty with its own reason token (`no-live-mh`), so "every
//! address of none" cannot pass. Gauge absence, gauge shape, and value
//! mismatch fail with three distinct texts, as in 01(c)/02.
//!
//! # Bounds
//!
//! Every test first waits out a GC rollout's tail (`live_gc_pods`): an old
//! ReplicaSet's pod still inside its termination grace. The wait is bounded by
//! the live pods' largest `terminationGracePeriodSeconds` plus a removal
//! margin; past it, a Terminating or not-Ready GC pod fails loudly.
//!
//! The selectability wait is a FAILURE-ONLY ceiling derived from deployed
//! config: the staleness bound `B = k × I` (`gc_fleet::staleness_bound`; an MH
//! that has not become selectable within B of registering has not reported
//! inside the bound). No scrape and no health-checker tick sits between GC
//! and the read. On a green run the poll returns at the first read.
//!
//! # Diagnostic output policy (PII)
//!
//! Pod names, namespace, key/ConfigMap NAMES and the scalar values of named
//! configuration keys only (`gc-service-config` holds no secrets; GC's
//! credentials arrive via `secretKeyRef`). Never a parsed `Value` or raw
//! `kubectl` output.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "smoke")]

use std::time::Duration;

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::deployment_config::{
    check_key_ref, check_shape, cm_value, fetch_configmap, RefKind, ValueShape,
};
use env_tests::fixtures::gc_fleet::{
    deployed_bound_and_interval_ms, live_gc_pods, wait_owned_mh_selectable, GC_CONFIGMAP,
    GC_CONTAINER as CONTAINER, INTERVAL_KEY, MH_ENDPOINT_ALLOWLIST_KEYS, MH_REGISTRY_KEYS,
    MULTIPLIER_KEY,
};
use env_tests::fixtures::kube::{live_mh_pods, REDEPLOY_HINT};
use env_tests::fixtures::metrics::poll_until_pinned_instance;
use env_tests::fixtures::mh_config::{gauge_verdict, Conversion, GaugeVerdict};
use env_tests::fixtures::mh_pool;
use env_tests::fixtures::PrometheusClient;

/// How long a startup gauge may take to be scraped for a pod.
const GAUGE_PRESENT_BOUND: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[tokio::test]
async fn test_gc_mh_registry_keys_wired_into_every_gc_pod() {
    assert!(!MH_REGISTRY_KEYS.is_empty());
    let gc = live_gc_pods().await;
    let cm = fetch_configmap(&gc.configmap);
    // Every MH registry key (the drift-tested mirror of GC's list) is a HARD
    // ref with a PositiveInteger value; ranges stay with the reader
    // (`crates/gc-service/src/config.rs`).
    for pod in &gc.items {
        for key in MH_REGISTRY_KEYS {
            check_key_ref(pod, CONTAINER, key, &gc.configmap, RefKind::Hard)
                .unwrap_or_else(|e| panic!("{e}"));
            check_shape(
                key,
                &cm_value(&cm, GC_CONFIGMAP, key),
                ValueShape::PositiveInteger,
                GC_CONFIGMAP,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
}

/// The GC-2 RegisterMH endpoint-allowlist keys (R-25, ADR-0039 §7 arm 0) are HARD
/// refs into the live generation, each a non-empty token. GC refuses to start
/// on a missing, empty or malformed value. A hard ref plus a non-empty value is
/// the wiring evidence; GC's own parser owns the grammar. Whether the RENDERED
/// values admit the real slot addresses is proven by GC deciding, in
/// `44_gc_mh_registration.rs`. It is not re-derived here.
#[tokio::test]
async fn test_gc_mh_endpoint_allowlist_keys_wired_into_every_gc_pod() {
    let gc = live_gc_pods().await;
    let cm = fetch_configmap(&gc.configmap);
    for pod in &gc.items {
        for key in MH_ENDPOINT_ALLOWLIST_KEYS {
            check_key_ref(pod, CONTAINER, key, &gc.configmap, RefKind::Hard)
                .unwrap_or_else(|e| panic!("{e}"));
            check_shape(
                key,
                &cm_value(&cm, GC_CONFIGMAP, key),
                ValueShape::Token,
                GC_CONFIGMAP,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
}

/// What every RUNNING GC replica loaded equals the live generation. Three
/// distinct outcomes, as in 02: absent (scrape/startup), shape (the publisher
/// changed), mismatch (the process runs another value).
#[tokio::test]
async fn test_config_reported_by_running_gc_matches_configmap() {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);

    let gc = live_gc_pods().await;
    let cm = fetch_configmap(&gc.configmap);
    let (bound_ms, interval_ms, k) = deployed_bound_and_interval_ms(&cm);
    // `(series, expected ms, what the expectation is made of)`. Both are
    // MsToSeconds: GC publishes `Duration::as_secs_f64()` of the SAME Durations
    // it pushes to MH and compares heartbeats against.
    let gauges: [(&str, u64, String); 2] = [
        (
            "gc_mh_load_report_interval_seconds",
            interval_ms,
            format!("{INTERVAL_KEY}={interval_ms}"),
        ),
        (
            "gc_mh_staleness_threshold_seconds",
            bound_ms,
            format!("{MULTIPLIER_KEY}={k} × {INTERVAL_KEY}={interval_ms} = {bound_ms}"),
        ),
    ];

    for pod in &gc.serving {
        for (series, expected_ms, source) in &gauges {
            let promql = format!("max by (instance) ({series})");
            let value = poll_until_pinned_instance(
                &prom,
                &promql,
                &pod.ip,
                GAUGE_PRESENT_BOUND,
                POLL_INTERVAL,
                &format!(
                    "PRESENCE (pod {}): GC publishes {series} at process start, so absence is a \
                     scrape/startup problem, NOT a configuration mismatch",
                    pod.name
                ),
                "present",
                |_| true,
            )
            .await;
            match gauge_verdict(Conversion::MsToSeconds, *expected_ms, value) {
                GaugeVerdict::Match => {}
                GaugeVerdict::Shape => panic!(
                    "{series} on pod {} is not a value MsToSeconds can produce ({value}): the \
                     publisher's shape changed in crates/gc-service/src/observability/metrics.rs. \
                     This is not a configuration mismatch.",
                    pod.name
                ),
                GaugeVerdict::Mismatch(expected) => panic!(
                    "GC pod {} runs {series}={value}, but its {GC_CONFIGMAP} generation gives \
                     {source} ms ({expected}). The process is not running the deployed value; \
                     {REDEPLOY_HINT}.",
                    pod.name
                ),
            }
        }
    }
}

/// GC's placement can select every live, serving MH (R-24): each one registered
/// and keeps reporting within the staleness bound, so its client-facing
/// address is in GC's selectable list. Asked of GC's API, which answers from
/// the shared registry; no gauge is read.
#[tokio::test]
async fn test_gc_lists_every_live_serving_mh_as_selectable() {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");

    // Settle first (every MH pod Ready, none Terminating), then read the slots:
    // a slot `mh.sh list` reports serving is then a pod that should be
    // selectable, not one a rollout is still replacing.
    live_mh_pods().await;
    let addresses: Vec<String> = mh_pool::list()
        .serving()
        .into_iter()
        .map(|slot| slot.address.clone())
        .collect();
    assert!(
        !addresses.is_empty(),
        "PRECONDITION (no-live-mh): `$DT_MH_SH list` reports no serving MH slot, so \"every \
         serving MH is selectable\" would pass vacuously"
    );

    wait_owned_mh_selectable(&cluster, &addresses)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "SELECTABILITY: {} serving MH slot(s) {addresses:?}, but GC's placement cannot \
                 select every one of them. An MH is serving yet not registered with GC, not \
                 reporting load within the staleness bound, or registered under another \
                 address. {e}",
                addresses.len()
            )
        });
}
