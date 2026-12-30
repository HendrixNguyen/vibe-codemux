#![cfg(any(unix, windows))]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::process::Command;

use core_protocol::{
    AuthReadiness, ClientRequest, ControlMessage, ControlReply, DiffFile, ProjectHarness,
    RequestError, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct MockServer {
    _dir: Option<tempfile::TempDir>,
    endpoint: OsString,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        expected_requests: usize,
        responder: impl Fn(ClientRequest) -> ControlReply + Send + 'static,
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
                r"\\.\pipe\fleet-ctl-test-{}-{}",
                std::process::id(),
                n
            ));
            (None, pipe)
        };

        let endpoint_clone = endpoint.clone();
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
                        let reply = responder(env.payload);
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
                        let reply = responder(env.payload);
                        let mut bytes = serde_json::to_vec(&ControlMessage::new(reply)).unwrap();
                        bytes.push(b'\n');
                        reader.get_mut().write_all(&bytes).await.unwrap();
                        reader.get_mut().flush().await.unwrap();
                        // Named pipe teardown can discard unread bytes; drain client EOF first.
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
            handle: Some(handle),
        }
    }

    fn endpoint(&self) -> &OsStr {
        &self.endpoint
    }

    fn join(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
    }
}

fn run_ctl(endpoint: Option<&OsStr>, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"));
    cmd.args(args);
    if let Some(ep) = endpoint {
        cmd.env("FLEET_IPC_ENDPOINT", ep);
    }
    cmd.output().unwrap()
}

fn sample_ticket(id: &str) -> TaskTicket {
    TaskTicket {
        id: id.into(),
        parent_id: None,
        title: "Implement read commands".into(),
        harness_id: "codex".into(),
        branch_name: "agent/t-104".into(),
        worktree_path: None,
        detached: false,
        lane: TicketLane::Working {
            activity_summary: Some("coding".into()),
        },
        diff: TicketDiff {
            added: 12,
            removed: 3,
            files_changed: 2,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.05,
            cache_hit_ratio: 0.8,
        },
    }
}

#[test]
fn tc_38_07_list_harnesses_and_status_json_and_human() {
    let server = MockServer::start(5, |req| match req {
        ClientRequest::ListHarnesses => {
            let mut harnesses = BTreeMap::new();
            harnesses.insert(
                "codex".into(),
                ProjectHarness {
                    binary: "codex".into(),
                    available: true,
                    supports_headless: true,
                    auth_readiness: AuthReadiness::Ready,
                    supports_in_app_login: true,
                },
            );
            ControlReply::Harnesses {
                project: Some("/repo".into()),
                harnesses,
            }
        }
        ClientRequest::GetStatus { ticket_id: None } => ControlReply::Status {
            project: Some("/repo".into()),
            active_worktree_count: 1,
            tickets: vec![sample_ticket("T-104")],
        },
        ClientRequest::GetStatus {
            ticket_id: Some(id),
        } => ControlReply::Status {
            project: Some("/repo".into()),
            active_worktree_count: 1,
            tickets: vec![sample_ticket(&id)],
        },
        other => panic!("unexpected request: {other:?}"),
    });

    // list-harnesses --json
    let out = run_ctl(Some(server.endpoint()), &["list-harnesses", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(val.get("protocol_version").is_none());
    assert!(val.get("response").is_none());
    assert_eq!(val["project"], "/repo");
    assert_eq!(val["harnesses"]["codex"]["auth_readiness"], "ready");

    // list-harnesses human
    let out = run_ctl(Some(server.endpoint()), &["list-harnesses"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Project: /repo"));
    assert!(stdout.contains("codex"));

    // status --json
    let out = run_ctl(Some(server.endpoint()), &["status", "--json"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(val.get("protocol_version").is_none());
    assert_eq!(val["active_worktree_count"], 1);
    assert_eq!(val["tickets"][0]["id"], "T-104");

    // status --ticket T-104 --json
    let out = run_ctl(
        Some(server.endpoint()),
        &["status", "--ticket", "T-104", "--json"],
    );
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["tickets"][0]["id"], "T-104");

    // status human
    let out = run_ctl(Some(server.endpoint()), &["status"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Active worktrees: 1"));
    assert!(stdout.contains("T-104"));

    server.join();
}

#[test]
fn tc_38_08_inspect_diff_flag_positional_json_and_human() {
    let server = MockServer::start(4, |req| match req {
        ClientRequest::InspectDiff { ticket_id } => ControlReply::Diff {
            ticket_id,
            diff: TicketDiff {
                added: 12,
                removed: 3,
                files_changed: 2,
            },
            files: vec![
                DiffFile {
                    path: "README.md".into(),
                    added: 2,
                    removed: 1,
                },
                DiffFile {
                    path: "src/lib.rs".into(),
                    added: 10,
                    removed: 2,
                },
            ],
        },
        other => panic!("unexpected request: {other:?}"),
    });

    for args in [
        vec!["inspect-diff", "--ticket", "T-104", "--json"],
        vec!["inspect-diff", "--ticket=T-104", "--json"],
        vec!["inspect-diff", "T-104", "--json"],
    ] {
        let out = run_ctl(Some(server.endpoint()), &args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty());
        let val: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(val.get("protocol_version").is_none());
        assert_eq!(val["ticket_id"], "T-104");
        assert_eq!(val["diff"]["files_changed"], 2);
        assert_eq!(val["files"][0]["path"], "README.md");
    }

    let out = run_ctl(Some(server.endpoint()), &["inspect-diff", "T-104"]);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Ticket: T-104 (+12 / -3, 2 files)"));
    assert!(stdout.contains("README.md"));

    server.join();
}

#[test]
fn tc_38_09_unknown_ticket_returns_nonzero_and_json_error() {
    let server = MockServer::start(2, |_req| ControlReply::Error {
        code: RequestError::NotFound,
    });

    for args in [
        vec!["status", "--ticket", "T-404", "--json"],
        vec!["inspect-diff", "--ticket", "T-404", "--json"],
    ] {
        let out = run_ctl(Some(server.endpoint()), &args);
        assert!(!out.status.success(), "{args:?} should fail");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "not_found");
        assert!(err["message"].as_str().unwrap().contains("T-404"));
    }

    server.join();
}

#[test]
fn tc_38_10_invalid_args_returns_nonzero_and_json_or_human_error() {
    for args in [
        vec!["inspect-diff", "--json"],
        vec!["inspect-diff", "--ticket", "--json"],
        vec!["status", "--ticket", "--json"],
        vec!["status", "--bogus", "--json"],
        vec!["list-harnesses", "extra", "--json"],
        vec!["unknown-cmd", "--json"],
        vec!["--json", "unknown-cmd"],
    ] {
        let out = run_ctl(None, &args);
        assert!(!out.status.success(), "{args:?} should fail");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
        assert!(!err["message"].as_str().unwrap().is_empty());
    }

    let out = run_ctl(None, &["inspect-diff"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.starts_with("fleet-ctl: "));
}

#[test]
fn tc_38_11_unreachable_daemon_returns_nonzero_and_json_error() {
    #[cfg(unix)]
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let missing: OsString = dir.path().join("missing.sock").into_os_string();
    #[cfg(windows)]
    let missing: OsString = OsString::from(format!(
        r"\\.\pipe\fleet-ctl-missing-{}",
        std::process::id()
    ));

    for args in [
        vec!["list-harnesses", "--json"],
        vec!["status", "--json"],
        vec!["inspect-diff", "--ticket", "T-1", "--json"],
    ] {
        let out = run_ctl(Some(&missing), &args);
        assert!(!out.status.success(), "{args:?} should fail");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "daemon_unreachable");
        assert!(!err["message"].as_str().unwrap().is_empty());
    }
}

#[test]
fn tc_116_16_status_displays_detached_honestly() {
    let mut ticket = sample_ticket("T-104");
    ticket.detached = true;
    let server = MockServer::start(2, move |_| ControlReply::Status {
        project: Some("/repo".into()),
        active_worktree_count: 0,
        tickets: vec![ticket.clone()],
    });

    let human = run_ctl(Some(&server.endpoint), &["status"]);
    assert!(human.status.success());
    let stdout = String::from_utf8(human.stdout).unwrap();
    assert!(stdout.contains("detached"), "stdout was: {stdout}");
    assert!(!stdout.contains("working"), "stdout was: {stdout}");

    let json_out = run_ctl(Some(&server.endpoint), &["status", "--json"]);
    assert!(json_out.status.success());
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["tickets"][0]["detached"], true);
}
