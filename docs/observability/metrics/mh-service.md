# Media Handler Metrics Catalog

**Service**: Media Handler (mh-service)
**Implementation**: `crates/mh-service/src/observability/metrics.rs`
**Job Label**: `mh-service-local` (local development), `mh-service` (production)

All MH service metrics follow ADR-0011 naming conventions with the `mh_` prefix.

---

## GC Registration Metrics

### `mh_gc_registration_total`
- **Type**: Counter
- **Description**: Total GC registration (RegisterMH) attempts
- **Labels**:
  - `status`: Outcome (`success`, `error`)
- **Cardinality**: Low (2 values)
- **Usage**: Monitor registration success rate, detect GC connectivity issues

### `mh_gc_registration_duration_seconds`
- **Type**: Histogram
- **Description**: GC registration RPC latency
- **Labels**: None
- **Buckets**: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
- **Usage**: Monitor registration latency, detect slow GC responses

**PromQL example** - registration error rate:
```promql
sum(rate(mh_gc_registration_total{status="error"}[5m]))
  / sum(rate(mh_gc_registration_total[5m]))
```

---

## GC Heartbeat Metrics

### `mh_gc_heartbeats_total`
- **Type**: Counter
- **Description**: Total GC heartbeat (SendLoadReport) attempts
- **Labels**:
  - `status`: Outcome (`success`, `error`)
- **Cardinality**: Low (2 values)
- **Usage**: Monitor heartbeat success rate, detect staleness risk

### `mh_gc_heartbeat_latency_seconds`
- **Type**: Histogram
- **Description**: GC heartbeat RPC latency
- **Labels**: None
- **Buckets**: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000]
- **SLO Target**: p95 < 100ms
- **Usage**: Monitor heartbeat latency, detect network issues

**PromQL example** - heartbeat p95 latency:
```promql
histogram_quantile(0.95, rate(mh_gc_heartbeat_latency_seconds_bucket[5m]))
```

---

## Token Refresh Metrics

### `mh_token_refresh_total`
- **Type**: Counter
- **Description**: Total OAuth token refresh attempts
- **Labels**:
  - `status`: Outcome (`success`, `error`)
- **Cardinality**: Low (2 values)
- **Usage**: Monitor token refresh health

### `mh_token_refresh_duration_seconds`
- **Type**: Histogram
- **Description**: OAuth token refresh latency
- **Labels**: None
- **Buckets**: [0.010, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000]
- **Usage**: Monitor AC response times

### `mh_token_refresh_failures_total`
- **Expected-empty**: yes — every series is a token-refresh failure, zero when the token manager is healthy
- **Type**: Counter
- **Description**: Token refresh failures by error type
- **Labels**:
  - `error_type`: Error category (`http`, `auth_rejected`, `invalid_response`, `acquisition_failed`, `configuration`, `channel_closed`)
- **Cardinality**: Low (6 values)
- **Usage**: Diagnose token refresh failures

**PromQL example** - token refresh error rate:
```promql
rate(mh_token_refresh_total{status="error"}[5m])
```

---

## WebTransport Connection Metrics

### `mh_active_connections`
- **Type**: Gauge
- **Description**: Number of active WebTransport connections on this MH instance
- **Labels**: None
- **Usage**: Monitor connection load and capacity utilization
- **Same count as the accept gate**: it is the count the `MH_MAX_CONNECTIONS` gate reads, released when the handler task ends, including panic and abort (a `LiveGauge` slot moved into the task; published by delta, zero-initialised at boot). Before, the decrement sat after the handler's await, so an unwinding handler leaked both the gauge and a gate slot.
- **Dashboard**: MH Overview - Active Connections gauge

### `mh_webtransport_connections_total`
- **Type**: Counter
- **Description**: Total WebTransport connection attempts by outcome
- **Labels**:
  - `status`: Connection outcome — `accepted`, `rejected`, or `error`.
    - `accepted` is incremented at accept time (`webtransport/server.rs`), **before** the media-session decision, so it counts connections that were later declined too. This is why `sum(accepted)` is **not** a denominator for started media sessions — see the "Do not build a ratio against accepted connections" note under `mh_media_session_starts_total`, whose mechanism this is.
    - `error` means the connection **handler failed**. A deliberate, fail-closed **media-session decline is NOT an error** — it is counted at full resolution on `mh_media_session_starts_total{outcome}` and must never also land here. A decline returning `Err` from `close_declined_connection` would double-count it as `error` and, worse, feed the `{status!="accepted"}` immediate-rollback gate (`docs/runbooks/mh-deployment.md`) with expected fail-closed behaviour — a control that inverts under the fault it exists to catch (F9). The regression guard is `media_session_binding_integration.rs`'s decline arms asserting `status="error"` delta 0.
- **Cardinality**: Low — the three `status` values above.
- **Usage**: Monitor connection acceptance rate, capacity rejections, and connection errors
- **Dashboard**: MH Overview - WebTransport Connections by Status

### `mh_webtransport_handshake_duration_seconds`
- **Type**: Histogram
- **Description**: Duration from WebTransport session accept through JWT validation
- **Labels**: None
- **Buckets**: [0.010, 0.025, 0.050, 0.100, 0.200, 0.500, 1.000, 2.000, 5.000]
- **Usage**: Monitor handshake latency, detect slow JWKS lookups or TLS issues
- **Dashboard**: MH Overview - Handshake Latency P50/P95/P99

**PromQL example** - connection rejection rate:
```promql
sum(rate(mh_webtransport_connections_total{status="rejected"}[5m])) /
sum(rate(mh_webtransport_connections_total[5m]))
```

### `mh_webtransport_session_closes_total`
- **Type**: Counter
- **Description**: WebTransport SESSION closes MH initiated with an `MhCloseCode` (ADR-0039 §7) — one per intentional close: a declined session, a released meeting's session (`EndMeeting`; RELEASED verdicts and owner silence from MH-2), and from MH-3 a drain-deadline shed. The code travels as a `CLOSE_WEBTRANSPORT_SESSION` capsule (empty message), the only close a browser reads as `WebTransportCloseInfo.closeCode`.
- **Counting semantics**: one count = one close capsule MH **wrote** (not one delivered). It is recorded once, in the single emitter (`webtransport/close.rs::close_session`), right after the capsule write completes and BEFORE MH waits for the peer's reaction, all under ONE `CLOSE_SESSION_LINGER` (1 s) deadline — so a close whose wait expired (the capsule may still be lost under heavy loss) counts. NOT counted, and no code sent: a session already closed when MH went to close it (a client race), a capsule that could not be written, and a write that did not complete within the deadline (a peer withholding flow-control credit). Those sessions' declines are still on `mh_media_session_starts_total`.
- **Labels**:
  - `code`: `wrong_handler` | `binding_conflict` | `mc_unavailable` | `handler_released` | `declined` — the SAME tokens the client uses on `dt_client_mh_connection_total{outcome}`, so MH-sent and client-observed closes join. One home: `CloseCode::as_label` (the proto name, lowercased, prefix stripped; pinned by test). All five are zero-initialised. `wrong_handler` is emitted only by admission step (f): a `media_dial` token that passed EVERY earlier check (signature, claims, skew) but whose `aud` names another handler (story 4 MH-1); its count equals `mh_jwt_validations_total{token_type="media_dial",failure_reason="aud_mismatch"}` less skipped closes.
- **Relationships — do not double count**:
  - `code="declined"` is the union of (a) every `media_dial` credential failure at admission steps (a)–(e) — the peer always sees one generic DECLINED, and the failure KIND is on `mh_jwt_validations_total{token_type="media_dial",failure_reason}` and the server log only; (b) every pre-validation exit (unreadable, undecodable or non-connect first message), which **unauthenticated peers can drive at will** — so `code="declined"` must never page on its own; (c) a verified dial whose meeting MH released or re-keyed between verification and admission, or whose MC bind answer was a nonzero ordinal arriving after a `MEETING_ENDED` release (nothing bound) — neither is counted on `mh_media_session_starts_total`, and both have `mh_jwt_validations_total` `result="success"`; and (d) the `declined_*` outcomes of `mh_media_session_starts_total` other than `declined_sender_binding_conflict` and `declined_mc_unavailable`, which map 1:1 to `binding_conflict` and `mc_unavailable`.
  - Panels must not add this series to `mh_media_session_starts_total`: (d) is the same event on both.
  - **Reconciliation (skipped closes)** holds only on the 1:1 pairs: `code="mc_unavailable"` vs `starts{outcome="declined_mc_unavailable"}` and `code="binding_conflict"` vs `starts{outcome="declined_sender_binding_conflict"}`; the shortfall is closes MH did not send (connection already gone, or the write did not complete). `code="declined"` has NO single comparator — it sums (a)–(d) above, most of which are not on `mh_media_session_starts_total`, so it normally sits ABOVE those declines.
  - `handler_released` is separate from `mh_media_meeting_teardowns_total{outcome="released"}`: that counts meetings, this counts the sessions they closed.
- **Code-less ends are NOT here**: client close, stream failure, server shutdown cancellation (until MH-3), crash and QUIC idle timeout. MH ends those with a QUIC close (`H3_NO_ERROR`) and no capsule, which the client treats as transport loss.
- **Cardinality**: 5. No meeting, participant, connection or handler id.
- **Usage**: what MH told clients; join with the client's close-code outcomes. Triage table: `docs/runbooks/mh-incident-response.md` §Close codes.
- **Dashboard**: MH Overview - Session Closes by Code
- **Alerts**: none in this task (story 4 OBS-ALERTS owns any).

---

## JWT Validation Metrics

### `mh_jwt_validations_total`
- **Type**: Counter
- **Description**: Credential validation attempts by result, token type, and failure reason. Two paths, each with its OWN reason set (zero-initialised per path, never as a cartesian product):
  - **Client path** (`token_type="media_dial"`; story 4 MH-1, ADR-0039 §5/§8): one count per WebTransport dial whose connect envelope carried a credential, recorded once in `webtransport/close.rs::admit`. MH verifies the MC-minted `media_dial` token against the meeting's registered Ed25519 key, in a fixed order. Step → `failure_reason`:
    - (a) over the size cap, (b) header alg not `EdDSA` or a header member that is not a valid JOSE type, an unparseable token, an empty `media_dial_token`, an empty `sub`, or a verified `meeting_id` differing from the looked-up meeting → `malformed`;
    - (c) no registered key for the token's meeting (never registered, or released) → `no_meeting_key`;
    - (d) signature does not verify against that meeting's key → `signature_invalid`;
    - (e) `token_type` not `media_dial` → `wrong_type`; `exp` past, or `iat` in the future, beyond `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS` → `expired`;
    - (f) `aud` is another handler's `handler_id` → `aud_mismatch` (the only reason closed `WRONG_HANDLER`; every other reason closes `DECLINED`).
    These reasons are metric- and log-only; the client sees only the close code. **An AC meeting token presented to MH lands on `no_meeting_key` or `signature_invalid`, never on `wrong_type`**: `wrong_type` fires only for a token signed with the meeting's MC key whose type is not `media_dial` (token-type confusion).
  - **Service path** (`token_type="service"`, `MhAuthLayer` on MC→MH gRPC): `signature_invalid` | `expired` | `scope_mismatch` | `malformed`.
- **Labels**:
  - `result`: `success` | `failure`
  - `token_type`: `media_dial` | `service` (`meeting` and `validation_failed` were retired by MH-1)
  - `failure_reason`: `none` on success; otherwise the per-path set above
- **Cardinality**: 2 success series + 6 `media_dial` failure series + 4 `service` failure series = 12. No meeting, participant or handler id.
- **`result="success"` means "credential verified", not "admitted"**: a verified dial can still be refused afterwards — by the pending cap (`mh_media_session_starts_total{outcome="declined_pending_cap"}`) or because its meeting was released or re-keyed between verification and admission (`mh_webtransport_session_closes_total{code="declined"}` case (c)). Do not read this series as an admission count.
- **Usage**: sustained `media_dial` `expired` = MC's TTL/3 refresh push is broken (or clock drift); any `wrong_type` = token confusion — these two need a token signed with the meeting's key, so only they are gate/rollback material. **`no_meeting_key`, `malformed` and `signature_invalid` are attacker-drivable** (decided before or at the signature check, so an unauthenticated peer moves them with a forged token; an MH restart also moves `no_meeting_key`): investigate-only, never a page or rollback on their own. A sustained `no_meeting_key` reads as a register-before-token ordering bug only once probing is excluded — it must correlate with MC-side registration failures (`mc_register_meeting_total{status="error"}`). Sustained `aud_mismatch` = clients holding a stale handler set. Triage: `docs/runbooks/mh-incident-response.md` Scenario 24.
- **Dashboard**: MH Overview - JWT Validations by Result

**PromQL example** - JWT failure rate:
```promql
sum(rate(mh_jwt_validations_total{result="failure"}[5m])) /
sum(rate(mh_jwt_validations_total[5m]))
```

**PromQL example** - failures by reason:
```promql
sum by(failure_reason) (rate(mh_jwt_validations_total{result="failure"}[5m]))
```

### `mh_media_dial_clock_skew_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MH_MEDIA_DIAL_CLOCK_SKEW_SECONDS` — the skew MH allows on a `media_dial` token's `exp`/`iat` (ADR-0039 §5; bounds 0..=60).
- **Labels**: `key_custody`: `operator` (single value) — an `mh_media_*` series, so it carries the media-path `key_custody=operator` label like every sibling (`docs/observability/label-taxonomy.md` §R4), e.g. `mh_media_stream_mid_frame_stall_seconds`
- **Cardinality**: 1
- **Usage**: read beside `failure_reason="expired"`; a value near 60 masking drift is a config smell (fix NTP).
- **Dashboard**: MH Overview - Media-Dial Clock Skew

---

## gRPC Auth Layer 2 Metrics (ADR-0003)

### `mh_caller_type_rejected_total`
- **Expected-empty**: yes — any caller-type rejection is a misconfiguration/bug, zero when healthy
- **Type**: Counter
- **Description**: Total caller service_type rejections by Layer 2 routing
- **Labels**:
  - `grpc_service`: Target gRPC service name (`MediaHandlerService`)
  - `expected_type`: Expected caller service_type (`meeting-controller`)
  - `actual_type`: Caller's `service_type` claim, **clamped** at the emit site (`common::service_type::service_type_metric_label`). MH's only path expects `meeting-controller` (never rejected), so the reachable recognized identities are `global-controller` and `media-handler`, plus `unknown` (claim absent) and `other` (present-but-unrecognized — e.g. an `auth-controller` value now lands here). A recognized-but-wrong identity keeps its real value.
- **Cardinality**: Low — `actual_type` is bounded to 4 values (`global-controller`, `media-handler`, `unknown`, `other`) by the emit-site clamp, independent of the peer-controlled claim; `grpc_service` (1) and `expected_type` (1) are fixed.
- **Usage**: Detect misconfigured services calling wrong gRPC endpoints
- **ALERT**: Any non-zero value indicates a bug or misconfiguration

**PromQL example** - caller type rejection rate:
```promql
rate(mh_caller_type_rejected_total[5m])
```

---

## MC Notification Metrics

### `mh_mc_notifications_total`
- **Type**: Counter
- **Description**: Total MH→MC notifications by event type and terminal outcome (one increment per logical notification, NOT per retry attempt)
- **Labels**:
  - `event_type`: Notification event type (`connected`, `disconnected`)
  - `status`: Delivery outcome (`success`, `error`)
- **Cardinality**: Low (2 event types x 2 statuses = 4 series)
- **ONE INCREMENT PER LOGICAL NOTIFICATION, NOT PER ATTEMPT.** `send_with_retry` (`grpc/mc_client.rs`) makes up to 3 attempts with 1s/2s/4s backoff and records exactly once, on the terminal outcome. Retry volume is therefore NOT derivable from this series — a reader sizing MC-facing load off it underestimates by up to 3x. The failure-ratio example below is correct as written, because both sides count notifications.
- **Usage**: Monitor MH→MC notification delivery health, detect MC connectivity issues
- **Dashboard**: MH Overview - MC Notification Delivery

**PromQL example** - notification failure rate:
```promql
sum(rate(mh_mc_notifications_total{status="error"}[5m])) /
sum(rate(mh_mc_notifications_total[5m]))
```

---

## MC Heartbeat Metrics (story 4 MH-2; ADR-0039 §1, §6, §8)

MH sends one `MeetingHeartbeat` per held meeting per MC-declared interval (`RegisterMeetingRequest.heartbeat_interval_ms`), built by the session actor and sent by the heartbeat sender task. Logged on state transitions only (a meeting's beats start failing, change failure kind, or recover; a queue-full streak starts or ends), never per beat. No meeting, MC, handler or connection id is ever a label.

### `mh_mc_heartbeats_total`
- **Type**: Counter
- **Description**: One per heartbeat the session actor built, on every exit of the send path. Matches the `mh_gc_heartbeats_total` convention (no `key_custody`).
- **Labels**:
  - `outcome`: `success` (MC answered, whatever the verdict) | `error` (a gRPC status — incl. `FAILED_PRECONDITION` and `UNIMPLEMENTED` from an MC predating the rpc — a transport error, an undialable endpoint, or no usable service token, in which case nothing is sent) | `timeout` (the per-attempt deadline, three quarters of the meeting's interval, expired; not retried) | `skipped_in_flight` (the meeting's previous beat was still in flight: at most one outstanding per meeting) | `dropped_queue_full` (the actor's bounded hand-off queue was full; the actor never blocks)
- **Cardinality**: 5, zero-initialised
- **Usage**: The heartbeat success ratio `sum(rate(mh_mc_heartbeats_total{outcome="success"}[5m])) / sum(rate(mh_mc_heartbeats_total[5m]))`. MH takes NO action on `error` or `timeout`: it never ends a meeting because MC is unreachable. Sustained `skipped_in_flight` or `dropped_queue_full` means the sender cannot keep up.
- **Recorded in**: `observability/metrics.rs::record_mc_heartbeat` (sender task; `dropped_queue_full` in the session actor)
- **Dashboard**: MH Media - MC Heartbeats by Outcome

### `mh_mc_heartbeat_latency_seconds`
- **Type**: Histogram
- **Description**: Latency of heartbeat RPCs that completed ON THE WIRE — observed for `success`, and for an `error` that carries a gRPC status. Never for a `timeout`, skip or drop, nor for an `error` that sent nothing (undialable endpoint, no service token), whose ~0 s would flatter the distribution.
- **Labels**: None
- **Buckets**: [0.001, 0.005, 0.010, 0.025, 0.050, 0.100, 0.250, 0.500, 1.000, 2.500, 5.000, 10.000] — the top is the largest INTERVAL (N/3 at MC's `MAX_MH_HEARTBEAT_TIMEOUT_MS` = 30 s; N is published as `mc_media_handler_heartbeat_deadline_seconds`), above the largest per-attempt deadline (3/4 of it, 7.5 s)
- **Recorded in**: `observability/metrics.rs::record_mc_heartbeat_latency`
- **Dashboard**: MH Media - MC Heartbeat Latency

### `mh_mc_heartbeat_verdicts_total`
- **Type**: Counter
- **Description**: What MC's answer to one heartbeat meant (separate from whether the call completed).
- **Labels**:
  - `outcome`: `owned` (nothing done) | `released` (RELEASED with a removal trigger or `MEETING_ENDED`, acted on) | `released_stale` (RELEASED for a registration superseded — different `mc_id`/endpoint, or released — while the beat was in flight: dropped, nothing done) | `misroute` (RELEASED with cause `UNSPECIFIED` or an unknown number: it STILL ends the meeting) | `owner_mismatch` (`FAILED_PRECONDITION`: the answering MC is not the registered one; nothing done) | `unspecified_verdict` (verdict `UNSPECIFIED` or unknown: malformed, nothing done). There is no `unknown` value (ADR-0039 R4-4).
- **Cardinality**: 6, zero-initialised
- **Relation to `mh_mc_heartbeats_total` — do not sum across the two**: `owned`, `released`, `released_stale`, `misroute` and `unspecified_verdict` DECOMPOSE `mh_mc_heartbeats_total{outcome="success"}` (a response was received); `owner_mismatch` is a SUBSET of `mh_mc_heartbeats_total{outcome="error"}` (the `FAILED_PRECONDITION` status), counted on both series.
- **Usage**: `misroute`, `owner_mismatch` and `released_stale` are expected near zero; MC's `mc_media_handler_heartbeats_total{outcome=~"released_unassigned|owner_mismatch"}` is the other end. A sustained `owner_mismatch` after an MC rollout is the restarted MC answering its predecessor's meetings (held until owner-silence release, MH-3).
- **Recorded in**: `observability/metrics.rs::record_mc_heartbeat_verdict` (sender task; `released` / `released_stale` / `misroute` in the session actor, which fences)
- **Dashboard**: MH Media - MC Heartbeat Verdicts

### `mh_media_handler_releases_total`
- **Type**: Counter
- **Description**: Meetings released because MC REMOVED this handler — by a removal-cause `EndMeeting` or a RELEASED verdict carrying the removal trigger — or by MH's own owner-silence release (story 4 MH-3). `MEETING_ENDED` stays on `mh_media_meeting_teardowns_total{outcome="released"}`, and a drain-deadline shed only on `mh_drain_meetings_shed_total`: one home per event.
- **Labels**:
  - `trigger`: `heartbeat_timeout` | `apply_lag` | `planned_transfer` — the shared vocabulary, `common::observability::labels::RemovalTrigger` (projected from `ReleaseCause` by `session::release::ReleaseKind::of`) — | `owner_silence`, the one **MH-local** value, **outside the `ReleaseCause` projection** (it never crosses the wire; `observability::metrics::ReleaseTrigger`): MH released the meeting because its owning MC had not communicated for `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` (ADR-0039 §6).
  - `clients`: `present` (at least one active connection at release — a session that has begun its bind counts) | `none`. The same predicate as `mh_media_meetings_without_clients`.
  - `key_custody`: `operator`
- **Cardinality**: 8 (4 triggers × 2), zero-initialised
- **Usage**: **`trigger="heartbeat_timeout", clients="present"` is the false-declaration ground truth** only MH can see: MC declared this handler dead while it was serving people. `apply_lag, present` is a correct removal of a live-but-slow handler; `planned_transfer, present` is expected on drain. `owner_silence, none` is **routine** cleanup about 15 min after every MC rollout (dashboard only); `owner_silence, present` is a WARNING candidate (OBS-ALERTS): people stayed attached to a meeting no MC owned for the whole window. Each owner-silence release also logs one INFO on target `mh.session.owner_silence` with `meeting_id`, the owner `mc_id` and `silence_seconds` (ids in logs only). Outside planned transfers and MC rollouts this series should be flat.
- **Recorded in**: `observability/metrics.rs::SessionMetricHandles::record_handler_release`
- **Dashboard**: MH Media - Handler Releases by Trigger and Clients

### `mh_media_meeting_owner_silence_timeout_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` (ADR-0039 §6; bounds 300..=3600, default 900) — read from the same `Config` field the session actor's owner-silence timer reads.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: the anchor for `trigger="owner_silence"` releases and for "meetings without clients sustained past the owner-silence timeout" (OBS-ALERTS). Its relationship to MC's N (≥ 30 of MC's largest heartbeat intervals) is compile-time checked.
- **Recorded in**: `observability/metrics.rs::publish_liveness_config`
- **Dashboard**: MH Media - Owner-Silence Timeout

### `mh_media_transport_idle_timeout_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: MH's QUIC `max_idle_timeout`, `MH_MAX_IDLE_TIMEOUT_MS` / 1000 (ADR-0039 §7; bounds 1..=30 s) — read from the same field `build_transport_config` gives quinn. How long a client takes to notice a silently dead MH.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: read **beside MC's `mc_media_handler_heartbeat_deadline_seconds` (N)**: MC's client-loss evidence at a Dead declaration is interpretable only when the two are about equal (deployed equal; R-33). The cross-service side-by-side panel is OBS-ALERTS'.
- **Recorded in**: `observability/metrics.rs::publish_liveness_config`
- **Dashboard**: MH Media - QUIC Idle Timeout

### `mh_media_meetings_without_clients`
- **Type**: Gauge
- **Description**: Registered meetings with zero active connections — recomputed from the session actor's state and SET on its 10 s rotation tick (never incremented), published as 0 at construction.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The zombie/leak arm: registrations nothing uses. Non-zero is routine briefly (a meeting before its first join, after its last leave); sustained it is a meeting MC no longer uses that was never released.
- **Recorded in**: `observability/metrics.rs::SessionMetricHandles::publish_meetings_without_clients`
- **Dashboard**: MH Media - Meetings Without Clients

---

## Planned Drain Metrics (story 4 MH-3; ADR-0039 §7, §8)

**Best-effort, all three drain-time series** (`mh_drain_window_seconds`, a boot-time config echo, is the exception). A draining MH exits as soon as it holds nothing or at its deadline, and
does not linger for a scrape, so exit-time values may never be scraped. The **authoritative** drain
outcome is MC's `mc_media_handler_migrations_total{trigger="planned_transfer"}` (`outcome="timed_out"`
is the shed-on-rollout alert source), and MH's final log line (target `mh.drain`, "Drain finished":
`exit_reason=empty|deadline`, `meetings_shed`, `drain_duration_seconds`) is the per-pod evidence. Not
media-path series: no labels, no `key_custody`.

### `mh_drain_window_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured planned-drain window: `MH_TERMINATION_GRACE_SECONDS − 5 s` (`SHUTDOWN_MARGIN_SECONDS`), published from the SAME `Config::drain_window` that `drain::run` waits on (derived once by `config::drain_window_for`, never recomputed). The drain deadline is SIGTERM + this; MC cuts a planned transfer over at that deadline − `MC_PLANNED_TRANSFER_MARGIN_MS` (story 4 MC-F). Unlike the other `mh_drain_*` series it is NOT best-effort: it is set at boot and present for the pod's whole life, drained or not.
- **Labels**: none
- **Cardinality**: 1
- **Usage**: env-test 02 (`test_planned_transfer_margin_fits_inside_the_mh_drain_window`) asserts MC's `mc_media_handler_planned_transfer_margin_seconds` < min over serving pods of this − one heartbeat interval, so a grace lowered (or a margin raised) into the silent-degrade zone fails loudly; operators read each pod's real window here instead of the Rust source.
- **Recorded in**: `observability/metrics.rs::publish_drain_window` (`main.rs`, at boot)
- **Dashboard**: MH Media - Planned Drain Window

### `mh_drain_meetings_remaining`
- **Type**: Gauge
- **Description**: Meetings this MH still holds during its drain — recompute-and-set from the session actor's held count at every change. **0 when not draining** (zero-initialised at startup).
- **Labels**: none
- **Cardinality**: 1
- **Usage**: a draining pod's line should fall to 0 as MC moves meetings off; one that stays flat until the pod disappears shed at the deadline.
- **Recorded in**: `observability/metrics.rs::set_drain_meetings_remaining` (`drain::run`)
- **Dashboard**: MH Media - Drain Meetings Remaining

### `mh_drain_meetings_shed_total`
- **Type**: Counter
- **Description**: Meetings still held at the drain deadline and shed (their sessions closed `HANDLER_RELEASED`). The ONLY home of a drain shed: never on `mh_media_handler_releases_total` or `mh_media_meeting_teardowns_total`.
- **Labels**: none
- **Cardinality**: 1, zero-initialised
- **Usage**: best-effort (see above); alert on MC's `planned_transfer`/`timed_out`, never on this.
- **Recorded in**: `observability/metrics.rs::record_drain_meetings_shed` (`drain::run`)
- **Dashboard**: MH Media - Drain Meetings Shed

### `mh_drain_duration_seconds`
- **Type**: Histogram (zero-initialised at boot)
- **Description**: One observation per drain: SIGTERM receipt to the exit decision (empty, or the deadline).
- **Labels**: none
- **Buckets**: `observability::metrics::DRAIN_DURATION_BUCKETS` (0.5 .. 60 s); the top bucket is unit-tested to stay above the deployed drain window (`terminationGracePeriodSeconds − 5 s`), which is itself an edge.
- **Usage**: each MH incarnation drains at most once, so per pod `increase(_sum) / increase(_count)` IS that pod's single drain duration (the panel's query; a quantile is meaningless for one observation). **Zero-initialised at boot**, so one scrape inside the ~1 s exit linger is enough to see the 0 → 1 step; without such a scrape nothing appears, and the final `mh.drain` "Drain finished" log line (`drain_duration_seconds`) is the reliable record. Values at the deadline edge are sheds; a fast empty exit is the healthy shape once planned transfer (MC-F) moves meetings off.
- **Recorded in**: `observability/metrics.rs::record_drain_duration` (`drain::run`)
- **Dashboard**: MH Media - Drain Duration

---

## RegisterMeeting Metrics

> **R-26 RegisterMeeting receipt signal**: the user story mentions an `mh_register_meeting_total` metric. That signal is served by the transport-level `mh_grpc_requests_total{method="register_meeting"}` counter (see below) — no separate business-level counter was added, since it would duplicate call-site recordings with identical totals. Note that receipt is *not* application: `mh_media_policy_applies_total` is the signal for whether forwarding policy took effect.

---

## Incoming gRPC Metrics

### `mh_grpc_requests_total`
- **Type**: Counter
- **Description**: Total incoming gRPC requests from MC. Also serves as R-26's `RegisterMeeting` receipt counter when filtered by `method="register_meeting"`.
- **Labels**:
  - `method`: RPC method, one value per RPC on `MediaHandlerService`: `register_meeting`, `end_meeting` and `get_meeting_registration` (the read-only registration query; no production MC calls it, so a flat zero outside a test cluster is expected). `proto/dark_tower/internal/v1/internal.proto`'s service block is the source of truth for the set; the label vocabulary's home is the `GrpcMethod` enum in `crates/mh-service/src/observability/metrics.rs`, whose written-out `ALL` length makes another RPC a compile error. ADR-0036 §8: *forwarding policy* gains fields rather than sibling RPCs, and meeting teardown is its own RPC, `EndMeeting` (story 2 R-20). **Every value is emitted and zero-initialised with both statuses**, so `method="end_meeting"` is present at 0 from process start: a flat zero means no MC is ending meetings on this handler, never a missing exporter. The `register`, `route_media` and `stream_telemetry` values this entry previously listed were retired with the 2026-09-01 `internal.proto` reshape and **can never appear again**; that file's tombstone block forbids resurrecting the names, because a gRPC method name is a wire path component.
  - `status`: Outcome (`success`, `error`). For `end_meeting`, `error` includes the `mc_id`-mismatch reject (`FAILED_PRECONDITION`) — see `mh_media_meeting_teardowns_total{outcome="rejected_ownership"}` for that cause alone.
- **Cardinality**: Low (6 = 3 methods x 2 statuses)
- **Usage**: Monitor MC→MH traffic volume and error rate.

The `method="register_meeting"` selector in runbook queries and dashboard panels is **load-bearing**: it separates RegisterMeeting receipts (R-26) from teardowns and from registration reads (`get_meeting_registration`). An unmatched selector yields an *empty series* rather than an error, so a query that drops it silently mixes the two. `record_grpc_request` takes the method as a `GrpcMethod`, never a free string, so a teardown cannot be counted as a RegisterMeeting receipt.

**Scope note.** This counter covers the *transport* outcome — did the RPC succeed. It does **not** tell you whether forwarding policy took effect; that is `mh_media_policy_applies_total` below, and ADR-0036 §8 is explicit that `accepted == true` means only "received and parsed".

**PromQL examples** (per ADR-0029):
```promql
# Count panel — how many RegisterMeeting receipts by outcome?
increase(mh_grpc_requests_total{method="register_meeting"}[$__rate_interval])

# Ratio panel — error rate (ratio requires rate/rate)
#
# `sum()` on BOTH sides is load-bearing, not style. Prometheus matches binary
# operands on their full label sets: without it the numerator's
# {status="error"} series matches only itself, the {status="success"} series
# has no partner and is dropped, and the panel reads a flat 100% whenever any
# error exists and "No data" when none does.
#
# `method="register_meeting"` on BOTH sides is load-bearing too: without it this
# ratio blends RegisterMeeting with EndMeeting, and an `mc_id`-mismatch reject
# storm (`end_meeting`, status="error") would move a number that reads as
# MC->MH registration health.
sum(rate(mh_grpc_requests_total{method="register_meeting",status="error"}[5m]))
  / sum(rate(mh_grpc_requests_total{method="register_meeting"}[5m]))
```

---

## Media Policy Metrics

The ADR-0036 §8 MC→MH control plane. Deliberately adjacent to
`mh_grpc_requests_total` above rather than filed at the end of the document: a
responder comparing *receipt* against *application* should not have to jump
sections. The heading exists because these are not gRPC transport metrics, and
because story task 21's media metrics need a section to extend.

### `mh_media_policy_applies_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHTransportInconsistent` reads `outcome="rejected_transport_inconsistent"` (one of its two arms).
- **Type**: Counter
- **Description**: Outcome of every ADR-0036 §8 forwarding-policy application MH considered. Incremented exactly once per `RegisterMeeting` call that reaches the **policy boundary** — the first read of a policy-bearing field (`egress_streams`, `selection_rules`, `policy_generation`) — on every terminal path from there onward.
- **Labels**:
  - `outcome`: what MH did with the policy (the `PolicyApplyOutcome` variants, table below)
  - `key_custody`: `operator` (single value)
- **Cardinality**: Low — bounded at the type level by the compile-checked `PolicyApplyOutcome::ALL` × one `key_custody` value; the table below is the operator-facing list, and a second encoding of its length only rots.
- **Usage**: The primary health signal for the MC→MH control plane. `rejected_stale`, `rejected_invalid` and `apply_failed` each indicate a different broken thing with a different owner.

**Why `outcome` and not `status`.** `status` is this repo's *coarse, fleet-wide shared* classification (`success`/`error`/…) that a responder compares across services. This label is a *fine-grained, metric-local* taxonomy in which **each value names a distinct remedy**. `internal.proto` already names the MC-side counterpart of this same RPC `outcome`, so after MC's half lands both ends of one handshake carry the same label key and the two series can be read side by side. See `docs/observability/label-taxonomy.md` §Shared Label Names.

| `outcome` | Condition | What a responder does |
|---|---|---|
| `applied` | The live forward path reflects the generation MC sent — a fresh install, **or** an idempotent re-assert of an already-installed generation (no snapshot swap). | Nothing. This is health. |
| `rejected_stale` | Nothing installed because MH is already ahead: (1) a generation strictly lower than the installed one was ignored; or (2, rare) an `EndMeeting` released the meeting between the apply being queued and run, while the carrying RPC was still waiting (MC's quiesce prevents this). | (1) Investigate reordering or retry on the MC→MH path. Policy is not rolled back. (2) No remedy on MH; cross-check `mc_media_push_quiesce_total{outcome="timed_out"}` on MC. |
| `no_generation` | `policy_generation` was 0 — MC named no generation. | **See the window note below.** Today: nothing. |
| `rejected_invalid` | The policy failed structural validation (duplicate `egress_stream_id`, duplicate subscriber slot, malformed identifier, a count bound — including `source_streams` over `MH_MAX_SOURCE_STREAMS_PER_MEETING` —, a duplicate `(sender_id, stream_number)` in `source_streams`, or an UNSPECIFIED or unknown `SourceStream` transport or disposition). | MC sent bad policy; the remedy is upstream in MC's assignment computation. |
| `rejected_transport_inconsistent` | Every field parsed, but the registration's egress set contradicts its declared source streams (story 3 R-20): an egress candidate names a stream absent from `source_streams` — including every candidate of a candidate-bearing egress when `source_streams` is absent or empty (there is no fallback reading since MC-B) — or one egress's candidates declare different transport modes. Refused whole; **the prior generation stays live.** MC sees the same `invalid_argument` status as `rejected_invalid`. | Declaration drift inside MC's own computation — its declaration and its assignment disagree. Upstream in MC. Consumer: observability's MH transport-inconsistency alert (A8, OBS-B); no threshold here. |
| `apply_failed` | MH could not install it: config-apply mailbox full, apply timed out, session actor gone, or the aggregate egress-edge bound. **The prior generation stays live.** | MH-side. Read the `reason` field on the accompanying `mh.session.policy` WARN log line to tell the causes apart — it is deliberately not a label. |
| `rejected_stream_ceiling` | Installing would take this handler's installed egress streams above its derived egress **stream** ceiling (story 2 R-19) — a **capacity** refusal. **The prior generation stays live.** | Capacity, not an MC bug and not an MH fault: see [Egress Admission Metrics](#egress-admission-metrics). The same event is counted on `mh_media_stream_admission_total{outcome="rejected_stream_ceiling"}`. Deliberately NOT folded into `apply_failed`: under a small placeholder budget it is expected, and the deploy bake gate in `docs/runbooks/mh-deployment.md` alerts on `apply_failed`. |
| `rejected_meeting_cap` | A NEW meeting id would take this handler past `MH_MAX_REGISTERED_MEETINGS` (story 2 R-21) — a **resource-exhaustion** refusal, never capacity. Nothing upserted, promoted or applied; the RPC answers `RESOURCE_EXHAUSTED`. A re-registration of an already-held meeting is never refused. | Which meetings are held and why they were not released: compare `mh_media_registered_meetings` with `mh_media_registered_meetings_limit`, then tell leaked registrations (an `EndMeeting` that never arrived — occupancy rising with uptime) from an empty-meeting flood or genuine load. Not `rejected_stream_ceiling` (capacity) and not `apply_failed` (MH internals). MC sees only a generic push failure, so this outcome is the discriminator. See the meeting-cap arm in `docs/runbooks/mh-incident-response.md`. |

The idempotent re-assert counts as `applied`, not `rejected_stale`. There is no periodic cadence (ADR-0039 superseded ADR-0036 §8's), but equal-generation pushes still happen in health: an unconfirmed push is re-sent, and MC re-publishes to a lagging handler on every heartbeat until it catches up. Counting them as rejections would drive that series upward with no fault behind it and make any alert on it misleading.

> **`no_generation` is now a ROLLOUT signal, not a steady state — read this before treating it as an incident, and before treating it as always-benign.**
>
> MC emits `policy_generation` >= 1 as of story task 13 (2026-09-02), so the healthy steady state is now `applied` carrying the traffic and `no_generation` at **zero**.
>
> **`no_generation` counting up is expected ONLY while an MC rollout is in progress.** A not-yet-upgraded MC pod legitimately still sends 0, so during a rolling deploy the two series coexist and the mix shifts as pods cycle. That is not an outage and is not worth an incident.
>
> **Sustained `no_generation` after the rollout completes means MC failed to compute a generation** for those meetings — an MC-side fault, not an MH one. The remedy is upstream: check MC's `mc_media_policy_pushes_total` and MC's `mc.register_meeting.trigger` logs for an assignment that could not be computed.
>
> MH still deliberately does **not** reject `policy_generation` 0. `internal.proto::RegisterMeetingRequest.policy_generation` carries the ordering constraint in full, and MC and MH roll independently: flipping the rejection in the same change would let whichever side rolls first decide, and MH-first rejects every registration from a not-yet-upgraded MC pod — no meeting registered, every client dial DECLINED at accept for want of a registered key, which is ADR-0036 §8's opening paragraph almost verbatim, "a permanent media blackhole for that meeting until it emptied, reached through an ordinary rolling deploy". Enforcement is a separate change whose precondition — all MC pods emitting >= 1 — task 13 supplies but does not itself verify.
>
> `no_generation` is deliberately the same value the *rejection* will land on once that enforcement turns on — two eras, one value, no rename, no dashboard edit.

**Not label material** (ADR-0036 §11): `policy_generation` and `applied_generation` are unbounded — one new series per policy change — and go in the log line and in this metric's *value*, never in a label. Neither is any stream or meeting identity: `egress_stream_id`, `sender_id`, `slot_id`, `stream_number`, `participant_id`, or a meeting id **raw or hashed**. A `sender_id` label would be specifically hazardous: it is a per-meeting ordinal, so the same value recurs across every meeting on the handler and emitting it unqualified is a cross-meeting correlation handle. `handler_id` would be *permitted* (pod level is §11's stated aggregation floor) but is deliberately not added — the scrape already carries `instance`/`pod`.

**`key_custody`** records that ADR-0036 §4 media is encrypted between clients, that MH cannot read it, and that MC can — accepted operator custody, recorded as the user's risk decision. It exists **in place of** an end-to-end or zero-trust boolean, which no metric, log, dashboard or document may carry: the label states a fact, a boolean would state a product claim an operator might repeat to a customer.

**PromQL examples** (per ADR-0029 — low-rate control-plane counter, prefer `increase`):
```promql
# Count panel — policy applies by outcome
sum by(outcome) (increase(mh_media_policy_applies_total[$__rate_interval]))

# Ratio panel — share of considered policies that did not install
sum(rate(mh_media_policy_applies_total{outcome=~"rejected_stale|rejected_invalid|apply_failed"}[5m]))
  / sum(rate(mh_media_policy_applies_total[5m]))
```

The denominator is meaningful because the counter increments on every post-boundary path: `sum(mh_media_policy_applies_total)` is "registrations whose policy MH considered". Pre-boundary rejects (a malformed `mc_grpc_endpoint`, an over-length `mc_id`) are **not** counted here — they land on `mh_grpc_requests_total{method="register_meeting",status="error"}` alone, because "MC's assignment computation produced a policy MH will not apply" and "this caller's endpoint is malformed" have different owners and different remedies.

No alert rule reads this metric's apply/reject balance, by design since story 4: an apply that does not take effect is detected on MC, per heartbeat, as applied-generation lag (`trigger="apply_lag"` declarations, ADR-0039 §2), and the meeting migrates off the handler. The one exception is story 3's `rejected_transport_inconsistent`, which `MHTransportInconsistent` reads (story 3 OBS-B).

---

## Egress Admission Metrics

Story 2 R-19, R-23; ADR-0036 §11 "Admission control is keyed on egress bandwidth, not connection count". MH derives ONE egress **stream** ceiling from `MH_EGRESS_BUDGET_BPS` (`infra/services/mh-service/config.env`; the Kind value is the overlay patch `infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml`) and the two per-stream costs it DERIVES from the shared `media-codec-profile` (story 3 R-24; see `mh_media_stream_cost_*` below — no cost is configured). That one value is enforced at stream admission (hard), advertised to GC as `max_streams` (GC placement stays soft), published as `mh_media_egress_stream_ceiling`, and logged at startup. It is a **stream** ceiling, never a "subscriber ceiling": a subscriber holds N slots.

**Bits on the key, bytes on the gauge — one deliberate conversion.** The config keys are bits per second. MH converts ONCE at load, upstream of the enforcement/gauge fork (budget floored, costs ceiled — both fail closed), so `mh_media_egress_budget_bytes_per_second` is in bytes (ADR-0011's throughput rule) while `MH_EGRESS_BUDGET_BPS` is in bits. A factor of 8 between them is correct.

**One unit, three series, two controls.** `mh_media_egress_edges` (measured), `mh_media_egress_stream_ceiling` (capacity) and `mh_media_egress_edges_limit` (resource guard, `MH_MAX_TOTAL_EGRESS_EDGES`) all count the same thing: aggregate installed egress streams on this pod. The two bounds are **different controls with different remedies** — capacity (raise `MH_EGRESS_BUDGET_BPS`) versus resource-exhaustion guard (`MH_MAX_TOTAL_EGRESS_EDGES`) — not a duplicate. MH refuses to boot when the ceiling exceeds the edge bound, which is what makes the **ceiling** the bound that binds in practice: a saturation panel compares `mh_media_egress_edges` against `mh_media_egress_stream_ceiling`, **never against `_limit`**, which is plotted beside it only so an operator can see the backstop's headroom.

**Identity with `mh_media_policy_applies_total`.** One admission decision is made per **generation-advancing** policy apply the session actor processes. So `sum(mh_media_stream_admission_total)` is the generation-advancing, actor-processed subset of `sum(mh_media_policy_applies_total)`. The difference is: stale applies (`rejected_stale` only), equal-generation re-asserts (`applied` only), `no_generation`, `rejected_invalid`, `rejected_meeting_cap` (the registration cap is checked on the REGISTER path, before config-apply admission ever runs, so a cap refusal is a policy outcome with no admission decision), and failures before the actor saw the policy (mailbox full, actor gone). An apply-timeout can count an admission decision AND `apply_failed`. A ceiling rejection increments `rejected_stream_ceiling` on **both** counters — the same event under different denominators. **Do not sum them.**

**The ratchet — now only for meetings nobody ends.** Ordinary departures re-push shrinking policies and release streams, and a meeting whose MC calls `EndMeeting` (story 2 R-20) releases all of its streams and its registration (`mh_media_meeting_teardowns_total{outcome="released"}`, with `mh_media_egress_edges` and `mh_media_registered_meetings` falling). MC calls `EndMeeting` for every meeting it ends as of story 2 task 12. What remains is a meeting whose MC never COMPLETES `EndMeeting` — (i) an MC crashed or killed before or during teardown, (ii) retries exhausted (`mc_media_end_meeting_total{outcome="unavailable_exhausted"}`) or an MH predating the RPC (`unimplemented`), (iii) a rollback to an MC build without teardown — and such a meeting keeps its streams until a RELEASED verdict or owner-silence release reclaims it (`docs/TODO.md`, "A meeting whose MC never sends `EndMeeting` is never reclaimed"). `current_streams` in MH's GC load report is the same value — so a handler at its ceiling drops out of GC placement, and when every handler is there the first join to a NEW meeting fails with 503. `mh_media_egress_edges` sitting at the ceiling with no live meeting behind it, and rising with pod uptime rather than with load, is that state. **Story 4 (ADR-0039 §6) narrows this further**: a lost `EndMeeting` from a live MC (fate (ii)) is reclaimed by MC's RELEASED heartbeat verdict on the next heartbeat, and owner-silence release after `MH_MEETING_OWNER_SILENCE_TIMEOUT_SECONDS` reclaims fates (i) and (iii) (a dead MC, or a teardown-less MC build that predates the heartbeat and never answers RELEASED or OWNED); the zero-client residue past that bound warns as `MHMeetingsHeldWithoutClients`. Recovery for what remains: restart only the pod showing the signature; the procedure is in `docs/runbooks/mh-incident-response.md` Scenario 18 Arm B.

Every series below carries `key_custody=operator` and NO meeting, participant or stream identity (ADR-0036 §11). All are present from process start: the counter is zero-initialised per outcome, every gauge `publish_egress_admission` sets (the admission-chain values, every `PolicyLimits` `_limit`, the policy-apply timeout and both per-stream costs) is published right after the recorder installs, and the ratio, installed-streams and registered-meetings gauges are published when the session actor is built.

### `mh_media_released_meeting_apply_refusals_total`
- **Expected-empty**: yes — a healthy teardown ordering produces none, so this reads zero when healthy
- **Type**: Counter
- **Description**: Queued forwarding-policy applies the session actor refused because the meeting was no longer registered (released between the apply being queued and the actor reaching it — ADR-0036 §8; the `EndMeetingRequest` accepted-residual race)
- **Labels**: `key_custody`: single value `operator`
- **Cardinality**: 1
- **Present at zero from process start**, so **absent is NOT zero**: an absent series means MH is not up or not scraped, never "no late apply arrived".
- **THIS IS THE ONLY SIGNAL THAT THE GUARD WORKS, AND THAT IS WHY IT EXISTS.** `mh_media_policy_applies_total` is recorded **only in the gRPC handler**, which in this race has already timed out, recorded `apply_failed` and returned before the queued apply runs; the actor's refusal replies to a dropped channel and reaches the handler's `ApplyOutcome` → `PolicyApplyOutcome` conversion never. Without this counter an operator **cannot distinguish "the guard refused a late apply" from "no late apply arrived"** — and `mh_media_registered_meetings` staying flat is not evidence either, because flat is also exactly what "nothing arrived" looks like. **A guard that silently stopped working would look identical to a guard with nothing to do.** There is no log-based alerting path in this stack (every rule in `infra/docker/prometheus/rules/` is PromQL over metrics), so the actor-side WARN can *confirm* for someone already suspicious and can never *notify*.
- **NOT `rejected_stale`, and a flat `rejected_stale` says nothing about this.** That value means a generation strictly lower than the installed one was ignored — a different decision at a different layer — or, rarely, the same released-meeting refusal when its reply WAS delivered (a release inside one live RPC, which MC's quiesce prevents); in the race this counter exists for, the reply is not delivered and `rejected_stale` does not move. The two were conflated repeatedly during this task's planning; the name deliberately shares no word with it.
- **NOT disjoint from `mh_media_policy_applies_total{outcome="apply_failed"}`.** One registration can increment both — `apply_failed` in the handler at deadline expiry, this counter in the actor later. **Different denominators; do not sum**, and do not build a ratio across them. (Same relationship, and the same rule, as `rejected_stream_ceiling` and `mh_media_stream_admission_total`.)
- **`apply_failed` is a NEGATIVE discriminator for this race, not a positive one.** It also covers a full mailbox, an apply timeout, a dead actor and the aggregate egress-edge bound — four causes with four different remedies, and it feeds the `docs/runbooks/mh-deployment.md` bake gate. If this counter is flat, an `apply_failed` near a teardown is one of those other causes; do not read it as a race.
- **No alert — and this counter can NEVER detect story 4's fence failing, so its meaning does not change when that fence lands.** A non-zero value is the `EndMeetingRequest` accepted deadline residual (fate A) *occurring* and the guard *working*; alerting would page on a design decision deliberately taken. Story 4's fence guards against a different race (fate C): a late `RegisterMeeting` **re-registers** the released meeting, so this guard passes it by construction and this series stays flat whatever the fence does. Story 4 shipped no periodic re-assert; its fence is MC's RELEASED heartbeat verdict, and its signal is `mc_media_handler_heartbeats_total{outcome=~"released_ended|released_removed"}` (MH side `mh_mc_heartbeat_verdicts_total{outcome="released"}`). The deadline race this series counts is unaffected by the fence and persists after it. **Never repurpose this series to alert on the fence.** (Stated as a prohibition because the opposite reading — "non-zero means the fence failed" — was proposed during this task's review and landed at five sites before the orthogonality recorded on `EndMeetingRequest` caught it.)
- **Race B is NOT covered by this counter and has no signal at all.** MC's ordered wait relies on a dropped client request cancelling MH's server-side handler — a foreign-library property that **fails open** — and "the wait was performed" is a different fact from "the late registration did not land", only the first being in MC's reach. An MC-side counter would look like coverage while measuring the wrong event. Detection is the `docs/TODO.md` ratchet signature ("A meeting whose MC never sends `EndMeeting` is never reclaimed"); an edge-holding resurrected meeting reaches `MHMediaEgressEdgeHeadroomLow`'s LEAK fork, and a zero-edge one has no rule (`docs/TODO.md` §Observability Debt, "No leading indicator for registered-meeting exhaustion").
- **Usage**: Did MH catch a late apply for a released meeting, rather than installing routes nobody will release?
- **Recorded in**: `session/mod.rs::refuse_apply_for_released_meeting` via `observability/metrics.rs::SessionMetricHandles::record_released_meeting_apply_refusal`
- **Dashboard**: MH Media - Late Applies Refused (Released Meeting)

### `mh_media_stream_admission_total`
- **Type**: Counter
- **Description**: Egress stream admission decisions — one per generation-advancing policy apply.
- **Labels**:
  - `outcome`: `admitted` \| `rejected_stream_ceiling` (the `StreamAdmissionOutcome` variants)
  - `key_custody`: `operator` (single value)
- **Cardinality**: 2
- **Usage**: The exhaustion signal's raw counts. Prefer `increase()` on panels — a single rejection must be visible.
- **Alert**: none on the counter. The exhaustion alert reads the windowed ratio gauge below, never this counter.
- **Recorded in**: the session actor, via `observability/metrics.rs::SessionMetricHandles::record`; zero-initialised per outcome by `resolve_session_handles`
- **Dashboard**: MH Media - Egress Stream Admission Decisions by Outcome

| `outcome` | Condition | What a responder does |
|---|---|---|
| `admitted` | The **capacity check** passed: projected installed egress streams fit the ceiling. **Not "installed"** — the edge-bound resource-guard backstop and an apply timeout can each still refuse an admitted apply. | Nothing, on its own. To know whether the policy is LIVE, cross-read `mh_media_policy_applies_total` (`applied` vs `apply_failed`). |
| `rejected_stream_ceiling` | Projected installed egress streams exceed the ceiling; nothing installed, prior generation stays live. | Compare `mh_media_egress_stream_ceiling` with `mh_media_egress_stream_ceiling_recommended_min` first (an unsized placeholder budget?), then `mh_media_egress_edges` (ratchet?). Read the `mh.session.policy` WARN: `installed_meeting_count` and `installed_total_streams` tell one fat policy from accumulated dead meetings. |

```promql
sum by(outcome) (increase(mh_media_stream_admission_total[$__rate_interval]))
```

### `mh_media_stream_admission_rejection_ratio`
- **Type**: Gauge
- **Description**: Share of admission decisions refused over a **5-minute sliding window** (30 × 10 s buckets, rotated on a timer so it CLEARS when decisions stop). Never a lifetime ratio.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The left-hand side of the egress-exhaustion alert, compared bare against `mh_media_stream_admission_rejection_ratio_threshold`.
- **Alert**: `MHMediaEgressBudgetExhausted` (`mh-alerts.yaml`; runbook MH Scenario 18). It compares this gauge against `mh_media_stream_admission_rejection_ratio_threshold` gauge-versus-gauge (`warning`, `for: 10m`, no arithmetic, no literal). Its inventory entry is `docs/observability/alerts.md` §MHMediaEgressBudgetExhausted. The same label-set identity caveat as `MHMediaEgressEdgeHeadroomLow` applies: both gauges carry exactly `key_custody` plus the scrape labels, and a label added to one silently empties the comparison.
- **Dashboard**: MH Media - Admission Rejection Ratio vs Threshold

Defined values: **no decisions in the window publishes 0.0** (never NaN, never 1.0 — the alert must be silent on an idle handler); **zero admitted with any rejected publishes 1.0** (never 0.0 — the alert must not be quietest when exhaustion is total).

**This gauge is authoritative for the exhaustion alert.** `rate(…rejected_stream_ceiling[5m]) / rate(…[5m])` computes a similar quantity by a different route and WILL disagree (different window boundaries, Prometheus extrapolation, and the `mh-service` job's `scrape_interval` not aligned with the 10 s buckets). A responder who computes both should not triage the difference as a bug. The scrape interval also means an excursion shorter than a few scrapes can be invisible here; the counter is the record of every decision.

MH also logs a WARN on `mh.session.policy` when the windowed ratio crosses above the threshold (only with at least 10 decisions in the window, re-arming at half the threshold). That line is a **debugging breadcrumb**; the Prometheus alert, with its own `for:` and denominator guard, is authoritative for paging, and the two may disagree at the edges.

### `mh_media_stream_admission_rejection_ratio_threshold`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MH_EGRESS_REJECTION_RATIO_THRESHOLD`, published from the SAME configuration field the session actor's threshold log reads.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The right-hand side of the exhaustion alert (`MHMediaEgressBudgetExhausted`), so the alert is a bare gauge-to-gauge comparison with no PromQL literal. The number lives only in the ConfigMap.
- **`_threshold` is correct here** because something reads it as one: the session actor's threshold WARN and the exhaustion alert. Contrast `mh_media_egress_stream_ceiling_recommended_min` (`docs/observability/label-taxonomy.md` §R4 suffix rule).

### `mh_media_egress_budget_bytes_per_second`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured egress budget in **bytes** per second (`MH_EGRESS_BUDGET_BPS / 8`, floored — converted once at load).
- **Labels**: `basis`: `unmeasured` (single value today); `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: What the ceiling is derived from. No alert (a configuration value; the exhaustion alert reads the rejection ratio instead).
- **Recorded in**: `observability/metrics.rs::publish_egress_admission`, once at startup
- **Dashboard**: MH Media - Egress Budget (bytes/s) and Stream Ceiling

`basis="unmeasured"` records ADR-0036's open item that the budget has no measurement behind it; the value changes when that item closes. **No panel or alert may select on `basis`** — reference the gauge bare. A `{basis="unmeasured"}` selector goes silently empty on exactly the day the measurement lands.

### `mh_media_egress_stream_ceiling`
- **Type**: Gauge (config; set once at startup)
- **Description**: The derived egress **stream** ceiling: `budget_bytes / max(cost_audio_bytes, cost_video_bytes)`, both costs DERIVED from the shared `media-codec-profile` (story 3 R-24; see `mh_media_stream_cost_*` below). The worst-case cost keeps MH type-blind (ADR-0036 §7).
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The same field enforced at admission and advertised to GC as `max_streams`, so it explains a GC placement decision directly. MH refuses to start when it is below `MIN_EGRESS_STREAM_CEILING` (`crates/mh-service/src/config.rs`; two participants hearing each other) or above `MH_MAX_TOTAL_EGRESS_EDGES`. `crates/env-tests/tests/01_mh_deployment_config.rs` asserts that each live pod publishes the value the deployed ConfigMaps derive (`test_running_mh_publishes_the_deployed_stream_ceiling`), and, on Kind, that the published value lies inside the two-sided sizing window (`test_kind_egress_stream_ceiling_meets_demo_requirement`; window constants in `crates/env-tests/src/fixtures/egress_admission.rs`). The Kind value depends on the Kind test codec profile, which `test_kind_media_codec_profile_is_the_committed_test_profile` pins to its patch. Every one of these reads is pinned to the LIVE pod: after a roll, the terminated predecessor's series still carries the old value for its staleness window.

### `mh_media_egress_stream_ceiling_recommended_min`
- **Type**: Gauge (config; a compiled-in constant, set once at startup)
- **Description**: The ADVISORY recommended minimum for the ceiling: one full see-and-hear meeting at the story-3 demo size, `P x (N + M)` — `EGRESS_STREAM_CEILING_RECOMMENDED_MIN` = `demo_streams(DEMO_PARTICIPANTS, DEMO_AUDIO_SLOTS, DEMO_VIDEO_SLOTS)` in `crates/mh-service/src/config.rs` (the value is published here; this entry does not restate it).
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The dashboard comparison and the first triage step: is the ceiling below this because the budget is still the unsized placeholder? **Advisory only — never an alert input.** A deployment below it boots, serves, and logs an INFO "configure me" nudge naming `MH_EGRESS_BUDGET_BPS` at startup. It is a code constant that must never merge with the refuse-boot floor `MIN_EGRESS_STREAM_CEILING` (a compile-time assertion in `config.rs` keeps them apart).
- **NO ALERT, BY DESIGN — the fourth deliberate-absence entry** in `docs/observability/alerts.md` §Deliberate absences (MH). A placeholder budget is a configuration state, not an incident. Do not promote it into an alert expression.
- **Why the suffix is `_recommended_min` and not `_threshold` — the taxonomy suffix rule** (`docs/observability/label-taxonomy.md` §R4): `_threshold` is reserved for values that something enforces or alerts on; an advisory value takes a descriptive suffix. A `_threshold` spelling tells a responder that something automatic is watching, and an advisory value spelled that way reads as coverage that does not exist. This gauge is the canonical case; `mh_media_stream_admission_rejection_ratio_threshold` is the contrasting one. The same requirement is one input to the Kind budget's sizing window (`infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml`), and `01_mh_deployment_config.rs::test_running_mh_publishes_the_deployed_stream_ceiling` checks the published value equals the env-tests' own encoding of it.

### `mh_media_egress_edges`
- **Type**: Gauge
- **Description**: Installed egress streams across every meeting on this handler — the same `total_edges()` MH reports to GC as `current_streams`.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Saturation against `mh_media_egress_stream_ceiling` (same unit). Published as 0 at startup and then on every install and every release. It falls when a live meeting re-pushes a smaller policy and when `EndMeeting` releases a meeting; it stays high after a meeting that ends with no `EndMeeting` — truthfully, because those streams really are still held (the ratchet above). **Compare each pod against ITS OWN ceiling, never against the fleet.** MC co-locates each meeting's edges onto ONE handler, choosing it by a per-meeting rotation, so pods should be roughly balanced across many meetings but a single large meeting's egress is never split — and the idle sibling is not headroom for a meeting refused on the busy one (edges do not move once placed). Until capacity-aware spreading lands (`docs/TODO.md` §Media Path Obligations, item 1) a few large meetings can therefore skew the pods; sustained severe skew is worth investigating rather than expected. The name is fixed by the story.
- **Alert**: `MHMediaEgressEdgeHeadroomLow` (warning, `mh-alerts.yaml`) — `mh_media_egress_edges / mh_media_egress_stream_ceiling` above a headroom fraction the ALERT owns. The denominator is the ceiling because it binds first; `mh_media_egress_edges_limit` is a backstop MH refuses to start below it (it has no config home, so it duplicates no configured value; provenance in the rule's ADR-0031 block). **Fork LEAK vs LOAD first**: LEAK = edges climbing with pod uptime while `mh_media_meeting_teardowns_total{outcome="released"}` stays flat (meetings not released; a true positive on a long-lived pod — never tune the fraction up to silence it; MC runbook Scenario 20); LOAD = edges tracking `mh_media_registered_meetings` and real demand (capacity or placement, not teardown). **Label-set identity**: `a / b` matches equal label sets, so a label added to ONE of the two gauges silently empties the division and the alert never fires; keep them in step.
- **Recorded in**: `observability/metrics.rs::SessionMetricHandles::publish_egress_edges` (at every install and release)
- **Dashboard**: MH Media - Installed Egress Streams vs Stream Ceiling (the alert's comparison); Egress Edges vs Edge-Limit Backstop

### `mh_media_egress_edges_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_MAX_TOTAL_EGRESS_EDGES` — the aggregate egress-edge resource guard, read from the same `PolicyLimits` field the session actor enforces (never a second literal).
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The backstop's headroom, beside `mh_media_egress_edges` on the installed-streams panel. **Not a saturation denominator** for CAPACITY: config load refuses a stream ceiling above this bound, so the ceiling always binds first and a refusal here is the labelled backstop (`apply_failed`). Static; published once at startup.
- **It is NOT the denominator of `MHMediaEgressEdgeHeadroomLow`** (corrected within story 2 task 16). That alert divides by `mh_media_egress_stream_ceiling`, which binds first: MH refuses to start with the ceiling above this limit, so against this limit the alert would fire only after admission was already rejecting, or never. A LEAK (edges held by meetings nobody released) approaches the ceiling first and is caught there. This gauge is plotted beside it as the backstop. Edges reaching it means the ceiling check did not bind, which shows as `mh_media_policy_applies_total{outcome="apply_failed"}`.

### `mh_media_registered_meetings`
- **Type**: Gauge
- **Description**: Meetings this handler holds registered — the size of the session actor's registration map, set from its length at every mutation (register, release), never incremented or decremented.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Occupancy against `mh_media_registered_meetings_limit`. Since story 4 MH-2 a registration whose POLICY is refused (`mh_media_policy_applies_total{outcome=~"rejected_invalid|rejected_transport_inconsistent"}`) still upserts its record and holds a slot until `EndMeeting` (or a RELEASED verdict), so a `rejected_meeting_cap` beside `rejected_invalid` can be those refused-but-recorded meetings. READ IT AS REGISTRATIONS HELD, NOT MEETINGS IN PROGRESS: it falls only when an `EndMeeting` releases a meeting, so a meeting whose MC never COMPLETES `EndMeeting` (an MC crashed or killed before or during teardown; retries exhausted or an MH predating the RPC; a rollback to an MC build without teardown) stays counted until a RELEASED verdict (live MC) or owner-silence release (dead or teardown-less MC) reclaims it (story 4). Rising with pod uptime and uncorrelated with concurrent load is that residual. Many meetings here against a flat `mh_media_egress_edges` is the empty-meeting shape the cap exists for. Published as 0 when the session actor is built.
- **Teardown proof is the PAIR, not either half.** A released meeting shows as `mh_media_meeting_teardowns_total{outcome="released"}` incrementing AND this gauge FALLING in the same window. The counter alone proves MH decided; only the fall proves the registration left the map. This is the ADR-0036 §11 demonstration for teardown: end a meeting and watch this gauge fall.
- **No alert of its own yet**: the teardown-never-arrives rule is an open obligation (`docs/TODO.md` §Observability Debt, "No leading indicator for registered-meeting exhaustion"; the `mh-alerts.yaml` header). It is the LOAD-side correlator in `MHMediaEgressEdgeHeadroomLow`'s LEAK-vs-LOAD fork.
- **Recorded in**: `observability/metrics.rs::SessionMetricHandles::publish_registered_meetings` (the map's length, at every register and release)
- **Dashboard**: MH Media - Registered Meetings vs Registration Cap

### `mh_media_registered_meetings_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_MAX_REGISTERED_MEETINGS` — the registration cap, read from the same `PolicyLimits` field the session actor's cap check reads.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: The denominator for registration occupancy, so no alert or panel needs the number as a PromQL literal. A resource guard, never capacity and never advertised to GC. Static; published once at startup.
- **Dashboard**: MH Media - Registered Meetings vs Registration Cap

**Configuration reflections (ADR-0038 step 3).**

The gauges below publish the remaining ADR-0036 §8 policy bounds and the enforced per-stream costs, each `.set()` once at startup from the ONE `PolicyLimits` / `EgressAdmission` field enforcement reads (never a second literal, never a re-conversion). They exist so the value the RUNNING process loaded is observable without its startup log line, which log rotation loses on a long-lived pod: `crates/env-tests/tests/01_mh_deployment_config.rs` compares every one against the deployed ConfigMap (the two costs against an independent derivation from the live `media-codec-profile`). **Config reflections, not signals — no alert selects on them.** Static; published once at startup; `key_custody`: `operator`; cardinality 1 each. The three `_limit`s are PRE-ALLOCATION bounds on one registration (a registration exceeding one is refused whole as `rejected_invalid`). The two costs are the divisors of `mh_media_egress_stream_ceiling`; the heavier one binds. **Why the costs are two names, not one gauge with a `media_kind` label:** MH is type-blind (ADR-0036 §7) and NO `mh_*` series may carry `media_kind` (`docs/observability/label-taxonomy.md`, the `media_kind` row; enforced on the stored series by `crates/env-tests/src/fixtures/metric_hygiene.rs` `Rule::KindLabelOnMh`). These are two config echoes, each named by the cost it bounds; folding them into one kind-labelled gauge is ruled out, not merely deferred.

### `mh_media_egress_streams_per_meeting_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_MAX_EGRESS_STREAMS_PER_MEETING`, read from `PolicyLimits::max_egress_streams_per_meeting`. Unit: Streams, identity.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

### `mh_media_candidate_sources_per_egress_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_MAX_CANDIDATE_SOURCES_PER_EGRESS`, read from `PolicyLimits::max_candidate_sources_per_egress`. Unit: Sources, identity.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

### `mh_media_source_streams_per_meeting_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_MAX_SOURCE_STREAMS_PER_MEETING`, read from `PolicyLimits::max_source_streams_per_meeting` — the pre-allocation bound on `RegisterMeetingRequest.source_streams` (story 3). Replaces `mh_media_muted_sources_per_meeting_limit`, whose key is no longer read. Unit: Streams, identity.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

### `mh_media_policy_apply_timeout_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: The configured `MH_POLICY_APPLY_TIMEOUT_MS`, read from `PolicyLimits::policy_apply_timeout_ms`. Unit: SECONDS (`ms / 1000`), per ADR-0011 base units.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

### `mh_media_stream_cost_audio_bytes_per_second`
- **Type**: Gauge (config; set once at startup)
- **Description**: The ENFORCED audio stream cost, read from `EgressAdmission::stream_cost_audio_bytes_per_second`. DERIVED at load (story 3 R-24): `MEDIA_AUDIO_MAX_BITRATE_BPS` + per-frame overhead (`AUDIO_FRAME_OVERHEAD_BYTES`, from `media-protocol` sizes, wrapped key included) x 8 x `MEDIA_AUDIO_FRAME_RATE_HZ`; the retired `MH_STREAM_COST_AUDIO_BPS` is no longer read. Unit: BYTES per second: derived in bits, converted once at load with `div_ceil(8)`.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

### `mh_media_stream_cost_video_bytes_per_second`
- **Type**: Gauge (config; set once at startup)
- **Description**: The ENFORCED video stream cost, read from `EgressAdmission::stream_cost_video_bytes_per_second`. DERIVED at load (story 3 R-24): `MEDIA_VIDEO_MAX_BITRATE_BPS` + per-frame overhead (`VIDEO_FRAME_OVERHEAD_BYTES`; the wrapped key amortises to zero) x 8 x `MEDIA_VIDEO_FRAME_RATE_HZ`; the retired `MH_STREAM_COST_VIDEO_BPS` is no longer read. Interim model: ADR-0036 addendum, "Adaptive capacity". Unit: BYTES per second, `div_ceil(8)` once at load.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Configuration reflection (see above). Static; published once at startup.

---

## Meeting Teardown Metrics

Story 2 R-20. `MediaHandlerService.EndMeeting` releases a meeting's handler resources; its normative semantics are on `EndMeetingRequest` in `proto/dark_tower/internal/v1/internal.proto`.

### `mh_media_meeting_teardowns_total`
- **Type**: Counter
- **Description**: Meeting releases that are NOT handler removals, plus the `EndMeeting` refusals — one per decision. The session actor decides every value except `rejected_invalid_cause`, which the gRPC boundary records (the cause is checked before the actor). Requests refused for malformed ids, or because the actor was unreachable or slow, are counted only on `mh_grpc_requests_total{method="end_meeting",status="error"}`. **One home per event (story 4 MH-2):** a release for a REMOVAL cause (`HEARTBEAT_TIMEOUT`, `APPLY_LAG`, `PLANNED_TRANSFER`), by `EndMeeting` or by a RELEASED heartbeat verdict, is counted on `mh_media_handler_releases_total`, NOT here; `released` here is `MEETING_ENDED` (by `EndMeeting` or a RELEASED(`MEETING_ENDED`) verdict — the lost-`EndMeeting` retry) and the misroute (RELEASED with no cause, also on `mh_mc_heartbeat_verdicts_total{outcome="misroute"}`).
- **Labels**:
  - `outcome`: the `MeetingTeardownOutcome` variants (table below)
  - `key_custody`: `operator`
- **Cardinality**: Low — bounded at the type level by the compile-checked `MeetingTeardownOutcome::ALL` × one `key_custody` value. Zero-initialised per outcome: `unknown_meeting` and `rejected_ownership` are rare-to-never, and an absent series would make "no teardown failures" indistinguishable from "no `EndMeeting` support".

| `outcome` | Meaning | Remedy |
|---|---|---|
| `released` | The meeting ended (`MEETING_ENDED`) or a misroute RELEASED it: registration and routes removed (its applied generation forgotten, so a same-id re-create installs fresh), edges returned to the budget, active connections closed with `HANDLER_RELEASED`. On `MEETING_ENDED` pending connections are left to the registration timeout. | None — the healthy path. Its rate should track meeting ends. |
| `unknown_meeting` | No registration held for that meeting id; acknowledged as an idempotent no-op. | Usually none: MC calls every handler in the meeting's assigned set, including ones it never registered with. Climbing well above `released` is an MC-side signal (double sends, or ending meetings this handler never held). |
| `rejected_invalid_cause` | An `EndMeeting` whose `cause` is `UNSPECIFIED` or not a `ReleaseCause` value: refused `INVALID_ARGUMENT` before any state changed (recorded at the gRPC boundary). | **Non-zero means an MC below story 4 MC-B1 (which sends no cause) is in the fleet**: its released meetings keep their streams (the ratchet). See `docs/runbooks/mh-deployment.md` §Rollback (MH-2 coupling). |
| `rejected_ownership` | A different `mc_id` than the registering one asked to end the meeting; refused with `FAILED_PRECONDITION`, nothing released. | A misrouted or stale MC, or a `service.write.mh` holder acting on a meeting it does not own. The WARN line carries `registered_mc_id` and `caller_mc_id`. The recovery order when the wrong MC holds a meeting is in `docs/runbooks/mh-incident-response.md` (ownership-reject arm). |

**`rejected_ownership` is a UNION of MC's two rejection values — do not compare the like-named tokens.** MH cannot tell why an MC was tearing down, so this value counts both MC populations: MC's `mc_media_end_meeting_total{outcome="rejected_ownership"}` (a meeting that ENDED — an MC defect) **plus** `{outcome="superseded_by_successor"}` (a graceful-shutdown release refused because a successor already took the meeting over — routine on rolling deploys). Compare this value against the SUM of those two, for COMPARISON only, never a sum or a ratio across the hop: the denominators differ (MH counts per request received, including MC's retries; MC per (meeting, handler) terminal outcome). Comparing token to token shows a gap that grows on every rolling deploy and looks exactly like lost messages between MC and MH. (`docs/observability/metrics/mc-service.md`, `mc_media_end_meeting_total`.)

**Teardown proof is the PAIR.** A `released` increment says the session actor decided to release; `mh_media_registered_meetings` FALLING in the same window says the registration actually left the map (and `mh_media_egress_edges` falls with it when the meeting held edges). Read the two together — the counter alone is not proof of reclamation. A flat `released` rate while edges climb with uptime is the LEAK arm of `MHMediaEgressEdgeHeadroomLow`.

**Not label material**: `meeting_id` and `mc_id` (raw or hashed) are unbounded and meeting-identifying; both belong in the log line (ADR-0036 §11).

- **Recorded in**: `observability/metrics.rs::SessionMetricHandles::record_teardown` (actor decisions) and `observability/metrics.rs::record_meeting_teardown` (`rejected_invalid_cause`, gRPC boundary); zero-initialised per outcome by `resolve_session_handles` and `zero_initialize_counters`
- **Alert**: none directly (the teardown-never-arrives rule is an open obligation, `docs/TODO.md` §Observability Debt, "No leading indicator for registered-meeting exhaustion"); read by `MHMediaEgressEdgeHeadroomLow`'s LEAK fork

**PromQL example** (per ADR-0029 — low-rate lifecycle counter, prefer `increase`):
```promql
# Count panel — teardowns by outcome
sum by(outcome) (increase(mh_media_meeting_teardowns_total[$__rate_interval]))
```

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

### `media_kind` is NEVER carried by MH; `content_kind` is declared, not carried

**MH is type-blind** (ADR-0036 §7: "Any proposal that switches on media type inside MH is a
design error to be rewritten as a behaviour"). No `mh_*` series carries `media_kind`: MH
labels by the behaviour it was told (transport `datagram`/`stream`, a disposition, a
reason), never by kind. MC and the client SDK carry it (story 3 R-29; values and SSoT in
`docs/observability/label-taxonomy.md`, the `media_kind` row). The live hygiene kernel
fails if any `mh_*` series carries the key (`crates/env-tests/src/fixtures/metric_hygiene.rs`,
`Rule::KindLabelOnMh`, applied by `32_media_metric_hygiene.rs`); there is no source-level
check yet (`docs/TODO.md` §Guard Coverage Gaps). MH must not import
`common::observability::labels::MEDIA_KIND_LABEL`.

| Label | State |
|---|---|
| `content_kind` | **Declared, not carried.** No media-path metric emits it today. Values in `label-taxonomy.md`. |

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

### What that means for MH

MH is the only service where both directions exist on a single counter, so it is the
only one carrying `direction`.

- `mh_media_frames_forwarded_total` and `mh_media_frames_dropped_total` carry
  `direction`.
- Each `reason` token maps to **exactly one** direction, paired with the token at its
  definition site so the two labels cannot disagree — so the drop counter carries **one
  MH-local series per token rather than two**. Deliberately no restated integer here:
  `MediaDropReason::ALL`'s written-out length is compile-checked and is the guard, and
  a prose count beside it is an unchecked copy. (`crates/mh-service/src/observability/metrics.rs`
  carried exactly such a copy — "11 MH-local series rather than 22" — which went stale
  at the 11→13 token growth and survived the very commit that wrote the policy against
  restating ordinals.)
- The per-token `reason`↔`direction` mapping is enumerated **once**, in the triage table
  in §Media Forward Path below. It is not repeated in this section.
- Every media-path metric carries `key_custody=operator` (ADR-0036 §4). It is a fixed
  non-identity label with exactly one value by construction, not a cardinality
  dimension.


---

## Media Forward Path

The ADR-0036 §2/§7 forward paths — datagram audio and, since story 3 MH-A2,
stream-per-group cut-through video (§"Stream-per-group path" below) — and their
§11 telemetry. Placed
immediately after the control plane above because a responder triaging "no
audio" reads them together: the control plane says *whether MH was told what to
forward*, and these say *what it did with the frames*.

Every metric here carries `key_custody=operator` and none carries a
participant, stream-identity or meeting dimension. See §"Not label material"
under Media Policy Metrics — that block is **extended** by this section, not
restated.

**The rule covers logs and span attributes, not only labels.** ADR-0036 §11 bars
participant and stream identity — `sender_id`, `slot_id`, stream number — from
metric labels, span attributes **and** media-path log fields alike; MC's catalog
states the same rule at the same width (`mc-service.md` §"Identity rules"). This
file used to state only the label half, which left an auditor comparing the two
free to conclude MH held the rule more narrowly.

Naming the colliding ordinal in the `declined_sender_binding_conflict` log was
proposed and declined. Two reasons, and the first disproved the premise the
proposal rested on: (1) the "bounded by an MC bug, not by traffic" rate argument
fails under the broken-or-racing-unbind cause, where **every reconnect collides**
and the line becomes a connect/reconnect trace for one identifiable stream —
safe only in the case nobody would read it; (2) without the two `participant_id`s,
which are barred under every reading of §11, a bare ordinal cannot be resolved to
who held it, so it does not answer the question it would be added for. The
range-vs-uniqueness distinction lives in the `outcome` label instead.

One counter here is a **lifecycle** counter rather than a control-plane or a
per-frame one: `mh_media_session_starts_total` records whether a connection ever
got as far as being able to forward. It is read first, which is why it is
catalogued first.

**A blind spot that applies to this whole section, stated first because a
reader who takes any single counter at face value will be misled.** MH is
keyless and never opens a frame, so it cannot observe any crypto- or key-layer
condition; and quinn's datagram **send** buffer evicts silently one layer beneath
MH's own egress queue. Both are elaborated at the entries below.
**The two directions are no longer symmetric, and the asymmetry is load-bearing:**
on the **receive** side quinn's eviction is observable **after the fact, per
connection, at teardown only** — `frame_rx.datagram`
counts every DATAGRAM frame it decoded, evicted ones included, which is what
`transport_receive_dropped` differences against — while on the **send** side
there is still no accessor and no counter, only a trace-level log. So an absent ingress-side signal means something **once the
connection has closed**, and nothing at all before then; an absent egress-side
signal still means nothing, ever. Neither direction gives MH a live detector,
and this change did not create one.
**Absence of a drop signal is not evidence that forwarding is healthy.**

> **READ THIS BEFORE READING ANY PANEL IN THIS SECTION: a flat zero across this
> whole family is not "no load", and the counter that tells you which it is
> comes first.**
>
> MH declines to start its media tasks for a connection it cannot bind to a
> `sender_id`, and it closes that connection rather than holding it open. Every
> handle in this family is resolved at process start, so the series all exist and
> render **present and flat at zero** whether MH is idle or failing —
> `frames_forwarded` 0, every `frames_dropped{reason}` 0, the latency histogram
> empty. That is **byte-identical between a healthy idle handler and one that has
> never started a single session**. This section's own rule — *absence of a drop
> signal is not evidence that forwarding is healthy* — is what condemns reading
> it as health.
>
> **`mh_media_session_starts_total` is the discriminator, and its `outcome` value
> names the cause without a hunt:**
>
> | Reading | Meaning, and where to look next |
> |---|---|
> | `outcome="started"` climbing, `mh_media_frames_forwarded_total{direction="ingress"}` flat at 0, **and `transport_receive_dropped` + `no_media_session` also flat** | **Ask this BEFORE client-vs-MH — but only after checking whether connections have closed.** The two drop tokens are emitted at connection teardown, so during an incident whose connections are still open they read flat **whatever is happening**, and this row cannot be used at all. With connections that have since closed, all three flat means no datagram reached this handler; confirm the publisher is transmitting before opening either service. **If sessions are still open, you have no ingress-loss signal — say so and escalate rather than concluding from the flat.** **This row previously read "Sessions start; no uplink arrives. Client-side, not MH." and that instruction misdirected three consecutive triage sessions in 2026-09** — the observed cause was that the only test in the tree which sends a media datagram was `#[ignore]`d, so every session in that fleet legitimately contributed zero frames. |
> | `outcome="started"` climbing, `forwarded{direction="ingress"}` flat at 0, **`transport_receive_dropped` moving** | Datagrams arrived and **MH never read them**. At or after the ingress-loop spawn: the loop is not draining, or quinn evicts faster than it drains. **Forensic, not live** — this token only increments at connection close, so during an ongoing incident it lags by the session length. Read its entry below before attributing: it is an upper bound and is client-influenceable. |
> | `outcome="started"` climbing, `forwarded{direction="ingress"}` flat at 0, **`transport_receive_dropped` flat but `no_media_session` moving** | Frames are arriving on connections MH **declined**. Not this row’s fault path at all — read the decline outcomes below; the remedy is upstream. |
> | `declined_no_sender_binding` climbing | MC answered with no usable ordinal. Several causes — including MC's per-meeting connection registry at capacity, which presents as an elevated-but-flat rate rather than a spike. `mc_media_sender_binding_responses_total` splits them; MH cannot. |
> | `declined_sender_binding_out_of_range` > 0 | MC's allocator **range**. Should read zero forever. Field corruption in transit, or a peer that is not MC. |
> | `declined_sender_binding_conflict` > 0 | Should read zero forever, and it is the only decline where the refused binding could have crossed media between participants. **Check MH's unbind path for that meeting before paging MC** — a broken or racing unbind produces this with MC entirely correct. |
> | `declined_mc_unavailable` climbing | MH→MC **reachability**. Cross-check `mh_mc_notifications_total{event_type="connected",status="error"}` for the attempt-level view. Declines after the full retry budget. |
> | `declined_mc_auth_rejected` climbing | MH's outbound credential failed: MC **refused** it, or MH could not **build** one. **MH's outbound auth — do not open MC's health.** Discriminate on the log: `"Authorization header parse failed"` present **on target `mh.grpc.mc_client`** ⇒ build failure, stay in MH; absent on that target ⇒ refusal, read MC's `mc_caller_type_rejected_total`. **The target qualifier is load-bearing** — the same message is emitted on `mh.grpc.gc_client` from the same pod, off the same service token, so an unqualified grep fails open. `mh_token_refresh_total{status="error"}` (what `MHTokenRefreshFailures` fires on), then `mh_token_refresh_failures_total` by `error_type`, are context for both and separate neither. **No timing tell** — see the entry below. |
> | `declined_mc_endpoint_unknown` climbing | MH has no usable MC endpoint for the meeting and never reached the network. A **registration** fault, not a reachability one — check `mc_grpc_endpoint` on the `RegisterMeeting` that programmed this handler, then `mh_grpc_requests_total{method="register_meeting"}` and MC's `mc_media_policy_pushes_total`. |
> | **Every outcome flat** while `mh_webtransport_connections_total{status="accepted"}` climbs | Connections never reach the binding boundary at all. The only remaining pre-boundary terminus is the **`media_dial` admission gate** — read `mh_jwt_validations_total{token_type="media_dial",result="failure"}` by `failure_reason`. |
>
> **A corroborating read, one row up rather than a hunt.** On the MH overview
> dashboard, `mh_media_policy_applies_total{outcome="applied"}` sits **one row
> above this section, under `MC Coordination & Outbound Auth`**. Control-plane
> healthy while every forward-path panel reads zero means MH was told what to
> forward and is not forwarding it — which the table above then attributes. The
> two rows are adjacent and neither is collapsed by default. (The row is named
> rather than described as "the same section" because row collapse is a one-click
> change nothing guards, and a responder who looks inside `Media Forward Path`
> for a panel that is not there concludes the doc describes a different
> dashboard.)

### `mh_media_session_starts_total`
- **Type**: Counter
- **Description**: Connections that attempted to start a media session, by terminal outcome — one increment per connection that reached a terminal bind decision (including the pending-cap refusal, which is decided before MC is asked). **A release while the bind is in flight is not counted here**: a removal-cause release closes the connection `handler_released`, and a `MEETING_ENDED` release whose late nonzero answer binds nothing closes it `declined` (see `mh_webtransport_session_closes_total` `code="declined"` case (c)).
- **Labels**:
  - `outcome`: the values in the table below
  - `key_custody`: `operator` (single value)
- **Cardinality**: bounded at the type level by `MediaSessionStartOutcome::ALL` x one `key_custody` value. Deliberately no restated integer — the outcome table below is the operator-facing artifact, and a second encoding of its length only rots. (The written-out length in `ALL` stays: that one is compile-checked.)
- **Usage**: **Read this first when triaging "no audio".** It is the precondition for every other metric in this section: a handler with no started sessions cannot produce a single frame, forwarded or dropped.

| `outcome` | Condition | Responder's first move |
|---|---|---|
| `started` | Bound; the three media loops were spawned. | Nothing. Health. |
| `declined_no_sender_binding` | MC answered with no usable `sender_id`. | **Upstream in MC.** The union of MC's `0`-answering outcomes, which MH structurally cannot split: `meeting_unknown` (routing/registration fault), `participant_unknown` (join race — transient and self-clearing), `user_ambiguous` (one user, two roster entries — **never** self-clears, and reconnecting *causes* it, so the `participant_unknown` remedy is actively harmful here). `mc_media_sender_binding_responses_total` splits them, which is why neither series is redundant. (`registry_full` retired with MC's connection registry in story 2 task 20; seen only from an MC image that predates it.) **Discriminate on the ratio, not the label**: a decaying fraction is a race; flat-and-total is a systematic identity mismatch between what MH names and what MC keys on — the shape of the defect this contract's own first cluster run found. |
| `declined_sender_binding_out_of_range` | MC answered above the 16-bit ordinal range. | **Should read zero forever.** MC's allocator **range**. Field corruption in transit, or a mis-versioned or foreign peer answering. |
| `declined_sender_binding_conflict` | The ordinal is already held by a **different** participant in that meeting; MH refused rather than overwrote. | **Should read zero forever.** Two candidate causes MH cannot separate: MC's allocator **uniqueness / non-recycling**, or MH failing to unbind a previous holder. **Check MH's unbind path for that meeting first.** |
| `declined_mc_unavailable` | The RPC reached MC (or the network) and yielded no usable response — timeout, transport failure, or a non-auth error status. | **MC availability / network.** Declines only after the whole retry budget, unlike the two fast reachability outcomes below. |
| `declined_mc_auth_rejected` | MH's outbound credential failed, by **either** of two routes: MC was reachable and **refused** it (`UNAUTHENTICATED` / `PERMISSION_DENIED`), **or** MH could not **build** one from the token it holds — in which case MC's reachability is unknown, MH never sent a request, and MC refused nothing. | **MH's outbound auth, not MC's health**, on both routes. Discriminate on the log line `"Authorization header parse failed"` **emitted on target `mh.grpc.mc_client`** — the qualifier is load-bearing, because MH emits the same message on `mh.grpc.gc_client` from the same pod off the same service token, so an unqualified grep is right for the wrong reason under this very fault and simply wrong when a GC-path parse failure coincides with a genuine refusal. Present on that target ⇒ build failure, stay in MH and escalate to auth-controller, because AC issued a token containing bytes illegal in an HTTP header value; absent ⇒ refusal, read MC's `mc_caller_type_rejected_total`. `mh_token_refresh_total{status="error"}` — the expression `MHTokenRefreshFailures` fires on, so a responder arriving from that alert sees the same query — then `mh_token_refresh_failures_total` broken down by `error_type` for *why*. Both are context on both routes and **separate neither** — a refresh can succeed and return a token MH cannot put on the wire, and a refresh can fail while the previously cached token still builds. An expired service token or a JWKS rotation fires the refusal route for every connection on the handler at once. |
| `declined_pending_cap` | The dial's verified (meeting, participant) already had `MH_MAX_PENDING_CONNECTIONS_PER_PARTICIPANT` connections awaiting MC's bind answer; MH closed it DECLINED without asking MC (story 4 MH-1, ADR-0039 §5). | **Expected near-zero; sustained = a client redial storm.** Read the client's redial behaviour and `dt_client_mh_connection_total`; MC is not involved. |
| `declined_mc_endpoint_unknown` | MH has no *usable* MC endpoint for the meeting — none recorded, or one that will not parse as an endpoint — so it never reached the network. | **Registration**, not reachability. Read what the `RegisterMeeting` that programmed this handler carried in `mc_grpc_endpoint`; MH never dialled, so MC's health is not the question. Not retried: every attempt re-parses the same string. |

**`started` means the loops were spawned, not that media flowed.** It is measured
strictly upstream of the frame counters, and that gap is the point — but it
**localises** a fault rather than attributing one. `started` climbing while
`frames_forwarded{direction="ingress"}` stays flat says only that the fault is at
or after the spawn; it does **not** say which side. It is specifically NOT a
client-side discriminator, and reading it as one is a documented incident: see
the first row of the table above. The discriminator is
`mh_media_frames_dropped_total{reason="transport_receive_dropped"}` — **but it
is a teardown-emitted counter and is therefore usable only over connections that
have already closed.** Moving, it means MH received datagrams and never read
them. Flat, it means *either* nothing was sent *or* the connections carrying the
loss are still open — those two are indistinguishable here, and treating flat as
"nothing was sent" during a live incident is the same fail-open mistake as the
retired row above, with a different mechanism. When sessions are still open, MH
has **no** ingress-loss signal at all; that is the documented gap in limitation
1 below, not a reading. A counter that waited for the
first forwarded frame would be a lagging duplicate of the frame counter and would
lose the exactly-once-per-connection property the sum depends on.

> **The ingress identity: what the sum now means, and the bounded residue.**
> With `transport_receive_dropped` and `no_media_session` added — both
> `direction="ingress"` — the sum
> `forwarded{direction="ingress"} + dropped{direction="ingress"}` **changed
> meaning**. It used to be *every datagram the ingress loop read*; it is now
> *every DATAGRAM frame the connection received*, which is what
> `forward.rs`'s comment always claimed and what was not previously true. Any
> panel or rule written against the old reading is now measuring something
> wider — in particular, **the read set requires subtracting the two new
> tokens back out.** The sum accounts for every frame received **except** frames
> still sitting in the ingress ring when the connection is cancelled: the
> forward loop returns on cancellation without draining, so those were counted
> as read (and are therefore excluded from `transport_receive_dropped`) but were
> never forwarded and never dropped. The residue is bounded by the ring itself —
> **at most `INGRESS_QUEUE_FRAMES` frames per connection, once, at
> teardown** — so it cannot accumulate or scale with traffic.
> **Counting the residue as its own drop reason was considered and REJECTED — do
> not re-derive it.** Two grounds. Draining on cancellation to eliminate the
> residue would delay shutdown in order to forward frames no subscriber is
> waiting for, against ADR-0036 §11's "MH sheds media sessions on restart, and
> that is the decision, not merely the current behaviour". And a token for it
> would fire exactly once per connection close with a value bounded by
> `INGRESS_QUEUE_FRAMES`,
> making it a fixed per-teardown tick whose rate tracks connection churn and
> nothing else — noise beside the real reasons.
> **This identity is documented but NOT machine-checked**, and will stay that way
> until the live detector above exists: no test can assert it as an equality,
> because the received term (`frame_rx.datagram`) is MH-side quinn state with no
> metric export, and asserting against a *sent* count is non-deterministic —
> QUIC datagrams are unreliable, so ordinary network loss would red a correct
> implementation. The integration coverage is therefore a one-sided sandwich
> (accounted + unread <= sent, plus a deterministic lower bound on the unread
> counter, plus a non-vacuity floor), which catches over-counting but cannot
> confirm the equality. Treat the identity as a design intent with partial
> coverage, not as a verified invariant. It is documented
> rather than eliminated because draining on cancellation would delay shutdown
> to forward frames nobody is waiting for. Expect the sum to fall short of the
> received count by a small multiple of connection count; that is this residue
> and not a defect.

**This is NOT a frame drop and must never be folded into
`mh_media_frames_dropped_total`.** No frame was dropped. This section defines
`forwarded + dropped = attempts`; a decline counted as a drop puts a non-frame
event in the drop-rate numerator and corrupts the denominator identity. The two
counters have disjoint units — sessions here, frames there.

**Increment boundary, and why it is not one step later.** A connection counts here
once it has passed the `media_dial` admission gate and **entered the media-session start sequence**,
whose first action is the MC-endpoint lookup — the same "first read of the thing
this metric is about" boundary `mh_media_policy_applies_total` uses. Pre-boundary
rejects (credential failure, handshake failure, framing errors) stay on
`mh_jwt_validations_total` / `mh_webtransport_connections_total` alone: "this
caller's token is bad" and "MC could not name this participant's sender" have
different owners. Putting the boundary one step later, at "MH issued the RPC",
was considered and rejected: a meeting never registered on this handler would then
close every connection while incrementing only an undifferentiated
`mh_webtransport_connections_total{status="error"}` plus a log line — MH healthy,
forwarding nothing, detectable only in logs, which is the exact failure this
counter exists to close, reproduced one condition earlier.

**Do not build a ratio against accepted connections.**
`sum(mh_media_session_starts_total)` is **not** equal to
`mh_webtransport_connections_total{status="accepted"}`. Connections that hang up
during the binding await, and verified dials whose meeting was released before
admission (closed `declined`, see `mh_webtransport_session_closes_total`), pass
the credential gate and never reach the decision. Those counters are that gap's
home.

Cancellation during shutdown does **not** increment: this counter records
decisions reached, and a cancelled await is not a decision.

### `mh_media_frames_forwarded_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHPausedSourceIngress` uses `direction="ingress"` (once per ingress frame) as its denominator and guard.
- **Type**: Counter
- **Description**: Frames MH accepted into the forward path (`direction=ingress`) and frames forwarded to a subscriber (`direction=egress`). **The egress meaning differs by path**: on the DATAGRAM path it is "the transport accepted the datagram"; on the STREAM path (story 3 MH-A2) it is "the rewritten header was pushed to the edge's downlink (MH-side)" — the instant the hop number is consumed — because a cut-through frame's tail is still in flight at that point. On the stream path `direction=ingress` is counted once per frame at HEADER completion, never per chunk or per edge.
- **Labels**:
  - `direction`: `ingress` (publisher→relay) or `egress` (relay→subscriber)
  - `key_custody`: `operator` (single value)
- **Cardinality**: Low (2)
- **Usage**: **This is the drop-rate denominator.** The bytes counter cannot denominate a frame count, which is the first thing a future reader will try to delete this as redundant with.

`direction` is **pipeline-relative and never participant-relative**. `uplink`
and `downlink` are barred: both readings are 2-valued and a catalog entry cannot
tell them apart, but only the pipeline-relative one is structurally incapable of
growing a third value that individuates a participant.

**Build the drop rate on the attempts SUM, never on one addend**
(`alert-conventions.md` §"the attempts-denominator inversion"):

```promql
# Egress drop rate. The denominator is forwarded + dropped, i.e. ATTEMPTS.
sum(rate(mh_media_frames_dropped_total{direction="egress"}[$__rate_interval]))
  / (
      sum(rate(mh_media_frames_forwarded_total{direction="egress"}[$__rate_interval]))
    + sum(rate(mh_media_frames_dropped_total{direction="egress"}[$__rate_interval]))
    )
```

A frame that decoded cleanly but reached no edge counts on
`forwarded{direction="ingress"}` **and** on `dropped{reason="no_subscriber"}`:
it was ingested successfully and delivered nowhere. That keeps the ingress
attempts sum whole — every datagram received is either an ingress drop or an
ingress forward — while attributing the failure to the egress-side cause it
actually has.

**N-WAY FAN-OUT ACCOUNTING IDENTITY (story 2 R-28) — stated once, here.** One accepted
ingress frame becomes **E egress attempts**, one per egress edge naming its sender
(E = that sender's subscriber count on this handler). So `forwarded{direction="egress"}`
is **not comparable** to `forwarded{direction="ingress"}`: with loopback gone and N-way
fan-out live, egress forwards exceed ingress forwards on every healthy multi-party
meeting, and an "egress / ingress" delivery ratio reads ABOVE 1 when healthy. Every
ratio is therefore built within ONE direction:

- **Egress delivery is egress-internal**: `forwarded{egress} / (forwarded{egress} + dropped{egress})`
  — the MH Media "Egress Delivery Ratio (per-edge, egress-internal)" panel, redefined in story 2.
- **Egress over ingress is a FAN-OUT measure, not a delivery measure**: the MH Media
  "Mean Fan-out (egress forwards per ingress forward)" panel, whose expected value is the
  mean subscriber count per forwarded frame (denominator guarded `> 0`).
- The ingress identity is unchanged: every datagram received is an ingress drop or an
  ingress forward.

**EVERY egress series is counted per EDGE except one.** `forwarded{direction="egress"}`
and every `direction=egress` drop reason — `egress_queue_overflow`,
`connection_closed`, `transport_send_refused`, `no_local_subscriber`,
`relay_rewrite_failed` — count once per
(frame × subscriber), because that is the unit at which each outcome happens.
**`no_subscriber` is the exception and counts once per FRAME**, because the frame
reached *zero* edges and there is no per-edge event to count. Two consequences a reader of the drop-rate expression needs: under
fan-out the numerator mixes the two units, and in a meeting where nobody is
subscribed the egress drop rate reads 100% off a single frame. Both are
defensible and neither is inferable from the series names, which is why they are
stated here.

### `mh_media_frames_dropped_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHTransportInconsistent` reads `reason="transport_mismatch"` (its second arm). Per-path stream drops are not alerted, by decision.
- **Expected-empty**: yes — every fault reason reads zero on a healthy path; the two exceptions are named, not hidden: `no_subscriber` shows a short in-flight tail when a sender's last subscriber leaves, and `server_muted` is non-zero during healthy moderation (both below)
- **Type**: Counter
- **Description**: Frames MH did not forward, by reason.
- **Labels**:
  - `reason`: one layered label space with two families, below
  - `direction`: `ingress` or `egress`; each reason has exactly one
  - `key_custody`: `operator` (single value)
- **Cardinality**: Low — bounded at the type level by the compile-checked `MediaDropReason::ALL` plus `media_protocol`’s `ALL_REJECT_REASONS`, × one `key_custody` value. **Deliberately no restated integer**: the two vocabularies below are the operator-facing artifact, and a second encoding of their combined length only rots — `mc-service.md` §`mc_media_sender_binding_responses_total` records one drifting four times inside a single devloop. The codec half is not merely tedious to restate but **unrestatable in principle**: `resolve_media_handles` builds it by iterating `ALL_REJECT_REASONS`, so a new codec token added upstream gets an MH series with no MH edit. (The written-out lengths in `MediaDropReason::ALL` and in the handle array stay: those are compile-checked, and they are the guard.)
- **Usage**: The primary "why is there no audio" signal. Read it with the forwarded counter, never alone.
- **Fan-out units**: see the N-way fan-out accounting identity under `mh_media_frames_forwarded_total` — egress drops are per edge (except `no_subscriber`, per frame), so they are comparable only with egress forwards.
- **A SOLO PARTICIPANT PUTS NO FRAMES ON THIS COUNTER AT ALL, AND THAT IS HEALTHY** (story 2 task 16, verified against code; this corrects the task text's premise that a solo participant produces a climbing `no_subscriber` series). Story 1's loopback (the sender forwarded back to itself) is removed. A publisher nobody holds is sent an EMPTY target set by MC (`DirectiveOutcome::EmittedEmptyTargets`, `crates/mc-service/src/media_signaling/directive.rs`: "empty. That means send nothing."), and the SDK builds and sends nothing on an empty set (`packages/sdk-core/src/media/pipeline/egress.ts`, `submit()`). So a one-person meeting reads flat on ingress AND on every drop reason. `no_subscriber` is healthy only as a short in-flight tail: frames already sent when the last holder leaves, before the empty directive lands. **A SUSTAINED `no_subscriber` is a fault**: a client is sending while MH has no edge naming it. Either MC's send directive and MH's installed policy disagree (MC's assignment and push path, Scenario 15's divergence family), or MC and MH agree and the client is ignoring its directive (a stale SDK bundle, or a misbehaving or hostile participant — the sender is an untrusted client). Divergence checks coming back clean is what separates the two. Not a quiet meeting either way.

**`reason` is ONE layered label space, not two vocabularies.**
`media-protocol`'s `reject_reasons!` macro documents its tokens as "the
structural / parse subset of a **shared** `reason` label space", and **MH is a
first-class member of the codec layer** — `RejectReason::producible_by()` names
`rewrite_relay_region` as a producing entry point. MH emits the codec tokens
**verbatim** via `RejectReason::as_str()`, iterating the codec's own generated
list so a new codec token upstream gets an MH series automatically. It never
re-spells one, and it never invents an MH spelling for a condition the codec
already names.

**Codec family** (`direction=ingress`, always). Every codec token MH emits comes
from `decode_datagram`, i.e. names a **sender-side** condition. There is
deliberately **no `entry_point` label**: a failure from `rewrite_relay_region`
on an already-decoded frame is not a sender fault at all and carries its own
`relay_rewrite_failed` token instead, which resolves the mis-attribution
structurally rather than with a dimension. `RejectReason::operator_meaning()`
carries one triage sentence per token, and
`RejectReason::reachable_on_stream_carried_frames()` — not a token's name — is
what a future video panel or alert must consult to decide which series it can
ever populate.

**MH-local family.** Grouped by what a responder does, because "this counter
moved" means *investigate the sender or the load* for one group and *we have a
bug* for the other:

*Should-read-zero invariant-violation tokens.* A counter that should read zero
forever is a good counter; one that mixes expected shedding with an invariant
violation can never be alerted on.

| `reason` | `direction` | Condition | What a responder does |
|---|---|---|---|
| `transport_send_refused` | egress | The seam refused a datagram it should have accepted (`TooLarge`, `DatagramsUnsupported`, or the test double's `WouldBlock`). | The `EgressQueueDoesNotBindFirst` ordering premise broke, or MH built an oversize datagram. Check `MH_DATAGRAM_BUFFER_AUDIO_FRAMES` against the application bound. |
| `relay_rewrite_failed` | egress | `rewrite_relay_region` failed on a frame that had already decoded cleanly. | **An MH bug.** Not a sender fault: the frame passed full header validation moments earlier. |

*Saturation-or-input tokens.* Expected under load or under a misbehaving
sender; none is a bug on its own.

| `reason` | `direction` | Condition | What a responder does |
|---|---|---|---|
| `ingress_queue_overflow` | ingress | MH's bounded ingress ring shed its oldest frame. | MH ingest is saturated — the forward loop is not keeping up with the receive loop. Look at CPU and at handler load, not at the sender. |
| `egress_queue_overflow` | egress | MH's bounded egress ring shed its oldest frame. | A slow subscriber. **This is expected load shedding**, not a fault; read the blind-spot note below before concluding anything from its level. |
| `connection_closed` | egress | The subscriber's connection — or, on the stream path, its downlink STREAM (a peer `STOP_SENDING`, or `open_uni` failing) — closed mid-flight. On the stream path it is counted on the frame that DISCOVERS the dead downlink (that frame is not pushed, so it is never also `forwarded{egress}`); the edge then waits for the next group start. | **Routine** — a participant leaves every meeting, many times. A *spike* is real signal (a client-side crash loop, a network event); a steady trickle is normal. Deliberately split from `transport_send_refused` so that counter stays alertable. |
| `oversize_datagram` | ingress | The received datagram's byte length exceeded the wire-format frame maximum, rejected before any parse. | A sender build defect or a hostile peer. **Not** the codec's `payload_length_exceeds_max`, which is the declared *field* exceeding the max during header validation — same constant, two checks, two tokens, and the distinction tells you whether anything was parsed at all. |
| `stream_rate_limited` | ingress | A publisher connection exceeded `MH_STREAM_OPENS_PER_CONNECTION_PER_SEC` (a token bucket, burst = rate), enforced at accept. The over-limit stream has ONLY its header prefix read — its GoP counter recorded so MH repairs that source by keyframe request (story 3 amendment 4: the publisher does not re-key for MH's refusal) — then is `STOP_SENDING`'d. A malformed header is stopped without a counter and gets no repair; still counted here once. **Live since story 3 MH-A2; header read since MH-B.** | **One increment per refused STREAM on a frames counter: a LOWER BOUND on frames lost** (a group's frames are never read). A real publisher opens one stream per keyframe; a sustained rate means a client churning group streams (a defect or a hostile peer), never load. |
| `partial_frame_discard` | ingress | A publisher's group stream ended — FIN, `RESET_STREAM`, a mid-frame stall, or its connection closing — while a frame HEADER was partly buffered. **Live since story 3 MH-A2; re-classified from egress to INGRESS** there: that frame never reached `forwarded{ingress}` (counted at header completion), so this term keeps the stream path's ingress identity whole. A stream ending mid-PAYLOAD does not count here (the frame was already forwarded); its downstream streams reset, on `mh_media_group_resets_total`. It counts on EVERY non-clean end, MH's own abort (connection teardown, shutdown) included: a publisher disconnect reaches the group as a read error or as an abort, decided by scheduling, and one event must not have two counts — at most one per live group per teardown. | A sender fault or a lossy uplink. A steady trickle alongside `publisher_reset`/`publisher_stall` resets is a client abandoning groups mid-frame. |
| `no_policy` | ingress | No forwarding policy is installed for this meeting. | **The remedy is the control plane, not this handler.** Read `mh_media_policy_applies_total` and MC's `mc_media_policy_pushes_total`. |
| `no_subscriber` | egress | A policy is installed and the frame was attributed to a declared source stream, but no egress edge names THAT source stream (story 3: the index is per (sender, stream), so a watched sender's unwatched other stream lands here). | A short in-flight tail after a sender's last subscriber leaves is healthy. **Sustained** means the client is sending against an empty edge set: MC's directive and MH's policy disagree (MC's assignment and push path), or they agree and the client is ignoring its directive (stale bundle or hostile participant). A solo participant produces NONE: MC directs it to send nothing (see above). |
| `no_local_subscriber` | egress | An edge names a subscriber with no connection on this handler. | Ordinary under multi-handler assignment (§9), where a meeting's participants are spread across handlers. Sustained and unexpected means a stale assignment. |
| `unmatched_stream` | ingress | The frame's uplink relay `stream_id` names no stream MC declared for its connection-bound sender (story 3 R-20; `internal.proto` `SourceStream`). Dropped after decode, before routing, consuming no hop number. A label above 255 lands here (never truncated). On the TRANSITIONAL reading (no `source_streams`; until MC-B), every label other than 0 lands here. | Declaration drift (MC's `source_streams` lacks a stream the client was directed to send) or a sender labelling outside its declaration — during the MC-A gap, first check that clients stamp the send id (audio 0). The label is publisher-set and unauthenticated: this counts a mismatch, it identifies no stream. Its remedy differs from `transport_mismatch`'s, which is why the two are separate. |
| `transport_mismatch` | ingress | The uplink id names a declared stream, but the frame arrived on a transport other than that stream's declared `transport_mode` (story 3 R-20). Checked before the disposition, so a server-muted stream's wrong-transport frame counts here. | A sender fault (a client sending a stream on the wrong transport) or a client/MC transport-contract fault — not declaration drift. Zero on a healthy fleet; a patched client relabelling video onto datagrams shows here. |
| `transport_receive_dropped` | ingress | Datagrams the QUIC connection received that **no MH reader ever saw**. Computed exactly at connection teardown as quinn's `frame_rx.datagram` minus the count the ingress loop actually read. | **The client fleet or MH session-start latency — not MH's forward path.** Read the three limitations in the blockquote below this table BEFORE acting on it: it is forensic rather than live, it is an upper bound, and it is client-influenceable. Its ordinary contributor is a client publishing before its `SendDirective` arrives, or reconnecting into a handler it already holds a directive for and racing the new connection's setup. |
| `no_media_session` | ingress | **Not redundant with the row above — see the note beneath this table.** Datagrams received on a connection whose media session MH **declined**, so no ingress loop was ever spawned and every one was discarded. Exact in the sense that matters — there is no reader to overlap with, so the whole received count IS the loss and no differencing is needed. **"Exact" qualifies the no-reader property, not a race with the wire**: the sample is taken *after* the session close completes — after the decline's MC notification, the MC-unavailable arm's jittered sleep, AND the coded session close with its bounded wait for the peer (ADR-0039 §7) — deliberately: a publishing client sends throughout, so sampling earlier would under-count by exactly the window the slowest decline arm holds open. That leaves one residue — a datagram already in flight when the close goes out is discarded uncounted. Bounded by one RTT, per connection, once. | **Diagnostic only; do not alert on it.** It is fully explained one entry up by `mh_media_session_starts_total{outcome="declined_*"}`, which names the cause; this token only says how much media the declined connections were carrying. A large value during an MC outage is expected, not additional signal: MH's MC-client retry budget keeps each declined publisher transmitting for tens of seconds before its close lands. |

> **The `transport_send_refused` / `transport_receive_dropped` pairing is
> LEXICAL, NOT SEMANTIC — do not import one's discipline onto the other.** The
> shared `transport_*` prefix says only "the layer below us", in opposite
> directions. Their *groups* are opposite too: `transport_send_refused` is a
> should-read-zero invariant violation, alertable at any non-zero value;
> `transport_receive_dropped` sits in this saturation-or-input table and has a
> legitimately non-zero tail. A reader who infers symmetry from the surface will
> either alert on ordinary noise, or — worse — dismiss a genuine rise as "the
> usual tail" because they half-remember the counter as the routine one. The
> names pair; the readings do not.
>
> **Three limitations on `transport_receive_dropped`, stated here because a
> panel or alert built on it without them will over-claim.**
>
> **1. Forensic, not detective.** The delta is only computable once the ingress
> loop's read count is final, so **nothing increments until a connection
> closes**. Meetings run for an hour; during an ongoing incident this token is
> silent. It does **not** close the "detect silent media loss while it is
> happening" gap, and no dashboard panel, alert annotation or runbook sentence
> may imply that it does. The live form needs one more series —
> `mh_media_datagrams_received_total`, a periodic sum of `frame_rx.datagram`
> over live connections — because the **accounted** side is already live today:
> the **read** set is live today as
> `forwarded{direction="ingress"} + dropped{direction="ingress"} −
> dropped{reason="transport_receive_dropped"} −
> dropped{reason="no_media_session"}`, less the bounded residue described below.
> The two subtractions are load-bearing and easy to omit: both new tokens are
> themselves `direction="ingress"`, so the unsubtracted sum is the **received**
> set, not the read set. (`crates/mh-service/src/media/forward.rs` increments
> `forwarded{ingress}` on the `no_subscriber` path precisely to keep the sum
> whole.) **Why this is worth
> building and not merely nice to have**: without it MH has no detective signal
> for silent ingress loss at all — only a forensic one — and the nearest
> substitute requires a responder to already know the publisher's expected frame
> rate, which is not recorded anywhere. Tracked in `docs/TODO.md`
> §Media Path Obligations, under the R-15 entry.
>
> **1b. It is a union of three windows and cannot be split.** The delta covers
> datagrams that arrived *before* the ingress loop was live, datagrams evicted
> *mid-session* while the loop was behind, and datagrams that arrived *after*
> teardown began. MH cannot separate them without further sampling. The
> pre-session window is expected to dominate, but **do not assume it**: the day
> it does not is the day the mid-session case matters most, and a responder who
> read this token as purely pre-session will look at the client fleet while MH's
> forward loop is the one falling behind.
>
> **1c. There is deliberately no per-connection or per-participant breakdown of
> this counter, and there never can be.** A per-connection count of media frames
> at ~50/s is talk duration for a named participant, and `connection_id` is
> logged beside `participant_id`, so such a breakdown would be joinable back to
> a person. The count is carried in a newtype implementing neither `Display` nor
> `Debug`, which makes exposing it a compile error rather than a review comment.
> There is no getter: the newtype's only method consumes the value and returns
> the difference against the received count, so the per-connection number never
> leaves the module in a form anything could label, log or export. The bar is
> structural, not a comment asking reviewers to be vigilant. Do not propose a
> `sender_id`, `connection_id` or `meeting_id` dimension here.
>
> **2. An upper bound on genuine loss, not a measurement of it.** The delta
> counts every DATAGRAM frame quinn decoded and MH did not read — which includes
> frames `wtransport` itself discarded for a WebTransport session-id mismatch,
> because quinn records `stats.frame_rx` when it decodes the frame and
> `wtransport` drops the mismatch afterwards. Those never had an MH reader and
> never could have.
>
> **3. Therefore client-influenceable, which is why it sits in the
> saturation-or-input group and not the should-read-zero one.** An authenticated
> client can raise this series at will. A should-read-zero classification would
> have handed any such client a lever to force an on-call page, so **no alert on
> this token may use a bare `> 0` trigger** — it needs a rate over a sustained
> window, like every other member of its group.

**Why `transport_receive_dropped` and `no_media_session` are two tokens and
neither may be deleted as redundant.** They share a mechanism — datagrams quinn
received that no MH reader consumed — and differ only by the connection's
outcome: a session that *started* versus one MH *declined*. That is enough,
because the remedies diverge completely (the client fleet and MH's own
session-start latency, versus the control plane and MC), and because **neither
series is a function of the other**: a fleet can produce either with the other
flat, so no arithmetic recovers one from the other. They are also not
interchangeable in volume — MH's MC-client retry budget keeps each declined
publisher transmitting for tens of seconds, so during an MC outage
`no_media_session` can exceed `transport_receive_dropped` by orders of
magnitude, and a single merged series would bury the client-behaviour signal
under a control-plane one exactly when both matter.

**MH must never emit a crypto- or key-layer token** — `signature_invalid`,
`decrypt_failed`, `unwrap_failed`, `replay_detected`, `wrap_key_id_mismatch`,
`no_kek_for_generation`, `kek_generation_stale`, `no_roster_entry`,
`no_transmit_key`. MH is keyless and
never opens a frame, so such a series would assert a verification MH is
structurally incapable of performing — and an operator reads it as "MH validates
frames", after which someone relies on a control that does not exist. Those
tokens are the client's (story task 19). **MH must also never emit
`sender_not_assigned`, for a different reason**: it is the client's
`assignment`-layer sibling of MH's own `no_subscriber` (a policy is installed
but no egress edge names this sender), so MH is *not* blind to that condition —
it already names it. The bar exists to avoid a cross-layer spelling collision:
MH re-spelling it would merge drops from two different layers under one
`sum by(reason)` token. The bar is executable:
`crates/mh-service/tests/media_metrics_integration.rs` asserts MH's own
vocabulary is disjoint from every token in
`proto/test-vectors/frame-v3.vectors.json`.

> **Blind spot 1 — relay-side corruption has NO MH-side signal, by
> construction.**
>
> The relay-region offset is derived per frame from the frame's own header,
> never precomputed, because it moves with the key-bearing flag and the
> extension length — both of which are live on audio. If a relay-side offset
> defect ever overwrote part of the *signed* publisher region, **every receiver
> would count `signature_invalid` and MH would count nothing at all** — correctly
> so, since MH cannot observe crypto-layer conditions. So the structural
> guarantee in the code is the **only** control here; there is no detector
> behind it. **Absence of a drop signal is not evidence that forwarding is
> healthy.**
>
> **Runbook obligation (open)** — owner: operations, story task 21. The
> media-datagram-drop scenario must carry the correlation rule: *a client-side
> `signature_invalid` rate with a flat MH drop series points at the relay, not
> at the sender.* Recorded here rather than left in a review thread because
> reviewer messages do not survive to task 21 and this file does.

> **Blind spot 2 — `egress_queue_overflow` reads FLAT at exactly the moment loss
> is worst, and it is UNMITIGATED today.**
>
> This counter observes **MH's own application queue and nothing else**. It is
> never a transport signal: quinn's datagram send buffer sits one layer beneath
> it and evicts the oldest queued datagram silently — no `ConnectionStats`
> field, no lost-packet accounting (an evicted datagram was never transmitted),
> only a trace-level log line, which ADR-0036 §11 rules out in terms ("A log
> level is not an acceptable gate"). Under congestion severe enough to saturate
> quinn's buffer but not MH's, **"no loss" and "loss we cannot see" are
> indistinguishable on this signal.**
>
> ADR-0036 §1 decided the mitigation — size the transport buffer so the
> application bound trips first — and MH startup-validates that relationship
> (`ConfigError::EgressQueueDoesNotBindFirst`). But that holds only *while the
> configured relationship holds*: it does not make the counter honest under
> misconfiguration, nor if quinn's buffer is pressured by anything other than
> MH's queue depth.
>
> **Obligation (open)** — owner: client, story task 19. The honest compensating
> control is the **far-end hop-sequence gap** counter: MH assigns
> `hop_sequence` before handing the datagram to the transport, so a
> quinn-evicted datagram consumes a hop number and never arrives, and the
> receiver observes a genuine gap. **That counter does not exist anywhere in the
> tree today** — `hop_sequence` appears only as a codec field and in test
> vectors — so this blind spot is currently **unmitigated**, and this entry says
> so rather than cross-referencing a control nobody built. An MH-side *ingress*
> hop-gap counter would not substitute: the eviction is on MH's **downlink**, so
> only the client can see it.

*Policy tokens* (story 2 R-9). A THIRD group, neither an MH fault nor a
sender fault: the frame was dropped because the control plane told MH to drop
it. Neither of the groups above fits, because what a responder does differs —
read the drop against whether it was INTENDED.

| `reason` | `direction` | Condition | What a responder does |
|---|---|---|---|
| `server_muted` | ingress | Server mute at ingress (ADR-0036 §7; story 3 R-16), on either path: the SENDER-LEVEL shortcut — every declared stream of the spawn-bound sender is DROP_AT_INGRESS (at least one declared) — checked at the top of `forward_one` before decode, so even an unattributable frame counts here; or, after attribution, the frame's declared stream is DROP_AT_INGRESS (per-kind mute while the other kind flows). Before fan-out either way, so it consumes no hop number. | **Not a fault in either direction.** Zero while no mute is active, AND the expected steady state while one is (MC-B: a server mute also withdraws the kind's send directive, so a compliant client stops sending and this drop is the backstop); non-zero under a mute is frames sent anyway — in-flight across the withdrawal, or a client sending against a withdrawn directive. The diagnostic value is reading it — zero or not — against whether a mute was intended. The remedy for an unwanted mute is the control plane: read the meeting's registration snapshot (MC). |

The series is **present at zero from process start** (pre-registered by
`resolve_media_handles`, which walks `MediaDropReason::ALL`), so **absent is
NOT zero**: an absent `server_muted` series means MH is not up or not scraped,
never "nobody is muted".

**What a deployed zero means.**

1. **Enforcement is live at MH as of story 2 task 10.** The drop path and this
   counter are real and tested end to end (env-test S4 in
   `crates/env-tests/tests/26_mh_quic.rs`). It never was a token with no
   enforcement behind it (as `stream_rate_limited` and `partial_frame_discard`
   were until story 3 MH-A2 gave them their stream-path producers).
2. **MC programs the mute per kind as of story 3 MC-B**: a host's server mute
   of kind K sets the muted participant's K stream to `DROP_AT_INGRESS` in
   `source_streams` on every registration snapshot MC pushes to a handler
   carrying that sender's edges (`crates/mc-service/src/media_routing/slots.rs`),
   AND withdraws K's send directive (empty targets), so a compliant client
   stops sending K. (Story 2's sender-only `server_muted_sources` carrier was
   deleted by MC-B.) This is a DROP counter, and the ingress drop is the
   BACKSTOP behind the withdrawal, so **a zero is the expected steady state
   under a mute**: no mute is in force, OR a mute is in force and the client
   honoured the withdrawal, OR the source is silent, disconnected, in grace,
   or not yet on this handler. A non-zero rate under a mute means frames
   arrived anyway — in-flight frames across the withdrawal, or a client
   sending against a withdrawn directive. So a zero never means no mute is in
   force; MC's `mc_media_server_muted_sources` gauge is the state signal.
3. **MC-side signals, and how to compare them with this counter.**
   `mc_media_server_mute_requests_total{action,outcome}` counts host mute
   EVENTS; `mc_media_server_muted_sources` is the STATE (participants MC holds
   server-muted, summed per MC pod — see `docs/observability/metrics/mc-service.md`).
   The comparison is **fleet-aggregate and directional only**:
   `sum(mc_media_server_muted_sources)` across MC instances against
   `sum(rate(mh_media_frames_dropped_total{reason="server_muted"}[5m]))` across
   MH instances. Per instance it is not a signal at all, because MC and MH
   meeting sets do not nest. A level and a counter are **never divided**: a
   gauge above zero while the fleet drop rate is flat is the NORMAL shape since
   MC-B (a compliant client honours the withdrawal and sends nothing to drop),
   so it is a CANDIDATE disagreement only after item 2's causes are excluded —
   above all that one (MC: `mc_media_send_directive_withdrawals_total{reason="server_muted"}`
   rose). The comparison now detects only a sender that ignored its empty targets. It is
   the same class as any pod-level last-write-wins value and the env-tests README
   rule against reading shared pod-level values as per-entity evidence — a
   known shape, not a quirk of this metric. The pod-level gauge answers "is any
   mute in force on this MC pod", never "in THIS meeting" (ADR-0036 §11 bars
   that dimension); the meeting-scoped question is answered by MC's decision
   log (target `mc.webtransport.connection`, one INFO line per decided server-mute request, naming requester, target, action and outcome).

**Per-kind, in slot terms (story 3).** MH binds the sender per connection and
attributes each frame by (that sender, the uplink relay id) against MC's
`source_streams`; a DROP_AT_INGRESS stream drops here while the sender's other
streams flow. The relay label is publisher-set and unauthenticated at MH: a
relabelled frame must still match a declared stream and transport, and reaches
only that stream's slots, where receivers decode by slot kind. A sender whose
every declared stream is DROP_AT_INGRESS drops on every frame (the sender-level
shortcut, before decode). There is no other reading: a registration with
egresses and no `source_streams` is rejected (`rejected_transport_inconsistent`).
> **Corrected 2026-10-13.** This paragraph said per-stream ingress mute was
> foreclosed and per-kind mute would move to MC's egress edge set; that
> conclusion is superseded. Single home of the reasoning: `internal.proto`
> `SourceStream` (moved from the deleted `MutedSource` by MC-B).

**Who can set it.** A patched CLIENT changes nothing observable: the sender is
bound at spawn after the `media_dial` admission gate and the frame carries no sender id, so no
client input reaches the decision. A holder of the `service.write.mh`
credential (granted only to MC by AC's default scopes) can set or clear a mute
through the registration contract, which authorizes on scope alone — that
principal set also includes any on-path position on the cleartext MC->MH hop,
as recorded (and bounded) in `docs/TODO.md` §Media Path Obligations. A mute
installed under a DIFFERENT `mc_id` leaves MH's register-path takeover WARN;
one installed with the owning MC's own credential leaves nothing but this
counter. Unsupported and untooled.

**No alert**, recorded: a non-zero rate is healthy moderation, and the inverse
("a mute that should be dropping is not") needs a per-meeting correlation
ADR-0036 §11 bars. Not added to the invariant-violations stat panel. The
`sum by(reason)` ingress-drop panels break it out automatically. The decision's
home is the `DELIBERATELY NO ALERT` comment above `MCEndMeetingOwnershipRejected`
in `infra/docker/prometheus/rules/mc-alerts.yaml`, inventoried in
`docs/observability/alerts.md` §Deliberate absences (MC); coverage is env-test S3
and MH runbook Scenario 19 (Server Mute Not Taking Effect At Ingress). The ADR-0031
demonstration is to apply a mute and watch THIS reason move, not only MC's
`mc_media_server_mute_requests_total`.

**Interaction with `MHIngressDatagramsNeverRead`.** A muted frame is a real
ingress attempt, so `server_muted` enters that rule's ingress denominator
(`forwarded{ingress} + dropped{ingress}`). A sustained mute therefore dilutes
its `transport_receive_dropped` ratio — the fail-quiet direction; the rule's
description says so.

### Stream-per-group path (story 3 MH-A2)

Video forwards **cut-through** on one unidirectional stream per group: MH reads
each frame's header (the maximum payload enforced against the length field
before anything is accepted), writes a per-subscriber rewritten header, and
passes payload chunks to each subscriber as they arrive. Each subscriber
destination (egress edge) has a capped backlog; past it MH **RESETS** that
destination's group stream (never finishes it) and the edge waits for the next
group start. Accounting rules a responder needs before reading any panel:

- **Frames WITHHELD by the group-start gate are uncounted.** A subscriber's
  first forwarded frame from any source is a group start, and a pending switch
  keeps the old source until the new one's group start — frames gated that way
  increment no drop token (they are policy, not loss, and consume no hop
  number). On video the MH Media "Mean Fan-out" panel therefore reads BELOW the
  subscriber count while healthy.
- **Frames lost in an abandoned group are NOT re-counted as frame drops.**
  Frames whose header was pushed stay `forwarded{egress}`; the frame whose
  header push overflows the backlog, and the rest of that group for that
  destination (gated until the next group start), are uncounted. The
  group-level signal is `mh_media_group_resets_total`.
- `stream_rate_limited`, `unmatched_stream` and `transport_mismatch` on the
  stream path count ONCE per refused stream (the stream is stopped) — lower
  bounds on frames lost. `server_muted` and `no_policy` count per frame: the
  stream keeps being read so a lifted mute resumes at the next group start.

### `mh_media_group_starts_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHVideoKeyframeStorm` reads `direction="ingress"` (numerator, per open ingress group); `MHVideoSubscriberBacklogResets` reads `direction="egress"` (denominator and guard).
- **Type**: Counter
- **Description**: Groups (uni streams) started. `direction=ingress`: one per accepted publisher group stream whose first frame was ATTRIBUTED (a refused or attribution-failed stream never counts). `direction=egress`: one per downlink stream actually opened to a subscriber (when `open_uni` returns).
- **Labels**: `direction` (`ingress` | `egress`), `key_custody`
- **Cardinality**: Low (2)
- **Usage**: Stream churn. Egress over ingress is the mean number of destinations a group reaches.

### `mh_media_group_resets_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHVideoSubscriberBacklogResets` reads `reason="subscriber_backlog"` over egress group starts, fleet-wide only (per-path recovery stays a panel, R-12). The 1+N counting is why that ratio over-reads.
- **Expected-empty**: no — `subscriber_backlog` and `publisher_*` have a legitimate tail on real networks
- **Type**: Counter
- **Description**: Downlink groups MH abandoned for ONE destination (RESET, never finished). **One per downlink group abandoned for a destination, whether or not its uni stream was opened** — a full downlink channel or a backlog overflow on an edge with N live downlinks counts 1 + N — counted in exactly one place (`Downlink::abandon`), whether or not the transport reset then succeeds. **Not a subset of `mh_media_group_starts_total{direction="egress"}`** (a group can be abandoned before its stream opens), so never build resets/starts as a "share of groups abandoned" without that caveat. Every reset carries the single reasonless application code `GROUP_ABANDONED`; the reason is MH-local. A stream reset by the transport seam's DROP contract because the subscriber's connection is already gone is **deliberately uncounted** (the destination no longer exists).
- **Labels**:
  - `reason`: `subscriber_backlog` | `publisher_reset` | `publisher_stall` | `source_ended` | `edge_removed`
  - `key_custody`: `operator`
- **Cardinality**: Low (5). No `direction`: every reason is egress-side.
- **Usage**: Group-level abandonment. Counts GROUPS, kept out of the frame identity.

| `reason` | Condition | What a responder does |
|---|---|---|
| `subscriber_backlog` | The destination's backlog (`MH_EGRESS_STREAM_BACKLOG_BYTES`, per destination) overflowed, its writer fell two groups behind, or its downlink channel was full. | A slow subscriber path. Recovery is MH's own keyframe request, once per (source stream, counter) via the edge's Waiting state (`mh_media_keyframe_requests_sent_total{trigger="initial"}`); repeated resets on one path below the fixed bitrate are accepted in story 3. |
| `publisher_reset` | The publisher's group ended mid-group for a **publisher-side** reason: `RESET_STREAM`, a FIN that truncates the frame in flight, or MH refusing the rest of the group for a sender fault (that fault is counted on `mh_media_frames_dropped_total` by its own token). | The publisher side, never "the client reset its stream" alone — read the drop tokens first. A refusal on a stream's FIRST frame resets nothing (nothing downstream exists yet). |
| `publisher_stall` | The publisher sat mid-frame (mid-header or mid-payload) with no progress past `MH_STREAM_MID_FRAME_STALL_MS`; the ingress stream is also stopped. Armed only once the stream's FIRST header has completed (story 3 amendment 4): a stream that has never completed a header has forwarded nothing and is bounded by the declared concurrent-stream limit instead. | A stalled or slowloris publisher. An inactivity bound: a trickling publisher keeps its own frame open, harming only its own media. |
| `source_ended` | The forwarded source ended: its publisher's connection closed (or MH shut the group down), or MC stopped declaring the stream. | Routine on leave. |
| `edge_removed` | MC removed the edge mid-group, or `EndMeeting` released the meeting. | Routine on reassignment. |

### `mh_media_stream_ingress_groups`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHVideoKeyframeStorm`'s denominator and guard (`avg_over_time` over the window): the live active-source measure, about one open group per sending source per handler. Media-handler ruled a separate `mh_media_stream_sources_active` gauge redundant.
- **Type**: Gauge
- **Description**: Publisher group streams being read right now, process-wide. Moved by an RAII guard on every exit (abort and panic included) — a true count, not a last-writer-wins sample.
- **Labels**: `key_custody`
- **Cardinality**: 1
- **Usage**: Live ingress group load. Its per-connection limit is `mh_media_uni_streams_per_connection_limit` — **per connection**, so it is NOT the limit of this process-wide gauge.

### `mh_media_uni_streams_per_connection_limit`
- **Type**: Gauge (config; set once at startup)
- **Description**: The declared QUIC `max_concurrent_uni_streams` (`MH_MAX_CONCURRENT_UNI_STREAMS`), the same field handed to quinn — PER CONNECTION. quinn enforces it; MH has no event to count.
- **Labels**: `key_custody`
- **Cardinality**: 1

### `mh_media_egress_stream_backlog_limit_bytes`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MH_EGRESS_STREAM_BACKLOG_BYTES`, the per-DESTINATION backlog cap the downlinks enforce (shared by an edge's at most two live downlinks). A backlogged chunk is COPIED before it is retained, so the cap measures real memory.
- **Labels**: `key_custody`
- **Cardinality**: 1

### `mh_media_egress_stream_backlog_bytes`
- **Type**: Gauge (tick-sampled every 10 s by the session actor from the per-destination budgets; never per chunk)
- **Description**: Bytes charged right now across EVERY destination's stream backlog, process-wide (story 3 R-21; added at OBS-B as the MH-A2 in-use gap). SET once per 10 s rotation tick by `routing/mod.rs::RoutingTable::publish_pending` (the session actor, the single writer) to the sum of every stream edge's `BacklogBudget::used()` — one Acquire load per destination, so the media path carries NO gauge traffic (a per-chunk process-wide atomic was rejected at OBS-B Gate 3 as cross-core contention on the hot path; media-handler and operations). Present at 0 from boot (resolved in `resolve_media_handles`). **Blind spot**: a destination whose edge has already left the routing snapshot but whose writer is still draining its last bytes is not counted — a short tail, released as the writer finishes or is reset. A scrape-granular capacity reading, never a per-frame size.
- **Pairs with** `mh_media_egress_stream_backlog_limit_bytes`, which is PER DESTINATION: never draw that cap over this process-wide sum. The process-wide bound is `mh_media_egress_stream_backlog_limit_bytes x mh_media_egress_stream_ceiling`, the backlog term R-21's boot check (`config.rs::check_pod_memory`) validates against the pod memory limit. That bound is a CHARGE bound, NOT memory: real allocation adds `BACKLOG_ALLOCATION_FACTOR` on top.
- **Labels**: `key_custody`: `operator`. No kind, no identity.
- **Cardinality**: 1
- **Alert**: none, by decision (`docs/observability/alerts.md` §Deliberate absences (MH)): R-21's startup validation makes backlog OOM structurally impossible, and `MHHighMemory` covers process memory.
- **Recorded in**: `routing/mod.rs::RoutingTable::publish_pending`, called from the `session/mod.rs` rotation tick (handle `MediaMetricHandles::egress_stream_backlog_bytes`, resolved once at setup)
- **Dashboard**: MH Media - Stream-Path Backlog In Use vs Charge Bound

### `mh_media_stream_mid_frame_stall_seconds`
- **Type**: Gauge (config; set once at startup)
- **Description**: `MH_STREAM_MID_FRAME_STALL_MS`, in seconds — the inactivity bound past which a publisher stalled mid-frame is reset downstream.
- **Labels**: `key_custody`
- **Cardinality**: 1

### `mh_media_stream_sources_declared`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): None, and NOT a denominator for `MHVideoKeyframeStorm`: it counts PAUSED, DROP_AT_INGRESS and unwatched sources, which send nothing.
- **Type**: Gauge
- **Description**: `STREAM_PER_GROUP` source streams declared across every installed policy on this handler — recomputed from the installed snapshot at every apply and release, never delta-maintained.
- **Labels**: `key_custody`
- **Cardinality**: 1
- **Usage**: Whether this handler is programmed to carry video at all; read beside `mh_media_group_starts_total{direction="ingress"}`.

### `mh_media_paused_source_frames_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHPausedSourceIngress` (numerator) over `mh_media_frames_forwarded_total{direction="ingress"}`, 1% for 15m.
- **Type**: Counter
- **Description**: Frames attributed to a PAUSED (client-muted) source stream (story 3 R-17; `internal.proto` `SourceDisposition.PAUSED`). An ARRIVAL OVERLAY, not a drop: PAUSED is never dropped at ingress — a resume frame that beats MC's policy update must still reach subscribers — so these frames forward normally.
- **Labels**: `key_custody`: `operator` (single value). No reason, no kind, no identity.
- **Cardinality**: 1
- **Accounting**: incremented at exactly the point `forwarded{direction="ingress"}` is, once per frame, so `paused ⊆ forwarded{ingress}` (a paused frame whose stream feeds no edge counts `forwarded{ingress}`, `no_subscriber` and this). **NOT part of the ingress accounting identity**: never add it to the received total — it would double-count.
- **Usage**: A client sending on a stream MC believes is client-muted. Expected briefly around a mute toggle (in-flight frames, a resume that beats MC's update); SUSTAINED is a client privacy defect (sending while muted) — runbook MH Scenario 23, alert `MHPausedSourceIngress`.
- **Recorded in**: `observability/metrics.rs::MediaMetricHandles::paused_source_frames` (resolved once at setup; incremented in `media/forward.rs` (datagram path) and `media/stream_ingress.rs` (stream path))
- **Dashboard**: MH Media - Paused-Source Arrivals

### On-demand keyframes and recovery (story 3 MH-B)

Keyframes are event-driven (story 3 amendment 4; ADR-0036 §1/§7 amendments of
2026-10-21). MH requests one from a publisher at most once per (source stream,
GoP counter) and NEVER retries; a receiver's `RecoveryRequest` is remapped to
the slot's source and deduped against the SAME per-source record. "Pending" —
an edge waiting for a group start — exists only in the series below; nothing
retries, so a stuck pending edge is a MISSING EVENT (a keyframe or request
someone owed), never a slow retry. All series are pod-level and type-blind: no
kind, slot, sender, stream number, counter value or request timing in any
label, log or span.

### `mh_media_keyframe_requests_sent_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): None (diagnosis input for `MHVideoKeyframeStorm` and `MHVideoEdgeStuckPending`).
- **Type**: Counter
- **Description**: `KeyframeRequest`s actually WRITTEN to a publisher's control stream, after the once-per-(source stream, counter) dedupe and the newest-only queue replacement. A queued request replaced by a newer one, or discarded (group start, edge removal, PAUSED, DROP_AT_INGRESS, unbind), is never counted.
- **Labels**:
  - `trigger`: `initial` — EVERY MH-originated request: an edge waiting for a group start from a source MH has seen, whether a first join, a source switch, a subscriber connecting, recovery after ANY abandonment (MH's backlog reset, a propagated publisher reset, a stall) or the repair of a group MH refused at the stream-open limit. Not "first join only". | `receiver_recovery` — a receiver's `RecoveryRequest`, remapped and forwarded.
  - `key_custody`: `operator`
- **Cardinality**: Low (2)
- **Usage**: Keyframe demand MH places on publishers. Bounded per source stream by groups produced (one request per counter), which the publisher's minimum interval bounds.
- **Recorded in**: `media/keyframe.rs::run_keyframe_writer` (handles resolved once at setup)
- **Dashboard**: MH Media - Keyframe Requests Sent

### `mh_media_keyframe_request_write_failures_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): none of its own; its consequence fires `MHVideoEdgeStuckPending`, whose annotation names this counter as a diagnosis input.
- **Expected-empty**: yes on a healthy fleet
- **Type**: Counter
- **Description**: Keyframe requests NEVER DELIVERED to a publisher: a failed control-stream write, plus every request counted at once after that publisher's control stream failed (the writer stops; nothing queues forever). A failed request is never re-emitted.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: A publisher whose control stream is gone while its media continues — its subscribers' edges wait indefinitely: the publisher self-keys only for its own targets' starts and its own abandonments, never for MH's resets, new subscriber edges or receiver loss (amendment 4), so the consequence surfaces as `MHVideoEdgeStuckPending`. Sustained: a client defect.
- **Recorded in**: `media/keyframe.rs` (writer and `PublisherKeyframes::request`)
- **Dashboard**: MH Media - Keyframe Request Write Failures

### `mh_media_recovery_requests_received_total`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): None, by decision: `duplicate` is the dedupe bound working; `counter_ahead` is diagnostic.
- **Type**: Counter
- **Description**: Post-connect control-stream messages from subscriber connections, one outcome each (a framing break counts once; an end of stream is not a message). Per message MH does a fixed-size parse and one lookup; volume is bounded by QUIC flow control.
- **Labels**:
  - `outcome`: `forwarded` | `duplicate` | `stale` | `counter_ahead` | `source_mismatch` | `unmapped_slot` | `malformed`
  - `key_custody`: `operator`
- **Cardinality**: Low (7)
- **Recorded in**: `media/keyframe.rs::serve_control_message`
- **Dashboard**: MH Media - Recovery Requests by Outcome

| `outcome` | Condition |
|---|---|
| `forwarded` | Counter EQUAL to MH's newest for the slot's source and not yet requested: ACCEPTED for forwarding (one upstream `KeyframeRequest` with MH's own fields handed to the publisher's outbox). Delivery is counted on `mh_media_keyframe_requests_sent_total{trigger="receiver_recovery"}`. A request a newer one replaced in the queue, or one counted on `mh_media_keyframe_request_write_failures_total` because the publisher's control stream had already failed, is still `forwarded` here — so `forwarded` >= `sent{receiver_recovery}`, the gap being replaced plus undeliverable requests. |
| `duplicate` | Equal, but that (source stream, counter) was already requested — by any receiver or by MH itself. Expected when several receivers lose the same group. |
| `stale` | Lower than MH's newest: a newer group is already in flight. |
| `counter_ahead` | Higher than MH's newest, or MH has no counter for the source yet: MH never saw that group. Refused. |
| `source_mismatch` | `sender_id` is not the slot's CURRENT ASSIGNED source (normal briefly around a switch). |
| `unmapped_slot` | Not one of this connection's stream-per-group slots with a FORWARD source (unknown slot, an audio/datagram slot, a paused or muted source). |
| `malformed` | Undecodable, not a `RecoveryRequest` (a second `connect_request` included — it never re-authenticates), oversize, or a length prefix of 0 / above the bound (control reading then stops; the connection is kept). |

### `mh_media_edges_pending`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): None (panel); the stuck-pending signal is `mh_media_edge_pending_oldest_seconds`.
- **Type**: Gauge (tick-sampled)
- **Description**: Stream edges PENDING right now, pod-wide: a stream-per-group edge whose subscriber is connected to this handler, waiting for a group start (Waiting, or a pending switch) from an assigned FORWARD source whose publisher is connected to this handler — seen or not, so a never-sending source counts. Sampled every 10 s by the session actor (the single writer) from per-edge entry stamps; never per frame. Present at 0 from boot. **Blind spot:** an edge whose assigned publisher is NOT connected to this handler (never connected, or never reconnected after leaving) is not pending at all, so "0 pending" does not mean every assigned slot is fed — that case shows on the client's unfulfilled-slot series (R-30: `dt_client_media_slots_unfulfilled` / `dt_client_media_slot_unfulfilled_duration_ms`, slots MC reports live that show neither video nor an avatar).
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Recorded in**: `routing/mod.rs::RoutingTable::publish_pending`, called from the `session/mod.rs` rotation tick (handles resolved once at setup)
- **Dashboard**: MH Media - Pending Edges

### `mh_media_edge_pending_oldest_seconds`
- **Alerts** (story 3 OBS-B; `docs/observability/alerts.md`): `MHVideoEdgeStuckPending`: `max(...) > 10 * max(mc_media_video_keyframe_min_interval_seconds)`, `for: 5m`.
- **Type**: Gauge (tick-sampled)
- **Description**: Age of the OLDEST pending edge on the pod (max), in seconds, on the injected clock; 0 when nothing is pending. Same sampler as `mh_media_edges_pending`. Present at 0 from boot. `MHVideoEdgeStuckPending` reads this; its threshold derives from MC's directed minimum keyframe interval gauge, not from a retry interval (there is none). Same blind spot as `mh_media_edges_pending`: a slot whose publisher is absent from this handler is excluded (see the client's unfulfilled-slot series).
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Recorded in**: `routing/mod.rs::RoutingTable::publish_pending`, called from the `session/mod.rs` rotation tick (handles resolved once at setup)
- **Dashboard**: MH Media - Oldest Pending Edge

### `mh_media_edge_pending_duration_seconds`
- **Type**: Histogram
- **Description**: How long each pending episode lasted, observed once at its exit (same instant and same exit as `mh_media_edge_pending_exits_total`). Observed AT EXIT ONLY: an edge still stuck pending appears here only once it exits — read `mh_media_edge_pending_oldest_seconds` for it.
- **Labels**: `key_custody`: `operator`
- **Recorded in**: `media/edge_runtime.rs::StreamEdge::end_pending`, via `settle` / `release` / reconcile (handles resolved once at setup)
- **Buckets**: 50 ms → 300 s (`[0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60, 120, 300]`), past 10 × the 10 000 ms maximum keyframe interval.
- **Cardinality**: 1 series × bucket count
- **Dashboard**: MH Media - Pending Duration

### `mh_media_edge_pending_exits_total`
- **Type**: Counter
- **Description**: Pending episodes ended, exactly one per exit; `sum` over outcomes equals `mh_media_edge_pending_duration_seconds_count`.
- **Recorded in**: `media/edge_runtime.rs::StreamEdge::end_pending`, via `settle` / `release` / reconcile (handles resolved once at setup)
- **Labels**:
  - `outcome`: `group_start` | `abandoned_source_left` | `superseded` | `paused_forward_nothing` | `edge_removed`
  - `key_custody`: `operator`
- **Cardinality**: Low (5)
- **Dashboard**: MH Media - Pending Exits by Outcome

| `outcome` | Condition |
|---|---|
| `group_start` | The wanted source's group start was forwarded. The healthy exit. |
| `abandoned_source_left` | The wanted source's publisher left this handler (its connection closed), or the source stopped being declared. |
| `superseded` | MC assigned a different source or none (a change of target exits, then re-enters if the new one is wanted). |
| `paused_forward_nothing` | The assigned source became PAUSED (client mute) **or** DROP_AT_INGRESS (server mute): the policy forwards nothing. |
| `edge_removed` | The edge was removed or stopped being a stream edge, its meeting was released (EndMeeting), or its subscriber's connection left this handler. |

### `mh_media_forward_latency_seconds`
- **Type**: Histogram
- **Description**: MH-internal forwarding latency, decomposed. Ingress-from-network to egress-to-network, split into the three stages that have different remedies.
- **Labels**:
  - `phase`: `receive_buffer` | `processing` | `transmit_buffer` | `total`
  - `key_custody`: `operator` (single value)
- **Buckets**: 50 µs → 100 ms (`[0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.010, 0.030, 0.050, 0.100]`)
- **Cardinality**: Low (4 series × bucket count)
- **Usage**: Which stage to pursue. An undifferentiated total does not tell an operator whether the problem is ingest, routing, or a slow subscriber.

| `phase` | Spans | A rise means |
|---|---|---|
| `receive_buffer` | datagram received → popped off the ingress ring | The forward loop is not keeping up with the receive loop. Pairs with `ingress_queue_overflow`. |
| `processing` | Datagram: ingress pop → pushed onto a subscriber's egress ring. Stream: frame HEADER complete → last rewritten header pushed to the downlinks | Routing, the relay rewrite and fan-out. A rise here is MH's own work getting slower — an unusually wide fan-out, or CPU starvation. |
| `transmit_buffer` | Datagram: egress push → the transport send call returned. Stream: rewritten header pushed → its `write_all` returned | A slow subscriber. Pairs with `egress_queue_overflow`. On the stream path it INCLUDES subscriber stream-credit waits, up to the stall or backlog abandon. |
| `total` | Datagram: received → send returned. Stream: header complete → rewritten header written | The headline. Always read with the components. |

**Two populations share these series since story 3 MH-A2.** The stream path
feeds `processing`, `transmit_buffer` and `total` but never `receive_buffer`
(there is no ingress ring on it), observes header frames only (payload chunk
timing is never observed), and its `transmit_buffer` includes stream-credit
waits. **Do not sum the phases, and do not compare stream totals with datagram
totals** — the mix is by sample, not by kind, and MH carries no kind label.

**Sampled, and the sampling is deliberate.** Timestamps are taken on **every**
frame (a monotonic clock read is a ~25 ns vDSO call and the ingress timestamp is
needed for frame age regardless); the histogram observation happens one in N,
where N is published by `mh_media_latency_sample_ratio`. The sampling is
**random per frame, never deterministic per stream** — ADR-0036 §11 bars the
natural modulo implementation because it perfectly reconstructs which frames of
a single stream were observed, which is the voice-activity trace.

**`mh_media_forward_latency_seconds_count` is 1/N of the forwarded counter. Do
not divide the two directly.** They count different populations by
construction, and a ratio of them measures the sample ratio rather than
anything about the media path.

**The objective is provisional.** `MEDIA_FORWARD_OBJECTIVE_SECONDS` = 30 ms is
recorded in code and in `slos.md` as *provisional pending story 8*: ADR-0011's
`< 30 ms` figure is not ratified against this measurement point, which is
MH-internal rather than end-to-end. **No burn-rate alert may rest on it until it
is ratified.** A unit test pins the objective to an exact bucket edge, because a
quantile read at a non-edge value is interpolated and an off-edge objective
would silently become an estimate of an estimate.

### `mh_media_latency_sample_ratio`
- **Type**: Gauge (config; set once at startup)
- **Description**: The fraction of forwarded frames whose latency is observed.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Interpretation input for the histogram above. Read it before reading a rate off `_count`.

Published from **the same configuration field the sampler draws against**
(`MH_MEDIA_LATENCY_SAMPLE_RATIO`, REQUIRED since 2026-11-15; its value lives in
`infra/services/mh-service/config.env` and is deliberately not restated here,
because a number written into a document is a second encoding of a config
value). A ratio computed
separately from the one in force is a gauge that lies exactly when someone is
using it to interpret a histogram. Not to be confused with `OTEL_SAMPLE_RATE`,
which is trace head-sampling with a different owner and a different consumer.

### `mh_media_egress_queue_depth`
- **Type**: Gauge
- **Description**: Occupancy of **one** subscriber's egress queue, in frames — a single process-wide gauge, last-writer-wins across queues. See below.
- **Labels**: `key_custody`: `operator`
- **Cardinality**: 1
- **Usage**: Trend only. Pairs with `egress_queue_overflow` and the `transmit_buffer` phase.

**This is MH's application queue, NOT quinn's send buffer.** `wtransport`
exposes no send-buffer accessor on its `Connection` (its surface is
`send_datagram`, `close`, `session_id`, `remote_address`, `stable_id`,
`max_datagram_size`, `rtt`, `export_keying_material`, `peer_identity`,
`handshake_data`); quinn's own `datagram_send_buffer_space` **does** exist and
is reachable through the raw-QUIC escape hatch, which MH deliberately does not
take — and it reports remaining space in a **connection-wide** buffer, a
different quantity from the per-subscriber media queue this gauge reports, so
taking the hatch would not produce this number anyway.

**It is ONE process-wide gauge fed by N per-subscriber queues, and the value is
last-writer-wins.** MH runs one egress queue per subscriber connection, and
every push and every drain on every connection writes this single series. **A
saturated queue on one subscriber is therefore invisible if an idle subscriber
was written a microsecond later.** The `max(...)` in the dashboard expressions
maxes across Prometheus *instances*, not across queues — a reader who sees `max`
and a title of "Egress Queue Depth" will otherwise conclude it is the deepest
queue on the handler, and it is not. A true cross-connection maximum needs
shared state and is deliberately not built here. This is the second and stronger
reason the gauge is trend-only.

> **NO ALERT MAY REST ON THIS GAUGE ALONE.** The scrape interval is orders of
> magnitude longer than this queue's fill-and-drain time, so an instantaneous
> gauge can read healthy across an entire incident. It is a trend input. The
> countable signal is `mh_media_frames_dropped_total{reason="egress_queue_overflow"}`,
> which is a counter and cannot be missed between scrapes.

**PromQL examples**:
```promql
# Where is the time going? All four phases, p95.
histogram_quantile(0.95, sum by(le, phase) (rate(mh_media_forward_latency_seconds_bucket[$__rate_interval])))

# Drops by reason — read WITH the forwarded counter, never alone.
sum by(reason) (rate(mh_media_frames_dropped_total[$__rate_interval]))
```

No alert rule ships with these metrics. Media alerting — including the drop-rate
rule and its fire/apply table — is story task 21's scope, and `slos.md` forbids
a latency burn-rate alert until the objective is ratified.

---

## Internal TLS Metrics (ADR-0041 §7)

Recorded by `observability::metrics::record_tls_event` from the events of the shared TLS
stack (`common::tls`). Every label value is a variant of a closed enum there.

### `mh_tls_handshake_failures_total`
- **Type**: Counter
- **Description**: TLS handshakes on an internal link that failed
- **Labels**:
  - `side`: which end MH was (`server` = an inbound connection to MH's listeners, `client` = MH dialling an internal server)
  - `reason`: `unknown_ca`, `wrong_name`, `expired`, `bad_certificate`, `not_tls`, `peer_alert`, `no_common_parameters`, `timeout`, `io`, `other`
- **Cardinality**: Low (2 sides × 10 reasons = 20 series)
- **Usage**: `side="server", reason="not_tls"` is a plaintext client of MH (a caller or probe not yet on TLS); `reason="peer_alert"` on the server side is a caller refusing MH's certificate (wrong CA bundle or expected name). Alert: `MHTlsHandshakeFailures`
- **Call Sites**: `common::tls::TlsListener` (server side); `common::tls::TrustBundle` verifier and gRPC connector (client side)

### `mh_tls_reloads_total`
- **Type**: Counter
- **Description**: Loads of TLS material from its mounted files: once at startup and once per change
- **Labels**:
  - `material`: `certificate` (MH's server certificate and key), `ca_bundle`
  - `outcome`: `success`, `error` (the changed files could not be loaded; the previous material stays in use)
- **Cardinality**: Low (2 × 2 = 4 series)
- **Usage**: `outcome="error"` means a renewed certificate is not being served. Alert: `MHTlsReloadFailures`
- **Call Sites**: `common::tls::ServerIdentity`, `common::tls::TrustBundle`

### `mh_tls_certificate_not_after_seconds`
- **Type**: Gauge
- **Description**: Expiry of the server certificate this process has loaded, in seconds since the Unix epoch
- **Labels**: None
- **Usage**: `mh_tls_certificate_not_after_seconds - time()` is the time left. cert-manager renews 30 days before expiry, so less than 14 days left means renewal or reload is broken. Alert: `MHTlsCertificateExpiringSoon`
- **Call Sites**: `common::tls::ServerIdentity` (startup and each reload)

---

## Error Metrics

### `mh_errors_total`
- **Expected-empty**: yes — every series is an error, so a healthy handler reads zero
- **Zero-init**: exempt — operation is a free-form call-site string and status_code is a raw HTTP u16, an unbounded runtime-discovered domain
- **Type**: Counter
- **Description**: Total errors by operation and type
- **Labels**:
  - `operation`: Code path (`registration`, `heartbeat`, `grpc_service`)
  - `error_type`: Error variant, bounded by the `MhError` variants — `grpc`, `not_registered`, `config`, `internal`, `token_acquisition`, `token_acquisition_timeout`, `jwt_validation`, `webtransport`, `meeting_not_registered`, `mc_endpoint_invalid`, `outbound_auth_unavailable`. The SSoT is `MhError::error_type_label` (a wildcard-free match, so a new variant forces a new label); `metrics.rs`'s `test_cardinality_bounds` derives the set from the enum rather than a hand-list.
  - `status_code`: gRPC-compatible status code
- **Cardinality**: Low — bounded by the `error_type` set above × the finite `operation` code paths.
- **Usage**: Global error tracking, alerting on error spikes

**PromQL example** - total error rate:
```promql
rate(mh_errors_total[5m])
```
