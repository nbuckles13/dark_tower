//! Loki `query_range` — THE env-test Loki client (hoisted on its second
//! consumer: `tests/30_observability.rs`, `tests/47_mc_join_window.rs`), and
//! THE meeting-scoped log evidence built on it ([`MeetingScope`], hoisted from
//! `tests/47_mc_join_window.rs` when `fixtures/meeting_end.rs` became its
//! second consumer), with its handler-scoped twin ([`HandlerScope`]: lines
//! keyed by ONE media handler's `handler_id`). One home for every MC/GC/MH
//! log line an env-test matches ([`LogLine`] consts below, each citing its
//! emitter and pinned to it — message, target and the fields a test reads —
//! by a hermetic test, [`EMITTERS`]).
//!
//! # Absence ("none", "exactly one")
//!
//! Loki ingestion lags, so "no such line" is only evidence once a LATER line
//! has arrived. Every absence read in an env-test is therefore made after a
//! positive control: a line the same scenario awaited that was written after
//! the last moment the absent line could have been. The strongest control is
//! a later line from the SAME pod (promtail ships one pod's file in order).
//! Where the absent line could come from ANY replica (GC), the control is a
//! later line from EVERY serving replica:
//! [`crate::fixtures::gc_fleet::GcLogControl`] has each GC pod write one
//! ([`GC_UNKNOWN_GRPC_PATH`], carrying the caller's marker) and awaits each in
//! that pod's stream.
//!
//! Every failure is an `Err`, never an empty result: a transport error, a
//! non-2xx (status and a truncated body), an unparseable body, or a 200 whose
//! shape lacks `data.result`. An empty `Vec` therefore means exactly "Loki
//! answered and no line matched" — so a caller polling for a line can never
//! report a query or infrastructure failure as "line never seen".

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::cluster::ClusterConnection;

/// One matched log entry: its Loki timestamp (ns since the epoch) and the raw
/// line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LokiEntry {
    pub ts_ns: u128,
    pub line: String,
}

/// Why a Loki query did not produce an answer. Its `Display` is the evidence
/// a failing test prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LokiError {
    /// The request never got a response.
    Transport(String),
    /// Loki answered non-2xx (e.g. a LogQL 400).
    Status { status: u16, body: String },
    /// A 2xx whose body is not JSON.
    Unparseable(String),
    /// A 2xx JSON body without the `status: success` / `data.result` shape.
    UnexpectedShape(String),
}

impl std::fmt::Display for LokiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport error: {e}"),
            Self::Status { status, body } => write!(f, "status {status}, body {body}"),
            Self::Unparseable(e) => write!(f, "unparseable body: {e}"),
            Self::UnexpectedShape(b) => write!(f, "unexpected response shape: {b}"),
        }
    }
}

/// At most this much of a body goes into an error.
const BODY_EXCERPT: usize = 300;

fn excerpt(body: &str) -> String {
    body.chars().take(BODY_EXCERPT).collect()
}

/// PURE: classify one `query_range` response. Separated from the HTTP call so
/// the error paths are unit-tested hermetically.
///
/// # Errors
/// See [`LokiError`].
pub fn classify_query_range(status: u16, body: &str) -> Result<Vec<LokiEntry>, LokiError> {
    if !(200..300).contains(&status) {
        return Err(LokiError::Status {
            status,
            body: excerpt(body),
        });
    }
    let json: serde_json::Value =
        serde_json::from_str(body).map_err(|e| LokiError::Unparseable(e.to_string()))?;
    if json.get("status").and_then(serde_json::Value::as_str) != Some("success") {
        return Err(LokiError::UnexpectedShape(excerpt(body)));
    }
    let streams = json
        .get("data")
        .and_then(|d| d.get("result"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| LokiError::UnexpectedShape(excerpt(body)))?;
    let mut out = Vec::new();
    for stream in streams {
        let values = stream
            .get("values")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| LokiError::UnexpectedShape(excerpt(body)))?;
        for v in values {
            let ts_ns = v
                .get(0)
                .and_then(serde_json::Value::as_str)
                .and_then(|t| t.parse::<u128>().ok())
                .ok_or_else(|| LokiError::UnexpectedShape(excerpt(body)))?;
            let line = v
                .get(1)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| LokiError::UnexpectedShape(excerpt(body)))?
                .to_string();
            out.push(LokiEntry { ts_ns, line });
        }
    }
    out.sort_by_key(|e| e.ts_ns);
    Ok(out)
}

/// `GET {loki}/loki/api/v1/query_range` for `logql` over `[start_ns, end_ns]`,
/// oldest first.
///
/// # Errors
/// See [`LokiError`]; never an empty `Ok` for a failure.
pub async fn query_range(
    cluster: &ClusterConnection,
    loki_base_url: &str,
    logql: &str,
    start_ns: u128,
    end_ns: u128,
    limit: u32,
) -> Result<Vec<LokiEntry>, LokiError> {
    let response = cluster
        .http_client()
        .get(format!("{loki_base_url}/loki/api/v1/query_range"))
        .query(&[
            ("query", logql),
            ("start", &start_ns.to_string()),
            ("end", &end_ns.to_string()),
            ("limit", &limit.to_string()),
            ("direction", "forward"),
        ])
        .send()
        .await
        .map_err(|e| LokiError::Transport(e.to_string()))?;
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|e| LokiError::Transport(e.to_string()))?;
    classify_query_range(status, &body)
}

// ---------------------------------------------------------------------------
// Meeting-scoped log evidence (hoisted from tests/47_mc_join_window.rs).
// ---------------------------------------------------------------------------

/// One log line an env-test matches: Loki `app` label, JSON `target`, and the
/// exact `fields.message`. A reworded or retargeted line fails the matching
/// test with the caller's token and a pointer to these consts, never as a
/// vacuous pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogLine {
    pub app: &'static str,
    pub target: &'static str,
    pub message: &'static str,
}

/// `crates/mc-service/src/actors/controller.rs` (`create_meeting`): one per
/// meeting-actor incarnation.
pub const MC_CREATED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.controller",
    message: "Meeting actor created",
};

/// `crates/mc-service/src/actors/controller.rs` (`reap_ended`): one per
/// meeting end, carrying `cause`, `reason` and `age_ms`. Logged at the REAP;
/// the MH releases are still in flight ([`MC_MEETING_RELEASED`] is their end).
pub const MC_MEETING_ENDED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.controller",
    message: "Meeting ended; releasing it on its media handlers",
};

/// `crates/mc-service/src/media_routing/teardown.rs` (`run`): the meeting's
/// MH-side teardown completed, carrying `handlers`, `released`, `failed` and
/// `quiesce_timed_out`. Emitted only after the meeting's outstanding
/// handler-removal releases finished too.
pub const MC_MEETING_RELEASED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.teardown",
    message: "Meeting released on its media handlers",
};

/// `crates/mc-service/src/actors/meeting.rs` (the `ClientClosed` disconnect
/// arm): a clean transport close removed `participant_id` at once (no grace).
pub const MC_CLEAN_CLOSE: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Clean transport close — removing participant immediately (grace skipped)",
};

/// `crates/mc-service/src/actors/meeting.rs` (`handle_leave`): the
/// participant's deliberate `LeaveRequest` removed `participant_id` at once
/// (no grace). THE departure line for a browser `disconnect()`; the browser
/// end proof (`packages/web-app/e2e/mcLoki.ts`) twins it.
pub const MC_LEAVE_REQUEST: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Participant left (LeaveRequest) — removing immediately",
};

/// `crates/mc-service/src/actors/meeting.rs` (`check_disconnect_timeouts`):
/// `participant_id` was removed only when its disconnect grace expired.
pub const MC_GRACE_EXPIRED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Disconnect grace period expired, removing participant",
};

/// `crates/mc-service/src/actors/meeting.rs` (`on_join_window_deadline`): the
/// actor's own join-window end, carrying `window_seconds`, `age_ms` and
/// `lifetime_tick_ms`.
pub const MC_WINDOW_FIRED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "No participant joined within the join window; ending the meeting",
};

/// `crates/gc-service/src/services/mc_assignment.rs` (`end_assignment`):
/// emitted only when GC actually ended a live assignment row for the meeting.
pub const GC_ENDED: LogLine = LogLine {
    app: "gc-service",
    target: "gc.service.assignment",
    message: "Ended meeting assignment(s)",
};

/// `crates/mc-service/src/actors/meeting/health.rs` (`remove_handler_for`,
/// THE removal transaction): MC removed `handler_id` from the meeting's set,
/// with the declaration's `trigger` (`heartbeat_timeout` | `apply_lag` |
/// `planned_transfer`). One per removal, per meeting.
pub const MC_HANDLER_REMOVED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Media handler removed from the meeting",
};

/// `crates/mc-service/src/actors/meeting/replacement.rs` (`end_attempt`): one
/// acquisition ATTEMPT for the meeting ended, with `old_handler_id` (the
/// replaced handler), `new_handler_id` (the grant, or empty), `trigger` and
/// `outcome` (`completed` = the grant's first RegisterMeeting was acked;
/// `no_capacity` = GC answered RESOURCE_EXHAUSTED; ...). A PLANNED grant going
/// Active logs nothing here: its terminal is [`MC_PLANNED_TRANSFER_ENDED`].
pub const MC_REPLACEMENT_ATTEMPT_ENDED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Media handler replacement attempt ended",
};

/// `crates/mc-service/src/actors/meeting/replacement.rs`
/// (`handle_acquire_result`): GC GRANTED the meeting `new_handler_id` in place
/// of `old_handler_id` and MC added it to the set (Registering), with
/// `trigger`. Every grant MC receives logs this line or — when MC discards
/// the grant (superseded, excluded, add refused) — a
/// [`MC_REPLACEMENT_ATTEMPT_ENDED`] naming it as `new_handler_id`.
pub const MC_REPLACEMENT_GRANTED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Media handler replacement granted; registering it",
};

/// `crates/mc-service/src/actors/meeting_media.rs` (the registration report's
/// `mark_active` arm): `handler_id` went Active in the meeting's set under
/// `handler_ref` — the ref the meeting's participants see for it in every
/// `MediaHandlerSet`. One per member incarnation, per meeting: THE
/// per-meeting source of a set member's handler id.
pub const MC_HANDLER_REGISTERED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Media handler registered; handler set membership changed",
};

/// `crates/mc-service/src/actors/meeting/planned_transfer.rs`
/// (`end_transfer`): THE terminal of one planned transfer of `old_handler_id`,
/// exactly one per transfer, with `outcome` (`completed` | `timed_out` |
/// `abandoned`) and, on a removal, `target` (`grant` | `survivor` | `none`)
/// and `cutover`; `new_handler_id` only when the target was the grant.
pub const MC_PLANNED_TRANSFER_ENDED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Planned handler transfer ended",
};

/// `crates/mc-service/src/grpc/media_coordination.rs`
/// (`notify_participant_disconnected`): MC received MH's Disconnected
/// notification for `participant_id` of the meeting, from `handler_id`. That
/// `participant_id` is the verified token's `sub` — the USER id — as MH read
/// it (`crates/mh-service/src/webtransport/connection.rs`), not the per-join
/// participant id of MC's `JoinResponse` that MC's actor lines carry.
pub const MC_MH_DISCONNECTED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.grpc.media_coordination",
    message: "Participant disconnected from MH",
};

/// `crates/mc-service/src/actors/meeting_media.rs` (`sync_routing`): the
/// connectivity MC has OBSERVED for `participant_id` (the per-join id of MC's
/// `JoinResponse`) changed; `connected_mh_ids` is the comma-joined set of
/// handler ids it is now connected to. Server-observed (MH's notifications),
/// never the client's `MediaConnectionUpdate`. Read by the browser suite
/// (`packages/web-app/e2e/mcLoki.ts`, pinned to this const by name).
pub const MC_CONNECTIVITY_CHANGED: LogLine = LogLine {
    app: "mc-service",
    target: "mc.actor.meeting",
    message: "Participant media connectivity changed",
};

/// `crates/gc-service/src/services/mh_replacement.rs` (`emit_report`): GC
/// answered one AcquireMediaHandler naming `handler_id` as the REPLACED
/// handler, with `trigger` and `outcome` (`granted` | `no_capacity` | ...).
/// Keyed by the replaced handler, never by a meeting.
pub const GC_MH_REPLACEMENT_REQUESTED: LogLine = LogLine {
    app: "gc-service",
    target: "gc.mh.replacement_report",
    message: "MH replacement requested",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`register_mh`): GC accepted
/// `handler_id`'s registration into a free row.
pub const GC_MH_REGISTERED: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registered successfully",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`register_mh`): GC accepted
/// `handler_id`'s registration and evicted the row(s) of
/// `superseded_handler_ids` (the Debug form of a string list), with `match`
/// (`both` endpoints equal — an in-place restart — or `one_sided`).
pub const GC_MH_SUPERSEDED: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registered, superseding prior registry row(s)",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`check_endpoints`): refused,
/// an endpoint failed the shape bounds (`invalid_endpoint`).
pub const GC_MH_REJECTED_SYNTAX: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registration rejected: invalid endpoint",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`check_endpoints`): refused,
/// an endpoint is outside its zone allowlist (`invalid_endpoint`).
pub const GC_MH_REJECTED_ALLOWLIST: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registration rejected: endpoint outside its zone allowlist",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`register_mh`): refused, a
/// fresh serving row holds one of the endpoints (`address_conflict`).
pub const GC_MH_REJECTED_CONFLICT: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registration rejected: an endpoint is held by a fresh serving MH",
};

/// `crates/gc-service/src/grpc/mh_service.rs` (`register_mh`): refused, the
/// handler re-registered with different endpoints (`endpoint_changed`).
pub const GC_MH_REJECTED_ENDPOINT_CHANGED: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "MH registration rejected: endpoints are fixed for an incarnation's life",
};

/// Every line GC logs when it REFUSES a RegisterMH, each carrying the
/// refused `handler_id`.
pub const GC_MH_REJECTIONS: [LogLine; 4] = [
    GC_MH_REJECTED_SYNTAX,
    GC_MH_REJECTED_ALLOWLIST,
    GC_MH_REJECTED_CONFLICT,
    GC_MH_REJECTED_ENDPOINT_CHANGED,
];

/// `crates/gc-service/src/grpc/mh_service.rs` (`send_load_report`): a load
/// report from `handler_id`, which GC holds no row for (answered NOT_FOUND).
pub const GC_UNKNOWN_HANDLER_REPORT: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.mh_service",
    message: "Load report for unknown handler",
};

/// `crates/gc-service/src/grpc/auth_layer.rs` (the service_type routing
/// step): THIS GC pod refused an authenticated gRPC call whose `path` names
/// no service it serves (PERMISSION_DENIED; nothing is read or written, no
/// counter is touched). The per-pod log control
/// ([`crate::fixtures::gc_fleet::GcLogControl`]) sends each GC pod one such
/// call on a path carrying a fresh marker, so the line is that pod's own
/// "written after this moment" line. Keyed by [`ScopeKey::grpc_path`].
pub const GC_UNKNOWN_GRPC_PATH: LogLine = LogLine {
    app: "gc-service",
    target: "gc.grpc.auth",
    message: "Unknown gRPC service path, rejecting",
};

/// `crates/mh-service/src/session/mod.rs` (`handle_end_meeting`): this MH
/// released the meeting it held for `mc_id`, with `release_kind` (the Debug
/// form of `ReleaseKind`: [`MH_RELEASE_KIND_HEARTBEAT_TIMEOUT`], ...). No
/// handler id: pin the read to the pod ([`MeetingScope::on_pod`]).
pub const MH_MEETING_RELEASED: LogLine = LogLine {
    app: "mh-service",
    target: "mh.session",
    message: "Meeting released",
};

/// `crates/mh-service/src/session/mod.rs` (`handle_end_meeting`): an
/// EndMeeting from `caller_mc_id` for a meeting this MH does NOT hold,
/// acknowledged as a no-op. Same pod, level and target as
/// [`MH_MEETING_RELEASED`], so a probe's line is that line's later control.
pub const MH_END_MEETING_NOT_HELD: LogLine = LogLine {
    app: "mh-service",
    target: "mh.session",
    message: "EndMeeting for a meeting this handler does not hold; acknowledged as a no-op",
};

/// `crates/mh-service/src/main.rs` (`main`): THE MH startup line, one per
/// PROCESS incarnation, carrying the process's own `handler_id` and the
/// `webtransport_advertise_address` it registers with GC (among every other
/// effective config value). It has no explicit `target:`, so its target is
/// the binary's module path (`mh_service`; the pin derives that from the
/// emitter's path). It names no meeting and — for a reader that does not yet
/// know the id — no key: read it from ONE pod's stream ([`ScopeKey::pod`]),
/// from the current container's start
/// ([`crate::fixtures::mh_address::startup_lines`], its one reader).
pub const MH_STARTED: LogLine = LogLine {
    app: "mh-service",
    target: "mh_service",
    message: "Configuration loaded successfully",
};

/// `release_kind` of [`MH_MEETING_RELEASED`] when MC removed the handler as
/// Dead: `ReleaseKind::Removal(RemovalTrigger::HeartbeatTimeout)`, as `{:?}`
/// prints it (`crates/mh-service/src/session/release.rs`,
/// `crates/common/src/observability/labels.rs`; pinned by a hermetic test).
pub const MH_RELEASE_KIND_HEARTBEAT_TIMEOUT: &str = "Removal(HeartbeatTimeout)";

/// One field VALUE a test compares against, with the source arm that renders
/// it (`<variant> => "<value>"` in `file`), for the hermetic pin test: a
/// renamed label token fails Layer 4, never a Layer-7 "line never seen".
#[derive(Debug, Clone, Copy)]
pub struct Token {
    pub value: &'static str,
    pub variant: &'static str,
    pub file: &'static str,
}

const LABELS_SRC: &str = "crates/common/src/observability/labels.rs";
const MC_OUTCOME_SRC: &str = "crates/mc-service/src/media_routing/replacement.rs";
const MC_PLANNED_SRC: &str = "crates/mc-service/src/actors/meeting/planned_transfer.rs";
const GC_METRICS_SRC: &str = "crates/gc-service/src/observability/metrics.rs";

/// `trigger` (MC and GC lines): the handler was declared Dead.
pub const TRIGGER_HEARTBEAT_TIMEOUT: Token = Token {
    value: "heartbeat_timeout",
    variant: "Self::HeartbeatTimeout",
    file: LABELS_SRC,
};
/// `trigger` (MC and GC lines): a deliberate move off a draining handler.
pub const TRIGGER_PLANNED_TRANSFER: Token = Token {
    value: "planned_transfer",
    variant: "Self::PlannedTransfer",
    file: LABELS_SRC,
};
/// `outcome` of [`MC_REPLACEMENT_ATTEMPT_ENDED`] / [`MC_PLANNED_TRANSFER_ENDED`].
pub const MC_OUTCOME_COMPLETED: Token = Token {
    value: "completed",
    variant: "Self::Completed",
    file: MC_OUTCOME_SRC,
};
/// `outcome` of [`MC_REPLACEMENT_ATTEMPT_ENDED`]: GC answered RESOURCE_EXHAUSTED.
pub const MC_OUTCOME_NO_CAPACITY: Token = Token {
    value: "no_capacity",
    variant: "Self::NoCapacity",
    file: MC_OUTCOME_SRC,
};
/// `target` of [`MC_PLANNED_TRANSFER_ENDED`]: the cutover landed on the grant.
pub const MC_TARGET_GRANT: Token = Token {
    value: "grant",
    variant: "Self::Grant",
    file: MC_PLANNED_SRC,
};
/// `target` of [`MC_PLANNED_TRANSFER_ENDED`]: the cutover landed on survivors.
pub const MC_TARGET_SURVIVOR: Token = Token {
    value: "survivor",
    variant: "Self::Survivor",
    file: MC_PLANNED_SRC,
};
/// `outcome` of [`GC_MH_REPLACEMENT_REQUESTED`]: GC granted a handler.
pub const GC_OUTCOME_GRANTED: Token = Token {
    value: "granted",
    variant: "ReplacementOutcome::Granted",
    file: GC_METRICS_SRC,
};
/// `outcome` of [`GC_MH_REPLACEMENT_REQUESTED`]: no eligible handler.
pub const GC_OUTCOME_NO_CAPACITY: Token = Token {
    value: "no_capacity",
    variant: "ReplacementOutcome::NoCapacity",
    file: GC_METRICS_SRC,
};
/// `match` of [`GC_MH_SUPERSEDED`]: both endpoints equal the evicted row's.
pub const GC_MATCH_BOTH: Token = Token {
    value: "both",
    variant: "MhSupersedeMatch::Both",
    file: GC_METRICS_SRC,
};

/// Every [`Token`] above, for the hermetic pin test.
pub const TOKENS: &[Token] = &[
    TRIGGER_HEARTBEAT_TIMEOUT,
    TRIGGER_PLANNED_TRANSFER,
    MC_OUTCOME_COMPLETED,
    MC_OUTCOME_NO_CAPACITY,
    MC_TARGET_GRANT,
    MC_TARGET_SURVIVOR,
    GC_OUTCOME_GRANTED,
    GC_OUTCOME_NO_CAPACITY,
    GC_MATCH_BOTH,
];

/// One [`LogLine`] with its emitter file (repo-relative) and the fields a
/// test reads from it, for the hermetic pin test.
#[derive(Debug, Clone, Copy)]
pub struct Emitter {
    pub line: LogLine,
    pub file: &'static str,
    /// Field names EVERY emission of the line in `file` must carry.
    pub fields: &'static [&'static str],
    /// Per-arm pins, for fields only SOME emissions carry: each group must be
    /// carried, together, by at least one emission of the line.
    pub some: &'static [&'static [&'static str]],
    /// The emitting macro names NO `target:`: the line's target is the
    /// module path of `file`, which the pin derives (a crate root only) and
    /// holds `line.target` to.
    pub implicit_target: bool,
}

const fn emitter(line: LogLine, file: &'static str, fields: &'static [&'static str]) -> Emitter {
    Emitter {
        line,
        file,
        fields,
        some: &[],
        implicit_target: false,
    }
}

const MC_CONTROLLER_SRC: &str = "crates/mc-service/src/actors/controller.rs";
const MC_MEETING_SRC: &str = "crates/mc-service/src/actors/meeting.rs";
const GC_MH_SERVICE_SRC: &str = "crates/gc-service/src/grpc/mh_service.rs";
const MH_SESSION_SRC: &str = "crates/mh-service/src/session/mod.rs";
const MC_REPLACEMENT_SRC: &str = "crates/mc-service/src/actors/meeting/replacement.rs";

/// Every [`LogLine`] above with its emitter, for the hermetic pin test: a
/// reword, a retarget or a dropped field at the emitter fails Layer 4, not
/// only Layer 7 (and never silently, for an absence check).
pub const EMITTERS: &[Emitter] = &[
    emitter(MC_CREATED, MC_CONTROLLER_SRC, &["meeting_id"]),
    emitter(
        MC_MEETING_ENDED,
        MC_CONTROLLER_SRC,
        &["meeting_id", "cause", "reason"],
    ),
    emitter(
        MC_MEETING_RELEASED,
        "crates/mc-service/src/media_routing/teardown.rs",
        &[
            "meeting_id",
            "handlers",
            "released",
            "failed",
            "quiesce_timed_out",
        ],
    ),
    emitter(
        MC_CLEAN_CLOSE,
        MC_MEETING_SRC,
        &["meeting_id", "participant_id"],
    ),
    emitter(
        MC_LEAVE_REQUEST,
        MC_MEETING_SRC,
        &["meeting_id", "participant_id"],
    ),
    emitter(
        MC_GRACE_EXPIRED,
        MC_MEETING_SRC,
        &["meeting_id", "participant_id"],
    ),
    emitter(
        MC_WINDOW_FIRED,
        MC_MEETING_SRC,
        &["meeting_id", "window_seconds", "age_ms", "lifetime_tick_ms"],
    ),
    emitter(
        GC_ENDED,
        "crates/gc-service/src/services/mc_assignment.rs",
        &["meeting_id"],
    ),
    emitter(
        MC_HANDLER_REMOVED,
        "crates/mc-service/src/actors/meeting/health.rs",
        &["meeting_id", "handler_id", "trigger"],
    ),
    emitter(
        MC_REPLACEMENT_ATTEMPT_ENDED,
        MC_REPLACEMENT_SRC,
        &[
            "meeting_id",
            "old_handler_id",
            "new_handler_id",
            "trigger",
            "outcome",
        ],
    ),
    emitter(
        MC_REPLACEMENT_GRANTED,
        MC_REPLACEMENT_SRC,
        &["meeting_id", "old_handler_id", "new_handler_id", "trigger"],
    ),
    emitter(
        MC_HANDLER_REGISTERED,
        "crates/mc-service/src/actors/meeting_media.rs",
        &["meeting_id", "handler_id", "handler_ref"],
    ),
    // `end_transfer` has three arms: abandoned (no target), removed onto the
    // grant (`target` AND `new_handler_id`), removed otherwise (`target`).
    Emitter {
        line: MC_PLANNED_TRANSFER_ENDED,
        file: MC_PLANNED_SRC,
        fields: &["meeting_id", "old_handler_id", "trigger", "outcome"],
        some: &[&["target"], &["target", "new_handler_id"]],
        implicit_target: false,
    },
    emitter(
        MC_CONNECTIVITY_CHANGED,
        "crates/mc-service/src/actors/meeting_media.rs",
        &["meeting_id", "participant_id", "connected_mh_ids"],
    ),
    emitter(
        MC_MH_DISCONNECTED,
        "crates/mc-service/src/grpc/media_coordination.rs",
        &["meeting_id", "participant_id", "handler_id"],
    ),
    emitter(
        GC_MH_REPLACEMENT_REQUESTED,
        "crates/gc-service/src/services/mh_replacement.rs",
        &["handler_id", "trigger", "outcome"],
    ),
    emitter(GC_MH_REGISTERED, GC_MH_SERVICE_SRC, &["handler_id"]),
    emitter(
        GC_MH_SUPERSEDED,
        GC_MH_SERVICE_SRC,
        &["handler_id", "superseded_handler_ids", "match"],
    ),
    emitter(GC_MH_REJECTED_SYNTAX, GC_MH_SERVICE_SRC, &["handler_id"]),
    emitter(GC_MH_REJECTED_ALLOWLIST, GC_MH_SERVICE_SRC, &["handler_id"]),
    emitter(GC_MH_REJECTED_CONFLICT, GC_MH_SERVICE_SRC, &["handler_id"]),
    emitter(
        GC_MH_REJECTED_ENDPOINT_CHANGED,
        GC_MH_SERVICE_SRC,
        &["handler_id"],
    ),
    emitter(
        GC_UNKNOWN_HANDLER_REPORT,
        GC_MH_SERVICE_SRC,
        &["handler_id"],
    ),
    emitter(
        GC_UNKNOWN_GRPC_PATH,
        "crates/gc-service/src/grpc/auth_layer.rs",
        &["path"],
    ),
    emitter(
        MH_MEETING_RELEASED,
        MH_SESSION_SRC,
        &["meeting_id", "mc_id", "release_kind"],
    ),
    emitter(
        MH_END_MEETING_NOT_HELD,
        MH_SESSION_SRC,
        &["meeting_id", "caller_mc_id"],
    ),
    Emitter {
        line: MH_STARTED,
        file: "crates/mh-service/src/main.rs",
        fields: &[
            crate::fixtures::mh_address::HANDLER_ID_FIELD,
            crate::fixtures::mh_address::LOG_FIELD,
        ],
        some: &[],
        implicit_target: true,
    },
];

/// Backward slack on a scope's start: host and MC-pod clocks can disagree by
/// seconds (WSL2). It only WIDENS the scanned range; ordering is always
/// decided on MC's own Loki timestamps, never on the host clock.
pub const SCOPE_SKEW_SLACK: Duration = Duration::from_secs(5);

/// The host wall clock as Loki nanoseconds (scope bounds only).
#[must_use]
pub fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos()
}

/// `now_ns() - SCOPE_SKEW_SLACK`: a scope start taken "now".
#[must_use]
pub fn since_now_ns() -> u128 {
    now_ns().saturating_sub(SCOPE_SKEW_SLACK.as_nanos())
}

/// One matched entry: its Loki timestamp (ns) and the parsed JSON line.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub ts_ns: u128,
    pub json: serde_json::Value,
}

impl Entry {
    fn fields(&self) -> Option<&serde_json::Value> {
        self.json.get("fields")
    }

    /// A string field (`fields.<name>`).
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields()
            .and_then(|f| f.get(name))
            .and_then(serde_json::Value::as_str)
    }

    /// Whether the string field `name` is exactly `token`'s value.
    #[must_use]
    pub fn is(&self, name: &str, token: Token) -> bool {
        self.field(name) == Some(token.value)
    }

    /// An unsigned integer field.
    #[must_use]
    pub fn field_u64(&self, name: &str) -> Option<u64> {
        self.fields()
            .and_then(|f| f.get(name))
            .and_then(serde_json::Value::as_u64)
    }

    /// A boolean field.
    #[must_use]
    pub fn field_bool(&self, name: &str) -> Option<bool> {
        self.fields()
            .and_then(|f| f.get(name))
            .and_then(serde_json::Value::as_bool)
    }
}

/// PURE: the longest prefix of `message` that is plain printable ASCII and
/// free of LogQL string metacharacters, trimmed — the LogQL line filter. It
/// only NARROWS the scan; [`matching_entries`] matches the full message
/// structurally, so a non-ASCII character (e.g. an em dash, however the log
/// encoder escapes it) can never make the filter miss the line.
#[must_use]
pub fn logql_filter(message: &str) -> &str {
    let end = message
        .char_indices()
        .find(|(_, c)| !c.is_ascii() || c.is_ascii_control() || *c == '"' || *c == '\\')
        .map_or(message.len(), |(i, _)| i);
    message[..end].trim_end()
}

/// PURE: the gRPC path a log-control probe calls for `marker`: a service no
/// Dark Tower process serves, with the marker as its method.
#[must_use]
pub fn control_grpc_path(marker: Uuid) -> String {
    format!("/dark_tower.env_tests.v1.LogControl/M{}", marker.simple())
}

/// What a scoped read is keyed by: ONE JSON field's exact value (a meeting
/// id, a handler id), optionally narrowed to ONE pod's stream (promtail's
/// `pod` label) for a line that names no emitter — or ONE pod's stream alone
/// ([`ScopeKey::pod`]), for a line that carries no key the reader knows yet.
/// Built only through its constructors, so the LogQL it renders cannot be
/// broken by its value, and a key always names a field or a pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeKey {
    /// `(field name, exact value)`; `None` only for [`ScopeKey::pod`].
    field: Option<(&'static str, String)>,
    pod: Option<String>,
}

/// PURE: `value` is a non-empty Kubernetes-name-shaped token (ASCII
/// alphanumerics, `-`, `.`, `_`), so it can sit inside a LogQL string.
fn logql_safe(what: &str, value: &str) -> Result<(), String> {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        Ok(())
    } else {
        Err(format!(
            "{what} {value:?} is not a plain name token (ASCII alphanumerics, `-`, `.`, `_`)"
        ))
    }
}

impl ScopeKey {
    /// Lines whose `fields.meeting_id` is `meeting_id` (the hyphenated
    /// lowercase Uuid form the services log; a [`Uuid`]'s Display cannot
    /// carry a quote or a pipe).
    #[must_use]
    pub fn meeting(meeting_id: Uuid) -> Self {
        Self {
            field: Some(("meeting_id", meeting_id.to_string())),
            pod: None,
        }
    }

    /// Lines whose `fields.handler_id` is `handler_id`.
    ///
    /// # Errors
    /// `handler_id` is not a plain name token.
    pub fn handler(handler_id: &str) -> Result<Self, String> {
        logql_safe("handler id", handler_id)?;
        Ok(Self {
            field: Some(("handler_id", handler_id.to_string())),
            pod: None,
        })
    }

    /// Lines whose `fields.path` is [`control_grpc_path`] of `marker`: the
    /// per-pod log control's own line ([`GC_UNKNOWN_GRPC_PATH`]). Built from
    /// a [`Uuid`], so it cannot carry a quote or a pipe.
    #[must_use]
    pub fn grpc_path(marker: Uuid) -> Self {
        Self {
            field: Some(("path", control_grpc_path(marker))),
            pod: None,
        }
    }

    /// EVERY emission of a line in `pod`'s stream, whatever its fields: for
    /// a line read to LEARN a value (the MH startup line, [`MH_STARTED`]).
    /// The reader bounds it in time (`Scope::since_ns`) to one container
    /// incarnation.
    ///
    /// # Errors
    /// `pod` is not a plain name token.
    pub fn pod(pod: &str) -> Result<Self, String> {
        logql_safe("pod name", pod)?;
        Ok(Self {
            field: None,
            pod: Some(pod.to_string()),
        })
    }

    /// The same key, read only from `pod`'s stream.
    ///
    /// # Errors
    /// `pod` is not a plain name token.
    pub fn on_pod(mut self, pod: &str) -> Result<Self, String> {
        logql_safe("pod name", pod)?;
        self.pod = Some(pod.to_string());
        Ok(self)
    }

    /// PURE: the LogQL for `line` under this key.
    #[must_use]
    pub fn logql(&self, line: LogLine) -> String {
        let pod = self
            .pod
            .as_ref()
            .map(|p| format!(",pod=\"{p}\""))
            .unwrap_or_default();
        let value = self
            .field
            .as_ref()
            .map(|(_, v)| format!(" |= \"{v}\""))
            .unwrap_or_default();
        format!(
            "{{app=\"{}\"{pod}}}{value} |= \"{}\"",
            line.app,
            logql_filter(line.message)
        )
    }

    /// PURE: the entries of `raw` that ARE `line` under this key,
    /// structurally (JSON `target`, `fields.message`, the key field's exact
    /// value when the key names one). A non-JSON line is not a match.
    #[must_use]
    pub fn matching(&self, line: LogLine, raw: Vec<LokiEntry>) -> Vec<Entry> {
        raw.into_iter()
            .filter_map(|LokiEntry { ts_ns, line }| {
                serde_json::from_str(&line)
                    .ok()
                    .map(|json| Entry { ts_ns, json })
            })
            .filter(|e| {
                e.json.get("target").and_then(serde_json::Value::as_str) == Some(line.target)
                    && e.field("message") == Some(line.message)
                    && self
                        .field
                        .as_ref()
                        .is_none_or(|(name, value)| e.field(name) == Some(value.as_str()))
            })
            .collect()
    }

    /// PURE: a query outcome as matched entries, or the [`LOKI_QUERY_FAILED`]
    /// message naming the query, the key and the error.
    ///
    /// # Errors
    /// [`LOKI_QUERY_FAILED`].
    pub fn classify(
        &self,
        line: LogLine,
        query: &str,
        outcome: Result<Vec<LokiEntry>, LokiError>,
    ) -> Result<Vec<Entry>, String> {
        outcome
            .map(|raw| self.matching(line, raw))
            .map_err(|e| format!("{LOKI_QUERY_FAILED}: `{query}` for {self}: {e}"))
    }
}

impl std::fmt::Display for ScopeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.field, &self.pod) {
            (Some((name, value)), Some(pod)) => write!(f, "{name} {value} on pod {pod}"),
            (Some((name, value)), None) => write!(f, "{name} {value}"),
            (None, Some(pod)) => write!(f, "pod {pod}"),
            (None, None) => unreachable!("a ScopeKey names a field or a pod (its constructors)"),
        }
    }
}

/// PURE: the LogQL for `line` scoped to `meeting_id`.
#[must_use]
pub fn meeting_logql(line: LogLine, meeting_id: Uuid) -> String {
    ScopeKey::meeting(meeting_id).logql(line)
}

/// PURE: the entries of `raw` that ARE `line` for `meeting_id`
/// ([`ScopeKey::matching`]).
#[must_use]
pub fn matching_entries(line: LogLine, meeting_id: Uuid, raw: Vec<LokiEntry>) -> Vec<Entry> {
    ScopeKey::meeting(meeting_id).matching(line, raw)
}

/// Reason token: Loki is not up, so log evidence cannot be read.
pub const PRECONDITION_LOKI_UNAVAILABLE: &str = "PRECONDITION-loki-unavailable";

/// PRECONDITION: Loki is up; returns its base URL. Call at the START of a test
/// whose evidence is Loki lines, so a missing Loki fails before the scenario
/// runs. A FAILURE, never a skip.
///
/// # Panics
/// [`PRECONDITION_LOKI_UNAVAILABLE`].
pub async fn require_loki(cluster: &ClusterConnection) -> String {
    assert!(
        cluster.is_loki_available().await,
        "{PRECONDITION_LOKI_UNAVAILABLE}: this test's evidence is log lines in Loki; Loki must \
         be up (an unavailable Loki FAILS the test, never skips it)"
    );
    cluster.loki_base_url.clone().expect("Loki URL is set")
}

/// Reason token: a Loki query FAILED (transport, non-2xx, unparseable, bad
/// shape). Never read as "no line yet".
pub const LOKI_QUERY_FAILED: &str = "loki-query-failed";

/// PURE: [`ScopeKey::classify`] for a meeting. Separated so "a Loki error is
/// its own token" is tested hermetically.
///
/// # Errors
/// [`LOKI_QUERY_FAILED`] naming the query, the meeting and the error.
pub fn classify_scoped(
    line: LogLine,
    meeting_id: Uuid,
    query: &str,
    outcome: Result<Vec<LokiEntry>, LokiError>,
) -> Result<Vec<Entry>, String> {
    ScopeKey::meeting(meeting_id).classify(line, query, outcome)
}

/// THE scoped Loki read: every line under ONE [`ScopeKey`], from `since_ns`
/// (a scan bound only) to now. [`MeetingScope`] and [`HandlerScope`] are its
/// two keyed forms.
pub struct Scope<'a> {
    pub cluster: &'a ClusterConnection,
    pub loki: String,
    pub key: ScopeKey,
    pub since_ns: u128,
}

impl Scope<'_> {
    /// Every entry of `line` under this scope's key, oldest first.
    ///
    /// # Panics
    /// [`LOKI_QUERY_FAILED`] at once on a query failure.
    pub async fn entries(&self, line: LogLine) -> Vec<Entry> {
        let query = self.key.logql(line);
        let outcome = query_range(
            self.cluster,
            &self.loki,
            &query,
            self.since_ns,
            now_ns(),
            1000,
        )
        .await;
        self.key
            .classify(line, &query, outcome)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// THE poll kernel: read `line` every `poll` until `verdict` decides
    /// (`Some`), or return `Err(last entries read)` once `deadline` has passed.
    ///
    /// # Panics
    /// [`LOKI_QUERY_FAILED`] on a query failure (never read as "not yet").
    pub async fn poll_until<T>(
        &self,
        line: LogLine,
        deadline: Instant,
        poll: Duration,
        verdict: impl Fn(&[Entry]) -> Option<T>,
    ) -> Result<T, Vec<Entry>> {
        loop {
            let entries = self.entries(line).await;
            if let Some(v) = verdict(&entries) {
                return Ok(v);
            }
            if Instant::now() >= deadline {
                return Err(entries);
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// [`Self::poll_until`] for one entry `pick` finds, failing with `token`
    /// after `ceiling` (a FAILURE bound only, never the correctness bound).
    /// The failure names how many lines of this scope `pick` turned down, and
    /// the newest of them, so "never logged" and "logged with other fields"
    /// read differently.
    ///
    /// # Panics
    /// `token` at the ceiling; [`LOKI_QUERY_FAILED`] on a query failure.
    pub async fn await_entry(
        &self,
        line: LogLine,
        ceiling: Duration,
        poll: Duration,
        token: &str,
        pick: impl Fn(&[Entry]) -> Option<usize>,
    ) -> Entry {
        self.poll_until(line, Instant::now() + ceiling, poll, |es| {
            pick(es).map(|i| es[i].clone())
        })
        .await
        .unwrap_or_else(|last| {
            panic!(
                "{token}: no matching `{}` line (target `{}`, app `{}`) for {} within \
                 {ceiling:?} (LogQL `{}`); {} line(s) of this scope were not the one wanted{}. \
                 If the line was reworded or retargeted, update its LogLine const in \
                 crates/env-tests/src/fixtures/loki.rs; otherwise see the token.",
                line.message,
                line.target,
                line.app,
                self.key,
                self.key.logql(line),
                last.len(),
                last.last()
                    .map(|e| format!(" (newest: {})", e.json.get("fields").unwrap_or(&e.json)))
                    .unwrap_or_default()
            )
        })
    }
}

/// What a meeting-scoped Loki read is scoped to: ONE meeting id, from
/// `since_ns` (a scan bound only) to now.
pub struct MeetingScope<'a> {
    pub cluster: &'a ClusterConnection,
    pub loki: String,
    pub meeting_id: Uuid,
    pub since_ns: u128,
}

impl<'a> MeetingScope<'a> {
    fn scope(&self) -> Scope<'a> {
        Scope {
            cluster: self.cluster,
            loki: self.loki.clone(),
            key: ScopeKey::meeting(self.meeting_id),
            since_ns: self.since_ns,
        }
    }

    /// This meeting's lines from ONE pod only: for a line that names the
    /// meeting but not its emitter (an MH's own lines), read from the MH pod
    /// the test owns.
    ///
    /// # Panics
    /// `pod` is not a plain name token.
    #[must_use]
    pub fn on_pod(&self, pod: &str) -> Scope<'a> {
        let mut scope = self.scope();
        scope.key = scope
            .key
            .on_pod(pod)
            .unwrap_or_else(|e| panic!("PRECONDITION (loki-scope): {e}"));
        scope
    }

    /// [`Scope::entries`] for this meeting.
    pub async fn entries(&self, line: LogLine) -> Vec<Entry> {
        self.scope().entries(line).await
    }

    /// [`Scope::poll_until`] for this meeting.
    ///
    /// # Errors
    /// The last entries read, once `deadline` has passed.
    pub async fn poll_until<T>(
        &self,
        line: LogLine,
        deadline: Instant,
        poll: Duration,
        verdict: impl Fn(&[Entry]) -> Option<T>,
    ) -> Result<T, Vec<Entry>> {
        self.scope().poll_until(line, deadline, poll, verdict).await
    }

    /// [`Scope::await_entry`] for this meeting.
    pub async fn await_entry(
        &self,
        line: LogLine,
        ceiling: Duration,
        poll: Duration,
        token: &str,
        pick: impl Fn(&[Entry]) -> Option<usize>,
    ) -> Entry {
        self.scope()
            .await_entry(line, ceiling, poll, token, pick)
            .await
    }
}

/// The handler-scoped twin of [`MeetingScope`]: every line whose
/// `fields.handler_id` is ONE media handler's id — an id the test owns
/// because it read it from its own run-owned MH
/// ([`crate::fixtures::mh_address::live_handler_id`]). A handler id names one
/// PROCESS incarnation, so an in-place restart is a new scope.
pub struct HandlerScope;

impl HandlerScope {
    /// The scope for `handler_id` from `since_ns`.
    ///
    /// # Panics
    /// `handler_id` is not a plain name token.
    #[must_use]
    pub fn of<'a>(
        cluster: &'a ClusterConnection,
        loki: &str,
        handler_id: &str,
        since_ns: u128,
    ) -> Scope<'a> {
        Scope {
            cluster,
            loki: loki.to_string(),
            key: ScopeKey::handler(handler_id)
                .unwrap_or_else(|e| panic!("PRECONDITION (loki-scope): {e}")),
            since_ns,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_success_with_streams_is_entries_oldest_first() {
        let body = r#"{"status":"success","data":{"resultType":"streams","result":[
            {"stream":{"app":"mc-service"},"values":[["20","b"],["10","a"]]}]}}"#;
        assert_eq!(
            classify_query_range(200, body).unwrap(),
            vec![
                LokiEntry {
                    ts_ns: 10,
                    line: "a".to_string()
                },
                LokiEntry {
                    ts_ns: 20,
                    line: "b".to_string()
                },
            ]
        );
    }

    #[test]
    fn a_success_with_no_streams_is_an_empty_ok() {
        let body = r#"{"status":"success","data":{"resultType":"streams","result":[]}}"#;
        assert_eq!(classify_query_range(200, body).unwrap(), Vec::new());
    }

    #[test]
    fn a_non_2xx_is_a_status_error_with_the_body() {
        let err = classify_query_range(400, "parse error at line 1").unwrap_err();
        assert_eq!(
            err,
            LokiError::Status {
                status: 400,
                body: "parse error at line 1".to_string()
            }
        );
    }

    #[test]
    fn a_200_without_data_result_is_an_error_never_no_lines() {
        assert!(matches!(
            classify_query_range(200, r#"{"status":"success","data":{}}"#),
            Err(LokiError::UnexpectedShape(_))
        ));
        assert!(matches!(
            classify_query_range(200, r#"{"status":"error"}"#),
            Err(LokiError::UnexpectedShape(_))
        ));
        assert!(matches!(
            classify_query_range(200, "<html>"),
            Err(LokiError::Unparseable(_))
        ));
    }

    const ID: &str = "4b1e9f2a-0c7d-4e8b-9a35-6f0d2c1b7e44";

    fn id() -> Uuid {
        Uuid::parse_str(ID).unwrap()
    }

    fn raw(ts: u128, target: &str, message: &str, meeting: &str) -> LokiEntry {
        LokiEntry {
            ts_ns: ts,
            line: serde_json::json!({
                "target": target,
                "fields": {"message": message, "meeting_id": meeting}
            })
            .to_string(),
        }
    }

    #[test]
    fn the_matcher_takes_only_this_line_for_this_meeting() {
        let l = MC_MEETING_ENDED;
        let got = matching_entries(
            l,
            id(),
            vec![
                raw(1, l.target, l.message, ID),
                // Right message, wrong meeting.
                raw(
                    2,
                    l.target,
                    l.message,
                    "00000000-0000-0000-0000-000000000000",
                ),
                // Right meeting, wrong target.
                raw(3, "mc.actor.meeting", l.message, ID),
                // Right meeting, other message.
                raw(4, l.target, "Meeting actor created", ID),
                // Not JSON.
                LokiEntry {
                    ts_ns: 5,
                    line: format!("{ID} {}", l.message),
                },
            ],
        );
        assert_eq!(got.iter().map(|e| e.ts_ns).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn the_logql_filter_stops_before_non_ascii_and_metacharacters() {
        assert_eq!(
            logql_filter(MC_CLEAN_CLOSE.message),
            "Clean transport close"
        );
        assert_eq!(
            logql_filter(MC_MEETING_ENDED.message),
            MC_MEETING_ENDED.message
        );
        assert_eq!(logql_filter("a \"quoted\" line"), "a");
        let q = meeting_logql(MC_CLEAN_CLOSE, id());
        assert_eq!(
            q,
            format!("{{app=\"mc-service\"}} |= \"{ID}\" |= \"Clean transport close\"")
        );
    }

    #[test]
    fn a_loki_error_is_its_own_token_never_no_lines() {
        let err = classify_scoped(
            MC_MEETING_ENDED,
            id(),
            "q",
            Err(LokiError::Status {
                status: 400,
                body: "parse error".to_string(),
            }),
        )
        .unwrap_err();
        assert!(err.starts_with(LOKI_QUERY_FAILED), "{err}");
        assert!(err.contains(ID), "{err}");
        // And an empty answer is an empty Ok, not an error.
        assert_eq!(
            classify_scoped(MC_MEETING_ENDED, id(), "q", Ok(vec![])),
            Ok(vec![])
        );
    }

    /// PURE: does the macro text `args` — from the macro's OPENING PAREN to
    /// its message — set the field `name` (`name = …`, or the `name,`
    /// shorthand; a raw identifier `r#name` counts)? The match must START a
    /// field: at the macro's own argument depth, preceded (ignoring
    /// whitespace) by `,` or by the opening paren. So `old_handler_id` is not
    /// `handler_id`, and `mh_id = %req.handler_id,` (a VALUE that ends in the
    /// name) does not set `handler_id`.
    fn sets_field(args: &str, name: &str) -> bool {
        let args = without_line_comments(args);
        let args = args.as_str();
        args.match_indices(name).any(|(i, _)| {
            let before = &args[..i];
            let before = before.strip_suffix("r#").unwrap_or(before);
            let starts_a_field = macro_depth(before) == 1
                && matches!(before.trim_end().chars().next_back(), Some(',' | '('));
            let after = args[i + name.len()..].trim_start();
            starts_a_field && (after.starts_with('=') || after.starts_with(','))
        })
    }

    /// PURE: `text` with every `// …` line comment removed (a `//` inside
    /// a string literal is kept): a comment between two fields is not what
    /// precedes the second one.
    fn without_line_comments(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let (mut in_str, mut escaped, mut in_comment) = (false, false, false);
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if in_comment {
                if c == '\n' {
                    in_comment = false;
                    out.push(c);
                }
                continue;
            }
            if in_str {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_str = false,
                    _ => {}
                }
            } else if c == '"' {
                in_str = true;
            } else if c == '/' && chars.peek() == Some(&'/') {
                in_comment = true;
                continue;
            }
            out.push(c);
        }
        out
    }

    /// PURE: how many brackets `text` leaves open (string literals skipped).
    /// 1 = directly inside the macro's own parens.
    fn macro_depth(text: &str) -> i32 {
        let (mut depth, mut in_str, mut escaped) = (0_i32, false, false);
        for c in text.chars() {
            if in_str {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        depth
    }

    /// PURE: does `src` emit `line` — the exact `"{message}"` literal, at
    /// least once, and at EVERY occurrence with the nearest preceding
    /// `target: "…"` (the same tracing macro's FIRST argument) equal to
    /// `line.target` and every one of `fields` set between the macro's
    /// opening paren and the message? And is each group of `some` set,
    /// together, by at least one occurrence?
    fn emits(src: &str, line: LogLine, fields: &[&str], some: &[&[&str]]) -> Result<(), String> {
        let lit = format!("\"{}\"", line.message);
        let occurrences: Vec<usize> = src.match_indices(&lit).map(|(i, _)| i).collect();
        if occurrences.is_empty() {
            return Err(format!("no literal {lit}"));
        }
        let mut arms = Vec::new();
        for at in occurrences {
            let before = &src[..at];
            let t = before
                .rfind("target: \"")
                .ok_or_else(|| format!("no `target:` before {lit}"))?;
            let rest = &before[t + "target: \"".len()..];
            let target = &rest[..rest.find('"').unwrap_or(0)];
            if target != line.target {
                return Err(format!(
                    "{lit} is emitted with target `{target}`, not `{}`",
                    line.target
                ));
            }
            let open = before[..t].trim_end();
            if !open.ends_with('(') {
                return Err(format!(
                    "{lit}: `target:` is not its macro's first argument"
                ));
            }
            let args = &before[open.len() - 1..];
            if let Some(missing) = fields.iter().find(|f| !sets_field(args, f)) {
                return Err(format!("{lit} is emitted without the field `{missing}`"));
            }
            arms.push(args);
        }
        if let Some(group) = some.iter().find(|g| {
            !arms
                .iter()
                .any(|args| g.iter().all(|f| sets_field(args, f)))
        }) {
            return Err(format!(
                "no emission of {lit} carries the field(s) {group:?} together"
            ));
        }
        Ok(())
    }

    /// PURE: the tracing target of a macro WITHOUT `target:` in `file`: the
    /// module path. Derived for a crate ROOT only (`crates/<name>/src/main.rs`
    /// or `lib.rs` -> `<name>` with `-` as `_`); any other file is refused
    /// rather than guessed.
    fn module_target(file: &str) -> Result<String, String> {
        file.strip_prefix("crates/")
            .and_then(|r| {
                r.strip_suffix("/src/main.rs")
                    .or_else(|| r.strip_suffix("/src/lib.rs"))
            })
            .filter(|name| !name.contains('/'))
            .map(|name| name.replace('-', "_"))
            .ok_or_else(|| format!("{file} is not a crate root; its module path is not derived"))
    }

    /// PURE: [`emits`] for a line whose macro names NO `target:` (its target
    /// is `module`, the emitting module's path): the exact `"{message}"`
    /// literal, at least once, and at EVERY occurrence in a macro whose first
    /// argument is not `target:`, with `line.target == module` and every one
    /// of `fields` set between the macro's opening paren and the message.
    fn emits_untargeted(
        src: &str,
        line: LogLine,
        module: &str,
        fields: &[&str],
    ) -> Result<(), String> {
        let lit = format!("\"{}\"", line.message);
        let occurrences: Vec<usize> = src.match_indices(&lit).map(|(i, _)| i).collect();
        if occurrences.is_empty() {
            return Err(format!("no literal {lit}"));
        }
        if line.target != module {
            return Err(format!(
                "{lit} has no `target:`, so its target is `{module}`, not `{}`",
                line.target
            ));
        }
        for at in occurrences {
            let before = &src[..at];
            // The macro's own opening paren: the nearest `!(` the message is
            // directly inside of (comments between them skipped).
            let open = before
                .rmatch_indices("!(")
                .map(|(i, _)| i + 1)
                .find(|open| macro_depth(&without_line_comments(&before[*open..])) == 1)
                .ok_or_else(|| format!("{lit} is not a macro's direct argument"))?;
            let args = &before[open..];
            if without_line_comments(args)[1..]
                .trim_start()
                .starts_with("target:")
            {
                return Err(format!(
                    "{lit} is emitted with an explicit `target:`; pin it as a targeted line"
                ));
            }
            if let Some(missing) = fields.iter().find(|f| !sets_field(args, f)) {
                return Err(format!("{lit} is emitted without the field `{missing}`"));
            }
        }
        Ok(())
    }

    #[test]
    fn the_untargeted_pin_fails_on_a_reword_a_target_or_a_dropped_field() {
        let line = MH_STARTED;
        let fields = ["handler_id", "webtransport_advertise_address"];
        let ok = format!(
            "info!(\"Starting\");\ninfo!(\n    region = %c.region,\n    handler_id = %c.handler_id,\n    \
             // a comment (with a paren\n    webtransport_advertise_address = %c.addr,\n    \
             n = f(1),\n    \"{}\"\n);",
            line.message
        );
        assert_eq!(emits_untargeted(&ok, line, "mh_service", &fields), Ok(()));
        let reworded = ok.replace("loaded", "read");
        assert!(emits_untargeted(&reworded, line, "mh_service", &fields).is_err());
        let dropped = ok.replace("    handler_id = %c.handler_id,\n", "");
        assert!(emits_untargeted(&dropped, line, "mh_service", &fields).is_err());
        // A value ending in the name is not the field.
        let renamed = ok.replace("    handler_id =", "    mh_id =");
        assert!(emits_untargeted(&renamed, line, "mh_service", &fields).is_err());
        // An explicit target, or another module, is not this line.
        let targeted = ok.replace("info!(\n", "info!(\n    target: \"mh.boot\",\n");
        assert!(emits_untargeted(&targeted, line, "mh_service", &fields).is_err());
        assert!(emits_untargeted(&ok, line, "mc_service", &fields).is_err());
        // The module path is derived for a crate root only.
        assert_eq!(
            module_target("crates/mh-service/src/main.rs"),
            Ok("mh_service".to_string())
        );
        assert!(module_target("crates/mh-service/src/session/mod.rs").is_err());
    }

    #[test]
    fn a_pod_key_takes_every_emission_of_the_line_in_that_pod_stream() {
        let l = MH_STARTED;
        let key = ScopeKey::pod("mh-s0-abc").unwrap();
        assert_eq!(
            key.logql(l),
            "{app=\"mh-service\",pod=\"mh-s0-abc\"} |= \"Configuration loaded successfully\""
        );
        assert_eq!(key.to_string(), "pod mh-s0-abc");
        let entry = |ts: u128, target: &str, message: &str| LokiEntry {
            ts_ns: ts,
            line: serde_json::json!({
                "target": target,
                "fields": {"message": message, "handler_id": format!("mh-{ts}")}
            })
            .to_string(),
        };
        let got = key.matching(
            l,
            vec![
                entry(1, l.target, l.message),
                entry(2, "mc_service", l.message),
                entry(3, l.target, "Starting Media Handler"),
                entry(4, l.target, l.message),
            ],
        );
        assert_eq!(got.iter().map(|e| e.ts_ns).collect::<Vec<_>>(), vec![1, 4]);
        assert!(ScopeKey::pod("a\"b").is_err());
    }

    #[test]
    fn every_log_line_const_matches_its_emitter() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for Emitter {
            line,
            file,
            fields,
            some,
            implicit_target,
        } in EMITTERS
        {
            let src = std::fs::read_to_string(repo.join(file))
                .unwrap_or_else(|e| panic!("read emitter {file}: {e}"));
            let pinned = if *implicit_target {
                assert!(some.is_empty(), "{file}: per-arm pins need a targeted line");
                module_target(file)
                    .and_then(|module| emits_untargeted(&src, *line, &module, fields))
            } else {
                emits(&src, *line, fields, some)
            };
            pinned.unwrap_or_else(|e| {
                panic!(
                    "log-line-drift: {file}: {e}. Update the LogLine const in \
                     fixtures/loki.rs (and its TS twin in packages/web-app/e2e/mcLoki.ts)"
                )
            });
        }
    }

    #[test]
    fn every_log_line_const_is_pinned_exactly_once() {
        let mut seen = std::collections::BTreeSet::new();
        for e in EMITTERS {
            assert!(
                seen.insert((e.line.app, e.line.target, e.line.message)),
                "{:?} is listed twice in EMITTERS",
                e.line
            );
        }
        for line in GC_MH_REJECTIONS {
            assert!(
                EMITTERS.iter().any(|e| e.line == line),
                "{line:?} is in GC_MH_REJECTIONS but not pinned in EMITTERS"
            );
        }
        // Every `pub const …: LogLine` of this file is in the table.
        let me = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/loki.rs"),
        )
        .unwrap();
        let declared = me.matches(&format!(": LogLine = {} {{", "LogLine")).count();
        assert_eq!(
            declared,
            EMITTERS.len(),
            "every LogLine const must have exactly one EMITTERS row"
        );
    }

    #[test]
    fn the_emitter_pin_fails_on_a_reword_a_retarget_or_a_dropped_field() {
        let line = MC_GRACE_EXPIRED;
        let ok = format!(
            "info!(target: \"{}\", meeting_id = %id, participant_id, \"{}\");",
            line.target, line.message
        );
        let fields = ["meeting_id", "participant_id"];
        assert!(emits(&ok, line, &fields, &[]).is_ok());
        let reworded = ok.replace("expired", "lapsed");
        assert!(emits(&reworded, line, &fields, &[]).is_err());
        let retargeted = ok.replace(line.target, "mc.other");
        assert!(emits(&retargeted, line, &fields, &[]).is_err());
        let dropped = ok.replace("participant_id, ", "");
        assert!(emits(&dropped, line, &fields, &[]).is_err());
        // A longer name ending in the wanted one is not the wanted field.
        let renamed = ok.replace("meeting_id =", "old_meeting_id =");
        assert!(emits(&renamed, line, &fields, &[]).is_err());
        // A SECOND emission of the same message is held to the same pin.
        let second = format!(
            "{ok} warn!(target: \"mc.other\", meeting_id = 1, participant_id = 2, \"{}\");",
            line.message
        );
        assert!(emits(&second, line, &fields, &[]).is_err());
        // A `target:` that is not the macro's first argument is refused.
        let late_target = ok.replace("info!(target:", "info!(a = 1, target:");
        assert!(emits(&late_target, line, &fields, &[]).is_err());
    }

    #[test]
    fn a_field_is_set_only_where_it_starts_a_macro_argument() {
        // A raw-identifier field counts under its plain name; so does the
        // first argument after the opening paren, and the shorthand.
        assert!(sets_field("(a = 1, r#match = matched.label(),", "match"));
        assert!(sets_field("(handler_id = %id,", "handler_id"));
        assert!(sets_field("(\n    a = 1,\n    handler_id,", "handler_id"));
        // THE false positive: a VALUE ending in the name sets another key.
        assert!(!sets_field("(mh_id = %req.handler_id,", "handler_id"));
        assert!(!sets_field("(mh_id = %handler_id,", "handler_id"));
        assert!(!sets_field("(mh_id = ?handler_id,", "handler_id"));
        assert!(!sets_field("(mh_id = req.handler_id,", "handler_id"));
        assert!(!sets_field("(mh_id = handler_id,", "handler_id"));
        // A call's argument is not a macro argument, at either position;
        // brackets inside a string literal do not count.
        assert!(!sets_field("(a = f(handler_id, 1),", "handler_id"));
        assert!(!sets_field("(a = f(1, handler_id, 2),", "handler_id"));
        assert!(sets_field("(a = f(\"(\"), handler_id = 1,", "handler_id"));
        // A comment between two fields (its text, its brackets) is skipped;
        // a `//` inside a string literal is not a comment.
        assert!(sets_field(
            "(a = 1,\n    // the id (see above.\n    handler_id = 1,",
            "handler_id"
        ));
        assert!(!sets_field(
            "(a = 1,\n    // handler_id = 1,\n    b = 2,",
            "handler_id"
        ));
        assert!(sets_field(
            "(a = \"http://x\", handler_id = 1,",
            "handler_id"
        ));
        // And through `emits`: the pin fails on such an emitter.
        let line = GC_MH_REGISTERED;
        let src = format!(
            "info!(target: \"{}\", mh_id = %req.handler_id, \"{}\");",
            line.target, line.message
        );
        assert!(emits(&src, line, &["handler_id"], &[]).is_err());
        assert!(emits(&src, line, &["mh_id"], &[]).is_ok());
    }

    #[test]
    fn a_per_arm_pin_needs_one_emission_carrying_the_whole_group() {
        let line = MC_PLANNED_TRANSFER_ENDED;
        let arm = |extra: &str| {
            format!(
                "info!(target: \"{}\", meeting_id = 1,{extra} \"{}\");",
                line.target, line.message
            )
        };
        let both = format!(
            "{} {} {}",
            arm(""),
            arm(" target = t,"),
            arm(" target = t, new_handler_id = %g,")
        );
        let some: &[&[&str]] = &[&["target"], &["target", "new_handler_id"]];
        assert!(emits(&both, line, &["meeting_id"], some).is_ok());
        // The two fields on DIFFERENT arms are not one arm carrying both.
        let split = format!("{} {}", arm(" target = t,"), arm(" new_handler_id = %g,"));
        assert!(emits(&split, line, &["meeting_id"], some).is_err());
        assert!(emits(&arm(""), line, &["meeting_id"], some).is_err());
    }

    #[test]
    fn the_control_path_key_renders_a_safe_query_and_matches_only_its_marker() {
        let l = GC_UNKNOWN_GRPC_PATH;
        let key = ScopeKey::grpc_path(id()).on_pod("gc-service-abc").unwrap();
        let path = control_grpc_path(id());
        assert_eq!(
            path,
            format!(
                "/dark_tower.env_tests.v1.LogControl/M{}",
                ID.replace('-', "")
            )
        );
        assert_eq!(
            key.logql(l),
            format!(
                "{{app=\"gc-service\",pod=\"gc-service-abc\"}} |= \"{path}\" |= \"{}\"",
                l.message
            )
        );
        let entry = |ts: u128, p: &str| LokiEntry {
            ts_ns: ts,
            line: serde_json::json!({
                "target": l.target,
                "fields": {"message": l.message, "path": p}
            })
            .to_string(),
        };
        let got = key.matching(l, vec![entry(1, &path), entry(2, &format!("{path}0"))]);
        assert_eq!(got.iter().map(|e| e.ts_ns).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn every_field_value_token_is_rendered_by_its_source_arm() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for t in TOKENS {
            let src = std::fs::read_to_string(repo.join(t.file))
                .unwrap_or_else(|e| panic!("read {}: {e}", t.file));
            let arm = format!("{} => \"{}\",", t.variant, t.value);
            assert!(
                src.contains(&arm),
                "log-line-drift: {} no longer has the arm `{arm}`. Update the Token const in \
                 fixtures/loki.rs",
                t.file
            );
        }
        let me = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/fixtures/loki.rs"),
        )
        .unwrap();
        assert_eq!(
            me.matches(&format!(": Token = {} {{", "Token")).count(),
            TOKENS.len(),
            "every Token const must be listed in TOKENS"
        );
    }

    #[test]
    fn the_release_kind_token_is_the_debug_form_of_the_mh_enum() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |f: &str| {
            std::fs::read_to_string(repo.join(f)).unwrap_or_else(|e| panic!("read {f}: {e}"))
        };
        let (outer, inner) = MH_RELEASE_KIND_HEARTBEAT_TIMEOUT
            .strip_suffix(')')
            .and_then(|s| s.split_once('('))
            .unwrap();
        // PURE: `src` declares `pub enum {name}` with a derived Debug and the
        // variant line `variant`.
        let declares = |src: &str, name: &str, variant: &str| {
            let decl = format!("pub enum {name} {{");
            let Some(at) = src.find(&decl) else {
                return false;
            };
            let derive = src[..at].lines().next_back().unwrap_or("");
            let body = &src[at..at + src[at..].find("\n}").unwrap_or(0)];
            derive.starts_with("#[derive(")
                && derive.contains("Debug")
                && body.contains(&format!("\n    {variant},\n"))
        };
        assert!(
            declares(
                &read("crates/mh-service/src/session/release.rs"),
                "ReleaseKind",
                &format!("{outer}(RemovalTrigger)")
            ),
            "log-line-drift: `ReleaseKind::{outer}(RemovalTrigger)` with a derived Debug is gone \
             from crates/mh-service/src/session/release.rs"
        );
        assert!(
            declares(
                &read("crates/common/src/observability/labels.rs"),
                "RemovalTrigger",
                inner
            ),
            "log-line-drift: `RemovalTrigger::{inner}` with a derived Debug is gone from \
             crates/common/src/observability/labels.rs"
        );
        assert!(!declares("pub enum X {\n    A,\n}", "X", "A"), "no derive");
        // And MH logs the kind with `?` (Debug), under that field name.
        assert!(
            read(MH_SESSION_SRC).contains("release_kind = ?kind,"),
            "log-line-drift: MH no longer logs `release_kind = ?kind`"
        );
    }

    #[test]
    fn a_handler_key_matches_only_that_handler_and_renders_a_safe_query() {
        let l = GC_MH_SUPERSEDED;
        let entry = |ts: u128, handler: &str| LokiEntry {
            ts_ns: ts,
            line: serde_json::json!({
                "target": l.target,
                "fields": {"message": l.message, "handler_id": handler,
                           "superseded_handler_ids": "[\"mh-a-1\"]"}
            })
            .to_string(),
        };
        let key = ScopeKey::handler("mh-a-2").unwrap();
        // The predecessor's id appears in the second line's TEXT (so the
        // LogQL filter passes it) but not as its `handler_id`.
        let got = key.matching(l, vec![entry(1, "mh-a-2"), entry(2, "mh-a-22")]);
        assert_eq!(got.iter().map(|e| e.ts_ns).collect::<Vec<_>>(), vec![1]);
        assert_eq!(
            key.logql(l),
            "{app=\"gc-service\"} |= \"mh-a-2\" |= \"MH registered, superseding prior registry row(s)\""
        );
        assert_eq!(
            ScopeKey::meeting(id())
                .on_pod("mh-s2-abc")
                .unwrap()
                .logql(MH_MEETING_RELEASED),
            format!("{{app=\"mh-service\",pod=\"mh-s2-abc\"}} |= \"{ID}\" |= \"Meeting released\"")
        );
        for bad in ["", "a\"b", "a|b", "a b", "a\\b", "a}"] {
            assert!(ScopeKey::handler(bad).is_err(), "{bad:?}");
            assert!(ScopeKey::meeting(id()).on_pod(bad).is_err(), "{bad:?}");
        }
        let err = key
            .classify(l, "q", Err(LokiError::Transport("down".to_string())))
            .unwrap_err();
        assert!(
            err.starts_with(LOKI_QUERY_FAILED) && err.contains("mh-a-2"),
            "{err}"
        );
    }
}
