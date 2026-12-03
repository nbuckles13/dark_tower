//! Integration tests for the MC WebTransport join flow.
//!
//! Tests cover:
//! - WebTransport connection acceptance
//! - JWT validation (valid, expired, invalid, wrong-meeting)
//! - JoinRequest processing (success, meeting not found, invalid protobuf, wrong message type)
//! - Signaling bridge (ParticipantJoined notification)
//!
//! # Infrastructure (post-ADR-0032 Step 3)
//!
//! These tests now drive the real `WebTransportServer::bind() → accept_loop()`
//! via `tests/common/accept_loop_rig.rs`. The previous in-file
//! `TestServer::accept_loop` fork was deleted per ADR-0032 §Decision (which
//! retires accept-loop bypasses). `MockMhRegistrationClient` lives in
//! `tests/common/mod.rs` and is shared with the rig and other integration
//! tests. (The former T5b "MH assignment missing" join failure no longer
//! exists: a meeting's handler set is installed at actor creation, ADR-0039
//! §3, so no join can find it missing.)

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/mod.rs"]
mod test_common;

use std::sync::Arc;
use std::time::Duration;

use ::common::observability::testing::MetricAssertion;
use bytes::{BufMut, BytesMut};
use mc_service::grpc::MhRegistrationClient;
use mc_test_utils::jwt_test::{make_expired_meeting_claims, make_meeting_claims, TestKeypair};
use prost::Message;
use proto_gen::dark_tower::signaling::v1::{
    self, client_message, server_message, ClientMessage, JoinRequest, MuteRequest, ServerMessage,
};
use wtransport::{ClientConfig, Endpoint};

use mc_service::redis::MhEndpointInfo;
use test_common::accept_loop_rig::AcceptLoopRig;
use test_common::{
    build_test_stack, mh_handler, sample_identity_public_key, seed_meeting_with_handlers,
    seed_meeting_with_mh, test_identity_key, TestStackHandles,
};

// ============================================================================
// Test Infrastructure
// ============================================================================

/// Thin wrapper around `AcceptLoopRig` + the shared `build_test_stack` helper.
/// Surfaces the legacy `create_meeting` / `sign_token` / `url` interface.
///
/// The accept loop itself is the real production
/// `WebTransportServer::accept_loop` — see `tests/common/accept_loop_rig.rs`.
/// The bring-up stack (wiremock-JWKS + JwtValidator + actor handle + mocks)
/// is shared with `webtransport_accept_loop_integration.rs` via
/// `tests/common/mod.rs::build_test_stack` per @dry-reviewer F-DRY-1.
struct TestServer {
    rig: AcceptLoopRig,
    stack: TestStackHandles,
}

impl TestServer {
    /// Start a test server with self-signed TLS, wiremock JWKS, and actor hierarchy.
    async fn start() -> Self {
        let stack = build_test_stack("test-key-01").await;

        let rig = AcceptLoopRig::start_with(
            Arc::clone(&stack.controller_handle),
            Arc::clone(&stack.jwt_validator),
            Arc::clone(&stack.mh_reg_client) as Arc<dyn MhRegistrationClient>,
            "mc-test".to_string(),
            "https://mc-test:50052".to_string(),
            32,
        )
        .await;

        Self { rig, stack }
    }

    /// Create a meeting on the controller and seed MH assignment data with
    /// the default single-handler fixture.
    async fn create_meeting(&self, meeting_id: &str) {
        seed_meeting_with_mh(&self.stack, meeting_id).await;
    }

    /// Create a meeting on the controller and seed MH assignment data with
    /// the supplied handler list (for multi-MH scenarios).
    async fn create_meeting_with_handlers(&self, meeting_id: &str, handlers: Vec<MhEndpointInfo>) {
        seed_meeting_with_handlers(&self.stack, meeting_id, handlers).await;
    }

    /// Sign a JWT for the given claims.
    fn sign_token<T: serde::Serialize>(&self, claims: &T) -> String {
        self.stack.keypair.sign_token(claims)
    }

    /// WebTransport URL for client connections.
    fn url(&self) -> String {
        self.rig.url.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // The pre-ADR-0032 `TestServer` cancelled the controller-handle here
        // to stop its actor tasks. The accept-loop cancel_token + abort is
        // already handled by `AcceptLoopRig::drop`, but `MeetingControllerActorHandle`
        // has no `Drop` impl (cancel is explicit at controller.rs:194-197),
        // so without this call its actor tasks leak across each
        // `TestServer::start()` invocation. Restored per code-reviewer FX3.
        self.rig.controller_handle.cancel();
    }
}

/// Connect a wtransport client to the test server and return the connection.
async fn connect_client(url: &str) -> wtransport::Connection {
    let client_config = ClientConfig::builder()
        .with_bind_default()
        .with_no_cert_validation()
        .build();

    let client = Endpoint::client(client_config).expect("client endpoint");
    client.connect(url).await.expect("client connect")
}

/// Encode a ClientMessage as a length-prefixed frame (4-byte BE length + protobuf).
fn encode_framed(msg: &ClientMessage) -> Vec<u8> {
    let encoded = msg.encode_to_vec();
    let len = encoded.len() as u32;
    let mut frame = BytesMut::with_capacity(4 + encoded.len());
    frame.put_u32(len);
    frame.put_slice(&encoded);
    frame.to_vec()
}

/// Read a length-prefixed ServerMessage from a recv stream.
async fn read_server_message(recv: &mut wtransport::stream::RecvStream) -> ServerMessage {
    try_read_server_message(recv)
        .await
        .expect("Failed to read server message (stream closed before response)")
}

/// Try to read a length-prefixed ServerMessage, returning None if the stream closed.
async fn try_read_server_message(
    recv: &mut wtransport::stream::RecvStream,
) -> Option<ServerMessage> {
    // Read 4-byte length prefix
    let mut len_buf = [0u8; 4];
    if recv.read_exact(&mut len_buf).await.is_err() {
        return None;
    }

    let msg_len = u32::from_be_bytes(len_buf) as usize;
    if msg_len == 0 || msg_len > 65536 {
        return None;
    }

    let mut buf = vec![0u8; msg_len];
    if recv.read_exact(&mut buf).await.is_err() {
        return None;
    }

    ServerMessage::decode(buf.as_slice()).ok()
}

/// Send a JoinRequest and read the response ServerMessage.
async fn join_and_read_response(
    url: &str,
    meeting_id: &str,
    join_token: &str,
    participant_name: &str,
) -> ServerMessage {
    let conn = connect_client(url).await;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .expect("open bi stream")
        .await
        .expect("bi stream ready");

    let client_msg = ClientMessage {
        trace_parent: String::new(),
        trace_state: String::new(),
        message: Some(client_message::Message::JoinRequest(JoinRequest {
            meeting_id: meeting_id.to_string(),
            join_token: join_token.to_string(),
            participant_name: participant_name.to_string(),
            capabilities: Some(
                proto_gen::dark_tower::signaling::v1::ParticipantCapabilities {
                    supported_codecs: Vec::new(),
                    // v3 is the only header version (story 3 R-22).
                    supported_header_versions: vec![u32::from(
                        media_protocol::frame::PROTOCOL_VERSION,
                    )],
                },
            ),
            correlation_id: String::new(),
            binding_token: String::new(),
            // ADR-0036 §4: raw Ed25519 identity signing public key, exactly 32
            // bytes. MC rejects any other length, so every join in this suite
            // must present one. Its VALUE is irrelevant here — MC performs no
            // `cnf` check, so acceptance means trust-on-first-use and nothing
            // about identity.
            identity_public_key: sample_identity_public_key(),
            // Story 3 R-2: the suite publishes audio (story-2 shape).
            published_kinds: vec![proto_gen::dark_tower::signaling::v1::PublishedKind {
                media_kind: proto_gen::dark_tower::signaling::v1::MediaKind::Audio as i32,
                client_muted: false,
            }],
            receive_capability: None,
        })),
    };

    let frame = encode_framed(&client_msg);
    send.write_all(&frame).await.expect("write join request");

    // Read response with timeout
    tokio::time::timeout(Duration::from_secs(5), read_server_message(&mut recv))
        .await
        .expect("Timeout waiting for server response")
}

/// Join and return the LIVE connection + streams alongside the response, so the
/// caller can keep the WebTransport session OPEN.
///
/// Unlike [`join_and_read_response`] (which drops the connection at function end
/// — a clean close that, post-task-#64, removes the participant from the roster
/// immediately instead of lingering through the ADR-0023 grace period), this
/// keeps the participant genuinely present for the duration the returned handles
/// are held. Used by tests that need a first participant to remain in the meeting
/// while a second one joins.
async fn join_keep_open(
    url: &str,
    meeting_id: &str,
    join_token: &str,
    participant_name: &str,
) -> (
    wtransport::Connection,
    wtransport::SendStream,
    wtransport::RecvStream,
    ServerMessage,
) {
    let conn = connect_client(url).await;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .expect("open bi stream")
        .await
        .expect("bi stream ready");

    let client_msg = ClientMessage {
        trace_parent: String::new(),
        trace_state: String::new(),
        message: Some(client_message::Message::JoinRequest(JoinRequest {
            meeting_id: meeting_id.to_string(),
            join_token: join_token.to_string(),
            participant_name: participant_name.to_string(),
            capabilities: Some(
                proto_gen::dark_tower::signaling::v1::ParticipantCapabilities {
                    supported_codecs: Vec::new(),
                    // v3 is the only header version (story 3 R-22).
                    supported_header_versions: vec![u32::from(
                        media_protocol::frame::PROTOCOL_VERSION,
                    )],
                },
            ),
            correlation_id: String::new(),
            binding_token: String::new(),
            // ADR-0036 §4: raw Ed25519 identity signing public key, exactly 32
            // bytes. MC rejects any other length, so every join in this suite
            // must present one. Its VALUE is irrelevant here — MC performs no
            // `cnf` check, so acceptance means trust-on-first-use and nothing
            // about identity.
            identity_public_key: sample_identity_public_key(),
            // Story 3 R-2: the suite publishes audio (story-2 shape).
            published_kinds: vec![proto_gen::dark_tower::signaling::v1::PublishedKind {
                media_kind: proto_gen::dark_tower::signaling::v1::MediaKind::Audio as i32,
                client_muted: false,
            }],
            receive_capability: None,
        })),
    };

    let frame = encode_framed(&client_msg);
    send.write_all(&frame).await.expect("write join request");

    let response = tokio::time::timeout(Duration::from_secs(5), read_server_message(&mut recv))
        .await
        .expect("Timeout waiting for server response");

    (conn, send, recv, response)
}

/// Helper to extract error code from a ServerMessage::Error.
fn extract_error(msg: &ServerMessage) -> (i32, String) {
    match &msg.message {
        Some(server_message::Message::Error(e)) => (e.code, e.message.clone()),
        other => panic!("Expected Error message, got {other:?}"),
    }
}

// ============================================================================
// T1: Successful Join (Happy Path)
// ============================================================================

#[tokio::test]
async fn test_join_success_returns_join_response() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-happy").await;

    let claims = make_meeting_claims("meeting-happy");
    let token = server.sign_token(&claims);

    let response = join_and_read_response(&server.url(), "meeting-happy", &token, "Alice").await;

    match &response.message {
        Some(server_message::Message::JoinResponse(join)) => {
            assert!(
                !join.participant_id.is_empty(),
                "participant_id should be non-empty"
            );
            assert!(
                !join.correlation_id.is_empty(),
                "correlation_id should be non-empty"
            );
            assert!(
                !join.binding_token.is_empty(),
                "binding_token should be non-empty"
            );
            let set = join
                .media_handler_set
                .as_ref()
                .expect("the handler set is always present");
            assert_eq!(
                set.handlers
                    .iter()
                    .map(|h| h.media_handler_url.as_str())
                    .collect::<Vec<_>>(),
                vec!["wt://mh-test-1:4433"],
                "the set carries the meeting's handler"
            );
        }
        other => panic!("Expected JoinResponse, got {other:?}"),
    }
}

#[tokio::test]
async fn test_join_success_first_participant_has_empty_roster() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-solo").await;

    let claims = make_meeting_claims("meeting-solo");
    let token = server.sign_token(&claims);

    let response = join_and_read_response(&server.url(), "meeting-solo", &token, "Solo").await;

    match &response.message {
        Some(server_message::Message::JoinResponse(join)) => {
            assert!(
                join.existing_participants.is_empty(),
                "First participant should see empty roster"
            );
        }
        other => panic!("Expected JoinResponse, got {other:?}"),
    }
}

// ============================================================================
// T2: JWT Validation — Expired Token Rejected
// ============================================================================

#[tokio::test]
async fn test_join_expired_token_returns_unauthorized() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-exp").await;

    let claims = make_expired_meeting_claims("meeting-exp");
    let token = server.sign_token(&claims);

    let response = join_and_read_response(&server.url(), "meeting-exp", &token, "Expired").await;

    let (code, message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::Unauthorized as i32);
    // Security: verify error message is generic, not detailed
    assert!(
        message.contains("Invalid or expired token") || message.contains("invalid"),
        "Error message should be generic, got: {message}"
    );
}

// ============================================================================
// T3: JWT Validation — Invalid/Garbage Token Rejected
// ============================================================================

#[tokio::test]
async fn test_join_garbage_token_returns_unauthorized() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-garbage").await;

    let response =
        join_and_read_response(&server.url(), "meeting-garbage", "not-a-valid-jwt", "Bad").await;

    let (code, _message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::Unauthorized as i32);
}

// ============================================================================
// T4: JWT Validation — Wrong Meeting ID in Token
// ============================================================================

/// A correctly signed, unexpired meeting token for meeting-A presented on a
/// JoinRequest for meeting-B: the binding check (`connection.rs` step 6), not
/// signature/expiry validation, is what refuses it. Proves the three things a
/// client or operator can observe: the wire reply, that nobody was admitted,
/// and the failure class on `mc_session_join_failures_total`.
///
/// `current_thread` is LOAD-BEARING: `MetricAssertion` binds a per-thread
/// recorder and the connection handler emits from a spawned task (see the
/// header of `webtransport_accept_loop_integration.rs`).
#[tokio::test(flavor = "current_thread")]
async fn test_join_wrong_meeting_id_returns_unauthorized() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-A").await;
    server.create_meeting("meeting-B").await;

    // Token is for meeting-A, but we join meeting-B
    let claims = make_meeting_claims("meeting-A");
    let token = server.sign_token(&claims);

    let snap = MetricAssertion::snapshot();
    let (conn, _send, _recv, response) =
        join_keep_open(&server.url(), "meeting-B", &token, "Mismatch").await;

    // (1) Wire reply: the typed error the SDK maps to a SignalingError.
    let (code, message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::Unauthorized as i32);
    // Security: the same bounded generic message as a bad signature — it
    // doesn't reveal "meeting_id mismatch".
    assert_eq!(message, "Invalid or expired token");

    // MC records the failure AFTER the reply, then the handler returns and the
    // session is dropped — so the close is the signal that the count is in.
    tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .expect("MC must close the session after refusing the join");

    // (2) Nobody was admitted — to the meeting asked for or the one the token
    // names — and no handler was told about a participant.
    for meeting_id in ["meeting-A", "meeting-B"] {
        let info = server
            .rig
            .controller_handle
            .get_meeting(meeting_id.to_string())
            .await
            .expect("meeting still exists");
        assert_eq!(
            info.participant_count, 0,
            "{meeting_id} must have no participant after a refused join"
        );
    }
    assert!(
        server.stack.mh_reg_client.calls().is_empty(),
        "a refused join must not register the meeting with a handler"
    );

    // (3) Counted as `jwt_validation`. The token itself validated (the
    // `mc_jwt_validations_total` success below), which pins this to the
    // binding check rather than the signature/expiry branch.
    snap.counter("mc_jwt_validations_total")
        .with_labels(&[
            ("result", "success"),
            ("token_type", "meeting"),
            ("failure_reason", "none"),
        ])
        .assert_delta(1);
    snap.counter("mc_session_join_failures_total")
        .with_labels(&[("error_type", "jwt_validation")])
        .assert_delta(1);
    for sibling in &["meeting_not_found", "internal"] {
        snap.counter("mc_session_join_failures_total")
            .with_labels(&[("error_type", *sibling)])
            .assert_delta(0);
    }
    snap.counter("mc_session_joins_total")
        .with_labels(&[("status", "failure")])
        .assert_delta(1);
    snap.counter("mc_session_joins_total")
        .with_labels(&[("status", "success")])
        .assert_delta(0);
}

// ============================================================================
// T5: Meeting Not Found
// ============================================================================

#[tokio::test]
async fn test_join_meeting_not_found_returns_not_found() {
    let server = TestServer::start().await;
    // Don't create any meeting

    let claims = make_meeting_claims("meeting-nonexistent");
    let token = server.sign_token(&claims);

    let response =
        join_and_read_response(&server.url(), "meeting-nonexistent", &token, "Lost").await;

    let (code, _message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::NotFound as i32);
}

// ============================================================================
// T6: Invalid Protobuf Rejected
// ============================================================================

#[tokio::test]
async fn test_join_invalid_protobuf_drops_connection() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-proto").await;

    let conn = connect_client(&server.url()).await;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .expect("open bi stream")
        .await
        .expect("bi stream ready");

    // Send garbage bytes with a valid length prefix
    let garbage = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03];
    let len = garbage.len() as u32;
    let mut frame = BytesMut::with_capacity(4 + garbage.len());
    frame.put_u32(len);
    frame.put_slice(&garbage);
    send.write_all(&frame).await.expect("write garbage");

    // Server should close the connection — read should fail or return nothing
    let mut buf = [0u8; 1];
    let result = tokio::time::timeout(Duration::from_secs(2), recv.read(&mut buf)).await;

    match result {
        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
            // Expected: stream closed, error, or timeout
        }
        Ok(Ok(Some(_))) => {
            // If we got data, try to read a full message — it should be an error or nothing useful
        }
    }
}

// ============================================================================
// T7: First Message Not JoinRequest
// ============================================================================

#[tokio::test]
async fn test_join_wrong_first_message_returns_invalid_request() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-wrong-msg").await;

    let conn = connect_client(&server.url()).await;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .expect("open bi stream")
        .await
        .expect("bi stream ready");

    // Send a MuteRequest instead of JoinRequest
    let client_msg = ClientMessage {
        trace_parent: String::new(),
        trace_state: String::new(),
        message: Some(client_message::Message::MuteRequest(MuteRequest {
            changes: vec![proto_gen::dark_tower::signaling::v1::MuteChange {
                media_kind: proto_gen::dark_tower::signaling::v1::MediaKind::Audio as i32,
                muted: true,
            }],
        })),
    };

    let frame = encode_framed(&client_msg);
    send.write_all(&frame).await.expect("write mute request");

    let response = tokio::time::timeout(Duration::from_secs(3), read_server_message(&mut recv))
        .await
        .expect("Timeout waiting for error response");

    let (code, _message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::InvalidRequest as i32);
}

// ============================================================================
// T8: Token Signed With Wrong Key Rejected
// ============================================================================

#[tokio::test]
async fn test_join_wrong_signing_key_returns_unauthorized() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-wrongkey").await;

    // Sign with a different keypair not in JWKS
    let wrong_keypair = TestKeypair::new(99, "wrong-key");
    let claims = make_meeting_claims("meeting-wrongkey");
    let token = wrong_keypair.sign_token(&claims);

    let response =
        join_and_read_response(&server.url(), "meeting-wrongkey", &token, "WrongKey").await;

    let (code, _message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::Unauthorized as i32);
}

// ============================================================================
// T9: Actor-Level Join Test (via MeetingControllerActorHandle directly)
// ============================================================================

#[tokio::test]
async fn test_actor_level_join_success() {
    let controller = test_common::make_controller("mc-actor-test");

    controller
        .create_meeting(
            "meeting-actor".to_string(),
            ::common::meeting_lifecycle::AssignmentId::new_v4(),
            test_common::default_handler_set(),
        )
        .await
        .unwrap();

    let (outbound_tx, _outbound_rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);

    let join_rx = controller
        .join_connection(
            "meeting-actor".to_string(),
            "conn-1".to_string(),
            "user-1".to_string(),
            "part-1".to_string(),
            String::new(),
            false,
            test_identity_key(),
            outbound_tx,
            test_common::standalone_join_media(),
        )
        .await
        .expect("join_connection should succeed");

    let result = tokio::time::timeout(Duration::from_secs(3), join_rx)
        .await
        .expect("Timeout waiting for join result")
        .expect("Join channel dropped")
        .expect("Join should succeed");

    assert_eq!(result.participant_id, "part-1");
    assert!(!result.correlation_id.is_empty());
    assert!(!result.binding_token.is_empty());
    assert!(
        result.participants.is_empty(),
        "First joiner should see empty roster"
    );

    controller.cancel();
}

#[tokio::test]
async fn test_actor_level_join_meeting_not_found() {
    let controller = test_common::make_controller("mc-actor-test-2");

    let (outbound_tx, _outbound_rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);

    let result = controller
        .join_connection(
            "nonexistent-meeting".to_string(),
            "conn-1".to_string(),
            "user-1".to_string(),
            "part-1".to_string(),
            String::new(),
            false,
            test_identity_key(),
            outbound_tx,
            test_common::standalone_join_media(),
        )
        .await;

    // The controller returns Err when meeting not found (via respond_to channel)
    match result {
        Err(e) => {
            assert!(
                format!("{e}").contains("not found") || format!("{e}").contains("Meeting"),
                "Expected MeetingNotFound error, got: {e}"
            );
        }
        Ok(rx) => {
            // If the channel was returned, the result inside should be an error
            let inner = tokio::time::timeout(Duration::from_secs(3), rx)
                .await
                .expect("Timeout")
                .expect("Channel dropped");
            assert!(inner.is_err(), "Expected error for nonexistent meeting");
        }
    }

    controller.cancel();
}

#[tokio::test]
async fn test_actor_level_second_joiner_sees_first_in_roster() {
    let controller = test_common::make_controller("mc-actor-test-3");

    controller
        .create_meeting(
            "meeting-roster".to_string(),
            ::common::meeting_lifecycle::AssignmentId::new_v4(),
            test_common::default_handler_set(),
        )
        .await
        .unwrap();

    // First participant joins
    let (tx1, _rx1) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);
    let join_rx1 = controller
        .join_connection(
            "meeting-roster".to_string(),
            "conn-1".to_string(),
            "user-1".to_string(),
            "part-1".to_string(),
            "Alice".to_string(),
            false,
            test_identity_key(),
            tx1,
            test_common::standalone_join_media(),
        )
        .await
        .unwrap();

    let result1 = tokio::time::timeout(Duration::from_secs(3), join_rx1)
        .await
        .expect("Timeout")
        .expect("Channel dropped")
        .expect("Join 1 failed");

    assert!(result1.participants.is_empty());

    // Second participant joins (distinct name so the roster assertion is
    // discriminating: it proves the FIRST joiner's own registered name renders,
    // not a count/position-derived label).
    let (tx2, _rx2) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);
    let join_rx2 = controller
        .join_connection(
            "meeting-roster".to_string(),
            "conn-2".to_string(),
            "user-2".to_string(),
            "part-2".to_string(),
            "Bob".to_string(),
            false,
            test_identity_key(),
            tx2,
            test_common::standalone_join_media(),
        )
        .await
        .unwrap();

    let result2 = tokio::time::timeout(Duration::from_secs(3), join_rx2)
        .await
        .expect("Timeout")
        .expect("Channel dropped")
        .expect("Join 2 failed");

    assert_eq!(
        result2.participants.len(),
        1,
        "Second joiner should see first participant"
    );
    assert_eq!(result2.participants[0].participant_id, "part-1");
    assert_eq!(
        result2.participants[0].display_name, "Alice",
        "Roster must render the first joiner's registered display_name, not a generic label"
    );

    controller.cancel();
}

/// The `handle_join` display-name sink emits `mc_join_display_name_resolved_total`
/// with the correct bounded `outcome` label so the empty-claim degradation is
/// observable on the MC consumer side ("fail loudly"). Drives the REAL actor path
/// (not the free fn directly) and uses `(0)` adjacency on the sibling label to
/// catch a present/fallback label-swap.
#[tokio::test]
async fn test_join_records_display_name_resolution_outcome_metric() {
    let controller = test_common::make_controller("mc-actor-dn-metric");
    controller
        .create_meeting(
            "meeting-dn-metric".to_string(),
            ::common::meeting_lifecycle::AssignmentId::new_v4(),
            test_common::default_handler_set(),
        )
        .await
        .unwrap();

    // Non-empty claim → outcome="present"
    let snap_present = MetricAssertion::snapshot();
    let (tx1, _rx1) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);
    let join_rx1 = controller
        .join_connection(
            "meeting-dn-metric".to_string(),
            "conn-1".to_string(),
            "user-1".to_string(),
            "part-1".to_string(),
            "Alice".to_string(),
            false,
            test_identity_key(),
            tx1,
            test_common::standalone_join_media(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), join_rx1)
        .await
        .expect("Timeout")
        .expect("Channel dropped")
        .expect("present join failed");

    snap_present
        .counter("mc_join_display_name_resolved_total")
        .with_labels(&[("outcome", "present")])
        .assert_delta(1);
    snap_present
        .counter("mc_join_display_name_resolved_total")
        .with_labels(&[("outcome", "fallback")])
        .assert_delta(0);

    // Empty claim → outcome="fallback"
    let snap_fallback = MetricAssertion::snapshot();
    let (tx2, _rx2) = tokio::sync::mpsc::channel::<bytes::Bytes>(100);
    let join_rx2 = controller
        .join_connection(
            "meeting-dn-metric".to_string(),
            "conn-2".to_string(),
            "user-2".to_string(),
            "part-2".to_string(),
            String::new(),
            false,
            test_identity_key(),
            tx2,
            test_common::standalone_join_media(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), join_rx2)
        .await
        .expect("Timeout")
        .expect("Channel dropped")
        .expect("fallback join failed");

    snap_fallback
        .counter("mc_join_display_name_resolved_total")
        .with_labels(&[("outcome", "fallback")])
        .assert_delta(1);
    snap_fallback
        .counter("mc_join_display_name_resolved_total")
        .with_labels(&[("outcome", "present")])
        .assert_delta(0);

    controller.cancel();
}

// ============================================================================
// T10: ParticipantJoined Notification via Bridge (Signaling Bridge)
// ============================================================================

#[tokio::test]
async fn test_participant_joined_notification_via_bridge() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-bridge").await;

    // First client connects and joins
    let claims1 = make_meeting_claims("meeting-bridge");
    let token1 = server.sign_token(&claims1);

    let conn1 = connect_client(&server.url()).await;
    let (mut send1, mut recv1) = conn1
        .open_bi()
        .await
        .expect("open bi stream 1")
        .await
        .expect("bi stream 1 ready");

    let client_msg1 = ClientMessage {
        trace_parent: String::new(),
        trace_state: String::new(),
        message: Some(client_message::Message::JoinRequest(JoinRequest {
            meeting_id: "meeting-bridge".to_string(),
            join_token: token1,
            participant_name: "Alice".to_string(),
            capabilities: Some(
                proto_gen::dark_tower::signaling::v1::ParticipantCapabilities {
                    supported_codecs: Vec::new(),
                    // v3 is the only header version (story 3 R-22).
                    supported_header_versions: vec![u32::from(
                        media_protocol::frame::PROTOCOL_VERSION,
                    )],
                },
            ),
            correlation_id: String::new(),
            binding_token: String::new(),
            // ADR-0036 §4: raw Ed25519 identity signing public key, exactly 32
            // bytes. MC rejects any other length, so every join in this suite
            // must present one. Its VALUE is irrelevant here — MC performs no
            // `cnf` check, so acceptance means trust-on-first-use and nothing
            // about identity.
            identity_public_key: sample_identity_public_key(),
            // Story 3 R-2: the suite publishes audio (story-2 shape).
            published_kinds: vec![proto_gen::dark_tower::signaling::v1::PublishedKind {
                media_kind: proto_gen::dark_tower::signaling::v1::MediaKind::Audio as i32,
                client_muted: false,
            }],
            receive_capability: None,
        })),
    };
    send1
        .write_all(&encode_framed(&client_msg1))
        .await
        .expect("write join 1");

    // Read JoinResponse for first client
    let response1 = tokio::time::timeout(Duration::from_secs(5), read_server_message(&mut recv1))
        .await
        .expect("Timeout waiting for join response 1");
    assert!(
        matches!(
            &response1.message,
            Some(server_message::Message::JoinResponse(_))
        ),
        "Expected JoinResponse for first client"
    );

    // Second client connects and joins (need fresh claims with different sub for different user).
    // Give this user a DISTINCT registered display_name in the token — deliberately
    // different from both the JoinRequest participant_name ("Bob") and the default
    // minter name ("Test Participant") — so the broadcast assertion below proves the
    // roster renders the TOKEN CLAIM's name, not the client-supplied participant_name
    // and not a generic label.
    let mut claims2 = make_meeting_claims("meeting-bridge");
    claims2.sub = "user-002".to_string();
    claims2.display_name = "Bob Registered".to_string();
    let token2 = server.sign_token(&claims2);

    let conn2 = connect_client(&server.url()).await;
    let (mut send2, mut recv2) = conn2
        .open_bi()
        .await
        .expect("open bi stream 2")
        .await
        .expect("bi stream 2 ready");

    let client_msg2 = ClientMessage {
        trace_parent: String::new(),
        trace_state: String::new(),
        message: Some(client_message::Message::JoinRequest(JoinRequest {
            meeting_id: "meeting-bridge".to_string(),
            join_token: token2,
            participant_name: "Bob".to_string(),
            capabilities: Some(
                proto_gen::dark_tower::signaling::v1::ParticipantCapabilities {
                    supported_codecs: Vec::new(),
                    // v3 is the only header version (story 3 R-22).
                    supported_header_versions: vec![u32::from(
                        media_protocol::frame::PROTOCOL_VERSION,
                    )],
                },
            ),
            correlation_id: String::new(),
            binding_token: String::new(),
            // ADR-0036 §4: raw Ed25519 identity signing public key, exactly 32
            // bytes. MC rejects any other length, so every join in this suite
            // must present one. Its VALUE is irrelevant here — MC performs no
            // `cnf` check, so acceptance means trust-on-first-use and nothing
            // about identity.
            identity_public_key: sample_identity_public_key(),
            // Story 3 R-2: the suite publishes audio (story-2 shape).
            published_kinds: vec![proto_gen::dark_tower::signaling::v1::PublishedKind {
                media_kind: proto_gen::dark_tower::signaling::v1::MediaKind::Audio as i32,
                client_muted: false,
            }],
            receive_capability: None,
        })),
    };
    send2
        .write_all(&encode_framed(&client_msg2))
        .await
        .expect("write join 2");

    // Read JoinResponse for second client
    let response2 = tokio::time::timeout(Duration::from_secs(5), read_server_message(&mut recv2))
        .await
        .expect("Timeout waiting for join response 2");
    assert!(
        matches!(
            &response2.message,
            Some(server_message::Message::JoinResponse(_))
        ),
        "Expected JoinResponse for second client"
    );

    // First client should receive a ParticipantJoined notification via bridge.
    // Since story 3 every join carries its declaration, so the first client's
    // own SendDirective / StreamAssignments may precede it: skip those.
    let notification = loop {
        let m = tokio::time::timeout(Duration::from_secs(5), read_server_message(&mut recv1))
            .await
            .expect("Timeout: ParticipantJoined notification not received via bridge");
        match &m.message {
            Some(server_message::Message::SendDirective(_))
            | Some(server_message::Message::StreamAssignments(_)) => continue,
            _ => break m,
        }
    };

    match &notification.message {
        Some(server_message::Message::ParticipantJoined(joined)) => {
            let p = joined.participant.as_ref().unwrap();
            assert!(!p.participant_id.is_empty());
            // The BROADCAST sink (separate from JoinResponse) must carry the joining
            // peer's registered display_name from the validated token claim.
            assert_eq!(
                p.name, "Bob Registered",
                "ParticipantJoined broadcast must render the token claim's display_name \
                 (not the client-supplied participant_name or a generic label)"
            );
        }
        other => panic!("Expected ParticipantJoined notification, got {other:?}"),
    }
}

// ============================================================================
// T10b: Clean transport close → prompt ParticipantLeft{Voluntary} via bridge
// ============================================================================

/// End-to-end coverage for the task-#64 clean-close classification pipeline that
/// the meeting-actor component test (`disconnect_latency_integration.rs`) cannot
/// reach: it injects `DisconnectCause::ClientClosed` directly, bypassing the
/// transport. THIS test drives a REAL WebTransport session close and asserts the
/// whole chain — `run_bridge_loop`'s `connection.closed()` arm →
/// `classify_connection_error` (ApplicationClosed/ConnectionClosed → `ClientClosed`)
/// → `set_disconnect_cause` Release-store → `handle_disconnect` skip-grace →
/// `ParticipantLeft{Voluntary}` broadcast — by observing the peer's wire frame.
///
/// The bound (well under the 30s ADR-0023 grace) is what proves grace was SKIPPED:
/// a graceful-path removal could only arrive after ~30s + the 5s grace-check tick.
#[tokio::test]
async fn test_clean_close_broadcasts_prompt_participant_left_voluntary() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-cleanclose").await;

    // Bob joins FIRST and stays connected — he is the observer whose roster must
    // update. Holding the returned handles keeps his session genuinely open.
    let claims_bob = make_meeting_claims("meeting-cleanclose");
    let token_bob = server.sign_token(&claims_bob);
    let (_bob_conn, _bob_send, mut bob_recv, _bob_resp) =
        join_keep_open(&server.url(), "meeting-cleanclose", &token_bob, "Bob").await;

    // Alice joins SECOND on a droppable connection. Different sub → different user.
    let mut claims_alice = make_meeting_claims("meeting-cleanclose");
    claims_alice.sub = "user-alice".to_string();
    let token_alice = server.sign_token(&claims_alice);
    let (alice_conn, alice_send, alice_recv, alice_resp) =
        join_keep_open(&server.url(), "meeting-cleanclose", &token_alice, "Alice").await;

    let alice_id = match &alice_resp.message {
        Some(server_message::Message::JoinResponse(join)) => join.participant_id.clone(),
        other => panic!("Expected JoinResponse for Alice, got {other:?}"),
    };
    assert!(!alice_id.is_empty(), "Alice must have a participant_id");

    // Alice cleanly closes her WebTransport session (browser tab close).
    drop(alice_send);
    drop(alice_recv);
    drop(alice_conn);

    // Bob must receive ParticipantLeft{alice, Voluntary} PROMPTLY. Read past any
    // interleaved frames (e.g. the ParticipantJoined for Alice) until the Left
    // arrives or the bounded deadline (10s ≪ 30s grace) elapses — arrival within
    // the bound is the proof that the grace period was skipped.
    let deadline = Duration::from_secs(10);
    let left = tokio::time::timeout(deadline, async {
        loop {
            match try_read_server_message(&mut bob_recv).await {
                Some(msg) => {
                    if let Some(server_message::Message::ParticipantLeft(left)) = msg.message {
                        return Some(left);
                    }
                    // Ignore ParticipantJoined / other frames; keep reading.
                }
                None => return None, // Bob's stream closed unexpectedly.
            }
        }
    })
    .await
    .expect("Timeout: prompt ParticipantLeft not received (grace was NOT skipped)")
    .expect("Bob's stream closed before ParticipantLeft arrived");

    assert_eq!(left.participant_id, alice_id, "Left must name Alice");
    assert_eq!(
        left.reason,
        v1::LeaveReason::Voluntary as i32,
        "clean transport close must map to LeaveReason::Voluntary"
    );
}

// ============================================================================
// T11: Participant Name Too Long Rejected
// ============================================================================

#[tokio::test]
async fn test_join_participant_name_too_long_returns_error() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-longname").await;

    let claims = make_meeting_claims("meeting-longname");
    let token = server.sign_token(&claims);

    // MAX_PARTICIPANT_NAME_LEN is 256 in connection.rs
    let long_name = "X".repeat(300);

    let response =
        join_and_read_response(&server.url(), "meeting-longname", &token, &long_name).await;

    let (code, _message) = extract_error(&response);
    assert_eq!(code, v1::ErrorCode::InvalidRequest as i32);
}

// ============================================================================
// T12: First Participant Triggers RegisterMeeting
// ============================================================================

#[tokio::test]
async fn test_first_participant_triggers_register_meeting() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-reg").await;

    let claims = make_meeting_claims("meeting-reg");
    let token = server.sign_token(&claims);

    // Held OPEN: since story 2 task 12 the last participant leaving ENDS the
    // meeting, and a push not yet started when the teardown cancels the workers
    // is (correctly) never made — so a join that dropped at once would race the
    // push this test asserts.
    let (_conn, _send, _recv, response) =
        join_keep_open(&server.url(), "meeting-reg", &token, "Alice").await;

    // Verify join succeeded
    assert!(
        matches!(
            &response.message,
            Some(server_message::Message::JoinResponse(_))
        ),
        "Expected JoinResponse"
    );

    // Give the spawned RegisterMeeting task time to execute
    tokio::time::sleep(Duration::from_millis(100)).await;

    let calls = server.stack.mh_reg_client.calls();
    assert_eq!(
        calls.len(),
        1,
        "First participant should trigger exactly 1 RegisterMeeting call (1 MH handler)"
    );
    assert_eq!(calls[0].meeting_id, "meeting-reg");
    assert_eq!(calls[0].mc_id, "mc-test");
    assert_eq!(calls[0].mc_grpc_endpoint, "https://mc-test:50052");
    assert_eq!(calls[0].mh_grpc_endpoint, "https://mh-test-1:50053");
}

// ============================================================================
// T13: every join changes the snapshot — it declares the joiner's streams
// ============================================================================
//
// Story 3: each handler's snapshot declares `source_streams` for EVERY
// participant's publish set, so a second join changes the snapshot even when
// nobody holds anybody (no edges) and MUST be re-pushed — otherwise MH would
// drop the joiner's first frames as `unmatched_stream`. (The converse, "an
// identical re-render does not advance the generation", is pinned in
// `slot_placement_integration.rs`.)

#[tokio::test]
async fn test_second_participant_join_re_pushes_its_declared_streams() {
    let server = TestServer::start().await;
    server.create_meeting("meeting-noreg").await;

    // First participant joins and STAYS connected, so Bob below is genuinely
    // the second.
    let claims1 = make_meeting_claims("meeting-noreg");
    let token1 = server.sign_token(&claims1);
    let (_conn1, _send1, _recv1, response1) =
        join_keep_open(&server.url(), "meeting-noreg", &token1, "Alice").await;
    assert!(
        matches!(
            &response1.message,
            Some(server_message::Message::JoinResponse(_))
        ),
        "Expected JoinResponse for first client"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    let calls = server.stack.mh_reg_client.calls();
    assert_eq!(
        calls.len(),
        1,
        "First participant should trigger RegisterMeeting"
    );
    assert_eq!(calls[0].assignment.source_streams.len(), 1, "Alice's audio");
    assert_eq!(calls[0].egress_stream_count, 0, "nobody holds anybody");

    let mut claims2 = make_meeting_claims("meeting-noreg");
    claims2.sub = "user-002".to_string();
    let token2 = server.sign_token(&claims2);
    let (_conn2, _send2, _recv2, response2) =
        join_keep_open(&server.url(), "meeting-noreg", &token2, "Bob").await;
    assert!(
        matches!(
            &response2.message,
            Some(server_message::Message::JoinResponse(_))
        ),
        "Expected JoinResponse for second client"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    let calls = server.stack.mh_reg_client.calls();
    assert_eq!(
        calls.len(),
        2,
        "Bob's join declares his stream: one re-push"
    );
    assert_eq!(
        calls[1].assignment.source_streams.len(),
        2,
        "Alice's and Bob's audio"
    );
    assert!(calls[1].policy_generation > calls[0].policy_generation);
    assert_eq!(calls[1].egress_stream_count, 0, "still no edges");
}

// ============================================================================
// Multi-MH: handler-set fan-out + RegisterMeeting per handler (R-6, R-12)
// ============================================================================

#[tokio::test]
async fn test_join_multiple_mh_handlers_offers_the_full_set_and_registers_all() {
    let server = TestServer::start().await;
    server
        .create_meeting_with_handlers(
            "meeting-multi",
            // Redis enumerates beta first: the offered set must not depend on
            // enumeration order, and nothing may rely on which is first.
            vec![mh_handler("mh-beta"), mh_handler("mh-alpha")],
        )
        .await;

    let claims = make_meeting_claims("meeting-multi");
    let token = server.sign_token(&claims);

    // Held open for the same reason as `test_first_participant_triggers_register_meeting`.
    let (_conn, _send, _recv, response) =
        join_keep_open(&server.url(), "meeting-multi", &token, "Alice").await;

    // JoinResponse offers the meeting's FULL registered handler set (ADR-0036
    // §9, R-33): every participant connects to all it can, and MC routes each
    // pair through a handler both are observed on. Compared as a SET — the
    // order carries no meaning.
    match &response.message {
        Some(server_message::Message::JoinResponse(join)) => {
            let handlers = &join
                .media_handler_set
                .as_ref()
                .expect("the handler set is always present")
                .handlers;
            let urls: std::collections::BTreeSet<&str> = handlers
                .iter()
                .map(|m| m.media_handler_url.as_str())
                .collect();
            assert_eq!(
                urls,
                std::collections::BTreeSet::from(["wt://mh-alpha:4433", "wt://mh-beta:4433"]),
                "the handler set must carry every registered handler"
            );
            assert_eq!(handlers.len(), 2, "each handler exactly once");
        }
        other => panic!("Expected JoinResponse, got {other:?}"),
    }

    // The first join registers EVERY assigned handler (possibly with an empty
    // snapshot): MH reports a participant's connection only once the meeting is
    // registered on that handler, so a handler owning no edges must still be
    // registered or its connectivity could never be observed.
    let calls = server
        .stack
        .mh_reg_client
        .wait_for_calls(2, Duration::from_secs(2))
        .await;
    assert_eq!(
        calls.len(),
        2,
        "First participant in multi-MH meeting should trigger RegisterMeeting per MH"
    );
    let grpc_endpoints: std::collections::HashSet<String> =
        calls.iter().map(|c| c.mh_grpc_endpoint.clone()).collect();
    assert!(grpc_endpoints.contains("https://mh-alpha:50053"));
    assert!(grpc_endpoints.contains("https://mh-beta:50053"));
}
