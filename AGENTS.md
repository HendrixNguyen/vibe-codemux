# VibeCode-Mux repository instructions

VibeCode-Mux is a Rust control surface and persistent daemon for running coding agents in isolated Git worktrees.

## Workspace

- `core-protocol` owns shared ticket types, control messages, and terminal frame formats.
- `state-engine` owns terminal state and ticket lifecycle logic.
- `daemon` builds `fleet-daemon` and owns service, local IPC, PTY, and worktree lifecycle.
- `fleet-ctl` builds the command-line client.
- `ui-app` builds `fleet-ui`, the desktop control surface.

## Working on a ticket

Read the sprint ticket and its acceptance criteria before editing. Use one ticket per PR, preserve unrelated changes, and keep the diff within the ticket. Review platform-specific behavior on Windows and Linux when the change touches it. Report which checks ran locally and which passed in CI.

- [Product Specification & Roadmap](https://docs.google.com/document/d/1zj5m_Ucz05J3kwSsU4pYmahMQQ9VdJou/edit)
- [Research & Technical Specifications](https://docs.google.com/document/d/1LWTz4sx1mLJUjxRJxQOP1EzKBSD_u8XN/edit)
- [Ticket workflow skill](.agents/skills/vibe-codemux-ticket-workflow/SKILL.md)
- [Rust verification skill](.agents/skills/vibe-codemux-rust-verification/SKILL.md)

## Verification

Run from the workspace root using stable Rust with rustfmt and Clippy.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
```

Before merging, verify the ticket's acceptance criteria and check that the latest PR commit passes CI on Windows and Linux.
