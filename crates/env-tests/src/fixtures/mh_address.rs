//! R-28: the MH address invariant (ADR-0039 §7 "Kind"): every live MH
//! incarnation owns a unique client-facing address — its slot's — for its
//! whole life. Two halves, one fixture ([`assert_addresses_unique`]):
//!
//! - the PURE structural verdict ([`check_address_invariant`]), unit-tested at
//!   Layer 4 against adverse inputs (every violation token below has a case
//!   that makes it fire);
//! - the DIAL PROOF ([`assert_each_address_reaches_its_own_handler`]), the
//!   same proof R-27 (`tests/43_mh_slot_publish_udp.rs`) makes, so both tests
//!   and every pool leg's post-leg invariant share it.
//!
//! # Evidence, and why it is not a tautology
//!
//! `mh.sh list --json` copies `address`/`host_port` from the slot ConfigMaps,
//! so it is used ONLY to enumerate (and is then cross-checked against
//! `kubectl`). Each pod's address is established from sources mh.sh does not
//! write into its own report:
//!
//! 1. the pod object (kubectl): its `dark-tower.io/mh-slot` label, the
//!    `configMapKeyRef` its advertise env var actually resolves through, and its
//!    webtransport port (named, UDP, and with NO `hostPort`);
//! 2. the slot ConfigMaps and the slot Services (the NodePort Service that
//!    publishes each slot's port for the pod carrying its label), read by
//!    label with kubectl (not via mh.sh);
//! 3. what a CLIENT is handed and what answers there (the dial proof). MH
//!    publishes the address it advertises in exactly one place a client can
//!    see: it registers it with GC, GC hands it to MC, and MC puts it in the
//!    `MediaHandlerSet` a participant receives, beside a `media_dial` token
//!    audience-bound to THAT handler's process id (ADR-0039 §5). So for a
//!    meeting this fixture joins itself: every serving slot's address is in
//!    some set it receives; the listener at that address ADMITS the token MC
//!    minted for the handler registered there (held open,
//!    `mh_close::assert_held_until`) and closes every other member's token
//!    `WRONG_HANDLER` — a code MH sends only after verifying the token's
//!    signature with this meeting's dial key. The process answering at slot
//!    k's address is therefore the one that advertised slot k's address, and
//!    is not the peer's.
//!
//! No log line is read: the MH startup line this module used to take the
//! advertised address from said what a process INTENDED to advertise; the set
//! a client receives is what it did advertise, as GC accepted it.
//!
//! # What the dial proof covers, and what it cannot
//!
//! - **A pod just restarted in place or replaced.** Covered. An MH turns
//!   Ready only after GC accepted its registration, and the fixture settles
//!   the pool first; a meeting created after that is handed the NEW process's
//!   id for the slot's address, and only the new process admits its token. A
//!   GC that still handed out the dead incarnation's id fails here
//!   (`WRONG_HANDLER` on the slot's own token) — a real defect, loudly.
//! - **More serving slots than one meeting's handler set.** Covered by
//!   creating meetings until every serving slot appeared in a set (GC picks
//!   `GC_MH_INITIAL_HANDLERS_PER_MEETING` handlers weighted-random): a
//!   DERIVED attempt count (`owned_placement::placement_attempts`), each
//!   meeting ended and proved ended before the next. The "is not the peer's"
//!   half is then shown per meeting, between the members of one set — not
//!   between every pair of slots. Two slots never co-placed are told apart by
//!   the structural half (one live pod per slot label, each slot's Service
//!   publishing that slot's own port for that label and no other).
//! - **NOT covered: a serving MH that GC never places.** A pod that is Ready
//!   but not selectable (unregistered, unhealthy at GC, or registered under
//!   another address) never appears in a set, so nothing can be dialled with
//!   its own token. That FAILS (`slot-not-placed`) — it is never skipped —
//!   but the failure cannot say which of those it is.
//! - **NOT covered: fewer than two serving slots, or one handler per
//!   meeting.** There is then no peer token to be refused, so "and no other"
//!   has nothing to show: a loud PRECONDITION.
//! - **NOT covered: unoccupied slots.** Nothing answers there; their
//!   ConfigMaps' uniqueness is the structural half's.
//! - A steady-state claim at the moment of the check, like every probe.
//!
//! # Tokens
//!
//! Every structural violation starts `R28 <token>:` with a token from
//! [`TOKENS`]; the vacuity cases (no pods, no slot ConfigMaps, an empty policy
//! selector) are PRECONDITIONs in the caller and the parse helpers, never
//! violations, so a "nothing to check" result cannot be triaged as a content
//! bug. The dial proof's failures carry the caller's verdict prefix and one
//! of [`SLOT_NOT_PLACED`] / [`FOREIGN_SET_ADDRESS`], or the caller's own
//! design-failure text.

use std::collections::{BTreeMap, BTreeSet};

use std::time::Duration;

use proto_gen::dark_tower::signaling::v1::MhCloseCode;
use serde_json::Value;

use crate::cluster::ClusterConnection;
use crate::fixtures::mc_session::JoinDeclaration;
use crate::fixtures::mc_session::{self, try_connect_wt};
use crate::fixtures::meeting_end::EndProbe;
use crate::fixtures::mh_close::{held_until, session_close, CLOSE_WITHIN, HELD_FOR};
use crate::fixtures::mh_pool::{PoolSnapshot, SlotState};
use crate::fixtures::owned_placement::{
    placement_attempts, INITIAL_HANDLERS_KEY, PLACEMENT_MISS_CEILING,
};
use crate::fixtures::participant::{
    try_dial_token_for, Participant, RegisteredUsers, TRIAGE_HANDLER_SET,
};
use crate::fixtures::{AuthClient, GcClient, PrometheusClient};

/// The MH container (template invariant; also the restart-alert key).
pub const MH_CONTAINER: &str = "mh-service";
/// The webtransport container port's name (each slot's Service targets it).
pub const WT_PORT_NAME: &str = "webtransport";
/// The advertise env var == the slot ConfigMap key carrying the address.
pub const ADDRESS_KEY: &str = "MH_WEBTRANSPORT_ADVERTISE_ADDRESS";
/// The slot ConfigMap key carrying the slot's host (== node == Service nodePort) port.
pub const HOST_PORT_KEY: &str = "MH_HOST_PORT";
/// The label every slot ConfigMap and every pool pod carries.
pub const SLOT_LABEL: &str = "dark-tower.io/mh-slot";
/// Every violation token, ONE list (a unit test pins that each fires).
pub const TOKENS: &[&str] = &[
    "pod-set-mismatch",
    "not-serving",
    "slot-label",
    "list-mismatch",
    "slot-configmap-missing",
    "ref-mismatch",
    "slot-service-mismatch",
    "pod-hostport",
    "address-port",
    "duplicate-address",
    "duplicate-hostport",
    "duplicate-slot-pod",
    "policy-labels",
];

/// One slot Service, as kubectl reads it: what publishes the slot's port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotService {
    pub slot: u32,
    pub name: String,
    pub kind: String,
    pub publish_not_ready: bool,
    /// The slot label value its selector requires (`None`: it selects on no
    /// slot, i.e. every MH pod).
    pub selects_slot: Option<String>,
    /// Its whole selector.
    pub selector: BTreeMap<String, String>,
    /// `(nodePort, protocol, targetPort)` of every port.
    pub ports: Vec<(Option<u16>, String, String)>,
}

/// PURE: `kubectl get services -l dark-tower.io/mh-slot -o json` -> one
/// [`SlotService`] per slot.
///
/// # Errors
/// No `items`, ZERO Services (the read observed nothing), a non-decimal slot
/// label, or two Services for one slot (mh.sh's `no-template` case).
pub fn slot_services(doc: &Value) -> Result<BTreeMap<u32, SlotService>, String> {
    let items = doc
        .get("items")
        .and_then(Value::as_array)
        .ok_or("slot Service list has no `items`")?;
    if items.is_empty() {
        return Err(format!(
            "no Service labelled {SLOT_LABEL}: deploy.sh renders one per slot"
        ));
    }
    let mut out = BTreeMap::new();
    for svc in items {
        let name = svc
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .ok_or("a slot Service has no metadata.name")?
            .to_string();
        let slot = label(svc, SLOT_LABEL)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("Service {name}: {SLOT_LABEL} is not a slot number"))?;
        let ports = svc
            .pointer("/spec/ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|p| {
                (
                    p.get("nodePort")
                        .and_then(Value::as_u64)
                        .and_then(|n| u16::try_from(n).ok()),
                    p.get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("TCP")
                        .to_string(),
                    // A numeric targetPort is rendered as its number.
                    p.get("targetPort")
                        .map(|tp| tp.as_str().map_or_else(|| tp.to_string(), str::to_string))
                        .unwrap_or_default(),
                )
            })
            .collect();
        let entry = SlotService {
            slot,
            name: name.clone(),
            kind: svc
                .pointer("/spec/type")
                .and_then(Value::as_str)
                .unwrap_or("ClusterIP")
                .to_string(),
            publish_not_ready: svc.pointer("/spec/publishNotReadyAddresses")
                == Some(&Value::Bool(true)),
            selects_slot: svc
                .pointer("/spec/selector")
                .and_then(|s| s.get(SLOT_LABEL))
                .and_then(Value::as_str)
                .map(str::to_string),
            selector: svc
                .pointer("/spec/selector")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect(),
            ports,
        };
        if let Some(prev) = out.insert(slot, entry) {
            return Err(format!(
                "slot {slot} has two Services ({} and {name}); exactly one per slot",
                prev.name
            ));
        }
    }
    Ok(out)
}

/// One slot ConfigMap, as kubectl reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotConfigMap {
    pub slot: u32,
    pub name: String,
    pub address: String,
    pub host_port: u16,
}

/// PURE: `kubectl get configmaps -l dark-tower.io/mh-slot -o json` -> one
/// [`SlotConfigMap`] per slot.
///
/// # Errors
/// No `items`, ZERO ConfigMaps (the read observed nothing), a non-decimal slot
/// label, a missing/invalid key, or two ConfigMaps for one slot (mh.sh's
/// `no-template` case; a retired generation left labelled).
pub fn slot_configmaps(doc: &Value) -> Result<BTreeMap<u32, SlotConfigMap>, String> {
    let items = doc
        .get("items")
        .and_then(Value::as_array)
        .ok_or("slot ConfigMap list has no `items`")?;
    if items.is_empty() {
        return Err(format!(
            "no ConfigMap labelled {SLOT_LABEL}: deploy.sh renders one per slot"
        ));
    }
    let mut out = BTreeMap::new();
    for cm in items {
        let name = cm
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .ok_or("a slot ConfigMap has no metadata.name")?
            .to_string();
        let slot = label(cm, SLOT_LABEL)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("ConfigMap {name}: {SLOT_LABEL} is not a slot number"))?;
        let data = |k: &str| {
            cm.pointer("/data")
                .and_then(|d| d.get(k))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("ConfigMap {name} (slot {slot}) has no {k}"))
        };
        let address = data(ADDRESS_KEY)?;
        let host_port = data(HOST_PORT_KEY)?
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| {
                format!("ConfigMap {name} (slot {slot}): {HOST_PORT_KEY} is not a port")
            })?;
        if let Some(prev) = out.insert(
            slot,
            SlotConfigMap {
                slot,
                name: name.clone(),
                address,
                host_port,
            },
        ) {
            return Err(format!(
                "slot {slot} has two ConfigMaps ({} and {name}); exactly one per slot",
                prev.name
            ));
        }
    }
    Ok(out)
}

/// PURE: the `(host, port)` of an `https://host:port[/...]` address. IPv6
/// hosts lose their brackets. The port is REQUIRED: a portless address is an
/// error, never a default (a client would dial 443, a port no slot owns).
///
/// # Errors
/// Not `https://`, an empty host, or no numeric non-zero port.
pub fn address_authority(address: &str) -> Result<(String, u16), String> {
    let rest = address
        .strip_prefix("https://")
        .ok_or_else(|| format!("address {address:?} is not https://"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = authority
        .rsplit_once(':')
        .filter(|(host, _)| !host.ends_with(':'))
        .ok_or_else(|| format!("address {address:?} has no port"))?;
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| format!("address {address:?} has no port"))?;
    let host = if let Some(inner) = host.strip_prefix('[') {
        inner
            .strip_suffix(']')
            .ok_or_else(|| format!("address {address:?} has an unclosed IPv6 bracket"))?
    } else if host.contains(':') {
        return Err(format!(
            "address {address:?}: an IPv6 host must be bracketed"
        ));
    } else {
        host
    };
    if host.is_empty() {
        return Err(format!("address {address:?} has an empty host"));
    }
    Ok((host.to_string(), port))
}

/// PURE: the port of an address ([`address_authority`]).
///
/// # Errors
/// As [`address_authority`].
pub fn address_port(address: &str) -> Result<u16, String> {
    address_authority(address).map(|(_, port)| port)
}

/// PURE R-28 structural verdict. `pods` are EVERY non-terminating
/// `app=mh-service` pod object (kubectl), `pool` is `mh.sh list --json`, `cms`
/// the slot ConfigMaps and `svcs` the slot Services
/// (kubectl), `policy_labels` the live `networkpolicy/mh-service`
/// `podSelector.matchLabels`. Returns every violation (empty = holds) and the
/// number of pods fully checked (the caller asserts it equals `pods.len()`).
#[must_use]
pub fn check_address_invariant(
    pool: &PoolSnapshot,
    pods: &[Value],
    cms: &BTreeMap<u32, SlotConfigMap>,
    svcs: &BTreeMap<u32, SlotService>,
    policy_labels: &BTreeMap<String, String>,
) -> (Vec<String>, usize) {
    let mut v: Vec<String> = Vec::new();
    let mut checked = 0usize;

    // (a) The pool mh.sh reports IS the set of MH pods kubectl sees.
    let kube_names: BTreeSet<&str> = pods.iter().map(pod_name).collect();
    let list_names: BTreeSet<&str> = pool.slots.iter().filter_map(|s| s.pod.as_deref()).collect();
    if kube_names != list_names {
        v.push(format!(
            "R28 pod-set-mismatch: kubectl -l app=mh-service sees {kube_names:?}, mh.sh list sees \
             {list_names:?}. An MH outside the slot pool (or a different cluster: mh.sh uses \
             kind-$DT_CLUSTER_NAME, kubectl the current context)"
        ));
    }
    let list_slots: BTreeSet<u32> = pool.slots.iter().map(|s| s.slot).collect();
    let cm_slots: BTreeSet<u32> = cms.keys().copied().collect();
    if list_slots != cm_slots {
        v.push(format!(
            "R28 list-mismatch: mh.sh list slots {list_slots:?} != slot ConfigMaps {cm_slots:?}"
        ));
    }
    for s in &pool.slots {
        if s.pod.is_some() && s.state != SlotState::Serving {
            v.push(format!(
                "R28 not-serving: slot {} is {:?} (pod {:?}); the invariant is checked on a \
                 settled pool",
                s.slot, s.state, s.pod
            ));
        }
    }

    // (d) Every SLOT's address and host port are unique (free slots included:
    // the next incarnation there inherits them).
    duplicates(
        cms.values().map(|c| (c.address.clone(), c.slot)),
        "duplicate-address",
        "slot ConfigMap address",
        &mut v,
    );
    duplicates(
        cms.values().map(|c| (c.host_port.to_string(), c.slot)),
        "duplicate-hostport",
        "slot host port",
        &mut v,
    );

    // (e) Every SLOT (free ones included) is published by exactly its own
    // Service: a NodePort on the slot's port, for the pod carrying the slot's
    // label and no other, reaching it while it starts and while it drains.
    for cm in cms.values() {
        if let Some(fault) = slot_service_fault(cm, svcs.get(&cm.slot)) {
            v.push(format!(
                "R28 slot-service-mismatch: slot {}: {fault}",
                cm.slot
            ));
        }
    }

    let mut slot_pods: Vec<(u32, String)> = Vec::new();
    for p in pods {
        let before = v.len();
        if let Some(seen) = check_pod(pool, p, cms, svcs, policy_labels, &mut v) {
            slot_pods.push((seen.slot, seen.name));
        }
        if v.len() == before {
            checked += 1;
        }
    }
    // (d) One live pod per slot: two would both be endpoints of the slot's
    // Service, i.e. two processes behind one address.
    duplicates(slot_pods.into_iter(), "duplicate-slot-pod", "slot", &mut v);
    (v, checked)
}

/// PURE: what is wrong with `svc` as slot `cm.slot`'s Service, if anything.
fn slot_service_fault(cm: &SlotConfigMap, svc: Option<&SlotService>) -> Option<String> {
    let Some(svc) = svc else {
        return Some(format!(
            "no Service labelled {SLOT_LABEL}={}: nothing publishes port {}",
            cm.slot, cm.host_port
        ));
    };
    let name = &svc.name;
    if svc.kind != "NodePort" {
        return Some(format!("Service {name} is type {}, not NodePort", svc.kind));
    }
    if !svc.publish_not_ready {
        return Some(format!(
            "Service {name} does not publishNotReadyAddresses: a draining MH would be unreachable"
        ));
    }
    if svc.selects_slot.as_deref() != Some(cm.slot.to_string().as_str()) {
        return Some(format!(
            "Service {name} selects {SLOT_LABEL}={:?}, not this slot: it would publish another \
             MH (or every MH) on this slot's port",
            svc.selects_slot
        ));
    }
    let want = (
        Some(cm.host_port),
        "UDP".to_string(),
        WT_PORT_NAME.to_string(),
    );
    if svc.ports != [want] {
        return Some(format!(
            "Service {name} ports (nodePort, protocol, targetPort) are {:?}; the slot needs \
             exactly one: ({}, UDP, {WT_PORT_NAME}) (its {HOST_PORT_KEY})",
            svc.ports, cm.host_port
        ));
    }
    None
}

/// What [`check_pod`] observed of one pod for the cross-pod uniqueness checks.
struct PodSeen {
    name: String,
    slot: u32,
}

/// Every per-pod R-28 check on ONE pod, pushing violations onto `v`. `None`
/// when the pod cannot be placed in a slot at all (no label, or a slot with no
/// ConfigMap): nothing slot-relative can then be checked.
fn check_pod(
    pool: &PoolSnapshot,
    pod: &Value,
    cms: &BTreeMap<u32, SlotConfigMap>,
    svcs: &BTreeMap<u32, SlotService>,
    policy_labels: &BTreeMap<String, String>,
    v: &mut Vec<String>,
) -> Option<PodSeen> {
    let name = pod_name(pod).to_string();
    // (b) slot label -> exactly that slot's ConfigMap.
    let Some(slot) = label(pod, SLOT_LABEL).and_then(|s| s.parse::<u32>().ok()) else {
        v.push(format!(
            "R28 slot-label: pod {name} has no numeric {SLOT_LABEL} label"
        ));
        return None;
    };
    let Some(cm) = cms.get(&slot) else {
        v.push(format!(
            "R28 slot-configmap-missing: pod {name} is labelled slot {slot}, which has no \
             slot ConfigMap"
        ));
        return None;
    };
    if let Some(entry) = pool.slots.iter().find(|s| s.slot == slot) {
        let ip = pod.pointer("/status/podIP").and_then(Value::as_str);
        if entry.pod.as_deref() != Some(name.as_str()) || entry.pod_ip.as_deref() != ip {
            v.push(format!(
                "R28 list-mismatch: pod {name} (ip {ip:?}) is labelled slot {slot}, but mh.sh \
                 list reports pod {:?} (ip {:?}) there",
                entry.pod, entry.pod_ip
            ));
        }
    }
    let c = container(pod);
    let env_ref = c
        .and_then(|c| c.get("env"))
        .and_then(Value::as_array)
        .and_then(|e| {
            e.iter()
                .find(|e| e.get("name").and_then(Value::as_str) == Some(ADDRESS_KEY))
        })
        .and_then(|e| e.pointer("/valueFrom/configMapKeyRef"));
    let ref_name = env_ref.and_then(|r| r.get("name")).and_then(Value::as_str);
    let ref_key = env_ref.and_then(|r| r.get("key")).and_then(Value::as_str);
    if ref_name != Some(cm.name.as_str()) || ref_key != Some(ADDRESS_KEY) {
        v.push(format!(
            "R28 ref-mismatch: pod {name} (slot {slot}) reads {ADDRESS_KEY} from ConfigMap \
             {ref_name:?} key {ref_key:?}; slot {slot}'s ConfigMap is {} (key {ADDRESS_KEY})",
            cm.name
        ));
    }
    let wt = c
        .and_then(|c| c.get("ports"))
        .and_then(Value::as_array)
        .and_then(|ps| {
            ps.iter()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(WT_PORT_NAME))
        });
    // The slot's Service targets the port NAMED webtransport, over UDP.
    let proto = wt
        .and_then(|p| p.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("TCP");
    if wt.is_none() || proto != "UDP" {
        v.push(format!(
            "R28 slot-service-mismatch: pod {name} (slot {slot}) has no UDP container port \
             named {WT_PORT_NAME} (found protocol {proto:?}): its slot's Service reaches nothing"
        ));
    }
    // The slot's Service actually selects THIS pod (a selector needing a label
    // the pod lacks gives the slot's address no endpoint).
    if let Some(svc) = svcs.get(&slot) {
        let unmet: Vec<String> = svc
            .selector
            .iter()
            .filter(|(k, val)| label(pod, k) != Some(val.as_str()))
            .map(|(k, val)| format!("{k}={val}"))
            .collect();
        if !unmet.is_empty() {
            v.push(format!(
                "R28 slot-service-mismatch: pod {name} (slot {slot}) lacks {unmet:?}, which \
                 Service {} selects on: the slot's address has no endpoint",
                svc.name
            ));
        }
    }
    // No hostPort, on any container: a UDP hostPort is published by the CNI
    // portmap plugin, which flushes the port's conntrack entries when a
    // replaced pod's sandbox is torn down again and cuts live connections.
    let host_ports: Vec<u64> = pod
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|c| {
            c.get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|p| p.get("hostPort").and_then(Value::as_u64))
        .collect();
    if !host_ports.is_empty() {
        v.push(format!(
            "R28 pod-hostport: pod {name} (slot {slot}) declares hostPort(s) {host_ports:?}; a \
             slot is published by its Service, never by a pod hostPort"
        ));
    }
    match address_port(&cm.address) {
        Ok(port) if port == cm.host_port => {}
        Ok(port) => v.push(format!(
            "R28 address-port: slot {slot}'s address {} is port {port}, but its \
             {HOST_PORT_KEY} is {} — a client would dial a port this slot does not own",
            cm.address, cm.host_port
        )),
        Err(e) => v.push(format!("R28 address-port: slot {slot}: {e}")),
    }
    // (c) that the PROCESS advertises its slot's address is the dial proof's
    // (`assert_each_address_reaches_its_own_handler`), not a structural read.
    // S1: the live MH NetworkPolicy selects this pod.
    let missing: Vec<String> = policy_labels
        .iter()
        .filter(|(k, val)| label(pod, k) != Some(val.as_str()))
        .map(|(k, val)| format!("{k}={val}"))
        .collect();
    if !missing.is_empty() {
        v.push(format!(
            "R28 policy-labels: pod {name} lacks networkpolicy/mh-service podSelector \
             labels {missing:?}: the MH policy does not govern it"
        ));
    }
    Some(PodSeen { name, slot })
}

fn duplicates<K: Ord + std::fmt::Display, W: std::fmt::Debug>(
    items: impl Iterator<Item = (K, W)>,
    token: &str,
    what: &str,
    v: &mut Vec<String>,
) {
    let mut seen: BTreeMap<K, Vec<W>> = BTreeMap::new();
    for (k, w) in items {
        seen.entry(k).or_default().push(w);
    }
    for (k, ws) in seen {
        if ws.len() > 1 {
            v.push(format!("R28 {token}: {what} {k} is shared by {ws:?}"));
        }
    }
}

fn pod_name(pod: &Value) -> &str {
    pod.pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed pod>")
}

fn label<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.pointer("/metadata/labels")
        .and_then(|l| l.get(key))
        .and_then(Value::as_str)
}

fn container(pod: &Value) -> Option<&Value> {
    pod.pointer("/spec/containers")
        .and_then(Value::as_array)?
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(MH_CONTAINER))
}

/// PURE: `networkpolicy/mh-service`'s `spec.podSelector.matchLabels`.
///
/// # Errors
/// Absent or EMPTY (an empty selector selects every pod, so a superset check
/// against it would be vacuous), or `matchExpressions` present (not evaluated
/// here, so refused rather than ignored).
pub fn policy_match_labels(policy: &Value) -> Result<BTreeMap<String, String>, String> {
    if policy
        .pointer("/spec/podSelector/matchExpressions")
        .is_some()
    {
        return Err("networkpolicy podSelector uses matchExpressions; not evaluated".to_string());
    }
    let labels: BTreeMap<String, String> = policy
        .pointer("/spec/podSelector/matchLabels")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    if labels.is_empty() {
        return Err(
            "networkpolicy podSelector.matchLabels is empty: the superset check would be vacuous"
                .to_string(),
        );
    }
    Ok(labels)
}

/// The client-facing address of EVERY live MH pod, discovered by label
/// (`kube::live_mh_pods_with_specs`) and resolved through each pod's slot
/// ConfigMap (the address MH advertises and GC hands out). For env-tests that
/// must prove an MC-issued url names a live handler without a literal.
///
/// # Panics
/// As [`live_mh_addresses_by_pod`].
pub async fn live_mh_addresses() -> BTreeSet<String> {
    live_mh_addresses_by_pod().await.into_values().collect()
}

/// [`live_mh_addresses`] keyed by POD NAME: THE one mapping from an MC-issued
/// handler url (a participant's `media_handler_set`) back to the pod that
/// serves it (env-tests 45 and `injection::injectable_handlers`).
///
/// # Panics
/// PRECONDITION if the pods or slot ConfigMaps cannot be read, a live pod
/// carries no slot label, or its slot has no ConfigMap.
pub async fn live_mh_addresses_by_pod() -> BTreeMap<String, String> {
    let pods = crate::fixtures::kube::live_mh_pods_with_specs().await;
    let cms = slot_configmaps(
        &crate::fixtures::kube::kubectl_get_json(&[
            "configmaps",
            "-n",
            crate::NAMESPACE,
            "-l",
            SLOT_LABEL,
        ])
        .unwrap_or_else(|e| panic!("PRECONDITION (slot-configmaps): {e}")),
    )
    .unwrap_or_else(|e| panic!("PRECONDITION (slot-configmaps): {e}"));
    pods.iter()
        .map(|(pod, obj)| {
            let slot: u32 = label(obj, SLOT_LABEL)
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| {
                    panic!(
                        "PRECONDITION: live MH pod {} carries no {SLOT_LABEL} label",
                        pod.name
                    )
                });
            let address = cms
                .get(&slot)
                .unwrap_or_else(|| {
                    panic!(
                        "PRECONDITION: live MH pod {} is on slot {slot} with no slot ConfigMap",
                        pod.name
                    )
                })
                .address
                .clone();
            (pod.name.clone(), address)
        })
        .collect()
}

/// The NetworkPolicy that must govern every pool pod (security S1).
pub const MH_POLICY: &str = "mh-service";

/// R-28 on the live cluster: every live MH pod's client-facing address is
/// UNIQUE and is ITS SLOT's, and each address reaches exactly the handler
/// advertised there. THE one live gather for [`check_address_invariant`]
/// plus the dial proof ([`assert_each_address_reaches_its_own_handler`]);
/// `tests/42_mh_address_invariant.rs` and every pool leg call it (after the
/// leg, so the invariant is re-proved across drain / crash restart / freeze).
/// It reads:
///
/// - every non-terminating `app=mh-service` pod (kubectl), after the pool has
///   settled (every MH pod Ready, none Terminating) — a steady-state claim;
/// - the pool, `mh.sh list --json` (enumeration only, never the evidence);
/// - the slot ConfigMaps and the slot Services, by label (kubectl, not mh.sh);
/// - `networkpolicy/mh-service`'s podSelector;
/// - and, for the address each PROCESS advertises, the handler sets of
///   meetings it creates itself (module doc, evidence 3).
///
/// It CREATES meetings (and ends each, proved): a caller holding a live
/// meeting of its own is unaffected, but the serving MHs briefly carry one
/// more.
///
/// Returns `(pods checked, slot ConfigMaps)` for the caller's PASS line.
///
/// # Panics
/// PRECONDITION on an unreadable input or a vacuous pool (baseline 0, fewer
/// pods than the baseline, an unserving pod); `R28 <token>:` violations from
/// [`check_address_invariant`]; if any pod skipped a per-pod check; and as
/// [`assert_each_address_reaches_its_own_handler`] under the `R28` verdict.
pub async fn assert_addresses_unique(cluster: &ClusterConnection) -> (usize, usize) {
    use crate::fixtures::kube::{
        kubectl_get_json, settled_serving_pods, MH_POD_SETTLE, MH_SELECTOR,
    };
    // Settle first, then read the pool: the invariant is a steady-state claim.
    let (doc, serving) =
        settled_serving_pods(MH_SELECTOR, MH_POD_SETTLE.timeout(), "mh-pods-unserving").await;
    let pool = tokio::task::spawn_blocking(crate::fixtures::mh_pool::list)
        .await
        .expect("mh.sh list task");

    let pods: Vec<Value> = doc
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Positive controls: a pool exists, and at least the baseline is running.
    assert!(
        pool.baseline >= 1,
        "PRECONDITION: mh.sh list reports baseline {} — nothing would be checked",
        pool.baseline
    );
    assert!(
        pods.len() >= pool.baseline as usize && serving.len() == pods.len(),
        "PRECONDITION: {} MH pod(s) ({} serving) for baseline {}: deploy.sh tops the pool up \
         to the baseline; inspect `$DT_MH_SH list`",
        pods.len(),
        serving.len(),
        pool.baseline
    );

    let cms = slot_configmaps(
        &kubectl_get_json(&["configmaps", "-n", crate::NAMESPACE, "-l", SLOT_LABEL])
            .unwrap_or_else(|e| panic!("PRECONDITION: {e}")),
    )
    .unwrap_or_else(|e| panic!("PRECONDITION (slot-configmaps): {e}"));
    let svcs = slot_services(
        &kubectl_get_json(&["services", "-n", crate::NAMESPACE, "-l", SLOT_LABEL])
            .unwrap_or_else(|e| panic!("PRECONDITION: {e}")),
    )
    .unwrap_or_else(|e| panic!("PRECONDITION (slot-services): {e}"));
    let policy_labels = policy_match_labels(
        &kubectl_get_json(&["networkpolicy", MH_POLICY, "-n", crate::NAMESPACE])
            .unwrap_or_else(|e| panic!("PRECONDITION: {e}")),
    )
    .unwrap_or_else(|e| panic!("PRECONDITION (policy-selector): {e}"));

    let (violations, checked) = check_address_invariant(&pool, &pods, &cms, &svcs, &policy_labels);
    assert!(
        violations.is_empty(),
        "R-28 address invariant violated ({} slot ConfigMaps, {} MH pods):\n  {}",
        cms.len(),
        pods.len(),
        violations.join("\n  ")
    );
    // Positive control: every pod went through every per-pod check.
    assert_eq!(
        checked,
        pods.len(),
        "only {checked} of {} MH pods were fully checked",
        pods.len()
    );

    // The dial proof, over the pods just checked: each pod's address is its
    // slot ConfigMap's (the structural verdict above), read by kubectl.
    let targets: Vec<SlotTarget> = pods
        .iter()
        .map(|pod| {
            let slot: u32 = label(pod, SLOT_LABEL)
                .and_then(|s| s.parse().ok())
                .expect("checked above: every pod carries a numeric slot label");
            SlotTarget {
                slot,
                address: cms
                    .get(&slot)
                    .expect("checked above: every pod's slot has a ConfigMap")
                    .address
                    .clone(),
                pod: pod_name(pod).to_string(),
            }
        })
        .collect();
    assert_each_address_reaches_its_own_handler(&R28_DIAL, cluster, &targets).await;
    (pods.len(), cms.len())
}

/// One serving slot the dial proof covers: its address and its pod (for
/// messages).
#[derive(Clone, Debug)]
pub struct SlotTarget {
    pub slot: u32,
    pub address: String,
    pub pod: String,
}

/// How a caller names the dial proof's failures: its requirement, the token
/// for "the address does not reach the handler advertised there", and what a
/// reader must do about it.
#[derive(Clone, Copy, Debug)]
pub struct DialVerdict {
    /// The requirement id every message starts with (`R27`, `R28`).
    pub requirement: &'static str,
    /// The token for a handshake / own-token / peer-token failure.
    pub token: &'static str,
    /// Appended to each such failure.
    pub action: &'static str,
}

/// R-28's reading of a dial failure.
pub const R28_DIAL: DialVerdict = DialVerdict {
    requirement: "R28",
    token: "address-not-own-handler",
    action: "The MH answering on a slot's address is not the one advertised there (a crossed \
             slot mapping, or GC handing out a dead incarnation's id for the address)",
};

/// Reason token: a serving slot never appeared in a handler set within the
/// derived number of meetings, so its address could not be dialled with its
/// own handler's token.
pub const SLOT_NOT_PLACED: &str = "slot-not-placed";
/// Reason token: a handler set names an address no serving slot owns.
pub const FOREIGN_SET_ADDRESS: &str = "foreign-set-address";

/// Bound on one client handshake (a lost Initial is retransmitted well
/// inside it).
const HANDSHAKE_BOUND: Duration = Duration::from_secs(15);

/// THE dial proof (module doc, evidence 3): UDP to each of `targets`'
/// addresses is answered by THAT slot's own handler and no other member of
/// the meeting's set. One home for R-27 (`tests/43_mh_slot_publish_udp.rs`),
/// R-28 ([`assert_addresses_unique`]) and every pool leg's post-leg invariant.
///
/// It creates meetings — one participant each, the SAME user every time
/// (registered once: [`RegisteredUsers`]), joined through GC and MC —
/// until every target appeared in a received `MediaHandlerSet`; the attempt
/// count is derived ([`placement_attempts`] over the targets and GC's live
/// [`INITIAL_HANDLERS_KEY`]). Per meeting, for every member of its set not
/// yet proven: a bare handshake (so a transport failure is reported as one),
/// then a session with the member's OWN `media_dial` token, then every other
/// member's token at the same address, each closed `WRONG_HANDLER`; the own
/// sessions must still be open [`HELD_FOR`] after the last of those closes.
/// Each meeting is ended and its end proved ([`EndProbe`]) before the next
/// — and before any FAILURE is raised: a failed proof leaves its meeting
/// first (the orphan class of `meeting_end`), then panics with its own
/// message unchanged; a failed end is appended to it ([`after_meeting_end`]).
/// Everything observed is on the fixture's own meetings and sessions.
///
/// Returns the number of meetings it used.
///
/// # Panics
/// PRECONDITION (`{TRIAGE_HANDLER_SET}`) with fewer than two targets or one
/// handler per meeting; `<requirement> <token>` on a handshake, own-token or
/// peer-token failure; `<requirement> foreign-set-address`;
/// `<requirement> slot-not-placed`; the meeting-end tokens.
pub async fn assert_each_address_reaches_its_own_handler(
    verdict: &DialVerdict,
    cluster: &ClusterConnection,
    targets: &[SlotTarget],
) -> u32 {
    let req = verdict.requirement;
    let gc_pods = crate::fixtures::gc_fleet::live_gc_pods().await;
    let per_meeting = crate::fixtures::kube::blocking(move || {
        crate::fixtures::kube::configmap_u64(&gc_pods.configmap, INITIAL_HANDLERS_KEY)
    })
    .await;
    assert!(
        targets.len() >= 2 && per_meeting >= 2,
        "{TRIAGE_HANDLER_SET}: {req} PRECONDITION — {} serving slot(s), \
         {INITIAL_HANDLERS_KEY}={per_meeting}: the dial proof needs a PEER handler in the same \
         meeting (\"and no other\" is a peer's token being refused), so at least 2 serving \
         slots and 2 handlers per meeting. Nothing was created",
        targets.len()
    );
    let attempts = placement_attempts(
        targets.len(),
        usize::try_from(per_meeting).unwrap_or(usize::MAX),
        PLACEMENT_MISS_CEILING,
    )
    .unwrap_or_else(|e| panic!("{req} PRECONDITION (dial-proof-attempts): {e}"));

    let auth = AuthClient::new(&cluster.ac_base_url);
    let gc = GcClient::new(&cluster.gc_base_url);
    let prom = PrometheusClient::new(&cluster.prometheus_base_url);
    // No pod changes while this runs (a steady-state check), so one probe —
    // its forwards — serves every meeting below.
    let end = EndProbe::open(cluster, &prom).await;

    // Registered ONCE: this proof runs after most pool legs with an attempt
    // count that grows with the pool, and AC limits registrations per IP.
    let title = format!("{req} address dial proof");
    let user = RegisteredUsers::register(&auth, &title, 1).await;

    let mut proven: BTreeSet<u32> = BTreeSet::new();
    let mut observed: Vec<Vec<String>> = Vec::new();
    let mut meetings = 0;
    while proven.len() < targets.len() && meetings < attempts {
        meetings += 1;
        let a = user
            .invite(&gc, &title)
            .await
            .join(0, "A", &JoinDeclaration::default())
            .await;
        // `a` is joined from here to the leave below, and NOTHING in between
        // panics: every failure of the proof is a value, so the meeting is
        // ended on every path before anything is raised.
        let offered = a.offered();
        let dialled = match set_members(req, &offered, targets) {
            Ok(members)
                if members.len() >= 2 && members.iter().any(|t| !proven.contains(&t.slot)) =>
            {
                dial_members(verdict, &a, &members)
                    .await
                    .map(|()| members.iter().map(|t| t.slot).collect())
            }
            Ok(_) => Ok(Vec::new()),
            Err(e) => Err(e),
        };
        let ended = end
            .try_leave_and_await_ended(&format!("{req} DIAL-PROOF END"), vec![a])
            .await;
        match after_meeting_end(dialled, ended) {
            Ok(slots) => proven.extend(slots),
            Err(failure) => panic!("{failure}"),
        }
        observed.push(offered);
    }
    let missing: Vec<(u32, &str, &str)> = targets
        .iter()
        .filter(|t| !proven.contains(&t.slot))
        .map(|t| (t.slot, t.address.as_str(), t.pod.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "{TRIAGE_HANDLER_SET}: {req} {SLOT_NOT_PLACED}: serving slot(s) {missing:?} (slot, \
         address, pod) appeared with a peer in none of {meetings} meeting(s)' handler sets \
         (derived for a miss probability <= {PLACEMENT_MISS_CEILING} over {} serving slots at \
         {INITIAL_HANDLERS_KEY}={per_meeting}); observed sets {observed:?}. That MH is Ready but \
         GC does not place meetings on it under its slot's address: not registered, not \
         selectable, or registered under another address — the dial proof cannot say which, \
         because nothing can be dialled with its token (`$DT_MH_SH list`; GC's GET \
         /api/v1/media-handlers/selectable)",
        targets.len()
    );
    eprintln!(
        "{req}: each of {} serving slot(s)' addresses reaches its own handler (own dial token \
         held, every set peer's refused WRONG_HANDLER), over {meetings} meeting(s): {:?}",
        targets.len(),
        targets
            .iter()
            .map(|t| (t.slot, &t.address))
            .collect::<Vec<_>>()
    );
    meetings
}

/// PURE: the serving slots a meeting's handler set (`offered`) names, in set
/// order.
///
/// # Errors
/// `<req> foreign-set-address`: the set names an address no target owns.
pub fn set_members<'t>(
    req: &str,
    offered: &[String],
    targets: &'t [SlotTarget],
) -> Result<Vec<&'t SlotTarget>, String> {
    offered
        .iter()
        .map(|url| {
            targets.iter().find(|t| t.address == *url).ok_or_else(|| {
                format!(
                    "{req} {FOREIGN_SET_ADDRESS}: this meeting's MediaHandlerSet {offered:?} \
                     names {url}, which no serving slot owns (serving: {:?}): a client was \
                     handed an address no live MH pod advertises",
                    targets
                        .iter()
                        .map(|t| (t.slot, &t.address))
                        .collect::<Vec<_>>()
                )
            })
        })
        .collect()
}

/// PURE: what one dial-proof meeting reports once it has been ended. The
/// proof's own failure (`dialled`) is reported UNCHANGED when the meeting
/// ended cleanly; a failure to end it is appended after it, never put in its
/// place. With the proof passed, a failed end is the failure.
///
/// # Errors
/// The message the fixture panics with.
pub fn after_meeting_end<T>(
    dialled: Result<T, String>,
    ended: Result<(), String>,
) -> Result<T, String> {
    match (dialled, ended) {
        (Ok(v), Ok(())) => Ok(v),
        (Ok(_), Err(end)) => Err(end),
        (Err(original), Ok(())) => Err(original),
        (Err(original), Err(end)) => Err(format!(
            "{original}\n  ALSO, ending this dial-proof meeting afterwards failed (a \
             consequence or a second fault; the failure above came first): {end}"
        )),
    }
}

/// The dial proof on ONE meeting's set: `a` holds one token per member.
///
/// # Errors
/// `<requirement> <token>` on a handshake, own-token or peer-token failure.
/// It never panics: the caller must end `a`'s meeting before it reports.
async fn dial_members(
    verdict: &DialVerdict,
    a: &Participant,
    members: &[&SlotTarget],
) -> Result<(), String> {
    let (req, token, action) = (verdict.requirement, verdict.token, verdict.action);
    let mut own = Vec::new();
    for t in members {
        let (slot, address, pod) = (t.slot, &t.address, &t.pod);
        // Handshake first, alone, so a transport failure is reported as one.
        let handshake = tokio::time::timeout(HANDSHAKE_BOUND, try_connect_wt(address))
            .await
            .map_err(|_| {
                format!(
                    "{req} {token}: slot {slot} ({address}, pod {pod}): no handshake within \
                     {HANDSHAKE_BOUND:?}. {action}"
                )
            })?;
        drop(handshake.map_err(|e| {
            format!(
                "{req} {token}: slot {slot} ({address}, pod {pod}): the client handshake \
                 failed: {e}. UDP from the runner to this slot's address did not complete a \
                 round trip. {action}"
            )
        })?);
        // The slot's OWN token, dialled first and held.
        let own_token = try_dial_token_for(req, a, address)?;
        let session = mc_session::try_mh_connect(address, own_token.expose())
            .await
            .map_err(|e| {
                format!(
                    "{req} {token}: slot {slot} ({address}, pod {pod}): the handshake \
                     completed a moment ago but the media dial failed: {e}. {action}"
                )
            })?;
        own.push((t, session));
    }
    // Every PEER member's token, dialled at each slot's address, is refused
    // as another handler's.
    for t in members {
        for peer in members.iter().filter(|p| p.slot != t.slot) {
            let ctx = format!(
                "{req} {token}: slot {} ({}, pod {}) dialled with the token MC minted for slot \
                 {}'s handler ({}, pod {}) — anything but WRONG_HANDLER means the MH answering \
                 on this slot's address is not this slot's own, or does not hold this meeting. \
                 {action}",
                t.slot, t.address, t.pod, peer.slot, peer.address, peer.pod
            );
            let peer_token = try_dial_token_for(req, a, &peer.address)?;
            let wrong = mc_session::try_mh_connect(&t.address, peer_token.expose())
                .await
                .map_err(|e| format!("{ctx}: the dial itself failed: {e}"))?;
            session_close(
                wrong.connection(),
                MhCloseCode::WrongHandler,
                CLOSE_WITHIN,
                &ctx,
            )
            .await?;
        }
    }
    // The own-token sessions, opened before those, are ADMITTED: still open
    // one admission window after the last peer close (one home for that
    // window: `mh_close`; ONE window for all of them, they are all older).
    let until = std::time::Instant::now() + HELD_FOR;
    for (t, session) in &own {
        held_until(
            session.connection(),
            until,
            &format!(
                "{req} {token}: slot {} ({}, pod {}): the MH answering on this slot's address \
                 ended the session dialled with this slot's OWN handler's token, so it is not \
                 the handler registered at this address. {action}",
                t.slot, t.address, t.pod
            ),
        )
        .await?;
    }
    Ok(())
}

/// The pod names serving the handler urls in `set` (a participant's
/// `JoinResponse.media_handler_set`): per-entity evidence of which MHs hold
/// that participant's meeting, never "all MH pods".
///
/// # Panics
/// If a url in the set names no live MH pod (MC issued an address no pod
/// serves).
#[must_use]
pub fn pods_serving(
    set: &proto_gen::dark_tower::signaling::v1::MediaHandlerSet,
    by_pod: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    set.handlers
        .iter()
        .map(|h| {
            by_pod
                .iter()
                .find(|(_, address)| **address == h.media_handler_url)
                .map(|(pod, _)| pod.clone())
                .unwrap_or_else(|| {
                    panic!(
                        "handler url {} names no live MH pod ({by_pod:?})",
                        h.media_handler_url
                    )
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::mh_pool::parse_list;
    use serde_json::json;

    const ADDR0: &str = "https://172.18.0.1:24420";
    const ADDR1: &str = "https://172.18.0.1:24421";

    fn cm(slot: u32, name: &str, addr: &str, port: u16) -> Value {
        json!({"metadata": {"name": name, "labels": {SLOT_LABEL: slot.to_string()}},
               "data": {ADDRESS_KEY: addr, HOST_PORT_KEY: port.to_string()}})
    }

    fn cms() -> BTreeMap<u32, SlotConfigMap> {
        slot_configmaps(&json!({"items": [
            cm(0, "mh-slot-0-config-aaaaaaaaaa", ADDR0, 24420),
            cm(1, "mh-slot-1-config-bbbbbbbbbb", ADDR1, 24421),
            cm(2, "mh-slot-2-config-cccccccccc", "https://172.18.0.1:24422", 24422),
        ]}))
        .expect("valid")
    }

    fn svc(slot: u32, node_port: u16) -> Value {
        json!({"metadata": {"name": format!("mh-slot-{slot}"), "labels": {SLOT_LABEL: slot.to_string()}},
               "spec": {"type": "NodePort", "publishNotReadyAddresses": true,
                   "selector": {"app": "mh-service", "component": "media", SLOT_LABEL: slot.to_string()},
                   "ports": [{"name": WT_PORT_NAME, "protocol": "UDP", "port": node_port,
                              "targetPort": WT_PORT_NAME, "nodePort": node_port}]}})
    }

    fn svc_docs() -> Vec<Value> {
        vec![svc(0, 24420), svc(1, 24421), svc(2, 24422)]
    }

    fn svcs() -> BTreeMap<u32, SlotService> {
        slot_services(&json!({"items": svc_docs()})).expect("valid")
    }

    fn pod(name: &str, slot: u32, ip: &str, cm: &str) -> Value {
        json!({"metadata": {"name": name, "labels": {
                  "app": "mh-service", "component": "media", SLOT_LABEL: slot.to_string()}},
               "status": {"podIP": ip, "hostIP": "172.18.0.2"},
               "spec": {"containers": [{"name": MH_CONTAINER,
                   "env": [{"name": ADDRESS_KEY, "valueFrom": {"configMapKeyRef": {"name": cm, "key": ADDRESS_KEY}}}],
                   "ports": [{"name": "health", "containerPort": 8083},
                             {"name": WT_PORT_NAME, "containerPort": 4434, "protocol": "UDP"}]}]}})
    }

    fn entry(slot: u32, port: u16, addr: &str, pod: Option<(&str, &str)>) -> Value {
        json!({"slot": slot, "host_port": port, "address": addr,
               "pod_ip": pod.map(|p| p.1), "pod_uid": pod.map(|_| "u"),
               "state": if pod.is_some() { "serving" } else { "free" },
               "terminating_past_grace": false, "deployment": pod.map(|_| format!("mh-s{slot}")),
               "pod": pod.map(|p| p.0), "revision": pod.map(|_| "r"), "stale": false,
               "owner": pod.map(|_| "baseline"), "restart_count": pod.map(|_| 0)})
    }

    fn pool() -> PoolSnapshot {
        parse_list(
            &json!({"ok": true, "schema_version": 1, "template_revision": "r", "baseline": 2,
                    "slots": [entry(0, 24420, ADDR0, Some(("mh-s0-a", "10.0.0.1"))),
                              entry(1, 24421, ADDR1, Some(("mh-s1-b", "10.0.0.2"))),
                              entry(2, 24422, "https://172.18.0.1:24422", None)]})
            .to_string(),
        )
        .expect("valid")
    }

    fn policy() -> BTreeMap<String, String> {
        policy_match_labels(&json!({"spec": {"podSelector": {"matchLabels": {
            "app": "mh-service", "component": "media"}}}}))
        .expect("valid")
    }

    fn good_pods() -> Vec<Value> {
        vec![
            pod("mh-s0-a", 0, "10.0.0.1", "mh-slot-0-config-aaaaaaaaaa"),
            pod("mh-s1-b", 1, "10.0.0.2", "mh-slot-1-config-bbbbbbbbbb"),
        ]
    }

    fn verdict(pods: &[Value]) -> (Vec<String>, usize) {
        check_address_invariant(&pool(), pods, &cms(), &svcs(), &policy())
    }

    fn fires(pods: &[Value], token: &str) -> bool {
        verdict(pods)
            .0
            .iter()
            .any(|m| m.starts_with(&format!("R28 {token}:")))
    }

    fn targets() -> Vec<SlotTarget> {
        [
            (0, "https://172.18.0.1:24420"),
            (1, "https://172.18.0.1:24421"),
        ]
        .into_iter()
        .map(|(slot, address)| SlotTarget {
            slot,
            address: address.to_string(),
            pod: format!("mh-s{slot}-x"),
        })
        .collect()
    }

    #[test]
    fn set_members_resolves_serving_addresses_in_set_order() {
        let t = targets();
        let offered = vec![t[1].address.clone(), t[0].address.clone()];
        let slots: Vec<u32> = set_members("R28", &offered, &t)
            .unwrap()
            .iter()
            .map(|m| m.slot)
            .collect();
        assert_eq!(slots, [1, 0]);
    }

    /// The foreign-set-address failure, verbatim: this is the text the test
    /// reports when the meeting then ends cleanly.
    const FOREIGN: &str = "R28 foreign-set-address: this meeting's MediaHandlerSet \
        [\"https://172.18.0.1:24420\", \"https://172.18.0.1:24429\"] names \
        https://172.18.0.1:24429, which no serving slot owns (serving: \
        [(0, \"https://172.18.0.1:24420\"), (1, \"https://172.18.0.1:24421\")]): a client was \
        handed an address no live MH pod advertises";

    fn foreign() -> Result<Vec<u32>, String> {
        let t = targets();
        let offered = vec![t[0].address.clone(), "https://172.18.0.1:24429".to_string()];
        set_members("R28", &offered, &t).map(|m| m.iter().map(|t| t.slot).collect())
    }

    #[test]
    fn a_foreign_set_address_is_reported_unchanged_after_a_clean_end() {
        assert_eq!(foreign().unwrap_err(), FOREIGN);
        assert_eq!(after_meeting_end(foreign(), Ok(())).unwrap_err(), FOREIGN);
    }

    #[test]
    fn a_failed_end_is_appended_to_the_proofs_failure_never_put_in_its_place() {
        let end = "R28 DIAL-PROOF END meeting-not-ended: meeting m: still held";
        let both = after_meeting_end(foreign(), Err(end.to_string())).unwrap_err();
        let rest = both
            .strip_prefix(FOREIGN)
            .expect("the original failure leads, unchanged");
        assert!(
            rest.starts_with("\n  ALSO, ending this dial-proof meeting"),
            "{rest}"
        );
        assert!(rest.ends_with(end), "{rest}");
    }

    #[test]
    fn with_the_proof_passed_the_end_decides() {
        assert_eq!(
            after_meeting_end(Ok(vec![0_u32, 1]), Ok(())),
            Ok(vec![0, 1])
        );
        assert_eq!(
            after_meeting_end(Ok(vec![0_u32]), Err("end failed".to_string())),
            Err("end failed".to_string())
        );
    }

    #[test]
    fn a_correct_pool_holds_and_every_pod_is_counted() {
        let (v, checked) = verdict(&good_pods());
        assert!(v.is_empty(), "{v:?}");
        assert_eq!(checked, 2);
    }

    #[test]
    fn each_violation_token_fires_on_its_adverse_input() {
        let mut fired: BTreeSet<&str> = BTreeSet::new();
        let mut expect = |pods: Vec<Value>, token: &'static str| {
            assert!(
                fires(&pods, token),
                "{token} did not fire: {:?}",
                verdict(&pods).0
            );
            fired.insert(token);
        };
        // A rogue MH outside the pool.
        let mut p = good_pods();
        p.push(pod("rogue", 2, "10.0.0.9", "mh-slot-2-config-cccccccccc"));
        expect(p, "pod-set-mismatch");
        // Crossed ConfigMap ref: slot 1's pod reads slot 0's address.
        let mut p = good_pods();
        p[1] = pod("mh-s1-b", 1, "10.0.0.2", "mh-slot-0-config-aaaaaaaaaa");
        expect(p, "ref-mismatch");
        // The webtransport port is not UDP: the slot's Service reaches nothing.
        let mut p = good_pods();
        p[1]["spec"]["containers"][0]["ports"][1]["protocol"] = json!("TCP");
        expect(p, "slot-service-mismatch");
        // (The Service-does-not-select-the-pod arm has its own test below.)
        // A pod hostPort is back.
        let mut p = good_pods();
        p[0]["spec"]["containers"][0]["ports"][1]["hostPort"] = json!(24420);
        expect(p, "pod-hostport");
        // Two live pods carry one slot's label.
        let mut p = good_pods();
        p.push(pod(
            "mh-s1-twin",
            1,
            "10.0.0.7",
            "mh-slot-1-config-bbbbbbbbbb",
        ));
        expect(p, "duplicate-slot-pod");
        // No slot label.
        let mut p = good_pods();
        p[0]["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove(SLOT_LABEL);
        expect(p, "slot-label");
        // Labelled into a slot with no ConfigMap.
        let mut p = good_pods();
        p[0]["metadata"]["labels"][SLOT_LABEL] = json!("7");
        expect(p, "slot-configmap-missing");
        // Labelled into the wrong slot vs mh.sh's report.
        let mut p = good_pods();
        p[0]["metadata"]["labels"][SLOT_LABEL] = json!("2");
        expect(p, "list-mismatch");
        // Not selected by the MH NetworkPolicy.
        let mut p = good_pods();
        p[0]["metadata"]["labels"]
            .as_object_mut()
            .unwrap()
            .remove("component");
        expect(p, "policy-labels");
        // Every token is exercised here or in the dedicated tests below.
        fired.extend([
            "not-serving",
            "address-port",
            "duplicate-address",
            "duplicate-hostport",
        ]);
        assert_eq!(fired, TOKENS.iter().copied().collect::<BTreeSet<_>>());
    }

    #[test]
    fn every_slot_service_fault_fires_even_on_a_free_slot() {
        let with = |edit: &dyn Fn(&mut Vec<Value>)| {
            let mut docs = svc_docs();
            edit(&mut docs);
            let s = slot_services(&json!({"items": docs})).expect("parses");
            check_address_invariant(&pool(), &good_pods(), &cms(), &s, &policy()).0
        };
        let fires = |v: &[String], needle: &str| {
            assert!(
                v.iter()
                    .any(|m| m.starts_with("R28 slot-service-mismatch: slot 2:")
                        && m.contains(needle)),
                "`{needle}` did not fire on the free slot 2: {v:?}"
            );
        };
        fires(&with(&|d| drop(d.remove(2))), "no Service labelled");
        fires(
            &with(&|d| d[2]["spec"]["type"] = json!("ClusterIP")),
            "not NodePort",
        );
        fires(
            &with(&|d| d[2]["spec"]["publishNotReadyAddresses"] = json!(false)),
            "publishNotReadyAddresses",
        );
        fires(
            &with(&|d| d[2]["spec"]["selector"][SLOT_LABEL] = json!("0")),
            "not this slot",
        );
        fires(
            &with(&|d| {
                drop(
                    d[2]["spec"]["selector"]
                        .as_object_mut()
                        .unwrap()
                        .remove(SLOT_LABEL),
                )
            }),
            "not this slot",
        );
        fires(
            &with(&|d| d[2]["spec"]["ports"][0]["nodePort"] = json!(24420)),
            "exactly one",
        );
        fires(
            &with(&|d| d[2]["spec"]["ports"][0]["protocol"] = json!("TCP")),
            "exactly one",
        );
        fires(
            &with(&|d| d[2]["spec"]["ports"][0]["targetPort"] = json!(8083)),
            "exactly one",
        );
        fires(
            &with(&|d| {
                let extra = d[2]["spec"]["ports"][0].clone();
                d[2]["spec"]["ports"].as_array_mut().unwrap().push(extra);
            }),
            "exactly one",
        );
        assert!(with(&|_| ()).is_empty());
    }

    #[test]
    fn a_slot_service_that_does_not_select_its_pod_fires() {
        let mut docs = svc_docs();
        docs[1]["spec"]["selector"]["tier"] = json!("x");
        let s = slot_services(&json!({"items": docs})).expect("parses");
        let (v, checked) = check_address_invariant(&pool(), &good_pods(), &cms(), &s, &policy());
        assert!(
            v.iter()
                .any(|m| m.starts_with("R28 slot-service-mismatch: pod mh-s1-b")
                    && m.contains("tier=x")),
            "{v:?}"
        );
        assert_eq!(checked, 1, "only the other pod passed every check");
    }

    #[test]
    fn duplicate_slot_host_ports_fire() {
        let c = slot_configmaps(&json!({"items": [
            cm(0, "mh-slot-0-config-aaaaaaaaaa", ADDR0, 24420),
            cm(1, "mh-slot-1-config-bbbbbbbbbb", ADDR1, 24421),
            cm(2, "mh-slot-2-config-cccccccccc", "https://172.18.0.1:24422", 24421),
        ]}))
        .unwrap();
        let (v, _) = check_address_invariant(&pool(), &good_pods(), &c, &svcs(), &policy());
        assert!(
            v.iter().any(|m| m.starts_with("R28 duplicate-hostport:")),
            "{v:?}"
        );
    }

    #[test]
    fn slot_service_parsing_refuses_vacuous_and_malformed_input() {
        assert!(slot_services(&json!({"items": []}))
            .unwrap_err()
            .contains("no Service"));
        assert!(slot_services(&json!({"items": [svc(0, 1), svc(0, 2)]}))
            .unwrap_err()
            .contains("two Services"));
        let mut nolabel = svc(0, 1);
        nolabel["metadata"]["labels"][SLOT_LABEL] = json!("zero");
        assert!(slot_services(&json!({"items": [nolabel]}))
            .unwrap_err()
            .contains("not a slot number"));
    }

    #[test]
    fn a_not_serving_occupied_slot_fires() {
        let mut pl = pool();
        pl.slots[0].state = SlotState::Starting;
        let (v, _) = check_address_invariant(&pl, &good_pods(), &cms(), &svcs(), &policy());
        assert!(v.iter().any(|m| m.starts_with("R28 not-serving:")), "{v:?}");
    }

    #[test]
    fn an_address_on_a_port_the_slot_does_not_own_fires() {
        let mut c = cms();
        c.get_mut(&0).unwrap().address = "https://172.18.0.1:4434".to_string();
        let (v, _) = check_address_invariant(&pool(), &good_pods(), &c, &svcs(), &policy());
        assert!(
            v.iter().any(|m| m.starts_with("R28 address-port:")),
            "{v:?}"
        );
    }

    #[test]
    fn duplicate_slot_configmap_addresses_fire_even_on_free_slots() {
        let c = slot_configmaps(&json!({"items": [
            cm(0, "mh-slot-0-config-aaaaaaaaaa", ADDR0, 24420),
            cm(1, "mh-slot-1-config-bbbbbbbbbb", ADDR1, 24421),
            cm(2, "mh-slot-2-config-cccccccccc", ADDR1, 24422),
        ]}))
        .unwrap();
        let (v, _) = check_address_invariant(&pool(), &good_pods(), &c, &svcs(), &policy());
        assert!(
            v.iter().any(|m| m.starts_with("R28 duplicate-address:")),
            "{v:?}"
        );
    }

    #[test]
    fn slot_configmap_parsing_refuses_vacuous_and_malformed_input() {
        assert!(slot_configmaps(&json!({"items": []}))
            .unwrap_err()
            .contains("no ConfigMap"));
        let dup = json!({"items": [cm(0, "a", ADDR0, 1), cm(0, "b", ADDR0, 1)]});
        assert!(slot_configmaps(&dup)
            .unwrap_err()
            .contains("two ConfigMaps"));
        let mut bad = cm(0, "a", ADDR0, 1);
        bad["data"][HOST_PORT_KEY] = json!("x");
        assert!(slot_configmaps(&json!({"items": [bad]}))
            .unwrap_err()
            .contains("not a port"));
        let mut nolabel = cm(0, "a", ADDR0, 1);
        nolabel["metadata"]["labels"][SLOT_LABEL] = json!("zero");
        assert!(slot_configmaps(&json!({"items": [nolabel]}))
            .unwrap_err()
            .contains("not a slot number"));
    }

    #[test]
    fn address_authorities_parse_v4_v6_and_refuse_portless() {
        let ok =
            |a: &str, h: &str, p: u16| assert_eq!(address_authority(a), Ok((h.to_string(), p)));
        ok("https://172.18.0.1:24420", "172.18.0.1", 24420);
        ok("https://127.0.0.1:4440", "127.0.0.1", 4440);
        ok("https://[fd00::1]:4440/x", "fd00::1", 4440);
        assert_eq!(address_port("https://172.18.0.1:24420"), Ok(24420));
        for bad in [
            "https://172.18.0.1",
            "http://172.18.0.1:1",
            "172.18.0.1:1",
            "https://[fd00::1]",
            "https://fd00::1",
            "https://[fd00::1:4440",
            "https://:4440",
            "https://172.18.0.1:0",
            "https://172.18.0.1:x",
        ] {
            assert!(address_authority(bad).is_err(), "{bad} was accepted");
        }
    }

    /// The constants this module shares with mh.sh equal mh.sh's own
    /// `readonly` definitions (one home: mh.sh), with a positive control that
    /// every line was found.
    #[test]
    fn shared_names_match_mh_sh_readonly_constants() {
        let text = crate::fixtures::mh_pool::committed_mh_sh_source();
        for (var, ours) in [
            ("MH_WT_PORT_NAME", WT_PORT_NAME),
            ("MH_ADDRESS_KEY", ADDRESS_KEY),
            ("MH_HOST_PORT_KEY", HOST_PORT_KEY),
            ("MH_LABEL_SLOT", SLOT_LABEL),
        ] {
            let prefix = format!("readonly {var}=\"");
            let theirs = text
                .lines()
                .find_map(|l| l.strip_prefix(prefix.as_str()))
                .and_then(|r| r.strip_suffix('"'))
                .unwrap_or_else(|| panic!("mh.sh has no `readonly {var}=\"...\"` line"));
            assert_eq!(
                theirs, ours,
                "{var} drifted between mh.sh and mh_address.rs"
            );
        }
    }

    #[test]
    fn an_empty_or_expression_policy_selector_is_refused() {
        assert!(policy_match_labels(&json!({"spec": {"podSelector": {}}}))
            .unwrap_err()
            .contains("vacuous"));
        assert!(policy_match_labels(&json!({"spec": {"podSelector": {
            "matchExpressions": [{"key": "app", "operator": "Exists"}]}}}))
        .unwrap_err()
        .contains("matchExpressions"));
    }
}
