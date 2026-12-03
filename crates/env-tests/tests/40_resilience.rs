//! Resilience tests: NetworkPolicy enforcement (canary pods) and the MH pool /
//! process-injector smoke legs that prove the story 4 resilience fixture end
//! to end (ADR-0039 §7, §9; R-39).
//!
//! The resilience legs live in THREE binaries, split so each fits the Layer-7
//! per-binary budget (`scripts/layer7.sh`, `DEVLOOP_ENV_TEST_BINARY_BUDGET`):
//! this one, `40_resilience_handler_loss.rs` (crash with replacement, zombie,
//! stranded pair) and `40_resilience_planned_transfer.rs` (planned transfer
//! with and without a target). The convention below governs all three; their
//! shared helpers are `env_tests::fixtures::resilience_legs`.
//!
//! # Isolation convention (EVERY test in these binaries is `#[serial]`)
//!
//! Story 4 has no per-test isolation of the MH pool; it relies on
//! serialization. Every destructive env-test (kill, freeze, drain) lives in
//! THESE binaries; two more binaries are pool legs because they bring UP a
//! run-owned MH (28, which overloads its own; 44, which registers one). Every
//! test in all of them carries `#[serial]`,
//! because `serial_test` only serializes MARKED tests: one unmarked test could
//! run beside a frozen or killed MH. `cargo test` runs binaries one at a time
//! and Playwright runs `workers: 1`, so within one Layer-7 run a killed,
//! frozen or drained MH affects only the test that did it. The rule is checked
//! at Layer 4 by `env_tests::resilience_hygiene` (token-level, for these files
//! AND any other binary that calls a pool-mutating fixture API, e.g. 44).
//!
//! Concurrent runs sharing one cluster are NOT isolated: they fail loudly with
//! `foreign-mh-activity` (`MhPool::assert_baseline`, before and after every
//! leg), never pass falsely.
//!
//! No leg waits on or asserts on a Prometheus counter, pinned to a pod or not
//! (operator ruling: a counter is process-wide, so it is not evidence about a
//! leg's meeting or handler), and none reads a log line: a leg asserts only
//! what its own clients and probes observe (the handler sets and stream
//! assignments a participant received, frames, dials, the read-only
//! `GetMeetingRegistration` probe). A meeting that could be handed a leg's
//! run-owned MH as a replacement is one whose MHs were released behind MC's
//! back; the suites that do that (the injection suites 26 and 38) prove
//! their OWN meeting ended before returning (`fixtures::meeting_end`), and the
//! binaries that run right before the pool-leg binaries (38 before the 40s;
//! 41-43 before 44) either do so (42 and 43 end and prove every meeting their
//! dial proof creates) or open none — keep that in mind when renumbering. 27
//! before 28 is safe for a different reason: 27
//! releases nothing behind MC's back, so its meetings (ended by MC's
//! disconnect grace) keep their baseline handlers and are never offered 28's
//! run-owned MH. BACKSTOP: a suite that PANICS before its end path
//! still orphans its meeting for MC's disconnect grace; a later leg then fails
//! LOUDLY as `foreign-mh-activity` (`assert_baseline`), never with corrupted
//! evidence.
//!
//! Every pool leg uses only FIXTURE-OWNED MHs (owner = the run token), tears
//! down explicitly and asserts it (`MhPool::run_leg`: `teardown_and_settle`,
//! which also checks nothing is left owned by the run), and re-asserts the
//! baseline. A
//! panicking leg's `MhPool` Drop prints the exact reclaim command. The ONE
//! exception to "fixture-owned only" is the planned-transfer-without-a-target
//! leg, which drains a BASELINE MH (`--owner baseline`, never `--force`)
//! through `MhPool::run_baseline_drain_leg`; that scaffold restores B on
//! every exit path (contract §8(d)).
//!
//! Handler-loss legs (crash with replacement, zombie, stranded pair): see
//! `40_resilience_handler_loss.rs`. Since MC-C, MC asks GC for a replacement after EVERY
//! removal, so each such leg ends its participants INSIDE the leg — graceful
//! leaves, then THAT meeting proved ended (held by a serving MH before the
//! leave, by none after: `meeting_end::leave_and_await_ended`; every placement
//! miss is proved the same way when it misses) — before `run_leg` tears the owned
//! MH down; otherwise MC would react to the teardown by placing the
//! still-live meeting on a baseline MH and perturb later baselines.
//!
//! Edge-sum (concurrent Σ P×(N+M)): 2

#![cfg(feature = "resilience")]

use env_tests::canary::{CanaryConfig, CanaryPod};
use env_tests::cluster::ClusterConnection;
use env_tests::fixtures::kube::blocking;
use env_tests::fixtures::mh_address::assert_addresses_unique;
use env_tests::fixtures::mh_pool::MhPool;
use serial_test::serial;

// ============================================================================
// MH pool fixture + injector smoke legs (T-1)
// ============================================================================

/// The pool fixture end to end on the live cluster: `up` (returns at MH
/// /ready) -> GC lists its address as selectable -> explicit, asserted `drain`
/// -> owner teardown leaves nothing owned by the run and GC no longer lists
/// the address -> baseline restored. No assertion reads a metric.
#[tokio::test]
#[serial]
async fn mh_pool_fixture_up_selectable_drain_restores_baseline() {
    MhPool::run_leg(|pool, _prom_url| async move {
        let cluster = ClusterConnection::new()
            .await
            .expect("Failed to connect to cluster - ensure port-forwards are running");
        let slot = pool.up_selectable(&cluster).await;
        let listed = {
            let s = slot.clone();
            blocking(move || s.entry()).await
        };
        assert_eq!(
            listed.owner.as_deref(),
            Some(pool.token()),
            "up's MH is run-owned"
        );
        assert_eq!(listed.pod_uid.as_deref(), Some(slot.pod_uid.as_str()));
        blocking(move || slot.drain()).await;
    })
    .await;
}

/// The injector end to end on a fixture-owned MH: freeze (mh.sh observes
/// `/proc/<pid>/stat` = T: the freeze TOOK EFFECT) -> resume inside the live
/// liveness budget with restart_count and pod_uid unchanged -> kill with an
/// in-place restart (same pod_uid, restart_count + 1) -> GC lists it again ->
/// teardown -> the R-28 address invariant still holds.
#[tokio::test]
#[serial]
async fn mh_injector_freeze_resume_then_kill_restarts_in_place() {
    MhPool::run_leg(|pool, _prom_url| async move {
        let cluster = ClusterConnection::new()
            .await
            .expect("Failed to connect to cluster - ensure port-forwards are running");
        let slot = pool.up_selectable(&cluster).await;
        let before = slot.restart_count;

        let frozen = blocking(move || slot.freeze()).await;
        // The CONT call costs about what the STOP call did (same mechanism),
        // so resuming in time needs 2 x stop_call inside the budget.
        assert!(
            2 * frozen.stop_call() < frozen.budget(),
            "the STOP call took {:?}; with a CONT of similar cost the {:?} liveness budget \
             cannot be met",
            frozen.stop_call(),
            frozen.budget()
        );
        let mut slot = frozen.resume().await;
        assert_eq!(slot.restart_count, before, "freeze/resume never restarts");

        let uid = slot.pod_uid.clone();
        slot.kill().await;
        assert_eq!(
            slot.restart_count,
            before + 1,
            "KILL restarts the container in place"
        );
        assert_eq!(
            slot.pod_uid, uid,
            "same pod: an in-place restart, never a pod delete"
        );
        // R-28 on the RESTARTED incarnation (its fresh startup log and its slot
        // address) while it is still in the pool; the gather settles all pods.
        // The dial proof needs a meeting placed on the restarted MH too: wait
        // until GC lists its address as selectable again.
        env_tests::fixtures::gc_fleet::wait_owned_mh_selectable(
            &cluster,
            std::slice::from_ref(&slot.address),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        assert_addresses_unique(&cluster).await;
    })
    .await;
}

// ============================================================================
// NetworkPolicy Tests
// ============================================================================

/// Test that pods with allowed labels can reach the AC service.
/// This is a POSITIVE test to verify NetworkPolicy allows expected traffic.
///
/// The canary uses `app=gc-service` label to match the NetworkPolicy's
/// ingress rules, which allow traffic from gc-service pods.
///
/// If this test fails, it indicates either:
/// 1. The AC service is not running or not healthy
/// 2. The NetworkPolicy ingress rules don't allow gc-service traffic
/// 3. The canary pod deployment failed
#[tokio::test]
#[serial]
async fn test_same_namespace_connectivity() {
    // Deploy a canary pod with labels that match the NetworkPolicy ingress rules
    // The AC NetworkPolicy allows traffic from pods with app=gc-service
    let config = CanaryConfig {
        labels: "app=gc-service,test=network-policy".to_string(),
        ..CanaryConfig::default()
    };

    let canary = CanaryPod::deploy_with_config("dark-tower", config)
        .await
        .expect("Failed to deploy canary pod in dark-tower namespace");

    // Test connectivity to AC service health endpoint
    // Using service DNS name which resolves within the cluster
    let target_url = "ac-service:8082";
    let can_reach = canary.can_reach("ac-service", 8082).await;

    // Cleanup before asserting (ensure cleanup even on failure)
    let cleanup_result = canary.cleanup().await;

    // Now assert
    assert!(
        can_reach,
        "Canary pod with app=gc-service label should be able to reach AC service at {}. \
         This validates NetworkPolicy allows expected ingress traffic. \
         If this fails, check: 1) AC service is running, 2) NetworkPolicy ingress rules, \
         3) Pod labels match NetworkPolicy selectors.",
        target_url
    );

    // A failed cleanup leaks a canary pod into the next run: fail loudly,
    // after the primary assertion so it never hides that result.
    if let Err(e) = cleanup_result {
        panic!("canary cleanup failed (pod leaked into dark-tower): {e}");
    }
}

/// Test that NetworkPolicy blocks cross-namespace traffic to AC service.
/// This is a NEGATIVE test to verify NetworkPolicy enforcement.
///
/// Test interpretation:
/// - If ONLY this test passes (positive fails): NetworkPolicy is blocking ALL traffic (misconfigured)
/// - If BOTH tests pass: NetworkPolicy is NOT enforced (security gap!)
/// - If positive passes, negative fails: NetworkPolicy is working correctly
#[tokio::test]
#[serial]
async fn test_network_policy_blocks_cross_namespace() {
    // Use a unique test namespace to ensure isolation
    let test_namespace = "canary-test-isolated";

    // Deploy a canary pod in a DIFFERENT namespace from AC service
    let canary = CanaryPod::deploy(test_namespace).await.unwrap_or_else(|e| {
        panic!(
            "Failed to deploy canary pod in {}: {}. \
                 Ensure kubectl is configured and has permissions to create namespaces/pods.",
            test_namespace, e
        )
    });

    // Try to reach AC service from the different namespace
    // Using fully-qualified service DNS: <service>.<namespace>.svc.cluster.local
    let target_url = "ac-service.dark-tower.svc.cluster.local:8082";
    let can_reach = canary
        .can_reach("ac-service.dark-tower.svc.cluster.local", 8082)
        .await;

    // Cleanup before asserting (ensure cleanup even on failure)
    let cleanup_result = canary.cleanup().await;
    let namespace_result = cleanup_test_namespace(test_namespace);

    // Assert that cross-namespace traffic is blocked
    assert!(
        !can_reach,
        "Canary pod in '{}' namespace should NOT be able to reach AC service at {}. \
         This indicates NetworkPolicy is NOT enforced - SECURITY GAP! \
         Ensure NetworkPolicy is deployed in the dark-tower namespace to restrict ingress. \
         Expected: Connection blocked/timeout. Got: Connection succeeded.",
        test_namespace, target_url
    );

    // A failed cleanup leaks a pod or namespace into the next run, which then
    // fails confusingly: fail loudly, after the primary assertion so it never
    // hides that result.
    if let Err(e) = cleanup_result {
        panic!("canary cleanup failed (pod leaked into {test_namespace}): {e}");
    }
    if let Err(e) = namespace_result {
        panic!("test namespace cleanup failed ({test_namespace} leaked): {e}");
    }
}

/// Test that NetworkPolicy blocks cross-namespace traffic to GC's HTTP port.
///
/// GC's HTTP port is externally reachable (the ingress gateway in production,
/// the NodePort in Kind), which once tempted an admit-all `from: []` rule on
/// it, and that admitted every pod in every namespace too. The Kind overlay's
/// NodePort rule admits only NON-pod sources, so a pod in another namespace
/// must still be blocked. GC's allowed external path is exercised by every
/// env-test that calls GC through `ENV_TEST_GC_URL` (the NodePort).
#[tokio::test]
#[serial]
async fn test_network_policy_blocks_cross_namespace_to_gc() {
    let test_namespace = "canary-test-isolated";

    let canary = CanaryPod::deploy(test_namespace).await.unwrap_or_else(|e| {
        panic!(
            "Failed to deploy canary pod in {}: {}. \
                 Ensure kubectl is configured and has permissions to create namespaces/pods.",
            test_namespace, e
        )
    });

    let target_url = "gc-service.dark-tower.svc.cluster.local:8080";
    let can_reach = canary
        .can_reach("gc-service.dark-tower.svc.cluster.local", 8080)
        .await;

    // Cleanup before asserting (ensure cleanup even on failure)
    let cleanup_result = canary.cleanup().await;
    let namespace_result = cleanup_test_namespace(test_namespace);

    assert!(
        !can_reach,
        "Canary pod in '{}' namespace should NOT be able to reach GC service at {}. \
         GC's NetworkPolicy admits external clients only via the ingress gateway (prod) \
         or non-pod sources (Kind overlay); a pod in another namespace reaching it is a \
         SECURITY GAP. Expected: Connection blocked/timeout. Got: Connection succeeded.",
        test_namespace, target_url
    );

    // A failed cleanup leaks a pod or namespace into the next run: fail
    // loudly, after the primary assertion so it never hides that result.
    if let Err(e) = cleanup_result {
        panic!("canary cleanup failed (pod leaked into {test_namespace}): {e}");
    }
    if let Err(e) = namespace_result {
        panic!("test namespace cleanup failed ({test_namespace} leaked): {e}");
    }
}

/// Delete a test namespace created by a NetworkPolicy test. Errors are
/// returned, never discarded: a leaked namespace breaks the next run.
fn cleanup_test_namespace(namespace: &str) -> Result<(), String> {
    use std::process::Command;

    // Only cleanup namespaces we created for testing
    if !namespace.starts_with("canary-test") {
        return Err(format!(
            "refusing to delete '{namespace}': not a canary-test namespace"
        ));
    }

    let output = Command::new("kubectl")
        .args(["delete", "namespace", namespace, "--ignore-not-found=true"])
        .output()
        .map_err(|e| format!("kubectl could not run: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "kubectl delete namespace exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}
