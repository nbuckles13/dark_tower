// File: packages/web-app/e2e/kek-rotation.spec.ts
//
// Story 2 S6, JOINER HALF — KEK rotation on leave (R-12, R-14, R-17; ADR-0036 §4).
//
// A participant leaves; MC rotates the meeting KEK once the debounce W has run
// from the removal; the REMAINING clients install the new generation; a
// participant joining AFTER the rotation opens current frames. (The leaver half
// — a departed holder cannot open post-rotation frames — is a client
// integration test, since a departed browser tears down; R-17.)
//
// EVIDENCE, per the rule in `crates/env-tests/README.md`:
//   * PRIMARY, per participant: each remaining client's own bus shows its KEK
//     generation advance (`kekGeneration`, sampled from the SDK's current
//     generation — public, it is in every key id). The joiner is gated on the
//     remaining clients having advanced to the SAME generation, so "the joiner
//     opens current frames" holds by construction: the joiner receives only the
//     current KEK, and opens the remaining senders' frames at all three layers.
//   * No fleet-level KEK counter is read (`dt_client_media_kek_updates_total`,
//     `dt_client_media_kek_generations_retained_total`): client series carry the
//     collector as `instance` and no participant label, so a rise is not
//     evidence about THESE clients. That a client RECORDS a kek_update and a
//     retained generation is covered at the SDK tier, read off the pipeline's
//     metric sink (`packages/sdk-core/src/media/lifecycle/__tests__/audioPipeline.multiSender.test.ts`:
//     the S7 leaver case reads `dt_client_media_kek_updates_total{source="kek_update"}`,
//     the R-14 receive-side rotation case
//     `dt_client_media_kek_generations_retained_total`).
//
// BUDGET: from MC's own configuration — W (`MC_KEK_ROTATION_DEBOUNCE_SECONDS`,
// infra/services/mc-service/config.env). The SDK's disconnect() sends a
// LeaveRequest and MC removes the leaver AT ONCE (no disconnect grace), so the
// leave rotation's debounce starts at the leave and the budget is W (+ the poll
// margin). A timeout with the rotation landing about one grace late means the
// LeaveRequest was lost (MC fell back to its grace); otherwise compare
// `mc_meeting_kek_rotation_window_seconds` on the running MC with the value read
// here. A liveness bound, never a latency gate.

import { expect, test } from 'playwright/test';
import {
  closeMembers,
  joinMember,
  leaveGracefully,
  openMember,
  tonesOf,
  type JoinedMember,
  type Member,
} from './cohortContexts.js';
import { mcRotationBudget, ROTATION_POLL_MARGIN_MS } from './configEnv.js';
import { bootstrapMeeting, kekGeneration } from './fixtures.js';
import { mhAdmissionRejectionsByInstance } from './mcMetrics.js';
import { expectHearsAtAllLayers } from './receiveEvidence.js';

const TIMINGS = mcRotationBudget();
/** W, the worst case from the (immediate) leave removal to the rotation push. */
const ROTATION_BUDGET_MS = TIMINGS.budgetMs;
/** Margin for joins and the post-rotation joiner. */
const SCENARIO_MARGIN_MS = 150_000;
const memberKek = (member: JoinedMember): Promise<number | undefined> => kekGeneration(member.page);

test.describe('story 2 S6 (joiner half): KEK rotation on leave', () => {
  test('a leave rotates the KEK on the remaining clients, and a later joiner opens current frames', async ({
    browser,
  }) => {
    test.setTimeout(ROTATION_BUDGET_MS + SCENARIO_MARGIN_MS);
    const opened: Member[] = [];
    try {
      for (let i = 0; i < 3; i += 1) opened.push(await openMember(browser, i));
      const meetingCode = await bootstrapMeeting(opened[0]!.token, 'E2E S6 rotation on leave');
      const admissionBaseline = await mhAdmissionRejectionsByInstance();
      const members: JoinedMember[] = [];
      for (const m of opened) members.push(await joinMember(m, meetingCode));
      const [a, b, leaver] = members as [JoinedMember, JoinedMember, JoinedMember];
      const remaining = [a, b];
      await expectHearsAtAllLayers(a, b, tonesOf(members), admissionBaseline);

      const before = await Promise.all(remaining.map(memberKek));
      for (const [i, g] of before.entries()) {
        expect(g, `${remaining[i]!.label} holds a KEK generation before the leave`).toBeDefined();
      }

      await leaveGracefully(leaver.page);
      await leaver.context.close();

      // Per participant: every remaining client advanced, to the SAME generation.
      await expect
        .poll(
          async () => {
            const now = await Promise.all(remaining.map(memberKek));
            const advanced = now.every((g, i) => g !== undefined && g > before[i]!);
            return advanced && now[0] === now[1] ? 'rotated' : JSON.stringify(now);
          },
          {
            message:
              `the remaining clients did not both install a newer KEK generation within ` +
              `W (${TIMINGS.debounceSeconds}s) of the leave (+ the poll margin)`,
            timeout: ROTATION_BUDGET_MS + ROTATION_POLL_MARGIN_MS,
            intervals: [1_000],
          },
        )
        .toBe('rotated');

      // The joiner, AFTER the rotation: holds only the current KEK, and opens
      // the remaining senders' frames — and they open the joiner's.
      const joinerMember = await openMember(browser, 3);
      opened.push(joinerMember);
      const joiner = await joinMember(joinerMember, meetingCode);
      const rotated = await memberKek(a);
      await expect
        .poll(() => memberKek(joiner), {
          message: 'the joiner holds the rotated generation',
          timeout: 10_000,
        })
        .toBe(rotated);
      const cohort = [a.tone, b.tone, joiner.tone];
      for (const sender of remaining)
        await expectHearsAtAllLayers(joiner, sender, cohort, admissionBaseline);
      for (const receiver of remaining)
        await expectHearsAtAllLayers(receiver, joiner, cohort, admissionBaseline);
    } finally {
      await closeMembers(opened.filter((m) => !m.page.isClosed()));
    }
  });
});
