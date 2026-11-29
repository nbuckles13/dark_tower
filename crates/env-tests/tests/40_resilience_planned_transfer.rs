//! Resilience tests, planned-transfer legs with and without a target (MC-F)
//! (ADR-0039 §4, §7, §9; R-3, R-39).
//!
//! Split from `40_resilience.rs` so each binary fits the Layer-7 per-binary
//! budget. The ISOLATION CONVENTION in that file's header applies here
//! unchanged: every test is `#[serial]`, every leg runs through `MhPool`
//! scaffolds and ends its own meeting inside the leg. The `40_` prefix keeps
//! all three resilience binaries adjacent and after 38.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 2

#![cfg(feature = "resilience")]

use std::sync::Arc;

use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::mc_session::JoinDeclaration;
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{mc_planned_transfer_margin, planned_cutover_ceiling};
use env_tests::fixtures::mh_address::assert_addresses_unique;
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
// EVIDENCE. Only what the leg's own clients observe: each participant's own
// MediaHandlerSet history (refs, never urls, for the order), its
// StreamAssignments, frames on a named transport, and a dial with the token it
// was handed. No log line is read and NO Prometheus counter is waited on or
// asserted on. The only metric read is MC's config-published transfer margin.
//
// NOT CLAIMED HERE — MC's and GC's own record of the transfer has no form a
// client can observe, and is asserted in-process instead, in
// `crates/mc-service/tests/planned_transfer_integration.rs`:
// - the transfer's ONE terminal is `completed` onto the grant, the drained
//   handler's removal is `planned_transfer`, and nothing is declared lost:
//   `make_before_break_adds_y_waits_for_connected_then_drops_x_then_ends_it`
//   (and `assert_no_crash_declaration`, run by its transfer scenarios);
// - with no grant the terminal is `completed` onto the survivor:
//   `all_on_a_survivor_completes_on_no_grant_but_waits_for_a_coming_grant`;
// - a transfer that does not finish is `timed_out`, once:
//   `a_straggler_is_cut_over_at_the_deadline_and_counted_timed_out`;
// - no observation on the required loss metric or the loss detection
//   histogram:
//   `handler_loss_metric_integration.rs::a_planned_transfer_never_observes_while_a_crash_in_the_same_rig_does`;
// - MC's acquisition attempt ending `no_capacity` (and being retried):
//   `handler_replacement_integration.rs::not_owner_and_invalid_request_are_not_retried_but_no_capacity_is`;
// - GC's answer by trigger and outcome (`planned_transfer` granted;
//   RESOURCE_EXHAUSTED when every candidate is excluded; a draining handler is
//   never granted): `crates/gc-service/tests/mh_replacement_tests.rs`
//   (`invalid_request_arms_and_trigger_labels`, `exclusion_table`,
//   `draining_handler_is_never_granted`).

/// R-3 (MC side), R-39: planned transfer WITH a target. `mh up` (the run-owned
/// X) carries a two-handler meeting {X, S}, then `mh drain` X. GC grants a new
/// handler Y (the free baseline MH or any other; identified by ref, never url).
/// Per participant: a set naming BOTH X and Y comes before X leaves
/// (make-before-break, the inverse of the crash leg's order), the participant
/// dials Y with the token it was given, and the final set is {S, Y}. Media
/// between the pair resumes off X. No session is shed: both participants stay in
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
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let margin = mc_planned_transfer_margin(&prom).await;

    let slot = pool.up_selectable(&cluster).await;
    let owned = slot.address.clone();
    let k = slot.slot;
    let grace = blocking(move || slot_termination_grace(k)).await;
    let cutover =
        planned_cutover_ceiling(grace, margin, VIEW_MARGIN).unwrap_or_else(|e| panic!("{e}"));
    let attempts = live_placement_attempts(&pool).await;

    let (a, meeting) = place_on_owned(
        &cluster,
        &prom,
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

    let pre: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("PLANNED pre-drain", p, &owned))
        .collect();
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

    assert_addresses_unique(&cluster).await;
    drop(sessions);
    leave_and_await_ended("PLANNED END", &cluster, &prom, ps).await;
}

/// R-3 (MC side), R-39: planned transfer WITHOUT a target (ADR-0039 §4 survivor
/// path; test-gates "Kind gap" arm b). The pool is exactly the B baseline MHs
/// and EVERY one of them is in the meeting's set, so when one drains GC has
/// nothing to grant (RESOURCE_EXHAUSTED). The participants move to the
/// survivor and nothing is shed.
///
/// This is the ONE leg that drains a BASELINE MH (`mh.sh drain <k> --owner
/// baseline`, never `--force`): `MhPool::run_baseline_drain_leg` restores the
/// pool to B on every exit path (contract §8 MC-F amendment).
///
/// NON-VACUITY ("no target"), as the participants see it: no set any
/// participant received ever named a ref outside its pre-drain set, and the
/// final set is exactly the survivors — GC granted this meeting nothing MC
/// put in front of a client. (A grant MC received and DISCARDED is not
/// client-visible; that path is `planned_transfer_integration.rs::an_unusable_grant_counts_as_no_grant_and_unlocks_the_survivor`.)
/// The pair first reaches ONLY the drained handler (frames proven there), so
/// the edges must move.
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
        &cluster,
        &prom,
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

    drop(sessions);
    leave_and_await_ended("NO-TARGET END", &cluster, &prom, ps).await;
    // The baseline restore runs in the scaffold (every exit path), and the
    // R-28 address invariant after it: the baseline is short until then.
}
