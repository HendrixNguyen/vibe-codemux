# AFM-8 daemon lifecycle

`fleet-daemon` starts a detached worker by default. It uses `~/.agent-fleet` unless you pass `--state-dir PATH`. Each state directory has one owner, enforced by an exclusive OS lock on `daemon.lock` for the worker's lifetime. A separate `daemon.start.lock` serializes initialization so a failed start cannot appear to be a running daemon. Keep both lock files in place across runs.

The launcher returns success after `event=ready pid=...` or `event=already_running`. Startup failures return a nonzero exit code and a diagnostic on stderr. The worker uses its startup stdout for the acknowledgment and appends timestamped key-value lifecycle records to `daemon.log`. The launcher waits up to 10 seconds for startup and reaps its child on startup failure.

Unix workers run in their own session and handle SIGINT and SIGTERM. Windows workers detach from the launching console and request job breakaway. If the host denies breakaway, the launcher retries with console detachment only and emits `event=warning reason=job_breakaway_denied` on stderr. The worker remains subject to the host job's lifetime on that path. Ctrl+C and Ctrl+Break request graceful shutdown in Windows foreground mode. On either OS, run `fleet-daemon --state-dir PATH --stop` from a new terminal to request graceful shutdown of a running daemon. Expect `event=shutdown_requested` or, if already stopped, `event=not_running`. The request is asynchronous; wait for the shutdown log or lock release before restarting. Do not manually edit the private state directory's `daemon.stop` marker; the next startup clears any request left over from an earlier instance. [Windows process creation flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)

AFM-9 can retain a `daemon::Lifecycle` guard through teardown and clone its `Shutdown` handle for components that need to request or observe shutdown.

## Bounded demo

Run from the workspace root. The demo creates a temporary state directory, starts a detached worker, confirms a second launcher finds it, requests shutdown with `--stop`, and restarts once the worker releases the lock. The timer is a cleanup fallback, not the expected reason for shutdown.

Linux:

```sh
cargo build --locked -p daemon --bin fleet-daemon
cargo run --locked -p daemon --example lifecycle_demo -- ./target/debug/fleet-daemon
```

Native Windows PowerShell:

```powershell
cargo build --locked -p daemon --bin fleet-daemon
cargo run --locked -p daemon --example lifecycle_demo -- .\target\debug\fleet-daemon.exe
```

Expect `event=ready`, `event=already_running`, `event=shutdown_requested`, then `event=ready` with a new worker PID. The first worker's trace contains `event=shutdown reason=requested`.

## Manual terminal closure

### Linux

In a terminal at the workspace root, build and start the fixture. Save the printed directory and worker PID, then close the terminal.

```sh
cargo build --locked -p daemon --bin fleet-daemon
afm8_state=$(mktemp -d)
printf '%s\n' "$afm8_state"
./target/debug/fleet-daemon --state-dir "$afm8_state" --run-for 120
```

Within two minutes, open another terminal at the workspace root. Set `afm8_state` to the saved path and `afm8_pid` to the saved fixture PID. Run the duplicate probe and confirm `event=already_running` before sending SIGTERM.

```sh
./target/debug/fleet-daemon --state-dir "$afm8_state" --run-for 0
kill -TERM "$afm8_pid"
cat "$afm8_state/daemon.log"
```

After `event=shutdown reason=signal` appears, run the duplicate probe again. It should now report `event=ready` and exit at once.

### Native Windows PowerShell

In PowerShell at the workspace root, build and start the bounded fixture. Save the printed directory and close the PowerShell terminal window or tab.

```powershell
cargo build --locked -p daemon --bin fleet-daemon
$afm8State = Join-Path ([System.IO.Path]::GetTempPath()) ("afm8-" + [Guid]::NewGuid())
$afm8State
& .\target\debug\fleet-daemon.exe --state-dir $afm8State --run-for 120
```

Within two minutes, open another PowerShell terminal at the workspace root, set `$afm8State` to the saved path, and check for `event=already_running`.

```powershell
& .\target\debug\fleet-daemon.exe --state-dir $afm8State --run-for 0
& .\target\debug\fleet-daemon.exe --state-dir $afm8State --stop
Get-Content (Join-Path $afm8State 'daemon.log')
```

After the fixture logs `event=shutdown reason=requested`, rerun the probe. Expect `event=ready`. If the first launch reported `job_breakaway_denied`, note the host's job policy; this host may terminate the entire job on window closure. To check the console shutdown handler, wait for that bounded restart to exit, start the daemon with `--foreground`, press Ctrl+C, and check for `event=shutdown reason=signal`.

Each manual run leaves its temporary directory available for log inspection. Remove the directory after its fixtures have exited.

## Automated Win32 console-close probe

The separate **Windows console probe** workflow runs a bounded process-tree fixture on `windows-latest`. It starts the fixture in a disposable `conhost.exe` console, posts `WM_CLOSE` to that window, requires the launcher to record `CTRL_CLOSE_EVENT` and exit, and checks that the detached worker and its actual descendant both complete work after the close. If the runner cannot deliver the close event, the probe fails explicitly rather than reporting a pass. It is not one of the required Rust checks and does not cover Windows Terminal/ConPTY tab closure or its Job Object policy.

To run the probe on a native Windows host with classic console support:

```powershell
cargo test -p daemon --locked --bin fleet-daemon closing_a_win32_console_preserves_detached_worker_and_descendant -- --ignored --nocapture
```

## Test evidence

`cargo test -p daemon --locked --bin fleet-daemon detached_worker_and_descendant` runs a bounded process tree through the same native detach helper. A real child and its detached parent must both report completion after the test launcher has exited. This does not close a desktop terminal window; the interactive check above is still required.

`cargo test --offline --locked -p daemon --test lifecycle` on Linux with cached stable Rust 1.100.1:

- **Red before implementation:** `test result: FAILED. 0 passed; 4 failed`. The duplicate-start and lock-release tests found that the foreground process exited with code 0 before reporting readiness. Detached startup returned empty stdout. An unusable log path also returned code 0 with empty stdout and stderr.
- **Green after implementation:** `test result: ok. 4 passed; 0 failed`. The original tests check duplicate detection in an isolated directory, OS lock ownership and release through a clean restart, worker lifetime after launcher exit, and error reporting and recovery when log initialization fails.
- **Concurrent-start regression:** Before serializing initialization, 6 of 120 concurrent launches against an invalid log path reported `event=already_running`. After the fix, all 120 reported startup errors. A separate run of 24 valid launches produced one ready worker and 23 duplicate results.
- **Linux terminal closure:** Closing the launcher's controlling terminal hung up its shell. The detached worker still rejected a duplicate, logged graceful SIGTERM shutdown, and released the lock for restart.
- **Coverage before review fixes:** Rust instrumentation and `llvm-cov` measured 209 of 250 Linux source lines (83.60%) across `main.rs`, `platform.rs`, and `lifecycle.rs`.
- **Workspace:** Format, Clippy with `-D warnings`, locked build, all 44 tests including 10 lifecycle integration tests and the process-tree test, and the bounded demo passed locally. Interactive PowerShell terminal closure is tracked separately from automated Windows runner checks. Windows CI exposed two launcher issues: job breakaway can be denied, and inherited stdio pipe handles can make a caller wait for EOF until the worker stops. The launcher retries with console detachment alone when breakaway is denied and prevents the worker from inheriting the launcher's original stdio handles.
