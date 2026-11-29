//! Resilience tests, handler-loss legs: crash with replacement (MC-B2
//! survivor arm extended by MC-C), zombie (MC-B2) and the stranded pair (MC-C)
//! (ADR-0039 §2, §3, §4, §6; R-1, R-2, R-4, R-6, R-10).
//!
//! Split from `40_resilience.rs` so each binary fits the Layer-7 per-binary
//! budget. The ISOLATION CONVENTION in that file's header applies here
//! unchanged: every test is `#[serial]`, every leg runs through `MhPool`
//! scaffolds on run-owned MHs and ends its own meeting inside the leg. The
//! `40_` prefix keeps all three resilience binaries adjacent and after 38.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 2

#![cfg(feature = "resilience")]

use std::sync::Arc;
use std::time::Duration;

use env_tests::fixtures::gc_fleet::wait_owned_mh_selectable;
use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::mc_session::JoinDeclaration;
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{
    heartbeat_interval_of, mc_heartbeat_deadline, mc_replacement_retry_budget,
    poll_until_pinned_instance, MH_OWNER_SILENCE_TIMEOUT_GAUGE, PINNED_METRIC_BOUND,
};
use env_tests::fixtures::mh_address::assert_addresses_unique;
use env_tests::fixtures::mh_grpc::{self, Holding};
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
// EVIDENCE. Only what the leg's own clients and probes observe: each
// participant's own MediaHandlerSet history and StreamAssignments, frames on a
// named transport, a dial with the token it was handed, and the wrong-owner
// `EndMeeting` probe about the test's own meeting (`mh_grpc::holding`). No log
// line is read and NO Prometheus counter is waited on or asserted on; the only
// metric reads are config-published gauges (N, the retry budget, MH's
// owner-silence timeout).
//
// NOT CLAIMED HERE — reasons, triggers, outcomes and "exactly once / never"
// counts have no form a client or probe can observe, and are asserted
// in-process instead:
// - MC declares a silent handler Dead once, as `heartbeat_timeout`:
//   mc-service `tests/handler_detection_integration.rs::a_silent_handler_is_declared_dead_by_the_deadline_arm_alone`;
//   the OWNED verdict: `tests/heartbeat_intake_integration.rs::verdicts_all_arms_in_one_test`;
// - the loss metric and the handler-level first declaration:
//   `tests/handler_loss_metric_integration.rs::k_of_n_loss_reports_are_counted_at_a_dead_declaration`,
//   `::one_handler_declared_by_three_meetings_is_one_first_declaration`;
// - MC's replacement attempt ends `completed` under `heartbeat_timeout`:
//   mc-service `tests/handler_replacement_integration.rs::the_stranded_pair_hears_each_other_on_the_granted_replacement`;
// - GC grants a replacement for a handler MC says is dead, with one event:
//   gc-service `tests/mh_replacement_tests.rs::mc_says_dead_gc_says_healthy_is_granted`;
// - a restarted MH's registration supersedes its predecessor's row with both
//   endpoints matching: gc-service
//   `tests/mh_registration_tests.rs::arm2a_both_match_supersedes_fresh_row`;
// - MH releases a meeting once on a RELEASED verdict, counted
//   `heartbeat_timeout`: mh-service
//   `tests/mc_heartbeat_integration.rs::every_verdict_arm_in_one_test`; and its
//   own owner-silence release is a different trigger:
//   `tests/owner_silence_integration.rs::it_fires_exactly_at_the_timeout_and_releases_like_released`.
// - UNCOVERED anywhere (it was a claim about the live composition only): that
//   GC takes no load report from the dead or the restarted incarnation as an
//   unknown handler, and that it accepts the restarted incarnation exactly
//   once. gc-service `tests/mh_registry_tests.rs::test_load_report_unknown_handler`
//   covers what GC does with such a report, not that an in-place restart
//   never produces one.

/// R-1 (survivor arm AND replacement), R-4, R-6, R-39: kill the run-owned MH
/// carrying a two-handler meeting's media. MC removes it from each
/// participant's set within one detection bound and re-places the pair's
/// edges onto the SURVIVOR, where media resumes — without waiting on GC.
///
/// REPLACEMENT (story 4 MC-C, crash = break-before-make): MC then asks GC for
/// a replacement. Per participant, the final set holds a handler_ref NOT in
/// its pre-kill set, at the pre-kill size; the set without the dead ref came
/// BEFORE the first set naming the new ref; the new entry carries a
/// `media_dial` token and MH admits a dial with it (MH admits only a meeting
/// it holds a key for, so this is register-before-token on the live
/// cluster). Refs, never urls: the replacement may be the restarted owned
/// incarnation at the same address.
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
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;

    let retry_budget = mc_replacement_retry_budget(&prom).await;

    let mut slot = pool.up_selectable(&cluster).await;
    let owned = slot.address.clone();
    let attempts = live_placement_attempts(&pool).await;

    // PLACEMENT: a two-handler meeting holding the owned MH (precondition: a
    // survivor exists by construction).
    let (a, meeting) = place_on_owned(
        &cluster,
        &prom,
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

    let pre_kill: Vec<PreKill> = ps
        .iter()
        .map(|p| PreKill::of("CRASH pre-kill", p, &owned))
        .collect();

    // KILL (debug container, never a pod delete); `kill` waits for the
    // in-place restart.
    let (uid, restarts) = (slot.pod_uid.clone(), slot.restart_count);
    slot.kill().await;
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

    // REPLACEMENT (MC-C), per entity: a new ref at the pre-kill size, after
    // the removal set; its token admits a dial.
    let replacement_bound = removal_bound + retry_budget + VIEW_MARGIN;
    for (p, pre) in ps.iter_mut().zip(&pre_kill) {
        let new_ref = await_replacement("CRASH replacement", p, pre, replacement_bound).await;
        let url = p.sets.url_of(new_ref);
        drop(reach("CRASH replacement (token admits a dial)", p, &url).await);
    }
    // R-28 on the restarted incarnation (and whatever the replacement is).
    // The dial proof needs a meeting placed on EVERY serving slot, this leg's
    // disturbed MH included: wait until GC lists it as selectable again (GC's
    // own answer for this leg's own address, never a metric).
    wait_owned_mh_selectable(&cluster, std::slice::from_ref(&owned))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_addresses_unique(&cluster).await;

    // Hygiene: end the meeting INSIDE the leg (module doc).
    drop(sessions);
    leave_and_await_ended("CRASH END", &cluster, &prom, ps).await;
}

/// R-10, R-39: the zombie. Freeze (SIGSTOP via the injector, which proves the
/// freeze took effect) the run-owned MH holding a meeting. While it is STILL
/// FROZEN, MC removes it from the meeting's set: that is the mandatory first
/// assertion, so a freeze that did not take effect, or a kubelet restart,
/// cannot pass as a zombie. Then resume. The same incarnation (restart_count
/// and pod_uid unchanged, asserted by the guard) no longer holds THIS meeting
/// within one heartbeat deadline of the resume — and it stopped holding it
/// EARLIER than its own owner-silence clock could have fired (asserted from
/// the test's clock against MH's published timeout), so the release was MC's
/// verdict, not MH's own.
///
/// HELD / NOT HELD is asked of the owned MH about the meeting itself: a
/// wrong-owner `EndMeeting` (`mh_grpc::holding`) is refused while MH holds
/// the meeting (before the freeze) and acknowledged as a no-op once it does
/// not (after the release). It is asked AGAIN at the end of the leg, of every
/// serving MH (`meeting_end`): a stale RegisterMeeting buffered across the
/// freeze re-creating the meeting would answer held there.
///
/// NOT CLAIMED HERE (asserted in-process; see the header of this file): that
/// the release is counted exactly once as `heartbeat_timeout`, and that MC
/// removed the zombie from the meeting exactly once under that trigger.
///
/// CARRIER-AGNOSTIC (media-handler ruling): the release may ride the first
/// heartbeat's RELEASED verdict or MC's EndMeeting(HEARTBEAT_TIMEOUT), if that
/// call was still buffered across the freeze. The carrier is not asserted. The `clients` label and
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
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);

    let slot = pool.up_selectable(&cluster).await;
    let owned = slot.address.clone();
    let owned_pod = slot.pod.clone();
    // A config-published gauge (MH's own owner-silence timeout), read from
    // the owned pod: a config echo, never a counter.
    let owner_silence = Duration::from_secs_f64(
        poll_until_pinned_instance(
            &prom,
            MH_OWNER_SILENCE_TIMEOUT_GAUGE,
            &slot.pod_ip,
            PINNED_METRIC_BOUND,
            POLL,
            "ZOMBIE PRECONDITION (owner-silence-gauge)",
            "present (published at start)",
            |_| true,
        )
        .await,
    );
    let attempts = live_placement_attempts(&pool).await;

    let (mut z, meeting) = place_on_owned(
        &cluster,
        &prom,
        &auth,
        &gc,
        "MC-B2 zombie",
        1,
        "Z",
        &owned,
        None,
        attempts,
    )
    .await;
    eprintln!(
        "40/zombie: meeting placed on run-owned slot {} ({owned}) after {} of {attempts} attempts",
        slot.slot, meeting.attempts
    );
    let meeting_id = z.gc.meeting_id;
    let owner_mc = z.gc.mc_assignment.mc_id.clone();
    // HELD, per entity: the owned MH answers for THIS meeting id. Z's set
    // names it with a dial token, and MC registers a meeting on a handler
    // before it mints a token for it, so the answer is immediate. The forward
    // is opened now, while every MH is Ready, and kept across the freeze.
    let probe_token = mh_grpc::mc_service_token(&cluster.ac_base_url).await;
    let owned_handler = mh_grpc::handlers()
        .await
        .into_iter()
        .find(|h| h.name == owned_pod)
        .unwrap_or_else(|| panic!("ZOMBIE PRECONDITION: no live MH pod named {owned_pod}"));
    let held = |when: &'static str| {
        let (token, id, mc) = (
            probe_token.clone(),
            meeting_id.to_string(),
            owner_mc.clone(),
        );
        let handler = &owned_handler;
        async move {
            let answer = mh_grpc::holding(&token, handler, &id, &mc).await;
            eprintln!("40/zombie: {when}: the owned MH answers {answer:?} for the meeting");
            answer
        }
    };
    assert_eq!(
        held("before the freeze").await,
        Holding::Held,
        "ZOMBIE (registered-on-owned): the owned MH must hold the meeting under test before \
         it is frozen"
    );

    // FREEZE. From here a panic drops the guard, which sends a best-effort
    // CONT and prints the resume command. The test's own clock starts BEFORE
    // the STOP, so it over-states how long MH has heard nothing from MC.
    let before_freeze = std::time::Instant::now();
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

    // RESUME: same incarnation (asserted by the guard).
    let slot = frozen.resume().await;
    assert_eq!(
        slot.pod, owned_pod,
        "ZOMBIE: the resumed MH is the same pod"
    );

    // NOT HELD, per entity, within one heartbeat deadline of the resume: MH's
    // first heartbeat after the resume is answered RELEASED (or MC's buffered
    // EndMeeting lands first). N is the failure ceiling, never a wait: the
    // poll ends at the first NotHeld.
    let release_deadline = std::time::Instant::now() + n;
    loop {
        if held("after the resume").await == Holding::NotHeld {
            break;
        }
        assert!(
            std::time::Instant::now() < release_deadline,
            "ZOMBIE (released-on-resume): the resumed MH still holds the meeting MC removed it \
             from, one heartbeat deadline ({n:?}) after the resume: its heartbeat was not \
             answered RELEASED, or it ignored the verdict"
        );
        tokio::time::sleep(POLL).await;
    }
    // ...and that was MC's release, not MH's own clock: MH last heard from MC
    // at most one heartbeat interval before the freeze, and its owner-silence
    // timer counts from there. The release is observed before that timer
    // could have fired.
    let silent_for = before_freeze.elapsed() + interval;
    assert!(
        silent_for < owner_silence,
        "ZOMBIE (released-by-mc): the release was observed {silent_for:?} after MH can last \
         have heard from MC (freeze start + one interval), not inside MH's owner-silence \
         timeout {owner_silence:?} — it can no longer be attributed to MC's verdict"
    );

    // MC-C acquires a replacement for the meeting here too; this leg pins
    // nothing about set size (only that the zombie left it). End the meeting
    // INSIDE the leg (module doc).
    // Every serving MH is asked again there, the resumed zombie included: the
    // meeting stayed gone from it.
    leave_and_await_ended("ZOMBIE END", &cluster, &prom, vec![z]).await;
    // The dial proof needs a meeting placed on EVERY serving slot, this leg's
    // disturbed MH included: wait until GC lists it as selectable again (GC's
    // own answer for this leg's own address, never a metric).
    wait_owned_mh_selectable(&cluster, std::slice::from_ref(&owned))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_addresses_unique(&cluster).await;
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
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let n = mc_heartbeat_deadline(&prom).await;
    let interval = heartbeat_interval_of(n);
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    let retry_budget = mc_replacement_retry_budget(&prom).await;

    let mut slot = pool.up_selectable(&cluster).await;
    let owned = slot.address.clone();
    let attempts = live_placement_attempts(&pool).await;

    let (a, meeting) = place_on_owned(
        &cluster,
        &prom,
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
    slot.kill().await;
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

    // The dial proof needs a meeting placed on EVERY serving slot, this leg's
    // disturbed MH included: wait until GC lists it as selectable again (GC's
    // own answer for this leg's own address, never a metric).
    wait_owned_mh_selectable(&cluster, std::slice::from_ref(&owned))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_addresses_unique(&cluster).await;
    drop(sessions);
    leave_and_await_ended("STRANDED END", &cluster, &prom, ps).await;
}
