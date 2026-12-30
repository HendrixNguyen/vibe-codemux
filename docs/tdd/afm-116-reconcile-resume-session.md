# AFM-116 · Reconcile Detached Sessions & 1-Click Resume Session

## Overview

`AFM-116` closes two Sprint 06.5 dogfooding gaps around daemon restarts and exited sessions:

1. **Detached session reconciliation:** Persisted tickets from a prior `fleet-daemon` instance (or tickets whose PTY exited naturally / via `AbortTicket` without a terminal lane transition) no longer display a stale pulsing `Working` badge. They are reconciled to `detached: true` while `ActiveWorktreeCount` is `0`.
2. **1-click Resume Session:** Operators can relaunch a harness PTY inside a ticket's existing verified/owned worktree via `ClientRequest::ResumeTicket { ticket_id }` and the `#drawer-action-resume` button in the Inspection Drawer footer.

## Protocol & Persistence (`core-protocol`, `daemon`)

- **`TaskTicket::detached` (`crates/core-protocol/src/ticket.rs`):**
  - Additive `#[serde(default, skip_serializing_if = "std::ops::Not::not")] pub detached: bool`.
  - Protocol v1 and `state.json` v1 remain strictly backward-compatible: legacy JSON without `"detached"` deserializes with `detached == false` and re-serializes without `"detached"`.
- **`ClientRequest::ResumeTicket { ticket_id: String }` (`crates/core-protocol/src/control.rs`):**
  - Additive request variant returning `ControlReply::Ok { ticket_id: Some(ticket_id) }` or `ControlReply::Error { code: RequestError }`.
  - Added to `wait_for_completion` in `crates/daemon/src/local_ipc.rs` so Git ownership verification, harness resolution, and PTY spawn do not hit the 2s command deadline.
- **Startup & Exit Reconciliation:**
  - `TicketState::archive_previous_sessions` (`crates/daemon/src/ticket_state.rs`) reconciles all stored tickets using `is_live_lane(&record.ticket.lane)`: `Working`, `NeedsYou`, and `InReview` become `detached = true`; `ReadyToMerge`, `Merged`, and `Failed` stay `detached = false`.
  - `Dispatcher::finish_worker` (`crates/daemon/src/session_dispatch.rs`) calls `EventPublisher::detach_ticket(&id)` on clean exit (`Ok(())`) before `complete_ticket(&id)`, persisting and broadcasting `detached = true` while `fail_ticket_if` clears `detached = false`.

## Resume Safety Chain (`TicketSession::resume_in_worktree` & `Dispatcher::resume_ticket`)

1. **Dispatcher preflight:** Validates `valid_ticket_id`, ticket existence (`NotFound`), no live route or concurrent resume/removal/project switch (`Busy`), not `Merged` and not `teardown_unverified` (`InvalidRequest`), recorded worktree path present (`InvalidRequest`), active project present (`UnsupportedRequest`), and `has_capacity(limit, routes.len(), admissions.len() + resumes.len())` (`Busy`).
2. **Blocking verification (`TicketSession::resume_in_worktree`):**
   - Verifies primary checkout is non-worktree and canonicalizes `workdir` and `commondir`.
   - Enforces managed root containment (`worktree_root`, `repo_hash(primary)`, `expected_checkout`), `ordinary_directory` (rejects missing dirs, Unix symlinks, and Windows reparse points), and checks `other_active_workspaces` for collisions (`Busy`).
   - Verifies Git admin dir (`worktrees/<id>`), `AFM-111` ownership receipt (`worktree_receipt::owned_branch`), `worktree_recovery::managed_record`, and `open_managed_checkout`.
   - Verifies branch integrity (`valid_ticket_branch`, v2 receipt attribution, `ticket.branch_name`, not a local base branch).
   - Resolves harness (`admission::resolve_harness`, mapping `HarnessUnavailableError` to `RequestError::HarnessUnavailable`).
   - Prepares interactive `PreparedSession` (`prompt = None`), registers `diff_watcher::Watcher`, spawns PTY in `ViewportRegistry`, and restores metadata via `Lanes::restore_metadata` (`detached = false`, `lane = Working`).
3. **Completion (`Dispatcher::finish_resume`):** Registers workspace in `EventPublisher::register_ticket_workspace` (updating `ActiveWorktreeCount`), adds worker route, and replies `ControlReply::Ok`.

## UI & Viewport Reattachment (`ui-app`, `fleet-ctl`)

- **Badges (`crates/ui-app/src/badges.rs`):** `DetachedBadge` (`"Detached"`, amber pill, static dot `DETACHED_DOT`, `data-detached="true"`) and `TicketStatusBadge` used in `ticket_row.rs` and `inspection_drawer.rs`.
- **Ticket Board (`crates/ui-app/src/ticket_board/model.rs`, `ticket_board.rs`):** Detached non-terminal tickets render in `#ticket-board-detached` instead of active pulsing lanes and move back to `ActiveLane::Working` upon resume.
- **Drawer Footer (`crates/ui-app/src/drawer_footer.rs`):** `build_triage_action` disables Approve/Reject/Abort while `ticket.detached` is `true`. `#drawer-action-resume` (`Resume Session`) uses single-flight `PendingOp::Resume`, surfaces clear `RequestError` messages, and reuses existing `fleet.css` classes.
- **Viewport Reattachment (`crates/ui-app/src/modal_router.rs`, `shell.rs`):** `resume_epoch` advances `viewport_generation` and `DrawerTerminalBody` `canvas_session_mount_key` on `on_resumed` or external `detached -> live` transitions so `use_viewport_stream` reconnects from `Closed` to `Live` and `Vt100TerminalCanvas` remounts and resizes the new PTY.
- **`fleet-ctl status` (`crates/fleet-ctl/src/commands.rs`):** Displays `"detached"` when `ticket.detached` is `true`.
