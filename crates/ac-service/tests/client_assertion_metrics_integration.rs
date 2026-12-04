//! `ac_client_assertions_total{outcome}` (ADR-0041 §3): each outcome of a
//! service authenticating with its service account token lands on its own
//! series, the one the dashboard and `ACClientAssertionReviewUnavailable` read.
//!
//! Synchronous: `MetricAssertion` binds a per-thread recorder.

use ac_service::observability::metrics::record_client_assertion;
use ac_service::services::token_service::AssertionOutcome;
use common::observability::testing::MetricAssertion;

#[test]
fn each_outcome_counts_on_its_own_series() {
    for outcome in AssertionOutcome::ALL {
        let snap = MetricAssertion::snapshot();
        record_client_assertion(*outcome);
        for other in AssertionOutcome::ALL {
            snap.counter("ac_client_assertions_total")
                .with_labels(&[("outcome", other.as_str())])
                .assert_delta(u64::from(other == outcome));
        }
    }
}

#[test]
fn the_outcome_labels_are_the_documented_set() {
    let labels: Vec<&str> = AssertionOutcome::ALL.iter().map(|o| o.as_str()).collect();
    assert_eq!(
        labels,
        [
            "accepted",
            "malformed",
            "unknown_subject",
            "not_authenticated",
            "subject_mismatch",
            "inactive",
            "review_unavailable",
            "rate_limited"
        ]
    );
}
