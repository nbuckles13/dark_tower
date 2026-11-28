//! P1 Tests: MH QUIC Connection Flow (R-33)
//!
//! End-to-end tests validating the client→MH WebTransport path through the full
//! AC→GC→MC→MH stack. Models the patterns established in `24_join_flow.rs`.
//!
//! # Scenarios (R-33)
//!
//! 1. `test_handler_set_present_in_join_response` — `JoinResponse.media_handler_set`
//!    populated with non-empty WebTransport URLs.
//! 2. `test_mh_accepts_valid_media_dial_token` — the MC-minted `media_dial`
//!    token (ADR-0039 §5) → connection held open.
//! 3. `test_mh_rejects_forged_media_dial_token` /
//!    `test_mh_rejects_oversized_media_dial_token` — DECLINED session close,
//!    each with a valid-dial positive control on the same handler.
//! 4. (Deleted 2026-11-28: it waited on a process-wide counter.) That MC
//!    receives the `connected` notification is proven per meeting by
//!    `27_mc_slot_placement.rs` (frames forward only once MC has answered it
//!    with a `sender_id`); that it is COUNTED, in-process by
//!    `crates/mc-service/tests/media_coordination_integration.rs::notify_participant_connected_records_event_connected`.
//! 5. `test_mh_disconnect_is_notified_to_mc_for_this_meeting` — after a clean
//!    close, MC's own `Participant disconnected from MH` line for THIS
//!    meeting id and participant (Loki, `fixtures::loki::MC_MH_DISCONNECTED`;
//!    no counter: `mc_mh_notifications_received_total` is process-wide).
//! 6. (Retired at story 4 MH-1.) The provisional-accept / RegisterMeeting
//!    timeout path it described is deleted (ADR-0039 §3): a dial for a meeting
//!    MH holds no key for is DECLINED at accept, covered live by
//!    `46_mh_media_dial_admission.rs` and at the component tier by
//!    `crates/mh-service/tests/media_dial_admission_integration.rs`.
//! 7. (Retired at story 2 task 6.) The single-participant loopback
//!    forward test is superseded: loopback is removed (R-3), so a lone sender
//!    now gets nothing back by design. The R-15 composition proof — real MC
//!    join programs real MH and a real v2 frame crosses real QUIC rewritten
//!    only in its relay region — moved to
//!    `27_mc_slot_placement.rs::test_multi_party_slot_placement_across_two_handlers`,
//!    where two DIFFERENT senders make the binding assertion discriminating.
//! 8. (Deleted 2026-11-28, counter-only.) `MediaConnectionUpdate` counted by
//!    state: `crates/mc-service/tests/media_connection_update_integration.rs::test_media_connection_update_all_connected_records_metric`.
//! 9. (Deleted 2026-11-28, counter-only.) MC programs a live handler and the
//!    handler confirms the generation: live, 27's forwarding runs on MC's real
//!    policy; the `match` classification is
//!    `crates/mc-service/tests/media_policy_push_integration.rs::confirmed_push_reports_match`.
//! 10. `test_server_muted_sender_is_dropped_at_mh_ingress_and_survives_reassert`
//!     — S4 (story 2 R-9): a server-muted sender is never forwarded (per
//!     receiver; no drop counter is read), source-only, surviving a
//!     re-assert, lifted in one generation.
//! 11. `test_two_concurrent_senders_into_one_receiver_are_never_misattributed`
//!     — S5 (R-5): every frame from two concurrent senders lands on the slot
//!     the receiver's own assignments name for its sender.
//! 12. `test_edge_churn_at_a_new_generation_does_not_stall_unrelated_egress`
//!     — runtime edge churn (R-4) does not stall an unrelated flow.
//!
//! S4 and the churn test program MH DIRECTLY through the fixture-owned per-pod gRPC
//! forwards (`env_tests::fixtures::mh_grpc`), each for a case no public path
//! reaches. S4 proves survival across a re-assert at the SAME generation, and
//! MC sends no RPC for an unchanged snapshot until story 4's §8 cadence (the
//! host-driven server mute through MC's public API is env-test 35's S3). The
//! churn test changes ONE edge while every participant's connectivity, and so
//! MC's own view, stays unchanged. See `Injection` for the footprint and
//! recovery.
//!
//! # Prerequisites
//!
//! - Kind cluster with AC, GC, MC, MH-0, MH-1 deployed; port-forwards active.
//! - MH WebTransport endpoints reachable on the host via Kind NodePort
//!   (see `infra/kind/scripts/deploy.sh:render_env_overlay`'s render of
//!   `MH_WEBTRANSPORT_ADVERTISE_ADDRESS`).
//! - Test data seeded (`devtest` organization).
//!
//! # TLS
//!
//! Both MC and MH WebTransport endpoints use self-signed dev certs generated
//! by `scripts/generate-dev-certs.sh` at Kind setup time. Tests use
//! `with_no_cert_validation()` via the shared `fixtures::mc_session::connect_wt`:
//! the dev CA cert is not committed to the repo.
//!
//! # Wire format
//!
//! MH expects the FIRST framed message on a bidi stream to be a typed
//! `MhClientMessage{ConnectRequest{media_dial_token: <token>}}` protobuf
//! envelope (the dial token is the only connect credential, ADR-0039 §5),
//! 4-byte big-endian length prefix + encoded bytes. Mirrors MC's
//! `ClientMessage{JoinRequest{...}}` discipline. Source of truth:
//! `crates/mh-service/src/webtransport/connection.rs` Step 3 region.
//!
//! # Edge sum (README per-file edge-sum header rule)
//!
//! Only the `#[serial(mh_notifications)]` fns declare slots, and that group
//! runs one at a time, so the concurrent sum is its largest member: S5
//! 2 + 1 + 1 = 4 (S4 1 + 1 = 2; CHURN 1 + 2 + 1 = 4). Audio only.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 4

#![cfg(feature = "flows")]

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::gc_client::{CreateMeetingRequest, GcClient, JoinMeetingResponse};
use env_tests::fixtures::injection::{
    self, assert_mc_programmed_a_carrying_pod, injectable_handlers, Injection,
    BASELINE_SETTLE_BOUND,
};
use env_tests::fixtures::loki;
use env_tests::fixtures::mc_session::{self, connect_wt, McSession};
use env_tests::fixtures::media::{
    assert_relayed_on_slot, bind_until_received, bind_until_received_each, drain, read_frame,
};
use env_tests::fixtures::mh_close::expect_session_close;
use env_tests::fixtures::mh_grpc::{self, ReleaseOnDrop};
use env_tests::fixtures::participant::{self, open_sessions};
use env_tests::fixtures::{AuthClient, PrometheusClient};
use proto_gen::dark_tower::internal::v1::EgressStream;
use proto_gen::dark_tower::signaling::v1::{MhCloseCode, TransportMode};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

// ============================================================================
// Test infrastructure
// ============================================================================

/// Shared cluster connection (initialized once, reused across all tests).
static CLUSTER: OnceCell<ClusterConnection> = OnceCell::const_new();

async fn cluster() -> &'static ClusterConnection {
    CLUSTER
        .get_or_init(|| async {
            let cluster = ClusterConnection::new()
                .await
                .expect("Failed to connect to cluster - ensure port-forwards are running");
            cluster
                .check_ac_health()
                .await
                .expect("AC service must be running for MH QUIC tests");
            cluster
                .check_gc_health()
                .await
                .expect("GC service must be running for MH QUIC tests");
            cluster
        })
        .await
}

/// Create a meeting and join via GC, returning the join response (which
/// contains the meeting JWT and the assigned MC's WebTransport URL).
///
/// The caller is responsible for choosing what to do next: open the MC
/// WebTransport (so the handler set is populated and `RegisterMeeting` fires
/// to all assigned MHs) or skip directly to MH.
async fn gc_create_and_join(
    cluster: &ClusterConnection,
    user_token: &str,
    meeting_name: &str,
) -> JoinMeetingResponse {
    let gc_client = GcClient::new(&cluster.gc_base_url);

    let create_request = CreateMeetingRequest::new(meeting_name);
    let created = gc_client
        .create_meeting(user_token, &create_request)
        .await
        .expect("GC should create meeting");

    gc_client
        .join_meeting(&created.meeting_code, user_token)
        .await
        .expect("GC should issue meeting token + MC assignment")
}

/// Open a bidi stream on `conn` and write the JWT frame on the send side.
///
/// Returns the live streams so the caller can control read timing and the
/// disconnect.
///
/// IMPORTANT — held-open assertion warning: MH closes its send-half of the
/// JWT-carrier bidi stream immediately after `accept_bi()` (see
/// `crates/mh-service/src/webtransport/connection.rs:163`, where the
/// SendStream is bound to `_` and dropped). From the client's view, `recv`
/// on this stream sees `Ok(None)` (clean end-of-stream) almost instantly,
/// even though the WebTransport SESSION remains alive. Don't use this recv
/// stream as a held-open signal — assert on `conn.closed()` instead.
/// The recv stream IS still useful for negative tests: peer close on the
/// session causes the recv to error/finish, which is observable here.
async fn send_jwt_on_bi_stream(
    conn: &wtransport::Connection,
    media_dial_token: &str,
) -> (wtransport::SendStream, wtransport::RecvStream) {
    // The open-bi + MH connect-envelope framing lives in the shared fixture
    // (`mc_session::mh_open_connect`); this wrapper survives only to carry the
    // held-open warning above, which is specific to how THIS suite reads the
    // returned recv stream.
    mc_session::mh_open_connect(conn, media_dial_token).await
}

// ----------------------------------------------------------------------------
// Negative-test helpers (security guidance: never include the JWT in panics).
// ----------------------------------------------------------------------------

/// Truncate a JWT to the first 16 chars + ellipsis for safe inclusion in
/// assertion failure messages. Per @security plan-stage guidance: real meeting
/// JWTs carry PII in their claims (`participant_id`, `sub`); even forged tokens
/// echo attacker-supplied content. Don't normalize logging full tokens.
fn jwt_preview(jwt: &[u8]) -> String {
    let s = std::str::from_utf8(jwt).unwrap_or("<non-utf8>");
    if s.len() <= 16 {
        format!("{s}...")
    } else {
        format!("{}...", &s[..16])
    }
}

/// Connect to MH and send a bad credential, then assert MH closes the SESSION
/// with `MH_CLOSE_CODE_DECLINED` (ADR-0039 §7): one `CLOSE_WEBTRANSPORT_SESSION`
/// capsule, empty message. Every credential failure is the same generic
/// DECLINED at the peer — the failure KIND stays on `mh_jwt_validations_total`.
///
/// POSITIVE CONTROL, same handler, same test: the VALID token from the real
/// join is admitted and held open. That is what proves the DECLINED came from
/// credential validation, not from an unreachable or misconfigured pod.
///
/// **Why session-level, not stream-level**: per the warning on
/// `send_jwt_on_bi_stream`, the bidi recv stream sees `Ok(None)` on EVERY
/// connection path, so only the session end distinguishes rejection from
/// acceptance — and only the capsule distinguishes a CODED rejection from
/// transport loss.
async fn assert_mh_rejects(handler_url: &str, jwt: &str, valid_jwt: &str) {
    let conn = connect_wt(handler_url).await;
    let (_send, _recv) = send_jwt_on_bi_stream(&conn, jwt).await;
    expect_session_close(
        &conn,
        MhCloseCode::Declined,
        Duration::from_secs(5),
        &format!(
            "bad credential (jwt prefix: {})",
            jwt_preview(jwt.as_bytes())
        ),
    )
    .await;

    let valid = connect_wt(handler_url).await;
    let (_vsend, _vrecv) = send_jwt_on_bi_stream(&valid, valid_jwt).await;
    let held = tokio::time::timeout(Duration::from_millis(2500), valid.closed()).await;
    assert!(
        held.is_err(),
        "POSITIVE CONTROL: the valid token was not held open on the same handler ({held:?}) — \
         the DECLINED above cannot be attributed to credential validation"
    );
}

// ============================================================================
// Scenario 1: the handler set is populated in JoinResponse
// ============================================================================

/// Test: GC's join response includes a non-empty `mc_assignment` and, after
/// the client connects to MC and sends a `JoinRequest`, MC's `JoinResponse`
/// includes a `media_handler_set` with non-empty
/// `media_handler_url` values pointing at MH WebTransport endpoints.
///
/// Ground truth: `crates/mc-service/src/webtransport/connection.rs`
/// (`build_join_response`) projects the set from the meeting's Active handlers. In Kind,
/// `infra/kind/scripts/deploy.sh:render_env_overlay` renders the MH advertise
/// addresses as host-reachable URLs, so the URLs returned here are reachable from the test.
///
/// On-call: if this fails after a deploy, suspect MH ConfigMap advertise
/// address misconfiguration (`MH_WEBTRANSPORT_ADVERTISE_ADDRESS`) or Redis
/// MH-assignment data missing for the meeting.
#[tokio::test]
async fn test_handler_set_present_in_join_response() {
    let cluster = cluster().await;
    let (user_token, display_name) = AuthClient::new(&cluster.ac_base_url)
        .register_owned_user("MH QUIC Handler Set User")
        .await
        .token_and_name();

    let gc_join = gc_create_and_join(cluster, &user_token, "MH URL Present Test").await;

    let mc_url = gc_join
        .mc_assignment
        .webtransport_endpoint
        .as_ref()
        .expect("MC assignment must include webtransport_endpoint");

    let join_response = mc_join(
        mc_url,
        &gc_join.meeting_id.to_string(),
        &gc_join.token,
        &display_name,
    )
    .await;

    let handlers = &join_response
        .media_handler_set
        .as_ref()
        .expect("MC always sends a media_handler_set")
        .handlers;
    assert!(
        !handlers.is_empty(),
        "JoinResponse.media_handler_set must be non-empty (MC lists every acked initial handler)",
    );

    for (idx, server) in handlers.iter().enumerate() {
        assert!(
            !server.media_handler_url.is_empty(),
            "media_handler_set.handlers[{}].media_handler_url must be non-empty",
            idx
        );
        assert!(
            server.media_handler_url.starts_with("https://"),
            "media_handler_set.handlers[{}].media_handler_url must use https:// scheme (got: {})",
            idx,
            server.media_handler_url,
        );
    }
}

// ============================================================================
// Scenarios 2 & 3: MH JWT acceptance / rejection
// ============================================================================

/// Send a `JoinRequest` to MC over a fresh WebTransport connection and read
/// the framed `JoinResponse`. Driving a real MC join is required to make MC
/// fire `RegisterMeeting` to every assigned MH (R-12), which is the
/// precondition for MH-side tests that expect a registered meeting.
///
/// Returns the parsed `JoinResponse`; the WebTransport session is DROPPED on
/// return — which, since story 2 task 12, ENDS the meeting if this was its only
/// participant (the last participant's clean leave ends a meeting, and MC's
/// teardown then releases it on every media handler). So this is ONLY for a
/// caller that reads the `JoinResponse` and does nothing with the meeting
/// afterwards. A caller that goes on to use the meeting on MH must use
/// [`join_with_registered_mh`], which keeps the MC half alive by type.
async fn mc_join(
    mc_url: &str,
    meeting_id: &str,
    meeting_token: &str,
    participant_name: &str,
) -> proto_gen::dark_tower::signaling::v1::JoinResponse {
    // Connection, framing, the `JoinRequest` field list, and the join
    // positive-control (sender_id / handler set / handler-url present) all
    // live in the shared `mc_session` fixture.
    let mut session = McSession::connect(mc_url).await;
    mc_session::mc_join(
        &mut session,
        meeting_id,
        meeting_token,
        participant_name,
        participant_name,
    )
    .await
}

/// Pick ANY assigned handler, taken in ARBITRARY Redis enumeration order — NOT
/// the steered one. The handler set is connection bootstrap data and is
/// deliberately unsorted, so its head carries no relationship to placement.
///
/// Legitimate for this suite's callers: they need "some handler on which this
/// meeting is registered", and MC pushes `RegisterMeeting` to EVERY assigned
/// handler, so both answer the question identically. The two answers may
/// nonetheless *appear* to agree on any given run — the steered handler is
/// always the lexicographically smallest assigned `mh_id`, so an arbitrary pick
/// coincides with it some of the time, by accident and never because they are
/// the same question.
///
/// A caller that needs the handler MC DIRECTED a client to send on must read the
/// send directive instead (see `27_mc_slot_placement.rs`).
fn any_registered_entry(
    join_response: &proto_gen::dark_tower::signaling::v1::JoinResponse,
) -> &proto_gen::dark_tower::signaling::v1::MediaServerInfo {
    join_response
        .media_handler_set
        .as_ref()
        .and_then(|s| s.handlers.first())
        .filter(|m| !m.media_handler_url.is_empty())
        .expect("MC JoinResponse must include at least one non-empty MH URL")
}

/// [`any_registered_entry`]'s url plus THIS member's `media_dial` token for
/// that handler (ADR-0039 §5) — the credential MH admits on.
fn any_registered_mh(
    join_response: &proto_gen::dark_tower::signaling::v1::JoinResponse,
) -> (String, String) {
    let entry = any_registered_entry(join_response);
    assert!(
        !entry.media_dial_token.is_empty(),
        "MC JoinResponse handler entry carries no media_dial token — MC mints one for \
         every member (MC defect)"
    );
    (
        entry.media_handler_url.clone(),
        entry.media_dial_token.clone(),
    )
}

/// A meeting registered on MH by a real GC→MC join, WITH that join's MC
/// session held open for as long as this value lives.
///
/// # Why the MC session is bundled, not returned separately
///
/// Since story 2 task 12 the last participant's clean leave ENDS a meeting, and
/// MC's teardown then calls `EndMeeting` on every handler — which releases the
/// meeting there and closes its connections. A caller that dropped the MC
/// session would have its meeting torn down underneath the MH half of its test,
/// and the symptom would be a confusing transport error, not an assertion
/// failure pointing here. Bundling makes that unrepresentable: a caller cannot
/// hold `jwt`/`handler_url` without holding the session. (`#[must_use]` would not
/// do it: `let _ = …` both drops immediately AND silences the warning.)
struct RegisteredMeeting {
    /// The meeting's id (GC's join answer): the scope of meeting-scoped log
    /// evidence.
    meeting_id: uuid::Uuid,
    /// This member's `media_dial` token for `handler_url` (what MH admits on,
    /// ADR-0039 §5). A bearer credential: never in a panic or assert message.
    dial_token: String,
    /// One MH WebTransport URL on which the meeting is registered.
    handler_url: String,
    /// The MC session keeping the meeting alive. Never read; held.
    _mc_session: McSession,
}

/// Drive the full GC→MC join so MC fires `RegisterMeeting` to all assigned MHs,
/// and keep the meeting alive (see [`RegisteredMeeting`]). Used by the MH-side
/// scenarios that need a "registered meeting" precondition.
async fn join_with_registered_mh(
    cluster: &ClusterConnection,
    user_token: &str,
    display_name: &str,
    meeting_name: &str,
) -> RegisteredMeeting {
    let gc_join = gc_create_and_join(cluster, user_token, meeting_name).await;
    let mc_url = gc_join
        .mc_assignment
        .webtransport_endpoint
        .clone()
        .expect("MC assignment must include webtransport_endpoint");

    let mut session = McSession::connect(&mc_url).await;
    let join_response = mc_session::mc_join(
        &mut session,
        &gc_join.meeting_id.to_string(),
        &gc_join.token,
        display_name,
        display_name,
    )
    .await;

    let (handler_url, dial_token) = any_registered_mh(&join_response);
    RegisteredMeeting {
        meeting_id: gc_join.meeting_id,
        dial_token,
        handler_url,
        _mc_session: session,
    }
}

/// Test: MH accepts a connection authenticated by a valid MC-minted `media_dial` token for a
/// registered meeting, and holds the WebTransport session open (no immediate
/// disconnect, no session-level close).
///
/// Asserts at the SESSION level via `conn.closed()`, NOT at the JWT-carrier
/// bidi stream level. MH closes its send-half of that bidi stream immediately
/// after accept (see `crates/mh-service/src/webtransport/connection.rs:163`),
/// which surfaces to the client as `Ok(None)` on the recv side — but the
/// session is still alive. The `conn.closed()` future only resolves when the
/// WT session itself closes.
///
/// On-call: if this fails, read `mh_jwt_validations_total{token_type="media_dial"}`
/// by `failure_reason` (Scenario 24 of `docs/runbooks/mh-incident-response.md`):
/// `no_meeting_key` = MC's RegisterMeeting did not land before the token was
/// issued; `signature_invalid` = the registered key and MC's signing key
/// disagree.
// `#[serial]`: one MH-dialling fn of this binary at a time, which is what the
// header's Edge-sum figure counts. No counter attribution rests on it (the
// counter tests were deleted 2026-11-28).
#[serial_test::serial(mh_notifications)]
#[tokio::test]
async fn test_mh_accepts_valid_media_dial_token() {
    let cluster = cluster().await;
    let auth_client = AuthClient::new(&cluster.ac_base_url);
    let (user_token, display_name) = auth_client
        .register_owned_user("MH Valid JWT User")
        .await
        .token_and_name();

    let meeting = join_with_registered_mh(
        cluster,
        &user_token,
        &display_name,
        "MH Valid JWT Test Meeting",
    )
    .await;
    // Held for the whole test: `meeting` owns the MC session keeping it alive.
    let (jwt, handler_url) = (meeting.dial_token.clone(), meeting.handler_url.clone());

    let conn = connect_wt(&handler_url).await;
    let (_send, _recv) = send_jwt_on_bi_stream(&conn, &jwt).await;

    // Held-open invariant: `conn.closed()` resolves with the close reason
    // only after the WebTransport session terminates. If the session is
    // alive and healthy, the future is pending; the timeout firing is the
    // success signal. 2.5s gives generous headroom over network jitter.
    let close_outcome = tokio::time::timeout(Duration::from_millis(2500), conn.closed()).await;

    assert!(
        close_outcome.is_err(),
        "MH closed the WebTransport session within 2.5s of a valid JWT — \
         expected the session to be held open. Likely cause: MC→MH \
         RegisterMeeting missing for this meeting (no_meeting_key), a key \
         mismatch (signature_invalid), or TLS/WT framing mismatch. Close reason: {close_outcome:?}",
    );
}

/// Test: MH rejects the real `media_dial` token with a tampered signature.
///
/// Mirrors `test_mc_rejects_invalid_meeting_token` in `24_join_flow.rs`.
/// Exercises MH's signature-verification path (EdDSA against the meeting's
/// registered `media_dial` key, ADR-0039 §5 step d).
///
/// On-call: if this passes when MH accepts the token (i.e., this test FAILS
/// because we never observed a peer-close), suspect that MH's JWT validator
/// is not enforcing signature verification — security-critical.
// `#[serial]`: see `test_mh_accepts_valid_media_dial_token`.
#[serial_test::serial(mh_notifications)]
#[tokio::test]
async fn test_mh_rejects_forged_media_dial_token() {
    let cluster = cluster().await;
    let auth_client = AuthClient::new(&cluster.ac_base_url);
    let (user_token, display_name) = auth_client
        .register_owned_user("MH Forged JWT User")
        .await
        .token_and_name();

    let meeting = join_with_registered_mh(
        cluster,
        &user_token,
        &display_name,
        "MH Forged JWT Test Meeting",
    )
    .await;
    // Held for the whole test: `meeting` owns the MC session keeping it alive.
    let handler_url = meeting.handler_url.clone();

    // The REAL dial token with one signature character flipped: structurally
    // valid, registered meeting, correct aud — only the signature is wrong, so
    // the DECLINED is attributable to signature verification (step d).
    let forged = mc_session::tamper_jws_signature(&meeting.dial_token);

    assert_mh_rejects(&handler_url, &forged, &meeting.dial_token).await;
}

/// Test: MH rejects an oversized `media_dial` token (> `MAX_JWT_SIZE_BYTES` = 8192 in
/// `crates/common/src/jwt.rs:73`).
///
/// 9000 bytes of benign filler ('A' repeats) — well over the 8KB validator
/// cap, well under the 64KB framing cap. Exercises the size check at
/// the `media_dial` verifier's size cap (step a) before any parse or signature work.
///
/// On-call: if this fails (i.e., MH does NOT close the connection), MH may
/// be allocating per-byte memory before enforcing the size cap — DoS risk.
// `#[serial]`: see `test_mh_accepts_valid_media_dial_token`.
#[serial_test::serial(mh_notifications)]
#[tokio::test]
async fn test_mh_rejects_oversized_media_dial_token() {
    let cluster = cluster().await;
    let auth_client = AuthClient::new(&cluster.ac_base_url);
    let (user_token, display_name) = auth_client
        .register_owned_user("MH Oversized JWT User")
        .await
        .token_and_name();

    let meeting = join_with_registered_mh(
        cluster,
        &user_token,
        &display_name,
        "MH Oversized JWT Test Meeting",
    )
    .await;
    // Held for the whole test: `meeting` owns the MC session keeping it alive.
    let handler_url = meeting.handler_url.clone();

    // Benign filler — explicitly NOT shaped like a real JWT (no dots, no
    // base64 header) so we don't normalize logging realistic-looking tokens.
    let oversized = "A".repeat(9000);
    assert_mh_rejects(&handler_url, &oversized, &meeting.dial_token).await;
}

// ============================================================================
// Scenario 5: MC is notified of THIS meeting's MH disconnect (Loki)
// ============================================================================

/// Test: After a client cleanly disconnects a WebTransport session from MH,
/// MC received MH's `NotifyParticipantDisconnected` for THAT participant of
/// THAT meeting (R-17): MC's own `Participant disconnected from MH` line,
/// scoped to the test's meeting id and matched on the test's own user id (the
/// token `sub` MH names the participant by).
///
/// Per-entity evidence only. The process-wide
/// `mc_mh_notifications_received_total{event_type="disconnected"}` is not
/// read: it rises for any meeting's disconnect. That the notification is
/// COUNTED is proven in-process
/// (`crates/mc-service/tests/media_coordination_integration.rs`).
///
/// On-call: if this fails, the MH connection-handler cleanup path
/// (`crates/mh-service/src/webtransport/connection.rs`) may not be reached —
/// check MH logs for "Connection closed and cleaned up" — or MH -> MC gRPC is
/// failing (network policy egress :50052, MH's AC token).
#[tokio::test]
#[serial_test::serial(mh_notifications)]
async fn test_mh_disconnect_is_notified_to_mc_for_this_meeting() {
    let cluster = cluster().await;
    // The evidence is MC's log line: fail now without Loki.
    let loki_url = loki::require_loki(cluster).await;
    let since_ns = loki::since_now_ns();

    let auth_client = AuthClient::new(&cluster.ac_base_url);
    let user = auth_client
        .register_owned_user("MH MC Disconnect User")
        .await;
    // What MH names the participant by in its notification, and so what MC
    // logs as `participant_id`: the verified token's `sub`, i.e. this test's
    // own user id (not the per-join id of MC's `JoinResponse`).
    let notified_as = user.user_id.to_string();
    let (user_token, display_name) = user.token_and_name();

    let meeting = join_with_registered_mh(
        cluster,
        &user_token,
        &display_name,
        "MH Disconnect Notification Test Meeting",
    )
    .await;
    // Held for the whole test: `meeting` owns the MC session keeping it alive.
    let (jwt, handler_url) = (meeting.dial_token.clone(), meeting.handler_url.clone());

    let conn = connect_wt(&handler_url).await;
    let (mut send, _recv) = send_jwt_on_bi_stream(&conn, &jwt).await;

    // Clean close: finish the send stream (produces Ok(None) on the server's
    // recv) and drop the connection. Matches the `ClientClosed` branch in
    // `crates/mh-service/src/webtransport/connection.rs`.
    send.finish()
        .await
        .expect("client send.finish() should succeed");
    drop(conn);

    // MC's own record, for THIS meeting and THIS participant. The chain is
    // MH's fire-and-forget notify task -> gRPC -> MC's handler -> log ingest;
    // the bound is the shared log-ingest ceiling (failure-only).
    let scope = loki::MeetingScope {
        cluster,
        loki: loki_url,
        meeting_id: meeting.meeting_id,
        since_ns,
    };
    scope
        .await_entry(
            loki::MC_MH_DISCONNECTED,
            env_tests::eventual::ConsistencyCategory::LogAggregation.timeout(),
            Duration::from_secs(1),
            "mh-disconnect-not-notified",
            |es| {
                es.iter()
                    .position(|e| e.field("participant_id") == Some(notified_as.as_str()))
            },
        )
        .await;
}

// ============================================================================
// Scenario 8 (R-55/R-56/R-57): end-to-end trace continuity — STUB
// ============================================================================

/// R-55/R-56/R-57 trace-continuity stub — authoritative coverage is at the
/// component tier:
///
/// - `crates/mc-service/tests/otel_grpc_inbound_continuity.rs` — inbound gRPC
///   `traceparent` → `server_interceptor` → handler span reparent.
/// - `crates/mc-service/tests/otel_grpc_outbound_integration.rs` — GcClient +
///   MhClient `client_interceptor` injects the active span's `traceparent`.
/// - `crates/mc-service/tests/otel_webtransport_integration.rs` — WebTransport
///   `ClientMessage.trace_parent` → connection span reparent.
///
/// We cannot assert trace continuity from env-tests because the Kind
/// OTel-collector runs at `verbosity: normal` and does NOT log per-span
/// trace-ids; forcing `detailed` to grep spans out of collector logs would
/// break the PII-minimization control (untrusted browser-supplied `tracestate`
/// would land in collector stdout). Asserting continuity would instead require
/// a queryable trace backend (Tempo/Jaeger), which is out of scope for R-55.
/// Tracked in `docs/TODO.md` (trace-backend breadcrumb).
#[tokio::test]
#[ignore = "covered at component tier — see crates/mc-service/tests/otel_grpc_inbound_continuity.rs, otel_grpc_outbound_integration.rs, otel_webtransport_integration.rs"]
async fn test_mc_trace_continuity_end_to_end() {
    // Intentionally unimplemented. See doc-comment above.
}

// ============================================================================
// Story 2 task 10: server mute at MH ingress (S4), two-sender attribution (S5)
// and runtime edge churn — the multi-party forwarding proof on the live cluster
// (R-4, R-5, R-9, R-33; ADR-0036 §7, §9).
//
// All three open MH sessions for a real GC -> MC meeting and declare receive
// slots; they share the `mh_notifications` serial key so the file's
// concurrent edge sum is its largest member (header "Edge sum").
// ============================================================================

/// One marker per participant role, in the datagram payload (MH is keyless:
/// the payload survives byte-identically, so the marker names the sender).
const MARK_A: u8 = 0xA4;
const MARK_B: u8 = 0xB4;
const MARK_C: u8 = 0xC4;

use env_tests::fixtures::participant::AUDIO;
/// Margin over MC's settle window (one shared home).
use env_tests::fixtures::participant::VIEW_MARGIN;

/// Rig bound on one send-until-observed phase. A precondition for unreliable
/// QUIC datagrams, never a performance assertion.
const PHASE_DEADLINE: Duration = Duration::from_secs(30);

/// Sequence-number floors separating frames by phase, so a frame still queued
/// from an earlier phase can never be read as evidence about a later one.
const SEQ_PRE: u32 = 1;
const SEQ_MUTED: u32 = 1_000_000;
// The shared binding sequence (`next_audio_sequence`) must stay below every
// hand-rolled phase floor, or a sender's GoP counter could regress.
const _: () = assert!(SEQ_MUTED >= env_tests::fixtures::media::AUDIO_SEQUENCE_CEILING);
const SEQ_REASSERTED: u32 = 2_000_000;
const SEQ_UNMUTED: u32 = 3_000_000;
const SEQ_CHURN_ADD: u32 = 4_000_000;
const SEQ_CHURN_REMOVE: u32 = 5_000_000;

/// One MC-shaped egress stream (story 2 task 20 edge model): `source` into
/// `subscriber`'s declared slot at `ordinal`, with MC's id packing
/// `(subscriber << 8) | ordinal`, one candidate at stream 0, priority group 1;
/// its transport is the candidate's declared one (DATAGRAM, via
/// [`install_s4`]).
fn mc_shaped_edge(subscriber: u32, ordinal: u32, slot: u32, source: u32) -> EgressStream {
    injection::edge(
        (subscriber << 8) | ordinal,
        subscriber,
        slot,
        source,
        u32::from(env_tests::fixtures::media::AUDIO_SEND_ID),
    )
}

/// S4 (story 2 R-9; ADR-0036 §7; story 3 R-16): a server-muted sender's
/// datagrams are not forwarded — the mute being
/// the sender's declared audio stream at DROP_AT_INGRESS, and the unmute that
/// stream back at FORWARD; the mute is SOURCE-only (the
/// muted participant still hears its peer); it survives a re-assert at the
/// same and at a new generation; and an unmute restores forwarding within one
/// generation.
///
/// # Evidence, per the env-tests README evidence rule
///
/// - NON-FORWARDING, per receiver: B never receives an A-marked frame whose
///   sequence number was sent while the mute was live, bracketed by B
///   hearing A BEFORE the mute (PRE) and again after the unmute (UNMUTED).
///   No drop or forward counter is read: both are process-wide, so neither a
///   rise nor a flat line is evidence about THIS sender. That the drops are
///   COUNTED under `server_muted` is proven in-process
///   (`crates/mh-service/tests/media_attribution_integration.rs::an_audio_drop_at_ingress_stream_drops_server_muted`).
/// - LIVENESS (positive control): A keeps receiving B's frames while muted.
///
/// The mute is injected directly (see [`Injection`]) because "survives a
/// re-assert at the SAME generation" has no public path: MC sends no RPC for
/// an unchanged snapshot until story 4's §8 cadence. So the re-asserts here
/// are the TEST's own re-registrations, at the same generation and at a new
/// one. The host-driven mute through MC's public API is env-test 35's S3,
/// which does not cover same-generation survival.
#[tokio::test]
#[serial_test::serial(mh_notifications)]
async fn test_server_muted_sender_is_dropped_at_mh_ingress_and_survives_reassert() {
    server_mute_s4().await;
}

/// Install `edges` declaring each of `senders`' audio stream (DATAGRAM), with
/// `muted` (if any) at DROP_AT_INGRESS and the rest FORWARD.
async fn install_s4(
    injection: &mut Injection<'_>,
    generation: u64,
    edges: Vec<EgressStream>,
    senders: impl IntoIterator<Item = u32>,
    muted: Option<u32>,
) {
    use env_tests::fixtures::media::AUDIO_SEND_ID;
    use proto_gen::dark_tower::internal::v1::SourceDisposition;
    let sources = senders
        .into_iter()
        .map(|sender_id| {
            injection::source_stream(
                sender_id,
                u32::from(AUDIO_SEND_ID),
                TransportMode::Datagram,
                if muted == Some(sender_id) {
                    SourceDisposition::DropAtIngress
                } else {
                    SourceDisposition::Forward
                },
            )
        })
        .collect();
    injection.install_declared(generation, edges, sources).await;
}

async fn server_mute_s4() {
    let cluster = cluster().await;
    // This fn ends its meeting through the Loki-proved end path: fail at once
    // without Loki, not after the whole scenario.
    loki::require_loki(cluster).await;
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    let window = participant::settle_window(cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let mut ps = participant::meeting_of(&auth, &gc, "Server Mute S4", &["A", "B"]).await;
    let (x, y) = participant::two_offered_handlers("S4", &ps);
    let (a, b) = (ps[0].sender_id(), ps[1].sender_id());
    // Declared slot ids from a range disjoint from the sender ids.
    let (a_slot, b_slot) = (7_u32, 513_u32);

    let sessions = open_sessions("S4", &ps, &[&x, &y]).await;
    ps[0].declare(&[a_slot], &[]).await;
    ps[1].declare(&[b_slot], &[]).await;
    let bound = window + VIEW_MARGIN;
    ps[0]
        .converge("S4", bound, |v, d| {
            v.is_some_and(|v| participant::filled_senders(v, AUDIO) == vec![b]) && d.is_some()
        })
        .await;
    ps[1]
        .converge("S4", bound, |v, d| {
            v.is_some_and(|v| participant::filled_senders(v, AUDIO) == vec![a]) && d.is_some()
        })
        .await;

    // PRE-INJECTION positive control: MC's own policy forwards A -> B.
    let b_edge_url = ps[1].slot_url(a, AUDIO);
    let pre = bind_until_received(
        "S4 PRE",
        sessions[1][&b_edge_url].connection(),
        &[(sessions[0][&b_edge_url].connection(), MARK_A)],
        &[],
    )
    .await;
    assert_relayed_on_slot("S4 PRE", &pre[&MARK_A], b_slot, MARK_A, "A");

    // INJECT on every handler-set MH pod: the same A <-> B edges MC would program, plus A muted.
    let handlers = injectable_handlers(&prom, BASELINE_SETTLE_BOUND, &ps[0]).await;
    let token = mh_grpc::mc_service_token(&cluster.ac_base_url).await;
    let cleanup = ReleaseOnDrop::new(token.clone());
    let edges = || {
        vec![
            mc_shaped_edge(b, 0, b_slot, a),
            mc_shaped_edge(a, 0, a_slot, b),
        ]
    };
    let mut injections = Vec::new();
    for handler in &handlers {
        injections.push(Injection::open(handler, &token, &cleanup, &ps[0], &prom).await);
    }
    assert_mc_programmed_a_carrying_pod(&injections);
    for injection in &mut injections {
        let g = injection.generation(0);
        install_s4(injection, g, edges(), [a, b], Some(a)).await;
    }

    // MUTED: A sends on BOTH sessions (so both pods see muted ingress), B sends
    // too. A must keep hearing B; B must never hear a muted-phase A frame.
    let a_conns: Vec<_> = [&x, &y]
        .iter()
        .map(|u| sessions[0][*u].connection())
        .collect();
    let b_conns: Vec<_> = [&x, &y]
        .iter()
        .map(|u| sessions[1][*u].connection())
        .collect();
    let muted_phase = |floor: u32, phase: &'static str| {
        let a_conns = a_conns.clone();
        let b_conns = b_conns.clone();
        async move {
            let deadline = Instant::now() + PHASE_DEADLINE;
            let mut heard_b = false;
            let mut rounds = 0_u32;
            while !heard_b || rounds < 50 {
                assert!(
                    Instant::now() < deadline,
                    "{phase}: within {PHASE_DEADLINE:?} the muted participant A never heard B \
                     (the mute must be SOURCE-only) — check mh_media_frames_dropped_total{{reason}}"
                );
                rounds += 1;
                for conn in &a_conns {
                    conn.send_datagram(env_tests::fixtures::media::audio_datagram(
                        floor + rounds,
                        MARK_A,
                    ))
                    .unwrap_or_else(|e| panic!("{phase}: A could not send: {e}"));
                }
                for conn in &b_conns {
                    conn.send_datagram(env_tests::fixtures::media::audio_datagram(
                        floor + rounds,
                        MARK_B,
                    ))
                    .unwrap_or_else(|e| panic!("{phase}: B could not send: {e}"));
                }
                for conn in &b_conns {
                    drain(conn, |marker, seq, _| {
                        assert!(
                            !(marker == MARK_A && seq > floor),
                            "{phase}: B received A's frame {seq}, sent while A was SERVER-MUTED \
                             — the mute was bypassed"
                        );
                    })
                    .await;
                }
                for conn in &a_conns {
                    drain(conn, |marker, seq, _| {
                        if marker == MARK_B && seq > floor {
                            heard_b = true;
                        }
                    })
                    .await;
                }
            }
        }
    };
    muted_phase(SEQ_MUTED, "S4 MUTED").await;

    // RE-ASSERT at the SAME generation (a no-op that must keep the mute), then
    // at a NEW generation still carrying it.
    for injection in &mut injections {
        let g = injection.generation(0);
        install_s4(injection, g, edges(), [a, b], Some(a)).await;
    }
    for injection in &mut injections {
        let g = injection.generation(1);
        install_s4(injection, g, edges(), [a, b], Some(a)).await;
    }
    muted_phase(SEQ_REASSERTED, "S4 REASSERTED").await;
    // UNMUTE: the next generation without A. B hears A again, on B's slot.
    for injection in &mut injections {
        let g = injection.generation(2);
        install_s4(injection, g, edges(), [a, b], None).await;
    }
    let deadline = Instant::now() + PHASE_DEADLINE;
    let mut resumed = None;
    let mut seq = SEQ_UNMUTED;
    while resumed.is_none() {
        assert!(
            Instant::now() < deadline,
            "S4 UNMUTED: B did not hear A within {PHASE_DEADLINE:?} of the unmute generation"
        );
        seq += 1;
        for conn in &a_conns {
            conn.send_datagram(env_tests::fixtures::media::audio_datagram(seq, MARK_A))
                .unwrap_or_else(|e| panic!("S4 UNMUTED: A could not send: {e}"));
        }
        for conn in &b_conns {
            drain(conn, |marker, s, slot| {
                if marker == MARK_A && s > SEQ_UNMUTED {
                    resumed = Some(slot);
                }
            })
            .await;
        }
    }
    assert_eq!(
        resumed,
        Some(b_slot),
        "S4 UNMUTED: A's frames land on B's slot"
    );

    // CLEANUP: release PROVED before any session closes, then every
    // participant leaves and THIS meeting is proved ended on MC.
    injection::release_and_end_meeting("S4 CLEANUP", injections, &cleanup, cluster, &prom, ps)
        .await;
    drop(sessions);
}

/// S5 (story 2 R-5, R-30): two REAL senders transmitting CONCURRENTLY into one
/// receiver, and EVERY frame the receiver gets is relayed onto the slot the
/// receiver's OWN `StreamAssignments` names for that frame's sender — never
/// the other sender's. The binding loopback could not prove this (one sender);
/// `27_mc_slot_placement.rs` proves each ordered pair one sender at a time.
///
/// MC programs everything (no injection). All three participants connect to
/// ONE handler, so both of R's edges live on one transport and a mix-up would
/// be observable on it.
///
/// Driven by MC's REAL policy (no injection). What this proves is the
/// receiver-side property only: no frame is ever relayed onto the other
/// sender's slot. That MC's registrations carry `source_streams` at all needs
/// no separate proof here: MH has no other reading, and a candidate-bearing
/// registration without them is rejected (`rejected_transport_inconsistent`),
/// so any frame relayed here was routed by a declared registration.
#[tokio::test]
#[serial_test::serial(mh_notifications)]
async fn test_two_concurrent_senders_into_one_receiver_are_never_misattributed() {
    let cluster = cluster().await;
    let window = participant::settle_window(cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let mut ps = participant::meeting_of(&auth, &gc, "Two Sender S5", &["R", "A", "C"]).await;
    let (x, _y) = participant::two_offered_handlers("S5", &ps);
    let (a, c) = (ps[1].sender_id(), ps[2].sender_id());

    let sessions = open_sessions("S5", &ps, &[&x]).await;
    // Non-ordinal declared ids, one > 255 (u8-truncation would collide).
    ps[0].declare(&[513, 7], &[]).await;
    ps[1].declare(&[300], &[]).await;
    ps[2].declare(&[260], &[]).await;
    let bound = window + VIEW_MARGIN;
    ps[0]
        .converge("S5", bound, |v, _| {
            v.is_some_and(|v| {
                let mut f = participant::filled_senders(v, AUDIO);
                f.sort_unstable();
                let mut want = vec![a, c];
                want.sort_unstable();
                f == want
            })
        })
        .await;
    let (slot_a, slot_c) = (ps[0].slot_for(a, AUDIO), ps[0].slot_for(c, AUDIO));
    assert_ne!(slot_a, slot_c, "S5 PRECONDITION: distinct slots");
    assert_eq!(ps[0].slot_url(a, AUDIO), x);
    assert_eq!(ps[0].slot_url(c, AUDIO), x);

    let expected = |marker: u8| if marker == MARK_A { slot_a } else { slot_c };
    let first = bind_until_received_each(
        "S5",
        sessions[0][&x].connection(),
        &[
            (sessions[1][&x].connection(), MARK_A),
            (sessions[2][&x].connection(), MARK_C),
        ],
        &[],
        10,
        |marker, raw| {
            let (_, seq, slot) = read_frame(raw);
            assert_eq!(
                slot,
                expected(marker),
                "S5: frame {seq} from sender {marker:#04x} was relayed onto slot {slot}, not the \
                 slot R's own StreamAssignments names for that sender — MIS-ATTRIBUTED"
            );
        },
    )
    .await;
    assert_relayed_on_slot("S5 A", &first[&MARK_A], slot_a, MARK_A, "A");
    assert_relayed_on_slot("S5 C", &first[&MARK_C], slot_c, MARK_C, "C");
    drop(sessions);
}

/// Runtime edge churn (R-4; ADR-0036 §8): edges added and removed at a new
/// generation do not stall an UNRELATED egress flow. Per-meeting routes swap
/// atomically (`ArcSwap`) and per-connection egress queues are untouched by a
/// swap, so A -> B must keep flowing across both swaps: after EACH synchronous
/// apply echo, B receives an A frame sent after that swap. The added edge
/// C -> B must start delivering on its own slot, and once removed, no C frame
/// sent after the removal may arrive.
///
/// Injected directly (see [`Injection`]) because only a direct registration
/// can change ONE edge while leaving every participant's connectivity — and
/// so MC's own view — unchanged. Everyone connects to ONE handler, so all of
/// MC's edges are there and the injection targets every handler-set MH pod identically.
#[tokio::test]
#[serial_test::serial(mh_notifications)]
async fn test_edge_churn_at_a_new_generation_does_not_stall_unrelated_egress() {
    edge_churn().await;
}

async fn edge_churn() {
    let cluster = cluster().await;
    loki::require_loki(cluster).await;
    let window = participant::settle_window(cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let mut ps = participant::meeting_of(&auth, &gc, "Edge Churn", &["A", "B", "C"]).await;
    let (x, _y) = participant::two_offered_handlers("CHURN", &ps);
    let (a, b, c) = (ps[0].sender_id(), ps[1].sender_id(), ps[2].sender_id());
    let (b_slot_0, b_slot_1) = (513_u32, 3_u32);

    let sessions = open_sessions("CHURN", &ps, &[&x]).await;
    ps[0].declare(&[7], &[]).await;
    ps[1].declare(&[b_slot_0, b_slot_1], &[]).await;
    ps[2].declare(&[260], &[]).await;
    let bound = window + VIEW_MARGIN;
    ps[1]
        .converge("CHURN", bound, |v, _| {
            v.is_some_and(|v| participant::filled_senders(v, AUDIO).len() == 2)
        })
        .await;

    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    let handlers = injectable_handlers(&prom, BASELINE_SETTLE_BOUND, &ps[0]).await;
    let token = mh_grpc::mc_service_token(&cluster.ac_base_url).await;
    let cleanup = ReleaseOnDrop::new(token.clone());
    let mut injections = Vec::new();
    for handler in &handlers {
        injections.push(Injection::open(handler, &token, &cleanup, &ps[0], &prom).await);
    }
    assert_mc_programmed_a_carrying_pod(&injections);
    let a_to_b = || mc_shaped_edge(b, 0, b_slot_0, a);
    let c_to_b = || mc_shaped_edge(b, 1, b_slot_1, c);
    for injection in &mut injections {
        let g = injection.generation(0);
        install_s4(injection, g, vec![a_to_b()], [a, b, c], None).await;
    }

    let a_conn = sessions[0][&x].connection();
    let b_conn = sessions[1][&x].connection();
    let c_conn = sessions[2][&x].connection();

    // Send A (and C) until B has an A frame past `floor` and, when `want_c`,
    // a C frame past `floor` on its own slot. Every A frame must be on slot 0;
    // when `!want_c`, no C frame past `floor` may arrive at all.
    let phase = |floor: u32, want_c: bool, name: &'static str| async move {
        let deadline = Instant::now() + PHASE_DEADLINE;
        let (mut got_a, mut got_c) = (false, !want_c);
        let mut seq = floor;
        let mut after_a = 0_u32;
        while !(got_a && got_c && after_a >= 20) {
            assert!(
                Instant::now() < deadline,
                "{name}: within {PHASE_DEADLINE:?} of the swap B did not receive the expected \
                 frames (A after swap: {got_a}, C: {got_c}) — an unrelated flow STALLED across \
                 a policy swap"
            );
            seq += 1;
            a_conn
                .send_datagram(env_tests::fixtures::media::audio_datagram(seq, MARK_A))
                .unwrap_or_else(|e| panic!("{name}: A could not send: {e}"));
            c_conn
                .send_datagram(env_tests::fixtures::media::audio_datagram(seq, MARK_C))
                .unwrap_or_else(|e| panic!("{name}: C could not send: {e}"));
            drain(b_conn, |marker, s, slot| {
                if s <= floor {
                    return;
                }
                if marker == MARK_A {
                    assert_eq!(slot, b_slot_0, "{name}: A's frames stay on B's slot 0");
                    got_a = true;
                }
                if marker == MARK_C {
                    assert!(
                        want_c,
                        "{name}: C frame {s} arrived after C -> B was REMOVED"
                    );
                    assert_eq!(slot, b_slot_1, "{name}: C's frames land on B's slot 1");
                    got_c = true;
                }
            })
            .await;
            if got_a {
                after_a += 1;
            }
        }
    };

    phase(SEQ_PRE, false, "CHURN BASE").await;
    for injection in &mut injections {
        let g = injection.generation(1);
        install_s4(injection, g, vec![a_to_b(), c_to_b()], [a, b, c], None).await;
    }
    phase(SEQ_CHURN_ADD, true, "CHURN ADD").await;
    for injection in &mut injections {
        let g = injection.generation(2);
        install_s4(injection, g, vec![a_to_b()], [a, b, c], None).await;
    }
    phase(SEQ_CHURN_REMOVE, false, "CHURN REMOVE").await;

    injection::release_and_end_meeting("CHURN CLEANUP", injections, &cleanup, cluster, &prom, ps)
        .await;
    drop(sessions);
}
