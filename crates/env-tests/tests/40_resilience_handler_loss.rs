//! Resilience tests, handler-loss legs: crash with replacement (MC-B2
//! survivor arm extended by MC-C), zombie (MC-B2) and the stranded pair (MC-C)
//! (ADR-0039 §2, §3, §4, §6; R-1, R-2, R-4, R-6, R-10).
//!
//! Split from `40_resilience.rs` so each binary fits the Layer-7 per-binary
//! budget. The ISOLATION CONVENTION in that file's header applies here
//! unchanged: every test is `#[serial]`, every leg runs through `MhPool`
//! scaffolds on run-owned MHs and ends its own meeting inside the leg. The
//! `40_` prefix keeps all three resilience binaries adjacent and after 39.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 2

#![cfg(feature = "resilience")]

use std::sync::Arc;
use std::time::Duration;

use env_tests::fixtures::gc_fleet::live_gc_pods;
use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::loki::require_loki;
use env_tests::fixtures::mc_session::JoinDeclaration;
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{
    format_instance_map, heartbeat_interval_of, mc_heartbeat_deadline, mc_replacement_retry_budget,
    poll_until_pinned_instance, settled_baseline, sum_over_pods, BASELINE_SETTLE_BOUND,
    MH_OWNER_SILENCE_TIMEOUT_GAUGE, PINNED_METRIC_BOUND,
};
use env_tests::fixtures::mh_address::assert_addresses_unique;
use env_tests::fixtures::mh_pool::MhPool;
use env_tests::fixtures::owned_placement::{live_placement_attempts, place_on_owned};
use env_tests::fixtures::participant::{reach, settle_window, VIEW_MARGIN};
use env_tests::fixtures::{AuthClient, GcClient, PrometheusClient};
use serial_test::serial;

use env_tests::fixtures::resilience_legs::*;

// ============================================================================
// MC-B2: handler detection and removal (crash-to-survivor, zombie)
// ============================================================================
//
// Both legs follow the module isolation convention: `#[serial]`, through
// `MhPool::run_leg`, signalling only a RUN-OWNED MH that a meeting was placed
// on by the bounded, derived search in `fixtures::owned_placement` (GC
// placement is weighted-random and `mh.sh signal` is owner-gated).
//
// TIMING. Every wait derives from MC's published heartbeat deadline N
// (`mc_media_handler_heartbeat_deadline_seconds`) and interval N/3, MC's
// connect settle window, the injector's live liveness budget, or a shared
// failure-only bound. Each is a ceiling spent only on failure, never a latency
// target, and nothing sleeps to gate an assertion.
//
// EVIDENCE. Per entity wherever one exists: the participant's own
// MediaHandlerSet and StreamAssignments, frames on a named transport, and MH
// counters pinned to the owned pod's IP. MC's declaration counters are
// fleet-wide and are read only as "rose" (supporting evidence). The
// per-meeting proof is the set the participant received.

/// R-1 (survivor arm AND replacement), R-4, R-6, R-39: kill the run-owned MH
/// carrying a two-handler meeting's media. MC declares it dead
/// (heartbeat_timeout), removes it from the set, and re-places the pair's
/// edges onto the SURVIVOR, where media resumes — without waiting on GC. GC
/// counts the in-place restart's registration as superseded{match=both}
/// exactly once, and no load report from an unknown handler.
///
/// REPLACEMENT (story 4 MC-C, crash = break-before-make): MC then asks GC for
/// a replacement. Per participant, the final set holds a handler_ref NOT in
/// its pre-kill set, at the pre-kill size; the set without the dead ref came
/// BEFORE the first set naming the new ref; the new entry carries a
/// `media_dial` token and MH admits a dial with it (MH admits only a meeting
/// it holds a key for, so this is register-before-token on the live
/// cluster). MC counted `completed` and GC counted `granted`. Refs, never
/// urls: the replacement may be the restarted owned incarnation at the same
/// address.
///
/// NON-VACUITY (the kill must matter): A and B first reach ONLY the owned MH,
/// so the pair's edges can land nowhere else. Frames are then proven on the
/// owned transport in both directions. Only after that do A and B reach the
/// survivor, and MC never re-chooses a placed, still-valid edge
/// (`mc-service/src/media_routing/edges.rs`, edge stability). So before the
/// kill the pair's media flows through the owned MH, and after it the same
/// pair is heard on the survivor's transport.
#[tokio::test]
#[serial]
async fn mc_c_crash_moves_media_to_the_survivor_then_gc_replaces_the_handler() {
    MhPool::run_leg(|pool, prom_url| async move { crash_leg(pool, &prom_url).await }).await;
}

async fn crash_leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;

    let retry_budget = mc_replacement_retry_budget(&prom).await;

    let mut slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
    let attempts = live_placement_attempts(&pool).await;
    let owned_heartbeats_before = prom.instance_counter_map(MC_OWNED_HEARTBEATS).await;

    // PLACEMENT: a two-handler meeting holding the owned MH (precondition: a
    // survivor exists by construction).
    let (a, meeting) = place_on_owned(
        &auth,
        &gc,
        "MC-B2 crash survivor",
        2,
        "A",
        &owned,
        Some(2),
        attempts,
    )
    .await;
    eprintln!(
        "40/crash: meeting placed on run-owned slot {} ({owned}) after {} of {attempts} attempts",
        slot.slot, meeting.attempts
    );
    let b = meeting.join(1, "B", &JoinDeclaration::default()).await;
    let mut ps = vec![a, b];
    assert_eq!(
        ps[1].offered(),
        ps[0].offered(),
        "CRASH: both participants are offered the meeting's one set"
    );
    let survivor = ps[0]
        .offered()
        .into_iter()
        .find(|u| *u != owned)
        .expect("placement_hit guarantees exactly one other member");
    let ids = [ps[0].sender_id(), ps[1].sender_id()];

    // STAGE 1: both reach ONLY the owned MH, so the pair's edges are on it.
    let mut sessions = pin_pair_on("CRASH pre-kill", &mut ps, ids, &owned, view_bound).await;

    // STAGE 2: both also reach the survivor (placed edges stay on the owned MH).
    for (p, mine) in ps.iter().zip(sessions.iter_mut()) {
        mine.insert(
            survivor.clone(),
            reach("CRASH survivor", p, &survivor).await,
        );
    }

    // MC answered OWNED heartbeats for the owned MH's meetings before the
    // kill (fleet-wide counter: supporting evidence only).
    rose(
        &prom,
        MC_OWNED_HEARTBEATS,
        &owned_heartbeats_before,
        "CRASH (owned-heartbeats-before-kill)",
    )
    .await;

    // Baselines: settled, after every pre-kill action.
    let declarations_before = settled_baseline(
        &prom,
        MC_DECLARATIONS_HT,
        BASELINE_SETTLE_BOUND,
        "the heartbeat_timeout declaration under test",
    )
    .await;
    let detections_before = settled_baseline(
        &prom,
        MC_DETECTION_COUNT_HT,
        BASELINE_SETTLE_BOUND,
        "the heartbeat_timeout detection observation under test",
    )
    .await;
    // Story 4 MC-E: the loss metric's observation and the handler-level
    // first declaration (fleet-wide: rises only, never absolute values).
    let loss_clients_before = settled_baseline(
        &prom,
        MC_LOSS_CLIENTS,
        BASELINE_SETTLE_BOUND,
        "the loss-metric clients under test",
    )
    .await;
    let loss_ratio_before = settled_baseline(
        &prom,
        MC_LOSS_RATIO_COUNT,
        BASELINE_SETTLE_BOUND,
        "the loss-metric observation under test",
    )
    .await;
    let first_declarations_before = settled_baseline(
        &prom,
        MC_FIRST_DECLARATIONS_HT,
        BASELINE_SETTLE_BOUND,
        "the first declaration under test",
    )
    .await;
    let gc_pods = live_gc_pods().await;
    let gc_names_before = gc_pods.names();
    let superseded_before = sum_over_pods(
        &settled_baseline(
            &prom,
            GC_SUPERSEDED_BOTH,
            BASELINE_SETTLE_BOUND,
            "the supersede under test",
        )
        .await,
        &gc_pods.serving,
        GC_SUPERSEDED_BOTH,
        "CRASH (gc-presence)",
    );
    let unknown_before = sum_over_pods(
        &settled_baseline(
            &prom,
            GC_UNKNOWN_HANDLER,
            BASELINE_SETTLE_BOUND,
            "the unknown-handler count under test",
        )
        .await,
        &gc_pods.serving,
        GC_UNKNOWN_HANDLER,
        "CRASH (gc-presence)",
    );

    // MC-C baselines: the replacement under test (MC's completed migrations,
    // GC's grants summed over the serving replicas), and each participant's
    // pre-kill refs and the dead handler's ref.
    let completed_before = settled_baseline(
        &prom,
        MC_MIGRATIONS_COMPLETED_HT,
        BASELINE_SETTLE_BOUND,
        "the completed migration under test",
    )
    .await;
    let granted_before = settled_baseline(
        &prom,
        GC_REPLACEMENTS_GRANTED,
        BASELINE_SETTLE_BOUND,
        "the replacement grant under test",
    )
    .await;
    // Presence on every serving replica (zero-initialised at GC start).
    let _present_on_every_replica = sum_over_pods(
        &granted_before,
        &gc_pods.serving,
        GC_REPLACEMENTS_GRANTED,
        "CRASH (gc-presence)",
    );
    let pre_kill: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("CRASH pre-kill", p, &owned))
        .collect();

    // KILL (debug container, never a pod delete); `kill` waits for the
    // in-place restart and the re-scrape.
    let (uid, restarts) = (slot.pod_uid.clone(), slot.restart_count);
    slot.kill(&prom).await;
    assert_eq!(
        slot.restart_count,
        restarts + 1,
        "CRASH: KILL restarts in place"
    );
    assert_eq!(slot.pod_uid, uid, "CRASH: same pod, never a pod delete");

    // REMOVAL, per entity: each participant's set becomes {survivor} FIRST
    // (break-before-make: the replacement is added only once it registered,
    // and `await_handler_set` checks after every absorbed set, so the
    // intermediate {survivor} set is observed even if the replacement's set
    // is already queued behind it). Bound: one detection (N, armed per
    // heartbeat interval) plus the view margin, from now; the declaration may
    // already have happened during the restart wait.
    let removal_bound = n + interval + VIEW_MARGIN;
    for p in ps.iter_mut() {
        let want = vec![survivor.clone()];
        p.await_handler_set("CRASH removal", removal_bound, move |sets| {
            sets.current().is_some_and(|v| v.urls() == want)
        })
        .await;
    }

    // RE-PLACEMENT: each receiver's slot for its peer names the survivor, and
    // frames arrive on the survivor's transport, both directions.
    assert_pair_heard_on(
        "CRASH re-placed",
        &mut ps,
        ids,
        &survivor,
        &sessions,
        view_bound,
    )
    .await;

    // MC counted the declaration and its detection time (fleet-wide: rose).
    rose(
        &prom,
        MC_DECLARATIONS_HT,
        &declarations_before,
        "CRASH (declaration-counted)",
    )
    .await;
    rose(
        &prom,
        MC_DETECTION_COUNT_HT,
        &detections_before,
        "CRASH (detection-observed)",
    )
    .await;
    // Story 4 MC-E (R-33): the required loss metric observed the declaration
    // — the clients SUM (non-empty denominator: A and B were MH-connected to
    // the killed handler) and the ratio count — and the handler-level first
    // declaration counted.
    rose(
        &prom,
        MC_LOSS_CLIENTS,
        &loss_clients_before,
        "CRASH (loss-metric clients counted)",
    )
    .await;
    rose(
        &prom,
        MC_LOSS_RATIO_COUNT,
        &loss_ratio_before,
        "CRASH (loss-metric ratio observed)",
    )
    .await;
    rose(
        &prom,
        MC_FIRST_DECLARATIONS_HT,
        &first_declarations_before,
        "CRASH (first declaration counted)",
    )
    .await;

    // GC: the in-place restart re-registered the SAME endpoints, so exactly
    // one superseded{match=both} across the replicas, and nothing reported
    // load as an unknown handler.
    let deadline = std::time::Instant::now() + PINNED_METRIC_BOUND;
    let (superseded_after, last) = loop {
        let map = prom.instance_counter_map(GC_SUPERSEDED_BOTH).await;
        let now = sum_over_pods(
            &map,
            &gc_pods.serving,
            GC_SUPERSEDED_BOTH,
            "CRASH (gc-presence)",
        );
        if now - superseded_before >= 1.0 || std::time::Instant::now() > deadline {
            break (now, map);
        }
        tokio::time::sleep(POLL).await;
    };
    assert_eq!(
        live_gc_pods().await.names(),
        gc_names_before,
        "CRASH (gc-replica-set-changed): the serving GC pods changed, so the per-replica \
         counters may have reset"
    );
    #[expect(
        clippy::float_cmp,
        reason = "counter sums of small integers are exact in f64"
    )]
    let exactly_one = superseded_after - superseded_before == 1.0;
    assert!(
        exactly_one,
        "CRASH (gc-superseded-both): the in-place restart must supersede its predecessor's row \
         exactly once with both endpoints matching: before {superseded_before}, after \
         {superseded_after}; instances {}",
        format_instance_map(&last)
    );
    let unknown_after = sum_over_pods(
        &prom.instance_counter_map(GC_UNKNOWN_HANDLER).await,
        &gc_pods.serving,
        GC_UNKNOWN_HANDLER,
        "CRASH (gc-presence)",
    );
    #[expect(
        clippy::float_cmp,
        reason = "counter sums of small integers are exact in f64"
    )]
    let unknown_unchanged = unknown_after == unknown_before;
    assert!(
        unknown_unchanged,
        "CRASH (gc-unknown-handler): no load report may come from an unregistered handler \
         across a crash-in-place: before {unknown_before}, after {unknown_after}"
    );

    // REPLACEMENT (MC-C), per entity: a new ref at the pre-kill size, after
    // the removal set; its token admits a dial.
    let replacement_bound = removal_bound + retry_budget + VIEW_MARGIN;
    for (p, pre) in ps.iter_mut().zip(&pre_kill) {
        let new_ref = await_replacement("CRASH replacement", p, pre, replacement_bound).await;
        let url = p.sets.url_of(new_ref);
        drop(reach("CRASH replacement (token admits a dial)", p, &url).await);
    }
    rose(
        &prom,
        MC_MIGRATIONS_COMPLETED_HT,
        &completed_before,
        "CRASH (migration-completed)",
    )
    .await;
    // GC granted it: some replica's `granted` (summed over gc_view and
    // trigger) rose, with the serving replica set unchanged (no reset).
    rose(
        &prom,
        GC_REPLACEMENTS_GRANTED,
        &granted_before,
        "CRASH (gc-granted)",
    )
    .await;
    assert_eq!(
        live_gc_pods().await.names(),
        gc_names_before,
        "CRASH (gc-replica-set-changed): the serving GC pods changed, so the per-replica \
         counters may have reset"
    );

    // R-28 on the restarted incarnation (and whatever the replacement is).
    assert_addresses_unique().await;

    // Hygiene: end the meeting INSIDE the leg (module doc).
    drop(sessions);
    leave_and_await_ended("CRASH END", &cluster, &prom, ps, meeting.missed).await;
}

/// R-10, R-39: the zombie. Freeze (SIGSTOP via the injector, which proves the
/// freeze took effect) the run-owned MH holding a meeting. While it is STILL
/// FROZEN, MC removes it from the meeting's set: that is the mandatory first
/// assertion, so a freeze that did not take effect, or a kubelet restart,
/// cannot pass as a zombie. Then resume. The same incarnation (restart_count
/// and pod_uid unchanged, asserted by the guard) releases the meeting as
/// heartbeat_timeout, exactly once on ITS pod, and never as owner_silence.
///
/// CARRIER-AGNOSTIC (media-handler ruling): the release may ride the first
/// heartbeat's RELEASED verdict or MC's EndMeeting(HEARTBEAT_TIMEOUT), if that
/// call was still buffered across the freeze. Both are trigger
/// heartbeat_timeout. The carrier is logged, not asserted. MH no longer
/// holding the meeting is asserted directly (`mh_media_registered_meetings`
/// on that pod back to its baseline). The `clients` label and
/// HANDLER_RELEASED closes are NOT pinned here: the clients' QUIC sessions
/// idle out at N during the freeze. Where each property IS pinned:
/// - MH sends NO `Disconnected` on a release and closes its sessions with
///   HANDLER_RELEASED: mh-service `tests/mc_heartbeat_integration.rs` (the
///   RELEASED-verdict arms) and
///   `tests/webtransport_close_code_integration.rs::an_end_meeting_release_closes_an_active_session_with_handler_released`;
/// - a `Disconnected` the resumed zombie DOES send here (an idle-out during
///   the freeze legitimately sends one) is refused by MC without touching the
///   survivor: mc-service
///   `tests/handler_detection_integration.rs::a_zombie_disconnected_with_a_colliding_id_leaves_the_survivor_untouched`.
///
/// No fallback branch: an injector that reports unavailable fails loudly
/// with its own reason (the story records any fallback as a decision, never
/// a runtime skip).
#[tokio::test]
#[serial]
async fn mc_b2_zombie_is_removed_while_frozen_and_released_on_resume() {
    MhPool::run_leg(|pool, prom_url| async move { zombie_leg(pool, &prom_url).await }).await;
}

async fn zombie_leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);

    let slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
    let pod_ip = slot.pod_ip.clone();
    let owner_silence = Duration::from_secs_f64(
        pinned(
            &prom,
            MH_OWNER_SILENCE_TIMEOUT_GAUGE,
            &pod_ip,
            "ZOMBIE PRECONDITION (owner-silence-gauge)",
        )
        .await,
    );
    // The owned MH is fresh, a placement miss never lands on it, and the
    // scaffold started with no live MC meeting, so its registered-meeting
    // gauge moves only for the meeting under test (re-asserted before the
    // freeze).
    let registered_before = pinned(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        "ZOMBIE (registered-baseline)",
    )
    .await;
    let attempts = live_placement_attempts(&pool).await;
    let owned_heartbeats_before = prom.instance_counter_map(MC_OWNED_HEARTBEATS).await;

    let (mut z, meeting) =
        place_on_owned(&auth, &gc, "MC-B2 zombie", 1, "Z", &owned, None, attempts).await;
    poll_until_pinned_instance(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        PINNED_METRIC_BOUND,
        POLL,
        "ZOMBIE (registered-on-owned)",
        "the meeting registered on the owned MH (baseline + 1)",
        |v| (v - registered_before - 1.0).abs() < f64::EPSILON,
    )
    .await;
    eprintln!(
        "40/zombie: meeting placed on run-owned slot {} ({owned}) after {} of {attempts} attempts",
        slot.slot, meeting.attempts
    );
    rose(
        &prom,
        MC_OWNED_HEARTBEATS,
        &owned_heartbeats_before,
        "ZOMBIE (owned-heartbeats-before-freeze)",
    )
    .await;

    // Baselines: MH's per-pod releases (the process survives the freeze, so
    // its counters do not reset) and MC's declarations.
    let released_before =
        pinned(&prom, MH_RELEASES_HT, &pod_ip, "ZOMBIE (releases-presence)").await;
    let silence_before = pinned(
        &prom,
        MH_RELEASES_OWNER_SILENCE,
        &pod_ip,
        "ZOMBIE (releases-presence)",
    )
    .await;
    let verdicts_before = pinned(
        &prom,
        MH_RELEASED_VERDICTS,
        &pod_ip,
        "ZOMBIE (verdicts-presence)",
    )
    .await;
    let declarations_before = settled_baseline(
        &prom,
        MC_DECLARATIONS_HT,
        BASELINE_SETTLE_BOUND,
        "the heartbeat_timeout declaration under test",
    )
    .await;

    // EXCLUSIVITY, re-read just before the freeze: the owned MH holds exactly
    // the meeting under test. The poll above passes on the FIRST meeting to
    // land; a foreign one (an orphaned MC meeting given this MH as a
    // replacement) would otherwise surface later as "released twice".
    let registered_now = pinned(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        "ZOMBIE (registered-exclusive)",
    )
    .await;
    #[expect(
        clippy::float_cmp,
        reason = "gauge values of small integers are exact in f64"
    )]
    let exclusive = registered_now == registered_before + 1.0;
    assert!(
        exclusive,
        "ZOMBIE PRECONDITION (foreign-mh-activity): the owned MH holds {registered_now} \
         meetings, expected exactly the one under test (baseline {registered_before} + 1); \
         another meeting was placed on it (e.g. an orphaned MC meeting given it as a replacement)"
    );

    // FREEZE. From here a panic drops the guard, which sends a best-effort
    // CONT and prints the resume command.
    let frozen = blocking(move || slot.freeze()).await;
    // PRECONDITIONS, from live values: MC must be able to declare (N, armed
    // per interval) and the CONT must land inside the liveness budget, and
    // the budget must sit inside MH's owner-silence timeout, so the release
    // on resume can only be MC's.
    let needed = n + interval + 2 * frozen.stop_call();
    assert!(
        needed < frozen.budget(),
        "ZOMBIE PRECONDITION (freeze-budget): N {n:?} + interval {interval:?} + 2 x STOP call \
         {:?} = {needed:?} does not fit the live liveness budget {:?}; kubelet would restart \
         the MH before MC can declare it",
        frozen.stop_call(),
        frozen.budget()
    );
    assert!(
        frozen.budget() < owner_silence,
        "ZOMBIE PRECONDITION (owner-silence): the freeze budget {:?} must be shorter than MH's \
         owner-silence timeout {owner_silence:?}, or MH could release on its own clock",
        frozen.budget()
    );

    // MANDATORY FIRST ASSERTION: removed while frozen. The bound is what is
    // left of the budget after reserving the CONT, so a miss fails BEFORE
    // kubelet can restart the MH.
    let remaining = frozen
        .budget()
        .saturating_sub(frozen.elapsed() + frozen.stop_call());
    let gone = owned.clone();
    z.await_handler_set("ZOMBIE removed-while-frozen", remaining, move |sets| {
        sets.current().is_some_and(|v| !v.urls().contains(&gone))
    })
    .await;
    eprintln!(
        "40/zombie: MC removed the frozen MH after {:?} frozen (N {n:?})",
        frozen.elapsed()
    );

    // RESUME: same incarnation (asserted by the guard), re-scraped.
    let slot = frozen.resume(&prom).await;

    rose(
        &prom,
        MC_DECLARATIONS_HT,
        &declarations_before,
        "ZOMBIE (declaration-counted)",
    )
    .await;

    // RELEASED, on THIS pod: exactly one heartbeat_timeout release.
    let released_after = poll_until_pinned_instance(
        &prom,
        MH_RELEASES_HT,
        &slot.pod_ip,
        PINNED_METRIC_BOUND,
        POLL,
        "ZOMBIE (released-on-resume)",
        "one more heartbeat_timeout release",
        |v| v > released_before,
    )
    .await;
    #[expect(
        clippy::float_cmp,
        reason = "counter values of small integers are exact in f64"
    )]
    let exactly_one = released_after - released_before == 1.0;
    assert!(
        exactly_one,
        "ZOMBIE (released-once): the resumed MH must release the meeting exactly once as \
         heartbeat_timeout: before {released_before}, after {released_after}"
    );
    let silence_after = pinned(
        &prom,
        MH_RELEASES_OWNER_SILENCE,
        &slot.pod_ip,
        "ZOMBIE (releases-presence)",
    )
    .await;
    #[expect(
        clippy::float_cmp,
        reason = "counter values of small integers are exact in f64"
    )]
    let silence_unchanged = silence_after == silence_before;
    assert!(
        silence_unchanged,
        "ZOMBIE (not-owner-silence): the release must be MC's, never MH's own owner-silence \
         clock: before {silence_before}, after {silence_after}"
    );
    // MH stopped serving the meeting: its registration is gone, and stays
    // gone (a stale RegisterMeeting buffered across the freeze would have
    // re-created it after the release).
    poll_until_pinned_instance(
        &prom,
        MH_REGISTERED_MEETINGS,
        &slot.pod_ip,
        PINNED_METRIC_BOUND,
        POLL,
        "ZOMBIE (no-longer-held)",
        "back to the pre-placement baseline",
        |v| (v - registered_before).abs() < f64::EPSILON,
    )
    .await;
    let verdicts_after = pinned(
        &prom,
        MH_RELEASED_VERDICTS,
        &slot.pod_ip,
        "ZOMBIE (verdicts-presence)",
    )
    .await;
    eprintln!(
        "40/zombie: release carrier = {} (released verdicts {verdicts_before} -> \
         {verdicts_after})",
        if verdicts_after > verdicts_before {
            "RELEASED heartbeat verdict"
        } else {
            "buffered EndMeeting(HEARTBEAT_TIMEOUT)"
        }
    );
    // MC-C acquires a replacement for the one-handler meeting here too; this
    // leg pins nothing about set size (only that the zombie left it). End the
    // meeting INSIDE the leg (module doc).
    leave_and_await_ended("ZOMBIE END", &cluster, &prom, vec![z], meeting.missed).await;
    assert_addresses_unique().await;
}

// ============================================================================
// MC-C: the stranded pair (R-2)
// ============================================================================

/// R-2: A and B reach ONLY the run-owned MH of a two-handler meeting (never
/// the survivor), and frames are proven on it both ways. The owned MH is
/// killed. MC removes it (break-before-make) and GC grants a replacement.
/// Before the replacement is reached, neither hears the other on the
/// survivor (neither ever connected to it: the kill stranded the pair).
/// Recovery is the join path, with no special case: both reach the
/// replacement with its token, MC places their edges on it, and frames flow
/// on the replacement's transports both ways; neither is reported
/// unreachable to the other on the final view.
#[tokio::test]
#[serial]
async fn mc_c_stranded_pair_hears_each_other_on_the_replacement() {
    MhPool::run_leg(|pool, prom_url| async move { stranded_leg(pool, &prom_url).await }).await;
}

async fn stranded_leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let retry_budget = mc_replacement_retry_budget(&prom).await;

    let mut slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
    let attempts = live_placement_attempts(&pool).await;

    let (a, meeting) = place_on_owned(
        &auth,
        &gc,
        "MC-C stranded pair",
        2,
        "A",
        &owned,
        Some(2),
        attempts,
    )
    .await;
    eprintln!(
        "40/stranded: meeting placed on run-owned slot {} ({owned}) after {} of {attempts} \
         attempts",
        slot.slot, meeting.attempts
    );
    let b = meeting.join(1, "B", &JoinDeclaration::default()).await;
    let mut ps = vec![a, b];
    let survivor = ps[0]
        .offered()
        .into_iter()
        .find(|u| *u != owned)
        .expect("placement_hit guarantees exactly one other member");
    let ids = [ps[0].sender_id(), ps[1].sender_id()];

    // Both reach ONLY the owned MH; prove frames on it both ways.
    let mut sessions = pin_pair_on("STRANDED pre-kill", &mut ps, ids, &owned, view_bound).await;
    let pre_kill: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("STRANDED pre-kill", p, &owned))
        .collect();
    let survivor_ref = handler_ref_of("STRANDED pre-kill", &ps[0], &survivor);

    let (uid, restarts) = (slot.pod_uid.clone(), slot.restart_count);
    slot.kill(&prom).await;
    assert_eq!(
        slot.restart_count,
        restarts + 1,
        "STRANDED: KILL restarts in place"
    );
    assert_eq!(slot.pod_uid, uid, "STRANDED: same pod, never a pod delete");
    for mine in &mut sessions {
        mine.remove(&owned); // the dead incarnation's sessions
    }

    let removal_bound = n + interval + VIEW_MARGIN;
    for p in ps.iter_mut() {
        let want = vec![survivor.clone()];
        p.await_handler_set("STRANDED removal", removal_bound, move |sets| {
            sets.current().is_some_and(|v| v.urls() == want)
        })
        .await;
    }
    // NON-VACUITY: the pair is stranded — neither hears the other on the
    // survivor, which neither ever connected to.
    for i in 0..2 {
        assert!(
            !heard_on(ps[i].view(), ids[1 - i], survivor_ref),
            "STRANDED (non-vacuity): {} must not hear its peer on the survivor before the \
             replacement is reached",
            ps[i].label
        );
    }

    let replacement_bound = removal_bound + retry_budget + VIEW_MARGIN;
    let mut new_refs = Vec::new();
    for (p, pre) in ps.iter_mut().zip(&pre_kill) {
        new_refs.push(await_replacement("STRANDED replacement", p, pre, replacement_bound).await);
    }
    let new_url = ps[0].sets.url_of(new_refs[0]);
    assert_eq!(
        ps[1].sets.url_of(new_refs[1]),
        new_url,
        "STRANDED replacement: both participants were given the same replacement"
    );
    for (p, mine) in ps.iter().zip(sessions.iter_mut()) {
        mine.insert(
            new_url.clone(),
            reach("STRANDED replacement", p, &new_url).await,
        );
    }
    assert_pair_heard_on(
        "STRANDED recovered",
        &mut ps,
        ids,
        &new_url,
        &sessions,
        view_bound,
    )
    .await;
    for p in &ps {
        assert!(
            p.view().unreachable_sender_ids.is_empty(),
            "STRANDED (reachable): {} is told a peer is unreachable on the final view",
            p.label
        );
    }

    assert_addresses_unique().await;
    drop(sessions);
    leave_and_await_ended("STRANDED END", &cluster, &prom, ps, meeting.missed).await;
}
