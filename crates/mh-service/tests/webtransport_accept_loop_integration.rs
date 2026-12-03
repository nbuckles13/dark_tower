// Every `#[tokio::test]` in this file is pinned to `flavor = "current_thread"`
// and that pinning is LOAD-BEARING — do not "simplify" it away. `MetricAssertion`
// binds a per-thread recorder at snapshot time; the handshake histogram, gauge
// write, and accept-path status counter all emit from inside a `tokio::spawn`
// task. On `current_thread` those tasks share the test thread so the recorder
// captures them; on `flavor = "multi_thread"` they land on worker threads and
// the assertions silently observe zero (and `assert_delta(1)` passes as 0
// without error). See common/src/observability/testing.rs:60-72.
//
//! Component tests for the real `WebTransportServer::accept_loop`.
//!
//! Drives the production accept-loop byte-identically to `main.rs:258-260`
//! (via `tests/common/accept_loop_rig.rs`) and asserts on the three
//! accept-path status labels of `mh_webtransport_connections_total`:
//! `accepted`, `rejected`, `error`. Companion metrics
//! (`mh_active_connections` gauge, `mh_webtransport_handshake_duration_seconds`
//! histogram) are observed on the happy path.
//!
//! # Why a separate file from `webtransport_integration.rs`
//!
//! These 3 cases exercise the accept-loop *itself* (capacity check, status
//! label emission on spawn exit) — distinct from the media_dial admission /
//! MC-notification cases that live in
//! `webtransport_integration.rs`. The two files share `AcceptLoopRig`
//! infrastructure but have orthogonal test surfaces.

#![expect(
    clippy::expect_used,
    reason = "component test; panics on setup failure (rig start, token mint, client connect) are intentional"
)]

#[path = "common/mod.rs"]
mod test_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::observability::testing::MetricAssertion;
use mh_service::grpc::McClient;
use mh_service::session::{MeetingRegistration, SessionManagerHandle};

use test_common::accept_loop_rig::AcceptLoopRig;
use test_common::test_token_receiver;
use test_common::tokens::mint_dial_token;
use test_common::wt_client::{connect_and_open_bi, write_mh_connect};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_mc_client() -> Arc<McClient> {
    Arc::new(McClient::new(
        test_token_receiver(),
        test_common::mock_mc::mc_tls().grpc_connector(),
    ))
}

/// This rig's handler id — the `aud` its dial tokens carry.
const HANDLER_ID: &str = "mh-accept-loop-test";

async fn start_rig(session_manager: SessionManagerHandle, max_connections: usize) -> AcceptLoopRig {
    AcceptLoopRig::start_with(
        session_manager,
        make_mc_client(),
        HANDLER_ID.to_string(),
        max_connections,
        test_common::accept_loop_rig::DEPLOYED_ADMISSION,
    )
    .await
}

async fn connect_and_send_jwt(
    wt_url: &str,
    token: &str,
) -> (
    wtransport::Connection,
    wtransport::stream::SendStream,
    wtransport::stream::RecvStream,
) {
    let (conn, mut send, recv) = connect_and_open_bi(wt_url).await;
    write_mh_connect(&mut send, token)
        .await
        .expect("failed to write MhClientMessage frame");
    (conn, send, recv)
}

async fn wait_for_active_count(
    session_manager: &SessionManagerHandle,
    expected: usize,
    deadline: Duration,
) -> bool {
    let stop = Instant::now() + deadline;
    while Instant::now() < stop {
        if session_manager.active_connection_count().await == expected {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

// ---------------------------------------------------------------------------
// Accept-path status labels: `accepted` | `rejected` | `error`
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn accept_loop_emits_accepted_status_and_handshake_observation_on_happy_path() {
    // Valid JWT + pre-registered meeting → handler completes the handshake,
    // promotes the connection, and holds it open. Observations:
    //   - `mh_webtransport_connections_total{status=accepted}` delta=1 (accept_loop)
    //   - `mh_active_connections` gauge EXACTLY 1.0 while conn is live (it
    //     is published by delta from the gate's own live count, so there is
    //     no set-ordering race to absorb)
    //   - `mh_webtransport_handshake_duration_seconds` at-least-one observation
    //
    // The snapshot is bound BEFORE the rig: the gauge's handle resolves when
    // the server is built, and its construction-time 0 is the reference.
    let snap = MetricAssertion::snapshot();
    let session_manager =
        SessionManagerHandle::new_for_tests(mh_test_utils::admission::never_binding());
    let rig = start_rig(session_manager.clone(), 2).await;
    snap.gauge("mh_active_connections").assert_value(0.0);

    session_manager
        .register_meeting(
            "meeting-accept-ok".to_string(),
            MeetingRegistration {
                mc_id: "mc-accept-ok".to_string(),
                mc_grpc_endpoint: "http://localhost:1".to_string(),
                heartbeat_interval: mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL,
                registered_at: Instant::now(),
                media_dial_key: mh_test_utils::media_dial::meeting_dial_key(),
            },
            None,
            mh_test_utils::admission::fixture_policy_limits().max_registered_meetings,
        )
        .await
        .expect("a test registration is below the registration cap");

    let token = mint_dial_token("meeting-accept-ok", "user-accept-ok", HANDLER_ID);
    let (_conn, _send, _recv) = connect_and_send_jwt(&rig.url, &token).await;

    // Hold the connection live until after the gauge assertion.
    assert!(
        wait_for_active_count(&session_manager, 1, Duration::from_secs(3)).await,
        "accept path did not promote connection within 3s",
    );

    // Histogram first (drain-on-read).
    snap.histogram("mh_webtransport_handshake_duration_seconds")
        .assert_observation_count_at_least(1);
    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "accepted")])
        .assert_delta(1);
    snap.gauge("mh_active_connections").assert_value(1.0);
}

/// The accept cap HOLDS and RECOVERS: at the cap a dial is refused (which also
/// catches a slot dropped at spawn, e.g. `let _ = slot;`); the slot lives for
/// the session and is released when its handler returns (here through its
/// ERROR exit — a refused credential), after which a dial is admitted. The
/// error exit did not leak before the fix either: the leaking paths were task
/// cancel, abort and unwind, now covered by moving the slot into the task plus
/// `LiveSlot`'s `Drop` (unit-tested in `crates/common`). The cap is the rig's
/// config value.
#[tokio::test(flavor = "current_thread")]
async fn accept_cap_recovers_after_a_handler_error_exit() {
    const CAP: usize = 1;
    let snap = MetricAssertion::snapshot();
    let session_manager =
        SessionManagerHandle::new_for_tests(mh_test_utils::admission::never_binding());
    let rig = start_rig(session_manager.clone(), CAP).await;
    snap.gauge("mh_active_connections").assert_value(0.0);

    // Dial #1 holds the only slot: connected, its handler waiting for the
    // MhConnect frame.
    let (_conn1, mut send1, _recv1) = test_common::wt_client::connect_and_open_bi(&rig.url).await;
    rig.wait_held(1, Duration::from_secs(3)).await;
    snap.gauge("mh_active_connections").assert_value(1.0);

    // POSITIVE CONTROL: at the cap, dial #2 is refused.
    let client = test_common::wt_client::build_client();
    let _ = tokio::time::timeout(Duration::from_secs(3), client.connect(&rig.url)).await;
    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "rejected")])
        .assert_delta(1);

    // Dial #1 leaves through the handler's ERROR exit: a correctly signed
    // token for a meeting this handler does not hold.
    let token = mint_dial_token("meeting-not-held", "user-1", HANDLER_ID);
    write_mh_connect(&mut send1, &token)
        .await
        .expect("failed to write MhClientMessage frame");
    rig.wait_idle(Duration::from_secs(3)).await;
    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "error")])
        .assert_delta(1);
    snap.gauge("mh_active_connections").assert_value(0.0);

    // Recovery: dial #3 is admitted and holds the slot again.
    let (_conn3, _send3, _recv3) = test_common::wt_client::connect_and_open_bi(&rig.url).await;
    rig.wait_held(1, Duration::from_secs(3)).await;
    snap.gauge("mh_active_connections").assert_value(1.0);
    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "accepted")])
        .assert_delta(2);
    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "rejected")])
        .assert_delta(1);
    // Not covered here: a server-token cancel releasing a session still
    // waiting for its first frame. That is a real behaviour gap, not a rig
    // limitation: the pre-auth phase has no deadline and does not watch the
    // token (MC and MH alike) — docs/TODO.md §Media Path Obligations, "Pre-auth
    // WebTransport slot hold".
}

#[tokio::test(flavor = "current_thread")]
async fn accept_loop_emits_rejected_status_when_at_capacity() {
    // `max_connections = 1`. Open conn #1 (valid JWT, pre-registered meeting)
    // and hold it live. Open conn #2 — accept_loop sees `active_connections
    // >= max_connections` at server.rs:166, emits `status=rejected`, and
    // drops `incoming_session` without accepting.
    let session_manager =
        SessionManagerHandle::new_for_tests(mh_test_utils::admission::never_binding());
    let rig = start_rig(session_manager.clone(), 1).await;

    session_manager
        .register_meeting(
            "meeting-rejected".to_string(),
            MeetingRegistration {
                mc_id: "mc-rejected".to_string(),
                mc_grpc_endpoint: "http://localhost:1".to_string(),
                heartbeat_interval: mh_test_utils::media_policy::TEST_HEARTBEAT_INTERVAL,
                registered_at: Instant::now(),
                media_dial_key: mh_test_utils::media_dial::meeting_dial_key(),
            },
            None,
            mh_test_utils::admission::fixture_policy_limits().max_registered_meetings,
        )
        .await
        .expect("a test registration is below the registration cap");

    let snap = MetricAssertion::snapshot();
    let token1 = mint_dial_token("meeting-rejected", "user-1", HANDLER_ID);

    // Conn #1 — this one must land. Hold it live for the rest of the test.
    let (_conn1, _send1, _recv1) = connect_and_send_jwt(&rig.url, &token1).await;
    assert!(
        wait_for_active_count(&session_manager, 1, Duration::from_secs(3)).await,
        "conn #1 did not promote; capacity test cannot meaningfully run",
    );

    // Conn #2 — attempt to connect; server should reject at capacity. The
    // client connect may succeed at the QUIC handshake level and then get
    // dropped at the WT session level, OR may fail earlier; either way the
    // accept_loop emits `status=rejected` synchronously before any spawn.
    let client = test_common::wt_client::build_client();
    let _conn2_result = tokio::time::timeout(Duration::from_secs(3), client.connect(&rig.url))
        .await
        .ok();

    // Give the accept_loop a bounded window to observe the incoming + emit.
    // The `rejected` emission happens on the accept task (no spawn), so it's
    // immediate on current_thread once the accept_loop resumes.
    tokio::time::sleep(Duration::from_millis(300)).await;

    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "rejected")])
        .assert_delta(1);
}

#[tokio::test(flavor = "current_thread")]
async fn accept_loop_emits_error_status_when_handler_returns_err() {
    // Valid handshake to the WT layer but a refused credential — a correctly
    // signed dial token for a meeting this handler does not hold (admission
    // step c) — so the handler returns `Err(MhError::JwtValidation(_))`.
    // accept_loop emits `status=error` when the spawned task exits with Err.
    let session_manager =
        SessionManagerHandle::new_for_tests(mh_test_utils::admission::never_binding());
    let rig = start_rig(session_manager.clone(), 8).await;

    let snap = MetricAssertion::snapshot();
    let token = mint_dial_token("meeting-error", "user-error", HANDLER_ID);
    let (_conn, _send, _recv) = connect_and_send_jwt(&rig.url, &token).await;

    // Wait for the spawned handler to complete.
    tokio::time::sleep(Duration::from_millis(500)).await;

    snap.counter("mh_webtransport_connections_total")
        .with_labels(&[("status", "error")])
        .assert_delta(1);
    // The token parsed; admission refuses it at the key lookup.
    snap.counter("mh_jwt_validations_total")
        .with_labels(&[
            ("result", "failure"),
            ("token_type", "media_dial"),
            ("failure_reason", "no_meeting_key"),
        ])
        .assert_delta(1);
    assert_eq!(
        session_manager.active_connection_count().await,
        0,
        "no connection should have been promoted on handler error",
    );
}
