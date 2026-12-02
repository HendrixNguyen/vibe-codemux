# AFM-9 local IPC

The [daemon library](../../crates/daemon/src/local_ipc.rs) exposes `IpcServer` and `EventPublisher`. After AFM-8 merges, AFM-9 will bind `IpcServer::bind(DEFAULT_ENDPOINT)` inside a Tokio runtime with I/O and time enabled, retain the handle from `server.publisher()`, and call `server.run(shutdown)` with a future that resolves when the daemon should stop. The standalone fixture does not run `fleet-daemon`. Publish a `core_protocol::ServerEvent` through the handle. `publish` returns the number of subscribed clients at publication time. The listener stops accepting on shutdown, closes and joins the client tasks, and releases the endpoint. Pending writes can be discarded.

| Platform | Production endpoint | Access and cleanup |
| --- | --- | --- |
| Linux | `/tmp/agent-fleet.sock` | Interprocess sets mode at bind, at most `0600` after umask. Use a private directory or a trusted sticky directory such as root-owned `/tmp`. The owner-only `agent-fleet.sock.lock` serializes listeners and records socket identity; leave it in place. Recovery requires a matching owned socket and a nonblocking connection refusal. Live, foreign, replaced, or unverifiable entries block bind instead of being removed. |
| Windows | `\\.\pipe\agent-fleet` | The local byte-mode named pipe rejects remote connections. A protected DACL grants access to the pipe owner. Closing the pipe handles releases the listener. |

Each record is one compact UTF-8 [AFM-3 JSON envelope](../../crates/core-protocol/src/control.rs) with `protocol_version` and one LF terminator. The JSON payload is limited to 64 KiB, with one additional byte for the terminator. Clients receive events published after the listener accepts them, in publication order. Keep the full connection open and send no bytes. Treat EOF, a failed read, or a final record missing its LF as the end of the stream.

The server allows 32 active clients and retains a shared queue of 32 events. A client that falls behind the queue or cannot complete a frame write within one second is disconnected. These limits keep publisher progress independent of client I/O.

## Run the fixture

```sh
cargo test -p daemon --locked --test local_ipc -- --nocapture
```

The [fixture](../../crates/daemon/tests/local_ipc.rs) opens private test endpoints and exercises ordered delivery to three clients, continued delivery after disconnect, frame limits, slow-reader eviction, and shutdown. On Unix it also forces a subprocess exit without cleanup and verifies recovery on that endpoint, while preserving live sockets, unrelated files and symlinks, and replacements. To exercise framing, fan-out, and backpressure with in-memory Tokio streams, run:

```sh
cargo test -p daemon --locked --lib local_ipc
```

## Verification

The integration fixture reached RED before implementation with `E0432` for the missing `daemon::local_ipc` module. The in-memory suite reached RED with `E0425` for the missing stream handler. All three in-memory tests passed after extracting the handler used by the listener.

On Linux with cached stable Rust, workspace formatting, Clippy, locked build, metadata, and all 39 workspace tests passed, including the three native IPC tests. These exercise the real socket listener; the earlier sandboxed run could not create Unix sockets. Current commit and cross-platform results are tracked on the draft PR.
