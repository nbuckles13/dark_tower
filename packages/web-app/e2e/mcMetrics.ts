// File: packages/web-app/e2e/mcMetrics.ts
//
// Prometheus reads for the browser E2E suite. This module is the ONE home of
// every PromQL literal the suite uses — specs never inline PromQL.
//
// NO SPEC WAITS ON OR ASSERTS ON A COUNTER HERE (operator ruling, 2026-11-28:
// a counter is process-wide, so it is never evidence about one spec's meeting —
// pinning it to one pod does not change that), and none is read to decorate a
// failure either: the missing-sender (S1) and video failure diagnostics that
// read MH/MC counters were deleted on the same ruling. What this module reads:
//   * The alert rule Prometheus LOADED (`loadedAlertClientNames`): rule
//     configuration, no series. No client series is read back here any more:
//     names and kind labels are an sdk-core unit test, the pipe that stores
//     them is `crates/env-tests/tests/31_gc_telemetry.rs`.
//   * CONFIG-ECHO gauges and scrape health (`up`) for the MH-replacement
//     legs' bounds.
//   * ONE counter delta, until a GC API replaces it: the GC recompute tick
//     (`gcRecomputeSuccessByInstance`, `mhLeg.ts`'s settle wait).
// Server-side proof about a spec's own meeting comes from MC's per-meeting
// log lines (`mcLoki.ts`).
//
// Per-instance maps: every read is `... by (instance)` as {instance -> value}.
// The label is `instance` (NOT `pod`): the mc/mh scrape jobs use `role: pod`
// with no `pod` target_label, so `instance` = pod IP:port is the per-pod
// identity, fresh on every rollover
// (`infra/kubernetes/observability/prometheus.yml`). Parsing lives in
// `./instanceCounters` (pure, node-tested).

import { e2eEnv } from './env.js';
import {
  GC_SETTLE_HEALTHY_SERIES,
  GC_SETTLE_RECOMPUTE_OPERATION,
  GC_SETTLE_RECOMPUTE_SERIES,
  GC_SETTLE_RECOMPUTE_SUCCESS,
  GC_SETTLE_STATES,
} from './mhLegRules.js';
import {
  formatInstanceMap,
  resultsToInstanceMap,
  type InstanceCounters,
  type PromResultRow,
} from './instanceCounters.js';
import { clientNamesIn } from './clientMetricNames.js';
import { GC_SCRAPE_JOB, MC_SCRAPE_JOB, MH_SCRAPE_JOB } from './mhLegRules.js';

interface PromQueryResponse {
  readonly status?: string;
  readonly data?: {
    readonly result?: readonly PromResultRow[];
  };
}

/**
 * Current PER-INSTANCE snapshot for `promql` (a `sum by (instance)(...)` query),
 * as a map {instance -> value}. An EMPTY instant vector (series never yet
 * observed anywhere — e.g. a failure-only counter before its first occurrence)
 * yields an EMPTY map, the legitimately-zero case. Query/transport/status
 * failures THROW (global-setup proved Prometheus healthy; a failure here is a
 * real problem, NOT an absent series) — the fail-loud contract the Rust twin
 * (`instance_counter_map`) now matches. Empty-vector and query-error are kept
 * strictly distinct.
 */
async function promInstantByInstance(promql: string): Promise<InstanceCounters> {
  return resultsToInstanceMap(promql, await promInstantRows(promql));
}

/** The validated raw result rows of an instant query (fail-loud like every read here). */
async function promInstantRows(promql: string): Promise<readonly PromResultRow[]> {
  const url = `${e2eEnv.prometheusUrl}/api/v1/query?query=${encodeURIComponent(promql)}`;
  const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
  // The trailing clause is a CROSS-LANGUAGE grep key (matches the Rust
  // `instance_map_from_query` panic): `Triage Prometheus/port-forward` routes a
  // mid-suite Prometheus failure to the operator lane in both the env-test and
  // browser-E2E logs (docs/runbooks/devloop-validation.md §8).
  const failLoudTail =
    'Global-setup proved Prometheus healthy, so a query error here is a real problem — ' +
    'NOT a zero reading. Triage Prometheus/port-forward, not the service under test.';
  if (!response.ok) {
    throw new Error(
      `Prometheus query failed: ${url} responded ${response.status}. ${failLoudTail}`,
    );
  }
  const body = (await response.json()) as PromQueryResponse;
  if (body.status !== 'success') {
    throw new Error(
      `Prometheus query returned status "${body.status ?? 'undefined'}" (${url}). ${failLoudTail}`,
    );
  }
  return body.data?.result ?? [];
}

// ============================================================================
// Story 2 R-27 — the alert rule Prometheus LOADED (rule configuration only).
// ============================================================================

interface PromRulesResponse {
  readonly status?: string;
  readonly data?: {
    readonly groups?: ReadonlyArray<{
      readonly rules?: ReadonlyArray<{
        readonly type?: string;
        readonly name?: string;
        readonly query?: string;
      }>;
    }>;
  };
}

/**
 * The `dt_client_*` names the alert rule Prometheus has LOADED selects — the
 * running rule, not the committed file. Throws a distinct `rule-not-loaded`
 * error when Prometheus has no such alert.
 */
export async function loadedAlertClientNames(alert: string): Promise<Set<string>> {
  const url = `${e2eEnv.prometheusUrl}/api/v1/rules?type=alert`;
  const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
  if (!response.ok) {
    throw new Error(`Prometheus rules query failed: ${url} responded ${response.status}`);
  }
  const body = (await response.json()) as PromRulesResponse;
  if (body.status !== 'success') {
    // A QUERY failure, kept distinct from `rule-not-loaded` so triage is not
    // sent to reload the observability overlay for a Prometheus error.
    throw new Error(
      `Prometheus rules query returned status "${body.status ?? 'undefined'}" (${url}). ` +
        'Global-setup proved Prometheus healthy, so a query error here is a real problem — ' +
        'NOT a missing rule. Triage Prometheus/port-forward, not the service under test.',
    );
  }
  const rule = (body.data?.groups ?? [])
    .flatMap((g) => g.rules ?? [])
    .find((r) => r.type === 'alerting' && r.name === alert);
  if (rule?.query === undefined) {
    throw new Error(
      `rule-not-loaded: Prometheus at ${e2eEnv.prometheusUrl} has no loaded alert ${alert}. ` +
        `The committed rule file and the running rules have diverged (reload the Kind ` +
        `observability overlay), which is a DIFFERENT fault from a selector drift.`,
    );
  }
  return clientNamesIn(rule.query);
}

// ============================================================================
// Story 4 C3 — the MH-replacement legs' Prometheus reads (`mhLeg.ts`). HYGIENE
// AND BOUNDS ONLY, never per-participant evidence (that is each page's own bus).
// ADR-0032 semantics: per-instance maps; a config-echo gauge is read for its
// value and PRESENCE-checked per instance (absence is a loud failure, never 0);
// the GC recompute counter is read as a per-replica delta. No new series.
// ============================================================================

const GC_STALENESS_PROMQL = 'max by (instance) (gc_mh_staleness_threshold_seconds)';
const GC_SELECTABLE_PROMQL = `sum by (instance) (${GC_SETTLE_HEALTHY_SERIES}{state=~"${GC_SETTLE_STATES}"})`;
const GC_RECOMPUTE_PROMQL = `sum by (instance) (${GC_SETTLE_RECOMPUTE_SERIES}{operation="${GC_SETTLE_RECOMPUTE_OPERATION}",${GC_SETTLE_RECOMPUTE_SUCCESS}})`;
const MC_REPLACEMENT_RETRY_BUDGET_PROMQL =
  'max by (instance) (mc_media_handler_replacement_retry_budget_seconds)';

const MH_UP_PROMQL = `max by (instance) (up{job="${MH_SCRAPE_JOB}"})`;

/** `up{job="mh-service"}` per instance (the up_scraped wait). */
export async function mhScrapeUpByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(MH_UP_PROMQL);
}

/**
 * The SERVING instances of scrape `job`: `up{job=...} == 1`. The ONE "serving
 * replicas" rule for the C3 reads. Differs from Rust's kube-based pod lookups
 * (`gc_fleet::live_gc_pods`, `kube::settled_serving_pods`) because the browser
 * harness makes no kubectl call (`mhPool.ts`: mh.sh is its only cluster tool).
 * EMPTY is a loud failure: a 0-replica read would make every derived budget 0.
 */
async function servingInstances(job: string): Promise<readonly string[]> {
  const promql = `max by (instance) (up{job="${job}"})`;
  const up = await promInstantByInstance(promql);
  const serving = [...up.entries()].filter(([, v]) => v === 1).map(([i]) => i);
  if (serving.length === 0) {
    throw new Error(
      `PRECONDITION (${job}-replicas-absent): no instance of \`${promql}\` is 1 ` +
        `(${formatInstanceMap(up)}); a budget derived from its gauges cannot be read`,
    );
  }
  return serving.sort();
}

/** The SERVING GC replicas (see {@link servingInstances}). */
export async function servingGcInstances(): Promise<readonly string[]> {
  return servingInstances(GC_SCRAPE_JOB);
}

/**
 * `promql` for EVERY instance in `instances`: absence on any one is a loud
 * failure (twin of Rust `gc_fleet::gc_replica_values`), never a default.
 */
async function valuesForEvery(
  promql: string,
  instances: readonly string[],
): Promise<ReadonlyMap<string, number>> {
  const map = await promInstantByInstance(promql);
  const missing = instances.filter((i) => !map.has(i));
  if (missing.length > 0) {
    throw new Error(
      `PRECONDITION: instance(s) ${missing.join(', ')} publish no \`${promql}\` ` +
        `(${formatInstanceMap(map)}) — a scrape/startup fault, never a zero`,
    );
  }
  return new Map(instances.map((i) => [i, map.get(i)!]));
}

/** GC's published staleness bound B, per serving replica (presence-checked), in seconds. */
export async function gcStalenessSecondsByReplica(
  replicas: readonly string[],
): Promise<ReadonlyMap<string, number>> {
  return valuesForEvery(GC_STALENESS_PROMQL, replicas);
}

/** Per-replica count of rows in {@link GC_SETTLE_STATES} (absent instances omitted). */
export async function gcSelectableByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(GC_SELECTABLE_PROMQL);
}

/** Per-replica successful `gc_mh_available` recomputes (absent instances omitted). */
export async function gcRecomputeSuccessByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(GC_RECOMPUTE_PROMQL);
}

/**
 * An MC config-echo gauge (`promql`, seconds, one series per instance) as the
 * MAX over every serving MC instance (a ceiling must cover the slowest), each
 * presence-checked, in ms. The twin of Rust `metrics::mc_config_gauge_max`.
 */
async function mcConfigGaugeMaxMs(promql: string, what: string): Promise<number> {
  const serving = await servingInstances(MC_SCRAPE_JOB);
  const values = await valuesForEvery(promql, serving);
  const max = Math.max(...values.values());
  if (!(max > 0)) {
    throw new Error(`PRECONDITION: MC publishes a non-positive ${what} (${max})`);
  }
  return Math.round(max * 1000);
}

/**
 * MC's published replacement retry budget (`mc_media_handler_replacement_retry_budget_seconds`,
 * story 4 MC-C: MC's OWN derivation — ladder to its cap + one cap + the initial
 * registration bound — read, never re-derived), in ms.
 */
export async function mcReplacementRetryBudgetMs(): Promise<number> {
  return mcConfigGaugeMaxMs(MC_REPLACEMENT_RETRY_BUDGET_PROMQL, 'replacement retry budget');
}
