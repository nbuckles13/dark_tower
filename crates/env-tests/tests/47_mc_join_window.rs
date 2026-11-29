//! Env-test: a meeting nobody joins is gone from MC after its join window, and
//! a later join gets a fresh one (join-window devloop, 2026-11-12; RULING: an
//! MC meeting exists only while it has participants).
//!
//! ONE meeting, created by this test and GC-joined once (GC assigns it, which
//! creates MC's meeting actor) but NOT connected to MC. Everything asserted is
//! a wire reply to this test's own client:
//!
//! 1. **Gone after the window.** The test lets `2 x window` pass from GC's
//!    join answer — the property itself (a deadline that must pass with nobody
//!    joining), not a settle delay — and then presents the ORIGINAL meeting
//!    token to MC. MC answers `NOT_FOUND`: it no longer hosts the meeting it
//!    was assigned. `2 x window` is derived, never a margin picked by hand:
//!    MC ends a never-joined meeting by `window + LIFETIME_TICK`, and its
//!    config refuses a window below `LIFETIME_TICK`
//!    (`crates/mc-service/src/actors/meeting_timers.rs`,
//!    `MIN_JOIN_WINDOW == LIFETIME_TICK`, const-asserted), so
//!    `window + tick <= 2 x window`. This join CANNOT be polled for: an
//!    attempt that lands while the meeting still exists is admitted and
//!    disarms the window.
//! 2. **A fresh one on re-join.** A new GC join for the same meeting code is
//!    answered and MC ADMITS the join it leads to (polled, bounded: until GC
//!    has processed MC's end notification it still answers with the ended
//!    assignment, which MC refuses `NOT_FOUND` / `CONFLICT`; any other refusal
//!    fails at once). The old incarnation was refused in step 1, so what
//!    admits this join is a new one.
//!
//! The window is read from MC's `mc_meeting_join_window_seconds` config echo,
//! never a literal: the Kind overlay is its one home.
//!
//! # Not claimed here (asserted in-process instead)
//!
//! WHEN the meeting ended (`window <= age <= window + LIFETIME_TICK` on MC's
//! monotonic clock — in particular that it did not end EARLY), WHY (`cause =
//! empty`, `reason = join_window_expired`), and that GC was told exactly once:
//! `crates/mc-service/tests/meeting_teardown_integration.rs::a_never_connected_meeting_ends_within_its_join_window_through_the_empty_path`
//! (both sides of the bound, the reason counter, one notification) and
//! `::a_join_after_a_join_window_end_gets_a_fresh_meeting`;
//! `crates/mc-service/src/actors/meeting.rs` (`a_never_joined_meeting_ends_exactly_at_the_join_window`).
//! GC ending the assignment on that notification:
//! `crates/gc-service/tests/meeting_end_notify_tests.rs::matching_notify_ends_and_a_resend_is_not_current`.
//! The one thing a client CAN see of the lower bound — a join inside the
//! window is admitted — is every other joining env-test.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use std::time::{Duration, Instant};

use env_tests::cluster::ClusterConnection;
use env_tests::eventual::ConsistencyCategory;
use env_tests::fixtures::gc_client::GcClient;
use env_tests::fixtures::kube::settled_serving_pods;
use env_tests::fixtures::mc_session::{try_mc_join, JoinDeclaration, McSession};
use env_tests::fixtures::metrics::{gauge_by_pods, PrometheusClient, PINNED_METRIC_BOUND};
use env_tests::fixtures::participant::{mc_url, Invited};
use env_tests::fixtures::AuthClient;
use proto_gen::dark_tower::signaling::v1::ErrorCode;

/// How often the re-join is retried while GC still hands out the ended
/// assignment (a cadence).
const POLL: Duration = Duration::from_millis(500);

/// The largest join window this test will WAIT for. The Kind overlay
/// (`infra/kubernetes/overlays/kind/services/mc-service/configmap-join-window-patch.yaml`)
/// sets 10 s precisely so this test fits the Layer-7 budget (it adds about
/// two windows to every run). It sits BELOW the production base value (30 s,
/// `infra/services/mc-service/config.env`), so a window above it means the
/// Kind override did not reach the pods and the test fails at once, naming
/// that, instead of eating the suite timeout (the Gate-2 L7 failure of the
/// join-window devloop).
const LAYER7_WINDOW_BUDGET: Duration = Duration::from_secs(20);

#[tokio::test]
async fn a_never_joined_meeting_is_gone_after_its_join_window_and_a_rejoin_gets_a_fresh_one() {
    let started = Instant::now();
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    cluster.check_ac_health().await.expect("AC must be running");
    cluster.check_gc_health().await.expect("GC must be running");

    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    // The window every MC pod enforces, read from its config echo — and the
    // SAME on every pod: the bound is applied to the meeting on ONE pod, so a
    // per-pod disagreement (mid-rollout, drift) would check the wrong window.
    let (_, mc_pods) = settled_serving_pods(
        "app=mc-service",
        Duration::from_secs(60),
        "mc-pods-unserving",
    )
    .await;
    let windows = gauge_by_pods(
        &prom,
        "mc_meeting_join_window_seconds",
        &mc_pods,
        PINNED_METRIC_BOUND,
    )
    .await;
    let first = windows.values().next().copied().unwrap_or(0.0);
    assert!(
        first > 0.0 && windows.values().all(|v| (v - first).abs() < f64::EPSILON),
        "PRECONDITION-window-disagrees: every MC pod must publish one positive \
         mc_meeting_join_window_seconds; got {windows:?}"
    );
    let window = Duration::from_secs_f64(first);
    assert!(
        window <= LAYER7_WINDOW_BUDGET,
        "PRECONDITION-window-exceeds-budget: MC enforces a {window:?} join window, above this \
         test's Layer-7 budget {LAYER7_WINDOW_BUDGET:?}. The Kind override \
         (configmap-join-window-patch.yaml) is not reaching the pods: check the \
         MC_MEETING_JOIN_WINDOW_SECONDS configMapKeyRef in BOTH mc-N-deployment.yaml and the \
         rendered ConfigMap (`kubectl kustomize infra/kubernetes/overlays/kind`)."
    );

    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let invited = Invited::new(&auth, &gc, "Join window", 1).await;

    // GC assigns the meeting (MC creates its actor) — and nobody connects.
    // The test's own monotonic clock starts AFTER GC answered, so MC's actor
    // is at least this old.
    let first = invited.gc_join(0).await;
    let assigned = Instant::now();
    let meeting_id = first.meeting_id;

    // 1. Gone after the window. The deadline is the property (module doc).
    let gone_by = 2 * window;
    tokio::time::sleep_until((assigned + gone_by).into()).await;
    let mut stale = McSession::connect(&mc_url(&first)).await;
    match try_mc_join(
        &mut stale,
        &meeting_id.to_string(),
        &first.token,
        invited.display(0),
        &JoinDeclaration::default(),
        "join-window-stale",
    )
    .await
    {
        Err(e) if e.code == ErrorCode::NotFound as i32 => {}
        Err(e) => panic!(
            "stale-join-other-refusal: MC refused the original token {gone_by:?} after the \
             assignment, but not as NOT_FOUND (code {}): the meeting's end cannot be read from \
             this reply (UNAUTHORIZED = the meeting token expired before 2 x window; is the \
             window too long for it?)",
            e.code
        ),
        Ok(_) => panic!(
            "created-but-not-ended: MC ADMITTED a join {:?} after GC assigned meeting \
             {meeting_id}, with nobody connected meanwhile: MC still hosts a never-joined \
             meeting past twice its join window {window:?} (its bound is window + one \
             LIFETIME_TICK <= 2 x window)",
            assigned.elapsed()
        ),
    }
    drop(stale);

    // 2. A join after the end gets a FRESH meeting: GC re-assigns and MC
    //    admits. Bounded retry only across GC still answering with the ended
    //    assignment.
    let rejoin_bound = ConsistencyCategory::ReplicaSync.timeout();
    let rejoin_deadline = Instant::now() + rejoin_bound;
    let mut refused = 0_u32;
    let participant = loop {
        let again = invited.gc_join(0).await;
        assert_eq!(again.meeting_id, first.meeting_id);
        let mut session = McSession::connect(&mc_url(&again)).await;
        match try_mc_join(
            &mut session,
            &meeting_id.to_string(),
            &again.token,
            invited.display(0),
            &JoinDeclaration::default(),
            "join-window-rejoin",
        )
        .await
        {
            Ok(join) => break (session, join),
            Err(e)
                if e.code == ErrorCode::NotFound as i32 || e.code == ErrorCode::Conflict as i32 =>
            {
                refused += 1;
                assert!(
                    Instant::now() < rejoin_deadline,
                    "rejoin-never-admitted: {refused} fresh GC join(s) for meeting {meeting_id} \
                     over {rejoin_bound:?} each led to an MC refusal (last code {}): GC keeps \
                     answering with the ended assignment (it never processed MC's end \
                     notification), or MC never accepts a re-assignment of this id",
                    e.code
                );
                tokio::time::sleep(POLL).await;
            }
            Err(e) => panic!(
                "rejoin-refused: MC refused a fresh join of meeting {meeting_id} with code {}",
                e.code
            ),
        }
    };
    assert!(
        participant.1.sender_id.is_some(),
        "rejoin-not-a-fresh-incarnation: the admitted re-join carries no sender id"
    );
    drop(participant);

    eprintln!(
        "[47_mc_join_window] window {window:?}; the original token was refused NOT_FOUND \
         {gone_by:?} after the assignment; the re-join was admitted after {refused} refusal(s); \
         test runtime {:?}",
        started.elapsed()
    );
}
