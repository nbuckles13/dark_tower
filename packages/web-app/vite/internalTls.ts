// File: packages/web-app/vite/internalTls.ts
//
// NODE-ONLY (Vite config + Playwright harness, never shipped to the browser).
// How Node-side dev tooling talks to an internal service over TLS (ADR-0041 §2, §4).
//
// The Auth Controller and the Global Controller serve TLS only. Dev tooling reaches each at
// a FORWARDED address (`https://127.0.0.1:8443`), which the service's certificate does not
// name — the certificate names the SERVICE. So, exactly as an in-cluster client dialling a pod IP does, a Node client
// DIALS the address and VERIFIES the service: the connection goes to the URL's host and
// port, and the certificate must be valid for `AC_TLS_NAME` and chain to the internal CA
// bundle. Verification is never switched off and there is no `localhost` certificate.
//
// The bundle is the file named by `DT_INTERNAL_CA_BUNDLE` — written by scripts/layer7.sh
// (the browser suite) and scripts/dev-web.sh (`pnpm dev`) from the cluster's
// `internal-ca-bundle` ConfigMap. Consumers: vite.config.ts (the AC and GC proxies) and the
// e2e harness's direct AC and GC calls (`internalFetch`).
import { readFileSync } from 'node:fs';
import https from 'node:https';

/** The DNS name AC's internal certificate is verified for. */
export const AC_TLS_NAME = 'ac-service.dark-tower.svc.cluster.local';

/** The DNS name GC's internal certificate is verified for. */
export const GC_TLS_NAME = 'gc-service.dark-tower.svc.cluster.local';

/** The DNS name Prometheus's internal certificate is verified for. */
export const PROMETHEUS_TLS_NAME = 'prometheus.dark-tower-observability.svc.cluster.local';

/** The environment variable naming the internal CA bundle file. */
export const CA_BUNDLE_ENV = 'DT_INTERNAL_CA_BUNDLE';

/** The internal CA bundle (PEM). Throws, naming the fix, when it is not available. */
export function internalCaBundle(env: NodeJS.ProcessEnv = process.env): string {
  const path = env[CA_BUNDLE_ENV];
  if (path === undefined || path === '') {
    throw new Error(
      `${CA_BUNDLE_ENV} is not set: internal services are TLS-only (ADR-0041) and their ` +
        'certificates are verified against the internal CA bundle. scripts/dev-web.sh and ' +
        'scripts/layer7.sh set it; by hand: kubectl get configmap internal-ca-bundle ' +
        "-n dark-tower -o jsonpath='{.data.ca-bundle\\.pem}' > ca-bundle.pem",
    );
  }
  const pem = readFileSync(path, 'utf8');
  if (!pem.includes('BEGIN CERTIFICATE')) {
    throw new Error(`${CA_BUNDLE_ENV}=${path} holds no certificate`);
  }
  return pem;
}

/**
 * An agent whose connections are verified for `serviceName` against the internal CA
 * bundle, whatever address they are dialled at.
 *
 * The bundle is read on the FIRST connection, not at construction: vite.config.ts builds
 * its proxy agent every time the config is loaded (a build, a type-check, a unit-test run),
 * and only a dev server that actually proxies a request to AC needs the bundle. A missing
 * bundle then fails that request, loudly, with the fix in the message.
 */
class InternalTlsAgent extends https.Agent {
  #ca: string | undefined;

  constructor(
    private readonly serviceName: string,
    private readonly env: NodeJS.ProcessEnv,
  ) {
    super({ servername: serviceName });
  }

  override createConnection(
    options: Parameters<https.Agent['createConnection']>[0],
    callback?: Parameters<https.Agent['createConnection']>[1],
  ): ReturnType<https.Agent['createConnection']> {
    this.#ca ??= internalCaBundle(this.env);
    return super.createConnection(
      { ...options, ca: this.#ca, servername: this.serviceName },
      callback,
    );
  }
}

export function internalTlsAgent(
  serviceName: string,
  env: NodeJS.ProcessEnv = process.env,
): https.Agent {
  return new InternalTlsAgent(serviceName, env);
}

/** The subset of `fetch`'s init the harness uses. */
export interface InternalFetchInit {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
  signal?: AbortSignal;
}

/**
 * `fetch` for an internal service at a forwarded address: an `https://` URL is dialled as
 * written and its certificate verified for `serviceName`. Returns a standard `Response`.
 *
 * Node's global `fetch` cannot do this (it has no way to verify a certificate for a name
 * other than the URL's host), which is why this goes through `node:https`.
 */
export function internalFetch(
  serviceName: string,
  url: string,
  init: InternalFetchInit = {},
): Promise<Response> {
  const target = new URL(url);
  if (target.protocol !== 'https:') {
    return Promise.reject(
      new Error(`internalFetch: ${url} is not https — internal services are TLS-only`),
    );
  }
  return new Promise((resolve, reject) => {
    const request = https.request(
      target,
      {
        method: init.method ?? 'GET',
        headers: init.headers,
        agent: internalTlsAgent(serviceName),
        signal: init.signal,
      },
      (response) => {
        const chunks: Buffer[] = [];
        response.on('data', (chunk: Buffer) => chunks.push(chunk));
        response.on('error', reject);
        response.on('end', () => {
          // Inside an event handler a throw is an uncaught exception, not a
          // rejection: `new Response` throws for a status outside 200-599.
          try {
            const status = response.statusCode ?? 0;
            const headers = new Headers();
            for (const [name, value] of Object.entries(response.headers)) {
              // A repeated header (`set-cookie`) arrives as an array: keep every value.
              for (const v of typeof value === 'string' ? [value] : (value ?? [])) {
                headers.append(name, v);
              }
            }
            // A body is not allowed on these statuses by the Response constructor.
            const bodyless = status === 204 || status === 205 || status === 304;
            resolve(new Response(bodyless ? null : Buffer.concat(chunks), { status, headers }));
          } catch (error) {
            reject(error instanceof Error ? error : new Error(String(error)));
          }
        });
      },
    );
    request.on('error', reject);
    request.end(init.body);
  });
}
