# AFM-13 — Rate-limited viewport stream

`fleet-daemon` binds a separate binary endpoint by appending `.viewport` to the native control name: `/tmp/agent-fleet.sock.viewport` on Unix and `\\.\pipe\agent-fleet.viewport` on Windows. The JSON control endpoint is unchanged. Both listeners must bind before readiness and are closed before the instance lock is released.

A viewport client writes one UTF-8 ticket ID (1–128 bytes, no control characters) followed by LF. A known ticket receives its first snapshot followed by only the latest changed snapshots, encoded with `ViewportCodec` from AFM-4/AFM-12. Unknown or invalid subscriptions close the connection; there is no acknowledgment frame. Reconnect to switch tickets so untagged binary frames from an earlier subscription cannot be mistaken for the next one. The stream is bounded to 32 clients; the handshake and individual frame writes each have a one-second deadline.

`ViewportRegistry::register` hands the ticket producer a `ViewportInput` for sizing and feeding PTY output. Uninspected tickets retain parser state but do not render or send IPC frames. Connected clients share an encoded snapshot for the same revision. A connection starts the next write no earlier than **16,666,667 ns after the previous completed write**, with no burst to catch up after a delay. Production task registration is left to the ticket/session manager, which must retain the registration handle and call `ViewportRegistry::retire` when the session ends; dropping handles alone does not release the registration. Retirement checks handle identity, disconnects existing subscribers, and rejects further operations on the retired producer. A new registration with the same ID has independent state. In-flight bytes already written may still reach an old subscriber, which must reconnect for the new session. The opt-in `ipc-demo` build seeds a fixture without starting agents or executing shell commands.

## Runnable verification

```sh
cargo test -p daemon --locked --test local_ipc viewport:: -- --nocapture
cargo test -p daemon --locked --features ipc-demo --test local_ipc detached_daemon_publishes_to_three_clients_and_stops_cleanly -- --nocapture
```

The first command tests the real Unix socket or Windows named pipe, including a 20,000-line Cargo-style burst, a sustained stream measured for one second, zero bytes from uninspected tickets, reconnect and extended-frame decoding, handshake limits and endpoint collision. The second starts the actual detached daemon, reads a viewport frame, and verifies that `--stop` closes both endpoints along with the control clients.
