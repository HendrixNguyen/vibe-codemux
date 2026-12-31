# AFM-25 — daemon ticket lifecycle integration

A normal `fleet-daemon` build can run one opt-in interactive session when started with `--workspace DIR --ticket ID --harness ID`. The workspace is an **existing trusted checkout**; the daemon reads its `.fleet/harnesses.toml` (or the normal global/default registry) and runs that profile's `binary` and `interactive_args` directly in the workspace. Use a separate `--state-dir` and `--ipc-endpoint` for a disposable session. Starting without the session flags preserves the outbound-only daemon behavior. IPC clients cannot supply a command or workspace or create a ticket in this slice.

The daemon registers a viewport before readiness. A client subscribes by writing the ticket ID plus LF to the `.viewport` endpoint. The session pumps real PTY output into that viewport and handles native resize and input. After normal process exit the daemon drains outstanding output for up to 500 ms, retires the viewport, and broadcasts a `pty_exited` event to existing control subscribers. It then stays up until stopped. `--stop` shuts down the session, waits for direct-child termination before releasing the instance lock, and releases the endpoints. It does not implement descendant process-tree cleanup. This event is not a ticket-lane transition.

## Enable ticket lane events

Set `verify_cmd` in the trusted workspace’s `.fleet/config.toml`, for example `verify_cmd = "cargo test --locked"`. The daemon parses it as a quoted executable and arguments, without shell expansion, and runs it directly in the workspace. Use an executable script for multi-command verification. A missing `verify_cmd` leaves the terminal-only behavior unchanged.

The tracked session publishes `Working` at startup. After 1.5 seconds without PTY output, the daemon checks the last nonblank terminal row for a prompt. The default regular expressions match rows ending in `[y/N]` or `Allow?`. A harness profile can set `prompt_patterns = ['^Proceed\?$']` in `harnesses.toml` to replace the defaults or set `prompt_patterns = []` to disable passive prompt detection. A match publishes `NeedsYou` with the trimmed prompt row in `reason`. An `approve_prompt` request carrying the current `NeedsYou.prompt_id` writes `y\r` and publishes `Working` again after the write succeeds. Raw input is rejected while approval is pending. A visibly changed prompt invalidates the pending approval, and new output can arm a new prompt even when its text is identical. New control subscribers receive the latest tracked ticket state before subsequent events; the daemon does not replay previous transitions or exits.

After exit code zero, the daemon requires the ticket to be on its original local branch, with a clean worktree and a nonempty committed change on top of the configured local base. It publishes `InReview`, runs `verify_cmd` (five-minute limit), and rechecks that the base and ticket commits did not change and the worktree stayed clean. Only then does it publish `ReadyToMerge`. Failures publish `Failed`; the daemon does not merge the branch, generate commits, or retry verification automatically. This is a point-in-time gate around a trusted local verifier, not a read-only sandbox: a verifier deliberately changing and restoring tracked files during its own run is outside this guarantee. Revalidate the tree when implementing the merge action. This is the single configured session path, not the general hook/triage state machine. When a child ticket with a `parent_id` reaches `ReadyToMerge` or `Failed`, the daemon pushes a single-line `[fleet-notice]` summary to its active parent session (see `afm-49-parent-lead-notification.md`).

A permission hook on a tracked ticket publishes `NeedsYou` immediately. Approval still requires a visible, settled match against that harness's configured prompt patterns. To clear an unmatched alert, send `dismiss_hook_prompt` with the current `NeedsYou.prompt_id`. This returns the ticket to `Working` without writing to the PTY. The daemon rejects stale IDs and dismissals while a matching prompt is visible. A hook `Stop` event acknowledges the end of a model turn. Verification still starts on worker exit.

## Send a command

Use an owner-local control connection, separate from a passive event subscription. Send LF-terminated versioned JSON and read one reply identified by `response`. A previously published event may precede the reply; close the connection after reading it. The daemon bounds frame size, queue size, and the request/reply deadlines; malformed, unsupported, and unknown-ticket operations are rejected. A timeout or I/O error may follow a partially delivered input; do not retry it automatically. Only the latest tracked ticket state is sent to new subscribers.

```json
{"protocol_version":1,"request":"pty_resize","ticket_id":"T-25","rows":36,"cols":109}
{"protocol_version":1,"request":"triage_action","ticket_id":"T-25","action":{"type":"approve_prompt","text":"<prompt_id from NeedsYou>"}}
{"protocol_version":1,"request":"triage_action","ticket_id":"T-25","action":{"type":"dismiss_hook_prompt","text":"<prompt_id from NeedsYou>"}}
```

## Run the regression

```sh
cargo test -p daemon --locked --test local_ipc normal_daemon_routes_interactive_pty_session -- --nocapture
```

A Rust subprocess fixture on Unix and a local PowerShell fixture on Windows run in the daemon's native PTY and check their working directory and ticket ID. A real client sees its prompt in a binary viewport frame, exercises rejected requests, resizes to 109×36, and sends `y\r`. The worker checks its terminal dimensions after receiving input, and the client observes exit code zero, viewport retirement, and rejection of input to the finished session. The regression runs in the existing workspace CI suite with no `ipc-demo` feature. The initial run failed at startup with `unexpected argument "--ticket"` before the session path existed.

The lane regression additionally observes `Working → NeedsYou → Working → InReview → ReadyToMerge` on the control socket, verifies that the configured command actually ran, and checks the latest state on reconnect. Before lane integration, the test timed out waiting for the first `Working` event. The Unix negative fixture exercises a nonzero verifier result and verifies `Failed` rather than `ReadyToMerge`.

`CreateTicket`, worktree provisioning from IPC, multiple sessions, persisted state, the full AFM-23 transition table, and the desktop UI are outside this slice.
