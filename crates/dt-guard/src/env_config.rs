//! `env-config` subcommand — validates consistency between Rust service
//! config and the Kubernetes manifests that supply it.
//!
//! # Checks
//!
//! 1. Every `MissingEnvVar("VAR")` in `crates/<svc>/src/config.rs` is declared
//!    by **every** workload in `infra/services/<svc>/`. Per-workload, not
//!    union: a var present in `mc-0` but missing from `mc-1` is a real
//!    production defect (that pod CrashLoops) even though its sibling is fine.
//! 2. Every `configMapKeyRef` resolves — the named ConfigMap exists in the
//!    service directory, or is a SHARED generator in a generator-only sibling
//!    base (see "Cross-base resolution" below), **and** declares the named key.
//!    Resolution is name-scoped: the `(configMapKeyRef.name, key)` pair is
//!    looked up against that specific ConfigMap's `data:` block, never against
//!    a directory-wide union of every key in sight.
//! 3. Every ConfigMap `data:` key is referenced by at least one workload
//!    **naming that ConfigMap**. A key in `mc-0-config` referenced only by
//!    `mc-0-deployment.yaml` is correct; the same key referenced only by
//!    `mc-1-deployment.yaml` (which names `mc-1-config`) is an orphan. For a
//!    shared generator the referencing workload may live in ANY base: a
//!    profile key referenced by nobody is an orphan; one referenced only by
//!    MC (not MH) is not.
//! 4. Every `configMapKeyRef.key` equals the name of the env var it feeds. A
//!    crossed reference — env `MH_STREAM_COST_VIDEO_BPS` pointing at key
//!    `MH_STREAM_COST_AUDIO_BPS` — passes checks 1-3 (the var is declared, the
//!    pair resolves, the key is referenced) and starts a healthy-looking pod
//!    running the WRONG value. See [`CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID`] for
//!    why this is frozen repo-wide and why it is scoped to ConfigMaps only.
//! 5. (Since the 2026-11-12 join-window devloop.) Every `data:` key an OVERLAY
//!    ConfigMap patch (`infra/kubernetes/overlays/<o>/services/<base>/`, its
//!    `patches:` `path:` files) sets is consumed. Within ONE service check 5
//!    reports only "read by nothing" (one hit on the patch); the per-workload
//!    duty — replicas reading the same keys — MOVED to check 6, so do not
//!    re-add it here (one defect must be one finding). Across bases, for
//!    shared-generator overlays (e.g. the codec profile), check 5 keeps a
//!    per-workload arm for overlay-only keys (no replica relation there); a
//!    base-declared key the overlay only re-values needs SOME reader. Check 2 accepts an
//!    `optional: true` ref to an overlay-only key. Declaration semantics on
//!    the patch document, no kustomize build; every form not parsed here is
//!    `unsupported_configmap_patch_form`, never a skip.
//! 6. (Since the 2026-11-12 join-window devloop.) Within ONE service, every
//!    workload that reads a ConfigMap — a local one or a shared generator —
//!    reads the SAME keys of it with the SAME `optional:` (replica lockstep,
//!    per workload). Rule 1 covers only `MissingEnvVar` keys; an optional key
//!    dropped from one replica, or one replica's ref flipped hard, would
//!    otherwise pass every check. Never across bases (MC and MH legitimately
//!    read different subsets of the shared codec profile). Keyed by ConfigMap
//!    NAME, so per-instance maps (`mc-0-config` vs `mc-1-config`) are outside
//!    it by construction: check 3 covers keys declared there, and a key
//!    declared in neither per-instance map and read by neither is unguarded
//!    by design. Within a service, check 5 reports only "read by nothing";
//!    its per-workload half is this check.
//! 7. (Since the 2026-11-15 meeting-end-safety devloop.) No workload reads a
//!    key its service's `config.rs` REQUIRES (a `MissingEnvVar` key) through an
//!    `optional: true` ref. Optional is the shape of "a code default applies
//!    when absent"; a required key has no default, so an optional ref to it
//!    only moves the failure from a loud `CreateContainerConfigError` to a
//!    later `MissingEnvVar` — and is the shape that once hid a silent fallback.
//!    Keys no `config.rs` reads (retired keys) are outside it by construction.
//!
//! # Discovery
//!
//! Manifests are discovered by **parsed `kind:`**, never by filename. Filename
//! probing is what made this guard silently skip `mc-service` and `mh-service`
//! for the whole of their existence — they use per-instance workload names
//! (`mc-0-deployment.yaml`) that a two-name lookup could not see, while the run
//! still reported `STATUS=OK REASON=env-config-clean-4-services`, a clean
//! verdict for a count that included the two services it had skipped. A
//! filename *glob* would only have replaced one literal with a longer one and
//! re-opened the hole at the next naming change. Kind-based discovery has no
//! filename convention to drift from, and it makes an unrecognised manifest a
//! loud failure rather than an invisible omission.
//!
//! **ConfigMaps are generated** (ADR-0038 §2): a service's ConfigMaps are
//! `configMapGenerator` entries in its `kustomization.yaml`, read through the
//! shared `common::kustomize_generators` parser into the same name-scoped
//! model as a `kind: ConfigMap` document (keyed by the generator name, which is
//! what every base `configMapKeyRef` uses before kustomize hash-suffixes it).
//! An unreadable generator or source is a hard error, and the OK line carries
//! the ConfigMap count, so a guard that stopped seeing generators cannot report
//! a vacuous check 3 as clean.
//!
//! # Cross-base resolution (shared generators)
//!
//! A **generator-only base** under `infra/services/` — a kustomization with a
//! `configMapGenerator` and no `resources` (e.g. `media-codec-profile/`) — owns
//! a ConfigMap that workloads in OTHER bases consume. Membership comes from the
//! ONE [`shared_generator_index`] (also consumed by `kustomize` R-21), never a
//! list here. Rules:
//!
//! - A canonical workload's ref resolves LOCAL-FIRST, then against the shared
//!   index. A ref to a generator in a sibling base that is NOT generator-only
//!   (another service's own config, `redis.conf`, …) stays
//!   `configmap_not_found`: one service never silently binds to another's
//!   private config.
//! - A shared name declared by two bases (two generator-only bases, or a
//!   generator-only base and any other base) is a hard
//!   [`CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID`] error and is never
//!   resolved — no last-wins, mirroring [`DUPLICATE_CONFIGMAP_NAME_RULE_ID`].
//! - Orphan detection for a shared generator runs AFTER every service, over
//!   `configMapKeyRef`s from every canonical workload plus every workload in
//!   the non-canonical bases. A non-canonical workload consuming a shared
//!   generator by `envFrom` or volume is `unsupported_env_source` (its
//!   key-consumption is unknowable). SOUNDNESS: shared orphan checks are
//!   suppressed exactly when some service's are (an unreadable import, or an
//!   envFrom/malformed ref naming the shared map) — and every such case
//!   carries a FATAL hit, so the suppressed orphans never hide behind a green
//!   run (same argument as `suppress_all_orphans` below).
//!
//! # Scope boundary — read this before trusting the status line
//!
//! This guard covers `infra/services/<svc>/` for the canonical services, the
//! generator-only bases they consume, and — check 5 only — the ConfigMap
//! PATCHES of their overlays (`infra/kubernetes/overlays/**`): the keys an
//! overlay adds to or re-values on a base ConfigMap. It does NOT cover
//! overlay patches to WORKLOADS (env added or removed in an overlay) or
//! overlay-created resources; that needs a patch-semantics resolution model
//! (and a kustomize build) and stays tracked in `docs/TODO.md`
//! § Infrastructure Validation in Devloops.
//! `env-config-clean-<S>-services-<W>-workloads-<C>-configmaps-<P>-overlay-configmap-patches`
//! therefore means "the base
//! service manifests are consistent", not "MH's ConfigMap surface is checked".
//! Coverage that is stated can be audited; coverage that is assumed cannot.

use crate::common::explain::{print_finding, Finding};
use crate::common::kustomize_generators::{
    config_map_generators, generator_keys, shared_generator_index, SharedGeneratorIndex,
};
use crate::common::path_safety::resolve_cited_path;
use crate::common::pod_spec::{
    container_configmap_refs, containers, env_from_is_list, meta_str, parse_docs,
    pod_configmap_refs, pod_spec, ConfigMapRefKind,
};
use crate::common::services::{infra_service_bases, INFRA_OVERLAYS_DIR, INFRA_SERVICES_DIR};
use crate::common::status::emit_ok;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_norway::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// -----------------------------------------------------------------------------
// Rule ids.
// -----------------------------------------------------------------------------

pub const MISSING_IN_MANIFEST_RULE_ID: &str = "missing_in_manifest";
pub const KEY_NOT_IN_CONFIGMAP_RULE_ID: &str = "key_not_in_configmap";
pub const ORPHAN_CONFIGMAP_KEY_RULE_ID: &str = "orphan_configmap_key";
/// A `configMapKeyRef` names a ConfigMap with no manifest in the service dir.
/// Distinct from [`KEY_NOT_IN_CONFIGMAP_RULE_ID`] because the 2am action
/// differs: "I cannot find this ConfigMap" sends the reader to an overlay or a
/// typo'd `name:`, "this key is not in the ConfigMap it names" sends them to
/// that ConfigMap's `data:` block.
pub const CONFIGMAP_NOT_FOUND_RULE_ID: &str = "configmap_not_found";
/// The service has config + an infra dir but no discoverable workload. Hard
/// FAIL, never a warn-and-continue — a skipped service reported as clean is
/// the defect this guard exists to make impossible.
pub const NO_WORKLOAD_MANIFEST_RULE_ID: &str = "no_workload_manifest";
/// `crates/<svc>/src/config.rs` or `infra/services/<svc>/` is absent.
pub const SERVICE_INPUTS_MISSING_RULE_ID: &str = "service_inputs_missing";
/// A manifest document's `kind` is in neither the workload set nor the
/// no-pod-spec set (or the document has no `kind` at all).
pub const UNCLASSIFIED_MANIFEST_KIND_RULE_ID: &str = "unclassified_manifest_kind";
/// A workload document whose pod spec could not be located — refuses to pass
/// vacuously on zero containers.
pub const WORKLOAD_MISSING_POD_SPEC_RULE_ID: &str = "workload_missing_pod_spec";
/// A container uses `envFrom`. The guard cannot reason about bulk env
/// injection, so it declines to claim coverage rather than checking the
/// per-key references it *can* see and reporting clean.
pub const UNSUPPORTED_ENV_SOURCE_RULE_ID: &str = "unsupported_env_source";
/// An `env` entry the guard cannot fully read: no `name`, or a
/// `configMapKeyRef` missing its `name` or `key`. Surfaced rather than
/// silently dropped — a dropped `configMapKeyRef` would misattribute its key
/// as an orphan on the ConfigMap, sending remediation to delete a key that IS
/// referenced, just malformedly.
pub const MALFORMED_ENV_REFERENCE_RULE_ID: &str = "malformed_env_reference";
/// Two ConfigMap documents in one service dir share a `metadata.name`. Fatal to
/// a name-scoped resolver whose entire premise is that `metadata.name`
/// identifies the document — a silent last-wins collapse would hide both.
pub const DUPLICATE_CONFIGMAP_NAME_RULE_ID: &str = "duplicate_configmap_name";
/// A shared (generator-only base) ConfigMap name is declared by more than one
/// base under `infra/services/`. The cross-base twin of
/// [`DUPLICATE_CONFIGMAP_NAME_RULE_ID`]: a name-scoped resolver that picked one
/// would silently bind workloads to whichever base it saw last. The name is
/// never resolved (see [`SharedGeneratorIndex::ambiguous`]).
pub const CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID: &str =
    "configmap_name_ambiguous_across_bases";
/// A `configMapKeyRef`'s `key` differs from the name of the env var it feeds.
///
/// **The failure it catches is silent at runtime.** A crossed reference
/// resolves, the pod starts, readiness passes — and the process runs a value
/// meant for a different variable. Checks 1-3 all pass over it: the var is
/// declared, the `(name, key)` pair resolves, and the key is referenced. The
/// motivating case is story 2's egress chain, where env
/// `MH_STREAM_COST_VIDEO_BPS` wired to key `MH_STREAM_COST_AUDIO_BPS` in one
/// workload silently raises that pod's derived stream ceiling by more than an
/// order of magnitude.
///
/// **`key == env name` is FROZEN REPO-WIDE, deliberately.** It was verified
/// zero-violation across every `configMapKeyRef` in `infra/` when this rule was
/// introduced (2026-09-23). It forecloses a deliberate "env name differs from
/// key" pattern for ConfigMaps. If a real need for one ever appears, that is a
/// rule change to be argued on its own merits — not a mystery red to be
/// silenced, and not an allow-list entry added in passing.
///
/// **Scoped to `configMapKeyRef` ONLY — do not widen it to `secretKeyRef`.**
/// There is a live, legitimate in-tree counter-example on the secret side:
/// `infra/services/redis/statefulset.yaml` maps env `REDISCLI_AUTH` to secret
/// key `REDIS_PASSWORD`, because `redis-cli` reads a fixed env name it does not
/// choose. "Why not secrets too?" is the obvious next extension, and that file
/// is the answer.
///
/// **Not redundant with the env-test that checks the same invariant.**
/// `crates/env-tests/tests/01_mh_deployment_config.rs` asserts `key == name` on
/// the LIVE MH pods. This rule checks declared manifests at Layer 3; the
/// env-test checks cluster state at Layer 7 and earns its keep exactly when
/// the cluster does not match the manifests (a hand `kubectl apply -f`, a
/// partial rollout). Do not delete either as a duplicate of the other.
pub const CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID: &str = "configmap_key_name_mismatch";

/// Check 6: within ONE service, workloads that read the same ConfigMap read
/// different key sets from it — per-instance replicas (mc-0 / mc-1) drifted
/// apart. Rule 1 catches this only for `MissingEnvVar` keys; an OPTIONAL key
/// (a Rust default applies when absent) dropped from one replica would start
/// that pod on a different value with every other check green.
pub const CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID: &str = "configmap_refs_not_in_lockstep";

/// Check 7: a workload reads a key its service's `config.rs` REQUIRES through
/// an `optional: true` ref (the shape of a silent fallback, on a key that has
/// none).
pub const REQUIRED_KEY_OPTIONAL_REF_RULE_ID: &str = "required_key_optional_ref";

/// Check 5: an OVERLAY ConfigMap patch adds a `data:` key that no base
/// workload consumes (no `configMapKeyRef` naming that ConfigMap and key). A
/// strategic merge on a ConfigMap is additive, so such a key reaches the
/// cluster's ConfigMap and is read by NOTHING — a silent no-op override (the
/// 2026-11-12 join-window devloop shipped exactly this: a Kind window override
/// MC never received, discovered only by a Layer-7 timeout).
pub const OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID: &str = "overlay_configmap_key_unconsumed";

/// An overlay shape that can add ConfigMap keys but that check 5 does not
/// parse (inline patch, unreadable `path:`, kindless JSON6902 document,
/// `configMapGenerator` / `patchesStrategicMerge` / `patchesJson6902`) —
/// refuses to pass check 5 vacuously.
pub const UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID: &str = "unsupported_configmap_patch_form";

/// An overlay ConfigMap patch names a ConfigMap that is neither the base's own
/// nor a shared generator — its keys cannot be checked against any consumer.
pub const OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID: &str = "overlay_configmap_not_in_base";

/// Rule-id → FAIL-token, in precedence order. The first id with any hit names
/// the run.
///
/// Coverage faults precede content faults: "the guard could not apply" outranks
/// "the guard applied and found something", because the former means there is
/// unchecked surface and the latter does not. Within the content half,
/// `configmap_not_found` leads — it is runtime-fatal (`CreateContainerConfigError`,
/// the pod never starts) and it is the one content fault that can be a coverage
/// gap in content clothing, since it fires exactly when a ConfigMap might be
/// supplied from outside this guard's scope.
///
/// This table is exhaustive over the rule-id constants above; `all_rule_ids_have_a_precedence_entry`
/// fails the build's test suite if a new id is added without one.
const RULE_PRECEDENCE: &[(&str, &str)] = &[
    (NO_WORKLOAD_MANIFEST_RULE_ID, "no-workload-manifest"),
    (SERVICE_INPUTS_MISSING_RULE_ID, "service-inputs-missing"),
    (
        UNCLASSIFIED_MANIFEST_KIND_RULE_ID,
        "unclassified-manifest-kind",
    ),
    (DUPLICATE_CONFIGMAP_NAME_RULE_ID, "duplicate-configmap-name"),
    (
        CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID,
        "configmap-name-ambiguous-across-bases",
    ),
    (
        WORKLOAD_MISSING_POD_SPEC_RULE_ID,
        "workload-missing-pod-spec",
    ),
    (UNSUPPORTED_ENV_SOURCE_RULE_ID, "unsupported-env-source"),
    (
        UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID,
        "unsupported-configmap-patch-form",
    ),
    (MALFORMED_ENV_REFERENCE_RULE_ID, "malformed-env-reference"),
    (CONFIGMAP_NOT_FOUND_RULE_ID, "configmap-not-found"),
    (
        OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID,
        "overlay-configmap-not-in-base",
    ),
    (MISSING_IN_MANIFEST_RULE_ID, "missing-in-manifest"),
    (KEY_NOT_IN_CONFIGMAP_RULE_ID, "key-not-in-configmap"),
    // After the two runtime-fatal reference faults (they stop a pod starting,
    // so they outrank), before orphan: a crossed ref starts a healthy-looking
    // pod on the WRONG value, which is worse than a key that does nothing.
    (
        CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID,
        "configmap-key-name-mismatch",
    ),
    // An overlay override that reaches nothing: the deployed behaviour
    // silently differs from what the overlay states.
    (
        OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID,
        "overlay-configmap-key-unconsumed",
    ),
    (
        CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID,
        "configmap-refs-not-in-lockstep",
    ),
    (
        REQUIRED_KEY_OPTIONAL_REF_RULE_ID,
        "required-key-optional-ref",
    ),
    (ORPHAN_CONFIGMAP_KEY_RULE_ID, "orphan-key"),
];

// -----------------------------------------------------------------------------
// Manifest-kind classification.
// -----------------------------------------------------------------------------

/// Kinds that carry a pod template at `spec.template.spec`.
///
/// ANCHOR (DRY): `crates/dt-guard/src/kustomize_tools.rs::SECURITY_CONTEXT_KINDS`
/// is the *other* answer in this binary to "which kinds carry a pod spec"
/// (`{Deployment, StatefulSet, Job, CronJob}` — security-owned R-18 policy,
/// with `DaemonSet` held out as the host-access carve-out). This list is
/// env-config's discovery set, `{Deployment, StatefulSet, DaemonSet}`: every
/// kind that can carry env configuration in a canonical service directory.
/// Neither is the other's SSoT — do not fold them together.
///
/// `Job`/`CronJob` are absent here because this guard walks only
/// `CANONICAL_SERVICES`, whose directories hold no Job (the `db-migrate` Job
/// lives in `infra/services/db-migrate/`, which has no `config.rs` and is
/// outside this rule, not a gap in it). A `Job`'s pod spec is at
/// `spec.template.spec` — the same depth as a Deployment's; only `CronJob`
/// nests one level deeper, under `spec.jobTemplate.spec.template.spec`.
/// If either kind ever appears in a service directory it reds this guard as
/// `unclassified_manifest_kind` — see [`NO_POD_SPEC_KINDS`] — and must then be
/// added here with its pod-spec path, never silenced.
const WORKLOAD_KINDS_WITH_POD_SPEC: &[&str] = &["Deployment", "StatefulSet", "DaemonSet"];

/// Kinds that legitimately live in a service directory and **carry no pod
/// spec**. That is the membership rule, and it is stated here rather than in a
/// commit message on purpose.
///
/// If a `Job` (or any other pod-carrying kind) ever reds this guard with
/// `unclassified_manifest_kind`, the fix is to add it to
/// [`WORKLOAD_KINDS_WITH_POD_SPEC`] and implement its pod-spec path — NOT to
/// silence the failure by adding it here. Doing that would restore the exact
/// defect this guard was rewritten to remove: a workload the guard cannot see,
/// reported as clean. A kind belongs in this list only if it has no pod
/// template at all.
const NO_POD_SPEC_KINDS: &[&str] = &[
    "Service",
    "NetworkPolicy",
    "PodDisruptionBudget",
    "ServiceMonitor",
    "Secret",
    "PersistentVolumeClaim",
    "ServiceAccount",
    "Role",
    "RoleBinding",
    // AC's TokenReview right (ADR-0041 §3): a ClusterRole and its binding.
    "ClusterRole",
    "ClusterRoleBinding",
    "Ingress",
    "HorizontalPodAutoscaler",
    // cert-manager Certificate (ADR-0041 §1): a request for a TLS Secret, no pod template.
    "Certificate",
];

const CONFIGMAP_KIND: &str = "ConfigMap";
const KUSTOMIZATION_KIND: &str = "Kustomization";

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
/// Discovers a service's REQUIRED environment variables from its `config.rs`.
///
/// `\s*` after the paren is LOAD-BEARING, not defensive. Without it the paren
/// and the literal had to be contiguous, so a call site rustfmt wrapped — which
/// it does as soon as the expression nests deeply enough —
///
/// ```text
/// ConfigError::MissingEnvVar(
///     "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
/// )
/// ```
///
/// silently dropped out of the discovered set. The guard then checked nothing
/// for that variable — no per-workload manifest coverage, no orphan detection —
/// **while still printing `STATUS=OK` with a byte-identical REASON token**. That
/// is a clean verdict over surface it stopped checking, and it is invisible by
/// construction: nothing fails, so nobody looks. Found in mh-service (story 2
/// task 8), where one formatting pass hid two keys.
///
/// It stays anchored on the literal: the variable name must still be a
/// contiguous upper-case string literal, because that is what makes a required
/// variable greppable at all. A `require(vars, key)` helper erases every
/// literal and no regex can see through it — each service's `config.rs` carries
/// that warning at its own call sites.
static MISSING_ENV_VAR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"MissingEnvVar\(\s*"([A-Z_][A-Z0-9_]*)""#).expect("static pattern compiles")
});

// -----------------------------------------------------------------------------
// Model.
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) rule_id: &'static str,
    pub(crate) detail: String,
    pub(crate) file: PathBuf,
}

/// Outcome of a full run. The counts are the honest ones: `checked_services`
/// counts services actually checked (not services iterated), and
/// `checked_workloads` makes a silently-dropped instance manifest visible in
/// the status line rather than only in a diff.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) checked_services: usize,
    pub(crate) checked_workloads: usize,
    /// ConfigMaps (plain or generated) resolved across checked services — the
    /// positive control that generator-sourced maps were actually seen.
    pub(crate) checked_configmaps: usize,
    /// Overlay ConfigMap patch documents read by check 5 — the positive
    /// control that overlays were actually seen.
    pub(crate) checked_overlay_configmap_patches: usize,
    pub(crate) hits: Vec<Hit>,
}

/// One workload document, reduced to what the checks need.
#[derive(Debug)]
struct Workload {
    /// Repo-relative path of the file this document came from.
    path: PathBuf,
    /// Env var names declared across all containers and initContainers.
    env_names: BTreeSet<String>,
    /// `(configMapKeyRef.name, key)` pairs. The ConfigMap name is retained —
    /// dropping it is what would let a reference to the wrong ConfigMap pass.
    key_refs: BTreeSet<(String, String)>,
    /// The subset of `key_refs` marked `optional: true`. Check 2 accepts such
    /// a ref against a key that only an OVERLAY patch supplies (the base
    /// leaves it unset on purpose: a Rust default applies there).
    optional_refs: BTreeSet<(String, String)>,
    /// A container in this workload uses `envFrom`. When set, the guard cannot
    /// see the full env set, so checks 1 and 3 (which assert about *absence* —
    /// a required var not declared, a ConfigMap key not referenced) must not
    /// run against it: `envFrom` could supply either. The workload still counts
    /// as discovered and still carries an `unsupported_env_source` hit, so the
    /// run fails loudly rather than reporting a finding the guard cannot stand
    /// behind. Check 2 (explicit `configMapKeyRef`s resolve) stays valid — those
    /// references are real regardless of `envFrom`.
    uses_env_from: bool,
    /// ConfigMaps whose key-consumption the guard cannot fully see, so no key
    /// in them can be honestly called an orphan (check 3). Two sources: an
    /// `envFrom` bulk `configMapRef` (all keys might be consumed) and a
    /// malformed `configMapKeyRef` with `name` present but `key` absent (the
    /// intended key is unknowable). Scoped to the NAMED map — an `envFrom` on
    /// `mc-service-config` says nothing about a sibling `mc-1-config`, so
    /// suppression must not spill onto other ConfigMaps in the service.
    ambiguous_cm_names: BTreeSet<String>,
    /// A bulk `envFrom` `configMapRef` whose `name` could not be read. The
    /// imported ConfigMap is unknowable, so orphan checks cannot be scoped and
    /// must be suppressed service-wide *for this service only* — the sole case
    /// where broad suppression is justified, and it is made loud by a
    /// `malformed_env_reference` hit rather than silent.
    imports_unnamed_configmap: bool,
}

/// One ConfigMap document, keyed by its `metadata.name`.
#[derive(Debug)]
struct ConfigMapDoc {
    path: PathBuf,
    name: String,
    keys: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct Discovered {
    workloads: Vec<Workload>,
    configmaps: Vec<ConfigMapDoc>,
    hits: Vec<Hit>,
}

// -----------------------------------------------------------------------------
// Extraction.
// -----------------------------------------------------------------------------

fn extract_required_env_vars(content: &str) -> Vec<String> {
    let mut out: Vec<String> = MISSING_ENV_VAR_RE
        .captures_iter(content)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Read `metadata.name`, if present.
fn metadata_name(doc: &Value) -> Option<&str> {
    meta_str(doc, "name")
}

/// Extract env names and `configMapKeyRef` pairs from one workload document.
///
/// Returns `Err`-shaped hits alongside the workload so an `envFrom` container
/// or a missing pod spec becomes a finding rather than a silent zero.
fn parse_workload(doc: &Value, rel_path: &Path, dir: &str) -> (Option<Workload>, Vec<Hit>) {
    let mut hits: Vec<Hit> = Vec::new();

    let Some(pod) = pod_spec(doc) else {
        hits.push(Hit {
            rule_id: WORKLOAD_MISSING_POD_SPEC_RULE_ID,
            detail: format!(
                "{dir}: workload {name} has no spec.template.spec — cannot check its env wiring",
                name = metadata_name(doc).unwrap_or("<unnamed>"),
            ),
            file: rel_path.to_path_buf(),
        });
        return (None, hits);
    };

    let conts = containers(pod);
    if conts.is_empty() {
        // The rule id's doc promises this check ("refuses to pass vacuously on
        // zero containers"); a pod spec with no containers would otherwise be a
        // Workload with empty env, satisfying check 1 trivially.
        hits.push(Hit {
            rule_id: WORKLOAD_MISSING_POD_SPEC_RULE_ID,
            detail: format!(
                "{dir}: workload {name} has a pod spec but declares no containers or initContainers — nothing to check its env against",
                name = metadata_name(doc).unwrap_or("<unnamed>"),
            ),
            file: rel_path.to_path_buf(),
        });
        return (None, hits);
    }

    let mut env_names: BTreeSet<String> = BTreeSet::new();
    let mut key_refs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut optional_refs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut ambiguous_cm_names: BTreeSet<String> = BTreeSet::new();
    let mut imports_unnamed_configmap = false;
    let mut uses_env_from = false;

    for container in conts {
        let cname = container
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        if container.get("envFrom").is_some() {
            uses_env_from = true;
            hits.push(Hit {
                rule_id: UNSUPPORTED_ENV_SOURCE_RULE_ID,
                detail: format!(
                    "{dir}: container {cname} uses envFrom; this guard checks per-key configMapKeyRef only and will not claim coverage over bulk env injection"
                ),
                file: rel_path.to_path_buf(),
            });
            // envFrom present but not a list — e.g. written as a mapping, one
            // of the commonest YAML mistakes. Its imports are unreadable, so
            // suppress orphan checks conservatively (service-wide), but SAY
            // SO. An unexplained service-wide suppression is the silent
            // widening the per-ConfigMap handling below rules out.
            if !env_from_is_list(container) {
                imports_unnamed_configmap = true;
                hits.push(Hit {
                    rule_id: MALFORMED_ENV_REFERENCE_RULE_ID,
                    detail: format!(
                        "{dir}: envFrom is not a list (expected a sequence of sources); its imports are unreadable, so orphan checks are suppressed for this service"
                    ),
                    file: rel_path.to_path_buf(),
                });
            }
        }
        if let Some(env) = container.get("env").and_then(Value::as_sequence) {
            for entry in env {
                match entry.get("name").and_then(Value::as_str) {
                    Some(name) => {
                        env_names.insert(name.to_string());
                    }
                    None => hits.push(Hit {
                        rule_id: MALFORMED_ENV_REFERENCE_RULE_ID,
                        detail: format!("{dir}: an env entry has no `name` field"),
                        file: rel_path.to_path_buf(),
                    }),
                }
            }
        }
        // The walk is shared (`common::pod_spec`); the policy is this guard's.
        // Volume references are out of scope here: this guard checks env
        // wiring (R-21 in `kustomize` covers every reference shape).
        for r in container_configmap_refs(container) {
            match (r.kind, r.name, r.key) {
                // A bulk `configMapRef` import means every key of the named
                // ConfigMap might be consumed — suppress orphan checks for THAT
                // map only (below), not the whole service. A `configMapRef`
                // whose `name` cannot be read is unknowable: emit a malformed
                // hit and fall back to the conservative service-wide
                // suppression, never a silent widening.
                (ConfigMapRefKind::EnvFrom, Some(cm_name), _) => {
                    ambiguous_cm_names.insert(cm_name.to_string());
                }
                (ConfigMapRefKind::EnvFrom, None, _) => {
                    imports_unnamed_configmap = true;
                    hits.push(Hit {
                        rule_id: MALFORMED_ENV_REFERENCE_RULE_ID,
                        detail: format!(
                            "{dir}: an envFrom configMapRef has no readable `name`; the imported ConfigMap is unknowable"
                        ),
                        file: rel_path.to_path_buf(),
                    });
                }
                (ConfigMapRefKind::KeyRef, Some(cm_name), Some(cm_key)) => {
                    // Check 4. Recorded IN ADDITION to the ref, never instead of
                    // it: the crossed ref is still a real reference to `cm_key`,
                    // and dropping it would misreport that key as an orphan.
                    if let Some(name) = r.env_name {
                        if cm_key != name {
                            hits.push(Hit {
                                rule_id: CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID,
                                detail: format!(
                                    "{dir}: workload {w} env {name} reads key {cm_key} from ConfigMap {cm_name}; the key must equal the env var name (a crossed ref starts the pod on another variable's value)",
                                    w = metadata_name(doc).unwrap_or("<unnamed>"),
                                ),
                                file: rel_path.to_path_buf(),
                            });
                        }
                    }
                    key_refs.insert((cm_name.to_string(), cm_key.to_string()));
                    if r.optional {
                        optional_refs.insert((cm_name.to_string(), cm_key.to_string()));
                    }
                }
                // Missing `name` and/or `key`. Dropping this silently would let
                // the key it *should* have named surface as an orphan — a
                // wrong-direction remediation carrying the guard's authority.
                (ConfigMapRefKind::KeyRef, cm_name, cm_key) => {
                    if let Some(cm_name) = cm_name {
                        // We know the ConfigMap but not the key — suppress
                        // orphan checks for it below.
                        ambiguous_cm_names.insert(cm_name.to_string());
                    }
                    hits.push(Hit {
                        rule_id: MALFORMED_ENV_REFERENCE_RULE_ID,
                        detail: format!(
                            "{dir}: env {name} has a configMapKeyRef missing its `name` and/or `key` (name: {has_n}, key: {has_k})",
                            name = r.env_name.unwrap_or("<unnamed>"),
                            has_n = cm_name.is_some(),
                            has_k = cm_key.is_some(),
                        ),
                        file: rel_path.to_path_buf(),
                    });
                }
                (ConfigMapRefKind::Volume | ConfigMapRefKind::Projected, _, _) => {}
            }
        }
    }

    (
        Some(Workload {
            path: rel_path.to_path_buf(),
            env_names,
            key_refs,
            optional_refs,
            uses_env_from,
            ambiguous_cm_names,
            imports_unnamed_configmap,
        }),
        hits,
    )
}

/// Extract the `data:` keys of a ConfigMap document.
///
/// No key-shape filter: every `data:` key is a candidate env key. Filtering to
/// uppercase identifiers would silently drop anything that did not match, which
/// is the same class of invisible omission this guard exists to catch. (Verified
/// across all four service directories: no ConfigMap is volume-mounted and every
/// key is an env var name, so the strict reading costs nothing today and fails
/// loudly rather than quietly if that changes.)
fn configmap_keys(doc: &Value) -> BTreeSet<String> {
    doc.get("data")
        .and_then(Value::as_mapping)
        .map(|m| {
            m.iter()
                .filter_map(|(k, _)| k.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Walk one level of `infra/services/<dir>/`, parse every YAML document, and
/// classify each by `kind`.
fn discover_manifests(repo_root: &Path, infra_dir: &Path, dir: &str) -> Result<Discovered> {
    let mut out = Discovered::default();

    // One manifest reader per base (`base_documents`: sorted, containment-gated,
    // every document parsed; null documents dropped). A document with content but
    // no `kind` must not fall through into silence — see below.
    for (rel, doc) in base_documents(repo_root, dir)? {
        let Some(kind) = doc.get("kind").and_then(Value::as_str) else {
            out.hits.push(Hit {
                    rule_id: UNCLASSIFIED_MANIFEST_KIND_RULE_ID,
                    detail: format!(
                        "{dir}: manifest document has no `kind` field; cannot classify it as workload, ConfigMap, or neither"
                    ),
                    file: rel.clone(),
                });
            continue;
        };

        if WORKLOAD_KINDS_WITH_POD_SPEC.contains(&kind) {
            let (workload, hits) = parse_workload(&doc, &rel, dir);
            out.hits.extend(hits);
            if let Some(w) = workload {
                out.workloads.push(w);
            }
        } else if kind == CONFIGMAP_KIND {
            let Some(name) = metadata_name(&doc) else {
                out.hits.push(Hit {
                        rule_id: UNCLASSIFIED_MANIFEST_KIND_RULE_ID,
                        detail: format!(
                            "{dir}: ConfigMap has no metadata.name; its keys cannot be resolved against any configMapKeyRef"
                        ),
                        file: rel.clone(),
                    });
                continue;
            };
            out.configmaps.push(ConfigMapDoc {
                path: rel.clone(),
                name: name.to_string(),
                keys: configmap_keys(&doc),
            });
        } else if kind == KUSTOMIZATION_KIND {
            // ADR-0038 §2: service ConfigMaps are `configMapGenerator`
            // entries, not `kind: ConfigMap` documents. They enter the SAME
            // name-scoped model, keyed by the generator name (the pre-hash
            // name every base `configMapKeyRef` uses); findings point at
            // the source file. The shared parser makes an unreadable
            // generator or source a hard error — a generator this guard
            // cannot read would otherwise be a ConfigMap it silently
            // cannot see, turning check 3 vacuous.
            let entries = config_map_generators(&doc)
                .with_context(|| format!("reading configMapGenerator in {}", rel.display()))?;
            for entry in entries {
                if entry.behavior.as_deref().is_some_and(|b| b != "create") {
                    anyhow::bail!(
                            "{}: configMapGenerator {:?} uses behavior {:?}; a service base must CREATE its ConfigMaps (merge/replace belong in overlays, which this guard does not cover)",
                            rel.display(),
                            entry.name,
                            entry.behavior
                        );
                }
                let keys = generator_keys(repo_root, infra_dir, &entry)?;
                let src = entry
                    .source_paths()
                    .next()
                    .map_or_else(|| rel.clone(), |p| rel.with_file_name(p));
                out.configmaps.push(ConfigMapDoc {
                    path: src,
                    name: entry.name,
                    keys,
                });
            }
        } else if !NO_POD_SPEC_KINDS.contains(&kind) {
            out.hits.push(Hit {
                    rule_id: UNCLASSIFIED_MANIFEST_KIND_RULE_ID,
                    detail: format!(
                        "{dir}: manifest kind {kind:?} is classified neither as a workload nor as pod-spec-free; if it carries a pod template add it to WORKLOAD_KINDS_WITH_POD_SPEC, otherwise to NO_POD_SPEC_KINDS"
                    ),
                    file: rel.clone(),
                });
        }
    }

    Ok(out)
}

// -----------------------------------------------------------------------------
// Analysis.
// -----------------------------------------------------------------------------

/// What the per-service passes learn about SHARED generators, carried to the
/// cross-base orphan pass that runs after every service.
#[derive(Debug, Default)]
struct SharedUse {
    /// `(shared ConfigMap name, key)` referenced by any workload in any base.
    refs: BTreeSet<(String, String)>,
    /// Shared names whose key-consumption some workload made unknowable.
    ambiguous: BTreeSet<String>,
    /// Some service imported a ConfigMap it could not identify.
    suppress_all: bool,
    /// Per workload (any base): its `(shared map, key)` refs — check 5's
    /// per-workload consumers of a shared map.
    consumers: Vec<(PathBuf, BTreeSet<(String, String)>)>,
    /// Overlay patches on SHARED generators (from a generator-only base's
    /// overlay, or a service overlay patching a shared map).
    overlay_patches: Vec<OverlayCmPatch>,
}

/// The detail line both duplicate-name rules share: `name` is declared at
/// every `location`, so a name-scoped resolver cannot tell them apart.
fn duplicate_name_detail(scope: &str, name: &str, locations: &[String]) -> String {
    format!(
        "{scope}: ConfigMap name {name:?} is declared more than once ({}); name-scoped resolution cannot tell them apart",
        locations.join(", ")
    )
}

/// Cross-base ambiguity hits — one per shared name declared by two bases.
fn ambiguity_hits(shared: &SharedGeneratorIndex) -> Vec<Hit> {
    shared
        .ambiguous
        .iter()
        .map(|a| Hit {
            rule_id: CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID,
            detail: duplicate_name_detail(
                INFRA_SERVICES_DIR,
                &a.name,
                &a.bases
                    .iter()
                    .map(|b| format!("base {b}"))
                    .collect::<Vec<_>>(),
            ),
            file: PathBuf::from(INFRA_SERVICES_DIR),
        })
        .collect()
}

pub(crate) fn analyze(repo_root: &Path) -> Result<Report> {
    let mut report = Report::default();
    let shared = shared_generator_index(repo_root)?;
    report.hits.extend(ambiguity_hits(&shared));
    let mut shared_use = SharedUse::default();

    // Overlay patches of the generator-only bases (e.g. a test codec
    // profile): their keys are checked across bases, per workload.
    let mut shared_overlay_patches: Vec<OverlayCmPatch> = Vec::new();
    for base in &shared.generator_only_bases {
        for patch in overlay_configmap_patches(repo_root, base, &mut report)? {
            if shared.generators.contains_key(&patch.cm_name) {
                shared_overlay_patches.push(patch);
            } else {
                report.hits.push(Hit {
                    rule_id: OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID,
                    detail: format!(
                        "{base}: overlay patch sets keys on ConfigMap {:?}, which is not a shared generator",
                        patch.cm_name
                    ),
                    file: patch.file.clone(),
                });
            }
        }
    }
    for (_, dir) in crate::common::services::CANONICAL_SERVICES {
        analyze_service(
            repo_root,
            dir,
            &shared,
            &shared_overlay_patches,
            &mut shared_use,
            &mut report,
        )?;
    }
    shared_use.overlay_patches.extend(shared_overlay_patches);
    collect_non_canonical_refs(repo_root, &shared, &mut shared_use, &mut report)?;
    report.hits.extend(shared_orphan_hits(&shared, &shared_use));
    report
        .hits
        .extend(shared_overlay_hits(&shared, &shared_use));
    report.checked_configmaps += shared.generators.len();
    Ok(report)
}

/// Checks 1-4 for one canonical service. Refs to shared generators resolve
/// against `shared` (local-first) and are recorded in `shared_use` for the
/// cross-base orphan pass instead of this service's.
fn analyze_service(
    repo_root: &Path,
    dir: &str,
    shared: &SharedGeneratorIndex,
    shared_overlay_patches: &[OverlayCmPatch],
    shared_use: &mut SharedUse,
    report: &mut Report,
) -> Result<()> {
    let config_rs = repo_root.join("crates").join(dir).join("src/config.rs");
    let infra_dir = repo_root.join(INFRA_SERVICES_DIR).join(dir);

    // Formerly a silent `continue`. A canonical service losing its config
    // or its manifests would have vanished from the run with no trace at
    // all — not even the WARN the missing-workload path emitted.
    if !config_rs.is_file() || !infra_dir.is_dir() {
        report.hits.push(Hit {
            rule_id: SERVICE_INPUTS_MISSING_RULE_ID,
            detail: format!(
                "{dir}: expected both crates/{dir}/src/config.rs and infra/services/{dir}/ (config.rs present: {c}, infra dir present: {i})",
                c = config_rs.is_file(),
                i = infra_dir.is_dir(),
            ),
            file: PathBuf::from(format!("infra/services/{dir}")),
        });
        return Ok(());
    }

    let discovered = discover_manifests(repo_root, &infra_dir, dir)?;
    report.hits.extend(discovered.hits);

    if discovered.workloads.is_empty() {
        report.hits.push(Hit {
            rule_id: NO_WORKLOAD_MANIFEST_RULE_ID,
            detail: format!(
                "{dir}: no workload manifest discovered in infra/services/{dir}/ (looked for kinds {kinds:?} in every *.yaml); this service is deployed but unchecked",
                kinds = WORKLOAD_KINDS_WITH_POD_SPEC,
            ),
            file: PathBuf::from(format!("infra/services/{dir}")),
        });
        return Ok(());
    }

    report.checked_services += 1;
    report.checked_workloads += discovered.workloads.len();
    report.checked_configmaps += discovered.configmaps.len();

    let config_content = std::fs::read_to_string(&config_rs)
        .with_context(|| format!("reading {}", config_rs.display()))?;
    let required = extract_required_env_vars(&config_content);

    // ConfigMap name -> its declared keys. A name collision is fatal to a
    // name-scoped resolver — `.collect()` would silently keep the last and
    // hide both — so detect it explicitly rather than dedup by accident.
    let mut by_name: BTreeMap<&str, &ConfigMapDoc> = BTreeMap::new();
    for cm in &discovered.configmaps {
        if let Some(prev) = by_name.insert(cm.name.as_str(), cm) {
            report.hits.push(Hit {
                rule_id: DUPLICATE_CONFIGMAP_NAME_RULE_ID,
                detail: duplicate_name_detail(
                    dir,
                    &cm.name,
                    &[
                        prev.path.display().to_string(),
                        cm.path.display().to_string(),
                    ],
                ),
                file: cm.path.clone(),
            });
        }
    }
    // A local ConfigMap with the name of a shared generator would SHADOW it
    // (local-first) — silently binding this service's refs to the local copy.
    // A local GENERATOR of that name is already an ambiguity (the index drops
    // the name from `generators`, so this cannot double-fire); a local
    // `kind: ConfigMap` document is not seen by the index, so catch it here.
    for cm in &discovered.configmaps {
        if let Some(g) = shared.generators.get(cm.name.as_str()) {
            report.hits.push(Hit {
                rule_id: CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID,
                detail: duplicate_name_detail(
                    dir,
                    &cm.name,
                    &[
                        cm.path.display().to_string(),
                        g.source.display().to_string(),
                    ],
                ),
                file: cm.path.clone(),
            });
        }
    }
    // A name is SHARED for this service only when no local ConfigMap claims it
    // (local-first; any local+shared clash is an ambiguity hit, above or in
    // the index).
    let is_shared =
        |name: &str| !by_name.contains_key(name) && shared.generators.contains_key(name);

    // Every (configmap name, key) pair referenced by any workload here.
    let referenced: BTreeSet<(&str, &str)> = discovered
        .workloads
        .iter()
        .flat_map(|w| w.key_refs.iter().map(|(n, k)| (n.as_str(), k.as_str())))
        .collect();
    for (n, k) in &referenced {
        if is_shared(n) {
            shared_use.refs.insert(((*n).to_string(), (*k).to_string()));
        }
    }

    // Check 1 is suppressed PER WORKLOAD for any workload using envFrom (a
    // required var might be bulk-injected, so "not declared" is unprovable).
    // Check 3 is suppressed PER CONFIGMAP for maps named by an envFrom
    // import or a malformed ref (their key-consumption is unknowable) — NOT
    // service-wide: an orphan in a ConfigMap that no unseeable reference
    // names is still a real orphan. The `unsupported_env_source` /
    // `malformed_env_reference` hits fail the run regardless.
    let ambiguous_cms: BTreeSet<&str> = discovered
        .workloads
        .iter()
        .flat_map(|w| w.ambiguous_cm_names.iter().map(String::as_str))
        .collect();
    for n in &ambiguous_cms {
        if is_shared(n) {
            shared_use.ambiguous.insert((*n).to_string());
        }
    }
    // Loop-invariant, hoisted so it reads as "check 3 is entirely off" not
    // "filtered per ConfigMap": true only when a workload imports a
    // ConfigMap we could not identify (unreadable `name`, or an `envFrom`
    // that is not a list), so no map can be excluded precisely.
    //
    // SOUNDNESS: this blanket suppression is safe ONLY because
    // `unsupported_env_source` is emitted UNCONDITIONALLY for any `envFrom`
    // and is a hard FAIL — so a run reaching this line is always red, and
    // the suppressed orphans cannot hide behind a green verdict. The
    // guarantor is that unconditional fatality, NOT the accompanying
    // `malformed_env_reference` hit. Anyone adding an `envFrom` allowlist,
    // or otherwise making `unsupported_env_source` non-fatal, MUST revisit
    // this line first: without it this becomes a silent service-wide orphan
    // blind spot on a green run. The invariant "suppression implies a fatal
    // hit" is encoded in `env_from_suppresses_missing_in_manifest`
    // (asserts the unsupported_env_source hit) and every suppression test's
    // `run(..).is_err()` assertion — weaken the fatality and those fail.
    // The same flag also suppresses the SHARED generators' orphan pass (the
    // unidentified import could be one of them) — same soundness argument.
    let suppress_all_orphans = discovered
        .workloads
        .iter()
        .any(|w| w.imports_unnamed_configmap);
    shared_use.suppress_all |= suppress_all_orphans;

    // The overlay ConfigMap patches for this service, read ONCE: check 2
    // accepts an `optional: true` ref against a key only an overlay supplies,
    // and check 5 (below) requires every overlay-supplied key be consumed.
    let overlay_patches = overlay_configmap_patches(repo_root, dir, report)?;
    let overlay_keys: BTreeSet<(&str, &str)> = overlay_patches
        .iter()
        .chain(shared_overlay_patches.iter())
        .flat_map(|p| p.keys.iter().map(move |k| (p.cm_name.as_str(), k.as_str())))
        .collect();

    for workload in &discovered.workloads {
        // Check 1 — per workload, not union.
        if !workload.uses_env_from {
            for var in &required {
                if !workload.env_names.contains(var) {
                    report.hits.push(Hit {
                        rule_id: MISSING_IN_MANIFEST_RULE_ID,
                        detail: format!(
                            "{dir}: config.rs requires {var}, not declared by this workload"
                        ),
                        file: workload.path.clone(),
                    });
                }
            }
        }

        // Check 7 — a key config.rs requires is never read through an
        // optional ref (check 4 makes the ref's key the env var's name).
        for (cm_name, key) in &workload.optional_refs {
            if required.contains(key) {
                report.hits.push(Hit {
                    rule_id: REQUIRED_KEY_OPTIONAL_REF_RULE_ID,
                    detail: format!(
                        "{dir}: config.rs requires {key} (no code default), but this workload reads it from ConfigMap {cm_name:?} through an `optional: true` ref — make the ref hard"
                    ),
                    file: workload.path.clone(),
                });
            }
        }

        // Check 2 — name-scoped resolution, local-first then shared. Runs
        // regardless of envFrom: an explicit configMapKeyRef either resolves
        // or it does not.
        for (cm_name, key) in &workload.key_refs {
            let keys = by_name
                .get(cm_name.as_str())
                .map(|cm| &cm.keys)
                .or_else(|| shared.generators.get(cm_name.as_str()).map(|g| &g.keys));
            match keys {
                None => report.hits.push(Hit {
                    rule_id: CONFIGMAP_NOT_FOUND_RULE_ID,
                    detail: format!(
                        "{dir}: configMapKeyRef names ConfigMap {cm_name:?} (key {key:?}) but no ConfigMap with that name exists in infra/services/{dir}/ or as a shared generator in a generator-only base under infra/services/ (a generator in another service's base is never resolved across bases)"
                    ),
                    file: workload.path.clone(),
                }),
                // An OPTIONAL ref whose key the base deliberately leaves unset
                // and an overlay supplies: the base pod starts without it (a
                // Rust default applies), the overlay pod receives it.
                Some(keys)
                    if !keys.contains(key)
                        && workload.optional_refs.contains(&(cm_name.clone(), key.clone()))
                        && overlay_keys.contains(&(cm_name.as_str(), key.as_str())) => {}
                Some(keys) if !keys.contains(key) => report.hits.push(Hit {
                    rule_id: KEY_NOT_IN_CONFIGMAP_RULE_ID,
                    detail: format!(
                        "{dir}: configMapKeyRef requests key {key:?} from ConfigMap {cm_name:?}, which does not declare it"
                    ),
                    file: workload.path.clone(),
                }),
                Some(_) => {}
            }
        }
    }

    // Check 3 — orphan keys, scoped to the ConfigMap that declares them.
    // A key is an orphan iff no workload references (this ConfigMap's name,
    // this key). Suppressed per-ConfigMap for maps a bulk import or a
    // malformed ref names (their key-consumption is unknowable), and only
    // service-wide in the unreadable-import fallback above. Shared generators
    // are checked once, across every base, by `shared_orphan_hits`.
    if !suppress_all_orphans {
        for cm in &discovered.configmaps {
            if ambiguous_cms.contains(cm.name.as_str()) {
                continue;
            }
            for key in &cm.keys {
                if !referenced.contains(&(cm.name.as_str(), key.as_str())) {
                    report.hits.push(Hit {
                        rule_id: ORPHAN_CONFIGMAP_KEY_RULE_ID,
                        detail: format!(
                            "{dir}: ConfigMap {name:?} declares {key:?}, referenced by no workload naming that ConfigMap",
                            name = cm.name,
                        ),
                        file: cm.path.clone(),
                    });
                }
            }
        }
    }

    // Check 6 — replica lockstep: within THIS service, every workload that
    // reads a ConfigMap (local OR shared — never across bases: MC and MH
    // legitimately read different profile subsets) reads the SAME keys of it,
    // with the SAME `optional:`. Keyed by ConfigMap NAME, so per-instance maps
    // (mc-0-config vs mc-1-config) are outside it by construction.
    let mut lockstep_names: BTreeSet<&str> = discovered
        .configmaps
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    lockstep_names.extend(
        discovered
            .workloads
            .iter()
            .flat_map(|w| w.key_refs.iter().map(|(n, _)| n.as_str()))
            .filter(|n| is_shared(n)),
    );
    for name in lockstep_names {
        if ambiguous_cms.contains(name) || (is_shared(name) && shared_use.ambiguous.contains(name))
        {
            continue;
        }
        report
            .hits
            .extend(lockstep_hits(dir, name, &discovered.workloads));
    }

    // Check 5 — overlay ConfigMap patches (declaration semantics on the patch
    // document, no kustomize build), PER WORKLOAD like check 1: every `data:`
    // key an overlay patch adds to one of THIS service's ConfigMaps must be
    // consumed by EVERY workload that consumes that ConfigMap at all — a key
    // on mc-0 but not mc-1 runs the two pods on different values. A patch on
    // a SHARED generator is checked in the cross-base pass; a patch naming
    // neither is a hit. Same per-map suppression as check 3.
    for patch in overlay_patches {
        let cm = patch.cm_name.as_str();
        if by_name.contains_key(cm) {
            if suppress_all_orphans || ambiguous_cms.contains(cm) {
                continue;
            }
            let consumers: Vec<&Workload> = discovered
                .workloads
                .iter()
                .filter(|w| w.key_refs.iter().any(|(n, _)| n == cm))
                .collect();
            let base_keys = by_name.get(cm).map(|c| c.keys.clone()).unwrap_or_default();
            // Within one service the per-workload half is check 6 (replica
            // lockstep); here only "read by nothing" is reported, so one
            // defect never fires two rules.
            report.hits.extend(unconsumed_overlay_hits(
                dir,
                &patch,
                &base_keys,
                consumers.iter().map(|w| (&w.path, &w.key_refs)),
                false,
            ));
        } else if shared.generators.contains_key(cm) {
            shared_use.overlay_patches.push(patch);
        } else {
            report.hits.push(Hit {
                rule_id: OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID,
                detail: format!(
                    "{dir}: overlay patch sets keys on ConfigMap {cm:?}, which is neither this base's own nor a shared generator"
                ),
                file: patch.file.clone(),
            });
        }
    }
    // Record this service's consumers of SHARED maps, per workload, for the
    // cross-base overlay pass.
    for w in &discovered.workloads {
        let shared_refs: BTreeSet<(String, String)> = w
            .key_refs
            .iter()
            .filter(|(n, _)| is_shared(n))
            .cloned()
            .collect();
        if !shared_refs.is_empty() {
            shared_use.consumers.push((w.path.clone(), shared_refs));
        }
    }
    Ok(())
}

/// Check 6 for one ConfigMap name within one service: every reader (a
/// workload with a `configMapKeyRef` naming it, not using `envFrom`) must read
/// the union of keys its siblings read, and all readers of a key must agree on
/// `optional:`. Deterministic: a missing key is one hit on each lacking
/// workload; an `optional:` disagreement is one hit on each workload in the
/// minority (on a tie, the HARD refs — a rollback to a ConfigMap without the
/// key fails those pods only).
fn lockstep_hits(dir: &str, name: &str, workloads: &[Workload]) -> Vec<Hit> {
    let readers: Vec<&Workload> = workloads
        .iter()
        .filter(|w| !w.uses_env_from && w.key_refs.iter().any(|(n, _)| n == name))
        .collect();
    let mut hits = Vec::new();
    if readers.len() < 2 {
        return hits;
    }
    let union: BTreeSet<&str> = readers
        .iter()
        .flat_map(|w| {
            w.key_refs
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, k)| k.as_str())
        })
        .collect();
    for key in union {
        let pair = (name.to_string(), key.to_string());
        let (having, lacking): (Vec<&&Workload>, Vec<&&Workload>) =
            readers.iter().partition(|w| w.key_refs.contains(&pair));
        for w in lacking {
            hits.push(Hit {
                rule_id: CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID,
                detail: format!(
                    "{dir}: this workload reads ConfigMap {name:?} but not {key:?}, which a sibling workload of the same service reads — the two pods run different values (add the ref here, with the same `optional:` as the sibling)"
                ),
                file: w.path.clone(),
            });
        }
        let (optional, hard): (Vec<&&Workload>, Vec<&&Workload>) =
            having.iter().partition(|w| w.optional_refs.contains(&pair));
        if !optional.is_empty() && !hard.is_empty() {
            let minority = if optional.len() < hard.len() {
                optional
            } else {
                hard
            };
            for w in minority {
                hits.push(Hit {
                    rule_id: CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID,
                    detail: format!(
                        "{dir}: this workload's ref to {key:?} in ConfigMap {name:?} disagrees on `optional:` with its sibling(s) — on a rollback to a ConfigMap without the key one pod starts and the other fails CreateContainerConfigError (make `optional:` the same on every replica)"
                    ),
                    file: w.path.clone(),
                });
            }
        }
    }
    hits
}

/// Check 5's verdict for one overlay patch.
///
/// - A key the BASE ConfigMap already declares (the overlay changes its
///   VALUE): every workload that reads it in the base receives the new value,
///   and which workloads read a base key is the base's decision (a shared
///   profile key MC reads and MH does not is legitimate). So it only needs
///   SOME consumer.
/// - A key ONLY the overlay supplies (the base leaves it unset): only when
///   `per_workload` (shared generators, across bases; within a service this
///   duty is check 6) EVERY workload consuming that ConfigMap must read it —
///   one hit per consuming workload that lacks it, pointing at THAT
///   workload's file.
///
/// No reader at all is one hit on the patch. `per_workload` is `false`
/// within one service: that duty belongs to check 6 (replica lockstep) —
/// do not re-enable it there, or one defect fires two rules.
fn unconsumed_overlay_hits<'a>(
    base: &str,
    patch: &OverlayCmPatch,
    base_keys: &BTreeSet<String>,
    consumers: impl Iterator<Item = (&'a PathBuf, &'a BTreeSet<(String, String)>)>,
    per_workload: bool,
) -> Vec<Hit> {
    let consumers: Vec<_> = consumers.collect();
    let cm = &patch.cm_name;
    let mut hits = Vec::new();
    for key in &patch.keys {
        let read_by_some = consumers
            .iter()
            .any(|(_, refs)| refs.contains(&(cm.clone(), key.clone())));
        if base_keys.contains(key) && read_by_some {
            continue;
        }
        if !read_by_some {
            hits.push(Hit {
                rule_id: OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID,
                detail: format!(
                    "{base}: overlay patch sets {key:?} on ConfigMap {cm:?}, but no workload has a configMapKeyRef for it — the override reaches the ConfigMap and is read by nothing"
                ),
                file: patch.file.clone(),
            });
            continue;
        }
        if !per_workload {
            continue;
        }
        for (path, refs) in &consumers {
            if !refs.contains(&(cm.clone(), key.clone())) {
                hits.push(Hit {
                    rule_id: OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID,
                    detail: format!(
                        "{base}: overlay patch {} sets {key:?} on ConfigMap {cm:?}, which this workload consumes WITHOUT a configMapKeyRef for {key:?} — this pod runs a different value than its siblings (add the ref to EVERY consuming workload, `optional: true` if the base leaves the key unset; never remove the overlay key to clear this)",
                        patch.file.display()
                    ),
                    file: (*path).clone(),
                });
            }
        }
    }
    hits
}

/// Check 5 for SHARED generators, across every base (the per-key rule of
/// [`unconsumed_overlay_hits`], with consumers drawn from every base).
fn shared_overlay_hits(shared: &SharedGeneratorIndex, used: &SharedUse) -> Vec<Hit> {
    if used.suppress_all {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for patch in &used.overlay_patches {
        let cm = patch.cm_name.as_str();
        if used.ambiguous.contains(cm) {
            continue;
        }
        let Some(generator) = shared.generators.get(cm) else {
            continue;
        };
        hits.extend(unconsumed_overlay_hits(
            &generator.base,
            patch,
            &generator.keys,
            used.consumers
                .iter()
                .filter(|(_, refs)| refs.iter().any(|(n, _)| n == cm))
                .map(|(p, refs)| (p, refs)),
            // Across bases there is no replica relation (check 6 is per
            // service), so the per-workload half lives here.
            true,
        ));
    }
    hits
}

/// One overlay ConfigMap patch document: the patch file, the ConfigMap it
/// names, and the `data:` keys it sets.
#[derive(Debug, Clone)]
struct OverlayCmPatch {
    file: PathBuf,
    cm_name: String,
    keys: BTreeSet<String>,
}

/// Kustomization stanzas that can add ConfigMap keys in a form check 5 does
/// not parse. Their presence in an overlay is a fail-loud
/// [`UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID`] hit (none exist today).
const UNSUPPORTED_OVERLAY_STANZAS: &[&str] = &[
    "configMapGenerator",
    "patchesStrategicMerge",
    "patchesJson6902",
];

/// Whether a `patches:` entry may touch a ConfigMap: it targets ConfigMap, or
/// it has no `target:` (the patch documents name their own kinds).
fn may_target_configmap(entry: &Value) -> bool {
    match entry.get("target").and_then(|t| t.get("kind")) {
        None => true,
        Some(k) => k.as_str() == Some(CONFIGMAP_KIND),
    }
}

/// Every overlay of `base`:
/// `infra/kubernetes/overlays/<overlay>/services/<base>/kustomization.yaml`.
/// Returns the ConfigMap documents of its `patches:` `path:` files. Every
/// shape that could add ConfigMap keys but is not parsed here — an inline
/// `patch:`, an unreadable `path:`, a kindless (JSON6902) patch document that
/// may target a ConfigMap, or a `configMapGenerator` / `patchesStrategicMerge`
/// / `patchesJson6902` stanza — is an
/// [`UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID`] hit, never a silent skip.
///
/// A missing overlays root is "no overlays" (`NotFound` only — fixtures have
/// none); any other IO error propagates. The real-tree positive control is
/// `the_real_tree_overlay_patches_are_read`.
fn overlay_configmap_patches(
    repo_root: &Path,
    base: &str,
    report: &mut Report,
) -> Result<Vec<OverlayCmPatch>> {
    let overlays_root = repo_root.join(INFRA_OVERLAYS_DIR);
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&overlays_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("reading {}", overlays_root.display())),
    };
    let mut overlay_dirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading entry in {}", overlays_root.display()))?
            .path();
        if path.is_dir() {
            overlay_dirs.push(path);
        }
    }
    overlay_dirs.sort();
    let unsupported = |report: &mut Report, file: &Path, detail: String| {
        report.hits.push(Hit {
            rule_id: UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID,
            detail,
            file: file.to_path_buf(),
        });
    };
    for overlay in overlay_dirs {
        let svc = overlay.join("services").join(base);
        let kustomization = svc.join("kustomization.yaml");
        if !kustomization.is_file() {
            continue;
        }
        let rel_k = kustomization
            .strip_prefix(repo_root)
            .unwrap_or(&kustomization)
            .to_path_buf();
        let raw = std::fs::read_to_string(&kustomization)
            .with_context(|| format!("reading {}", kustomization.display()))?;
        let doc: Value = serde_norway::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("parsing YAML in {}: {e}", rel_k.display()))?;
        for stanza in UNSUPPORTED_OVERLAY_STANZAS {
            if doc.get(*stanza).is_some() {
                unsupported(
                    report,
                    &rel_k,
                    format!("{base}: overlay uses `{stanza}:`, which can add ConfigMap keys in a form env-config check 5 does not parse"),
                );
            }
        }
        let Some(patches) = doc.get("patches").and_then(Value::as_sequence) else {
            continue;
        };
        for entry in patches {
            let Some(path) = entry.get("path").and_then(Value::as_str) else {
                if may_target_configmap(entry) {
                    unsupported(
                        report,
                        &rel_k,
                        format!("{base}: overlay `patches:` entry has no `path:` (an inline patch) and may target a ConfigMap; check 5 cannot audit it"),
                    );
                }
                continue;
            };
            let patch_file = svc.join(path);
            let rel_p = patch_file
                .strip_prefix(repo_root)
                .unwrap_or(&patch_file)
                .to_path_buf();
            let rel_str = rel_p.to_string_lossy().into_owned();
            let parsed = resolve_cited_path(repo_root, &rel_str)
                .and_then(|_| std::fs::read_to_string(&patch_file).ok())
                .and_then(|raw| parse_docs(&raw).ok());
            let Some(docs) = parsed else {
                unsupported(
                    report,
                    &rel_k,
                    format!("{base}: overlay patch {path:?} is missing, outside the repo, or not parseable YAML"),
                );
                continue;
            };
            for d in docs {
                let kind = d.get("kind").and_then(Value::as_str);
                match kind {
                    Some(CONFIGMAP_KIND) => {
                        if let Some(name) = metadata_name(&d) {
                            out.push(OverlayCmPatch {
                                file: rel_p.clone(),
                                cm_name: name.to_string(),
                                keys: configmap_keys(&d),
                            });
                        } else {
                            unsupported(
                                report,
                                &rel_p,
                                format!("{base}: overlay ConfigMap patch has no metadata.name"),
                            );
                        }
                    }
                    Some(_) => {}
                    // No `kind` (e.g. a JSON6902 op list): its effect on a
                    // ConfigMap is not parsed here.
                    None if may_target_configmap(entry) => unsupported(
                        report,
                        &rel_p,
                        format!("{base}: overlay patch {path:?} has a document without `kind` (a JSON6902 op list?) that may target a ConfigMap; check 5 cannot audit it"),
                    ),
                    None => {}
                }
            }
        }
    }
    report.checked_overlay_configmap_patches += out.len();
    Ok(out)
}

/// Record references to SHARED generators made by workloads in the
/// non-canonical bases (otel-collector, redis, …), which this guard otherwise
/// does not check. Only refs naming a shared generator matter here; anything
/// else in those bases is out of scope. A bulk (`envFrom`) or volume
/// consumption of a shared generator makes its key-consumption unknowable, so
/// it is an `unsupported_env_source` hit (fatal) and suppresses that map's
/// orphan check.
fn collect_non_canonical_refs(
    repo_root: &Path,
    shared: &SharedGeneratorIndex,
    shared_use: &mut SharedUse,
    report: &mut Report,
) -> Result<()> {
    if shared.generators.is_empty() {
        return Ok(());
    }
    let canonical: BTreeSet<&str> = crate::common::services::CANONICAL_SERVICES
        .iter()
        .map(|(_, d)| *d)
        .collect();
    for base in infra_service_bases(repo_root)? {
        if canonical.contains(base.as_str()) || shared.generator_only_bases.contains(&base) {
            continue;
        }
        for (rel, doc) in base_documents(repo_root, &base)? {
            let Some(pod) = pod_spec(&doc) else {
                continue;
            };
            let mut workload_refs: BTreeSet<(String, String)> = BTreeSet::new();
            for r in pod_configmap_refs(pod) {
                let Some(name) = r.name.filter(|n| shared.generators.contains_key(*n)) else {
                    continue;
                };
                match (r.kind, r.key) {
                    (ConfigMapRefKind::KeyRef, Some(key)) => {
                        shared_use.refs.insert((name.to_string(), key.to_string()));
                        workload_refs.insert((name.to_string(), key.to_string()));
                    }
                    _ => {
                        shared_use.ambiguous.insert(name.to_string());
                        report.hits.push(Hit {
                            rule_id: UNSUPPORTED_ENV_SOURCE_RULE_ID,
                            detail: format!(
                                "{base}: a workload consumes shared ConfigMap {name:?} other than by a configMapKeyRef with a key (envFrom, volume, or a keyless ref); this guard cannot see which keys it consumes and will not claim orphan coverage for that map"
                            ),
                            file: rel.clone(),
                        });
                    }
                }
            }
            if !workload_refs.is_empty() {
                shared_use.consumers.push((rel.clone(), workload_refs));
            }
        }
    }
    Ok(())
}

/// Every non-null YAML document of every `*.yaml`/`*.yml` directly under a
/// base, with its repo-relative path, ordered by path (not inode). THE one
/// manifest reader per base (canonical discovery and the non-canonical shared
/// scan both use it). Containment-gated through the single SoT (ADR-0034 §5);
/// an unreadable entry or unparseable YAML is an error, never a skip.
fn base_documents(repo_root: &Path, base: &str) -> Result<Vec<(PathBuf, Value)>> {
    let dir = repo_root.join(INFRA_SERVICES_DIR).join(base);
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("reading directory {}", dir.display()))?
    {
        let path = entry
            .with_context(|| format!("reading entry in {}", dir.display()))?
            .path();
        let is_yaml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e == "yaml" || e == "yml");
        if path.is_file() && is_yaml {
            paths.push(path);
        }
    }
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let rel = path.strip_prefix(repo_root).unwrap_or(&path).to_path_buf();
        let rel_str = rel.to_string_lossy().into_owned();
        if resolve_cited_path(repo_root, &rel_str).is_none() {
            anyhow::bail!(
                "manifest path escapes the repository root or cannot be resolved: {rel_str}"
            );
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let docs =
            parse_docs(&raw).map_err(|e| anyhow::anyhow!("parsing YAML in {rel_str}: {e}"))?;
        out.extend(docs.into_iter().map(|d| (rel.clone(), d)));
    }
    Ok(out)
}

/// Check 3 for SHARED generators: a key no workload in ANY base references is
/// an orphan. Suppressed wholesale when some service imported an unidentified
/// ConfigMap, and per map when its consumption is unknowable — both cases
/// carry a fatal hit (module doc, "Cross-base resolution").
fn shared_orphan_hits(shared: &SharedGeneratorIndex, used: &SharedUse) -> Vec<Hit> {
    if used.suppress_all {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (name, generator) in &shared.generators {
        if used.ambiguous.contains(name) {
            continue;
        }
        for key in &generator.keys {
            if !used.refs.contains(&(name.clone(), key.clone())) {
                hits.push(Hit {
                    rule_id: ORPHAN_CONFIGMAP_KEY_RULE_ID,
                    detail: format!(
                        "{base}: shared ConfigMap {name:?} declares {key:?}, referenced by no workload in any base",
                        base = generator.base,
                    ),
                    file: generator.source.clone(),
                });
            }
        }
    }
    hits
}

// -----------------------------------------------------------------------------
// Rendering.
// -----------------------------------------------------------------------------

/// One `VIOLATION:` line per hit, in discovery order.
///
/// Every hit is rendered regardless of which rule id wins the FAIL token —
/// precedence names the run, it never filters the body. A coverage fault that
/// suppressed the content findings would have the operator fix it, re-run, and
/// be ambushed by findings the guard already knew about.
fn render_lines(hits: &[Hit]) -> Vec<String> {
    hits.iter()
        .map(|hit| {
            format!(
                "VIOLATION: {} [{}] {}",
                hit.file.display(),
                hit.rule_id,
                hit.detail
            )
        })
        .collect()
}

/// `env-config-<kind>-<n_of_kind>-of-<total>-findings`.
///
/// Both numbers are explicit because neither can stand in for the other: with a
/// precedence table the selected kind and the total are fully decoupled, so a
/// single `<kind>-<total>` token would report (say) four undiscoverable
/// workloads when there was one and three orphan keys — a count attached to a
/// claim it does not measure, which is precisely the defect
/// `env-config-clean-4-services` embodied.
fn fail_token(hits: &[Hit]) -> String {
    let total = hits.len();
    for (rule_id, token) in RULE_PRECEDENCE {
        let n = hits.iter().filter(|h| h.rule_id == *rule_id).count();
        if n > 0 {
            return format!("env-config-{token}-{n}-of-{total}-findings");
        }
    }
    format!("env-config-unclassified-rule-0-of-{total}-findings")
}

/// Decide the no-findings outcome: the clean `REASON` token, or an error when
/// the run measured nothing.
///
/// Extracted as a pure function purely so the fail-closed branch is reachable
/// from a test. Through the `analyze()` → `run()` seam it is not: every
/// canonical service that fails discovery pushes a hit, so `hits.is_empty()`
/// implies all four were checked. That unreachability is exactly why the branch
/// needs a direct unit test — @test F-N8 disabled the guard and the
/// integration-style test still passed, because it never entered this block at
/// all. An untested fail-closed branch is an assertion, not a control.
fn clean_outcome(report: &Report) -> Result<String> {
    // Fail closed on "measured nothing". A future refactor that empties or
    // gates CANONICAL_SERVICES must not let the guard go green having verified
    // nothing — that is the exact shape this task exists to remove.
    if report.checked_services == 0 {
        anyhow::bail!("env-config-no-services-checked");
    }
    Ok(format!(
        "env-config-clean-{}-services-{}-workloads-{}-configmaps-{}-overlay-configmap-patches",
        report.checked_services,
        report.checked_workloads,
        report.checked_configmaps,
        report.checked_overlay_configmap_patches
    ))
}

pub fn run(repo_root: &Path, explain: bool) -> Result<()> {
    let report = analyze(repo_root)?;

    if report.hits.is_empty() {
        emit_ok(clean_outcome(&report)?);
        return Ok(());
    }

    if explain {
        for hit in &report.hits {
            let file_disp = hit.file.display().to_string();
            let policy = format!("env-config::{}", hit.rule_id);
            print_finding(&Finding {
                file: &file_disp,
                row: 0,
                col: 0,
                policy: &policy,
                matched: &hit.detail,
                extras: &[],
                src_file: file!(),
                src_line: line!(),
            });
        }
    } else {
        for line in render_lines(&report.hits) {
            println!("{line}");
        }
    }

    anyhow::bail!("{}", fail_token(&report.hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------------
    // Fixture builder.
    // -------------------------------------------------------------------------

    const MINIMAL_DEPLOYMENT: &str = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: svc
spec:
  template:
    spec:
      containers:
      - name: app
";

    /// `(service_dir, config_rs_body, &[(filename, yaml_body)])`.
    type Custom<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    /// Build a temp repo root containing all four canonical services.
    ///
    /// Services not named in `custom` get a minimal valid shape (a `config.rs`
    /// requiring nothing, one Deployment declaring nothing), so a fixture with
    /// no overrides is clean and any hit in a test is attributable to that
    /// test's override rather than to fixture noise.
    fn fixture(custom: &[Custom<'_>]) -> tempfile::TempDir {
        let td = tempfile::tempdir().expect("tempdir");
        fixture_at(td.path(), custom);
        td
    }

    /// [`fixture`] built at `root` (for a test that needs the repo root INSIDE
    /// a tempdir it owns, e.g. to place a file just outside the repo).
    fn fixture_at(root: &std::path::Path, custom: &[Custom<'_>]) {
        for (_, dir) in crate::common::services::CANONICAL_SERVICES {
            let over = custom.iter().find(|(d, _, _)| d == dir);
            let crate_dir = root.join("crates").join(dir).join("src");
            std::fs::create_dir_all(&crate_dir).expect("mkdir crate");
            std::fs::write(
                crate_dir.join("config.rs"),
                over.map_or("", |(_, body, _)| body),
            )
            .expect("write config.rs");

            let infra = root.join("infra/services").join(dir);
            std::fs::create_dir_all(&infra).expect("mkdir infra");
            match over {
                Some((_, _, files)) => {
                    for (name, body) in *files {
                        std::fs::write(infra.join(name), body).expect("write manifest");
                    }
                }
                None => {
                    std::fs::write(infra.join("deployment.yaml"), MINIMAL_DEPLOYMENT)
                        .expect("write deployment");
                }
            }
        }
    }

    fn hits_for<'a>(report: &'a Report, rule: &str) -> Vec<&'a Hit> {
        report.hits.iter().filter(|h| h.rule_id == rule).collect()
    }

    /// A Deployment naming `cm_name` for `key`, plus one plain env var.
    fn deployment_ref(name: &str, cm_name: &str, key: &str) -> String {
        format!(
            r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: {key}
          valueFrom:
            configMapKeyRef:
              name: {cm_name}
              key: {key}
"
        )
    }

    fn configmap(name: &str, key: &str) -> String {
        format!(
            r#"apiVersion: v1
kind: ConfigMap
metadata:
  name: {name}
data:
  {key}: "value"
"#
        )
    }

    // -------------------------------------------------------------------------
    // Baseline.
    // -------------------------------------------------------------------------

    #[test]
    fn baseline_fixture_is_clean_and_counts_honestly() {
        let td = fixture(&[]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_services, 4);
        assert_eq!(report.checked_workloads, 4);
    }

    // -------------------------------------------------------------------------
    // Discovery.
    // -------------------------------------------------------------------------

    #[test]
    fn discovers_per_instance_workloads() {
        // Trap: the old two-name `find_workload` probed only `deployment.yaml`
        // / `statefulset.yaml`, found neither, and warn-skipped the service
        // while still counting it as checked.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", MINIMAL_DEPLOYMENT),
                ("mh-b-deployment.yaml", MINIMAL_DEPLOYMENT),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_services, 4);
        // 3 defaults + 2 per-instance MH workloads.
        assert_eq!(report.checked_workloads, 5);
    }

    #[test]
    fn single_workload_services_still_checked() {
        // Regression net for the shapes that DID work before: AC's
        // statefulset.yaml and GC's deployment.yaml. Also carries the
        // discrimination controls — a `Service` document must NOT trip
        // `unclassified_manifest_kind`, and plain `env:` must NOT trip
        // `unsupported_env_source`. A rule wired to fire unconditionally would
        // pass its own FAIL-path test; these are what catch that.
        let statefulset = r"apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: ac
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: PLAIN
          value: 'x'
";
        let service = r"apiVersion: v1
kind: Service
metadata:
  name: ac-service
spec:
  ports:
  - port: 8080
";
        let td = fixture(&[(
            "ac-service",
            "",
            &[("statefulset.yaml", statefulset), ("service.yaml", service)],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_services, 4);
        assert_eq!(report.checked_workloads, 4);
    }

    #[test]
    fn multi_document_yaml_file_is_fully_parsed() {
        // `service.yaml` in mc/mh holds three documents. A parser that read
        // only the first would silently miss workloads in multi-doc files.
        let multi = format!(
            "{}---\n{}",
            MINIMAL_DEPLOYMENT,
            configmap("only-cm", "ORPHANED")
        );
        let td = fixture(&[("mh-service", "", &[("all.yaml", &multi)])]);
        let report = analyze(td.path()).expect("analyze");
        // The ConfigMap in the SECOND document was seen — proven by its key
        // being reported as an orphan.
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(orphans.len(), 1, "hits: {:?}", report.hits);
        assert!(orphans[0].detail.contains("ORPHANED"));
    }

    #[test]
    fn null_document_is_skipped_but_kindless_document_fails() {
        // Two cases that look alike and are not: a trailing `---` yields a null
        // document (not a manifest, skip), while a document with content but no
        // `kind` must not fall through into silence.
        let trailing = format!("{MINIMAL_DEPLOYMENT}---\n");
        let td = fixture(&[("mh-service", "", &[("w.yaml", &trailing)])]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);

        let kindless = format!("{MINIMAL_DEPLOYMENT}---\nmetadata:\n  name: mystery\n");
        let td = fixture(&[("mh-service", "", &[("w.yaml", &kindless)])]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, UNCLASSIFIED_MANIFEST_KIND_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
    }

    // -------------------------------------------------------------------------
    // Multi-ConfigMap resolution.
    // -------------------------------------------------------------------------

    #[test]
    fn per_instance_configmap_key_resolves() {
        // The real MH_WEBTRANSPORT_ADVERTISE_ADDRESS shape: the key lives ONLY
        // in the per-instance ConfigMap. Trap: resolving against a single
        // hardcoded `configmap.yaml` yields a false `key_not_in_configmap` —
        // the false positive the task predicted on the fix's first run.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &deployment_ref("mh-a", "mh-a-config", "ADVERTISE"),
                ),
                (
                    "mh-a-configmap.yaml",
                    &configmap("mh-a-config", "ADVERTISE"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
    }

    #[test]
    fn configmap_key_ref_is_name_scoped() {
        // mh-b's deployment references mh-a's ConfigMap. The key NAME exists in
        // both, so a directory-wide union calls this clean. Name-scoped
        // resolution sees that mh-b-config's key is referenced by nobody.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &deployment_ref("mh-a", "mh-a-config", "ADVERTISE"),
                ),
                (
                    "mh-b-deployment.yaml",
                    &deployment_ref("mh-b", "mh-a-config", "ADVERTISE"),
                ),
                (
                    "mh-a-configmap.yaml",
                    &configmap("mh-a-config", "ADVERTISE"),
                ),
                (
                    "mh-b-configmap.yaml",
                    &configmap("mh-b-config", "ADVERTISE"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(orphans.len(), 1, "hits: {:?}", report.hits);
        assert!(
            orphans[0].detail.contains("mh-b-config"),
            "expected mh-b-config orphan, got {}",
            orphans[0].detail
        );
    }

    #[test]
    fn undefined_configmap_ref_flags_configmap_not_found() {
        let td = fixture(&[(
            "mh-service",
            "",
            &[(
                "mh-a-deployment.yaml",
                &deployment_ref("mh-a", "nowhere-config", "ADVERTISE"),
            )],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let hits = hits_for(&report, CONFIGMAP_NOT_FOUND_RULE_ID);
        assert_eq!(hits.len(), 1, "hits: {:?}", report.hits);
        assert!(hits[0].detail.contains("nowhere-config"));
    }

    #[test]
    fn key_absent_from_the_named_configmap_is_flagged() {
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &deployment_ref("mh-a", "mh-a-config", "ADVERTISE"),
                ),
                (
                    "mh-a-configmap.yaml",
                    &configmap("mh-a-config", "SOMETHING_ELSE"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, KEY_NOT_IN_CONFIGMAP_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
    }

    #[test]
    fn orphan_key_detected() {
        // The four MH OTel keys in miniature.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", MINIMAL_DEPLOYMENT),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "OTEL_ENABLED"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(orphans.len(), 1, "hits: {:?}", report.hits);
        assert!(orphans[0].detail.contains("OTEL_ENABLED"));
    }

    // -------------------------------------------------------------------------
    // Check 5 — overlay ConfigMap patch keys must be consumed by EVERY
    // consuming workload (and check 2's optional-ref acceptance of an
    // overlay-only key).
    // -------------------------------------------------------------------------

    /// Write `services/<base>/kustomization.yaml` for the kind overlay with
    /// `body`, plus any `(file, yaml)` patch files.
    fn overlay(root: &std::path::Path, base: &str, body: &str, files: &[(&str, &str)]) {
        let svc = root
            .join(INFRA_OVERLAYS_DIR)
            .join("kind/services")
            .join(base);
        std::fs::create_dir_all(&svc).expect("mkdir overlay");
        std::fs::write(svc.join("kustomization.yaml"), body).expect("write overlay");
        for (name, yaml) in files {
            std::fs::write(svc.join(name), yaml).expect("write patch");
        }
    }

    const ONE_PATCH: &str = "kind: Kustomization\npatches:\n  - path: cm-patch.yaml\n";

    /// A Deployment reading `A` (hard) and, when `window`, `WINDOW` (optional)
    /// from `mc-service-config`.
    fn mc_deployment(name: &str, window: bool) -> String {
        let mut d = deployment_ref(name, "mc-service-config", "A");
        if window {
            d.push_str(
                "        - name: WINDOW\n          valueFrom:\n            configMapKeyRef:\n              name: mc-service-config\n              key: WINDOW\n              optional: true\n",
            );
        }
        d
    }

    fn mc_two_pods(mc0_window: bool, mc1_window: bool) -> tempfile::TempDir {
        let mc0 = mc_deployment("mc-0", mc0_window);
        let mc1 = mc_deployment("mc-1", mc1_window);
        let cm = configmap("mc-service-config", "A");
        let td = fixture(&[(
            "mc-service",
            "",
            &[
                ("mc-0-deployment.yaml", &mc0),
                ("mc-1-deployment.yaml", &mc1),
                ("configmap.yaml", &cm),
            ],
        )]);
        overlay(
            td.path(),
            "mc-service",
            ONE_PATCH,
            &[("cm-patch.yaml", &configmap("mc-service-config", "WINDOW"))],
        );
        td
    }

    /// Positive control: both pods consume the overlay key (optional, since
    /// the base leaves it unset) — clean, and the patch was counted.
    #[test]
    fn an_overlay_key_every_consumer_reads_is_clean() {
        let td = mc_two_pods(true, true);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "hits: {:?}", report.hits);
        assert_eq!(report.checked_overlay_configmap_patches, 1);
    }

    /// THE split: mc-0 reads the overlay-only key, mc-1 does not — exactly
    /// ONE finding in total, on mc-1's file. Within one service the
    /// per-workload half is check 6 (replica lockstep); check 5 does not also
    /// fire, so one defect is one finding.
    #[test]
    fn an_overlay_key_one_of_two_replicas_lacks_is_one_finding_on_that_workload() {
        let td = mc_two_pods(true, false);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            report.hits.len(),
            1,
            "exactly one finding: {:?}",
            report.hits
        );
        let hit = &report.hits[0];
        assert_eq!(
            hit.rule_id, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID,
            "{hit:?}"
        );
        assert!(hit.file.ends_with("mc-1-deployment.yaml"), "{hit:?}");
        assert!(hit.detail.contains("WINDOW"));
        assert!(run(td.path(), false).is_err());
    }

    /// G6-1: both replicas read the key but disagree on `optional:` — on a
    /// rollback to a ConfigMap without it, one pod starts and one fails.
    #[test]
    fn replicas_disagreeing_on_optional_are_flagged() {
        let mc0 = mc_deployment("mc-0", true);
        let mut mc1 = mc_deployment("mc-1", false);
        mc1.push_str(
            "        - name: WINDOW\n          valueFrom:\n            configMapKeyRef:\n              name: mc-service-config\n              key: WINDOW\n",
        );
        let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: mc-service-config\ndata:\n  A: \"1\"\n  WINDOW: \"30\"\n";
        let td = fixture(&[(
            "mc-service",
            "",
            &[
                ("mc-0-deployment.yaml", &mc0),
                ("mc-1-deployment.yaml", &mc1),
                ("configmap.yaml", cm),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let hits = hits_for(&report, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID);
        // A 1:1 tie flags the HARD ref (mc-1).
        assert_eq!(hits.len(), 1, "hits: {:?}", report.hits);
        assert!(
            hits[0].file.ends_with("mc-1-deployment.yaml"),
            "{:?}",
            hits[0]
        );
        assert!(hits[0].detail.contains("optional"));
    }

    /// G6-2: lockstep also covers a SHARED map within one service (mc-0 reads
    /// an optional profile key mc-1 does not) — and never across bases (MC
    /// reads A, MH reads B: no lockstep finding).
    #[test]
    fn lockstep_covers_shared_maps_within_a_service_but_not_across_bases() {
        let mc0 = profile_reader("mc-0", true);
        let mc1 = profile_reader("mc-1", false);
        let td = fixture(&[(
            "mc-service",
            "",
            &[
                ("mc-0-deployment.yaml", &mc0),
                ("mc-1-deployment.yaml", &mc1),
            ],
        )]);
        add_profile(td.path(), "MEDIA_X=1\nMEDIA_Z=2\n");
        let report = analyze(td.path()).expect("analyze");
        let hits = hits_for(&report, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID);
        assert_eq!(hits.len(), 1, "hits: {:?}", report.hits);
        assert!(
            hits[0].file.ends_with("mc-1-deployment.yaml"),
            "{:?}",
            hits[0]
        );

        // Cross-base control.
        let mc = deployment_ref("mc-0", "media-codec-profile", "MEDIA_X");
        let mh = deployment_ref("mh", "media-codec-profile", "MEDIA_Z");
        let td = fixture(&[
            ("mc-service", "", &[("mc-0-deployment.yaml", &mc)]),
            ("mh-service", "", &[("deployment.yaml", &mh)]),
        ]);
        add_profile(td.path(), "MEDIA_X=1\nMEDIA_Z=2\n");
        let report = analyze(td.path()).expect("analyze");
        assert!(
            hits_for(&report, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID).is_empty(),
            "hits: {:?}",
            report.hits
        );
    }

    /// No workload reads the overlay key at all (the Gate-2 defect): one hit,
    /// on the patch.
    #[test]
    fn an_overlay_key_no_workload_reads_is_flagged_on_the_patch() {
        let td = mc_two_pods(false, false);
        let report = analyze(td.path()).expect("analyze");
        let hits = hits_for(&report, OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID);
        assert_eq!(hits.len(), 1, "hits: {:?}", report.hits);
        assert!(hits[0].file.ends_with("cm-patch.yaml"), "{:?}", hits[0]);
    }

    /// Check 6: a BASE-declared optional key read by mc-0 but not mc-1 —
    /// check 5's per-workload rule does not apply (the overlay only re-values
    /// it), so replica lockstep is its own rule. Both reading it is clean.
    #[test]
    fn replicas_reading_different_keys_of_one_configmap_are_flagged() {
        for (mc1_window, expected) in [(false, 1), (true, 0)] {
            let mc0 = mc_deployment("mc-0", true);
            let mc1 = mc_deployment("mc-1", mc1_window);
            let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: mc-service-config\ndata:\n  A: \"1\"\n  WINDOW: \"30\"\n";
            let td = fixture(&[(
                "mc-service",
                "",
                &[
                    ("mc-0-deployment.yaml", &mc0),
                    ("mc-1-deployment.yaml", &mc1),
                    ("configmap.yaml", cm),
                ],
            )]);
            let report = analyze(td.path()).expect("analyze");
            let hits = hits_for(&report, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID);
            assert_eq!(
                hits.len(),
                expected,
                "mc1_window={mc1_window} hits: {:?}",
                report.hits
            );
            if expected == 1 {
                assert!(
                    hits[0].file.ends_with("mc-1-deployment.yaml"),
                    "{:?}",
                    hits[0]
                );
            }
            assert!(
                report.hits.len() == expected,
                "no other finding: {:?}",
                report.hits
            );
        }
    }

    /// The optional-ref acceptance is narrow: a key NEITHER the base nor any
    /// overlay supplies is still `key_not_in_configmap` (a typo stays loud).
    #[test]
    fn an_optional_ref_to_a_key_nobody_supplies_is_still_flagged() {
        let mut deploy = deployment_ref("mc-0", "mc-service-config", "A");
        deploy.push_str(
            "        - name: TYPO\n          valueFrom:\n            configMapKeyRef:\n              name: mc-service-config\n              key: TYPO\n              optional: true\n",
        );
        let td = fixture(&[(
            "mc-service",
            "",
            &[
                ("mc-0-deployment.yaml", &deploy),
                ("configmap.yaml", &configmap("mc-service-config", "A")),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, KEY_NOT_IN_CONFIGMAP_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
    }

    /// An overlay patch on a ConfigMap neither local nor shared is a hit.
    #[test]
    fn an_overlay_patch_on_an_unknown_configmap_is_flagged() {
        let td = fixture(&[]);
        overlay(
            td.path(),
            "mc-service",
            ONE_PATCH,
            &[("cm-patch.yaml", &configmap("nobody-config", "X"))],
        );
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
    }

    fn assert_unsupported(td: &tempfile::TempDir) {
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        let err = run(td.path(), false).expect_err("must fail");
        assert_eq!(
            crate::common::status::reason_token(&err),
            "env-config-unsupported-configmap-patch-form-1-of-1-findings"
        );
    }

    /// Fail-loud shapes: an inline patch that may target a ConfigMap…
    #[test]
    fn an_inline_configmap_patch_is_unsupported() {
        let td = fixture(&[]);
        overlay(
            td.path(),
            "mc-service",
            "kind: Kustomization\npatches:\n  - patch: |-\n      - op: add\n        path: /data/X\n        value: \"1\"\n    target:\n      kind: ConfigMap\n",
            &[],
        );
        assert_unsupported(&td);
    }

    /// …a `path:` file holding a kindless JSON6902 op list targeting a
    /// ConfigMap…
    #[test]
    fn a_json6902_configmap_patch_file_is_unsupported() {
        let td = fixture(&[]);
        overlay(
            td.path(),
            "mc-service",
            "kind: Kustomization\npatches:\n  - path: ops.yaml\n    target:\n      kind: ConfigMap\n      name: mc-service-config\n",
            &[("ops.yaml", "- op: add\n  path: /data/X\n  value: \"1\"\n")],
        );
        assert_unsupported(&td);
    }

    /// …and a `configMapGenerator` stanza in an overlay.
    #[test]
    fn an_overlay_configmap_generator_is_unsupported() {
        let td = fixture(&[]);
        overlay(
            td.path(),
            "mc-service",
            "kind: Kustomization\nconfigMapGenerator:\n  - name: mc-service-config\n    behavior: merge\n    literals:\n      - X=1\n",
            &[],
        );
        assert_unsupported(&td);
    }

    /// A non-ConfigMap patch (e.g. a NetworkPolicy) is out of scope — no hit.
    #[test]
    fn a_non_configmap_patch_is_ignored() {
        let td = fixture(&[]);
        overlay(
            td.path(),
            "mc-service",
            "kind: Kustomization\npatches:\n  - path: np.yaml\n    target:\n      kind: NetworkPolicy\n",
            &[("np.yaml", "- op: add\n  path: /spec/x\n  value: 1\n")],
        );
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "hits: {:?}", report.hits);
    }

    /// The real tree: the overlay readers DID see the MC join-window patch and
    /// the shared codec-profile patch (a coverage signal distinct from any
    /// content hit — `OVERLAY-COVERAGE-ABSENT`).
    #[test]
    fn the_real_tree_overlay_patches_are_read() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut report = Report::default();
        let mc = overlay_configmap_patches(&root, "mc-service", &mut report).expect("read");
        assert!(
            mc.iter().any(|p| p.cm_name == "mc-service-config"
                && p.keys.contains("MC_MEETING_JOIN_WINDOW_SECONDS")),
            "OVERLAY-COVERAGE-ABSENT: the kind mc-service join-window patch was not read: {mc:?}"
        );
        let profile =
            overlay_configmap_patches(&root, "media-codec-profile", &mut report).expect("read");
        assert!(
            !profile.is_empty(),
            "OVERLAY-COVERAGE-ABSENT: the kind media-codec-profile patch was not read"
        );
        assert!(report.hits.is_empty(), "hits: {:?}", report.hits);
    }

    // -------------------------------------------------------------------------
    // Check 4 — configMapKeyRef.key must equal the env var name.
    // -------------------------------------------------------------------------

    /// A Deployment whose env `env_name` reads `key` from `cm_name`. Unlike
    /// [`deployment_ref`], the env name and the key are independent, so a
    /// crossed reference can be expressed.
    fn deployment_env_reads(name: &str, env_name: &str, cm_name: &str, key: &str) -> String {
        format!(
            r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: {env_name}
          valueFrom:
            configMapKeyRef:
              name: {cm_name}
              key: {key}
"
        )
    }

    /// The two-cost ConfigMap the crossed-ref cases resolve against, so that
    /// every OTHER check stays clean and the only possible hit is check 4.
    const COST_CONFIGMAP: &str = r#"apiVersion: v1
kind: ConfigMap
metadata:
  name: mh-service-config
data:
  MH_STREAM_COST_AUDIO_BPS: "90000"
  MH_STREAM_COST_VIDEO_BPS: "2500000"
"#;

    /// Both instances reading both costs. `crossed` swaps mh-b's VIDEO env to
    /// read the AUDIO key — the exact motivating defect.
    fn two_instance_costs(crossed_in_mh1: bool) -> (String, String) {
        let deployment = |name: &str, video_key: &str| {
            format!(
                r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: MH_STREAM_COST_AUDIO_BPS
          valueFrom:
            configMapKeyRef:
              name: mh-service-config
              key: MH_STREAM_COST_AUDIO_BPS
        - name: MH_STREAM_COST_VIDEO_BPS
          valueFrom:
            configMapKeyRef:
              name: mh-service-config
              key: {video_key}
"
            )
        };
        let mh1_video_key = if crossed_in_mh1 {
            "MH_STREAM_COST_AUDIO_BPS"
        } else {
            "MH_STREAM_COST_VIDEO_BPS"
        };
        (
            deployment("mh-a", "MH_STREAM_COST_VIDEO_BPS"),
            deployment("mh-b", mh1_video_key),
        )
    }

    #[test]
    fn crossed_configmap_key_ref_is_flagged() {
        // POSITIVE CONTROL. Env VIDEO reads key AUDIO. Checks 1-3 all pass over
        // this — the var is declared, the pair resolves, AUDIO is referenced —
        // so without check 4 the run is clean while the pod runs the wrong
        // cost. A matcher that only ever sees conforming input can be green by
        // matching nothing; this fixture proves it matches.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &deployment_env_reads(
                        "mh-a",
                        "MH_STREAM_COST_VIDEO_BPS",
                        "mh-service-config",
                        "MH_STREAM_COST_AUDIO_BPS",
                    ),
                ),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "MH_STREAM_COST_AUDIO_BPS"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let crossed = hits_for(&report, CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID);
        assert_eq!(crossed.len(), 1, "hits: {:?}", report.hits);
        assert!(
            crossed[0].detail.contains("MH_STREAM_COST_VIDEO_BPS")
                && crossed[0].detail.contains("MH_STREAM_COST_AUDIO_BPS"),
            "detail must name both the env var and the key it wrongly reads: {}",
            crossed[0].detail
        );
        // It is the ONLY finding: in particular the crossed ref still counts as
        // a reference to its key, so AUDIO is not misreported as an orphan.
        assert_eq!(report.hits.len(), 1, "hits: {:?}", report.hits);
        assert_eq!(
            fail_token(&report.hits),
            "env-config-configmap-key-name-mismatch-1-of-1-findings"
        );
    }

    #[test]
    fn matched_configmap_key_refs_are_clean() {
        // NEGATIVE CONTROL: the same two-instance, two-cost shape wired
        // correctly produces no finding of any kind.
        let (mh0, mh1) = two_instance_costs(false);
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", &mh0),
                ("mh-b-deployment.yaml", &mh1),
                ("configmap.yaml", COST_CONFIGMAP),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
    }

    #[test]
    fn crossed_ref_in_one_instance_only_blames_that_instance() {
        // The per-workload case: mh-a is wired correctly, mh-b crosses VIDEO
        // onto AUDIO. Exactly one finding, and it names mh-b — so the
        // remediation goes to the pod actually running the wrong value.
        let (mh0, mh1) = two_instance_costs(true);
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", &mh0),
                ("mh-b-deployment.yaml", &mh1),
                ("configmap.yaml", COST_CONFIGMAP),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let crossed = hits_for(&report, CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID);
        assert_eq!(crossed.len(), 1, "hits: {:?}", report.hits);
        assert!(
            crossed[0].file.ends_with("mh-b-deployment.yaml"),
            "expected mh-b to be blamed, got {}",
            crossed[0].file.display()
        );
        assert!(
            crossed[0].detail.contains("workload mh-b"),
            "detail must name the workload: {}",
            crossed[0].detail
        );
        // mh-b no longer reads the VIDEO key, but mh-a still does, so no
        // orphan. Check 6 (replica lockstep) independently sees the same
        // drift from the other side — mh-b reads mh-service-config without
        // the VIDEO key its sibling reads — and ALSO blames mh-b. Exactly
        // these two findings, both on the drifted instance.
        let lockstep = hits_for(&report, CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID);
        assert_eq!(lockstep.len(), 1, "hits: {:?}", report.hits);
        assert!(lockstep[0].file.ends_with("mh-b-deployment.yaml"));
        assert!(lockstep[0].detail.contains("MH_STREAM_COST_VIDEO_BPS"));
        assert_eq!(report.hits.len(), 2, "hits: {:?}", report.hits);
    }

    // -------------------------------------------------------------------------
    // Check 1 — per workload, not union.
    // -------------------------------------------------------------------------

    #[test]
    fn required_env_var_missing_in_one_instance() {
        // The "easy to half-do" case: present in mh-a, absent from mh-b. A
        // union check reports clean while mh-b CrashLoops on MissingEnvVar —
        // half capacity, reported green.
        let with_var = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: MH_TLS_CERT_PATH
          value: '/etc/tls'
";
        let td = fixture(&[(
            "mh-service",
            r#"ConfigError::MissingEnvVar("MH_TLS_CERT_PATH".to_string())"#,
            &[
                ("mh-a-deployment.yaml", with_var),
                ("mh-b-deployment.yaml", MINIMAL_DEPLOYMENT),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let missing = hits_for(&report, MISSING_IN_MANIFEST_RULE_ID);
        assert_eq!(missing.len(), 1, "hits: {:?}", report.hits);
        assert!(
            missing[0].file.ends_with("mh-b-deployment.yaml"),
            "expected mh-b to be blamed, got {}",
            missing[0].file.display()
        );
    }

    #[test]
    fn init_container_env_names_are_collected() {
        // Omitting initContainers is not neutral: it would invent a false
        // `missing_in_manifest` for a var declared only there.
        let with_init = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      initContainers:
      - name: setup
        env:
        - name: MH_TLS_CERT_PATH
          value: '/etc/tls'
      containers:
      - name: app
";
        let td = fixture(&[(
            "mh-service",
            r#"ConfigError::MissingEnvVar("MH_TLS_CERT_PATH".to_string())"#,
            &[("mh-a-deployment.yaml", with_init)],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
    }

    // -------------------------------------------------------------------------
    // Hard-fail paths. Each asserts `run()` actually errors — a test that only
    // checked for a Hit would pass against the warn-and-continue bug.
    // -------------------------------------------------------------------------

    #[test]
    fn missing_workload_is_hard_fail() {
        let td = fixture(&[(
            "mh-service",
            "",
            &[("configmap.yaml", &configmap("mh-service-config", "K"))],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, NO_WORKLOAD_MANIFEST_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(
            run(td.path(), false).is_err(),
            "an undiscoverable workload must FAIL the run, not warn-and-continue"
        );
    }

    #[test]
    fn honest_count_excludes_unchecked_service() {
        // The count bug itself: `checked_services += 1` used to fire before the
        // skip, so a skipped service was counted as checked.
        let td = fixture(&[(
            "mh-service",
            "",
            &[("configmap.yaml", &configmap("c", "K"))],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            report.checked_services, 3,
            "mh-service had no workload and must not be counted as checked"
        );
        assert_eq!(report.checked_workloads, 3);
    }

    #[test]
    fn service_inputs_missing_is_hard_fail() {
        let td = fixture(&[]);
        std::fs::remove_dir_all(td.path().join("infra/services/mh-service")).expect("rm");
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, SERVICE_INPUTS_MISSING_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert_eq!(report.checked_services, 3);
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn env_from_is_hard_fail() {
        let env_from = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      containers:
      - name: app
        envFrom:
        - configMapRef:
            name: mh-service-config
";
        let td = fixture(&[("mh-service", "", &[("mh-a-deployment.yaml", env_from)])]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, UNSUPPORTED_ENV_SOURCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn unclassified_kind_is_hard_fail() {
        let cron = r"apiVersion: batch/v1
kind: CronJob
metadata:
  name: reaper
spec:
  schedule: '* * * * *'
";
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", MINIMAL_DEPLOYMENT),
                ("cronjob.yaml", cron),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let hits = hits_for(&report, UNCLASSIFIED_MANIFEST_KIND_RULE_ID);
        assert_eq!(hits.len(), 1, "hits: {:?}", report.hits);
        assert!(hits[0].detail.contains("CronJob"));
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn workload_missing_pod_spec_is_hard_fail() {
        let no_pod = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: broken
spec:
  replicas: 1
";
        let td = fixture(&[("mh-service", "", &[("mh-a-deployment.yaml", no_pod)])]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, WORKLOAD_MISSING_POD_SPEC_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        // It also fails discovery, so the service is not counted as checked.
        assert_eq!(report.checked_services, 3);
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn unparseable_manifest_is_an_error_not_a_skip() {
        let td = fixture(&[(
            "mh-service",
            "",
            &[("mh-a-deployment.yaml", "a:\n  - b\n c\n")],
        )]);
        assert!(
            analyze(td.path()).is_err(),
            "a manifest that cannot be parsed must fail loudly, never be skipped"
        );
    }

    // -------------------------------------------------------------------------
    // Rendering / token separation.
    // -------------------------------------------------------------------------

    #[test]
    fn mixed_hit_set_renders_all_hits_but_token_selects_coverage_fault() {
        let hits = vec![
            Hit {
                rule_id: ORPHAN_CONFIGMAP_KEY_RULE_ID,
                detail: "orphan detail".to_string(),
                file: PathBuf::from("a.yaml"),
            },
            Hit {
                rule_id: NO_WORKLOAD_MANIFEST_RULE_ID,
                detail: "coverage detail".to_string(),
                file: PathBuf::from("b"),
            },
        ];
        let lines = render_lines(&hits);
        assert_eq!(lines.len(), 2, "precedence must not filter the output body");
        assert!(lines.iter().any(|l| l.contains("orphan detail")));
        assert!(lines.iter().any(|l| l.contains("coverage detail")));

        // Coverage fault names the run even though it is in the minority.
        assert_eq!(
            fail_token(&hits),
            "env-config-no-workload-manifest-1-of-2-findings"
        );
    }

    #[test]
    fn fail_token_reports_both_counts_separately() {
        let hits = vec![
            Hit {
                rule_id: ORPHAN_CONFIGMAP_KEY_RULE_ID,
                detail: String::new(),
                file: PathBuf::new(),
            },
            Hit {
                rule_id: ORPHAN_CONFIGMAP_KEY_RULE_ID,
                detail: String::new(),
                file: PathBuf::new(),
            },
        ];
        assert_eq!(fail_token(&hits), "env-config-orphan-key-2-of-2-findings");
    }

    #[test]
    fn all_rule_ids_have_a_precedence_entry() {
        // Drift guard: a new rule id without a precedence entry would fall
        // through to the placeholder token and report `0` findings for a run
        // that had some.
        for id in [
            MISSING_IN_MANIFEST_RULE_ID,
            KEY_NOT_IN_CONFIGMAP_RULE_ID,
            ORPHAN_CONFIGMAP_KEY_RULE_ID,
            CONFIGMAP_NOT_FOUND_RULE_ID,
            NO_WORKLOAD_MANIFEST_RULE_ID,
            SERVICE_INPUTS_MISSING_RULE_ID,
            UNCLASSIFIED_MANIFEST_KIND_RULE_ID,
            WORKLOAD_MISSING_POD_SPEC_RULE_ID,
            UNSUPPORTED_ENV_SOURCE_RULE_ID,
            MALFORMED_ENV_REFERENCE_RULE_ID,
            DUPLICATE_CONFIGMAP_NAME_RULE_ID,
            CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID,
            CONFIGMAP_KEY_NAME_MISMATCH_RULE_ID,
            OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID,
            UNSUPPORTED_CONFIGMAP_PATCH_FORM_RULE_ID,
            OVERLAY_CONFIGMAP_NOT_IN_BASE_RULE_ID,
            CONFIGMAP_REFS_NOT_IN_LOCKSTEP_RULE_ID,
        ] {
            assert!(
                RULE_PRECEDENCE.iter().any(|(r, _)| *r == id),
                "rule id {id:?} has no RULE_PRECEDENCE entry"
            );
        }
    }

    #[test]
    fn workload_and_no_pod_spec_kind_lists_are_disjoint() {
        for kind in WORKLOAD_KINDS_WITH_POD_SPEC {
            assert!(
                !NO_POD_SPEC_KINDS.contains(kind),
                "{kind:?} is in both kind lists; a pod-carrying kind silenced as pod-spec-free reopens the coverage hole"
            );
        }
    }

    #[test]
    fn zero_container_pod_spec_is_hard_fail() {
        // F1: `spec.template.spec` exists but declares no containers. Trap: the
        // empty container loop leaves a Workload with empty env that satisfies
        // check 1 vacuously — empty-collection-means-clean, the exact pattern
        // this guard exists to kill, under a doc comment asserting it doesn't.
        let empty_pod = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: hollow
spec:
  template:
    spec: {}
";
        let td = fixture(&[("mh-service", "", &[("mh-a-deployment.yaml", empty_pod)])]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, WORKLOAD_MISSING_POD_SPEC_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        // Not counted as a checked workload.
        assert_eq!(report.checked_services, 3);
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn malformed_configmap_key_ref_is_surfaced_not_dropped() {
        // F2: a `configMapKeyRef` missing its `key`. Trap: silently dropping it
        // makes the ConfigMap key it should have named surface as an orphan,
        // and the orphan runbook row says "or removing it" — a wrong-direction
        // remediation on a key that IS referenced, just malformedly.
        let malformed = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      containers:
      - name: app
        env:
        - name: MH_REGION
          valueFrom:
            configMapKeyRef:
              name: mh-service-config
";
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", malformed),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "MH_REGION"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, MALFORMED_ENV_REFERENCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        // The malformed ref must NOT masquerade as an orphan on MH_REGION.
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "malformed ref misattributed as orphan: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn duplicate_configmap_name_is_hard_fail() {
        // F3: two documents share metadata.name. Trap: `.collect()` keeps the
        // last silently, and because the referenced set is name-keyed, both
        // read as "referenced" — the collision is entirely invisible.
        let dup = format!(
            "{}---
{}",
            configmap("dup", "A"),
            configmap("dup", "B")
        );
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", &deployment_ref("mh-a", "dup", "A")),
                ("configmaps.yaml", &dup),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, DUPLICATE_CONFIGMAP_NAME_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    /// A workload whose sole container bulk-imports `cm_name` via envFrom.
    fn env_from_deployment(name: &str, cm_name: &str) -> String {
        format!(
            r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: {name}
spec:
  template:
    spec:
      containers:
      - name: app
        envFrom:
        - configMapRef:
            name: {cm_name}
"
        )
    }

    #[test]
    fn env_from_suppresses_missing_in_manifest() {
        // @test trap 1 (check-1 suppression, per-workload). config.rs requires a
        // var the envFrom workload does not explicitly declare; envFrom could
        // inject it, so `missing_in_manifest` must NOT fire — only
        // `unsupported_env_source`. Reverting `if !workload.uses_env_from` fails
        // this.
        let td = fixture(&[(
            "mh-service",
            r#"ConfigError::MissingEnvVar("MH_TLS_CERT_PATH".to_string())"#,
            &[(
                "mh-a-deployment.yaml",
                &env_from_deployment("mh-a", "mh-service-config"),
            )],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, UNSUPPORTED_ENV_SOURCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(
            hits_for(&report, MISSING_IN_MANIFEST_RULE_ID).is_empty(),
            "check 1 must not run against an envFrom workload: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn env_from_suppresses_orphan_key() {
        // @test trap 2 (check-3 suppression, per-ConfigMap). The envFrom import
        // names mh-service-config, whose key is referenced by no explicit
        // configMapKeyRef; envFrom could consume it, so `orphan_key` must NOT
        // fire for that map. Reverting the `ambiguous_cms.contains` skip fails
        // this.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &env_from_deployment("mh-a", "mh-service-config"),
                ),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "SOME_KEY"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "orphan check must be suppressed for a bulk-imported ConfigMap: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn env_from_orphan_suppression_is_per_configmap_not_service_wide() {
        // @test scope-pin. mh-a bulk-imports mh-service-config; mh-b does NOT use
        // envFrom and mh-b-config carries a genuine orphan. That orphan MUST
        // still fire — envFrom on one ConfigMap says nothing about a sibling.
        // This pins the DECISION that check-3 suppression is per-ConfigMap, not
        // the service-wide `any_env_from` break an earlier revision used. A
        // service-wide suppression would wrongly silence mh-b-config's orphan.
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                (
                    "mh-a-deployment.yaml",
                    &env_from_deployment("mh-a", "mh-service-config"),
                ),
                ("mh-b-deployment.yaml", MINIMAL_DEPLOYMENT),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "IMPORTED_KEY"),
                ),
                (
                    "mh-b-configmap.yaml",
                    &configmap("mh-b-config", "REAL_ORPHAN"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(
            orphans.len(),
            1,
            "exactly mh-b-config's orphan should survive: {:?}",
            report.hits
        );
        assert!(
            orphans[0].detail.contains("REAL_ORPHAN") && orphans[0].detail.contains("mh-b-config"),
            "wrong orphan surfaced: {}",
            orphans[0].detail
        );
        // And mh-service-config's imported key is NOT reported.
        assert!(
            !orphans[0].detail.contains("IMPORTED_KEY"),
            "bulk-imported key must be suppressed: {:?}",
            report.hits
        );
    }

    #[test]
    fn unreadable_env_from_configmap_ref_suppresses_orphans_service_wide() {
        // F5 fallback (@security + @code-reviewer). An envFrom configMapRef with
        // no readable `name` names an unknowable ConfigMap, so orphan checks
        // cannot be scoped and are suppressed service-wide — but LOUDLY, via a
        // malformed_env_reference hit. Trap: removing the `suppress_all_orphans`
        // break lets the sibling orphan fire, so this test fails.
        let unreadable = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      containers:
      - name: app
        envFrom:
        - configMapRef:
            optional: true
";
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", unreadable),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "WOULD_BE_ORPHAN"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        // Loud: the unknowable import is reported.
        assert_eq!(
            hits_for(&report, MALFORMED_ENV_REFERENCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        // Conservative: no orphan is asserted while an unreadable import exists.
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "orphans must be suppressed under an unreadable bulk import: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn env_from_written_as_mapping_emits_malformed_hit() {
        // F6 (@security). `envFrom:` as a mapping rather than a list is a very
        // common YAML mistake. It makes the imports unreadable, which suppresses
        // check 3 SERVICE-WIDE — so the suppression must be explained at the
        // point it happens. Trap: dropping the hit from the `None` arm leaves
        // only the generic unsupported_env_source line, and nothing tells the
        // reader an orphan check was disabled or why.
        let mapping_env_from = r"apiVersion: apps/v1
kind: Deployment
metadata:
  name: mh-a
spec:
  template:
    spec:
      containers:
      - name: app
        envFrom:
          configMapRef:
            name: mh-service-config
";
        let td = fixture(&[(
            "mh-service",
            "",
            &[
                ("mh-a-deployment.yaml", mapping_env_from),
                (
                    "configmap.yaml",
                    &configmap("mh-service-config", "REAL_ORPHAN"),
                ),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, MALFORMED_ENV_REFERENCE_RULE_ID).len(),
            1,
            "the unreadable envFrom shape must be reported, not silently widen suppression: {:?}",
            report.hits
        );
        // The suppression itself is still in force (that part is correct)...
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "hits: {:?}",
            report.hits
        );
        // ...and the run is red regardless, which is what makes the blanket
        // suppression sound in the first place.
        assert_eq!(
            hits_for(&report, UNSUPPORTED_ENV_SOURCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(run(td.path(), false).is_err());
    }

    #[test]
    fn clean_outcome_fails_closed_when_nothing_was_measured() {
        // @test F-N8. The fail-closed branch is unreachable through
        // analyze()->run() (an empty root pushes service_inputs_missing hits, so
        // the hits.is_empty() block is never entered), which is why the previous
        // run()-level test passed even with the guard disabled. Drive the
        // decision directly. Trap: changing the guard to `if false` makes this
        // assertion fail.
        let nothing_measured = Report::default();
        assert_eq!(nothing_measured.checked_services, 0);
        assert!(nothing_measured.hits.is_empty());
        let err = clean_outcome(&nothing_measured)
            .expect_err("a run that measured nothing must NOT report clean");

        // SSoT drift-guard (CLAUDE.md): the `bail!` string above and the
        // runbook §8 triage row are two encodings of one value with nothing
        // else binding them. Asserting through `reason_token` runs the real
        // `sluggify` on the real error, so this pins the REASON as actually
        // EMITTED — not the argument as written. It is the only one of the
        // eleven env-config tokens without an exact-string pin (every
        // `fail_token` product has one), and it reds on two independent
        // regressions: a changed `bail!` argument, and a `sluggify` change that
        // mangles the slug.
        assert_eq!(
            crate::common::status::reason_token(&err),
            "env-config-no-services-checked",
            "emitted REASON must match the runbook §8 row"
        );
    }

    #[test]
    fn clean_outcome_reports_every_count_when_services_were_checked() {
        let measured = Report {
            checked_services: 4,
            checked_workloads: 6,
            checked_configmaps: 8,
            checked_overlay_configmap_patches: 3,
            hits: Vec::new(),
        };
        let token = clean_outcome(&measured).expect("clean run yields a token");
        assert_eq!(
            token,
            "env-config-clean-4-services-6-workloads-8-configmaps-3-overlay-configmap-patches"
        );
    }

    // -------------------------------------------------------------------------
    // configMapGenerator sources (ADR-0038 §2). Service ConfigMaps are
    // generated, so these are the controls that check 2 and check 3 still SEE
    // them — without them a guard that stopped reading generators would lose
    // check 3 silently (no ConfigMaps -> no orphans) while check 2 went red
    // for a misleading reason.
    // -------------------------------------------------------------------------

    fn generator_kustomization(entries: &str) -> String {
        format!(
            "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nresources:\n  - deployment.yaml\nconfigMapGenerator:\n{entries}"
        )
    }

    #[test]
    fn generator_env_source_resolves_and_is_counted() {
        let kust = generator_kustomization("  - name: gen\n    envs: [config.env]\n");
        let dep = deployment_ref("svc", "gen", "K");
        let td = fixture(&[(
            "gc-service",
            "",
            &[
                ("kustomization.yaml", &kust),
                ("deployment.yaml", &dep),
                ("config.env", "# comment\nK=v\n"),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_configmaps, 1);
    }

    /// Generator sources resolve through the shared containment gate
    /// (ADR-0038 devloop 2): a source escaping the repository is a hard
    /// error naming the escape — never a key lookup outside the tree.
    #[test]
    fn generator_source_escaping_repo_is_error_not_key_lookup() {
        let kust = generator_kustomization("  - name: gen\n    envs: [../../../../outside.env]\n");
        let dep = deployment_ref("svc", "gen", "K");
        // One tempdir owns BOTH the repo (td/repo) and the file just outside it
        // (td/outside.env): nothing lands in the shared system temp dir, and
        // the tempdir's drop cleans up even if an assertion panics.
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path().join("repo");
        fixture_at(
            &root,
            &[(
                "gc-service",
                "",
                &[("kustomization.yaml", &kust), ("deployment.yaml", &dep)],
            )],
        );
        std::fs::write(td.path().join("outside.env"), "K=v\n").expect("write outside");
        let err = analyze(&root).expect_err("an escaping source must fail");
        assert!(
            format!("{err:#}").contains("resolves outside the repository"),
            "{err:#}"
        );
    }

    #[test]
    fn generator_env_source_orphan_key_fires() {
        let kust = generator_kustomization("  - name: gen\n    envs: [config.env]\n");
        let dep = deployment_ref("svc", "gen", "K");
        let td = fixture(&[(
            "gc-service",
            "",
            &[
                ("kustomization.yaml", &kust),
                ("deployment.yaml", &dep),
                ("config.env", "K=v\nORPHAN=x\n"),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(orphans.len(), 1, "{:?}", report.hits);
        assert!(orphans[0].detail.contains("ORPHAN"));
        // The finding points at the source a human edits, not the kustomization.
        assert!(
            orphans[0].file.ends_with("config.env"),
            "{:?}",
            orphans[0].file
        );
    }

    #[test]
    fn generator_env_source_missing_key_fires() {
        let kust = generator_kustomization("  - name: gen\n    envs: [config.env]\n");
        let dep = deployment_ref("svc", "gen", "WANTED");
        let td = fixture(&[(
            "gc-service",
            "",
            &[
                ("kustomization.yaml", &kust),
                ("deployment.yaml", &dep),
                ("config.env", "OTHER=x\n"),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(hits_for(&report, KEY_NOT_IN_CONFIGMAP_RULE_ID).len(), 1);
    }

    #[test]
    fn generator_literals_and_files_supply_keys() {
        let kust = generator_kustomization(
            "  - name: gen\n    literals: [LIT=1]\n    files: [FILEKEY=f.txt]\n",
        );
        let dep = format!(
            "{}        - name: FILEKEY\n          valueFrom:\n            configMapKeyRef:\n              name: gen\n              key: FILEKEY\n",
            deployment_ref("svc", "gen", "LIT")
        );
        let td = fixture(&[(
            "gc-service",
            "",
            &[
                ("kustomization.yaml", &kust),
                ("deployment.yaml", &dep),
                ("f.txt", "x"),
            ],
        )]);
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_configmaps, 1);
    }

    #[test]
    fn generator_unreadable_or_quoted_source_is_a_hard_error() {
        let kust = generator_kustomization("  - name: gen\n    envs: [config.env]\n");
        let dep = deployment_ref("svc", "gen", "K");
        let missing = fixture(&[(
            "gc-service",
            "",
            &[("kustomization.yaml", &kust), ("deployment.yaml", &dep)],
        )]);
        assert!(analyze(missing.path()).is_err());
        // `K=""` would ship the 2-char value `""` (kustomize reads env files
        // literally) — e.g. a non-empty CORS allowlist in a fail-closed base.
        let quoted = fixture(&[(
            "gc-service",
            "",
            &[
                ("kustomization.yaml", &kust),
                ("deployment.yaml", &dep),
                ("config.env", "K=\"\"\n"),
            ],
        )]);
        let err = analyze(quoted.path()).expect_err("quoted value must fail");
        assert!(format!("{err:#}").contains("quote-wrapped"), "{err:#}");
    }

    #[test]
    fn real_tree_resolves_generator_configmaps_for_every_service() {
        // Positive control on the actual repository: every canonical service's
        // ConfigMaps are generator-sourced today, so a run that resolved none
        // (or any configmap_not_found) means the guard stopped seeing them.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let report = analyze(&root).expect("analyze real tree");
        assert!(
            hits_for(&report, CONFIGMAP_NOT_FOUND_RULE_ID).is_empty(),
            "{:?}",
            report.hits
        );
        // ac, gc, mc (+ mc-0, mc-1), mh (+ the slot-template placeholder) -- at least one per service.
        assert!(
            report.checked_configmaps >= report.checked_services && report.checked_services == 4,
            "services {} configmaps {}",
            report.checked_services,
            report.checked_configmaps
        );
    }

    // -------------------------------------------------------------------------
    // Retained unit coverage.
    // -------------------------------------------------------------------------

    #[test]
    fn extract_required_env_vars_finds_missing_env_var() {
        // Positive control FIRST: contiguous call sites (the common shape) must
        // still be discovered, so a pattern typo that breaks all matching is
        // distinguishable from the wrapped-site case below.
        let content = r#"
            return Err(ConfigError::MissingEnvVar("DATABASE_URL".to_string()));
            return Err(ConfigError::MissingEnvVar("JWT_SECRET".to_string()));
        "#;
        let vars = extract_required_env_vars(content);
        assert_eq!(
            vars,
            vec!["DATABASE_URL".to_string(), "JWT_SECRET".to_string()]
        );

        // A call site rustfmt WRAPPED between the paren and the literal. Copied
        // from the real emitted shape in `crates/mh-service/src/config.rs`
        // (open paren, newline, indentation, then the literal), not invented:
        // this exact text was NOT discovered before `\s*` was added, and two MH
        // keys silently left the guard's view while it reported STATUS=OK.
        let wrapped = r#"
            .ok_or_else(|| {
                ConfigError::MissingEnvVar(
                    "MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string(),
                )
            })?;
        "#;
        assert_eq!(
            extract_required_env_vars(wrapped),
            vec!["MH_MAX_EGRESS_STREAMS_PER_MEETING".to_string()],
            "a rustfmt-wrapped call site must be discovered: missing it makes the guard \
             report STATUS=OK while checking nothing for that variable"
        );
    }

    #[test]
    fn configmap_keys_collects_the_data_block() {
        let doc: Value = serde_norway::from_str(
            r#"apiVersion: v1
kind: ConfigMap
metadata:
  name: cm
data:
  LOG_LEVEL: info
  METRICS_PORT: "9090"
"#,
        )
        .expect("parse");
        let keys = configmap_keys(&doc);
        assert!(keys.contains("LOG_LEVEL"));
        assert!(keys.contains("METRICS_PORT"));
        assert_eq!(keys.len(), 2, "metadata.name must not leak into data keys");
    }

    // -------------------------------------------------------------------------
    // Cross-base resolution — shared generators in generator-only bases.
    // -------------------------------------------------------------------------

    const PROFILE_KUST: &str = "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nconfigMapGenerator:\n  - name: media-codec-profile\n    envs: [profile.env]\n";

    /// Add a base `infra/services/<base>/` with `files` to a fixture root.
    fn add_base(root: &std::path::Path, base: &str, files: &[(&str, &str)]) {
        let dir = root.join("infra/services").join(base);
        std::fs::create_dir_all(&dir).expect("mkdir base");
        for (name, body) in files {
            std::fs::write(dir.join(name), body).expect("write base file");
        }
    }

    fn add_profile(root: &std::path::Path, env: &str) {
        add_base(
            root,
            "media-codec-profile",
            &[("kustomization.yaml", PROFILE_KUST), ("profile.env", env)],
        );
    }

    #[test]
    fn shared_generator_ref_resolves_and_is_counted() {
        let td = fixture(&[(
            "mc-service",
            "",
            &[(
                "mc-0-deployment.yaml",
                &deployment_ref("mc-0", "media-codec-profile", "MEDIA_X"),
            )],
        )]);
        add_profile(td.path(), "MEDIA_X=1\n");
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
        assert_eq!(report.checked_configmaps, 1, "the shared map is counted");
        // A generator-only base is not a canonical service: it never trips
        // no_workload_manifest and does not change the service count.
        assert_eq!(report.checked_services, 4);
    }

    #[test]
    fn shared_key_referenced_by_nobody_is_an_orphan() {
        let td = fixture(&[(
            "mc-service",
            "",
            &[(
                "mc-0-deployment.yaml",
                &deployment_ref("mc-0", "media-codec-profile", "MEDIA_X"),
            )],
        )]);
        add_profile(td.path(), "MEDIA_X=1\nMEDIA_UNUSED=2\n");
        let report = analyze(td.path()).expect("analyze");
        let orphans = hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID);
        assert_eq!(orphans.len(), 1, "hits: {:?}", report.hits);
        assert!(orphans[0].detail.contains("MEDIA_UNUSED"));
        assert!(orphans[0].detail.contains("media-codec-profile"));
        assert_eq!(
            orphans[0].file,
            PathBuf::from("infra/services/media-codec-profile/profile.env")
        );
    }

    /// A Deployment reading `MEDIA_X` (hard) from the profile and, when
    /// `overlay_key`, `MEDIA_Z` (optional — only the overlay supplies it).
    fn profile_reader(name: &str, overlay_key: bool) -> String {
        let mut d = deployment_ref(name, "media-codec-profile", "MEDIA_X");
        if overlay_key {
            d.push_str(
                "        - name: MEDIA_Z\n          valueFrom:\n            configMapKeyRef:\n              name: media-codec-profile\n              key: MEDIA_Z\n              optional: true\n",
            );
        }
        d
    }

    /// Check 5 on a SHARED generator, across bases. An OVERLAY-ONLY key
    /// (MEDIA_Z) must be read by every consumer of the profile: MC reads it,
    /// MH does not → one hit, on MH's workload; both reading it is clean.
    #[test]
    fn a_shared_overlay_only_key_one_consumer_lacks_is_flagged_on_that_workload() {
        for (mh_reads, expected) in [(false, 1), (true, 0)] {
            let mc = profile_reader("mc-0", true);
            let mh = profile_reader("mh", mh_reads);
            let td = fixture(&[
                ("mc-service", "", &[("mc-0-deployment.yaml", &mc)]),
                ("mh-service", "", &[("deployment.yaml", &mh)]),
            ]);
            add_profile(td.path(), "MEDIA_X=1\n");
            overlay(
                td.path(),
                "media-codec-profile",
                ONE_PATCH,
                &[(
                    "cm-patch.yaml",
                    &configmap("media-codec-profile", "MEDIA_Z"),
                )],
            );
            let report = analyze(td.path()).expect("analyze");
            let hits = hits_for(&report, OVERLAY_CONFIGMAP_KEY_UNCONSUMED_RULE_ID);
            assert_eq!(
                hits.len(),
                expected,
                "mh_reads={mh_reads} hits: {:?}",
                report.hits
            );
            if expected == 1 {
                assert!(
                    hits[0].file.ends_with("mh-service/deployment.yaml"),
                    "{:?}",
                    hits[0]
                );
            }
            assert_eq!(report.checked_overlay_configmap_patches, 1);
        }
    }

    /// A BASE-declared shared key the overlay re-values (the real test codec
    /// profile) needs only SOME reader: which workloads read a base key is the
    /// base's decision (MC reads it, MH legitimately does not) — clean. With no
    /// reader at all it is one hit on the patch.
    #[test]
    fn a_shared_overlay_revalued_base_key_needs_only_some_reader() {
        let mc = deployment_ref("mc-0", "media-codec-profile", "MEDIA_X");
        let mh = deployment_ref("mh", "media-codec-profile", "MEDIA_Y");
        let td = fixture(&[
            ("mc-service", "", &[("mc-0-deployment.yaml", &mc)]),
            ("mh-service", "", &[("deployment.yaml", &mh)]),
        ]);
        add_profile(td.path(), "MEDIA_X=1\nMEDIA_Y=2\n");
        overlay(
            td.path(),
            "media-codec-profile",
            ONE_PATCH,
            &[(
                "cm-patch.yaml",
                &configmap("media-codec-profile", "MEDIA_X"),
            )],
        );
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "hits: {:?}", report.hits);
    }

    #[test]
    fn shared_key_referenced_only_from_another_base_is_not_an_orphan() {
        // MC references MEDIA_A, MH references MEDIA_B: each key is referenced
        // by SOME base, so neither is an orphan — the per-service orphan scope
        // would have called both orphans from one side.
        let td = fixture(&[
            (
                "mc-service",
                "",
                &[(
                    "mc-0-deployment.yaml",
                    &deployment_ref("mc-0", "media-codec-profile", "MEDIA_A"),
                )],
            ),
            (
                "mh-service",
                "",
                &[(
                    "mh-a-deployment.yaml",
                    &deployment_ref("mh-a", "media-codec-profile", "MEDIA_B"),
                )],
            ),
        ]);
        add_profile(td.path(), "MEDIA_A=1\nMEDIA_B=2\n");
        let report = analyze(td.path()).expect("analyze");
        assert!(report.hits.is_empty(), "unexpected hits: {:?}", report.hits);
    }

    #[test]
    fn shared_key_absent_from_the_shared_generator_is_flagged() {
        let td = fixture(&[(
            "mc-service",
            "",
            &[(
                "mc-0-deployment.yaml",
                &deployment_ref("mc-0", "media-codec-profile", "MEDIA_MISSING"),
            )],
        )]);
        add_profile(td.path(), "MEDIA_X=1\n");
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, KEY_NOT_IN_CONFIGMAP_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
    }

    #[test]
    fn shared_name_in_two_bases_is_a_named_error_never_resolved() {
        let td = fixture(&[(
            "mc-service",
            "",
            &[(
                "mc-0-deployment.yaml",
                &deployment_ref("mc-0", "media-codec-profile", "MEDIA_X"),
            )],
        )]);
        add_profile(td.path(), "MEDIA_X=1\n");
        add_base(
            td.path(),
            "second-profile",
            &[
                ("kustomization.yaml", PROFILE_KUST),
                ("profile.env", "MEDIA_X=2\n"),
            ],
        );
        let report = analyze(td.path()).expect("analyze");
        let amb = hits_for(&report, CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID);
        assert_eq!(amb.len(), 1, "hits: {:?}", report.hits);
        assert!(amb[0].detail.contains("media-codec-profile"));
        assert!(amb[0].detail.contains("second-profile"));
        // Never resolved: the ref is configmap_not_found, not silently bound
        // to whichever base was read last.
        assert_eq!(
            hits_for(&report, CONFIGMAP_NOT_FOUND_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        assert!(fail_token(&report.hits)
            .starts_with("env-config-configmap-name-ambiguous-across-bases-1-of-"));
    }

    #[test]
    fn local_configmap_document_shadowing_a_shared_generator_is_ambiguous() {
        let td = fixture(&[(
            "mc-service",
            "",
            &[
                (
                    "mc-0-deployment.yaml",
                    &deployment_ref("mc-0", "media-codec-profile", "MEDIA_X"),
                ),
                ("shadow.yaml", &configmap("media-codec-profile", "MEDIA_X")),
            ],
        )]);
        add_profile(td.path(), "MEDIA_X=1\n");
        let report = analyze(td.path()).expect("analyze");
        let amb = hits_for(&report, CONFIGMAP_NAME_AMBIGUOUS_ACROSS_BASES_RULE_ID);
        assert_eq!(amb.len(), 1, "hits: {:?}", report.hits);
        assert!(amb[0].detail.contains("shadow.yaml"), "{}", amb[0].detail);
    }

    #[test]
    fn ref_to_another_services_own_generator_is_not_resolved_across_bases() {
        // Isolation: mc's workload names mh-service-config, which exists — in
        // mh-service's base, which is NOT generator-only. One service must not
        // silently bind to another's private config.
        let mh_kust =
            generator_kustomization("  - name: mh-service-config\n    envs: [config.env]\n");
        let td = fixture(&[
            (
                "mc-service",
                "",
                &[(
                    "mc-0-deployment.yaml",
                    &deployment_ref("mc-0", "mh-service-config", "K"),
                )],
            ),
            (
                "mh-service",
                "",
                &[
                    ("kustomization.yaml", &mh_kust),
                    (
                        "deployment.yaml",
                        &deployment_ref("mh-a", "mh-service-config", "K"),
                    ),
                    ("config.env", "K=v\n"),
                ],
            ),
        ]);
        let report = analyze(td.path()).expect("analyze");
        let nf = hits_for(&report, CONFIGMAP_NOT_FOUND_RULE_ID);
        assert_eq!(nf.len(), 1, "hits: {:?}", report.hits);
        assert!(nf[0].file.to_string_lossy().contains("mc-service"));
    }

    #[test]
    fn non_canonical_workload_ref_counts_and_bulk_consumption_is_loud() {
        let keyref = deployment_ref("collector", "media-codec-profile", "MEDIA_B");
        let td = fixture(&[(
            "mc-service",
            "",
            &[(
                "mc-0-deployment.yaml",
                &deployment_ref("mc-0", "media-codec-profile", "MEDIA_A"),
            )],
        )]);
        add_profile(td.path(), "MEDIA_A=1\nMEDIA_B=2\n");
        add_base(
            td.path(),
            "otel-collector",
            &[
                ("kustomization.yaml", "resources:\n  - deployment.yaml\n"),
                ("deployment.yaml", &keyref),
            ],
        );
        let report = analyze(td.path()).expect("analyze");
        assert!(
            report.hits.is_empty(),
            "a non-canonical keyref counts: {:?}",
            report.hits
        );

        let envfrom = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: collector\nspec:\n  template:\n    spec:\n      containers:\n      - name: c\n        envFrom:\n        - configMapRef: {name: media-codec-profile}\n";
        add_base(td.path(), "otel-collector", &[("deployment.yaml", envfrom)]);
        let report = analyze(td.path()).expect("analyze");
        assert_eq!(
            hits_for(&report, UNSUPPORTED_ENV_SOURCE_RULE_ID).len(),
            1,
            "hits: {:?}",
            report.hits
        );
        // Its key-consumption is unknowable, so MEDIA_B is not called an
        // orphan — but the run is red regardless.
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "hits: {:?}",
            report.hits
        );
    }

    #[test]
    fn canonical_env_from_on_shared_map_suppresses_its_orphans_and_is_fatal() {
        let envfrom = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: mc-0\nspec:\n  template:\n    spec:\n      containers:\n      - name: c\n        envFrom:\n        - configMapRef: {name: media-codec-profile}\n";
        let td = fixture(&[("mc-service", "", &[("mc-0-deployment.yaml", envfrom)])]);
        add_profile(td.path(), "MEDIA_A=1\n");
        let report = analyze(td.path()).expect("analyze");
        assert!(
            hits_for(&report, ORPHAN_CONFIGMAP_KEY_RULE_ID).is_empty(),
            "hits: {:?}",
            report.hits
        );
        assert_eq!(hits_for(&report, UNSUPPORTED_ENV_SOURCE_RULE_ID).len(), 1);
        assert!(
            run(td.path(), false).is_err(),
            "suppression implies a fatal hit"
        );
    }

    /// Check 7 positive control: a key config.rs REQUIRES, read through an
    /// `optional: true` ref, is a hit on that workload; the same ref made hard
    /// is clean. (The real tree is covered by the analyze-the-repo tests.)
    #[test]
    fn a_required_key_read_through_an_optional_ref_is_flagged() {
        let config_rs = r#"let w = vars.get("WINDOW").ok_or_else(|| ConfigError::MissingEnvVar("WINDOW".to_string()))?;"#;
        let optional = mc_deployment("mc-0", true);
        let hard = deployment_ref("mc-0", "mc-service-config", "A").replace(
            "              key: A\n",
            "              key: A\n        - name: WINDOW\n          valueFrom:\n            configMapKeyRef:\n              name: mc-service-config\n              key: WINDOW\n",
        );
        let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: mc-service-config\ndata:\n  A: \"a\"\n  WINDOW: \"30\"\n";
        for (deployment, expect_hit) in [(&optional, true), (&hard, false)] {
            let td = fixture(&[(
                "mc-service",
                config_rs,
                &[("mc-0-deployment.yaml", deployment), ("configmap.yaml", cm)],
            )]);
            let report = analyze(td.path()).expect("analyze");
            let hits = hits_for(&report, REQUIRED_KEY_OPTIONAL_REF_RULE_ID);
            assert_eq!(
                hits.len(),
                usize::from(expect_hit),
                "optional={expect_hit}: hits {:?}",
                report.hits
            );
            if expect_hit {
                assert!(hits[0].detail.contains("WINDOW"));
                assert_eq!(report.hits.len(), 1, "only check 7: {:?}", report.hits);
            } else {
                assert!(report.hits.is_empty(), "hits: {:?}", report.hits);
            }
        }
    }
}
