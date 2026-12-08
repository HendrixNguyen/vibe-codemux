# AFM-23 ticket lifecycle and verifier retry

The state engine plans lane changes and side effects. The daemon publishes `Working` after approval only when the complete `y\r` write succeeds. It does not automatically repeat a partially or ambiguously delivered approval. Pty output is still a heuristic; the guard does not claim hook-level prompt identity.

## Opt-in retry for a compatible harness

`retry_max` defaults to zero. Positive values require `verify_cmd` and `retry_protocol = "fleet-pty-v1"` in the trusted project's config. The value is the number of additional retries, not the total number of verifier attempts. Built-in CLI profiles are not implicitly compatible. A project must select an adapter that implements this protocol:

1. On an eligible verifier failure, the old process has already exited. The daemon retains the ticket ID, attempt count, and worktree and launches the same configured executable and arguments with `FLEET_RETRY=1`; it does not use a shell.
2. A compatible adapter enters its input-ready state, prints `FLEET_RETRY_READY_V1` on its own line, and waits for one JSON line with a `feedback` field. It must treat feedback as data, not evaluate it as a command, and disable terminal echo before readiness if feedback should not appear in its viewport.
3. The daemon drains verifier output with bounded capture, checks the branch/base have not changed, bounds the handshake time and output, and sends a bounded JSON line with control characters removed. It publishes `Working` only after the complete feedback write. A missing handshake or uncertain delivery fails the ticket and reaps the worker rather than automatically trying again.

`PtyExited` reports the exit of each PTY worker; when retry is enabled it is not a terminal ticket-lane event. The control stream carries the subsequent `Working`, `ReadyToMerge`, or `Failed` lane. Retry state is in-process only, not persistent across daemon restarts.

The targeted `local_ipc` tests cover successful feedback/relaunch on the same ticket, retry exhaustion, the missing-readiness path, and the existing positive and negative approval regressions. `crates/state-engine/tests/ticket_lifecycle.rs` covers pure lane/effect decisions and attempt boundaries separately.
