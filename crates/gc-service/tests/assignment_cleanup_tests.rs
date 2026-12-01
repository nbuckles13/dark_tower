//! Database-backed tests for the cleanup task's assignment steps (the
//! backstop's MC-liveness safety property, retention) and its start/stop.
//! Meeting-release steps are covered by `meeting_release_tests.rs`. Moved out
//! of the crate so the shipped config comes from `gc-test-utils` (one reader
//! of config.env).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use gc_service::repositories::MeetingControllersRepository;
use gc_service::tasks::assignment_cleanup::{
    run_cleanup, start_assignment_cleanup, AssignmentCleanupConfig,
};
use tokio_util::sync::CancellationToken;

use sqlx::PgPool;
use std::time::Duration;

/// Test that the cleanup task starts and stops gracefully.
#[sqlx::test(migrations = "../../migrations")]
async fn test_assignment_cleanup_starts_and_stops(pool: PgPool) {
    let cancel_token = CancellationToken::new();
    let cancel_clone = cancel_token.clone();

    // Use a short interval for testing
    let config = AssignmentCleanupConfig {
        check_interval_seconds: 1,
        inactivity_hours: 1,
        retention_days: 7,
    };

    // Spawn the cleanup task
    let handle = tokio::spawn(start_assignment_cleanup(
        pool,
        config,
        gc_test_utils::reference_meeting_release(),
        Duration::from_secs(30),
        cancel_token,
    ));

    // Let it run briefly
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Cancel the task
    cancel_clone.cancel();

    // Task should complete within a reasonable time
    let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
    assert!(
        result.is_ok(),
        "Assignment cleanup should stop within 2 seconds after cancellation"
    );
    result.unwrap().expect("Task should not panic");
}

/// Register an MC with the given status and heartbeat age, and give it one
/// 2-hour-old live assignment (well past the 1-hour age floor).
async fn mc_with_old_row(pool: &PgPool, id: &str, status: &str, heartbeat_age_secs: i64) {
    MeetingControllersRepository::register_mc(
        pool,
        id,
        "us-east-1",
        "https://mc:50051",
        Some("https://mc:443"),
        100,
        1000,
    )
    .await
    .expect("Failed to register controller");
    sqlx::query(
        "UPDATE meeting_controllers SET health_status = $2, \
         last_heartbeat_at = NOW() - ($3 || ' seconds')::INTERVAL WHERE controller_id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(heartbeat_age_secs.to_string())
    .execute(pool)
    .await
    .expect("Failed to set MC status/heartbeat");
    sqlx::query(
        r#"
        INSERT INTO meeting_assignments
            (meeting_id, meeting_controller_id, region, assigned_by_gc_id, assigned_at, assignment_id)
        VALUES ($1, $1, 'us-east-1', 'gc-test', NOW() - INTERVAL '2 hours', gen_random_uuid())
        "#,
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("Failed to create assignment");
}

/// THE BACKSTOP'S SAFETY PROPERTY: it ends a row iff the row's MC has
/// stopped heartbeating, whatever the MC's `health_status`. A draining,
/// degraded, re-registered (`pending`) or even self-reported-unhealthy MC
/// that still heartbeats holds its meetings; ending its row would let the
/// next join re-assign a live meeting to a second MC (split meeting). A
/// stale MC is ended even if its last status read `healthy` (or
/// `draining`, which `mark_stale_controllers_unhealthy` never re-marks).
#[sqlx::test(migrations = "../../migrations")]
async fn test_backstop_ends_iff_mc_heartbeat_is_stale(pool: PgPool) {
    let staleness = Duration::from_secs(30);
    let statuses = ["healthy", "degraded", "draining", "pending", "unhealthy"];
    for status in statuses {
        mc_with_old_row(&pool, &format!("live-{status}"), status, 1).await;
        mc_with_old_row(&pool, &format!("dead-{status}"), status, 100).await;
    }

    let config = AssignmentCleanupConfig {
        check_interval_seconds: 3600,
        inactivity_hours: 1,
        retention_days: 7,
    };
    run_cleanup(
        &pool,
        &config,
        &gc_test_utils::reference_meeting_release(),
        staleness,
    )
    .await;

    for status in statuses {
        for (prefix, want_ended) in [("live", false), ("dead", true)] {
            let id = format!("{prefix}-{status}");
            let ended: (Option<chrono::DateTime<chrono::Utc>>,) =
                sqlx::query_as("SELECT ended_at FROM meeting_assignments WHERE meeting_id = $1")
                    .bind(&id)
                    .fetch_one(&pool)
                    .await
                    .expect("Failed to get assignment");
            assert_eq!(
                ended.0.is_some(),
                want_ended,
                "{id}: backstop must end the row iff the MC's heartbeat is stale"
            );
        }
    }
}

/// Test that the cleanup task hard-deletes old ended assignments.
#[sqlx::test(migrations = "../../migrations")]
async fn test_assignment_cleanup_hard_deletes_old_assignments(pool: PgPool) {
    // Register an MC
    MeetingControllersRepository::register_mc(
        &pool,
        "old-mc-001",
        "us-east-1",
        "https://old-mc:50051",
        None,
        100,
        1000,
    )
    .await
    .expect("Failed to register controller");

    // Create an old ended assignment (10 days old, ended 10 days ago)
    sqlx::query(
        r#"
        INSERT INTO meeting_assignments (meeting_id, meeting_controller_id, region, assigned_by_gc_id, assigned_at, ended_at, assignment_id)
        VALUES ($1, $2, $3, $4, NOW() - INTERVAL '10 days', NOW() - INTERVAL '10 days', gen_random_uuid())
        "#,
    )
    .bind("old-meeting-001")
    .bind("old-mc-001")
    .bind("us-east-1")
    .bind("gc-test")
    .execute(&pool)
    .await
    .expect("Failed to create assignment");

    // Run cleanup directly with 7 day retention
    let config = AssignmentCleanupConfig {
        check_interval_seconds: 3600,
        inactivity_hours: 1,
        retention_days: 7,
    };

    run_cleanup(
        &pool,
        &config,
        &gc_test_utils::reference_meeting_release(),
        Duration::from_secs(30),
    )
    .await;

    // Verify the assignment was hard-deleted
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM meeting_assignments WHERE meeting_id = $1")
            .bind("old-meeting-001")
            .fetch_one(&pool)
            .await
            .expect("Failed to count assignments");

    assert_eq!(count.0, 0, "Old ended assignment should be hard-deleted");
}

/// Test that recently ended assignments are not hard-deleted.
#[sqlx::test(migrations = "../../migrations")]
async fn test_assignment_cleanup_preserves_recent_ended_assignments(pool: PgPool) {
    // Register an MC
    MeetingControllersRepository::register_mc(
        &pool,
        "recent-mc-001",
        "us-east-1",
        "https://recent-mc:50051",
        None,
        100,
        1000,
    )
    .await
    .expect("Failed to register controller");

    // Create a recently ended assignment (1 day old)
    sqlx::query(
        r#"
        INSERT INTO meeting_assignments (meeting_id, meeting_controller_id, region, assigned_by_gc_id, assigned_at, ended_at, assignment_id)
        VALUES ($1, $2, $3, $4, NOW() - INTERVAL '1 day', NOW() - INTERVAL '1 day', gen_random_uuid())
        "#,
    )
    .bind("recent-meeting-001")
    .bind("recent-mc-001")
    .bind("us-east-1")
    .bind("gc-test")
    .execute(&pool)
    .await
    .expect("Failed to create assignment");

    // Run cleanup directly with 7 day retention
    let config = AssignmentCleanupConfig {
        check_interval_seconds: 3600,
        inactivity_hours: 1,
        retention_days: 7,
    };

    run_cleanup(
        &pool,
        &config,
        &gc_test_utils::reference_meeting_release(),
        Duration::from_secs(30),
    )
    .await;

    // Verify the assignment was NOT hard-deleted
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM meeting_assignments WHERE meeting_id = $1")
            .bind("recent-meeting-001")
            .fetch_one(&pool)
            .await
            .expect("Failed to count assignments");

    assert_eq!(
        count.0, 1,
        "Recently ended assignment should not be hard-deleted"
    );
}
