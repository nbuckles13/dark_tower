// File: packages/web-app/e2e/ownedClient.ts
//
// A service (client-credentials) client the browser harness creates for itself
// through AC's admin API — the TS twin of Rust
// `AuthClient::create_owned_client` / `OwnedClient`
// (`crates/env-tests/src/fixtures/auth_client.rs`). No service client is seeded
// for tests: a caller that needs a service token creates its own, as the service
// it stands in for and holding EXACTLY the scopes it needs.
//
// The same three AC requests as the Rust helper, in the same order:
//   1. a token for AC's bootstrap admin credential
//      (`POST /api/v1/auth/service/token`, client_credentials, no scope);
//   2. the create (`POST /api/v1/admin/clients {service_type, ephemeral: true}`):
//      AC creates the client with its type's DEFAULT scopes and shows the secret
//      once. ALWAYS ephemeral — AC's marker for a client made for a bounded job —
//      and AC must answer that it stored the flag;
//   3. the narrowing PUT (`PUT /api/v1/admin/clients/{id} {scopes}`), ALWAYS
//      sent, so the registered scopes are read back from AC rather than assumed.
//
// NO SECRET IS EVER LOGGED OR PLACED IN AN ERROR: failures name the service
// type, the scopes, the HTTP status and AC's error body (which carries no
// credential — a secret exists only in a SUCCESS body), and every body is
// passed through `withoutSecrets` first all the same.
//
// A client is never revoked by its creator: the next Layer 7 run starts by asking
// AC to revoke every ephemeral client (`POST
// /api/v1/admin/clients/revoke-ephemeral`, `scripts/layer7.sh`), which can never
// reach a deployed service's credential.
//
// No `./env`, no Playwright: the AC address, the admin credential and `fetch`
// are handed in, so the node tier (`tests/ownedClient.test.ts`) drives the whole
// exchange hermetically. `gcFleet.ts` wires the real ones.

import type { BootstrapAdminCredential, InternalFetch } from './env.js';

/** A service client this process created and owns. Never print `clientSecret`. */
export interface OwnedClient {
  /** AC's credential id (the admin API's `{id}`). */
  readonly id: string;
  /** The OAuth client id — the `sub` of this client's tokens. */
  readonly clientId: string;
  /** The client secret, shown once by AC at creation. Never print it. */
  readonly clientSecret: string;
  /** The service type this client was created as. */
  readonly serviceType: string;
  /** The scopes AC has registered for this client: exactly what was asked for. */
  readonly scopes: readonly string[];
}

/** What the exchange needs from its surroundings. */
export interface AcAdminDeps {
  /** AC's base URL (no trailing slash). */
  readonly acUrl: string;
  /** AC's bootstrap admin credential (`env.ts:bootstrapAdminCredential`). */
  readonly admin: BootstrapAdminCredential;
  /** `fetch` (a seam for the node tier). */
  readonly fetch: InternalFetch;
}

const AC_TIMEOUT_MS = 10_000;
const MAX_ERROR_BODY_LEN = 256;

/** `text` with every given secret removed, truncated. For error messages only. */
function withoutSecrets(text: string, secrets: readonly string[]): string {
  let out = text;
  for (const secret of secrets) {
    if (secret !== '') out = out.split(secret).join('[REDACTED]');
  }
  return out.length > MAX_ERROR_BODY_LEN
    ? `${out.slice(0, MAX_ERROR_BODY_LEN)}...[truncated]`
    : out;
}

async function postJson(
  deps: AcAdminDeps,
  method: 'POST' | 'PUT',
  path: string,
  body: unknown,
  bearer?: string,
): Promise<Response> {
  return deps.fetch(`${deps.acUrl}${path}`, {
    method,
    headers: {
      'Content-Type': 'application/json',
      ...(bearer === undefined ? {} : { Authorization: `Bearer ${bearer}` }),
    },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(AC_TIMEOUT_MS),
  });
}

function stringField(doc: unknown, key: string, what: string): string {
  const value = (doc as Record<string, unknown> | null)?.[key];
  if (typeof value !== 'string' || value === '') {
    // Names the KEY only: the document may be a success body holding a secret.
    throw new Error(`${what} has no string field \`${key}\``);
  }
  return value;
}

/**
 * A client-credentials token from AC (`POST /api/v1/auth/service/token`, no
 * scope asked, so AC issues every registered one — which it refuses for a
 * client registered with a `service.write.*` scope AND any other: ADR-0041,
 * one recipient per token. Clients here hold at most one). Returns the access token —
 * a bearer credential: never print it. Throws `{ status, body }`-shaped text on
 * a refusal, with both secrets removed from the body.
 */
async function clientCredentialsToken(
  deps: AcAdminDeps,
  clientId: string,
  clientSecret: string,
): Promise<{ ok: true; token: string } | { ok: false; status: number; body: string }> {
  const response = await postJson(deps, 'POST', '/api/v1/auth/service/token', {
    grant_type: 'client_credentials',
    client_id: clientId,
    client_secret: clientSecret,
  });
  if (!response.ok) {
    const body = await response.text().catch(() => '');
    return {
      ok: false,
      status: response.status,
      body: withoutSecrets(body, [clientSecret, deps.admin.clientSecret]),
    };
  }
  return {
    ok: true,
    token: stringField(await response.json(), 'accessToken', 'AC token response'),
  };
}

/**
 * Create a fresh service client of `serviceType` holding EXACTLY `scopes` (a
 * subset of that type's default scopes: AC lets an admin only NARROW them).
 * Twin of Rust `AuthClient::create_owned_client`; see the module header.
 *
 * Throws a PRECONDITION when AC refuses the admin credential (a provisioning
 * fault, not the caller's); otherwise when AC refuses the create or the
 * narrowing, does not mark the client ephemeral, or registers different scopes
 * than asked.
 */
export async function createOwnedClient(
  deps: AcAdminDeps,
  serviceType: string,
  scopes: readonly string[],
): Promise<OwnedClient> {
  const adminToken = await clientCredentialsToken(
    deps,
    deps.admin.clientId,
    deps.admin.clientSecret,
  );
  if (!adminToken.ok) {
    const answer = `AC answered ${adminToken.status}: ${adminToken.body}`;
    if (adminToken.status === 401) {
      throw new Error(
        `PRECONDITION (bootstrap-admin-refused): AC refused the bootstrap admin credential from ` +
          `E2E_ADMIN_CLIENT_ID / E2E_ADMIN_CLIENT_SECRET — a CREDENTIAL fault: the exported ` +
          `values and AC's stored bootstrap admin disagree. Not a fault of the caller creating ` +
          `a ${serviceType} client. ${answer}`,
      );
    }
    if (adminToken.status === 429) {
      throw new Error(
        `PRECONDITION (bootstrap-admin-locked-out): AC is rate-limiting the bootstrap admin ` +
          `credential after failed logins; it clears when AC's lockout window passes. Not a ` +
          `fault of the caller creating a ${serviceType} client. ${answer}`,
      );
    }
    throw new Error(
      `AC did not issue a token for the bootstrap admin credential (needed to create a ` +
        `${serviceType} client), and not by refusing the credential. ${answer}`,
    );
  }

  const createdResponse = await postJson(
    deps,
    'POST',
    '/api/v1/admin/clients',
    { service_type: serviceType, ephemeral: true },
    adminToken.token,
  );
  if (!createdResponse.ok) {
    // An error body carries no credential (the secret exists only on success).
    const body = withoutSecrets(await createdResponse.text().catch(() => ''), [
      deps.admin.clientSecret,
    ]);
    throw new Error(
      `AC should create a ${serviceType} client, got ${createdResponse.status}: ${body}`,
    );
  }
  const created: unknown = await createdResponse.json();
  const what = `AC create-client response for ${serviceType}`;
  // The id first, on its own: with it, a response whose OTHER fields are
  // unusable still names a client AC created, and the catch below revokes it.
  const id = stringField(created, 'id', what);
  let clientId: string;
  let clientSecret: string;
  let createdType: string;

  // Until the client is CONFIRMED ephemeral and narrowed it would outlive the
  // run's sweep, or holds its type's full default scopes, so a failure here
  // revokes it before failing (twin of the Rust helper): a half-made client is
  // never left active.
  let registered: string[];
  try {
    clientId = stringField(created, 'client_id', what);
    clientSecret = stringField(created, 'client_secret', what);
    createdType = stringField(created, 'service_type', what);
    if ((created as { ephemeral?: unknown }).ephemeral !== true) {
      throw new Error(
        `AC should mark the ${serviceType} client ephemeral (the create asked for ` +
          `"ephemeral": true), but its answer does not say so: the next run's sweep would ` +
          `never revoke it`,
      );
    }
    const narrowedResponse = await postJson(
      deps,
      'PUT',
      `/api/v1/admin/clients/${encodeURIComponent(id)}`,
      { scopes },
      adminToken.token,
    );
    if (!narrowedResponse.ok) {
      const body = withoutSecrets(await narrowedResponse.text().catch(() => ''), [
        clientSecret,
        deps.admin.clientSecret,
      ]);
      throw new Error(
        `AC should narrow the ${serviceType} client to ${JSON.stringify(scopes)} (a subset of ` +
          `that type's default scopes), got ${narrowedResponse.status}: ${body}`,
      );
    }
    const answered = ((await narrowedResponse.json()) as { scopes?: unknown }).scopes;
    if (!Array.isArray(answered) || !answered.every((s) => typeof s === 'string')) {
      throw new Error(
        `AC narrow-scopes response for ${serviceType} has no string array \`scopes\``,
      );
    }
    const sorted = (list: readonly string[]): string => JSON.stringify([...list].sort());
    if (sorted(answered as string[]) !== sorted(scopes)) {
      throw new Error(
        `AC should register exactly the scopes asked for the ${serviceType} client: asked ` +
          `${sorted(scopes)}, registered ${sorted(answered as string[])}`,
      );
    }
    registered = answered as string[];
  } catch (err) {
    let revoked: string;
    try {
      const response = await deps.fetch(
        `${deps.acUrl}/api/v1/admin/clients/${encodeURIComponent(id)}`,
        {
          method: 'DELETE',
          headers: { Authorization: `Bearer ${adminToken.token}` },
          signal: AbortSignal.timeout(AC_TIMEOUT_MS),
        },
      );
      revoked = response.ok
        ? 'revoked'
        : `NOT revoked (AC answered ${response.status}): revoke it by hand`;
    } catch (revokeErr) {
      revoked = `NOT revoked (${(revokeErr as Error).message}): revoke it by hand`;
    }
    throw new Error(`${(err as Error).message}. The half-made client ${id} was ${revoked}`, {
      cause: err,
    });
  }
  return {
    id,
    clientId,
    clientSecret,
    serviceType: createdType,
    scopes: registered,
  };
}

/**
 * A fresh token for `client` (every registered scope). A bearer credential:
 * never print it. Throws naming the client's service type, scopes and AC's
 * answer — never the secret.
 */
export async function issueOwnedClientToken(
  deps: AcAdminDeps,
  client: OwnedClient,
): Promise<string> {
  const issued = await clientCredentialsToken(deps, client.clientId, client.clientSecret);
  if (!issued.ok) {
    throw new Error(
      `AC did not issue a token for this run's own ${client.serviceType} client (scopes ` +
        `${JSON.stringify(client.scopes)}): AC answered ${issued.status}: ${issued.body}`,
    );
  }
  return issued.token;
}
