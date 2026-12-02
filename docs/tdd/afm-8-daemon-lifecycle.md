# AFM-8 daemon lifecycle

`fleet-daemon` starts a detached worker by default. It uses `~/.agent-fleet` unless you pass `--state-dir PATH`. Each state directory has one owner, enforced by an exclusive OS lock on `daemon.lock` for the worker's lifetime. A separate `daemon.start.lock` serializes initialization so a failed start cannot appear to be a running daemon. Keep both lock files in place across runs.

The launcher returns success after `event=ready pid=...` or `event=already_running`. Startup failures return a nonzero exit code and a diagnostic on stderr. The worker uses its startup stdout for the acknowledgment and appends timestamped key-value lifecycle records to `daemon.log`. The launcher waits up to 10 seconds for startup and reaps its child on startup failure.

Unix workers run in their own session and handle SIGINT and SIGTERM. Windows workers detach from the launching console and request job breakaway. If the host denies breakaway, the launcher retries with console detachment only. In that case, the worker remains subject to the host job's lifetime and may not survive if the host terminates the job. Ctrl+C and Ctrl+Break request graceful shutdown in Windows foreground mode. Use `--run-for SECONDS` for a detached Windows run that needs a bounded graceful exit. [Windows process creation flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)

AFM-9 can retain a `daemon::Lifecycle` guard through teardown and clone its `Shutdown` handle for components that need to request or observe shutdown.

## Bounded demo

Run from the workspace root. The demo creates a temporary state directory and uses an idle, three-second daemon as its child fixture. It checks that a second launch finds the running worker, waits for the lock to release, and starts again using the same directory.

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

Expect `event=ready`, `event=already_running`, then `event=ready` with a new worker PID. The trace includes a shutdown record for each run.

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
Get-Content (Join-Path $afm8State 'daemon.log')
```

After the fixture logs `event=shutdown reason=run_for_elapsed`, rerun the probe. Expect `event=ready`. To check the console shutdown handler, wait for that bounded restart to exit, start the daemon with `--foreground`, press Ctrl+C, and check for `event=shutdown reason=signal`.

Each manual run leaves its temporary directory available for log inspection. Remove the directory after its fixtures have exited.

## Test evidence

`cargo test --offline --locked -p daemon --test lifecycle` on Linux with cached stable Rust 1.100.1:

- **Red before implementation:** `test result: FAILED. 0 passed; 4 failed`. The duplicate-start and lock-release tests found that the foreground process exited with code 0 before reporting readiness. Detached startup returned empty stdout. An unusable log path also returned code 0 with empty stdout and stderr.
- **Green after implementation:** `test result: ok. 4 passed; 0 failed`. The original tests check duplicate detection in an isolated directory, OS lock ownership and release through a clean restart, worker lifetime after launcher exit, and error reporting and recovery when log initialization fails.
- **Concurrent-start regression:** Before serializing initialization, 6 of 120 concurrent launches against an invalid log path reported `event=already_running`. After the fix, all 120 reported startup errors. A separate run of 24 valid launches produced one ready worker and 23 duplicate results.
- **Linux terminal closure:** Closing the launcher's controlling terminal hung up its shell. The detached worker still rejected a duplicate, logged graceful SIGTERM shutdown, and released the lock for restart.
- **Coverage:** Rust instrumentation and `llvm-cov` measured 209 of 250 Linux source lines (83.60%) across `main.rs`, `platform.rs`, and `lifecycle.rs`.
- **Workspace:** Format, Clippy with `-D warnings`, locked build, all 42 tests including 9 lifecycle tests, and the bounded demo passed locally. Interactive PowerShell terminal closure is tracked separately from automated Windows runner checks. Windows CI exposed two launcher issues: job breakaway can be denied, and inherited stdio pipe handles can make a caller wait for EOF until the worker stops. The launcher retries with console detachment alone when breakaway is denied and prevents the worker from inheriting the launcher's original stdio handles.
