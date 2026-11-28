// File: packages/web-app/e2e/global-setup.ts
//
// Task #18: fail-loud preconditions for the browser E2E suite. Every check here
// either passes or THROWS with the exact remediation — never skip, never
// warn-and-continue (a masked precondition becomes a cryptic mid-spec timeout).
//
// Order:
//   0. Story 3 R-28: the VP8 SUBSTRATE PROBE (`./vp8Probe`), FIRST — before any
//      other check and before cohort registration, so a browser that cannot
//      encode/decode VP8 at the DEPLOYED profile fails in seconds and spends no
//      AC budget. The profile is the deployed `media-codec-profile` ConfigMap,
//      dumped by `scripts/layer7.sh` (Phase 1g) to `E2E_MEDIA_CODEC_PROFILE_ENV`;
//      there is NO fallback to the repo file (that would probe the base profile,
//      not the Kind patch). On an UNSUPPORTED verdict — and only then — the
//      verdict is written to `E2E_VP8_VERDICT_FILE` (token + sub-check) for
//      layer7.sh to route to PRECONDITION_FAILURE; every harness error (unset
//      variable, unreadable or malformed profile, page crash) writes NOTHING and
//      stays the FAIL lane, because by then Phase 1g has proven the environment.
//   1. Dev WebTransport cert fingerprints exist (MC + MH) — without them the
//      browser refuses the MC/MH handshakes and assertion (b) can only time out.
//   2. Host-side Kind cluster reachable: AC + GC health, Prometheus healthy
//      and Loki ready. Both are REQUIRED: Prometheus for failure diagnostics,
//      the client-series read-back and the MH-replacement bounds; Loki
//      (`E2E_LOKI_URL`, no default) because what MC did for a spec's own
//      meeting is proved from MC's per-meeting log lines (`mcLoki.ts`:
//      join-happy-path assertion (d), the MH-replacement legs' end proof).
//   3. Story 2 R-30: the N+1 multi-party cohort fits AC's auth-rate window
//      (limit READ from the AC config, never restated), then is registered
//      ONCE per run through the real sign-up UI and handed to the workers via
//      `COHORT_ENV_VAR`. Here, not in a worker memo: Playwright restarts the
//      worker after a failing test (see ./cohort's header). Playwright starts
//      the `webServer` plugin BEFORE global setup, so the UI is up.

import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright/test';
// Reuse the ONE fingerprints parser (writer: scripts/generate-dev-certs.sh, which
// emits MC_CERT_SHA256 / MH_CERT_SHA256 into BOTH fingerprints.json and the
// shell-sourceable fingerprints.env — same canonical pair, one writer). The Vite
// loader degrades gracefully by design (dev server must still serve without
// certs); this wrapper adds the fail-loud contract the E2E suite needs.
import { loadCertFingerprints } from '../vite/fingerprints.js';
import {
  assertCohortFitsAuthWindow,
  COHORT_ENV_VAR,
  encodeCohort,
  parseAcAuthRateLimit,
  SUITE_AUDIO_RECEIVE_SLOTS,
} from './cohort.js';
import {
  MEDIA_CODEC_PROFILE_ENV_VAR,
  readVideoProfile,
  serviceConfigEnvPath,
  type VideoCodecProfile,
} from './configEnv.js';
import { describeEnv, e2eEnv } from './env.js';
import { registerCohort } from './fixtures.js';
import { LOKI_QUERY_FAILED, PRECONDITION_LOKI_UNAVAILABLE } from './mcLoki.js';
import {
  runVp8ProbeInBrowser,
  vp8VerdictFileBody,
  VP8_UNSUPPORTED_REASON,
  type Vp8ProbeVerdict,
} from './vp8Probe.js';

/** Where an UNSUPPORTED verdict is written for layer7.sh to route (unset outside Layer 7). */
const VP8_VERDICT_FILE_VAR = 'E2E_VP8_VERDICT_FILE';

/**
 * Step 0: the VP8 substrate probe at the DEPLOYED profile (R-28). Throws on an
 * unsupported verdict (after writing it for layer7.sh) and on every harness
 * error (writing nothing).
 */
async function probeVp8Substrate(): Promise<void> {
  const profileFile = process.env[MEDIA_CODEC_PROFILE_ENV_VAR];
  if (profileFile === undefined || profileFile === '') {
    throw new Error(
      `[e2e] ${MEDIA_CODEC_PROFILE_ENV_VAR} is not set: the VP8 substrate probe (R-28) needs the ` +
        `DEPLOYED media-codec-profile. scripts/layer7.sh exports it (Phase 1g); for a manual run, ` +
        `dump the live ConfigMap to a KEY=value file and point ${MEDIA_CODEC_PROFILE_ENV_VAR} at it ` +
        `(see e2e/README.md "VP8 substrate probe"). There is deliberately no fallback to the repo file.`,
    );
  }
  // A malformed deployed profile THROWS here (harness error, FAIL lane): Phase 1g
  // already proved the ConfigMap was readable, so a parse failure is the tree's
  // own config or this reader. `tests/configEnv.test.ts` (reader over the REAL
  // profile.env) is the MANDATORY Layer-1–6 control that keeps a TS-side key
  // rename from first surfacing here.
  const profile: VideoCodecProfile = readVideoProfile(
    readFileSync(profileFile, 'utf8'),
    profileFile,
  );
  // No launch args at all: the probe synthesises an OffscreenCanvas frame (no
  // getUserMedia, no camera), so it needs no flag — not even the fake-media pair.
  const browser = await chromium.launch();
  let verdict: Vp8ProbeVerdict;
  try {
    ({ verdict } = await runVp8ProbeInBrowser(browser, profile));
  } finally {
    await browser.close();
  }
  const probed =
    `codec=${profile.codec} ${profile.width}x${profile.height} ` +
    `${profile.frameRateHz}fps ${profile.maxBitrateBps}bps`;
  if (verdict === 'pass') {
    console.log(`[e2e] VP8 substrate probe OK (encode + decode at ${probed})`);
    return;
  }
  const verdictFile = process.env[VP8_VERDICT_FILE_VAR];
  if (verdictFile !== undefined && verdictFile !== '') {
    writeFileSync(verdictFile, vp8VerdictFileBody(verdict));
  }
  throw new Error(
    `[e2e] ${VP8_UNSUPPORTED_REASON}: this Chromium cannot round-trip VP8 at the deployed profile ` +
      `(${probed}); failed sub-check: ${verdict}. The browser layer fails loudly — it never skips ` +
      `and never degrades to audio-only (R-28). Fix: first check whether this change touched ` +
      `infra/services/media-codec-profile/ or the Kind profile patch; otherwise check the ` +
      `Playwright Chromium pin/bake (infra/devloop). Do not edit the probe to pass.`,
  );
}

// ESM-safe repo-relative path (this file runs under Playwright's ESM loader —
// no __dirname).
const FINGERPRINTS_JSON = fileURLToPath(
  new URL('../../../infra/docker/certs/fingerprints.json', import.meta.url),
);

// The AC config the Kind cluster runs — the auth-rate limit's SSoT (the Kind
// overlay does not patch it). Read, never restated.
const AC_CONFIG_ENV = serviceConfigEnvPath('ac-service');

/** Probe one HTTP endpoint with a bounded timeout; return an error line or null. */
async function probe(label: string, url: string, remediation: string): Promise<string | null> {
  try {
    const response = await fetch(url, { signal: AbortSignal.timeout(5000) });
    if (!response.ok) {
      return `${label}: ${url} responded ${response.status}. ${remediation}`;
    }
    return null;
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err);
    return `${label}: ${url} unreachable within 5s (${detail}). ${remediation}`;
  }
}

export default async function globalSetup(): Promise<void> {
  console.log('[e2e] resolved environment:');
  for (const line of describeEnv()) {
    console.log(`[e2e]   ${line}`);
  }

  // --- 0. VP8 substrate probe (story 3 R-28) — FIRST ---
  await probeVp8Substrate();

  // --- 1. Cert fingerprints (R-36) ---
  const hashes = loadCertFingerprints(FINGERPRINTS_JSON);
  if (hashes.length < 2) {
    throw new Error(
      `[e2e] dev WebTransport cert fingerprints missing or incomplete at ` +
        `${FINGERPRINTS_JSON} (found ${hashes.length}, need MC + MH). ` +
        `Fix: run scripts/generate-dev-certs.sh, then restart the Vite dev server ` +
        `(fingerprints are read at Vite config time). Without them the browser ` +
        `refuses the MC/MH self-signed certs and every join spec fails at the ` +
        `WebTransport handshake.`,
    );
  }
  console.log(`[e2e] cert fingerprints OK (${hashes.length} hashes: MC + MH)`);

  // --- 2. Cluster reachability ---
  const clusterFix =
    'Is the host-side Kind cluster up? Bring it up with infra/kind/scripts/setup.sh ' +
    '(see e2e/README.md prerequisites).';
  const prometheusFix =
    'The observability stack is REQUIRED by this suite (failure diagnostics, the client-series ' +
    'read-back and the MH-replacement bounds read Prometheus). The environment root always ' +
    'deploys it, so it is missing or not Ready yet: check the cluster ' +
    "(host: kubectl -n dark-tower-observability get pods; devloop: 'dev-cluster status').";
  const lokiFix =
    "Loki is REQUIRED by this suite: what MC did for a spec's own meeting is proved from MC's " +
    'per-meeting log lines (e2e/mcLoki.ts; join-happy-path and the MH-replacement legs), so ' +
    `without it those specs fail mid-run with ${PRECONDITION_LOKI_UNAVAILABLE} or ` +
    `${LOKI_QUERY_FAILED}. The environment root always deploys it: check loki-0 and promtail ` +
    "(host: kubectl -n dark-tower-observability get pods; devloop: 'dev-cluster status').";
  // No default (env.ts): Loki has no static Kind address this suite may assume.
  const lokiProbe: Promise<string | null> =
    e2eEnv.lokiUrl === undefined
      ? Promise.resolve(
          `Loki ready: ${PRECONDITION_LOKI_UNAVAILABLE}: E2E_LOKI_URL is unset. Layer 7 exports ` +
            'it from ENV_TEST_LOKI_URL (scripts/layer7.sh); for a manual run, port-forward ' +
            'svc/loki 3100 in dark-tower-observability and export E2E_LOKI_URL=http://127.0.0.1:<port> ' +
            `(e2e/README.md "Environment knobs"). ${lokiFix}`,
        )
      : probe('Loki ready', `${e2eEnv.lokiUrl}/ready`, lokiFix);
  const failures = (
    await Promise.all([
      probe('AC health', `${e2eEnv.acUrl}/health`, clusterFix),
      probe('GC health', `${e2eEnv.gcUrl}/health`, clusterFix),
      probe('Prometheus health', `${e2eEnv.prometheusUrl}/-/healthy`, prometheusFix),
      lokiProbe,
    ])
  ).filter((f): f is string => f !== null);
  if (failures.length > 0) {
    throw new Error(`[e2e] cluster preconditions failed:\n  - ${failures.join('\n  - ')}`);
  }
  console.log('[e2e] cluster preconditions OK (AC, GC, Prometheus, Loki)');

  // --- 3. N+1 cohort (story 2 R-30) ---
  const limit = parseAcAuthRateLimit(readFileSync(AC_CONFIG_ENV, 'utf8'), AC_CONFIG_ENV);
  assertCohortFitsAuthWindow(SUITE_AUDIO_RECEIVE_SLOTS, limit);
  const browser = await chromium.launch();
  try {
    const cohort = await registerCohort(browser, SUITE_AUDIO_RECEIVE_SLOTS);
    // Playwright's globalSetup -> worker channel: workers inherit this env.
    process.env[COHORT_ENV_VAR] = encodeCohort(cohort);
    console.log(
      `[e2e] registered the N+1 cohort once for this run (N=${SUITE_AUDIO_RECEIVE_SLOTS}, ` +
        `${cohort.length} accounts)`,
    );
  } finally {
    await browser.close();
  }

  // --- Informational: squatting-server note (see also waitForJoined's failure text) ---
  // reuseExistingServer means an already-running server on the Vite port is
  // reused as-is. It MUST be `pnpm dev` (dev mode => __E2E_HOOKS__ bus present);
  // a `pnpm preview` / prod build has the bus dead-code-eliminated and every
  // spec would time out in waitForJoined.
  // Probe via the loopback derivation of baseUrl (env.ts owns the one
  // hostname-swap: Node does not necessarily resolve `*.localhost` names, and
  // this note must not silently vanish on hosts without an /etc/hosts entry).
  const probeUrl = new URL(e2eEnv.loopbackBaseUrl);
  try {
    await fetch(probeUrl, { signal: AbortSignal.timeout(1000) });
    console.log(
      `[e2e] note: a server is already running on port ${probeUrl.port} and will be ` +
        `reused — it must be a DEV-mode Vite server (pnpm dev), not preview/prod.`,
    );
  } catch {
    // Nothing listening yet — Playwright's webServer will start `pnpm dev` itself.
  }
}
