// File: packages/web-app/e2e/mhLeg.ts
//
// Story 4 C3: the LEG SCAFFOLD for the browser MH-replacement legs
// (`mh-replacement.spec.ts`; ADR-0039 §4, §7, §9; test-gates.md §Browser). The
// browser twin of the Rust `MhPool::run_leg` /
// `teardown_and_settle` (`crates/env-tests/src/fixtures/mh_pool.rs`), the
// owned-placement search (`owned_placement.rs`) and the selectable-list waits
// (`gc_fleet.rs`). `mhPool.ts` hands this file the parts it says "C3 owns": the
// derived `assertBaseline` ceiling, the after-`up` selectable wait and the
// post-teardown settle wait.
//
// "HAS GC'S VIEW OF THE MH FLEET SETTLED" IS ASKED OF GC (`gcFleet.ts`: `GET
// /api/v1/media-handlers/selectable`), about THIS LEG'S OWN MHs ONLY (operator
// ruling): after `up`, the MH's address is in the list; after the owner
// teardown, no address the leg removed is. Nothing is asked about the rest of
// the list — other tests add and remove their own MHs — and no Prometheus
// series is read for it.
//
// EVERY BOUND IS DERIVED and FAILURE-ONLY (a poll ceiling, never a sleep, never
// a latency target): from deployed config (`configEnv.ts:resilienceTimings`),
// from a service's published config-echo gauge (`mcMetrics.ts`), from the
// suite's existing liveness bounds (`fixtures.ts:HEAR_SENDER_TIMEOUT_MS`,
// `JOIN_LIVENESS_MS`), or from a Rust constant twinned in `mhLegRules.ts`
// (pinned by `tests/mhLeg.test.ts`). The one named number that is not a
// ceiling, {@link LEG_BACKSTOP_MS}, never gates.
//
// HYGIENE — a TEST-SCOPED FIXTURE (`legTest`'s `leg`), not inline code, so the
// AFTER steps run even when the test TIMES OUT: Playwright runs test-scoped
// fixture teardown in its own "After Hooks" slot after the test function, with
// a timeout of max(project timeout, the test's timeout) — playwright 1.64
// `lib/worker/workerProcessEntry.js` (`afterHooksSlot`, `teardownScope("test",
// …)`), docs "Test timeouts".
//   BEFORE  the pool is {baseline B, nothing foreign}; NOTHING run-owned is live
//           (a leak from an earlier timed-out or killed leg is owned by this
//           same run, which the baseline verdict alone accepts). No fleet-wide
//           MC check (operator ruling: tests never couple through a shared
//           counter); a meeting that could be handed this leg's run-owned MH is
//           one released on MH behind MC's back, and the suites that do that
//           prove their OWN meeting ended (Rust `fixtures::meeting_end`);
//   AFTER   on EVERY exit path, in order, each an explicit asserted step (never a
//           Drop-style backstop): every opened context LEAVES — and the leave
//           must be ACKNOWLEDGED by MC (`cohortContexts.ts:leaveGracefully`) —
//           then closes; `mh.sh drain --all --owner <run>` with the leak
//           check; GC's selectable list holds no address this leg removed; the
//           baseline again.
//   THE MEETINGS END BY THOSE LEAVES. A browser has no probe that reports "MC
//   ended this meeting and released it on its handlers" (no log line is read:
//   the suite asserts only what its pages observe), so the leg asserts what a
//   page CAN observe — MC closed every member's session after its LeaveRequest,
//   i.e. removed every participant the leg ever joined, at once — for EVERY
//   context it opened (placement misses included), BEFORE the owner teardown.
//   That MC then ends the emptied meeting immediately and releases it on its
//   handlers is MC's own rule, asserted in-process:
//   `crates/mc-service/tests/meeting_teardown_integration.rs`
//   (`a_leave_request_removes_at_once_and_the_last_one_ends_the_meeting`,
//   `the_last_leave_releases_every_handler_once_after_its_pushes_stopped`). The
//   Rust legs additionally ask the handlers (`fixtures/meeting_end.rs`).
//   A teardown failure is the fixture's OWN error: Playwright reports it beside
//   the test body's error (both in `testInfo.errors`), so neither hides the other.
//
// NOTHING IDENTIFYING LEAVES: logs and annotations carry slot numbers, handler
// refs and handler URLs (config, not identity) — never a token, an email or a
// meeting code.

import { test as base, type Browser, type TestInfo } from 'playwright/test';
import {
  closeMembers,
  joinMember,
  openMember,
  type ContextLevers,
  type JoinedMember,
  type Member,
} from './cohortContexts.js';
import { resilienceTimings, type ResilienceTimings } from './configEnv.js';
import {
  bootstrapMeeting,
  handlerUrls,
  HEAR_SENDER_TIMEOUT_MS,
  JOIN_LIVENESS_MS,
} from './fixtures.js';
import { pollConverge } from './windowSampling.js';
import { openSelectableView, type SelectableView } from './gcFleet.js';
import { mcReplacementRetryBudgetMs } from './mcMetrics.js';
import {
  createMhPool,
  runLeakVerdict,
  servingSlotCount,
  type MhPool,
  type SlotEntry,
} from './mhPool.js';
import {
  OWNED_MH_NOT_PLACED,
  OWNED_MH_NOT_SELECTABLE,
  PLACEMENT_MISS_CEILING,
  REMOVED_MH_STILL_SELECTABLE,
  listedOf,
  placementAttempts,
  placementHit,
  removedAddresses,
  runOwnedAddresses,
  resilienceCeilings,
  unlistedOf,
  type ResilienceCeilings,
} from './mhLegRules.js';

/** Poll CADENCE for the GC and pool reads below (a cadence, never a bound). */
const POLL_MS = 2_000;

/**
 * The Playwright per-test timeout's BACKSTOP share. It NEVER gates: every gating
 * wait carries its own derived ceiling, and no wait here uses this as its
 * timeout. It absorbs only what the caller cannot see in advance: mh.sh's
 * internally derived `up` / `drain` / restart bounds (contract §5: derived from
 * the live pod's probes and grace, not exposed before the call) and its BUSY
 * retry bound. The placement search's joins are budgeted separately, from the
 * named join liveness bounds, once the attempt count is known.
 */
export const LEG_BACKSTOP_MS = 300_000;

/**
 * One placement attempt's liveness allowance: the join's two named bounds
 * (`JOIN_LIVENESS_MS`: MC JoinResponse, every handler connected) plus the own-
 * tone read's hearing liveness. Composed, never restated.
 */
const PLACEMENT_ATTEMPT_ALLOWANCE_MS = 2 * JOIN_LIVENESS_MS + HEAR_SENDER_TIMEOUT_MS;

// ---------------------------------------------------------------------------
// Bus reads (each member's OWN bus; never tokens)
// ---------------------------------------------------------------------------

/** The member's reconnecting-overlay history and transport-fault COUNT (the bus arrays MUST exist). */
export async function busContinuity(member: Pick<Member, 'label' | 'page'>): Promise<{
  readonly overlays: ReadonlyArray<{ readonly slotId: number; readonly reconnecting: boolean }>;
  readonly faultCount: number;
}> {
  const read = await member.page.evaluate(() => {
    const bus = window.__darktower_test__;
    return {
      overlays: bus?.reconnectingOverlays as unknown,
      faults: bus?.transportFaults as unknown,
    };
  });
  if (!Array.isArray(read.overlays) || !Array.isArray(read.faults)) {
    throw new Error(
      `HARNESS: ${member.label}'s bus has no reconnectingOverlays/transportFaults arrays — an ` +
        'absent bus must never read as "no overlay, no fault"',
    );
  }
  return {
    overlays: read.overlays as Array<{ slotId: number; reconnecting: boolean }>,
    faultCount: read.faults.length,
  };
}

// ---------------------------------------------------------------------------
// The selectable-list waits (GC's own answer, scoped to this leg's MHs)
// ---------------------------------------------------------------------------

/**
 * One selectable-list sample: the caller's addresses that still fail its
 * condition, what GC listed, and the read's error when it FAILED. A failed
 * read (GC unreachable or not 200, `mh.sh list` failing) is a NON-CONVERGED
 * sample, retried inside the budget and reported at its end — never "nothing
 * listed" and never an immediate failure (twin of Rust `poll_selectable`).
 */
interface SelectableSample {
  readonly pending: readonly string[];
  readonly listed: readonly string[];
  readonly readError?: string;
}

/** THE selectable-list poll: `sample` until nothing is pending, within `budgetMs`. */
async function pollSelectable(
  mine: readonly string[],
  sample: () => Promise<SelectableSample>,
  budgetMs: number,
): Promise<{ readonly converged: boolean; readonly last: SelectableSample }> {
  return pollConverge(
    () =>
      sample().catch((err: unknown): SelectableSample => ({
        pending: mine,
        listed: [],
        readError: messageOf(err),
      })),
    (s) => s.readError === undefined && s.pending.length === 0,
    budgetMs,
    () => sleep(POLL_MS),
  );
}

/** What GC listed in the last sample, or why the last read failed. */
function describeListed(last: SelectableSample): string {
  return last.readError === undefined
    ? `GC listed ${JSON.stringify(last.listed)}`
    : `the last read FAILED: ${last.readError}`;
}

/**
 * Twin of `gc_fleet::wait_owned_mh_selectable`: after `up`, GC's selectable
 * list holds THIS MH's address. `mh.sh up` returns at Ready (RegisterMH
 * accepted), but placement cannot select the MH before GC has its first load
 * report. Bounded by GC's staleness bound B: an MH not selectable within B of
 * registering has not reported inside the bound, so it never will be.
 */
async function waitOwnedMhSelectable(
  view: SelectableView,
  owned: readonly string[],
  budgetMs: number,
): Promise<void> {
  const { converged, last } = await pollSelectable(
    owned,
    async () => {
      const listed = await view.addresses();
      return { pending: unlistedOf(owned, listed), listed };
    },
    budgetMs,
  );
  if (!converged) {
    throw new Error(
      `SETTLE (${OWNED_MH_NOT_SELECTABLE}): within ${budgetMs} ms (GC's staleness bound B) GC's ` +
        `selectable list never held this leg's own MH address(es) ${JSON.stringify(last.pending)}; ` +
        `${describeListed(last)}. \`mh.sh up\` returned (RegisterMH accepted), so the MH ` +
        'registered but placement cannot select it',
    );
  }
}

/**
 * Twin of `gc_fleet::wait_removed_mh_unselectable`: after the owner teardown,
 * GC's selectable list holds NONE of the addresses this leg removed. `touched`
 * is every address the leg brought up plus every slot the run owned just
 * before the teardown (`runOwnedAddresses`: an MH whose `up` failed and was
 * left in place included); at each poll the ones still nobody's
 * (`removedAddresses` over a fresh `mh.sh list`: a slot address is reused by
 * whoever brings the next MH up there) are looked for in the list. Nothing is
 * asked about any other handler. A leg that removed nothing waits for
 * nothing. Bounded by GC's staleness bound B (a removed MH whose DRAINING
 * report never landed is selectable until its heartbeat is older than B).
 */
async function waitRemovedMhUnselectable(
  pool: MhPool,
  view: () => Promise<SelectableView>,
  touched: readonly string[],
  budgetMs: number,
): Promise<void> {
  if (touched.length === 0) return;
  const { converged, last } = await pollSelectable(
    touched,
    async () => {
      const removed = removedAddresses(touched, (await pool.list()).slots);
      if (removed.length === 0) return { pending: [], listed: [] };
      const listed = await (await view()).addresses();
      return { pending: listedOf(removed, listed), listed };
    },
    budgetMs,
  );
  if (!converged) {
    throw new Error(
      `SETTLE (${REMOVED_MH_STILL_SELECTABLE}): within ${budgetMs} ms (GC's staleness bound B) ` +
        `GC's selectable list still held the address(es) this leg removed: ` +
        `${JSON.stringify(last.pending)}; ${describeListed(last)}. The next meeting may be ` +
        'placed on a dead handler',
    );
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function messageOf(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

// ---------------------------------------------------------------------------
// The leg context and fixture
// ---------------------------------------------------------------------------

/** What a leg body gets. */
export interface LegContext {
  /**
   * The run's pool. Its `up()` also waits until GC lists the new MH's address
   * as selectable (`owned-mh-not-selectable`), and remembers the address for
   * the post-teardown settle.
   */
  readonly pool: MhPool;
  readonly timings: ResilienceTimings;
  readonly ceilings: ResilienceCeilings;
  /** Open a member context the fixture will leave and close on every exit path. */
  open(index: number, levers?: ContextLevers): Promise<Member>;
  /** Leave (acknowledged by MC) and close one member now (a placement miss), asserted. */
  release(member: Member): Promise<void>;
  /**
   * Create meetings (probe member `probeIndex`, unblocked) until one is placed
   * on `owned` with exactly GC's per-meeting handler count; derived attempts.
   * Extends the test timeout by the derived attempt allowance.
   */
  placeOnOwned(
    probeIndex: number,
    owned: SlotEntry,
    title: string,
  ): Promise<{ probe: JoinedMember; meetingCode: string; survivors: string[] }>;
}

/** The leg's derived bounds (read once, before the leg). */
interface LegBounds {
  readonly timings: ResilienceTimings;
  readonly ceilings: ResilienceCeilings;
  readonly settleBudgetMs: number;
}

async function legBounds(testInfo: TestInfo): Promise<LegBounds> {
  const timings = resilienceTimings();
  const retryBudgetMs = await mcReplacementRetryBudgetMs();
  const ceilings = resilienceCeilings(timings, retryBudgetMs, HEAR_SENDER_TIMEOUT_MS);
  // GC's staleness bound B, from deployed config: the ONE ceiling of the
  // baseline polls and of both selectable-list waits.
  const settleBudgetMs = timings.gcStalenessBoundMs;
  testInfo.setTimeout(
    // before/after baseline + the removed-MH settle + the leg's own ceilings
    // (kill/drain view, replacement), + the backstop. Playwright gives fixture
    // teardown its own slot of this size after a timeout. Each `up`'s
    // selectable wait extends the timeout by its own budget when it runs.
    3 * settleBudgetMs + ceilings.replacementMs + ceilings.survivorMs + LEG_BACKSTOP_MS,
  );
  testInfo.annotations.push({
    type: 'resilience-ceilings-ms',
    description: JSON.stringify({ ...ceilings, settleBudgetMs }),
  });
  return { timings, ceilings, settleBudgetMs };
}

/** BEFORE: baseline, nothing run-owned live. */
async function beforeLeg(pool: MhPool, bounds: LegBounds): Promise<void> {
  await pool.assertBaseline(bounds.settleBudgetMs);
  const leak = runLeakVerdict(await pool.list(), await pool.owner());
  if (leak !== null) {
    throw new Error(
      `PRECONDITION (${leak}) BEFORE the leg: an earlier leg of this run left it (a timeout or ` +
        `a killed runner). Reclaim: ${await pool.reclaimCommand()}`,
    );
  }
}

/** AFTER, every exit path: each step asserted, every failure collected and thrown together. */
async function afterLeg(
  pool: MhPool,
  opened: Member[],
  touched: string[],
  view: () => Promise<SelectableView>,
  bounds: LegBounds,
): Promise<void> {
  const failures: string[] = [];
  const step = async (name: string, fn: () => Promise<void>): Promise<void> => {
    try {
      await fn();
    } catch (err) {
      failures.push(`${name}: ${messageOf(err)}`);
    }
  };
  // BEFORE the owner teardown, on purpose: a meeting still live when the
  // run-owned MH goes would make MC acquire a replacement for it (the orphan
  // class). Each `closeMembers` step FAILS unless MC acknowledged that
  // member's leave (it closed the session after the LeaveRequest, so it removed
  // the participant at once); with every member of every meeting the leg opened
  // gone, MC ends each meeting at once (module header: THE MEETINGS END BY
  // THOSE LEAVES). Do not replace this with a fleet-counter wait or a log read.
  for (const member of opened.splice(0)) {
    await step(`leave ${member.label}`, () => closeMembers([member]));
  }
  // EVERY slot the run owns right now is about to be drained, whether or not
  // a successful `up` reported it (`not-available-timeout` leaves its pod in
  // place, and that MH may have registered): the settle must cover them all.
  await step('run-owned slots before teardown', async () => {
    for (const address of runOwnedAddresses((await pool.list()).slots, await pool.owner())) {
      if (!touched.includes(address)) touched.push(address);
    }
  });
  await step('owner teardown', () => pool.teardown());
  await step('removed MH unselectable', () =>
    waitRemovedMhUnselectable(pool, view, touched, bounds.settleBudgetMs),
  );
  await step('baseline restored', () => pool.assertBaseline(bounds.settleBudgetMs));
  if (failures.length === 0) return;
  const reclaim = await pool
    .reclaimCommand()
    .catch(
      (e: unknown) => `<mh.sh> drain --all --owner <run> (reclaimCommand failed: ${messageOf(e)})`,
    );
  const text = `LEG TEARDOWN failed (reclaim: ${reclaim}):\n  ${failures.join('\n  ')}`;
  console.error(`[mh-replacement] ${text}`);
  throw new Error(text);
}

function legContext(
  browser: Browser,
  testInfo: TestInfo,
  pool: MhPool,
  bounds: LegBounds,
  opened: Member[],
  touched: string[],
  view: () => Promise<SelectableView>,
): LegContext {
  const initialHandlers = bounds.timings.initialHandlers;
  // The pool the body sees: `up` is the raw `up` (recorded BEFORE the wait, so
  // a failed wait still settles the address after teardown), then the
  // selectable wait for that ONE address.
  const legPool: MhPool = {
    ...pool,
    async up() {
      const entry = await pool.up();
      if (!touched.includes(entry.address)) touched.push(entry.address);
      testInfo.setTimeout(testInfo.timeout + bounds.settleBudgetMs);
      await waitOwnedMhSelectable(await view(), [entry.address], bounds.settleBudgetMs);
      return entry;
    },
  };
  const ctx: LegContext = {
    pool: legPool,
    timings: bounds.timings,
    ceilings: bounds.ceilings,
    async open(index, levers) {
      const m = await openMember(browser, index, levers);
      opened.push(m);
      return m;
    },
    async release(member) {
      const i = opened.indexOf(member);
      if (i >= 0) opened.splice(i, 1);
      await closeMembers([member]);
    },
    async placeOnOwned(probeIndex, owned, title) {
      if (initialHandlers < 2) {
        throw new Error(
          `PRECONDITION (${OWNED_MH_NOT_PLACED}): GC_MH_INITIAL_HANDLERS_PER_MEETING=` +
            `${initialHandlers} leaves no survivor beside the owned MH`,
        );
      }
      const selectable = servingSlotCount(await pool.list());
      const attempts = placementAttempts(selectable, initialHandlers, PLACEMENT_MISS_CEILING);
      testInfo.setTimeout(testInfo.timeout + attempts * PLACEMENT_ATTEMPT_ALLOWANCE_MS);
      const observed: string[][] = [];
      for (let attempt = 1; attempt <= attempts; attempt += 1) {
        const member = await ctx.open(probeIndex);
        const meetingCode = await bootstrapMeeting(member.token, title);
        const probe = await joinMember(member, meetingCode);
        const urls = handlerUrls(probe.joined.handlerSet);
        if (placementHit(urls, owned.address, initialHandlers)) {
          testInfo.annotations.push({
            type: 'observed-placement-attempts',
            description: `slot ${owned.slot}: ${attempt} of ${attempts}`,
          });
          return {
            probe,
            meetingCode,
            survivors: urls.filter((u) => u !== owned.address).sort(),
          };
        }
        observed.push([...urls].sort());
        await ctx.release(member);
      }
      throw new Error(
        `${OWNED_MH_NOT_PLACED}: ${attempts} meeting(s) (derived: ${selectable} selectable MHs, ` +
          `${initialHandlers} per meeting, miss ceiling ${PLACEMENT_MISS_CEILING}) never placed on ` +
          `slot ${owned.slot} (${owned.address}) at ${initialHandlers} handlers; observed sets ` +
          JSON.stringify(observed),
      );
    },
  };
  return ctx;
}

/**
 * THE leg test: `legTest('…', async ({ leg }) => …)`. The `leg` fixture derives
 * every bound and sets the test timeout from them (+ {@link LEG_BACKSTOP_MS}),
 * asserts BEFORE, hands the body its {@link LegContext}, then runs AFTER in
 * Playwright's fixture-teardown slot — on a pass, a failure AND a timeout.
 */
export const legTest = base.extend<{ leg: LegContext }>({
  leg: async ({ browser }, use, testInfo) => {
    const bounds = await legBounds(testInfo);
    const pool = createMhPool();
    await beforeLeg(pool, bounds);
    const opened: Member[] = [];
    // Every address this leg brought up: what the post-teardown settle is scoped to.
    const touched: string[] = [];
    // ONE selectable-list view per leg, opened at its first use (one service
    // client, one token) and shared by every `up` wait and the post-teardown
    // settle. The view holds the token only, never the client secret; AC's
    // service tokens outlive a leg by a wide margin (1 h). A failed open is
    // not kept, so the next wait tries again.
    let opening: Promise<SelectableView> | undefined;
    const view = (): Promise<SelectableView> => {
      opening ??= openSelectableView().catch((err: unknown) => {
        opening = undefined;
        throw err;
      });
      return opening;
    };
    try {
      await use(legContext(browser, testInfo, pool, bounds, opened, touched, view));
    } finally {
      await afterLeg(pool, opened, touched, view, bounds);
    }
  },
});
