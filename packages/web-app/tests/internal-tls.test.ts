// File: packages/web-app/tests/internal-tls.test.ts
//
// vite/internalTls.ts — the refusal paths. The verified path (dial the forwarded address,
// verify the AC service) needs a real certificate from the internal CA and is exercised by
// the browser suite against the cluster (every sign-in goes through the Vite proxy, and
// global-setup's AC health probe through `internalFetch`).
import { mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import {
  AC_TLS_NAME,
  CA_BUNDLE_ENV,
  internalCaBundle,
  internalFetch,
  internalTlsAgent,
} from '../vite/internalTls.js';

describe('internalCaBundle', () => {
  it('names the variable and the fix when the bundle is not configured', () => {
    expect(() => internalCaBundle({})).toThrow(/DT_INTERNAL_CA_BUNDLE is not set/);
    expect(() => internalCaBundle({ [CA_BUNDLE_ENV]: '' })).toThrow(/kubectl get configmap/);
  });

  it('refuses a file that holds no certificate', () => {
    const file = join(mkdtempSync(join(tmpdir(), 'dt-ca-')), 'ca.pem');
    writeFileSync(file, 'not a certificate\n');
    expect(() => internalCaBundle({ [CA_BUNDLE_ENV]: file })).toThrow(/holds no certificate/);
  });

  it('returns the PEM of a configured bundle', () => {
    const file = join(mkdtempSync(join(tmpdir(), 'dt-ca-')), 'ca.pem');
    const pem = '-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n';
    writeFileSync(file, pem);
    expect(internalCaBundle({ [CA_BUNDLE_ENV]: file })).toBe(pem);
  });
});

describe('internalTlsAgent', () => {
  it('can be built without a bundle (the config is loaded by builds and type-checks)', () => {
    expect(() => internalTlsAgent(AC_TLS_NAME, {})).not.toThrow();
  });
});

describe('internalFetch', () => {
  it('refuses a plaintext URL instead of dialling it', async () => {
    await expect(internalFetch(AC_TLS_NAME, 'http://127.0.0.1:8443/health')).rejects.toThrow(
      /is not https/,
    );
  });
});
