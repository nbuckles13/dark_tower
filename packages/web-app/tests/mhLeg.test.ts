// Node-tier unit tests for `e2e/mhLegRules.ts` (the pure rules of the story 4
// C3 MH-replacement legs) and the C3 readers in `e2e/configEnv.ts`. Every
// twinned constant is pinned against its ONE Rust home with a positive control
// (the extraction must find something), so a drift on either side fails here.

import { describe, expect, test } from 'vitest';

import { readRepo as read, strConst } from './_rustSource.js';

import type { BusHandlerSet } from '../src/lib/e2eBus.js';
import { instanceForPodIp } from '../e2e/instanceCounters.js';
import {
  GC_MH_LOAD_REPORT_INTERVAL_KEY,
  GC_MH_STALENESS_MULTIPLIER_KEY,
  overlayFilesPatchingResilienceKeys,
  readResilienceTimings,
  resilienceTimings,
} from '../e2e/configEnv.js';
import { runLeakVerdict, servingSlotCount, type PoolSnapshot } from '../e2e/mhPool.js';
import {
  OWNED_MH_NOT_PLACED,
  OWNED_MH_NOT_SELECTABLE,
  PLACEMENT_MISS_CEILING,
  REMOVED_MH_STILL_SELECTABLE,
  listedOf,
  makeBeforeBreak,
  newRefs,
  placementAttempts,
  placementHit,
  refOf,
  refUnion,
  removedAddresses,
  resilienceCeilings,
  runOwnedAddresses,
  unlistedOf,
} from '../e2e/mhLegRules.js';

const set = (version: number, refs: number[]): BusHandlerSet => ({
  version: String(version),
  handlers: refs.map((ref) => ({ ref, url: `https://mh.test:${4000 + ref}` })),
});

describe('placementAttempts (twin of owned_placement::placement_attempts)', () => {
  test('k is the SMALLEST count whose miss probability is at most the ceiling', () => {
    for (const [m, s] of [
      [3, 2],
      [4, 2],
      [6, 2],
      [5, 3],
    ] as const) {
      const k = placementAttempts(m, s, PLACEMENT_MISS_CEILING);
      const p = (n: number) => ((m - s) / m) ** n;
      expect(p(k), `m=${m} s=${s}`).toBeLessThanOrEqual(PLACEMENT_MISS_CEILING);
      expect(p(k - 1), `m=${m} s=${s} minimal`).toBeGreaterThan(PLACEMENT_MISS_CEILING);
    }
  });

  test('one attempt when every meeting takes every MH', () => {
    expect(placementAttempts(2, 2, PLACEMENT_MISS_CEILING)).toBe(1);
  });

  test('degenerate inputs fail loudly with the token', () => {
    expect(() => placementAttempts(0, 2, PLACEMENT_MISS_CEILING)).toThrow(OWNED_MH_NOT_PLACED);
    expect(() => placementAttempts(3, 0, PLACEMENT_MISS_CEILING)).toThrow(OWNED_MH_NOT_PLACED);
    expect(() => placementAttempts(3, 2, 1)).toThrow(OWNED_MH_NOT_PLACED);
  });

  test('placementHit: owned present AND exact member count', () => {
    expect(placementHit(['u0', 'own'], 'own', 2)).toBe(true);
    expect(placementHit(['u0', 'u1'], 'own', 2)).toBe(false);
    expect(placementHit(['own'], 'own', 2)).toBe(false);
  });
});

describe('selectable-list kernels (twins of gc_fleet.rs / mh_pool.rs)', () => {
  const mine = ['https://h:1', 'https://h:2'];
  const listed = ['https://h:2', 'https://h:9'];

  test("listedOf / unlistedOf are scoped to the caller's own addresses", () => {
    expect(listedOf(mine, listed)).toEqual(['https://h:2']);
    expect(unlistedOf(mine, listed)).toEqual(['https://h:1']);
    // Another test's MH in the list never enters either verdict.
    expect(listedOf(['https://h:1'], listed)).toEqual([]);
    expect(unlistedOf(['https://h:2'], listed)).toEqual([]);
    // Exact match only; nothing owned -> nothing pending; an empty list.
    expect(listedOf(['https://h:'], listed)).toEqual([]);
    expect(listedOf([], listed)).toEqual([]);
    expect(unlistedOf([], listed)).toEqual([]);
    expect(unlistedOf(mine, [])).toEqual(mine);
    expect(listedOf(mine, [])).toEqual([]);
  });

  test('runOwnedAddresses: every slot the run owns, in any state, and only those', () => {
    const before = [
      { address: 'a0', state: 'serving', pod: 'mh-0', owner: 'baseline' },
      { address: 'a1', state: 'serving', pod: 'mh-1', owner: 'run' },
      // `up` failed with not-available-timeout: left in place, never reported
      // by a successful `up`, drained by the owner teardown.
      { address: 'a2', state: 'starting', pod: 'mh-2', owner: 'run' },
      { address: 'a3', state: 'draining', pod: 'mh-3', owner: 'run' },
      { address: 'a4', state: 'serving', pod: 'mh-4', owner: 'other' },
      { address: 'a5', state: 'free', pod: null, owner: null },
    ];
    expect(runOwnedAddresses(before, 'run')).toEqual(['a1', 'a2', 'a3']);
    expect(runOwnedAddresses(before, 'nobody')).toEqual([]);
    // After the teardown those slots are free: all three count as removed.
    const after = before.map((s) =>
      s.owner === 'run' ? { ...s, state: 'free', pod: null, owner: null } : s,
    );
    expect(removedAddresses(runOwnedAddresses(before, 'run'), after)).toEqual(['a1', 'a2', 'a3']);
  });

  test('removedAddresses: touched addresses no starting/serving MH holds', () => {
    const slots = [
      { address: 'a0', state: 'serving' },
      { address: 'a1', state: 'free' },
      { address: 'a2', state: 'draining' },
      { address: 'a3', state: 'terminating' },
      { address: 'a4', state: 'starting' },
    ];
    // A slot reused by a live MH (another pool's `up`) is nobody's removal.
    expect(removedAddresses(['a0', 'a1', 'a2', 'a3', 'a4'], slots)).toEqual(['a1', 'a2', 'a3']);
    // Scoped: an untouched address is never returned.
    expect(removedAddresses(['a1'], slots)).toEqual(['a1']);
    expect(removedAddresses([], slots)).toEqual([]);
    // An address no slot carries is kept, never silently dropped.
    expect(removedAddresses(['nowhere'], slots)).toEqual(['nowhere']);
  });
});

describe('resilienceCeilings', () => {
  const t = { heartbeatDeadlineMs: 6000, mhIdleTimeoutMs: 9000, connectSettleMs: 1500 };
  test('composed from the later detection, the settle, the retry budget and the hearing liveness', () => {
    expect(resilienceCeilings(t, 40_000, 30_000)).toEqual({
      viewMs: 10_500,
      survivorMs: 40_500,
      replacementMs: 80_500,
    });
  });
  test('a non-positive input is a PRECONDITION, never a zero ceiling', () => {
    expect(() => resilienceCeilings(t, 0, 30_000)).toThrow('PRECONDITION');
    expect(() => resilienceCeilings({ ...t, connectSettleMs: NaN }, 1, 1)).toThrow('PRECONDITION');
  });
});

describe('handler-set history rules', () => {
  test('refUnion / newRefs / refOf', () => {
    const history = [set(1, [1, 2]), set(2, [2]), set(3, [2, 3])];
    const pre = refUnion(history.slice(0, 2));
    expect([...pre].sort()).toEqual([1, 2]);
    expect(newRefs(history[2], pre)).toEqual([3]);
    expect(newRefs(undefined, pre)).toEqual([]);
    expect(refOf(history[0], 'https://mh.test:4001', 'x')).toBe(1);
    expect(() => refOf(history[1], 'https://mh.test:4001', 'x')).toThrow('no handler');
  });

  test('makeBeforeBreak accepts add-then-remove', () => {
    const history = [set(1, [1, 2]), set(2, [1, 2, 3]), set(3, [2, 3])];
    expect(makeBeforeBreak(history, 1, new Set([1, 2]))).toEqual({
      ok: true,
      madeAt: 1,
      brokeAt: 2,
      newRef: 3,
    });
  });

  test('makeBeforeBreak rejects the crash shape (remove, then add)', () => {
    const history = [set(1, [1, 2]), set(2, [2]), set(3, [2, 3])];
    const v = makeBeforeBreak(history, 1, new Set([1, 2]));
    expect(v.ok).toBe(false);
  });

  test('makeBeforeBreak rejects a removal that never came, and a grant that left again', () => {
    expect(makeBeforeBreak([set(1, [1, 2]), set(2, [1, 2, 3])], 1, new Set([1, 2])).ok).toBe(false);
    expect(
      makeBeforeBreak([set(1, [1, 2]), set(2, [1, 2, 3]), set(3, [2])], 1, new Set([1, 2])).ok,
    ).toBe(false);
  });
});

describe('instanceForPodIp (twin of metrics::instance_for_pod_ip)', () => {
  test('matches on the ip AND the colon only; an ambiguous pin throws', () => {
    const map = new Map([
      ['10.0.0.10:8083', 3],
      ['10.0.0.1:8083', 7],
    ]);
    expect(instanceForPodIp(map, '10.0.0.1')).toBe(7);
    expect(instanceForPodIp(map, '10.0.0.10')).toBe(3);
    expect(instanceForPodIp(map, '10.0.0.2')).toBeUndefined();
    expect(() =>
      instanceForPodIp(
        new Map([
          ['10.0.0.1:8083', 1],
          ['10.0.0.1:9090', 2],
        ]),
        '10.0.0.1',
      ),
    ).toThrow('more than one');
  });
});

describe('configEnv C3 readers', () => {
  const f = (text: string, source: string) => ({ text, source });
  const inputs = {
    mc: f('MC_MH_HEARTBEAT_TIMEOUT_MS=6000\nMC_MEDIA_CONNECT_SETTLE_MS=1500\n', 'mc.env'),
    mh: f('MH_MAX_IDLE_TIMEOUT_MS="6000"\n', 'mh.env'),
    gc: f(
      '# GC_MH_INITIAL_HANDLERS_PER_MEETING=9\nGC_MH_INITIAL_HANDLERS_PER_MEETING=2\n' +
        'GC_MH_LOAD_REPORT_INTERVAL_MS=10000\nGC_MH_STALENESS_MULTIPLIER=3\n',
      'gc.env',
    ),
  };

  test('reads every input (a comment is not a key)', () => {
    expect(readResilienceTimings(inputs)).toEqual({
      heartbeatDeadlineMs: 6000,
      connectSettleMs: 1500,
      mhIdleTimeoutMs: 6000,
      initialHandlers: 2,
      // B = k x I, the expression GC's MhRegistryConfig::new uses.
      gcStalenessBoundMs: 30_000,
    });
  });

  test('a missing key FAILS CLOSED, naming file and key', () => {
    expect(() => readResilienceTimings({ ...inputs, mh: f('', 'mh.env') })).toThrow(
      /mh\.env declares no MH_MAX_IDLE_TIMEOUT_MS/,
    );
    // The staleness bound needs BOTH of its keys: neither defaults.
    expect(() =>
      readResilienceTimings({
        ...inputs,
        gc: f(
          'GC_MH_INITIAL_HANDLERS_PER_MEETING=2\nGC_MH_LOAD_REPORT_INTERVAL_MS=10000\n',
          'gc.env',
        ),
      }),
    ).toThrow(/gc\.env declares no GC_MH_STALENESS_MULTIPLIER/);
  });

  test('an overlay file naming a resilience key is reported (fail closed)', () => {
    expect(
      overlayFilesPatchingResilienceKeys([
        { path: 'a.yaml', text: 'MC_MEETING_JOIN_WINDOW_SECONDS: "5"' },
        { path: 'b.yaml', text: '  MH_MAX_IDLE_TIMEOUT_MS: "9000"' },
      ]),
    ).toEqual(['b.yaml']);
    expect(
      overlayFilesPatchingResilienceKeys([{ path: 'c.yaml', text: 'XMH_MAX_IDLE_TIMEOUT_MSX' }]),
    ).toEqual([]);
  });

  test('the REPO files parse (positive control: the keys exist where Kind reads them)', () => {
    const t = resilienceTimings();
    expect(t.heartbeatDeadlineMs).toBeGreaterThan(0);
    expect(t.mhIdleTimeoutMs).toBeGreaterThan(0);
    expect(t.initialHandlers).toBeGreaterThanOrEqual(2);
  });
});

describe('pool snapshot predicates (mhPool.ts)', () => {
  const slot = (n: number, state: string, owner: string | null, past = false) => ({
    slot: n,
    host_port: 4000 + n,
    address: `https://mh.test:${4000 + n}`,
    pod_ip: state === 'free' ? null : `10.0.0.${n}`,
    pod_uid: state === 'free' ? null : `uid-${n}`,
    state,
    terminating_past_grace: past,
    deployment: null,
    pod: state === 'free' ? null : `mh-${n}`,
    revision: null,
    stale: false,
    owner,
    restart_count: state === 'free' ? null : 0,
  });
  const snap = (slots: ReturnType<typeof slot>[]): PoolSnapshot =>
    ({ templateRevision: 'r', baseline: 2, slots }) as PoolSnapshot;

  test('servingSlotCount counts only serving', () => {
    expect(
      servingSlotCount(
        snap([slot(0, 'serving', 'baseline'), slot(1, 'starting', 'run'), slot(2, 'free', null)]),
      ),
    ).toBe(1);
  });

  test('runLeakVerdict: run-owned or past-grace pods leak; baseline and free do not', () => {
    expect(
      runLeakVerdict(snap([slot(0, 'serving', 'baseline'), slot(1, 'free', null)]), 'run'),
    ).toBeNull();
    expect(runLeakVerdict(snap([slot(2, 'serving', 'run')]), 'run')).toMatch(
      /mh-run-leak.*slot\(s\) 2/,
    );
    expect(runLeakVerdict(snap([slot(3, 'terminating', 'other', true)]), 'run')).toMatch(
      /slot\(s\) 3/,
    );
  });
});

describe('drift pins (one Rust home each)', () => {
  const placement = read('crates/env-tests/src/fixtures/owned_placement.rs');
  const gcFleet = read('crates/env-tests/src/fixtures/gc_fleet.rs');

  test('owned_placement.rs: token and miss ceiling', () => {
    expect(strConst(placement, 'OWNED_MH_NOT_PLACED')).toBe(OWNED_MH_NOT_PLACED);
    const ceiling = /pub const PLACEMENT_MISS_CEILING: f64 = ([0-9.e-]+);/.exec(placement)?.[1];
    expect(ceiling, 'positive control').toBeTruthy();
    expect(Number(ceiling)).toBe(PLACEMENT_MISS_CEILING);
  });

  test('gc_fleet.rs: the selectable-list wait tokens and the staleness-bound keys', () => {
    expect(strConst(gcFleet, 'REMOVED_MH_STILL_SELECTABLE')).toBe(REMOVED_MH_STILL_SELECTABLE);
    expect(strConst(gcFleet, 'OWNED_MH_NOT_SELECTABLE')).toBe(OWNED_MH_NOT_SELECTABLE);
    expect(strConst(gcFleet, 'INTERVAL_KEY')).toBe(GC_MH_LOAD_REPORT_INTERVAL_KEY);
    expect(strConst(gcFleet, 'MULTIPLIER_KEY')).toBe(GC_MH_STALENESS_MULTIPLIER_KEY);
  });

  test('the selectable-handlers path and scope are the ones GC serves and requires', () => {
    const gcFleetTs = read('packages/web-app/e2e/gcFleet.ts');
    const gcClient = read('crates/env-tests/src/fixtures/gc_client.rs');
    const path = '/api/v1/media-handlers/selectable';
    expect(read('crates/gc-service/src/routes/mod.rs')).toContain(`"${path}"`);
    expect(gcFleetTs).toContain(path);
    expect(gcClient).toContain(path);
    // The scope: GC's one home is its gRPC auth layer's REQUIRED_SCOPE.
    const scope = /^pub\(crate\) const REQUIRED_SCOPE: &str = "([^"\\\n]+)";$/m.exec(
      read('crates/gc-service/src/grpc/auth_layer.rs'),
    )?.[1];
    expect(scope, 'positive control').toBeTruthy();
    expect(strConst(gcFleet, 'FLEET_READER_SCOPE')).toBe(scope);
    expect(gcFleetTs).toContain(`const FLEET_READER_SCOPE = '${scope}';`);
  });
});
