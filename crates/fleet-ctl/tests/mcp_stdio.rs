#![cfg(any(unix, windows))]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use core_protocol::{
    AuthReadiness, ClientRequest, ControlMessage, ControlReply, CreateTicketMode, DiffFile,
    ProjectHarness, RequestError, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
    TriageAction,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct MockServer {
    _dir: Option<tempfile::TempDir>,
    endpoint: OsString,
    received: Arc<Mutex<Vec<ClientRequest>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        expected_requests: usize,
        responder: impl Fn(&ClientRequest) -> ControlReply + Send + 'static,
    ) -> Self {
        Self::start_with_events(expected_requests, false, responder)
    }

    fn start_with_events(
        expected_requests: usize,
        emit_leading_event: bool,
        responder: impl Fn(&ClientRequest) -> ControlReply + Send + 'static,
    ) -> Self {
        #[cfg(unix)]
        let (dir, endpoint) = {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("fleet.sock").into_os_string();
            (Some(dir), sock)
        };
        #[cfg(windows)]
        let (dir, endpoint) = {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pipe = OsString::from(format!(
                r"\\.\pipe\fleet-ctl-mcp-test-{}-{}",
                std::process::id(),
                n
            ));
            (None, pipe)
        };

        let endpoint_clone = endpoint.clone();
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = Arc::clone(&received);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .unwrap();
            rt.block_on(async move {
                #[cfg(unix)]
                {
                    let listener = tokio::net::UnixListener::bind(&endpoint_clone).unwrap();
                    ready_tx.send(()).unwrap();
                    for _ in 0..expected_requests {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let mut line = String::new();
                        BufReader::new(&mut stream)
                            .read_line(&mut line)
                            .await
                            .unwrap();
                        let env: ControlMessage<ClientRequest> =
                            serde_json::from_str(&line).unwrap();
                        let reply = responder(&env.payload);
                        received_clone.lock().unwrap().push(env.payload);
                        if emit_leading_event {
                            let event_frame = b"{\"protocol_version\":1,\"event\":\"active_worktree_count\",\"count\":1}\n";
                            stream.write_all(event_frame).await.unwrap();
                        }
                        let mut bytes = serde_json::to_vec(&ControlMessage::new(reply)).unwrap();
                        bytes.push(b'\n');
                        stream.write_all(&bytes).await.unwrap();
                    }
                }
                #[cfg(windows)]
                {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let mut server = ServerOptions::new()
                        .first_pipe_instance(true)
                        .create(&endpoint_clone)
                        .unwrap();
                    ready_tx.send(()).unwrap();
                    for i in 0..expected_requests {
                        server.connect().await.unwrap();
                        let mut line = String::new();
                        let mut reader = BufReader::new(&mut server);
                        reader.read_line(&mut line).await.unwrap();
                        let env: ControlMessage<ClientRequest> =
                            serde_json::from_str(&line).unwrap();
                        let reply = responder(&env.payload);
                        received_clone.lock().unwrap().push(env.payload);
                        if emit_leading_event {
                            let event_frame = b"{\"protocol_version\":1,\"event\":\"active_worktree_count\",\"count\":1}\n";
                            reader.get_mut().write_all(event_frame).await.unwrap();
                        }
                        let mut bytes = serde_json::to_vec(&ControlMessage::new(reply)).unwrap();
                        bytes.push(b'\n');
                        reader.get_mut().write_all(&bytes).await.unwrap();
                        reader.get_mut().flush().await.unwrap();
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(1),
                            tokio::io::copy(&mut reader, &mut tokio::io::sink()),
                        )
                        .await;
                        server.disconnect().unwrap();
                        if i + 1 < expected_requests {
                            server = ServerOptions::new().create(&endpoint_clone).unwrap();
                        }
                    }
                }
            });
        });
        ready_rx.recv().unwrap();
        Self {
            _dir: dir,
            endpoint,
            received,
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> &OsStr {
        &self.endpoint
    }

    fn requests(&self) -> Vec<ClientRequest> {
        self.received.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_mcp_session(
    endpoint: &OsStr,
    env_overrides: &[(&str, Option<&str>)],
    cwd: Option<&Path>,
    stdin_payload: &str,
) -> (Output, Vec<Value>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"));
    cmd.arg("mcp-stdio");
    cmd.env("FLEET_IPC_ENDPOINT", endpoint);
    cmd.env_remove("FLEET_TICKET_ID");
    for (k, v) in env_overrides {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(stdin_payload.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stdout_str = String::from_utf8(output.stdout.clone()).unwrap();
    let frames = stdout_str
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|err| panic!("invalid JSON-RPC stdout line {line:?}: {err}"))
        })
        .collect();
    (output, frames)
}

fn sample_ticket(id: &str) -> TaskTicket {
    TaskTicket {
        id: id.into(),
        parent_id: None,
        title: "Sample".into(),
        harness_id: "codex".into(),
        branch_name: "agent/sample".into(),
        worktree_path: Some("/tmp/wt".into()),
        detached: false,
        lane: TicketLane::Working {
            activity_summary: Some("running".into()),
        },
        diff: TicketDiff {
            added: 3,
            removed: 1,
            files_changed: 1,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.0,
            cache_hit_ratio: 0.0,
        },
    }
}

#[test]
fn tc_40_01_mcp_lifecycle_handshake_and_clean_eof() {
    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1.0\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
    );
    let (out, frames) = run_mcp_session(OsStr::new("unused"), &[], None, stdin);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(frames.len(), 3);

    assert_eq!(frames[0]["jsonrpc"], "2.0");
    assert_eq!(frames[0]["id"], 1);
    assert_eq!(frames[0]["result"]["protocolVersion"], "2025-03-26");
    assert!(frames[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "fleet-ctl");

    assert_eq!(frames[1]["id"], 2);
    assert_eq!(frames[1]["result"], json!({}));

    assert_eq!(frames[2]["id"], 3);
    let tools = frames[2]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "list_harnesses",
            "spawn_worker",
            "get_ticket_status",
            "inspect_diff",
            "send_message",
            "merge_ticket",
            "abort_ticket",
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
}

#[test]
fn tc_40_03_read_tools_round_trip() {
    let server = MockServer::start_with_events(4, true, |req| match req {
        ClientRequest::ListHarnesses => {
            let mut harnesses = BTreeMap::new();
            harnesses.insert(
                "codex".into(),
                ProjectHarness {
                    binary: "codex".into(),
                    available: true,
                    supports_headless: true,
                    supports_in_app_login: true,
                    auth_readiness: AuthReadiness::Ready,
                },
            );
            ControlReply::Harnesses {
                project: Some("/repo".into()),
                harnesses,
            }
        }
        ClientRequest::GetStatus { ticket_id } => {
            let tickets = match ticket_id.as_deref() {
                Some(id) => vec![sample_ticket(id)],
                None => vec![sample_ticket("T-1"), sample_ticket("T-2")],
            };
            ControlReply::Status {
                project: Some("/repo".into()),
                active_worktree_count: 2,
                tickets,
            }
        }
        ClientRequest::InspectDiff { ticket_id } => ControlReply::Diff {
            ticket_id: ticket_id.clone(),
            diff: TicketDiff {
                added: 3,
                removed: 1,
                files_changed: 1,
            },
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                added: 3,
                removed: 1,
            }],
        },
        other => panic!("unexpected request: {other:?}"),
    });

    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"get_ticket_status\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"inspect_diff\",\"arguments\":{\"ticket_id\":\"T-1\"}}}\n",
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, stdin);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert_eq!(frames.len(), 4);

    for frame in &frames {
        assert_eq!(frame["result"]["isError"], false);
        assert_eq!(frame["result"]["content"][0]["type"], "text");
    }

    let harnesses_json: Value =
        serde_json::from_str(frames[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(harnesses_json["project"], "/repo");
    assert_eq!(harnesses_json["harnesses"]["codex"]["available"], true);
    assert!(harnesses_json.get("protocol_version").is_none());
    assert!(harnesses_json.get("response").is_none());

    let status_json: Value =
        serde_json::from_str(frames[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status_json["active_worktree_count"], 2);
    assert_eq!(status_json["tickets"].as_array().unwrap().len(), 2);

    let diff_json: Value =
        serde_json::from_str(frames[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(diff_json["ticket_id"], "T-1");
    assert_eq!(diff_json["files"][0]["path"], "src/lib.rs");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 4);
    assert!(matches!(reqs[0], ClientRequest::ListHarnesses));
    assert!(matches!(reqs[1], ClientRequest::ListHarnesses));
    assert!(matches!(
        reqs[2],
        ClientRequest::GetStatus { ticket_id: None }
    ));
    assert!(matches!(
        &reqs[3],
        ClientRequest::InspectDiff { ticket_id } if ticket_id == "T-1"
    ));
}

#[test]
fn tc_40_04_lifecycle_tools_round_trip() {
    let server = MockServer::start(4, |req| match req {
        ClientRequest::CreateTicket { .. } => ControlReply::Ok {
            ticket_id: Some("T-300".into()),
        },
        ClientRequest::TriageAction { ticket_id, .. } => ControlReply::Ok {
            ticket_id: Some(ticket_id.clone()),
        },
        other => panic!("unexpected request: {other:?}"),
    });

    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Build MCP\",\"prompt\":\"Implement it\",\"verify_cmd\":\"cargo test\",\"base_branch\":\"main\",\"mode\":\"headless\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"send_message\",\"arguments\":{\"ticket_id\":\"T-300\",\"message\":\"continue\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"merge_ticket\",\"arguments\":{\"ticket_id\":\"T-300\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"abort_ticket\",\"arguments\":{\"ticket_id\":\"T-300\"}}}\n",
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, stdin);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert_eq!(frames.len(), 4);

    let spawn_json: Value =
        serde_json::from_str(frames[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(spawn_json["ticket_id"], "T-300");
    assert_eq!(spawn_json["harness_id"], "codex");
    assert_eq!(spawn_json["title"], "Build MCP");
    assert_eq!(spawn_json["mode"], "headless");

    for (idx, expected_action) in [(1, "send"), (2, "merge"), (3, "abort")] {
        let action_json: Value = serde_json::from_str(
            frames[idx]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(action_json["ok"], true);
        assert_eq!(action_json["action"], expected_action);
        assert_eq!(action_json["ticket_id"], "T-300");
    }

    let reqs = server.requests();
    assert_eq!(reqs.len(), 4);
    assert!(matches!(
        &reqs[0],
        ClientRequest::CreateTicket {
            title,
            harness_id,
            base_branch,
            prompt,
            mode: CreateTicketMode::Headless,
            parent_id: None,
            verify_cmd: Some(cmd),
            ..
        } if title == "Build MCP"
            && harness_id == "codex"
            && base_branch == "main"
            && prompt == "Implement it"
            && cmd == "cargo test"
    ));
    assert!(matches!(
        &reqs[1],
        ClientRequest::TriageAction {
            ticket_id,
            action: TriageAction::SendReply(msg),
        } if ticket_id == "T-300" && msg == "continue"
    ));
    assert!(matches!(
        &reqs[2],
        ClientRequest::TriageAction {
            ticket_id,
            action: TriageAction::TriggerMerge,
        } if ticket_id == "T-300"
    ));
    assert!(matches!(
        &reqs[3],
        ClientRequest::TriageAction {
            ticket_id,
            action: TriageAction::AbortTicket,
        } if ticket_id == "T-300"
    ));
}

#[test]
fn tc_40_05_spawn_parent_id_env_and_override() {
    let server = MockServer::start(3, |_| ControlReply::Ok {
        ticket_id: Some("T-201".into()),
    });

    // (a) FLEET_TICKET_ID=T-42, no parent_id arg
    let spawn_no_parent = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Child A\"}}}\n";
    let (out_a, frames_a) = run_mcp_session(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("T-42"))],
        None,
        spawn_no_parent,
    );
    assert!(out_a.status.success());
    let json_a: Value = serde_json::from_str(
        frames_a[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(json_a["parent_id"], "T-42");

    // (b) FLEET_TICKET_ID unset -> parent_id omitted
    let (out_b, frames_b) = run_mcp_session(server.endpoint(), &[], None, spawn_no_parent);
    assert!(out_b.status.success());
    let json_b: Value = serde_json::from_str(
        frames_b[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(json_b.get("parent_id").is_none());

    // (c) explicit parent_id overrides invalid FLEET_TICKET_ID
    let spawn_override = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Override\",\"parent_id\":\"T-99\"}}}\n";
    let (out_c, frames_c) = run_mcp_session(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("bad\n"))],
        None,
        spawn_override,
    );
    assert!(out_c.status.success());
    let json_c: Value = serde_json::from_str(
        frames_c[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(json_c["parent_id"], "T-99");

    // (d) invalid FLEET_TICKET_ID with no explicit parent_id fails closed with zero IPC
    let (out_d, frames_d) = run_mcp_session(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("T-1\n"))],
        None,
        spawn_no_parent,
    );
    assert!(out_d.status.success());
    assert_eq!(frames_d[0]["result"]["isError"], true);
    let err_d: Value = serde_json::from_str(
        frames_d[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(err_d["error"], "invalid_args");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        matches!(&reqs[0], ClientRequest::CreateTicket { parent_id: Some(p), .. } if p == "T-42")
    );
    assert!(matches!(
        &reqs[1],
        ClientRequest::CreateTicket {
            parent_id: None,
            ..
        }
    ));
    assert!(
        matches!(&reqs[2], ClientRequest::CreateTicket { parent_id: Some(p), .. } if p == "T-99")
    );
}

#[test]
fn tc_40_06_spawn_worker_prompt_bounds_e2e() {
    let server = MockServer::start(1, |_| ControlReply::Ok {
        ticket_id: Some("T-500".into()),
    });
    let exact_ok = "a".repeat(8192);
    let too_long = "a".repeat(8193);
    let stdin = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"spawn_worker\",\"arguments\":{{\"harness\":\"codex\",\"title\":\"Ok\",\"prompt\":\"{exact_ok}\"}}}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"spawn_worker\",\"arguments\":{{\"harness\":\"codex\",\"title\":\"TooLong\",\"prompt\":\"{too_long}\"}}}}}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"spawn_worker\",\"arguments\":{{\"harness\":\"codex\",\"title\":\"BadFile\",\"prompt_file\":\"/etc/passwd\"}}}}}}\n"
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, &stdin);
    assert!(out.status.success());
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["result"]["isError"], false);
    assert_eq!(frames[1]["result"]["isError"], true);
    let err1: Value =
        serde_json::from_str(frames[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err1["error"], "invalid_args");
    assert_eq!(frames[2]["error"]["code"], -32602);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn tc_40_07_tool_and_daemon_error_mapping() {
    let errors = [
        (RequestError::NotFound, "not_found"),
        (RequestError::Busy, "busy"),
        (RequestError::InvalidRequest, "invalid_args"),
        (RequestError::SessionIo, "session_io"),
        (RequestError::HarnessUnavailable, "harness_unavailable"),
        (RequestError::UnsupportedRequest, "unsupported_request"),
        (RequestError::UnsupportedVersion, "unsupported_version"),
        (
            RequestError::AdmissionCleanupFailed,
            "admission_cleanup_failed",
        ),
    ];

    let expected_codes: Vec<RequestError> = errors.iter().map(|(c, _)| *c).collect();
    let idx = Arc::new(Mutex::new(0usize));
    let idx_clone = Arc::clone(&idx);
    let server = MockServer::start(expected_codes.len(), move |_| {
        let mut guard = idx_clone.lock().unwrap();
        let code = expected_codes[*guard];
        *guard += 1;
        ControlReply::Error { code }
    });

    let mut stdin = String::new();
    for i in 0..errors.len() {
        stdin.push_str(&format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"tools/call\",\"params\":{{\"name\":\"get_ticket_status\",\"arguments\":{{\"ticket_id\":\"T-1\"}}}}}}\n",
            i + 1
        ));
    }
    stdin.push_str("{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"ping\"}\n");

    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, &stdin);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert_eq!(frames.len(), errors.len() + 1);

    for (i, (_, expected_str)) in errors.iter().enumerate() {
        assert_eq!(frames[i]["result"]["isError"], true);
        let payload: Value =
            serde_json::from_str(frames[i]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["error"], *expected_str);
        assert!(payload["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
    assert_eq!(frames[errors.len()]["id"], 99);
    assert_eq!(frames[errors.len()]["result"], json!({}));

    // Also verify unreachable daemon endpoint returns daemon_unreachable without crashing.
    #[cfg(unix)]
    let unreachable = tempfile::tempdir()
        .unwrap()
        .path()
        .join("missing.sock")
        .into_os_string();
    #[cfg(windows)]
    let unreachable = OsString::from(format!(
        r"\\.\pipe\fleet-ctl-mcp-missing-{}",
        std::process::id()
    ));
    let (out_u, frames_u) = run_mcp_session(
        &unreachable,
        &[],
        None,
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
    );
    assert!(out_u.status.success());
    assert!(out_u.stderr.is_empty());
    assert_eq!(frames_u[0]["result"]["isError"], true);
    let payload_u: Value = serde_json::from_str(
        frames_u[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload_u["error"], "daemon_unreachable");
    assert_eq!(frames_u[1]["id"], 2);
    assert_eq!(frames_u[1]["result"], json!({}));
}

#[test]
fn tc_40_08_and_09_protocol_errors_and_oversized_frame_e2e() {
    let oversized = "x".repeat(128 * 1024 + 4096);
    let stdin = format!(
        "{{bad\n\
         []\n\
         {{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"nope/method\"}}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"merge_ticket\",\"arguments\":{{}}}}}}\n\
         {oversized}\n\
         {{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}}\n"
    );
    let (out, frames) = run_mcp_session(OsStr::new("unused"), &[], None, &stdin);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert_eq!(frames.len(), 6);
    assert_eq!(frames[0]["error"]["code"], -32700);
    assert_eq!(frames[1]["error"]["code"], -32600);
    assert_eq!(frames[2]["error"]["code"], -32601);
    assert_eq!(frames[3]["error"]["code"], -32602);
    assert_eq!(frames[4]["error"]["code"], -32600);
    assert_eq!(frames[4]["id"], Value::Null);
    assert_eq!(frames[5]["id"], 3);
    assert_eq!(frames[5]["result"], json!({}));
}

#[test]
fn tc_40_10_stdout_purity_and_cli_args() {
    let help_top = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(help_top.status.success());
    assert!(String::from_utf8_lossy(&help_top.stdout).contains("mcp-stdio"));

    let help_mcp = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"))
        .args(["mcp-stdio", "--help"])
        .output()
        .unwrap();
    assert!(help_mcp.status.success());
    assert!(String::from_utf8_lossy(&help_mcp.stdout).contains("usage: fleet-ctl mcp-stdio"));

    let bogus = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"))
        .args(["mcp-stdio", "--bogus"])
        .output()
        .unwrap();
    assert!(!bogus.status.success());
    assert!(bogus.stdout.is_empty());
    assert!(!bogus.stderr.is_empty());
}

#[test]
fn tc_40_12_spaced_working_directory_hygiene() {
    let tmp = tempfile::tempdir().unwrap();
    let spaced_dir = tmp.path().join("dir with spaces");
    fs::create_dir_all(&spaced_dir).unwrap();

    let server = MockServer::start(1, |_| ControlReply::Harnesses {
        project: Some("/repo with spaces".into()),
        harnesses: BTreeMap::new(),
    });
    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"list_harnesses\"}}\n",
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], Some(&spaced_dir), stdin);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1]["result"]["isError"], false);
}

#[test]
fn tc_47_13_mcp_spawn_worker_goldfish_review() {
    let server = MockServer::start(2, |_| ControlReply::Ok {
        ticket_id: Some("T-470".into()),
    });
    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"With\",\"prompt\":\"Work\",\"goldfish_review\":true}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Without\",\"prompt\":\"Work\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"BadType\",\"prompt\":\"Work\",\"goldfish_review\":\"yes\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Unknown\",\"prompt\":\"Work\",\"goldfish_reveiw\":true}}}\n",
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, stdin);
    assert!(out.status.success());
    assert_eq!(frames.len(), 5);

    let tools = frames[0]["result"]["tools"].as_array().unwrap();
    let spawn_tool = tools
        .iter()
        .find(|t| t["name"] == "spawn_worker")
        .expect("spawn_worker tool");
    assert_eq!(
        spawn_tool["inputSchema"]["properties"]["goldfish_review"]["type"],
        "boolean"
    );

    assert_eq!(frames[1]["result"]["isError"], false);
    assert_eq!(frames[2]["result"]["isError"], false);
    assert_eq!(frames[3]["error"]["code"], -32602);
    assert_eq!(frames[4]["error"]["code"], -32602);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert!(matches!(
        &reqs[0],
        ClientRequest::CreateTicket {
            goldfish_review: true,
            ..
        }
    ));
    assert!(matches!(
        &reqs[1],
        ClientRequest::CreateTicket {
            goldfish_review: false,
            ..
        }
    ));
}

#[test]
fn tc_46_08_mcp_spawn_worker_max_retries() {
    let server = MockServer::start(2, |_| ControlReply::Ok {
        ticket_id: Some("T-460".into()),
    });
    let stdin = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Zero\",\"prompt\":\"Work\",\"max_retries\":0}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Default\",\"prompt\":\"Work\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"TooHigh\",\"prompt\":\"Work\",\"max_retries\":256}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"spawn_worker\",\"arguments\":{\"harness\":\"codex\",\"title\":\"Negative\",\"prompt\":\"Work\",\"max_retries\":-1}}}\n",
    );
    let (out, frames) = run_mcp_session(server.endpoint(), &[], None, stdin);
    assert!(out.status.success());
    assert_eq!(frames.len(), 5);

    let tools = frames[0]["result"]["tools"].as_array().unwrap();
    let spawn_tool = tools
        .iter()
        .find(|t| t["name"] == "spawn_worker")
        .expect("spawn_worker tool");
    assert_eq!(
        spawn_tool["inputSchema"]["properties"]["max_retries"]["type"],
        "integer"
    );

    assert_eq!(frames[1]["result"]["isError"], false);
    assert_eq!(frames[2]["result"]["isError"], false);
    assert_eq!(frames[3]["error"]["code"], -32602);
    assert_eq!(frames[4]["error"]["code"], -32602);

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert!(matches!(
        &reqs[0],
        ClientRequest::CreateTicket {
            max_retries: Some(0),
            ..
        }
    ));
    assert!(matches!(
        &reqs[1],
        ClientRequest::CreateTicket {
            max_retries: None,
            ..
        }
    ));
}
