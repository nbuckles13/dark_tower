# Dark Tower - Claude Code Context

## Project

Rust video conferencing platform using WebTransport/HTTP/3, PostgreSQL, and Protocol Buffers.

| Service | Crate |
|---------|-------|
| Auth Controller | `crates/ac-service/` |
| Global Controller | `crates/gc-service/` |
| Meeting Controller | `crates/mc-service/` |
| Media Handler | `crates/mh-service/` |
| Shared | `crates/common/` |

Architecture: `docs/ARCHITECTURE.md` | Status: `docs/user-stories/`

## Layout

- `crates/` — Rust services + shared `common/` (Cargo workspace); see table above. Also `media-protocol` (frame wire format), `proto-gen`, per-service `*-test-utils`, `env-tests` (Layer 7), and tooling: `dt-guard` (guards), `dt-story` (story manifests), `devloop-helper` (cluster helper), `media-vector-gen`
- `packages/` — TypeScript/Svelte client monorepo: `sdk-core`, `sdk-svelte`, `web-app`, `test-utils`, `proto-gen` (pnpm + Nx)
- `proto/` — Protocol Buffers contracts (source of truth for wire types)
- `migrations/` — PostgreSQL migrations
- `infra/` — devloop container tooling (`infra/devloop/`), Kind cluster setup (`infra/kind/`)
- `scripts/` — polyglot validation pipeline: `layer-all.sh` → `layer1..7.sh` (ADR-0033)

## Working Conventions

Apply to every agent here — host orchestrator, devloop teammates, and specialist subagents.

- **Fix, don't defer.** Make trivial in-tree edits now — never park a one-line fix in `docs/TODO.md`. Separate the source edit (do it now) from any host-side rebuild/deploy step (call that out as the remaining action). Only defer genuinely task-sized work, and say why it's task-sized.
- **Fail loudly; never mask.** Environment and code problems must fail loudly. Do not silently skip, ignore, or work around a failure to make progress — a masked failure becomes a silent regression later (skipped tests, bypassed gates, stale environments).
- **Single source of truth.** When two places encode the same value, they will drift. Derive one from the other, or add a guard that fails validation on drift. Confirm something isn't already the SSoT before duplicating it.
- **Config over hardcoding.** Prefer config-driven values to hardcoded constants.
- **No tree-wide git in a shared tree.** A devloop's Lead and teammates share one working tree. Never `git stash`/`checkout`/`reset`/`restore .` there — it reverts teammates' edits for the window, and anything built meanwhile is stale. Compare against HEAD with `git show HEAD:<path>` or a separate `git worktree add`.
- **Infra topology stays out of application code.** Rust reads config; it does not parse K8s hostnames or compute ports from pod ordinals.

## Specialists

| Name | Domain |
|------|--------|
| `auth-controller` | Authentication, JWT, JWKS, federation |
| `global-controller` | HTTP/3 API, meeting management |
| `meeting-controller` | WebTransport signaling, sessions |
| `media-handler` | Media forwarding, quality adaptation |
| `database` | PostgreSQL schema, migrations, queries |
| `protocol` | Protocol Buffers, API contracts, versioning |
| `infrastructure` | Kubernetes, Terraform, IaC |
| `code-reviewer` | Code quality, Rust idioms, ADR compliance |
| `client` | Browser SDK, Svelte web app, media pipeline |
| `dry-reviewer` | Cross-service duplication detection |
| `semantic-guard` | Semantic anti-patterns pattern guards can't catch (e.g. credential-leak, client credential-lifetime — authoritative list: `scripts/guards/semantic/checks.md`) |
| `test` | E2E tests, coverage, quality gates (MANDATORY cross-cutting) |
| `security` | Threat modeling, cryptography (MANDATORY cross-cutting) |
| `observability` | Metrics, logging, tracing, SLOs (MANDATORY cross-cutting) |
| `operations` | Deployment safety, runbooks, cost (MANDATORY cross-cutting) |

**Guard-crate ownership (interim).** `crates/dt-guard/**` splits by *what the edit changes*, not by path. It is **not** a Guarded Shared Area today — no module under it meets an ADR-0024 §6.4 criterion, it has no key in `scripts/guards/simple/cross-boundary-ownership.yaml`, and must not be given one (that file is a GSA mirror; `dt-guard gsa-sync` rejects stray keys). **This is a statement about the tree as it stands, not a standing exemption**: per ADR-0024 §6.4, modules matching a criterion are Guarded whether or not they appear in the enumerated list, so the criterion still applies per-module to anything added here. Guard **policy content** — what a vocabulary term, allow- or deny-list entry, threshold, or required-shape rule *means* — belongs to the specialist owning that policy (e.g. `observability` + `security` for `crates/dt-guard/src/common/pii_vocabulary.rs`). Guard **machinery** — crate/module layout, clap dispatch, matcher implementations, and the shape of the constructs policy is expressed in — is `infrastructure`. For any list construct, **membership is content; evaluation order and construct shape are machinery.** An edit that *changes* a machinery construct is both; one that merely *satisfies* an existing construct (classifying a new term into an existing partition bucket) is content — **the test is what the edit changes, not what the author had to read to get it right.** Interim pending a general non-GSA path→specialist map — see `docs/TODO.md` §Media Path Obligations.

Definitions: `.claude/agents/*.md`

## Documentation

- `docs/ARCHITECTURE.md` - System design, scaling strategy
- `docs/API_CONTRACTS.md` - API specifications
- `docs/decisions/` - Architecture Decision Records (ADRs)
- `docs/debates/` - Multi-agent design debates

## Workflows

- `/devloop "task"` - Implementation via Agent Teams (`.claude/skills/devloop/SKILL.md`)
- `/debate "question"` - Cross-cutting design decisions (`.claude/skills/debate/SKILL.md`)
- `/user-story "story"` - Story decomposition (`.claude/skills/user-story/SKILL.md`)
- `scripts/workflow/run-story.sh` - Unattended story runner: one headless devloop per manifest task (ADR-0035); watch it with `scripts/workflow/devloop-log.sh` (host or container)
- `/close-story` - Story completion: completeness check, story-scope reflection, PR
- `infra/devloop/devloop.sh <slug>` - Containerized devloop (ADR-0025); `/absorb-devloop <slug>` brings its commits back; `/devloop-status` lists loops
- `/triage-pr <n>` - Diagnose a PR's CI and recommend merge / review / rerun / fix; fixes run via `infra/devloop/devloop.sh --pr <n> <slug>`
