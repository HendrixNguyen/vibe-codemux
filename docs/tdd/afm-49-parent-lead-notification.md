# AFM-49 · Parent Lead Agent Notification on Child `ReadyToMerge` / `Failed`

- **Ticket:** `AFM-49` (`42678aa5-3597-8103-9ea1-e83a4f8ea689`)
- **Scope:** `crates/daemon` only (`0` new Cargo crates, `0` protocol changes, `PROTOCOL_VERSION` remains `1`). Async unsolicited notification push in `fleet-ctl mcp-stdio` is deferred as a separate follow-up because `mcp::serve` is currently synchronous and external consumers already receive `ServerEvent::TicketUpdated`.

## 1. Single-Line PTY Notice Contract

- **Module:** `crates/daemon/src/ticket_session/parent_notice.rs`
- **Format:** Single-line prefixed compact JSON terminated with a single `\r` (Enter on both Unix PTY and Windows ConPTY):
  - `ReadyToMerge`: `[fleet-notice] {"child_id":"T-12","status":"ReadyToMerge","title":"Fix parser","branch":"T-12","diff":{"added":14,"removed":3,"files_changed":2},"verification":"passed"}\r`
  - `Failed`: `[fleet-notice] {"child_id":"T-13","status":"Failed","title":"Add tests","branch":"T-13","diff":{"added":5,"removed":0,"files_changed":1},"verification":"failed","error":"verification failed: exit status: 1"}\r`
- **Reportable Lanes:** `ParentNotice::from_ticket` emits notices only for terminal `TicketLane::ReadyToMerge` (`verification="passed"`, `error` omitted) and `TicketLane::Failed { error }` (`verification="failed"`, `error` present). Non-terminal lanes (`Working`, `NeedsYou`, `InReview`, `Merged`) produce no notice.
- **Sanitization & Size Bounds:** Control characters (`char::is_control`, including `\0`, `\r`, `\n`, `\t`, `\x1b`, and C1 controls) are replaced with spaces and consecutive whitespace is collapsed. Fields are capped on UTF-8 char boundaries (`child_id <= 128B`, `title <= 256B`, `branch <= 256B`, `error <= 512B`). If JSON escaping pushes an adversarial payload past `INPUT_LIMIT` (`4096` bytes, matching Windows ConPTY `CHUNK = 4096`), `Fields::shrink()` deterministically truncates `error`, then `title`, `branch`, and `child_id` on UTF-8 char boundaries until the encoded payload fits.

## 2. Dispatch & Concurrency Architecture

- **Single Authoritative Trigger (`session_dispatch.rs`):** `Dispatcher::notify_parent(&id)` runs in `Dispatcher::finish_worker` **after** `fail_ticket`/`detach_ticket` and `self.events.complete_ticket(&id)?`. This commits persisted ticket state and `ActiveWorktreeCount` before the parent wakes up and guarantees exactly-once emission matching persisted state (avoiding contradictory duplicates if a trailing I/O error flips `ReadyToMerge` to `Failed` via `fail_ticket`).
- **Guards:** Notifications are skipped when `shutting_down || *self.stop.borrow()`, when `parent_id` is absent or equals `ticket.id`, when `parent_id` is in `pending_removals`, on operator-initiated `RemoveTicket`, or when the parent route is absent/detached.
- **Dedicated Bounded Channel:** `WorkerHandle.notices` (`PARENT_NOTICE_QUEUE = 32`) is separate from the capacity-8 operator command queue (`WorkerHandle.route`) and attached via `TicketSession::set_notice_receiver`. Dispatch uses non-blocking `try_send`; a full or closed queue logs `event=parent_notice_dropped` without blocking `Dispatcher` or failing the child ticket.
- **Parent `NeedsYou` Safety (`ticket_session.rs`):** `ParentNoticeInbox` buffers incoming notices FIFO (cap `32`) while `TicketSession::awaiting_approval()` is `true` so a notice `\r` never answers or clears a pending human permission prompt. Buffered notices flush FIFO once the prompt is approved, dismissed, replied to, or invalidated.
- **Fault & Loop Safety:** `deliver_parent_notice` reuses `TicketSession::write` (`COMMAND_TIMEOUT = 1s`). On error it logs `event=parent_notice_delivery_failed` and drops the notice without retrying a potentially partial write or starving `exits`/`commands`/`pty.read`. `ParentNoticeInbox::recv()` clears `receiver = None` on channel close and disables `can_recv()` when full to prevent `tokio::select!` busy-spins. `self.notices.close()` runs alongside AFM-44's `pending_stop` cleanup in `TicketSession::run`.

## 3. Verification (`TC-49-01` .. `TC-49-10`)

- **Unit tests (`crates/daemon/src/ticket_session/parent_notice.rs`):**
  - `tc_49_01_notice_mirrors_terminal_child_lanes_only` — terminal vs non-terminal lane mapping and wire fields.
  - `tc_49_02_notice_is_single_line_sanitized_and_bounded` — control-char stripping, single trailing `\r`, valid UTF-8/JSON, and field/payload bounds.
  - `tc_49_03_inbox_preserves_order_caps_buffer_and_closes` — FIFO ordering, cap `32`, sender-drop survival, and `close()` behavior.
- **Async pump tests (`crates/daemon/src/ticket_session.rs`):**
  - `tc_49_04_pump_delivers_working_and_buffers_needs_you_fifo` — immediate delivery while `Working`, FIFO buffering while `NeedsYou`, state preserved until `DismissHookPrompt`, then ordered flush.
  - `tc_49_05_pump_drops_failed_notice_write_and_exits_cleanly` — injected `fail_after_prefix = true` attempts each notice once, delivers no complete notice, and exits cleanly on `AbortTicket`.
- **Cross-platform `Dispatcher` E2E tests (`crates/daemon/src/session_dispatch/parent_notice_tests.rs`):**
  - `tc_49_06_parent_receives_ready_and_failed_child_notices_e2e` — real parent Lead Agent waiting on 2 child tickets (`ReadyToMerge` with non-zero diff stats + `Failed`) receives exactly 2 valid `[fleet-notice]` JSON lines.
  - `tc_49_07_nonzero_exit_and_worker_io_error_notify_failed` — non-zero worker exit and `fail_ticket` I/O error paths.
  - `tc_49_08_no_verifier_and_self_parent_emit_no_notice` — detached child without `verify_cmd` and `parent_id == ticket.id` guard.
  - `tc_49_09_detached_parent_and_full_queue_do_not_block` — missing parent route and full `PARENT_NOTICE_QUEUE`.
  - `tc_49_10_shutdown_and_operator_removal_emit_no_notice` — `RemoveTicket` dismissal check, live active-child shutdown, and `stop.send_replace(true)` guard.

Run locally or in CI (Linux and native Windows ConPTY):

```sh
cargo test -p daemon --locked --lib tc_49_
cargo test -p daemon --locked --lib parent_notice
```
