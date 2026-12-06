//! `plaintext-links` subcommand — ADR-0041 §7's plaintext guard.
//!
//! ADR-0041 puts every internal link on server-authenticated TLS with no
//! plaintext listener and no compatibility mode. This guard is the static half
//! of that: it fails on an **explicit** plaintext scheme or TLS-off setting in
//! the places internal links are configured.
//!
//! # What it scans, and for what
//!
//! [`SCOPES`] lists the roots and the rules applied under each. Deployment
//! configuration (`infra/`) and the Vite dev proxy get all three rules; Rust
//! sources get only [`Rule::TlsVerificationOff`] — a URL in Rust is a default or
//! a test fixture, not the deployed value, but a switched-off verifier in Rust
//! is exactly what must never ship.
//!
//! Comment lines are not scanned: prose about `http://` is not configuration.
//!
//! Node's certificate-validation switches are NOT in this guard's vocabulary:
//! `no-insecure-browser-flags` is their one home and already denies them
//! outright, with no allow list.
//!
//! # What it cannot see
//!
//! An **implicit** plaintext default — a Prometheus scrape job with no
//! `scheme:`, a probe with no `scheme:` — has no text to match. Those are caught
//! by behaviour instead: once a listener only speaks TLS, a plaintext client of
//! it fails, loudly, in the row that flips the listener.
//!
//! # The allow list
//!
//! Every internal link is on TLS (ADR-0041), so nothing is allowed by default.
//! `scripts/guards/simple/plaintext-links.yaml` lists the matches that are not
//! internal links at all (a browser origin), per file and rule, each with its
//! reason and its exact count: a new match in a listed file fails, and so does
//! an entry whose match is gone. (While ADR-0041 was landing, a second section
//! listed the links not yet moved; its last row deleted that section and the
//! support for it.)
//!
//! Membership of the list is security policy; this module is the machinery.

use crate::common::status::emit_ok;
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use walkdir::WalkDir;

/// The allow list, beside the wrapper script.
pub const ALLOW_LIST_REL: &str = "scripts/guards/simple/plaintext-links.yaml";

/// A scope root named in [`SCOPES`] does not exist: the guard would pass on
/// nothing. A diff defect (a rename without updating `SCOPES`), so FAIL.
pub const SCOPE_MISSING_TOKEN: &str = "plaintext-links-scope-missing";
/// The allow list is missing or does not parse.
pub const ALLOW_LIST_UNREADABLE_TOKEN: &str = "plaintext-links-allow-list-unreadable";

/// What is looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    /// A plaintext URL scheme: `http://`, `grpc://`, `redis://`, `ws://`.
    PlaintextUrl,
    /// A Postgres URL that does not say `sslmode=verify-full` (libpq and sqlx
    /// default to `prefer`, which neither requires TLS nor verifies the server).
    PostgresWithoutVerifyFull,
    /// A setting that turns TLS or its verification off.
    TlsVerificationOff,
}

impl Rule {
    const fn id(self) -> &'static str {
        match self {
            Self::PlaintextUrl => "plaintext-url",
            Self::PostgresWithoutVerifyFull => "postgres-without-verify-full",
            Self::TlsVerificationOff => "tls-verification-off",
        }
    }

    /// How many times the rule matches on one line. Occurrences, not lines: a
    /// second plaintext URL added to an already-allowed line must change the count.
    fn occurrences(self, line: &str) -> usize {
        match self {
            Self::PlaintextUrl => PLAINTEXT_URL_RE.find_iter(line).count(),
            // Each URL is judged on its own text, so one URL's
            // `sslmode=verify-full` cannot excuse another on the same line.
            Self::PostgresWithoutVerifyFull => POSTGRES_URL_RE
                .find_iter(line)
                .filter(|url| !url.as_str().contains("sslmode=verify-full"))
                .count(),
            Self::TlsVerificationOff => TLS_OFF_RE.find_iter(line).count(),
        }
    }
}

const ALL_RULES: &[Rule] = &[
    Rule::PlaintextUrl,
    Rule::PostgresWithoutVerifyFull,
    Rule::TlsVerificationOff,
];
const TLS_OFF_ONLY: &[Rule] = &[Rule::TlsVerificationOff];

/// One scanned root.
struct Scope {
    /// Repo-relative file or directory.
    root: &'static str,
    rules: &'static [Rule],
    /// File-name suffixes scanned under a directory root.
    suffixes: &'static [&'static str],
    /// Repo-relative path prefixes or file-name suffixes left out.
    exclude: &'static [&'static str],
}

const CONFIG_SUFFIXES: &[&str] = &[".yaml", ".yml", ".env", ".conf", ".sh", ".json", ".tmpl"];

/// Where internal links are configured.
const SCOPES: &[Scope] = &[
    Scope {
        root: "infra/services",
        rules: ALL_RULES,
        suffixes: CONFIG_SUFFIXES,
        exclude: &[],
    },
    Scope {
        root: "infra/kubernetes",
        rules: ALL_RULES,
        suffixes: CONFIG_SUFFIXES,
        exclude: &[],
    },
    Scope {
        root: "infra/grafana",
        rules: ALL_RULES,
        suffixes: CONFIG_SUFFIXES,
        // Dashboard JSON: panel definitions, not link configuration.
        exclude: &["infra/grafana/dashboards/"],
    },
    Scope {
        root: "infra/kind",
        rules: ALL_RULES,
        suffixes: CONFIG_SUFFIXES,
        // Self-tests quote the patterns they test.
        exclude: &[".test.sh"],
    },
    Scope {
        root: "packages/web-app/vite.config.ts",
        rules: ALL_RULES,
        suffixes: &[],
        exclude: &[],
    },
    Scope {
        root: "crates",
        rules: TLS_OFF_ONLY,
        suffixes: &[".rs"],
        // This guard and its tests name the patterns.
        exclude: &["crates/dt-guard/"],
    },
];

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static PLAINTEXT_URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(http|grpc|redis|ws)://").expect("static pattern compiles"));

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static POSTGRES_URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"\bpostgres(ql)?://[^\s"']*"#).expect("static pattern compiles"));

#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "canonical-home static-regex initializer; pattern compiles at load-time or binary fails — ADR-0034 §6 + ADR-0002 §expect-over-allow"
)]
static TLS_OFF_RE: Lazy<Regex> = Lazy::new(|| {
    // A setting is `key: value`, `key = value` or `KEY=value`, with either
    // side optionally quoted (YAML, JSON, TOML, env files, shell).
    Regex::new(concat!(
        r#"(?i:\binsecure(_skip_verify)?)["']?\s*[=:]\s*["']?true\b"#,
        r#"|\b(insecureSkipVerify|tlsSkipVerify)["']?\s*[=:]\s*["']?true\b"#,
        r#"|\bsecure["']?\s*[=:]\s*["']?false\b"#,
        r"|\bdanger_accept_invalid_(certs|hostnames)\b",
        // Also `PGSSLMODE=...`.
        r#"|(?i:sslmode)["']?\s*[=:]\s*["']?(disable|allow|prefer|require|verify-ca)\b"#,
        // `-k`, also bundled with other short flags (`-sk`, `-ksS`).
        r"|\bcurl\b.*\s(-[A-Za-z]*k[A-Za-z]*|--insecure)(\s|$)",
        // A probe (`HTTP`) or a scrape job (`http`) that names plaintext explicitly.
        r#"|\bscheme["']?\s*[=:]\s*["']?(?i:http)\b"#,
    ))
    .expect("static pattern compiles")
});

/// One allow-list entry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    file: String,
    rule: Rule,
    count: usize,
    /// Why this is not an internal link. Required: an entry with no stated
    /// reason is refused.
    because: String,
}

/// The allow list.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowList {
    /// Matches that are not internal links.
    #[serde(default)]
    permanent: Vec<Entry>,
}

/// Whether a line is a comment in the language of file `rel`. Per language: in a
/// shell script a line starting with `*` is a `case` arm, not a comment.
fn is_comment(rel: &str, line: &str) -> bool {
    let t = line.trim_start();
    if rel.ends_with(".rs") || rel.ends_with(".ts") {
        t.starts_with("//") || t.starts_with("/*") || t.starts_with('*')
    } else if rel.ends_with(".json") {
        false
    } else {
        t.starts_with('#')
    }
}

/// Count matches per (file, rule) in one file's text.
fn scan_text(
    rel: &str,
    text: &str,
    rules: &[Rule],
    found: &mut BTreeMap<(String, Rule), Vec<usize>>,
) {
    for (index, line) in text.lines().enumerate() {
        if is_comment(rel, line) {
            continue;
        }
        for rule in rules {
            for _ in 0..rule.occurrences(line) {
                found
                    .entry((rel.to_owned(), *rule))
                    .or_default()
                    .push(index.saturating_add(1));
            }
        }
    }
}

fn scan(repo_root: &Path) -> Result<BTreeMap<(String, Rule), Vec<usize>>> {
    let mut found = BTreeMap::new();
    for scope in SCOPES {
        let root = repo_root.join(scope.root);
        if !root.exists() {
            eprintln!(
                "ERROR: plaintext-links scope root {} does not exist",
                scope.root
            );
            anyhow::bail!("{SCOPE_MISSING_TOKEN}");
        }
        for entry in WalkDir::new(&root).sort_by_file_name() {
            let entry = entry.with_context(|| format!("walk {}", scope.root))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(repo_root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            let in_scope = root.is_file() || scope.suffixes.iter().any(|s| rel.ends_with(s));
            let excluded = scope
                .exclude
                .iter()
                .any(|x| rel.starts_with(x) || rel.ends_with(x));
            if !in_scope || excluded {
                continue;
            }
            let text =
                std::fs::read_to_string(entry.path()).with_context(|| format!("read {rel}"))?;
            scan_text(&rel, &text, scope.rules, &mut found);
        }
    }
    Ok(found)
}

fn load_allow_list(repo_root: &Path) -> Result<AllowList> {
    let raw = std::fs::read_to_string(repo_root.join(ALLOW_LIST_REL)).map_err(|e| {
        eprintln!("ERROR: cannot read {ALLOW_LIST_REL}: {e}");
        anyhow::anyhow!("{ALLOW_LIST_UNREADABLE_TOKEN}")
    })?;
    serde_norway::from_str(&raw).map_err(|e| {
        eprintln!("ERROR: {ALLOW_LIST_REL} does not parse: {e}");
        anyhow::anyhow!("{ALLOW_LIST_UNREADABLE_TOKEN}")
    })
}

/// Compare what was found with what is allowed. Returns one message per
/// disagreement.
fn check(found: &BTreeMap<(String, Rule), Vec<usize>>, allow: &AllowList) -> Vec<String> {
    let mut problems = Vec::new();
    let mut allowed: BTreeMap<(String, Rule), usize> = BTreeMap::new();
    for entry in &allow.permanent {
        if entry.because.trim().is_empty() {
            problems.push(format!(
                "{ALLOW_LIST_REL}: the entry for {} ({}) has an empty `because`",
                entry.file,
                entry.rule.id()
            ));
        }
        if allowed
            .insert((entry.file.clone(), entry.rule), entry.count)
            .is_some()
        {
            problems.push(format!(
                "{ALLOW_LIST_REL}: {} ({}) is listed more than once",
                entry.file,
                entry.rule.id()
            ));
        }
    }
    for ((file, rule), lines) in found {
        let want = allowed.remove(&(file.clone(), *rule)).unwrap_or(0);
        if lines.len() != want {
            let at = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            problems.push(format!(
                "{file} ({}) {} occurrence(s) at line(s) {at}, {want} allowed — an internal link must use TLS \
                 and verify its peer (ADR-0041): fix the link. {ALLOW_LIST_REL} is only for matches that are \
                 NOT internal links (a browser origin); if this is one, state why there",
                rule.id(),
                lines.len()
            ));
        }
    }
    // Anything still in `allowed` matched nothing: a stale entry.
    for ((file, rule), want) in allowed {
        problems.push(format!(
            "{ALLOW_LIST_REL}: {file} ({}) allows {want} but none is present — delete the entry",
            rule.id()
        ));
    }
    problems
}

/// Entry point for `dt-guard plaintext-links`.
///
/// # Errors
///
/// A scope root is missing, the allow list is unreadable, or the tree and the
/// allow list disagree.
pub fn run(repo_root: &Path, explain: bool) -> Result<()> {
    let allow = load_allow_list(repo_root)?;
    let found = scan(repo_root)?;
    let problems = check(&found, &allow);
    if problems.is_empty() {
        emit_ok("plaintext-links-clean");
        return Ok(());
    }
    for problem in &problems {
        if explain {
            crate::common::explain::print_finding(&crate::common::explain::Finding {
                file: ALLOW_LIST_REL,
                row: 0,
                col: 0,
                policy: "plaintext-links::allow-list-mismatch",
                matched: problem,
                extras: &[],
                src_file: file!(),
                src_line: line!(),
            });
        } else {
            println!("VIOLATION: {problem}");
        }
    }
    anyhow::bail!("plaintext-links: {} violation(s)", problems.len());
}

/// Print the tree's current matches as allow-list entries, for comparing with
/// the list (`dt-guard plaintext-links --list`).
///
/// # Errors
///
/// A scope root is missing.
pub fn list(repo_root: &Path) -> Result<()> {
    for ((file, rule), lines) in scan(repo_root)? {
        println!("{file}\t{}\t{}", rule.id(), lines.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check, scan_text, AllowList, Entry, Rule, ALL_RULES};
    use std::collections::BTreeMap;

    fn found(file: &str, text: &str) -> BTreeMap<(String, Rule), Vec<usize>> {
        let mut found = BTreeMap::new();
        scan_text(file, text, ALL_RULES, &mut found);
        found
    }

    fn entry(file: &str, rule: Rule, count: usize) -> Entry {
        Entry {
            file: file.to_owned(),
            rule,
            count,
            because: "a link".to_owned(),
        }
    }

    #[test]
    fn the_real_tree_and_the_real_allow_list_agree() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        super::run(&root, false).expect("tree matches scripts/guards/simple/plaintext-links.yaml");
    }

    #[test]
    fn each_plaintext_form_is_found_and_each_tls_form_is_not() {
        for (line, rule) in [
            ("AC_URL=http://ac-service:8082", Rule::PlaintextUrl),
            ("value: \"grpc://$(POD_IP):50053\"", Rule::PlaintextUrl),
            ("value: redis://:pw@redis:6379", Rule::PlaintextUrl),
            (
                "url: postgres://u:p@postgres:5432/db",
                Rule::PostgresWithoutVerifyFull,
            ),
            (
                "url: postgresql://u:p@postgres/db?sslmode=require",
                Rule::PostgresWithoutVerifyFull,
            ),
            ("    insecure: true", Rule::TlsVerificationOff),
            ("  insecure_skip_verify: true", Rule::TlsVerificationOff),
            ("{ target: T, secure: false },", Rule::TlsVerificationOff),
            (
                ".danger_accept_invalid_certs(true)",
                Rule::TlsVerificationOff,
            ),
            (
                "curl -sk https://ac-service/health",
                Rule::TlsVerificationOff,
            ),
            (
                "curl -k https://ac-service/health",
                Rule::TlsVerificationOff,
            ),
            ("curl --insecure https://x", Rule::TlsVerificationOff),
            ("            scheme: HTTP", Rule::TlsVerificationOff),
            ("    scheme: http", Rule::TlsVerificationOff),
            ("      insecureSkipVerify: true", Rule::TlsVerificationOff),
            ("  sslmode: disable", Rule::TlsVerificationOff),
            // Quoted keys and values, `=`, and env-file spellings.
            (r#"  "tlsSkipVerify": true,"#, Rule::TlsVerificationOff),
            (r#"    scheme: "HTTP""#, Rule::TlsVerificationOff),
            ("PGSSLMODE=disable", Rule::TlsVerificationOff),
            ("INSECURE_SKIP_VERIFY=true", Rule::TlsVerificationOff),
            (r#"insecure = "true""#, Rule::TlsVerificationOff),
            (r#"  "secure": false"#, Rule::TlsVerificationOff),
        ] {
            assert!(
                found("f", line).contains_key(&("f".to_owned(), rule)),
                "{line}"
            );
        }
        for line in [
            "AC_URL=https://ac-service:8082",
            "value: rediss://:pw@redis:6379",
            "url: postgres://u:p@postgres/db?sslmode=verify-full",
            "            scheme: HTTPS",
            "    scheme: https",
            "    insecure: false",
            "secure: true",
            r#"  "tlsSkipVerify": false,"#,
            r#"    scheme: "HTTPS""#,
            "PGSSLMODE=verify-full",
            r#"if scheme == "http" {"#,
            "curl -sS --cacert ca.pem https://ac-service/health",
        ] {
            assert!(found("f", line).is_empty(), "{line}");
        }
    }

    #[test]
    fn a_postgres_url_with_sslmode_off_is_two_findings() {
        let f = found("f", "postgres://u@h/db?sslmode=disable");
        assert!(f.contains_key(&("f".to_owned(), Rule::PostgresWithoutVerifyFull)));
        assert!(f.contains_key(&("f".to_owned(), Rule::TlsVerificationOff)));
    }

    #[test]
    fn comment_lines_are_not_configuration_per_language() {
        assert!(found("a.env", "# was http://ac-service:8082\nURL=https://ac\n").is_empty());
        assert!(found("a.ts", "  // http://x\n * http://y\n").is_empty());
        // A shell `case` arm starts with `*` and is code.
        assert_eq!(found("a.sh", "  *) base=\"http://h:8080\" ;;\n").len(), 1);
        // `//` is not a comment in YAML.
        assert_eq!(found("a.yaml", "// url: http://x\n").len(), 1);
    }

    #[test]
    fn occurrences_are_counted_not_lines() {
        let f = found("a.env", "URLS=http://a:1,http://b:2\n");
        assert_eq!(f[&("a.env".to_owned(), Rule::PlaintextUrl)], vec![1, 1]);
        // One URL's verify-full does not excuse the other on the same line.
        let f = found(
            "a.env",
            "DBS=postgres://h/a?sslmode=verify-full postgres://h/b\n",
        );
        assert_eq!(
            f[&("a.env".to_owned(), Rule::PostgresWithoutVerifyFull)],
            vec![1]
        );
    }

    #[test]
    fn a_new_plaintext_url_fails_even_in_an_allowed_file() {
        let f = found("a.env", "A=http://a\nB=http://b\n");
        let allow = AllowList {
            permanent: vec![entry("a.env", Rule::PlaintextUrl, 1)],
        };
        let problems = check(&f, &allow);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("2 occurrence(s) at line(s) 1,2, 1 allowed"));
    }

    #[test]
    fn an_unlisted_file_is_allowed_nothing() {
        let problems = check(&found("new.env", "A=http://a\n"), &AllowList::default());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("0 allowed"));
    }

    #[test]
    fn an_entry_left_behind_after_its_link_moved_fails() {
        let f = found("a.env", "A=https://a\n");
        let allow = AllowList {
            permanent: vec![entry("a.env", Rule::PlaintextUrl, 1)],
        };
        let problems = check(&f, &allow);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("delete the entry"));

        // ...and a count that is merely too high fails the same way.
        let f = found("a.env", "A=http://a\n");
        let allow = AllowList {
            permanent: vec![entry("a.env", Rule::PlaintextUrl, 2)],
        };
        assert_eq!(check(&f, &allow).len(), 1);
    }

    #[test]
    fn an_entry_needs_a_reason_and_must_be_unique() {
        let f = found("a.env", "A=http://a\n");
        let mut blank = entry("a.env", Rule::PlaintextUrl, 1);
        blank.because = "  ".to_owned();
        let allow = AllowList {
            permanent: vec![blank, entry("a.env", Rule::PlaintextUrl, 1)],
        };
        let problems = check(&f, &allow);
        assert!(problems.iter().any(|p| p.contains("empty `because`")));
        assert!(problems.iter().any(|p| p.contains("more than once")));
    }

    #[test]
    fn an_unknown_key_in_the_allow_list_is_refused() {
        let parsed: Result<AllowList, _> = serde_norway::from_str(
            "permanent:\n  - file: a\n    rule: plaintext-url\n    count: 1\n    because: x\n    until: never\n",
        );
        assert!(parsed.is_err());

        // The section for links not yet on TLS is gone (ADR-0041's last row):
        // a list that still carries one is refused, not read as empty.
        let parsed: Result<AllowList, _> = serde_norway::from_str("pending: []\npermanent: []\n");
        assert!(parsed.is_err());
    }
}
