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

## Sprint commitment gate

Before finalizing the sprint plan or dispatching implementation agents:

1. **Map each Notion criterion to an end-to-end check.** Record the production entry point, expected outcome, test or evidence, owning ticket, and each prerequisite (including contract or configuration decisions). For prerequisites not on `main`, name their owning ticket and place them on the sprint's critical path ahead of the dependent work. If one is scheduled for a later sprint or has no agreed delivery path, do not count the dependent ticket as committed to finish. E.g., a `spec.md` writer can ship alone, but automatic creation cannot finish before real `CreateTicket` admission exists.
2. **Time-box feasibility before committing risky behavior.** For deletion, ownership, concurrency, or platform-specific behavior, name the safety invariant, prove it in a disposable fixture on the relevant platform, and record what must happen if the experiment fails. A proof of ownership is not proof that deletion stays safe while another process mutates the same Git metadata. If safe cleanup cannot be demonstrated, keep discovery read-only. Plan the unresolved work as a feasibility spike or ask the user to approve a narrower deliverable; do not silently change Notion acceptance.
3. **Parallelize only the independent work.** Give each subagent its own Notion ticket, owned files or interface, expected evidence, and a clear handoff point. Agree the shared contract and merge order up front. Component tests and parallel progress do not remove end-to-end dependencies. Follow `AGENTS.md` and wait for approval before creating any branch.
4. **Recheck at the first partial merge and at sprint close.** Distinguish `merged component`, `acceptance verified`, and `Done`. Comment on the Notion ticket with the exact PR/commit, test evidence, and any outstanding criterion, blocker, owner, and next step. Keep partially delivered tickets open; carry over the existing ticket with approval rather than creating a duplicate. Mark Done only after every applicable criterion and the required post-merge CI pass.
