//! GC's internal-TLS metrics (ADR-0041 §7): every `common::tls::TlsEvent`
//! lands on the series the alerts and the dashboard read.
//!
//! Synchronous: `MetricAssertion` binds a per-thread recorder.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use common::observability::testing::MetricAssertion;
use common::tls::{HandshakeFailure, Material, Side, TlsEvent};
use gc_service::observability::metrics::record_tls_event;

#[test]
fn a_loaded_certificate_sets_its_expiry_and_counts_a_successful_reload() {
    let snap = MetricAssertion::snapshot();
    record_tls_event(TlsEvent::CertificateLoaded {
        not_after_unix: 1_900_000_000,
    });

    snap.gauge("gc_tls_certificate_not_after_seconds")
        .assert_value(1_900_000_000.0);
    snap.counter("gc_tls_reloads_total")
        .with_labels(&[("material", "certificate"), ("outcome", "success")])
        .assert_delta(1);
    // Adjacency: not a failure, and not the bundle.
    snap.counter("gc_tls_reloads_total")
        .with_labels(&[("material", "certificate"), ("outcome", "error")])
        .assert_delta(0);
    snap.counter("gc_tls_reloads_total")
        .with_labels(&[("material", "ca_bundle"), ("outcome", "success")])
        .assert_delta(0);
}

#[test]
fn a_failed_reload_is_counted_by_material() {
    let snap = MetricAssertion::snapshot();
    record_tls_event(TlsEvent::ReloadFailed {
        material: Material::Certificate,
    });
    record_tls_event(TlsEvent::CaBundleLoaded { ca_count: 2 });

    snap.counter("gc_tls_reloads_total")
        .with_labels(&[("material", "certificate"), ("outcome", "error")])
        .assert_delta(1);
    snap.counter("gc_tls_reloads_total")
        .with_labels(&[("material", "ca_bundle"), ("outcome", "success")])
        .assert_delta(1);
}

#[test]
fn a_failed_handshake_is_counted_by_side_and_reason() {
    let snap = MetricAssertion::snapshot();
    record_tls_event(TlsEvent::HandshakeFailed {
        side: Side::Server,
        reason: HandshakeFailure::NotTls,
    });

    snap.counter("gc_tls_handshake_failures_total")
        .with_labels(&[("side", "server"), ("reason", "not_tls")])
        .assert_delta(1);
    snap.counter("gc_tls_handshake_failures_total")
        .with_labels(&[("side", "client"), ("reason", "not_tls")])
        .assert_delta(0);
}
