# AFM-25 prerequisite — daemon PTY session integration

A normal `fleet-daemon` build can run one opt-in interactive session when started with `--workspace DIR --ticket ID --harness ID`. The workspace is an **existing trusted checkout**; the daemon reads its `.fleet/harnesses.toml` (or the normal global/default registry) and runs that profile's `binary` and `interactive_args` directly in the workspace. Use a separate `--state-dir` and `--ipc-endpoint` for a disposable session. Starting without the session flags preserves the outbound-only daemon behavior. IPC clients cannot supply a command or workspace or create a ticket in this slice.

The daemon registers a viewport before readiness. A client subscribes by writing the ticket ID plus LF to the `.viewport` endpoint. The session pumps real PTY output into that viewport and handles native resize and input. After normal process exit the daemon drains outstanding output for up to 500 ms, retires the viewport, and broadcasts a `pty_exited` event to existing control subscribers. It then stays up until stopped. `--stop` shuts down the session, waits for direct-child termination before releasing the instance lock, and releases the endpoints. It does not implement descendant process-tree cleanup. This event is not a ticket-lane transition.

## Send a command

Use an owner-local control connection, separate from a passive event subscription. Send LF-terminated versioned JSON and read one reply identified by `response`. A previously published event may precede the reply; close the connection after reading it. The daemon bounds frame size, queue size, and the request/reply deadlines; malformed, unsupported, and unknown-ticket operations are rejected. A timeout or I/O error may follow a partially delivered input; do not retry it automatically. The event stream has no replay.

```json
{"protocol_version":1,"request":"pty_resize","ticket_id":"T-25","rows":36,"cols":109}
{"protocol_version":1,"request":"pty_input_bytes","ticket_id":"T-25","raw_bytes":[121,13]}
```

## Run the regression

```sh
cargo test -p daemon --locked --test local_ipc normal_daemon_routes_interactive_pty_session -- --nocapture
```

A Rust subprocess fixture on Unix and a local PowerShell fixture on Windows run in the daemon's native PTY and check their working directory and ticket ID. A real client sees its prompt in a binary viewport frame, exercises rejected requests, resizes to 109×36, and sends `y\r`. The worker checks its terminal dimensions after receiving input, and the client observes exit code zero, viewport retirement, and rejection of input to the finished session. The regression runs in the existing workspace CI suite with no `ipc-demo` feature. The initial run failed at startup with `unexpected argument "--ticket"` before the session path existed.

Full AFM-25 is not complete: extend the fixture to assert `Working → NeedsYou → Working → ReadyToMerge` when the production state machine, prompt detection, and verification policy are available. `CreateTicket`, worktree provision from IPC, multiple sessions, and reconnect/state replay are not part of this change.
