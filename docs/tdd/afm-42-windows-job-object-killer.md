# AFM-42 — Windows Job Object Process Tree Killer

## Summary

`daemon::pty::PtySession::spawn` on Windows (`cfg!(windows)`) enables `kill_process_tree: true` so every Windows ConPTY ticket session is created suspended inside a Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and synchronously drained on teardown.

## Design

- **Containment (`crates/daemon/src/pty/windows/contained.rs`):**
  - Creates a kill-on-close Job Object (`create_kill_on_close_job`) and spawns the ConPTY child with `CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT`.
  - Assigns the suspended child to the job (`AssignProcessToJobObject`) before calling `ResumeThread`, guaranteeing all descendant processes (`node.exe`, `rust-analyzer.exe`, etc.) inherit job membership.
  - Resolves bare executable names via `core_protocol::resolve_executable_with` while passing absolute paths directly as `lpApplicationName`; supports optional `cwd` (`None` -> `ptr::null()`).
  - Chains `FLEET_IPC_ENDPOINT` alongside `AUTH_SHIM_ENV` in `environment_block` and quotes `\n` / `\x0b` in `command_line` per MSVCRT rules.
- **Synchronous Drain (`stop_job`):**
  - Calls `TerminateJobObject(job, 1)` and polls `QueryInformationJobObject(..., JobObjectBasicAccountingInformation, ...)` every `10ms` (`JOB_DRAIN_POLL`) up to `3s` (`JOB_DRAIN_DEADLINE`, strictly below `ticket_session::REAP_DEADLINE`) until `ActiveProcesses == 0`.
  - Keeps `job` open until `ActiveProcesses == 0` and never swallows `TerminateJobObject` or `QueryInformationJobObject` errors.
  - Wired into all three teardown paths in `crates/daemon/src/pty/windows.rs`: `supervise()` cancel/drop, natural parent exit finalization, and startup-send rollback.
  - Draining completes *before* `PtyExitEvent` is emitted, allowing `std::fs::remove_dir_all` to delete the worktree immediately with zero `Access Denied` errors.

## Test Coverage

| ID | Test | Scope |
| --- | --- | --- |
| `TC-42-01` | `windows_job_object_releases_grandchild_file_lock_immediately_on_drop` | Cancel/drop terminates & drains grandchild holding exclusive NTFS lock; immediate `remove_dir_all` succeeds |
| `TC-42-02` | `windows_job_object_releases_stray_grandchild_file_lock_on_natural_parent_exit` | Natural parent exit terminates & drains stray grandchild holding exclusive NTFS lock; immediate `remove_dir_all` succeeds |
| `TC-42-03` | Existing `windows_conpty` tests (3 tests) | Bare exe, `cwd: None`, RGB/alt-screen/resize, exit code `259`, missing CWD |
| `TC-42-04` | `windows_job_contained_ticket_pty_strips_verbatim_cwd_and_preserves_env_and_args` | Absolute exe, `\\?\` stripping on CWD, `FLEET_TICKET_ID`, quotes/slashes arg round-trip |
| `TC-42-05` | `contained::tests::*` (5 unit tests) | `drain_active_processes` (0-sleep fast path, polling, error propagation, timeout) and `command_line` quoting |

## Verification

- **Linux (regression only):**
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`
  - `cargo build --workspace --locked --offline`
  - `cargo test --workspace --locked --offline`
- **Windows CI (`windows-latest` — required for AC-1 & AC-2):**
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`
  - `cargo test -p daemon --locked --lib pty::backend::contained`
  - `cargo test -p daemon --locked --test windows_conpty -- --nocapture`
  - `cargo test -p daemon --locked --test auth_terminal --test create_ticket_modes --test remove_ticket --test local_ipc`
  - `cargo test --workspace --locked`
