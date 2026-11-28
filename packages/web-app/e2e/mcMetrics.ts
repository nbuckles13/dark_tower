// File: packages/web-app/e2e/mcMetrics.ts
//
// Prometheus reads for the browser E2E suite. This module is the ONE home of
// every PromQL literal the suite uses — specs never inline PromQL.
//
// NO SPEC WAITS ON OR ASSERTS ON A COUNTER HERE (operator ruling, 2026-11-28:
// a counter is process-wide, so it is never evidence about one spec's meeting —
// pinning it to one pod does not change that). What this module reads:
//   * DIAGNOSTICS for a failure message that some per-participant assertion
//     already raised: MH admission rejections (`diagnoseMissingSender`) and the
//     video dump (`videoDiagnosticReads`). Never a pass condition.
//   * PRESENCE / LABEL SHAPE of THIS RUN's client series
//     (`expectClientSeriesStored`, `expectNoKindlessReceivedSeries`): a series
//     with this exact name and label set, stamped with this run's `org_id`,
//     exists, or does not. No value is compared with anything.
//   * CONFIG-ECHO gauges and scrape health (`up`, its sample time) for the
//     MH-replacement legs' bounds.
//   * ONE counter delta, pending a ruling: the GC recompute tick
//     (`gcRecomputeSuccessByInstance`, `mhLeg.ts`'s settle wait).
// Server-side proof about a spec's own meeting comes from MC's per-meeting
// log lines (`mcLoki.ts`).
//
// Per-instance maps: every read is `... by (instance)` as {instance -> value}.
// The label is `instance` (NOT `pod`): the mc/mh scrape jobs use `role: pod`
// with no `pod` target_label, so `instance` = pod IP:port is the per-pod
// identity, fresh on every rollover
// (`infra/kubernetes/observability/prometheus.yml`). Parsing and the
// diagnostic's delta decision live in `./instanceCounters` (pure, node-tested).

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { e2eEnv } from './env.js';
import {
  GC_SETTLE_HEALTHY_SERIES,
  GC_SETTLE_RECOMPUTE_OPERATION,
  GC_SETTLE_RECOMPUTE_SERIES,
  GC_SETTLE_RECOMPUTE_SUCCESS,
  GC_SETTLE_STATES,
} from './mhLegRules.js';
import {
  anyInstanceExceedsBaseline,
  formatInstanceMap,
  resultsToInstanceMap,
  type InstanceCounters,
  type PromResultRow,
} from './instanceCounters.js';
import {
  CONTENT_KIND_AUDIO,
  CONTENT_KIND_VIDEO,
  MEDIA_KIND_AUDIO,
  MEDIA_KIND_VIDEO,
  CLIENT_RUN_LABEL,
  RECEIVED_COUNTER,
  SEND_COUNTER,
  clientNamesIn,
} from './clientMetricNames.js';
import { pollConverge } from './windowSampling.js';
import {
  classifyMissingSender,
  COLLECTOR_SCRAPE_JOB,
  MH_ADMISSION_REJECTED_OUTCOME,
  MH_ADMISSION_REJECTION_RATIO,
  MH_ADMISSION_TOTAL,
  MH_EGRESS_EDGES,
  MH_EGRESS_STREAM_CEILING,
  GC_SCRAPE_JOB,
  MC_SCRAPE_JOB,
  MH_SCRAPE_JOB,
  type MissingSenderDiagnosis,
} from './s1Diagnostic.js';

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
// Story 2 S1 diagnostic — MH egress admission (server-side, independent of the
// client metrics pipe). Names and classification: `./s1Diagnostic`.
// ============================================================================

const MH_REJECTED_SUM_PROMQL = `sum by (instance) (${MH_ADMISSION_TOTAL}{outcome="${MH_ADMISSION_REJECTED_OUTCOME}"})`;
const MH_RATIO_PROMQL = `max by (instance) (${MH_ADMISSION_REJECTION_RATIO})`;
const MH_CEILING_PROMQL = `max by (instance) (${MH_EGRESS_STREAM_CEILING})`;
const MH_EDGES_PROMQL = `max by (instance) (${MH_EGRESS_EDGES})`;
const MH_UP_PROMQL = `max by (instance) (up{job="${MH_SCRAPE_JOB}"})`;

/**
 * Per-MH-instance stream-ceiling rejection counter. Take this BEFORE a
 * multi-party scenario's first join and hand it to {@link diagnoseMissingSender}:
 * a baseline taken after the joins would hide the very rejection it looks for.
 */
export async function mhAdmissionRejectionsByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(MH_REJECTED_SUM_PROMQL);
}

/**
 * The S1 diagnostic: call it when a receiver is missing an expected sender and
 * put the returned `report` in the failure message.
 *
 * Waits up to `settleMs` for an in-window rejection to reach Prometheus before
 * concluding anything else — a rejection that happened after MH's last scrape
 * would otherwise read as misrouting. The default is three scrapes of the
 * `mh-service` job (`scrape_interval: 5s` in
 * `infra/kubernetes/observability/prometheus.yml`). This is a bounded wait for
 * evidence, never a latency assertion.
 */
export async function diagnoseMissingSender(
  baselineRejected: InstanceCounters,
  what: string,
  { settleMs = 15_000, intervalMs = 2_000 }: { settleMs?: number; intervalMs?: number } = {},
): Promise<MissingSenderDiagnosis> {
  // The shared poll kernel; not converging is an ANSWER here (no rejection
  // arrived in the settle window), which the classifier words.
  const { last: currentRejected } = await pollConverge(
    () => promInstantByInstance(MH_REJECTED_SUM_PROMQL),
    (current) => anyInstanceExceedsBaseline(baselineRejected, current),
    settleMs,
    () => new Promise((resolveSleep) => setTimeout(resolveSleep, intervalMs)),
  );
  const [rejectionRatio, streamCeiling, egressEdges, scrapeUp] = await Promise.all([
    promInstantByInstance(MH_RATIO_PROMQL),
    promInstantByInstance(MH_CEILING_PROMQL),
    promInstantByInstance(MH_EDGES_PROMQL),
    promInstantByInstance(MH_UP_PROMQL),
  ]);
  return classifyMissingSender(what, {
    baselineRejected,
    currentRejected,
    rejectionRatio,
    streamCeiling,
    egressEdges,
    scrapeUp,
  });
}

// ============================================================================
// Story 3 C-C1 — VIDEO failure diagnostics (MH pending / keyframe events, MC
// video slot states). FLEET / POD-LEVEL, DIAGNOSTICS ONLY: never a
// per-participant assertion (that comes from the participant's own bus). Names
// from `docs/observability/metrics/{mh,mc}-service.md`; every PromQL string of
// the suite lives in this module (`failureDiagnostics.ts` only orchestrates).
// ============================================================================

const MH_EDGES_PENDING_PROMQL = 'max by (instance) (mh_media_edges_pending)';
const MH_EDGE_PENDING_OLDEST_PROMQL = 'max by (instance) (mh_media_edge_pending_oldest_seconds)';
const MH_KEYFRAME_REQUESTS_SENT_PROMQL =
  'sum by (instance, trigger) (mh_media_keyframe_requests_sent_total)';
const MH_KEYFRAME_WRITE_FAILURES_PROMQL =
  'sum by (instance) (mh_media_keyframe_request_write_failures_total)';
const MC_VIDEO_SLOT_STATES_PROMQL = `sum by (instance, slot_state) (mc_media_slot_states_total{media_kind="${MEDIA_KIND_VIDEO}", content_kind="${CONTENT_KIND_VIDEO}"})`;
const MC_UNREACHABLE_SENDERS_PROMQL = 'sum by (instance) (mc_media_unreachable_senders_total)';

/** One labelled diagnostic read: its name and the raw rows, formatted. */
export interface DiagnosticRead {
  readonly label: string;
  readonly value: string;
}

/**
 * Read every video diagnostic at once. NEVER THROWS: a failed read is reported
 * as its own text, so a broken Prometheus can never replace the original
 * assertion failure this dump decorates.
 */
export async function videoDiagnosticReads(): Promise<readonly DiagnosticRead[]> {
  const reads: ReadonlyArray<readonly [string, string, readonly string[]]> = [
    ['MH pending edges (a missing keyframe event if > 0 and stuck)', MH_EDGES_PENDING_PROMQL, []],
    ['MH oldest pending edge age, s', MH_EDGE_PENDING_OLDEST_PROMQL, []],
    ['MH keyframe requests sent, by trigger', MH_KEYFRAME_REQUESTS_SENT_PROMQL, ['trigger']],
    ['MH keyframe request write failures', MH_KEYFRAME_WRITE_FAILURES_PROMQL, []],
    ['MC video slot states conveyed, by state', MC_VIDEO_SLOT_STATES_PROMQL, ['slot_state']],
    ['MC unreachable senders named', MC_UNREACHABLE_SENDERS_PROMQL, []],
  ];
  return Promise.all(
    reads.map(async ([label, query, by]) => {
      try {
        const rows = await promInstantRows(query);
        const value =
          rows.length === 0
            ? '(empty)'
            : rows
                .map((r) => {
                  const key = [
                    r.metric?.['instance'] ?? '?',
                    ...by.map((k) => r.metric?.[k] ?? '?'),
                  ];
                  return `${key.join('/')}=${r.value?.[1] ?? '?'}`;
                })
                .join(', ');
        return { label, value };
      } catch (err) {
        return { label, value: `READ FAILED: ${err instanceof Error ? err.message : String(err)}` };
      }
    }),
  );
}

// ============================================================================
// Story 2 R-27 / story 3 R-29 — CLIENT series: presence and label shape.
//
// WHAT THESE PROVE: THIS RUN's export pipe (SDK -> GC proxy -> collector ->
// Prometheus) stored a series under the EXACT name (`_total` survival)
// carrying the kind labels, and stored none that lacks one.
//
// THE POSITIVE CONTROL IS THE RUN'S ORGANIZATION, plus the app's own version.
// Every selector carries `org_id="<org>"`, where <org> is the `org_id` claim
// of the spec's own members' access tokens (`clientMetricNames.ts:runOrgIdOf`).
// GC stamps that label server-side from the exporter's authenticated claim
// and Layer 7 provisions a fresh organization per run, so a series these reads
// find was exported in THIS run, through the pipe THIS run deployed — not by
// an earlier run whose series the collector (`metric_expiration`) or
// Prometheus still holds. A bare selector could pass on such a leftover.
// Every selector also carries `client_version="<this app's version>"`
// (`APP_CLIENT_VERSION`): the Rust env-tests of the same Layer-7 run share the
// org and post `dt_client_*` series through the same GC proxy
// (`crates/env-tests/tests/31_gc_telemetry.rs`), always under their own
// `client_version` markers, which this matcher excludes.
//
// WHAT THEY DO NOT PROVE (the bound of the claim): which SPEC of this run
// exported the series. Client series carry no participant, meeting or page
// label (R-28), and `client_version` is the compile-time `__SDK_VERSION__`
// (`packages/sdk-core/src/session/MeetingSession.ts`), the same for every
// page, with no runtime hook a page could set. So an earlier spec of the SAME
// run (same tree, same pipe, same org) can have stored the series. What THIS meeting's clients counted
// is asserted on each participant's own E2E bus (`receiveEvidence.ts`).
// A hand-set, REUSED `E2E_ORG_SUBDOMAIN` weakens the control to "any run in
// that organization" (README, "Environment knobs").
//
// Nothing here compares a value, takes a baseline or waits for a rise.
//
// ORDER (so the absence check is bounded by something that arrives): the spec
// forces every member's export and waits for Prometheus to have SAMPLED the
// collector twice after it (`fixtures.ts:flushTelemetryAndAwaitScrape`), and
// only then are the selectors read, once, without polling.
// ============================================================================

const kinds = (media: string, content: string): string =>
  `media_kind="${media}", content_kind="${content}"`;

/** Which stored client series a presence read is about. */
export type ClientSeries = 'sent' | 'received' | 'received_audio' | 'received_video' | 'sent_video';

// The stored series themselves (no aggregation): name + extra matchers; the
// run matcher is added to EVERY one by `runSelector`.
const CLIENT_SERIES: Record<ClientSeries, readonly [name: string, matchers: string]> = {
  sent: [SEND_COUNTER, ''],
  received: [RECEIVED_COUNTER, ''],
  // BOTH kind labels (`content_kind` co-carried since 2026-10-26): all three
  // hops carried both (SDK emission, GC datapoint tier, collector keep_keys +
  // exact value rules).
  received_audio: [RECEIVED_COUNTER, kinds(MEDIA_KIND_AUDIO, CONTENT_KIND_AUDIO)],
  received_video: [RECEIVED_COUNTER, kinds(MEDIA_KIND_VIDEO, CONTENT_KIND_VIDEO)],
  sent_video: [SEND_COUNTER, kinds(MEDIA_KIND_VIDEO, CONTENT_KIND_VIDEO)],
};

/**
 * The `client_version` the app under test exports: the dev server's
 * `__SDK_VERSION__`, which `vite.config.ts` reads from this package's
 * `package.json` — read here from the same file, never retyped. Held to the
 * collector's own shape rule for the label (`collector.yaml`: anything else is
 * stored as `invalid`), which also keeps it safe inside a PromQL string.
 */
const APP_CLIENT_VERSION: string = (() => {
  const file = fileURLToPath(new URL('../package.json', import.meta.url));
  const version: unknown = (JSON.parse(readFileSync(file, 'utf8')) as { version?: unknown })
    .version;
  if (typeof version !== 'string' || !/^[0-9A-Za-z.+-]{1,64}$/.test(version)) {
    throw new Error(
      `${file}: "version" (${JSON.stringify(version)}) is not a client_version the collector ` +
        'stores verbatim (^[0-9A-Za-z.+-]{1,64}$): the client-series read-back cannot select on it',
    );
  }
  return version;
})();

/**
 * `name{<matchers>, client_version="<app>", org_id="<runOrgId>"}`: the series
 * THIS RUN's app exported, only. `runOrgId` comes from `runOrgIdOf` (a
 * canonical UUID, so it cannot break the PromQL string).
 */
const runSelector = (name: string, matchers: string, runOrgId: string): string =>
  `${name}{${matchers === '' ? '' : `${matchers}, `}` +
  `client_version="${APP_CLIENT_VERSION}", ${CLIENT_RUN_LABEL}="${runOrgId}"}`;

// `=""` matches a series WITHOUT the label: one missing EITHER kind label.
const receivedKindlessSelector = (runOrgId: string): string =>
  `${runSelector(RECEIVED_COUNTER, 'media_kind=""', runOrgId)} or ` +
  runSelector(RECEIVED_COUNTER, 'content_kind=""', runOrgId);

// `timestamp()` of the bare selector, filtered by `and`: `timestamp(up == 1)`
// would answer the EVALUATION time (a comparison's result is a new sample), so
// every read would look like a fresh scrape.
const COLLECTOR_UP = `up{job="${COLLECTOR_SCRAPE_JOB}"}`;
const COLLECTOR_SCRAPE_TIMESTAMP_PROMQL = `max by (instance) (timestamp(${COLLECTOR_UP}) and ${COLLECTOR_UP} == 1)`;

/**
 * When Prometheus last SAMPLED each up collector instance (unix seconds).
 * Scrape health only — no client series is read. The wait built on it is
 * `fixtures.ts:flushTelemetryAndAwaitScrape`.
 */
export async function collectorScrapeTimestampByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(COLLECTOR_SCRAPE_TIMESTAMP_PROMQL);
}

const describeSeries = (rows: readonly PromResultRow[]): string =>
  rows.length === 0
    ? '(none)'
    : rows
        .map((r) => JSON.stringify(r.metric ?? {}))
        .slice(0, 8)
        .join(' ');

/**
 * Throw unless a series matching `which` — the EXACT exported name with its
 * kind labels — is stored FOR THIS RUN (`runOrgId`: `runOrgIdOf` of the spec's
 * own members' tokens). ONE read (after
 * `fixtures.ts:flushTelemetryAndAwaitScrape`); presence only, no value is
 * looked at. The failure says whether the name is stored for ANOTHER
 * organization (the pipe works; this run's export or GC's stamp did not) or
 * for none.
 */
export async function expectClientSeriesStored(
  which: ClientSeries,
  runOrgId: string,
  why: string,
): Promise<void> {
  const [name, matchers] = CLIENT_SERIES[which];
  const selector = runSelector(name, matchers, runOrgId);
  const rows = await promInstantRows(selector);
  if (rows.length > 0) return;
  // DIAGNOSTIC only (never a pass condition): the same series for any org.
  const anyOrg = matchers === '' ? name : `${name}{${matchers}}`;
  const elsewhere = await promInstantRows(anyOrg).then(
    (r) =>
      r.length === 0
        ? 'No organization has such a series either: nothing with this name and label set is stored at all.'
        : `${r.length} such series ARE stored under other ${CLIENT_RUN_LABEL} / client_version ` +
          `values (${describeSeries(r)}), so the pipe stores this shape — THIS run's app export ` +
          `did not arrive, GC stamped a different ${CLIENT_RUN_LABEL}, or the dev server is not ` +
          `this tree's build (client_version).`,
    (err: unknown) =>
      `(diagnostic read failed: ${err instanceof Error ? err.message : String(err)})`,
  );
  throw new Error(
    `client-series-absent: no series matches \`${selector}\`. ${why} ${elsewhere} Check the SDK ` +
      `export (flushMetrics), GC's /api/v1/telemetry proxy (MEDIA_DATAPOINT_EXTRA, stamp_org_id), ` +
      `the collector's name filter, keep_keys and value rules, its Prometheus exporter ` +
      `(add_metric_suffixes) and its scrape job.`,
  );
}

/**
 * Throw if ANY received-frames series of THIS RUN (`runOrgId`) is stored
 * WITHOUT `media_kind` or WITHOUT `content_kind`. ONE read, after
 * `flushTelemetryAndAwaitScrape` and after a kinded sibling of the same run
 * was found stored — so the pipe demonstrably carried this run's data when
 * "none" is concluded.
 */
export async function expectNoKindlessReceivedSeries(runOrgId: string, why: string): Promise<void> {
  const selector = receivedKindlessSelector(runOrgId);
  const rows = await promInstantRows(selector);
  if (rows.length > 0) {
    throw new Error(
      `client-series-kindless: ${rows.length} series match \`${selector}\`: ` +
        `${describeSeries(rows)}. ${why}`,
    );
  }
}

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

const MH_UP_TIMESTAMP_PROMQL = `max by (instance) (timestamp(up{job="${MH_SCRAPE_JOB}"}))`;

/**
 * When each MH instance's `up` sample was TAKEN (unix seconds; twin of Rust
 * `mh_pool::MH_UP_TIMESTAMP_PROMQL`): the freshness half of the post-restart
 * scrape wait — an in-place restart keeps the pod IP, so `up == 1` alone may be
 * the pre-restart incarnation's sample.
 */
export async function mhScrapeTimestampByInstance(): Promise<InstanceCounters> {
  return promInstantByInstance(MH_UP_TIMESTAMP_PROMQL);
}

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
