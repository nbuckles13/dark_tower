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
//! Everything is about the ONE MH this test owns: its `mh.sh up` answer and
//! GC's own log lines scoped to the handler id that MH registered with (read
//! from the pod's startup line; `fixtures::loki::HandlerScope`, each line
//! pinned to its emitter in `crates/gc-service/src/grpc/mh_service.rs`). No
//! Prometheus counter is read: `gc_mh_registrations_total` is process-wide, so
//! its value says nothing about THIS registration.
//!
//! - **Accepted, per MH.** MH sets `/ready` only after `register()` returns Ok
//!   (`crates/mh-service/src/grpc/gc_task.rs`, `run`), and `up` returns only
//!   when the Deployment is Available (contract §5). So a returned `up` means
//!   a current-generation GC ACCEPTED that MH's endpoints. A rejected MH
//!   retries forever and never goes Ready: `up` then fails with
//!   `not-available-timeout`, and this test's failure says where GC logs the
//!   reason.
//! - **Accepted exactly once, by GC's own record.** GC logged exactly ONE
//!   accepted registration for this handler id: `MH registered successfully`,
//!   or `MH registered, superseding prior registry row(s)` — the slot may
//!   still hold a previous occupant's row (sequential reuse, ADR-0039 §7 arms
//!   2a/2b). The registration happened before `up` returned, so only log
//!   ingestion is awaited.
//! - **Never rejected.** GC logged NO rejection (`invalid endpoint`, `outside
//!   its zone allowlist`, `held by a fresh serving MH`, `endpoints are fixed`)
//!   for this handler id.
//!
//! **The control for both absences** ("exactly one", "none"). A retry of the
//! registration can land on ANOTHER GC replica, and each replica logs to its
//! own file, so the first accepted line arriving says nothing about what a
//! second replica wrote. Both are therefore read only after
//! `gc_fleet::GcLogControl::ingested`: every serving GC replica wrote a marker
//! line AFTER `up` returned, and each marker was awaited in that replica's own
//! Loki stream — so every line any of them wrote during the registration is
//! ingested. Limits (that fixture's doc): the claims hold up to the control
//! (a later re-registration is not this test's subject), the replica set must
//! be the one recorded before `up` (`gc-pods-changed` otherwise), and "in
//! order per pod" is promtail's file-tailing behaviour.
//!
//! Narrowed on purpose: the former "every GC replica counts zero
//! `invalid_endpoint` / `address_conflict`, before and after" was a claim
//! about the whole fleet's history, read from process-wide counters. This
//! test now claims only that ITS registration was accepted once and never
//! rejected. That each rejection is counted under its outcome is proven at
//! the component tier (`crates/gc-service/tests/mh_registration_tests.rs`).
//!
//! # Cleanup
//!
//! Teardown is `mh.sh drain --all --owner <run token>` on EVERY exit path
//! (the body runs in its own task, so a panic is caught). It needs no slot
//! number from any output (the run token is the per-run org subdomain,
//! `MhPool::for_run`), because `up`'s not-available-timeout deliberately
//! leaves its pod in place. A failed teardown fails the test even when the body
//! passed, naming the REASON and the reclaim command. After a successful
//! drain, teardown also waits until no GC replica still counts the removed MH
//! as selectable (`removed-mh-still-selectable`;
//! `gc_fleet::wait_removed_mh_unselectable`). Without that wait, the next
//! suite's meeting could be placed on it inside the staleness bound.
//!
//! # Reason tokens
//!
//! `mh-no-free-slot` (PRECONDITION: B+1 > K), `mh-not-registered` (`up` timed
//! out), `gc-registration-not-logged`, `gc-pods-changed`,
//! `gc-log-control-not-ingested`, `gc-registration-count`,
//! `gc-registration-rejects`, `removed-mh-still-selectable`, `mh-sh-up` (any
//! other `up` failure, verbatim), `mh-teardown-failed`,
//! `PRECONDITION-loki-unavailable`.
//!
//! OWN TEST BINARY, ONE test fn: it changes the MH pool, and cargo runs test
//! binaries one at a time, so no other suite sees the extra MH.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "flows")]

use std::sync::Arc;
use std::time::Duration;

use env_tests::cluster::ClusterConnection;
use env_tests::eventual::ConsistencyCategory;
use env_tests::fixtures::gc_fleet::GcLogControl;
use env_tests::fixtures::loki::{
    require_loki, since_now_ns, Entry, HandlerScope, GC_MH_REGISTERED, GC_MH_REJECTIONS,
    GC_MH_SUPERSEDED,
};
use env_tests::fixtures::mh_address::live_handler_id;
use env_tests::fixtures::mh_pool::{MhPool, REASON_NOT_AVAILABLE, REASON_NO_FREE_SLOT};
use serial_test::serial;

/// How often the accepted line is re-read while it is being ingested.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// `#[serial]`: this binary mutates the MH pool (`crate::resilience_hygiene`
/// requires every test in a pool-mutating binary to be serialized).
#[tokio::test]
#[serial]
async fn test_new_mh_on_a_real_slot_registers_with_no_gc_reject() {
    // The shared leg scaffold: baseline before, the body in its own task, the
    // asserted owner teardown + GC settle on EVERY path (so a removed MH is
    // never handed to the next suite's meetings), baseline after.
    MhPool::run_leg(|owner, _prom_url| async move { body(owner).await }).await;
}

async fn body(owner: Arc<MhPool>) {
    let cluster = ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running");
    // The evidence is GC's log lines: fail now without Loki.
    let loki = require_loki(&cluster).await;
    // Before `up`: the registration under test is logged after this, by the
    // GC replicas serving now.
    let since_ns = since_now_ns();
    let gc_control = GcLogControl::begin().await;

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
    // The id THIS MH registered with: the scope of every read below.
    let handler_id = live_handler_id(&cluster, &entry.pod).await;
    eprintln!(
        "44: run-owned MH up on slot {} ({}, pod {:?}, handler {handler_id})",
        entry.slot, entry.address, entry.pod
    );
    let mine = HandlerScope::of(&cluster, &loki, &handler_id, since_ns);

    // The accepted registration happened before `up` returned; wait only for
    // its ingestion. A plain registration and a supersede are two lines, so
    // both are read on every poll.
    let ingest = ConsistencyCategory::LogAggregation.timeout();
    let deadline = std::time::Instant::now() + ingest;
    let read_accepted = || async {
        [
            mine.entries(GC_MH_REGISTERED).await,
            mine.entries(GC_MH_SUPERSEDED).await,
        ]
        .concat()
    };
    loop {
        if !read_accepted().await.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "R25 (gc-registration-not-logged): the MH on slot {} went Ready (GC accepted it), \
             but GC logged no accepted registration for handler {handler_id} within {ingest:?} \
             (LogQL `{}` / `{}`). If a line was reworded, update its LogLine const in \
             crates/env-tests/src/fixtures/loki.rs",
            entry.slot,
            mine.key.logql(GC_MH_REGISTERED),
            mine.key.logql(GC_MH_SUPERSEDED)
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    // THE CONTROL for both absence reads below: every serving GC replica's
    // stream is ingested past this moment (module doc), so a second
    // acceptance or a rejection logged by ANY replica is in Loki now.
    gc_control.ingested("R25", &cluster, &loki).await;
    let accepted: Vec<Entry> = read_accepted().await;
    let fields = |es: &[Entry]| -> Vec<String> {
        es.iter()
            .map(|e| e.json.get("fields").unwrap_or(&e.json).to_string())
            .collect()
    };
    assert_eq!(
        accepted.len(),
        1,
        "R25 (gc-registration-count): one MH start must be accepted exactly once by GC, got \
         {} accepted registration(s) for handler {handler_id}: {:?}",
        accepted.len(),
        fields(&accepted)
    );

    // No rejection of THIS handler by any replica (same control).
    for line in GC_MH_REJECTIONS {
        let rejected = mine.entries(line).await;
        assert!(
            rejected.is_empty(),
            "R25 (gc-registration-rejects): GC rejected this test's MH ({handler_id}) before \
             accepting it — `{}`: {:?}. The rendered Kind allowlists or the live address pool \
             disagree with GC's RegisterMH rule",
            line.message,
            fields(&rejected)
        );
    }
}
