#!/usr/bin/env bash
# Env-Test Counter Reads Guard — dt-guard subcommand.
# The Layer-7 suites (crates/env-tests, packages/web-app/e2e) must not wait on
# or assert a Prometheus counter value. Full policy logic lives in
# `crates/dt-guard/src/env_test_counter_reads.rs`; the presence/catalog
# allow-list lives in `env-test-counter-reads.yaml` beside this file.
# shellcheck source=./_dt_guard_wrapper.sh
source "$(dirname "${BASH_SOURCE[0]}")/_dt_guard_wrapper.sh" env-test-counter-reads
