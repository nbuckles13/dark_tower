## Check: Env-Test Shared-State Evidence

**Scope (overrides the preamble's test-file exclusion).** This check applies ONLY to `crates/env-tests/**` (both `src/` and `tests/`) and `packages/web-app/e2e/**`, in Rust and TypeScript. Those trees ARE test code and are IN scope for this check. It gives no signal elsewhere.

**Why.** Env-tests run against a shared, long-lived cluster. MC, GC and MH pods persist across tests and across runs, and other suites, earlier runs and background activity move their metrics. A test that waits for, or asserts the value of, a series those other actors also move fails or hangs because of activity it does not own, and blames the diff under test. Metrics cannot carry test identity (`meeting_id` is a forbidden label), so a test's own evidence must come from something it owns.

**Definitions.** A *shared-instance series* is any metric series on an MC, GC or MH pod that the test does not own exclusively. *Owned*: an MH pod or slot the test acquired through the MH pool fixture; client-telemetry series filtered to the run's own `org_id` (the run owns its org). Everything else is shared.

### Accepted (do NOT flag)

- **A1 — rise over the test's own settled baseline**, per instance, through the existing helpers (`settled_baseline` + `poll_until_any_instance_above` in Rust; `waitFor*Above` / `pollUntilAnyInstanceAbove` in `mcMetrics.ts`). Others' activity can only cause a false pass, never a false fail. It must not be the sole proof of the behaviour under test.
- **A2 — any shape on an instance the test owns exclusively.**
- **A3 — config-echo gauges**: gauges that publish a deployed config value (timeouts, limits, margins, budgets). They are static per deployment, not live state; reading them, deriving bounds from them, or asserting instances agree is fine.
- **A4 — Loki checks keyed on the test's own id** (its meeting id, participant id, handler id), including negative ones ("no error line for MY meeting").
- **A5 — a single-read, fail-loud headroom PRECONDITION** on a shared gauge: read once before acting, and fail immediately with a PRECONDITION message if there is not enough room. Not a wait, not an outcome assertion.

### Banned (flag)

Both **waiting** and **asserting** are covered. Waiting for a shared value is the same defect as asserting it.

- **B1 — waiting or polling until a shared-instance series reaches a value or bound** (e.g. "until a fleet gauge reads 0", "until the count drops below N"). Typical shapes: a loop or `poll_until_*` whose exit condition compares a shared live-state series to a target.
- **B2 — asserting an absolute value, an upper bound, or "did not rise"** on a shared-instance series (e.g. `== 0` on a counter summed across shared pods; `after == before` on a fleet counter), unless the requirement under test is explicitly fleet-scoped and says so.

**Named exception (the only one):** `crates/env-tests/tests/44_gc_mh_registration.rs` may assert "did not rise within this test's own `#[serial]` window" for the GC reject counters, and only if per-id evidence for its owned MH does not exist. Any contributor within that window is itself a defect against the same requirement. This exception is the whole of what file 44 may do on those counters: a lifetime absolute such as `== 0` on the shared GC pods is still B2, and the file's "the cluster shows zero" wording does not make it a fleet-scoped requirement.

**Not in scope:** ADR-0032 `MetricAssertion` (each test gets its own thread-local recorder, so it owns those series); removed lines.

**Report** each finding as `[env-test-shared-state-evidence]` with the file:line, which rule (B1/B2) it breaks, and the series involved. Do not flag A1–A5 patterns.
