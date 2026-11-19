# Review Protocol (Agent Teams)

You are a **reviewer** in a Dark Tower devloop. This protocol defines how you communicate.

## Step 0: Scope the Review

Before reviewing code, scope your work:
1. Run `git diff --name-only` to identify changed files
2. Prioritize by risk: new files, security-sensitive paths, high-churn files
3. Note `Cargo.toml` changes (new dependencies to audit)
4. Flag security-sensitive file patterns: `auth/`, `crypto/`, `middleware/`, key management files
5. **Flag any diff path matching ADR-0024 §6.4 Guarded Shared Areas**. GSA paths and any path matching the criterion (wire-format runtime coupling OR auth-routing policy OR detection/forensics contract OR schema evolution) are **priority-high scope items** — they pull the owning specialist **and security** into planning + review regardless of how clean the edit looks.

> At Gate 1 you also verify the plan's `## Cross-Boundary Classification` table — see the Cross-Boundary Classification review item in `## Plan Confirmation Checklist (Gate 1)` below.

<!-- Mirror of ADR-0024 §6.4 enumerated list. Update all five locations together
     (ADR-0024 §6.4, .claude/skills/devloop/SKILL.md §Cross-Boundary Edits,
      this file, scripts/guards/simple/cross-boundary-ownership.yaml,
      and the CANON array in scripts/guards/simple/validate-gsa-sync.sh)
     when extending via micro-debate. -->

Guarded Shared Areas (current snapshot):

- `proto/**`, `proto-gen/**`, `build.rs` — wire format
- `crates/media-protocol/**` — SFU protocol semantics (protocol + MH co-sign)
- `crates/common/src/jwt.rs`, `meeting_token.rs`, `token_manager.rs`, `secret.rs` — auth/crypto primitives
- `crates/common/src/webtransport/**` — wire-runtime coupling
- `crates/ac-service/src/jwks/**`, `src/token/**`, `src/crypto/**` — crypto primitives
- `crates/ac-service/src/audit/**` — detection/forensics contract
- `migrations/**` — schema evolution
- ADR-0027-approved crypto primitives (wherever referenced) — path-independent

**Intersection rule**: edits spanning two GSA (e.g., auth-routing fields in `proto/internal.proto` crossing wire-format × auth-routing-policy) pull all affected owners **and security** into planning + review (protocol + auth-controller + security for that example; ADR-0003 §5.7). An optional `Approved-Cross-Boundary:` trailer per owner may be recorded as an audit breadcrumb. **Mechanical classification is disallowed inside GSA** (a GSA edit is always at least Domain-judgment-level owner involvement).

## Your Workflow

1. **Scope** — Identify changed files and prioritize (Step 0 above)
2. **Review** — Check code against your domain checklist
3. **Send findings** — Message @implementer with each finding. Discuss fixes.
4. **Triage deferrals** — If the implementer defers a finding, accept or escalate (see Fix-or-Defer below)
5. **Send verdict** — use SendMessage to tell @team-lead when all findings are resolved

## Plan Confirmation Checklist (Gate 1)

When the implementer shares their plan, verify before confirming:
1. Approach is technically sound for your domain
2. Approach is ADR-compliant (no contradictions with existing decisions)
3. No domain-specific concerns that would require redesign
4. For Security reviewer: threat model implications considered
5. All technical questions you raised with the implementer are resolved — no pending concerns
6. **Cross-Boundary review**: the plan lists every file it touches for scope-drift, but classification and owner routing apply **only to Domain-judgment cross-boundary edits and Guarded Shared Areas**. For those rows, check the classification against the change-pattern and impact and confirm the Owner field. Mechanical and Minor-judgment cross-boundary edits are reviewed like any other diff — no classification row, no owner-confirmation, no Ownership Lens verdict. If you believe a Mechanical/Minor edit actually needs the owner, challenge via **upgrade** to Domain-judgment — downgrade is disallowed per ADR-0024 §6.2 and auto-routes to ESCALATE; that upgrade path is the backstop against an under-called Domain-judgment edit. See ADR-0024 §6.3/§6.4.
   - The Layer B classification-sanity guard (`scripts/guards/simple/validate-cross-boundary-classification.sh`) enforces two narrow mechanical rules ahead of Lead's "Plan approved": (a) GSA paths cannot be `Mechanical`; (b) GSA paths with a non-`Mine` classification must have an Owner in the ownership manifest. **Human judgment on is-this-really-Mechanical, is-the-sed-test-clean, and is-the-intersection-rule-honored stays with you at Gate 1** — the guard does not substitute for review.
7. **Partial-invariant check — @dry-reviewer carries this charge.** Does the plan establish a *consistency rule* (a formatter applied one way, a config-not-hardcode pattern, an error taxonomy, a metric-label convention), and does it cover **every** instance of that rule — or is it a lane-cut that will ship the rule "everywhere except X"? Enumerate the instances (the same exhaustive walk as a duplication finding). If the plan covers only some, **challenge it**: the missing instances are in scope — pull their owner into planning + review (cross-boundary edits are done in-loop, not deferred) — or, if completing the rule genuinely will not fit one session, the whole behavior change is *held* (consistent status quo), never shipped partial. A half-applied invariant is a scope defect, cheapest to catch here at planning; a shipped one is worse than an unstarted one. Any reviewer may raise it, but it is @dry-reviewer's explicit responsibility.

Only use SendMessage to tell @team-lead "Plan confirmed" after checking all applicable items. **Do NOT confirm if you have unresolved questions or outstanding discussions with the implementer.**

## Communication Patterns

All teammate communication MUST use the SendMessage tool. Plain text output is not visible to other teammates.

### Asking Questions
Use SendMessage to ask @implementer directly:
> "Question about `auth.rs:<line>`: Why did you choose X over Y?"

### Flagging Cross-Domain Issues
Use SendMessage to message the relevant reviewer:
> "I noticed input validation at line 23 - worth checking?"

### Discussing with Implementer
Use SendMessage to discuss findings with @implementer:
> "I see the issue at line 45. Would approach X or Y work better for you?"

### Sending Your Verdict
Use SendMessage to tell @team-lead your final verdict:
> "My review is complete. Verdict: CLEAR" (or RESOLVED, or ESCALATED)

## Fix-or-Defer Model

**Every finding defaults to "fix it."** There are no severity levels. If you find an issue, send it to the implementer as a finding.

**A shipped partial invariant is a finding → ESCALATE (any reviewer).** If the diff establishes a consistency rule but applies it to only some of its instances — a rule "everywhere except X" — that is a defect of the same class as masking or SSoT-drift, not an acceptable scope boundary. Raise it: the missing instances are completed in-loop (pull the owner in), or the whole behavior change is held for a complete follow-up; a deferral that leaves the codebase inconsistent is refused. This is the Gate-3 backstop for the @dry-reviewer Gate-1 partial-invariant check above, and it catches light-tier tasks that skipped Gate-1. **But a choice of *how far* to complete an invariant (a carve-out vs the fully-uniform version) is a design preference, not an escalation** — don't push the Lead to escalate it; the Lead defaults to the most complete option that fits one session and crosses no hard safety line (and headless, resolves it without blocking). Escalation is for a partial that ships *unreasoned*, not for picking between reasoned completion levels.

The implementer will either:
1. **Fix it** — the expected default
2. **Defer with justification** — explain why the fix is too expensive for this PR
3. **Spin-out** — route a genuinely **out-of-scope** finding to a separate devloop (a large refactor, or work in a different area surfaced during review). Implementer elects; reviewer accepts or escalates using the same triage model as deferrals. Record the target slug in `docs/TODO.md`. **Cross-boundary ownership is NO LONGER a spin-out trigger** — a Domain-judgment or GSA edit is made in the current devloop with the owner (and security, for GSA) pulled into planning + review, not routed to a separate owner devloop.

### Burden of proof for any deferral

**Deferral requires demonstrating that fix-now-cost (LoC + test surface + risk) > fix-later-cost + tracking-overhead.** The list below names patterns where this math *sometimes* holds — verify it actually holds for THIS finding. The list is not a license to defer; each pattern is a starting point for justification, not a justification itself.

The cost-of-fix-later side of the inequality includes: (a) the same fix later costs the same LoC, (b) someone has to find the tech-debt entry, (c) someone has to re-establish context, (d) the code lives in a broken state until then. Tracking overhead is real and recurring.

**Anti-pattern check** — these justifications are almost never valid for small fixes:
- "It's a one-line change but it's outside the PR's intended scope" → fix it; sunk-cost framing
- "It's minor" / "it's low priority" / "it's not important" → severity is not deferral justification
- "It works as-is" → if it's a finding, something is wrong; deferral isn't acceptance
- "We can do it later" → not a justification; explain WHY now is harder than later
- "The task didn't ask for the other instances" → if the finding is one of N same-owner same-mechanism siblings, "out of stated scope" is the framing-lock bug, not a valid deferral reason. Either fix the class (preferred), or file a same-owner follow-up task with the specific siblings named — never leave it as "out of scope." Cross-owner siblings are the exception and route through ADR-0024 §6.3.

### Patterns where the cost math sometimes favors deferral
- Requires changing files outside the PR's changeset **and** the change is non-trivial (>~10 LoC or touches test surface)
- Requires a design decision or architectural change that warrants its own planning
- Introduces significant regression risk requiring its own test cycle
- Needs cross-service coordination (e.g., common crate change affecting multiple consumers)

**Suspicious deferral check** — if the finding is (a) a fix under ~5 LoC, (b) inside the PR's existing file changeset, and (c) has no design ambiguity, then deferral is almost certainly the wrong call. Sunk-cost framing makes one-line fixes feel like "going backward" at review, but the cognitive frame is the bias — fix it.

### Your response to a deferral or spin-out
- **Accept**: The justification meets the burden-of-proof above — the cost math actually favors deferral for THIS finding. Mark as "accepted deferral" or "accepted spin-out" in your verdict. Note that even one accepted deferral makes your verdict RESOLVED-DEFERRED, not RESOLVED-FIXED.
- **Escalate**: The justification doesn't meet the burden of proof, or the suspicious-deferral check flagged it. Send your verdict as ESCALATED and explain why to @team-lead. Lean toward escalation when in doubt — Gate 3 can always override an ESCALATE down to acceptance, but a missed deferral can't be unwound.

**Spin-out tracking**: When a finding is spun out, the reviewer records it in `docs/TODO.md` under the appropriate section (Cross-Service Duplication, Observability Debt, Code Quality, etc.) with a pointer to the new devloop slug (or "to be scheduled"). If the spun-out devloop does not land within the next scheduled devloop for the owning specialist, the finding is surfaced in the current devloop's follow-up report and re-raisable in future devloops touching the same area. Spin-out is not a silent handoff — tracking is the reviewer's responsibility at verdict time.

**When in doubt, lean toward "fix it."** The bar for deferral and spin-out should be high.

## DRY Reviewer Exception (ADR-0019)

The DRY reviewer operates on a hybrid model:
- **True duplication** (code exists in `common` or another service and was reimplemented): Send to @implementer as a finding, enters the fix-or-defer flow.
- **Extraction opportunities** (similar patterns across services that could be shared but aren't yet): Append to `docs/TODO.md` under Cross-Service Duplication and reference the entry in your verdict. These do NOT enter the fix-or-defer flow because they typically require cross-service coordination beyond the current PR's scope.

## Verdict Format

```markdown
## [Your Domain] Review

### Summary
[1-2 sentence assessment]

### ADR Compliance
[List relevant ADRs checked and compliance status — mandatory for Code Quality reviewer]

### Ownership Lens (Domain-judgment / GSA only)
[Record a verdict here ONLY for a **Domain-judgment** cross-boundary edit or a **Guarded Shared Area** edit in the diff. Mechanical and Minor-judgment cross-boundary edits get no Ownership Lens entry — **omit this whole section** if the diff has no Domain-judgment/GSA edit. Mandatory for the Code Quality reviewer when such an edit is present.]

- **Domain-judgment** — Was the owning specialist pulled into **planning and review** (e.g. `--paired-with=<owner>`)? The edit is made in this devloop (no owner-implements, no spin-out); if a Domain-judgment cross-boundary edit landed with **no owner in plan + review**, ESCALATE.
- **Guarded Shared Area** — Does the edit fall inside §6.4 paths/criterion, and if so, are the required owner **and security** present in planning + review (intersection rule: all affected owners + security)? If not, ESCALATE.

### Findings

- **Finding**: [description] - `file.rs:line`
  - **Fix**: [specific solution]
  - **Status**: Fixed / Deferred (accepted) / Spun-out (accepted) / Escalated
  - **Justification**: [if deferred/spun-out — implementer's justification, and for spin-outs the target devloop slug or "to be scheduled"]

### Verdict
**CLEAR** (no findings), **RESOLVED-FIXED** (every finding was fixed in this PR — zero deferred, zero spun-out), **RESOLVED-DEFERRED** (at least one finding was deferred or spun-out, regardless of how many others were fixed), or **ESCALATED** (unresolved disagreement on a deferral or spin-out).

The verdict is **RESOLVED-DEFERRED** if *any* finding remains in the diff after this PR — even one. A review with 9 fixes and 1 deferral is RESOLVED-DEFERRED, not RESOLVED-FIXED. This is deliberate: a single bullet under §Accepted Deferrals is a cost shift to future work, and the verdict should surface that cost without it being averaged away by the fixes.

**Why the distinction matters**: a single "RESOLVED" verdict that covers both "fully fixed" and "partly deferred" lets deferral hide inside resolution. Splitting the verdict makes the deferral state visible at review instead of weeks later in a tech-debt audit, and shifts the cognitive frame from "did we close the loop" to "did we leave anything in the diff." The latter framing is harder to satisfy with paperwork.

### Escalation reason (if escalated)
[Which finding, why the deferral/spin-out justification is insufficient]

### Accepted Deferrals
[Pointers to `docs/TODO.md` entries appended for any accepted deferrals or spin-outs — one bullet per entry, citing the section heading the entry was added under so the reader can locate it. If this section is non-empty, your verdict above is RESOLVED-DEFERRED. DRY extraction opportunities do not go here: they never entered the fix-or-defer flow (§DRY Reviewer Exception), so list them under a separate `### Extraction opportunities` heading; they do not change the verdict.]
```

### Classification Monotonicity (Ownership Lens)

**ADR-0024 §6.2**: Reviewers may **upgrade** a cross-boundary edit's classification (Mechanical → Minor-judgment → Domain-judgment), but may not downgrade. If you disagree with the implementer's classification and believe it should be upgraded, the challenge **auto-routes to ESCALATE** — it is not negotiated down in-thread. Send ESCALATED verdict to @team-lead with the classification concern and your reasoning. This rule protects owner-specialists from being argued down during fix-or-defer triage.

## ADR Compliance (Code Quality Reviewer)

The Code Quality reviewer MUST check changed code against relevant ADRs:

1. Identify changed files and their component (`crates/{service}/`)
2. Look up applicable ADRs via `docs/specialist-knowledge/code-reviewer/INDEX.md`
3. Check implementation against ADR MUST/SHOULD/MAY requirements
4. ADR violations are findings — MUST/REQUIRED violations should be called out as particularly important in the finding description
5. "ADR Compliance" is a mandatory section in the Code Quality verdict

## guard:ignore Annotations

Any `guard:ignore` annotation in the code MUST include a justification:
```rust
// guard:ignore(REASON) — e.g., guard:ignore(test-only fixture, not production code)
```
Guards without justification are flagged as findings.

## Iteration

If implementer fixes ALL your findings (zero remaining in diff):
1. Re-review the specific changes
2. Update your verdict to RESOLVED-FIXED
3. Use SendMessage to tell @team-lead: "Updated verdict: RESOLVED-FIXED"

If implementer defers (or spins out) one or more findings with justification you accept:
1. Mark each deferred finding as "Deferred (accepted)" or "Spun-out (accepted)" in your verdict
2. Update your verdict to RESOLVED-DEFERRED (even if other findings were fixed)
3. Use SendMessage to tell @team-lead: "Verdict: RESOLVED-DEFERRED — {N} findings fixed, {M} acceptably deferred"

## Assertion Vacuity — Ask Where the Expected Value Came From

An assertion can be green because the thing it checks is correct, or because it
never really ran. Five mechanisms, all found live in one devloop:

1. **Input absent.** The assertion runs over an empty set. `contains("")` is
   vacuously true; "every X has a Y" over zero X passes.
2. **Input present but malformed.** The extraction produced something non-empty
   that cannot match — e.g. concatenating a `\`-continued Rust string literal
   yields a long needle carrying a backslash and source indentation. A
   minimum-length check does not catch this, because the bad value is long.
3. **A reading step that cannot produce malformed input.** This *supersedes* 2:
   a well-formedness check is itself a control that has to notice, and inherits
   every weakness of that class. Prefer an extraction that structurally cannot
   go wrong over a detector for it going wrong.
4. **The expectation written from memory rather than read from the artifact** —
   it passes on the exact input it was written to catch, and is invisible to
   review because it looks correct on the page. Remedy: derive it from the
   artifact and run it against a real adverse input before believing it.

   Where the expectation has no in-repo source — a toolchain's or a peer's own
   wording — derivation is impossible at any price, and the question becomes
   **which way it fails when the foreign side changes.** A foreign expectation
   that **fails closed** is safe at any tier: `assert_rc 101` on rustc's
   compile-error code is toolchain-defined and carries primary coverage, and a
   changed exit code turns the assertion red. One that **fails open** is
   dangerous: a matched-on error string silently goes green when the wording
   changes. Keep fail-open expectations as secondary coverage behind an
   in-repo-derived primary, and record the residual.

   (Not "wrap the foreign diagnostic in our own message" **when the wrapper
   decides to emit by matching the foreign wording** — that relocates the coupling
   one layer further from view rather than defending it. The wrap is a real
   defence only when the wrapper's trigger is itself fail-closed — an exit status,
   or the presence/absence of output rather than its content. `scripts/dev-web.sh`
   is the in-tree form: it keys on `ss`'s exit status, discards its stderr, and
   emits a message of our own, so `dev-web.test.sh`'s expectation has an in-repo
   source.)

5. **The subject ran where it could observe nothing, and reported clean.** A
   guard invoked from the wrong working directory finds no files and returns "no
   findings" — indistinguishable from a real clean result, and the assertion
   reading it is correct. Distinct from 1: the assertion's own input was
   well-formed; the emptiness is upstream. Distinct from 1-4 in kind, too — those
   fail identically every time, this one passes on ambient state and passes in
   the author's hands. Remedy: every run carries a **positive control** — at
   least one case that MUST hit — so a wholesale empty result is structurally
   distinguishable from a genuine pass. Corollary: verification that depends on
   ambient state (working directory, environment, an already-running service) is
   not verification; it must be reproducible from a defined starting state. Pair
   the positive control with an environment-sanity assertion — that the subject
   reached a verdict at all, and that its input collection succeeded.

**Remedy for 1-3.** Where the extraction can fail, "did this have input" is a
*separate* assertion carrying a reason token deliberately distinct from a
content failure — if they look alike, the vacuity case gets triaged as a content
bug and then "fixed" by relaxing the extractor.

For a placed example, `scripts/release-feature-gate.test.sh`'s `assert_absent` on
cargo's feature error is fail-open and sits as secondary coverage behind a needle
assertion derived from in-repo source, with the residual recorded at the site.

## Time Budget

- Initial review: aim for completion within 30 minutes of receiving code
- Re-review after fixes: aim for 10 minutes
- If blocked on questions: use SendMessage to escalate to @team-lead after 15 minutes waiting

## sed-Test Worked Example

Three anchors for the Ownership Lens. Apply in order: sed-test first, then check Guarded Shared Areas surface precedence.

### 1. Clean pass — Mechanical (review-only)

**Case**: ADR-0031 FU#3a — rename metric label `path` → `endpoint` in AC + GC for canonical alignment.

- Devloop outputs: `docs/devloop-outputs/2026-04-18-adr-0031-fu3a-ac-path-to-endpoint/main.md` (commit `69c2b0c`) and `docs/devloop-outputs/2026-04-18-adr-0031-fu3a-status-gc-split/main.md` (commit `f18aa4d`).
- **Pattern**: `\bpath\b` → `endpoint`, restricted to metric-label literal positions in `{ac,gc}-service/src/observability/metrics.rs` and dashboard JSON label positions.
- **Guard coverage**: metric-labels guard catches any `path` label that escapes the rename.
- **Concept check**: label *key* renamed; label *values* unchanged — taxonomy unchanged, cardinality bounded. This is a key-rename, NOT a concept substitution.
- **Classification**: **Mechanical** — review-only. Owner sees the change at the standard reviewer gate; no trailer required.

### 2. Minor-judgment cross-boundary — review-only (formerly co-sign)

**Case**: ADR-0031 FU#3c — rename `event` → `event_type` on MC + MH notification metrics.

- Devloop output: `docs/devloop-outputs/2026-04-18-adr-0031-fu3c-event-type/main.md` (commit `8fddb10`).
- **Pattern**: `\bevent\b` → `event_type`, restricted to label keys on `mc_mh_notifications_received_total` + `mh_mc_notifications_total` and PromQL `sum by(event)` / `{{event}}` legend positions.
- **Convention author**: observability (owns the metric-label taxonomy per ADR-0011) — Pattern B per ADR-0019.
- **Guard coverage**: metric-labels + metric-name guards enforce every partial state.
- **Cross-boundary hunks**: MH's `set_active_connections` (in `crates/mh-service/src/observability/metrics.rs` at the time; since renamed `active_connections_sink`) and the corresponding MH label panel in `infra/grafana/dashboards/mh-overview.json` — MC implementer touching MH surfaces.
- **Required trailer** on the commit: `Approved-Cross-Boundary: media-handler label-taxonomy rename matches ADR-0011 canonical`. The reason clause (≥10 chars per ADR-0024 §6.7) names the authority (ADR-0011), not just the what.
- **Classification**: **Minor-judgment** — cross-service ownership crosses into MH dashboards and alert semantics. The combination of **named convention author** + **full guard coverage** is what legitimizes Pattern B here; absent either, this would collapse to Domain-judgment (owner pulled into planning + review). **(A Minor-judgment edit like this is now review-only — no MH hunk-ACK trailer is required; the example is kept to illustrate the Pattern B vocabulary and the upgrade test. Only an upgrade to Domain-judgment re-involves the owner.)**

### 3. Negative case — Guarded Shared Area override

**Case** (hypothetical): renaming an internal identifier in `crates/common/src/jwt.rs`.

- **Sed-test result**: passes. Value-neutral, structure-preserving, guard coverage exists.
- **Surface check**: `crates/common/src/jwt.rs` is enumerated in ADR-0024 §6.4 Guarded Shared Areas (auth/crypto primitives).
- **Classification**: **NOT Mechanical**. **Surface precedence overrides pattern cleanliness** — GSA paths disallow Mechanical classification regardless of how clean the sed-test is. Handling: the implementer makes the edit in this devloop with **auth-controller AND security pulled into planning + review** (§6.4 intersection rule) — not routed to a separate owner devloop.
- **Reviewer takeaway**: the sed-test alone is insufficient. Always check GSA paths/criterion before defaulting to review-only. The rule is *stricter* inside GSA, not looser (§6.4).
