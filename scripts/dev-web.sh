#!/usr/bin/env bash
# dev-web.sh — preflight-check the local topology, then launch the web-app demo.
#
# The executable companion to the R-49 dev runbook
# (docs/runbooks/client-dev-local.md, story task #20): it automates the
# bring-up checks that runbook documents by hand, then starts the Vite dev
# server. The runbook stays the source of prose/diagnosis; this script is the
# fast path for "just launch the demo, and tell me loudly if something's off."
#
# What it verifies (SSoT-driven — versions are read from the repo, not hardcoded):
#   - nvm present (prereq for the Node fix commands)          [WARN]
#   - Node major version matches .nvmrc                       [HARD FAIL]
#   - pnpm version matches package.json `packageManager` pin  [HARD FAIL]
#   - AC (8443) + GC (8444) host ports answer                 [HARD FAIL]
#   - MC/MH WebTransport cert fingerprints present            [HARD FAIL]
#   - MC/MH WebTransport ports have a right-family listener   [HARD FAIL]
#   - at least max(B, 1) MHs serving AND listening, B the     [HARD FAIL]
#     baseline from `mh.sh list --json` (empty slots normal)
#   - ...including when that check CANNOT RUN. All ELEVEN causes are [HARD FAIL]
#     hard fails: `ss` missing, `ss` failed, no advertise address,
#     no resolver (getent), no per-instance MC config sources,
#     mh.sh absent, jq absent, mh.sh list failed,
#     malformed pool JSON, zero MH slots, malformed slot address.
#     Enumerative, not illustrative — the
#     runbook cites this block as the severity SSoT, so it must not
#     under-list. See the contract below.
#   - the RETIRED VITE_DT_RECEIVE_SLOTS is not set            [HARD FAIL, first]
#     (story 3: replaced by the two per-kind variables below; no alias).
#   - client N (VITE_DT_AUDIO_RECEIVE_SLOTS) and M             [HARD FAIL]
#     (VITE_DT_VIDEO_RECEIVE_SLOTS) are integers >= 0.
#   - N and M against the per-kind MC caps                     [NOTICE]
#     MC_MAX_AUDIO_RECEIVE_SLOTS / MC_MAX_VIDEO_RECEIVE_SLOTS, read
#     from infra/services/mc-service/config.env. Over a cap, MC
#     truncates and the excess slots show unavailable; a video
#     cap of 0 is reported as "video disabled".
#   - ...including when a cap CANNOT BE READ. All THREE causes    [HARD FAIL]
#     are hard fails and are diagnosed separately: cap file absent,
#     key absent, value not an integer (all REPO/CONFIG DRIFT).
#   - demo.localhost resolves (/etc/hosts)                    [WARN — browser only]
#
# THE CONTRACT (rewritten, not just retagged — the old rule stopped explaining
# its own rows once the WebTransport checks became hard fails):
#
#   HARD FAIL = without this, the demonstrated path SILENTLY produces no audio.
#               "Silently" is the operative word. The script stops and does NOT
#               start the dev server, and every hard fail prints the next
#               command to run.
#   WARN      = a convenience or a genuinely side path is degraded. The script
#               names which, then starts the server anyway.
#
# Why the WebTransport rows moved: they were written when the demo's success
# criterion was sign-up and create-meeting, which run over TCP through the Vite
# proxy and are unaffected by any WebTransport problem. That is no longer the
# criterion — the demo is now N+1 participants hearing each other through MH
# (docs/decisions/adr-0036-media-flow.md), so MC and MH reachability IS the
# demonstrated path. A warning there produced the worst available outcome: a
# demo that starts, appears to join, and returns no audio.
#
# A check that CANNOT RUN is a hard fail too, not a pass. There are only two
# outcomes on a critical-path check, and "I could not tell" is not one of them —
# otherwise not having iproute2 installed reproduces the exact silent failure
# this script exists to stop. Those messages say CANNOT VERIFY explicitly so
# the remedy is distinguishable. There is deliberately no bypass environment
# variable: an escape hatch here would be re-opened by the first person to hit
# it and never closed again.
#
# SECURE CONTEXT — the failure this script cannot see, and the one most likely
# to waste your afternoon. A NON-LOOPBACK http:// origin — reaching Vite at
# http://<lan-ip>:5173, or by hostname from another machine — disables
# getUserMedia, WebCodecs, WebCrypto AND WebTransport at once. The join then
# dies at connecting-mc showing 'SIGNALING: Signaling transport closed', which
# is the SAME string F1/F8/F9 produce — nothing on screen names the origin, so
# the MC-reachability ladder will find nothing. Check the address bar first.
# `.localhost` names and loopback literals (127.0.0.1, [::1])
# ARE potentially trustworthy, which is why the demo works over plain http://.
# Use a .localhost name or a loopback literal, or terminate real TLS.
# Never a browser flag: there is no setting that makes a non-loopback origin
# trustworthy without also defeating the cert pinning MC/MH trust depends on.
# Full explanation: docs/runbooks/client-dev-local.md#secure-context-and-media-setup
#
# That runbook section is CANONICAL: which APIs are gated, and why the failure is
# silent, live there and are not restated here. What stays inline is the one
# sentence whose absence causes harm — the approved fix — because this block
# reaches a reader through `--help`, at a terminal, which is where a prohibited
# browser flag gets typed. Keeping a smaller duplicate is deliberate and is
# guarded on both sides by scripts/dev-web.test.sh.
#
# WHY NOT A SECOND MACHINE — verified against the tree, not caution. A LAN
# address cannot host a participant, and no browser setting changes that:
#   1. Secure context. The dev origin http://demo.localhost:5173 is potentially
#      trustworthy (a .localhost name); http://<lan-ip>:5173 is not, so
#      getUserMedia and WebTransport are both unavailable there (SECURE CONTEXT
#      above; the runbook section it cites).
#   2. The advertise addresses are loopback literals (127.0.0.1): every
#      infra/services/mc-service/mc-N-config.env, and every MH slot ConfigMap
#      (`infra/kind/scripts/mh.sh list` shows them; deploy.sh renders them from
#      the static kind-config's 127.0.0.1 slot mappings), advertises a
#      https://127.0.0.1:<port> URL. GC hands those to the browser, so a second
#      machine's browser dials ITS OWN loopback and reaches nothing. (The ports
#      are deliberately not restated here — they are in those sources and in this
#      preflight's own output, and a copied set goes silently false the day an
#      instance or slot is added or moved.)
#   3. The MC/MH dev leaves carry DNS-only SANs: generate_service_cert() in
#      scripts/generate-dev-certs.sh writes only DNS: entries, and the
#      mc-/mh-webtransport leaves list localhost plus service names, no IP.
#      SCOPED, deliberately: the browser trusts these leaves by
#      serverCertificateHashes pinning, which matches the hash and checks no
#      name (infra/kind/scripts/deploy.sh's devloop advertise-address render relies
#      on exactly that), so this is NOT a browser-side blocker. It bars a
#      name-verifying client pointed at a LAN IP. 1 and 2 are each sufficient.
# So one machine it is — and still never a browser flag (above).
#
# N+1 PARTICIPANTS ON ONE MACHINE (story 2026-09-21-hear-each-other, R-25):
#   THE RULE: N+1 DISTINCT REGISTERED ACCOUNTS, one per browsing context. Reusing
#   an account is what silently produces a short roster.
#   Mechanics: separate Chrome PROFILES are the recommended, known-good shape.
#   The auth session is NOT the reason — it is per-context in-memory state
#   (packages/web-app/src/App.svelte, never persisted per R-23; persisting it is
#   a named finding in scripts/guards/semantic/checks.md §Client Credential
#   Lifetime), so tabs of one profile are already independently signed in.
#   Whether N+1 simultaneously-capturing tabs in ONE profile behave as well is
#   UNVERIFIED; profiles are recommended because they are known-good, not
#   because tabs are known-bad. Symptom if contexts ever DID share a session:
#   every one shows as the SAME participant (a roster of 1) — look at the client,
#   not MC routing. Use profiles made for the demo, not your daily one, and
#   remove them afterwards — but NOT because they hold a session: they do not,
#   which is the R-23 guarantee above. What a profile accumulates for the dev
#   origin is browser-level site state (site permissions, history, autofill and
#   saved-password prompts for the demo account), which is worth keeping out of
#   the profile you use for everything else.
#   Audio: one microphone feeding N participants feeds back. The answer is the
#   test-tone send mode (R-7) — a constant per-participant tone in place of the
#   microphone, enabled by the Vite BUILD-TIME define __DT_TEST_TONE__ (owned by
#   the client; never a runtime setting, never in a production bundle). It is
#   OPT-IN: run `DT_TEST_TONE=1 scripts/dev-web.sh` — this script passes the
#   environment through to the dev server, whose vite.config reads it
#   (packages/web-app/vite/testDefines.ts accepts only unset or exactly 1). Each
#   participant's tone is derived from its per-meeting sender id. Headphones
#   are for the separate one-microphone human-audibility pass, not the answer
#   to N-way feedback.
#   N and M: VITE_DT_AUDIO_RECEIVE_SLOTS and VITE_DT_VIDEO_RECEIVE_SLOTS, the
#   client's audio and video receive-slot counts — each participant hears at
#   most N others and sees at most M. Exported by this script (demo defaults in
#   DEMO_AUDIO_RECEIVE_SLOTS / DEMO_VIDEO_RECEIVE_SLOTS) and echoed in the
#   preflight beside the MC caps. ONE value per dev server: every tab and profile
#   it serves gets the same N and M; re-run the script to change them. The
#   retired single-N VITE_DT_RECEIVE_SLOTS fails the preflight if set.
#
# VIDEO DEMO — SEE AND HEAR (story 2026-10-07-see-each-other, R-27):
#   Accounts and contexts: exactly as N+1 PARTICIPANTS ON ONE MACHINE above —
#   N+1 distinct registered accounts, one per browsing context, demo Chrome
#   profiles recommended for the reasons given there. Video adds one more:
#   CAMERA CONTENTION. One physical webcam generally cannot be opened by
#   several browser profiles at once (notably on a WSL2/Windows host), so a
#   real camera serves ONE participant per physical camera.
#   Several participants on one machine: the synthetic TEST-PATTERN camera, a
#   Vite BUILD-TIME define __DT_TEST_PATTERN__ (owned by the client, defined in
#   packages/web-app/vite/testDefines.ts beside __DT_TEST_TONE__; never a
#   runtime setting, absent from production bundles — a production build that
#   asks for it fails). Each participant's pattern is derived from its
#   per-meeting sender id and changes every frame. It replaces the camera
#   in-app, so no camera prompt and no browser flag of any kind is involved.
#   It covers VIDEO only — audio still opens the microphone unless the test
#   tone is on — so the one-machine multi-participant launch is:
#       DT_TEST_TONE=1 DT_TEST_PATTERN=1 scripts/dev-web.sh
#   In each tab, tick "Camera" in the join view's publish-set chooser before
#   Join (the chooser starts from the SDK default, microphone only; what a
#   participant publishes is fixed for the meeting), then press "Start media".
#   Each participant's video tiles pair with its audio rows by participant.
#   Like N and M it is ONE setting per dev server: every tab and profile this
#   server serves gets the pattern, or none does — there is no per-tab mix of
#   a real camera and test patterns. A demo with participants on other
#   machines is not available either: see WHY NOT A SECOND MACHINE above.
#   Kind runs a lower TEST codec profile (lower resolution and frame rate than
#   production), set ONLY in
#   infra/kubernetes/overlays/kind/services/media-codec-profile/configmap-test-profile-patch.yaml
#   (values there, not here). Every participant of this demo inherits it.
#   Production quality: remove or edit that one patch and redeploy
#   (infra/kind/scripts/deploy.sh; devloop container: `dev-cluster deploy`);
#   restore it with `git checkout` plus a deploy BEFORE running Layer 7. Either
#   switch rolls mc-0 and mc-1, replaces every MH (deploy.sh runs `mh.sh upgrade`)
#   and DROPS LIVE MEETINGS, and at the
#   production profile MH's egress stream ceiling is much lower, so check it
#   against your meeting size first. The full procedure — the ceiling check,
#   the budget it may also need, and the one-line restore — is that patch's
#   header; it is not restated here.
#   Local camera/mic self-check (R-7): a client debug option, off by default,
#   that shows or plays your own capture locally only — never through the
#   encoder, a media handler or the network.
#   Video off cluster-wide: MC_MAX_VIDEO_RECEIVE_SLOTS=0 in
#   infra/services/mc-service/config.env is the video-off lever (every video
#   slot shows unavailable, audio untouched); the receive-slots preflight
#   below reports it as "video disabled".
#
# Usage:
#   scripts/dev-web.sh              # preflight + install (if needed) + dev server
#   scripts/dev-web.sh --check      # preflight only, do not install or launch
#   scripts/dev-web.sh --no-install # skip `pnpm install` (deps already present)
#
# Ports mirror the Vite dev-proxy defaults (VITE_AC_PROXY_TARGET /
# VITE_GC_PROXY_TARGET) and #4's kind-config extraPortMappings; override via
# AC_PORT / GC_PORT env if your overlay differs.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# ─── Args ───────────────────────────────────────────────────────
CHECK_ONLY=false
DO_INSTALL=true
for arg in "$@"; do
    case "$arg" in
        --check)      CHECK_ONLY=true ;;
        --no-install) DO_INSTALL=false ;;
        # Print the header block by DERIVATION, not by a hardcoded line range.
        # `sed -n '2,29p'` printed the header correctly as of this commit — it
        # was fragile, not broken. THIS diff is what breaks it: the
        # secure-context pointer and the rewritten severity contract below push
        # the header past line 29, at which point a literal range silently drops
        # the tail — including part of the severity contract that
        # docs/runbooks/client-dev-local.md §3 Step 0 now cites as the SSoT.
        #
        # awk, not `sed -n '2,/^$/p'`: awk defines the block by what it IS (the
        # contiguous run of `#` lines after the shebang), so it is bounded by
        # construction and its worst case is truncation. The sed form's worst
        # case is UNBOUNDED — with no blank line after the header it prints to
        # EOF and dumps the whole script. Not reachable today, but "not
        # reachable today" is a property of the file this diff is editing.
        #
        # Both forms depend on the block staying contiguous, so a stray BARE
        # empty line mid-header would silently shorten --help. That is covered
        # mechanically, not by review: scripts/dev-web.test.sh asserts --help
        # still contains a sentinel from the header's LAST line.
        -h|--help)    awk 'NR==1{next} /^#/{print; next} {exit}' "$0"; exit 0 ;;
        *) echo "Unknown arg: $arg (see --help)" >&2; exit 1 ;;
    esac
done

# ─── Output helpers ─────────────────────────────────────────────
if [[ -t 1 ]]; then
    RED=$'\033[0;31m'; YEL=$'\033[1;33m'; GRN=$'\033[0;32m'; NC=$'\033[0m'
else
    RED=''; YEL=''; GRN=''; NC=''
fi
HARD_FAIL=0
pass() { echo "  ${GRN}✓${NC} $*"; }
warn() { echo "  ${YEL}!${NC} $*"; }
fail() { echo "  ${RED}✗${NC} $*"; HARD_FAIL=1; }

# The launcher's demo topology for N and M (four participants each hearing and
# seeing the other three). Defined here, before the retired-variable check that
# names them; the receive-slot preflight below documents and applies them.
DEMO_AUDIO_RECEIVE_SLOTS=3
DEMO_VIDEO_RECEIVE_SLOTS=3

# ─── Retired receive-slot variable (HARD FAIL, before any probe) ───
# Story 3 replaced the single audio N with per-kind N and M. The old name is
# NEVER an alias — one number cannot say how many of each kind was meant — and
# it fails here, first, so no cluster probe output buries the reason. The web
# app refuses it the same way (packages/web-app/src/lib/config.ts).
if [[ -n "${VITE_DT_RECEIVE_SLOTS+x}" ]]; then
    fail "receive slots: VITE_DT_RECEIVE_SLOTS is RETIRED and no longer read. Set VITE_DT_AUDIO_RECEIVE_SLOTS (audio receive slots N) and VITE_DT_VIDEO_RECEIVE_SLOTS (video receive slots M) instead; each is an integer >= 0. Not starting the dev server." >&2
    echo "      Fix: unset VITE_DT_RECEIVE_SLOTS, e.g. VITE_DT_AUDIO_RECEIVE_SLOTS=${DEMO_AUDIO_RECEIVE_SLOTS} VITE_DT_VIDEO_RECEIVE_SLOTS=${DEMO_VIDEO_RECEIVE_SLOTS} scripts/dev-web.sh" >&2
    exit 1
fi

# node_in_engines <version> <range> — 0 if the version satisfies an engines range
# made of space-separated >=, >, <=, < or exact terms; 1 if not; 2 if the range is
# empty or uses a form this does not read (a check that cannot run must not pass).
node_in_engines() {
    local ver="$1" range="$2" term op want lowest
    [[ -n "$range" ]] || return 2
    for term in $range; do
        if [[ "$term" =~ ^(\>=|\>|\<=|\<|=)?v?([0-9]+(\.[0-9]+){0,2})$ ]]; then
            op="${BASH_REMATCH[1]:-=}"; want="${BASH_REMATCH[2]}"
        else
            return 2
        fi
        lowest="$(printf '%s\n%s\n' "$ver" "$want" | sort -V | head -1)"
        case "$op" in
            ">=") [[ "$lowest" == "$want" ]] || return 1 ;;
            ">")  [[ "$lowest" == "$want" && "$ver" != "$want" ]] || return 1 ;;
            "<=") [[ "$lowest" == "$ver" ]] || return 1 ;;
            "<")  [[ "$lowest" == "$ver" && "$ver" != "$want" ]] || return 1 ;;
            "=")  [[ "$ver" == "$want" ]] || return 1 ;;
        esac
    done
    return 0
}

# ─── Bundler load probe (the native-binding silent-skip class) ──
# Vite 8 / rolldown load a native binding (@rolldown/binding-linux-x64-gnu) at import
# time. When the running Node is below the workspace engines floor, pnpm SILENTLY skips
# that engines-mismatched optional binding at install; `pnpm install` succeeds and vite
# then crashes at LAUNCH with "cannot find native binding". engineStrict now fails a
# below-floor install loudly (see pnpm-workspace.yaml + root package.json engines) — but a
# node_modules tree installed EARLIER under a below-floor Node keeps the gap until it is
# reinstalled, and that residual case is exactly what this probe catches.
#
# Guarded on node_modules presence: only meaningful when a tree exists (so --check and
# --no-install catch the stale-tree case). A fresh clone has nothing to probe — skip with
# a note; the fresh case is caught loudly by engineStrict at `pnpm install`.
#
# It does a REAL dynamic import() of rolldown's entry (resolved from vite) — the exact
# operation that loads the native binding; a resolve-only check would false-pass. Two
# distinct causes get two remedies (exit 3 = tree unresolvable → reinstall; exit 4 =
# binding load threw → engine/binding remedy), so the binding-mismatch message is not
# emitted for a merely-incomplete tree. No version literal — the floor is derived from
# package.json engines.node (ENGINES_NODE), the in-repo SSoT.
probe_bundler() {
    if [[ ! -d node_modules ]]; then
        warn "bundler load probe skipped — no node_modules yet (fresh clone). 'pnpm install' below is the loud gate; engineStrict fails a below-floor Node install."
        return
    fi
    if ! command -v node >/dev/null 2>&1; then
        return   # node absence already hard-failed above; nothing to add here
    fi
    local probe_js probe_out rc=0
    # Resolve vite from the web-app package, resolve rolldown from vite, then import it.
    probe_js='
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
const req = createRequire(process.cwd() + "/packages/web-app/");
let vitePath;
try { vitePath = req.resolve("vite"); } catch (e) { console.error("resolve vite: " + e.message); process.exit(3); }
let entry;
try { entry = createRequire(vitePath).resolve("rolldown"); } catch (e) { console.error("resolve rolldown: " + e.message); process.exit(3); }
try { await import(pathToFileURL(entry).href); } catch (e) { console.error("load rolldown: " + (e && e.message || String(e))); process.exit(4); }
'
    # `|| rc=$?` CAPTURES the exit code for explicit handling below — it is not `|| true`;
    # a nonzero code flips HARD_FAIL via fail(), so the failure is surfaced, never masked.
    probe_out="$(node --input-type=module -e "$probe_js" 2>&1)" || rc=$?
    if [[ "$rc" -eq 0 ]]; then
        pass "bundler loads (vite + rolldown native binding present)"
        return
    fi
    if [[ "$rc" -eq 3 ]]; then
        fail "bundler probe: vite/rolldown not resolvable — node_modules looks incomplete."
        echo "      Detail: ${probe_out}"
        echo "      Fix (reinstall; Node is not the issue): rm -rf node_modules && pnpm install"
    else
        fail "bundler probe: rolldown could not load its native binding (@rolldown/binding-linux-x64-gnu)."
        echo "      Detail: ${probe_out}"
        echo "      Cause: node_modules was installed under a Node BELOW the workspace engines floor"
        echo "             (package.json engines.node = ${ENGINES_NODE:-see package.json}), so pnpm SILENTLY"
        echo "             skipped the engines-mismatched optional binding."
        echo "      This holds even if the Node line above passed: the binding is decided by the Node"
        echo "             that ran 'pnpm install', not the Node running now."
        echo "      Fix: ${NVM_LOAD}nvm install \"\$(cat .nvmrc)\" && rm -rf node_modules && pnpm install"
        echo "      (If 'node --version' already satisfies the floor, the binding was skipped by an earlier"
        echo "       below-floor install — 'rm -rf node_modules && pnpm install' alone is enough.)"
    fi
}

# ─── SSoT: expected versions read from the repo ─────────────────
EXPECTED_NODE="$(<.nvmrc)"                       # from .nvmrc (SSoT)
EXPECTED_NODE_MAJOR="${EXPECTED_NODE%%.*}"       # e.g. 22
# packageManager pin, read by the ONE parser (infra/lib/package-manager.sh): the full
# hash-carrying spec for `corepack prepare`, and the bare version for the comparison.
# shellcheck source=../infra/lib/package-manager.sh
source "${REPO_ROOT}/infra/lib/package-manager.sh"
EXPECTED_PNPM_SPEC="$(pnpm_package_manager_spec package.json)" || {
    echo "FATAL: cannot read the pnpm pin from package.json packageManager (see the error above)." >&2
    exit 1
}
EXPECTED_PNPM="$(pnpm_version package.json)"
# Root engines.node range — the SSoT for which Node the workspace accepts (e.g.
# ">=22.13.0"); `pnpm install` enforces it (engineStrict). The Node check below
# compares against this range as read, never a literal copied from it.
ENGINES_NODE="$(grep -oE '"node"[[:space:]]*:[[:space:]]*"[^"]+"' package.json \
    | grep -oE '"[^"]+"$' | tr -d '"' | head -1)"

# Ports (Vite proxy defaults / #4 kind-config); env-overridable.
AC_PORT="${AC_PORT:-8443}"
GC_PORT="${GC_PORT:-8444}"
FINGERPRINTS_JSON="infra/docker/certs/fingerprints.json"
DEMO_HOST="demo.localhost"

echo "== Preflight (expecting Node ${EXPECTED_NODE_MAJOR}.x, pnpm ${EXPECTED_PNPM}) =="

# ─── nvm (prerequisite for the Node fix commands below) ─────────
# nvm is a shell function sourced from $NVM_DIR/nvm.sh, NOT a binary on PATH —
# `command -v nvm` never sees it from a script, so probe the file on disk.
# Absence is a WARN, not a hard fail: Node could be managed another way. But
# the `nvm install/use` remediation the Node check prints assumes it, so if
# Node is ALSO missing this is really the first thing to fix.
NVM_DIR="${NVM_DIR:-$HOME/.nvm}"
if [[ -s "$NVM_DIR/nvm.sh" ]]; then
    # On disk ≠ loaded. nvm is only a command in shells that have sourced
    # nvm.sh (normally via ~/.bashrc). So prefix the Node fix commands with an
    # explicit `source` — idempotent if already loaded, and it makes the
    # recommendation work even in a shell where nvm isn't yet active.
    NVM_LOAD="source \"$NVM_DIR/nvm.sh\" && "
    pass "nvm installed ($NVM_DIR)"
else
    NVM_LOAD=""
    warn "nvm not found at $NVM_DIR — the recommended way to install the pinned Node."
    echo "      Install: see https://github.com/nvm-sh/nvm#installing-and-updating"
    echo "      (then restart your shell so nvm is sourced, and re-run this script)"
fi

# ─── Node ───────────────────────────────────────────────────────
if ! command -v node >/dev/null 2>&1; then
    fail "node not found. Install + set the pinned version as default (run in your shell):"
    echo "      ${NVM_LOAD}nvm install ${EXPECTED_NODE} && nvm alias default ${EXPECTED_NODE} && nvm use ${EXPECTED_NODE}"
    echo "      (alias default persists across shells; 'nvm use' alone is current-shell-only)"
else
    NODE_VER="$(node --version)"; NODE_VER="${NODE_VER#v}"
    engines_rc=0; node_in_engines "$NODE_VER" "$ENGINES_NODE" || engines_rc=$?
    if (( engines_rc == 2 )); then
        fail "node: cannot verify ${NODE_VER} against package.json engines.node '${ENGINES_NODE}' (this check reads only space-separated >=, >, <=, < and exact terms)."
    elif (( engines_rc == 1 )); then
        fail "node ${NODE_VER} is outside package.json engines.node '${ENGINES_NODE}'; pnpm install refuses it. Set the pinned version as default:"
        echo "      ${NVM_LOAD}nvm alias default ${EXPECTED_NODE} && nvm use ${EXPECTED_NODE}"
    elif [[ "$NODE_VER" != "$EXPECTED_NODE" ]]; then
        warn "node ${NODE_VER} (within engines.node '${ENGINES_NODE}'; .nvmrc pins ${EXPECTED_NODE})"
    else
        pass "node ${NODE_VER}"
    fi
fi

# ─── pnpm (via corepack, derived from the packageManager pin) ───
# The corepack BUNDLED with an older pinned Node (e.g. 22.11.0) carries stale
# pnpm signing keys and fails `corepack prepare` on newer pnpm with
# "Cannot find matching keyid". So the fix leads with `npm i -g corepack@latest`
# (current keys) before enable/prepare — robust regardless of Node's vintage.
COREPACK_FIX="npm install -g corepack@latest && corepack enable && corepack prepare ${EXPECTED_PNPM_SPEC} --activate"
if ! command -v pnpm >/dev/null 2>&1; then
    fail "pnpm not found. Activate the pinned version via corepack:"
    echo "      ${COREPACK_FIX}"
else
    # `pnpm ?` here usually means a corepack shim IS on PATH but the lazy
    # download/verify failed (same stale-key bug) — the fix is identical.
    PNPM_VER="$(pnpm --version 2>/dev/null || echo '?')"
    if [[ "$PNPM_VER" != "$EXPECTED_PNPM" ]]; then
        fail "pnpm ${PNPM_VER} — packageManager pins ${EXPECTED_PNPM}. Run:"
        echo "      ${COREPACK_FIX}"
    else
        pass "pnpm ${PNPM_VER}"
    fi
fi

# ─── Bundler load probe (AFTER the Node/pnpm version checks) ────
# Catches the engines-skipped native-binding class the major-only Node check above only
# WARNs on. node_modules-gated so a fresh clone is not false-failed. See F11 in
# docs/runbooks/client-dev-local.md.
probe_bundler

# ─── AC / GC host ports ─────────────────────────────────────────
check_port() {
    local name="$1" port="$2"
    # A refused connection => cluster/NodePort down.
    # A TCP connect, not an HTTP request: it answers "is the listener up" for a
    # listener whether or not it speaks TLS (AC and GC do), with nothing to verify.
    if timeout 3 bash -c ": < /dev/tcp/127.0.0.1/${port}" 2>/dev/null; then
        pass "${name} reachable on 127.0.0.1:${port}"
    else
        fail "${name} not answering on 127.0.0.1:${port} — is the Kind cluster up? (./infra/kind/scripts/setup.sh)"
    fi
}
check_port "AC" "$AC_PORT"
check_port "GC" "$GC_PORT"

# ─── Internal CA bundle (HARD FAIL — AC and GC serve TLS only, ADR-0041) ────
# The Vite dev proxy verifies AC's and GC's certificates for those services against this
# bundle (packages/web-app/vite/internalTls.ts). Read from the cluster on every
# run (a rebuilt cluster has a new CA); a public certificate list, not a secret.
# In a PRIVATE directory (mktemp -d, mode 0700): this file is the trust anchor of
# the sign-in proxy, so it must not sit at a predictable path another local user
# could pre-create.
DT_INTERNAL_CA_DIR="$(mktemp -d "${TMPDIR:-/tmp}/dt-internal-ca.XXXXXX")"
# Not removed on exit: this script `exec`s the dev server, which reads the file
# for as long as it runs. One small private directory per run.
DT_INTERNAL_CA_BUNDLE="${DT_INTERNAL_CA_DIR}/ca-bundle.pem"
if kubectl get configmap internal-ca-bundle -n dark-tower -o 'jsonpath={.data.ca-bundle\.pem}' \
       > "$DT_INTERNAL_CA_BUNDLE" 2>/dev/null && grep -q 'BEGIN CERTIFICATE' "$DT_INTERNAL_CA_BUNDLE"; then
    export DT_INTERNAL_CA_BUNDLE
    # Names the cluster: the bundle must come from the one the AC/GC addresses
    # above point at, or every proxied call fails with an unknown CA.
    pass "internal CA bundle read from the cluster (context $(kubectl config current-context 2>/dev/null || echo '?'); ${DT_INTERNAL_CA_BUNDLE})"
else
    fail "could not read the internal CA bundle (kubectl get configmap internal-ca-bundle -n dark-tower) — sign-in and every meeting call would fail at the dev proxy. Is the cluster up and deployed? (./infra/kind/scripts/setup.sh)"
fi

# ─── Cert fingerprints (HARD FAIL — the demonstrated audio path needs these) ──
# Was a WARN when the demo's success criterion was sign-up/create. It is now
# participants hearing each other through MH, and the browser cannot open the
# WebTransport session to MC or MH without these fingerprints — so a warning
# here yields a demo that starts and silently delivers no audio.
if [[ -s "$FINGERPRINTS_JSON" ]]; then
    pass "cert fingerprints present ($FINGERPRINTS_JSON)"
else
    fail "fingerprints missing ($FINGERPRINTS_JSON) — the browser cannot open the WebTransport session to MC or MH, so the demo would join and you would hear nothing. Not starting the dev server."
    echo "      Fix: scripts/generate-dev-certs.sh"
    echo "      Then re-run THIS script — Vite reads the fingerprints at config time, so a"
    echo "      dev server that is already running will never pick up regenerated certs."
    echo "      (Sign-up and create-meeting would still work: they are TCP through the Vite"
    echo "       proxy. That is exactly why this used to warn, and exactly why it no longer can.)"
    # THE COUNTER-MESSAGE, at the moment it is needed. This branch is where a
    # developer first meets "the browser refuses the handshake", and it is the
    # moment a certificate-validation flag gets pasted into a launch line. The
    # remedy is regenerating the certs above; browser trust here flows only
    # through serverCertificateHashes pinning, and disabling validation would
    # turn that pinning into decoration while every test stayed green.
    echo "      Do NOT reach for a browser flag that disables certificate validation — it"
    echo "      defeats the pinning this handshake depends on. Regenerate the certs instead."
fi

# ─── MC / MH WebTransport reachability (HARD FAIL — this IS the demo) ──
# The join step dials MC (signaling) then MH (media) over QUIC/WebTransport at
# the addresses GC advertises to the browser — for MC read here from the
# per-instance ConfigMap generator sources (infra/services/mc-service/mc-N-config.env),
# the SSoT for those values; for MH read LIVE from the pool
# (`infra/kind/scripts/mh.sh list --json`: MH has no fixed instances, every MH
# owns an address slot and its address comes from that slot's ConfigMap). Two
# failure modes this catches that the AC/GC TCP probes above cannot: nothing
# published on the MC/MH WT port, and an IPv4/IPv6 loopback family mismatch.
#
# MC and MH BOTH hard-fail. The join dials MC for
# signaling BEFORE it dials MH for media, so an MC listener gap produces the
# same silent outcome the MH gap does — in fact "never joined" — behind a yellow
# `!` that scrolls past. Warning on MC while failing on MH would encode a
# distinction the failure mode does not have.
#
# The "why" for both — the WSL2 mirrored-networking address-family trap, and why
# AC/GC keep working while only the join dies — is owned by
# docs/runbooks/client-dev-local.md (§5 F1). Deliberately a pointer, not a copy:
# this script is the fast path, the runbook is the source of prose/diagnosis.
#
# KNOWN FALSE POSITIVE (MC ONLY — MH addresses are read live from mh.sh), accepted
# with a named diagnosis rather than softened: the MC advertise addresses are read
# from the committed config files on disk,
# which is correct for the static host topology this script targets. On a
# devloop cluster the live ConfigMap is rendered with the host-gateway address
# (deploy.sh:apply_env_root) and the on-disk value is the host default,
# so this check can go RED against a perfectly healthy cluster — and now that is
# a blocker, not a misleading green. Every listener failure below therefore
# prints the ground-truth `kubectl` command for the live value. The honest fix
# if this ever bites in practice is to read the live ConfigMap, not to soften
# the check; that is recorded in docs/TODO.md. See runbook §1 and F8.
#
# The MC instance set is DERIVED from the per-instance generator sources — the
# same glob infra/kind/scripts/deploy.sh:advertise_instances() uses — never a
# hand-kept list, so a new instance is checked without editing this script. MC
# ONLY (`mc-service/mc-N`): a stray MH per-instance file is never "checked".
shopt -s nullglob
WT_CONFIGMAPS=(infra/services/mc-service/mc-[0-9]*-config.env)
shopt -u nullglob
# The MH pool tool (its machine contract: docs/debates/2026-10-28-mh-replacement-and-migration/mh-sh-contract.txt).
# DT_MH_SH overrides the path (the hermetic seam scripts/dev-web.test.sh uses).
MH_SH="${DT_MH_SH:-infra/kind/scripts/mh.sh}"

# Snapshot UDP listeners once; note whether "localhost" prefers IPv6 (mirrored).
# WT_SS_OK distinguishes "ss ran and found no listener" from "ss failed to run".
# Without it a failing `ss` (restricted container, missing /proc/net) yields an
# empty snapshot, every port reads as unlistened, and all four instances report
# "nothing listening — is the cluster up?" — a HARD FAIL, so it does not pass
# silently, but it sends the reader to restart a healthy cluster. Same
# misdirecting-remedy class as the unprefixed jsonpath @operations caught in
# OPS-3: not wrong-and-quiet, but wrong-and-confident.
if command -v ss >/dev/null 2>&1; then
    WT_HAVE_SS=1
    if WT_LISTENERS="$(ss -uln 2>/dev/null)"; then
        WT_SS_OK=1
    else
        WT_SS_OK=0
        WT_LISTENERS=""
    fi
else
    WT_LISTENERS=""
    WT_HAVE_SS=0
    WT_SS_OK=0
fi
# `|| true` is load-bearing, not defensive clutter. This value is only a HINT
# used to explain the WSL2 IPv6-first mismatch below. Without the guard, a
# `getent` that is absent or fails makes the pipeline nonzero, `pipefail`
# propagates it, and `set -e` aborts the ENTIRE preflight right here — silently,
# with no message, in the middle of a script whose whole job is to fail loudly.
# The remaining checks would simply never run and the reader would see a
# truncated report that looks like it finished.
LOCALHOST_FIRST="$(getent ahosts localhost 2>/dev/null | awk 'NR==1 {print $1}' || true)"

# 0 if a UDP listener for $port exists in family $fam (4|6). rootlessport publishes
# on 127.0.0.1 (v4) or [::1] (v6); 0.0.0.0/[::]/`*` wildcards count too.
wt_listener_on() {
    local port="$1" fam="$2"
    if [[ "$fam" == 4 ]]; then
        printf '%s\n' "$WT_LISTENERS" | grep -qE "(127\.0\.0\.1|0\.0\.0\.0):${port}([[:space:]]|\$)"
    else
        printf '%s\n' "$WT_LISTENERS" | grep -qE "(\[::1?\]|\*):${port}([[:space:]]|\$)"
    fi
}

# Ground-truth command for the live ConfigMap value, derived from the failing
# label so the operator never hand-edits it at 3am.
#
# The key is SERVICE-PREFIXED (`MH_WEBTRANSPORT_ADVERTISE_ADDRESS` /
# `MC_WEBTRANSPORT_ADVERTISE_ADDRESS`, see the config files). An unprefixed
# jsonpath does not error — it returns EMPTY, which reads as "the live
# ConfigMap has no advertise address either" and manufactures exactly the false
# conclusion this remedy exists to prevent. A remedy command that fails
# silently is worse than no remedy.
#
# The live ConfigMap's NAME carries a content hash (ADR-0038 §2:
# `mc-0-config-<hash>`), so the command resolves it through the name the
# instance's Deployment actually references rather than guessing a literal.
wt_live_value_cmd() {
    local label="$1" prefix svc
    prefix="$(printf '%s' "${label%%-*}" | tr '[:lower:]' '[:upper:]')"
    svc="${label%%-*}-service"
    printf "kubectl get cm -n dark-tower -o jsonpath='{.data.%s_WEBTRANSPORT_ADVERTISE_ADDRESS}' \"\$(kubectl get deployment/%s -n dark-tower -o jsonpath='{.spec.template.spec.containers[?(@.name==\"%s\")].env[?(@.name==\"%s_WEBTRANSPORT_ADVERTISE_ADDRESS\")].valueFrom.configMapKeyRef.name}')\"" \
        "$prefix" "$label" "$svc" "$prefix"
}

# Shared remedy block for "nothing is listening". Printed by every listener
# hard-fail: what broke, why it matters in the user's terms, and the next
# command. A hard fail with no remedy is the 3am failure mode.
wt_listener_remedy() {
    local label="$1"
    echo "      Fix: ./infra/kind/scripts/setup.sh          # bring the cluster up / republish"
    echo "      Check it really is up:  kubectl get pods -n dark-tower"
    if [[ "$label" == MH* ]]; then
        # MH addresses are already LIVE (mh.sh list): no stale-file caveat applies.
        echo "      The live MH pool (slot, state, address):  ${MH_SH} list"
        return
    fi
    echo "      On a DEVLOOP cluster this check reads a stale on-disk value — confirm against the live one:"
    echo "        $(wt_live_value_cmd "$label")"
    echo "      If that disagrees with the config file, the preflight is reporting stale data and"
    echo "      the cluster may be healthy (runbook §1, F8). This script targets the static host topology."
}

# MC: read the advertise URL from a per-instance config FILE, then run the ONE
# listener/family check (check_wt_url). MH calls check_wt_url directly with the
# live URL from mh.sh — one code path, two sources.
check_wt_endpoint() {
    local file="$1" label="$2" url
    # `|| true` makes the not-found branch REACHABLE. Without it, `grep`
    # exiting 1 on no-match propagates through `pipefail` and `set -e` kills
    # the whole preflight at this assignment — so the "no advertise address"
    # case below could never run, and the script died silently mid-report
    # instead of failing loudly. Found by scripts/dev-web.test.sh; the branch
    # was unreachable before this change, which is why nobody noticed.
    #
    # The grep pattern is deliberately UNANCHORED: the real keys are
    # service-prefixed (MC_/MH_WEBTRANSPORT_ADVERTISE_ADDRESS), and an anchored
    # match would silently stop finding them.
    url="$(grep -E 'WEBTRANSPORT_ADVERTISE_ADDRESS' "$file" 2>/dev/null | grep -oE 'https://[^"]+' | head -1 || true)"
    if [[ -z "$url" ]]; then
        # DIFFERENT LANE from every other failure here, and it must say so.
        # Everything else means "your machine or your cluster is wrong" and is
        # operator-fixable. This means the config file or this script's grep
        # pattern drifted — there is nothing to fix locally, and a reader who
        # gets the generic message spends an hour restarting a healthy cluster.
        fail "${label}: CANNOT VERIFY — no WEBTRANSPORT_ADVERTISE_ADDRESS found in ${file}."
        echo "      This is REPO/CONFIG DRIFT (the config key, or this script's parse), not your"
        echo "      environment. Nothing to fix locally: report it. Not starting the dev server,"
        echo "      because a check that did not run must never read as a check that passed."
        return
    fi
    check_wt_url "$url" "$label" "$file" || true
}

# THE listener + address-family check for one advertised WebTransport URL.
# $1 = https://host:port, $2 = label, $3 = where the value came from (named in
# remedies). Returns 0 iff the check PASSED (callers that count passes — the MH
# baseline — need that), 1 when it ran and FAILED, 2 when it CANNOT VERIFY
# (ss missing/failed, no resolver) — each non-zero case already `fail`ed.
check_wt_url() {
    local url="$1" label="$2" src="$3" hostport host port
    hostport="${url#https://}"; port="${hostport##*:}"; host="${hostport%:*}"
    if [[ "$WT_HAVE_SS" -eq 1 && "$WT_SS_OK" -eq 0 ]]; then
        fail "${label}: CANNOT VERIFY — ${host}:${port} is advertised but 'ss' failed to run, so the listener snapshot is empty and every port would falsely read as unlistened."
        echo "      This is NOT 'the cluster is down' — do not restart it on this signal. Check 'ss -uln' by hand;"
        echo "      a restricted container or missing /proc/net is the usual cause."
        return 2
    fi
    if [[ "$WT_HAVE_SS" -eq 0 ]]; then
        # "Could not check" is a hard fail, not a pass. Otherwise not having a
        # package installed reproduces the exact silent no-audio failure this
        # escalation exists to close.
        fail "${label}: CANNOT VERIFY — ${host}:${port} is advertised but 'ss' is not installed, so no listener check ran."
        echo "      Fix: sudo apt-get install -y iproute2"
        echo "      (Hard fail by policy: an unverifiable critical-path check is not a passing one.)"
        return 2
    fi
    case "$host" in
        127.0.0.1|0.0.0.0)                       # IPv4 literal — browser dials IPv4
            if wt_listener_on "$port" 4; then
                pass "${label} WebTransport listener on ${host}:${port} (IPv4)"
            else
                fail "${label}: nothing listening on ${host}:${port} — the demo would join and you would hear nothing. Not starting the dev server."
                wt_listener_remedy "$label"
                return 1
            fi ;;
        ::1|::)                                  # IPv6 literal
            if wt_listener_on "$port" 6; then
                pass "${label} WebTransport listener on [${host}]:${port} (IPv6)"
            else
                fail "${label}: nothing listening on [${host}]:${port} (IPv6) — the demo would join and you would hear nothing. Not starting the dev server."
                wt_listener_remedy "$label"
                return 1
            fi ;;
        *)                                       # hostname — name resolution picks the family
            # SILENT-PASS FIX (found by sweeping @dry-reviewer's F-DRY-F method
            # into the bash dialect its Rust sweep could not reach).
            #
            # `LOCALHOST_FIRST` is empty when `getent` is absent or fails. The
            # IPv6-mismatch test below is `[[ "$LOCALHOST_FIRST" == ::* && ... ]]`,
            # which is simply FALSE when the value is empty — so the check could
            # not fire, control fell through to the `elif has4 || has6` arm, and
            # a host whose hostname resolves IPv6-first with only an IPv4
            # listener — a guaranteed QUIC timeout and silent no-audio — reported
            # PASS. "Could not evaluate" converted into a pass, which is exactly
            # the class F-DRY-F named, one dialect over.
            #
            # Not reachable on today's tree (every configmap advertises the IPv4
            # literal 127.0.0.1, so this branch is dead), which is precisely why
            # it would have sat here unnoticed until someone switched to a
            # hostname — the point at which it matters most.
            if [[ -z "$LOCALHOST_FIRST" ]]; then
                fail "${label}: CANNOT VERIFY — ${host}:${port} advertises a HOSTNAME, but the resolver could not be queried (getent unavailable), so the IPv4/IPv6 family mismatch that silently kills the join cannot be ruled out."
                echo "      Fix: install glibc's getent (package 'libc-bin'), or set ${host} → the IPv4 literal 127.0.0.1 in ${src}."
                return 2
            fi
            local has4=1 has6=1
            wt_listener_on "$port" 4 || has4=0
            wt_listener_on "$port" 6 || has6=0
            if [[ "$LOCALHOST_FIRST" == ::* && "$has6" -eq 0 && "$has4" -eq 1 ]]; then
                fail "${label} advertises hostname '${host}:${port}', which resolves to IPv6 (${LOCALHOST_FIRST}) under WSL2 mirrored mode, but only an IPv4 listener exists → QUIC times out and you hear nothing."
                echo "      Fix: set ${host} → the IPv4 literal 127.0.0.1 in ${src} (see the comment there), then re-run the cluster setup."
                return 1
            elif [[ "$has4" -eq 1 || "$has6" -eq 1 ]]; then
                pass "${label} WebTransport listener on ${host}:${port}"
            else
                fail "${label}: nothing listening on ${host}:${port} — the demo would join and you would hear nothing. Not starting the dev server."
                wt_listener_remedy "$label"
                return 1
            fi ;;
    esac
    return 0
}

# The MH pool (R-32): the LIVE pool from `mh.sh list --json`, parsed with jq only
# (no eval, no field ever expanded into a command). Branches on mh.sh's EXIT
# STATUS and jq-validated fields — never on its stderr wording.
#   - every SERVING slot gets the listener/family check, and one that passes
#     counts toward the baseline. Starting/draining/terminating slots are a NOTICE
#     and are NOT checked: a starting MH may not have bound its listener yet and a
#     draining one may already have closed it, so either result would mislead.
#     Free slots are normal.
#   - fewer than max(B, 1) passing serving MHs is a HARD FAIL (a B of 0 never
#     turns zero MHs into a pass).
#   - mh.sh absent, jq absent, mh.sh failing, malformed/unexpected-schema JSON and
#     a pool with ZERO slots are each a CANNOT VERIFY hard fail.
check_mh_pool() {
    local out rc=0 reason baseline need good=0 unverified=0 states="" k state addr r
    if [[ ! -x "$MH_SH" ]]; then
        fail "MH: CANNOT VERIFY — the MH pool tool ${MH_SH} is absent or not executable, so the live MH addresses cannot be read."
        echo "      This is REPO DRIFT (or a wrong DT_MH_SH), not your environment."
        return
    fi
    if ! command -v jq >/dev/null 2>&1; then
        fail "MH: CANNOT VERIFY — jq is not installed, so the MH pool (mh.sh list --json) cannot be parsed."
        echo "      Fix: sudo apt-get install -y jq"
        return
    fi
    out="$("$MH_SH" list --json 2>/dev/null)" || rc=$?
    if (( rc != 0 )); then
        reason="$(printf '%s' "$out" | jq -r 'if type == "object" then (.reason // "unknown") else "unknown" end' 2>/dev/null || echo unknown)"
        [[ "$reason" =~ ^[a-z][a-z-]{0,40}$ ]] || reason="unknown"
        fail "MH: CANNOT VERIFY — '${MH_SH} list --json' failed (exit ${rc}, REASON=${reason}), so no MH was checked."
        echo "      Run it by hand for the full message:  ${MH_SH} list"
        echo "      (no-kubeconfig: the cluster is not reachable; no-template: deploy.sh has not run — ./infra/kind/scripts/setup.sh)"
        return
    fi
    if ! printf '%s' "$out" | jq -e '.ok == true and .schema_version == 1 and (.baseline | type == "number" and . >= 0 and . == floor) and (.slots | type == "array")' >/dev/null 2>&1; then
        fail "MH: CANNOT VERIFY — '${MH_SH} list --json' returned malformed JSON or an unexpected schema_version (this preflight reads schema 1)."
        echo "      This is REPO/TOOL DRIFT, not your environment. Nothing to fix locally: report it."
        return
    fi
    if [[ "$(printf '%s' "$out" | jq '.slots | length')" -eq 0 ]]; then
        fail "MH: CANNOT VERIFY — the MH pool has ZERO slots (no ConfigMap labelled dark-tower.io/mh-slot), so no MH can be checked."
        echo "      Fix: ./infra/kind/scripts/setup.sh   # deploy renders the slot ConfigMaps"
        return
    fi
    baseline="$(printf '%s' "$out" | jq -r '.baseline')"
    need=$(( baseline > 1 ? baseline : 1 ))
    while IFS=$'\t' read -r k state addr; do
        states+="${states:+, }slot ${k}=${state}"
        case "$state" in
            free) ;;
            serving)
                if [[ ! "$addr" =~ ^https://[^/[:space:]]+:[0-9]{1,5}$ ]]; then
                    fail "MH slot ${k}: CANNOT VERIFY — the slot ConfigMap advertises '${addr}', not https://host:port."
                    echo "      This is REPO/CONFIG DRIFT (deploy.sh:mh_slot_table renders it), not your environment. Nothing to fix locally: report it."
                    unverified=$((unverified + 1))
                    continue
                fi
                r=0
                check_wt_url "$addr" "MH slot ${k}" "the MH slot ${k} ConfigMap (${MH_SH} list)" || r=$?
                case "$r" in
                    0) good=$((good + 1)) ;;
                    2) unverified=$((unverified + 1)) ;;
                esac ;;
            *) warn "MH slot ${k}: NOTICE — ${state} (mid-rollout or draining); not counted toward the baseline." ;;
        esac
    done < <(printf '%s' "$out" | jq -r '.slots[] | [(.slot | tostring), (.state | tostring), (.address // "" | tostring)] | @tsv')
    if (( good < need && unverified > 0 )); then
        # Never send the reader to add an MH when the check itself could not run.
        fail "MH: the baseline ${baseline} could NOT be evaluated: ${unverified} serving slot(s) were unverifiable (see the CANNOT VERIFY lines above); ${good} verified serving and listening."
        echo "      Fix the CANNOT VERIFY cause above first; do not change the pool on this signal."
    elif (( good < need )); then
        fail "MH: only ${good} MH(s) serving and listening, fewer than the baseline ${baseline} (need >= ${need}) — the demo cannot place media. Not starting the dev server."
        echo "      Pool: ${states}"
        echo "      Inspect:  ${MH_SH} list"
        echo "      Add one:  ${MH_SH} up --owner manual     (or redeploy: ./infra/kind/scripts/deploy.sh tops up to the baseline)"
    else
        pass "MH pool: ${good} MH(s) serving and listening (baseline ${baseline})"
    fi
}

if (( ${#WT_CONFIGMAPS[@]} == 0 )); then
    # Same lane as the no-advertise-address case: the tree drifted from this
    # script's glob. Zero instances checked must never read as all-clear.
    fail "MC: CANNOT VERIFY — no per-instance config sources match infra/services/mc-service/mc-N-config.env."
    echo "      This is REPO/CONFIG DRIFT, not your environment. Nothing to fix locally: report it."
fi
for cm in "${WT_CONFIGMAPS[@]}"; do
    label="${cm##*/}"; label="${label%-config.env}"
    check_wt_endpoint "$cm" "$label"
done
check_mh_pool

# ─── Receive slots: client N and M vs the MC per-kind caps ───
# "Why can't I hear / see the sixth person?" is answered by N and M — each
# participant declares N audio and M video receive slots and hears at most N
# others and sees at most M — so the preflight prints both beside the per-kind
# caps they are bounded by (story 3 R-1, R-23).
#
# N is VITE_DT_AUDIO_RECEIVE_SLOTS and M is VITE_DT_VIDEO_RECEIVE_SLOTS (read by
# packages/sdk-core/src/config/clientConfig.ts via packages/web-app/src/lib/config.ts).
# This launcher ALWAYS exports both — the operator's values, or the demo
# defaults DEMO_AUDIO_RECEIVE_SLOTS / DEMO_VIDEO_RECEIVE_SLOTS — so the values
# echoed here are by construction what every client of this dev server
# declares. The demo defaults are the launcher's demo topology (four
# participants each hearing and seeing the other three), NOT the SDK's own
# defaults, which are its home for non-dev builds and are never consulted in a
# dev-web session. Either may be 0. The retired VITE_DT_RECEIVE_SLOTS is refused
# at the top of this script, before any probe.
#
# ONE VALUE EACH PER DEV SERVER, not per tab or profile: one Vite process serves
# every browsing context on one origin, and import.meta.env is fixed when the
# server starts. Changing N or M means re-running this script.
#
# The caps are MC_MAX_AUDIO_RECEIVE_SLOTS and MC_MAX_VIDEO_RECEIVE_SLOTS, READ
# from the shared MC ConfigMap (their SSoT), never copied here. MC TRUNCATES a
# declaration over a kind's cap: the excess slots render UNAVAILABLE — visible,
# never a join failure — so over-cap is a NOTICE, not a hard fail. A video cap of
# 0 is the video-off lever (story 3 R-26): every video slot is unavailable. This
# script does not clamp either value.
#
# The retired TOTAL `MC_MAX_RECEIVE_SLOTS` is never read here: since story 3
# MC-A nothing enforces it (the key stays in the file only for the two-deploy
# retirement).
#
# TWO READERS, NOT ONE HELPER (@dry-reviewer D-2): check_wt_endpoint reads a
# URL from a PER-INSTANCE MC ConfigMap with a deliberately UNANCHORED key match;
# this reads integers from the SHARED ConfigMap anchored on the data line, so
# prose that ever names a key in a comment can never match.
#
# Same stale-on-disk caveat as the WebTransport block (docs/TODO.md,
# "dev-web.sh's WebTransport preflight reads the on-disk ConfigMap"): on a
# devloop cluster the live values can differ, so every cap message prints the
# live command, and the in-cluster AUTHORITY is MC's own counters.
MC_SHARED_CONFIGMAP="infra/services/mc-service/config.env"
# The Kind TEST codec profile (story 3 R-28), named — never read — by the
# banner below; its values and the production-quality procedure live there.
KIND_TEST_PROFILE_PATCH="infra/kubernetes/overlays/kind/services/media-codec-profile/configmap-test-profile-patch.yaml"
if [[ -n "${VITE_DT_AUDIO_RECEIVE_SLOTS+x}" ]]; then
    N_SOURCE="set by you"
else
    VITE_DT_AUDIO_RECEIVE_SLOTS="$DEMO_AUDIO_RECEIVE_SLOTS"
    N_SOURCE="launcher demo default"
fi
if [[ -n "${VITE_DT_VIDEO_RECEIVE_SLOTS+x}" ]]; then
    M_SOURCE="set by you"
else
    VITE_DT_VIDEO_RECEIVE_SLOTS="$DEMO_VIDEO_RECEIVE_SLOTS"
    M_SOURCE="launcher demo default"
fi
export VITE_DT_AUDIO_RECEIVE_SLOTS VITE_DT_VIDEO_RECEIVE_SLOTS

# The one accepted spelling of a slot count or cap: an integer >= 0, no sign, no
# leading zero (other than 0 itself) — the same class the SDK's parseReceiveSlots
# accepts, so a value that passes here is read the same way in the browser.
SLOT_COUNT_RE='^(0|[1-9][0-9]*)$'

# int_gt A B — A > B for slot-count spellings, by digit count first, so an
# absurdly long value cannot overflow bash arithmetic into a small one.
int_gt() {
    (( ${#1} > ${#2} )) || { (( ${#1} == ${#2} )) && [[ "$1" > "$2" ]]; }
}

mc0_live_value_cmd() {
    # The live value of KEY in whichever SHARED ConfigMap mc-0's Deployment
    # references for the env var KEY (key == env name): `mc-service-config-<hash>`
    # for the slot caps, `media-codec-profile-<hash>` for the codec-profile line.
    # Both are content-addressed (ADR-0038 §2), so the name is resolved through
    # mc-0's own configMapKeyRef rather than guessed — the same move as
    # wt_live_value_cmd, which this deliberately does not reuse because that
    # derives PER-INSTANCE names. Namespace spelled out: without -n the command
    # returns NotFound in another namespace, which reads as "the cluster has no
    # value either". A static string with KEY substituted; never executed here.
    local key="$1"
    printf "kubectl get cm -n dark-tower -o jsonpath='{.data.%s}' \"\$(kubectl get deployment/mc-0 -n dark-tower -o jsonpath='{.spec.template.spec.containers[?(@.name==\"mc-service\")].env[?(@.name==\"%s\")].valueFrom.configMapKeyRef.name}')\"" "$key" "$key"
}

# N+1 as a number — the count a demo operator acts on. N has passed
# SLOT_COUNT_RE by the time this runs; an absurdly long N (beyond 4 digits) is
# printed symbolically rather than risking bash arithmetic overflow.
participants_for_n() {
    if (( ${#VITE_DT_AUDIO_RECEIVE_SLOTS} <= 4 )); then
        printf '%s' "$((VITE_DT_AUDIO_RECEIVE_SLOTS + 1))"
    else
        printf 'N+1'
    fi
}

# The authority framing, printed on EVERY branch that names a cap — including
# the PASS branch. The failure that actually reaches a demo is the on-disk cap
# reading one value while the live ConfigMap has been patched to another: the
# operator is standing on a GREEN line holding a number the cluster does not
# enforce. One home so the branches cannot drift.
cap_authority_note() {
    echo "      Those caps are an ON-DISK pre-flight read. In the cluster, MC truncates and reports"
    echo "      each excess slot on mc_media_slot_states_total{slot_state=\"unavailable\"}"
    echo "      (docs/observability/metrics/mc-service.md)."
    echo "      Live audio cap: $(mc0_live_value_cmd MC_MAX_AUDIO_RECEIVE_SLOTS)"
    echo "      Live video cap: $(mc0_live_value_cmd MC_MAX_VIDEO_RECEIVE_SLOTS)"
}

# read_slot_cap KEY — set SLOT_CAP_VALUE to the cap's value and return 0, or
# HARD FAIL with the cause and return 1. Runs in THIS shell (never a command
# substitution), so `fail` reaches HARD_FAIL. Two causes, two branches, each with
# a different first move: the key is gone or this script's anchored match
# drifted (repo), or the value is malformed (repo, one line). The file-absent
# cause is checked by the caller, once, before any key.
read_slot_cap() {
    local key="$1" cap_line
    SLOT_CAP_VALUE=""
    # `|| true`: grep's no-match exit must reach the CANNOT VERIFY branch below,
    # not kill the preflight via pipefail + set -e (see check_wt_endpoint).
    cap_line="$(grep -E "^${key}=" "$MC_SHARED_CONFIGMAP" 2>/dev/null | head -1 || true)"
    if [[ -z "$cap_line" ]]; then
        fail "receive slots: CANNOT VERIFY — ${MC_SHARED_CONFIGMAP} exists but declares no ${key} data key, so the client's slot count cannot be checked against it."
        echo "      This is REPO/CONFIG DRIFT — the key was removed or renamed, or this script's"
        echo "      anchored match drifted from the file's shape. NOT your environment, and note"
        echo "      the match is anchored on a line-start KEY= entry, so a comment mentioning the"
        echo "      key never satisfies it. Nothing to fix locally: report it."
        echo "      The live value discriminates: present live but not on disk means the file"
        echo "      drifted; absent in both means the key really is gone:"
        echo "        $(mc0_live_value_cmd "$key")"
        return 1
    fi
    SLOT_CAP_VALUE="${cap_line#"${key}"=}"
    if [[ ! "$SLOT_CAP_VALUE" =~ $SLOT_COUNT_RE ]]; then
        fail "receive slots: CANNOT VERIFY — ${key} in ${MC_SHARED_CONFIGMAP} is not an integer >= 0 (got '${SLOT_CAP_VALUE}'), so the client's slot count cannot be checked against it."
        echo "      This is REPO/CONFIG DRIFT — the KEY IS PRESENT and its VALUE is malformed (MC"
        echo "      refuses to start outside its own configured bound, so this would not deploy"
        echo "      either). The bound's figures live in crates/mc-service/src/config.rs and are"
        echo "      deliberately not restated here."
        echo "      Not your environment. Nothing to fix locally: report it."
        echo "      Live value for comparison: $(mc0_live_value_cmd "$key")"
        SLOT_CAP_VALUE=""
        return 1
    fi
}

# check_slot_count VAR SOURCE DEMO — HARD FAIL (return 1) unless VAR's value is
# an integer >= 0. One helper for N and M, so the two can never drift.
check_slot_count() {
    local var="$1" source="$2" demo="$3" value="${!1}"
    if [[ ! "$value" =~ $SLOT_COUNT_RE ]]; then
        fail "receive slots: ${var}='${value}' (${source}) is not an integer >= 0 — the web app refuses to load with it. Not starting the dev server."
        echo "      Fix: unset ${var} (demo default ${demo}), or set an integer >= 0."
        return 1
    fi
}

check_receive_slots() {
    local ok=true
    # The client's own values first: they need no file to be judged.
    check_slot_count VITE_DT_AUDIO_RECEIVE_SLOTS "$N_SOURCE" "$DEMO_AUDIO_RECEIVE_SLOTS" || ok=false
    check_slot_count VITE_DT_VIDEO_RECEIVE_SLOTS "$M_SOURCE" "$DEMO_VIDEO_RECEIVE_SLOTS" || ok=false
    # FILE-ABSENT IS ITS OWN DIAGNOSIS, not folded into "the key is missing". A
    # message naming a path implies that path exists, and "the shared ConfigMap
    # both MC pods mount is GONE" is a deployment problem while "the key was
    # renamed" is a repo one — different first moves.
    if [[ ! -f "$MC_SHARED_CONFIGMAP" ]]; then
        fail "receive slots: CANNOT VERIFY — ${MC_SHARED_CONFIGMAP} DOES NOT EXIST, so client N=${VITE_DT_AUDIO_RECEIVE_SLOTS} audio / M=${VITE_DT_VIDEO_RECEIVE_SLOTS} video cannot be checked against the per-kind caps. (The file is absent — this is NOT a missing key inside it.)"
        echo "      This is REPO/CONFIG DRIFT (the shared MC ConfigMap both mc-0 and mc-1 mount),"
        echo "      not your environment. Nothing to fix locally: report it. A check that did not"
        echo "      run must never read as one that passed."
        echo "      The live values discriminate the cause — set there but not on disk means the"
        echo "      file drifted; absent in both is larger:"
        echo "        $(mc0_live_value_cmd MC_MAX_AUDIO_RECEIVE_SLOTS)"
        echo "        $(mc0_live_value_cmd MC_MAX_VIDEO_RECEIVE_SLOTS)"
        return
    fi
    # Each key is read on its own: an unreadable audio cap must not hide an
    # unreadable video cap (or the reverse).
    local audio_cap_value="" video_cap_value=""
    if read_slot_cap MC_MAX_AUDIO_RECEIVE_SLOTS; then audio_cap_value="$SLOT_CAP_VALUE"; else ok=false; fi
    if read_slot_cap MC_MAX_VIDEO_RECEIVE_SLOTS; then video_cap_value="$SLOT_CAP_VALUE"; else ok=false; fi
    $ok || return

    if [[ "$video_cap_value" == "0" ]]; then
        warn "receive slots: video disabled — MC_MAX_VIDEO_RECEIVE_SLOTS=0 (${MC_SHARED_CONFIGMAP}). Every video slot will show unavailable and no camera is directed to send; audio is unaffected (the story 3 R-26 lever)."
    fi
    if int_gt "$VITE_DT_AUDIO_RECEIVE_SLOTS" "$audio_cap_value"; then
        warn "receive slots: NOTICE — client N=${VITE_DT_AUDIO_RECEIVE_SLOTS} audio (${N_SOURCE}) is over the cap MC_MAX_AUDIO_RECEIVE_SLOTS=${audio_cap_value}: excess slots will show unavailable (MC truncates; never a join failure)."
    fi
    if [[ "$video_cap_value" != "0" ]] && int_gt "$VITE_DT_VIDEO_RECEIVE_SLOTS" "$video_cap_value"; then
        warn "receive slots: NOTICE — client M=${VITE_DT_VIDEO_RECEIVE_SLOTS} video (${M_SOURCE}) is over the cap MC_MAX_VIDEO_RECEIVE_SLOTS=${video_cap_value}: excess slots will show unavailable (MC truncates; never a join failure)."
    fi
    pass "receive slots: effective N=${VITE_DT_AUDIO_RECEIVE_SLOTS} audio (${N_SOURCE}), M=${VITE_DT_VIDEO_RECEIVE_SLOTS} video (${M_SOURCE}); server caps MC_MAX_AUDIO_RECEIVE_SLOTS=${audio_cap_value}, MC_MAX_VIDEO_RECEIVE_SLOTS=${video_cap_value} (${MC_SHARED_CONFIGMAP})"
    echo "      Each participant hears at most N others and sees at most M: with N=${VITE_DT_AUDIO_RECEIVE_SLOTS}, $(participants_for_n)"
    echo "      participants each hear the other ${VITE_DT_AUDIO_RECEIVE_SLOTS}; one more finds some receivers' slots already full —"
    echo "      that participant is the fewer-sources case, not a bug. One N and M per dev server: re-run to change them."
    cap_authority_note
}
check_receive_slots

# ─── Test-tone state (INFORMATIONAL, never validated here) ───
# The other opt-in knob in this workflow, printed beside N so it is visible
# before anyone has to listen for it. NOT re-validated in bash: the one predicate
# is packages/web-app/vite/testDefines.ts, which throws on any value but unset or
# exactly 1 — a bash copy would drift from it. A reused dev server started with
# a different setting keeps ITS value; the E2E bus `captureSource` event is the
# runtime truth.
if [[ -n "${DT_TEST_TONE:-}" ]]; then
    echo "  test tone: ON requested (DT_TEST_TONE=${DT_TEST_TONE}; vite.config.ts accepts only 1 and fails the launch otherwise)"
else
    echo "  test tone: OFF (DT_TEST_TONE unset) — every participant sends its microphone"
fi
# The video sibling (story 3 R-27), echoed for the same reason and under the
# same rule: vite/testDefines.ts is the one predicate, not this script.
if [[ -n "${DT_TEST_PATTERN:-}" ]]; then
    echo "  test pattern: ON requested (DT_TEST_PATTERN=${DT_TEST_PATTERN}; vite.config.ts accepts only 1 and fails the launch otherwise)"
else
    echo "  test pattern: OFF (DT_TEST_PATTERN unset) — every participant opens its camera"
fi
# Which codec profile the demo runs. INFORMATIONAL and never executed: the
# script prints the static live-read command rather than running kubectl, so no
# cluster value is ever interpolated into shell, and it never restates the
# profile's values (their one home is the patch).
echo "  codec profile: the committed Kind overlay runs the lower TEST profile in ${KIND_TEST_PROFILE_PATCH}"
echo "      (production quality: that file's header). The cluster runs whatever was last deployed — live check:"
echo "      $(mc0_live_value_cmd MEDIA_VIDEO_WIDTH)"
# Its sibling define, echoed for the same reason: with DT_TEST_LEVERS unset the
# lever branch is statically dead, so `window.__dt_test_levers__` is a silent
# no-op. Same rule — not validated here; the E2E bus `buildKnobs.testLevers` is the
# runtime truth.
if [[ -n "${DT_TEST_LEVERS:-}" ]]; then
    echo "  test levers: ON requested (DT_TEST_LEVERS=${DT_TEST_LEVERS}; vite.config.ts accepts only 1 and fails the launch otherwise)"
else
    echo "  test levers: OFF (DT_TEST_LEVERS unset) — window.__dt_test_levers__ is ignored"
fi

# ─── demo.localhost resolution (WARN — WSL2-side tooling only) ───
# This checks THIS machine's resolver (/etc/hosts + glibc). It is NOT the browser's:
# a host browser reads its own hosts file, and Chromium resolves *.localhost to
# loopback natively per RFC 6761 §6.3, so it typically needs no entry at all.
# What breaks without the entry here is WSL2-side tooling — this preflight, and any
# local curl/browser hitting ${DEMO_HOST}. See docs/runbooks/client-dev-local.md F6.
if getent hosts "$DEMO_HOST" >/dev/null 2>&1 || grep -qE "[[:space:]]${DEMO_HOST}(\$|[[:space:]])" /etc/hosts 2>/dev/null; then
    pass "${DEMO_HOST} resolves"
else
    warn "${DEMO_HOST} does not resolve here — WSL2-side tooling (curl, this check) can't reach it."
    echo "      Fix: echo '127.0.0.1  ${DEMO_HOST}' | sudo tee -a /etc/hosts"
fi

echo
if [[ "$HARD_FAIL" -ne 0 ]]; then
    echo "${RED}Preflight failed.${NC} Resolve the ✗ items above, then re-run." >&2
    # THE COUNTER-MESSAGE, printed on the hard-fail exit only (docs/TODO.md,
    # "dev-web.sh's secure-context counter-message is reachable only through
    # --help"). A blocked developer at this prompt is who reaches for a browser
    # setting; a block that always printed would be a block nobody reads. Names
    # the CLASS, never a flag literal — this file is scanned by
    # `dt-guard no-insecure-browser-flags`.
    echo "Never a browser flag: no setting makes a non-loopback origin trustworthy, and the" >&2
    echo "ones that loosen certificate handling defeat the pinning MC/MH trust depends on." >&2
    echo "Fix the ✗ items above — each carries its own remedy; see --help (SECURE CONTEXT," >&2
    echo "WHY NOT A SECOND MACHINE)." >&2
    exit 1
fi
echo "${GRN}Preflight OK.${NC}"

if $CHECK_ONLY; then
    exit 0
fi

# ─── Install + launch ───────────────────────────────────────────
if $DO_INSTALL; then
    echo; echo "== pnpm install =="
    pnpm install
fi

# Browser telemetry is opt-in and off unless this is set; with it set, a manual
# demo session populates the same `dt_client_*` series the dashboards read.
# RELATIVE ON PURPOSE: in a manual session the developer may open ANY
# `<org>.localhost:5173`, so an absolute value would work for one org and silently
# go cross-origin (a preflight GC does not answer) for every other. The full
# argument lives at the browser-e2e export in scripts/layer7.sh — one home.
export VITE_TELEMETRY_ENDPOINT="${VITE_TELEMETRY_ENDPOINT:-/api/v1/telemetry}"

echo; echo "== Starting web-app dev server =="
echo "   Open Chrome at: http://${DEMO_HOST}:5173"
echo "   N+1 participants (N=${VITE_DT_AUDIO_RECEIVE_SLOTS} audio, ${N_SOURCE}; M=${VITE_DT_VIDEO_RECEIVE_SLOTS} video, ${M_SOURCE}): open $(participants_for_n) browsing contexts on"
echo "   THIS machine — demo Chrome profiles recommended, one per participant — each signed"
echo "   in as a DISTINCT registered account, all joining the same meeting code."
echo "   Audio for N-way: the test-tone build (DT_TEST_TONE=1 -> __DT_TEST_TONE__, see --help), not one shared mic."
echo "   Video for N-way: the test-pattern build (DT_TEST_PATTERN=1 -> __DT_TEST_PATTERN__, see --help VIDEO DEMO), not one shared camera."
echo "   To send video: in each tab tick Camera in the join view before Join (default is microphone only), then Start media."
echo
# Launch through the Nx `dev` target, NOT `pnpm --filter … dev`. The web-app
# `dev` target declares `dependsOn: proto-gen:codegen`, so Nx generates the
# gitignored protobuf-es `*_pb.ts` first. Running vite directly (via --filter)
# bypasses the task graph, so those generated imports don't exist yet and vite
# fails to resolve `signaling_pb.js`. Nx caches codegen, so this is ~free once
# the proto is unchanged.
exec pnpm nx run web-app:dev
