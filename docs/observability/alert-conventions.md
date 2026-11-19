# Alert Conventions

Conventions for authoring Prometheus alert rules under ADR-0031.

This document covers: severity taxonomy, threshold patterns, burn-rate
shapes, `for:` conventions, annotation hygiene, and the reviewer PR checklist.

Ownership: service specialists own per-service `<svc>-alerts.yaml` files;
observability owns this document and the guard that enforces it.

**Authoritative ADRs**:
- [ADR-0011](../decisions/adr-0011-observability-framework.md) — SLO framework, error budget burn-rate thresholds.
- [ADR-0029](../decisions/adr-0029-dashboard-metric-presentation.md) — metric-type → presentation semantics (counter/gauge/histogram).
- [ADR-0031](../decisions/adr-0031-service-owned-dashboards-alerts.md) — service-owned alert authorship, this doc, the guard.

**Machine enforcement**: `scripts/guards/simple/validate-alert-rules.sh`
runs on every CI pipeline. Rules in this document are tagged
`[guard-enforced]` or `[reviewer-only]`; see the rule index at the end
of this document for the full enforcement matrix.

**Worked exemplar** (recommended reading before authoring your first
alert file): [`docs/devloop-outputs/2026-04-17-adr-0031-mh-alerts-exemplar/main.md`](../devloop-outputs/2026-04-17-adr-0031-mh-alerts-exemplar/main.md)
captures the paired authoring of `mh-alerts.yaml` end-to-end — severity-
taxonomy debates, metric-choice discipline, threshold provenance
honesty, and the latent bugs the exemplar-first rollout surfaced. Shows
what the review conversation actually looks like, beyond what this
document specifies.

---

## Severity Taxonomy

Three severity values, each with a distinct routing contract in Alertmanager.
**Classify according to user impact, not technical scary-ness.**

### `page` — **user-visible impact now, or SLO burn** `[guard-enforced value]`

Fires when users are experiencing, or are about to experience, a failure
of the service's advertised contract. Pages oncall immediately (PagerDuty +
Slack incident channel).

Anchor examples:
- `GCDown` — whole GC service unreachable; no meetings can be joined or created.
- `GCHighErrorRate` — 1% error SLO violation; availability target at risk.
- `GCDatabaseDown` — 50% DB error rate; all GC operations failing.
- `MCDown` — MC service unreachable; active meetings affected.
- `MCActorPanic` — an actor task panicked; the meeting or connection it owned is gone.

### `warning` — **degraded but contained, or approaching limits** `[guard-enforced value]`

Fires when the system is degraded or trending toward trouble, but users are
not yet seeing a contract failure. Routes to Slack (non-paging). Investigate
during business hours.

Anchor examples:
- `GCHighMemory` — 85% memory utilization; OOM risk but no user impact yet.
- `GCDatabaseSlow` — p99 query latency > 50ms; may cascade to SLO but hasn't.
- `MCFleetAdmissionSaturation` — fleet live meetings/participants above 80% of the configured admission caps; add capacity before every MC refuses.
- `MCPodRestartingFrequently` — service instability signal; not yet outage.

**"Ticket tier" is `warning`.** Story and task text sometimes says "ticket-tier alert" (for example
the story-2 client tripwires). No `ticket` severity exists, and the guard rejects one: ticket tier
means `severity: warning` (Slack, business hours). Do not invent `severity: ticket`.

### `info` — **awareness / trend / leading indicator** `[guard-enforced value]`

Fires when the system exhibits a condition worth tracking but requiring no
human response. No notification; surfaced in dashboards and alert history
only.

Common pattern: a service emits an `info` alert as a **leading indicator** for
a SLO-guarding `page` alert, so that dashboards show the early-warning signal
without paging.

Anchor examples:
- `GCHighJoinLatency` — p95 join latency > 2s. The aggregate `GCHighLatency`
  `page` alert covers SLO at 200ms; this surfaces join-path degradation for
  observability.
- `MCHighJoinLatency` — analogous leading indicator for MC session joins.

### Alert naming for client-origin series `[reviewer-only]`

Rules live in the file of the service whose **remedy** they route to (ADR-0031), so a
`dt_client_*` series can be alerted from more than one file. The name prefix says which case it is:

- **`MC…` / `MH…` / `GC…`** — the series is server-side, or it is the long-standing client-counter
  rule `MCMediaMissingKeyMaterial` (it predates this convention and is not renamed).
- **`MCClient…` (or `MHClient…`)** — a **client-origin series whose remedy is that server**, in that
  server's rule file (`MCClientKekConflictingKey`, `MCClientRosterKeyRebind`).
- **`Client…`** — a client-origin series whose remedy is the **SDK itself**, in
  `infra/docker/prometheus/rules/client-alerts.yaml` (`ClientKekRetentionViolation`).

**Lazily created client counters alert on PRESENCE, not `increase()`.** The SDK exports a counter
only in an interval where it was recorded, so a lazily created client counter (every arm) first appears in
Prometheus already at ≥ 1, and `increase()` never sees that first event. Use `sum(X{…}) > 0` with
`for: 1m`, and state the clearing behaviour (the collector's `metric_expiration`) in the rule
comment. `dt-guard client-metrics-export` (`tripwire_rate_wrapped`) enforces the shape for the
enumerated tripwire counters.

### Severity classification decision tree

Use this when you're not sure which severity applies:

1. Does this mean a **user** (not oncall, not SRE) sees or will imminently see
   a failure, error, or SLO breach? → `page`.
2. Is the system **degrading** (resource pressure, rising error rate, increasing
   latency) but not yet breaking user contracts? → `warning`.
3. Is this a **trend signal** worth tracking without action, or a leading
   indicator already covered by a `page` alert? → `info`.

### Never put identifiers in severity routing labels `[reviewer-only]`

The `severity` label is a routing dimension, not a metadata field. Keep its
value in `{page, warning, info}`. Companion labels like `team`, `service`,
`component` may appear but should carry **abstract roles** (`team:
service-owner`, `service: gc-service`), never concrete oncall identities
(e.g. `team: auth-controller-prod-oncall`). Concrete team/pager names belong
in Alertmanager routing config, not rule labels — changing the team roster
shouldn't require editing alert rules.

### Severity bumping (Alertmanager concern, not rule concern) `[reviewer-only]`

Severity bumping — where a `warning` alert automatically escalates to `page`
after a prolonged firing window — is an **Alertmanager routing-config
concern**, not a rule-side concern. Do not encode bumping behavior in PromQL
expressions or `for:` durations.

See [`docs/observability/alerts.md` §Alert Fatigue Prevention](./alerts.md)
for the current bumping policy. Changes to bumping land in Alertmanager
config, not in `<svc>-alerts.yaml`.

---

## Threshold Patterns `[reviewer-only]`

The canonical alert-rule shape is:

```
<condition> for <duration>
```

- `<condition>` — a PromQL expression that evaluates to a non-empty vector
  when the alert should fire.
- `for <duration>` — minimum time the condition must remain true before the
  alert transitions from `pending` to `firing`. Suppresses single-scrape
  flaps.

### How to pick a threshold

- **SLO-derived**: threshold = SLO value (e.g., error rate above 1% when the
  SLO is 99%). Match the evaluation window to the SLO window.
- **Baseline-derived**: threshold = N× typical observed value; requires
  baseline data. Use P95 or P99 of the historical series as the reference.
- **Hard-limit-derived**: threshold = fraction of a resource cap (e.g., 85%
  memory). Set below the breaking point to give intervention time.

### Anti-patterns (avoid these)

- **Single-scrape trigger** — `expr` without `for:` or with `for: 0s` AND no
  expr-window smoothing. Fires on every transient spike. Use `for: >= 30s`
  (guard-enforced floor) or a rate/increase/sum_over_time window ≥ 30s in
  the `expr` that already provides smoothing — the guard accepts either.
- **Threshold exactly at SLO** — when error rate is sometimes at SLO and
  sometimes above, alert pages on noise. Use a burn-rate alert (see next
  section) that accounts for budget consumption, not instantaneous crossings.
- **Cardinality explosion** — alerts grouped by high-cardinality labels
  (`user_id`, `meeting_code`) produce one alert per label combination. Keep
  alert-expr labels to low-cardinality dimensions (`service`, `component`,
  `pod`).

---

## Non-Zero-Denominator Guard `[reviewer-only]`

Ratio alerts in this tree carry a trailing conjunct asserting the denominator is non-zero:

```
(
  sum(rate(<svc>_<thing>_total{status="failure"}[5m]))
  /
  sum(rate(<svc>_<thing>_total[5m]))
) > 0.05
and
sum(rate(<svc>_<thing>_total[5m])) > 0
```

The convention was established by copy-paste and documented nowhere until now, which is why the
template did not carry it and why the coverage below is uneven.

### The reason is NOT divide-by-zero

This is the part to get right, because the obvious justification is wrong and an author who believes
it will conclude the guard is decorative and drop it.

PromQL does not need protecting from a zero denominator here. With **no series**, `sum(rate(...))`
returns an empty vector and the division yields empty. With **flat series**, it is `0/0` = `NaN`, and
`NaN > threshold` is **false**. Neither case fires. Adding the guard to a plain
`errors_total / requests_total` ratio changes nothing about whether it fires.

### The reason IS the attempts-denominator inversion

The guard earns its place when the denominator is **attempts** — a sum such as
`forwarded + dropped` — rather than a pre-existing total.

Guarding on **one addend** instead of the sum inverts the alert:

```
# WRONG — silent in the everything-dropped case
(
  sum(rate(mh_media_datagrams_dropped_total[5m]))
  /
  (sum(rate(mh_media_datagrams_forwarded_total[5m])) + sum(rate(mh_media_datagrams_dropped_total[5m])))
) > 0.01
and
sum(rate(mh_media_datagrams_forwarded_total[5m])) > 0     # <-- guards the wrong series
```

If **everything** is being dropped, the forwarded rate is `0`, the guard evaluates false, and the
alert goes **silent at exactly the moment the failure is total**. The worse the outage, the quieter
the alert.

**Rule: the guard sits on the same expression that forms the denominator.**

```
# RIGHT — guard the attempts sum, not one addend
and
(sum(rate(mh_media_datagrams_forwarded_total[5m])) + sum(rate(mh_media_datagrams_dropped_total[5m]))) > 0
```

### What the guard is actually for

Given that NaN already suppresses the no-traffic case, the guard's value is:

- **Correctness for attempts denominators** (above) — the case where its absence, or its misplacement,
  is a real defect.
- **Making the no-traffic intent explicit**, so a reader knows silence-on-no-traffic was chosen rather
  than inherited from NaN semantics they may not know.

### Idioms that look like this guard but are not

Do **not** normalise these into the shape above — they are deliberately different, and "fixing" them
breaks the alerts:

| Shape | What it is |
|---|---|
| `and sum(rate(X[5m])) > 0.1` | A **rate floor**, not a zero guard — suppresses alerts on trivially small denominators. |
| `and sum(rate(X[15m] offset 1h)) > 0` | An **offset baseline** for silence detection: "traffic *used to* flow, and now does not." Removing the `offset` inverts its meaning. |
| `and on() (...)` | Vector matching, not a guard. |

### Current coverage

Re-derive rather than trust this list; the counts are a snapshot.

```
# the guard (multi-line YAML — a single-line grep for "and sum(rate" returns ZERO)
grep -rn -A2 '^\s*and\s*$' infra/docker/prometheus/rules/*.yaml | grep 'sum('
```

As of 2026-09-02 (line numbers verified against the tree **after** this changeset landed): the
command returns **15** lines — **11 live guards**, **1 template example**, and **3 look-alike idioms**.

Cited **by alert name**, not by line number: names are the stable identifier and are greppable, while
line numbers shift on any edit above them — as all eleven did inside this very changeset when an
unrelated comment block in `mh-alerts.yaml` grew.

| Kind | Alerts |
|---|---|
| **This guard** (11, live rules) | `MHHighJwtValidationFailures`, `MHGCHeartbeatFailureRate`, `MHHighWebTransportRejections`, `MHTokenRefreshFailures`, `MHMCNotificationFailures`, `MCHighJoinFailureRate`, `MCHighWebTransportRejections`, `MCHighJwtValidationFailures`, `GCMeetingCreationFailureRate`, `GCHighJoinFailureRate`, `GCTelemetryProxyHighRejectionRate` |
| Template example (not a live rule, not counted) | `<Svc>HighErrorRate` in `_template-service-alerts.yaml` |
| Rate floor — **not** this guard | `MCMediaConnectionAllFailed` (`> 0.1`) |
| Offset baselines — **not** this guard | `GCMeetingCreationStopped`, `GCTelemetryProxySilent` |

Two inline conjuncts are also neither: `MCLowConnectionCount` (a sanity conjunct,
`sum(mc_connections_active) < 1 and sum(mc_meetings_active) > 0`) and `GCTelemetryProxySilent`'s
`and on()` vector matching in its `absent_over_time` branch.

`_template-service-alerts.yaml` **now carries the guard** in its ratio example. It did not
previously, which is why the convention failed to propagate: the template is the copy-paste source
for every new service, so a new service inherited the unguarded shape by default. Its guard is an
example in a non-loaded file, not a live rule, and is not counted among the 11.

**The template is excluded twice over, by two different predicates answering two different
questions.** Read this before assuming either one implies the other:

- **`dt-guard` skips it** via the `_template-*.yaml` glob — answering *"which files must satisfy
  authoring conventions"*. The template is exempt because its placeholders (`<svc>`, `<operation>`)
  cannot satisfy them.
- **Prometheus does not load it**, because the `rule_files` glob is `rules/[a-z]*-alerts.yaml` —
  answering *"which files are evaluated"*. **The operative property is "does not begin with a
  lowercase letter", NOT "begins with `_`".** Those coincide for this one file and diverge for the
  next one added; a `Foo-alerts.yaml` would be lint-validated and never loaded.

Before the rule-loading fix, the second clause was **vacuously** true — no Prometheus in this tree
loaded any rule file, so nothing was excluded from anything. It is now true for a real reason, and a
reader cannot tell those two states apart from the sentence alone, which is why the predicate is
named here rather than asserted. The two exclusion sets coincide today and that coincidence is
**machine-checked bidirectionally**, failing on a difference in *either* direction — lint-but-never-load
(a rule file evaluating nowhere) and load-but-never-lint (a rule file evaluating with no
`runbook_url` resolution, no severity check, and **no annotation-hygiene secret scan**) are opposite
failures with opposite severities, so the guard names which one it found. The pattern is a guarded
mirror rather than a trusted one, after `crates/dt-guard/src/common/services.rs`.

What has **not** changed: no guard checks the template's own contents, so none will catch a future
regression there. That is why its header warns that edits to it must be reviewed as production rules.

**These ratio alerts do not carry the guard** and are not yet reconciled with this convention —
`GCHighErrorRate`, `GCErrorBudgetBurnRateCritical`, `GCErrorBudgetBurnRateWarning`,
`GCMCAssignmentFailures`, `GCTokenRefreshFailures`, `GCDatabaseDown`, `MCGCHeartbeatWarning`. All
have pre-existing totals as denominators, so NaN semantics cover them today and none is currently
misfiring; they are listed for consistency, and tracked in `docs/TODO.md`. The `*HighMemory` ratios
are **correctly** unguarded — a container memory *limit* denominator is never zero.

---

## Metric expiration vs the rate window `[guard-enforced: G5]`

**Same failure class as the non-zero-denominator guard above: an alert that goes
QUIET instead of red.** That is why it lives here and not in a config reference.

Series reaching Prometheus through the OTel collector's `prometheus` exporter are
dropped from `/metrics` after `metric_expiration` of no new datapoints. Two
relations bind that knob to the rules in this repo. Both are enforced from a single
parsed window by `dt-guard` (G5), which requires the keys to be **present** — a
renamed key at the next image bump goes red in the hands of the person doing the
bump, rather than passing as "no findings".

1. **`metric_expiration` MUST exceed the longest range-vector window over any
   `dt_client_*` selector in a loaded rule.** If the exporter drops a series
   mid-window because a client is merely slow, the denominator guard
   (`sum(rate(..._received_total[…])) > 0`) goes false and the alert **stops
   evaluating rather than firing** — a silent hole exactly where the alert is
   load-bearing.
2. **`delta_to_cumulative`'s `max_stale` MUST be >= `metric_expiration` PLUS that
   same longest window.** `>=` expiration alone is not sufficient. At equal clocks
   the two events race: the accumulator can forget while the exporter is still
   holding the old cumulative, so the next delta re-enters low. If that value
   *exceeds* the last exposed one while the old samples are still inside a `rate()`
   window, Prometheus sees no reset and **under-counts** silently. Adding the window
   guarantees every sample of the previously-exposed series has aged out before the
   accumulator can forget, so no window can span both values.

The values live in `infra/services/otel-collector/collector.yaml`; the windows live
in the rule files. **Neither number is restated here and the configmap must not
restate the derivation** — the reasoning is the durable part, the numbers are not.

---

## Threshold provenance: measure it, don't infer it from the name `[reviewer-only]`

`## How to pick a threshold` above asks for provenance. This names the way
provenance is usually missing, because in every case found so far the author was
being careful and still got it wrong.

**Ask: what does this read on a HEALTHY cluster — measured, not assumed?** Four
thresholds in one devloop were derived from what a metric is *called* rather than
from what it reads when nothing is wrong, and every one of them would have fired on
a working system and been muted within days:

- A **filter-processor drop counter** is healthy-**nonzero** at all times — discarding
  non-allowlisted metrics is the filter doing its job. Never alert on its absolute value.
- A **series-count floor** derived from a label cross-product fires *hardest when
  everything works*: OTel JS creates a series lazily per label set, so a cluster with
  zero drops legitimately has no drop-family series at all. Derive a floor from the
  **unconditionally-emitted** series only.
- A **series-count ceiling** sized for one tenant reds on every CI run, because
  `scripts/layer7.sh` provisions a fresh per-run organization and its series persist
  for a full `metric_expiration` after the run ends. Tolerate at least one window of
  overlap, and say that the overlap is a dev-cluster artefact of per-run provisioning
  rather than a production shape.
- A **capacity ratio** against a remembered limit. See below — this one is nastier.

**And measure it against the artifact as THIS COMMIT LEAVES IT.** A value that
co-changes in the same diff makes the current tree the *wrong oracle*: you read the
right file, get the right number, and are still wrong, because you read the
pre-change state of something this commit is changing. This survives the standard
"go and check" defence, which is exactly what makes it worth naming — nobody
believes they are writing from memory.

**A measurement recorded without naming what it was taken against becomes
unrecoverable the moment that configuration changes.** Collector RSS measured at
~196 MiB reads as ~38% of a 512Mi limit and as ~77% of a 256Mi one; record the
baseline, or the reason a limit was raised is lost from the tree the moment it is
raised. Where a threshold's inputs are not derivable from two in-tree artifacts, a
guard cannot recompute it and provenance is the only instrument left.

Operationally, the whole of the above reduces to one mechanical step that costs a
single file open: **before writing a threshold or a pointer, open the thing it
refers to.** Its absence produced every instance listed here. The taxonomy is not
what prevents the defect — that step is. What the taxonomy prevents is the *repair*
being wrong: widening a hedged count, rewording a stale warning, or leaving a
"pointer pending" placeholder are all plausible edits that a reviewer without it
would approve.

---

## Burn-Rate Alert Shapes `[reviewer-only]`

Burn-rate alerts fire when the SLO error budget is consuming faster than
the sustainable rate. They're preferred over threshold alerts for SLO-tied
conditions because they measure *budget impact* rather than *instantaneous
state*.

### Fast-burn (page severity)

Fires when error budget burns at >10× sustainable rate over a 1-hour window.
At that rate, the 30-day budget is exhausted in <3 days.

```promql
(
  sum(rate(<svc>_<operation>_errors_total[1h]))
  /
  sum(rate(<svc>_<operation>_total[1h]))
) / <slo_error_rate> > 10
```
- `for: 1h`
- `severity: page`

### Slow-burn (warning severity)

Fires when error budget burns at >5× sustainable rate over a 6-hour window.
At that rate, the 30-day budget is exhausted in <6 days — enough warning to
intervene before paging.

```promql
(
  sum(rate(<svc>_<operation>_errors_total[6h]))
  /
  sum(rate(<svc>_<operation>_total[6h]))
) / <slo_error_rate> > 5
```
- `for: 6h`
- `severity: warning`

> **Footnote on multi-window alerting**: The 10×/5× single-window shape above
> follows [ADR-0011](../decisions/adr-0011-observability-framework.md#initial-slo-targets).
> The Google SRE workbook's multi-window multi-burn-rate (MWMBR) approach
> uses fast-burn 14.4× on 5m/1h dual-window conditions and slow-burn 6× on
> 30m/6h dual-window conditions, which reduces false positives from spiky
> traffic. If this project adopts MWMBR, a supersession to ADR-0011 and an
> update to this section is required.

---

## `for:` Conventions

- **Floor: 30 seconds OR qualifying expr-window** `[guard-enforced]`. A rule
  passes the floor check if EITHER `for: >= 30s` OR the `expr` contains a
  `rate(...[W])`, `increase(...[W])`, or `sum_over_time(...[W])` call where
  `W >= 30s`. `for:` must still be **present and parseable** (e.g. `for: 0m`
  is allowed; omitting the field is not).
- **30s–1m**: outage detection on critical paths. Use for `Up == 0`–style
  alerts where detection speed matters and noise is low.
- **5m–10m**: steady-state SLO-derived thresholds. Most `warning` alerts
  land here.
- **1h+**: long-window burn-rate or trend alerts. Match to evaluation
  window.

Match the `for:` window to the `rate()` / `increase()` window in the `expr`
where applicable. A 5m `rate()` window with `for: 1h` means you need 1h of
sustained breach — rarely what you want.

### Two flap-suppression mechanisms `[reviewer-only]`

Prometheus alert rules have two independent mechanisms for suppressing
single-scrape flaps. Either one alone is enough; the guard accepts whichever
is present, as long as the smoothing window is ≥ 30s.

1. **`for:` window** — the rule stays `pending` until the expression has been
   truthy for the full `for:` duration. Best for **steady-state threshold
   alerts** where a brief spike above threshold shouldn't fire (e.g. CPU at
   80% for a single scrape is noise; 80% sustained for 5m is a signal).
2. **expr-window** — `rate(...[W])` / `increase(...[W])` / `sum_over_time(...[W])`
   already smooth across a window `W`. A short or zero `for:` with a
   ≥ 30s expr-window fires as soon as the smoothed condition is truthy.
   Best for **immediate-fire-on-first-truthy patterns** like panic
   detection, where any occurrence in the window is actionable and delaying
   the page by an extra `for:` cycle costs detection latency without
   reducing noise.
   - **`irate` is intentionally excluded**: `irate(...[W])` uses `W` only as a
     lookback bound to find the last two samples, not as a smoothing window,
     so `for: 0m + irate(foo[5m])` would still flap on a single-scrape
     transient. Use `rate` / `increase` / `sum_over_time` for exemption-eligible
     smoothing.

Prefer expr-window when: the metric is a counter whose *occurrence* is the
signal (panics, unrecoverable errors, fatal-event counters), and you want
the page to fire on the first truthy evaluation after the event lands.

Prefer `for:` window when: the metric is a gauge or ratio whose *level* is
the signal (CPU, memory, error-rate ratio), and brief excursions above
threshold shouldn't fire.

**Exemplar — MCActorPanic** (`infra/docker/prometheus/rules/mc-alerts.yaml`):

```yaml
- alert: MCActorPanic
  expr: increase(mc_actor_panics_total[5m]) > 0
  for: 0m
```

The 5m `increase()` window smooths the counter; `for: 0m` fires immediately
on the first truthy evaluation. The 30s floor is satisfied by the expr
window, not by `for:`.

### Exemption rule `[guard-enforced]`

The guard accepts a rule if:

1. `for:` is present and parseable as a Prometheus duration, AND
2. EITHER `for: >= 30s` OR the `expr` contains a
   `rate|increase|sum_over_time(...[W])` call with `W >= 30s`.

A rate/increase window of `[10s]` does NOT qualify — the typical scrape
interval is 15–30s, so a 10s window samples too few data points to provide
meaningful flap suppression. Keep the expr-window ≥ 30s (5m is the common
choice for panic/error-event alerts).

---

## Annotation Hygiene

Every alert rule MUST include three annotations. `impact` is strongly
recommended.

| Annotation | Required? | Purpose |
|---|---|---|
| `summary` | Yes `[reviewer-only]` | One line with `{{ $value \| ... }}` so oncall sees the triggering number. |
| `description` | Yes `[reviewer-only]` | 1–2 sentences explaining the what and why. May reference dashboards. |
| `impact` | Recommended `[reviewer-only]` | User/business consequence at 3am readability. |
| `runbook_url` | Yes `[guard-enforced]` | Repo-relative `docs/runbooks/<file>.md#<anchor>`. See below. |

### `runbook_url` format `[guard-enforced]`

Must be repo-relative, starting with `docs/runbooks/`. Must resolve to an
existing file. Absolute URLs (`http://`, `https://`, `//`, `file://`) are
rejected — this closes an exfil-on-click vector where an operator clicking
a tampered runbook URL is exited out of the repo into an attacker-controlled
destination.

The flat layout (`docs/runbooks/<file>.md`) is accepted. If a service
chooses to organize into a subdirectory (`docs/runbooks/<svc>/<file>.md`),
that is also accepted — the guard matches the prefix, not an exact pattern.

### Denylist (machine-scanned) `[guard-enforced]`

The guard rejects annotations containing:
- IPv4 addresses (RFC1918 and public both)
- Bearer tokens, `Authorization:` headers
- AWS access keys (`AKIA...`), `aws_secret_access_key=...` markers
- OpenAI / Stripe (`sk-...`, `pk-...`) keys
- GitHub PATs (`ghp_...`, `gho_...`)
- Slack tokens (`xox[baprs]-...`)
- JWTs (`eyJ...`)
- PEM private keys
- Internal DNS suffixes (`.svc.cluster.local`, `.internal`, `.amazonaws.com`)
- Prod/stage hostname fragments (`-prod-`, `-stage-`, `-prd-`, `-stg-`)

Allowed instead: **Go templating** via `{{ $labels.pod }}`,
`{{ $labels.service }}`, `{{ $value | humanizePercentage }}` — these
interpolate at fire time with already-collected label values and are the
sanctioned way to surface runtime state.

### Escape hatch `[reviewer-gated]`

When the hygiene heuristic produces a false positive, add:

```yaml
# guard:ignore(<reason>)
- alert: ...
```

immediately before the `- alert:` line, or on the same line. The reason is
mandatory. The escape hatch **scope is annotation hygiene only** — it does
not bypass severity, runbook, or `for:` checks.

Reviewers should scrutinize every new `guard:ignore` during PR review.

---

## Alert-Rule PR Checklist `[reviewer-only]`

At plan-approval time (per ADR-0031), the following cross-cutting reviewers
apply their lens.

### Observability reviewer

- [ ] Threshold plausibility vs stated SLO, not cargo-culted from another service.
- [ ] `expr` is cardinality-safe (no high-cardinality `by()` clauses).
- [ ] Counter metrics accessed via `rate()` / `increase()`; gauges via instant
  lookup; histograms via `histogram_quantile()` per [ADR-0029](../decisions/adr-0029-dashboard-metric-presentation.md).
- [ ] `for:` window matches the `rate()` / `increase()` window sensibly.
- [ ] Burn-rate alerts use the shape documented above; multipliers follow
  ADR-0011 (10×/5×).

### Operations reviewer

- [ ] Severity classification matches the taxonomy anchors. Would this
  actually warrant paging (for `page`)? Is the degradation contained
  (for `warning`)?
- [ ] `runbook_url` resolves to a real runbook section (not a stub).
- [ ] Runbook covers triage, mitigation, and escalation.
- [ ] Annotation text reads cleanly at 3am — no jargon unknown to rotation
  oncall.
- [ ] SLO budget impact estimated if the alert fires frequently.

### Security reviewer

- [ ] Hygiene guard pass clean. Any `# guard:ignore` has a good reason.
- [ ] No labels or annotations expose user-identifiable data.
- [ ] `runbook_url` is repo-relative (guard enforces this).

### Test reviewer

- [ ] `scripts/guards/run-guards.sh` passes.
- [ ] Reasoning for `for:` choice is clear (SLO-matched, flap-suppressing,
  etc.).

### Service-specialist cross-review (cross-service coordination)

When an alert rule observes a coordination boundary between services (e.g.
`mc_gc_heartbeats_total`, `mc_mh_sessions_total`), add the counterparty
service specialist as a required reviewer. The review-graph rule is:
alerts on `<svc>_<dep>_*` metrics require `<svc>` specialist (author) +
`<dep>` specialist (co-reviewer).

---

## Machine-Enforced vs Reviewer-Only Rule Index

| Rule | Enforcement |
|---|---|
| `runbook_url` annotation present | `[guard-enforced]` |
| `runbook_url` repo-relative | `[guard-enforced]` |
| `runbook_url` target exists | `[guard-enforced]` |
| `severity` label present | `[guard-enforced]` |
| `severity` value in allowed set | `[guard-enforced]` |
| `for:` present AND (`for:` ≥ 30s OR qualifying expr-window ≥ 30s) | `[guard-enforced]` |
| Annotation text free of secrets/hostnames | `[guard-enforced]` |
| `# guard:ignore(reason)` escape hatch | `[guard-enforced]` (parsed and honored) |
| Severity classification taxonomy | `[reviewer-only]` |
| Threshold plausibility vs SLO | `[reviewer-only]` |
| Burn-rate multiplier choice | `[reviewer-only]` (ADR-0011 authoritative) |
| `for:` window value choice (above 30s floor) | `[reviewer-only]` |
| `summary` / `description` / `impact` readability | `[reviewer-only]` |
| Severity bumping (Alertmanager config) | `[reviewer-only]` (not a rule concern) |
| Cross-service co-reviewer requirement | `[reviewer-only]` |
