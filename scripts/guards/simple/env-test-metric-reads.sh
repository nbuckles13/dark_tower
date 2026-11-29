#!/usr/bin/env bash
# Env-Test Metric Reads Guard — dt-guard subcommand.
# The Layer-7 suites (crates/env-tests, packages/web-app/e2e) must not wait on
# or assert the value of a counter or a state gauge; only a config gauge's
# value may be read, and which gauges those are comes from the metric catalog
# (`docs/observability/metrics/*.md`, Type line `Gauge (config`). Full policy
# logic lives in `crates/dt-guard/src/env_test_metric_reads.rs`; the
# presence/catalog allow-list lives in `env-test-metric-reads.yaml` beside
# this file.
# shellcheck source=./_dt_guard_wrapper.sh
source "$(dirname "${BASH_SOURCE[0]}")/_dt_guard_wrapper.sh" env-test-metric-reads
