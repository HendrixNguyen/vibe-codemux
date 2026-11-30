---
name: vibe-codemux-rust-verification
description: Use when validating VibeCode-Mux Rust changes, reviewing a workspace or CI change, or checking a PR's Linux and Windows results.
---

# Verify VibeCode-Mux Rust changes

1. Run the verification commands in [AGENTS.md](../../../AGENTS.md) from the repository root. If packages or targets changed, also run `cargo metadata --no-deps --format-version 1` and check the workspace members and targets against the ticket.
2. Read the first actionable diagnostic for each failure, fix issues within the ticket, and rerun affected checks. If a check is blocked by a missing toolchain or platform dependency, record it as unverified.
3. Inspect the latest PR commit's Linux and Windows CI results when available. Report local and CI results separately, including any checks still pending.
