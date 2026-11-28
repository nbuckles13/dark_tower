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

use env_tests::fixtures::gc_fleet::live_gc_pods;
use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::loki::require_loki;
use env_tests::fixtures::mc_session::JoinDeclaration;
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{
    mc_planned_transfer_margin, planned_cutover_ceiling, settled_baseline, sum_over_pods,
    InstanceCounters, BASELINE_SETTLE_BOUND, PINNED_METRIC_BOUND,
};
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
// EVIDENCE. Per entity: each participant's own MediaHandlerSet history (refs,
// never urls, for the order), its StreamAssignments and frames on a named
// transport. Fleet-wide MC/GC counters are read as "rose" (supporting
// evidence) or as "unchanged" for the negatives, which is sound only because
// every pool-mutating leg is serialized (module doc).
//
// LOSS METRIC (R-33; story 4 MC-E). A planned transfer produces NO
// observation on the required loss metric: `mc_media_handler_loss_clients_total`
// (zero-initialised, so "unchanged" has a presence check, and it moves on
// every observation with anyone MH-connected — A and B are) does not move
// across either planned leg. Its positive arm is the crash leg above, where
// the same series rises. Supporting evidence, kept because it also pins the
// snapshot SITE: no heartbeat_timeout / apply_lag declaration and no
// detection observation for those triggers. (The ratio histogram's `_count`
// is not read with `unchanged`: the crash leg reads it as "rose".) The
// handler-level `first_declarations_total{trigger="planned_transfer"}` rises.

const MC_PLANNED_COMPLETED: &str = r#"sum by (instance) (mc_media_handler_migrations_total{trigger="planned_transfer",outcome="completed"})"#;
const MC_PLANNED_TIMED_OUT: &str = r#"sum by (instance) (mc_media_handler_migrations_total{trigger="planned_transfer",outcome="timed_out"})"#;
const MC_DECLARATIONS_PLANNED: &str =
    r#"sum by (instance) (mc_media_handler_declarations_total{trigger="planned_transfer"})"#;
const MC_DECLARATIONS_LOSS: &str = r#"sum by (instance) (mc_media_handler_declarations_total{trigger=~"heartbeat_timeout|apply_lag"})"#;
const MC_DETECTION_COUNT_LOSS: &str = r#"sum by (instance) (mc_media_handler_detection_seconds_count{trigger=~"heartbeat_timeout|apply_lag"})"#;
const MC_FIRST_DECLARATIONS_PLANNED: &str =
    r#"sum by (instance) (mc_media_handler_first_declarations_total{trigger="planned_transfer"})"#;
const GC_PLANNED_GRANTED: &str = r#"sum by (instance) (gc_mh_replacement_requests_total{trigger="planned_transfer",outcome="granted"})"#;
const GC_PLANNED_NO_CAPACITY: &str = r#"sum by (instance) (gc_mh_replacement_requests_total{trigger="planned_transfer",outcome="no_capacity"})"#;

/// R-3 (MC side), R-39: planned transfer WITH a target. `mh up` (the run-owned
/// X) carries a two-handler meeting {X, S}, then `mh drain` X. GC grants a new
/// handler Y (the free baseline MH or any other; identified by ref, never url).
/// Per participant: a set naming BOTH X and Y comes before X leaves
/// (make-before-break, the inverse of the crash leg's order), the participant
/// dials Y with the token it was given, and the final set is {S, Y}. Media
/// between the pair resumes off X. MC counted `completed` (not `timed_out`)
/// and a `planned_transfer` declaration, GC counted a planned grant, and
/// nothing was declared lost. No session is shed: both participants stay in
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
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let margin = mc_planned_transfer_margin(&prom).await;

    let slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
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

    let baselines = PlannedBaselines::take(&prom).await;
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

    baselines.completed(&prom, "PLANNED").await;
    rose(
        &prom,
        GC_PLANNED_GRANTED,
        &baselines.gc_granted_map,
        "PLANNED (gc-granted)",
    )
    .await;

    assert_addresses_unique().await;
    drop(sessions);
    leave_and_await_ended("PLANNED END", &cluster, &prom, ps, meeting.missed).await;
}

/// R-3 (MC side), R-39: planned transfer WITHOUT a target (ADR-0039 §4 survivor
/// path; test-gates "Kind gap" arm b). The pool is exactly the B baseline MHs
/// and EVERY one of them is in the meeting's set, so when one drains GC has
/// nothing to grant (RESOURCE_EXHAUSTED). The participants move to the
/// survivor, MC counts `completed` (not `timed_out`), and nothing is shed.
///
/// This is the ONE leg that drains a BASELINE MH (`mh.sh drain <k> --owner
/// baseline`, never `--force`): `MhPool::run_baseline_drain_leg` restores the
/// pool to B on every exit path (contract §8 MC-F amendment).
///
/// NON-VACUITY: GC's own answer is the primary proof of "no target":
/// `no_capacity{planned_transfer}` rose and `granted{planned_transfer}` did not,
/// across the serving GC replicas (positive arm: the with-target leg's
/// `granted` rises on the same series). Backed by: no set any participant
/// received ever named a ref outside its pre-drain set. The pair first reaches
/// ONLY the drained handler (frames proven there), so the edges must move.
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
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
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
    let drained_slot = slot_for_address(&snapshot, &drained_url)
        .unwrap_or_else(|e| panic!("PRECONDITION (planned-no-target-slot): {e}"))
        .slot;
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

    let baselines = PlannedBaselines::take(&prom).await;
    let gc_pods = live_gc_pods().await;
    let gc_names_before = gc_pods.names();
    let gc_sum = |map: &InstanceCounters, promql: &str| {
        sum_over_pods(map, &gc_pods.serving, promql, "NO-TARGET (gc-presence)")
    };
    let no_capacity_before = gc_sum(&baselines.gc_no_capacity_map, GC_PLANNED_NO_CAPACITY);
    let granted_before = gc_sum(&baselines.gc_granted_map, GC_PLANNED_GRANTED);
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

    baselines.completed(&prom, "NO-TARGET").await;
    // GC's own answer: no_capacity rose, granted did not (summed over the
    // serving replicas, the replica set unchanged so no counter reset).
    let deadline = std::time::Instant::now() + PINNED_METRIC_BOUND;
    let no_capacity_after = loop {
        let now = gc_sum(
            &prom.instance_counter_map(GC_PLANNED_NO_CAPACITY).await,
            GC_PLANNED_NO_CAPACITY,
        );
        if now - no_capacity_before >= 1.0 || std::time::Instant::now() > deadline {
            break now;
        }
        tokio::time::sleep(POLL).await;
    };
    assert!(
        no_capacity_after - no_capacity_before >= 1.0,
        "NO-TARGET (gc-no-capacity): GC must answer the planned acquisition RESOURCE_EXHAUSTED \
         at least once: before {no_capacity_before}, after {no_capacity_after}"
    );
    let granted_after = gc_sum(
        &prom.instance_counter_map(GC_PLANNED_GRANTED).await,
        GC_PLANNED_GRANTED,
    );
    #[expect(
        clippy::float_cmp,
        reason = "counter sums of small integers are exact in f64"
    )]
    let not_granted = granted_after == granted_before;
    assert!(
        not_granted,
        "NO-TARGET (gc-granted): GC granted a planned acquisition in a leg with no capacity: \
         before {granted_before}, after {granted_after}"
    );
    assert_eq!(
        live_gc_pods().await.names(),
        gc_names_before,
        "NO-TARGET (gc-replica-set-changed): the serving GC pods changed, so the per-replica \
         counters may have reset"
    );

    drop(sessions);
    leave_and_await_ended("NO-TARGET END", &cluster, &prom, ps, meeting.missed).await;
    // The baseline restore runs in the scaffold (every exit path), and the
    // R-28 address invariant after it: the baseline is short until then.
}

/// The settled pre-drain baselines both planned legs read.
struct PlannedBaselines {
    completed: InstanceCounters,
    timed_out: InstanceCounters,
    declarations: InstanceCounters,
    loss_declarations: InstanceCounters,
    loss_detections: InstanceCounters,
    loss_clients: InstanceCounters,
    first_declarations: InstanceCounters,
    gc_granted_map: InstanceCounters,
    gc_no_capacity_map: InstanceCounters,
}

impl PlannedBaselines {
    async fn take(prom: &PrometheusClient) -> Self {
        let settled = |q: &'static str, what: &'static str| {
            settled_baseline(prom, q, BASELINE_SETTLE_BOUND, what)
        };
        Self {
            completed: settled(
                MC_PLANNED_COMPLETED,
                "the completed planned transfer under test",
            )
            .await,
            timed_out: settled(
                MC_PLANNED_TIMED_OUT,
                "the planned timed_out that must not move",
            )
            .await,
            declarations: settled(
                MC_DECLARATIONS_PLANNED,
                "the planned declaration under test",
            )
            .await,
            loss_declarations: settled(
                MC_DECLARATIONS_LOSS,
                "the loss declarations that must not move",
            )
            .await,
            loss_detections: settled(
                MC_DETECTION_COUNT_LOSS,
                "the loss detections that must not move",
            )
            .await,
            loss_clients: settled(
                MC_LOSS_CLIENTS,
                "the loss-metric clients that must not move",
            )
            .await,
            first_declarations: settled(
                MC_FIRST_DECLARATIONS_PLANNED,
                "the planned first declaration under test",
            )
            .await,
            gc_granted_map: settled(GC_PLANNED_GRANTED, "GC's planned grants").await,
            gc_no_capacity_map: settled(GC_PLANNED_NO_CAPACITY, "GC's planned no_capacity").await,
        }
    }

    /// MC's side of a COMPLETED planned transfer: `completed`, the planned
    /// declaration and the planned first declaration rose; `timed_out` did
    /// not move (the make phase finished before the cutover); the required
    /// loss metric observed nothing and nothing was declared lost (see the
    /// section doc).
    async fn completed(&self, prom: &PrometheusClient, phase: &str) {
        rose(
            prom,
            MC_PLANNED_COMPLETED,
            &self.completed,
            &format!("{phase} (completed)"),
        )
        .await;
        rose(
            prom,
            MC_DECLARATIONS_PLANNED,
            &self.declarations,
            &format!("{phase} (planned-declaration)"),
        )
        .await;
        unchanged(
            prom,
            MC_PLANNED_TIMED_OUT,
            &self.timed_out,
            &format!("{phase} (timed-out)"),
        )
        .await;
        rose(
            prom,
            MC_FIRST_DECLARATIONS_PLANNED,
            &self.first_declarations,
            &format!("{phase} (planned-first-declaration)"),
        )
        .await;
        unchanged(
            prom,
            MC_LOSS_CLIENTS,
            &self.loss_clients,
            &format!("{phase} (no-loss-observation)"),
        )
        .await;
        unchanged(
            prom,
            MC_DECLARATIONS_LOSS,
            &self.loss_declarations,
            &format!("{phase} (no-loss-declaration)"),
        )
        .await;
        unchanged(
            prom,
            MC_DETECTION_COUNT_LOSS,
            &self.loss_detections,
            &format!("{phase} (no-loss-detection)"),
        )
        .await;
    }
}
