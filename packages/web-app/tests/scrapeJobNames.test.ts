// Node-tier drift pin for the Prometheus scrape job names the browser suite
// keys its reads on (`e2e/mhLegRules.ts`: `up{job=...}` and the per-replica
// config gauges of the MH-replacement legs). Their SSoT is the `job_name:` keys
// of the deployed config; a rename there would otherwise empty every such read.
//
// This is what remains of `tests/s1Diagnostic.test.ts`: the S1 missing-sender
// classifier and its metric-name pins were deleted with the diagnostic itself
// (operator ruling, 2026-11-28: the browser suite reads no counter, not even to
// decorate a failure). Only GC and MC are pinned: the MH job-name constant was
// deleted with its last TypeScript consumer (the browser suite's `up` wait on a
// run-owned MH), so there is no MH name here left to drift.

import { describe, expect, test } from 'vitest';

import { readRepo } from './_rustSource.js';
import { GC_SCRAPE_JOB, MC_SCRAPE_JOB } from '../e2e/mhLegRules.js';

describe('the scrape job names match their SSoT (prometheus.yml)', () => {
  const yml = readRepo('infra/kubernetes/observability/prometheus.yml');
  const declaresJob = (job: string): boolean => yml.includes(`job_name: '${job}'`);

  test.each([GC_SCRAPE_JOB, MC_SCRAPE_JOB])("job_name: '%s' is declared", (job) => {
    expect(declaresJob(job)).toBe(true);
  });

  test('positive control: an undeclared job name is not found', () => {
    expect(declaresJob(`${GC_SCRAPE_JOB}-renamed`)).toBe(false);
  });
});
