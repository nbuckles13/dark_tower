//! dt-guard library — pure logic re-exported for binary + integration tests.
//!
//! Per ADR-0034 §1: `lib.rs` re-exports policy modules; `main.rs` is pure clap
//! dispatch + STATUS emission with no business logic. Modules organize by
//! policy + shared kernel:
//!
//! * [`common`] — STATUS emission, error helpers, duration parsing, path-safety
//!   gate (canonical home for `resolve_cited_path`; consumed by `cite_extract`
//!   AND `alert_rules` per ADR §5/§8).
//! * [`ignore`] — canonical `LAZY_REASON_RE` + `IGNORE_MARKER_RE` (hash + html
//!   flavors). Per ADR §6: single home for the lazy-reason vocabulary across
//!   cite-extract, alert-rules, metric-labels.
//! * [`secret_patterns`] — canonical `HYGIENE_PATTERNS` (Wave 2 reuse hook).
//! * [`metric_macros`] — canonical home for the `counter!`/`gauge!`/`histogram!`
//!   family per ADR §1 (Wave 2 reuse hook — `application_metrics`,
//!   `metric_labels`, `infrastructure_metrics`).
//! * [`cite_extract`] — doc-citation extraction + resolution (ADR §4-5).

pub mod alert_rules;
pub mod api_version;
pub mod application_metrics;
pub mod bin_lib_single_compile;
pub mod cite_extract;
pub mod client_metrics_export;
pub mod common;
pub mod counter_zero_init;
pub mod cross_boundary_classification;
pub mod cross_boundary_scope;
pub mod dashboard_panels;
pub mod docker_context;
pub mod env_config;
pub mod env_test_metric_reads;
pub mod force_delete_ban;
pub mod grafana_datasources;
pub mod gsa_sync;
pub mod histogram_buckets;
pub mod ignore;
pub mod infrastructure_metrics;
pub mod instrument_skip_all;
pub mod internal_proto_no_key_material;
pub mod knowledge_index;
pub mod kustomize;
pub mod kustomize_configmaps;
pub mod kustomize_content_addressing;
pub mod kustomize_mh_template;
pub mod kustomize_resource_field_refs;
pub mod kustomize_tools;
pub mod media_telemetry_deny;
pub mod metric_coverage;
pub mod metric_labels;
pub mod metric_macros;
pub mod mh_slot_model;
pub mod no_insecure_browser_flags;
pub mod plaintext_links;
pub mod proto_no_any;
pub mod proto_per_kind_fields;
pub mod release_build_profile;
pub mod resolved_features;
pub mod rust_log_secrets;
pub mod rust_pii;
pub mod rust_secrets;
pub mod secret_patterns;
pub mod service_dep_exclusion;
pub mod telemetry_macros;
pub mod test_coverage;
pub mod test_registration;
pub mod test_rigidity;
pub mod todo_tracking;
pub mod tool_bin_paths;
pub mod ts_dev_trust;
pub mod ts_exports_map;
pub mod ts_metric_naming;
pub mod ts_pii;
pub mod ts_retained_credentials;
pub mod ts_secrets;
pub mod ts_test_removal;
pub mod vendor_patches;
pub mod workspace_deps;
