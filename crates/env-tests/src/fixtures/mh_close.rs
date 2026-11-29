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
    assert_held_until(conn, std::time::Instant::now() + HELD_FOR, ctx).await;
}

/// [`assert_held`] against a deadline the caller shares between several
/// sessions that were ALL opened before the window began: each must still be
/// open at `until` (the caller sets it [`HELD_FOR`] after the last event that
/// could have ended them), so N sessions cost one window, not N.
pub async fn assert_held_until(
    conn: &wtransport::Connection,
    until: std::time::Instant,
    ctx: &str,
) {
    held_until(conn, until, ctx)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
}

/// [`assert_held_until`] for a caller that must clean up before it fails.
///
/// # Errors
/// The session ended before `until`.
pub async fn held_until(
    conn: &wtransport::Connection,
    until: std::time::Instant,
    ctx: &str,
) -> Result<(), String> {
    let remaining = until.saturating_duration_since(std::time::Instant::now());
    match tokio::time::timeout(remaining, conn.closed()).await {
        Err(_) => Ok(()),
        closed @ Ok(_) => Err(format!(
            "{ctx}: MH ended a session that should have been ADMITTED ({closed:?}). Read \
             mh_jwt_validations_total{{token_type=\"media_dial\"}} by failure_reason \
             (docs/runbooks/mh-incident-response.md Scenario 24)"
        )),
    }
}

/// Assert MH closed the session with `expected`: a session-close capsule with
/// exactly that code and an EMPTY message (numeric only, no reason string).
pub async fn expect_session_close(
    conn: &wtransport::Connection,
    expected: MhCloseCode,
    within: Duration,
    ctx: &str,
) {
    session_close(conn, expected, within, ctx)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
}

/// [`expect_session_close`] for a caller that must clean up before it fails.
///
/// # Errors
/// No close within `within`; a close without the capsule; another code; a
/// non-empty message.
pub async fn session_close(
    conn: &wtransport::Connection,
    expected: MhCloseCode,
    within: Duration,
    ctx: &str,
) -> Result<(), String> {
    let received = tokio::time::timeout(within, conn.session_close_received())
        .await
        .map_err(|_| format!("{ctx}: MH did not end the session within {within:?}"))?;
    let close = received.ok_or_else(|| {
        format!(
            "{ctx}: the session ended WITHOUT a CLOSE_WEBTRANSPORT_SESSION capsule — to a browser \
             that is transport loss, never {expected:?}. Is the MH image built with the \
             vendored wtransport patch (vendor/patches/wtransport/PATCH.md)?"
        )
    })?;
    let (got, want) = (
        close.code().into_inner(),
        u64::from(i32::from(expected).unsigned_abs()),
    );
    if got != want {
        return Err(format!(
            "{ctx}: wrong close code (expected {expected:?} = {want}, got {got})"
        ));
    }
    if !close.reason().is_empty() {
        return Err(format!(
            "{ctx}: the close message must be empty, got {} bytes",
            close.reason().len()
        ));
    }
    Ok(())
}
