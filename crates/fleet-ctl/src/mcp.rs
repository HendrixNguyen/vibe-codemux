use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Read as _, Write};

use core_protocol::CreateTicketMode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{self, CliError, SpawnRequest};
use crate::ipc;

const MCP_STDIO_USAGE: &str = "usage: fleet-ctl mcp-stdio";
const MAX_MCP_LINE_BYTES: usize = 128 * 1024;
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

pub(crate) fn run(args: Vec<OsString>) -> Result<(), CliError> {
    if args.len() == 1 && matches!(args[0].to_str(), Some("--help" | "-h")) {
        println!("{MCP_STDIO_USAGE}");
        return Ok(());
    }
    if !args.is_empty() {
        return Err(CliError::invalid_args(false, MCP_STDIO_USAGE));
    }

    let endpoint = ipc::endpoint();
    let env_ticket_id = env::var_os("FLEET_TICKET_ID");
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(stdin.lock(), stdout.lock(), &endpoint, env_ticket_id)
        .map_err(|err| CliError::invalid_args(false, format!("mcp-stdio I/O error: {err}")))
}

enum LineRead {
    Eof,
    Blank,
    Oversized,
    Line,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<LineRead> {
    buf.clear();
    let n = reader
        .take(MAX_MCP_LINE_BYTES as u64 + 1)
        .read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.len() > MAX_MCP_LINE_BYTES && buf.last() != Some(&b'\n') {
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = chunk.len();
            reader.consume(len);
        }
        return Ok(LineRead::Oversized);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    if buf.iter().all(u8::is_ascii_whitespace) {
        return Ok(LineRead::Blank);
    }
    Ok(LineRead::Line)
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> io::Result<()> {
    let mut encoded =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');
    writer.write_all(&encoded)?;
    writer.flush()
}

pub(crate) fn serve<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    endpoint: &OsStr,
    env_ticket_id: Option<OsString>,
) -> io::Result<()> {
    let runtime = ipc::build_runtime()?;
    let mut line_buf = Vec::new();

    loop {
        match read_bounded_line(&mut reader, &mut line_buf)? {
            LineRead::Eof => break,
            LineRead::Blank => continue,
            LineRead::Oversized => {
                let err = error_response(Value::Null, -32600, "request exceeds maximum frame size");
                if let Err(io_err) = write_json_line(&mut writer, &err) {
                    if io_err.kind() == io::ErrorKind::BrokenPipe {
                        break;
                    }
                    return Err(io_err);
                }
            }
            LineRead::Line => {
                let response = match serde_json::from_slice::<Value>(&line_buf) {
                    Ok(value) => {
                        handle_message(value, &runtime, endpoint, env_ticket_id.as_deref())
                    }
                    Err(_) => Some(error_response(Value::Null, -32700, "parse error")),
                };
                if let Some(resp) = response
                    && let Err(io_err) = write_json_line(&mut writer, &resp)
                {
                    if io_err.kind() == io::ErrorKind::BrokenPipe {
                        break;
                    }
                    return Err(io_err);
                }
            }
        }
    }

    Ok(())
}

fn handle_message(
    value: Value,
    runtime: &tokio::runtime::Runtime,
    endpoint: &OsStr,
    env_ticket_id: Option<&OsStr>,
) -> Option<Value> {
    let Value::Object(mut obj) = value else {
        return Some(error_response(
            Value::Null,
            -32600,
            "invalid request: expected JSON object",
        ));
    };

    let Some(id) = obj.remove("id") else {
        // JSON-RPC 2.0 notifications have no `id` and must never emit a response.
        return None;
    };

    if !matches!(id, Value::String(_) | Value::Number(_)) {
        return Some(error_response(
            Value::Null,
            -32600,
            "invalid request: id must be a string or number",
        ));
    }

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_response(
            id,
            -32600,
            "invalid request: jsonrpc must be \"2.0\"",
        ));
    }

    let Some(Value::String(method)) = obj.remove("method") else {
        return Some(error_response(
            id,
            -32600,
            "invalid request: missing string method",
        ));
    };

    let params = obj.remove("params");
    match method.as_str() {
        "initialize" => Some(handle_initialize(id, params)),
        "ping" => Some(success_response(id, json!({}))),
        "tools/list" => Some(handle_tools_list(id, params)),
        "tools/call" => Some(handle_tools_call(
            id,
            params,
            runtime,
            endpoint,
            env_ticket_id,
        )),
        _ => Some(error_response(
            id,
            -32601,
            format!("method not found: {method}"),
        )),
    }
}

fn handle_initialize(id: Value, params: Option<Value>) -> Value {
    let mut negotiated = DEFAULT_PROTOCOL_VERSION;
    if let Some(p) = params
        && !p.is_null()
    {
        let Some(map) = p.as_object() else {
            return error_response(id, -32602, "invalid params: expected object");
        };
        if let Some(ver) = map.get("protocolVersion") {
            let Some(ver_str) = ver.as_str() else {
                return error_response(
                    id,
                    -32602,
                    "invalid params: protocolVersion must be a string",
                );
            };
            if let Some(&supported) = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|&&candidate| candidate == ver_str)
            {
                negotiated = supported;
            }
        }
    }

    success_response(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "fleet-ctl",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )
}

fn handle_tools_list(id: Value, params: Option<Value>) -> Value {
    if let Some(p) = params
        && !p.is_null()
        && !p.is_object()
    {
        return error_response(id, -32602, "invalid params: expected object");
    }

    success_response(
        id,
        json!({
            "tools": [
                {
                    "name": "list_harnesses",
                    "description": "List configured coding agent harnesses, availability, headless support, and cached auth readiness for the active project.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false
                    }
                },
                {
                    "name": "spawn_worker",
                    "description": "Spawn a new worker ticket in an isolated Git worktree. Auto-populates parent_id from $FLEET_TICKET_ID unless explicitly overridden.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "harness": {
                                "type": "string",
                                "description": "Configured harness ID (e.g. codex, claude)."
                            },
                            "title": {
                                "type": "string",
                                "description": "Short ticket title (1..=256 bytes)."
                            },
                            "prompt": {
                                "type": "string",
                                "description": "Optional inline task prompt (<= 8192 UTF-8 bytes, no NUL; required non-empty for headless mode)."
                            },
                            "verify_cmd": {
                                "type": "string",
                                "description": "Optional verification command overriding project config (1..=1024 bytes)."
                            },
                            "base_branch": {
                                "type": "string",
                                "description": "Optional Git base branch (defaults to active project's base_branch)."
                            },
                            "mode": {
                                "type": "string",
                                "enum": ["interactive", "headless"],
                                "description": "Session mode (default: interactive)."
                            },
                            "parent_id": {
                                "type": "string",
                                "description": "Optional explicit parent ticket ID; overrides $FLEET_TICKET_ID."
                            },
                            "goldfish_review": {
                                "type": "boolean",
                                "description": "Run a zero-context Goldfish reviewer after verify_cmd passes."
                            },
                            "max_retries": {
                                "type": "integer",
                                "minimum": 0,
                                "maximum": 255,
                                "description": "Optional auto-fix retry budget (0..=255; defaults to project config or 3)."
                            }
                        },
                        "required": ["harness", "title"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "get_ticket_status",
                    "description": "Get active worktree count and live ticket snapshot(s) (all tickets or one by ticket_id).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "ticket_id": {
                                "type": "string",
                                "description": "Optional ticket ID to filter status to a single ticket."
                            }
                        },
                        "additionalProperties": false
                    }
                },
                {
                    "name": "inspect_diff",
                    "description": "Inspect aggregate and per-file diff statistics for a ticket's worktree.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "ticket_id": {
                                "type": "string",
                                "description": "Target ticket ID."
                            }
                        },
                        "required": ["ticket_id"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "send_message",
                    "description": "Send a reply message to a running ticket's PTY (<= 4096 UTF-8 bytes, non-empty, no NUL).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "ticket_id": {
                                "type": "string",
                                "description": "Target ticket ID."
                            },
                            "message": {
                                "type": "string",
                                "description": "Reply text to write to the ticket PTY."
                            }
                        },
                        "required": ["ticket_id", "message"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "merge_ticket",
                    "description": "Trigger a verified fast-forward merge of a ReadyToMerge ticket into its base branch.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "ticket_id": {
                                "type": "string",
                                "description": "Target ticket ID."
                            }
                        },
                        "required": ["ticket_id"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "abort_ticket",
                    "description": "Abort a running ticket session and reap its process tree.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "ticket_id": {
                                "type": "string",
                                "description": "Target ticket ID."
                            }
                        },
                        "required": ["ticket_id"],
                        "additionalProperties": false
                    }
                }
            ]
        }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ToolMode {
    Interactive,
    Headless,
}

impl From<ToolMode> for CreateTicketMode {
    fn from(value: ToolMode) -> Self {
        match value {
            ToolMode::Interactive => Self::Interactive,
            ToolMode::Headless => Self::Headless,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnWorkerArgs {
    harness: String,
    title: String,
    #[serde(default)]
    prompt: String,
    verify_cmd: Option<String>,
    base_branch: Option<String>,
    mode: Option<ToolMode>,
    parent_id: Option<String>,
    #[serde(default)]
    goldfish_review: bool,
    max_retries: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTicketStatusArgs {
    ticket_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketIdArgs {
    ticket_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageArgs {
    ticket_id: String,
    message: String,
}

fn parse_tool_args<T: for<'de> Deserialize<'de>>(
    name: &str,
    arguments: Value,
) -> Result<T, String> {
    serde_json::from_value(arguments)
        .map_err(|err| format!("invalid arguments for '{name}': {err}"))
}

fn tool_result<T: Serialize>(id: Value, result: Result<T, CliError>) -> Value {
    match result {
        Ok(output) => {
            let text = serde_json::to_string(&output).unwrap_or_else(|_| "{}".into());
            success_response(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            )
        }
        Err(cli_err) => {
            let text = serde_json::to_string(&cli_err.to_error_payload()).unwrap_or_else(|_| {
                format!(
                    "{{\"error\":{:?},\"message\":\"internal error\"}}",
                    cli_err.code()
                )
            });
            success_response(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true
                }),
            )
        }
    }
}

fn handle_tools_call(
    id: Value,
    params: Option<Value>,
    runtime: &tokio::runtime::Runtime,
    endpoint: &OsStr,
    env_ticket_id: Option<&OsStr>,
) -> Value {
    let Some(Value::Object(mut map)) = params else {
        return error_response(id, -32602, "invalid params: expected object");
    };
    let Some(Value::String(name)) = map.remove("name") else {
        return error_response(id, -32602, "invalid params: missing string tool name");
    };
    let arguments = match map.remove("arguments") {
        None | Some(Value::Null) => Value::Object(Default::default()),
        Some(v @ Value::Object(_)) => v,
        Some(_) => {
            return error_response(id, -32602, "invalid params: arguments must be an object");
        }
    };

    match name.as_str() {
        "list_harnesses" => {
            if let Err(msg) = parse_tool_args::<EmptyArgs>(&name, arguments) {
                return error_response(id, -32602, msg);
            }
            let res = runtime.block_on(commands::exec_list_harnesses(endpoint));
            tool_result(id, res)
        }
        "spawn_worker" => {
            let args: SpawnWorkerArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            if args.max_retries.is_some_and(|v| v > u32::from(u8::MAX)) {
                return error_response(id, -32602, "max_retries must be between 0 and 255");
            }
            let req = SpawnRequest {
                harness_id: args.harness,
                title: args.title,
                prompt: args.prompt,
                verify_cmd: args.verify_cmd,
                base_branch: args.base_branch,
                mode: args
                    .mode
                    .map(Into::into)
                    .unwrap_or(CreateTicketMode::Interactive),
                parent_id: args.parent_id,
                goldfish_review: args.goldfish_review,
                max_retries: args.max_retries,
            };
            let res = runtime.block_on(commands::exec_spawn(
                endpoint,
                req,
                env_ticket_id.map(OsStr::to_os_string),
            ));
            tool_result(id, res)
        }
        "get_ticket_status" => {
            let args: GetTicketStatusArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            let res = runtime.block_on(commands::exec_status(endpoint, args.ticket_id));
            tool_result(id, res)
        }
        "inspect_diff" => {
            let args: TicketIdArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            let res = runtime.block_on(commands::exec_inspect_diff(endpoint, args.ticket_id));
            tool_result(id, res)
        }
        "send_message" => {
            let args: SendMessageArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            let res = runtime.block_on(commands::exec_send(endpoint, args.ticket_id, args.message));
            tool_result(id, res)
        }
        "merge_ticket" => {
            let args: TicketIdArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            let res = runtime.block_on(commands::exec_merge(endpoint, args.ticket_id));
            tool_result(id, res)
        }
        "abort_ticket" => {
            let args: TicketIdArgs = match parse_tool_args(&name, arguments) {
                Ok(parsed) => parsed,
                Err(msg) => return error_response(id, -32602, msg),
            };
            let res = runtime.block_on(commands::exec_abort(endpoint, args.ticket_id));
            tool_result(id, res)
        }
        _ => error_response(id, -32602, format!("unknown tool '{name}'")),
    }
}

fn success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run_stdio(input: &str) -> Vec<Value> {
        let mut out = Vec::new();
        serve(
            Cursor::new(input.as_bytes()),
            &mut out,
            OsStr::new("unused-endpoint"),
            None,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        text.lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn tc_40_02_protocol_version_negotiation_and_notification_silence() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2099-01-01\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"initialize\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n",
            "   \n",
            "\r\n",
        );
        let resps = run_stdio(input);
        assert_eq!(resps.len(), 4);
        assert_eq!(resps[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resps[1]["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(
            resps[2]["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );
        assert_eq!(
            resps[3]["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );
    }

    #[test]
    fn tc_40_06_spawn_worker_rejects_prompt_file_and_bad_bounds() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"T\",\"prompt_file\":\"/etc/passwd\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"T\",\"prompt\":\"bad\\u0000prompt\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"T\",\"mode\":\"headless\"}}}\n",
        );
        let resps = run_stdio(input);
        assert_eq!(resps.len(), 3);
        assert_eq!(resps[0]["error"]["code"], -32602);

        assert_eq!(resps[1]["result"]["isError"], true);
        let err1: Value =
            serde_json::from_str(resps[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(err1["error"], "invalid_args");

        assert_eq!(resps[2]["result"]["isError"], true);
        let err2: Value =
            serde_json::from_str(resps[2]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(err2["error"], "invalid_args");
    }

    #[test]
    fn tc_40_08_jsonrpc_error_codes() {
        let input = concat!(
            "{bad json\n",
            "[1,2,3]\n",
            "{\"jsonrpc\":\"1.0\",\"id\":\"abc\",\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"req-1\",\"method\":\"foo/bar\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"unknown_tool\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/call\",\"params\":{\"name\":\"inspect_diff\",\"arguments\":{}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\",\"arguments\":{\"extra\":1}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\",\"arguments\":[]}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"ping\"}\n",
        );
        let resps = run_stdio(input);
        assert_eq!(resps.len(), 10);
        assert_eq!(resps[0]["error"]["code"], -32700);
        assert_eq!(resps[0]["id"], Value::Null);
        assert_eq!(resps[1]["error"]["code"], -32600);
        assert_eq!(resps[2]["error"]["code"], -32600);
        assert_eq!(resps[2]["id"], "abc");
        assert_eq!(resps[3]["error"]["code"], -32600);
        assert_eq!(resps[3]["id"], Value::Null);
        assert_eq!(resps[4]["error"]["code"], -32601);
        assert_eq!(resps[4]["id"], "req-1");
        assert_eq!(resps[5]["error"]["code"], -32602);
        assert_eq!(resps[6]["error"]["code"], -32602);
        assert_eq!(resps[7]["error"]["code"], -32602);
        assert_eq!(resps[8]["error"]["code"], -32602);
        assert_eq!(resps[9]["id"], 11);
        assert_eq!(resps[9]["result"], json!({}));
    }

    #[test]
    fn tc_40_09_bounded_frame_drain_and_eof_without_newline() {
        let oversized = "a".repeat(MAX_MCP_LINE_BYTES + 4096);
        let input = format!("{oversized}\n{{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}}");
        let resps = run_stdio(&input);
        assert_eq!(resps.len(), 2);
        assert_eq!(resps[0]["error"]["code"], -32600);
        assert_eq!(resps[0]["id"], Value::Null);
        assert_eq!(resps[1]["id"], 42);
        assert_eq!(resps[1]["result"], json!({}));
    }
}
