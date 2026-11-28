//! MH session-close observation for env-tests (ADR-0039 §7).
//!
//! Thin by design: the vendored wtransport accessor plus a comparison. The
//! primary observation is `Connection::session_close_received()` — filled only
//! by the transport's `CLOSE_WEBTRANSPORT_SESSION` parser — because only that
//! capsule reaches a browser as `WebTransportCloseInfo.closeCode`; a QUIC close
//! carrying the same number would read as transport loss there, while
//! `closed()` on a Rust client could not tell the two apart.
//!
//! A deliberate second copy of mh-service's `tests/common/wt_client.rs`
//! observer: env-tests link no service or test-utils crate (ADR-0028), and both
//! copies take the code as a proto-gen `MhCloseCode`, never a numeric literal.

use proto_gen::dark_tower::signaling::v1::MhCloseCode;
use std::time::Duration;

/// How long a session must stay open to count as ADMITTED (MH's refusals all
/// close well inside it: verification is local and the bind answer is one
/// RPC). One home for every env-test that claims "this dial was admitted".
pub const HELD_FOR: Duration = Duration::from_millis(2500);

/// Bound on a refusal's session close.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(10);

/// Assert the session on `conn` is held open (ADMITTED): no close within
/// [`HELD_FOR`]. A window, never a single poll: a refusal still in flight
/// when the caller looks would read as "held".
pub async fn assert_held(conn: &wtransport::Connection, ctx: &str) {
    let closed = tokio::time::timeout(HELD_FOR, conn.closed()).await;
    assert!(
        closed.is_err(),
        "{ctx}: MH ended a session that should have been ADMITTED ({closed:?}). Read \
         mh_jwt_validations_total{{token_type=\"media_dial\"}} by failure_reason \
         (docs/runbooks/mh-incident-response.md Scenario 24)"
    );
}

/// Assert MH closed the session with `expected`: a session-close capsule with
/// exactly that code and an EMPTY message (numeric only, no reason string).
pub async fn expect_session_close(
    conn: &wtransport::Connection,
    expected: MhCloseCode,
    within: Duration,
    ctx: &str,
) {
    let received = tokio::time::timeout(within, conn.session_close_received())
        .await
        .unwrap_or_else(|_| panic!("{ctx}: MH did not end the session within {within:?}"));
    let close = received.unwrap_or_else(|| {
        panic!(
            "{ctx}: the session ended WITHOUT a CLOSE_WEBTRANSPORT_SESSION capsule — to a browser \
             that is transport loss, never {expected:?}. Is the MH image built with the \
             vendored wtransport patch (vendor/patches/wtransport/PATCH.md)?"
        )
    });
    assert_eq!(
        close.code().into_inner(),
        u64::from(i32::from(expected).unsigned_abs()),
        "{ctx}: wrong close code (expected {expected:?})"
    );
    assert!(
        close.reason().is_empty(),
        "{ctx}: the close message must be empty, got {} bytes",
        close.reason().len()
    );
}
