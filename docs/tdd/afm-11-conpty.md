# AFM-11 — Native Windows ConPTY and resize

`daemon::pty::PtySession` now has a Windows backend using `portable-pty`'s native ConPTY. Use `PtyCommand::new("powershell.exe")` with native arguments; on Windows `PtyCommand` is `portable_pty::CommandBuilder`, and on Unix it is `std::process::Command`. ConPTY uses synchronous native pipes, so dedicated workers handle reads, writes, resize, and teardown. Terminal queues are bounded, and the exit event still uses the internal lifecycle queue. The adapter answers the initial cursor-position query emitted by portable-pty's ConPTY setup; an early native CI run otherwise stalled at that query. Drop the session or drain output to EOF to release its resources. On Windows, `PtySession::spawn` wraps sessions in a kill-on-close Win32 Job Object and synchronously drains all processes before emitting `PtyExitEvent`; see [afm-42-windows-job-object-killer.md](afm-42-windows-job-object-killer.md).

Use `PtySession::apply_resize(&ClientRequest::PtyResize { ticket_id, rows, cols })` after finding that ticket's session. This validates both dimensions (1–32767), rejects a mismatched ticket, and invokes Windows `ResizePseudoConsole` or Unix `TIOCSWINSZ` (which tells the foreground process via `SIGWINCH`). The local IPC transport is still outbound-only; this adds the typed session handler, not inbound request framing or ticket dispatch.

## Tests and runnable demo

Windows with native PowerShell:

```powershell
cargo test -p daemon --locked --test windows_conpty -- --nocapture
```

The test uses the real PowerShell executable. It enables Win32 VT processing, writes true-color RGB and alternate-screen controls, then reads input from ConPTY after a resize. The same terminal must report `76x24` before the request and `109x36` afterward, send the expected intact output, restore the normal screen, and emit exit code `7`. A requested but missing working directory fails before spawning.

On Unix:

```sh
cargo test -p daemon --locked --test unix_pty pty_resize_request_signals_unix_child_and_keeps_terminal_bytes_intact -- --nocapture
```

This was RED with no `apply_resize` method. It now uses a real shell with a `SIGWINCH` trap, confirms the dimensions with `stty size`, rejects invalid requests, then exchanges more terminal bytes and observes exit code 0. Native macOS verification remains deferred.
