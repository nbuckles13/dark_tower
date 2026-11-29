//! Environment Integration Test Suite
//!
//! This crate provides integration tests for the Dark Tower local development environment.
//! Tests validate that the Kubernetes deployment, observability stack, and service flows
//! work correctly against actual deployment artifacts.
//!
//! # Features
//!
//! - `smoke`: Fast cluster health checks (30s)
//! - `flows`: Service flow tests (2-3min), including cross-service AC+GC flows
//! - `observability`: Metrics validation, and the one log-pipeline test (Loki required by it alone)
//! - `resilience`: Pod restart and chaos tests (5min+)
//! - `all`: Enable all test categories
//!
//! # Prerequisites
//!
//! 1. Kind cluster running: `./infra/kind/scripts/setup.sh`
//! 2. Port-forwards active: AC (8082), GC (8080), Prometheus (9090), Grafana (3000), Loki (3100; read only by the log-pipeline test in `30_observability.rs`)
//! 3. kubectl in PATH for NetworkPolicy diagnostics
//!
//! # Usage
//!
//! ```bash
//! # From repo root - runs 0 env-tests (no default features)
//! cargo test
//!
//! # Smoke tests only (30s)
//! cargo test -p env-tests --features smoke
//!
//! # Smoke + service flows (3min)
//! cargo test -p env-tests --features smoke,flows
//!
//! # Pre-deploy validation - full suite (8-10min)
//! cargo test -p env-tests --features all
//! ```

/// Namespace every Dark Tower workload runs in.
///
/// Single home, because two test files assert against it and a bare constant
/// duplicated per file is the drift this crate's own guards exist to catch.
/// NOT `default`: nothing has ever run there, and probes pointed at an empty
/// namespace return an empty result set that reads as a clean assertion.
pub const NAMESPACE: &str = "dark-tower";

/// The repository root, for tests that compare the live cluster against files
/// in the tree (alert-rule files, overlay patches).
///
/// Single home for the same reason as [`NAMESPACE`]: two test files need it,
/// and a per-file copy is a second encoding of the crate's position in the
/// repo that drifts the first time the crate moves.
pub fn repo_root() -> std::path::PathBuf {
    // CARGO_MANIFEST_DIR is `<repo>/crates/env-tests`.
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root is two levels above the crate manifest")
        .to_path_buf()
}

pub mod canary;
pub mod cluster;
pub mod eventual;
pub mod fixtures;
#[cfg(test)]
mod resilience_hygiene;
