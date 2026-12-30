# AFM-9 local IPC

`fleet-daemon` binds its IPC listener before reporting `event=ready`. An occupied endpoint fails startup without leaving the instance lock held. The daemon keeps the lock until shutdown has closed the clients and released the endpoint. Use `--ipc-endpoint NAME` to isolate an instance during testing; `--stop` uses the daemon's state directory.

The [daemon library](../../crates/daemon/src/local_ipc.rs) exposes `IpcServer` and `EventPublisher`. `publish` sends a `core_protocol::ServerEvent` and returns the number of subscribed clients at publication time. Pending writes can be discarded during shutdown. This ticket adds outbound transport, not a ticket engine or inbound RPC. Normal builds do not emit synthetic ticket events.

| Platform | Production endpoint | Access and cleanup |
| --- | --- | --- |
| Linux | `/tmp/agent-fleet.sock` | Interprocess sets mode at bind, at most `0600` after umask. Use a private directory or a trusted sticky directory such as root-owned `/tmp`. The owner-only `agent-fleet.sock.lock` serializes listeners and records socket identity; leave it in place. Recovery requires a matching owned socket and a nonblocking connection refusal. Live, foreign, replaced, or unverifiable entries block bind instead of being removed. |
| Windows | `\\.\pipe\agent-fleet` | The local byte-mode named pipe rejects remote connections. A protected DACL grants access to the pipe owner. Closing the pipe handles releases the listener. |

Each record is one compact UTF-8 [AFM-3 JSON envelope](../../crates/core-protocol/src/control.rs) with `protocol_version` and one LF terminator. The JSON payload is limited to 64 KiB, with one additional byte for the terminator. Clients receive events published after the listener accepts them, in publication order. Keep the full connection open and send no bytes. Treat EOF, a failed read, or a final record missing its LF as the end of the stream.

The server allows 32 active clients and retains a shared queue of 32 events. A client that falls behind the queue or cannot complete a frame write within one second is disconnected. These limits keep publisher progress independent of client I/O.

## Ephemeral auth terminal (AFM-114)

Protocol v1 includes four auth commands. `StartAuthSession` takes a harness ID and replies with `AuthSessionStarted`, including the session ID, harness ID, and running state. Startup runs off the dispatcher while reserving the auth slot, so another start or project switch returns `Busy` and unrelated requests can proceed. If the start caller disconnects before commit, the daemon cleans up the launch and can reuse its reserved session ID. `StopAuthSession` takes the session ID and waits for teardown before replying. An `Exited` event can arrive before the stop reply, which returns `SessionIo` if the daemon could not confirm cleanup. `AuthPtyInputBytes` and `AuthPtyResize` send terminal bytes and grid dimensions to the same session. Auth commands use the existing `RequestError` codes.

`AuthSessionUpdated` broadcasts running and exited states. A late subscriber receives a running session after the worktree count and project snapshot, before any ticket snapshots. Exited sessions are broadcast to live subscribers only. The separate viewport endpoint accepts the returned `auth:<seq>` ID with the existing link capability. At exit it stops accepting subscriptions for that ID and gives existing subscribers a bounded opportunity to receive the final snapshot before retirement. See [AFM-114 ephemeral auth terminal](afm-114-ephemeral-auth-terminal.md) for the launch and cleanup contract.

## Fast read commands (AFM-38)

Protocol v1 adds three read-only requests handled without `wait_for_completion` so local IPC round-trips stay under `30ms`: `ListHarnesses` replies with `ControlReply::Harnesses` from the cached `ProjectState::active()` snapshot (never spawning `auth_probe`); `GetStatus { ticket_id }` replies with `ControlReply::Status` from in-memory `EventPublisher::status_snapshot()`; and `InspectDiff { ticket_id }` replies with `ControlReply::Diff` using a bounded in-process `libgit2` `Registration::scan_detailed()` scan (or `RequestError::NotFound` / `InvalidRequest` on missing or invalid ticket IDs). See [AFM-38 `fleet-ctl` read commands](afm-38-fleet-ctl-read-commands.md).

## Run the fixture

```sh
cargo test -p daemon --locked --test local_ipc -- --nocapture
```

The [fixture](../../crates/daemon/tests/local_ipc.rs) opens private test endpoints and exercises ordered delivery to three clients, continued delivery after disconnect, frame limits, slow-reader eviction, and shutdown. On Unix it also forces a subprocess exit without cleanup and verifies recovery on that endpoint, while preserving live sockets, unrelated files and symlinks, and replacements. To exercise framing, fan-out, and backpressure with in-memory Tokio streams, run:

```sh
cargo test -p daemon --locked --lib local_ipc
```

## Run the real daemon demo

```sh
cargo test -p daemon --locked --features ipc-demo --test local_ipc detached_daemon_publishes_to_three_clients_and_stops_cleanly -- --nocapture
```

This starts the actual detached `fleet-daemon` binary with an explicit private endpoint and a bounded fixture event source. Three native clients receive a versioned event; one disconnects and the other two receive another event. `--stop` closes both clients, releases the endpoint and releases the daemon instance lock. The demo feature is opt-in, does not invoke an agent or shell, and is absent from normal builds.

## Verification

The startup integration test reached RED because `fleet-daemon` did not accept `--ipc-endpoint`. It now checks a bind failure precedes readiness and leaves no occupied instance lock. The integration fixture reached RED before implementation with `E0432` for the missing `daemon::local_ipc` module. The in-memory suite reached RED with `E0425` for the missing stream handler. All three in-memory tests passed after extracting the handler used by the listener.

On Linux with cached stable Rust, workspace formatting, Clippy, locked build, metadata and tests passed, including native IPC tests and the detached-daemon demo. The earlier sandboxed run could not create Unix sockets. The PR tracks current commit-specific Ubuntu and Windows results.
