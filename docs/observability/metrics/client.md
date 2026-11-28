# Client SDK Metrics Catalog

**Service**: Browser SDK (`@darktower/sdk-core`)
**Implementation**: `packages/sdk-core/src/telemetry/` (sinks, name guard, providers)
**Stored labels**: `job="otel-collector"`, `exported_job="darktower-sdk-core"` — the
SDK's `service.name` does **not** become `job`. Full shape in §Stored series shape.

> ## Scope
>
> This catalog covers the `dt_client_*` **join-flow** metrics (browser-client-join
> story, R-25) and the `dt_client_*` **media-path** metrics (ADR-0036 story 1).
> Buckets, SLOs, dashboards and alerts for the media path land with the
> observability and operations tasks of that story.
>
> **Both families are EMITTED.** The join-flow emission sites are in
> `MeetingSession` and `MediaTransport`; the media-path sites are the cached
> handles in `packages/sdk-core/src/media/setup/mediaMetrics.ts`. The
> declared-but-not-yet-emitted caveat this file used to carry applied to the
> scaffolding-only state before those tasks landed and no longer applies to
> anything below — a blanket not-yet-emitted banner over a file containing live
> counters is the kind of stale honesty note that makes an operator distrust the
> whole catalog.

All client SDK metrics follow ADR-0011 naming conventions with the `dt_client_`
prefix (ADR-0028 §9). They are emitted via the OTel JS `Meter` (production
`OtelMetricsSink`) and exported OTLP-HTTP/proto to the GC telemetry proxy
(`POST /api/v1/telemetry/v1/metrics`).

> ## WHICH METRICS IN THIS CATALOG ARE QUERYABLE — EVERY MEDIA-PATH METRIC, NO JOIN-FLOW METRIC, AND THE SPLIT IS DELIBERATE
>
> This block **replaces** a "not one metric here is queryable" notice. It was not
> deleted when the exporter landed, because deleting it would have left a catalog
> under a header implying every metric in it is queryable — the same
> overclaim-by-omission the original was written to prevent, inverted. (This
> header carries no count on purpose: a hand-maintained count drifted every time a
> series landed; the per-metric marker below is the one source.) Read the
> per-metric **`Exported:`** marker; it is authoritative and machine-checked
> **against the committed collector config** (`dt-guard client-metrics-export`
> asserts set-equality against the name allowlist in both directions, so a metric
> marked exported and absent from the collector, or vice versa, is a red build).
> **Nothing ties that green to the collector that is actually running.** The
> collector config is content-addressed (ADR-0038 §2), so APPLYING an edit rolls
> the pod; but an edit that was never applied (no deploy route from inside a
> devloop container yet, see `docs/TODO.md`) or a hand-edited live ConfigMap still
> leaves the running filter list behind the committed file with this guard green.
> A metric marked `Exported: yes` that is absent from Prometheus for that reason
> renders identically to "no browser is running" - the same ambiguity this block
> warns about below, reached by a different route. **So this marker means
> *catalogued as exported*, not *observed in Prometheus*.**
>
> **What else the same guard checks (story 2 task 16).** The export decision is
> forced for EVERY `dt_client_*` literal in non-test `packages/sdk-core/src`, not
> just `mediaMetrics.ts` — rule 4 walks the whole tree, so a name emitted from
> `media/MediaTransport.ts` or `session/MeetingSession.ts` without a heading and an
> `Exported:` marker here is a red build. Rule 2 (`dead_alert_reference`) fails the
> build if a loaded alert rule references a `dt_client_*` name that is not
> `Exported: yes`, or selects or groups on a label the collector's `keep_keys` does
> not keep — the exact way `MCMediaMissingKeyMaterial` once sat dead. Rule 1
> (`label_key_not_forwarded`) fails it if an `Exported: yes` name is emitted with a
> label key that GC does not forward or the collector does not keep. None of these
> ties the green to the RUNNING collector (above).
>
> **The media-path metrics marked `Exported: yes` ARE queryable.** The original 14 were verified end
> to end on the Kind stack from sdk-core's own built bundle through the GC proxy —
> not a synthetic payload. The six KEK-custody and decode-lane counters added by
> ADR-0036 story 2 task 7, and the capture-source gauge and the two receive-slot
> counters added by story 2 task 13, are exported by the same allowlist; that
> end-to-end read-back predates them. `MCMediaMissingKeyMaterial`'s full expression returned `0.286` against
> live data; it had never been able to match before.
>
> **The 3 remaining ADR-0028 join-flow metrics are deliberately NOT exported.** They are the
> only `dt_client_*` metrics carrying `meeting_id_hash`, and:
>
> > §11 grandfathers the label's presence on those metrics as emitted, not its
> > export into central Prometheus storage; the harm R1 bars is realised at the
> > stored series, not at emission.
>
> That sentence is the **test**, not just the outcome — apply it before adding
> any name to the allowlist. Stripping the hash and exporting anyway was
> considered and rejected: it would publish a series whose shape contradicts this
> catalog, which is worse than an absent one. Two independent controls keep the
> hash out of storage (the name allowlist, and the collector's `keep_keys`), and
> `{__name__=~"dt_client_.+",meeting_id_hash!=""}` returns empty on the live
> cluster.
>
> **Absence is no longer proof of a broken pipeline — and that is a real loss.**
> Before, an empty panel meant exactly one thing. Now it is ambiguous between
> "no drops occurred", "no browser connected recently", and "the pipeline broke".
> There is **no per-browser `up` signal and there structurally cannot be one** (a
> per-session `service.instance.id` is barred by ADR-0036 §11), so series presence
> is the *only* liveness signal for the client fleet. Discriminate with the
> three-step procedure in `docs/observability/dashboards.md` §Client SDK Media
> Path; do not guess from an empty panel.

---

## Stored series shape

What the SDK emits and what Prometheus stores are not the same label set. Observed
on the live cluster, not inferred:

| Stored label | Value | Why |
|---|---|---|
| `job` | `otel-collector` | the **scrape's** job. `honor_labels` is left at its default (false), so the scrape wins. |
| `instance` | the collector pod | **not a browser.** There is no per-browser instance and cannot be one (§11). |
| `exported_job` | `darktower-sdk-core` | the SDK's `service.name`, demoted by the `exported_` prefix. |
| `exported_instance` | *absent* | no `service.instance.id` exists. Its absence is the §11 decision, not an oversight. |
| `otel_scope_name`, `otel_scope_version` | scope identity | added by the **exporter**, downstream of `keep_keys` — which therefore cannot drop them and must not be expected to. |
| `client_version`, `org_id`, `key_custody` + one discriminator | see each entry | the only attributes surviving `keep_keys`. |

**Assert on the absence of `meeting_id_hash`, never on an exact label set.** The
`otel_scope_*` pair is version-dependent, so an exact-set assertion breaks on an
image bump for no real reason.

**No dashboard or alert selects on `job`, `instance` or `exported_job`** — every
`dt_client_*` expression uses a bare `sum()`/`max()`. Keep it that way; a job
selector added here would silently pin queries to one collector deployment.

### Timestamps are collector-arrival, not browser-event

Delta points are restamped with the collector's clock before accumulation (this
removes the misaligned-start-timestamp class outright rather than tuning around
it). Values are unaffected — a delta's value does not depend on its timestamps —
but **temporal attribution is arrival time**, which produces two spike-shaped
artefacts that are *not* bursts:

1. **Session teardown.** `flushMetrics()` forces pending deltas out off-cadence,
   so a session's residual counts land at one instant rather than spread across
   the session that produced them.
2. **A backgrounded tab.** Browsers throttle background timers; a resumed tab
   flushes accumulated deltas at resume. This one happens with nobody doing
   anything.

A collector outage therefore does not merely lose data, it **re-dates** whatever
the browsers buffered across it — the recovery spike is an artefact of the outage,
not a second incident.

### How long until a fresh series is queryable

Three terms, none restated here because all three are set elsewhere and would
drift: the SDK export interval (`DEFAULT_METRIC_EXPORT_INTERVAL_MS`,
`packages/sdk-core/src/telemetry/telemetryConfig.ts`), accumulation in the
collector, and the scrape interval of the `otel-collector` job
(`infra/kubernetes/observability/prometheus.yml`). The **shape** is
`export interval + accumulation + scrape interval`, and that shape survives any
configuration; a computed total would only ever have been true of one.
`flushMetrics()` collapses the first term, which is why a test that joins, tears
down, then polls is reliable where "join, then query" flakes.

---

## Naming convention (R-24, R-27)

- **Prefix**: every client application metric name MUST match the compiled
  guard regex `^dt_client_[a-z]([a-z0-9_]{0,52}[a-z0-9])?$` — a `dt_client_`
  prefix, a lowercase-letter first body char, `[a-z0-9_]` body, no trailing
  underscore, ≤ 64 chars total. This is enforced in **two** lockstepped places:
  1. **Runtime** — the sink boundary (`nameGuard.ts`): a non-compliant name
     **throws** in dev/test and **warns + drops** in prod.
  2. **CI (static)** — the `dt-guard` `ts-name-guard-dt-client` rule
     (`crates/dt-guard/src/ts_metric_naming.rs`). The runtime regex is copied
     VERBATIM from the compiled CI rule so a name that passes one passes the
     other (a regression test in `nameGuard.test.ts` locks this — note the
     `{0,53}` doc-form that appears elsewhere DIFFERS on a trailing underscore;
     the compiled `{0,52}…[a-z0-9]` form is authoritative).
- **Implicit labels — two sets, and the media-path set is not the join set.**
  - **Join-flow metrics** carry `client_version`, `meeting_id_hash`, `org_id`. This set is the **closed, enumerated ADR-0036 §11 exception**: it is grandfathered *as a set*, it is not extended, and nothing joins it.
  - **Media-path metrics** (`dt_client_media_*`, `dt_client_mh_*`, `dt_client_time_to_first_media_frame_ms` and `dt_client_time_to_first_mh_connected_ms`; the `media-path-prefixes` block in `docs/observability/label-taxonomy.md` §R4 is the definition) carry `client_version`, `org_id`, `key_custody=operator` — **and never a meeting, participant, or stream dimension, hashed or otherwise.** They are built by allow-list in `media/setup/mediaMetrics.ts`, never by spreading and pruning the join set.
  - **No metric, log field, span attribute, or sentence in this file may carry an end-to-end or zero-trust boolean** (ADR-0036 §11: the default deployment is neither).
  - **Enforcement in TypeScript is PARTIAL, and it is on the pipe, not at the call site.** `dt-guard client-metrics-export` (story 2 task 16) extracts the label keys of every emission of an `Exported: yes` name across non-test sdk-core and fails if a key is not forwarded by GC (`ALLOWLIST` ∪ `MEDIA_DATAPOINT_EXTRA`) and kept by the collector (`label_key_not_forwarded`), and fails if any forwarded or kept key is identity-shaped per the `identity-label-policy` block in `docs/observability/label-taxonomy.md` §R4 (`identity_key_forwarded`). So an identity key cannot reach STORAGE silently. What stays unenforced: a non-exported name's labels (the name filter drops the whole series, so the rule does not apply to it), and the SDK-side shape itself — `dt-guard`'s media-path deny is Rust-only and `ts_pii.rs` scans only `console.*`/`logger.*` call sites. The rules are in `docs/observability/label-taxonomy.md` R1-R4 — **read them before adding a label here**; they are not restated in this file, because a second home drifts.

  **The grandfathered set is FROZEN, and these are its members.** A category with
  no roster opens by analogy — the next author decides their metric is
  "join-flow enough" — so the list is enumerated and **it does not grow**:

  | Grandfathered member | What it observes |
  |---|---|
  | `dt_client_join_attempts_total` | one join attempt, at its outcome |
  | `dt_client_signaling_connection_total` | one signaling connection outcome |
  | `dt_client_time_to_signaling_ready_ms` | join → signaling ready |

  **The roster shrinks; it never grows.** Story 4 C2 (telemetry contract R-42) took
  two members OUT, `dt_client_mh_connection_total` and
  `dt_client_time_to_first_mh_connected_ms`. Both dropped `meeting_id_hash`, moved to
  the media-path label set and are now exported (their entries are under §MH
  connection lifecycle). Leaving is a deliberate roster edit with its own export
  decision. Re-entry is closed like any other addition.

  **The test is what a metric OBSERVES, not which directory it lives in.**
  Connect-lifecycle — once per connection, at setup, before any frame exists — is
  grandfathered. Media-carrying — per frame, per stream, or on the media data
  path — is under the bar. A directory-shaped rule fails in BOTH directions, and
  the failure that will actually happen is permitting a media counter someone
  places outside the media tree. Membership is decided by this roster, never by a
  file's location: `dt_client_mh_connection_total` was a member while it lived in
  `packages/sdk-core/src/media/MediaTransport.ts`, and it left by an explicit roster
  change (story 4 C2), not because of its directory.

  **The `time_to_first_*` histograms are not members, despite the resemblance to
  `dt_client_time_to_signaling_ready_ms`.** `dt_client_time_to_first_media_frame_ms`
  and (since story 4 C2) `dt_client_time_to_first_mh_connected_ms` are media-path
  series with no meeting dimension. The difference is what they observe and which label set they carry,
  not what they are called. See their entries.

- **Client-originated label conventions** (task #14 — the client ORIGINATES
  these; there is no server-side equivalent to mirror):
  - `meeting_id_hash` = **full SHA-256 over the `meetingId` UUID** (from
    `JoinMeetingResponse.meetingId`, NOT the low-entropy 12-char meeting CODE),
    hex-encoded, **truncated to 16 hex chars (64 bits)**. No salt (the UUID is
    122-bit). Computed via `crypto.subtle.digest('SHA-256', …)` (R-32: a digest,
    not randomness). The same digest is reused across all metrics (and the R-26
    logs, when wired) so logs↔metrics correlate.
    - **Pre-join-resolution sentinel** (task #14): the digest needs the `meetingId`
      UUID, which is only known AFTER the GC `joinMeeting` response. A join that
      fails BEFORE that point (`signup` / `gc_join` / `gc_create_token` stages) is
      emitted with the sentinel `meeting_id_hash="none"`. So `meeting_id_hash="none"`
      is the expected, bounded value for early-stage failures — not a bug or a
      cardinality leak (it is a single fixed series).
  - `org_id` = the org **UUID**, stamped server-side by GC from the authenticated
    `UserClaims.org_id`. **The payload value is never trusted** — GC overwrites it,
    so a client cannot label its telemetry with another tenant's identifier, and the
    value is bounded by construction rather than by assuming an honest client. That
    second property is the load-bearing one: the GC filter bounds attribute *keys*
    and never descends into *values*, so a client-chosen `org_id` would have been an
    unbounded series generator against shared Prometheus storage — an availability
    concern, not only an attribution one.
    - **This replaced the org subdomain**, and the caveat that used to sit here —
      "correlating client↔server metrics by org requires the subdomain→uuid
      mapping" — is now resolved rather than merely edited: client and server org
      dimensions occupy the **same identifier space** and join directly. Recorded
      rather than deleted so a reader of the old note can see where it went.
    - The cost, stated plainly: a UUID is not human-readable on a legend. No panel
      breaks out by org today, so nothing regressed. It was accepted because a value
      an operator can *trust* and *join* beats one they can read.
    - The change was free of migration cost only because **nothing had ever been
      exported** — no historical series existed under the old semantics. A
      label-value semantics change is normally expensive precisely because both
      coexist under one name. That window will not reopen.

---

## Join-flow metrics (R-25)

**Pre-existing label-key mismatch — harmless today, and why it will not stay silent.**
The SDK emits these metrics with BARE label keys — `status`, `failure_stage`,
`close_reason`, `retried` (`session/MeetingSession.ts`; `retried` since the
2026-11-12 join-window devloop) — while GC's telemetry filter `ALLOWLIST`
(`crates/gc-service/src/services/telemetry_filter.rs`) carries only the `dt.`-dotted
spellings (`dt.failure_stage`, `dt.close_reason`) and no
`status` or `retried` at all. So GC strips all four today. That is harmless ONLY because every
metric here is `Exported: no`: the collector's name allowlist drops the whole series
anyway. The day any of them is exported, `dt-guard client-metrics-export` rule 1
(`label_key_not_forwarded`) fires on the stripped key. Fix the spelling on one side
then, deliberately; do not widen `keep_keys` to make the finding go away. (The two MH
series that used to sit here left this section in story 4 C2. They no longer carry
`status` or `mh_index_bucket`, and GC no longer forwards `dt.mh_index_bucket`.)

### `dt_client_join_attempts_total`
- **Exported**: no — deliberately NOT exported. ADR-0036 §11 grandfathers `meeting_id_hash` on this metric AS EMITTED (browser-console log↔metric correlation); it does not grandfather exporting a per-meeting identifier into stored Prometheus series, which `docs/observability/label-taxonomy.md` R1 bars. Stripping the hash and exporting anyway would publish a series whose shape does not match this entry — a silently different metric.
- **Type**: Counter
- **Description**: Total client-side meeting-join attempts, by outcome and the
  stage a failure occurred at.
- **Labels**:
  - `status`: `success`, `failure`
  - `failure_stage`: `none` (on success), `signup`, `credential_invalid`,
    `gc_create_token`, `gc_join`, `mc_signaling_connect`, `mc_join_response`,
    `mh_connect`, `internal`
  - `retried`: `true`, `false` (join-window devloop, 2026-11-12). Whether this
    `join()` re-ran its GC join after MC refused it because the meeting ended or is
    ending (`NOT_FOUND` = `meeting_not_found`, `CONFLICT` = `teardown_in_progress`;
    `JOIN_RETRY` in `config/clientConfig.ts`, at most 4 attempts, equal jitter).
    Config-independent, two values.
- **Cardinality**: Low (one series per status × stage × retried, before implicit labels).
- **Still ONE emission per `join()` call**, whatever the number of attempts, so the
  success rate stays per user-level join. A join that succeeds after a retry is
  `{status=success, failure_stage=none, retried=true}`. One that exhausted its retries
  is `{status=failure, failure_stage=mc_join_response, retried=true}`.
- **Why a join is retried**: an MC meeting exists only while it has participants. A
  meeting nobody joins ends at MC's join window (`mc_meeting_join_window_seconds`), and
  GC's reuse path does not tell MC about a later GC join. A fresh GC join re-assigns the
  meeting once GC has processed MC's `NotifyMeetingEnded`.
- **What the retry does NOT cover (named residual)**: the budget covers a normal
  teardown plus GC's `NotifyMeetingEnded` processing, NOT MC's `TEARDOWN_MAX`
  (`teardown_fence_hold_max_seconds` on MC's startup line). A slow-MH release that
  outlasts it surfaces as `SignalingError(Conflict)` ("Meeting is restarting, please try
  again") for the caller to retry. A rising `{status=failure, retried=true}` share with a
  healthy MC points at a slow or unreachable MH (MC incident runbook Scenario 31).
- **Side effects on the sibling series**: `dt_client_signaling_connection_total` stays
  per signaling CONNECTION, so a retried join adds one `failure` there per rejected
  attempt. `dt_client_time_to_signaling_ready_ms` and the first-MH histogram stay
  measured from the start of `join()`, so they INCLUDE retry time (user-perceived
  latency).
- **Console**: one `[dt-join-retry]` line per retry, carrying the attempt number, the
  bounded code and the delay. It never carries a meeting id, token or URL.
- **Emission honesty** (task #14 — which stages the browser client actually
  emits):
  - `gc_create_token` is **RESERVED, never emitted by this client**. The browser
    issues a single `joinMeeting` POST; the token-mint and join happen server-side
    behind it, so the client cannot observe that sub-stage separately. It is kept
    in the catalog only for parity with the server-side join pipeline.
  - `credential_invalid` (task #58) is where **token-mode credential failures land**:
    either a caller-supplied `userToken` rejected locally by `validateUserToken`
    (malformed / control chars), or a **401** from GC's `joinMeeting`. Alert / dashboard
    authors: this is a **caller-input** failure — deterministic and caller-fixable — so
    it is deliberately NOT `internal` (the SDK-fault bucket). Treating it as an SDK
    fault would make `internal` non-actionable.
    - **Deliberately excluded — do not widen this to match a future code change**: a
      **403** is an authorization decision on a *valid, live* token (org meeting limit,
      insufficient permissions, external participants not allowed) and stays on
      `gc_join`; a **malformed meeting code** fails client-side in `validateMeetingCode`
      before any HTTP and also stays on `gc_join`. Both were routed here at first and
      corrected at Gate 3 — putting either in this bucket points oncall at auth for a
      quota breach or a user's typo.
  - `signup` is **unreachable on the token path**, which is the path the demo app uses.
    It covers only an AC `register`/`login` call failing, and `MeetingSession.join` with
    `{mode:'token'}` makes no AC call at all. A flatlining `signup` panel after task #58
    is the expected state, not an outage — do not alert on its absence. It remains live
    for the standalone-join path (`{mode:'login'|'register'}`), which no first-party app
    currently uses.
  - **Latency-histogram note**: a token-mode join is structurally faster than the
    pre-#58 flow — it skips an AC round-trip — so `dt_client_time_to_signaling_ready_ms`
    and `dt_client_time_to_first_mh_connected_ms` shifted downward once at rollout. No
    discriminator label was added: the demo moved wholesale to the token path, so there
    is no mixed population, and the shift is a one-time improvement rather than an
    ongoing bimodality. Re-evaluate if a first-party caller ever adopts the password
    path, which WOULD create two populations under one series.
  - `mc_signaling_connect` vs `mc_join_response` are **distinct**:
    `mc_signaling_connect` = the signaling channel never opened / no server response
    arrived — the LOCAL `SignalingErrorCode`s `Transport`, `Framing`, `Timeout`;
    `mc_join_response` = the channel opened but the server **rejected** the join via
    an `ErrorMessage` — every server-authored `SignalingErrorCode` (`Unauthorized`,
    `Forbidden`, `NotFound`, `Conflict`, `InternalError`, `CapacityExceeded`, …).
    The client splits on local-vs-server origin, so a server `UNAUTHORIZED`/`NOT_FOUND`
    is `mc_join_response`, while a connect timeout is `mc_signaling_connect`.
- **Usage**: client-side join success rate + failure-stage distribution
  (complements the server-side `gc_meeting_join_*` family — the client sees
  stages the server cannot, e.g. `mc_signaling_connect`, `mh_connect`).

### `dt_client_time_to_signaling_ready_ms`
- **Exported**: no — deliberately NOT exported. ADR-0036 §11 grandfathers `meeting_id_hash` on this metric AS EMITTED (browser-console log↔metric correlation); it does not grandfather exporting a per-meeting identifier into stored Prometheus series, which `docs/observability/label-taxonomy.md` R1 bars. Stripping the hash and exporting anyway would publish a series whose shape does not match this entry — a silently different metric.
- **Type**: Histogram
- **Description**: Wall-clock ms from `MeetingSession.join` to the MC
  `JoinResponse` being received (signaling readiness).
- **Labels**: implicit only.
- **Buckets**: TBD (deferred — full catalog).
- **Usage**: client-perceived time-to-signaling-ready; the join-latency SLI the
  server-side handler timing cannot capture (includes browser→MC RTT).

### `dt_client_signaling_connection_total`
- **Exported**: no — deliberately NOT exported. ADR-0036 §11 grandfathers `meeting_id_hash` on this metric AS EMITTED (browser-console log↔metric correlation); it does not grandfather exporting a per-meeting identifier into stored Prometheus series, which `docs/observability/label-taxonomy.md` R1 bars. Stripping the hash and exporting anyway would publish a series whose shape does not match this entry — a silently different metric.
- **Type**: Counter
- **Description**: Client signaling (browser→MC) connection outcomes.
- **Labels**:
  - `status`: `success`, `failure`
  - `close_reason`: **bounded enum** (NOT the raw close string — see below).
- **`close_reason` bounded value set** (cardinality + PII boundary): `normal`,
  `going_away`, `auth_failed`, `timeout`, `server_error`, `unknown`. The raw
  WebTransport / server close reason string is FREE-FORM (unbounded cardinality
  + a PII vector) and is **never** emitted as a label. The client normalizes a
  numeric close **code** into this enum via `normalizeCloseReason` (
  `packages/sdk-core/src/telemetry/closeReason.ts`); any unmapped code collapses
  to `unknown`.
- **Cardinality**: Low (2 statuses × 6 close reasons = 12, before implicit
  labels).
- **Emission + success-sentinel semantics** (task #14): emitted FACADE-DERIVED
  from `MeetingSession.join` off the `signaling.join()` resolve/reject (no
  telemetry plumbing into the shipped `SignalingClient`). On **success**,
  `close_reason` is the sentinel `normal` ("no abnormal close during join") — so
  the success×{auth_failed,timeout,…} cells are unreachable by design; dashboards
  should not read them as a gap. On **failure**, `close_reason` is mapped from the
  bounded `SignalingErrorCode` (`Unauthorized`/`Forbidden`→`auth_failed`,
  `Timeout`→`timeout`, `InternalError` and `ContractFault`→`server_error`, else
  `normalizeCloseReason(closeCode)`) — a `ContractFault` is the client closing
  on a malformed kind-keyed snapshot from MC (CONVENTIONS §6), a server error and
  never `normal`; a fault AFTER the join closes the connection but emits nothing
  here (this metric is join-scoped). The join-reject `SignalingError` usually
  carries no numeric `closeCode`, so the code-based mapping alone would collapse
  to `unknown`; the `SignalingErrorCode` mapping preserves the real signal on the
  common failure paths.

---

## Media-path label conventions (ADR-0036 §11)

**This catalog is the only home for which labels a media-path metric carries.** Any
change routes through here — never peer-to-peer between an emitter and a dashboard,
and never by editing a panel description to match a label somebody added. Nothing in
the tree compares a label key or a label value to anything: `dt-guard`'s
`application-metrics` and `dashboard-panels` validate metric **names** against code,
catalogs, dashboards and alerts, and `alert_rules.rs` pins an alert `expr`
byte-for-byte against its `alerts.md` entry, but **no guard reads a label roster**. A
roster written anywhere else decays silently and CI stays green.

Note the division of labour with `docs/observability/label-taxonomy.md`, because the
two are easy to conflate: a **shared label's** name, bounded value set, and the reason
it is bounded live in the taxonomy — it is the *first* home for a label that more than
one service emits. **Which labels a given metric carries** lives here. Neither is a
copy of the other.

### `media_kind` + `content_kind` — per-kind series carry both, session-level series neither (story 3 R-29; `content_kind` 2026-10-26)

What the labels are, their value sets (`media_kind`: `audio`, `video`; `content_kind`:
`main`, `screen`) and the projection from the wire `MediaKind` live in
`docs/observability/label-taxonomy.md` (the `media_kind` / `content_kind` rows and the
projection table). The SDK's one code home is `MEDIA_KIND_LABEL_PROJECTION`
(`packages/sdk-core/src/media/setup/mediaMetrics.ts`). Which client series carry them
lives here:

**2026-10-26 — series identity, not traffic.** `content_kind` is co-carried on EVERY
per-kind series (all or none: both come from one `projectMediaKind` call in
`mediaMetricLabels`, so no series can carry one without the other). Nothing publishes
screen share yet, so every client series reads `content_kind="main"`; a per-kind series'
identity gains a label, its counts do not change.

| Class | Label set | Series |
|---|---|---|
| **Per-kind** | `client_version`, `org_id`, `key_custody=operator`, **`media_kind`**, **`content_kind`** (+ own discriminator) | `frames_sent`, `send_dropped`, `send_queue_depth`, `frames_received`, `frames_accepted`, `frames_dropped`, `key_wrap_outcomes`, `downlink_gap_frames`, `downlink_reorder`, `undeclared_stream_id`, `decoder_errors`, `mute_transitions`, `decode_queue_dropped`, `receive_source_deficit`, `capture_failures`, `keyframe_requests_received`, `send_directive_kind_missing`, `keyframes_produced`, `send_groups_abandoned`, `send_groups_stopped`, `encode_queue_dropped`, `keyframe_min_interval_clamped`, `encoder_errors`, `send_directive_encoding_refused`, `recovery_requests_sent` (+`source`), `incoming_streams_refused`, `slot_unfulfilled_duration_ms`, `slots_unfulfilled`, `active_source_intervals`, `time_to_first_render_ms`, `slot_active_to_first_render_ms`, `resume_ms` (+`outcome`; story 4 C2) (all `dt_client_media_*`), and `dt_client_time_to_first_media_frame_ms` |
| **Kind-free (session-level)** | `client_version`, `org_id`, `key_custody=operator` (+ own discriminator), **no `media_kind` or `content_kind` key at all** | `dt_client_media_kek_updates_total`, `_kek_retention_violations_total`, `_kek_retention_anomalies_total`, `_kek_install_refusals_total`, `_kek_generations_retained_total`, `_roster_key_rebinds_total`, `dt_client_media_capture_source`, `_send_directive_header_version_refused_total`, `_keyframe_requests_unattributed_total`, `_mh_control_channel_ended_total`; and (story 4 C2) `dt_client_mh_connection_total`, `dt_client_mh_dial_duration_ms`, `dt_client_mh_disconnects_total`, `dt_client_mh_reconnect_duration_ms`, `dt_client_mh_non_member_refs_total`, `dt_client_time_to_first_mh_connected_ms` |

**Why the session-level series are kind-free.** A KEK arrival, a retention anomaly, an
install refusal, a retained generation and a roster rebind each happen ONCE per session
for every kind together; labelling them per kind would count one event twice.
`capture_source` is a build-time property of the bundle. A media-handler transport
(the `dt_client_mh_*` series and the first-MH histogram) carries every kind at once, so
a dial, a disconnect or a reconnect is one event, not one per kind. The split is by TYPE in the
SDK: per-kind series are methods of `MediaKindMetrics` (constructed with a kind), the
session series of `MediaSessionMetrics` (which takes no kind), so emitting either on the
wrong side does not compile.

**Video series appear only once video is DIRECTED.** Since story 3 C-A2 the video
handle exists from join, but constructing a handle emits nothing: video series are lazy
or zero-initialised at first direction (`keyframes_produced`, `send_groups_abandoned`),
and `send_directive_kind_missing` zero-inits for video at join only when video is
published. The stored video kind labels are proven by `crates/env-tests/tests/31_gc_telemetry.rs` (`test_client_frame_counters_keep_their_names_and_kind_labels`), not by a browser read-back. **Cardinality:** each per-kind series doubles (x2) once
video emits; `content_kind` adds no series today (one value per kind until screen share
ships, when video gains a `screen` series); a patched client can add a third value, `invalid`, via the collector's
exact rewrite (`collector.yaml` `delta_to_cumulative` figure).

**Pipeline.** GC admits both keys on datapoints only (`MEDIA_DATAPOINT_EXTRA`; stripped
on spans and exemplars); the collector keeps them (`keep_keys` group 2) and rewrites any
value other than exactly `audio`/`video` (resp. `main`/`screen`) to `invalid`, and a
datapoint carrying one kind key without the other (or one `invalid`) to `invalid` on both
(all or none at the store). **2026-10-26 rollout:** tabs still running a pre-2026-10-26
SDK (`media_kind` only) read `invalid`/`invalid` until reloaded — that is not a patched
client. Proven end
to end by `crates/env-tests/tests/31_gc_telemetry.rs` (value rules, and
`test_client_frame_counters_keep_their_names_and_kind_labels`: the sent and received frame
counters posted with `media_kind` AND `content_kind="main"` are stored with exactly those
labels and no kind-less twin), with the SDK's own emission pinned in
`packages/sdk-core/src/media/setup/__tests__/mediaMetrics.test.ts`.

### The transmit/receive convention

`direction` (`ingress` | `egress`) is carried **only where both directions exist on one
counter**. The convention itself — that it is pipeline-relative and never
participant-relative, why the `uplink`/`downlink` reading is barred, why it is admitted
on relay metrics at all, and the explicit statement that the acceptance **does not
generalise to the client's drop counter** — is stated once in
`docs/observability/label-taxonomy.md` §Permitted partner: `direction`. It is not
restated here, because a partial copy that dropped either of those last two clauses
would read as complete.

**Receive-only counters carry no `direction` label at all.** A direction label with one
possible value is a label that can only ever be wrong: it invites a selector that will
one day match nothing, and it implies a second direction that does not exist.

### What that means for the client SDK

**Identity dimensions: exactly two.** `client_version` and `org_id`. Nothing else — and
specifically **no meeting, participant or stream dimension, hashed or otherwise**
(ADR-0036 §11 R1).

Plus one **fixed non-identity** label: `key_custody=operator` (ADR-0036 §4). It is not a
dimension in the cardinality sense, having exactly one value by construction, and R-26
requires it. Per-kind series add the bounded non-identity **`media_kind`** (story 3) and
**`content_kind`** (co-carried since 2026-10-26); the media-path label set is therefore
*five* labels on a per-kind series and *three* on a session-level one; describing it as "only `client_version` and `org_id`" would be false
against the wire.

**Why a hash does not help, stated because it is the obvious-looking escape hatch.** A
hashed meeting id has **identical cardinality and identical per-meeting aggregation** to
a raw one. Both properties are exactly what R1 is about, so hashing buys nothing the
rule cares about and merely makes the violation harder to see in a label value.

**The concrete inertia risk.** `packages/sdk-core/src/media/events.ts` already threads
the join-flow implicit label set into the media module, so `meeting_id_hash` would
attach to every media metric **by default** if the media set were built by spreading the
join set and pruning it. It is not: the media set is built by **allow-list** in
`packages/sdk-core/src/media/setup/mediaMetrics.ts`. Stronger than a policy, the code
makes the leak **unrepresentable**: `mediaMetricLabels(identity: MediaMetricIdentity, kind: MediaKindLabel)`
takes two named strings (`clientVersion`, `orgId`) and a closed two-value union — there
is no `MetricLabels` bag at that boundary (the kind-free session bag is likewise an
object literal of the same named values), so `meeting_id_hash` is not *excluded* from the set, it is a value a
caller cannot pass even by mistake, because no parameter could carry it. That is a type,
not a filter: a filter (`pick(labels, [...])` over an ambient bag) is a control that has
to *notice*, and it fails open the moment a caller reaches the sink by a path that skips
it — the type signature has nothing to notice. Keep it that way: an allow-list fails
closed when a new label appears upstream, and a prune-list fails open. Until story 4 C2,
`MediaTransport`'s `#emitMetric` spread the join label set into
`dt_client_mh_connection_total`, which was then a grandfathered member. That spread and
`MediaTransportOptions.metricLabels` are deleted, and **no join-label spread remains in the
media tree**. Do not reintroduce one: a deletion-based helper would read as the local idiom
to a future refactor, and the catalog is what that refactor consults.

`meeting_id_hash` remains grandfathered for the ADR-0028 **join-flow** metrics as a
**closed set**: it is grandfathered *as a set*, it is not extended, and nothing joins it.

**No `direction` label on any client media metric.** `dt_client_media_frames_dropped_total`
is receive-only and `dt_client_media_send_dropped_total` is send-only — two single-direction
counters, not one bidirectional counter. `label-taxonomy.md`'s §Permitted partner:
`direction` names the client drop counter explicitly as outside its acceptance, so that
block must not be cited as precedent for adding one here.


---

## Media-path metrics (ADR-0036 §11)

Emitted from `packages/sdk-core/src/media/setup/mediaMetrics.ts`, which is the
ONLY file under `packages/sdk-core/src/media/**` permitted to name a media-path
metric — asserted by `media/__tests__/hotPathLayout.test.ts`. That test is the
call-site control; `dt-guard client-metrics-export` covers the pipe (label keys of
exported names, identity-shaped keys, and the export decision for every
`dt_client_*` literal in non-test sdk-core — see the block at the top of this file).

**Every metric in this section carries `client_version`, `org_id` and
`key_custody=operator`, plus `media_kind` and `content_kind` on the per-kind series (§`media_kind` + `content_kind` above),
and nothing else beyond its own bounded discriminator.**
No meeting, participant, or stream dimension, hashed or otherwise. See
§Naming convention for the two label sets and why the join set is not this one.

### The receive-path accounting identity

> **`received = accepted + sum(drops by reason)`**

`dt_client_media_frames_received_total` is counted **at the PARSE boundary**,
before any verification, and every received frame then leaves the receive path
through exactly one of `dt_client_media_frames_accepted_total` or
`dt_client_media_frames_dropped_total{reason}`. For AUDIO one datagram is one
frame, so the parse boundary is the wire. For VIDEO (story 3 C-B) frames share a
group stream, and a frame is received **at its first byte** on that stream.

**The one stated exception — video's `decode_over_bound`.** A video frame is
ACCEPTED once it verified, decrypted and reached its slot pipeline; only then can
its decoded geometry or rate be judged, so a `decode_over_bound` frame is counted
on BOTH sides. The video identity therefore reads

> **`received = accepted + sum(drops{reason != "decode_over_bound"})`**

and the excluded set is ONE code constant,
`VIDEO_POST_DECODE_REJECT_REASONS` (`packages/sdk-core/src/media/frame/rejectReason.ts`),
which the SDK's identity tests derive from. The token cannot move to a
post-accept counter: it is a member of the vectors file's closed vocabulary and
the task names it a frame drop. Every other reason — `self_sender` and
`sender_server_muted` included, which are decided at ARRIVAL after verify and
before decrypt — sits inside the identity.

**It is an ACCOUNTING identity, not a playback guarantee.** Its job is to prove
that no drop path fails to count itself. It says nothing about audibility: all
`drops_frame: true` reasons fire on a received frame before it is rendered (every one at
or before decoder handoff except `decode_over_bound`, the stated exception above), so the
identity is exact **by construction** at the crypto/parse boundary, and at the
playback boundary it would be FALSE — a frame lost between handoff and audible
decrements nothing on the right-hand side.

**ADR-0036 / R-25 prose spells the middle term `played`. This catalog
deliberately supersedes that spelling**, because `played` names an identity that
does not hold: a frame handed to a decoder is not played (the decoder can error,
the output can be discarded, the context can be suspended). The
accepted→audible segment is not covered by this identity and is covered only
partially, by `dt_client_media_decoder_errors_total` and
`dt_client_media_decode_queue_dropped_total` — both POST-ACCEPT, so neither may
ever become a `frames_dropped_total` reason; extending the identity to
the playback boundary would require playback-side drop reasons — a vocabulary
extension needing its own planning, not a word swap.

**Per client, and unchanged by N senders (story 2 R-28).** The identity is written
per receiving client and holds for a client receiving from N senders exactly as it
did for one: every datagram, from whichever sender, leaves through exactly one term.
There is **no sender split** on either side and none is needed — adding a sender
label to make it "per sender" would be the identity dimension ADR-0036 §11 bars, and
the identity does not require it. `dt_client_media_decode_queue_dropped_total` is
POST-ACCEPT and never enters it (see its entry). The server-side fan-out identity
(one MH ingress frame becomes E egress attempts) is a different identity with a
different unit, stated in `docs/observability/metrics/mh-service.md`
§`mh_media_frames_forwarded_total`.

**Counting-point migration — DONE (story 3 C-B).** The counting point is the
PARSE boundary for both kinds; the one helper both ingresses use is
`packages/sdk-core/src/media/pipeline/frameAccounting.ts`. A video stream
aborted for `stream_slot_mismatch` counts the offending frame AND any frame
already read behind it on that stream (each received, each dropped once); bytes
never read are not frames and are not counted. A stream refused at the
concurrency cap is never read, so it is outside this identity (it has its own
counter, `dt_client_media_incoming_streams_refused_total`, unit streams).

---

### `dt_client_media_frames_sent_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Datagrams that left the device on the media datagram path — **one increment per target handler per captured frame**, not one per frame. A sender whose edges span two handlers (ADR-0036 §9; story 2 task 20) advances this twice for one captured frame.
- **THE NAME SAYS FRAMES; THE VALUE COUNTS DATAGRAMS — and that matches `dt_client_media_frames_received_total`**, which has counted datagrams-at-the-wire since story 1 (stated in `docs/runbooks/client-dev-local.md`'s green-signal table). The divergence is a **family convention documented on both sides**, not a defect on one: sent and received are in the SAME unit, so the `sent`/`received` pair and every cross-end comparison against `mh_media_*` stay unit-comparable — a two-handler sender's datagrams are split across two handlers, and each handler sees only its own, so the aggregate still reconciles. Do not "fix" either name without moving both.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **Usage**: the denominator for the send-drop ratio — **and the unit is the reason it is correct.** `dt_client_media_send_dropped_total` is raised inside the per-lane send path (`packages/sdk-core/src/media/pipeline/egress.ts`), so it is per-send-attempt by construction. Counting *frames* here while counting *attempts* there would make one captured frame that succeeded on handler A and was refused on handler B read as **50% loss on a sender that reached handler A perfectly**. Both sides count datagrams, so the ratio is a real loss fraction. Any future change to either counting point must move both or the ratio silently stops meaning loss.
- **VIDEO (story 3 C-A2) is different, and the ratio does NOT mean loss there.** For `media_kind="video", content_kind="main"` this counts frame WRITES per target on a group stream (`media/pipeline/videoEgress.ts`), not datagrams. Video's send-drop ratio covers ONLY `not_connected` and `gop_counter_exhausted`: video loses frames by GROUP DISCIPLINE — backlog discarded at a cap trip, unsent backlog of a superseded group, frames skipped on a stopped target or while a target awaits a (possibly held) keyframe — and those decisions are counted on `dt_client_media_send_groups_abandoned_total`, `dt_client_media_send_groups_stopped_total` and `dt_client_media_encode_queue_dropped_total`, never per frame here. A "video loss ratio" built from this pair reads ~0 during a frozen tile; read the group series instead.

### `dt_client_media_send_dropped_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base (incl. `media_kind`, `content_kind`) + `reason` — a NEW bounded vocabulary, **not** the frame reject
  taxonomy.
- **Permitted values**:

  | `reason` | Shared with MH? | Meaning and triage |
  |---|---|---|
  | `egress_queue_overflow` | **shared** | A lane's bounded queue (one lane per target handler, each bounded independently) was full and that lane's OLDEST frame was evicted — so a sender under back-pressure on two lanes counts two evictions per captured frame. Back-pressure at the application layer, where we can see it. |
  | `transport_send_refused` | **shared** | The transport refused a datagram it should have accepted. **Fleet contract: reads zero forever; alertable at `> 0`.** |
  | `oversize_datagram` | **shared** | The frame exceeded the transport maximum and was never offered. Separate from the row above precisely so a configuration condition cannot poison an invariant counter. |
  | `connection_closed` | **shared** | The connection closed underneath a send. **Routine** — a participant leaves every meeting, many times. Not alertable. |
  | `not_connected` | **client-only** | The lane's directed target has no connected transport. **Reads zero forever; alertable at `> 0`** — but since story 2 task 20 it has TWO arms with opposite owners, and the alert must not presume the first. (1) **Client lifecycle ordering** — a send attempted before any transport was up. (2) **Server-side, and this is the new one**: MC directed this sender at a handler the client has no session with. MC derives a sender's targets from the handlers owning its edges, and an edge exists only where *both* parties are connected to that handler (ADR-0036 §9), so a directed target outside this client's own connected set means **MC's connectivity view is stale** — not a client bug. Fork on whether the client holds any transport at all: none means arm (1), some-but-not-this-one means arm (2). Arm (2) is the only signal available today for stale MC connectivity after a lost `NotifyParticipantDisconnected`, so it is a **partial mitigation** for the MH-observed-vs-client-reported divergence counter deferred in `docs/TODO.md` — partial because it fires only for a *sender* holding an edge on the stale handler. |
  | `gop_counter_exhausted` | **client-only** | The stream's `gop_counter` is exhausted: `u32::MAX` was its last legal value, so ADR-0036 §2 stops the stream (it never wraps) until a fresh stream number or sender id. Every later captured frame is refused **before it is built** (no nonce, no seal) and counted **once per active lane** — the send attempts it would have made — so `frames_sent + send_dropped` stays a per-lane attempt total and the send-drop ratio still means loss. **An exhausted stream reads 100% send loss on every lane.** Unreachable in practice (audio at 50 fps needs ~2.7 years of continuous sending on one stream); **zero forever, deliberately not alerted** (`docs/observability/alerts.md` §Deliberate absence (client send path)). Owner: `TransmitKeyManager.nextGopCounter` (`packages/sdk-core/src/media/lifecycle/transmitKeys.ts`). The counter value itself is stream identity and never a label. |

- **Cross-end comparison**: the four shared spellings match
  `MediaDropReason` in `crates/mh-service/src/observability/metrics.rs`, so
  `sum by(reason)` compares across the two ends of one hop. **`not_connected`
  and `gop_counter_exhausted` have no counterpart** — MH never initiates or
  originates a stream — so a cross-end sum is meaningful only for the shared
  four. Nothing mechanically guards that the two lists agree.
- **Why this counter exists at all**: ADR-0036 §11 calls the client-side send
  drop the one that matters most, because it happens in the sender and **MH
  structurally cannot observe it**. WebTransport exposes no send-side drop event,
  so the SDK keeps the transport queue shallow, owns a bounded queue above it,
  makes the decision there, and counts it — making the drop observable BY
  CONSTRUCTION.
- **Mute is NOT a send drop.** While client-muted nothing is encoded, so nothing
  enters the queue and nothing is dropped. Mute is
  `dt_client_media_mute_transitions_total` and nothing else.
- **Video (story 3 C-A2)**: only `not_connected` and `gop_counter_exhausted` are
  emitted for `media_kind="video", content_kind="main"`; video's group-discipline losses are on the
  group series (see `dt_client_media_frames_sent_total`'s VIDEO note).

### `dt_client_media_send_queue_depth`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Gauge
- **Description**: Depth, in frames, of the DEEPEST of the sender's bounded
  application egress lanes — one lane per target handler (story 2 task 20: a
  sender sends to every handler owning one of its edges), each bounded
  independently.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **Usage**: read against the configured bound (default 10 frames = 200 ms at
  20 ms/frame). The application bound trips BEFORE the transport high-water mark
  — asserted at setup — so a rising depth here is back-pressure we can count
  rather than loss inside the user agent. Because it is the deepest lane, a full
  gauge beside healthy `dt_client_media_frames_sent_total` means ONE lane
  (one handler's path) is stalled, not the whole sender — do not go to
  capture/encode/device on it. A low depth still means no lane is backed up.
- **SINGLE-WRITER-MEANINGFUL — with N browsers this is the most recent reporter's
  depth, NOT a fleet maximum.** It is a Gauge, and every browser writes to one
  stream identity (no per-instance label, §11), so the stored value is
  last-writer-wins rather than an aggregate. `max()` over it on the dashboard is a
  max over **one** series and does not mean "the worst browser". Two consequences:
  a healthy browser can mask a backed-up one, and on the dev cluster a *finished*
  run's stale value can dominate the panel until the collector's `metric_expiration`
  elapses. No processor can fix this without an identity dimension, and identity
  dimensions are barred — so this is a stated limitation, not an open defect. If
  you need per-browser queue depth, it is not available from this signal at all.

### `dt_client_media_frames_received_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MCMediaMissingKeyMaterial`'s denominator and guard, `sum by (media_kind, content_kind)`.
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Frames received on the media path, counted at the PARSE
  boundary before any verification: one per datagram for audio, one per frame at
  its first byte on a group stream for video (story 3 C-B).
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **Usage**: the left-hand side of the accounting identity above, and the signal
  that distinguishes "nothing arriving" from "arriving and failing". See the
  counting-point note.

### `dt_client_media_frames_dropped_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `ClientVideoServerMutedSenderFrames` reads `reason="sender_server_muted", media_kind="video", content_kind="main"`; `MCMediaMissingKeyMaterial` reads the four key-delivery reasons `sum by (media_kind, content_kind)`.
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base (incl. `media_kind`, `content_kind`) + `reason` — the frozen frame-reject vocabulary, whose SSoT is
  `proto/test-vectors/frame-v3.vectors.json` → `reject_reasons`. Membership of
  THIS counter is carried by `drops_frame`: every token but one.
  `wrap_key_id_mismatch` is the only `false` and **must never appear here**: the
  frame it describes is *accepted*, and is already counted on
  `dt_client_media_frames_accepted_total`. Counting it here as well would put one
  frame on **both** sides of `received = accepted + sum(drops by reason)` — the
  right-hand side then exceeds the left, and the identity fails **silently, only in
  aggregate, and long after the label set is frozen**. It is kept structurally out
  of reach: it arrives on the receive path's success channel as a `WrapOutcome`,
  never as a thrown reject, so "catch it into the drop counter" is not a path that
  exists.
- **Every structural codec token is emitted INDIVIDUALLY** — `unknown_version`,
  `reserved_flag_bit_set`, `key_bearing_discardable`, `payload_length_exceeds_max`,
  `payload_length_exceeds_available`, `truncated`, `extensions_too_large`,
  `extensions_malformed`, `trailing_bytes` — never collapsed into a
  `decode_reject` bucket. Collapsing destroys R-31's only lever
  (`unknown_version` staying individually visible is how a version-skewed
  rollback is detected — rollback for this feature is redeploy-only with no
  finer-grained control) and breaks `sum by(reason)` comparability with MH.
- **The KEK generation split — two reasons, not one.** A frame whose wrap names a
  KEK generation this receiver cannot open is counted by DIRECTION:
  `no_kek_for_generation` (newer than any held) or `kek_generation_stale` (older
  than retained). They point at different causes (a push that has not arrived,
  versus sender skew past retention), which is why they are split.
- **The four KEY-DELIVERY reasons — exactly `MCMediaMissingKeyMaterial`'s selector**
  (`infra/docker/prometheus/rules/mc-alerts.yaml`) — are the three key-material
  reasons below plus `unwrap_failed` (next bullets). `unwrap_failed` joined the
  selector at story 2 task 16; before that it was in no alert and no panel.
  Membership is held by a PARTITION check, not by this list: every
  `drops_frame: true` token in `proto/test-vectors/frame-v3.vectors.json` must sit in
  exactly one of that alternation or the `NOT_KEY_DELIVERY` const in
  `crates/dt-guard/src/client_metrics_export.rs` (which carries each exclusion's
  reason), so a new token fails the build until classified.
- **The three key-material reasons** are `no_kek_for_generation` (the frame's
  wrap announces a KEK generation NEWER than the newest this receiver holds — MC's
  push has not arrived), `kek_generation_stale` (the wrap announces a generation
  OLDER than this receiver still retains — the client holds the current generation
  plus at most one previous, and the previous is kept only for
  `min(W/2, ceiling)` where W is MC's `kek_rotation_debounce_seconds`), and
  `no_roster_entry` (no usable identity key for the frame's `key_id.sender_id`,
  INCLUDING the case where MC published an empty key). Both KEK tokens fire only
  when no usable transmit key for the frame's key id is already cached; with one
  cached, the frame is accepted and counted as the wrap outcome
  `kek_generation_not_held` instead, from either direction. All three are expected
  transients at join and after a KEK rotation; **the sustained case is the
  signal**, and it is the only signal for a join or rotation path that has
  silently stopped delivering keys. For a sustained `kek_generation_stale`: At the shipped default W (`MC_KEK_ROTATION_DEBOUNCE_SECONDS` in `infra/services/mc-service/config.env`), client retention is **already at its ceiling** (`KEK_RETENTION_CEILING_MS`), so raising `MC_KEK_ROTATION_DEBOUNCE_SECONDS` does **not** lengthen it — it only flips the fleet to `ceiling_clamped`. The only lever that lengthens retention past `KEK_RETENTION_CEILING_MS` is the client ceiling itself, an SDK constant requiring a release **and** a deliberate key-lifetime bound (ADR-0036 §4) — a security decision, not a remedy an operator applies. Lowering W *shortens* retention and makes this worse. A sustained `kek_generation_stale` at default configuration therefore points at **sender-side rotation skew**, not at MC's debounce.
  See `dt_client_media_kek_retention_anomalies_total` for why retention was what
  it was.
- **`sender_not_assigned`** (layer `assignment`) is a frame that parsed and
  verified from a sender NOT in this client's MC slot-assignment set; it is
  dropped at the slot-edge gate, after signature verification and **before**
  decryption, so it advances no replay window and caches no transmit key. It is
  not a key-material reason. **A sustained non-zero rate means a media handler
  forwarded a frame from a sender this client holds no slot for** — MH
  misrouting, or a compromised handler — or a lagging assignment at a remap edge
  when brief. It is **deliberately NOT alerted** (decided at story 2 task 16) and
  **deliberately EXCLUDED from `MCMediaMissingKeyMaterial`**: its remedy lives in
  MH/MC placement, not in KEK or roster delivery. The exclusion is recorded as a
  `NOT_KEY_DELIVERY` entry (misrouting) in `crates/dt-guard/src/client_metrics_export.rs`.
- **`unwrap_failed` versus `decrypt_failed`** are two AES-GCM failures on one
  receive path routing to opposite teams: `unwrap_failed` is the KEK unwrap, so
  it is key DISTRIBUTION; `decrypt_failed` is the SFrame payload, so it is the
  key schedule or the sender.
- **`unwrap_failed` is INSIDE `MCMediaMissingKeyMaterial`'s selector** (story 2
  task 16), consistent with its key-DISTRIBUTION classification — the selector
  used to exclude it, which contradicted this entry. **It is an AUTHENTICATED-frame
  failure, never transit corruption**: the §3 signature covers the publisher
  region, which includes the wrapped-key block, and `verifyFrame` runs BEFORE any
  unwrap (`packages/sdk-core/src/media/frame/receivePath.ts`, verify-before-decrypt
  is structural). A frame corrupted in transit therefore fails as
  `signature_invalid` and never reaches the unwrap. What remains is (a) a KEK-bytes
  split under one generation between sender and receiver (key distribution —
  `dt_client_media_kek_install_refusals_total{outcome="conflicting_key"}` is its
  per-client witness), (b) a sender wrap or key-schedule bug, or (c) an
  authenticated member emitting bad wraps. It has **no healthy transient**: with a
  usable cached key the same tag mismatch is the non-dropping
  `wrap_key_id_mismatch` wrap outcome instead.
- **`no_transmit_key`** is a frame with neither a cached key nor a usable wrap: a
  protocol violation, not a third key reason and not a decode reject.
- **The video receive tokens (story 3 C-B; `has_vector: false`).**
  - `stream_slot_mismatch` — a downlink group stream named a slot that is not one
    of this client's declared VIDEO slots (an undeclared id, or an audio slot id:
    the namespaces share one id space; lead ruling E2, which also bumps
    `dt_client_media_undeclared_stream_id_total{media_kind="video", content_kind="main"}`), or changed
    slot mid-stream. The stream is aborted; this counts the offending frame and any
    frame already read behind it (§The receive-path accounting identity). A
    sustained rate is an MH slot-mapping defect: MH guarantees each downlink stream
    belongs to exactly one of the subscriber's slots.
  - `stream_partial_reset` — a frame cut by the end of its stream: an MH RESET
    (an abandoned group, R-12) **or a FIN mid-frame** (a malformed stream end). One
    per cut frame; a frame is received at its first byte. **Includes routine
    resets** — MH also resets a downlink group on publisher leave, edge removal and
    meeting end (`SourceEnded`, `EdgeRemoved`), so a non-zero rate is not by itself
    an MH fault: correlate with `mh_media_group_resets_total{reason}`, where only
    `subscriber_backlog` / `publisher_*` are pressure or fault signals.
  - `decode_over_bound` — a decoded video frame (or a VP8 key-frame header, read
    before the native decoder sees it) above the slot's configured receive bounds
    (`media.videoReceive.decodeMax{Width,Height,FrameRateHz}`). Post-accept: the
    one exception to the identity.
  - `self_sender` — a video frame whose VERIFIED key-id sender is this client.
    Dropped at arrival, never decrypted or rendered. Reads zero against a
    conforming MC/MH.
  - `sender_server_muted` — a video frame from a sender that was ALREADY
    video-server-muted (latest `ParticipantMuteUpdate`) when it ARRIVED. Dropped
    after verify, before decrypt; never rendered. The receiver-side signal that
    MH's ingress drop failed — `ClientVideoServerMutedSenderFrames` (A5) and MH runbook scenario 19 select on
    `{reason="sender_server_muted", media_kind="video", content_kind="main"}`. **Residual race, by
    design:** a `ParticipantMuteUpdate` can reach this client before MH applies
    DROP_AT_INGRESS, so frames in flight during that window count here on every
    ordinary server mute — **a short burst per mute is expected and is not an MH
    failure; a SUSTAINED rate is the MH-enforcement signal; A5's `for: 10m`
    tolerates the burst.** Never fed by decode-before-live in
    `avatar_client_muted` / `avatar_no_video` slots (those senders are not
    server-muted). A frame dropped here is re-requested once at the unmute edge
    (`dt_client_media_recovery_requests_sent_total{source="server_mute_lifted"}`).
- **`duplicate_cross_transport`** (story 4 C2; layer `crypto`, `drops_frame: true`,
  `has_vector: false`, a multi-frame condition like `stream_partial_reset`). It is an exact
  in-window duplicate of an already-accepted frame (the replay window's bit is set)
  whose first copy arrived on a DIFFERENT handler transport. That transport is a
  current set member, or was lost or removed within the reconnect window. This is the
  make-before-break overlap of a handler transfer: during the overlap both the old and
  the new handler forward the same frame. **Classification only**: the frame is still
  dropped, and is decoded and played once. High-water and below-window drops, and
  same-transport duplicates, stay `replay_detected`. **Replay alerts match
  `reason="replay_detected"` EXACTLY and exclude this token.** It deliberately has no
  `replay_` prefix, so `reason=~"replay.*"` never matches it. Not a key-delivery
  reason (`NOT_KEY_DELIVERY` in `crates/dt-guard/src/client_metrics_export.rs`).
  **Read it against handler-set changes**: a brief burst at a transfer is expected.
  A sustained nonzero rate outside a set change is itself anomalous (a handler
  duplicating forwards).

### `dt_client_media_frames_accepted_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `ClientVideoDecodeErrorRatio`'s denominator and guard (`media_kind="video", content_kind="main"`).
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Frames that completed the receive path — verified, replay-
  checked, decrypted — and were handed to the audio decoder.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **NAMED `accepted`, NOT `played`.** A frame handed to a decoder is not played.
  Silent audio with this counter climbing means the fault is downstream of the
  handoff — the decoder, the output device, or a suspended audio context — and
  **not** that frames are playing. See the identity above.

### `dt_client_media_key_wrap_outcomes_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base (incl. `media_kind`, `content_kind`) + `outcome` — the NON-DROPPING wrapped-key outcomes (no count is
  restated here: the list below is the operator-facing artifact, and a second
  encoding of its length only rots). The frame was ACCEPTED in every case; none
  ever reaches the drop counter.
- **Permitted values**:
  - `kek_generation_not_held` — the frame's wrap announces a KEK generation this
    receiver does not hold, but a usable transmit key for that key id was already
    cached, so the frame plays off the cache. **An honest sender of this SDK
    cannot produce it**: the wrap is computed once per transmit key, and on
    every KEK change the sender rotates to a NEW key id (R-13), which arrives
    uncached and so lands on the drop reasons instead. It needs one key id
    under a second wrap — a sender that re-wraps an existing transmit key
    under a new KEK rather than rotating, which the format permits and R-13
    exists to end. **A sustained non-zero rate means a non-conforming or
    hostile sender, not rotation lag.**
  - `wrap_generation_conflict` — the frame's wrap is for a key id whose
    transmit key is ALREADY cached, and it announces a KEK generation this
    receiver DOES hold but which is not the generation that key id was
    unwrapped under. **The refusal is what makes it a conflict rather than an
    overwrite**: the wrap is not unwrapped and no second cache entry is created
    (story 2 E-1; ADR-0036 §4 invariant 3), and the frame plays off the cached
    key. Refused because replay state is scoped by the generation a key id was
    unwrapped under; moving the key id to the newer generation would let a
    captured frame without a wrapped key replay into a bucket that never saw
    it. **Reads zero for R-13-conforming senders** — they rotate to a new key id
    on every KEK change and structurally cannot reach this outcome. **A sustained
    non-zero rate means a non-conforming or hostile sender.** Not a
    reads-zero-forever contract: the format permits the behaviour, and this SDK
    does not control every sender.
  - `wrap_key_id_mismatch` — the SSoT spelling, carried verbatim from
    `frame-v3.vectors.json` → `vectors[].expected.outcome`. **A rename toward the
    observable is pending under `docs/TODO.md`** (proposed target spelling:
    `unwrap_failed_key_held`); the rename is protocol-owned because the token is
    pinned in a Guarded Shared Area, and it must move both `reject_reason` and
    `expected.outcome` on the same row.
- **TRIAGE ON THE CONDITION, NOT THE TOKEN NAME.** What this value actually
  observes is: **the KEK unwrap failed — a one-bit GCM tag mismatch, which is all
  the receiver gets — AND a usable transmit key for that key id was already
  held, so the frame plays.** The receiver **cannot** detect a mis-bound wrap:
  the wrap's bound key id is nowhere on the wire (the block is
  `kek_generation || 32 wrapped || 16 tag`, and the binding exists only as the
  seal-time AAD), so a mis-bound wrap and a wrong KEK are indistinguishable. The
  **realistic production cause is a KEK-generation skew** from a sender whose
  transmit key this receiver already holds — not anyone mis-binding wraps.
- **Cross-reference — `unwrap_failed` and `wrap_key_id_mismatch` are two halves
  of one AEAD failure**: *same AEAD failure, forked by receiver state; the drop
  counter carries the half that lost the frame, the wrap-outcome counter carries
  the half that kept it.* An operator separates key-distribution breakage from
  KEK-generation skew by which half is moving.
  **The two CANNOT be summed or ratio'd in a single expression**, and the reason
  is the identity above: `received = accepted + sum(drops by reason)` is what
  forces a non-dropping outcome off the drop counter in the first place.
- **Cross-reference — `kek_generation_not_held` and `wrap_generation_conflict`
  are two halves of one R-13 non-conformance**: *one condition — a key id
  already cached, and a wrap announcing a KEK generation other than the one it
  was unwrapped under — forked purely by receiver state: the announced
  generation is not held (`kek_generation_not_held`) or held
  (`wrap_generation_conflict`). In both the wrap is ignored and the frame plays
  off the cache.* Same cause, same remedy (find the sender that re-wraps instead
  of rotating).
  **Unlike the pair above, these two SHOULD be summed**: they are values of the
  SAME metric under the same label, so
  `sum(rate(dt_client_media_key_wrap_outcomes_total{outcome=~"kek_generation_not_held|wrap_generation_conflict"}[…]))`
  is the correct answer to "is a non-conforming re-wrap sender present?", and
  neither value alone is. The prohibition above does not carry across: that
  pair spans two metric NAMES, and summing it would break the accepted/dropped
  identity; this pair lives inside one metric. (`label-taxonomy.md`'s
  no-cross-metric-aggregation rule for `outcome` concerns metric names, not
  values within one metric.)
- **Deliberately NOT alerted** (the non-conforming re-wrap pair; @security,
  story 2 task 9). Two reasons. **Bounded, self-directed impact**: a sender that
  re-wraps instead of rotating weakens protection only of media IT authored, and
  the beneficiary is a departed member who already held the old KEK; it cannot
  touch another sender's streams, read anything new, or forge — §3's signature
  still binds every frame to a roster key. **No attribution available**: the
  media-path label set is closed (`client_version`, `org_id`, `key_custody`), so
  a firing alert could say only "somewhere in the fleet a sender is not
  rotating", with no path from the alert to the sender — an alert whose
  provenance cannot support its own runbook. A low-rate warning on the summed
  pair was considered (@observability) and overruled on the attribution
  argument. **The panel and this entry are the whole control.** **Revisit
  when**: per-sender attribution becomes available to an operator, or either
  outcome becomes reachable by a frame WITHOUT a valid roster signature.

### `dt_client_media_downlink_gap_frames_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Frames MISSING between each media handler's egress and this
  client's ingress, measured as gaps in the relay hop sequence.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`). `stream_id` is bounded internal state and is **never** a
  label.
- **Increments by the SIZE of each gap, not by one per gap event** — a counter of
  missing numbers is comparable against `dt_client_media_frames_received_total`
  as a loss rate; a counter of events is not.
- **OVER-COUNTS TRUE LOSS BY EXACTLY THE REORDER COUNT.** QUIC datagrams are
  unordered, so a reordered frame first opens a gap and then arrives late. **The
  honest loss estimate is `gap_frames - reorder`.** This is the single most
  misreadable value in the media set: without the subtraction, normal reordering
  reads as loss in the first congestion incident.
- **Why this lives on the client**, mirroring the blockquote on
  `mh_media_frames_dropped_total` in `mh-service.md`:

  > This is the far-end compensating control for a blind spot MH structurally
  > cannot close. Beneath MH's own bounded queue, quinn evicts datagrams from its
  > send buffer **silently** — it pops the oldest, emits a trace-level log,
  > increments no `ConnectionStats` field, and (because an evicted datagram was
  > never transmitted) never enters quinn's lost-packet statistics either. So
  > under congestion severe enough to saturate quinn's buffer but not MH's,
  > `mh_media_frames_dropped_total{reason="egress_queue_overflow"}` **reads flat
  > at exactly the moment loss is worst**. MH writes the downlink hop sequence,
  > so it can never see a gap in a number it generates itself. Only the receiving
  > end can.

### `dt_client_media_downlink_reorder_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Datagrams arriving at or below the running hop-sequence
  high-water mark.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **Usage**: the subtrahend in `gap_frames - reorder`. Kept separate from the gap
  counter so the subtraction is possible at all.

### `dt_client_media_undeclared_stream_id_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Frames arriving on a relay `stream_id` this client never
  declared in its `ReceiveCapability`. **Video (story 3 C-B) differs from the
  audio text below**: on a group stream the relay id SELECTS the slot pipeline, so
  a stream naming an undeclared or non-video slot is aborted and its frame counted
  `frames_dropped_total{reason="stream_slot_mismatch"}`; this diagnostic is bumped
  beside it (`media_kind="video", content_kind="main"`) so the cause stays distinguishable.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **Usage**: the relay region is UNAUTHENTICATED — a media handler writes
  `stream_id` freely and nobody signs it — so an undeclared value creates NO
  receiver state and is counted here instead. The frame itself is still verified
  and attributed from its own key id. A sustained rate means a handler is routing
  to slots this subscriber did not ask for.

### `dt_client_media_decoder_errors_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `ClientVideoDecodeErrorRatio`'s numerator (`media_kind="video", content_kind="main"`): failure EVENTS per accepted frame.
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: A decoder's terminal error callback fired. **Audio: one
  decoder per ACTIVE SENDER** (one per client before story 2 task 7), counted
  event-once per decoder instance. **Video (story 3 C-B): one decoder per declared
  video SLOT** (exactly M), replaced only on that slot's next keyframe and at most
  once per `media.ingress.decoderRestartBackoffMs`; each error is also a recovery
  request (`source="decoder_error"`). A fault class affecting every lane (a codec
  or platform fault) can therefore advance this up to N times for N active
  senders, and its magnitude is **not comparable with pre-story-2 history**.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`). **No `reason`** — `AudioDecoder` provides no bounded
  one, and an unbounded label here would be the cardinality hazard §11 exists to
  prevent.
- **Usage**: the ONLY counter covering the accepted→audible segment, which the
  receive-path identity deliberately does not reach. Event-driven, never
  per-frame.

### `dt_client_media_decode_queue_dropped_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: POST-ACCEPT losses before render, **one increment per frame**.
  Audio: frames evicted from a per-sender decode lane's bounded pending queue
  while that lane's decoder is being created or replaced (overflow drops the
  oldest). Video (story 3 C-B): frames a slot pipeline accepted but discarded
  before render — jitter-buffer overflow or max-hold (`jitterMaxFrames`,
  `jitterMaxBytes`, `jitterMaxHoldMs`; also a `local_drop` recovery request),
  frames discarded while the slot awaits a keyframe, a superseded source's
  trailing frames after a switch keyframe, decoder output matching no submitted
  chunk (fails closed), a short/malformed VP8 key-frame header, and held frames
  the never-render re-check refuses (a sender server-muted, or with no roster
  participant, after its frame decoded).
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`).
- **ACCOUNTING BOUNDARY — POST-ACCEPT, and deliberately NOT a
  `frames_dropped_total{reason}` value.** Every frame counted here was already
  counted on `dt_client_media_frames_accepted_total`, so it sits DOWNSTREAM of
  `received = accepted + sum(drops by reason)`, in the accepted→audible segment.
  Folding it into `frames_dropped_total` — the natural-looking "fix" for a
  counter named `..._dropped_total` beside the drop counter — would put one frame
  on **both** sides of the identity, breaking it silently and only in aggregate:
  the same failure `wrap_key_id_mismatch`'s `drops_frame: false` exists to
  prevent. It must never become a reason.
- **Panel only, no alert** (Group B, §Operator surface for the task-7 counters).
- **Why it exists**: a queue eviction fires no decoder error callback, so
  `dt_client_media_decoder_errors_total` does not see this loss. It mirrors the
  send-side precedent: the bounded egress queue counts its evictions because the
  platform exposes no event, and a receive-side queue that evicts silently would
  be that construct with the counter removed.

### `dt_client_media_recovery_requests_sent_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: A video receive slot lost decodability and sent its handler
  ONE `recovery_request {slot_id, sender_id, gop_counter}` for that loss event
  (story 3 R-13, client half), counted on a **successful control-stream write**.
  A loss event is the first failure on a slot at a given (sender, GoP counter);
  later failures at the same pair send nothing. No pacing timer, no retry. A
  request REPLACED while queued (at most one per slot) and a FAILED write are
  **not counted**; a failed write surfaces as an event-once transport
  `mediaFault` on the session (not exported) and is never re-sent.
- **Labels**: per-kind base (`media_kind="video", content_kind="main"`, `content_kind="main"`) + `source` — the CAUSE, a closed
  per-metric vocabulary, `MEDIA_RECOVERY_SOURCES` in `mediaMetrics.ts`, SIX
  values (the task text's five plus `server_mute_lifted`, an observability
  extension at C-B Gate 1 — OBS-B: the vocabulary has 6 values):
  `verify_failed` (bad signature, roster lag `no_roster_entry`, or a whole-frame
  codec reject with a readable key id), `decrypt_failed` (decrypt/unwrap failure,
  `no_transmit_key`, `no_kek_for_generation` — key-bearing or KEK lag),
  `decoder_error`, `local_drop` (jitter-buffer overflow or max-hold: local
  resource pressure), `group_abandoned` (MH reset a group stream after a header
  was parsed on it — **includes routine resets** on publisher leave, edge removal
  and meeting end, which MH then counts `stale` / `source_mismatch`; correlate
  with `mh_media_group_resets_total{reason}`, where only `subscriber_backlog` /
  `publisher_*` are pressure or fault signals), `server_mute_lifted` (a frame dropped `sender_server_muted`
  at arrival — typically the publisher's resume keyframe beating the
  `ParticipantMuteUpdate` — is re-requested once the unmute arrives; a sustained
  rate means unmute ordering races are common, not a fault). Never summed by
  `source` with `keyframes_produced_total` or `kek_updates_total`.
  **`source`, not `reason`** (label-taxonomy owner ruling at C-B, superseding the
  task text's `reason=`): `reason` is the frame-drop label space whose contract is
  `sum by(reason)` across hops, and `decrypt_failed` here is a SUPERSET of the
  codec token of that name (it also covers `unwrap_failed`, `no_transmit_key` and
  `no_kek_for_generation`). OBS-B / T-B select on `source`.
- **Zero-initialised** for all six values when the video receiver starts.
- **Bound**: per slot, one request per loss pair; MH forwards only an exact
  counter match for the slot's current source and counts the rest.
- **No GoP value, sender or slot** in any label.
- **Alert**: none, by decision (story 3 OBS-B: bounded per loss event; MH counts forwarded vs deduped). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_incoming_streams_refused_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter. **Unit: streams.**
- **Description**: An incoming video group stream arrived while this client was
  already reading `media.videoReceive.maxIncomingStreams` streams (floor
  `2 x M + VIDEO_STREAM_CAP_HEADROOM`) and was cancelled unread — refused, never
  queued. **Outside the frame accounting identity**: no frame was parsed.
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`).
- **Zero-initialised** at video receiver start. A sustained rate means MH is
  opening far more concurrent group streams than the subscriber's slots need.
- **Alert**: none. **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_slot_unfulfilled_duration_ms`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `ClientVideoSlotUnfulfilled` (p95 of `_bucket{media_kind="video", content_kind="main"}`, guard on `_count`).
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. **Unit: ms**, one observation per EXIT from the unfulfilled state.
- **Description**: How long a video slot MC reports ACTIVE showed neither
  decodable video nor an avatar (story 3 R-30, amendment 4). ENTERS when the slot
  is ACTIVE with no decoded frame from its current source (before the first
  decode, or after a loss event); EXITS on its next rendered frame, when MC moves
  it out of ACTIVE, when it leaves the assignment snapshot, or at teardown
  (leave, disconnect, SDK disposal). **Every exit, teardown included, is observed.**
- **Observed on EXIT only**: a slot stuck unfulfilled for a whole session first
  appears here at teardown (recorded synchronously in the receiver's stop, so the
  session's final flush carries it). **There is no fleet-wide "currently
  unfulfilled" signal** (ADR-0036 §11: no per-browser identity); the gauge below is
  one browser's view, useful on a single-browser dev run only.
- **"Rendered" means DELIVERED to the embedder's attached `VideoSink` without
  throwing.** A drawable frame with no sink attached is not rendered yet (the
  held frame is delivered when a sink attaches); a sink that throws is not
  rendering (an event-once `mediaFault` names it) and keeps the slot unfulfilled.
  The same definition holds for both first-render latency histograms.
- **Buckets**: `SLOT_UNFULFILLED_BUCKETS_MS` in
  `packages/sdk-core/src/media/setup/mediaMetrics.ts` (the SSoT; extends past
  100 s, 10x the 10 000 ms maximum keyframe interval). Changing a boundary splits
  the `le` series across client versions.
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`). **No identity and no slot id.**
- **The fleet-meaningful unfulfilled signal** (unlike the gauge below): A9
  `ClientVideoSlotUnfulfilled` reads it. Feeds the R-35 local
  overlay through a NEVER-exported snapshot getter
  (`VideoReceiver.unfulfilledSnapshot()`).
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_slots_unfulfilled`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Gauge (last value). **Panel only.**
- **Description**: How many of THIS client's video slots are currently
  unfulfilled (definition above). Set to the ABSOLUTE count on every transition,
  re-set on the export tick (DELTA last-value rule, as `dt_client_media_capture_source`),
  and 0 at teardown; the timer stops with the receiver.
- **SINGLE-WRITER-MEANINGFUL — NOT A FLEET COUNT** (as
  `dt_client_media_send_queue_depth`): N browsers write one series identity (no
  per-browser label, ADR-0036 §11), so `sum()` or `max()` over it is ONE
  browser's last value, and one browser's teardown `0` can mask another browser's
  stuck slot. Never alert on it; the fleet signal is the histogram above.
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`). No identity, no slot id.

### `dt_client_media_active_source_intervals_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter. **Unit: source-intervals.**
- **Description**: Per export interval, the number of DISTINCT verified senders
  this client DECODED at least one video frame from in that interval — fed from
  decode activity, never from slot state (story 2 R-28 precedent). `add(0)` at
  receiver start.
- **A counter, not a gauge — observability's metric-shape call at C-B Gate 1**,
  following `dt_client_media_receive_source_deficit_total`: a gauge across N
  identical-identity browsers is last-writer-wins; counter deltas sum.
  `rate(dt_client_media_active_source_intervals_total[5m]) * export_interval_s`
  is the fleet's mean count of decoded video sources.
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`). No sender.
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_time_to_first_render_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. One sample per session (video).
- **Description**: ms from video receiver start (media start) to the first video
  frame RENDERED in any slot. **Open objective: observed, never gated** (ADR-0036 §10).
- **Read with `dt_client_time_to_first_media_frame_ms{media_kind="video", content_kind="main"}`**: that
  one is the WIRE boundary, this one the RENDER boundary — a healthy wire time with
  no render time is the "arriving but not showing" read.
- **Buckets**: `FIRST_RENDER_BUCKETS_MS` in `mediaMetrics.ts` (SSoT; to 30 s, past
  the 10 s maximum keyframe interval). Changing a boundary splits the `le` series
  across client versions.
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`).

### `dt_client_media_slot_active_to_first_render_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. One sample per ACTIVE entry that renders.
- **Description**: ms from a video slot turning ACTIVE to its first rendered
  frame. **Open objective: observed, never gated.**
- **Survivorship bias, by design**: an ACTIVE entry that exits unrendered is NOT
  observed here — read it with `dt_client_media_slot_unfulfilled_duration_ms`,
  which observes every exit.
- **Buckets**: `FIRST_RENDER_BUCKETS_MS` (as above).
- **Labels**: per-kind base only (`media_kind="video", content_kind="main"`, `content_kind="main"`).

### `dt_client_media_mute_transitions_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base (incl. `media_kind`, `content_kind`) + `action` — `mute`, `unmute`.
- **Usage**: client mute is enforced at CAPTURE and does not depend on the server
  honouring it; MC keeps the send directive active throughout. This counter, not
  frame absence, is how mute state is observed — *muted*, *silent* and *the
  network died* are indistinguishable from absence alone.

### `dt_client_media_kek_updates_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `source` — `join_response` (the KEK carried on the join
  response, including a reconnect re-issue) or `kek_update` (a KEK pushed over
  signaling, which only a rotation sends). **A reconnect re-issue counts as
  `join_response`, merged with a first join; a rotation's CAUSE is not
  distinguishable on this label — deliberately** (see the next bullet; the only
  discriminator on the message is the generation, which is barred below).
  *(Corrected 2026-09-30, story 2 task 18: this bullet previously said a
  re-issue and a rotation share the `kek_update` message, contradicting the
  task-16 correction below.)* This counter is the denominator for
  `dt_client_media_kek_retention_anomalies_total`.
- **THE TWO-VALUE `source` VOCABULARY IS DELIBERATE — do not "fix" it with a third
  value.** `MEDIA_KEK_SOURCES` in `packages/sdk-core/src/media/setup/mediaMetrics.ts`
  is exactly `join_response` and `kek_update`. **Corrected at story 2 task 16
  (paired-client, verified against code):** an earlier version of this paragraph
  said a reconnect re-issue arrives as a `MeetingKekUpdate`. It does not. The
  reconnect response is JoinResponse-shaped
  (`proto/dark_tower/signaling/v1/signaling.proto`), and MC's R-15 re-issue is a
  field on the reconnect result (`crates/mc-service/src/actors/meeting.rs`), so a
  re-issue counts as `join_response`, merged with a first join. `MeetingKekUpdate`
  is sent only by the rotation path. The two values stay deliberate for the correct
  reason: **the client cannot tell a rotation's CAUSE** (`participant_left` vs
  `sender_space_exhausted`), and the only discriminator on the message, the
  generation, is barred as a label (below). **The split exists, on the server: MC's
  `trigger` label on `mc_meeting_kek_generated_total`.** A rotation increments its
  trigger; a reconnect re-issue increments nothing
  (`docs/observability/metrics/mc-service.md`). Ask MC which it was; do not ask the
  client.
- **Usage**: the KEK arriving through the KEK-source seam. **Never the key
  itself, and never its generation** — the generation is monotonic over the
  meeting's life, so as a label its cardinality is unbounded over TIME rather
  than bounded by its type, and it advances on the leave debounce, which makes a
  per-meeting generation series a membership-change trace.

### `dt_client_media_kek_retention_violations_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: The KEK holder would have retained more than one previous
  generation; the retention guard (run after every install) trimmed and zeroized
  the excess.
- **Labels**: session base only (`client_version`, `org_id`, `key_custody`) — **kind-free** (session-level; see §`media_kind` + `content_kind`).
- **Fleet contract: reads zero forever; alertable at `> 0`** — the same contract
  form as `dt_client_media_send_dropped_total{reason="transport_send_refused"}`.
- **A ZERO-FOREVER TRIPWIRE AGAINST A FUTURE REFACTOR — NOT A DETECTOR FOR A LIVE
  CONDITION.** The retention bound is an invariant the SDK holds by construction and
  a unit test verifies: `RetentionGuard` in
  `packages/sdk-core/src/media/setup/kekSource.ts` runs after every install, and
  `media/setup/__tests__/kekSource.test.ts` drives it with a fabricated
  over-retained list and proves the check runs on every live install. There is no
  known legitimate non-zero cause and no operator remedy; a non-zero value means an
  SDK regression broke the bound, and the remedy is to roll back the SDK release
  (`client_version` on the series names it).
- **Alert**: `ClientKekRetentionViolation` (warning,
  `infra/docker/prometheus/rules/client-alerts.yaml`), **presence-shaped**:
  `sum(dt_client_media_kek_retention_violations_total) > 0`, never `increase()` or
  `rate()` — the series is absent until the first increment and appears already at
  1, so a rate would never see the only event that matters. It clears when the
  collector's exporter expires the idle series (`metric_expiration`,
  `infra/services/otel-collector/collector.yaml`), not when the condition stops.
  Group A (see §Operator surface for the task-7 counters).
- **A COUNTER, NOT A GAUGE — and why that is an ADR-0036 §11 corollary.** N browsers
  with identical label sets (no per-browser label: §11 bars one) write one stream
  identity, so a gauge would be last-writer-wins at the collector: one healthy
  browser's `0` would erase a violating browser's `1`. A counter's deltas SUM in the
  collector instead. The collision did not show §11 was wrong; **it showed the
  metric was shaped wrong** — a per-client state published as a gauge. The same
  corollary shaped `dt_client_media_receive_source_deficit_total` and
  `dt_client_media_kek_generations_retained_total`.

### `dt_client_media_kek_retention_anomalies_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `outcome` — this metric's own domain, exactly
  `floor_substituted`, `ceiling_clamped`, `below_rewrap_latency`. `outcome` is a
  per-metric vocabulary (`docs/observability/label-taxonomy.md`); never
  aggregate it across metric names.
- **Counting point**: evaluated per KEK message (`join_response` or
  `kek_update`), when the client derives how long to keep the previous
  generation: `min(W/2, ceiling)` where W is the message's
  `kek_rotation_debounce_seconds`. A nominal derivation counts nothing.
- **Permitted values**:
  - `floor_substituted` — W was zero or absent, so the client used its retention
    floor. That means an MC older than the field. **Reads zero forever EXCEPT
    during a deliberate one-version MC rollback, which is the SUPPORTED path and
    not an incident** — rolling MC below the field flips every live client to the
    floor and this climbs fleet-wide; do not page on it and do not roll further
    back. **An expected-non-zero configuration/rollback state: NEVER an alert
    input.** It is the fleet's rollback detector: the client also logs a WARN, but a
    browser console reaches no operator, so **this counter is the only
    cluster-visible evidence**.
  - `ceiling_clamped` — W/2 exceeded the client ceiling and retention was clamped.
    **A CONFIGURATION STATE, not an incident**: if
    `MC_KEK_ROTATION_DEBOUNCE_SECONDS` is raised so W/2 exceeds the ceiling, this
    is permanently non-zero on a correctly configured fleet. It reads zero at
    today's W — but only just: **the shipped default W already sits at the
    ceiling** (at `MC_KEK_ROTATION_DEBOUNCE_SECONDS`' default in
    `infra/services/mc-service/config.env`, W/2 EQUALS `KEK_RETENTION_CEILING_MS`;
    `clientConfig.ts` records the same fact), so **ANY increase to W makes this
    permanently non-zero while changing retention by exactly zero** — a first
    operator who raises W must not read the climbing counter as a fault. It is where an operator meets the fact that W is no longer
    the binding parameter. **Never an alert input.**
  - `below_rewrap_latency` — the derived retention does not exceed the client's
    transmit-key re-wrap latency T (the frames already queued for egress when the
    sender rotates), so frames wrapped under the previous generation can outlive
    it at the receiver. The client validates FLOOR > T at startup, so this can
    only fire when MC's W/2 is below T; **the remedy is in MC** — raise
    `MC_KEK_ROTATION_DEBOUNCE_SECONDS`. Retention is not raised client-side
    (that could exceed W).
- **No denominator of its own**: the denominator is
  `dt_client_media_kek_updates_total`, and any ratio needs the non-zero-denominator
  guard (no KEK messages in the window must read as no data, not as 0% or NaN
  noise).
- **Panel only, no alert** (Group B, §Operator surface for the task-7 counters).
  `floor_substituted` and `ceiling_clamped` are expected-non-zero configuration or
  rollback states and are NEVER alert inputs.

### `dt_client_media_kek_install_refusals_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `outcome` — this metric's own domain, exactly `conflicting_key`,
  `older_generation`, `malformed`. **`outcome`, not `reason`**: `reason` is
  reserved for per-FRAME drops with exactly two homes
  (`docs/observability/label-taxonomy.md`), and a third family there would break
  cross-end `sum by(reason)`.
- **Permitted values**:
  - `conflicting_key` — a KEK for the CURRENT generation with different bytes.
    Refused; the held key is kept (compared in fixed time).
  - `older_generation` — a generation below the current. Refused; the holder
    never rolls back.
  - `malformed` — wrong width, all-zero, or a generation outside `0..65535`.
    Refused and scrubbed, on both arrival paths.
- **Alert on ONE arm**: `MCClientKekConflictingKey` (warning,
  `infra/docker/prometheus/rules/mc-alerts.yaml`), presence-shaped on
  `outcome="conflicting_key"` only — Group A. The justification is that it is the
  **SOLE OBSERVABLE witness of its arm**: a same-generation KEK-bytes split shows
  elsewhere only as `unwrap_failed` on peers, diluted inside
  `MCMediaMissingKeyMaterial`'s fleet-wide ratio, and that holds however client
  reconnect eventually lands. The rule comment lists every known non-zero cause.
  `older_generation` and `malformed` are panel-only (Group B).
- **Usage**: every refusal leaves the held state unchanged and working. **Both
  `conflicting_key` and `older_generation` are UNREACHABLE in an honest
  deployment today, and that is what makes this counter a tripwire rather than a
  delivery metric.** A client's KEK holder is per-session and the client has **no
  reconnect**, so no holder can outlive the KEK epoch it was given — see the
  refuse site in `packages/sdk-core/src/media/setup/kekSource.ts` for the
  MC-lifecycle detail and what the unreachability rests on. **Any increment is a
  defect — an MC bug, or a client holding one KEK holder across two sessions —
  not a delivery hiccup**: do not read it as "MC is delivering inconsistent KEK
  state" in the ordinary-operations sense, and do not go looking for a rollout as
  the cause. It is **not** reachable by an attacker without compromising MC,
  which already holds the KEK (ADR-0036 §4 operator custody); note however that a
  **forced refusal is how leave-rotation would be defeated** — the meeting keeps
  the key a departed member holds — so if an injection path onto the signaling
  channel ever appears, this counter is its detector. `malformed` is different in
  kind (a wire-shape violation, including a non-empty wrong-width key, rather
  than an epoch conflict) but reads the same way: zero from an honest MC. **The
  unreachability rests on the absence of client reconnect: re-check this entry
  when reconnect lands.**

### `dt_client_media_kek_generations_retained_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Retaining installs — **one increment per install that demoted
  a previous generation and kept it**. Not incremented on the first install at
  join, nor on an idempotent (same generation, same bytes) or refused install.
  The increment lands on the install, not on first use of the previous
  generation.
- **Labels**: session base only (`client_version`, `org_id`, `key_custody`) — **kind-free** (session-level; see §`media_kind` + `content_kind`).
- **Fleet signal is the PAIR**: `dt_client_media_kek_updates_total{source="kek_update"}`
  rising while this stays flat means rotations are happening and nothing is
  being retained — an audio gap at every rotation. **Neither series alone says
  anything**, so the panel reads this AGAINST that one on one panel (Group B, panel
  only); a panel of this counter by itself would not be a surface for it. It watches the opposite
  failure from `dt_client_media_kek_retention_violations_total` (retaining too
  few, rather than too many).
- **A counter, not a gauge — deliberately.** The story originally planned a
  retained-generations gauge over `{1, 2}`; with N browsers writing one stream
  identity (no per-instance label, §11) a gauge is last-writer-wins, so it would
  report one arbitrary browser's state. Use `increase()` over a rotation window.

### `dt_client_media_roster_key_rebinds_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: Changes to a LIVE sender's roster key — **one increment per
  event, not per purged key**. A first binding (new sender, or keyless→key) and
  an equal-bytes update are not counted.
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `outcome` — a per-metric vocabulary, two values that point at
  DIFFERENT fixes and carry DIFFERENT contracts:
  - `rebind` — the live `sender_id` bound to DIFFERENT, well-formed key bytes.
    MC never legitimately rebinds a LIVE id. It DOES reissue an id to a new
    identity after a KEK-epoch reset (story 2 R-16), but only one whose holder
    has left, and that holder's `ParticipantLeft` normally arrives first, so the
    reissue is a FIRST binding — not counted. **Near-zero, NOT
    reads-zero-forever.** A non-zero reading has three causes: an MC defect, an
    injected roster update, or a `ParticipantLeft` MC dropped under outbound
    backpressure (roster updates are sent with `try_send`), so this client saw
    the reissued id bound to a new key with no prior removal.
    The third cause REQUIRES a sender-id-exhaustion epoch reset in that meeting
    (`mc_meeting_kek_generated_total{trigger="sender_space_exhausted"}`; ids are
    reissued only under a later generation, `media_admission/epoch.rs`). No
    reset rules it OUT. `mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_left"}`,
    read over MC's process lifetime, only **supports** it; a short-window zero
    rules nothing out, because the lost Left can precede the reissue by hours.
    That counter is fleet-wide and per-mailbox, so it never confirms that any
    individual increment here was a lost leave. The delivery
    gap behind the third cause is filed in `docs/TODO.md` (roster removals are
    droppable). Key hygiene holds on all three: the purge below runs either
    way.
  - `downgrade` — a present key replaced by an empty, wrong-width or unusable
    one. **NOT zero-forever**: MC publishing an empty key is a documented
    occurrence (see `no_roster_entry` under `dt_client_media_frames_dropped_total`),
    which is exactly why it is split out — a merged counter could carry no
    alert contract without firing on a known condition.
- **Alert on ONE arm**: `MCClientRosterKeyRebind` (warning,
  `infra/docker/prometheus/rules/mc-alerts.yaml`), presence-shaped on
  `outcome="rebind"` — Group A. `rebind` is **near-zero, NOT zero-forever**: the rule
  comment lists all three causes, including the lost-`ParticipantLeft`-plus-reissue
  path, with `mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_left"}`
  as supporting evidence only. The decisive check is its necessary condition: a
  sender-id-exhaustion epoch reset (`trigger="sender_space_exhausted"`); none rules it out. `downgrade` is expected
  non-zero and is panel-only.
- **Effect**: the sender's cached unwrapped transmit keys are purged (zeroized),
  and the entry is known-keyless until the new key imports, so its frames drop
  as `no_roster_entry` in that window. The purge spans **every** KEK-generation
  scope (an older retained scope holds the departed holder's keys). **Replay
  state is retained** — no roster path touches it, in any scope. Roster-held identity keys are **trust-on-first-use**; this
  counter records a change of binding, it says nothing about which binding is
  authentic.

### `dt_client_media_capture_source`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Gauge, value `1`.
- **Description**: What feeds this client's send path. A **SAFETY OBSERVABLE**:
  a `test_tone` series outside a dev environment means a test-tone build
  (story 2 R-7, Vite build-time define `__DT_TEST_TONE__`) is serving real
  users, whose microphones are then not being sent at all.
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `mode` — `microphone` | `test_tone`, a closed, bounded,
  identity-free vocabulary (`MediaCaptureSourceMode` in
  `packages/sdk-core/src/media/setup/mediaMetrics.ts`). The value is a
  **build-time** property of the bundle, not per user. The `test_tone` token
  exists in the bundle only inside the define's gate, so a production bundle
  cannot emit it (asserted by `packages/web-app/tests/bundle-content.test.ts`).
  Row in `docs/observability/label-taxonomy.md`.
- **`microphone` means the default microphone path OR an embedder-injected
  capture factory** (a Playwright fake, a processed stream, ...); only the
  define-gated built-in tone reports `test_tone`. So the safety signal proves a
  test-tone build is EMITTING the tone, not merely that a build is test-tone: an
  injected factory in a `__DT_TEST_TONE__` build still reports `microphone`
  (`session/mediaSelection.ts:selectCaptureSource`).
- **THE SIGNAL IS THE PRESENCE OF THE `mode="test_tone"` SERIES, NOT ITS VALUE.**
  The value is always `1` and, because every browser writes one stream identity
  (no per-browser label, §11), the stored value is last-writer-wins: **it is not a
  count of browsers** and `sum()` over it is not "how many browsers run the tone".
  Only the active mode's series is emitted. A microphone build never
  writes a `test_tone` series at `0`: the signal is the series' PRESENCE, and a
  zero-valued series would make presence lie. Read it as
  `count(dt_client_media_capture_source{mode="test_tone"}) > 0`, or
  `sum by(mode)(...)` on a panel.
- **A gauge, and that is deliberate here** (the other story-2 client signals
  are counters because N browsers at one stream identity make a gauge
  last-writer-wins): last-writer-wins is harmless when every writer writes `1`
  and only the set of `mode` values matters.
- **Cadence**: set when the media pipeline starts and re-set on every
  export-interval tick of the pipeline's own timer (the SDK exports DELTA, and a
  last-value gauge is exported only for an interval in which it was recorded);
  the timer stops at teardown so a finished session does not pin the series.
  The pipeline timer and the OTel reader interval are separate clocks, so a
  single export can miss a recording: **presence is judged over the lookback
  window, not per scrape.**
- **Panel**: `infra/grafana/dashboards/client-media.json`. No alert —
  deliberate: dev and test environments legitimately carry `test_tone`, and the
  environment dimension is not on the series.

### `dt_client_media_receive_source_deficit_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter. **Unit: assignment-intervals.**
- **Description**: Per export interval, the number of **ACTIVE** receive
  assignments from which this client decoded **no** frame in that interval. An
  active assignment is a declared slot to which MC has assigned a sender and
  which MC has not marked source-muted (`slot_state = active`); NOT the declared
  slot count N. Observed decode activity is the receiver's ground truth, and its
  divergence from MC's claim is the signal: mirroring slot state would read
  healthy exactly when MC says active and nothing decodes.
- **Grace rule**: an assignment counts only if it was already active at the
  previous tick — i.e. it has been active for a full interval — so a join or a
  slot re-map does not tick the counter spuriously.
- **Reading it**: `rate(dt_client_media_receive_source_deficit_total[5m]) *
  export_interval_s` is the mean number of silent active assignments across the
  fleet (`export_interval_s` = the SDK's metric export interval,
  `DEFAULT_METRIC_EXPORT_INTERVAL_MS` in
  `packages/sdk-core/src/config/clientConfig.ts`, read by the tick through
  `getMetricExportIntervalMs()`). Premise: the encoder runs with DTX off
  (`lifecycle/muteState.ts`), so a live, unmuted sender always produces frames
  and zero decoded frames is a real fault, not silence.
- **Labels**: per-kind base only (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`). **No sender, slot or mode label** — ever.
- **A counter, not a gauge — deliberately.** N browsers with identical label sets
  (no per-browser label, ADR-0036 §11) write one stream identity, so a gauge is
  last-writer-wins at the collector: one healthy browser's `0` would erase a
  starving browser's deficit. A counter's deltas sum in the collector instead. **The
  §11 corollary: the collision revealed the metric was shaped wrong, not that §11
  was wrong** — see `dt_client_media_kek_retention_violations_total`.
  Initialised with `add(0)` at pipeline start, so `rate()` has a series before
  the first deficit.
- **Blind spot**: a declaration MC rejects whole produces ZERO active
  assignments, so this reads 0. Since story 3 MC truncates an over-cap
  declaration instead (excess slots `unavailable`, never active); a whole
  rejection is now only a malformed declaration — read it on
  `mc_media_receive_capability_declarations_total{outcome}` (story 2's
  `slot_count_over_cap` is retired since MC-A).
- **Panel**: `infra/grafana/dashboards/client-media.json`. Triage:
  `docs/runbooks/client-dev-local.md` (receive-source deficit).

### `dt_client_media_capture_failures_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base (`client_version`, `org_id`, `key_custody`, `media_kind`, `content_kind`)
  + `outcome`. **`outcome`, not `reason`** (story 3 C-A1, taxonomy owner's ruling):
  `reason` is reserved for the two per-FRAME drop families
  (`docs/observability/label-taxonomy.md`), and a capture failure is not a frame
  drop. A per-metric vocabulary — each value names a distinct remedy.
- **Permitted values** (`MEDIA_CAPTURE_FAILURE_OUTCOMES` in `mediaMetrics.ts`, tied
  in both directions to `media/setup/captureFailure.ts:CaptureFailure`):
  `permission_denied`, `no_device`, `device_unavailable`, `unsupported`,
  `platform_unsupported`, `unknown` (a failed acquisition, classified from the
  platform error's NAME only) and `ended` (a track that stopped on its own
  mid-call: unplugged, revoked).
- **Counting point**: audio emits on a failed capture start or device swap, and on
  a track ending. Video (camera or test pattern, story 3 C-A2, R-19) emits on a
  failed acquire or re-acquire and on a track ending mid-call; the participant is
  then presented as video client-muted with NO automatic retry (only the next
  directive restore edge — never after `permission_denied` /
  `platform_unsupported` — or a user unmute tries again), so one failure is one
  increment, never a loop. One increment per failure.
- **Lazily created — no zero-initialisation**: an ABSENT series means no failures
  yet, not a broken pipeline. Panels MUST tolerate absence (`or vector(0)`) rather
  than render "No data".
- **No device, sender, slot or stream dimension** — ever.
- **Alert**: none, by decision (story 3 OBS-B: the user's environment). **Panel**:
  `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_keyframe_requests_received_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base + `outcome` — a per-metric vocabulary, declared IN FULL
  now (`MEDIA_KEYFRAME_REQUEST_OUTCOMES`). The five per-kind values are
  `honoured`, `honoured_counter_ahead`, `stale_counter`, `min_interval`,
  `not_sending` (typed `MediaKeyframePerKindOutcome`). `malformed` belongs to the
  same vocabulary but lives ONLY on `..._keyframe_requests_unattributed_total`: a
  malformed request names no kind.
- **Counting point**: one increment per MH `KeyframeRequest` (the
  `MhServerMessage` read on the MH control stream, `media/MediaTransport.ts`)
  whose `stream_number` is the directed stream of a PUBLISHED kind; the kind is
  that stream's. Requests with no attributable kind count on
  `dt_client_media_keyframe_requests_unattributed_total` instead.
- **Story 3 C-A2**: a request for the directed VIDEO stream is classified by the
  keyframe gate (`media/lifecycle/keyframePolicy.ts`): `not_sending` unless the
  stream is directed with non-empty targets, the carrying handler (the
  connection the request was READ on) is in the current target set and video is
  not client-muted — a request never starts capture; `stale_counter` for a
  counter behind the current group; `min_interval` when held as the stream's
  single deferral (counted ONCE at receipt; the keyframe it may later produce is
  counted on `dt_client_media_keyframes_produced_total{source="request"}`);
  `honoured` / `honoured_counter_ahead` when keyed now. A request for the AUDIO
  stream is `not_sending` on the audio handle (audio has no keyframes).
- **NOT zero-initialised** (story 3 E4 ruling): a `media_kind="video", content_kind="main"` series before
  video flows would let the video read-back pass vacuously, and audio has no
  keyframes.
- **Never summed by `outcome`** with `..._keyframe_requests_unattributed_total`:
  `outcome` is a per-metric vocabulary (`label-taxonomy.md`, the `outcome` row).
- **No GoP counter, stream number, slot or sender in any label** (ADR-0036 §11).
- **Alert**: none, by decision (story 3 OBS-B: `honoured_counter_ahead` is diagnostic; the storm alert `MHVideoKeyframeStorm` is MH-side). **Panel**:
  `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_keyframe_requests_unattributed_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base (kind-free; see §`media_kind` + `content_kind`) + `outcome`, exactly
  `not_sending` (a well-formed request naming a stream number that is no
  published kind's directed stream) and `malformed` (undecodable, oversized,
  empty or an unknown variant on the MH control stream — a framing failure also
  stops that handler's control loop).
- **Kind-free because the subject has no kind**: an unattributable request names
  no published stream.
- **Zero-initialised at join** for both outcomes; reads zero on a conforming MH.
  Non-zero `malformed` is a handler (or path) defect.
- **Never summed by `outcome`** with `..._keyframe_requests_received_total`
  (per-metric `outcome`, `label-taxonomy.md`).
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_mh_control_channel_ended_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base (kind-free) + `outcome`, exactly `reset` (MH reset the
  control stream, or the connection was lost) and `finished` (MH finished its
  send half) — `MEDIA_MH_CONTROL_CHANNEL_ENDINGS`.
- **Counting point**: a handler's MH control stream (the connect bidi stream after
  `MhConnectRequest`) ended while this client was NOT tearing down
  (`media/MediaTransport.ts`). From then on that handler's keyframe requests are
  never received — and since story 3 amendment 4 makes keyframes event-driven
  with no retry, a dead control channel means video that never recovers.
  This client's own teardown is never counted.
- **A connection loss increments it too** (`reset`): read it AGAINST the
  connection-loss signals; outside a connection loss it reads zero.
  Zero-initialised at join for both outcomes.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_send_directive_kind_missing_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only — `media_kind` is the PUBLISHED kind the directive
  omitted.
- **Counting point**: one increment per `SendDirective` whose NON-EMPTY `streams`
  omits a kind this client publishes — a protocol fault (story 3 wire freeze:
  every published kind is always listed; withdrawal is an empty target set, never
  removal). The kind FAILS CLOSED (sends nothing) and a typed `mediaFault` is
  raised once per episode.
- **Reads zero forever against a conforming MC.** Since MC-A every published kind
  is always listed (unwatched = empty targets), so a conforming MC never sends an
  empty `streams`. Since C-A2 (shim c deleted) an empty `streams` list is counted
  here once per published kind like any other omission; a receive-only
  participant publishes nothing and is never counted. Alertable at `> 0`.
- **Zero-initialised at join** for each published kind (video included when video
  is published).
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_keyframes_produced_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base + `source` — a per-metric vocabulary
  (`MEDIA_KEYFRAME_SOURCES` in `mediaMetrics.ts`): `directive_start` (a directed
  start or resume, or a target added to an active stream — a target with no group
  in progress), `request` (an accepted MH `KeyframeRequest`), `abandonment` (the
  publisher re-keying after an abandonment IT decided, its per-target backlog
  cap). Never folded together: the split keeps a lossy-uplink keying loop
  (`abandonment`) distinguishable from a request storm (`request`). `source` also
  names `dt_client_media_kek_updates_total`'s `join_response | kek_update`; the two
  are **never summed by `source` across series**.
- **Counting point**: once per keyframe, at the keyframe gate's DECISION
  (`media/lifecycle/keyframePolicy.ts`), bounded by max(directed
  `min_keyframe_interval_ms`, the compiled 100 ms floor). A **merged deferral is
  counted ONCE**, under the cause that created it (or the earliest surviving
  merged cause if that one lapsed by fire time). An MH STOP_SENDING or refusal
  never produces an `abandonment` keyframe (MH's decision; MH requests when it
  wants the stream again). An unsolicited platform key chunk is not a decision and
  is not counted here (it restarts the gate's interval clock).
- **Zero-initialised** for all three `source` values on `media_kind="video", content_kind="main"` when
  a video stream is FIRST DIRECTED (never at join: no video series before video
  flows). Audio never emits it.
- **No GoP value, timing, stream number or sender** in any label.
- **Alert**: none, by decision; the diagnosis panel for `MHVideoKeyframeStorm` (`request` vs `abandonment`). **Panel**:
  `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_send_groups_abandoned_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only. No depth, size or target dimension.
- **Counting point**: one increment per PUBLISHER-DECIDED abandonment — a target
  whose unsent backlog on an OPEN group stream crossed the per-target cap
  (`media.egress.videoMaxBacklogFrames` / `videoMaxBacklogBytes`), so the
  publisher RESET that group stream (never finished it) and owes the target a new
  group (`media/pipeline/videoEgress.ts`).
- **EXCLUDES the peer's decisions**: an MH STOP_SENDING or refused group stream, a
  rejected open and a lane whose stream open never completed (MAX_STREAMS
  starvation) are counted on `dt_client_media_send_groups_stopped_total{outcome}`
  instead. MH's own ingress refusals are on `mh_media_frames_dropped_total`
  (`reason="stream_rate_limited"` and the other ingress tokens); the MAX_STREAMS
  stall is counted NOWHERE on MH (quinn enforces it), so
  `send_groups_stopped_total{outcome="open_stalled"}` is its only signal. A flat
  value here does NOT mean the peer refused nothing.
- **Zero-initialised** on `media_kind="video", content_kind="main"` when a video stream is first
  directed. Read against `rate(dt_client_media_keyframes_produced_total{source="abandonment"})`.
- **Alert**: none, by decision; the fleet signal is `MHVideoSubscriberBacklogResets`. **Panel**:
  `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_send_groups_stopped_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base + `outcome` — a per-metric vocabulary
  (`MEDIA_SEND_GROUP_STOP_OUTCOMES`): `peer_stopped` (MH STOP_SENDING, or a group
  write failed in any way), `open_failed` (the group stream open was rejected),
  `open_stalled` (the per-target backlog cap tripped while the open was still
  pending — stream credit never arrived). No target or handler dimension.
- **Counting point**: once per transition of a target INTO `mh_stopped`
  (`media/pipeline/videoEgress.ts`) — bounded per group, never per frame. Such a
  target gets NO publisher re-key (whoever decides an abandonment repairs it) and
  rejoins at the next group started for another reason (an MH request). A target
  the client holds no transport to stays on `dt_client_media_send_dropped_total
  {reason="not_connected"}`.
- **`open_stalled` is the ONLY signal for MAX_STREAMS starvation**: quinn enforces
  the limit, and MH has no event to count (`mh_media_uni_streams_per_connection_limit`).
- **Zero-initialised** for all three outcomes on `media_kind="video", content_kind="main"` when a video
  stream is first directed. Never summed by `outcome` across series.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_encode_queue_dropped_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only.
- **Counting point**: one increment per CAPTURED video frame dropped BEFORE encode
  because the encoder already held more than `media.egress.videoMaxEncodeQueue`
  frames (a CPU-starved or throttled tab). Pre-encode, per captured frame, NOT per
  lane; never part of the send-drop ratio. A pending keyframe is not lost: it
  rides the next encoded frame. Mirrors `dt_client_media_decode_queue_dropped_total`
  on the other side.
- **Audio never emits it**: audio has no pre-encode bound.
- **Zero-initialised** on `media_kind="video", content_kind="main"` when a video stream is first directed.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_keyframe_min_interval_clamped_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only.
- **Counting point**: once per video send-directive RECEIPT whose
  `min_keyframe_interval_ms` is below the client's compiled floor
  (`clientConfig.ts:KEYFRAME_MIN_INTERVAL_FLOOR_MS`, pinned equal to MC's
  `MIN_KEYFRAME_INTERVAL_MS_FLOOR` by `scripts/guards/simple/validate-keyframe-floor-sync.sh`)
  and was raised to it. A WARN with the two config values fires once per session.
- **Reads zero against a correct MC** (MC never directs below its own floor), so
  non-zero is a drift or hostile-controller signal.
- **Lazily created**: panels use `or vector(0)`. **Panel only, no alert** (task text).

### `dt_client_media_encoder_errors_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only — no `reason` (WebCodecs gives no bounded one).
- **Counting point**: an encoder's error callback, or an encoder that could not be
  built (audio: the Opus factory rejected; video: the DIRECTED configuration). Event-once per encoder instance:
  the fault is fatal for that kind's send path (audio: the pipeline stops; video:
  video publishing stops). Both kinds emit it (the audio Opus encoder's `onError`
  is wired too), mirroring `dt_client_media_decoder_errors_total`.
- **Lazily created**: panels use `or vector(0)`.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_send_directive_encoding_refused_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: per-kind base only. **No field label**: the lifecycle WARN names the
  missing field (`codec`, `width`, `height`, `frame_rate`, `max_bitrate_bps`,
  `min_keyframe_interval_ms`).
- **Counting point**: once per send-directive receipt whose VIDEO stream is missing
  (absent or 0) any required encoding field, or names a codec other than VP8
  (`session/mediaWiring.ts:validateVideoEncoding`). There is no client default for
  any video encoding value: the stream is refused, video fails closed (camera
  off), and a typed `config` fault is raised once per episode.
- **Reads zero against a conforming MC** (`VideoEncoding` always sets all six).
- **Lazily created**: panels use `or vector(0)`.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_send_directive_header_version_refused_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Labels**: session base only (kind-free: one refusal refuses the WHOLE
  directive, so it is counted once, never once per kind).
- **Counting point**: one increment per `SendDirective` whose `header_version` this
  client cannot send (`frameCodec.ts:isSupportedHeaderVersion`; v3 is the only
  version). The directive is refused fail-closed (nothing sent) and the pipeline
  raises its existing `config` fault.
- **Reads zero forever** against a conforming MC; **alertable at `> 0`**.
  Zero-initialised at join.
- **Alert**: none, by decision (story 3 OBS-B; `docs/observability/alerts.md` §Deliberate absences). **Panel**: `infra/grafana/dashboards/client-media.json`.

### MH connection lifecycle (story 4 C2, telemetry contract R-42)

The client's per-handler transport lifecycle (`media/MediaTransport.ts`, per-ref
tracker in `media/transportTelemetry.ts`) is the ONE source of every series in this
group. The slot continuity tracker (`session/slotContinuity.ts`) drives
`dt_client_media_resume_ms`. Every client-observed handler fact comes from transport
events, never from frame silence. All names and vocabularies are declared in
`packages/sdk-core/src/media/setup/mediaMetrics.ts`, which is the SSoT. The values
below are listed for the reader and are not a second definition.

**Labels.** The six `dt_client_mh_*` / `dt_client_time_to_first_mh_connected_ms`
series are **kind-free session series**. They take the bag `client_version`,
`org_id`, `key_custody=operator` from `MediaSessionMetrics` (wrappers
`#sessionCounter` / `#sessionHistogram`), plus the listed discriminators, and carry
no `media_kind` / `content_kind` key at all: a handler transport carries every kind
at once. `dt_client_media_resume_ms` is **per kind** (per-kind base via
`MediaKindMetrics`). None carries a handler ref, handler URL, slot id, sender or
meeting dimension (`docs/observability/label-taxonomy.md` §No per-handler dimension
on client media metrics). `phase` and `cause` are datapoint-only keys (GC
`MEDIA_DATAPOINT_EXTRA`, collector `keep_keys` group 2, charset/length rewrite to
`invalid` like `outcome`).

**Local teardown emits nothing.** `disconnect()` / leave / SDK disposal records
no `dt_client_mh_connection_total` outcome and no `dt_client_mh_disconnects_total`
cause. An in-flight reconnect or resume episode at teardown ends `abandoned`. A
user leaving is not a handler fault.

**What a planned transfer looks like.** In a make-before-break transfer the
client dials the new handler (`phase="added"` → `connected`). MC then sends the
set WITHOUT the old handler FIRST and the moved assignments right after
(`crates/mc-service/src/actors/meeting/health.rs` `remove_handler_for`:
`broadcast_handler_set` then `flush_views`), so the old ref leaves the set
(`dt_client_mh_disconnects_total{cause="directed_removal"}`) while slots still
name it. The client HOLDS the overlay for that follow-up assignment
(`media.handlers.removalGraceMs` — only for a still-connected ref with another
member connected): it names the connected new handler, so **no slot shows the
reconnecting overlay**. A `dt_client_media_resume_ms` episode
**does** start at the removal (by contract) and ends `resumed` at the first frame
via the new handler — it measures the planned **blip**. The client cannot tell a
planned blip from crash darkness; read `mc_media_handler_migrations_total{trigger}`
for the mix.
Brief `dt_client_media_frames_dropped_total{reason="duplicate_cross_transport"}`
may appear during the overlap. A crash looks different: `cause="transport_loss"`
or `"handler_released"`, a `dt_client_mh_reconnect_duration_ms` timer and, for
Active slots, a `dt_client_media_resume_ms` episode.

**Rollout and stale tabs.** Server side (GC + collector) first, then the bundle.
Revert in the opposite order: bundle first. GC's `phase`/`cause` keys, the collector
allowlist and the bundle's label change revert as one unit, because a partial revert
silently merges series. A tab still running a pre-C2 bundle emits
`dt_client_mh_connection_total{status, mh_index_bucket, meeting_id_hash}`.
`status` and `mh_index_bucket` are stripped (GC forwards neither) and
`meeting_id_hash` is never kept (collector `keep_keys`). The datapoint would
therefore arrive as a label-less count indistinguishable from "a dial happened".
The collector's `filter/client_mh_connection_stale_tab` processor drops any
`dt_client_mh_connection_total` datapoint lacking `outcome` or `phase`: **a stale
browser bundle must be ABSENT, not WRONG** (same principle as the temporality gate;
the processor's ANCHOR points here). `scripts/otel-collector/acceptance.sh` proves
it in one run: an old-shaped writer is absent in storage and a new-shaped writer
is present. Every panel over these series still groups `by (phase, outcome)` /
`by (cause)` / `by (outcome)`, so a label-less row could never inflate a ratio.

### `dt_client_mh_connection_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: one outcome per DIAL of a media handler, every dial. The dials
  are the join-time dials, a newly added handler, and redials (after a loss, after
  a park release, or after an in-flight refresh).
- **Labels**: kind-free session base +
  - `phase` (`MH_DIAL_PHASES`): `join` (dials started by the initial arm), `added`
    (a handler that joined the set after arm), `redial` (redial timer, park
    release, in-flight-refresh dial).
  - `outcome` (`MH_DIAL_OUTCOMES`): `connected`, `wrong_handler`,
    `binding_conflict`, `mc_unavailable`, `handler_released`, `declined`,
    `transport_failure`, `timeout`, `aborted_by_removal`, `contract_fault`.
    Close-code outcomes come from `MhCloseCode` through one total projection
    (`closeCodeToken`), the same lower-cased, prefix-stripped names MH's
    `CloseCode::as_label()` uses. A zero or unknown code is `contract_fault`. A
    failure with no close code is `transport_failure`. `timeout` is the connect
    timeout. `aborted_by_removal` is a dial whose handler left the set before it
    finalised.
- **`connected` means "survived the admission window", not "handshook".** A
  handshake is PROVISIONAL. The outcome finalises at the first of these:
  - an MH close inside `media.handlers.admissionWindowMs` (default 2000 ms; clientConfig) gives
    that close's code outcome, never a disconnect;
  - the window elapsing gives `connected`, and the session is now ESTABLISHED.

  The window is fixed because MH sends no admission ack, so a refusal arriving
  AFTER the window shows as `connected` plus
  `dt_client_mh_disconnects_total{cause=<code>}`. It is misattributed between the
  two series, never lost. Removal, no-code loss and 0/unknown codes inside the
  window give `aborted_by_removal`, `transport_failure` and `contract_fault`, with
  no disconnect. The public `connected` event and status report timing are
  unchanged: they fire at handshake.
- **Cardinality**: 3 phases × 10 outcomes = **30** per `{client_version, org_id}`.
  **Zero-initialised** at join (all 30), so a healthy fleet reads present-at-zero
  failure cells.
- **Read it**: `sum by (phase, outcome) (increase(...))`. Rising
  `wrong_handler` / `binding_conflict` / `mc_unavailable` / `timeout` routes to the
  server-side scenario in `docs/runbooks/client-dev-local.md` §F31.
- **Stale tabs**: see §MH connection lifecycle. Old-shaped datapoints are dropped
  at the collector (`filter/client_mh_connection_stale_tab`).
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_mh_dial_duration_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. **Unit: ms**, one observation per dial.
- **Description**: dial start → handshake (`outcome="connected"`), or dial start
  → failure / MH close (`outcome="failed"`, including a provisional handshake
  closed inside the admission window). The `connected|failed` projection is
  derived from `MH_DIAL_OUTCOMES` (`MH_DIAL_DURATION_OUTCOMES`).
- **Labels**: kind-free session base + `phase` (`MH_DIAL_PHASES`) + `outcome`
  (`connected`, `failed`).
- **Buckets**: `MH_DIAL_DURATION_BUCKETS_MS` (SSoT; reaches past connect timeout
  + the admission window's range max — a provisional dial closed late in the
  window is `failed`, measured to the close; pinned by test). Changing a boundary
  splits the `le` series across client versions.
- **Cardinality**: 3 × 2 = 6 label sets × (13 buckets + `+Inf`, `_sum`, `_count`).
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_time_to_first_mh_connected_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. **Unit: ms**, at most one observation per session.
- **Description**: `MeetingSession.join` start → handshake of the first dial
  that FINALISES `connected` (survived the admission window). A refused first
  dial is never observed here. A session that never establishes a handler emits
  nothing. Includes join-retry time (user-perceived).
- **Labels**: kind-free session base only. It is a media-path series and is no
  longer a frozen-roster member (left in story 4 C2). It has no meeting dimension.
- **Buckets**: `MH_TIME_TO_FIRST_CONNECTED_BUCKETS_MS` (SSoT).
- **Usage**: client-perceived time-to-**connect**-readiness. It measures the
  handshake, **before any media frame exists**. Read
  `dt_client_time_to_first_media_frame_ms` for the wire boundary.
- **Stale tabs**: no shape filter. Once stripped, an old tab's row has the same
  labels, but a pre-C2 bundle observed the FIRST handshake even when that dial was
  then refused, so it **reads low when the first dial was refused** (by up to the
  redial time, not bounded by the admission window) — transient until old tabs
  reload. **Rollout caveat:** pre-C2 bundles used
  default OTel bucket boundaries, so until those tabs reload a `sum by (le)` mixes
  two `le` sets and the quantile is approximate. This is a transient artifact
  that ends when the last old tab reloads.
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_mh_disconnects_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: one count per end of an ESTABLISHED handler session (a dial
  that survived the admission window). Local teardown emits nothing.
- **Labels**: kind-free session base + `cause` (`MH_DISCONNECT_CAUSES`):
  `transport_loss` (connection lost, no close code), `directed_removal` (the ref
  left the handler set and the client closed it), `handler_released`,
  `wrong_handler`, `binding_conflict`, `mc_unavailable`, `declined` (MH close
  codes), `contract_fault` (code 0 or unknown).
- **Lost-handler count = `cause=~"transport_loss|handler_released"`**: the ONE
  `isHandlerLoss` predicate in `mediaMetrics.ts`, also the trigger for
  `dt_client_mh_reconnect_duration_ms`. A `handler_released` close is observable
  only while the ref is still in the set. After a directed removal the client has
  already closed, and the server's later close is not a second event.
- **Cardinality**: 8. **Zero-initialised** at join.
- **Panel**: `infra/grafana/dashboards/client-media.json` (by cause, and lost
  handlers).

### `dt_client_mh_reconnect_duration_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. **Unit: ms**, one observation per disruption per handler.
- **Description**: per handler ref, from the loss of an in-set ESTABLISHED handler
  (`isHandlerLoss`) to one of:
  - `reconnected`: the same ref's next dial FINALISES connected, valued to its
    handshake;
  - `removed`: the ref left the set;
  - `abandoned`: session end, or the published cap
    `media.handlers.reconnectAbandonMs` (clientConfig; default and inclusive range in the single table at `packages/web-app/README.md` §Media-handler set reconcile).
- **Labels**: kind-free session base + `outcome` (`MH_RECONNECT_OUTCOMES`).
- **Buckets**: `MH_DISRUPTION_BUCKETS_MS` (SSoT, shared with
  `dt_client_media_resume_ms`; its top finite bound covers the cap range).
- **Cardinality**: 3 label sets.
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_mh_non_member_refs_total`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Counter
- **Description**: one count per non-member `handler_ref` in a FRESHLY received
  message (ADR-0039 §4 "non-member counted + ignored"). Not counted: ref 0 on a
  no-edge slot state (the proto's "no edge", not a fault), and re-checking a held
  assignment after a set change (a removed ref is stale, not a fault). The
  once-per-session `[dt-signaling-contract]` console WARN stays alongside it.
- **Labels**: kind-free session base + `source` (`MH_NON_MEMBER_SOURCES`):
  `send_directive`, `stream_assignment`. A per-metric vocabulary, never summed
  by `source` with other `source` series.
- **Any nonzero rate is an MC contract defect.** Zero-initialised at join (2).
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_media_resume_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram. **Unit: ms**, one observation per slot episode.
- **Description**: the client-observed media-dark window per slot. It is the truth
  for "how long did this slot go dark across a handler disruption". It starts at
  transport loss, or at a set change removing the handler the slot's assignment
  names, and **only for slots Active (with a ref) at episode start**. Solo and
  receive-only clients start no episode. A planned transfer DOES start one (MC
  removes the old handler before it moves the edges): it records the planned
  blip, mixed with crash darkness in one series — split them with
  `mc_media_handler_migrations_total{trigger}`. It ends with one of:
  - `resumed`: first presentation via any transport other than the lost one
    (another handler, or the same ref after it reconnects), same sender (audio:
    first played frame; video: first decoded frame); a frame still draining from
    the lost or removed transport never ends it;
  - `reassigned_away`: the next assignment is not Active or names a different
    sender;
  - `abandoned`: session end, or the published cap
    `media.handlers.resumeAbandonMs` (clientConfig; default and inclusive range in the single table at `packages/web-app/README.md` §Media-handler set reconcile).
- **Not the overlay.** The UI's reconnecting overlay clears at
  `media.handlers.reconnectingCapMs` (same table; must not exceed
  `resumeAbandonMs`), and a planned-shape removal HOLDS it for
  `media.handlers.removalGraceMs` (< `reconnectingCapMs`). Both are display
  timings: the hold delays only the overlay, the resume episode still starts at
  the removal.
- **Labels**: per-kind base (`media_kind`, `content_kind`) + `outcome`
  (`MEDIA_RESUME_OUTCOMES`). No slot id, no sender, no handler.
- **Buckets**: `MH_DISRUPTION_BUCKETS_MS` (SSoT).
- **Cardinality**: 3 outcomes × kinds (×2 once video is directed).
- **Panel**: `infra/grafana/dashboards/client-media.json`.

### `dt_client_time_to_first_media_frame_ms`
- **Exported**: yes — reaches Prometheus through the collector's metric-name allowlist (`infra/services/otel-collector/collector.yaml`).
- **Type**: Histogram
- **Description**: Wall-clock ms from media pipeline start to the first media
  frame **of that kind** arriving at the wire. **Unit: one sample per kind per
  session** — once video emits, one join yields one `audio` and one `video` sample,
  never two samples of one quantity; read it `by (media_kind, content_kind)`.
- **Labels**: the **media-path per-kind** set (`client_version`, `org_id`,
  `key_custody`, `media_kind`, `content_kind`). **NOT a frozen-roster member**. Since story 4 C2
  `dt_client_time_to_first_mh_connected_ms` is not one either. The two differ in what they
  observe (wire boundary vs handshake) and in label class (per-kind vs kind-free). Neither
  has a meeting dimension.
- **Buckets**: OTel defaults (no boundaries declared; deferred with the media dashboards).
- **OBSERVED, NEVER GATED (ADR-0036 §10).** No test asserts a wall-clock
  threshold against it, and none may: asserting an end-to-end latency target on a
  local cluster produces a permanent flake, ADR-0028 forbids quarantining quality
  gates, so the test would be deleted and the headline objective would end with
  ZERO coverage. Sampled from the start, so the measurement exists for every
  session rather than only for sessions that got far enough to be instrumented.
- **A HEALTHY VALUE HERE IS NOT EVIDENCE THAT AUDIO WAS HEARD — pair it with
  `dt_client_media_frames_accepted_total` before reading it as one.** This is a
  **wire-boundary** measurement, taken at the same point as
  `dt_client_media_frames_received_total`: `IngressPipeline.accept()` calls the
  observer as its FIRST statement, before decode, before signature verification,
  before decrypt. So a session in which every single frame is subsequently
  dropped still records a perfectly normal first-media time.
  That is not hypothetical. During ADR-0036 story 1's first end-to-end run this
  metric read **31 ms** while `frames_accepted` sat at **0** across 55 samples —
  every frame was arriving and being rejected `no_roster_entry` — and the pair
  was initially read as a broken counter rather than a broken receive path,
  by a reader with the source open. It is the entry most likely to be put on a
  dashboard on its own, and on its own it means only *datagrams are reaching
  us*. See §The receive-path accounting identity above for the three terms that
  together say whether media is actually working.

### No retention gauge — retention is derived, and W is in seconds end to end

**No gauge publishes client KEK retention, deliberately.** Retention is derived at
the client, in exactly one function, `deriveKekRetention` in
`packages/sdk-core/src/config/clientConfig.ts`: `min(W/2, KEK_RETENTION_CEILING_MS)`,
with `KEK_RETENTION_FLOOR_MS` substituted when W is absent or zero (the
`floor_substituted` outcome). A gauge would always be a function of W, and a
per-client gauge would be last-writer-wins (the §11 corollary above). Why a
retention was what it was is `dt_client_media_kek_retention_anomalies_total{outcome}`.

**W's chain, verified against code — all SECONDS, no conversion anywhere between them:**

| Home | Name | Unit |
|---|---|---|
| MC config | `MC_KEK_ROTATION_DEBOUNCE_SECONDS` → `Config::kek_rotation_debounce_seconds: u32` (`crates/mc-service/src/config.rs`) | seconds |
| MC runtime | `KekLifecycle::window_seconds` (`crates/mc-service/src/media_admission/rotation.rs`), the stored `u32` itself | seconds |
| Wire | `kek_rotation_debounce_seconds` (`uint32`, `JoinResponse` and `MeetingKekUpdate`, `proto/dark_tower/signaling/v1/signaling.proto`) | seconds |
| Metric | `mc_meeting_kek_rotation_window_seconds` (`window().as_secs_f64()`, a widening of the same seconds) | seconds |

The ONLY unit change in the whole path is inside `deriveKekRetention`, which turns
W/2 into the milliseconds its return value is expressed in. Nothing between MC's
config and the client's derivation converts.

### Operator surface for the task-7 counters — Group A / Group B (story 2 task 16)

Story 2 task 7 shipped six exported client counters and scheduled an operator surface
for one. All six are decided here; a panel nobody browses is not a surface for a
counter whose whole value is that something watches it.

**Group A — warning-tier ALERT plus panel** (`severity: warning` is the ticket tier):

| Counter (arm) | Alert | Why it is alerted |
|---|---|---|
| `dt_client_media_kek_retention_violations_total` | `ClientKekRetentionViolation` (`client-alerts.yaml`) | zero-forever tripwire against an SDK regression |
| `dt_client_media_kek_install_refusals_total{outcome="conflicting_key"}` | `MCClientKekConflictingKey` (`mc-alerts.yaml`) | the SOLE-OBSERVABLE witness of its arm |
| `dt_client_media_roster_key_rebinds_total{outcome="rebind"}` | `MCClientRosterKeyRebind` (`mc-alerts.yaml`) | near-zero, NOT zero-forever: a lost `ParticipantLeft` plus a reissue reaches it (correlator `mc_participant_outbound_messages_dropped_total{payload_kind="participant_update_left"}`) |

**Group A rules are PRESENCE-shaped, `sum(X{sel}) > 0`** — never `increase()`/`rate()`.
These are lazy DELTA series: absent until the first increment, first stored already
at 1, so a rate never sees the first event, which for a tripwire is the only one that
matters. `dt-guard client-metrics-export` (`tripwire_rate_wrapped`) enforces the shape.
Each rule comment names every known non-zero cause, and a newly found legitimate cause
is ADDED there — the rule is never retired or silenced for it.

**Group B — panel only** (`infra/grafana/dashboards/client-media.json`):

- `dt_client_media_kek_retention_anomalies_total` — `floor_substituted` and
  `ceiling_clamped` are expected-non-zero configuration/rollback states and are NEVER
  alert inputs (the shipped default W already sits at the ceiling).
- `dt_client_media_kek_install_refusals_total`'s other two arms, `older_generation`
  and `malformed`.
- `dt_client_media_decode_queue_dropped_total`.
- `dt_client_media_slots_unfulfilled` (story 3 C-B; single-writer gauge).
- `dt_client_media_kek_generations_retained_total`, read AGAINST
  `dt_client_media_kek_updates_total{source="kek_update"}` on one panel: rotations
  rising while retentions stay flat is the signal; neither series alone says anything.

---

## Bounded-event structured logs (R-26)

Console-only this story (the GC `/api/v1/telemetry` **log** signal is deferred).
The join logger (`logger.ts`) emits a fixed-shape record with a bounded `event`
enum: `join.started`, `join.signup_complete`, `join.gc_token_received`,
`join.signaling_ready`, `join.mh_connected`, `join.failed`, `join.completed`.

- **Required fields**: `meeting_id_hash`, `client_version`, `trace_id`, `event`,
  `duration_ms`, `failure_stage` (`duration_ms` / `failure_stage` only when
  applicable).
- **EXCLUDED** (never logged): email, password, **raw meeting id**, JWTs, MLS
  keys, user-agent (above DEBUG). The logger projects only the allowlisted
  fields, so a structurally-wider argument cannot leak PII (R-23 / R-26).

> **Scope** (R-26): governs *structured logs* (browser console / GC telemetry
> log signal) only. The server-side `auth_events` audit table on AC (email + IP
> + user-agent for sign-up/login) is a database audit trail per ADR-0020 —
> unchanged, NOT a structured-log channel.

---

## Telemetry configuration (R-19, R-24)

- **Single global providers**: one `MeterProvider` + one `WebTracerProvider`,
  configured once via `configureTelemetry({ telemetryEndpoint, env })`
  (`telemetryConfig.ts`).
  - **R-22 note**: the story names `MeetingSession.configure` as the entry
    point. `MeetingSession` (R-22) does not exist yet; the config entry point
    lives in `configureTelemetry` for now, and **R-22's `MeetingSession.configure`
    will delegate to it** (one line) — the named-in-spec API stays traceable.
- **Resource attributes**: `service.name=darktower-sdk-core`,
  `service.version=__SDK_VERSION__` (build-time define),
  `service.namespace=darktower`, `deployment.environment=<env>`.
- **Trace propagation (R-19)**: the global `W3CTraceContextPropagator` is
  registered at configure time. `injectIntoClientMessage` populates W3C
  `trace_parent` / `trace_state` (proto fields 20/21) on BOTH outbound
  `ClientMessage` (→ MC) and `MhClientMessage` (→ MH) envelopes via ONE
  injection path. The `dt_client.join` root span itself is created by a later
  task; this story provides the helper + providers.
- **OTLP export + keepalive (R-24)**: metrics export OTLP-HTTP/proto to
  `${telemetryEndpoint}/v1/metrics`. **keepalive** is honored by the OTel
  browser fetch transport **adaptively** (on by default; it backs off only above
  the browser's ~60 KB / 9-concurrent cumulative keepalive budget). It is NOT a
  constructor option on the modern browser exporter — there is no flag to pass.
  The join-flow payloads are tiny, so keepalive is active in practice (metrics
  survive a page-unload / navigation mid-join), which is R-24's intent.
  - **Verifiable path** (traced @ `@opentelemetry/exporter-metrics-otlp-proto`
    0.219.0): the package's `browser` field resolves the BROWSER exporter entry
    → `createOtlpFetchExportDelegate` → `createFetchTransport`, whose
    `FetchTransport.send()` sets the W3C-`fetch` `keepalive` flag per request
    against the browser budget. This is distinct from — and we deliberately do
    NOT use — the node exporter's `keepAlive` HTTP-agent connection-pooling
    option (wrong concept for a browser SDK).

---

## References

- **ADR-0011**: Observability standards and metric naming conventions
- **ADR-0028 §9**: Client architecture — `dt_client_` prefix
- **ADR-0024 §6.5**: Cross-boundary ownership (Pattern B named convention author)
- **User story**: `docs/user-stories/2026-05-02-browser-client-join.md` (R-19,
  R-24, R-25, R-26, R-27)
- **Implementation**: `packages/sdk-core/src/telemetry/`
- **CI guard**: `crates/dt-guard/src/ts_metric_naming.rs` (`ts-name-guard-dt-client`)
