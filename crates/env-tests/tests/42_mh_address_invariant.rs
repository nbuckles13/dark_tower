//! R-28 (story 4; ADR-0039 §7 "Kind"): every live MH pod's client-facing
//! address is UNIQUE and is ITS SLOT's, on the live cluster.
//!
//! The pure structural verdict, its evidence model (why `mh.sh list` is only
//! an enumeration, never the evidence), every violation token AND the live
//! gather (`mh_address::assert_addresses_unique`, hoisted here from this file
//! at T-1 so the resilience legs share it) live in
//! `env_tests::fixtures::mh_address`; the verdict is unit-tested at Layer 4
//! against adverse inputs. The gather reads:
//!
//! - the pool, `mh.sh list --json` (path from `DT_MH_SH`, exported by
//!   `scripts/layer7.sh`; unset is a loud PRECONDITION);
//! - every non-terminating `app=mh-service` pod (kubectl), after the pool has
//!   settled (every MH pod Ready, none Terminating);
//! - the slot ConfigMaps, by label (kubectl, not mh.sh);
//! - `networkpolicy/mh-service`'s podSelector (security S1: the policy governs
//!   every pool pod);
//! - and, for the address each MH PROCESS advertises, the dial proof it
//!   shares with R-27 (`43_mh_slot_publish_udp.rs`):
//!   `mh_address::assert_each_address_reaches_its_own_handler`. The fixture
//!   joins meetings of its own; each serving slot's address appears in a
//!   `MediaHandlerSet` it receives, admits the `media_dial` token MC minted
//!   for the handler registered there, and refuses every set peer's as
//!   `WRONG_HANDLER`. No log line is read.
//!
//! Steady state only: the invariant during upgrade / drain / crash restart is
//! T-1's resilience legs, which call the same fixture after each leg.
//!
//! # Residuals (the fixture's module doc states each)
//!
//! A serving MH that GC never places cannot be dialled with its own token:
//! that FAILS `slot-not-placed`, without saying whether the MH is
//! unregistered, unselectable or registered under another address. Fewer than
//! two serving slots (or one handler per meeting) is a loud PRECONDITION: no
//! peer token exists to be refused. Unoccupied slots are covered structurally
//! only.
//!
//! # Diagnostic output policy (PII)
//!
//! Pod names, slot numbers, ConfigMap names, addresses (dev-cluster host
//! gateway IP:port, not personal data), label key=value pairs. Never a token,
//! never a raw kubectl document.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "smoke")]

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::mh_address::assert_addresses_unique;

#[tokio::test]
async fn every_live_mh_pod_advertises_its_own_unique_slot_address() {
    // The whole live gather + verdict lives in the fixture (one home; the
    // resilience legs call it after each leg).
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    let (pods, slots) = assert_addresses_unique(&cluster).await;
    println!(
        "R28 PASS: {pods} MH pod(s) on {slots} slot(s), each advertising its own slot address \
         and answering there as its own handler"
    );
}
