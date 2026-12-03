// File: packages/web-app/e2e/gcFleet.ts
//
// GC's own answer to "which media handlers can placement select right now" —
// the ONE home of that HTTP call in the browser harness (TS twin of Rust
// `GcClient::selectable_media_handlers` and `gc_fleet::SelectableView`,
// `crates/env-tests/src/fixtures/`).
//
// `GET {gcUrl}/api/v1/media-handlers/selectable`, Bearer SERVICE token holding
// scope `service.write.gc` (401 without a token, 403 without the scope).
// Response `{"handlers":[{"handlerId","webtransportEndpoint"}]}`: EVERY handler
// placement could select at that moment. GC evaluates its placement predicate
// at request time against the shared registry, so one answer from any replica
// is authoritative: no per-replica loop, no Prometheus, no recompute tick.
// `webtransportEndpoint` equals the slot `address` `mh.sh list` reports
// (`mhPool.ts:SlotEntry.address`).
//
// The waits built on it live in `mhLeg.ts` and are scoped to the addresses the
// leg itself added or removed (operator ruling): never a fleet-wide condition.

import { acFetch, bootstrapAdminCredential, e2eEnv, gcFetch } from './env.js';
import { createOwnedClient, issueOwnedClientToken, type AcAdminDeps } from './ownedClient.js';

/** The fleet-reader client: the ONE scope GC's handler requires, a `media-handler` default. */
const FLEET_READER_SERVICE_TYPE = 'media-handler';
const FLEET_READER_SCOPE = 'service.write.gc';

const GC_TIMEOUT_MS = 10_000;
const MAX_ERROR_BODY_LEN = 256;

function acAdminDeps(): AcAdminDeps {
  return { acUrl: e2eEnv.acUrl, admin: bootstrapAdminCredential(), fetch: acFetch };
}

/** PURE: the `webtransportEndpoint`s of a selectable-handlers response body, or a loud failure. */
export function selectableAddressesFrom(body: unknown): string[] {
  const handlers = (body as { handlers?: unknown } | null)?.handlers;
  if (!Array.isArray(handlers)) {
    throw new Error(
      'GC selectable-handlers response has no `handlers` array — never read as "none selectable"',
    );
  }
  return handlers.map((h: unknown, i) => {
    const address = (h as { webtransportEndpoint?: unknown } | null)?.webtransportEndpoint;
    if (typeof address !== 'string' || address === '') {
      throw new Error(
        `GC selectable-handlers response: handlers[${i}] has no webtransportEndpoint`,
      );
    }
    return address;
  });
}

/**
 * GC's selectable list, read with ONE token (issued when the view is opened).
 * The view holds that token and nothing else: no client secret outlives
 * {@link openSelectableView}.
 */
export interface SelectableView {
  /** The address of EVERY handler placement could select right now. Throws on any non-200. */
  addresses(): Promise<string[]>;
}

/**
 * Create a fleet-reader client (a `media-handler` service client narrowed to
 * `service.write.gc`), issue its token, and return the reader.
 *
 * A FRESH client per view: the client secret is used for the one token
 * exchange here and then dropped, so nothing in the harness retains a
 * credential after the exchange that made it unnecessary (the
 * `no-retained-credentials` guard, which has no bypass). The caller keeps the
 * VIEW (the token), and opens ONE per leg (`mhLeg.ts:legTest`), so a leg costs
 * one client and four AC requests however many waits it runs. (The Rust suite
 * caches its client per test process instead: `gc_fleet.rs` `FLEET_READER`.)
 */
export async function openSelectableView(): Promise<SelectableView> {
  const deps = acAdminDeps();
  const token = await issueOwnedClientToken(
    deps,
    await createOwnedClient(deps, FLEET_READER_SERVICE_TYPE, [FLEET_READER_SCOPE]),
  );
  const url = `${e2eEnv.gcUrl}/api/v1/media-handlers/selectable`;
  return {
    async addresses() {
      const response = await gcFetch(url, {
        headers: { Authorization: `Bearer ${token}` },
        signal: AbortSignal.timeout(GC_TIMEOUT_MS),
      });
      if (!response.ok) {
        // GC's error body names no credential; the token is removed all the same.
        const body = (await response.text().catch(() => ''))
          .split(token)
          .join('[REDACTED]')
          .slice(0, MAX_ERROR_BODY_LEN);
        throw new Error(
          `GET ${url} answered ${response.status} (needs a service token with ` +
            `${FLEET_READER_SCOPE}): ${body}`,
        );
      }
      return selectableAddressesFrom(await response.json());
    },
  };
}
