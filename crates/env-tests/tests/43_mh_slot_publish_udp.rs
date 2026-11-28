//! R-27 publish leg (story 4; obligation inherited from gate zero, I-1): UDP
//! from the env-test RUNNER to the host gateway on each serving slot's Kind
//! UDP extraPortMapping is delivered end to end to THAT slot's MH.
//!
//! Gate zero (`41_gate_zero_hostport_policy.rs`) proved the hostPort DNAT +
//! policy leg node-direct; the host-publish leg (host gateway -> Kind node,
//! podman/WSL2 port publishing) was unproven until this test.
//!
//! # Evidence
//!
//! A bare datagram to MH is not observable, so the probe is a WebTransport
//! (QUIC) dial of the slot's `address` — exactly what a browser dials, read
//! from `mh.sh list --json` (whose address is the slot ConfigMap's; R-28,
//! `42_mh_address_invariant.rs`, proves the MH process in that slot's pod
//! advertises that value). Everything observed is on this test's OWN meeting
//! and its own sessions; no Prometheus series is read:
//!
//! - the CLIENT completing the handshake proves both directions of UDP;
//! - WHICH MH answered is read from the admission decision. The test joins one
//!   meeting and holds, from MC, one `media_dial` token per handler of its
//!   set, each audience-bound to that handler's own id (ADR-0039 §5; MH
//!   compares `aud` with its process's handler id,
//!   `crates/mh-service/src/auth/mod.rs`). At each slot's address, every PEER
//!   handler's token is closed `WRONG_HANDLER` — a code MH sends only after
//!   verifying the token's signature with this meeting's dial key, so the
//!   listener is an MH holding this meeting and is NOT that peer — while the
//!   session opened FIRST with the slot's OWN token is still open when those
//!   closes have arrived and stays open for the admission window after them
//!   (`mh_close::assert_held`, the window `46_mh_media_dial_admission.rs`
//!   uses). A crossed mapping (template vs table drift) fails both ways
//!   round: the own token is refused and a peer's is not.
//!
//! The test needs every serving slot in ONE meeting's handler set and at
//! least two of them: 2 <= serving slots <= GC's live
//! `GC_MH_INITIAL_HANDLERS_PER_MEETING` (read from the ConfigMap generation
//! the serving GC pods run). That is checked BEFORE anything is created;
//! anything else is a loud PRECONDITION, never a skip. The meeting it creates
//! is ended and its end proved (`fixtures/meeting_end.rs`).
//! Nothing here depends on what else dials an MH meanwhile (the accepted-
//! connection counter this test used to read did, which is why it had to be
//! alone in its binary; it no longer has to be).
//!
//! # Verdicts
//!
//! `R27 slot-design-failure` (handshake failed, or the slot's own token was
//! refused there, or a peer's was not): the hostPort slot design does not hold
//! on this substrate. ESCALATE — do not work around it (no node-direct
//! fallback, no retry). `R27 not-host-published`: the slot address is
//! the node or pod IP, so this run would not exercise the publish leg
//! (PRECONDITION). Unoccupied slots' mappings are covered only by the helper's
//! template == table drift test, not by delivery (residual).
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use std::collections::BTreeMap;
use std::time::Duration;

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::gc_client::GcClient;
use env_tests::fixtures::gc_fleet::{live_gc_pods, INITIAL_HANDLERS_KEY};
use env_tests::fixtures::kube::{
    blocking, configmap_u64, settled_serving_pods, MH_POD_SETTLE, MH_SELECTOR,
};
use env_tests::fixtures::loki::require_loki;
use env_tests::fixtures::mc_session::{self, try_connect_wt};
use env_tests::fixtures::meeting_end::leave_and_await_ended;
use env_tests::fixtures::mh_address::address_authority;
use env_tests::fixtures::mh_close::{assert_held, expect_session_close, CLOSE_WITHIN};
use env_tests::fixtures::mh_pool;
use env_tests::fixtures::participant::{dial_token_for, meeting_of, TRIAGE_HANDLER_SET};
use env_tests::fixtures::{AuthClient, PrometheusClient};
use env_tests::NAMESPACE;
use proto_gen::dark_tower::signaling::v1::MhCloseCode;
use serde_json::Value;

/// Bound on one client handshake (a lost Initial is retransmitted well inside it).
const HANDSHAKE_BOUND: Duration = Duration::from_secs(15);

/// One serving slot to probe: its address and its pod (for messages).
struct Target {
    slot: u32,
    address: String,
    pod: String,
}

#[tokio::test]
async fn udp_to_each_serving_slot_reaches_that_slots_mh() {
    let (doc, _) =
        settled_serving_pods(MH_SELECTOR, MH_POD_SETTLE.timeout(), "mh-pods-unserving").await;
    let pool = mh_pool::list();
    let serving = pool.serving();
    // The whole requirement, before anything is created: at least the
    // baseline is serving, there is a PEER handler ("and no other" needs a
    // token that must be refused), and ONE meeting's handler set can hold
    // every serving slot (GC's live per-meeting count, from the ConfigMap
    // generation its serving pods run — never a retyped number).
    let gc_pods = live_gc_pods().await;
    let per_meeting =
        blocking(move || configmap_u64(&gc_pods.configmap, INITIAL_HANDLERS_KEY)).await;
    assert!(
        serving.len() >= pool.baseline as usize
            && serving.len() >= 2
            && serving.len() as u64 <= per_meeting,
        "{TRIAGE_HANDLER_SET}: R27 PRECONDITION — {} serving slot(s) (baseline {}),          {INITIAL_HANDLERS_KEY}={per_meeting}: this test needs 2 <= serving slots <=          {INITIAL_HANDLERS_KEY}, and at least the baseline. Fewer than 2: \"and no other\" has          no peer handler whose token must be refused. More than {INITIAL_HANDLERS_KEY}: GC          assigns one meeting only that many handlers, so MC mints no dial token for the rest          (a leaked run-owned slot? `$DT_MH_SH list`). Nothing was created",
        serving.len(),
        pool.baseline
    );

    // Node and pod IPs by pod name, from kubectl (not mh.sh).
    let ips: BTreeMap<String, (String, String)> = doc
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                p.pointer("/metadata/name")?.as_str()?.to_string(),
                (
                    p.pointer("/status/hostIP")?.as_str()?.to_string(),
                    p.pointer("/status/podIP")?.as_str()?.to_string(),
                ),
            ))
        })
        .collect();
    let targets: Vec<Target> = serving
        .iter()
        .map(|s| {
            let pod = s.pod.clone().expect("serving slots have a pod");
            let (host_ip, pod_ip) = ips.get(&pod).cloned().unwrap_or_else(|| {
                panic!("PRECONDITION: mh.sh lists pod {pod} (slot {}) but kubectl -n {NAMESPACE} -l {MH_SELECTOR} does not", s.slot)
            });
            assert_eq!(
                s.pod_ip.as_deref(),
                Some(pod_ip.as_str()),
                "PRECONDITION: mh.sh and kubectl disagree on pod {pod}'s IP"
            );
            let (host, _) = address_authority(&s.address).unwrap_or_else(|e| {
                panic!("PRECONDITION: slot {}'s address is not dialable: {e}", s.slot)
            });
            assert!(
                host != host_ip && host != pod_ip,
                "R27 not-host-published: slot {}'s address {} dials the node ({host_ip}) or pod \
                 ({pod_ip}) directly, so this run would not exercise the Kind host-publish leg",
                s.slot,
                s.address
            );
            Target {
                slot: s.slot,
                address: s.address.clone(),
                pod,
            }
        })
        .collect();

    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    // The meeting this test creates is ended and its end proved from Loki:
    // an unavailable Loki fails here, before the meeting exists.
    require_loki(&cluster).await;
    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);

    // This test's own meeting: its handler set carries one audience-bound
    // dial token per handler. Held (joined) for the whole probe.
    let ps = meeting_of(&auth, &gc, "R27 Slot Publish", &["A"]).await;
    let a = &ps[0];
    let offered = a.offered();
    for t in &targets {
        assert!(
            offered.contains(&t.address),
            "{TRIAGE_HANDLER_SET}: R27 PRECONDITION — serving slot {} ({}, pod {}) is not in this \
             meeting's MediaHandlerSet {offered:?}, so MC minted no dial token for it, although \
             the {} serving slot(s) fit {INITIAL_HANDLERS_KEY}={per_meeting}: that MH is not \
             registered (or not selectable) at GC, or the pool changed since it was listed",
            t.slot,
            t.address,
            t.pod,
            targets.len()
        );
    }

    for Target { slot, address, pod } in &targets {
        // Handshake first, alone, so a transport failure is reported as one.
        let handshake = tokio::time::timeout(HANDSHAKE_BOUND, try_connect_wt(address))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "R27 slot-design-failure: slot {slot} ({address}, pod {pod}): no handshake \
                     within {HANDSHAKE_BOUND:?}. ESCALATE; do not work around."
                )
            });
        drop(handshake.unwrap_or_else(|e| {
            panic!(
                "R27 slot-design-failure: slot {slot} ({address}, pod {pod}): the client \
                 handshake failed: {e}. UDP from the runner to the host gateway on this slot's \
                 extraPortMapping did not complete a round trip. ESCALATE; do not work around."
            )
        }));

        // The slot's OWN token, dialled first and held.
        let own = mc_session::try_mh_connect(address, dial_token_for("R27", a, address).expose())
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "R27 slot-design-failure: slot {slot} ({address}, pod {pod}): the handshake \
                     completed a moment ago but the media dial failed: {e}. ESCALATE"
                )
            });

        // Every PEER handler's token, dialled at THIS slot's address, is
        // refused as another handler's.
        for peer in targets.iter().filter(|t| t.slot != *slot) {
            let ctx = format!(
                "R27 slot-design-failure: slot {slot} ({address}, pod {pod}) dialled with the \
                 token MC minted for slot {}'s handler ({}, pod {}) — anything but WRONG_HANDLER \
                 means the MH answering on this slot's address is not this slot's own (a crossed \
                 mapping) or does not hold this meeting. ESCALATE",
                peer.slot, peer.address, peer.pod
            );
            let wrong = mc_session::try_mh_connect(
                address,
                dial_token_for("R27", a, &peer.address).expose(),
            )
            .await
            .unwrap_or_else(|e| panic!("{ctx}: the dial itself failed: {e}"));
            expect_session_close(
                wrong.connection(),
                MhCloseCode::WrongHandler,
                CLOSE_WITHIN,
                &ctx,
            )
            .await;
        }

        // The own-token session, opened before those, is ADMITTED: still
        // open now that their closes have arrived, and held for the admission
        // window after them (one home for that window: `mh_close`).
        assert_held(
            own.connection(),
            &format!(
                "R27 slot-design-failure: slot {slot} ({address}, pod {pod}): the MH answering \
                 on this slot's address ended the session dialled with this slot's OWN \
                 handler's token, so it is not the handler registered at this address. ESCALATE"
            ),
        )
        .await;
        drop(own);
    }
    // End the meeting this test created, and prove MC ended and released it.
    leave_and_await_ended("R27 END", &cluster, &prom, ps, Vec::new()).await;
    println!(
        "R27 PASS: host-published UDP delivered to each of {} serving slot(s)' own MH (own dial \
         token held, every peer's refused WRONG_HANDLER): {:?}",
        targets.len(),
        targets
            .iter()
            .map(|t| (t.slot, &t.address))
            .collect::<Vec<_>>()
    );
}
