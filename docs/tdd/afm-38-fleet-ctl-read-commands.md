# AFM-38 · `fleet-ctl` Read Commands (`list-harnesses`, `status`, `inspect-diff`)

## Overview

AFM-38 adds three fast, read-only subcommands to `fleet-ctl` (`list-harnesses`, `status`, and `inspect-diff`) over the existing v1 local IPC protocol while keeping `fleet-ctl notify` backward-compatible and adding zero new Cargo dependencies.

## Protocol Contract (v1 Additive)

In `crates/core-protocol/src/control.rs`:

- `ClientRequest::ListHarnesses` -> `ControlReply::Harnesses { project: Option<String>, harnesses: BTreeMap<String, ProjectHarness> }`
- `ClientRequest::GetStatus { ticket_id: Option<String> }` -> `ControlReply::Status { project: Option<String>, active_worktree_count: usize, tickets: Vec<TaskTicket> }`
- `ClientRequest::InspectDiff { ticket_id: String }` -> `ControlReply::Diff { ticket_id: String, diff: TicketDiff, files: Vec<DiffFile> }`

`ControlReply` derives `PartialEq` (without `Eq`) to embed `TaskTicket`, matching `ServerEvent` and `ControlMessage`.

## CLI & Output Contract

- `fleet-ctl list-harnesses [--json]`
  - `--json` stdout: `{"project": "/path" | null, "harnesses": { "<id>": { ... } }}`
- `fleet-ctl status [--ticket <ID>] [--json]`
  - `--json` stdout: `{"project": "/path" | null, "active_worktree_count": <n>, "tickets": [ ... ]}`
- `fleet-ctl inspect-diff --ticket <ID> [--json]` (also accepts positional `<ID>` and `--ticket=<ID>`)
  - `--json` stdout: `{"ticket_id": "<ID>", "diff": {"added": <n>, "removed": <n>, "files_changed": <n>}, "files": [{"path": "...", "added": <n>, "removed": <n>}]}`
- Structured errors (`--json` on stderr, `ExitCode::FAILURE`):
  - `{"error":"<code>","message":"<human-readable message>"}`
  - Codes: `invalid_args`, `not_found`, `daemon_unreachable`, `timeout`, `protocol_error`, `busy`, `unsupported_request`, `unsupported_version`, `session_io`, `daemon_error`.

## `< 30ms` Latency Strategy

- **`list-harnesses`:** Reads the cached `ProjectState::active()` binding in memory inside `Dispatcher::handle()` without spawning `auth_probe` subprocesses (`AUTH_PROBE_TIMEOUT = 4000ms`).
- **`status`:** Reads `EventPublisher::status_snapshot()` under the in-memory `Snapshots` mutex with zero disk or git I/O, returning tickets sorted deterministically by `ticket.id`.
- **`inspect-diff`:** Uses `Registration::scan_detailed()` on a bounded `spawn_blocking` pool (max 8 concurrent scans) via in-process `libgit2` (`git2`), avoiding both the 300ms background watcher debounce and `git` subprocess overhead, while normalizing paths to POSIX `/` and excluding Fleet-managed-hook-only edits.
