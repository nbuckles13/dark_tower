#!/usr/bin/env bash
# Plaintext-Links Guard (ADR-0041 §7) — dt-guard subcommand. Fails on a plaintext
# scheme or TLS-off setting where internal links are configured, beyond the
# shrinking allow list in `plaintext-links.yaml` beside this file. Full logic
# lives in `crates/dt-guard/src/plaintext_links.rs`.
# shellcheck source=./_dt_guard_wrapper.sh
source "$(dirname "${BASH_SOURCE[0]}")/_dt_guard_wrapper.sh" plaintext-links
