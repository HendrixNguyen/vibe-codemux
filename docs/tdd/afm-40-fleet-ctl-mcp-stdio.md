# AFM-40 · `fleet-ctl mcp-stdio` (Model Context Protocol Server)

## 1. Overview & Scope

`fleet-ctl mcp-stdio` exposes the 7 VibeCode-Mux Lead Agent tools over newline-delimited JSON-RPC 2.0 stdio for MCP clients (such as Claude Code).

- **Crate boundary:** `crates/fleet-ctl` only (`0` edits to `crates/daemon`, `crates/core-protocol`, `crates/ui-app`, `Cargo.toml`, or `Cargo.lock`).
- **Dependencies:** `0` new Cargo crates (`--locked --offline`), using existing `serde`, `serde_json`, `tokio` (`io-util`, `net`, `rt`, `time`), and `core-protocol`.
- **Binary size:** `target/release/fleet-ctl` remains `< 2.0 MB`.

## 2. Transport & Concurrency Model

- **Synchronous stdio framing loop:** `mcp::serve<R: BufRead, W: Write>` reads and writes newline-delimited JSON-RPC 2.0 frames using `std::io::{BufRead, Write}` (avoiding `tokio/io-std` and `Cargo.toml` changes).
- **Bounded frame reading:** `read_bounded_line` caps incoming lines at `MAX_MCP_LINE_BYTES` (`128 KiB`). Oversized lines are drained to the next `\n` or EOF using `BufRead::fill_buf` / `consume` without unbounded allocation, returning JSON-RPC `-32600` (`id: null`) and continuing cleanly.
- **Single reused Tokio runtime:** `serve` builds one `current_thread` Tokio runtime via `ipc::build_runtime()` and executes `tools/call` handlers via `runtime.block_on(commands::exec_*(...))` (no nested `block_on`, no per-call runtime overhead).
- **Stdout purity & shutdown:** `stdout` emits only compact single-line JSON-RPC 2.0 responses, flushed after every frame. Startup emits zero bytes. EOF (`n == 0`) and `ErrorKind::BrokenPipe` exit cleanly with status `0`.

## 3. Shared Execution Layer (AC-2)

`crates/fleet-ctl/src/commands.rs` extracts 7 pure `pub(crate) async fn` domain helpers returning owned `Serialize` structs and `CliError` (with zero `stdout`/`stderr` writes), shared by both the CLI subcommands and MCP tools:

| MCP Tool | CLI Subcommand | Shared Helper (`commands.rs`) | IPC Request & Deadline |
|---|---|---|---|
| `list_harnesses` | `list-harnesses` | `exec_list_harnesses` | `ListHarnesses` (`IPC_DEADLINE`) |
| `spawn_worker` | `spawn` | `exec_spawn` | `CreateTicket` (`LIFECYCLE_IPC_DEADLINE`) |
| `get_ticket_status` | `status` | `exec_status` | `GetStatus` (`IPC_DEADLINE`) |
| `inspect_diff` | `inspect-diff` | `exec_inspect_diff` | `InspectDiff` (`IPC_DEADLINE`) |
| `send_message` | `send` | `exec_send` | `TriageAction::SendReply` (`IPC_DEADLINE`) |
| `merge_ticket` | `merge` | `exec_merge` | `TriageAction::TriggerMerge` (`LIFECYCLE_IPC_DEADLINE`) |
| `abort_ticket` | `abort` | `exec_abort` | `TriageAction::AbortTicket` (`IPC_DEADLINE`) |

- **`$FLEET_TICKET_ID` parity:** `exec_spawn` uses `resolve_parent_id(req.parent_id, env_ticket_id, false)` identically to `fleet-ctl spawn`.
- **`spawn_worker` inline `prompt` only:** Unlike CLI `--prompt-file`, `spawn_worker` accepts only inline `prompt` (`<= 8192` UTF-8 bytes, no NUL, required non-empty for `headless`) and rejects `prompt_file` via `#[serde(deny_unknown_fields)]` (`-32602`) to prevent arbitrary local file reads over MCP.

## 4. MCP Protocol Contract

- **Supported `protocolVersion`s:** `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05` (defaults to `2025-03-26` when omitted or unknown).
- **Methods:**
  - `initialize` → `{ protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "fleet-ctl", version } }`
  - `notifications/initialized` (and any request without `id`) → no response
  - `ping` → `{}`
  - `tools/list` → `{ tools: [...] }` for the 7 tools (`additionalProperties: false`)
  - `tools/call` →
    - Success: `{ content: [{ type: "text", text: "<json>" }], isError: false }`
    - Domain / IPC / daemon error: `{ content: [{ type: "text", text: "{\"error\":\"<code>\",\"message\":\"<msg>\"}" }], isError: true }`
- **JSON-RPC error codes:** `-32700` (parse error), `-32600` (invalid request / oversized frame), `-32601` (method not found), `-32602` (invalid params / unknown tool / unknown argument field).

## 5. Verification

- Unit tests in `crates/fleet-ctl/src/mcp.rs` and `crates/fleet-ctl/src/commands.rs`.
- End-to-end child-process stdio + cross-platform (`#[cfg(unix)]` / `#[cfg(windows)]`) IPC tests in `crates/fleet-ctl/tests/mcp_stdio.rs` (`TC-40-01`..`TC-40-12`).
- Existing CLI regression tests in `crates/fleet-ctl/tests/{notify,read_commands,lifecycle_commands}.rs` (`TC-40-13`).
- Isolated Claude Code `claude mcp add-json` / `get` / `list` handshake verification inside a temporary `HOME` / `CLAUDE_CONFIG_DIR`.
