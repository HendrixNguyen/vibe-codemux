#![cfg(any(unix, windows))]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::process::Command;
use std::sync::{Arc, Mutex};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, RequestError, TriageAction,
};
use serde_json::Value;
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
                r"\\.\pipe\fleet-ctl-lifecycle-test-{}-{}",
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

fn run_fleet_ctl(
    endpoint: &OsStr,
    env_overrides: &[(&str, Option<&str>)],
    args: &[&OsStr],
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"));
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
    cmd.args(args);
    cmd.output().unwrap()
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn run_str(
    endpoint: &OsStr,
    env_overrides: &[(&str, Option<&str>)],
    args: &[&str],
) -> std::process::Output {
    let owned = os(args);
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    run_fleet_ctl(endpoint, env_overrides, &refs)
}

#[test]
fn tc_39_10_spawn_parent_id_env_and_override() {
    let server = MockServer::start(4, |_| ControlReply::Ok {
        ticket_id: Some("T-201".into()),
    });

    // (a) FLEET_TICKET_ID=T-42, no --parent-id
    let out = run_str(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("T-42"))],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Child A",
            "--json",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ticket_id"], "T-201");
    assert_eq!(json["parent_id"], "T-42");

    // (b) FLEET_TICKET_ID unset and empty -> parent_id None (omitted)
    let out_unset = run_str(
        server.endpoint(),
        &[],
        &["spawn", "--harness", "codex", "--title", "Root A", "--json"],
    );
    assert!(out_unset.status.success());
    let json_unset: Value = serde_json::from_slice(&out_unset.stdout).unwrap();
    assert!(json_unset.get("parent_id").is_none());

    let out_empty = run_str(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some(""))],
        &["spawn", "--harness", "codex", "--title", "Root B", "--json"],
    );
    assert!(out_empty.status.success());
    let json_empty: Value = serde_json::from_slice(&out_empty.stdout).unwrap();
    assert!(json_empty.get("parent_id").is_none());

    // (c) Explicit --parent-id overrides invalid or valid FLEET_TICKET_ID
    let out_override = run_str(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("bad\n"))],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Override",
            "--parent-id",
            "T-99",
            "--json",
        ],
    );
    assert!(out_override.status.success(), "{out_override:?}");
    let json_override: Value = serde_json::from_slice(&out_override.stdout).unwrap();
    assert_eq!(json_override["parent_id"], "T-99");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 4);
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
    assert!(matches!(
        &reqs[2],
        ClientRequest::CreateTicket {
            parent_id: None,
            ..
        }
    ));
    assert!(
        matches!(&reqs[3], ClientRequest::CreateTicket { parent_id: Some(p), .. } if p == "T-99")
    );

    // (d) Invalid FLEET_TICKET_ID and invalid --parent-id fail locally with zero IPC
    let unused = OsStr::new("/tmp/fleet-unused-tc-39-10.sock");
    for bad_env in ["   ", &"a".repeat(129), "T-1\n"] {
        let out = run_str(
            unused,
            &[("FLEET_TICKET_ID", Some(bad_env))],
            &["spawn", "--harness", "codex", "--title", "Fail", "--json"],
        );
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
    }
    let bad_flag = run_str(
        unused,
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Fail",
            "--parent-id",
            "bad\n",
            "--json",
        ],
    );
    assert!(!bad_flag.status.success());
    assert!(bad_flag.stdout.is_empty());
    let err: Value = serde_json::from_slice(&bad_flag.stderr).unwrap();
    assert_eq!(err["error"], "invalid_args");
}

#[test]
fn tc_39_11_spawn_flags_and_prompt_file_validation() {
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("dir with spaces");
    fs::create_dir(&spaced).unwrap();
    let prompt_path = spaced.join("prompt.md");
    fs::write(&prompt_path, "Implement feature\nwith details").unwrap();
    let blank_path = spaced.join("blank.md");
    fs::write(&blank_path, "  \n\t ").unwrap();
    let nul_path = spaced.join("nul.md");
    fs::write(&nul_path, b"hello\0world").unwrap();
    let big_path = spaced.join("big.md");
    fs::write(&big_path, vec![b'a'; 8193]).unwrap();
    let non_utf8_path = spaced.join("bin.md");
    fs::write(&non_utf8_path, [0xff, 0xfe]).unwrap();

    let server = MockServer::start(2, |_| ControlReply::Ok {
        ticket_id: Some("T-300".into()),
    });

    // Headless with spaced --prompt-file, --verify-cmd, --base-branch, --json
    let mut args = os(&[
        "spawn",
        "--harness=codex",
        "--title=Spaced prompt",
        "--prompt-file",
    ]);
    args.push(prompt_path.as_os_str().to_owned());
    args.extend(os(&[
        "--verify-cmd=cargo test --locked",
        "--base-branch=develop",
        "--mode=headless",
        "--json",
    ]));
    let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let out = run_fleet_ctl(server.endpoint(), &[], &refs);
    assert!(out.status.success(), "{out:?}");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ticket_id"], "T-300");
    assert_eq!(json["mode"], "headless");
    assert!(json.get("protocol_version").is_none());
    assert!(json.get("response").is_none());

    // Human output
    let out_human = run_str(
        server.endpoint(),
        &[("FLEET_TICKET_ID", Some("T-10"))],
        &["spawn", "--harness", "codex", "--title", "Human"],
    );
    assert!(out_human.status.success());
    let stdout = String::from_utf8_lossy(&out_human.stdout);
    assert!(stdout.contains("Spawned ticket T-300 (harness: codex, parent: T-10)"));

    let reqs = server.requests();
    assert_eq!(
        reqs[0],
        ClientRequest::CreateTicket {
            title: "Spaced prompt".into(),
            harness_id: "codex".into(),
            base_branch: "develop".into(),
            prompt: "Implement feature\nwith details".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some("cargo test --locked".into()),
            goldfish_review: false,
            max_retries: None,
        }
    );

    // Local rejections
    let unused = OsStr::new("/tmp/fleet-unused-tc-39-11.sock");
    let bad_cases: Vec<Vec<OsString>> = vec![
        os(&["spawn", "--title", "Missing harness", "--json"]),
        os(&["spawn", "--harness", "codex", "--json"]),
        os(&[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Headless no prompt",
            "--mode",
            "headless",
            "--json",
        ]),
        os(&[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Bad mode",
            "--mode",
            "auto",
            "--json",
        ]),
        os(&[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Dup",
            "--title",
            "Dup2",
            "--json",
        ]),
        os(&[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Unknown",
            "--bogus",
            "--json",
        ]),
        os(&[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Bad verify",
            "--verify-cmd",
            " ",
            "--json",
        ]),
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "Missing file",
                "--prompt-file",
            ]);
            v.push(spaced.join("missing.md").into_os_string());
            v.push(OsString::from("--json"));
            v
        },
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "Dir",
                "--prompt-file",
            ]);
            v.push(spaced.clone().into_os_string());
            v.push(OsString::from("--json"));
            v
        },
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "Blank",
                "--mode",
                "headless",
                "--prompt-file",
            ]);
            v.push(blank_path.into_os_string());
            v.push(OsString::from("--json"));
            v
        },
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "NUL",
                "--prompt-file",
            ]);
            v.push(nul_path.into_os_string());
            v.push(OsString::from("--json"));
            v
        },
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "Big",
                "--prompt-file",
            ]);
            v.push(big_path.into_os_string());
            v.push(OsString::from("--json"));
            v
        },
        {
            let mut v = os(&[
                "spawn",
                "--harness",
                "codex",
                "--title",
                "NonUtf8",
                "--prompt-file",
            ]);
            v.push(non_utf8_path.into_os_string());
            v.push(OsString::from("--json"));
            v
        },
    ];
    for case in bad_cases {
        let refs: Vec<&OsStr> = case.iter().map(OsString::as_os_str).collect();
        let out = run_fleet_ctl(unused, &[], &refs);
        assert!(!out.status.success(), "expected failure for {case:?}");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
    }
}

#[test]
fn tc_39_12_send_merge_abort_cli_parsing_and_formatting() {
    let server = MockServer::start(6, |_| ControlReply::Ok { ticket_id: None });

    let out1 = run_str(
        server.endpoint(),
        &[],
        &[
            "send",
            "--ticket",
            "T-1",
            "--json",
            "--",
            "- dashed message",
        ],
    );
    assert!(out1.status.success(), "{out1:?}");
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(
        j1,
        serde_json::json!({"ok": true, "action": "send", "ticket_id": "T-1"})
    );

    let out2 = run_str(server.endpoint(), &[], &["send", "T-2", "hello world"]);
    assert!(out2.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out2.stdout),
        "Sent reply to ticket T-2.\n"
    );

    let out3 = run_str(
        server.endpoint(),
        &[],
        &["send", "--ticket=T-3", "--message=hi", "--json"],
    );
    assert!(out3.status.success());

    let out4 = run_str(server.endpoint(), &[], &["merge", "--ticket=T-4", "--json"]);
    assert!(out4.status.success());
    let j4: Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert_eq!(
        j4,
        serde_json::json!({"ok": true, "action": "merge", "ticket_id": "T-4"})
    );

    let out5 = run_str(server.endpoint(), &[], &["merge", "T-5"]);
    assert!(out5.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out5.stdout),
        "Merged ticket T-5.\n"
    );

    let out6 = run_str(server.endpoint(), &[], &["abort", "T-6", "--json"]);
    assert!(out6.status.success());
    let j6: Value = serde_json::from_slice(&out6.stdout).unwrap();
    assert_eq!(
        j6,
        serde_json::json!({"ok": true, "action": "abort", "ticket_id": "T-6"})
    );

    let reqs = server.requests();
    assert_eq!(
        reqs,
        vec![
            ClientRequest::TriageAction {
                ticket_id: "T-1".into(),
                action: TriageAction::SendReply("- dashed message".into()),
            },
            ClientRequest::TriageAction {
                ticket_id: "T-2".into(),
                action: TriageAction::SendReply("hello world".into()),
            },
            ClientRequest::TriageAction {
                ticket_id: "T-3".into(),
                action: TriageAction::SendReply("hi".into()),
            },
            ClientRequest::TriageAction {
                ticket_id: "T-4".into(),
                action: TriageAction::TriggerMerge,
            },
            ClientRequest::TriageAction {
                ticket_id: "T-5".into(),
                action: TriageAction::TriggerMerge,
            },
            ClientRequest::TriageAction {
                ticket_id: "T-6".into(),
                action: TriageAction::AbortTicket,
            },
        ]
    );

    // Local rejections
    let unused = OsStr::new("/tmp/fleet-unused-tc-39-12.sock");
    let big_msg = "a".repeat(4097);
    for bad in [
        vec!["send", "--ticket", "T-1", "   ", "--json"],
        vec!["send", "--ticket", "T-1", &big_msg, "--json"],
        vec!["send", "--ticket", "bad\n", "hi", "--json"],
        vec!["merge", "--ticket", "   ", "--json"],
        vec!["abort", "--json"],
    ] {
        let out = run_str(unused, &[], &bad);
        assert!(!out.status.success(), "{bad:?}");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
    }
}

#[test]
fn tc_39_13_structured_error_mapping_and_unreachable_daemon() {
    let server = MockServer::start(5, |req| match req {
        ClientRequest::CreateTicket { title, .. } if title == "Unavailable" => {
            ControlReply::Error {
                code: RequestError::HarnessUnavailable,
            }
        }
        ClientRequest::TriageAction {
            action: TriageAction::AbortTicket,
            ..
        } => ControlReply::Error {
            code: RequestError::NotFound,
        },
        ClientRequest::TriageAction {
            action: TriageAction::TriggerMerge,
            ticket_id,
        } if ticket_id == "T-BUSY" => ControlReply::Error {
            code: RequestError::Busy,
        },
        ClientRequest::TriageAction {
            action: TriageAction::TriggerMerge,
            ..
        } => ControlReply::Error {
            code: RequestError::InvalidRequest,
        },
        ClientRequest::TriageAction {
            action: TriageAction::SendReply(_),
            ..
        } => ControlReply::Error {
            code: RequestError::SessionIo,
        },
        _ => unreachable!(),
    });

    let cases = [
        (
            vec![
                "spawn",
                "--harness",
                "codex",
                "--title",
                "Unavailable",
                "--json",
            ],
            "harness_unavailable",
            None,
        ),
        (vec!["abort", "T-404", "--json"], "not_found", Some("T-404")),
        (vec!["merge", "T-BUSY", "--json"], "busy", None),
        (vec!["merge", "T-1", "--json"], "invalid_args", None),
        (vec!["send", "T-1", "hi", "--json"], "session_io", None),
    ];

    for (args, expected_code, expected_substr) in cases {
        let out = run_str(server.endpoint(), &[], &args);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"], expected_code);
        if let Some(sub) = expected_substr {
            assert!(err["message"].as_str().unwrap().contains(sub));
        }
    }

    // Unreachable daemon
    let unreachable = OsStr::new(if cfg!(windows) {
        r"\\.\pipe\fleet-ctl-nonexistent-tc-39-13"
    } else {
        "/tmp/fleet-ctl-nonexistent-tc-39-13.sock"
    });
    let out = run_str(unreachable, &[], &["merge", "T-1", "--json"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "daemon_unreachable");
}

#[test]
fn tc_39_14_help_lists_all_commands() {
    let unused = OsStr::new("/tmp/fleet-unused-tc-39-14.sock");
    let top = run_str(unused, &[], &["--help"]);
    assert!(top.status.success());
    let text = String::from_utf8_lossy(&top.stdout);
    for cmd in [
        "list-harnesses",
        "status",
        "inspect-diff",
        "spawn",
        "send",
        "merge",
        "abort",
        "notify",
    ] {
        assert!(text.contains(cmd), "missing {cmd} in --help");
        if cmd != "notify" {
            let sub = run_str(unused, &[], &[cmd, "--help"]);
            assert!(sub.status.success(), "{cmd} --help failed");
            assert!(String::from_utf8_lossy(&sub.stdout).contains(cmd));
        }
    }
}

#[test]
fn tc_47_12_spawn_goldfish_review_flag() {
    let server = MockServer::start(2, |_| ControlReply::Ok {
        ticket_id: Some("T-47".into()),
    });

    let help = run_str(server.endpoint(), &[], &["spawn", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--goldfish-review"));

    let with_flag = run_str(
        server.endpoint(),
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Goldfish",
            "--goldfish-review",
            "--json",
        ],
    );
    assert!(
        with_flag.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&with_flag.stderr)
    );
    let out_with: Value = serde_json::from_slice(&with_flag.stdout).unwrap();
    assert_eq!(out_with["goldfish_review"], true);

    let without_flag = run_str(
        server.endpoint(),
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "No goldfish",
            "--json",
        ],
    );
    assert!(without_flag.status.success());
    let out_without: Value = serde_json::from_slice(&without_flag.stdout).unwrap();
    assert!(out_without.get("goldfish_review").is_none());

    for bad_args in [
        vec![
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Dup",
            "--goldfish-review",
            "--goldfish-review",
            "--json",
        ],
        vec![
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Val",
            "--goldfish-review=true",
            "--json",
        ],
    ] {
        let bad = run_str(server.endpoint(), &[], &bad_args);
        assert!(!bad.status.success());
        assert!(bad.stdout.is_empty());
        let err: Value = serde_json::from_slice(&bad.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
    }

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
fn tc_46_08_spawn_max_retries_flag() {
    let server = MockServer::start(3, |_| ControlReply::Ok {
        ticket_id: Some("T-46".into()),
    });

    let help = run_str(server.endpoint(), &[], &["spawn", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--max-retries"));

    let with_flag = run_str(
        server.endpoint(),
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Retry two",
            "--max-retries",
            "2",
            "--json",
        ],
    );
    assert!(
        with_flag.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&with_flag.stderr)
    );
    let out_with: Value = serde_json::from_slice(&with_flag.stdout).unwrap();
    assert_eq!(out_with["max_retries"], 2);

    let with_eq_zero = run_str(
        server.endpoint(),
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Retry zero",
            "--max-retries=0",
            "--json",
        ],
    );
    assert!(with_eq_zero.status.success());
    let out_zero: Value = serde_json::from_slice(&with_eq_zero.stdout).unwrap();
    assert_eq!(out_zero["max_retries"], 0);

    let without_flag = run_str(
        server.endpoint(),
        &[],
        &[
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Default retries",
            "--json",
        ],
    );
    assert!(without_flag.status.success());
    let out_without: Value = serde_json::from_slice(&without_flag.stdout).unwrap();
    assert!(out_without.get("max_retries").is_none());

    for bad_args in [
        vec![
            "spawn",
            "--harness",
            "codex",
            "--title",
            "TooHigh",
            "--max-retries",
            "256",
            "--json",
        ],
        vec![
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Neg",
            "--max-retries=-1",
            "--json",
        ],
        vec![
            "spawn",
            "--harness",
            "codex",
            "--title",
            "Dup",
            "--max-retries",
            "1",
            "--max-retries",
            "2",
            "--json",
        ],
    ] {
        let bad = run_str(server.endpoint(), &[], &bad_args);
        assert!(!bad.status.success());
        assert!(bad.stdout.is_empty());
        let err: Value = serde_json::from_slice(&bad.stderr).unwrap();
        assert_eq!(err["error"], "invalid_args");
    }

    let reqs = server.requests();
    assert_eq!(reqs.len(), 3);
    assert!(matches!(
        &reqs[0],
        ClientRequest::CreateTicket {
            max_retries: Some(2),
            ..
        }
    ));
    assert!(matches!(
        &reqs[1],
        ClientRequest::CreateTicket {
            max_retries: Some(0),
            ..
        }
    ));
    assert!(matches!(
        &reqs[2],
        ClientRequest::CreateTicket {
            max_retries: None,
            ..
        }
    ));
}
