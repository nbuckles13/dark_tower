// Node-tier drift pin for the Prometheus scrape job name the browser suite
// keys its reads on (`e2e/mhLegRules.ts`: `up{job=...}` and MC's config gauge
// for the MH-replacement legs). Its SSoT is the `job_name:` key of the
// deployed config; a rename there would otherwise empty every such read.
//
// This is what remains of `tests/s1Diagnostic.test.ts`: the S1 missing-sender
// classifier and its metric-name pins were deleted with the diagnostic itself
// (operator ruling, 2026-11-28: the browser suite reads no counter, not even to
// decorate a failure). Only MC is pinned: the MH job-name constant was deleted
// with its last TypeScript consumer (the browser suite's `up` wait on a
// run-owned MH), and the GC one with its last (the per-replica GC gauge reads
// of the removed-MH settle, replaced by GC's selectable-handlers API), so
// neither name is here left to drift.

import { describe, expect, test } from 'vitest';

import { readRepo } from './_rustSource.js';
import { MC_SCRAPE_JOB } from '../e2e/mhLegRules.js';

describe('the scrape job names match their SSoT (prometheus.yml)', () => {
  const yml = readRepo('infra/kubernetes/observability/prometheus.yml');
  const declaresJob = (job: string): boolean => yml.includes(`job_name: '${job}'`);

  test.each([MC_SCRAPE_JOB])("job_name: '%s' is declared", (job) => {
    expect(declaresJob(job)).toBe(true);
  });

  test('positive control: an undeclared job name is not found', () => {
    expect(declaresJob(`${MC_SCRAPE_JOB}-renamed`)).toBe(false);
  });
});
