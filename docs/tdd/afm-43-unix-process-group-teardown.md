# AFM-43 — Unix Process-Group (`killpg`) & Graceful `SIGTERM` → `SIGKILL` Teardown

Every Unix `PtySession::spawn` call (`crates/daemon/src/pty.rs`) now defaults to `kill_process_tree: cfg!(unix)`, giving all ticket PTY sessions the same dedicated process-group teardown previously enabled only for ephemeral auth sessions. Windows ConPTY process-tree containment remains separate.

## Process-Group Lifecycle & Teardown

1. **Session / PGID isolation (`crates/daemon/src/pty/unix.rs`):** On spawn, `pre_exec` calls `setsid()` and `ioctl_tiocsctty` so the child becomes its own session and process-group leader (`pgid == child_pid`). Because `std::process::Command::spawn()` waits on its `CLOEXEC` exec-error pipe until `pre_exec` and `execve()` finish, `pgid == child.id()` is established before the reaper or spawn-rollback path can signal the group.
2. **No premature `SIGHUP` on drop:** When `kill_process_tree` is enabled, the reaper thread holds a duplicated `group_master` file descriptor open until `reap_process_group` returns, preventing the kernel TTY driver from sending `SIGHUP` before `reap_process_group` delivers `SIGTERM`.
3. **Timed `SIGTERM` → `SIGKILL` sweep (`reap_process_group`):**
   - On cancellation/drop, the reaper sends `kill_process_group(group, Signal::TERM)` (`killpg`) and polls the leader for up to `GROUP_STOP_GRACE` (`250ms`, `REAP_INTERVAL = 25ms`).
   - Polling uses `waitid(WaitId::Pid(group), EXITED | NOHANG | NOWAIT)` so the leader remains unreaped (zombie) until after `kill_process_group(group, Signal::KILL)` executes, preventing PGID recycling before the final sweep.
   - If the leader exits naturally (or exits immediately on `SIGTERM`) while background grandchildren remain alive in the same PGID, `reap_process_group` still runs `kill_process_group(group, Signal::KILL)` before `child.wait()` and before emitting `PtyExitEvent`.
   - `kill_process_group` tolerates `ESRCH` when no process remains in the group; unexpected `waitid` errors fail closed as `PtyExitOutcome::WaitFailed`.
4. **Worktree-removal ordering:** `TicketSession::finish()` drops `self.pty` and awaits `PtyExitEvent` (up to `REAP_DEADLINE`) before returning. `Dispatcher::stop_for_removal` persists `teardown_unverified = true` prior to cancelling the worker, and `Dispatcher::finish_worker` clears `teardown_unverified = false` and invokes `worktree_cleanup::cleanup_ticket_worktree` only after verified reap.

## Known Unix Boundary

Grandchildren that explicitly call `setsid()` or `setpgid()` to detach into a different session or process group leave the PTY's process group and are outside POSIX `killpg` ownership. Full containment of detached daemons would require Linux cgroups v2 or PID namespaces.

## Verification

| Test ID | File & Test | Coverage |
| --- | --- | --- |
| `TC-43-01` | `crates/daemon/tests/unix_pty.rs` (`tc_43_01_sigterm_cooperative_grandchild_exits_gracefully_in_process_group`) | Dedicated PGID (`getpgid`), graceful `SIGTERM` handling before `SIGKILL`, clean exit code `0`, zero surviving processes |
| `TC-43-02` | `crates/daemon/tests/unix_pty.rs` (`tc_43_02_sigterm_ignoring_grandchild_is_force_killed_after_grace_period`) | `SIGTERM`-ignoring leader & grandchild survive `SIGTERM`, wait >= `250ms` (`GROUP_STOP_GRACE`), force-killed by `killpg(SIGKILL)` |
| `TC-43-03` | `crates/daemon/tests/unix_pty.rs` (`tc_43_03_natural_leader_exit_reaps_surviving_grandchild_before_exit_event`) | Natural leader `exit 0` still sweeps surviving `SIGTERM`-ignoring grandchild before `PtyExitEvent` and PTY EOF |
| `TC-43-04` | `crates/daemon/tests/unix_pty.rs` (`tc_43_04_fast_leader_term_exit_still_kills_sigterm_ignoring_grandchild`) | Fast leader `SIGTERM` exit still triggers `killpg(SIGKILL)` on `SIGTERM`-ignoring grandchild |
| `TC-43-05` | `crates/daemon/tests/remove_ticket.rs` (`tc_43_05_unix_remove_ticket_reaps_process_group_before_worktree_delete`) | End-to-end `RemoveTicket` waits >= `250ms`, reaps `SIGTERM`-ignoring grandchild before worktree deletion, clears `teardown_unverified` |

Run locally on Linux (Dual-OS CI covers Linux & Windows):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test -p daemon --locked --offline --test unix_pty
cargo test -p daemon --locked --offline --test remove_ticket
cargo test -p daemon --locked --offline --test auth_terminal
cargo test -p daemon --locked --offline session_dispatch::project_tests
cargo build --workspace --locked --offline
cargo test --workspace --locked --offline
```
