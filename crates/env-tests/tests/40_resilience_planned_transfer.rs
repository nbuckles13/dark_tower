//! Resilience tests, planned-transfer legs with and without a target (MC-F)
//! (ADR-0039 §4, §7, §9; R-3, R-39).
//!
//! Split from `40_resilience.rs` so each binary fits the Layer-7 per-binary
//! budget. The ISOLATION CONVENTION in that file's header applies here
//! unchanged: every test is `#[serial]`, every leg runs through `MhPool`
//! scaffolds and ends its own meeting inside the leg. The `40_` prefix keeps
//! all three resilience binaries adjacent and after 39.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 2

#![cfg(feature = "resilience")]

use std::sync::Arc;

use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::loki::{
    require_loki, since_now_ns, Entry, HandlerScope, MeetingScope, Token, GC_OUTCOME_GRANTED,
    GC_OUTCOME_NO_CAPACITY, MC_HANDLER_REGISTERED, MC_HANDLER_REMOVED, MC_OUTCOME_COMPLETED,
    MC_OUTCOME_NO_CAPACITY, MC_PLANNED_TRANSFER_ENDED, MC_REPLACEMENT_ATTEMPT_ENDED,
    MC_REPLACEMENT_GRANTED, MC_TARGET_GRANT, MC_TARGET_SURVIVOR, TRIGGER_PLANNED_TRANSFER,
};
use env_tests::fixtures::mc_session::JoinDeclaration;
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{mc_planned_transfer_margin, planned_cutover_ceiling};
use env_tests::fixtures::mh_address::{assert_addresses_unique, live_handler_id};
use env_tests::fixtures::mh_pool::{
    slot_for_address, slot_termination_grace, MhPool, SlotEntry, BASELINE_OWNER,
};
use env_tests::fixtures::owned_placement::{live_placement_attempts, place_on_owned};
use env_tests::fixtures::participant::{reach, settle_window, HandlerSetView, VIEW_MARGIN};
use env_tests::fixtures::{AuthClient, GcClient, PrometheusClient};
use serial_test::serial;

use env_tests::fixtures::resilience_legs::*;

// ============================================================================
// MC-F: planned transfer (make-before-break on a draining handler)
// ============================================================================
//
// Both legs follow the module isolation convention (`#[serial]`, a `MhPool`
// scaffold, the address invariant after the leg, the meeting ended INSIDE the
// leg). The drain is `mh.sh drain --no-wait` (SIGTERM delivered), so the leg
// observes MC moving the meeting WHILE the handler drains.
//
// TIMING. One failure-only ceiling, `planned_cutover_ceiling`: the drained
// pod's live terminationGracePeriodSeconds minus MC's published
// `MC_PLANNED_TRANSFER_MARGIN_MS` gauge, plus the view margin. MC must have cut
// over by then whatever happened, so every wait for a set uses it.
//
// EVIDENCE. Per entity only: each participant's own MediaHandlerSet history
// (refs, never urls, for the order), its StreamAssignments and frames on a
// named transport, and Loki lines scoped to the test's own meeting id or to
// the handler id of the MH it drains (`fixtures::loki`; each line pinned to
// its emitter). NO Prometheus counter is waited on or asserted on: a counter
// is process-wide, so it is not evidence about this meeting. The only metric
// read is MC's config-published transfer margin.
//
// MC'S RECORD OF THE TRANSFER (`PlannedLogs::completed`), for THIS meeting:
// - `Planned handler transfer ended` naming the drained handler is the
//   transfer's ONE terminal: `completed` (never `timed_out`), onto the
//   expected target (`grant` / `survivor`);
// - `Media handler removed from the meeting` naming the drained handler has
//   trigger `planned_transfer`;
// - and, read only AFTER the meeting-end proof (later lines of the same MC
//   pod, so the absence is bounded by lines that did arrive): the meeting has
//   exactly that one transfer terminal and exactly that one removal. So
//   nothing of THIS meeting was declared lost (no heartbeat_timeout /
//   apply_lag removal) and the transfer did not also time out.
//
// NOT CLAIMED HERE (no per-meeting form; proven in-process instead, in
// `crates/mc-service/tests/`): a planned transfer produces NO observation on
// the required loss metric and none on the loss detection histogram, and the
// handler-level first declaration is counted under `planned_transfer` —
// `handler_loss_metric_integration.rs::a_planned_transfer_never_observes_while_a_crash_in_the_same_rig_does`
// and `planned_transfer_integration.rs` (`assert_no_crash_declaration`, run
// by its transfer scenarios).

/// R-3 (MC side), R-39: planned transfer WITH a target. `mh up` (the run-owned
/// X) carries a two-handler meeting {X, S}, then `mh drain` X. GC grants a new
/// handler Y (the free baseline MH or any other; identified by ref, never url).
/// Per participant: a set naming BOTH X and Y comes before X leaves
/// (make-before-break, the inverse of the crash leg's order), the participant
/// dials Y with the token it was given, and the final set is {S, Y}. Media
/// between the pair resumes off X. MC logged the meeting's transfer
/// `completed` onto the grant (its one terminal, so not `timed_out`) and X's
/// removal as `planned_transfer` (the meeting's only removal, so nothing of
/// it was declared lost); GC logged a planned grant for X. No session is shed: both participants stay in
/// the meeting, neither is announced LEFT, and their signalling and media
/// stay live.
///
/// NON-VACUITY: as in the crash leg, A and B first reach ONLY X, so the pair's
/// edges are on X (frames proven there); only then do they reach S. MC must
/// therefore move the edges. Before Y is Active only Y is a target (ADR-0039
/// §4: survivors become the target only on a no-grant answer), so S already
/// carrying everyone does NOT let MC drop X early; a regression to "S covers
/// everyone" fails the make-before-break assertion.
#[tokio::test]
#[serial]
async fn mc_f_planned_transfer_adds_the_grant_before_dropping_the_draining_handler() {
    MhPool::run_leg(|pool, prom_url| async move { planned_with_target_leg(pool, &prom_url).await })
        .await;
}

async fn planned_with_target_leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    // The leg's evidence is Loki lines: fail now without Loki.
    let loki = require_loki(&cluster).await;
    let since_ns = since_now_ns();
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let margin = mc_planned_transfer_margin(&prom).await;

    let slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
    // The id the run-owned MH registered with (read before it is drained).
    let drained_id = live_handler_id(&cluster, &slot.pod).await;
    let k = slot.slot;
    let grace = blocking(move || slot_termination_grace(k)).await;
    let cutover =
        planned_cutover_ceiling(grace, margin, VIEW_MARGIN).unwrap_or_else(|e| panic!("{e}"));
    let attempts = live_placement_attempts(&pool).await;

    let (a, meeting) = place_on_owned(
        &auth,
        &gc,
        "MC-F planned with target",
        2,
        "A",
        &owned,
        Some(2),
        attempts,
    )
    .await;
    eprintln!(
        "40/planned: meeting placed on run-owned slot {k} ({owned}) after {} of {attempts} attempts",
        meeting.attempts
    );
    let b = meeting.join(1, "B", &JoinDeclaration::default()).await;
    let mut ps = vec![a, b];
    assert_eq!(
        ps[1].offered(),
        ps[0].offered(),
        "PLANNED: both participants are offered the meeting's one set"
    );
    let survivor = ps[0]
        .offered()
        .into_iter()
        .find(|u| *u != owned)
        .expect("placement_hit guarantees exactly one other member");
    let ids = [ps[0].sender_id(), ps[1].sender_id()];

    // The pair's edges on X (frames proven there), then everyone on S too.
    let mut sessions = pin_pair_on("PLANNED pre-drain", &mut ps, ids, &owned, view_bound).await;
    for (p, mine) in ps.iter().zip(sessions.iter_mut()) {
        mine.insert(
            survivor.clone(),
            reach("PLANNED survivor", p, &survivor).await,
        );
    }

    let logs = PlannedLogs {
        meeting: MeetingScope {
            cluster: &cluster,
            loki: loki.clone(),
            meeting_id: ps[0].gc.meeting_id,
            since_ns,
        },
        drained_id: drained_id.clone(),
    };
    let pre: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("PLANNED pre-drain", p, &owned))
        .collect();
    // POSITIVE ARM of the no-target leg's id source: MC's per-meeting record
    // of the member behind X's ref names the id X's own process started with.
    assert_eq!(
        handler_id_of_ref("PLANNED", &logs.meeting, pre[0].dead_ref).await,
        drained_id,
        "PLANNED (handler-id-source): MC's `{}` line for the run-owned MH's ref {} must name \
         the id that MH's process logged at startup",
        MC_HANDLER_REGISTERED.message,
        pre[0].dead_ref
    );

    // DRAIN (SIGTERM delivered; X keeps forwarding while MC moves the meeting).
    blocking(move || slot.drain_no_wait()).await;

    // MAKE: each participant's set gains the grant Y while X is still in it;
    // the participant dials Y at once (MC waits for MH-reported Connected).
    let mut new_refs = Vec::new();
    for ((p, pre), mine) in ps.iter_mut().zip(&pre).zip(sessions.iter_mut()) {
        let pre_refs = pre.refs.clone();
        p.await_handler_set("PLANNED make (grant added)", cutover, move |s| {
            s.current()
                .is_some_and(|v| v.refs().iter().any(|r| !pre_refs.contains(r)))
        })
        .await;
        let new_ref = p
            .sets
            .current()
            .expect("awaited above")
            .refs()
            .into_iter()
            .find(|r| !pre.refs.contains(r))
            .expect("awaited above");
        assert!(
            p.sets.dial_token(new_ref).is_some(),
            "PLANNED make: {}'s entry for the grant carries no media_dial token",
            p.label
        );
        let url = p.sets.url_of(new_ref);
        assert_ne!(
            url, owned,
            "PLANNED make: GC granted the draining handler's address back (a draining MH is \
             never granted)"
        );
        mine.insert(url.clone(), reach("PLANNED dial the grant", p, &url).await);
        new_refs.push(new_ref);
    }
    assert_eq!(
        ps[0].sets.url_of(new_refs[0]),
        ps[1].sets.url_of(new_refs[1]),
        "PLANNED make: both participants were given the same grant"
    );

    // BREAK: X leaves each set AFTER the grant was added, and the final set is
    // the pre-drain set with X swapped for Y.
    for ((p, pre), new_ref) in ps.iter_mut().zip(&pre).zip(&new_refs) {
        let dead = pre.dead_ref;
        p.await_handler_set(
            "PLANNED break (draining handler removed)",
            cutover,
            move |s| s.current().is_some_and(|v| !v.refs().contains(&dead)),
        )
        .await;
        assert_make_before_break("PLANNED", p, pre.dead_ref, *new_ref);
        let mut want: Vec<u32> = pre
            .refs
            .iter()
            .copied()
            .filter(|r| *r != pre.dead_ref)
            .chain([*new_ref])
            .collect();
        want.sort_unstable();
        assert_eq!(
            p.sets.current().expect("awaited above").refs(),
            want,
            "PLANNED final set: {} must hold the survivor and the grant, at the pre-drain size",
            p.label
        );
    }

    let dead = [pre[0].dead_ref, pre[1].dead_ref];
    assert_pair_heard_off("PLANNED moved", &mut ps, ids, dead, &sessions, view_bound).await;
    assert_not_shed("PLANNED", &ps);

    let ended = logs.completed("PLANNED", MC_TARGET_GRANT).await;
    assert!(
        ended
            .field("new_handler_id")
            .is_some_and(|id| !id.is_empty() && id != drained_id),
        "PLANNED (completed-onto-grant): the transfer's terminal must name the grant it moved \
         the meeting to: {}",
        ended.json
    );
    // POSITIVE ARM of the no-target leg's "GC granted this meeting nothing":
    // here GC did grant, and MC logged the grant for THIS meeting, naming the
    // same handler the transfer's terminal names.
    let granted = logs
        .meeting
        .await_entry(
            MC_REPLACEMENT_GRANTED,
            log_ingest(),
            LOG_POLL,
            "PLANNED (grant-not-logged)",
            |es| {
                es.iter()
                    .position(|e| e.field("old_handler_id") == Some(drained_id.as_str()))
            },
        )
        .await;
    assert!(
        granted.is("trigger", TRIGGER_PLANNED_TRANSFER)
            && granted.field("new_handler_id") == ended.field("new_handler_id"),
        "PLANNED (grant-logged): MC's grant line must be the planned grant the transfer ended \
         on ({:?}): {}",
        ended.field("new_handler_id"),
        granted.json
    );
    // GC's own answer, keyed by the handler it was asked to replace (the
    // run-owned X): a planned grant.
    let drained_logs = HandlerScope::of(&cluster, &loki, &drained_id, since_ns);
    await_gc_answer(
        "PLANNED",
        &drained_logs,
        TRIGGER_PLANNED_TRANSFER,
        GC_OUTCOME_GRANTED,
    )
    .await;

    assert_addresses_unique(&cluster).await;
    drop(sessions);
    leave_and_await_ended("PLANNED END", &cluster, &prom, ps, meeting.missed).await;
    logs.nothing_else("PLANNED").await;
}

/// R-3 (MC side), R-39: planned transfer WITHOUT a target (ADR-0039 §4 survivor
/// path; test-gates "Kind gap" arm b). The pool is exactly the B baseline MHs
/// and EVERY one of them is in the meeting's set, so when one drains GC has
/// nothing to grant (RESOURCE_EXHAUSTED). The participants move to the
/// survivor, MC logs the meeting's transfer `completed` onto the survivor (its
/// one terminal, so not `timed_out`), and nothing is shed.
///
/// This is the ONE leg that drains a BASELINE MH (`mh.sh drain <k> --owner
/// baseline`, never `--force`): `MhPool::run_baseline_drain_leg` restores the
/// pool to B on every exit path (contract §8 MC-F amendment).
///
/// NON-VACUITY: GC's answer AS THIS MEETING RECEIVED IT is the primary proof
/// of "no target": MC logged an acquisition attempt of the meeting ending
/// `no_capacity` for the drained handler, and — read after the meeting-end
/// proof — MC logged NO grant for the meeting: no `Media handler replacement
/// granted` line and no attempt line naming a `new_handler_id` (a grant MC
/// kept logs the first, a grant MC discarded the second; positive arm: the
/// with-target leg awaits the grant line). GC's own line for the drained
/// handler says `no_capacity` too. Backed by: no set any
/// participant received ever named a ref outside its pre-drain set. The pair
/// first reaches ONLY the drained handler (frames proven there), so the edges
/// must move.
///
/// The drained handler's id comes from MC's own line for THIS meeting (the
/// member behind the ref the participants hold; `handler_id_of_ref`):
/// per-meeting evidence of WHICH handler the meeting is on, where the pod's
/// startup line would only say which process a pod runs.
///
/// GC's line is keyed by the replaced handler, and here that is a BASELINE MH
/// (which any earlier meeting may also have been placed on), so "GC granted
/// nothing" is claimed over the MEETING's scope (MC's lines), never as "no
/// `granted` line for that handler".
#[tokio::test]
#[serial]
async fn mc_f_planned_transfer_without_a_grant_moves_the_meeting_to_the_survivor() {
    MhPool::run_baseline_drain_leg(|pool, prom_url| async move {
        planned_without_target_leg(pool, &prom_url).await;
    })
    .await;
}

async fn planned_without_target_leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    // The leg's evidence is Loki lines: fail now without Loki.
    let loki = require_loki(&cluster).await;
    let since_ns = since_now_ns();
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let margin = mc_planned_transfer_margin(&prom).await;

    let snapshot = {
        let p = Arc::clone(&pool);
        blocking(move || p.snapshot()).await
    };
    let serving: Vec<SlotEntry> = snapshot.serving().into_iter().cloned().collect();
    assert!(
        !serving.is_empty()
            && serving
                .iter()
                .all(|s| s.owner.as_deref() == Some(BASELINE_OWNER)),
        "PRECONDITION (planned-no-target-pool): the leg starts on the baseline pool only; \
         serving {:?}",
        serving
            .iter()
            .map(|s| (s.slot, &s.owner))
            .collect::<Vec<_>>()
    );
    let attempts = live_placement_attempts(&pool).await;

    let (a, meeting) = place_on_owned(
        &auth,
        &gc,
        "MC-F planned without target",
        2,
        "A",
        &serving[0].address,
        None,
        attempts,
    )
    .await;
    let set = a.offered();
    // PRECONDITION: every serving MH is a member (so GC has no non-member to
    // grant), and a survivor exists. Read from the artifact, no literals.
    let outside: Vec<u32> = serving
        .iter()
        .filter(|s| !set.contains(&s.address))
        .map(|s| s.slot)
        .collect();
    assert!(
        outside.is_empty(),
        "PRECONDITION (planned-no-target-capacity): the meeting's set {set:?} leaves serving MH \
         slot(s) {outside:?} out (B = {}), so GC could grant one and this leg would silently be \
         the with-target leg. Needs B <= GC_MH_INITIAL_HANDLERS_PER_MEETING",
        snapshot.baseline
    );
    assert!(
        set.len() >= 2,
        "PRECONDITION (planned-no-target-survivor): the meeting's set {set:?} has no survivor"
    );
    let drained_url = set.last().expect("len >= 2").clone();
    let drained = slot_for_address(&snapshot, &drained_url)
        .unwrap_or_else(|e| panic!("PRECONDITION (planned-no-target-slot): {e}"));
    let drained_slot = drained.slot;
    let survivors: Vec<String> = set.iter().filter(|u| **u != drained_url).cloned().collect();
    let grace = blocking(move || slot_termination_grace(drained_slot)).await;
    let cutover =
        planned_cutover_ceiling(grace, margin, VIEW_MARGIN).unwrap_or_else(|e| panic!("{e}"));

    let b = meeting.join(1, "B", &JoinDeclaration::default()).await;
    let mut ps = vec![a, b];
    assert_eq!(
        ps[1].offered(),
        ps[0].offered(),
        "NO-TARGET: both participants are offered the meeting's one set"
    );
    let ids = [ps[0].sender_id(), ps[1].sender_id()];
    let mut sessions = pin_pair_on(
        "NO-TARGET pre-drain",
        &mut ps,
        ids,
        &drained_url,
        view_bound,
    )
    .await;
    for (p, mine) in ps.iter().zip(sessions.iter_mut()) {
        for url in &survivors {
            mine.insert(url.clone(), reach("NO-TARGET survivor", p, url).await);
        }
    }

    let pre: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("NO-TARGET pre-drain", p, &drained_url))
        .collect();
    let meeting_logs = MeetingScope {
        cluster: &cluster,
        loki: loki.clone(),
        meeting_id: ps[0].gc.meeting_id,
        since_ns,
    };
    // The id the drained BASELINE MH is in this meeting under: MC's own
    // per-meeting record for the ref A holds for it (read before the drain).
    // Per-meeting evidence; the pod's startup line names a process, not this
    // meeting's member.
    let drained_id = handler_id_of_ref("NO-TARGET", &meeting_logs, pre[0].dead_ref).await;
    let logs = PlannedLogs {
        meeting: meeting_logs,
        drained_id: drained_id.clone(),
    };

    {
        let p = Arc::clone(&pool);
        blocking(move || p.drain_baseline_no_wait(drained_slot)).await;
    }

    // REMOVAL onto the survivor(s): each set becomes exactly the survivors,
    // and no set ever named a handler outside the pre-drain set.
    let mut want_urls = survivors.clone();
    want_urls.sort();
    for (p, pre) in ps.iter_mut().zip(&pre) {
        let want = want_urls.clone();
        p.await_handler_set("NO-TARGET removal", cutover, move |s| {
            s.current().is_some_and(|v| v.urls() == want)
        })
        .await;
        let foreign: Vec<u32> = p
            .sets
            .history()
            .iter()
            .flat_map(HandlerSetView::refs)
            .filter(|r| !pre.refs.contains(r))
            .collect();
        assert!(
            foreign.is_empty(),
            "NO-TARGET (no-grant): {} received a set naming handler ref(s) {foreign:?} outside \
             its pre-drain set {:?}: GC granted a handler this leg built to have none",
            p.label,
            pre.refs
        );
    }

    let dead = [pre[0].dead_ref, pre[1].dead_ref];
    assert_pair_heard_off("NO-TARGET moved", &mut ps, ids, dead, &sessions, view_bound).await;
    assert_not_shed("NO-TARGET", &ps);

    logs.completed("NO-TARGET", MC_TARGET_SURVIVOR).await;
    // GC's answer as THIS meeting received it: an acquisition attempt for
    // the drained handler ended no_capacity (RESOURCE_EXHAUSTED).
    logs.meeting
        .await_entry(
            MC_REPLACEMENT_ATTEMPT_ENDED,
            log_ingest(),
            LOG_POLL,
            "NO-TARGET (gc-no-capacity)",
            |es| {
                es.iter().position(|e| {
                    e.field("old_handler_id") == Some(drained_id.as_str())
                        && e.is("trigger", TRIGGER_PLANNED_TRANSFER)
                        && e.is("outcome", MC_OUTCOME_NO_CAPACITY)
                })
            },
        )
        .await;
    // GC's own classification of a planned acquisition replacing that handler.
    let drained_logs = HandlerScope::of(&cluster, &loki, &drained_id, since_ns);
    await_gc_answer(
        "NO-TARGET",
        &drained_logs,
        TRIGGER_PLANNED_TRANSFER,
        GC_OUTCOME_NO_CAPACITY,
    )
    .await;

    drop(sessions);
    leave_and_await_ended("NO-TARGET END", &cluster, &prom, ps, meeting.missed).await;
    logs.nothing_else("NO-TARGET").await;
    // ABSENCE (same control: read after the meeting-end proof, later lines
    // of the same MC pod): GC granted THIS meeting nothing. Every grant MC
    // receives takes exactly one of two paths in `handle_acquire_result`
    // (`crates/mc-service/src/actors/meeting/replacement.rs`), each with its
    // own line for the meeting:
    // - MC adds it to the set: `Media handler replacement granted;
    //   registering it` (a PLANNED grant going Active logs no attempt line,
    //   so `outcome=completed` could never witness it);
    // - MC discards it (superseded, excluded, add refused): an attempt line
    //   naming the grant as `new_handler_id`.
    // Positive arm: the with-target leg awaits the grant line.
    let granted = logs.meeting.entries(MC_REPLACEMENT_GRANTED).await;
    assert!(
        granted.is_empty(),
        "NO-TARGET (gc-granted): GC granted this meeting a handler in a leg built to have no \
         capacity: {:?}",
        fields_of(&granted)
    );
    let attempts = logs.meeting.entries(MC_REPLACEMENT_ATTEMPT_ENDED).await;
    let named: Vec<&Entry> = attempts
        .iter()
        .filter(|e| e.field("new_handler_id").is_none_or(|id| !id.is_empty()))
        .collect();
    assert!(
        named.is_empty(),
        "NO-TARGET (gc-granted-discarded): an acquisition attempt of this meeting names a \
         granted handler (or carries no `new_handler_id` at all) in a leg built to have no \
         capacity: {:?}",
        fields_of(&attempts)
    );
    // The baseline restore runs in the scaffold (every exit path), and the
    // R-28 address invariant after it: the baseline is short until then.
}

/// THIS meeting's MC log evidence for one planned transfer of `drained_id`.
struct PlannedLogs<'a> {
    meeting: MeetingScope<'a>,
    drained_id: String,
}

impl PlannedLogs<'_> {
    /// MC's side of a COMPLETED planned transfer, for THIS meeting: the
    /// transfer of the drained handler ended `completed` onto `target`, and
    /// the handler's removal was declared `planned_transfer`. Returns the
    /// terminal line.
    async fn completed(&self, phase: &str, target: Token) -> Entry {
        let drained = self.drained_id.as_str();
        let ended = self
            .meeting
            .await_entry(
                MC_PLANNED_TRANSFER_ENDED,
                log_ingest(),
                LOG_POLL,
                &format!("{phase} (transfer-end-not-logged)"),
                |es| {
                    es.iter()
                        .position(|e| e.field("old_handler_id") == Some(drained))
                },
            )
            .await;
        assert!(
            ended.is("outcome", MC_OUTCOME_COMPLETED) && ended.is("target", target),
            "{phase} (completed): the planned transfer of {drained} must end `{}` onto `{}` \
             (not timed_out, not abandoned): {}",
            MC_OUTCOME_COMPLETED.value,
            target.value,
            ended.json
        );
        await_removed(phase, &self.meeting, drained, TRIGGER_PLANNED_TRANSFER).await;
        ended
    }

    /// ABSENCE, read only after the caller's meeting-end proof (later lines
    /// of the same MC pod did arrive): the meeting has exactly ONE transfer
    /// terminal and exactly ONE removal, both the drained handler's. So the
    /// transfer did not also time out or abandon, and no handler of THIS
    /// meeting was declared lost (heartbeat_timeout / apply_lag).
    async fn nothing_else(&self, phase: &str) {
        for (line, field, what) in [
            (MC_PLANNED_TRANSFER_ENDED, "old_handler_id", "transfer-once"),
            (MC_HANDLER_REMOVED, "handler_id", "no-loss-declaration"),
        ] {
            let all = self.meeting.entries(line).await;
            assert!(
                all.len() == 1 && with_field(&all, field, &self.drained_id).len() == 1,
                "{phase} ({what}): meeting {} must have exactly one `{}` line, naming the \
                 drained handler {}: {:?}",
                self.meeting.meeting_id,
                line.message,
                self.drained_id,
                fields_of(&all)
            );
        }
    }
}
