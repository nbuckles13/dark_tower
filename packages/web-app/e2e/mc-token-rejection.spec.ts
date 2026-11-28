// File: packages/web-app/e2e/mc-token-rejection.spec.ts
//
// Task #19 (R-45): MC rejects a join whose meeting_id cannot match the (real,
// valid) meeting token's claim — the token-binding check at MC's auth gate
// (`crates/mc-service/src/webtransport/connection.rs` step 6) — and the demo
// surfaces the typed SignalingError.
//
// Drive mechanism: the SDK is handed a REAL meeting token and a REAL
// mcAssignment, but the GC join response's `meetingId` is route-rewritten to a
// random UUID (see fixtures.ts rewriteJoinResponseMeetingId). MC validates the
// token fine (step 5), then step 6's binding check finds claims.meeting_id !=
// the presented meeting_id and replies ErrorCode::Unauthorized with the
// fail-closed generic message, closing the session.
//
// WHAT THIS SPEC DOES AND DOES NOT PROVE. Per-entity evidence only: the
// corrupted join on THIS page fails with the typed `SIGNALING:` error and no
// 'joined' event, and the SAME page then joins the SAME real meeting (so the
// same MC) the moment the rewrite is cleared — MC was reachable and serving
// this meeting right around the failed attempt. That is NOT a proof that the
// failure was MC's auth-gate refusal rather than a transient transport failure
// (both render `SIGNALING:`): no server-side signal is attributable to this
// attempt. MC's rejection counter (`mc_session_join_failures_total`) is
// fleet-wide, so it is not read, and MC's rejection log line carries only a
// connection id. The gate itself — a token whose meeting_id claim does not
// match is answered `Unauthorized`, generically — is proven in-process:
// `crates/mc-service/tests/join_tests.rs::test_join_wrong_meeting_id_returns_unauthorized`.
// (That refusal is recorded as `McError::JwtValidation`; the `jwt_validation`
// count for that error is asserted in-process only for a wrong-key token,
// `webtransport_accept_loop_integration.rs::accept_loop_records_session_join_failure_jwt_validation`
// — no lower-tier test reads the counter for a meeting-id mismatch.)
//
// Fail-closed contract preserved: MC's client-visible message is the bounded
// generic "Invalid or expired token" for BOTH step 5 and step 6 — this spec
// asserts ONLY the typed `SIGNALING:` prefix, never rejection detail, so it
// cannot create pressure to leak WHY a join was refused.
//
// Token hygiene (@semantic-guard item 8): the real meeting token flows only
// inside the route-fulfilled response body, by value — never logged, never
// interpolated into titles or assertion messages.
//
// Registration budget: ZERO — reuses the suite's shared valid user V via
// `authAsSharedUser` (+1 GC meeting create via bootstrapMeeting).
// See e2e/README.md §Budgets.

import { expect, test } from 'playwright/test';
import { SdkErrorCode } from '@darktower/sdk-core';
import {
  authAsSharedUser,
  bootstrapMeeting,
  clearJoinResponseRewrite,
  expectLastErrorCode,
  expectNoJoinedEvent,
  joinAsUser,
  recoverByJoining,
  rewriteJoinResponseMeetingId,
} from './fixtures.js';

test.describe('MC token rejection (R-45)', () => {
  test('a join whose meeting_id does not match the token claim fails with a typed SignalingError, and the uncorrupted join then succeeds', async ({
    page,
  }) => {
    // Real user + real meeting (Node-side GC create — not the demo UI): every
    // credential in play is genuine EXCEPT the meeting_id binding we corrupt.
    await page.goto('/');
    const token = await authAsSharedUser(page);
    const meetingCode = await bootstrapMeeting(token, 'E2E mc-token-rejection meeting');

    // Corrupt ONLY the meetingId in the GC join response the SDK will consume.
    await rewriteJoinResponseMeetingId(page, meetingCode);

    await joinAsUser(page, meetingCode);

    // (1) Client surface: the join promise rejects with a typed SignalingError
    // (MC ErrorMessage → the SDK's proto-error mapping); errorText renders the
    // SIGNALING: prefix. Only the bounded generic surface is asserted — no
    // dependence on rejection detail leaking (fail-closed contract).
    await expectLastErrorCode(page, SdkErrorCode.Signaling);

    // (2) No join succeeded for the corrupted attempt. Asserted NOW — a
    // point-in-time scan BEFORE the recovery below — because the recovery
    // produces a legitimate 'joined' event that a later scan would see.
    await expectNoJoinedEvent(page, 'mc-token-rejection');

    // (3) Recovery (gap 3) runs IMMEDIATELY: the real
    // meeting was assigned by the GC join above but never got an MC participant,
    // so MC ends it at its join window (MC_MEETING_JOIN_WINDOW_SECONDS, short in
    // Kind). Recovering at once gives the meeting its participant within
    // seconds, so the window never comes into play (join-window devloop,
    // 2026-11-12; this spec runs with retries: 0, so it must not depend on the
    // SDK's re-join retry). Clear the meetingId rewrite (recovery MUST run
    // WITHOUT it) and rejoin the SAME real meeting in the SAME page session — MC
    // now sees a matching binding and admits the join. This is also the
    // liveness control for (1): the MC serving this meeting was reachable.
    await clearJoinResponseRewrite(page, meetingCode);
    const joined = await recoverByJoining(page, meetingCode);

    expect(
      joined.participantId,
      'recovery: a valid join must succeed once the meetingId rewrite is cleared',
    ).not.toBe('');
  });
});
