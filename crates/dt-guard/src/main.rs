//! dt-guard binary entry point.
//!
//! Per ADR-0034 §1: pure clap dispatch + STATUS emission with no business
//! logic. Per semantic-guard watch-point #2: every error path emits a
//! single-line `STATUS=FAIL REASON=<token>` to stdout BEFORE exiting
//! non-zero. The 5-line wrapper only handles missing-binary; main.rs
//! handles every other failure shape.

use anyhow::Result;
use clap::{Parser, Subcommand};
use dt_guard::alert_rules;
use dt_guard::api_version;
use dt_guard::application_metrics;
use dt_guard::bin_lib_single_compile;
use dt_guard::cite_extract;
use dt_guard::client_metrics_export;
use dt_guard::common::status::{emit_fail, reason_token};
use dt_guard::counter_zero_init;
use dt_guard::cross_boundary_classification;
use dt_guard::cross_boundary_scope;
use dt_guard::dashboard_panels;
use dt_guard::docker_context;
use dt_guard::env_config;
use dt_guard::env_test_metric_reads;
use dt_guard::force_delete_ban;
use dt_guard::grafana_datasources;
use dt_guard::gsa_sync;
use dt_guard::histogram_buckets;
use dt_guard::infrastructure_metrics;
use dt_guard::instrument_skip_all;
use dt_guard::internal_proto_no_key_material;
use dt_guard::knowledge_index;
use dt_guard::kustomize;
use dt_guard::media_telemetry_deny;
use dt_guard::metric_coverage;
use dt_guard::metric_labels;
use dt_guard::mh_slot_model;
use dt_guard::no_insecure_browser_flags;
use dt_guard::plaintext_links;
use dt_guard::proto_no_any;
use dt_guard::proto_per_kind_fields;
use dt_guard::release_build_profile;
use dt_guard::resolved_features;
use dt_guard::rust_log_secrets;
use dt_guard::rust_pii;
use dt_guard::rust_secrets;
use dt_guard::service_dep_exclusion;
use dt_guard::test_coverage;
use dt_guard::test_registration;
use dt_guard::test_rigidity;
use dt_guard::todo_tracking;
use dt_guard::tool_bin_paths;
use dt_guard::ts_dev_trust;
use dt_guard::ts_exports_map;
use dt_guard::ts_metric_naming;
use dt_guard::ts_pii;
use dt_guard::ts_retained_credentials;
use dt_guard::ts_secrets;
use dt_guard::ts_test_removal;
use dt_guard::vendor_patches;
use dt_guard::workspace_deps;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "dt-guard",
    about = "Dark Tower guard pipeline policies as a single Rust binary (ADR-0034).",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Guard A: forbid bare `<path>:<line>` cites in long-lived doc trees.
    CiteNoLineNumbers {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Guard C: verify each `<path>::<symbol>` cite resolves in its target file.
    CiteSymbolResolves {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Alert-rules policy: runbook_url, severity, for-floor, hygiene checks.
    AlertRulesPolicy {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Dashboard-panels policy: unit, datasource, rate-window, metric-type, metric-exists.
    DashboardPanels {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Standing prohibition on browser/test-harness settings that disable
    /// certificate validation, disable web security, or force an insecure origin.
    NoInsecureBrowserFlags {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// No proto may use `google.protobuf.Any`: the premise of buf.yaml's
    /// `MESSAGE_NO_DELETE` exception (docs/protocol/CONVENTIONS.md §Enforcement).
    ProtoNoAny {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// No secret or media-key material on the internal contract; exactly
    /// allow-listed public verification keys only (ADR-0036 §4, ADR-0039 §5),
    /// mechanised for `proto/dark_tower/internal/v1/internal.proto`.
    InternalProtoNoKeyMaterial {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// No proto field may encode a media kind in its name: per-kind facts
    /// are keyed by `MediaKind` (docs/protocol/CONVENTIONS.md §6).
    ProtoPerKindFields {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Release-build premise: assert shipped artifacts are built with
    /// debug-assertions off, so ADR-0036 §11's compile-time control is armed.
    ReleaseBuildProfile {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// The image build context (`.dockerignore` allowlist) holds no key material or secret files.
    DockerContext {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// A crate's bin must not re-declare its lib's modules (`mod x;` in
    /// `main.rs` for a module `lib.rs` also declares): that compiles the module
    /// and runs its unit tests twice.
    BinLibSingleCompile {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Dev-tool binaries (dt-guard, dt-story) have one path home,
    /// `scripts/lib/tool-bins.sh`: no literal tool-binary path or
    /// profile-selecting tool build elsewhere, and its profile name exists in
    /// Cargo.toml as a custom profile.
    ToolBinPaths {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// A crate barred from a service (today: sqlx from MC and MH) must not enter
    /// that service's per-package resolved dependency graph. Invokes `cargo tree`,
    /// so it is wired in Layer 1 (`scripts/lang/rust/compile.sh`), not Layer 3.
    ServiceDepExclusion {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Crypto-provider features as resolved by cargo match
    /// `resolved_features/policy.rs` (ADR-0027).
    /// Invokes `cargo metadata`, so it is wired in Layer 1
    /// (`scripts/lang/rust/compile.sh`), not Layer 3.
    ResolvedFeatures {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Vendored crates: each `[patch.*]` path target is EXACTLY its upstream
    /// source plus a recorded additive patch, excluded from the workspace and
    /// resolved by Cargo.lock (ADR-0039 §7; `vendor/patches/<crate>/PATCH.md`).
    /// The extra modes serve the Layer-6 audit; none parses in bash.
    VendorPatches {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
        /// Print the derived vendored paths, one per line, and exit.
        #[arg(long, group = "vendor_mode")]
        list: bool,
        /// Print `<crate> <version> <crate-sha256>` for `--vendored` and exit.
        #[arg(long, groups = ["vendor_mode", "vendor_input_mode"], requires = "vendored")]
        upstream_meta: bool,
        /// Digest this unpacked upstream tree and compare it to `--vendored`'s
        /// recorded pristine digest.
        #[arg(long, groups = ["vendor_mode", "vendor_input_mode"], requires = "vendored")]
        pristine_digest: Option<PathBuf>,
        /// The vendored crate path (as in `[patch.*]`) for `--upstream-meta` /
        /// `--pristine-digest` only.
        #[arg(long, requires = "vendor_input_mode")]
        vendored: Option<String>,
        /// Write a copy of Cargo.lock with vendored packages attributed to
        /// their upstream registry source.
        #[arg(long, group = "vendor_mode")]
        attributed_lock: Option<PathBuf>,
        /// Print the vendored packages as `<name> <version>` lines (for the
        /// audit's always-NEW classification) and exit.
        #[arg(long, group = "vendor_mode")]
        packages: bool,
    },
    /// Rust dependency-version SSoT: members inherit `[workspace.dependencies]`,
    /// shared deps are hoisted, excluded workspaces match the root, and global
    /// facade crates resolve to one version in Cargo.lock.
    WorkspaceDeps {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// ADR-0036 §11 media-path telemetry deny: no log, print, metric, event,
    /// span or `#[instrument]` macro form inside the configured media
    /// directories. Cached-handle method calls are allowed by construction.
    MediaTelemetryDeny {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Metric-labels policy: PII denylist + cardinality heuristic + naming hygiene.
    MetricLabels {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Application metrics: source/dashboard/alert/catalog coverage + target query mode.
    ApplicationMetrics {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Infrastructure metrics: Docker-label patterns + Prometheus-schema label refs.
    InfrastructureMetrics {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// ADR-0041 §7 plaintext guard: no plaintext scheme or TLS-off setting on an
    /// internal link, beyond the shrinking allow list.
    PlaintextLinks {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
        /// Print the tree's current matches (file, rule, count) and exit.
        #[arg(long)]
        list: bool,
    },
    /// Grafana datasources: UID-dedup + Loki-label consistency.
    GrafanaDatasources {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Drift control for the browser metrics export pipeline (R-27): catalog
    /// <-> collector name sets, export markers, emitters, keep_keys vs the GC
    /// filter, expiration relations, and the rewrite sentinel.
    ClientMetricsExport {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS hardcoded-secrets scan: 5 checks against `.ts`/`.tsx`/`.svelte`.
    TsNoSecrets {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS PII-in-logs scan: log-sink + structured-object + error-message checks.
    TsNoPiiInLogs {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS client credential-retention guard (task #58; retention-gated, full-tree).
    TsNoRetainedCredentials {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS test-removal check (v1 file-deletion-only).
    TsNoTestRemoval {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS client metric-name convention (R-26 `dt_client_*`).
    TsNameGuardDtClient {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS no-dev-trust-path-in-prod-bundle (R-14 forcing function).
    TsNoDevTrustPathInProdBundle {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TS exports-map closed-world (ADR-0028 §5 supply chain).
    TsExportsMapClosed {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
        /// Promote "missing exports" from WARN to FAIL.
        #[arg(long)]
        strict: bool,
    },
    /// Rust hardcoded-secrets scan (HYGIENE_PATTERNS consumer).
    RustNoHardcodedSecrets {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Rust PII-in-logs scan (CATEGORY_B vocabulary).
    RustNoPiiInLogs {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Rust secrets-in-logs scan (CATEGORY_A identifier vocabulary).
    RustNoSecretsInLogs {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Rust `#[instrument]` allowlist discipline (skip_all not skip(...)).
    RustInstrumentSkipAll {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// API route pattern check (versioned /api/v{N}/ + unversioned ops).
    ApiVersionCheck {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Knowledge-index validation: stale pointers, ADR refs, size cap.
    KnowledgeIndex {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Histogram-buckets co-location: `histogram!()` ↔ `Matcher::Prefix()`.
    HistogramBuckets {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Counter zero-init coverage: every catalogued enumerable `*_total` counter
    /// is present-at-zero from startup (ADR-0036 story-1 counter-visibility fix).
    CounterZeroInit {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Metric test-coverage check (ADR-0032).
    MetricCoverage {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// TODO tracking discipline (single canonical TODO.md + pointer-only deferrals).
    TodoTracking {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Env-config consistency between Rust config.rs and K8s manifests.
    EnvConfig {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Kustomize infrastructure validation (R-15..R-20), plus generated-ConfigMap
    /// annotation size and Grafana dashboard sidecar-label checks.
    Kustomize {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// MH slot model (ADR-0039 §7, R-31): no MH workload in the environment-root
    /// apply set, and no drift between the slot table (ports.rs), the
    /// kind-configs, the per-slot ConfigMaps and GC's MH allowlists.
    MhSlotModel {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Force-delete ban (ADR-0039 §9, R-28): no pod deletion with `--force`
    /// (zero grace) in infra/, scripts/, crates/env-tests/ or packages/*/e2e.
    ForceDeleteBan {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Test-coverage quick-check (warning-only; --full mode deferred to Wave 3).
    TestCoverage {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Test-registration: `#[path]` discovery in `crates/*/tests/*_tests.rs`.
    TestRegistration {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Layer-7 suites (env-tests + browser e2e) must not wait on or assert the
    /// value of a counter or state gauge; presence and catalog uses are
    /// allow-listed, config gauges come from the metric catalog.
    EnvTestMetricReads {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Test-rigidity: env-tests escape-clause detection (6 checks).
    TestRigidity {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// GSA enumeration sync across 5 mirrors (ADR-0024 §6.8 item #2).
    GsaSync {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
    /// Cross-Boundary Classification (Layer B): GSA-not-Mechanical + Owner-in-manifest.
    CrossBoundaryClassification {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
        /// Explicit `docs/devloop-outputs/.../main.md` to check (Gate 1 mode).
        /// Default: scan modified main.md files via diff (Gate 2 mode).
        #[arg(long)]
        main_md: Option<PathBuf>,
    },
    /// Cross-Boundary Scope (Layer A): plan-vs-diff drift detection with
    /// row-level user-story exemption (Wave-2 tightening #1).
    CrossBoundaryScope {
        /// Repository root for path resolution.
        #[arg(long)]
        root: PathBuf,
        /// Emit single-line `EXPLAIN:` records per finding (ADR §7).
        #[arg(long)]
        explain: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Print the full error chain to stderr for human triage; emit the
            // single-line STATUS=FAIL to stdout for wrapper parsing.
            eprintln!("{e:#}");
            emit_fail(reason_token(&e));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::CiteNoLineNumbers { root, explain } => {
            cite_extract::run_no_line_numbers(&root, explain)
        }
        Command::CiteSymbolResolves { root, explain } => {
            cite_extract::run_symbol_resolves(&root, explain)
        }
        Command::AlertRulesPolicy { root, explain } => alert_rules::run(&root, explain),
        Command::DashboardPanels { root, explain } => dashboard_panels::run(&root, explain),
        Command::NoInsecureBrowserFlags { root, explain } => {
            no_insecure_browser_flags::run(&root, explain)
        }
        Command::ProtoNoAny { root, explain } => proto_no_any::run(&root, explain),
        Command::InternalProtoNoKeyMaterial { root, explain } => {
            internal_proto_no_key_material::run(&root, explain)
        }
        Command::ProtoPerKindFields { root, explain } => proto_per_kind_fields::run(&root, explain),
        Command::ReleaseBuildProfile { root, explain } => {
            release_build_profile::run(&root, explain)
        }
        Command::DockerContext { root, explain } => docker_context::run(&root, explain),
        Command::BinLibSingleCompile { root, explain } => {
            bin_lib_single_compile::run(&root, explain)
        }
        Command::ToolBinPaths { root, explain } => tool_bin_paths::run(&root, explain),
        Command::ServiceDepExclusion { root, explain } => {
            service_dep_exclusion::run(&root, explain)
        }
        Command::ResolvedFeatures { root, explain } => resolved_features::run(&root, explain),
        Command::WorkspaceDeps { root, explain } => workspace_deps::run(&root, explain),
        Command::VendorPatches {
            root,
            explain,
            list,
            upstream_meta,
            pristine_digest,
            vendored,
            attributed_lock,
            packages,
        } => {
            // clap enforces at most one mode (group `vendor_mode`) and that
            // `--vendored` only accompanies the modes that take it.
            if list {
                vendor_patches::run_list(&root)
            } else if packages {
                vendor_patches::run_packages(&root)
            } else if let (true, Some(v)) = (upstream_meta, vendored.as_deref()) {
                vendor_patches::run_upstream_meta(&root, v)
            } else if let (Some(dir), Some(v)) = (pristine_digest, vendored.as_deref()) {
                vendor_patches::run_pristine_digest(&root, &vendor_patches::resolve(&root, &dir), v)
            } else if let Some(out) = attributed_lock {
                vendor_patches::run_attributed_lock(&root, &out)
            } else {
                vendor_patches::run(&root, explain)
            }
        }
        Command::MediaTelemetryDeny { root, explain } => media_telemetry_deny::run(&root, explain),
        Command::MetricLabels { root, explain } => metric_labels::run(&root, explain),
        Command::ApplicationMetrics { root, explain } => application_metrics::run(&root, explain),
        Command::InfrastructureMetrics { root, explain } => {
            infrastructure_metrics::run(&root, explain)
        }
        Command::PlaintextLinks {
            root,
            explain,
            list,
        } => {
            if list {
                plaintext_links::list(&root)
            } else {
                plaintext_links::run(&root, explain)
            }
        }
        Command::GrafanaDatasources { root, explain } => grafana_datasources::run(&root, explain),
        Command::ClientMetricsExport { root, explain } => {
            client_metrics_export::run(&root, explain)
        }
        Command::TsNoSecrets { root, explain } => ts_secrets::run(&root, explain),
        Command::TsNoPiiInLogs { root, explain } => ts_pii::run(&root, explain),
        Command::TsNoRetainedCredentials { root, explain } => {
            ts_retained_credentials::run(&root, explain)
        }
        Command::TsNoTestRemoval { root, explain } => ts_test_removal::run(&root, explain),
        Command::TsNameGuardDtClient { root, explain } => ts_metric_naming::run(&root, explain),
        Command::TsNoDevTrustPathInProdBundle { root, explain } => {
            ts_dev_trust::run(&root, explain)
        }
        Command::TsExportsMapClosed {
            root,
            explain,
            strict,
        } => {
            // `--strict` flag wins over the env var. When neither is set,
            // default to the env-var semantics (literal-`"1"` only).
            let effective_strict = strict
                || std::env::var("STRICT_EXPORTS_MAP")
                    .map(|v| v == "1")
                    .unwrap_or(false);
            ts_exports_map::run_with_strict(&root, explain, effective_strict)
        }
        Command::RustNoHardcodedSecrets { root, explain } => rust_secrets::run(&root, explain),
        Command::RustNoPiiInLogs { root, explain } => rust_pii::run(&root, explain),
        Command::RustNoSecretsInLogs { root, explain } => rust_log_secrets::run(&root, explain),
        Command::RustInstrumentSkipAll { root, explain } => {
            instrument_skip_all::run(&root, explain)
        }
        Command::ApiVersionCheck { root, explain } => api_version::run(&root, explain),
        Command::KnowledgeIndex { root, explain } => knowledge_index::run(&root, explain),
        Command::HistogramBuckets { root, explain } => histogram_buckets::run(&root, explain),
        Command::CounterZeroInit { root, explain } => counter_zero_init::run(&root, explain),
        Command::MetricCoverage { root, explain } => metric_coverage::run(&root, explain),
        Command::TodoTracking { root, explain } => todo_tracking::run(&root, explain),
        Command::EnvConfig { root, explain } => env_config::run(&root, explain),
        Command::Kustomize { root, explain } => kustomize::run(&root, explain),
        Command::MhSlotModel { root, explain } => mh_slot_model::run(&root, explain),
        Command::ForceDeleteBan { root, explain } => force_delete_ban::run(&root, explain),
        Command::TestCoverage { root, explain } => test_coverage::run(&root, explain),
        Command::TestRegistration { root, explain } => test_registration::run(&root, explain),
        Command::EnvTestMetricReads { root, explain } => env_test_metric_reads::run(&root, explain),
        Command::TestRigidity { root, explain } => test_rigidity::run(&root, explain),
        Command::GsaSync { root, explain } => gsa_sync::run(&root, explain),
        Command::CrossBoundaryClassification {
            root,
            explain,
            main_md,
        } => cross_boundary_classification::run_with_arg(&root, explain, main_md.as_deref()),
        Command::CrossBoundaryScope { root, explain } => cross_boundary_scope::run(&root, explain),
    }
}
