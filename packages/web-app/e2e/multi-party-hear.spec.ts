// File: packages/web-app/e2e/multi-party-hear.spec.ts
//
// Story 2 S1 — HEAR BY CONTENT (R-1, R-2, R-30, R-31; ADR-0036 §5, §6, §9), plus
// R-27's alert-string exactness on the rule Prometheus LOADED.
//
// NO client series is read back from Prometheus here (operator ruling,
// 2026-11-28). What this meeting's clients counted is on their own buses (the
// three layers below). That the SDK emits its frame counters under their exact
// names with the kind labels is an sdk-core unit test
// (`packages/sdk-core/src/media/setup/__tests__/mediaMetrics.test.ts`), and
// that the pipe GC -> collector -> Prometheus stores them so — and invents no
// kind-less one — is `crates/env-tests/tests/31_gc_telemetry.rs`
// (`test_client_frame_counters_keep_their_names_and_kind_labels`).
//
// Four participants (N = SUITE_AUDIO_RECEIVE_SLOTS = 3), every one connected to every
// handler MC offers. Each receiver, for each other sender — all 12 ordered pairs
// — asserts all three layers at the slot MC assigned:
//   1. the frame's key id names the expected sender at the expected slot, and no
//      other slot carries a frame keyed to that sender (misrouting);
//   2. it verified and decrypted under that sender's roster key;
//   3. the decoded tone is that sender's frequency and no other's (two-sided).
// Nothing assumes which handler carries a pair (R-33: MC's choice).
//
// Latency is observed, never gated; every timeout is a liveness bound.

import { expect, test } from 'playwright/test';
import {
  closeMembers,
  joinMember,
  openMember,
  tonesOf,
  type JoinedMember,
  type Member,
} from './cohortContexts.js';
import { cohortSize, SUITE_AUDIO_RECEIVE_SLOTS } from './cohort.js';
import { bootstrapMeeting, waitForFirstMediaFrame } from './fixtures.js';
import { loadedAlertClientNames } from './mcMetrics.js';
import {
  MISSING_KEY_MATERIAL_ALERT,
  MISSING_KEY_MATERIAL_SELECTED_NAMES,
} from './clientMetricNames.js';
import { expectHearsAtAllLayers } from './receiveEvidence.js';

test.describe('story 2 S1: N+1 participants hear each other by content', () => {
  test('every receiver hears every other sender at all three layers (N=3, 12 pairs)', async ({
    browser,
  }) => {
    test.setTimeout(240_000);
    const size = cohortSize(SUITE_AUDIO_RECEIVE_SLOTS);
    const opened: Member[] = [];
    try {
      for (let i = 0; i < size; i += 1) opened.push(await openMember(browser, i));
      const host = opened[0]!;
      const meetingCode = await bootstrapMeeting(host.token, 'E2E S1 hear-by-content');

      const members: JoinedMember[] = [];
      for (const member of opened) members.push(await joinMember(member, meetingCode));
      const cohort = tonesOf(members);

      // Time to first media, per receiver: OBSERVED, NEVER GATED (ADR-0036 §10).
      // Recorded as an annotation for the run's record; no threshold exists.
      for (const m of members) {
        const ms = await waitForFirstMediaFrame(m.page);
        test
          .info()
          .annotations.push({ type: 'observed-first-media-ms', description: `${m.label}=${ms}` });
      }

      for (const receiver of members) {
        for (const sender of members) {
          if (sender === receiver) continue;
          await expectHearsAtAllLayers(receiver, sender, cohort);
        }
      }

      await test.step('R-27: alert-string exactness on the LOADED rule', async () => {
        // The rule Prometheus is RUNNING selects exactly the names the shared
        // constant lists (rule configuration; no series is read). That those
        // names are what the SDK emits is the static drift guard
        // (tests/clientMetricNames.test.ts); that the pipe stores the
        // denominator under that exact string is env-tests 31.
        const loaded = await loadedAlertClientNames(MISSING_KEY_MATERIAL_ALERT);
        expect(
          [...loaded].sort(),
          `selector-drift: the loaded ${MISSING_KEY_MATERIAL_ALERT} rule selects different ` +
            `dt_client_* names from the shared constant (e2e/clientMetricNames.ts)`,
        ).toEqual([...MISSING_KEY_MATERIAL_SELECTED_NAMES].sort());
      });
    } finally {
      await closeMembers(opened);
    }
  });
});
