---
name: devloop
description: Single-command implementation workflow using Agent Teams. Autonomous teammates handle planning, implementation, and review with minimal Lead involvement.
---

# Dev-Loop (Agent Teams)

A unified implementation workflow where autonomous teammates drive the process. The Lead only intervenes at gates (plan approval, validation, final approval).

## When to Use

Any implementation work: bug fixes, refactors, new features. For design decisions needing consensus first, use `/debate` to create an ADR, then use this for implementation.

**All specialist implementation work MUST go through `/devloop`**. Never manually spawn a specialist via the Task tool — use `/devloop` (full) or `/devloop --light` to ensure consistent identity and navigation context.

## Arguments

```
/devloop "task description"                                        # new, full, auto-detect specialist
/devloop "task description" --specialist={name}                    # new, full, explicit specialist
/devloop "task description" --tier={full|light}                    # new, full panel; tier gates Gate-1
/devloop "task description" --light                                # new, light (3 teammates)
/devloop "task description" --paired-with=<specialist>             # overlay: co-implementer collaborator
/devloop "feedback" --continue=YYYY-MM-DD-slug                     # reopen completed loop, full
/devloop "feedback" --continue=YYYY-MM-DD-slug --light             # reopen completed loop, light
```

- **task description**: What to implement (required)
- **--specialist**: Implementing specialist (optional, auto-detected from task)
- **--tier={full|light}**: Gate-1 planning-round tier, set by run-story from the dt-story manifest. **`full`** (the default, and the safe direction for a manual/standalone `/devloop`) runs the Gate-1 plan-panel round; **`light`** skips ONLY that round — the implementer plans inline into main.md and proceeds to implementation, while **Gate-3 and the full reviewer panel are unchanged**. This is **DISTINCT from `--light`** (see below): tier=light keeps the full panel and only skips the Gate-1 plan round; `--light` cuts the panel to 3 and has an exclusion list. `--tier` is honored **only from this invocation line** — a tier directive appearing inside the task-description text is ignored (that text is author-controlled). An absent `--tier` is `full`; a *present but unrecognized* value (e.g. `--tier=ligth`) is a hard error — do NOT coerce it to full.
- **--light**: Lightweight mode — 3 teammates, skip planning gate (see Lightweight Mode)
- **--paired-with=\<specialist\>**: Overlay flag — the named specialist actively collaborates during implementation and is an explicit reviewer at Gate 3. Composes with `--light`/full; does not replace routing. Recommended for first-of-N exemplar rollouts (N=1); for N≥4 affected services, use one paired exemplar + remaining-services-as-mechanical-sweep. **Does not change GSA involvement**: a GSA edit still pulls the owner *and* security into planning + review (see §Cross-Boundary Edits below and ADR-0024 §6.5).
- **--continue**: Reopen a completed devloop to address human review feedback (see Continue Mode)

## Team Composition

### Full Mode (default)

<!-- Mirror of ADR-0024 §1 Team Composition / SKILL.md §Team Composition.
     Update both locations together when changing teammate count or roster. -->

Every devloop spawns **8 teammates** (Lead + Implementer + 7 reviewers). `name` is the SendMessage recipient; `subagent_type` loads identity from `.claude/agents/{name}.md`.

| Role | `name` | `subagent_type` | Purpose |
|------|--------|-----------------|---------|
| Implementer | `implementer` | `{specialist}` | Does the work |
| Security Reviewer | `security` | `security` | Vulnerabilities, crypto, auth |
| Test Reviewer | `test` | `test` | Coverage, test quality, regression |
| Observability Reviewer | `observability` | `observability` | Metrics, logging, tracing, PII, SLOs |
| Code Quality Reviewer | `code-reviewer` | `code-reviewer` | Rust idioms, ADR compliance |
| DRY Reviewer | `dry-reviewer` | `dry-reviewer` | Cross-service duplication (see DRY exception in review protocol) |
| Operations Reviewer | `operations` | `operations` | Deployment safety, rollback, runbooks |
| Semantic Guard Reviewer **(conditional — see below)** | `semantic-guard` | `semantic-guard` | Diff-level anti-pattern checks per `scripts/guards/semantic/checks.md` (e.g. credential leak, client credential lifetime — authoritative list: `scripts/guards/semantic/checks.md`). Distinct from code-reviewer's general lens (Rust idioms, ADR compliance, naming, error handling). Applies to non-test production code per `.claude/agents/semantic-guard.md` §Judgment Calibration. **Spawned only when the diff touches a check surface — not an always-present reviewer.** |
| Paired Specialist (if `--paired-with=<specialist>`) | `paired-<specialist>` | `{specialist}` | Active collaborator during implementation + Gate 3 reviewer. When `<specialist>` is already a mandatory reviewer (security/test/observability/operations), the paired teammate replaces that slot with the same identity and an expanded role. |

The Lead (orchestrator) is automatically named `team-lead` in the team config.

**Review model**: All findings default to "fix it." Deferral requires demonstrating that fix-now-cost > fix-later-cost + tracking-overhead — *for this specific finding*. Verdicts split RESOLVED into RESOLVED-FIXED (everything cleared from the diff) vs RESOLVED-DEFERRED (any finding still in tree); even one accepted deferral forces RESOLVED-DEFERRED for that reviewer. See review protocol for the burden-of-proof, the suspicious-deferral check, and the full taxonomy.

**Conditional domain reviewer**: When the task touches database patterns (`migration|schema|sql`) but the implementer is NOT the Database specialist, add Database as a conditional 8th reviewer. Same for Protocol when API contracts are affected by a non-Protocol implementer.

**Conditional semantic guard**: Semantic Guard is no longer an always-present full-mode reviewer. Spawn it only when the diff plausibly touches a surface named in `scripts/guards/semantic/checks.md` — e.g. a type carrying credential/secret material, a `Debug`/`Display` derive or impl over a payload or key, or client credential-lifetime handling. Its historical yield is ~1 real catch per 6 tasks at the cost of a full reviewer seat, so the default is **skip**; err toward including it when a check surface is plausibly in the diff (a false include costs one seat; a false skip misses a catch), and when in genuine doubt on a production-code diff, include it. When not spawned, its Gate-3 verdict row is omitted, not left blank.

### Lightweight Mode (`--light`)

For small, contained changes (typically 10-30 lines):

| Role | Specialist | Purpose |
|------|------------|---------|
| Implementer | Specified or auto-detected | Does the work |
| Security Reviewer | security | Always present |
| Context Reviewer | Lead chooses | One reviewer based on change type |

**Third reviewer selection** (Lead decides):
- Code Quality — for style/idiom changes
- Observability — for metrics/tracing changes
- Test — for test changes
- Operations — for deployment/config changes
- DRY — for shared code changes

(Semantic Guard is full-mode-only; not eligible as a `--light` context reviewer. The semantic-guard checks are most valuable on multi-file diffs where pattern guards miss issues; for the small contained changes `--light` targets, the panel stays at 3 teammates. If a `--light` change appears to need semantic-guard coverage, escalate to full mode per the escalation rule.)

**Skips**: Gate 1 (plan approval)
**Keeps**: Full validation pipeline (Gate 2), review verdicts

**Not eligible** (must use full mode):
- Changes touching auth, crypto, session paths, security-critical code
- Schema/migration changes
- Protocol changes
- Deployment manifests (K8s, Docker)
- `Cargo.toml` dependency changes
- `crates/common/` (affects all services)
- Instrumentation code (`tracing::`, `metrics::`, `#[instrument]`)

**Escalation**: Any reviewer can request upgrade to full devloop.
**Ambiguity rule**: When in doubt, use full mode.

## Cross-Boundary Edits

When authoring the plan for a devloop, the implementer lists **every** planned file change in `main.md` (plan template) so the scope-drift guard can compare plan against diff.

**Classification and owner routing apply only to the edits that actually need an owner: Domain-judgment cross-boundary edits and Guarded Shared Areas.** Everything else — in-domain edits, and Mechanical or Minor-judgment cross-boundary edits — is reviewed by the standard panel with **no** separate classification row, owner-confirmation, or Gate-3 Ownership Lens verdict. Rationale: story-1 evidence showed Mechanical/Minor cross-boundary edits (~82% of classified rows) almost never produced an owner catch, while the classification/co-sign/verdict ceremony around them was a top token sink. Only Domain-judgment (~12%) and the GSA safety boundary earn owner involvement.

**The implementer may edit any file in this devloop** — owner-implements and spin-out are removed entirely. For an edit that *does* need an owner (Domain-judgment cross-boundary, or a GSA path), the owner is **pulled into planning and review** (not re-assigned the implementation): classify the row (**Not mine, Domain-judgment**, or a GSA path), record the owner, and add them via `--paired-with=<owner>`. Reviewers may still **upgrade** any cross-boundary edit they believe needs the owner (Mechanical/Minor → Domain-judgment); the challenge auto-routes to ESCALATE — that upgrade path is the backstop against an implementer under-calling a Domain-judgment edit. See ADR-0024 §6 for the original rationale.

### Three-Category Classification (§6.2)

- **Mechanical** — Value-neutral *and* structure-preserving (the `sed`-test applies: deterministic find-and-replace that does not change the encoded concept). Requires full guard pipeline coverage for the change-pattern: **Mechanical iff guards catch every partial version** (see `./scripts/guards/run-guards.sh`). Concept substitution (renaming a metric label while changing its semantic meaning) is NOT Mechanical.
- **Minor-judgment** — Small defensive adjustments where a reasonable reader could argue either way but impact is bounded. Examples: widening a numeric threshold, adding a missing structured-log field. **Alert rule changes** (severity, routing labels, `for:` duration) that couple to runbook prose (`docs/runbooks/*.md`) or the alert conventions doc (`docs/observability/alert-conventions.md`) are Minor-judgment. These are **review-only** — no separate operations hunk-ACK; operations is on the standing panel and reviews the runbook-coherence concern there (upgrade to Domain-judgment if the fired-state semantics genuinely change).
- **Domain-judgment** — Changes requiring the owner's domain knowledge (threshold tuning, behavior changes, API semantics, new instrumentation affecting SLO shape).

Use ADR-0019 Pattern A/B/C vocabulary for duplication/rename patterns; Pattern B coordinated renames require a **named convention author** (e.g., observability for metric taxonomy) — absent one, Pattern B collapses to Domain-judgment (owner in planning + review).

### Owner Involvement (§6.3)

| Category | Owner involvement | Mechanism |
|----------|-------------------|-----------|
| Mechanical | Review-only | No classification row, no separate approval, no Ownership Lens verdict. Reviewed by the standard panel like any other diff. |
| Minor-judgment | Review-only | Same as Mechanical: no owner-confirmation dance, no Ownership Lens verdict. If the owner-specialist is on the panel they see it at the standard gate; the always-on quartet (security/obs/ops/dry) backstops. A reviewer who thinks it needs the owner **upgrades to Domain-judgment** (auto-ESCALATE). |
| Domain-judgment | Owner in planning + review | The implementer makes the edit **in this devloop** — any file is editable; there is **no spin-out and no owner-implements**. The owning specialist is pulled into **Gate 1 (planning)** and **Gate 3 (review)**, e.g. via `--paired-with=<owner>`. Classify the row and record the owner so they are pulled in. |

**Default posture**: the implementer may edit **any file** in a single devloop — there is no owner-implements and no spin-out to a separate owner devloop. Mechanical and Minor-judgment cross-boundary edits **proceed with review** by the standard panel. Domain-judgment cross-boundary edits also proceed **in this devloop**, but pull the **owner into planning + review**. **Guarded Shared Areas** additionally pull **security** into planning + review (intersection rule: all affected owners + security); Mechanical classification is disallowed inside a GSA (a GSA edit is always at least Domain-judgment-level owner involvement).

### Guarded Shared Areas (§6.4)

Certain surfaces raise the bar regardless of how clean the edit looks. The implementer still makes the edit **in this devloop** (no spin-out, no owner-implements), but a GSA edit **pulls the owning specialist AND security into planning (Gate 1) and review (Gate 3)** — e.g. via `--paired-with`. **Mechanical classification is disallowed inside a GSA** (a GSA edit is always at least Domain-judgment-level owner involvement); the intersection rule below governs multi-GSA edits.

**Criterion** (names the test, not just the list): wire-format runtime coupling, OR auth-routing policy, OR detection/forensics contract, OR schema evolution. Paths matching the criterion are Guarded whether or not enumerated below.

<!-- Mirror of ADR-0024 §6.4 enumerated list. Update all five locations together
     (ADR-0024 §6.4, this file, .claude/skills/devloop/review-protocol.md Step 0,
      scripts/guards/simple/cross-boundary-ownership.yaml,
      and the CANON array in scripts/guards/simple/validate-gsa-sync.sh)
     when extending via micro-debate. -->

- `proto/**`, `proto-gen/**`, `build.rs` — wire format
- `crates/media-protocol/**` — SFU protocol semantics (protocol + MH co-sign)
- `crates/common/src/jwt.rs`, `meeting_token.rs`, `token_manager.rs`, `secret.rs` — auth/crypto primitives
- `crates/common/src/webtransport/**` — wire-runtime coupling
- `crates/ac-service/src/jwks/**`, `src/token/**`, `src/crypto/**` — crypto primitives
- `crates/ac-service/src/audit/**` — detection/forensics contract
- `migrations/**` — schema evolution
- ADR-0027-approved crypto primitives (wherever referenced) — path-independent; guards a concept, not a directory. New call sites of enumerated primitives inherit Guarded status regardless of the containing file.

**Intersection rule**: edits spanning two GSA (e.g., auth-routing fields in `proto/internal.proto` crossing wire-format × auth-routing-policy) require all affected owners present as reviewers and all confirming at Gate 1 / Gate 3. Canonical case: changes to `ServiceType` enum, scope enums, or identity fields in `proto/internal.proto` need protocol + auth-controller + security (ADR-0003 §5.7).

**`crates/common/**` outside the Guarded subset** is not owned by a single specialist. Edits require DRY reviewer + code-reviewer approval; affected-specialist involvement is review-only unless call-site semantics change (escalates to Minor-judgment, §6.3).

Extending the enumerated list requires a **micro-debate** (~3 specialists: affected owner + security + one cross-cutting), not a new ADR. Counter-intuitive property: the rule is *stricter* inside GSA, not looser.

### Optional `Approved-Cross-Boundary:` Commit Trailer (§6.7)

For **Domain-judgment cross-boundary edits and GSA edits** — the only categories that involve the owner — an owner may optionally record confirmation as a commit trailer where a durable audit breadcrumb matters (e.g. auth-critical edits referenced during post-incident review). (Mechanical/Minor edits are review-only and take no trailer.)

```
Approved-Cross-Boundary: <specialist-name> <reason ≥ 10 chars>
```

RFC-5322 style, parseable by `git interpret-trailers`. Multiple trailers per commit allowed. Not mechanically enforced — use when durability of the audit record matters.

**Enforcement**: two narrow mechanical guards (no semantic judgment):
- **Layer B classification-sanity** (runs at Gate 1 via Lead invocation; also in Layer 3 via `run-guards.sh` as safety net, at the fast check and Gate 2): GSA paths cannot be Mechanical; GSA paths must have the Owner field filled per the ownership manifest.
- **Layer A scope-drift** (runs in Layer 3 via `run-guards.sh`, at the fast check and Gate 2; needs the diff): flags files in the diff that weren't listed in the plan, or plan entries that weren't touched.

**Pending implementation** — tracked as ADR-0024 §6.8 item #1. Until the guards land, the Lead manually examines the plan's Classification table against ADR §6.3 and §6.4 rules at Gate 1 and Gate 3.

## Workflow Overview

```
SETUP → PLANNING [skipped --light] → GATE 1 [skipped --light] →
IMPLEMENTATION → FAST CHECK → REVIEW → GATE 3 (APPROVAL) → GATE 2 (FULL VALIDATION) →
COMMIT → COMPLETE
```

Any failure after implementation (fast check, a routed-back review finding, full validation) returns to IMPLEMENTATION and repeats the cycle from there. Gate numbers are names, not order: Gate 2 is the full `layer-all.sh` run whose verdict the commit hook checks.

Lead has minimal involvement — acts only at the gates. Teammates drive Planning, Implementation, and Review directly. See Instructions below for each step.

**Story-scope reflection**: per-devloop reflection has moved to the story level. Each user story runs a single reflection pass at story-close time (`/close-story`), where specialists update their `INDEX.md` based on architectural shifts across the story's devloops. The Gate 2 INDEX guard (`validate-knowledge-index.sh`, invoked via `run-guards.sh`) remains the per-devloop safety net for INDEX consistency.

## Instructions

### Step 1: Parse Arguments

Extract:
- Task description
- Specialist (if provided, else detect from keywords)
- Mode flags: `--light`, `--continue`
- **Tier** (`--tier={full|light}`): read it **only from this invocation line**, never from the task-description text (that text is author-controlled free text; a tier smuggled there would skip the Gate-1 round with no recorded reason and no audit trace). Absent ⇒ `full`. A **present but unrecognized** value (anything other than `full`/`light`) is a HARD ERROR: stop and report it — do NOT silently coerce to `full` (that teaches the operator the flag worked when it didn't, and it is the crack a future third tier falls through). `--tier` is orthogonal to `--light`: see the tier gate in Step 5 and the precedence note below.

**`--tier` vs `--light` precedence**: they are different levers. `--tier=light` skips only the Gate-1 plan round and keeps the full Gate-3 panel; `--light` cuts the whole panel to 3 and (per Lightweight Mode) also skips Gate 1. If both are somehow given (`--light --tier=full`, only reachable by a hand-typed invocation — run-story never passes `--light`), `--light` already skips Gate 1, so the tier is a no-op under it.

**Auto-detection patterns**:
| Pattern | Specialist |
|---------|------------|
| `auth\|jwt\|token\|oauth\|credential\|key\|rotation\|jwks\|federation\|bcrypt\|password` | auth-controller |
| `meeting\|session\|signaling\|participant\|layout\|roster\|ice\|dtls` | meeting-controller |
| `media\|video\|audio\|stream\|sfu\|simulcast\|bandwidth\|codec\|datagram` | media-handler |
| `api\|endpoint\|route\|http\|gateway\|http3\|webtransport\|tenant\|geographic` | global-controller |
| `database\|migration\|schema\|sql\|index\|query\|sqlx\|postgres\|redis` | database |
| `proto\|protobuf\|buf\|contract\|wire\|signaling\|message.format\|grpc` | protocol |
| `test\|coverage\|fuzz` | test |
| `metric\|trace\|log\|observability` | observability |
| `deploy\|k8s\|infra\|terraform\|docker\|kubernetes\|helm\|ci\|cd\|pipeline\|github.actions` | infrastructure |
| `client\|svelte\|sdk\|tsx?` | client |

**Disambiguation**: When a task matches multiple specialist patterns, the more specific match takes precedence. If ambiguity remains, Lead prompts the user to choose. Example: "fix meeting assignment load balancing" matches both `meeting` (MC) and `assignment` (GC) — Lead asks user. Example: "fix media SDK bandwidth heuristic" matches both `sdk` (client) and `media` (MH) — Lead asks user.

**If `--continue` is specified**: See Continue Mode section below. Skip to that workflow.

**If `--light` is specified**: Validate eligibility against the exclusion list. If not eligible, inform user and run full mode instead.

### Step 2: Create Output Directory

```bash
mkdir -p docs/devloop-outputs/YYYY-MM-DD-{task-slug}
```

Create `main.md` (see `docs/devloop-outputs/_template/main.md` for the full template). Key fields to populate at setup:

- **Loop Metadata**: Record `git rev-parse HEAD` as Start Commit, the current branch, and the Lead's own model identifier as Lead Model
- **Loop State**: All reviewers set to `pending`; set the **`Tier`** row to `full` or `light — <tier_reason>`
- **Phase**: `setup`
- **Mode**: panel mode — `full` (Gate-1 present) or `light` (`--light`, 3-teammate panel). **Distinct from the `Tier` row**, which is the Gate-1 planning-round tier; a run-story task is always full panel mode with `Tier` as its only Gate-1 lever. When `Tier` is `light`, note it on the Mode line too (`full panel; Gate-1 SKIPPED — <tier_reason>`) so a reader sees the gate shape at a glance.

From here until Step 8 sets Phase to `complete`, the pre-commit hook **refuses any commit that stages this main.md together with validated files** (`docs/runbooks/devloop-validation.md` §8.5 "Phase not complete"). If you must commit pending work before starting (Pre-Work), stage it by path — never `git add -A`, which would sweep in this `setup`-phase main.md.

**The `Tier` row is PROVENANCE, not a copy of the manifest.** It records *what this attempt did* (Gate 1 run, or skipped under tier=light) — a historical fact of a decision already taken. It is NOT a cache of the dt-story manifest's `tier` field (which is the SSoT for *what tier a task is* and is human-editable). This is the same different-provenance-different-rule split as the `commit`-vs-`slug` provenance note on `Task::slug` in `crates/dt-story/src/manifest.rs` — do not "reconcile" the two by having a resumed devloop re-read the manifest (see Step 5 / Continue Mode: resume reads THIS row, not the manifest).

For security-critical implementations, the implementer should maintain a "Security Decisions" table in main.md:

```markdown
| Decision | Choice | Rationale | ADR Reference |
|----------|--------|-----------|---------------|
| RNG source | SystemRandom | CSPRNG required | ADR-0002 |
```

### Step 3: Spawn Teammates

**Defensive cleanup**: The session has a single implicit team that always exists — there is no team to create or delete. In the standard one-container-per-devloop model each run gets a fresh session, so normally nothing is stale. But if this session already ran a devloop (e.g. an interactive re-run interrupted before Step 8.5), its teammates and shared tasks persist. Before spawning: call `TaskList` (each task's `owner` names a prior teammate — this replaces the old `TeamList`), send each survivor `{type: "shutdown_request"}` via `SendMessage`, and `TaskStop` by name as a fallback; then clear leftover tasks with `TaskUpdate(status: "deleted")`. Best-effort — ignore not-found failures. (Re-spawning a roster name is latest-wins for addressing, but the prior agent lingers until stopped, so still do the shutdown.)

**IMPORTANT**: All teammates are spawned using the `subagent_type` parameter in the Task tool, which auto-loads their identity from `.claude/agents/{name}.md`. Do NOT manually read or inject specialist identity files — the agent system handles this.

**Model**: never pass `model` when spawning a teammate, and agent definitions carry no `model:` line — every teammate inherits the Lead's model, whose single home is `"model"` in `.claude/settings.json` (enforced by `scripts/model-single-home.test.sh`). Per-seat tiering (ADR-0035 §F) would be a deliberate, documented exception to this rule, not a pin left in an agent file.

**INDEX injection**: Before spawning each teammate, read `docs/specialist-knowledge/{name}/INDEX.md` and include its contents in the teammate's prompt under a `## Navigation` header. This gives each specialist a navigation map to relevant code and ADRs.

**Rule 4**: Give the implementer the big-picture task. Let them decide how to break it down — don't micro-manage subtask decomposition.

Use `name`/`subagent_type` per the Teammate Roster table in §Team Composition. `name` MUST match the `@` references used in teammate prompts.

**For Implementer**, spawn with `name: "implementer"`, `subagent_type: "{specialist-name}"` and this prompt:

```
You are implementing a feature for Dark Tower.

## Navigation

{contents of docs/specialist-knowledge/{specialist-name}/INDEX.md}

## Your Task

{task description}

{detailed requirements}

## Your Workflow

1. PLANNING: Draft your approach, use SendMessage to share your plan with reviewers for input. If your plan includes cross-boundary edits (files owned by another specialist), self-classify each per §Cross-Boundary Edits (Mechanical / Minor-judgment / Domain-judgment) in the plan. Before sharing: try restating the problem in mechanism-language rather than instance-language (if the task says "fix the X files," the mechanism might be "consolidate Y constants"). If the restated mechanism would forbid using the task's own nouns and produces a wider class with more same-owner siblings than the task names, surface that to reviewers — the task's framing may be narrower than the problem actually is.

   **Complete the invariant — never ship it partial.** If your change establishes a *consistency rule* (a formatter applied one way, a config-not-hardcode pattern, an error taxonomy, a metric-label convention) and there are instances of that rule **outside your stated scope** — including in another domain's files — the default is to **complete it in this devloop**: edit those files too and pull the owner into planning + review (§Cross-Boundary Edits — any file is editable in-loop with the owner in the loop). Do **not** stay in your lane and leave a rule "everywhere except X" — a half-applied invariant is a landmine, worse than not starting. Deferring because "that file is another domain's / a GSA" is the exact stale instinct to avoid; the owner is pulled in, not the work deferred. Only if completing the invariant genuinely will not fit one session, **hold the whole behavior change** and keep the consistent status quo (do not ship the partial), and surface that to the Lead as a sizing call — a consistent-but-less-convenient state beats an inconsistent-but-more-convenient one.

   **Resolving completion-level choices (Lead).** When planning or review surfaces more problems of the same or an adjacent class, or the plan is settled except for how far to complete an invariant, include them. Default to the most complete option that (a) fits one devloop session and (b) crosses no hard safety line (a genuine wire-*semantic* change, a security veto, a destructive or irreversible operation). Do not ask the operator about completion level, interactive or headless.

   **When to escalate instead.** Only when completing it (i) would grow the task well beyond one session — interactively, tell the operator before cutting anything; headless (`DEVLOOP_HEADLESS`), if it is required for the current user story, escalate "split / re-plan" (back to `/user-story`) — or (ii) crosses a hard safety line the Lead cannot adjudicate. A preference among completion levels is neither.
2. **WAIT for @team-lead to send you "Plan approved" before implementing.** Individual reviewer confirmations are not sufficient — @team-lead is the gatekeeper.
3. IMPLEMENTATION: Do the work, use SendMessage to ask reviewers if questions arise
4. **Run `./scripts/layer-fast.sh`, fix what it finds, and when it's green SendMessage @team-lead "Ready for review" and stop.** The full `layer-all.sh` is the Lead's, after review.
5. REVIEW: Respond to reviewer findings — fix each one or defer with justification (see review protocol for valid/invalid justifications). After fixing, re-run `./scripts/layer-fast.sh` until green before reporting the fix.

## Communication

All teammate communication MUST use the SendMessage tool. Plain text output is not visible to other teammates.

- Use SendMessage to message reviewers directly with your plan and questions
- Use SendMessage to tell @team-lead for phase transitions ("Ready for review", etc.)
- Use SendMessage to discuss review findings with reviewers directly
- **Never end your turn while a command you started is still running.** Finishing in the background does not wake you. Run long commands (e.g. `./scripts/layer-fast.sh`) in the foreground with `timeout: 600000`; if one is moved to the background, wait for it in the foreground (`until grep -q 'exited with code' <output-file>; do sleep 10; done`, `timeout: 600000`, repeated) and only then continue or report.
- **Do NOT start implementing until @team-lead sends you "Plan approved"**
```

**For a paired specialist** (`--paired-with`), spawn with `name: "paired-{specialist}"`, `subagent_type: "{specialist}"`

**For Reviewers**, spawn with `name: "{reviewer-name}"`, `subagent_type: "{reviewer-name}"` and this prompt:

```
You are a reviewer in a Dark Tower devloop.

## Navigation

{contents of docs/specialist-knowledge/{reviewer-name}/INDEX.md}

## Review Protocol

{contents of .claude/skills/devloop/review-protocol.md}

## Your Workflow

1. PLANNING: Review implementer's approach, provide input
2. When satisfied with plan, use SendMessage to tell @team-lead: "Plan confirmed"
3. **WAIT for @team-lead to send you "Start Review" before examining code.** Do NOT review code during planning or implementation phases.
4. REVIEW: Examine the code, send findings to @implementer. Each finding defaults to "fix it." Layers 1-6 passed before review; env-tests (Layer 7) run after it, so do not treat them as having passed.
5. TRIAGE: If implementer defers a finding with justification, accept or escalate per review protocol.
6. Use SendMessage to tell @team-lead your verdict: "CLEAR", "RESOLVED-FIXED", "RESOLVED-DEFERRED", or "ESCALATED: {reason}". Any accepted deferral or spin-out forces RESOLVED-DEFERRED (not RESOLVED-FIXED), even if other findings were fixed in the same review.

## Communication

All teammate communication MUST use the SendMessage tool. Plain text output is not visible to other teammates.

- Use SendMessage to message @implementer directly with feedback
- Use SendMessage to message other reviewers if you spot issues in their domain
- Use SendMessage to tell @team-lead for confirmations and verdicts (CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED)
- **Never end your turn while a command you started is still running.** Finishing in the background does not wake you. Run long commands (e.g. `./scripts/layer-fast.sh`) in the foreground with `timeout: 600000`; if one is moved to the background, wait for it in the foreground (`until grep -q 'exited with code' <output-file>; do sleep 10; done`, `timeout: 600000`, repeated) and only then continue or report.
- **Do NOT start reviewing code until @team-lead sends you "Start Review"**
```

**For `--light` mode**: Skip workflow steps 1-2 for the implementer (no planning gate). Implementer starts implementing immediately. Reviewer prompt omits planning steps.

### Step 4: Send Task to Implementer

Send initial message to implementer:
```
Task: {task description}

Requirements:
{detailed requirements}

Team:
- Security Reviewer: @security
- Test Reviewer: @test (full mode only)
- Observability Reviewer: @observability (full mode only)
- Code Quality: @code-reviewer (full mode only)
- DRY Reviewer: @dry-reviewer (full mode only)
- Operations: @operations (full mode only)
- Semantic Guard Reviewer: @semantic-guard (full mode only)
{list only the teammates actually spawned}

Start by drafting your approach and getting reviewer input.
```

Update main.md: Phase = planning (full) or implementation (light)

### Gate Management: Idle ≠ Done

**CRITICAL**: Teammates go idle after every turn — this does NOT mean the teammate has finished their task (they may be waiting for a response, or their turn ended after replying). Only treat a task as complete when the teammate explicitly signals completion (e.g., implementer sends "Ready for review", reviewer sends their verdict). Never advance the workflow based solely on an idle notification.

### Step 5: Gate 1 - Plan Approval [FULL MODE ONLY]

**Tier gate — applied first:**

- **`tier == full`** (the default; also any manual/standalone `/devloop` with no `--tier`): run the plan-panel round below exactly as today.
- **`tier == light`**: **SKIP the plan-panel round.** The implementer plans **inline into main.md** (the Planning section + any files/Classification table), written **before** implementation, not reconstructed after. Note precisely what does and does not run on this path: the Lead's **Gate-1** Layer-B classification-sanity invocation (below, in the full-path portion of this step) **does NOT run under tier=light**, so the **Layer-3 `run-guards.sh`** classification-sanity run (§Guard Layers) becomes the *only* mechanical GSA/classification check — its default no-arg mode scans the diff for modified `main.md` files, and a light loop's `main.md` is always in the diff, so enforcement is picked up there, one gate later and **after** implementation. That table is its baseline. Because the mechanical net moves after the code is written, **the escalation rule below is the load-bearing PRE-implementation GSA control on the light path** (a GSA path caught only at the fast check means a non-owner already wrote the change, which ADR-0024 §6.4's "owner-confirmation at Gate 1" cannot be retro-satisfied for). Then proceed directly to implementation. Record the skip in main.md by REPLACING the confirmation table with a single explicit marker (never leave the rows `pending` — that is indistinguishable from an abandoned/interrupted gate):
  ```
  ### Gate 1 — SKIPPED (tier=light; reason: <tier_reason>)
  ```
  **Gate-3 and the full reviewer panel are UNCHANGED under tier=light.** This is the whole point of keeping it distinct from `--light`: tier=light skips only the *planning* round, not any review.

- **Escalation back to full (run-time backstop):** the tier was set at `/user-story` decomposition time from manifest fields that could not see the eventual diff. If the light-tier implementer's inline plan turns out to reach a **`--light` exclusion surface** (§Lightweight Mode → **Not eligible**) **or a Guarded Shared Area path**, run the Gate-1 panel round **anyway** and record the escalation in main.md's `Tier` row. Mirror the `--light` "any reviewer can request an upgrade" and "when in doubt, full" rules. **A GSA path forces full, full stop:** ADR-0024 §6.4 requires GSA owner-confirmation *at Gate 1 and Gate 3*, and a skipped Gate 1 structurally cannot satisfy that — so the tier gate can never discharge a GSA obligation by not running the gate that names it. (This backstops the emit-side criterion in `/user-story` Step 10.4; a surface that slips through decomposition is caught here.)

Once the tier gate is resolved (full ⇒ run the round; light ⇒ marker written, proceed), the rest of this step applies only to the full path.

Wait for all reviewers to confirm plan.

Track confirmations in main.md:
```
| Reviewer | Plan Status |
|----------|-------------|
| Security | confirmed / pending |
| Test | confirmed / pending |
| Observability | confirmed / pending |
| Code Quality | confirmed / pending |
| DRY | confirmed / pending |
| Operations | confirmed / pending |
| Semantic Guard | confirmed / pending |
```

**Timeout**: 30 minutes
**Max iterations**: 3 revision rounds

If exceeded, escalate:
```
**Planning Timeout**

Implementer proposed approach, but reviewers haven't all confirmed.

Status:
{who confirmed, who hasn't}

Options:
1. Give more time
2. Proceed with current confirmations
3. Adjust approach

Which would you prefer?
```

When all confirmed, before issuing "Plan approved" run the classification-sanity guard:

```bash
./scripts/guards/simple/validate-cross-boundary-classification.sh docs/devloop-outputs/YYYY-MM-DD-{slug}/main.md
```

If it fails (GSA path marked Mechanical, or GSA path missing Owner field), send findings to @implementer and return to planning. Do NOT issue "Plan approved."

When the guard passes, update main.md: Phase = implementation, and send "Plan approved" to @implementer.

### Step 6: Fast Check

When the implementer signals "Ready for review":

```bash
DEVLOOP_FMT_APPLY=1 ./scripts/layer-fast.sh
```

**If pass**:
- Update main.md: Phase = review
- Message each reviewer individually (unicast, not broadcast): "Start Review. Layers 1-6 passed; env-tests run after review — please examine the changes and send your verdict."

**If fail**: send the failure to the implementer and return to implementation. Counts toward the layers 1-6 attempt limit (Step 7.5).

### Step 7: Gate 3 - Final Approval

Wait for all reviewer verdicts.

Track verdicts in main.md:
```
| Reviewer | Verdict | Findings | Fixed | Deferred | Notes |
|----------|---------|----------|-------|----------|-------|
| Security | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | {count} | {count} | {count} | |
| Test | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
| Observability | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
| Code Quality | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
| DRY | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
| Operations | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
| Semantic Guard | CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED / ESCALATED | | | | |
```

A reviewer's verdict is **RESOLVED-DEFERRED** if even one of their findings was deferred or spun-out, regardless of how many others were fixed. RESOLVED-FIXED means zero remaining findings from that reviewer in the diff.

**If any ESCALATED**:
- Lead reviews the specific finding and the implementer's deferral justification
- Lead decides: fix it (route back to implementer) or accept the deferral (override)
- If routed back: return to implementation phase, max 3 review→implementation iterations

**If all CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED**:
- Update main.md: Phase = validation
- If any reviewer landed on RESOLVED-DEFERRED, surface that explicitly in the summary — at least one accepted deferral exists. Document accepted deferrals in main.md's §Accepted Deferrals section (with implementer's justification).
- Proceed to Step 7.5 (Gate 2 - Full Validation).

### Step 7.5: Gate 2 - Full Validation

After Gate 3 approves, run the full pipeline on the final tree. Any change after this run needs a new one (the commit hook checks the verdict against the exact tree).

**Run the full pipeline through this single command** — do not substitute a subset. It runs all seven layers in order, records each layer's `STATUS=`, and aggregates the worst child STATUS into its own verdict:

```bash
DEVLOOP_FMT_APPLY=1 ./scripts/layer-all.sh
```

**The `DEVLOOP_FMT_APPLY=1` prefix is the fmt auto-apply opt-in (ADR-0037 §D7).** Under the check-default inversion, Layer 2's fmt lanes are read-only `--check` unless a caller explicitly opts in. An INTERACTIVE devloop opts in here: `cargo fmt`/`buf format` are deterministic, semantically-empty transforms, so auto-applying them locally masks nothing and saves the implementer a round-trip (a Layer-2 `FMT_APPLIED=<files>` line reports what was rewritten; the layer still emits `STATUS=OK`, per ADR-0033). The single-home lane decision lives in `fmt_mode()` (`scripts/lang/_common.sh`) — do NOT add `if $CI` branches here. This opt-in is deliberately absent from the two tree-attesting callers: the run-story authority gate and `.githooks/pre-commit` force `DEVLOOP_FMT_CHECK_ONLY=1` (which beats this opt-in in `fmt_mode()`'s precedence — fail-closed), because an attestation must not mutate the tree it certifies. In `GITHUB_ACTIONS`/`CI` this prefix is a no-op (CI beats the opt-in): CI stays check-only and fails loud on drift.

Each `scripts/layerN.sh` is independently callable for targeted debugging (e.g., `scripts/layer4.sh` to re-run only Layer 4 on a failing diff). See ADR-0033 §4 for the wrapper contract (`STATUS=` lines, `LAYER=N START=… END=… RESULT=…` stderr summary, worst-child STATUS aggregation, 90s p95 wall-clock budget for the always-run subset). **Whether `layer-all.sh` runs all seven layers or stops at the first red one is MODE-DEPENDENT — see ADR-0033 §4 (2026-08-21 amendment) and `docs/runbooks/devloop-validation.md` §3 "Fail-fast vs run-all" for the authoritative contract**: unattended callers (CI, the story runner / headless sessions, the story-close gate) run ALL layers (one pass reports everything broken — what the authority verdict relies on); an INTERACTIVE devloop fail-fasts (stops at the first layer exiting non-zero, the rest render `RESULT=NOT-RUN`). A `devloop` running interactively will typically see the pipeline STOP at the first red layer — that is expected, not a truncated run. **Read the `TOTAL_RESULT=` line in the `LAYER_SUMMARY` block for the verdict**, not any single layer, and not a wrapper's exit status; a `NOT-RUN` layer means "not evaluated" (not "clean").

**Pipeline failures**: see `docs/runbooks/devloop-validation.md` for layer-by-layer failure-mode mapping, exit-code / `STATUS=` enum reference, `_get_base_ref.sh` troubleshooting (the `BASE_REF=…` stderr line is the anchor), and per-language wrapper triage.

**Always-run matrix** (operational subset of ADR-0033 §3; see the ADR for the classifying principle and the "when in doubt, always-run" default). Since 2026-08-20 **every layer runs every language every run** — the per-language skip-if-untouched short-circuit was retired, so gate coverage no longer depends on change-detection:

| Layer | Verb     | Runs                                                                 |
|-------|----------|----------------------------------------------------------------------|
| 1     | Compile  | rust, ts, proto — always                                             |
| 2     | Format   | rust, ts, proto — always                                             |
| 3     | Guards   | ALL guards (each self-classifies) — always                           |
| 4     | Test     | rust, ts — always (proto has no `test.sh`)                           |
| 5     | Lint     | rust, ts, proto — always                                             |
| 6     | Audit    | `cargo audit`, `pnpm audit`, `buf breaking` — always dispatched; each `audit.sh` then applies its OWN dep-manifest gate internally (`SKIPPED-NO-DIFF no-dep-changes` when no dependency manifest changed — a within-wrapper decision, not a dispatcher skip) |
| 7     | Env-tests| dev-cluster + Rust env-tests + browser E2E — all always                |

The **only** remaining `SKIPPED-NO-DIFF` producer is the Layer-6 audit dep-manifest gate (`no-dep-changes`); the language-level `<lang>-no-diff` and browser `browser-e2e-no-diff` skips are gone.

**Layer N/A justification template**:

A wrapper script under `scripts/lang/<X>/` may report `STATUS=N/A` (incl. an **intentional-gap** placeholder wrapper emitting `REASON=not-applicable-to-this-lang`, e.g. proto's deliberately-absent test/audit phases registered as `proto/test.sh` / `proto/audit.sh`), `SKIPPED-NO-DIFF`, or `SKIPPED-NO-VERB` (`all-langs-filtered`, operator intent) per the wrapper contract in ADR-0033 §6. `scripts/layer-all.sh` records the status + `REASON=…` in its summary table; the implementer does **not** owe Gate 2 a separate explanation in *those* cases — the wrapper's own `REASON=…` is the justification. This self-justifying set does NOT include `FAIL-MISSING-VERB` (REASON `<lang>-<verb>-verb-missing-or-not-executable`): per task #52 a verb wrapper that should exist but is missing/non-executable reds the layer (exit 2) and IS a Gate 2 failure the implementer must act on — restore the wrapper (or register an intentional-gap placeholder emitting `N/A`), do not rationalize it as a deliberate skip. It ALSO does NOT include `RESULT=NOT-RUN` (2026-08-21): under interactive fail-fast, layers AFTER the first failing one render `NOT-RUN` in the summary — that means "never evaluated", NOT a clean skip. Do not rationalize a `NOT-RUN` layer at Gate 2 the way a `SKIPPED-NO-DIFF` can be justified; the verdict is the FAILING layer that stopped the run, and the `NOT-RUN` layers are simply unmeasured (re-run with `DEVLOOP_FAIL_FAST=0` to evaluate them all).

The cases requiring implementer action are an unexpected `STATUS=N/A` outside the documented gap/placeholder cases, OR a `FAIL-MISSING-VERB` (including `no-languages-registered`, an empty lang root) — both indicate a wrapper/wiring bug. Escalate to operations rather than defer. Since `N/A` ranks below `OK` (ADR-0033 2026-10-06 amendment), an unexpected `N/A` beside a passing sibling shows only in the child `STATUS=` lines, not in the layer `RESULT`; the property that catches it is the N/A emitter allow-list in `scripts/lang/_dispatch.test.sh` (Layer 3 reds on any `N/A` emitter other than the two proto placeholders). A green run reports `TOTAL_RESULT=OK`; a top-line `TOTAL_RESULT=N/A` means no layer did real work.

**ARTIFACT-SPECIFIC** — what the layers actually check per artifact type. Do not claim a check at Gate 2 that this table marks as not automated; do it by hand and say so, or leave it out.

| Artifact | Automated today | Not automated |
|----------|-----------------|---------------|
| `.proto` files | Compilation (Layer 1, `proto-gen`), `buf lint` (Layer 5), `buf breaking` (Layer 6) | — |
| `migrations/` | Applied by Layer 4 (`scripts/lang/rust/test.sh` migrates the test DB) and by Layer 7's in-cluster `db-migrate` Job | Sequential numbering and reversibility: check by hand. (There is no `.sqlx/` offline data; it was removed with sqlx 0.9.) |
| K8s manifests | `dt-guard validate-kustomize` (Layer 3) | `kubeconform` schema validation: wired, but `kubeconform` is not installed in the devloop image or CI, so the guard WARNs and skips it |
| Dockerfiles | Built by Layer 7 / `dev-cluster deploy` | Lint: `hadolint` is not installed or run anywhere |
| Shell scripts | Their `*.test.sh` self-tests (Layer 3) | `shellcheck`, `shfmt` and a `bash -n` sweep: not installed or run anywhere (pending the shell-as-a-language debate) |

**Layer 7 — Env-tests (Integration)**:

Layer 7 is the seventh shell-layer in `scripts/layer-all.sh`, executed automatically after layers 1-6. When it runs, it always runs its full suite — intentionally broader than ADR-0030's trigger-path list, because business logic changes can break integration tests too. **(Fail-fast caveat, 2026-08-21:** in an INTERACTIVE devloop, if any of layers 1-6 fails, `layer-all.sh` stops there and Layer 7 renders `RESULT=NOT-RUN` — it does NOT run. Layer 7 running unconditionally holds for UNATTENDED callers, incl. the story-close authority gate. So an interactive iteration that reds at Layer 3 will not pay Layer 7's cluster bring-up — that is the point of the change. Re-run with `DEVLOOP_FAIL_FAST=0` to force Layer 7.)** The full mechanism (cluster bring-up, two-phase classifier, the four STATUS lanes) lives in `scripts/layer7.sh`; failure-mode → REASON-token → fix mapping is in `docs/runbooks/devloop-validation.md §6.7`.

**Layer 7 runs two Phase-2 suites sequentially against the same cluster** (task #19, R-48): first the Rust env-tests (the `env-tests` crate built once with `--features all`, then each test binary run in name order under a per-binary runtime budget; always attempted), then the browser E2E (`pnpm exec nx run web-app:test:e2e` — through Nx so `proto-gen:codegen` runs first; Playwright harness from task #18) — which **also always runs** whenever Layer 7 runs (the diff-trigger was retired 2026-08-20), subject only to its Phase-1g preconditions. The mechanism SSoT is `scripts/layer7.sh` (precondition checks, timeouts — not re-encoded here); failure-mode → REASON-token → fix mapping is runbook §6.7.

**Lead policy** (the only bits not encoded in the script):
- **Attempt budget**: Layer 7 = 2 attempts (separate from layers 1-6's 3). **Test failures** (`STATUS=FAIL`, exit 1) consume an attempt; **infrastructure/precondition failures** (`STATUS=PRECONDITION_FAILURE`, exit 2 — the operator lane) do NOT — retry once, then escalate to operations. First-run cluster setup (~7 min) does not count toward attempts. The two Phase-2 suites **share the single Layer-7 attempt**: a browser-suite `FAIL` (`browser-e2e-failed`) consumes it exactly like an env-test FAIL; a browser `PRECONDITION_FAILURE` (`dev-certs-missing` / `playwright-browser-missing`) does not. When env-tests fail first, the browser suite is skipped that attempt (loud `browser-e2e-not-run:` stderr note, no browser STATUS line) and runs on the retry.
- **No cluster**: in **CI** (`GITHUB_ACTIONS`) Layer 7 self-reports `STATUS=SKIPPED-NO-CLUSTER REASON=no-cluster-ci` (exit 0) — a clean pass that does NOT mean env-tests ran; this is the ONLY skip case. A **local** devloop with no helper (or a dead helper) is `PRECONDITION_FAILURE` (exit 2, operator lane) — loud, never a silent skip — so a local code devloop can never exit-0-skip env-tests.

**If pass**: proceed to Step 8 (Commit).

**If fail (layers 1-6)**:
- Send failure details to implementer; return to implementation (the full cycle repeats)
- Increment iteration count
- Max 3 attempts before escalation
- **Operator lane — a `PRECONDITION_FAILURE` (exit 2) from ANY layer does NOT consume an attempt**
  (generalized from L7-only, 2026-08-21). The pipeline maps `PRECONDITION_FAILURE`/`FAIL-MISSING-VERB`/`UNKNOWN`
  → exit 2 (`_common.sh status_to_exit_code`), and `run-story.sh` already routes any gate exit ≥2 to the
  operator lane in code — the interactive Gate 2 must mirror that. A `FAIL` (exit 1) still consumes an attempt.
  The most common Layer-1-6 case is a **Layer-3 guard timeout** (`STATUS=PRECONDITION_FAILURE REASON=guard-timeout[-kill]-<name>`,
  machine contention/OOM): retry once, don't consume an attempt, then escalate to operations.
  - **BUT — reproduce-on-retry is the discriminator, don't default to "operator lane":** a guard timeout that
    times out AGAIN on retry (or on a quiet machine), OR whose runtime jumped vs its normal cost while the diff
    grew its input set, is **DIFF-CAUSED** — the changeset pushed the guard past its budget and the guard rendered
    NO verdict, so whatever it would have caught went unreported. Route it to the IMPLEMENTER and CONSUME an
    attempt (it is not "not my problem"). Only a NON-reproducing timeout is the true operator lane. See
    `docs/runbooks/devloop-validation.md` §6.3 (`guard-timeout-*` row).

**If fail (layer 7)**:
- Send full env-test output (stdout + stderr) to implementer; return to implementation (the full cycle repeats)
- Increment Layer 7 iteration count (separate from layers 1-6)
- Max 2 attempts before escalation
- Infrastructure failures do not consume attempts (retry once, then escalate)

### Step 8: Commit

0. **Set main.md's Loop State Phase to `complete` BEFORE staging.** The pre-commit hook refuses a commit that stages this main.md at any other Phase together with code (`docs/runbooks/devloop-validation.md` §8.5 "Phase not complete"); at `complete` it requires the Gate-2 verdict from Step 7.5. Leaving Phase at `setup` is not a way past the gate — it is a refusal.
1. `git add -A`
2. **Commit-intent checkpoint (headless only).** This is written after
   Gate 2 passes, i.e. AFTER the reviewer verdicts (and any `Approved-Cross-Boundary:`
   owner co-sign), the full validation, and staging, but BEFORE the commit in step 3 — so that if the
   session dies during the terminal phase (CLI crash at teardown, PID exhaustion,
   quota) with the work staged-but-uncommitted, `run-story.sh --finish` can replay
   this decision with **no model turn**. Only when `DEVLOOP_COMMIT_INTENT_FILE` is set
   (the runner sets it under `HEADLESS RUN`); skip it entirely in interactive
   `/devloop`. Write the machine-readable intent to that path:
   ```json
   {
     "story": "<the story file this task belongs to>",
     "task_id": <this task's id>,
     "head": "<the DEVLOOP_START_HEAD env value — the HEAD this task started from>",
     "slug": "YYYY-MM-DD-{slug}",
     "message": "<the COMPLETE step-3 commit message below, rendered — subject + body + trailers, exactly what you will pass to git commit; do NOT re-specify the trailer grammar and do NOT hand-write Co-Authored-By>",
     "files": [ "<each staged path>", "...", "docs/devloop-outputs/YYYY-MM-DD-{slug}/main.md" ],
     "raw": "<the exact stdout of `git diff --cached --raw --no-abbrev` after `git add -A`>"
   }
   ```
   `files` MUST include this devloop's `docs/devloop-outputs/<slug>/main.md` (the
   runner derives the task slug from it). `--finish` re-runs the authoritative gate,
   then refuses unless the staged path-set AND the `raw` content/mode match this
   record exactly and `head` still matches — a stale or tampered intent fails closed
   and falls back to a normal resume, so this checkpoint can only ever replay the
   exact reviewed tree.
3. Commit with message:
   ```
   {task description}

   Devloop: {YYYY-MM-DD-slug}
   Specialist: {specialist}
   Mode: {full|light}
   Verdicts: Security {verdict}, Test {verdict}, Observability {verdict}, Code Quality {verdict}, DRY {verdict}, Operations {verdict}, Semantic Guard {verdict}
   ```
   (The standard `Co-Authored-By` trailer is added per the harness commit convention — do not hard-code it here; a hard-coded version has gone stale before.)
4. If nothing to commit, skip silently

### Step 8.5: Cleanup Teammates

The session has a single implicit team; there is no team object to delete. Wind
down what this run spawned so it can't leak into a later run in the same session:

1. Send `{type: "shutdown_request"}` via `SendMessage` to each teammate you
   spawned (the roster from §Team Composition). Approving shutdown terminates them.
2. `TaskStop` by name any teammate that does not wind down.
3. Clear the shared task list — it is session-global and persists now (no longer
   torn down with the team): call `TaskList`, then `TaskUpdate(status:
   "completed" | "deleted")` on every remaining item.

This matters most for interactive same-session re-runs; in the
one-container-per-devloop model the session ends here anyway.

### Step 9: Complete

Update main.md:
- Phase = complete
- Duration
- Final summary

Append any accepted deferrals and spun-out findings to `docs/TODO.md`
under the appropriate section (Observability Debt, Code Quality, etc.),
then add a one-line pointer to each under main.md's §Accepted Deferrals.
DRY extraction opportunities also go to `docs/TODO.md` (Cross-Service
Duplication), but their pointer goes under main.md's DRY Reviewer
§Extraction opportunities, not §Accepted Deferrals: they never entered
the fix-or-defer flow, so they do not force RESOLVED-DEFERRED.
The pointer surfaces the cost shift at the devloop level; the body lives
in `docs/TODO.md` as the durable, decay-tracked home for forward-looking
work. Scope decisions that are devloop-local context (e.g., "we did not
do X because that is task Y's scope") belong in main.md's existing
scope/classification sections — not under §Accepted Deferrals, which is
reserved for issues that were findings and remain in the diff.

If this task is part of a user story, record completion in the story's
`dt-story` manifest — the only home for task status and the devloop-output
slug (ADR-0035 §4; the §Devloop Tracking table it replaces is retired).
**Only when `DEVLOOP_HEADLESS` is unset** (an interactive `/devloop`, not a
`HEADLESS RUN` invocation — this includes a run-story task and any
audit-remediation devloop the runner appends at story close):
`scripts/lib/tool-bins.sh dt-story complete <story-file> <task-id> --slug <this
devloop's output slug>`, included in the Step 8 commit. If the tree is cold it
fails with `STATUS=FAIL REASON=dt-story-binary-missing` — build it with
`scripts/lib/tool-bins.sh build` and retry. Under `HEADLESS RUN`
the runner records completion itself **after its own gates pass**, so doing
it here would assert a verdict before the pipeline has issued one — which
ADR-0035 §3 reserves to the runner.

Story-scope INDEX updates happen at story-close time, not here — see `/close-story` Phase 2.

Report to user:
```
**Dev-Loop Complete**

Task: {task description}
Duration: {time}
Iterations: {count}

Results:
- Security: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED ({N} findings, {M} fixed, {K} deferred)
- Test: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED
- Observability: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED
- Code Quality: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED
- DRY: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED ({N} tech debt observations)
- Operations: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED
- Semantic Guard: CLEAR / RESOLVED-FIXED / RESOLVED-DEFERRED

Files changed:
{summary}

**To address review feedback**:
- Small fix: `/devloop --light "description" --continue=YYYY-MM-DD-{slug}`
- Larger change: `/devloop "description" --continue=YYYY-MM-DD-{slug}`
```

## Continue Mode (`--continue`)

Reopens a completed devloop to address human review feedback. All work is tracked in the same `main.md` as additional iterations.

### How It Works

1. **Parse**: Extract feedback description and devloop slug from `--continue=YYYY-MM-DD-slug`
2. **Load context**: Read `docs/devloop-outputs/{slug}/main.md` to get:
   - Original task description
   - Which specialist implemented
   - What was done
   - Previous reviewer verdicts
3. **Record feedback**: Add a "Human Review" section to main.md:
   ```markdown
   ## Human Review (Iteration {N})

   **Feedback**: "{user's feedback}"
   ```
4. **Spawn implementer**: Use the same specialist as the original devloop, via `subagent_type`. Prompt includes:
   - The original task context (from main.md)
   - The human review feedback
   - Reference to the previous implementation
5. **Determine mode AND tier**: `--light` (panel mode) is controlled by the user's flags, same rules as new devloops. **The Gate-1 tier is NOT re-passed on the resume line** (run-story's `--continue` lane deliberately carries no `--tier`) — read it from main.md's Loop State **`Tier` row**, which is the authoritative record of what this attempt did. **Read the `Tier` FIELD specifically; never infer the tier from the presence, absence, or emptiness of the Gate-1 confirmations table** — the `### Gate 1 — SKIPPED` marker is derived human-facing prose, the row is the machine record, and inferring from the table is how a light task silently re-runs the plan round it was meant to skip. If main.md has **no `Tier` row** (a devloop from before the Tier row existed, resumed after this landed), default to **`full`** (fail-safe: more review, never less). Apply the resolved tier to the Step 5 tier gate exactly as a fresh run would.
6. **Run workflow**: Same gates as a new devloop (fast check, review, full validation), tracked as additional iterations in the same main.md
7. **Update main.md**: Record implementation changes, validation results, and reviewer verdicts for this iteration

### Continue Prompt (Implementer)

Spawn with `name: "implementer"`, `subagent_type: "{original-specialist}"`:

```
You are continuing work on a previous devloop implementation.

## Navigation

{contents of docs/specialist-knowledge/{specialist-name}/INDEX.md}

## Original Task

{original task description from main.md}

## What Was Done

{summary of previous implementation from main.md}

## Human Review Feedback

{user's feedback}

## Your Task

Address the feedback above. The previous implementation is already in the codebase.

Follow the standard Implementer workflow + communication rules (see Step 3 Implementer prompt above).
```

## Headless Mode (run-story)

When the invocation prompt is prefixed with `HEADLESS RUN` (set by `scripts/workflow/run-story.sh`, which also sets `DEVLOOP_HEADLESS=1`), no human is available for the duration of the session. Two rules override every escalate-to-user path in this skill; nothing else changes — gates, reviewer panel, verdicts, and commit rules run exactly as in interactive mode.

1. **Never wait for human input.** Every point where this skill would ask the user a question or present options — planning timeout (Step 5), validation attempts exhausted (Steps 6, 7.5), Gate 3 ESCALATED needing a Lead override the Lead cannot justify alone (Step 7), specialist disambiguation (Step 1; first apply the more-specific-match rule, escalate only if genuinely ambiguous), Layer 7 operator lane / any host-op the container cannot perform — becomes a terminal escalation instead: write the escalation file (below) and end the session. Do not improvise past a limit, relax a gate, or self-approve a risk acceptance to keep going.

2. **A Stop hook enforces completion.** Your turn cannot end until the devloop has committed (Step 8) or written the escalation file — premature stops are blocked mechanically (`scripts/workflow/devloop-stop-hook.sh`). When blocked: check teammate status (TaskList), hold on pending work with a blocking `TaskOutput` call (`block: true` — Monitor does not block), and drive the next gate.

3. **The escalation file is the contract.** Write `.devloop-escalation.json` at the repo root:

   ```json
   {
     "slug": "YYYY-MM-DD-{task-slug}",
     "phase": "planning | implementation | validation | review | commit",
     "reason": "planning-timeout | validation-attempts-exhausted | reviewer-escalated | disambiguation | host-op-needed | precondition-failure | other",
     "detail": "one paragraph: what happened and what a human should decide",
     "log_hints": ["paths to the most relevant logs or main.md sections"]
   }
   ```

   The runner detects this file, records the escalation via `dt-story`, and stops the story. Do NOT commit partial work unless the gates passed (Step 8 rules unchanged); the runner independently treats "session ended with no new commit" as an escalation, so an aborted devloop needs no cleanup beyond writing this file and updating main.md's Phase.

## Limits

| Phase | Limit | Action |
|-------|-------|--------|
| Planning | 30 min / 3 rounds | Escalate |
| Implementation | No limit | Lead monitors progress |
| Validation (L1-6, fast check + full) | 3 attempts | Escalate |
| Validation (L7 env-tests) | 2 attempts | Escalate |
| Infra/precondition failures (`PRECONDITION_FAILURE`/exit 2, ANY layer — incl. L3 guard timeout) | Retry once | Escalate (don't consume attempts) — UNLESS it reproduces/is diff-caused (§6.3), then implementer lane + consume |
| First-run setup (L7) | ~7 min | Does not count toward attempts |
| Review→Impl loop | 3 iterations | Escalate |
| Human review rounds | 3 per devloop | Escalate ("is this task well-scoped?") |

## Recovery

If a session is interrupted, restart the devloop from the beginning. The main.md file records the start commit for rollback if needed.

Exception — headless infra interruptions (session limit, crash): the run-story runner relaunches the task as `/devloop --continue={slug}` even though the devloop never completed. Treat main.md's Loop State as authoritative: respawn the roster, finish the incomplete phases, then gates and commit as normal — **including the Step 5 tier gate, resolved from the Loop State `Tier` row per Continue Mode step 5 (no `Tier` row ⇒ full)**, so a crashed light-tier task does not silently re-run the Gate-1 plan round it was meant to skip (nor a crashed full-tier task silently skip it).

### Host-infra precondition the self-heal cannot resolve

Layer 7's self-heal (`scripts/layer7.sh`, `SELF_HEAL_*`) attempts exactly ONE bounded in-container fix for a `cluster-unhealthy` failure — `dev-cluster recreate` (recreate-once, host-side re-confirmation of control-plane-dead before it destroys) for a dead control plane, `dev-cluster restore-kubeconfig` (restore only, never destroy) for a stale/missing container kubeconfig. When it cannot recover — `STATUS=PRECONDITION_FAILURE REASON=cluster-self-heal-failed` (the fix ran and the cluster is still unhealthy), `cluster-self-heal-probe-inconclusive` (couldn't classify, or the host refused a destroy), or `helper-unreachable` — the remaining action is HOST infrastructure the container cannot perform: recreate the Kind cluster from the host, restart the ADR-0030 helper, or reclaim host disk.

**This escalates to the OPERATOR/HOST, not the `operations` reviewer agent.** The operations specialist runs inside the devloop container and cannot create/destroy Kind clusters, restart the host-side helper, or touch host disk — routing a host-infra precondition to it is a dead end. Do NOT retry the self-heal: the destructive recreate is bounded once per session by design (a second automated attempt is the operator-loop the bound exists to prevent).

- **Interactive**: surface the failure to the user (the operator) with the recover-a-dead-cluster path below.
- **Headless** (`DEVLOOP_HEADLESS`): write `.devloop-escalation.json` (Headless Mode contract) with `"reason": "host-op-needed"` (or `"precondition-failure"`) and end the session. The run-story runner records the escalation and stops the story for operator intervention; it does not route a host-op to the operations agent.

**Recover-a-dead-cluster (operator/host):**
1. Inspect: `dev-cluster status` (from the container) + the helper logs and the self-heal's pre-destroy `EVIDENCE=` bundle. **Path spelling matters here — the `/tmp/devloop/…` paths the container and the `EVIDENCE=`/log lines print are the CONTAINER view of a per-slug host mount; on the HOST the same files live under `/tmp/devloop-<slug>/`** (`infra/devloop/devloop.sh` bind-mounts host `/tmp/devloop-<slug>` → container `/tmp/devloop`). So the helper log is `/tmp/devloop-<slug>/helper.log` / `helper-stderr.log` on the host (= `/tmp/devloop/helper.log` inside the container), and the evidence bundle printed as `${DEVLOOP_TMP:-/tmp/devloop}/self-heal-evidence-*/` (present when `cluster-self-heal-failed` fired) is `/tmp/devloop-<slug>/self-heal-evidence-*/` on the host. Determine whether the helper is alive.
2. Helper unreachable → restart it on the host: re-run `infra/devloop/devloop.sh`.
3. Cluster dead, helper alive → `dev-cluster recreate` (the host verb the self-heal uses; it re-confirms the control plane is actually dead before destroying, and refuses if the cluster is alive — safe to run). Raw manual equivalent WITHOUT that re-confirmation: `dev-cluster teardown && dev-cluster provision && dev-cluster deploy` — only run that once you have confirmed by hand the cluster is genuinely dead. If the recreate itself failed, read the setup output first (disk exhaustion, cluster-name length, image build) before re-running.
4. Kubeconfig missing/stale, cluster healthy → `dev-cluster restore-kubeconfig` (restore only; never teardown a healthy cluster).
5. Re-run the devloop once `dev-cluster status` shows `Cluster exists: true` + `Pods healthy: true`.

The token → REASON → fix mapping and the full `SELF_HEAL_*` recovery recipe live in `docs/runbooks/devloop-validation.md §6.7`.

## Files

- **Specialist definitions**: `.claude/agents/{name}.md` (auto-loaded via `subagent_type`)
- **Review protocol**: `.claude/skills/devloop/review-protocol.md`
- **Output**: `docs/devloop-outputs/YYYY-MM-DD-{slug}/main.md`
- **Navigation**: `docs/specialist-knowledge/{name}/INDEX.md`
