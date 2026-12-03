# AFM-10 — Unix PTY

`daemon::pty::PtySession::spawn` launches a configured executable and argument list on a native `portable-pty` terminal. It sets `FLEET_TICKET_ID` to the session's ticket, overriding any prior value. Run it in a Tokio runtime with I/O enabled. Terminal I/O after startup is nonblocking: the same session supports an async reader and a serialized async writer. Use one reader. Standard output and standard error arrive in a single byte stream; no UTF-8 conversion or terminal parsing occurs here.

Subscribe to the internal `broadcast::Sender<PtyExitEvent>` before spawning to observe fast exits. Each successfully spawned direct child has one event with the ticket ID and exit code (or signal / wait error), independent of output draining. A failed spawn returns an error without an exit event. On Unix a dropped session closes the master and requests termination and reaping of its direct child. Cancellation can leave some input bytes already written. Process-tree management, Windows ConPTY/resize, routing requests from IPC, and VT100 parsing are separate tickets.

## Run the real demo (Linux or macOS)

```sh
cargo test -p daemon --locked --test unix_pty -- --nocapture
```

The demo uses native `/bin/sh` and standard Unix tools, not an agent CLI:

1. Start an interactive controlling shell. Verify stdin, stdout and stderr are TTYs, exchange shell bytes, confirm the injected ticket ID, and observe exit code **7** on the internal bus.
2. Enter an ANSI alternate screen, turn off canonical input and echo, and wait for one byte. Send **Escape without Enter** while an async read is pending. Verify byte 27 and the alternate-screen restoration in the output; observe exit code **0**.
3. Drop a live session and verify the child is reaped and emits its termination event. Check that an unspawnable executable yields no false exit event.

## Verification

- RED: `cargo test -p daemon --test unix_pty` failed with `E0432` because `daemon::pty` did not exist.
- GREEN: all four native Unix PTY tests passed locally on Linux. The PR records Ubuntu and Windows workspace checks separately; Windows does not compile the Unix PTY module. Native macOS verification is deferred: the hosted run was canceled before a runner started the tests. The manual **Unix PTY macOS** GitHub Actions workflow remains available from `main` once this PR merges.
