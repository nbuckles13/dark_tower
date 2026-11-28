// File: packages/web-app/e2e/multi-party-hear.spec.ts
//
// Story 2 S1 — HEAR BY CONTENT (R-1, R-2, R-30, R-31; ADR-0036 §5, §6, §9), plus
// the R-27 / story 3 R-29 client-series read-back, run here because it needs
// clients that have sent AND received: after every member's forced export has
// been scraped, the send and received-frames series are STORED, FOR THIS RUN's
// organization (the `org_id` GC stamps from the members' own tokens — the
// read's positive control), under their exact exported names, the received
// one with `media_kind="audio", content_kind="main"` (all three hops carry
// both labels), and no received series of this run is stored missing either
// kind label. Presence and label shape only, and per RUN, not per meeting
// (`mcMetrics.ts`, "WHAT THEY DO NOT PROVE") — what this meeting's clients
// counted is on their own buses (the three layers below).
//
// Four participants (N = SUITE_AUDIO_RECEIVE_SLOTS = 3), every one connected to every
// handler MC offers. Each receiver, for each other sender — all 12 ordered pairs
// — asserts all three layers at the slot MC assigned:
//   1. the frame's key id names the expected sender at the expected slot, and no
//      other slot carries a frame keyed to that sender (misrouting);
//   2. it verified and decrypted under that sender's roster key;
//   3. the decoded tone is that sender's frequency and no other's (two-sided).
// Nothing assumes which handler carries a pair (R-33: MC's choice). On a missing
// sender the S1 diagnostic (MH admission rejections, baseline taken BEFORE the
// joins) separates a budget rejection from misrouting.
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
import {
  bootstrapMeeting,
  flushTelemetryAndAwaitScrape,
  waitForFirstMediaFrame,
} from './fixtures.js';
import {
  expectClientSeriesStored,
  expectNoKindlessReceivedSeries,
  loadedAlertClientNames,
  mhAdmissionRejectionsByInstance,
} from './mcMetrics.js';
import {
  MISSING_KEY_MATERIAL_ALERT,
  MISSING_KEY_MATERIAL_SELECTED_NAMES,
  runOrgIdOf,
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

      // Taken BEFORE the joins: a baseline after them would hide the rejection
      // the diagnostic looks for.
      const admissionBaseline = await mhAdmissionRejectionsByInstance();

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
          await expectHearsAtAllLayers(receiver, sender, cohort, admissionBaseline);
        }
      }

      // Every participant has sent and received (asserted above, per pair, on
      // their own buses): force one export from each, then wait for Prometheus
      // to have sampled the collector after it, so the reads below see a pipe
      // that carried this meeting's export. They select THIS run's series: the
      // org_id GC stamps from these members' own tokens.
      await flushTelemetryAndAwaitScrape(members.map((m) => m.page));
      const runOrgId = runOrgIdOf(members.map((m) => m.token));

      await test.step('R-27 part 1: the send series is stored under its exact _total name', async () => {
        // The selector is the exact exported `_total` name: a pipe that lost
        // the suffix stores nothing under it and fails loudly.
        await expectClientSeriesStored(
          'sent',
          runOrgId,
          'R-27 part 1: no send-counter series of this run is stored under its exact exported name.',
        );
      });

      await test.step('R-27 part 2: alert-string exactness on the LOADED rule', async () => {
        const loaded = await loadedAlertClientNames(MISSING_KEY_MATERIAL_ALERT);
        expect(
          [...loaded].sort(),
          `selector-drift: the loaded ${MISSING_KEY_MATERIAL_ALERT} rule selects different ` +
            `dt_client_* names from the shared constant (e2e/clientMetricNames.ts)`,
        ).toEqual([...MISSING_KEY_MATERIAL_SELECTED_NAMES].sort());
        // The rule's denominator is stored under that exact string.
        await expectClientSeriesStored(
          'received',
          runOrgId,
          'R-27 part 2: no series is stored under the exact name the loaded rule selects as its ' +
            'denominator.',
        );
        // RESIDUAL (recorded in main.md): `dt_client_media_frames_dropped_total`
        // is registered lazily and a healthy meeting drops nothing, so its LIVE
        // exactness is unproven until a deterministic drop trigger exists. It is
        // covered by the static drift guard (alert == constant == emitter literal,
        // reasons within the SDK vocabulary; tests/clientMetricNames.test.ts), by
        // part 1's proof that the exporter passes emitter literals through
        // verbatim, and by the loaded-rule equality above.
      });

      await test.step('R-29: received frames are stored with media_kind="audio", content_kind="main", never without', async () => {
        await expectClientSeriesStored(
          'received_audio',
          runOrgId,
          'R-29: no received-frames series is stored with media_kind="audio", ' +
            'content_kind="main": a kind label was stripped (GC MEDIA_DATAPOINT_EXTRA / collector ' +
            'keep_keys) or rewritten to invalid (collector value rule).',
        );
        // The absence half, read after the kinded series was found stored.
        await expectNoKindlessReceivedSeries(
          runOrgId,
          'R-29: a received-frames series of this run is stored WITHOUT media_kind or WITHOUT content_kind — ' +
            'some SDK path emits a bag missing a kind label, or a hop dropped the key.',
        );
      });
    } finally {
      await closeMembers(opened);
    }
  });
});
