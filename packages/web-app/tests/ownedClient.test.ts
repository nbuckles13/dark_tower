// Node-tier tests for `e2e/ownedClient.ts` (the TS twin of Rust
// `AuthClient::create_owned_client`), `e2e/gcFleet.ts`'s pure body parser and
// `e2e/env.ts`'s bootstrap-admin reader. The whole AC exchange runs against a
// scripted `fetch`: the request sequence is pinned, and NO failure path may
// carry a secret.

import { afterEach, describe, expect, test, vi } from 'vitest';

import { createOwnedClient, issueOwnedClientToken, type AcAdminDeps } from '../e2e/ownedClient.js';
// Type-only (erased): both modules resolve the per-run org at import, so `load()` imports them.
import type * as EnvModule from '../e2e/env.js';
import type * as GcFleetModule from '../e2e/gcFleet.js';

const ADMIN_SECRET = 'admin-secret-DO-NOT-PRINT';
const CLIENT_SECRET = 'client-secret-DO-NOT-PRINT';
const AC = 'http://ac.test';

interface Seen {
  readonly method: string;
  readonly url: string;
  readonly auth: string | undefined;
  readonly body: unknown;
}

/** A `fetch` answering each call from `script`, in order, recording what it saw. */
function scripted(script: ReadonlyArray<{ status: number; body: unknown }>): {
  deps: AcAdminDeps;
  seen: Seen[];
} {
  const seen: Seen[] = [];
  const impl = async (input: unknown, init?: RequestInit): Promise<Response> => {
    const step = script[seen.length];
    if (step === undefined) throw new Error(`unexpected request #${seen.length + 1}`);
    seen.push({
      method: init?.method ?? 'GET',
      url: String(input),
      auth: (init?.headers as Record<string, string> | undefined)?.['Authorization'],
      // A DELETE carries no body.
      body: init?.body === undefined ? undefined : JSON.parse(String(init.body)),
    });
    const text = typeof step.body === 'string' ? step.body : JSON.stringify(step.body);
    return new Response(text, { status: step.status });
  };
  return {
    deps: {
      acUrl: AC,
      admin: { clientId: 'admin-id', clientSecret: ADMIN_SECRET },
      fetch: impl as typeof fetch,
    },
    seen,
  };
}

const created = {
  id: '11111111-1111-1111-1111-111111111111',
  client_id: 'svc-abc',
  client_secret: CLIENT_SECRET,
  service_type: 'media-handler',
  ephemeral: true,
};

describe('createOwnedClient (twin of AuthClient::create_owned_client)', () => {
  test('admin token -> create -> narrowing PUT, in that order, with the Rust wire shapes', async () => {
    const { deps, seen } = scripted([
      { status: 200, body: { accessToken: 'admin-token' } },
      { status: 201, body: created },
      { status: 200, body: { scopes: ['service.write.gc'] } },
    ]);
    const client = await createOwnedClient(deps, 'media-handler', ['service.write.gc']);
    expect(client).toEqual({
      id: created.id,
      clientId: 'svc-abc',
      clientSecret: CLIENT_SECRET,
      serviceType: 'media-handler',
      scopes: ['service.write.gc'],
    });
    expect(seen).toEqual([
      {
        method: 'POST',
        url: `${AC}/api/v1/auth/service/token`,
        auth: undefined,
        body: {
          grant_type: 'client_credentials',
          client_id: 'admin-id',
          client_secret: ADMIN_SECRET,
        },
      },
      {
        method: 'POST',
        url: `${AC}/api/v1/admin/clients`,
        auth: 'Bearer admin-token',
        body: { service_type: 'media-handler', ephemeral: true },
      },
      {
        method: 'PUT',
        url: `${AC}/api/v1/admin/clients/${created.id}`,
        auth: 'Bearer admin-token',
        body: { scopes: ['service.write.gc'] },
      },
    ]);
  });

  test('the narrowing PUT is sent even for "no scopes", and the read-back must match', async () => {
    const ok = scripted([
      { status: 200, body: { accessToken: 't' } },
      { status: 201, body: created },
      { status: 200, body: { scopes: [] } },
    ]);
    expect((await createOwnedClient(ok.deps, 'media-handler', [])).scopes).toEqual([]);
    expect(ok.seen).toHaveLength(3);

    const wider = scripted([
      { status: 200, body: { accessToken: 't' } },
      { status: 201, body: created },
      { status: 200, body: { scopes: ['service.write.gc', 'service.write.mc'] } },
    ]);
    await expect(
      createOwnedClient(wider.deps, 'media-handler', ['service.write.gc']),
    ).rejects.toThrow(/register exactly the scopes asked/);
  });

  test.each([
    [401, 'PRECONDITION (bootstrap-admin-refused)'],
    [429, 'PRECONDITION (bootstrap-admin-locked-out)'],
    [503, 'AC did not issue a token for the bootstrap admin credential'],
  ])('an admin-token %i is its own lane, and never carries the secret', async (status, lane) => {
    // Adverse: AC echoes the secret in its error body.
    const { deps, seen } = scripted([{ status, body: `bad secret ${ADMIN_SECRET}` }]);
    const err = await createOwnedClient(deps, 'media-handler', []).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(Error);
    const message = (err as Error).message;
    expect(message).toContain(lane);
    expect(message).toContain('media-handler');
    expect(message).not.toContain(ADMIN_SECRET);
    expect(seen).toHaveLength(1);
  });

  test('a refused create or narrowing names the type, scopes and status — never a secret', async () => {
    const refusedCreate = scripted([
      { status: 200, body: { accessToken: 't' } },
      { status: 400, body: `nope ${ADMIN_SECRET}` },
    ]);
    const createErr = (await createOwnedClient(refusedCreate.deps, 'bogus', []).catch(
      (e: unknown) => e,
    )) as Error;
    expect(createErr.message).toMatch(/AC should create a bogus client, got 400/);
    expect(createErr.message).not.toContain(ADMIN_SECRET);

    const refusedNarrow = scripted([
      { status: 200, body: { accessToken: 't' } },
      { status: 201, body: created },
      { status: 400, body: `not a subset ${CLIENT_SECRET} ${ADMIN_SECRET}` },
    ]);
    const narrowErr = (await createOwnedClient(refusedNarrow.deps, 'media-handler', ['x']).catch(
      (e: unknown) => e,
    )) as Error;
    expect(narrowErr.message).toMatch(/narrow the media-handler client to \["x"\].*got 400/);
    expect(narrowErr.message).not.toContain(CLIENT_SECRET);
    expect(narrowErr.message).not.toContain(ADMIN_SECRET);
  });

  test.each([
    ['absent', { ...created, ephemeral: undefined }],
    ['false', { ...created, ephemeral: false }],
  ])('a client AC did not mark ephemeral (%s) is revoked, not returned', async (_label, body) => {
    const { deps, seen } = scripted([
      { status: 200, body: { accessToken: 'admin-token' } },
      { status: 201, body },
      { status: 200, body: { deleted: true } },
    ]);
    const err = (await createOwnedClient(deps, 'media-handler', []).catch(
      (e: unknown) => e,
    )) as Error;
    expect(err.message).toMatch(/AC should mark the media-handler client ephemeral/);
    expect(err.message).toContain(`The half-made client ${created.id} was revoked`);
    expect(err.message).not.toContain(CLIENT_SECRET);
    // No narrowing PUT: the third request is the DELETE of the client just created.
    expect(seen.map((r) => `${r.method} ${r.url}`)).toEqual([
      `POST ${AC}/api/v1/auth/service/token`,
      `POST ${AC}/api/v1/admin/clients`,
      `DELETE ${AC}/api/v1/admin/clients/${created.id}`,
    ]);
  });

  test('a create response missing a field names the KEY, never the body', async () => {
    const { deps } = scripted([
      { status: 200, body: { accessToken: 't' } },
      { status: 201, body: { ...created, id: undefined } },
    ]);
    const err = (await createOwnedClient(deps, 'media-handler', []).catch(
      (e: unknown) => e,
    )) as Error;
    expect(err.message).toContain('`id`');
    expect(err.message).not.toContain(CLIENT_SECRET);
  });

  test('a create response with an id but another field missing is revoked', async () => {
    const { deps, seen } = scripted([
      { status: 200, body: { accessToken: 'admin-token' } },
      { status: 201, body: { ...created, service_type: undefined } },
      { status: 200, body: { deleted: true } },
    ]);
    const err = (await createOwnedClient(deps, 'media-handler', []).catch(
      (e: unknown) => e,
    )) as Error;
    expect(err.message).toContain('`service_type`');
    expect(err.message).toContain(`The half-made client ${created.id} was revoked`);
    expect(err.message).not.toContain(CLIENT_SECRET);
    expect(seen.map((r) => `${r.method} ${r.url}`)).toEqual([
      `POST ${AC}/api/v1/auth/service/token`,
      `POST ${AC}/api/v1/admin/clients`,
      `DELETE ${AC}/api/v1/admin/clients/${created.id}`,
    ]);
  });
});

describe('issueOwnedClientToken', () => {
  const client = {
    id: created.id,
    clientId: 'svc-abc',
    clientSecret: CLIENT_SECRET,
    serviceType: 'media-handler',
    scopes: ['service.write.gc'],
  };

  test('client_credentials with no scope asked; returns the access token', async () => {
    const { deps, seen } = scripted([{ status: 200, body: { accessToken: 'svc-token' } }]);
    expect(await issueOwnedClientToken(deps, client)).toBe('svc-token');
    expect(seen[0]?.body).toEqual({
      grant_type: 'client_credentials',
      client_id: 'svc-abc',
      client_secret: CLIENT_SECRET,
    });
  });

  test('a refusal names the client by type and scopes, never by secret', async () => {
    const { deps } = scripted([{ status: 401, body: `invalid ${CLIENT_SECRET}` }]);
    const err = (await issueOwnedClientToken(deps, client).catch((e: unknown) => e)) as Error;
    expect(err.message).toMatch(/media-handler client.*service\.write\.gc.*answered 401/);
    expect(err.message).not.toContain(CLIENT_SECRET);
  });
});

describe('env.ts bootstrap admin reader and gcFleet.ts body parser', () => {
  const savedOrg = process.env.E2E_ORG_SUBDOMAIN;
  afterEach(() => {
    if (savedOrg === undefined) delete process.env.E2E_ORG_SUBDOMAIN;
    else process.env.E2E_ORG_SUBDOMAIN = savedOrg;
  });

  // Both modules import `./env`, which requires the per-run org at import.
  async function load(): Promise<{
    env: typeof EnvModule;
    gcFleet: typeof GcFleetModule;
  }> {
    vi.resetModules();
    process.env.E2E_ORG_SUBDOMAIN = 'e2e-0123456789abcdef';
    return { env: await import('../e2e/env.js'), gcFleet: await import('../e2e/gcFleet.js') };
  }

  test('both variables are required; the error names the VARIABLE, never a value', async () => {
    const { env } = await load();
    expect(
      env.bootstrapAdminCredentialFrom({
        E2E_ADMIN_CLIENT_ID: 'admin-id',
        E2E_ADMIN_CLIENT_SECRET: ADMIN_SECRET,
      }),
    ).toEqual({ clientId: 'admin-id', clientSecret: ADMIN_SECRET });
    const noId = () => env.bootstrapAdminCredentialFrom({ E2E_ADMIN_CLIENT_SECRET: ADMIN_SECRET });
    expect(noId).toThrow(/bootstrap-admin-env-missing\): E2E_ADMIN_CLIENT_ID is required/);
    expect(() =>
      env.bootstrapAdminCredentialFrom({
        E2E_ADMIN_CLIENT_ID: 'admin-id',
        E2E_ADMIN_CLIENT_SECRET: '',
      }),
    ).toThrow(/E2E_ADMIN_CLIENT_SECRET is required but unset or empty/);
    try {
      noId();
    } catch (e) {
      expect((e as Error).message).not.toContain(ADMIN_SECRET);
    }
  });

  test('describeEnv reports the admin credential as presence only', async () => {
    process.env.E2E_ADMIN_CLIENT_ID = 'admin-id';
    process.env.E2E_ADMIN_CLIENT_SECRET = ADMIN_SECRET;
    try {
      const { env } = await load();
      const lines = env.describeEnv();
      expect(lines).toContain('E2E_ADMIN_CLIENT_ID=<set> (env)');
      expect(lines).toContain('E2E_ADMIN_CLIENT_SECRET=<set> (env)');
      expect(lines.join('\n')).not.toContain(ADMIN_SECRET);
      expect(lines.join('\n')).not.toContain('admin-id');
    } finally {
      delete process.env.E2E_ADMIN_CLIENT_ID;
      delete process.env.E2E_ADMIN_CLIENT_SECRET;
    }
  });

  test('selectableAddressesFrom: the endpoints, or a loud failure — never "none" by default', async () => {
    const { gcFleet } = await load();
    expect(
      gcFleet.selectableAddressesFrom({
        handlers: [
          { handlerId: 'a', webtransportEndpoint: 'https://h:1' },
          { handlerId: 'b', webtransportEndpoint: 'https://h:2' },
        ],
      }),
    ).toEqual(['https://h:1', 'https://h:2']);
    // No handler selectable is a real answer...
    expect(gcFleet.selectableAddressesFrom({ handlers: [] })).toEqual([]);
    // ...but a body without `handlers`, or a handler without its address, is not.
    expect(() => gcFleet.selectableAddressesFrom({})).toThrow(/no `handlers` array/);
    expect(() => gcFleet.selectableAddressesFrom(null)).toThrow(/no `handlers` array/);
    expect(() => gcFleet.selectableAddressesFrom({ handlers: [{ handlerId: 'a' }] })).toThrow(
      /handlers\[0\] has no webtransportEndpoint/,
    );
  });
});
