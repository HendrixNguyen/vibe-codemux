---
name: vibe-codemux-ticket-workflow
description: Use when planning or implementing a VibeCode-Mux sprint ticket, or preparing its pull request for review.
---

# VibeCode-Mux ticket workflow

1. Read [AGENTS.md](../../../AGENTS.md), the ticket, and the specification sections the ticket cites. Review its acceptance criteria and prerequisites. If a private source is unavailable, use a supplied export and report any missing evidence that affects the implementation.
2. Inspect the affected crates and the current diff. Follow existing patterns and preserve unrelated changes.
3. Implement the ticket in the owning crates. Keep follow-up tickets out of the diff.
4. Use the [Rust verification skill](../vibe-codemux-rust-verification/SKILL.md) to check the changes and verify any additional ticket-specific acceptance criteria.
5. In the PR, link the ticket and summarize the affected behavior, the acceptance criteria verified, and the local and CI results. Flag any remaining blockers.
