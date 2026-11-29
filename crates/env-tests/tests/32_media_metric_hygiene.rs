//! ADR-0036 §11 metric hygiene, asserted against the REAL scrape.
//!
//! The *applies* half of the control whose *fires* half lives in
//! `env_tests::fixtures::metric_hygiene`'s unit fixtures. A bad label cannot be
//! planted on a live cluster, so the two halves are split: the kernel's FIRE
//! fixtures run in the always-on Rust lane, and this feeds real stored series
//! into that same kernel.
//!
//! # Read this before reading a green
//!
//! **A scrape sees only series that were emitted.** A meeting-labelled metric on
//! a rare or error-only path is invisible to this suite, and so is any metric
//! from a pod that was not up. This control's own "does it apply" answer is
//! therefore bounded, and it is stated here so a green is never read as more
//! than it supports. It is complemented, not replaced, by
//! `PII_PREFIX_DENYLIST` at the Rust source level — which is itself bypassable
//! by `# pii-safe:` and blind to trailing compounds.
//!
//! # What this adds over the source guard
//!
//! Containment rather than `starts_with`. `PII_PREFIX_DENYLIST` cannot see a
//! TRAILING compound (`x_meeting_id`), and `docs/observability/label-taxonomy.md`
//! marks that case `[reviewer-only]` for exactly that reason. This closes it at
//! the artifact. **Do not read that as this suite being redundant with the
//! guard, or as the guard being redundant with this** — they are stronger on
//! different axes, and this one is narrow on the overclaim axis (scraped Rust
//! service metric labels only; not dashboards, not docs, not log fields).
//!
//! # MH is type-blind (ADR-0036 §7; story 3 R-29)
//!
//! `check_series` also carries `Rule::KindLabelOnMh`: no `mh_*` series may carry
//! `media_kind`. Its FIRES half is the kernel fixtures
//! (`mh_media_kind_fires_on_*`); this live fetch is its APPLIES half, and the MH
//! anchor plus the eager-admission presence checks below are its positive
//! control (they prove `mh_*` series are in the inspected set, each with its own
//! `TRIAGE_SCRAPE` failure, distinct from the content failure). Residual, stated:
//! no live `mh_*` series carries `media_kind` today, so this leg is a regression
//! net, not a demonstrated fire. There is no source-level counterpart yet
//! (`docs/TODO.md` §Guard Coverage Gaps).
//!
//! # MH gates, MC is recorded — do NOT "fix" this into symmetry
//!
//! `resolve_media_handles()` runs unconditionally at MH startup and resolves the
//! full label cross-product, so every `mh_media_*` series exists at zero on any
//! running MH pod with no media flowing. Absence there is a genuine fault and is
//! gated.
//!
//! MOST of MC's media metrics are created lazily on first emission
//! (`init_metrics_recorder()` sets histogram buckets only), so on an idle cluster
//! their absence is the EXPECTED state. MC is therefore in the absence selector
//! but **not** in the presence anchor. The exceptions are explicit and gated by
//! name in `STORY_3_EAGER_MC_SERIES`: MC's boot gauge and the outcome counters
//! `zero_initialize_counters()` registers at boot. An MC-shaped presence gate would red on
//! every idle run and be muted within weeks — which is how a control dies, and
//! is the failure mode this whole suite exists to demonstrate against. The
//! asymmetry is deliberate. It is stated here and in the runbook because it
//! reads as an oversight.
//!
//! # MC's per-kind families: presence and label shape, no join
//!
//! `mc_media_slot_states_total` and `mc_media_send_targets_total` are
//! zero-initialised at MC boot for every served kind
//! (`crates/mc-service/src/observability/metrics.rs::zero_initialize_counters`,
//! pinned by that module's `zero_init_renders_counters_present_at_zero`), so
//! their series exist with no meeting. This file checks, over the one fetch,
//! that each family is present for every `media_kind` at `content_kind="main"`
//! and that no series of either lacks a kind key or carries a value outside
//! the closed sets ([`MC_KIND_SPLIT_SERIES`]). No value is read and nothing is
//! waited on: that a join moves the right kind's series is the in-process
//! proof (same module, `record_slot_state_carries_the_kind` and
//! `record_send_targets_is_per_kind`).
//!
//! Edge-sum (concurrent Σ P×(N+M)): 0

#![cfg(feature = "observability")]

use env_tests::cluster::ClusterConnection;
use env_tests::eventual::{assert_eventually, ConsistencyCategory};
use env_tests::fixtures::client_probe::{
    marker_series, probe_point, probe_request, CLIENT_PROBE_METRIC, MARKER_KEY, PROTOBUF_CT,
};
use env_tests::fixtures::gc_client::GcClient;
use env_tests::fixtures::metric_hygiene::{
    self, check_series, scrape_reachable_client_series, service_jobs_with_metric_relabeling,
    Series, CONTENT_KIND_KEY, CONTENT_KIND_MAIN, CONTENT_KIND_VALUES, MEDIA_KIND_KEY,
    MEDIA_KIND_VALUES, STORY_3_EAGER_MC_SERIES, STORY_3_EAGER_MH_SERIES,
};
use env_tests::fixtures::{AuthClient, PrometheusClient};

/// Rust service jobs. Deliberately ALL four, not just the media pair: R1 is
/// "no meeting identifier on any metric anywhere in this design", and narrowing
/// to media metrics would leave the broader rule unasserted.
/// `otel-collector` IS INCLUDED, and it is the whole reason R1 has anything to
/// say about client series. With `honor_labels: false` the browser `dt_client_*`
/// series arrive under `job="otel-collector"`, so a selector listing only the
/// four Rust services would never see them — the absence checks would keep
/// passing while examining an empty set, which is a control that has been
/// blinded rather than satisfied.
///
/// NOT `otel-collector-telemetry`: that job carries the collector's own
/// `otelcol_*` counters, which are neither client nor service application
/// metrics and are not what these rules are about.
const JOBS: &str = "ac-service|gc-service|mc-service|mh-service|otel-collector";

/// MH's egress-admission series, all eagerly present from process start.
const MH_EAGER_ADMISSION_SERIES: &[&str] = &[
    "mh_media_stream_admission_total",
    "mh_media_stream_admission_rejection_ratio",
    "mh_media_stream_admission_rejection_ratio_threshold",
    "mh_media_egress_budget_bytes_per_second",
    "mh_media_egress_stream_ceiling",
    "mh_media_egress_stream_ceiling_recommended_min",
    "mh_media_egress_edges",
];

/// MC's two families split by kind (story 3 R-29), zero-initialised at MC boot
/// for every served kind — see the header section on them.
const MC_KIND_SPLIT_SERIES: &[&str] =
    &["mc_media_slot_states_total", "mc_media_send_targets_total"];

/// The presence anchor. Eagerly registered at MH startup, so its absence means
/// MH is not up, not scraped, or its registration path broke.
const MH_ANCHOR_METRIC: &str = "mh_media_frames_forwarded_total";

/// Distinct triage strings. **Keyed by the runbook §8 rows** — if either side is
/// reworded the row silently stops matching, which is the extraction-vacuity
/// failure with a human as the extractor. The constants are named here and the
/// §8 rows name the constants, so a reworder meets the obligation from whichever
/// side they arrive at.
const TRIAGE_SCRAPE: &str = "Triage MH scrape/metric-registration";
const TRIAGE_VIOLATION: &str = "Triage metric-label policy violation";
const TRIAGE_RELABEL: &str = "Triage Prometheus relabel configuration";
/// The client leg's own marked probe series never came back from Prometheus:
/// the GC -> collector -> scrape path did not deliver a client series this
/// run, so the leg has nothing to inspect. An environment/pipeline fault, not
/// a label-policy violation. Keyed by its own runbook §8 row.
const TRIAGE_CLIENT_PROBE: &str = "Triage client-series pipeline (own probe not stored)";
/// A series of [`MC_KIND_SPLIT_SERIES`] without a kind key, or with a value
/// outside the closed sets.
const TRIAGE_KIND_DOMAIN: &str = "mc-media-kind-label-domain";

async fn cluster() -> ClusterConnection {
    ClusterConnection::new()
        .await
        .expect("Failed to connect to cluster - ensure port-forwards are running")
}

/// Fetch every series for the Rust service jobs, ONCE.
///
/// **One fetch, both assertions — this is structural, not tidiness.** If the
/// anchor and the absence assertion were separate queries, a typo, a wrong job
/// name or a non-matching selector would leave the anchor passing (it queries
/// the MH family by name) while the absence assertion inspected zero series and
/// reported clean: a green suite with a satisfied precondition and no input.
/// Fetching once and asserting both over the same `Vec` makes the anchor
/// *guarantee* the predicate had input, because there is only one input.
///
/// **That argument lives HERE, at the call site, and not on the kernel
/// function.** `metric_hygiene::fetch_all_series` returns a `Vec` and cannot make
/// any caller use one fetch for two assertions; stating the guarantee there would
/// read as though it held for everyone, while a caller fetching twice made it hold
/// nowhere. `30_observability.rs` makes the same argument separately, for its own
/// assertion pair — two call sites, two facts, not one duplicated fact.
///
/// The mechanics (response → `Vec<Series>`, and the loud refusal of a series with
/// no `__name__`) were hoisted to `crates/env-tests/src/fixtures/metric_hygiene.rs`
/// so they run in the always-on Rust lane. They previously sat in this file, which
/// `cargo test` cannot reach — the same root cause as the escaped-JSON relabel bug
/// documented below, and the reason a `"<unnamed>"` fallback survived here
/// undetected while silently defeating the anchor assertion.
async fn fetch_all_series(client: &PrometheusClient) -> Vec<Series> {
    metric_hygiene::fetch_all_series(client, &format!(r#"{{job=~"{JOBS}"}}"#), TRIAGE_SCRAPE).await
}

#[tokio::test]
async fn media_metric_labels_carry_no_meeting_identifier_and_no_overclaim() {
    let cluster = cluster().await;
    let client = PrometheusClient::new(&cluster.prometheus_base_url);

    // Scrape lag is real; the anchor is polled through the established category
    // rather than a hand-rolled sleep. ADR-0028 zero-retry is about test logic,
    // not infrastructure convergence.
    assert_eventually(ConsistencyCategory::MetricsScrape, || {
        let client = PrometheusClient::new(&cluster.prometheus_base_url);
        async move {
            client
                .query_promql(&format!("count({MH_ANCHOR_METRIC})"))
                .await
                .ok()
                .filter(|r| !r.data.result.is_empty())
                .is_some()
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{TRIAGE_SCRAPE}: `{MH_ANCHOR_METRIC}` is absent from Prometheus. \
             MH resolves the full media metric label cross-product unconditionally \
             at startup, so those series exist at zero on any running MH pod with \
             no media flowing. Absence means MH is not up, not scraped, or its \
             metric registration path is broken — investigate the pod and the \
             scrape target. DO NOT satisfy this check by deleting it: without the \
             anchor every assertion below passes vacuously."
        )
    });

    let series = fetch_all_series(&client).await;

    // Non-vacuity, over the SAME set the predicate will see.
    assert!(
        !series.is_empty(),
        "{TRIAGE_SCRAPE}: the scrape returned zero series for jobs `{JOBS}`. \
         The absence assertions below would pass having inspected nothing."
    );
    assert!(
        series.iter().any(|s| s.name == MH_ANCHOR_METRIC),
        "{TRIAGE_SCRAPE}: `{MH_ANCHOR_METRIC}` was not in the fetched series set \
         even though the anchor query found it — the job selector `{JOBS}` does \
         not cover the MH job, so this suite is inspecting the wrong surface."
    );

    // The egress-admission series (story 2 task 8) are ALSO eagerly
    // registered at MH startup — the counter's outcomes are zero-initialised,
    // the static gauges are published right after the recorder installs, and
    // the ratio and installed-streams gauges are published when the session
    // actor is built. So they are gated exactly like the anchor: absent is a
    // fault (a publish that ran before the recorder, or a lazy regression),
    // never "zero". Listed so the §11 label checks below demonstrably inspect
    // them rather than passing over their absence.
    for name in MH_EAGER_ADMISSION_SERIES {
        assert!(
            series.iter().any(|s| s.name == *name),
            "{TRIAGE_SCRAPE}: `{name}` is absent from the scrape. It is published \
             eagerly at MH startup (story 2 task 8), so absence means the publish \
             path regressed to lazy or ran before the metrics recorder was installed."
        );
    }

    // Story 3 (OBS-B): every eager story-3 series, so the identity,
    // `key_custody` and MH-type-blind checks demonstrably inspect them rather
    // than passing over their absence. One shared list with env-test 33.
    for name in STORY_3_EAGER_MH_SERIES
        .iter()
        .chain(STORY_3_EAGER_MC_SERIES)
    {
        assert!(
            series.iter().any(|s| s.name == *name),
            "{TRIAGE_SCRAPE}: `{name}` is absent from the scrape. It is registered at \
             service startup (MH resolve_media_handles / publish_stream_limits, MC boot gauge \
             or zero_initialize_counters), so absence means its registration regressed to \
             lazy, ran before the recorder, or the pod is not scraped."
        );
    }

    // MC is RECORDED, not gated. Its media metrics are lazily created, so
    // absence on an idle cluster is expected and must never fail the run.
    let mc_media_present = series.iter().any(|s| s.name.starts_with("mc_media_"));
    let mh_series = series
        .iter()
        .filter(|s| s.name.starts_with(metric_hygiene::MH_SERIES_PREFIX))
        .count();
    eprintln!(
        "metric-hygiene: inspected {} series across jobs [{JOBS}]; \
         mc_media_* present: {mc_media_present}; mh_* series checked for media_kind: {mh_series}",
        series.len()
    );

    // Non-empty precondition of `Rule::KindLabelsSplit` (all or none): MC
    // zero-initialises its per-kind families at boot (STORY_3_EAGER_MC_SERIES
    // above), so at least one stored series carries BOTH kind keys. Zero would
    // make "no split" vacuous; that is a scrape/registration problem, not a
    // label-policy violation, so it reports under the scrape token.
    let kind_labelled = metric_hygiene::kind_labelled_series_count(&series);
    assert!(
        kind_labelled > 0,
        "{TRIAGE_SCRAPE}: no scraped series carries both `{}` and `{}`, so the all-or-none \
         kind-label rule observed nothing. MC's zero-initialised per-kind families carry both; \
         their absence means the MC pod is not scraped or its labels regressed.",
        metric_hygiene::MEDIA_KIND_KEY,
        metric_hygiene::CONTENT_KIND_KEY
    );

    // MC's per-kind families: present for every media kind (so the shape check
    // has input), then every series of them inside the closed label domain.
    for name in MC_KIND_SPLIT_SERIES {
        for kind in MEDIA_KIND_VALUES {
            assert!(
                series.iter().any(|s| s.name == *name
                    && s.labels.get(MEDIA_KIND_KEY).map(String::as_str) == Some(kind)
                    && s.labels.get(CONTENT_KIND_KEY).map(String::as_str)
                        == Some(CONTENT_KIND_MAIN)),
                "{TRIAGE_SCRAPE}: no `{name}{{{MEDIA_KIND_KEY}=\"{kind}\",{CONTENT_KIND_KEY}=\"{CONTENT_KIND_MAIN}\"}}` \
                 series in the scrape. MC registers it at zero at boot \
                 (zero_initialize_counters), so absence means MC no longer labels {name} by \
                 kind, its zero-initialisation regressed, or the MC pod is not scraped."
            );
        }
    }
    let outside_domain: Vec<&Series> = series
        .iter()
        .filter(|s| MC_KIND_SPLIT_SERIES.contains(&s.name.as_str()))
        .filter(|s| {
            !s.labels
                .get(MEDIA_KIND_KEY)
                .is_some_and(|v| MEDIA_KIND_VALUES.contains(&v.as_str()))
                || !s
                    .labels
                    .get(CONTENT_KIND_KEY)
                    .is_some_and(|v| CONTENT_KIND_VALUES.contains(&v.as_str()))
        })
        .collect();
    assert!(
        outside_domain.is_empty(),
        "{TRIAGE_KIND_DOMAIN}: {} series of {MC_KIND_SPLIT_SERIES:?} lack {MEDIA_KIND_KEY} / \
         {CONTENT_KIND_KEY} or carry a value outside {MEDIA_KIND_VALUES:?} / \
         {CONTENT_KIND_VALUES:?}: {outside_domain:?}",
        outside_domain.len()
    );

    let violations = check_series(&series);
    assert!(
        violations.is_empty(),
        "{TRIAGE_VIOLATION}: {} ADR-0036 §11 / §7 violation(s) in scraped metrics.\n{}\n\n\
         This is a POLICY violation, not a test defect — the assertion has no \
         carve-outs by design, so there is no legitimate series it can red on. \
         Fix the METRIC, never the assertion: remove the label from the emitting \
         `metrics.rs`, or change its value.\n\n\
         Two named non-fixes. (1) Do NOT add a grandfather allowlist: ADR-0036 \
         §11's grandfathered set is the client SDK's ADR-0028 join-flow metrics, \
         which cannot reach a Prometheus scrape at all — the OTel collector has \
         only a `debug` exporter and there is no otel-collector scrape job — so \
         over these four jobs the exception has ZERO members and an allowlist \
         would be dead on the day it was written. (2) Do NOT narrow the job \
         selector: if a carve-out seems necessary, the real diagnosis is that the \
         selector was widened past the Rust services.",
        violations.len(),
        violations
            .iter()
            .map(|v| format!("  - [{:?}] {} :: {}", v.rule, v.series, v.detail))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The client-series leg of R1, now that client metrics ARE scrape-reachable.
///
/// # This test replaced a premise pin that this very change would have blinded
///
/// It used to assert that `dt_client_*` was NOT scrape-reachable, and instructed
/// a future reader to extend the suite if that ever changed. That change is
/// this one. Left as written it would not have failed and prompted the
/// extension — it would have kept passing, because the old job selector listed
/// only the four Rust services while client series arrive under
/// `job="otel-collector"`. A control whose subject moves out of its selector
/// reports clean forever, having observed nothing.
///
/// # Why the §11 exception still has zero members — for a NEW reason
///
/// The old reasoning was structural non-reachability: the collector had one
/// `debug` exporter and nothing scraped it. Both facts are now false. The
/// conclusion survives on a better premise: the collector's metric-name
/// allowlist EXCLUDES all five grandfathered join-flow metrics
/// (`infra/services/otel-collector/collector.yaml`), so no
/// `meeting_id_hash`-carrying series is exported at all. Had we instead exported
/// them and stripped the hash, this empty allowlist would have had to become a
/// real carve-out — which is an independent reason the name list is curated the
/// way it is.
///
/// # Not vacuous: the test brings its own client series
///
/// On an idle cluster no browser has emitted within the collector's
/// `metric_expiration`, so there may be no browser series at all. This leg
/// does not depend on one, and it reads no scrape-health series (`up` is a
/// state value; the metric-value rule in `crates/env-tests/README.md`). It
/// POSTS one point of the exported probe gauge through GC's telemetry proxy
/// as a user of its own, under a per-run marker
/// (`env_tests::fixtures::client_probe`, the mechanism
/// `31_gc_telemetry.rs` proves round-trips), and waits for THAT marked series
/// to come back from Prometheus. Its arrival is the positive control: the
/// whole GC -> collector -> scrape path delivered a client series this run.
/// A probe that never arrives fails with its own triage string
/// (`TRIAGE_CLIENT_PROBE`), distinct from a policy violation.
///
/// The rules then run over every client series in ONE fetch, and that fetch
/// must contain the test's own marked series, so the predicate demonstrably
/// had client input. Whatever a browser emitted recently is inspected too.
///
/// The proof that `keep_keys` actually DROPS `meeting_id_hash` from a series
/// that carried it is not this leg (the probe never carries one): it is the
/// client-owned browser read-back, which asserts presence AND absence in the
/// same fetch.
#[tokio::test]
async fn client_series_carry_no_meeting_identifier() {
    let cluster = cluster().await;
    let client = PrometheusClient::new(&cluster.prometheus_base_url);

    // POSITIVE CONTROL FIRST: this test's own client series, posted as its own
    // user and selected by a marker nothing else can write.
    let marker = format!(
        "et32-hygiene-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let token = AuthClient::new(&cluster.ac_base_url)
        .register_owned_user("Metric Hygiene Probe")
        .await
        .token;
    let posted = GcClient::new(&cluster.gc_base_url)
        .raw_ingest_telemetry(
            "metrics",
            Some(&token),
            Some(PROTOBUF_CT),
            probe_request(None, vec![probe_point(&marker, vec![])]),
        )
        .await
        .unwrap_or_else(|e| panic!("{TRIAGE_CLIENT_PROBE}: the telemetry POST to GC failed: {e}"));
    assert_eq!(
        posted.status().as_u16(),
        202,
        "{TRIAGE_CLIENT_PROBE}: GC answered the probe POST with {} instead of 202. A 202 is \
         returned only after GC forwarded the bytes and the collector accepted them, so a 502 \
         is the GC -> collector forward (collector down or unreachable). This is an \
         environment failure, not a policy violation.",
        posted.status()
    );
    marker_series(&cluster, std::slice::from_ref(&marker), TRIAGE_CLIENT_PROBE).await;

    let series = fetch_all_series(&client).await;
    // One home for "what counts as a client series" — the same predicate the
    // fixture's own unit tests exercise, rather than a second inline prefix test.
    let client_names = scrape_reachable_client_series(&series);
    let owned: Vec<Series> = series
        .iter()
        .filter(|s| client_names.contains(&s.name))
        .cloned()
        .collect();

    // One fetch, both assertions: the set the rules run over must hold this
    // test's own marked series, or the rules ran over a different (possibly
    // empty) set than the one the control proved.
    assert!(
        owned
            .iter()
            .any(|s| s.name == CLIENT_PROBE_METRIC && s.labels.get(MARKER_KEY) == Some(&marker)),
        "{TRIAGE_CLIENT_PROBE}: this test's own `{CLIENT_PROBE_METRIC}{{{MARKER_KEY}=\"{marker}\"}}` \
         was returned by its own selector but is not in the fetch for jobs `{JOBS}` ({} client \
         series fetched). The job selector no longer covers the job client series arrive \
         under, so the hygiene rules would inspect nothing.",
        owned.len()
    );

    let violations = check_series(&owned);
    assert!(
        violations.is_empty(),
        "{TRIAGE_VIOLATION}: client series reached Prometheus carrying a meeting \
         identifier or an overclaim token:\n{}\n\n\
         The metrics-path `keep_keys` in \
         `infra/services/otel-collector/collector.yaml` is the control that should \
         have prevented this — check it before looking anywhere else.",
        violations
            .iter()
            .map(|v| format!("  - [{:?}] {} :: {}", v.rule, v.series, v.detail))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The PromQL view's own premise, checked rather than commented.
///
/// Evaluating stored series equals evaluating what the pod emits ONLY because
/// nothing strips labels between scrape and storage. That holds today — zero
/// `metric_relabel_configs` in `infra/kubernetes/observability/prometheus.yml`,
/// the file that carries `scrape_configs` (`prometheus-config.yaml` beside it is
/// only the Deployment/RBAC and has NO scrape configuration, so finding nothing
/// there proves nothing — if the file you are checking has no `scrape_configs`,
/// you are in the wrong file) — but it is a
/// configuration fact, not a property. If one is ever added, this suite goes
/// blind to a label the pod still emits and narrows silently while staying
/// green, which is the exact failure class this task is about.
///
/// Scoped to `metric_relabel_configs` DELIBERATELY. The service jobs do carry
/// `relabel_configs`, but those are `keep`-only target *discovery*, not sample
/// rewriting. `metric_relabel_configs` is the mechanism that could silently HIDE
/// a violation by dropping or replacing a label before storage; a
/// `relabel_configs` addition would surface as a new label this suite CATCHES.
/// Widening this to `relabel_configs` would add noise and close nothing.
#[tokio::test]
async fn no_metric_relabeling_narrows_this_suite_silently() {
    let cluster = cluster().await;
    let url = format!("{}/api/v1/status/config", cluster.prometheus_base_url);
    let body = cluster
        .http_client()
        .get(&url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{TRIAGE_RELABEL}: cannot read Prometheus config: {e}"))
        .text()
        .await
        .unwrap_or_else(|e| panic!("{TRIAGE_RELABEL}: cannot read Prometheus config body: {e}"));

    // The parse, the scoping and the vacuity guard all live in the KERNEL
    // (`service_jobs_with_metric_relabeling`), where they get FIRE fixtures in the
    // always-on Rust lane. This function only supplies real input and renders the
    // failure.
    //
    // That split is not tidiness — it is the fix for a dead control. An earlier
    // version scoped the jobs inline HERE, splitting the raw body on `- job_name:`
    // and calling `.lines()`. But `/api/v1/status/config` returns JSON with the
    // config as an ESCAPED string, so the body holds zero real newlines and every
    // job-name extraction returned the whole remainder of the config, matched
    // nothing, and passed on every possible input including a real violation.
    // It had no unit coverage precisely because it sat in this cluster-gated file,
    // which `cargo test` cannot reach (@observability).
    let offending_jobs = service_jobs_with_metric_relabeling(&body).unwrap_or_else(|e| {
        panic!(
            "{TRIAGE_RELABEL}: could not scan the Prometheus config for \
             `metric_relabel_configs`: {e:?}. This is a COULD-NOT-EVALUATE, not a \
             clean result — an empty offender list from a failed scan reads exactly \
             like a passing one, which is how the previous version of this check \
             passed on every input. Do NOT 'fix' it by treating the error as empty."
        )
    });

    assert!(
        offending_jobs.is_empty(),
        "{TRIAGE_RELABEL}: `metric_relabel_configs` is now applied to service \
         job(s) {offending_jobs:?}. This suite evaluates STORED series, so a \
         drop/replace applied before storage makes it blind to a label the pod \
         still emits — it would keep passing while covering less. Read the labels \
         AT THE POD for those jobs. Do NOT widen this suite's selector and do NOT \
         delete this assertion.\n\n\
         Scoped to the four Rust service jobs deliberately: a relabel on \
         `prometheus`, `kube-state-metrics`, `node-exporter` or `kubelet` is \
         ordinary cardinality management, does not affect this suite, and is NOT \
         what this assertion is about."
    );
}
