//! R-25 (story 4 GC-2): GC's RegisterMH endpoint rule, enforced against the
//! RENDERED Kind allowlists, accepts a real MH on a real slot address.
//!
//! # Why this test starts its own MH
//!
//! GC does not re-validate existing registry rows, and an MH registers only at
//! start (or on a NOT_FOUND heartbeat). A GC-only roll does not restart the
//! baseline MHs: `mh.sh upgrade`'s revision excludes `gc-service-config`. So
//! after a GC-only deploy, every baseline MH still holds a row from the
//! previous GC, and "zero invalid_endpoint" would pass on zero-initialised
//! counters with nothing ever having been decided. The test therefore causes
//! the registration itself: it brings up one run-owned MH (`mh.sh up --owner
//! <run token>`) on the next-fit slot. That MH advertises the slot ConfigMap's
//! WebTransport address and its pod-IP gRPC address, the same values every
//! baseline MH uses.
//!
//! # Evidence
//!
//! Only what the test's own client and probes observe, about the ONE MH this
//! test owns. No log line and no Prometheus counter is read
//! (`gc_mh_registrations_total` is process-wide, so its value says nothing
//! about THIS registration).
//!
//! - **Accepted.** MH sets `/ready` only after `register()` returns Ok
//!   (`crates/mh-service/src/grpc/gc_task.rs`, `run`), and `up` returns only
//!   when the Deployment is Available (contract §5). So a returned `up` means
//!   a current-generation GC ACCEPTED that MH's endpoints. A rejected MH
//!   retries forever and never goes Ready: `up` then fails with
//!   `not-available-timeout`, and this test's failure says where GC logs the
//!   reason.
//! - **Registered under its slot's address, and reachable there.** GC places
//!   a meeting on the new MH: a participant of a meeting this test joins is
//!   handed the slot's address in its `MediaHandlerSet`, with a `media_dial`
//!   token for the handler registered there; the listener at that address
//!   admits that token and refuses every set peer's as `WRONG_HANDLER`. That
//!   is the shared dial proof (`mh_address::assert_addresses_unique`, the
//!   R-28 fixture), run here over the pool INCLUDING the new MH: a new MH GC
//!   did not register under its slot address is never placed
//!   (`slot-not-placed`).
//!
//! # Not claimed here (asserted in-process instead)
//!
//! That GC accepted the registration exactly ONCE and never REJECTED it first
//! (`invalid endpoint`, `outside its zone allowlist`, `held by a fresh serving
//! MH`, `endpoints are fixed`) is not observable by a client: a rejected MH
//! retries, and an eventual acceptance looks the same from outside. GC's rule
//! and each rejection's outcome label are proven at the component tier,
//! `crates/gc-service/tests/mh_registration_tests.rs` (`arm0_webtransport_zone`,
//! `arm0_endpoint_bounds`, `arm0_grpc_zone`,
//! `arm1_endpoint_changed_leaves_row_unchanged`,
//! `arm2a_both_match_supersedes_fresh_row`,
//! `arm2c_one_sided_fresh_serving_rows_reject`); that a rejected MH stays
//! not-Ready while it retries, `crates/mh-service/tests/gc_task_integration.rs`
//! (`a_rejected_registration_is_retried_while_not_ready`). UNCOVERED: that the
//! RENDERED Kind allowlists never reject a real slot address on the way to
//! accepting it (a transient reject masked by MH's retry). What this test
//! does show of the rendered allowlists is that they ADMIT the slot's
//! address: the MH went Ready and is placed there.
//!
//! # Cleanup
//!
//! Teardown is `mh.sh drain --all --owner <run token>` on EVERY exit path
//! (the body runs in its own task, so a panic is caught). It needs no slot
//! number from any output (the run token is the per-run org subdomain,
//! `MhPool::for_run`), because `up`'s not-available-timeout deliberately
//! leaves its pod in place. A failed teardown fails the test even when the body
//! passed, naming the REASON and the reclaim command. After a successful
//! drain, teardown also waits until GC's selectable list (`GET
//! /api/v1/media-handlers/selectable`) no longer holds the address of the MH
//! this run removed (`removed-mh-still-selectable`;
//! `gc_fleet::wait_removed_mh_unselectable`). Without that wait, the next
//! suite's meeting could be placed on it inside the staleness bound.
//!
//! # Reason tokens
//!
//! `mh-no-free-slot` (PRECONDITION: B+1 > K), `mh-not-registered` (`up` timed
//! out), `slot-not-placed` / `address-not-own-handler` (the dial proof),
//! `owned-mh-not-selectable`, `removed-mh-still-selectable`, `mh-sh-up` (any other `up` failure,
//! verbatim), `mh-teardown-failed`, the meeting-end tokens.
//!
//! OWN TEST BINARY, ONE test fn: it changes the MH pool, and cargo runs test
//! binaries one at a time, so no other suite sees the extra MH.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use std::sync::Arc;

use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::mh_address::assert_addresses_unique;
use env_tests::fixtures::mh_pool::{MhPool, REASON_NOT_AVAILABLE, REASON_NO_FREE_SLOT};
use serial_test::serial;

/// `#[serial]`: this binary mutates the MH pool (`crate::resilience_hygiene`
/// requires every test in a pool-mutating binary to be serialized).
#[tokio::test]
#[serial]
async fn test_new_mh_on_a_real_slot_registers_and_is_placed_at_its_slot_address() {
    // The shared leg scaffold: baseline before, the body in its own task, the
    // asserted owner teardown + GC settle on EVERY path (so a removed MH is
    // never handed to the next suite's meetings), baseline after.
    MhPool::run_leg(|owner, _prom_url| async move { body(owner).await }).await;
}

async fn body(owner: Arc<MhPool>) {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");

    // `up` blocks for mh.sh's own derived bound (no test-side timeout); keep
    // it off the runtime thread.
    let up = tokio::task::spawn_blocking(move || owner.up())
        .await
        .expect("mh.sh up task");

    let entry = match up {
        Ok(entry) => entry,
        Err(r) if r.reason == REASON_NO_FREE_SLOT => panic!(
            "PRECONDITION (mh-no-free-slot): no free MH slot for this test's MH: {r}. It needs \
             baseline B + 1 <= K slots; check `mh.sh list` for leaked run-owned MHs."
        ),
        Err(r) if r.reason == REASON_NOT_AVAILABLE => panic!(
            "R25 (mh-not-registered): {REASON_NOT_AVAILABLE} on slot {:?}: the MH never went \
             Ready, i.e. GC never accepted its registration. If GC REJECTED it, GC logged why \
             with the handler id (LogQL `{{app=\"gc-service\"}} |= \"MH registration \
             rejected\"`: `invalid endpoint` / `outside its zone allowlist` = the rendered \
             allowlist does not admit this slot's address; `held by a fresh serving MH` = a \
             fresh live row holds one of this MH's endpoints); otherwise check the MH pod's own \
             logs. {r}",
            r.slot
        ),
        Err(r) => panic!("PRECONDITION (mh-sh-up): mh.sh up failed: {r}"),
    };
    eprintln!(
        "44: run-owned MH up on slot {} ({}, pod {:?}): Ready, so GC accepted its registration",
        entry.slot, entry.address, entry.pod
    );

    // Ready is "registered", not yet "placeable": GC selects the MH only once
    // it has its first load report. Wait for THIS MH's address in GC's own
    // selectable list before the dial proof counts on meetings landing on it.
    env_tests::fixtures::gc_fleet::wait_owned_mh_selectable(
        &cluster,
        std::slice::from_ref(&entry.address),
    )
    .await
    .unwrap_or_else(|e| panic!("R25: {e}"));

    // GC places meetings on it under its slot's address, and that address
    // reaches it and no set peer: the shared dial proof, over the whole pool
    // with the new MH in it (the fixture settles the pool and reads it
    // itself; `slot-not-placed` names the new slot if GC never places it).
    let (pods, slots) = assert_addresses_unique(&cluster).await;
    println!(
        "R25 PASS: the new MH on slot {} ({}) registered and is placed at its slot address \
         ({pods} MH pod(s), {slots} slot(s) checked)",
        entry.slot, entry.address
    );
}
