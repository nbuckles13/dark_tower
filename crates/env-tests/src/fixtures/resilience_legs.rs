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
use crate::fixtures::mc_session::MhSession;
use crate::fixtures::media::{assert_relayed_on_slot, bind_until_received};
use crate::fixtures::metrics::{
    format_instance_map, poll_until_any_instance_above, poll_until_pinned_instance,
    InstanceCounters, PINNED_METRIC_BOUND,
};
use crate::fixtures::participant::{reach, slots_of, HandlerSetView, Participant, AUDIO};
use crate::fixtures::PrometheusClient;

/// Shared poll interval for the metric polls below (a cadence, not a bound).
pub const POLL: Duration = Duration::from_secs(2);

/// Per-sender payload markers (A, B).
pub const MARK: [u8; 2] = [0xA1, 0xB1];
/// Receive-slot ids A and B declare (non-ordinal, one > 255).
pub const SLOT: [u32; 2] = [311, 7];

pub const MC_OWNED_HEARTBEATS: &str =
    r#"sum by (instance) (mc_media_handler_heartbeats_total{outcome="owned"})"#;
pub const MC_DECLARATIONS_HT: &str =
    r#"sum by (instance) (mc_media_handler_declarations_total{trigger="heartbeat_timeout"})"#;
pub const MC_DETECTION_COUNT_HT: &str =
    r#"sum by (instance) (mc_media_handler_detection_seconds_count{trigger="heartbeat_timeout"})"#;
// Story 4 MC-E: the required loss metric. Summed over `reported` (the
// before/not split depends on whether the clients noticed first — timing,
// never pinned); A and B are MH-connected to the killed handler, so the SUM
// rises only if the denominator was non-empty (non-vacuity).
pub const MC_LOSS_CLIENTS: &str = "sum by (instance) (mc_media_handler_loss_clients_total)";
pub const MC_LOSS_RATIO_COUNT: &str =
    "sum by (instance) (mc_media_handler_loss_prior_report_ratio_count)";
pub const MC_FIRST_DECLARATIONS_HT: &str =
    r#"sum by (instance) (mc_media_handler_first_declarations_total{trigger="heartbeat_timeout"})"#;
pub const GC_SUPERSEDED_BOTH: &str =
    r#"sum by (instance) (gc_mh_registrations_total{outcome="superseded",match="both"})"#;
pub const GC_UNKNOWN_HANDLER: &str =
    r#"sum by (instance) (gc_mh_load_reports_total{outcome="unknown_handler"})"#;
pub const MH_RELEASES_HT: &str =
    r#"sum by (instance) (mh_media_handler_releases_total{trigger="heartbeat_timeout"})"#;
pub const MH_RELEASES_OWNER_SILENCE: &str =
    r#"sum by (instance) (mh_media_handler_releases_total{trigger="owner_silence"})"#;
pub const MH_RELEASED_VERDICTS: &str =
    r#"sum by (instance) (mh_mc_heartbeat_verdicts_total{outcome="released"})"#;
pub const MH_REGISTERED_MEETINGS: &str = "sum by (instance) (mh_media_registered_meetings)";
pub const MC_MIGRATIONS_COMPLETED_HT: &str = r#"sum by (instance) (mc_media_handler_migrations_total{trigger="heartbeat_timeout",outcome="completed"})"#;
// Summed over gc_view (never pinned: GC's view of the killed MH is healthy or
// stale depending on timing) and trigger.
pub const GC_REPLACEMENTS_GRANTED: &str =
    r#"sum by (instance) (gc_mh_replacement_requests_total{outcome="granted"})"#;

pub async fn connected_cluster() -> ClusterConnection {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    cluster.check_ac_health().await.expect("AC must be running");
    cluster.check_gc_health().await.expect("GC must be running");
    cluster
}

/// The pinned value of `promql` on the pod at `pod_ip`, waiting only for the
/// series to be scraped. Every series read this way is zero-initialised at
/// process start, so ABSENCE is a presence failure, never a zero.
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

/// Wait for `promql` to rise above `baseline` on some instance.
pub async fn rose(prom: &PrometheusClient, promql: &str, baseline: &InstanceCounters, phase: &str) {
    let phase = phase.to_string();
    let q = promql.to_string();
    poll_until_any_instance_above(prom, promql, baseline, PINNED_METRIC_BOUND, POLL, |now| {
        format!(
            "{phase}: `{q}` did not rise within {PINNED_METRIC_BOUND:?}: before {}, now {}",
            format_instance_map(baseline),
            format_instance_map(now)
        )
    })
    .await;
}

/// A fleet-wide counter did NOT move from its settled `before`. Sound only
/// under the module's serialization. Presence first: every series read here is
/// zero-initialised at process start, so an empty `before` is a presence
/// failure, never a vacuous "unchanged".
pub async fn unchanged(
    prom: &PrometheusClient,
    promql: &str,
    before: &InstanceCounters,
    phase: &str,
) {
    assert!(
        !before.is_empty(),
        "{phase}: `{promql}` had no series before the leg (zero-initialised at start): a \
         presence failure, not a pass"
    );
    let now = prom.instance_counter_map(promql).await;
    #[expect(
        clippy::float_cmp,
        reason = "counter values of small integers are exact in f64"
    )]
    let moved: Vec<&String> = now
        .iter()
        .filter(|(k, v)| before.get(*k).map_or(**v != 0.0, |b| b != *v))
        .map(|(k, _)| k)
        .collect();
    assert!(
        moved.is_empty(),
        "{phase}: `{promql}` moved on {moved:?}: before {}, now {}",
        format_instance_map(before),
        format_instance_map(&now)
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
