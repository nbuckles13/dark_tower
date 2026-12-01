// Every `#[sqlx::test]` / `#[tokio::test]` here is current_thread;
// `MetricAssertion` is thread-bound, so that pinning is LOAD-BEARING.
//
//! ADR-0032 metric coverage for the meeting-release telemetry: the config
//! gauges (every stated bound readable from the pod), the cleanup steps'
//! last-success gauge (seeded at task start, never zero) and error counter,
//! one series per `step`. Release and re-admission counters are asserted
//! where their paths are driven (`tests/meeting_release_tests.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use ::common::observability::testing::MetricAssertion;
use gc_service::config::{AssignmentCleanupConfig, MeetingReleaseConfig};
use gc_service::observability::metrics::{set_meeting_release_config_gauges, CleanupStep};
use gc_service::tasks::assignment_cleanup::{run_cleanup, start_assignment_cleanup};
use sqlx::PgPool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

fn release() -> MeetingReleaseConfig {
    gc_test_utils::reference_meeting_release()
}

fn cleanup() -> AssignmentCleanupConfig {
    AssignmentCleanupConfig {
        check_interval_seconds: 300,
        inactivity_hours: 1,
        retention_days: 7,
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// The config gauges publish exactly the configured bounds.
#[test]
fn config_gauges_publish_the_bounds() {
    let snap = MetricAssertion::snapshot();
    set_meeting_release_config_gauges(&cleanup(), &release());
    snap.gauge("gc_cleanup_interval_seconds")
        .assert_value(300.0);
    let r = release();
    snap.gauge("gc_meeting_orphan_grace_seconds")
        .assert_value(r.orphan_grace.as_secs_f64());
    snap.gauge("gc_meeting_unstarted_expiry_seconds")
        .assert_value(r.unstarted_expiry.as_secs_f64());
    snap.gauge("gc_meeting_max_schedule_ahead_seconds")
        .assert_value(r.max_schedule_ahead.as_secs_f64());
    snap.gauge("gc_meeting_lock_timeout_ms")
        .assert_value(r.lock_timeout.as_millis() as f64);
}

/// Task start seeds EVERY step's last-success gauge to "now" (never 0, never
/// unset), so the stalled-step alert neither fires at boot nor stays silent
/// for a step that never succeeds.
#[sqlx::test(migrations = "../../migrations")]
async fn task_start_seeds_every_step_gauge(pool: PgPool) {
    let snap = MetricAssertion::snapshot();
    let before = now_secs();
    let token = CancellationToken::new();
    let cancel = token.clone();
    let task = tokio::spawn(start_assignment_cleanup(
        pool,
        cleanup(),
        release(),
        Duration::from_secs(30),
        token,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    task.await.unwrap();
    for step in CleanupStep::ALL {
        snap.gauge("gc_cleanup_step_last_success_timestamp_seconds")
            .with_labels(&[("step", step.label())])
            .assert_value_in_range(before - 1.0..=now_secs() + 1.0);
    }
}

/// A healthy tick advances every step's gauge and counts no errors; a tick
/// against a dead database counts one error per step (each step fails on
/// its own; none is skipped) and does not advance the gauges.
#[sqlx::test(migrations = "../../migrations")]
async fn step_success_and_error_series(pool: PgPool) {
    let snap = MetricAssertion::snapshot();
    let before = now_secs();
    run_cleanup(&pool, &cleanup(), &release(), Duration::from_secs(30)).await;
    for step in CleanupStep::ALL {
        snap.gauge("gc_cleanup_step_last_success_timestamp_seconds")
            .with_labels(&[("step", step.label())])
            .assert_value_in_range(before - 1.0..=now_secs() + 1.0);
        snap.counter("gc_cleanup_step_errors_total")
            .with_labels(&[("step", step.label())])
            .assert_delta(0);
    }

    pool.close().await;
    run_cleanup(&pool, &cleanup(), &release(), Duration::from_secs(30)).await;
    for step in CleanupStep::ALL {
        snap.counter("gc_cleanup_step_errors_total")
            .with_labels(&[("step", step.label())])
            .assert_delta(1);
    }
}
