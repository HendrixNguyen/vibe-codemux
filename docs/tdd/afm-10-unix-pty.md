# AFM-10 — Unix PTY

`daemon::pty::PtySession::spawn` opens a native terminal with `portable-pty` and accepts a configured `std::process::Command`. The launcher keeps Rust's native startup-error reporting: a missing working directory or failed `exec` is an error, never a fallback to the user's home. It overrides `FLEET_TICKET_ID` with the session ticket and defaults to `TERM=xterm-256color` unless the command explicitly supplies a nonempty `TERM`.

Run it in a Tokio runtime with I/O enabled. The session has an async reader and a serialized async writer. Stdout and stderr share one raw stream. Use one reader. A closed write side returns `BrokenPipe`; cancelling a write can leave a prefix already delivered.

Pass the sender from `tokio::sync::mpsc::unbounded_channel::<PtyExitEvent>()` and have the lifecycle consumer drain its receiver. The queue carries only one small event per direct child (not terminal bytes) so a temporarily busy consumer does not lose old statuses. Normal exits include the code; signal termination includes the numeric signal. A failed spawn returns an error without an exit event. Dropping a session closes the master and asks its supervisor to terminate and reap the child's process group on Unix (see `afm-43-unix-process-group-teardown.md`). Windows ConPTY process-tree containment, IPC input routing, and VT100 parsing are separate tickets.

## Run the real demo (Linux or macOS)

```sh
cargo test -p daemon --locked --test unix_pty -- --nocapture
```

The demo uses native `/bin/sh`, standard Unix tools, and a Vim-compatible `/usr/bin/vi`, not an agent CLI:

1. Start an interactive controlling shell. Verify stdin, stdout and stderr are TTYs, exchange shell bytes, confirm the injected ticket ID, and observe exit code **7** on the internal bus.
2. Enter an ANSI alternate screen, turn off canonical input and echo, and wait for one byte. Send **Escape without Enter** while an async read is pending. Verify byte 27 and the alternate-screen restoration in the output; observe exit code **0**.
3. Drive real `vi` through an edit and redraw, verify the replacement line on screen, and save to a temporary file. Confirm the file contents and exit code **0**.
4. Check the regressions for a close while the writer is backpressured, a missing working directory, a missing shebang interpreter, and several exits queued while the consumer is stalled. Also verify reaping on session drop and no false event after a failed spawn.

## Verification

- RED: `cargo test -p daemon --test unix_pty` failed with `E0432` because `daemon::pty` did not exist.
- Review RED: six regressions failed on the reviewed revision, including a watchdog detecting the stuck current-thread writer and `Lagged(3)` on the old exit bus.
- Review GREEN: nine native PTY tests passed locally on Linux, including the watchdog's subprocess and real `vi`. The PR records Ubuntu and Windows workspace checks separately; Windows does not compile the Unix PTY module. Native macOS verification is deferred: the hosted run was canceled before a runner started the tests. The manual **Unix PTY macOS** GitHub Actions workflow remains available from `main` once this PR merges.
