//! Admission reflects LIVE meetings (docs/TODO.md: "MC's self-reported meeting
//! count only ever rises", closed by this suite).
//!
//! Before: the gRPC handler compared a counter it only ever incremented, so a
//! pod refused every assignment after `MC_MAX_MEETINGS` meetings EVER; and the
//! count MC reported to GC was never written at all (pinned at 0).
//!
//! These tests drive the REAL `assign_meeting_with_mh` handler (its hand-off
//! store is `mc_test_utils::MockRedis`, the only stand-in) against a REAL
//! meeting controller with small `AdmissionLimits`, and at every step assert
//! the three readers of the live count agree:
//!
//! 1. what GC is told: `ControllerMetrics::snapshot()` (THE heartbeat read
//!    path, `run_gc_task` in main.rs);
//! 2. what the dashboard shows: `mc_meetings_active` (absolute value);
//! 3. what admission enforces: the accept/refuse outcome itself.
//!
//! Recorder scope: each test binds its `MetricAssertion` snapshot BEFORE the
//! controller's metrics are built (the live gauges resolve their handles at
//! construction and publish by delta), and checks the construction-time 0 as
//! the reference. Paused time, current-thread runtime.
//!
//! An actor PANIC releasing its meeting's count is covered by the controller
//! unit test `check_meeting_health_releases_generation_state_for_a_reaped_meeting`:
//! the reaper drops the map entry (and its slot) before it tells a panic from
//! a clean exit.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions"
)]

#[path = "common/mod.rs"]
mod test_common;

use std::sync::Arc;
use std::time::Duration;

use ::common::observability::testing::{MetricAssertion, MetricSnapshot};
use mc_service::actors::meeting_timers::LIFETIME_TICK;
use mc_service::actors::{
    ActorMetrics, AdmissionLimits, ControllerMetrics, MeetingControllerActorHandle, MeetingTimers,
};
use mc_service::errors::{CapacityLimit, McError};
use mc_service::grpc::mc_service::HandoffStore;
use mc_service::grpc::McAssignmentService;
use mc_test_utils::MockRedis;
use proto_gen::dark_tower::internal::v1::meeting_controller_service_server::MeetingControllerService;
use proto_gen::dark_tower::internal::v1::{
    AssignMeetingWithMhRequest, AssignMeetingWithMhResponse, MhAssignment, RejectionReason,
};
use test_common::{
    build_test_stack_with_limits, join_media_on, run_ready, MockMhRegistrationClient,
    RecordingMeetingEnded, TestStackHandles,
};
use tonic::Request;

const JOIN_WINDOW: Duration = Duration::from_secs(30);

/// The real controller + real assign handler, with the live counts exposed.
struct Rig {
    controller: Arc<MeetingControllerActorHandle>,
    controller_metrics: Arc<ControllerMetrics>,
    actor_metrics: Arc<ActorMetrics>,
    service: Arc<McAssignmentService>,
    store: MockRedis,
    mh: Arc<MockMhRegistrationClient>,
    /// Keeps the stack's JWKS mock alive for the test.
    _stack: TestStackHandles,
}

/// Build the rig on THE explicit-limits stack helper, plus the real assign
/// handler over `MockRedis`. Call AFTER binding the test's `MetricAssertion`
/// snapshot.
async fn rig(limits: AdmissionLimits) -> Rig {
    let stack = build_test_stack_with_limits(
        "mc-admission",
        Arc::new(RecordingMeetingEnded::default()),
        MeetingTimers {
            join_window: JOIN_WINDOW,
            ..MeetingTimers::for_tests()
        },
        limits,
    )
    .await;
    let store = MockRedis::new();
    let service = Arc::new(McAssignmentService::new(
        Arc::clone(&stack.controller_handle),
        Arc::new(store.clone()) as Arc<dyn HandoffStore>,
        "mc-admission".to_string(),
    ));
    Rig {
        controller: Arc::clone(&stack.controller_handle),
        controller_metrics: Arc::clone(&stack.controller_metrics),
        actor_metrics: Arc::clone(&stack.actor_metrics),
        service,
        store,
        // The stack's fake MH heartbeats every meeting it acked, so no
        // handler is declared dead while time is advanced.
        mh: Arc::clone(&stack.mh_reg_client),
        _stack: stack,
    }
}

fn limits(max_meetings: u32, max_participants: u32) -> AdmissionLimits {
    AdmissionLimits {
        max_meetings,
        max_participants,
    }
}

fn request(meeting_id: &str) -> AssignMeetingWithMhRequest {
    AssignMeetingWithMhRequest {
        meeting_id: meeting_id.to_string(),
        mh_assignments: vec![MhAssignment {
            mh_id: "mh-a".to_string(),
            webtransport_endpoint: "wt://mh-a:4433".to_string(),
            grpc_endpoint: "https://mh-a:50053".to_string(),
        }],
        requesting_gc_id: "gc-test".to_string(),
        assignment_id: ::common::meeting_lifecycle::AssignmentId::new_v4().to_string(),
    }
}

async fn assign(service: &McAssignmentService, meeting_id: &str) -> AssignMeetingWithMhResponse {
    service
        .assign_meeting_with_mh(Request::new(request(meeting_id)))
        .await
        .expect("the handler answers in-band")
        .into_inner()
}

fn accepted(r: &AssignMeetingWithMhResponse) -> bool {
    r.accepted && r.rejection_reason == RejectionReason::Unspecified as i32
}

fn refused(r: &AssignMeetingWithMhResponse, reason: RejectionReason) -> bool {
    !r.accepted && r.rejection_reason == reason as i32
}

/// THE three-way equality: GC's heartbeat read, the dashboard gauge and the
/// controller's own meeting set all show `n`.
async fn assert_live_meetings(snap: &MetricSnapshot, rig: &Rig, n: u32) {
    assert_eq!(
        rig.controller_metrics.snapshot().meetings,
        n,
        "heartbeat snapshot (what GC is told)"
    );
    snap.gauge("mc_meetings_active").assert_value(f64::from(n));
    assert_eq!(
        rig.controller.get_status().await.unwrap().meeting_count,
        usize::try_from(n).unwrap(),
        "the controller's live meeting set"
    );
}

/// Let a meeting actor that is leaving its loop finish: its connection drain
/// (`graceful_shutdown`) runs on the paused clock, so advance it by a bounded
/// amount, then settle.
async fn settle_actor_exit() {
    run_ready().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    run_ready().await;
}

/// Join one participant to `meeting_id` on connection `conn`.
async fn join(rig: &Rig, meeting_id: &str, participant: &str, conn: &str) {
    let handle = rig
        .controller
        .get_meeting_handle(meeting_id.to_string())
        .await
        .unwrap();
    handle
        .connection_join(
            conn.to_string(),
            format!("user-{participant}"),
            participant.to_string(),
            String::new(),
            false,
            test_common::test_identity_key(),
            None,
            join_media_on(Arc::clone(&rig.mh)),
        )
        .await
        .unwrap();
}

/// Fill to the ceiling, see the refusal, end meetings through the REAL end
/// paths (a join-window end reaped by the controller, and a removal), and see
/// admission recover. More meetings are cycled than the ceiling allows at
/// once: the ceiling is a concurrency limit, not a lifetime total.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn admission_recovers_when_meetings_end_and_the_reported_count_falls() {
    let snap = MetricAssertion::snapshot();
    let limits = limits(2, 10_000);
    let rig = rig(limits).await;
    // The boot wiring (main.rs): the caps the controller enforces are the
    // caps published, from the one `AdmissionLimits` value.
    mc_service::observability::metrics::set_admission_limits(limits);
    snap.gauge("mc_meetings_limit").assert_value(2.0);
    snap.gauge("mc_participants_limit").assert_value(10_000.0);
    assert_live_meetings(&snap, &rig, 0).await;

    assert!(accepted(&assign(&rig.service, "m-1").await));
    assert_live_meetings(&snap, &rig, 1).await;
    assert!(accepted(&assign(&rig.service, "m-2").await));
    assert_live_meetings(&snap, &rig, 2).await;

    // POSITIVE CONTROL: at the ceiling the next assign IS refused, on the wire
    // as GC sees it, and the refusal leaves no count behind.
    assert!(refused(
        &assign(&rig.service, "m-3").await,
        RejectionReason::AtCapacity
    ));
    assert_live_meetings(&snap, &rig, 2).await;
    assert!(
        rig.store.stored_handoff("m-3").is_none(),
        "a refused assign wrote nothing"
    );

    // A duplicate of a held meeting (Conflict) leaves no count behind either.
    assert!(refused(
        &assign(&rig.service, "m-1").await,
        RejectionReason::Unhealthy
    ));
    assert_live_meetings(&snap, &rig, 2).await;

    // m-1 and m-2 were never joined: both end at their join window, through
    // the controller's reap.
    tokio::time::advance(JOIN_WINDOW + LIFETIME_TICK).await;
    run_ready().await;
    assert_live_meetings(&snap, &rig, 0).await;

    // Admission recovers.
    assert!(accepted(&assign(&rig.service, "m-3").await));
    assert!(accepted(&assign(&rig.service, "m-4").await));
    assert_live_meetings(&snap, &rig, 2).await;
    assert!(refused(
        &assign(&rig.service, "m-5").await,
        RejectionReason::AtCapacity
    ));

    // The other end path: a removal.
    rig.controller
        .remove_meeting("m-3".to_string())
        .await
        .unwrap();
    assert_live_meetings(&snap, &rig, 1).await;
    assert!(accepted(&assign(&rig.service, "m-5").await));
    assert_live_meetings(&snap, &rig, 2).await;
    // Five meetings admitted in total against a ceiling of two; the RPC's
    // own outcome counter, emitted by the real handler, agrees.
    let outcome = |status: &'static str, reason: &'static str| {
        snap.counter("mc_meeting_assignments_total")
            .with_labels(&[("status", status), ("rejection_reason", reason)])
    };
    outcome("success", "none").assert_delta(5);
    outcome("rejected", "at_capacity").assert_delta(2);
    outcome("rejected", "unhealthy").assert_delta(1);
    outcome("rejected", "draining").assert_delta(0);
}

/// A store failure after the meeting was created removes it again and leaves
/// admission exactly where it was.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_store_failure_leaves_admission_unchanged() {
    let snap = MetricAssertion::snapshot();
    let rig = rig(limits(2, 10_000)).await;
    assert_live_meetings(&snap, &rig, 0).await;

    assert!(accepted(&assign(&rig.service, "m-1").await));
    assert_live_meetings(&snap, &rig, 1).await;

    rig.store.fail_next_handoff_stores(1);
    assert!(refused(
        &assign(&rig.service, "m-2").await,
        RejectionReason::Unhealthy
    ));
    assert_live_meetings(&snap, &rig, 1).await;

    // The freed place is really free.
    assert!(accepted(&assign(&rig.service, "m-2").await));
    assert_live_meetings(&snap, &rig, 2).await;
}

/// K concurrent assigns at `max - 1`: the check-and-insert is one controller
/// turn, so EXACTLY one is admitted and the rest are refused on meetings.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn concurrent_assigns_at_the_ceiling_admit_exactly_one() {
    const K: usize = 5;
    let snap = MetricAssertion::snapshot();
    let rig = rig(limits(3, 10_000)).await;
    assert!(accepted(&assign(&rig.service, "m-a").await));
    assert!(accepted(&assign(&rig.service, "m-b").await));
    assert_live_meetings(&snap, &rig, 2).await;

    // Directly on the controller so each refusal's variant is visible.
    let creates = (0..K).map(|i| {
        let controller = Arc::clone(&rig.controller);
        tokio::spawn(async move {
            controller
                .create_meeting(
                    format!("m-race-{i}"),
                    ::common::meeting_lifecycle::AssignmentId::new_v4(),
                    test_common::default_handler_set(),
                )
                .await
        })
    });
    let mut results = Vec::new();
    for c in creates.collect::<Vec<_>>() {
        results.push(c.await.unwrap());
    }

    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    for r in results.iter().filter(|r| r.is_err()) {
        match r {
            Err(McError::McCapacityExceeded(refusal)) => {
                assert_eq!(refusal.limit, CapacityLimit::Meetings);
                assert_eq!((refusal.live, refusal.max), (3, 3));
            }
            other => panic!("expected a meetings refusal, got {other:?}"),
        }
    }
    assert_live_meetings(&snap, &rig, 3).await;
}

/// The participant half: live participants push the estimate over
/// `max_participants`, so a new meeting is refused on participants; once the
/// meeting holding them is cancelled (with them still in it) every count it
/// held — participants, connections, the meeting — is released, and admission
/// recovers. Before: cancel never decremented participants or connections.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn participant_headroom_recovers_after_a_meeting_is_cancelled_with_members() {
    let snap = MetricAssertion::snapshot();
    // 3 live + the 10-per-meeting estimate > 12.
    let rig = rig(limits(10, 12)).await;
    snap.gauge("mc_participants_active").assert_value(0.0);
    snap.gauge("mc_connections_active").assert_value(0.0);

    assert!(accepted(&assign(&rig.service, "m-full").await));
    for i in 0..3 {
        join(&rig, "m-full", &format!("p-{i}"), &format!("c-{i}")).await;
    }
    assert_eq!(rig.controller_metrics.snapshot().participants, 3);
    snap.gauge("mc_participants_active").assert_value(3.0);
    snap.gauge("mc_connections_active").assert_value(3.0);
    assert_eq!(rig.actor_metrics.connection_count(), 3);

    // POSITIVE CONTROL: refused on PARTICIPANTS, not meetings (1 < 10).
    match rig
        .controller
        .create_meeting(
            "m-next".to_string(),
            ::common::meeting_lifecycle::AssignmentId::new_v4(),
            test_common::default_handler_set(),
        )
        .await
    {
        Err(McError::McCapacityExceeded(refusal)) => {
            assert_eq!(refusal.limit, CapacityLimit::Participants);
            assert_eq!((refusal.live, refusal.max), (3, 12));
        }
        other => panic!("expected a participants refusal, got {other:?}"),
    }
    assert!(refused(
        &assign(&rig.service, "m-next").await,
        RejectionReason::AtCapacity
    ));
    assert_live_meetings(&snap, &rig, 1).await;

    // Cancel the meeting WITH its members present.
    rig.controller
        .remove_meeting("m-full".to_string())
        .await
        .unwrap();
    settle_actor_exit().await;
    assert_live_meetings(&snap, &rig, 0).await;
    assert_eq!(rig.controller_metrics.snapshot().participants, 0);
    snap.gauge("mc_participants_active").assert_value(0.0);
    snap.gauge("mc_connections_active").assert_value(0.0);
    assert_eq!(rig.actor_metrics.connection_count(), 0);

    assert!(accepted(&assign(&rig.service, "m-next").await));
    assert_live_meetings(&snap, &rig, 1).await;
}

/// A create parked behind a teardown fence is admitted only when it would
/// actually be created: released into a full controller, it is refused and
/// leaves no slot behind.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_parked_create_released_at_capacity_is_refused_and_leaves_no_slot() {
    let snap = MetricAssertion::snapshot();
    let rig = rig(limits(1, 10_000)).await;
    rig.mh.hold_ends();

    // m-a is joined (so registered on MH) and then left: it ends and its
    // teardown waits on the held EndMeeting, fencing the id.
    assert!(accepted(&assign(&rig.service, "m-a").await));
    join(&rig, "m-a", "p-a", "c-a").await;
    let handle = rig
        .controller
        .get_meeting_handle("m-a".to_string())
        .await
        .unwrap();
    handle
        .participant_leave("p-a".to_string(), "c-a".to_string())
        .await
        .unwrap();
    settle_actor_exit().await;
    assert!(matches!(
        rig.controller.get_meeting_handle("m-a".to_string()).await,
        Err(McError::MeetingTeardownInProgress)
    ));
    assert_live_meetings(&snap, &rig, 0).await;

    // The place is free: m-b takes it.
    assert!(accepted(&assign(&rig.service, "m-b").await));
    assert_live_meetings(&snap, &rig, 1).await;

    // A re-assign of m-a parks behind the fence...
    let service = Arc::clone(&rig.service);
    let parked = tokio::spawn(async move { assign(&service, "m-a").await });
    run_ready().await;
    assert!(!parked.is_finished(), "parked behind the teardown fence");

    // ...and is released into a full controller.
    rig.mh.release_ends();
    let answer = parked.await.unwrap();
    assert!(refused(&answer, RejectionReason::AtCapacity));
    assert_live_meetings(&snap, &rig, 1).await;
}

/// After the controller shuts down, an assign is refused DRAINING (GC moves
/// on), not UNHEALTHY.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn an_assign_after_shutdown_is_refused_draining() {
    let snap = MetricAssertion::snapshot();
    let rig = rig(limits(5, 10_000)).await;
    assert!(accepted(&assign(&rig.service, "m-1").await));
    assert_live_meetings(&snap, &rig, 1).await;

    rig.controller
        .shutdown(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(refused(
        &assign(&rig.service, "m-2").await,
        RejectionReason::Draining
    ));
    snap.counter("mc_meeting_assignments_total")
        .with_labels(&[("status", "rejected"), ("rejection_reason", "draining")])
        .assert_delta(1);
    // The shutdown drained the meeting set: the count went with it.
    assert_eq!(rig.controller_metrics.snapshot().meetings, 0);
    snap.gauge("mc_meetings_active").assert_value(0.0);
}
