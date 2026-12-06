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
//   * ONE CONFIG-ECHO gauge for the MH-replacement legs' bounds (MC's
//     published replacement retry budget), read as a VALUE from every MC
//     instance that publishes it. A config gauge is the only series whose
//     value may be read (the metric-value rule in
//     `crates/env-tests/README.md`): no state series is read, `up` included.
//     Nothing here is a wait or a pass condition: "has GC's view of the MH
//     fleet settled" is asked of GC's own API (`gcFleet.ts`), never of a
//     series.
// No spec reads a log line: a spec asserts what its own pages observe.
//
// Per-instance maps: every read is `... by (instance)` as {instance -> value}.
// The label is `instance` (NOT `pod`): the mc/mh scrape jobs use `role: pod`
// with no `pod` target_label, so `instance` = pod IP:port is the per-pod
// identity, fresh on every rollover
// (`infra/kubernetes/observability/prometheus.yml`). Parsing lives in
// `./instanceValues` (pure, node-tested).

import { e2eEnv, prometheusFetch } from './env.js';
import {
  formatInstanceMap,
  resultsToInstanceMap,
  type InstanceValues,
  type PromResultRow,
} from './instanceValues.js';
import { clientNamesIn } from './clientMetricNames.js';
import { MC_SCRAPE_JOB } from './mhLegRules.js';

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
 * (`instance_value_map`) now matches. Empty-vector and query-error are kept
 * strictly distinct.
 */
async function promInstantByInstance(promql: string): Promise<InstanceValues> {
  return resultsToInstanceMap(promql, await promInstantRows(promql));
}

/** The validated raw result rows of an instant query (fail-loud like every read here). */
async function promInstantRows(promql: string): Promise<readonly PromResultRow[]> {
  const url = `${e2eEnv.prometheusUrl}/api/v1/query?query=${encodeURIComponent(promql)}`;
  const response = await prometheusFetch(url, { signal: AbortSignal.timeout(5000) });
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
  const response = await prometheusFetch(url, { signal: AbortSignal.timeout(5000) });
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
// Story 4 C3 — the MH-replacement legs' Prometheus read (`mhLeg.ts`). A BOUND
// ONLY, never per-participant evidence (that is each page's own bus) and never
// a wait. ADR-0032 semantics: per-instance maps; a config-echo gauge is read
// for its value, and publishing by no instance is a loud failure, never 0. No
// new series.
// ============================================================================

const MC_REPLACEMENT_RETRY_BUDGET_PROMQL = `max by (instance) (mc_media_handler_replacement_retry_budget_seconds{job="${MC_SCRAPE_JOB}"})`;

/**
 * An MC config-echo gauge (`promql`, seconds, one series per instance) as the
 * MAX over every MC instance that publishes it (a ceiling must cover the
 * slowest), in ms. The twin of Rust `metrics::mc_config_gauge_max`, which
 * takes its pod set from the API server; the browser harness makes no kubectl
 * call (`mhPool.ts`: mh.sh is its only cluster tool), so the instances are
 * the ones the gauge itself names. Scrape health (`up`) is NOT consulted: it
 * is a state series, and a ceiling needs no instance filter. NO publishing
 * instance is a loud failure, never a 0 budget.
 */
async function mcConfigGaugeMaxMs(promql: string, what: string): Promise<number> {
  const values = await promInstantByInstance(promql);
  if (values.size === 0) {
    throw new Error(
      `PRECONDITION (${MC_SCRAPE_JOB}-gauge-absent): no instance publishes \`${promql}\`; ` +
        `the ${what} cannot be read — a scrape/startup fault, never a zero`,
    );
  }
  const max = Math.max(...values.values());
  if (!(max > 0)) {
    throw new Error(
      `PRECONDITION: MC publishes a non-positive ${what} (${formatInstanceMap(values)})`,
    );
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
