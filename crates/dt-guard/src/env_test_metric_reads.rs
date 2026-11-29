//! `env-test-metric-reads` subcommand — the Layer-7 suites must not WAIT on
//! or ASSERT the value of a shared Prometheus series.
//!
//! # The policy
//!
//! A counter is global: every concurrently running test moves the same
//! series, so a test that waits for one to change, or asserts its value or
//! delta, can pass or fail on another test's traffic. A STATE gauge
//! (occupancy, registered meetings, healthy handlers, `up`) is exactly as
//! global: other tests' meetings and handlers move it. A Layer-7 test asserts
//! only what its own clients and probes observe (`crates/env-tests/README.md`
//! §Metric-value rule). What stays legitimate:
//!
//! * the VALUE of a CONFIG gauge: a process publishing its own deployed
//!   setting, set once at startup and constant for the process lifetime. No
//!   test's traffic moves it. Which gauges these are is stated in ONE place,
//!   the metric catalog ([`CATALOG_DIR`]): a series whose `- **Type**:` line
//!   starts with [`CONFIG_GAUGE_TYPE`] (`Gauge (config`). The guard derives
//!   the set from there, and a reference to such a series needs no allow-list
//!   entry anywhere in the scan set;
//! * `presence` (an allow-list `kind`) — asking whether a series EXISTS and
//!   what labels it carries (zero-init presence, metric hygiene, a scrape
//!   anchor): another test's traffic cannot change the answer;
//! * `catalog` (an allow-list `kind`) — a whole file of metric NAMES or
//!   PromQL parsing that never queries.
//!
//! There is no allow-list kind for a value read: the only series whose value
//! may be read are the catalog's config gauges.
//!
//! # The mechanism
//!
//! A value cannot be read without first naming the series, so the guard
//! scans the string literals of the scan set (comments excluded) for
//! QUERY-SHAPED references to a series. Two families of name are recognised:
//!
//! * a COUNTER by its shape, whatever its prefix: `*_total`, or a histogram's
//!   `_bucket` / `_sum` / `_count`;
//! * any other series by the project's closed prefix list
//!   ([`CANONICAL_SERVICES`] and [`CLIENT_SERIES_PREFIX`]: `ac_`, `gc_`,
//!   `mc_`, `mh_`, `dt_client_`), plus Prometheus's own [`SCRAPE_HEALTH_SERIES`]
//!   (`up`). The prefix list is checked against the metric catalogs
//!   ([`CATALOG_DIR`]) on every run: a catalog file with no prefix here fails.
//!
//! A literal is query-shaped when it:
//!
//! * leads with a series as its first operand. A `*_total` counter leads
//!   bare (`foo_total`), parenthesised or signed (`(foo_total)`,
//!   `-foo_total`), or after a leading number and operator
//!   (`1 - (foo_total / bar_total)`). A histogram component, a prefixed
//!   series or `up` must be followed by PromQL punctuation (a matcher, a
//!   range, a closing paren, a comparison or a spaced operator), so
//!   `restart_count`, `token_bucket`, `mc_id` and `up` as identifiers, JSON
//!   keys or command words are not hits;
//! * IS a catalogued series name and nothing else (`"gc_mh_available"`): the
//!   name declared as a constant and interpolated into a query template
//!   elsewhere. Only names with a heading in [`CATALOG_DIR`] count, so
//!   `"mc_id"` stays a JSON key;
//! * applies a PromQL aggregation or function to a series anywhere in it
//!   (`sum by (instance) (foo_total{..})`, `count(mc_meetings_active)`,
//!   `label_replace(foo_total, ..)`), from the closed list
//!   [`PROMQL_CALLS`];
//! * leads with a PromQL call or a parenthesised PromQL operand
//!   (`max(up) * foo_total`, `(up == 1) * foo_total`); or
//! * contains a rate-family function (below).
//!
//! In a query-shaped literal EVERY series name outside a label position is
//! reported ([`SERIES_LITERAL_RULE_ID`]), so `foo_total / mc_meetings_active`
//! reports both and an allow-listed series cannot carry an unlisted one. A
//! report of a catalogued config gauge is then dropped (its value may be
//! read); every other one needs an allow-list entry.
//!
//! [`RATE_FUNCTION_RULE_ID`] — `rate(` / `irate(` / `increase(` / `delta(` /
//! `resets(` / `changes(` inside a literal. These exist only to read how a
//! value moved, so the function is reported whatever it is applied to (a
//! config gauge included), and only a whole-file `catalog` entry covers one.
//!
//! A series name in the MIDDLE of a literal that is not query-shaped is not
//! a hit: failure messages name the series an operator should look at, and
//! that is a hint, not a read.
//!
//! Every remaining hit must be covered by an entry in [`ALLOW_LIST_PATH`] — `file` +
//! `series` (exact, or `"*"` for a whole catalog file) + `kind` + a non-empty
//! `reason`. An entry that covers nothing (file gone, or no such hit left)
//! FAILS, so the list cannot rot into standing permission.
//!
//! # Known blind spots — review-only
//!
//! The guard closes the common shapes, not every shape. A reviewer still has
//! to catch:
//!
//! * a name or query assembled from pieces: concatenation
//!   (`"mc_joins" + "_total"`), `format!("{base}_total")`,
//!   `` `${base}_total` ``, or a series name passed as a format ARGUMENT
//!   into a query template whose own text names no series
//!   (`format!("sum({m})", m = NAME)` — `NAME`'s own literal is still a hit
//!   where it is declared, but only as that one name);
//! * a bare name literal of a non-counter series that has no catalog heading
//!   (a series of another system, or `"up"` on its own);
//! * a query that leads with a series outside the prefix list and mentions a
//!   project series later without a call around it
//!   (`node_load1 * on (instance) foo_total`);
//! * a series selected only through a matcher (`{__name__="foo_total"}`):
//!   label positions are stripped before names are collected;
//! * a `\`-newline continuation inside a TypeScript quoted string (Rust
//!   continuations are normalised);
//! * a query read from a file or built outside the scan set;
//! * what an allow-listed entry does: a `presence` or `catalog` entry is
//!   trusted not to compare the value;
//! * what the catalog says: a `Gauge (config` Type line is trusted to
//!   describe a gauge the service really sets once, from configuration, at
//!   startup. Marking a state gauge that way would let every test read it,
//!   so that line is `observability`'s to review against the service source.
//!
//! # Ownership
//!
//! Machinery (lexing, matchers, manifest schema, the walk) is
//! `infrastructure`. Policy content (the scan set, the rule vocabulary, the
//! allow-list entries and their reasons) is `test` + `observability`. See
//! `CLAUDE.md` §Specialists "Guard-crate ownership (interim)".

use crate::common::explain::{print_finding, Finding};
use crate::common::metric_catalog::CATALOG_HEAD_RE;
use crate::common::promql;
use crate::common::services::CANONICAL_SERVICES;
use crate::common::status::emit_ok;
use crate::common::ts_lex;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::Path;
use walkdir::WalkDir;

pub const SERIES_LITERAL_RULE_ID: &str = "metric_series_literal";
pub const RATE_FUNCTION_RULE_ID: &str = "metric_rate_function";
pub const STALE_ENTRY_RULE_ID: &str = "stale_allow_entry";

/// Reason-token prefix for every token this subcommand emits.
const TOKEN_PREFIX: &str = "env-test-metric-reads";

/// Allow-list location, beside the wrapper.
pub const ALLOW_LIST_PATH: &str = "scripts/guards/simple/env-test-metric-reads.yaml";

/// Where the rule is written down for test authors.
const RULE_DOC: &str = "crates/env-tests/README.md §Metric-value rule";

/// The metric catalogs: one file per service (`<prefix>-service.md`, prefix
/// from [`CANONICAL_SERVICES`]) plus [`CLIENT_CATALOG_STEM`]. Their `###`
/// headings are the names a bare-name literal is matched against, and their
/// file names are what the closed prefix list is checked against.
pub const CATALOG_DIR: &str = "docs/observability/metrics";

/// What the `- **Type**:` line of a CONFIG gauge starts with in the metric
/// catalogs: the single source of truth for "this series is a published
/// deployed setting, so a Layer-7 test may read its value". Anything after the
/// token is free wording (`Gauge (config; set once at startup)`).
pub const CONFIG_GAUGE_TYPE: &str = "Gauge (config";

/// The catalog line that carries a metric's type.
const TYPE_LINE_PREFIX: &str = "- **Type**:";

/// File stem of the client metric catalog, whose series carry
/// [`CLIENT_SERIES_PREFIX`].
const CLIENT_CATALOG_STEM: &str = "client";

/// Prefix (without the `_`) of every browser-SDK series.
pub const CLIENT_SERIES_PREFIX: &str = "dt_client";

/// Prometheus's own per-target scrape-health series. It has no prefix and no
/// catalog heading, and `up` is also an ordinary word (and an `mh.sh`
/// command), so it is a hit only with PromQL punctuation after it or inside
/// a literal that is already query-shaped.
pub const SCRAPE_HEALTH_SERIES: &str = "up";

/// The Layer-7 scan set: `(repo-relative directory, file extension)`.
/// Policy content — owner `test`.
pub const SCAN_ROOTS: &[(&str, &str)] = &[
    ("crates/env-tests/tests", "rs"),
    ("crates/env-tests/src", "rs"),
    ("packages/web-app/e2e", "ts"),
];

/// `series` value that covers every hit in a catalog file.
const WHOLE_FILE: &str = "*";

/// `series` recorded for a rate-function hit whose argument is not a literal
/// metric name (an interpolation). Only a whole-file entry can cover it.
const DYNAMIC_SERIES: &str = "<dynamic>";

/// A counter series name.
const TOTAL_NAME: &str = r"[a-z][a-z0-9_]*_total\b";

/// A histogram component series, which is counter-like. As a leading operand
/// or call argument it is matched only with [`HISTO_TAIL`] after it, so plain
/// identifiers and JSON keys (`restart_count`, `token_bucket`) are not hits.
const HISTO_NAME: &str = r"[a-z][a-z0-9_]*_(?:bucket|sum|count)\b";

/// PromQL punctuation that may follow a histogram series: a matcher, a
/// closing paren, a range, a spaced arithmetic operator or a comparison.
const HISTO_TAIL: &str = r"\s*(?:[{)\[]|[-+*/%^]\s|[=!]=|[<>])";

/// PromQL punctuation that may follow a leading project series or `up`:
/// [`HISTO_TAIL`], except that a matcher or range must touch the name. A
/// message may open with an identifier and a spaced format placeholder
/// (`mc_id {id} was refused`); a selector is written `mc_x{..}`.
const PROJECT_TAIL: &str = r"(?:[{\[]|\s*(?:\)|[-+*/%^]\s|[=!]=|[<>]))";

/// [`HISTO_TAIL`] plus a comma: what may follow [`SCRAPE_HEALTH_SERIES`] as a
/// call argument (`label_replace(up, ..)`), so `count(up to three)` in a
/// message is not a hit.
const ARGUMENT_TAIL: &str = r"\s*(?:[{),\[]|[-+*/%^]\s|[=!]=|[<>])";

/// A series under the project's closed prefix list: every
/// [`CANONICAL_SERVICES`] prefix and [`CLIENT_SERIES_PREFIX`]. Derived, so a
/// new service widens the guard without an edit here; [`read_catalog`] fails
/// the run when a metric catalog exists for a prefix this does not cover.
fn project_name() -> String {
    let mut prefixes: Vec<&str> = CANONICAL_SERVICES.iter().map(|(p, _)| *p).collect();
    prefixes.push(CLIENT_SERIES_PREFIX);
    format!(r"(?:{})_[a-z][a-z0-9_]*\b", prefixes.join("|"))
}

/// Every PromQL aggregation operator and function: the closed vocabulary of
/// names whose call makes a literal a query. A closed list rather than "any
/// word before a paren", so prose such as `the counter (foo_total) on both
/// pods` stays a message. Machinery (PromQL grammar) — owner `infrastructure`.
pub const PROMQL_CALLS: &[&str] = &[
    // Aggregation operators.
    "sum",
    "min",
    "max",
    "avg",
    "group",
    "stddev",
    "stdvar",
    "count",
    "count_values",
    "bottomk",
    "topk",
    "quantile",
    "limitk",
    "limit_ratio",
    // Functions.
    "abs",
    "absent",
    "absent_over_time",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atanh",
    "avg_over_time",
    "ceil",
    "changes",
    "clamp",
    "clamp_max",
    "clamp_min",
    "cos",
    "cosh",
    "count_over_time",
    "day_of_month",
    "day_of_week",
    "day_of_year",
    "days_in_month",
    "deg",
    "delta",
    "deriv",
    "double_exponential_smoothing",
    "exp",
    "floor",
    "histogram_avg",
    "histogram_count",
    "histogram_fraction",
    "histogram_quantile",
    "histogram_stddev",
    "histogram_stdvar",
    "histogram_sum",
    "holt_winters",
    "hour",
    "idelta",
    "increase",
    "irate",
    "label_join",
    "label_replace",
    "last_over_time",
    "ln",
    "log10",
    "log2",
    "mad_over_time",
    "max_over_time",
    "min_over_time",
    "minute",
    "month",
    "predict_linear",
    "present_over_time",
    "quantile_over_time",
    "rad",
    "rate",
    "resets",
    "round",
    "scalar",
    "sgn",
    "sin",
    "sinh",
    "sort",
    "sort_by_label",
    "sort_by_label_desc",
    "sort_desc",
    "sqrt",
    "stddev_over_time",
    "stdvar_over_time",
    "sum_over_time",
    "tan",
    "tanh",
    "time",
    "timestamp",
    "vector",
    "year",
];

/// `sum|min|…` for building regexes from [`PROMQL_CALLS`].
fn call_alternation() -> String {
    PROMQL_CALLS.join("|")
}

/// What may stand before a literal's first operand: whitespace, opening
/// parens, unary signs, and optionally a number with a binary operator
/// (`1 - (`).
const LEAD: &str = r"^[\s(+\-]*(?:[0-9][0-9.]*\s*(?:[-+*/%^]|[=!]=|[<>]=?)[\s(+\-]*)?";

/// What may stand directly before `(<counter>`: a call from
/// [`PROMQL_CALLS`], or the closing paren of a `by (..)` / `without (..)`
/// clause; then an optional leading scalar argument (`topk(3, `).
fn applied_prefix() -> String {
    format!(
        r"(?:\b(?:{})|\b(?:by|without)\s*\([^)]*\))\s*\(\s*(?:[0-9.]+\s*,\s*)?",
        call_alternation()
    )
}

/// A counter as the literal's first operand.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static START_TOTAL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!("{LEAD}({TOTAL_NAME})")).expect("static pattern compiles"));

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static START_HISTO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!("{LEAD}({HISTO_NAME}){HISTO_TAIL}")).expect("static pattern compiles")
});

/// A PromQL call applied to a counter, anywhere in the literal.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static APPLIED_TOTAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!("{}({TOTAL_NAME})", applied_prefix())).expect("static pattern compiles")
});

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static APPLIED_HISTO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!("{}({HISTO_NAME}){HISTO_TAIL}", applied_prefix()))
        .expect("static pattern compiles")
});

/// A project-prefixed series or `up` as the literal's first operand, with
/// PromQL punctuation after it ([`PROJECT_TAIL`]): `mc_meetings_active{..}`,
/// `up == 1`. A bare `mc_id` or `up` is an identifier.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static START_PROJECT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"{LEAD}({}|{SCRAPE_HEALTH_SERIES}\b){PROJECT_TAIL}",
        project_name()
    ))
    .expect("static pattern compiles")
});

/// A PromQL call applied to a project-prefixed series, anywhere in the
/// literal.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static APPLIED_PROJECT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!("{}({})", applied_prefix(), project_name()))
        .expect("static pattern compiles")
});

/// A PromQL call applied to `up`, anywhere in the literal.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static APPLIED_UP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"{}({SCRAPE_HEALTH_SERIES})\b{ARGUMENT_TAIL}",
        applied_prefix()
    ))
    .expect("static pattern compiles")
});

/// A whole name under the project prefix list (a catalog heading that is a
/// series, as opposed to a label heading such as `media_kind`).
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static PROJECT_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!("^{}$", project_name())).expect("static pattern compiles"));

/// A counter-shaped series name (`*_total`, or a histogram component).
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static COUNTER_SHAPE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!("^(?:{TOTAL_NAME}|{HISTO_NAME})$")).expect("static pattern compiles")
});

/// The literal leads with a PromQL call (`max(`, `sum by (pod) (`), so it is
/// a query whatever the call is applied to. A bare call must have its
/// paren directly after the name: `time (wall clock) ran out` is a message.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static LEADING_CALL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"{LEAD}(?:{})(?:\s*(?:by|without)\s*\([^)]*\)\s*)?\(",
        call_alternation()
    ))
    .expect("static pattern compiles")
});

/// The literal leads with a parenthesised PromQL operand: `(` then a series
/// followed by a matcher, a range, a comparison or a SPACED arithmetic
/// operator. Deliberately narrower than "starts with `(`": a failure message
/// may open with a parenthesis (`(per-marker counts: ..`), and that must not
/// turn the series it names later into hits.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static LEADING_PAREN_OPERAND_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*[-+]?\s*\(\s*[-+]?\s*[a-zA-Z_:][a-zA-Z0-9_:]*\s*(?:[{\[]|[=!]=|[<>]=?\s|\s[-+*/%^]\s)",
    )
    .expect("static pattern compiles")
});

/// Any series name, for collecting every one in a query-shaped literal (run
/// over text with label positions stripped). The counter shapes come first so
/// a prefixed counter is reported once, under its whole name.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static ANY_SERIES_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"\b(?:{TOTAL_NAME}|{HISTO_NAME}|{}|{SCRAPE_HEALTH_SERIES}\b)",
        project_name()
    ))
    .expect("static pattern compiles")
});

/// The PromQL functions that read how a value moved. The optional capture is
/// the literal metric name the function is applied to; the alternative is the
/// start of a selector, a sub-expression or an interpolation. Anything else
/// after the paren is not PromQL (`increase([w]) > 0` in a message describing
/// a rule's shape), so it is not a hit.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static RATE_FN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\b(?:rate|irate|increase|delta|resets|changes)\(\s*(?:([a-zA-Z_:][a-zA-Z0-9_:]*)|[{($])",
    )
    .expect("static pattern compiles")
});

// ---------------------------------------------------------------------------
// Allow-list
// ---------------------------------------------------------------------------

/// What an allow-listed series reference is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AllowKind {
    /// The test checks that the series exists (with its labels); never its
    /// value.
    Presence,
    /// The file is a name / label-shape catalog (metric hygiene, alert-rule
    /// selectors, client export names).
    Catalog,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowEntry {
    /// Repo-relative path of a file in the scan set.
    pub file: String,
    /// Exact series name, or `"*"` for every hit in a catalog file.
    pub series: String,
    pub kind: AllowKind,
    /// Why this is a presence / catalog use and not a value read. Mandatory.
    pub reason: String,
}

/// Typed manifest. `deny_unknown_fields` makes a typo a hard error rather
/// than a silently-ignored key — the schema IS the validation (ADR-0034 §3).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowList {
    pub allowed: Vec<AllowEntry>,
}

/// Parse and validate the allow-list. Every failure is a hard error: a list
/// that half-loads is a list that silently permits or silently forbids.
pub fn parse_allow_list(raw: &str) -> Result<AllowList> {
    let list: AllowList = serde_norway::from_str(raw).map_err(|e| {
        // The retired kind gets its own answer: where a config gauge is
        // declared now.
        if e.to_string().contains("unknown variant `config`") {
            anyhow::anyhow!(
                "{TOKEN_PREFIX}-allow-list-config-kind-removed: {e} — a config gauge is not allow-listed. Mark it in its metric catalog under {CATALOG_DIR} (`{TYPE_LINE_PREFIX} {CONFIG_GAUGE_TYPE}; set once at startup)`) and delete the entry: the guard then permits its value everywhere"
            )
        } else {
            anyhow::Error::new(e).context(format!("{TOKEN_PREFIX}-allow-list-unparseable"))
        }
    })?;
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for entry in &list.allowed {
        let at = format!("file `{}` series `{}`", entry.file, entry.series);
        if entry.file.trim().is_empty() || entry.series.trim().is_empty() {
            anyhow::bail!("{TOKEN_PREFIX}-allow-list-entry-incomplete: {at}");
        }
        if entry.reason.trim().is_empty() {
            anyhow::bail!("{TOKEN_PREFIX}-allow-list-entry-missing-reason: {at}");
        }
        if entry.series == WHOLE_FILE && entry.kind != AllowKind::Catalog {
            anyhow::bail!(
                "{TOKEN_PREFIX}-allow-list-wildcard-must-be-catalog: {at} — a presence entry names the exact series it checks"
            );
        }
        if !seen.insert((entry.file.as_str(), entry.series.as_str())) {
            anyhow::bail!("{TOKEN_PREFIX}-allow-list-duplicate-entry: {at}");
        }
    }
    Ok(list)
}

// ---------------------------------------------------------------------------
// String literals
// ---------------------------------------------------------------------------

/// A string literal body and the 1-based line its body starts on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Literal {
    line: usize,
    body: String,
    /// Offsets in `body` at which a source newline was removed (a Rust
    /// `\`-newline continuation), one entry per removed newline, so a
    /// position in `body` still maps to its source line.
    joins: Vec<usize>,
}

impl Literal {
    /// 1-based source line of byte `offset` in `body`.
    fn line_at(&self, offset: usize) -> usize {
        let kept = self
            .body
            .get(..offset)
            .map_or(0, |pre| pre.bytes().filter(|b| *b == b'\n').count());
        let removed = self.joins.iter().filter(|j| **j <= offset).count();
        self.line + kept + removed
    }
}

/// A Rust normal-string body as the compiler joins it: every `\`-newline
/// continuation (the backslash, the newline and the whitespace that follows)
/// is removed, and `\"` becomes `"` so quoted matchers read as PromQL. Other
/// escapes are left verbatim. Returns the text and the offsets of the removed
/// newlines.
fn normalise_rust_body(raw: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(raw.len());
    let mut joins = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('\n') => {
                while let Some(w) = chars.peek().copied().filter(|w| w.is_whitespace()) {
                    if w == '\n' {
                        joins.push(out.len());
                    }
                    chars.next();
                }
            }
            Some('"') => {
                out.push('"');
                chars.next();
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
                chars.next();
            }
            None => out.push('\\'),
        }
    }
    (out, joins)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Every string literal in a Rust source file, comments excluded.
///
/// A whole-file pass rather than `common::test_code_filter::lex_line`, which
/// is per-line and so reads the continuation lines of a multi-line literal
/// as code — exactly where a failure message names the series to look at.
/// Handles `//` and nested `/* */` comments, `"…"` with escapes, raw strings
/// (`r"…"`, `r#"…"#`, with `b` / `c` prefixes), and tells char literals from
/// lifetimes so a `'"'` cannot open a string. Normal-string bodies go
/// through [`normalise_rust_body`]; raw-string bodies are verbatim.
fn rust_literals(src: &str) -> Vec<Literal> {
    let bytes = src.as_bytes();
    let at = |i: usize| bytes.get(i).copied();
    let mut out = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;
    let push = |out: &mut Vec<Literal>, line: usize, from: usize, to: usize, raw: bool| {
        if let Some(text) = src.get(from..to) {
            let (body, joins) = if raw {
                (text.to_string(), Vec::new())
            } else {
                normalise_rust_body(text)
            };
            out.push(Literal { line, body, joins });
        }
    };

    while let Some(b) = at(i) {
        match b {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'/' if at(i + 1) == Some(b'/') => {
                while at(i).is_some_and(|c| c != b'\n') {
                    i += 1;
                }
            }
            b'/' if at(i + 1) == Some(b'*') => {
                let mut depth = 1u32;
                i += 2;
                while depth > 0 {
                    match (at(i), at(i + 1)) {
                        (None, _) => break,
                        (Some(b'/'), Some(b'*')) => {
                            depth += 1;
                            i += 2;
                        }
                        (Some(b'*'), Some(b'/')) => {
                            depth -= 1;
                            i += 2;
                        }
                        (Some(c), _) => {
                            if c == b'\n' {
                                line += 1;
                            }
                            i += 1;
                        }
                    }
                }
            }
            b'"' => {
                let start_line = line;
                let from = i + 1;
                i = from;
                while let Some(c) = at(i) {
                    match c {
                        b'\\' => {
                            if at(i + 1) == Some(b'\n') {
                                line += 1;
                            }
                            i += 2;
                        }
                        b'"' => break,
                        _ => {
                            if c == b'\n' {
                                line += 1;
                            }
                            i += 1;
                        }
                    }
                }
                push(&mut out, start_line, from, i.min(bytes.len()), false);
                i += 1;
            }
            b'\'' => {
                // Char literal or lifetime. `'\…'` and `'x'` are literals;
                // anything else (`'a`, `'static`, `'_`) is a lifetime.
                if at(i + 1) == Some(b'\\') {
                    // Skip the quote, the backslash and the escaped byte
                    // UNCONDITIONALLY — in `'\\'` and `'\''` that byte is
                    // itself a backslash or a quote and must not be read as
                    // the start of another escape or as the close. Then run
                    // to the closing quote (`'\u{1F600}'`, `'\x41'`).
                    i += 3;
                    while let Some(c) = at(i) {
                        i += 1;
                        if c == b'\'' {
                            break;
                        }
                        if c == b'\n' {
                            line += 1;
                        }
                    }
                } else {
                    let width = src
                        .get(i + 1..)
                        .and_then(|rest| rest.chars().next())
                        .map_or(0, char::len_utf8);
                    if width > 0 && at(i + 1 + width) == Some(b'\'') {
                        if at(i + 1) == Some(b'\n') {
                            line += 1;
                        }
                        i += width + 2;
                    } else {
                        i += 1;
                    }
                }
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let ident_start = i;
                while at(i).is_some_and(is_ident_byte) {
                    i += 1;
                }
                let ident = src.get(ident_start..i).unwrap_or("");
                if !matches!(ident, "r" | "br" | "cr") {
                    continue;
                }
                let mut hashes = 0usize;
                while at(i + hashes) == Some(b'#') {
                    hashes += 1;
                }
                if at(i + hashes) != Some(b'"') {
                    continue;
                }
                let start_line = line;
                let from = i + hashes + 1;
                let mut j = from;
                let end = loop {
                    match at(j) {
                        None => break j,
                        Some(b'"') if (1..=hashes).all(|k| at(j + k) == Some(b'#')) => break j,
                        Some(c) => {
                            if c == b'\n' {
                                line += 1;
                            }
                            j += 1;
                        }
                    }
                };
                push(&mut out, start_line, from, end, true);
                i = end + 1 + hashes;
            }
            _ => i += 1,
        }
    }
    out
}

/// Every top-level string / template literal in a TypeScript file, comments
/// excluded. An interpolated template is one literal, `${…}` text included.
fn ts_literals(src: &str) -> Vec<Literal> {
    let lexed = ts_lex::lex(src);
    lexed
        .strings
        .iter()
        .map(|s| Literal {
            line: lexed.line_of(s.body_start),
            body: s.body(&lexed.text).to_string(),
            joins: Vec::new(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

/// One query-shaped series reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub file: String,
    pub line: usize,
    pub rule_id: &'static str,
    pub series: String,
}

/// A label-only span, for [`blank_non_series`]: a `{..}` matcher or a label
/// list after a [`promql::LABEL_LIST_MODIFIERS`] modifier. The same grammar
/// `promql::strip_label_positions` strips; restated here because that
/// function collapses each span to one space, which loses byte positions, and
/// a hit must be reported on the line the series is actually written on.
/// `series_refs_agree_with_the_shared_promql_stripper` pins the two together.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "module-local canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static LABEL_SPAN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"\{{[^}}]*\}}|\b(?:{})\s*\([^)]*\)",
        promql::label_list_modifier_alternation()
    ))
    .expect("static pattern compiles")
});

/// `text` with everything that cannot be a series reference blanked to
/// spaces, BYTE FOR BYTE (newlines kept): quoted-string bodies and `#`
/// comments, as `promql::mask` treats them, then every label position
/// ([`LABEL_SPAN_RE`]). The result has exactly `text`'s length, so an offset
/// into it is an offset into `text`.
fn blank_non_series(text: &str) -> String {
    let blank = |out: &mut String, c: char| {
        if c == '\n' {
            out.push('\n');
        } else {
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
        }
    };
    let mut masked = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    blank(&mut masked, c);
                    if let Some(n) = chars.next() {
                        blank(&mut masked, n);
                    }
                } else if c == q {
                    quote = None;
                    masked.push(c);
                } else {
                    blank(&mut masked, c);
                }
            }
            None if c == '#' => {
                blank(&mut masked, c);
                while let Some(n) = chars.next_if(|n| *n != '\n') {
                    blank(&mut masked, n);
                }
            }
            None => {
                if matches!(c, '"' | '\'' | '`') {
                    quote = Some(c);
                }
                masked.push(c);
            }
        }
    }
    LABEL_SPAN_RE
        .replace_all(&masked, |caps: &regex::Captures<'_>| {
            caps.get(0).map_or_else(String::new, |m| {
                m.as_str()
                    .chars()
                    .map(|c| if c == '\n' { '\n' } else { ' ' })
                    .collect()
            })
        })
        .into_owned()
}

/// Every series reference in `text` outside a label position (`{..}`
/// matchers and `by (..)` / `on (..)` label lists) and outside quoted
/// strings, as `(byte offset in text, name)`: one entry per OCCURRENCE, each
/// at the offset where that name is written. The offsets come from the match
/// itself, never from a search for the name's text, which would also find it
/// inside a longer name or inside a matcher.
fn series_refs(text: &str) -> Vec<(usize, String)> {
    ANY_SERIES_RE
        .find_iter(&blank_non_series(text))
        .map(|m| (m.start(), m.as_str().to_string()))
        .collect()
}

fn literal_hits(file: &str, lit: &Literal, known: &BTreeSet<String>) -> Vec<Hit> {
    let body = lit.body.as_str();
    let mut hits: BTreeSet<Hit> = BTreeSet::new();
    let mut add = |rule_id: &'static str, offset: usize, series: &str| {
        hits.insert(Hit {
            file: file.to_string(),
            line: lit.line_at(offset),
            rule_id,
            series: series.to_string(),
        });
    };
    let mut query_shaped =
        LEADING_CALL_RE.is_match(body) || LEADING_PAREN_OPERAND_RE.is_match(body);
    // The whole literal is one catalogued series name: a name constant.
    let bare = body.trim();
    if known.contains(bare) {
        query_shaped = true;
        let leading_whitespace = body.len() - body.trim_start().len();
        add(SERIES_LITERAL_RULE_ID, leading_whitespace, bare);
    }
    for re in [
        &*START_TOTAL_RE,
        &*START_HISTO_RE,
        &*START_PROJECT_RE,
        &*APPLIED_TOTAL_RE,
        &*APPLIED_HISTO_RE,
        &*APPLIED_PROJECT_RE,
        &*APPLIED_UP_RE,
    ] {
        for caps in re.captures_iter(body) {
            if let Some(name) = caps.get(1) {
                query_shaped = true;
                add(SERIES_LITERAL_RULE_ID, name.start(), name.as_str());
            }
        }
    }
    for caps in RATE_FN_RE.captures_iter(body) {
        query_shaped = true;
        let offset = caps.get(0).map_or(0, |m| m.start());
        let series = caps.get(1).map_or(DYNAMIC_SERIES, |m| m.as_str());
        add(RATE_FUNCTION_RULE_ID, offset, series);
    }
    if query_shaped {
        // A query: every series in it is read, not only the one that made
        // it query-shaped.
        for (offset, name) in series_refs(body) {
            add(SERIES_LITERAL_RULE_ID, offset, &name);
        }
    }
    hits.into_iter().collect()
}

/// Every hit in one file. `rel` decides the language by extension; `known`
/// is the catalogued series names ([`Catalog::series`]) a bare-name literal is
/// matched against.
pub fn scan_source(rel: &str, content: &str, known: &BTreeSet<String>) -> Vec<Hit> {
    let literals = if rel.ends_with(".rs") {
        rust_literals(content)
    } else {
        ts_literals(content)
    };
    let mut hits: Vec<Hit> = literals
        .iter()
        .flat_map(|lit| literal_hits(rel, lit, known))
        .collect();
    hits.sort();
    hits.dedup();
    hits
}

/// A problem the guard reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// A series reference no allow-list entry covers.
    Unlisted(Hit),
    /// An allow-list entry that covers nothing.
    Stale {
        file: String,
        series: String,
        why: &'static str,
    },
}

/// Judge the scan set against the allow-list. `sources` is every scanned
/// file as `(repo-relative path, content)`; `catalog` is [`read_catalog`].
pub fn evaluate(
    sources: &[(String, String)],
    allow: &AllowList,
    catalog: &Catalog,
) -> Vec<Problem> {
    // A catalogued config gauge may be read as a value anywhere, so a series
    // reference to one is not a hit at all (and an allow-list entry for one
    // covers nothing: it fails as stale). A rate-family read of it stays.
    let hits: Vec<Hit> = sources
        .iter()
        .flat_map(|(rel, content)| scan_source(rel, content, &catalog.series))
        .filter(|h| {
            h.rule_id != SERIES_LITERAL_RULE_ID || !catalog.config_gauges.contains(&h.series)
        })
        .collect();
    // An exact-series entry registers a PRESENCE or name use of that series,
    // so it covers the series literal only. A rate-family read is
    // by definition a read of how a value MOVED: only a whole-file catalog
    // entry (a module that parses PromQL, never queries it) covers one.
    let covers = |e: &AllowEntry, h: &Hit| {
        e.file == h.file
            && (e.series == WHOLE_FILE
                || (e.series == h.series && h.rule_id == SERIES_LITERAL_RULE_ID))
    };

    let mut problems: Vec<Problem> = hits
        .iter()
        .filter(|h| !allow.allowed.iter().any(|e| covers(e, h)))
        .cloned()
        .map(Problem::Unlisted)
        .collect();

    for entry in &allow.allowed {
        let why = if !sources.iter().any(|(rel, _)| *rel == entry.file) {
            "the file is not in the scan set (moved or deleted?)"
        } else if !hits.iter().any(|h| covers(entry, h)) {
            "the file no longer has a series reference this entry covers"
        } else {
            continue;
        };
        problems.push(Problem::Stale {
            file: entry.file.clone(),
            series: entry.series.clone(),
            why,
        });
    }
    problems
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// What the guard takes from the metric catalogs under [`CATALOG_DIR`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Every `###` heading that is a name under the project prefix list.
    pub series: BTreeSet<String>,
    /// The members of `series` whose Type line starts with
    /// [`CONFIG_GAUGE_TYPE`]: their value may be read.
    pub config_gauges: BTreeSet<String>,
}

/// PURE: the series headings of one catalog file, and which of them are
/// config gauges. A metric's section runs from its `###` heading to the next
/// heading of any level; its type is the section's [`TYPE_LINE_PREFIX`] line.
///
/// # Errors
/// A counter-shaped series typed as a config gauge: a counter is never a
/// published setting, and marking it would let every test read its value.
pub fn parse_catalog(src: &str, into: &mut Catalog) -> Result<()> {
    let mut current: Option<String> = None;
    for line in src.lines() {
        if let Some(caps) = CATALOG_HEAD_RE.captures(line) {
            current = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .filter(|name| PROJECT_NAME_RE.is_match(name));
            if let Some(name) = &current {
                into.series.insert(name.clone());
            }
            continue;
        }
        if line.trim_start().starts_with('#') {
            current = None;
            continue;
        }
        let Some(kind) = line.strip_prefix(TYPE_LINE_PREFIX) else {
            continue;
        };
        if let Some(name) = current.take() {
            if kind.trim_start().starts_with(CONFIG_GAUGE_TYPE) {
                if COUNTER_SHAPE_RE.is_match(&name) {
                    anyhow::bail!(
                        "{TOKEN_PREFIX}-catalog-config-type-on-counter: `{name}` is typed `{CONFIG_GAUGE_TYPE}` but is counter-shaped; a counter is never a published setting"
                    );
                }
                into.config_gauges.insert(name);
            }
        }
    }
    Ok(())
}

/// Read every catalog under [`CATALOG_DIR`] ([`parse_catalog`]).
///
/// Also the drift check for the prefix list: each catalog file must be
/// [`CLIENT_CATALOG_STEM`] or `<prefix>-service` for a [`CANONICAL_SERVICES`]
/// prefix. A catalog for a prefix the matchers do not know would mean a
/// family of series the guard silently cannot see.
///
/// # Errors
/// The directory is unreadable, holds a catalog with no known prefix, yields
/// no series name at all, or [`parse_catalog`] refuses a file.
pub fn read_catalog(repo_root: &Path) -> Result<Catalog> {
    let dir = repo_root.join(CATALOG_DIR);
    let entries = std::fs::read_dir(&dir)
        .with_context(|| format!("{TOKEN_PREFIX}-catalog-dir-missing: {CATALOG_DIR}"))?;
    let mut catalog = Catalog::default();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", dir.display()))?
            .path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let covered = stem == CLIENT_CATALOG_STEM
            || CANONICAL_SERVICES
                .iter()
                .any(|(_, service)| stem == *service);
        if !covered {
            anyhow::bail!(
                "{TOKEN_PREFIX}-catalog-without-prefix: `{CATALOG_DIR}/{stem}.md` is a metric catalog for no prefix this guard matches; add its prefix to the series matchers"
            );
        }
        let src = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        parse_catalog(&src, &mut catalog)?;
    }
    if catalog.series.is_empty() {
        anyhow::bail!("{TOKEN_PREFIX}-catalog-empty: no series heading under {CATALOG_DIR}");
    }
    Ok(catalog)
}

fn collect_sources(repo_root: &Path) -> Result<Vec<(String, String)>> {
    let mut sources = Vec::new();
    for (dir, ext) in SCAN_ROOTS {
        let abs = repo_root.join(dir);
        if !abs.is_dir() {
            // A missing scan root is a rename that would otherwise disarm
            // the guard while it keeps reporting clean.
            anyhow::bail!("{TOKEN_PREFIX}-scan-root-missing: `{dir}` is not a directory");
        }
        let walk = WalkDir::new(&abs)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| e.file_name() != "node_modules");
        for entry in walk {
            let entry = entry.with_context(|| format!("walking {}", abs.display()))?;
            let path = entry.path();
            if !entry.file_type().is_file()
                || path.extension().and_then(|s| s.to_str()) != Some(*ext)
            {
                continue;
            }
            let rel = path
                .strip_prefix(repo_root)
                .unwrap_or(path)
                .to_string_lossy()
                .to_string();
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            sources.push((rel, content));
        }
    }
    Ok(sources)
}

fn describe(problem: &Problem) -> (String, usize, &'static str, String, String) {
    match problem {
        Problem::Unlisted(h) => {
            let what = if h.rule_id == RATE_FUNCTION_RULE_ID {
                "a PromQL rate-family function reads how a value moved"
            } else {
                "a query-shaped reference to a Prometheus series"
            };
            (
                h.file.clone(),
                h.line,
                h.rule_id,
                h.series.clone(),
                format!(
                    "`{}`: {what}. A Layer-7 test must not wait on or assert the value of a counter or a state gauge — both are moved by every concurrently running test. Assert what your own clients and probes observe ({RULE_DOC}); for a genuine presence or catalog use, add a `file` + `series` + `kind` entry with a `reason` to {ALLOW_LIST_PATH}. A genuine config gauge (the service sets it once at startup from its own configuration) is not allow-listed: start its `{TYPE_LINE_PREFIX}` line in {CATALOG_DIR} with `{CONFIG_GAUGE_TYPE}`, and its value may be read everywhere",
                    h.series
                ),
            )
        }
        Problem::Stale { file, series, why } => (
            ALLOW_LIST_PATH.to_string(),
            0,
            STALE_ENTRY_RULE_ID,
            format!("{file}::{series}"),
            format!(
                "allow-list entry file `{file}` series `{series}` covers nothing: {why}. Remove or correct the entry — a stale entry is standing permission for a future value read"
            ),
        ),
    }
}

pub fn run(repo_root: &Path, explain: bool) -> Result<()> {
    let manifest_path = repo_root.join(ALLOW_LIST_PATH);
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("{TOKEN_PREFIX}-allow-list-missing: {ALLOW_LIST_PATH}"))?;
    let allow = parse_allow_list(&raw)?;
    let catalog = read_catalog(repo_root)?;
    let sources = collect_sources(repo_root)?;
    if sources.is_empty() {
        anyhow::bail!("{TOKEN_PREFIX}-scan-set-empty");
    }

    let problems = evaluate(&sources, &allow, &catalog);
    if problems.is_empty() {
        emit_ok(format!(
            "{TOKEN_PREFIX}-clean-{}-files-{}-allow-entries-{}-config-gauges",
            sources.len(),
            allow.allowed.len(),
            catalog.config_gauges.len()
        ));
        return Ok(());
    }

    for problem in &problems {
        let (file, line, rule_id, matched, detail) = describe(problem);
        if explain {
            let policy = format!("{TOKEN_PREFIX}::{rule_id}");
            print_finding(&Finding {
                file: &file,
                row: line,
                col: 0,
                policy: &policy,
                matched: &matched,
                extras: &[],
                src_file: file!(),
                src_line: line!(),
            });
        } else if line == 0 {
            println!("VIOLATION: {file} [{rule_id}] {detail}");
        } else {
            println!("VIOLATION: {file}:{line} [{rule_id}] {detail}");
        }
    }

    anyhow::bail!("{TOKEN_PREFIX}-violation-found-{}", problems.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RS: &str = "crates/env-tests/tests/99_x.rs";
    const TS: &str = "packages/web-app/e2e/x.spec.ts";

    /// A catalog fixture: one state gauge, one config gauge, one counter and
    /// a label heading that is not a series.
    const CATALOG_MD: &str = "# MC and GC\n\n### `mc_meetings_active`\n- **Type**: Gauge\n- **Description**: live meetings\n\n### `gc_mh_staleness_threshold_seconds`\n- **Type**: Gauge (config; set once at startup)\n\n### `mc_joins_total`\n- **Type**: Counter\n\n### `media_kind` is a label\n- **Type**: Gauge (config; not a series)\n";

    /// The catalog the unit tests judge against, parsed from [`CATALOG_MD`].
    fn catalog() -> Catalog {
        let mut catalog = Catalog::default();
        parse_catalog(CATALOG_MD, &mut catalog).unwrap();
        catalog
    }

    /// [`super::scan_source`] against [`catalog`]'s series names.
    fn scan_source(rel: &str, src: &str) -> Vec<Hit> {
        super::scan_source(rel, src, &catalog().series)
    }

    /// [`super::evaluate`] against [`catalog`].
    fn evaluate(sources: &[(String, String)], allow: &AllowList) -> Vec<Problem> {
        super::evaluate(sources, allow, &catalog())
    }

    fn series(rel: &str, src: &str) -> Vec<(&'static str, String)> {
        scan_source(rel, src)
            .into_iter()
            .map(|h| (h.rule_id, h.series))
            .collect()
    }

    fn allow(yaml: &str) -> AllowList {
        parse_allow_list(yaml).unwrap()
    }

    fn one(rel: &str, src: &str) -> Vec<(String, String)> {
        vec![(rel.to_string(), src.to_string())]
    }

    #[test]
    fn literal_starting_with_a_counter_name_hits() {
        let src = "const M: &str = \"mc_joins_total\";\n";
        assert_eq!(
            series(RS, src),
            vec![(SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string())]
        );
    }

    #[test]
    fn selector_at_literal_start_hits_and_reports_its_line() {
        let src = "fn t() {\n    q(\"mh_frames_total{reason=\\\"x\\\"}\");\n}\n";
        let hits = scan_source(RS, src);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits.first().map(|h| h.line), Some(2));
        assert_eq!(
            hits.first().map(|h| h.series.as_str()),
            Some("mh_frames_total")
        );
    }

    #[test]
    fn aggregation_over_a_counter_hits() {
        for q in [
            "sum by (instance) (mc_joins_total{{outcome=\\\"ok\\\"}})",
            "max(mc_joins_total)",
            "topk(3, mc_joins_total)",
            "1 - sum without (pod) (mc_joins_total)",
        ] {
            let src = format!("fn t() {{ q(\"{q}\"); }}\n");
            assert_eq!(
                series(RS, &src),
                vec![(SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string())],
                "{q}"
            );
        }
    }

    #[test]
    fn histogram_series_hit_only_in_promql_shape() {
        assert_eq!(
            series(
                RS,
                "fn t() { q(\"mc_join_seconds_bucket{le=\\\"1\\\"}\"); }"
            ),
            vec![(SERIES_LITERAL_RULE_ID, "mc_join_seconds_bucket".to_string())]
        );
        assert_eq!(
            series(RS, "fn t() { q(\"sum(mc_join_seconds_count)\"); }"),
            vec![(SERIES_LITERAL_RULE_ID, "mc_join_seconds_count".to_string())]
        );
    }

    #[test]
    fn identifiers_and_json_keys_do_not_hit() {
        let src = "fn t() {\n    let restart_count = v[\"restart_count\"].as_u64();\n    let b = cfg.get(\"token_bucket\");\n    let s = json!({\"frame_count\": 1, \"byte_sum\": 2});\n    let total = \"total\";\n}\n";
        assert!(scan_source(RS, src).is_empty());
    }

    #[test]
    fn rate_family_function_hits() {
        for f in ["rate", "irate", "increase", "delta", "resets", "changes"] {
            let src = format!("fn t() {{ q(\"sum({f}(mc_joins_total[1m]))\"); }}\n");
            assert_eq!(
                series(RS, &src),
                vec![
                    (RATE_FUNCTION_RULE_ID, "mc_joins_total".to_string()),
                    (SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string()),
                ],
                "{f}"
            );
        }
        // Over a gauge too: the function itself is the value read, and the
        // gauge is a series like any other.
        assert_eq!(
            series(RS, "fn t() { q(\"delta(mh_slots[5m])\"); }"),
            vec![
                (RATE_FUNCTION_RULE_ID, "mh_slots".to_string()),
                (SERIES_LITERAL_RULE_ID, "mh_slots".to_string()),
            ]
        );
        // A series outside the prefix list is still a rate hit.
        assert_eq!(
            series(RS, "fn t() { q(\"delta(node_load1[5m])\"); }"),
            vec![(RATE_FUNCTION_RULE_ID, "node_load1".to_string())]
        );
    }

    #[test]
    fn rate_function_over_an_interpolation_is_a_dynamic_hit() {
        let src = "const q = `increase(${name}[1m])`;\n";
        assert_eq!(
            series(TS, src),
            vec![(RATE_FUNCTION_RULE_ID, DYNAMIC_SERIES.to_string())]
        );
    }

    #[test]
    fn prose_about_a_rate_does_not_hit() {
        let src = "fn t() { panic!(\"frame rate (fps) did not increase (expected 30); `increase([w]) > 0` drops\"); }\n";
        assert!(scan_source(RS, src).is_empty());
    }

    #[test]
    fn counter_named_mid_message_does_not_hit() {
        let src = "fn t() {\n    assert!(ok, \"subscriber saw no frames; \\\n         check mh_media_frames_dropped_total{{reason}} on both pods\");\n    panic!(\"the counter (mc_joins_total) is an operator hint\");\n}\n";
        assert!(scan_source(RS, src).is_empty());
    }

    #[test]
    fn comments_do_not_hit() {
        let src = "// \"mc_joins_total\" and rate(mc_joins_total[1m])\n/* \"mc_joins_total\"\n   /* nested \"sum(mc_joins_total)\" */ */\n/// q(\"mc_joins_total\")\nfn t() {}\n";
        assert!(scan_source(RS, src).is_empty());
        let ts = "// 'mc_joins_total'\n/* `rate(mc_joins_total[1m])` */\nexport const x = 1;\n";
        assert!(scan_source(TS, ts).is_empty());
    }

    #[test]
    fn rust_raw_strings_hit() {
        let src = "fn t() {\n    q(r#\"mc_joins_total{outcome=\"ok\"}\"#);\n    q(r\"sum(mh_frames_total)\");\n}\n";
        assert_eq!(
            series(RS, src),
            vec![
                (SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string()),
                (SERIES_LITERAL_RULE_ID, "mh_frames_total".to_string()),
            ]
        );
    }

    /// `(line, series)` of every hit, for lexer tests that pin positions.
    fn located(rel: &str, src: &str) -> Vec<(usize, String)> {
        scan_source(rel, src)
            .into_iter()
            .map(|h| (h.line, h.series))
            .collect()
    }

    #[test]
    fn rust_char_literals_and_lifetimes_do_not_desync_the_lexer() {
        // One query after each char-literal shape; a lexer that loses its
        // place after any of them either drops the query that follows or
        // reports it on the wrong line.
        let src = r#"fn t<'a>(s: &'a str, l: &'static str) -> char {
    let q = '"'; let a = "mc_a_total";
    let sep = '\\'; let b = "sum by (instance) (mc_b_total)";
    let byte = b'\\'; let c = "mc_c_total";
    let quote = '\''; let d = "mc_d_total";
    let face = '\u{1F600}'; let e = "mc_e_total";
    let nl = '\n'; let wide = 'é'; let f = "mc_f_total";
    let _: &'a str = s; let g = "mc_g_total";
    q
}
"#;
        let want: Vec<(usize, String)> = ["a", "b", "c", "d", "e", "f", "g"]
            .iter()
            .enumerate()
            .map(|(i, n)| (i + 2, format!("mc_{n}_total")))
            .collect();
        assert_eq!(located(RS, src), want);
    }

    #[test]
    fn rust_string_continuation_is_joined_before_matching() {
        // The query is split by `\`-newline continuations; the compiler joins
        // it, so the guard must too. Each hit is reported on its source line.
        let src = "fn t() {\n    q(\"sum by (instance) (\\\n        mc_g_total) / \\\n\n        mc_h_total\");\n    q(\"mc_i_total\");\n}\n";
        assert_eq!(
            located(RS, src),
            vec![
                (3, "mc_g_total".to_string()),
                (5, "mc_h_total".to_string()),
                (6, "mc_i_total".to_string()),
            ]
        );
        // A name split across a continuation is one name.
        let split = "fn t() { q(\"mc_joins_\\\n    total\"); }\n";
        assert_eq!(
            series(RS, split),
            vec![(SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string())]
        );
        // A continued MESSAGE is still a message: the name is mid-literal.
        let msg = "fn t() { panic!(\"no frames; \\\n    mc_joins_total{{reason}} names why\"); }\n";
        assert!(scan_source(RS, msg).is_empty());
    }

    #[test]
    fn every_series_in_a_query_shaped_literal_is_reported() {
        let names = |q: &str| -> Vec<String> {
            let src = format!("fn t() {{ q(r#\"{q}\"#); }}\n");
            scan_source(RS, &src)
                .into_iter()
                .filter(|h| h.rule_id == SERIES_LITERAL_RULE_ID)
                .map(|h| h.series)
                .collect()
        };
        assert_eq!(
            names("mc_a_total / mc_b_total"),
            ["mc_a_total", "mc_b_total"]
        );
        assert_eq!(
            names("sum(mc_a_total) / on (instance) mh_slots * mc_b_total"),
            ["mc_a_total", "mc_b_total", "mh_slots"]
        );
        assert_eq!(
            names("increase(mh_slots[1m]) + mc_a_total"),
            ["mc_a_total", "mh_slots"]
        );
        // A series of another system is not a project series; a counter of
        // another system still is a counter.
        assert_eq!(
            names("sum(mc_a_total) / node_load1 * kube_restarts_total"),
            ["kube_restarts_total", "mc_a_total"]
        );
        // Histogram components count once the literal is a query.
        assert_eq!(
            names("mc_join_seconds_sum / mc_join_seconds_count"),
            ["mc_join_seconds_count", "mc_join_seconds_sum"]
        );
        // Label positions are not series: matcher keys/values and label lists.
        assert_eq!(
            names(r#"sum by (retry_count, x_total) (mc_a_total{y_total="z_total"})"#),
            ["mc_a_total"]
        );
    }

    /// Each hit is reported where that series is written. A short name that
    /// is also the start of a longer one, or that appears inside a matcher,
    /// must not drag the hit to the wrong line or produce a second one.
    #[test]
    fn hits_in_a_multi_line_literal_land_on_their_own_lines_once() {
        // Line 2: the longer name; line 3: a matcher VALUE and KEY spelling
        // the short name; line 4: the short name itself; line 5: `up` inside
        // a label list, then the real `up`.
        let src = "fn t() {\n    q(r#\"sum(mh_media_egress_edges_total)\n      + sum(mc_x{mh_media_egress_edges=\"mh_media_egress_edges\"})\n      / sum(mh_media_egress_edges)\n      * on (up) group_left (mc_x) up\"#);\n}\n";
        assert_eq!(
            located(RS, src),
            vec![
                (2, "mh_media_egress_edges_total".to_string()),
                (3, "mc_x".to_string()),
                (4, "mh_media_egress_edges".to_string()),
                (5, "up".to_string()),
            ]
        );
        // The same with Rust `\`-newline continuations, which the lexer joins.
        let joined = "fn t() {\n    q(\"sum(mc_a_total) + \\\n        mc_a + \\\n        mc_a_total\");\n}\n";
        assert_eq!(
            located(RS, joined),
            vec![
                (2, "mc_a_total".to_string()),
                (3, "mc_a".to_string()),
                (4, "mc_a_total".to_string()),
            ]
        );
        // A bare catalogued name with leading whitespace keeps its own line.
        assert_eq!(
            located(RS, "const N: &str = r#\"\n  mc_meetings_active\"#;\n"),
            vec![(2, "mc_meetings_active".to_string())]
        );
    }

    /// The position-preserving blanking and the shared PromQL stripper must
    /// agree on WHICH names are series references.
    #[test]
    fn series_refs_agree_with_the_shared_promql_stripper() {
        for q in [
            r#"sum by (retry_count, x_total) (mc_a_total{y_total="z_total"})"#,
            "mc_a_total * on(gc_k) group_left(gc_v) gc_b / ignoring(mh_k) group_right(mh_v) up",
            "sum(mc_a_total) # mc_commented_total\n + mc_b",
            r#"label_replace(mc_x, "mc_id", "$1", 'mh_y', "é(.*)") + mh_z_bucket"#,
            "mc_a{l=\"a\\\"mc_q\"} without (mc_w) mc_c",
        ] {
            let ours: BTreeSet<String> = series_refs(q).into_iter().map(|(_, n)| n).collect();
            let stripped = promql::strip_label_positions(&promql::mask(q).masked);
            let shared: BTreeSet<String> = ANY_SERIES_RE
                .find_iter(&stripped)
                .map(|m| m.as_str().to_string())
                .collect();
            assert_eq!(ours, shared, "{q}");
            assert_eq!(blank_non_series(q).len(), q.len(), "{q}");
            for (offset, name) in series_refs(q) {
                assert_eq!(
                    q.get(offset..offset + name.len()),
                    Some(name.as_str()),
                    "{q}"
                );
            }
        }
    }

    #[test]
    fn parenthesised_signed_and_scalar_led_selectors_hit() {
        for (q, want) in [
            ("(mc_e_total)", vec!["mc_e_total"]),
            ("-mc_m_total", vec!["mc_m_total"]),
            ("- ( mc_m_total )", vec!["mc_m_total"]),
            (
                "1 - (mc_c_total / mc_d_total)",
                vec!["mc_c_total", "mc_d_total"],
            ),
            ("100 * mc_c_total", vec!["mc_c_total"]),
            ("(mc_join_seconds_count)", vec!["mc_join_seconds_count"]),
            ("(up == 1) * mc_c_total", vec!["mc_c_total", "up"]),
            (
                "(mh_slots{pod=\"a\"}) + mc_c_total",
                vec!["mc_c_total", "mh_slots"],
            ),
        ] {
            let src = format!("fn t() {{ q(r#\"{q}\"#); }}\n");
            let got: Vec<String> = scan_source(RS, &src)
                .into_iter()
                .map(|h| h.series)
                .collect();
            assert_eq!(got, want, "{q}");
        }
    }

    #[test]
    fn promql_function_calls_are_query_shaped() {
        for call in [
            "timestamp(mc_x_total)",
            "label_replace(mc_x_total, \"a\", \"$1\", \"b\", \"(.*)\")",
            "label_join(mc_x_total, \"a\", \",\", \"b\")",
            "absent(mc_x_total)",
            "absent_over_time(mc_x_total[5m])",
            "count_over_time(mc_x_total[5m])",
            "last_over_time(mc_x_total[5m])",
            "deriv(mc_x_total[5m])",
            "clamp_min(mc_x_total, 0)",
            "quantile(0.5, mc_x_total)",
            "sort_desc(mc_x_total)",
            // The call makes the literal a query even when its own argument
            // is a series of another system.
            "max(node_load1) * mc_x_total",
            "sum by (pod) (node_load1) * mc_x_total",
            "1 - max(node_load1) * mc_x_total",
        ] {
            let src = format!("fn t() {{ q(r#\"{call}\"#); }}\n");
            assert_eq!(
                series(RS, &src),
                vec![(SERIES_LITERAL_RULE_ID, "mc_x_total".to_string())],
                "{call}"
            );
        }
        // TypeScript too.
        assert_eq!(
            series(TS, "const q = 'timestamp(mc_x_total) - mc_y_total';\n"),
            vec![
                (SERIES_LITERAL_RULE_ID, "mc_x_total".to_string()),
                (SERIES_LITERAL_RULE_ID, "mc_y_total".to_string()),
            ]
        );
    }

    #[test]
    fn messages_that_open_like_prose_stay_non_hits() {
        for msg in [
            "(per-marker counts: {:?}) check mh_media_frames_dropped_total{{reason}}",
            "(optional) see mc_joins_total on both pods",
            "- mc was slow; mc_joins_total{{outcome}} says why",
            "1 participant left (check mc_media_end_meeting_total{{outcome}})",
            "time (wall clock) ran out; check mc_joins_total",
            "the counter (mc_joins_total) is an operator hint",
            "gauge `{metric}` is present on {} instance(s); mc_joins_total is unrelated",
        ] {
            let src = format!("fn t() {{ panic!(r#\"{msg}\"#); }}\n");
            assert!(scan_source(RS, &src).is_empty(), "{msg}");
        }
    }

    #[test]
    fn ts_quote_styles_hit() {
        let src = "const a = 'mc_joins_total';\nconst b = \"mh_frames_total{reason='x'}\";\nconst c = `sum by (pod) (gc_http_requests_total{path=\"${p}\"})`;\n";
        assert_eq!(
            series(TS, src),
            vec![
                (SERIES_LITERAL_RULE_ID, "mc_joins_total".to_string()),
                (SERIES_LITERAL_RULE_ID, "mh_frames_total".to_string()),
                (SERIES_LITERAL_RULE_ID, "gc_http_requests_total".to_string()),
            ]
        );
    }

    #[test]
    fn unlisted_hit_is_a_problem() {
        let problems = evaluate(
            &one(RS, "const M: &str = \"mc_joins_total\";\n"),
            &allow("allowed: []\n"),
        );
        assert!(matches!(
            problems.as_slice(),
            [Problem::Unlisted(h)] if h.series == "mc_joins_total"
        ));
    }

    #[test]
    fn violation_message_tells_the_author_what_to_do() {
        let hit = Hit {
            file: RS.to_string(),
            line: 1,
            rule_id: SERIES_LITERAL_RULE_ID,
            series: "mc_joins_total".to_string(),
        };
        let (_, _, _, _, detail) = describe(&Problem::Unlisted(hit));
        assert!(detail.contains("your own clients and probes observe"));
        assert!(detail.contains("crates/env-tests/README.md"));
        assert!(detail.contains(ALLOW_LIST_PATH));
        assert!(detail.contains("reason"));
    }

    #[test]
    fn allow_listed_hit_passes_by_exact_series_and_by_wildcard() {
        let src = "const M: &str = \"mc_joins_total\";\n";
        let exact = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: mc_joins_total\n    kind: presence\n    reason: zero-init series exists\n"
        ));
        assert!(evaluate(&one(RS, src), &exact).is_empty());
        let wildcard = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: \"*\"\n    kind: catalog\n    reason: name catalog\n"
        ));
        assert!(evaluate(&one(RS, src), &wildcard).is_empty());
    }

    /// A presence entry registers that the series is NAMED; it must not also
    /// let the same file read how the counter moved.
    #[test]
    fn exact_series_entry_does_not_cover_a_rate_read_of_that_series() {
        let src = "const P: &str = \"count(mc_joins_total)\";\nconst R: &str = \"sum(increase(mc_joins_total[1m])) > 0\";\n";
        let exact = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: mc_joins_total\n    kind: presence\n    reason: zero-init series exists\n"
        ));
        let problems = evaluate(&one(RS, src), &exact);
        assert!(
            problems.iter().any(|p| matches!(
                p,
                Problem::Unlisted(h) if h.rule_id == RATE_FUNCTION_RULE_ID && h.line == 2
            )),
            "{problems:?}"
        );
        let wildcard = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: \"*\"\n    kind: catalog\n    reason: parses PromQL\n"
        ));
        assert!(evaluate(&one(RS, src), &wildcard).is_empty());
    }

    #[test]
    fn allow_entry_does_not_cover_another_series_or_file() {
        let src = "const A: &str = \"mc_joins_total\";\nconst B: &str = \"mc_leaves_total\";\n";
        let list = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: mc_joins_total\n    kind: presence\n    reason: zero-init series exists\n"
        ));
        let problems = evaluate(&one(RS, src), &list);
        assert!(matches!(
            problems.as_slice(),
            [Problem::Unlisted(h)] if h.series == "mc_leaves_total"
        ));
    }

    #[test]
    fn stale_entry_with_no_remaining_hit_fails() {
        let list = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: mc_joins_total\n    kind: presence\n    reason: zero-init series exists\n"
        ));
        let problems = evaluate(&one(RS, "fn t() {}\n"), &list);
        assert!(matches!(
            problems.as_slice(),
            [Problem::Stale { series, .. }] if series == "mc_joins_total"
        ));
    }

    #[test]
    fn stale_entry_for_a_missing_file_fails() {
        let list = allow(
            "allowed:\n  - file: crates/env-tests/tests/gone.rs\n    series: \"*\"\n    kind: catalog\n    reason: name catalog\n",
        );
        let problems = evaluate(&one(RS, "fn t() {}\n"), &list);
        assert!(matches!(
            problems.as_slice(),
            [Problem::Stale { why, .. }] if why.contains("not in the scan set")
        ));
    }

    #[test]
    fn missing_or_blank_reason_fails() {
        let missing =
            format!("allowed:\n  - file: {RS}\n    series: a_total\n    kind: presence\n");
        assert!(parse_allow_list(&missing).is_err());
        let blank = format!("{missing}    reason: \"  \"\n");
        let err = parse_allow_list(&blank).unwrap_err();
        assert!(format!("{err:#}").contains("missing-reason"));
    }

    #[test]
    fn malformed_allow_list_fails() {
        let base = format!("allowed:\n  - file: {RS}\n    series: a_total\n    reason: r\n");
        // Unknown kind, unknown key, wildcard presence, duplicate.
        assert!(parse_allow_list(&format!("{base}    kind: value\n")).is_err());
        assert!(parse_allow_list(&format!("{base}    kind: presence\n    note: x\n")).is_err());
        assert!(parse_allow_list(&format!(
            "allowed:\n  - file: {RS}\n    series: \"*\"\n    kind: presence\n    reason: r\n"
        ))
        .is_err());
        let entry =
            format!("  - file: {RS}\n    series: a_total\n    kind: presence\n    reason: r\n");
        assert!(parse_allow_list(&format!("allowed:\n{entry}{entry}")).is_err());
    }

    #[test]
    fn run_fails_on_a_missing_scan_root_and_passes_a_clean_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(ALLOW_LIST_PATH, "allowed: []\n");
        write(
            &format!("{CATALOG_DIR}/mc-service.md"),
            "# MC\n\n### `mc_meetings_active`\n- **Type**: Gauge\n\n### `mc_meeting_join_window_seconds`\n- **Type**: Gauge (config; set once at startup)\n\n### `media_kind` is a label\n",
        );
        write("crates/env-tests/tests/01_a.rs", "fn t() {}\n");
        write("crates/env-tests/src/lib.rs", "pub fn f() {}\n");
        let err = run(root, false).unwrap_err();
        assert!(format!("{err:#}").contains("scan-root-missing"));

        write("packages/web-app/e2e/a.spec.ts", "export const a = 1;\n");
        write(
            "packages/web-app/e2e/node_modules/dep/index.ts",
            "export const m = 'dep_calls_total';\n",
        );
        run(root, false).unwrap();

        write(
            "packages/web-app/e2e/b.spec.ts",
            "const q = 'mc_joins_total';\n",
        );
        let err = run(root, false).unwrap_err();
        assert!(format!("{err:#}").contains("violation-found-1"));

        // The bare-name rule reads the catalog: a catalogued state gauge name
        // is a second violation, the label heading beside it is not a series,
        // and the catalogued CONFIG gauge is allowed with no entry.
        write(
            "packages/web-app/e2e/c.spec.ts",
            "const g = 'mc_meetings_active';\nconst l = 'media_kind';\nconst c = 'mc_meeting_join_window_seconds';\n",
        );
        let err = run(root, false).unwrap_err();
        assert!(format!("{err:#}").contains("violation-found-2"));
    }

    #[test]
    fn read_catalog_fails_on_a_catalog_with_no_prefix_and_on_none() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let catalogs = root.join(CATALOG_DIR);
        let err = read_catalog(root).unwrap_err();
        assert!(format!("{err:#}").contains("catalog-dir-missing"));

        std::fs::create_dir_all(&catalogs).unwrap();
        std::fs::write(catalogs.join("client.md"), "### `media_kind`\n").unwrap();
        let err = read_catalog(root).unwrap_err();
        assert!(format!("{err:#}").contains("catalog-empty"));

        std::fs::write(
            catalogs.join("client.md"),
            "### `dt_client_join_attempts_total`\n",
        )
        .unwrap();
        std::fs::write(
            catalogs.join("gc-service.md"),
            "### `gc_mh_available`\n- **Type**: Gauge (recompute-and-set)\n\n### `gc_mh_staleness_threshold_seconds`\n- **Type**: Gauge (config; set once at startup)\n",
        )
        .unwrap();
        let catalog = read_catalog(root).unwrap();
        let series: Vec<&str> = catalog.series.iter().map(String::as_str).collect();
        assert_eq!(
            series,
            [
                "dt_client_join_attempts_total",
                "gc_mh_available",
                "gc_mh_staleness_threshold_seconds"
            ]
        );
        let config: Vec<&str> = catalog.config_gauges.iter().map(String::as_str).collect();
        assert_eq!(config, ["gc_mh_staleness_threshold_seconds"]);

        // A catalog for a service the prefix list does not know.
        std::fs::write(catalogs.join("zz-service.md"), "### `zz_x`\n").unwrap();
        let err = read_catalog(root).unwrap_err();
        assert!(format!("{err:#}").contains("catalog-without-prefix"));
    }

    #[test]
    fn gauge_literal_hits() {
        for (q, want) in [
            // A catalogued name on its own: a name constant.
            ("mc_meetings_active", vec!["mc_meetings_active"]),
            // Selector, comparison, range, arithmetic at the literal start.
            (
                "mh_media_egress_edges{pod=\"a\"}",
                vec!["mh_media_egress_edges"],
            ),
            ("mh_media_egress_edges == 0", vec!["mh_media_egress_edges"]),
            ("mh_media_egress_edges > 3", vec!["mh_media_egress_edges"]),
            ("mh_media_egress_edges[5m]", vec!["mh_media_egress_edges"]),
            (
                "mh_media_egress_edges / mh_media_egress_edge_limit",
                vec!["mh_media_egress_edge_limit", "mh_media_egress_edges"],
            ),
            ("(mc_meetings_active)", vec!["mc_meetings_active"]),
            ("dt_client_rtt_ms{kind=\"a\"}", vec!["dt_client_rtt_ms"]),
            // Inside a call or aggregation, anywhere in the literal.
            ("sum(mc_meetings_active)", vec!["mc_meetings_active"]),
            (
                "max by (instance) (gc_mh_available{state=\"healthy\"})",
                vec!["gc_mh_available"],
            ),
            (
                "topk(3, mc_connections_active)",
                vec!["mc_connections_active"],
            ),
            (
                "label_replace(mc_x, \"a\", \"$1\", \"mc_id\", \"(.*)\")",
                vec!["mc_x"],
            ),
            // As a later operand of a query.
            (
                "sum(node_load1) * on (instance) mc_meetings_active",
                vec!["mc_meetings_active"],
            ),
        ] {
            let src = format!("fn t() {{ q(r#\"{q}\"#); }}\n");
            let got: Vec<String> = scan_source(RS, &src)
                .into_iter()
                .map(|h| h.series)
                .collect();
            assert_eq!(got, want, "{q}");
        }
        assert_eq!(
            series(
                TS,
                "const q = `count(mh_media_registered_meetings{instance=\"${i}\"})`;\n"
            ),
            vec![(
                SERIES_LITERAL_RULE_ID,
                "mh_media_registered_meetings".to_string()
            )]
        );
    }

    #[test]
    fn scrape_health_series_hits_only_in_promql_shape() {
        for q in [
            "up{job=\"mc-service\"}",
            "up{job=\"mc-service\"} == 1",
            "up == 0",
            "count(up{job=\"mc-service\"} == 1)",
            "max(up)",
            "(up == 1)",
            "label_replace(up, \"a\", \"$1\", \"b\", \"(.*)\")",
            "sum by (job) (up)",
        ] {
            let src = format!("fn t() {{ q(r#\"{q}\"#); }}\n");
            assert_eq!(
                series(RS, &src),
                vec![(SERIES_LITERAL_RULE_ID, "up".to_string())],
                "{q}"
            );
        }
        // The word, the mh.sh command, and prose.
        for msg in [
            "up",
            "up to three handlers",
            "the handler never came up (pod {})",
            "bring the MH up, then check mc_meetings_active",
        ] {
            let src = format!("fn t() {{ run(&[r#\"{msg}\"#]); }}\n");
            assert!(scan_source(RS, &src).is_empty(), "{msg}");
        }
    }

    /// A name under a project prefix is an ordinary identifier unless the
    /// literal is a query: JSON keys, field names, messages, env names.
    #[test]
    fn prefixed_identifiers_outside_a_query_do_not_hit() {
        let src = r#"fn t() {
    let id = v["mc_id"].as_str();
    let body = json!({"mh_grpc_endpoint": e, "gc_base_url": u, "dt_client_version": 1});
    let key = "mc_meeting_id";
    let unknown = "mc_not_in_the_catalog";
    panic!("mc_id {id} was refused; mh_media_egress_edges on the pod says why");
    panic!("the gauge mc_meetings_active = {v} is an operator hint");
    let sql = "ac_clients where gc_owner = $1";
}
"#;
        assert!(scan_source(RS, src).is_empty());
        let ts = "const k = 'mc_id';\nconst m = `mh_slot ${n} (gc_region) is free`;\n";
        assert!(scan_source(TS, ts).is_empty());
    }

    #[test]
    fn catalog_parse_reads_the_type_line_of_each_series_section() {
        let catalog = catalog();
        let series: Vec<&str> = catalog.series.iter().map(String::as_str).collect();
        // The label heading is not a series, whatever its Type line says.
        assert_eq!(
            series,
            [
                "gc_mh_staleness_threshold_seconds",
                "mc_joins_total",
                "mc_meetings_active"
            ]
        );
        let config: Vec<&str> = catalog.config_gauges.iter().map(String::as_str).collect();
        assert_eq!(config, ["gc_mh_staleness_threshold_seconds"]);

        // The older spellings share the token; other gauge wordings do not. A
        // Type line under a later non-metric heading belongs to no series.
        let mut other = Catalog::default();
        parse_catalog(
            "### `mh_a`\n- **Type**: Gauge (config echo)\n### `mh_b`\n- **Type**: Gauge (tick-sampled)\n### `mh_c`\n- **Type**: Gauge\n### `mh_d`\n- **Description**: untyped\n## Notes\n- **Type**: Gauge (config; stray)\n### `mh_e`\n- **Usage**: mentions Gauge (config in prose\n",
            &mut other,
        )
        .unwrap();
        let config: Vec<&str> = other.config_gauges.iter().map(String::as_str).collect();
        assert_eq!(config, ["mh_a"]);
        assert_eq!(other.series.len(), 5);

        let err = parse_catalog(
            "### `mc_joins_total`\n- **Type**: Gauge (config; wrong)\n",
            &mut Catalog::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("catalog-config-type-on-counter"));
    }

    /// A catalogued config gauge needs no entry, in any shape; a state gauge
    /// beside it is still a problem.
    #[test]
    fn config_gauge_from_the_catalog_is_allowed_without_an_entry() {
        let src = "const Q: &str = \"max by (instance) (gc_mh_staleness_threshold_seconds)\";\nconst N: &str = \"gc_mh_staleness_threshold_seconds\";\nconst S: &str = \"gc_mh_staleness_threshold_seconds{job=\\\"gc-service\\\"} > 0\";\n";
        assert!(evaluate(&one(RS, src), &allow("allowed: []\n")).is_empty());
        assert!(evaluate(
            &one(TS, "const q = 'gc_mh_staleness_threshold_seconds';\n"),
            &allow("allowed: []\n")
        )
        .is_empty());

        let both = format!("{src}const G: &str = \"sum(mc_meetings_active)\";\nconst B: &str = \"mc_meetings_active\";\n");
        let problems = evaluate(&one(RS, &both), &allow("allowed: []\n"));
        assert!(
            matches!(
                problems.as_slice(),
                [Problem::Unlisted(a), Problem::Unlisted(b)]
                    if a.series == "mc_meetings_active" && b.series == "mc_meetings_active"
            ),
            "{problems:?}"
        );
        // A gauge with no catalog section is not a config gauge.
        let uncatalogued = "const U: &str = \"sum(mh_not_in_the_catalog)\";\n";
        assert_eq!(
            evaluate(&one(RS, uncatalogued), &allow("allowed: []\n")).len(),
            1
        );
    }

    #[test]
    fn config_gauge_is_still_a_rate_function_hit_and_makes_an_entry_stale() {
        // How the setting MOVED is not a config read.
        let moved = "const D: &str = \"delta(gc_mh_staleness_threshold_seconds[5m])\";\n";
        let problems = evaluate(&one(RS, moved), &allow("allowed: []\n"));
        assert!(
            matches!(
                problems.as_slice(),
                [Problem::Unlisted(h)] if h.rule_id == RATE_FUNCTION_RULE_ID
            ),
            "{problems:?}"
        );
        // An entry for a config gauge covers nothing: the catalog already
        // permits it.
        let src = "const N: &str = \"gc_mh_staleness_threshold_seconds\";\n";
        let listed = allow(&format!(
            "allowed:\n  - file: {RS}\n    series: gc_mh_staleness_threshold_seconds\n    kind: presence\n    reason: r\n"
        ));
        assert!(matches!(
            evaluate(&one(RS, src), &listed).as_slice(),
            [Problem::Stale { .. }]
        ));
    }

    #[test]
    fn config_kind_in_the_allow_list_is_refused_with_the_catalog_route() {
        let err = parse_allow_list(&format!(
            "allowed:\n  - file: {RS}\n    series: gc_mh_staleness_threshold_seconds\n    kind: config\n    reason: r\n"
        ))
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("config-kind-removed"), "{text}");
        assert!(text.contains(CATALOG_DIR), "{text}");
        assert!(text.contains(CONFIG_GAUGE_TYPE), "{text}");
    }

    #[test]
    fn violation_message_names_the_catalog_route_for_config_gauges() {
        let hit = Hit {
            file: RS.to_string(),
            line: 1,
            rule_id: SERIES_LITERAL_RULE_ID,
            series: "mc_meetings_active".to_string(),
        };
        let (_, _, _, _, detail) = describe(&Problem::Unlisted(hit));
        assert!(detail.contains(CATALOG_DIR));
        assert!(detail.contains(CONFIG_GAUGE_TYPE));
    }
}
