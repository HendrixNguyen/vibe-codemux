# AFM-39 · `fleet-ctl` Lifecycle Commands (`spawn`, `send`, `merge`, `abort`)

## Scope

Extends `fleet-ctl` and `fleet-daemon` with full child-ticket orchestration while keeping Protocol v1 backward-compatible (`0` new Cargo crates, `0` new `ControlReply` variants, `crates/ui-app/src/ipc.rs:218` untouched).

## Protocol v1 & `parent_id` Propagation

- `ClientRequest::CreateTicket` gains one additive field:
  `#[serde(default, skip_serializing_if = "Option::is_none")] verify_cmd: Option<String>`.
- `fleet-ctl spawn`:
  - Uses explicit `--parent-id <ID>` when provided (without inspecting `$FLEET_TICKET_ID`).
  - Otherwise reads `$FLEET_TICKET_ID` if non-empty; fails closed with `invalid_args` if non-empty and invalid (non-UTF-8, whitespace-only, `> 128` bytes, or control characters).
  - Propagates `parent_id` through `Dispatcher::admit` → `CreateSessionParams` → `TicketSession::provision_and_start` → `lanes::initial_ticket` and `Lanes::set_parent_id`.
- Empty `base_branch` on `CreateTicket` resolves to the active project's configured `base_branch`.
- `--verify-cmd` overrides `.fleet/config.toml` `verify_cmd`, is validated via `shell_words::split` before worktree allocation, and executes without shell expansion with `FLEET_TICKET_ID` set.

## Lifecycle Actions (`send`, `merge`, `abort`)

- `send` (`TriageAction::SendReply`): validates non-empty UTF-8 `<= 4096` bytes without NUL, normalizes `\r\n`/`\n` to `\r` (ensuring a single trailing `\r`), writes to the live PTY, and transitions `NeedsYou → Working` only after `self.write` succeeds.
- `merge` (`TriageAction::TriggerMerge`): handled in `Dispatcher::trigger_merge` (serialized via `PendingMerge` on `Dispatcher`, with `wait_for_completion` in `local_ipc.rs`), revalidating clean primary + linked worktree, matching `commondir`, `ReadyToMerge` lane, fast-forwardability, and `check_filters` + dry-run checkout before advancing `refs/heads/<base_branch>` and transitioning to `TicketLane::Merged` without deleting the ticket worktree or branch.
- `abort` (`TriageAction::AbortTicket`): reuses existing `TicketSession` abort & process-tree reap; returns `NotFound` after exit.
