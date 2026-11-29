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
//! from `mh.sh list --json` (whose address is the slot ConfigMap's). The dial
//! proof itself is ONE fixture, shared with R-28
//! (`42_mh_address_invariant.rs`) and every pool leg's post-leg invariant:
//! `mh_address::assert_each_address_reaches_its_own_handler`. Everything it
//! observes is on its OWN meetings and sessions; no Prometheus series and no
//! log line is read:
//!
//! - the CLIENT completing the handshake proves both directions of UDP;
//! - WHICH MH answered is read from the admission decision. The fixture joins
//!   a meeting and holds, from MC, one `media_dial` token per handler of its
//!   set, each audience-bound to that handler's own id (ADR-0039 §5; MH
//!   compares `aud` with its process's handler id,
//!   `crates/mh-service/src/auth/mod.rs`). At each slot's address, every PEER
//!   handler's token is closed `WRONG_HANDLER` — a code MH sends only after
//!   verifying the token's signature with this meeting's dial key, so the
//!   listener is an MH holding this meeting and is NOT that peer — while the
//!   session opened FIRST with the slot's OWN token is still open one
//!   admission window after those closes (`mh_close::assert_held_until`). A
//!   crossed mapping (template vs table drift) fails both ways round: the own
//!   token is refused and a peer's is not.
//!
//! GC assigns one meeting only `GC_MH_INITIAL_HANDLERS_PER_MEETING` handlers,
//! so with more serving slots than that the fixture creates meetings until
//! every serving slot appeared in a set (a derived attempt count); each
//! meeting is ended and its end proved (`fixtures/meeting_end.rs`) before the
//! next. At least two serving slots are needed ("and no other" is a peer's
//! token being refused): fewer is a loud PRECONDITION, never a skip.
//! Nothing here depends on what else dials an MH meanwhile.
//!
//! # Verdicts
//!
//! `R27 slot-design-failure` (handshake failed, or the slot's own token was
//! refused there, or a peer's was not): the hostPort slot design does not hold
//! on this substrate. ESCALATE — do not work around it (no node-direct
//! fallback, no retry). `R27 not-host-published`: the slot address is
//! the node or pod IP, so this run would not exercise the publish leg
//! (PRECONDITION). `R27 slot-not-placed`: a serving MH never appeared in a
//! handler set, so its address could not be dialled with its own token.
//! Unoccupied slots' mappings are covered only by the helper's
//! template == table drift test, not by delivery (residual).
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use std::collections::BTreeMap;

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::kube::{settled_serving_pods, MH_POD_SETTLE, MH_SELECTOR};
use env_tests::fixtures::mh_address::{
    address_authority, assert_each_address_reaches_its_own_handler, DialVerdict, SlotTarget,
};
use env_tests::fixtures::mh_pool;
use env_tests::fixtures::participant::TRIAGE_HANDLER_SET;
use env_tests::NAMESPACE;
use serde_json::Value;

/// R-27's reading of a dial failure: the slot design itself.
const R27_DIAL: DialVerdict = DialVerdict {
    requirement: "R27",
    token: "slot-design-failure",
    action: "The hostPort slot design does not hold on this substrate. ESCALATE; do not work \
             around it (no node-direct fallback, no retry)",
};

#[tokio::test]
async fn udp_to_each_serving_slot_reaches_that_slots_mh() {
    let (doc, _) =
        settled_serving_pods(MH_SELECTOR, MH_POD_SETTLE.timeout(), "mh-pods-unserving").await;
    let pool = mh_pool::list();
    let serving = pool.serving();
    // Before anything is created: at least the baseline is serving. (That a
    // PEER handler exists is the dial fixture's own PRECONDITION.)
    assert!(
        serving.len() >= pool.baseline as usize,
        "{TRIAGE_HANDLER_SET}: R27 PRECONDITION — {} serving slot(s) for baseline {}: inspect \
         `$DT_MH_SH list`. Nothing was created",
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
    let targets: Vec<SlotTarget> = serving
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
            SlotTarget {
                slot: s.slot,
                address: s.address.clone(),
                pod,
            }
        })
        .collect();

    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    let meetings = assert_each_address_reaches_its_own_handler(&R27_DIAL, &cluster, &targets).await;
    println!(
        "R27 PASS: host-published UDP delivered to each of {} serving slot(s)' own MH (own dial \
         token held, every set peer's refused WRONG_HANDLER; {meetings} meeting(s)): {:?}",
        targets.len(),
        targets
            .iter()
            .map(|t| (t.slot, &t.address))
            .collect::<Vec<_>>()
    );
}
