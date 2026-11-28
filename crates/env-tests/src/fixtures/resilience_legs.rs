//! Shared helpers for the MH resilience legs (handler loss and planned
//! transfer), which live in two test binaries so each stays under the Layer-7
//! per-binary budget (`scripts/layer7.sh`, `DEVLOOP_ENV_TEST_BINARY_BUDGET`):
//! `tests/40_resilience_handler_loss.rs` and
//! `tests/40_resilience_planned_transfer.rs`. Moved verbatim from the former
//! single `tests/40_resilience.rs`; see those binaries for the isolation
//! convention the helpers assume (every leg `#[serial]`).

use std::collections::HashMap;
use std::time::Duration;

use proto_gen::dark_tower::signaling::v1::StreamAssignments;

use crate::cluster::ClusterConnection;
use crate::eventual::ConsistencyCategory;
use crate::fixtures::loki::{
    Entry, LogLine, MeetingScope, Scope, Token, GC_MH_REPLACEMENT_REQUESTED, MC_HANDLER_REGISTERED,
    MC_HANDLER_REMOVED,
};
use crate::fixtures::mc_session::MhSession;
use crate::fixtures::media::{assert_relayed_on_slot, bind_until_received};
use crate::fixtures::metrics::{poll_until_pinned_instance, PINNED_METRIC_BOUND};
use crate::fixtures::participant::{reach, slots_of, HandlerSetView, Participant, AUDIO};
use crate::fixtures::PrometheusClient;

/// Shared poll interval for the config-gauge reads (a cadence, not a bound).
pub const POLL: Duration = Duration::from_secs(2);

/// How often a leg re-reads Loki for a line it awaits (a cadence).
pub const LOG_POLL: Duration = Duration::from_secs(1);

/// The failure-only ceiling of every Loki await in the legs: the log-ingest
/// bound. Every awaited line was already WRITTEN when the leg asks for it
/// (the leg first observed its effect on a participant's own session), so
/// only ingestion is waited for.
#[must_use]
pub fn log_ingest() -> Duration {
    ConsistencyCategory::LogAggregation.timeout()
}

/// Per-sender payload markers (A, B).
pub const MARK: [u8; 2] = [0xA1, 0xB1];
/// Receive-slot ids A and B declare (non-ordinal, one > 255).
pub const SLOT: [u32; 2] = [311, 7];

pub async fn connected_cluster() -> ClusterConnection {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    cluster.check_ac_health().await.expect("AC must be running");
    cluster.check_gc_health().await.expect("GC must be running");
    cluster
}

/// The owned MH's registered-meetings gauge. NOT read by the resilience legs
/// any more (they ask the MH about their own meeting, `mh_grpc::holding`);
/// its one remaining reader is `tests/28_mh_egress_admission.rs`, whose
/// conversion is tracked separately. Delete it with that reader.
pub const MH_REGISTERED_MEETINGS: &str = "sum by (instance) (mh_media_registered_meetings)";

/// The pinned value of `promql` on the pod at `pod_ip`, waiting only for the
/// series to be scraped. Every series read this way is zero-initialised at
/// process start, so ABSENCE is a presence failure, never a zero. NOT used by
/// the resilience legs any more; its one remaining caller is
/// `tests/28_mh_egress_admission.rs` (see [`MH_REGISTERED_MEETINGS`]).
pub async fn pinned(prom: &PrometheusClient, promql: &str, pod_ip: &str, phase: &str) -> f64 {
    poll_until_pinned_instance(
        prom,
        promql,
        pod_ip,
        PINNED_METRIC_BOUND,
        POLL,
        phase,
        "present (zero-initialised at start)",
        |_| true,
    )
    .await
}

/// The handler id of the member THIS meeting's participants see as
/// `handler_ref`, from MC's own line for the meeting
/// ([`MC_HANDLER_REGISTERED`]: the member went Active under that ref). THE
/// way a leg learns the id of a handler it does not own (a BASELINE MH): a
/// per-meeting source held in Loki, so it does not depend on the pod's
/// startup line surviving kubelet's log rotation on a long-lived pod
/// (ADR-0038), as `mh_address::live_handler_id` does. MC registers a meeting
/// on a handler before any set names it, so for a ref a participant already
/// holds the line is written: only ingestion is awaited.
///
/// # Panics
/// `{phase} (handler-id-not-logged)` at the ingest bound;
/// `{phase} (handler-ref-ambiguous)` if the meeting's lines give one ref two
/// ids (a ref names one member incarnation for the meeting's life).
pub async fn handler_id_of_ref(
    phase: &str,
    meeting: &MeetingScope<'_>,
    handler_ref: u32,
) -> String {
    let of_ref = move |e: &Entry| e.field_u64("handler_ref") == Some(u64::from(handler_ref));
    meeting
        .await_entry(
            MC_HANDLER_REGISTERED,
            log_ingest(),
            LOG_POLL,
            &format!("{phase} (handler-id-not-logged)"),
            |es| es.iter().position(of_ref),
        )
        .await;
    let all = meeting.entries(MC_HANDLER_REGISTERED).await;
    let ids: std::collections::BTreeSet<String> = all
        .iter()
        .filter(|e| of_ref(e))
        .filter_map(|e| e.field("handler_id"))
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    assert!(
        ids.len() == 1,
        "{phase} (handler-ref-ambiguous): meeting {} must name exactly one handler id for \
         handler_ref {handler_ref}, got {ids:?}: {:?}",
        meeting.meeting_id,
        fields_of(&all)
    );
    ids.into_iter().next().expect("one")
}

/// MC's own record that it removed `handler_id` from THIS meeting
/// ([`MC_HANDLER_REMOVED`]), declared with `trigger`. Awaited (ingest bound),
/// then the trigger is asserted: a removal of that handler under any other
/// trigger fails here, it is not waited past.
///
/// # Panics
/// `{phase} (handler-removal-not-logged)` at the ingest bound;
/// `{phase} (handler-removal-trigger)` on another trigger.
pub async fn await_removed(
    phase: &str,
    meeting: &MeetingScope<'_>,
    handler_id: &str,
    trigger: Token,
) -> Entry {
    let removed = meeting
        .await_entry(
            MC_HANDLER_REMOVED,
            log_ingest(),
            LOG_POLL,
            &format!("{phase} (handler-removal-not-logged)"),
            |es| {
                es.iter()
                    .position(|e| e.field("handler_id") == Some(handler_id))
            },
        )
        .await;
    assert!(
        removed.is("trigger", trigger),
        "{phase} (handler-removal-trigger): MC removed handler {handler_id} from meeting {} as \
         {:?}, expected {:?}: {}",
        meeting.meeting_id,
        removed.field("trigger"),
        trigger.value,
        removed.json
    );
    removed
}

/// GC's own answer to an acquisition REPLACING `replaced` (a handler-scoped
/// read, [`GC_MH_REPLACEMENT_REQUESTED`]): a line with `trigger` and
/// `outcome`, awaited at the ingest bound. GC's line names the replaced
/// handler, never a meeting; the meeting's side of the same answer is MC's
/// line, which the caller reads from its meeting scope.
///
/// # Panics
/// `{phase} (gc-answer-not-logged)` at the ingest bound.
pub async fn await_gc_answer(
    phase: &str,
    replaced: &Scope<'_>,
    trigger: Token,
    outcome: Token,
) -> Entry {
    replaced
        .await_entry(
            GC_MH_REPLACEMENT_REQUESTED,
            log_ingest(),
            LOG_POLL,
            &format!("{phase} (gc-answer-not-logged)"),
            |es| {
                es.iter()
                    .position(|e| e.is("trigger", trigger) && e.is("outcome", outcome))
            },
        )
        .await
}

/// Every entry of `line` in `entries` whose `field` is `value`.
#[must_use]
pub fn with_field<'a>(entries: &'a [Entry], field: &str, value: &str) -> Vec<&'a Entry> {
    entries
        .iter()
        .filter(|e| e.field(field) == Some(value))
        .collect()
}

/// The compact form of `entries` a failure prints: each line's `fields`.
#[must_use]
pub fn fields_of(entries: &[Entry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| e.json.get("fields").unwrap_or(&e.json).to_string())
        .collect()
}

/// AN ABSENCE READ, made only after the caller's positive control (a later
/// line of the same pod that did arrive, or — for a GC line, which any
/// replica may write — `gc_fleet::GcLogControl::ingested`; `fixtures::loki`
/// module doc): `scope` holds NO `line`.
///
/// # Panics
/// `{phase}` with the lines found.
pub async fn assert_none(phase: &str, scope: &Scope<'_>, line: LogLine) {
    let found = scope.entries(line).await;
    assert!(
        found.is_empty(),
        "{phase}: {} `{}` line(s) for {}, expected none: {:?}",
        found.len(),
        line.message,
        scope.key,
        fields_of(&found)
    );
}

/// Both participants reach ONLY the handler at `url`, declare their receive
/// slots, and the pair is heard on it both ways (edges placed there; MC never
/// re-chooses a placed, still-valid edge). Returns each participant's
/// sessions, keyed by url.
pub async fn pin_pair_on(
    phase: &str,
    ps: &mut [Participant],
    ids: [u32; 2],
    url: &str,
    view_bound: Duration,
) -> Vec<HashMap<String, MhSession>> {
    let mut sessions = Vec::new();
    for p in ps.iter() {
        let mut mine = HashMap::new();
        mine.insert(url.to_string(), reach(phase, p, url).await);
        sessions.push(mine);
    }
    for (i, p) in ps.iter_mut().enumerate() {
        p.declare(&[SLOT[i]], &[]).await;
    }
    assert_pair_heard_on(phase, ps, ids, url, &sessions, view_bound).await;
    sessions
}

/// Each receiver's audio slot for its peer names the handler at `url` (in its
/// own current set), and frames relay between the pair on that handler, both
/// ways, over `sessions` (each participant's, keyed by url).
pub async fn assert_pair_heard_on(
    phase: &str,
    ps: &mut [Participant],
    ids: [u32; 2],
    url: &str,
    sessions: &[HashMap<String, MhSession>],
    view_bound: Duration,
) {
    for i in 0..2 {
        let (peer, on) = (ids[1 - i], handler_ref_of(phase, &ps[i], url));
        ps[i]
            .converge(phase, view_bound, move |v, _| {
                v.is_some_and(|v| heard_on(v, peer, on))
            })
            .await;
    }
    for (r, s) in [(0_usize, 1_usize), (1, 0)] {
        assert_frames_on(phase, ps, ids, (r, s), url, sessions).await;
    }
}

/// After the move: each receiver's audio slot for its peer names a CURRENT
/// member other than the drained handler (`dead[i]` in participant i's refs),
/// and frames relay between the pair on that handler, both ways.
pub async fn assert_pair_heard_off(
    phase: &str,
    ps: &mut [Participant],
    ids: [u32; 2],
    dead: [u32; 2],
    sessions: &[HashMap<String, MhSession>],
    view_bound: Duration,
) {
    for i in 0..2 {
        let peer = ids[1 - i];
        let members = ps[i].sets.current().expect("a set").refs();
        let dead_ref = dead[i];
        ps[i]
            .converge(phase, view_bound, move |v, _| {
                v.is_some_and(|v| {
                    slots_of(v, AUDIO).iter().any(|a| {
                        a.sender_id == Some(peer)
                            && a.handler_ref != dead_ref
                            && members.contains(&a.handler_ref)
                    })
                })
            })
            .await;
    }
    for (r, s) in [(0_usize, 1_usize), (1, 0)] {
        let edge_ref = slots_of(ps[r].view(), AUDIO)
            .iter()
            .find(|a| a.sender_id == Some(ids[s]))
            .map(|a| a.handler_ref)
            .expect("converged above");
        let url = ps[r].sets.url_of(edge_ref);
        assert_frames_on(phase, ps, ids, (r, s), &url, sessions).await;
    }
}

/// Frames from participant `s` reach participant `r` on the handler at `url`,
/// on `r`'s slot for `s`.
pub async fn assert_frames_on(
    phase: &str,
    ps: &[Participant],
    ids: [u32; 2],
    (r, s): (usize, usize),
    url: &str,
    sessions: &[HashMap<String, MhSession>],
) {
    let phase = format!("{phase} {}<-{} on {url}", ps[r].label, ps[s].label);
    let on = |i: usize| {
        sessions[i]
            .get(url)
            .unwrap_or_else(|| panic!("{phase}: {} holds no session on {url}", ps[i].label))
    };
    let got = bind_until_received(
        &phase,
        on(r).connection(),
        &[(on(s).connection(), MARK[s])],
        &[],
    )
    .await;
    assert_relayed_on_slot(
        &phase,
        &got[&MARK[s]],
        ps[r].slot_for(ids[s], AUDIO),
        MARK[s],
        ps[s].label,
    );
}

/// Make-before-break from `p`'s history: the first set naming the grant
/// `new_ref` comes NO LATER than the last set naming the draining `dead_ref`
/// (so some set names both), every set from then on names the grant, and the
/// current set no longer names the draining handler.
pub fn assert_make_before_break(phase: &str, p: &Participant, dead_ref: u32, new_ref: u32) {
    let history = p.sets.history();
    let refs: Vec<Vec<u32>> = history.iter().map(HandlerSetView::refs).collect();
    let last_with_dead = refs
        .iter()
        .rposition(|r| r.contains(&dead_ref))
        .unwrap_or_else(|| {
            panic!(
                "{phase}: {} never received a set naming the drained handler",
                p.label
            )
        });
    let first_with_new = refs
        .iter()
        .position(|r| r.contains(&new_ref))
        .unwrap_or_else(|| panic!("{phase}: {} never received a set naming the grant", p.label));
    assert!(
        first_with_new <= last_with_dead,
        "{phase} (make-before-break): {} lost the draining handler (last named in set \
         #{last_with_dead}) BEFORE the grant was added (first named in set #{first_with_new}); \
         sets {refs:?}",
        p.label
    );
    assert!(
        refs[first_with_new..].iter().all(|r| r.contains(&new_ref)),
        "{phase} (make-before-break): the grant left {}'s set again; sets {refs:?}",
        p.label
    );
    assert!(
        !refs.last().expect("non-empty").contains(&dead_ref),
        "{phase}: {}'s current set still names the drained handler",
        p.label
    );
}

/// No session shed: neither participant was announced LEFT to the other, and
/// both still hold an MC signalling session that delivered the post-move view
/// (proven by the caller's `assert_pair_heard_off`).
pub fn assert_not_shed(phase: &str, ps: &[Participant]) {
    for p in ps {
        assert!(
            p.left.is_empty(),
            "{phase} (shed): {} was told {} participant(s) LEFT during a planned transfer",
            p.label,
            p.left.len()
        );
    }
}

/// One participant's pre-kill handler set: its refs and the dead handler's.
pub struct PreKill {
    pub refs: Vec<u32>,
    pub dead_ref: u32,
}

impl PreKill {
    pub fn of(phase: &str, p: &Participant, dead_url: &str) -> Self {
        Self {
            refs: p
                .sets
                .current()
                .map(|v| v.refs())
                .unwrap_or_else(|| panic!("{phase}: {} has no handler set", p.label)),
            dead_ref: handler_ref_of(phase, p, dead_url),
        }
    }
}

/// Wait for `p`'s set to hold a ref NOT in its pre-kill set at the pre-kill
/// size (the replacement), then assert break-before-make from its history:
/// the first set without the dead ref precedes the first set naming the new
/// ref. Returns the new ref.
pub async fn await_replacement(
    phase: &str,
    p: &mut Participant,
    pre: &PreKill,
    bound: Duration,
) -> u32 {
    let (pre_refs, want_len) = (pre.refs.clone(), pre.refs.len());
    p.await_handler_set(phase, bound, move |sets| {
        sets.current().is_some_and(|v| {
            v.refs().len() == want_len && v.refs().iter().any(|r| !pre_refs.contains(r))
        })
    })
    .await;
    let current = p.sets.current().expect("awaited above");
    let new_ref = current
        .refs()
        .into_iter()
        .find(|r| !pre.refs.contains(r))
        .expect("awaited above");
    assert!(
        p.sets.dial_token(new_ref).is_some(),
        "{phase}: {}'s entry for the replacement carries no media_dial token",
        p.label
    );
    // A set STRICTLY BETWEEN the last one naming the dead handler and the
    // first naming the replacement, holding neither: break-before-make. (The
    // FIRST set without the dead ref would be vacuous: under register-before-
    // token the join's set may not name it yet.)
    let history = p.sets.history();
    let last_with_dead = history
        .iter()
        .rposition(|v| v.refs().contains(&pre.dead_ref))
        .unwrap_or_else(|| {
            panic!(
                "{phase}: {} never received a set naming the dead handler",
                p.label
            )
        });
    let added_at = history
        .iter()
        .position(|v| v.refs().contains(&new_ref))
        .expect("the current set names it");
    assert!(
        added_at > last_with_dead + 1,
        "{phase} (break-before-make): {} got no set between the last naming the dead handler \
         (#{last_with_dead}) and the first naming the replacement (#{added_at})",
        p.label
    );
    let between = &history[last_with_dead + 1];
    assert!(
        !between.refs().contains(&pre.dead_ref) && !between.refs().contains(&new_ref),
        "{phase} (break-before-make): {}'s set #{} must hold neither the dead handler nor the \
         replacement: {:?}",
        p.label,
        last_with_dead + 1,
        between.refs()
    );
    new_ref
}

/// `v`'s audio slot naming `peer` is on the handler `handler_ref` names.
pub fn heard_on(v: &StreamAssignments, peer: u32, handler_ref: u32) -> bool {
    slots_of(v, AUDIO)
        .iter()
        .any(|a| a.sender_id == Some(peer) && a.handler_ref == handler_ref)
}

/// `p`'s current-set ref for the handler at `url` (fails loudly if absent:
/// the handler is expected in the set at this point).
pub fn handler_ref_of(phase: &str, p: &Participant, url: &str) -> u32 {
    p.sets.ref_for_url(url).unwrap_or_else(|| {
        panic!(
            "{phase}: {} has no current-set entry for the expected handler (set urls {:?})",
            p.label,
            p.sets.urls()
        )
    })
}
