//! Env-test: MH egress-budget exhaustion on the live Kind cluster — scenario
//! S9, MH half (story 2 task 8; R-19; ADR-0036 §11 "Admission control is keyed
//! on egress bandwidth, not connection count").
//!
//! ONE `#[tokio::test]` brings up ONE run-owned MH, places ONE meeting on it
//! and asks THAT handler, through REAL GC/MC joins, for more egress streams
//! than its DEPLOYED stream ceiling. It asserts what the meeting's own
//! participants observe, and nothing else:
//!
//! - ADMITTED (positive control): below the ceiling the handler works. The
//!   first participant's declared slots are filled on the owned handler, and a
//!   frame another participant sends through the owned MH arrives on one of
//!   those slots — so that egress stream was installed there.
//! - REMOVAL: once the whole meeting has declared (P x S streams, more than
//!   the ceiling — asserted by sizing), EVERY participant receives a
//!   `MediaHandlerSet` that no longer lists the owned handler. That the two
//!   happen in that order is what is observed; that the ceiling is WHY is not
//!   (next section).
//! - Throughout: every FILLED audio slot in every `StreamAssignments` any
//!   participant receives names the owned handler, so the meeting's load was
//!   on the run-owned MH and on no baseline MH.
//! - AFTER-REMOVAL: the participants then leave one at a time, and every one
//!   still in the meeting reads its signalling up to MC's `ParticipantLeft`
//!   for each departure. No `StreamAssignments` it receives on the way has a
//!   filled slot — on a removed handler, a baseline one or a replacement. The
//!   bound is that roster message, never a quiet interval; the first to leave
//!   is the one participant with no such round.
//!
//! Every failure message names its phase: PRECONDITION / JOIN-FANOUT /
//! ADMITTED / REMOVAL / AFTER-REMOVAL / GAUGES / ALERT-JOIN-EMPTY (and the fixtures' own
//! tokens for the MH pool, the placement search and the meeting end) — so a
//! flaky join is triaged as the environment, never as admission logic.
//!
//! # What this does NOT prove (and where it is proven)
//!
//! No admission counter is read — `mh_media_stream_admission_total` is not
//! something a participant observes, and reasons and counts are service-level
//! claims. WHY the handler left the set is therefore NOT asserted here — the
//! test observes a meeting sized past the ceiling and then the handler's
//! removal, and does not tie the one to the other. The cause is proven at
//! service level:
//!
//! - MH refuses the policy that would cross its ceiling WHOLE, keeps the prior
//!   generation live, and counts it `rejected_stream_ceiling` (and the
//!   admitted ones `admitted`):
//!   `crates/mh-service/tests/stream_admission_integration.rs::admission_is_counted_by_outcome_and_the_ratio_follows`;
//!   that the refusal reaches MC on MH's heartbeat as `STREAM_CEILING`:
//!   `crates/mh-service/tests/mc_heartbeat_integration.rs` (the
//!   `ApplyRefusal::StreamCeiling` case).
//! - MC declares a handler refusing its own push for capacity Impaired
//!   (`apply_lag`), removes it and releases the meeting on it:
//!   `crates/mc-service/tests/handler_detection_integration.rs::a_real_capacity_refusal_of_mcs_push_is_declared_within_two_intervals`.
//!
//! What this test adds is the deployed outcome: with the REAL budget, the REAL
//! slot cap and REAL joins, a meeting sized past the ceiling is seen to lose
//! the handler, and a meeting below it is forwarded.
//!
//! "The ceiling held" is NOT asserted from `StreamAssignments`, because it
//! cannot be: a filled slot is MC's INTENT (composed from MC's slot table,
//! `crates/mc-service/src/media_signaling/assignments.rs`), sent to the
//! subscriber whether or not MH installed the edge. One filled slot on a
//! handler is one MH egress stream (`media_routing/slots.rs::render`: one
//! `EgressStreamPlan` per (subscriber, kind, slot ordinal) with an edge), but
//! MC fills all P x S of them, so the participants collectively SEE more
//! filled slots on the owned handler than its ceiling — the `S9:` line prints
//! that count beside the ceiling. A frame-delivery count would be sound in
//! principle; it is not taken, because how many streams MH admitted is the
//! service-level tests' claim (above), not this one's.
//!
//! # The overload happens ONLY on an MH this run owns
//!
//! A handler at its ceiling refuses every new stream and drops out of GC
//! placement, so overloading a BASELINE MH starves every other media suite.
//! This test therefore uses resources it owns and can uniquely identify:
//!
//! - It runs inside `MhPool::run_leg` (bare `#[serial]`, enforced by
//!   `env_tests::resilience_hygiene`): one MH brought up with `mh.sh up
//!   --owner <run token>`, torn down and GC-settled on every exit path, the
//!   baseline asserted before and after.
//! - The meeting is placed on that MH by the bounded, derived search
//!   (`fixtures::owned_placement::place_on_owned`). GC gives a meeting more
//!   than one handler, so its set is {owned, a baseline MH}.
//! - Every participant opens an MH session ONLY to the owned handler's URL.
//!   MC assigns an edge only to a handler in `connected(sender) ∩
//!   connected(subscriber)`, and connectivity is what MH OBSERVES, never what a
//!   client says (`crates/mc-service/src/media_routing/slots.rs` "One general
//!   rule", `connectivity.rs` "Source"). So every stream of the meeting lands
//!   on the owned MH and the baseline member carries none. That is asserted,
//!   not assumed (the "Throughout" check above; at least one filled slot must
//!   be seen).
//! - After the removal MC asks GC for a replacement. That does not move the
//!   load: the survivor and any replacement are handlers no participant here
//!   ever dials, so they carry a registration and no stream. That is checked
//!   as far as the participants' own signalling reaches: no slot is filled in
//!   anything a participant receives from its removal to the last departure
//!   it witnesses (AFTER-REMOVAL above).
//!
//! # Why real joins, not a direct `RegisterMeeting`
//!
//! Because the path under test is MC-DRIVEN admission, end to end: GC places
//! the meeting, MC computes each subscriber's slots and pushes the policy, and
//! MH refuses the push that would cross its ceiling. A direct `RegisterMeeting`
//! would skip the half that decides how many streams a real meeting asks for.
//!
//! (It is no longer that the suite CANNOT call MH directly: the
//! `fixtures::mh_grpc` fixture forwards each live MH pod's gRPC port per test,
//! and `29_mh_meeting_teardown.rs` calls it with the Kind meeting-controller
//! credential. That relaxes the credential convention only: ADR-0028's crate
//! layering is unchanged — the suite still links no service crate.)
//!
//! # Sizing — deterministic, read from the live system
//!
//! Nothing here is a literal: the ceiling is read from the owned MH's
//! `mh_media_egress_stream_ceiling` (a config-published gauge), the
//! per-subscriber slot cap from the deployed MC ConfigMap. Each participant
//! declares `S = min(P - 1, MC_MAX_AUDIO_RECEIVE_SLOTS)` audio slots and `P` is
//! the smallest participant count with `P * S > 2 * ceiling`
//! (`size_s9_meeting`). That is the pigeonhole bound for a meeting spread over
//! two handlers by ANY edge chooser; here every stream is on ONE handler, so
//! the meeting is over-sized by about a factor of two. That is deliberate: the
//! sizing and the economic participant limit (`MAX_S9_PARTICIPANTS`) live in
//! `env_tests::fixtures::egress_admission`, their ONE home, because
//! `01_mh_deployment_config.rs` bounds the Kind budget from ABOVE against the
//! same limit. The figures are derived at run time and printed as the `S9:`
//! line, never recorded here (a restated ceiling goes stale the moment the
//! profile or MH's overhead constant moves): P AC registrations, P MH
//! sessions, and the owned handler briefly carries up to a ceiling's worth of
//! concurrent egress streams during this test.
//!
//! # Which guard would trip
//!
//! MH checks the stream ceiling BEFORE the aggregate edge bound, and refuses to
//! boot when the ceiling exceeds that bound; the per-meeting egress-stream
//! bound is a request-validation step (an INVALID refusal, which MC treats as
//! its own contract fault and never as a removal). The PRECONDITION phase
//! asserts from the live ConfigMap (the ONE generation every MH pod, the owned
//! one included, runs) that neither other bound can be reached first by this
//! meeting. (That rules those two bounds out by configuration; it does not
//! make the removal's cause an observation of this test.)
//!
//! # No wall-clock gate
//!
//! Every wait is a bounded read of the participants' own signalling or media;
//! nothing sleeps-then-asserts, and no latency is asserted.
//!
//! # The two fleet-wide phases — presence and label shape only
//!
//! GAUGES requires the rejection-ratio gauge to EXIST on every live MH pod
//! (its value is derived from process-wide counters and is not read) and the
//! threshold gauge — published once from config — to equal the deployed
//! ConfigMap. ALERT-JOIN-EMPTY evaluates the two gauge-vs-gauge MH alert
//! expressions with their comparison made `bool`, over EVERY live MH pod, and
//! asserts only WHICH instances the join returns a series for: a label-set
//! check, whatever the values. Both are read-only and depend on no other suite
//! being quiet.
//!
//! # Cleanup — inside the leg
//!
//! The meeting ends INSIDE the leg, before the scaffold tears the owned MH
//! down: every participant leaves gracefully (one at a time, AFTER-REMOVAL)
//! and THIS meeting's end is proved by asking the handlers about it
//! (`meeting_end::EndProbe`: held by a serving MH before the first leave, by
//! none after the last; every placement miss was proved the same way when it
//! missed). A meeting still live at
//! teardown would be re-placed by MC onto a baseline MH — the load this test
//! exists to keep off them (`40_resilience.rs` header). A panic before that
//! point still tears the owned MH down (`run_leg`), and the pool's Drop prints
//! the reclaim command if the run is killed outright.
//!
//! # Edge sum (README per-file edge-sum header rule)
//!
//! One fn: P participants x S audio slots, sized AT RUN TIME from the live
//! ceiling and `MC_MAX_AUDIO_RECEIVE_SLOTS` (the `S9:` line prints it),
//! DELIBERATELY past the per-handler ceiling — exceeding it is what S9 tests.
//! So this file records the exemption, not a number (a number here would be a
//! restated derived ceiling); it is the ONE file the hermetic check
//! (`fixtures::egress_admission::check_edge_sums`) lets carry it. The Kind
//! budget is sized against this test (01's upper bound). The edges are on the
//! run-owned MH, outside the baseline handlers' window.
//!
//! Edge-sum (concurrent Σ P×(N+M)): exempt — sized from the live ceiling by fixtures::egress_admission::size_s9_meeting

#![cfg(feature = "flows")]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use env_tests::fixtures::alert_rules_loaded::{alert_expr_in_yaml, RULES_DIR};
use env_tests::fixtures::egress_admission::{
    max_s9_feasible_ceiling, size_s9_meeting, MAX_S9_PARTICIPANTS,
};
use env_tests::fixtures::kube::{
    configmap_key, configmap_name_for_all, configmap_name_for_selector, configmap_u64,
    live_mh_pods, MC_INSTANCES, MH_SELECTOR, REDEPLOY_HINT,
};
use env_tests::fixtures::mc_session::{JoinDeclaration, MhSession};
use env_tests::fixtures::media::{assert_relayed_on_slot, bind_until_received};
use env_tests::fixtures::meeting_end::EndProbe;
use env_tests::fixtures::metrics::{
    gauge_by_pods, gauge_on_live_pod, instance_for_pod_ip, instance_is_pod,
};
use env_tests::fixtures::mh_pool::MhPool;
use env_tests::fixtures::owned_placement::{live_placement_attempts, place_on_owned};
use env_tests::fixtures::participant::{
    reach, settle_window, slots_of, Participant, AUDIO, VIEW_MARGIN,
};
use env_tests::fixtures::resilience_legs::connected_cluster;
use env_tests::fixtures::{AuthClient, GcClient, PrometheusClient};
use env_tests::repo_root;
use proto_gen::dark_tower::signaling::v1::{server_message, StreamAssignments};
use serial_test::serial;

/// Rig bound from the last declaration to every participant having been told
/// the owned handler is gone (a failure bound; the removal was observed about
/// two seconds after the declarations).
const REMOVAL_BOUND: Duration = Duration::from_secs(120);

/// Rig bound on MC announcing a cleanly-departed participant to the others (a
/// failure bound; a clean close is removed from the roster at once).
const LEFT_BOUND: Duration = Duration::from_secs(60);

/// How long one participant's signalling stream is read before the round moves
/// to the next participant (a cadence, not a bound on MC).
const READ_SLICE: Duration = Duration::from_millis(100);

/// The marker byte of the positive control's frames.
const MARK: u8 = 0xA9;

/// Smallest `P` satisfying the pigeonhole condition (see the module doc), with
/// the slots each participant declares — or a PRECONDITION failure naming the
/// arithmetic and the knob.
fn size_meeting(ceiling: u64, slot_cap: u64) -> (u64, u64) {
    size_s9_meeting(ceiling, slot_cap).unwrap_or_else(|| {
        panic!(
            "PRECONDITION: no meeting of at most {MAX_S9_PARTICIPANTS} participants (slot cap \
             {slot_cap}) exceeds a stream ceiling of {ceiling} on some handler (needs P x S > \
             2 x ceiling; the largest feasible ceiling is {}). Lower MH_EGRESS_BUDGET_BPS in \
             infra/kubernetes/overlays/kind/services/mh-service/configmap-egress-budget-patch.yaml \
             — 01_mh_deployment_config.rs asserts this bound in seconds.",
            max_s9_feasible_ceiling(slot_cap)
        )
    })
}

/// Bound on a config gauge appearing for every live MH pod (a scrape or two).
const GAUGE_PRESENT_BOUND: Duration = Duration::from_secs(60);

/// What the meeting's participants were told about slots on the owned handler.
#[derive(Default)]
struct Observed {
    /// Every `(participant index, slot id)` seen FILLED on the owned handler.
    /// MC's intent, not MH's admissions (module doc): printed, never compared
    /// with the ceiling.
    filled_on_owned: BTreeSet<(usize, u32)>,
}

/// CHECK one `StreamAssignments` participant `i` received: every FILLED audio
/// slot names the owned handler in the participant's CURRENT set (module doc:
/// nobody is connected to anything else) — so once MC has removed the owned
/// handler from that set, no slot may be filled at all.
fn check_view(
    phase: &str,
    i: usize,
    p: &Participant,
    owned: &str,
    view: &StreamAssignments,
    observed: &mut Observed,
) {
    let owned_ref = p.sets.ref_for_url(owned);
    for a in slots_of(view, AUDIO) {
        if a.sender_id.is_none() {
            continue;
        }
        assert!(
            owned_ref == Some(a.handler_ref),
            "{phase}: {}'s slot {} is filled on handler_ref {}, not the run-owned MH ({owned}, \
             handler_ref {owned_ref:?} in its current set {:?}; None = MC has removed it, and \
             then no slot may be filled at all). No participant opened a session to any other \
             handler, so MC placed an edge on a handler it never observed the pair on — and \
             this meeting's load is now on a handler that is not the run-owned one.",
            p.label,
            a.slot_id,
            a.handler_ref,
            p.sets.urls()
        );
        observed.filled_on_owned.insert((i, a.slot_id));
    }
}

/// Read participant `i`'s signalling for at most `slice`, keeping its view and
/// handler sets current and CHECKING every view ([`check_view`]). Reading every
/// participant in rounds also keeps MC from being back-pressured by an unread
/// client.
async fn read_checked(
    phase: &str,
    i: usize,
    p: &mut Participant,
    owned: &str,
    slice: Duration,
    observed: &mut Observed,
) {
    while let Some(m) = p.session.try_read(slice).await.and_then(|m| m.message) {
        match m {
            server_message::Message::MediaHandlerSet(set) => p.sets.apply(&set),
            server_message::Message::StreamAssignments(view) => {
                check_view(phase, i, p, owned, &view, observed);
                p.view = Some(view);
            }
            server_message::Message::ParticipantLeft(left) => {
                p.left.insert(left.participant_id);
            }
            server_message::Message::Error(e) => {
                panic!("{phase}: MC rejected {}'s request: {}", p.label, e.message)
            }
            // Roster traffic and directives. Nothing is logged: it carries names.
            _ => {}
        }
    }
}

/// Read participant `i` through the CHECKED reader until MC has announced that
/// `departed` left: every `StreamAssignments` it received up to that roster
/// message has been through [`check_view`]. The bound is a FAILURE.
async fn read_checked_until_left(
    i: usize,
    p: &mut Participant,
    owned: &str,
    departed: (&'static str, &str),
    observed: &mut Observed,
) {
    let (departed_label, departed_id) = departed;
    let deadline = Instant::now() + LEFT_BOUND;
    while !p.left.contains(departed_id) {
        assert!(
            Instant::now() < deadline,
            "AFTER-REMOVAL: {} saw no ParticipantLeft for {departed_label} within {LEFT_BOUND:?} \
             of its graceful leave, so nothing bounds the after-removal read",
            p.label
        );
        read_checked("AFTER-REMOVAL", i, p, owned, READ_SLICE, observed).await;
    }
}

/// `#[serial]`: this binary mutates the MH pool (`env_tests::resilience_hygiene`
/// requires every test in a pool-mutating binary to be serialized).
#[tokio::test]
#[serial]
async fn test_a_meeting_sized_past_the_deployed_stream_ceiling_loses_that_handler() {
    // The shared leg scaffold: baseline before, the body in its own task, the
    // asserted owner teardown + GC settle on EVERY path, baseline after.
    MhPool::run_leg(|pool, prom_url| async move { leg(pool, &prom_url).await }).await;
}

#[expect(
    clippy::too_many_lines,
    reason = "one scenario, read top to bottom by phase"
)]
async fn leg(pool: Arc<MhPool>, prom_url: &str) {
    let prom = PrometheusClient::new(prom_url);
    let cluster = connected_cluster().await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);

    // ---- PRECONDITION: the run-owned MH, and everything read from it --------
    let slot = pool.up_selectable(&cluster).await;
    let owned = slot.address.clone();
    let pod_ip = slot.pod_ip.clone();
    // EVERY live MH pod, found by label ONCE (no fixed name or count), AFTER
    // the owned one is up: the owned pod must be one of them (the pin names a
    // live handler), and the rest are the baseline pods this test must not load.
    let mh_pods = live_mh_pods().await;
    let owned_pod = mh_pods.iter().find(|p| p.ip == pod_ip).unwrap_or_else(|| {
        panic!(
            "PRECONDITION: the run-owned MH (slot {}, pod {}, {pod_ip}) is not among the \
                 live MH pods {:?}",
            slot.slot,
            slot.pod,
            mh_pods.iter().map(|p| (&p.name, &p.ip)).collect::<Vec<_>>()
        )
    });

    let ceiling = {
        // A CONFIG-PUBLISHED gauge (derived once from the budget at boot), read
        // from the owned pod and no other.
        let v = gauge_on_live_pod(
            &prom,
            "mh_media_egress_stream_ceiling",
            owned_pod,
            GAUGE_PRESENT_BOUND,
        )
        .await;
        assert!(
            v.is_finite() && v >= 2.0,
            "PRECONDITION: a published stream ceiling of {v} is below MH's refuse-boot floor"
        );
        // Integral by construction (MH publishes a u32).
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let c = v as u64;
        c
    };
    // Resolved ONCE, from EVERY MC instance and EVERY MH pod — the owned one
    // included, so these are the values IT runs (each set must agree): the
    // live, content-addressed generations (ADR-0038 §2).
    let mc_config = configmap_name_for_all(MC_INSTANCES, "mc-service-config");
    let mh_config = configmap_name_for_selector(MH_SELECTOR, "mh-service-config");
    let slot_cap = configmap_u64(&mc_config, "MC_MAX_AUDIO_RECEIVE_SLOTS");
    let (participants, slots) = size_meeting(ceiling, slot_cap);

    let per_meeting = configmap_u64(&mh_config, "MH_MAX_EGRESS_STREAMS_PER_MEETING");
    assert!(
        per_meeting >= participants * slots,
        "PRECONDITION: MH_MAX_EGRESS_STREAMS_PER_MEETING={per_meeting} is below this meeting's \
         {} streams, all on the run-owned handler; the per-meeting bound (an INVALID refusal, \
         which MC never answers with a removal) would trip instead of the stream ceiling.",
        participants * slots
    );
    let edge_bound = configmap_u64(&mh_config, "MH_MAX_TOTAL_EGRESS_EDGES");
    assert!(
        edge_bound >= ceiling,
        "PRECONDITION: MH_MAX_TOTAL_EGRESS_EDGES={edge_bound} is below the stream ceiling \
         {ceiling}; MH refuses to boot in that state, so the running pods predate the ConfigMap; \
         {REDEPLOY_HINT}."
    );
    // The positive control needs ONE participant's slots to fit under the
    // ceiling on a fresh handler (true for every ceiling >= 2 by the sizing
    // arithmetic; asserted so a sizing change cannot make it vacuous).
    assert!(
        slots <= ceiling,
        "PRECONDITION: one participant's {slots} slots exceed the stream ceiling {ceiling}, so \
         the ADMITTED positive control could not be admitted"
    );
    eprintln!(
        "S9: ceiling={ceiling} slot_cap={slot_cap} -> {participants} participants x {slots} slots \
         on run-owned MH slot {} ({owned}, pod {pod_ip})",
        slot.slot
    );

    // ---- JOIN-FANOUT: one meeting ON THE OWNED MH, real GC -> MC joins ------
    let attempts = live_placement_attempts(&pool).await;
    let users = usize::try_from(participants).expect("participant count fits usize");
    let (first, meeting) = place_on_owned(
        &cluster,
        &prom,
        &auth,
        &gc,
        "Egress Admission",
        users,
        "P0",
        &owned,
        None,
        attempts,
    )
    .await;
    eprintln!(
        "S9: meeting placed on run-owned slot {} ({owned}) after {} of {attempts} attempts; set \
         {:?}",
        slot.slot,
        meeting.attempts,
        first.offered()
    );

    let mut ps = vec![first];
    for i in 1..users {
        // `Participant::label` is `&'static str`; P is run-time, so the labels
        // are leaked (at most MAX_S9_PARTICIPANTS short strings, once).
        let label: &'static str = Box::leak(format!("P{i}").into_boxed_str());
        ps.push(meeting.join(i, label, &JoinDeclaration::default()).await);
    }
    // Every participant opens a media session to the OWNED handler and to no
    // other member of its set. That is load-bearing twice over: MC routes only
    // through connectivity MH OBSERVES, so (a) a participant with no session
    // would have no edges and the meeting could never reach the ceiling, and
    // (b) with no session on the baseline member, no edge can be placed there.
    // (`reach` resolves the dial token from each participant's CURRENT set, so
    // the owned handler is in every participant's set here — the state REMOVAL
    // below must see change.)
    let mut media: Vec<MhSession> = Vec::new();
    for p in &ps {
        media.push(reach("JOIN-FANOUT", p, &owned).await);
    }

    // ---- ADMITTED: below the ceiling, the owned handler forwards ------------
    // P0 alone declares its S audio slots (ids 0..S): S streams, under the
    // ceiling. MC fills them on the owned handler and the handler installs
    // them — proved by a frame arriving on one of them.
    let slot_ids: Vec<u32> = (0..u32::try_from(slots).expect("slot count fits u32")).collect();
    let mut observed = Observed::default();
    ps[0].declare(&slot_ids, &[]).await;
    let owned_ref = ps[0].sets.ref_for_url(&owned).unwrap_or_else(|| {
        panic!(
            "ADMITTED: P0's set {:?} lost the run-owned MH before any slot was declared",
            ps[0].sets.urls()
        )
    });
    let view_bound = settle_window(&cluster).await + VIEW_MARGIN;
    ps[0]
        .converge("ADMITTED", view_bound, |v, _| {
            v.is_some_and(|v| {
                slots_of(v, AUDIO)
                    .iter()
                    .any(|a| a.sender_id.is_some() && a.handler_ref == owned_ref)
            })
        })
        .await;
    let view = ps[0].view().clone();
    check_view("ADMITTED", 0, &ps[0], &owned, &view, &mut observed);
    let (source, source_slot) = slots_of(&view, AUDIO)
        .iter()
        .find_map(|a| a.sender_id.map(|s| (s, a.slot_id)))
        .expect("converged on a filled slot");
    let from = ps
        .iter()
        .position(|p| p.sender_id() == source)
        .unwrap_or_else(|| {
            panic!("ADMITTED: P0's slot {source_slot} names a sender that is no participant here")
        });
    let got = bind_until_received(
        "ADMITTED (a frame through the run-owned MH, below its ceiling)",
        media[0].connection(),
        &[(media[from].connection(), MARK)],
        &[],
    )
    .await;
    assert_relayed_on_slot("ADMITTED", &got[&MARK], source_slot, MARK, ps[from].label);

    // ---- REMOVAL: past the ceiling, the meeting loses the handler -----------
    // Everyone else declares S audio slots. Declarations are the structural
    // changes that make MC re-render and push; together the meeting now asks
    // the owned handler for P x S streams, more than its ceiling.
    for p in ps.iter_mut().skip(1) {
        p.declare(&slot_ids, &[]).await;
    }
    let still_listed = |ps: &[Participant]| -> Vec<&'static str> {
        ps.iter()
            .filter(|p| p.sets.ref_for_url(&owned).is_some())
            .map(|p| p.label)
            .collect()
    };
    let deadline = Instant::now() + REMOVAL_BOUND;
    while !still_listed(&ps).is_empty() {
        assert!(
            Instant::now() < deadline,
            "REMOVAL: {REMOVAL_BOUND:?} after a {participants}-participant meeting, all of it \
             connected to the run-owned MH alone, declared {participants} x {slots} audio slots \
             (more than that handler's stream ceiling of {ceiling}), {} participant(s) still \
             list the handler in their MediaHandlerSet: {:?}. The meeting asked for more streams \
             than the handler may carry and kept the handler. This test does not observe why; \
             the two halves are proven in \
             crates/mh-service/tests/stream_admission_integration.rs (MH refuses the policy \
             that crosses its ceiling) and \
             crates/mc-service/tests/handler_detection_integration.rs (MC removes a handler \
             that refuses its push for capacity).",
            still_listed(&ps).len(),
            still_listed(&ps)
        );
        for (i, p) in ps.iter_mut().enumerate() {
            read_checked("REMOVAL", i, p, &owned, READ_SLICE, &mut observed).await;
        }
    }
    for p in &ps {
        assert!(
            p.sets.current().is_some(),
            "REMOVAL: {} never received a MediaHandlerSet",
            p.label
        );
    }
    // Not vacuous: the meeting's slots WERE filled on the owned handler (and,
    // by `check_view`, on no other) before it was removed.
    assert!(
        !observed.filled_on_owned.is_empty(),
        "REMOVAL (streams-on-owned): no participant received a StreamAssignments with a filled \
         audio slot — the placement check saw nothing"
    );
    eprintln!(
        "S9: every participant's set dropped the run-owned MH; participants were told of {} \
         distinct filled slots on it (MC's intent — NOT admissions; ceiling {ceiling})",
        observed.filled_on_owned.len()
    );

    // ---- GAUGES: ratio and threshold present on every instance -------------
    // FLEET-WIDE and read-only: every live MH pod, the owned one included. A
    // PRESENCE check and a config-gauge equality, so no other test's traffic
    // can change the verdict — and the long-lived baseline pods are the ones
    // most likely to predate a ConfigMap. The ratio's VALUE is derived from
    // process-wide admission counters and is not read: `gauge_by_pods` fails
    // unless every pod publishes the series, and that is all that is asserted.
    let _present = gauge_by_pods(
        &prom,
        "mh_media_stream_admission_rejection_ratio",
        &mh_pods,
        GAUGE_PRESENT_BOUND,
    )
    .await;
    let deployed_threshold: f64 = {
        let raw = configmap_key(&mh_config, "MH_EGRESS_REJECTION_RATIO_THRESHOLD");
        raw.parse().unwrap_or_else(|e| {
            panic!("PRECONDITION: MH_EGRESS_REJECTION_RATIO_THRESHOLD={raw:?} is not a number: {e}")
        })
    };
    let thresholds = gauge_by_pods(
        &prom,
        "mh_media_stream_admission_rejection_ratio_threshold",
        &mh_pods,
        GAUGE_PRESENT_BOUND,
    )
    .await;
    for (instance, threshold) in &thresholds {
        assert!(
            (0.0..=1.0).contains(threshold),
            "GAUGES: {instance} publishes a threshold of {threshold}, outside 0..=1"
        );
        assert!(
            (threshold - deployed_threshold).abs() < 1e-12,
            "GAUGES: {instance} publishes threshold {threshold}, but the deployed ConfigMap \
             carries MH_EGRESS_REJECTION_RATIO_THRESHOLD={deployed_threshold}: the gauge must \
             publish the SAME field enforcement reads (or the pod predates the ConfigMap: \
             {REDEPLOY_HINT})."
        );
    }

    // ---- ALERT-JOIN-EMPTY: the gauge-vs-gauge alert expressions still JOIN ----
    // FLEET-WIDE and read-only (module doc): every live MH pod, the owned one
    // included. `MHMediaEgressBudgetExhausted` (`ratio > threshold`) and
    // `MHMediaEgressEdgeHeadroomLow` (`edges / ceiling > fraction`) are
    // one-to-one vector matches. A label added to ONE side empties the result,
    // and the rule then loads, evaluates and can never fire (env-test 33 cannot
    // see that). The probe is DERIVED from each rule's own `expr` in
    // mh-alerts.yaml, with its single comparison made `bool`. `bool` returns a
    // series whenever the label sets match, whatever the values, so this proves
    // each join is non-empty on every instance without crossing a threshold, and
    // it follows the rule if the rule changes shape.
    let mh_rules_path = repo_root().join(RULES_DIR).join("mh-alerts.yaml");
    let mh_rules = std::fs::read_to_string(&mh_rules_path).unwrap_or_else(|e| {
        panic!(
            "COULD-NOT-EVALUATE: cannot read {}: {e}",
            mh_rules_path.display()
        )
    });
    for alert in [
        "MHMediaEgressBudgetExhausted",
        "MHMediaEgressEdgeHeadroomLow",
    ] {
        let expr = alert_expr_in_yaml(&mh_rules, alert).unwrap_or_else(|| {
            panic!("COULD-NOT-EVALUATE: no alert `{alert}` with an expr in mh-alerts.yaml")
        });
        let expr = expr.trim();
        assert_eq!(
            expr.matches(" > ").count(),
            1,
            "COULD-NOT-EVALUATE: `{alert}`'s expr `{expr}` does not contain exactly one ` > `, \
             so the join probe cannot be derived from it; update this probe with the rule"
        );
        let join = expr.replacen(" > ", " > bool ", 1);
        // Keyed by instance; only WHICH instances returned a series is read
        // (the `bool` comparison's 0/1 values are never looked at).
        let joined = prom.instance_counter_map(&join).await;
        // Per POD, not a bare count: a count could be met by a stale or extra
        // instance standing in for a pod whose series is missing.
        let unmatched: Vec<String> = mh_pods
            .iter()
            .filter(|pod| instance_for_pod_ip(&joined, &pod.ip).is_none())
            .map(|pod| format!("{} ({})", pod.name, pod.ip))
            .collect();
        let extra: Vec<&String> = joined
            .keys()
            .filter(|instance| !mh_pods.iter().any(|pod| instance_is_pod(instance, &pod.ip)))
            .collect();
        assert!(
            unmatched.is_empty() && extra.is_empty() && joined.len() == mh_pods.len(),
            "ALERT-JOIN-EMPTY: `{join}` ({alert}'s comparison) matched {} instance(s) for {} live \
             MH pod(s). Live pods with NO joined series: {unmatched:?}. Joined instances that are \
             no live MH pod: {extra:?}. A pod missing here means the two gauges' label sets have \
             diverged, so the alert can never fire. Both must carry exactly key_custody plus the \
             scrape labels (crates/mh-service/src/observability/metrics.rs). Matched: {joined:?}",
            joined.len(),
            mh_pods.len()
        );
    }

    // ---- AFTER-REMOVAL / END: inside the leg, before the owned MH goes ------
    // Graceful leaves, ONE AT A TIME, newest participant first. After each,
    // every participant still in the meeting reads through the checked reader
    // up to MC's ParticipantLeft for it — so everything it was sent between
    // losing the handler and that roster message has been checked for a filled
    // slot (there must be none: `check_view`). The first to leave gets no such
    // round (module doc).
    drop(media);
    // The meeting-end proof's positive control, taken while everyone is
    // still joined (no pod changes from here on).
    let end = EndProbe::open(&cluster, &prom).await;
    let witness = end.witness("S9 END", &ps).await;
    while let Some(leaver) = ps.pop() {
        let departed_label = leaver.label;
        let departed_id = leaver.join.participant_id.clone();
        leaver.leave();
        for (i, p) in ps.iter_mut().enumerate() {
            read_checked_until_left(i, p, &owned, (departed_label, &departed_id), &mut observed)
                .await;
        }
    }
    // THIS meeting proved ended: no serving MH holds it any more (module doc
    // §Cleanup).
    end.await_ended("S9 END", &[witness]).await;
}
