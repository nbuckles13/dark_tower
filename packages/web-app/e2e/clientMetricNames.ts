// File: packages/web-app/e2e/clientMetricNames.ts
//
// THE shared asserted-name constants for the client metrics the browser suite
// checks against the alert rule Prometheus LOADED (story 2 R-27). Owned by
// observability (the names and the alert they feed).
//
// No `./env` import, so node-tier vitest can load this module without the E2E
// environment. PromQL built from these names lives ONLY in `mcMetrics.ts` (the
// suite's one PromQL home); specs and fixtures never spell a `dt_client_*` name.
//
// The suite reads NO client series back from Prometheus (operator ruling,
// 2026-11-28): the emitted names and kind labels are an sdk-core unit test, and
// the pipe that stores them is `crates/env-tests/tests/31_gc_telemetry.rs`.
//
// DRIFT: `tests/clientMetricNames.test.ts` ties these to BOTH ends — the committed
// alert rule's expression (`infra/docker/prometheus/rules/mc-alerts.yaml`) and the
// emitter's literals (`packages/sdk-core/src/media/setup/mediaMetrics.ts`) —
// fail-closed. `multi-party-hear.spec.ts` ties them to the rule Prometheus LOADED.

/** The alert whose LOADED selector the R-27 exactness check reads. */
export const MISSING_KEY_MATERIAL_ALERT = 'MCMediaMissingKeyMaterial';

/**
 * The grouping labels EVERY `sum` in that alert's expression carries (story 3
 * OBS-B: the rule is per kind — numerator, denominator AND non-zero guard; both
 * kind labels since 2026-10-26, as `sumGroupingsIn` reports them). An
 * ungrouped guard under `and` would match no label set and silently kill the
 * rule, so the drift test requires all three.
 */
export const MISSING_KEY_MATERIAL_GROUPING = 'media_kind,content_kind';

/** How many `sum` aggregations that alert's expression has (numerator, denominator, guard). */
export const MISSING_KEY_MATERIAL_SUM_COUNT = 3;

/** Every `dt_client_*` name that alert's expression selects. Set-equal to the rule. */
export const MISSING_KEY_MATERIAL_SELECTED_NAMES = [
  'dt_client_media_frames_dropped_total',
  'dt_client_media_frames_received_total',
] as const;

/**
 * Pull every `dt_client_*` metric name out of a PromQL expression. Shared by the
 * static drift guard (the committed rule) and the live check (the LOADED
 * rule), so both compare the same way.
 */
export function clientNamesIn(expr: string): Set<string> {
  return new Set(expr.match(/dt_client_[a-z0-9_]+/g) ?? []);
}

/** The `reason=~"a|b|c"` alternation tokens in an expression (empty when absent). */
export function reasonAlternationIn(expr: string): string[] {
  const match = /reason=~"([^"]*)"/.exec(expr);
  return match?.[1] ? match[1].split('|').filter((t) => t !== '') : [];
}

/**
 * The grouping clause of every `sum` aggregation in a PromQL expression, in
 * order, whitespace removed: `'media_kind,content_kind'` for
 * `sum by (media_kind, content_kind) (`, `''` for a bare `sum(`.
 * A `sum` with any other modifier shape (e.g. `sum without (...)`) is reported as
 * the placeholder `'<unrecognised sum shape>'`, so the caller's equality check
 * fails loudly rather than skipping it.
 */
export function sumGroupingsIn(expr: string): string[] {
  const out: string[] = [];
  const re = /\bsum\s*(by\s*\(([^)]*)\)\s*)?\(/g;
  for (let m = re.exec(expr); m !== null; m = re.exec(expr)) {
    out.push(m[1] === undefined ? '' : (m[2] ?? '').replace(/\s+/g, ''));
  }
  const total = expr.match(/\bsum\b/g)?.length ?? 0;
  for (let i = out.length; i < total; i += 1) out.push('<unrecognised sum shape>');
  return out;
}
