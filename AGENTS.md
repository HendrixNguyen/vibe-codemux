# VibeCode-Mux repository instructions

VibeCode-Mux is a Rust control surface and persistent daemon for running coding agents in isolated Git worktrees.

## Workspace

- `core-protocol` owns shared ticket types, control messages, and terminal frame formats.
- `state-engine` owns terminal state and ticket lifecycle logic.
- `daemon` builds `fleet-daemon` and owns service, local IPC, PTY, and worktree lifecycle.
- `fleet-ctl` builds the command-line client.
- `ui-app` builds `fleet-ui`, the desktop control surface.

## Working on a ticket

Read the Notion ticket and its acceptance criteria before editing. Use one ticket per PR, preserve unrelated changes, and keep the diff within the ticket. Review platform-specific behavior on Windows and Linux when the change touches it. Report which checks ran locally and which passed in CI.

**Ask the user and wait for explicit approval before creating any new branch**, including when creating a worktree that would also create a branch. A request to fix an issue, review code, or merge an existing PR is not approval to create a branch. If you find work outside the current Notion ticket, report it and ask before starting it.

- [Product Specification & Roadmap](https://docs.google.com/document/d/1zj5m_Ucz05J3kwSsU4pYmahMQQ9VdJou/edit)
- [Research & Technical Specifications](https://docs.google.com/document/d/1LWTz4sx1mLJUjxRJxQOP1EzKBSD_u8XN/edit)
- [Ticket workflow skill](.agents/skills/vibe-codemux-ticket-workflow/SKILL.md)
- [Rust verification skill](.agents/skills/vibe-codemux-rust-verification/SKILL.md)

## Sprint planning and closeout

Architect and planning agents must apply the [sprint commitment gate](.agents/skills/vibe-codemux-ticket-workflow/SKILL.md#sprint-commitment-gate) before counting a ticket as committed. Name the production path, test, and prerequisites for each acceptance criterion. A component that can merge independently is not the same as a ticket that can finish independently.

Do not commit destructive or concurrency-sensitive acceptance to a sprint until a time-boxed feasibility check demonstrates a safe approach. If a prerequisite slips or the safety check fails, report the blocker and ask before changing scope or moving the Notion ticket. After merge, update the ticket with the exact evidence and outstanding criteria; mark it Done only after full acceptance and post-merge CI.

## Verification

Run from the workspace root using stable Rust with rustfmt and Clippy.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
```

Before pushing a merge candidate, run the relevant checks locally on that exact commit. For changes that depend on native Windows behavior (such as ConPTY, named pipes, or NTFS junctions), run the targeted tests on Windows or in the local Windows VM and record the commit, test commands, and results. Use a standard, non-elevated account on local NTFS when the ticket requires it. Cross-compiling does not count as a native test; if the platform is unavailable, report the missing evidence.

Before merging, verify the ticket's acceptance criteria and check that the latest PR commit passes the required Windows and Linux CI. Local checks are not a substitute for branch protection; avoid rerunning unchanged green candidates.
