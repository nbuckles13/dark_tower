//! Env-test: MH egress-budget exhaustion on the live Kind cluster — scenario
//! S9, MH half (story 2 task 8; R-19; ADR-0036 §11 "Admission control is keyed
//! on egress bandwidth, not connection count").
//!
//! ONE `#[tokio::test]` brings up ONE run-owned MH, places ONE meeting on it
//! and drives THAT handler past the DEPLOYED stream ceiling through REAL GC/MC
//! joins, then asserts it refused admission and counted it. Every failure
//! message names its phase: PRECONDITION / JOIN-FANOUT / ADMISSION / GAUGES /
//! ALERT-JOIN-EMPTY (and the fixtures' own tokens for the MH pool, the
//! placement search and the meeting end) — so a flaky join is triaged as the
//! environment, never as admission logic.
//!
//! # The overload happens ONLY on an MH this run owns
//!
//! A handler at its ceiling refuses every new stream and drops out of GC
//! placement, so overloading a BASELINE MH starves every other media suite and
//! couples them through its counters. This test therefore uses resources it
//! owns and can uniquely identify:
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
//!   not assumed: every FILLED slot in every `StreamAssignments` a participant
//!   receives must name the owned handler (at least one must be seen), and no
//!   baseline pod's `rejected_stream_ceiling` may move.
//! - MC answers the refusal by declaring the handler impaired (`apply_lag`,
//!   cause `stream_ceiling`), REMOVING it from the meeting's set, releasing the
//!   meeting on it and asking GC for a replacement (mc-service
//!   `media_routing/handler_health.rs` and `replacement.rs`; observed on the
//!   live cluster within about two seconds of the first refusal). That does
//!   not move the load: the survivor and any replacement are handlers no
//!   participant here ever dials, so they carry a registration and no stream.
//!   It does bound what this test may assert about the owned MH afterwards —
//!   its occupancy gauges fall back to their baseline, so only its monotonic
//!   admission counters are read after the overload.
//! - Every per-pod read (ceiling, edges, registered meetings, the admission
//!   counters) is pinned to the owned pod's IP. A fresh
//!   run-owned MH holds exactly the meeting under test (asserted from its
//!   `mh_media_registered_meetings` once the meeting is placed, and never more
//!   than it afterwards), so its counter deltas are this meeting's and its
//!   baselines need no settling.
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
//! `mh_media_egress_stream_ceiling`, the per-subscriber slot cap from the
//! deployed MC ConfigMap. Each participant declares `S = min(P - 1,
//! MC_MAX_AUDIO_RECEIVE_SLOTS)` audio slots and `P` is the smallest participant
//! count with `P * S > 2 * ceiling` (`size_s9_meeting`). That is the
//! pigeonhole bound for a meeting spread over two handlers by ANY edge chooser;
//! here every stream is on ONE handler, so the meeting is over-sized by about
//! a factor of two. That is deliberate: the sizing and the economic participant
//! limit (`MAX_S9_PARTICIPANTS`) live in `env_tests::fixtures::egress_admission`,
//! their ONE home, because `01_mh_deployment_config.rs` bounds the Kind budget
//! from ABOVE against the same limit. The figures are derived at run time and
//! printed as the `S9:` line, never recorded here (a restated ceiling goes
//! stale the moment the profile or MH's overhead constant moves): P AC
//! registrations, P MH sessions, and the owned handler briefly carries up to a
//! ceiling's worth of concurrent egress streams during this test.
//!
//! # Which guard trips — asserted, not assumed
//!
//! MH checks the stream ceiling BEFORE the aggregate edge bound, and refuses to
//! boot when the ceiling exceeds that bound; the per-meeting egress-stream
//! bound is a request-validation step that would count `rejected_invalid`, a
//! DIFFERENT label. The PRECONDITION phase asserts from the live ConfigMap
//! (the ONE generation every MH pod, the owned one included, runs) that neither
//! other bound can trip first, and the ADMISSION phase keys on the exact
//! `rejected_stream_ceiling` label alone (never summed with
//! `mh_media_policy_applies_total`). The positive control is on the SAME pod:
//! the owned MH's `admitted` rose too, so the refusal is the ceiling binding,
//! not a handler refusing everything. Assertions are deltas from the owned
//! pod's pre-placement values, never an exact admission count.
//!
//! # No wall-clock gate
//!
//! Counters are polled to a bound (`poll_until_pinned_instance`); nothing
//! sleeps-then-asserts, and no latency is asserted. The rejection RATIO gauge
//! is asserted for presence and range only: MH is scraped on its job's
//! `scrape_interval` (`infra/kubernetes/observability/prometheus.yml`), which
//! is not aligned with the ratio's window buckets, so a transient ratio value
//! can be invisible.
//!
//! # The one fleet-wide phase
//!
//! ALERT-JOIN-EMPTY evaluates the two gauge-vs-gauge MH alert expressions over
//! EVERY live MH pod (the owned one included). It is read-only and asserts only
//! that the label sets match per pod, whatever the values, so it does not
//! depend on any other suite being quiet.
//!
//! # Cleanup — inside the leg
//!
//! The meeting ends INSIDE the leg, before the scaffold tears the owned MH
//! down: every participant leaves gracefully and MC's end and release of THIS
//! meeting (and of every placement miss) are proved from per-meeting Loki
//! lines (`meeting_end::leave_and_await_ended`). A meeting still live at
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

use std::sync::Arc;
use std::time::Duration;

use env_tests::fixtures::alert_rules_loaded::{alert_expr_in_yaml, RULES_DIR};
use env_tests::fixtures::egress_admission::{
    max_s9_feasible_ceiling, size_s9_meeting, MAX_S9_PARTICIPANTS,
};
use env_tests::fixtures::kube::{
    configmap_key, configmap_name_for_all, configmap_name_for_selector, configmap_u64,
    live_mh_pods, MC_INSTANCES, MH_SELECTOR, REDEPLOY_HINT,
};
use env_tests::fixtures::loki::require_loki;
use env_tests::fixtures::mc_session::{JoinDeclaration, MhSession};
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::metrics::{
    format_instance_map, gauge_by_pods, instance_for_pod_ip, instance_is_pod,
    poll_until_pinned_instance, settled_baseline, PINNED_METRIC_BOUND,
};
use env_tests::fixtures::mh_pool::MhPool;
use env_tests::fixtures::owned_placement::{live_placement_attempts, place_on_owned};
use env_tests::fixtures::participant::{reach, slots_of, Participant, AUDIO};
use env_tests::fixtures::resilience_legs::{
    connected_cluster, pinned, MH_REGISTERED_MEETINGS, POLL,
};
use env_tests::fixtures::{AuthClient, GcClient, PrometheusClient};
use env_tests::repo_root;
use proto_gen::dark_tower::signaling::v1::server_message;
use serial_test::serial;

/// Rig bound on MC pushing, MH refusing, and Prometheus scraping the count.
const ADMISSION_BOUND: Duration = Duration::from_secs(120);

/// How long one participant's signalling stream must stay quiet before the
/// drain moves on (a cadence, not a bound on MC).
const DRAIN_QUIET: Duration = Duration::from_millis(500);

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

fn admission_promql(outcome: &str) -> String {
    format!("sum by (instance) (mh_media_stream_admission_total{{outcome=\"{outcome}\"}})")
}

/// Bound on a config gauge appearing for every live MH pod (a scrape or two).
const GAUGE_PRESENT_BOUND: Duration = Duration::from_secs(60);

/// An eagerly-published MH gauge, read from the pod at `pod_ip` and no other
/// (`resilience_legs::pinned`: absence is a presence failure, never a zero).
async fn owned_gauge(prom: &PrometheusClient, metric: &str, pod_ip: &str, phase: &str) -> f64 {
    pinned(
        prom,
        &format!("max by (instance) ({metric})"),
        pod_ip,
        &format!("{phase} (owned MH `{metric}`)"),
    )
    .await
}

/// Read every participant's signalling stream until it is quiet (so MC is
/// never back-pressured by an unread client), keeping each participant's view
/// and handler sets current, and CHECK what it carries: every FILLED audio slot
/// names the owned handler (module doc: nobody is connected to anything else).
/// Returns how many filled slots were seen, so the caller can refuse a vacuous
/// pass.
async fn drain_on_owned(phase: &str, ps: &mut [Participant], owned: &str) -> usize {
    let mut filled = 0;
    for p in ps.iter_mut() {
        while let Some(m) = p
            .session
            .try_read(DRAIN_QUIET)
            .await
            .and_then(|m| m.message)
        {
            match m {
                server_message::Message::MediaHandlerSet(set) => p.sets.apply(&set),
                server_message::Message::StreamAssignments(view) => {
                    // `None` once MC has removed the refusing handler from the
                    // set (module doc): from then on NO slot may be filled.
                    let owned_ref = p.sets.ref_for_url(owned);
                    for a in slots_of(&view, AUDIO) {
                        if a.sender_id.is_none() {
                            continue;
                        }
                        assert!(
                            owned_ref == Some(a.handler_ref),
                            "{phase}: {}'s slot {} is filled on handler_ref {}, not the run-owned \
                             MH ({owned}, handler_ref {owned_ref:?} in its current set {:?}). No \
                             participant opened a session to any other handler, so MC placed an \
                             edge on a handler it never observed the pair on — and this \
                             meeting's load is now on a BASELINE MH.",
                            p.label,
                            a.slot_id,
                            a.handler_ref,
                            p.sets.urls()
                        );
                        filled += 1;
                    }
                    p.view = Some(view);
                }
                server_message::Message::Error(e) => {
                    panic!("{phase}: MC rejected {}'s request: {}", p.label, e.message)
                }
                // Roster traffic and directives. Nothing is logged: it carries names.
                _ => {}
            }
        }
    }
    filled
}

/// `#[serial]`: this binary mutates the MH pool (`env_tests::resilience_hygiene`
/// requires every test in a pool-mutating binary to be serialized).
#[tokio::test]
#[serial]
async fn test_mh_refuses_admission_past_the_deployed_stream_ceiling() {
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
    // The leg ends through the Loki-proved meeting end: fail now without Loki.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);

    // ---- PRECONDITION: the run-owned MH, and everything read from it --------
    let slot = pool.up_scraped(&prom).await;
    let owned = slot.address.clone();
    let pod_ip = slot.pod_ip.clone();
    // EVERY live MH pod, found by label ONCE (no fixed name or count), AFTER
    // the owned one is up: the owned pod must be one of them (the pin names a
    // live handler), and the rest are the baseline pods this test must not load.
    let mh_pods = live_mh_pods().await;
    assert!(
        mh_pods.iter().any(|p| p.ip == pod_ip),
        "PRECONDITION: the run-owned MH (slot {}, pod {}, {pod_ip}) is not among the live MH \
         pods {:?}",
        slot.slot,
        slot.pod,
        mh_pods.iter().map(|p| (&p.name, &p.ip)).collect::<Vec<_>>()
    );
    let baseline_pods: Vec<_> = mh_pods.iter().filter(|p| p.ip != pod_ip).collect();

    let ceiling = {
        let v = owned_gauge(
            &prom,
            "mh_media_egress_stream_ceiling",
            &pod_ip,
            "PRECONDITION",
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
         {} streams, all on the run-owned handler; the per-meeting bound (rejected_invalid) could \
         trip instead of the stream ceiling and make this test vacuous.",
        participants * slots
    );
    let edge_bound = configmap_u64(&mh_config, "MH_MAX_TOTAL_EGRESS_EDGES");
    assert!(
        edge_bound >= ceiling,
        "PRECONDITION: MH_MAX_TOTAL_EGRESS_EDGES={edge_bound} is below the stream ceiling \
         {ceiling}; MH refuses to boot in that state, so the running pods predate the ConfigMap; \
         {REDEPLOY_HINT}."
    );
    eprintln!(
        "S9: ceiling={ceiling} slot_cap={slot_cap} -> {participants} participants x {slots} slots"
    );

    // The owned MH before anything is placed on it. It is fresh, and a
    // placement miss never lands on it, so these values move only for the
    // meeting under test — no settling needed.
    let edges_before = owned_gauge(&prom, "mh_media_egress_edges", &pod_ip, "PRECONDITION").await;
    let registered_before = pinned(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        "PRECONDITION (owned MH registered-meetings baseline)",
    )
    .await;
    #[expect(
        clippy::cast_precision_loss,
        reason = "ceiling and slots are small integers, far below 2^53"
    )]
    let (ceiling_f, slots_f) = (ceiling as f64, slots as f64);
    assert!(
        ceiling_f - edges_before >= slots_f,
        "PRECONDITION (foreign-mh-activity): the freshly started run-owned MH already carries \
         {edges_before} of {ceiling} streams ({registered_before} meetings), leaving less than \
         one participant's {slots} slots — something other than this test placed load on it, and \
         the positive control (an ADMITTED decision) could starve."
    );
    let admitted_before = pinned(
        &prom,
        &admission_promql("admitted"),
        &pod_ip,
        "PRECONDITION (owned MH admitted baseline)",
    )
    .await;
    let rejected_before = pinned(
        &prom,
        &admission_promql("rejected_stream_ceiling"),
        &pod_ip,
        "PRECONDITION (owned MH rejected_stream_ceiling baseline)",
    )
    .await;
    eprintln!(
        "S9: run-owned MH slot {} ({owned}, pod {pod_ip}): {edges_before}/{ceiling} streams, \
         {registered_before} meetings, admitted {admitted_before}, rejected {rejected_before}",
        slot.slot
    );
    // The fleet's refusals, settled: the baseline pods' values are compared
    // after the overload (they must not have moved).
    let fleet_rejected_before = settled_baseline(
        &prom,
        &admission_promql("rejected_stream_ceiling"),
        ADMISSION_BOUND,
        "the admission assertion under test",
    )
    .await;

    // ---- JOIN-FANOUT: one meeting ON THE OWNED MH, real GC -> MC joins ------
    let attempts = live_placement_attempts(&pool).await;
    let users = usize::try_from(participants).expect("participant count fits usize");
    let (first, meeting) = place_on_owned(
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
    // The owned MH holds exactly the meeting under test.
    poll_until_pinned_instance(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        PINNED_METRIC_BOUND,
        POLL,
        "JOIN-FANOUT (registered-on-owned)",
        "the meeting registered on the owned MH (baseline + 1)",
        |v| (v - registered_before - 1.0).abs() < f64::EPSILON,
    )
    .await;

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
    let mut media: Vec<MhSession> = Vec::new();
    for p in &ps {
        media.push(reach("JOIN-FANOUT", p, &owned).await);
    }

    // Every participant declares S audio slots (ids 0..S). Declarations are
    // the structural changes that make MC re-render and push to the handler.
    let slot_ids: Vec<u32> = (0..u32::try_from(slots).expect("slot count fits u32")).collect();
    for p in &mut ps {
        p.declare(&slot_ids, &[]).await;
    }
    let mut filled = drain_on_owned("JOIN-FANOUT", &mut ps, &owned).await;

    // ---- ADMISSION: refused and counted ON THE OWNED POD --------------------
    let rejected_after = poll_until_pinned_instance(
        &prom,
        &admission_promql("rejected_stream_ceiling"),
        &pod_ip,
        ADMISSION_BOUND,
        Duration::from_secs(3),
        &format!(
            "ADMISSION: the run-owned MH did not count mh_media_stream_admission_total\
             {{outcome=\"rejected_stream_ceiling\"}} after a {participants}-participant meeting, \
             all of it connected to that handler alone, was driven past its stream ceiling of \
             {ceiling} (baseline {rejected_before}). Check MH's `mh.session.policy` WARN with \
             reason egress_stream_ceiling_exceeded and mh_media_policy_applies_total{{outcome}}"
        ),
        "above its pre-placement baseline",
        |v| v > rejected_before,
    )
    .await;
    // Positive control, on the SAME pod: the handler that refused also
    // ADMITTED, so the refusal is the ceiling binding, not a handler refusing
    // everything.
    let admitted_after = poll_until_pinned_instance(
        &prom,
        &admission_promql("admitted"),
        &pod_ip,
        ADMISSION_BOUND,
        Duration::from_secs(3),
        &format!(
            "ADMISSION (positive control): the run-owned MH refused (rejected_stream_ceiling \
             {rejected_before} -> {rejected_after}) but never counted an ADMITTED decision \
             (baseline {admitted_before}). The refusing handler never admitted below the ceiling, \
             so the rejection proves less than it seems"
        ),
        "above its pre-placement baseline",
        |v| v > admitted_before,
    )
    .await;
    eprintln!(
        "S9: on the run-owned MH, admitted {admitted_before} -> {admitted_after}, \
         rejected_stream_ceiling {rejected_before} -> {rejected_after}"
    );

    // Those decisions are THIS meeting's: the owned MH holds no meeting but
    // the one under test — or none at all, once MC has answered the refusal by
    // removing the handler and releasing the meeting on it (module doc).
    let registered_now = pinned(
        &prom,
        MH_REGISTERED_MEETINGS,
        &pod_ip,
        "ADMISSION (registered-exclusive)",
    )
    .await;
    assert!(
        registered_now <= registered_before + 1.0,
        "ADMISSION (foreign-mh-activity): the owned MH holds {registered_now} meetings, expected \
         at most the one under test (baseline {registered_before} + 1), so its admission counters \
         are not this meeting's alone"
    );

    // The meeting's streams are on the owned MH and nowhere else: every filled
    // slot any participant was told about names it (checked inside the drain),
    // and at least one was seen — the ADMITTED decisions above mean MC placed
    // edges, so zero filled slots is a vacuous check, not a pass.
    filled += drain_on_owned("ADMISSION", &mut ps, &owned).await;
    assert!(
        filled > 0,
        "ADMISSION (streams-on-owned): no participant received a StreamAssignments with a filled \
         audio slot, though the owned MH admitted streams — the placement check saw nothing"
    );
    // ...and no BASELINE MH refused anything: the overload stayed on the MH
    // this run owns. Presence first (the series is zero-initialised at MH
    // start, so a missing one is a scrape fault, never "unchanged").
    let fleet_rejected_after = prom
        .instance_counter_map(&admission_promql("rejected_stream_ceiling"))
        .await;
    for pod in &baseline_pods {
        let read = |map, when: &str| {
            instance_for_pod_ip(map, &pod.ip)
                .map(|(_, v)| v)
                .unwrap_or_else(|| {
                    panic!(
                        "ADMISSION (baseline-presence): no rejected_stream_ceiling series for \
                         baseline MH pod {} ({}) {when} — zero-initialised at MH start, so this \
                         is a scrape fault, not zero",
                        pod.name, pod.ip
                    )
                })
        };
        let (before, after) = (
            read(&fleet_rejected_before, "before the overload"),
            read(&fleet_rejected_after, "after the overload"),
        );
        #[expect(
            clippy::float_cmp,
            reason = "counter values of small integers are exact in f64"
        )]
        let unmoved = before == after;
        assert!(
            unmoved,
            "ADMISSION (baseline-untouched): baseline MH pod {} ({}) counted \
             rejected_stream_ceiling {before} -> {after} while this test overloaded only its \
             run-owned MH. Either this meeting's streams reached a baseline handler, or another \
             meeting drove one to its ceiling. Before {}, after {}",
            pod.name,
            pod.ip,
            format_instance_map(&fleet_rejected_before),
            format_instance_map(&fleet_rejected_after)
        );
    }

    // ---- GAUGES: ratio and threshold present on every instance -------------
    // FLEET-WIDE and read-only: every live MH pod, the owned one included. A
    // range check and a config-gauge equality, so no other test's traffic can
    // change the verdict — and the long-lived baseline pods are the ones most
    // likely to predate a ConfigMap. (No occupancy assertion on the owned pod:
    // MC removes the refusing handler and releases the meeting on it within
    // seconds, so its `mh_media_egress_edges` is back at baseline before a
    // scrape need have seen it.)
    let ratios = gauge_by_pods(
        &prom,
        "mh_media_stream_admission_rejection_ratio",
        &mh_pods,
        GAUGE_PRESENT_BOUND,
    )
    .await;
    for (instance, ratio) in &ratios {
        assert!(
            (0.0..=1.0).contains(ratio),
            "GAUGES: {instance} publishes a rejection ratio of {ratio}, outside 0..=1"
        );
    }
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

    // ---- END: inside the leg, before the scaffold tears the owned MH down ---
    // Graceful leaves, then THIS meeting (and every placement miss) proved
    // ended and released on MC (module doc §Cleanup).
    drop(media);
    leave_and_await_ended("S9 END", &cluster, &prom, ps, meeting.missed).await;
}
