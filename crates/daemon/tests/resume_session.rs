#![cfg(any(unix, windows))]

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, RequestError, ServerEvent,
    TicketLane, TriageAction, ViewportCodec,
};
use daemon::{
    admission::TrustedProject,
    local_ipc::{IpcServer, viewport::ViewportServer},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
};
use git2::{Repository, Signature};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

#[cfg(unix)]
use tokio::net::UnixStream as Connection;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as Connection;

const DEADLINE: Duration = Duration::from_secs(15);

#[ignore = "PTY worker fixture"]
#[test]
fn resume_pty_echo_fixture() {
    println!("RESUMED_READY");
    let _ = std::io::stdout().flush();
    let stdin = std::io::stdin();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if let Some(payload) = trimmed.strip_prefix("WRITE:") {
            fs::write("resumed_input.txt", payload).unwrap();
            println!("WROTE:{payload}");
            let _ = std::io::stdout().flush();
            break;
        }
        if trimmed == "EXIT" {
            break;
        }
    }
}

#[ignore = "PTY worker fixture"]
#[test]
fn resume_pty_stay_open_fixture() {
    println!("LIVE_READY");
    let _ = std::io::stdout().flush();
    std::thread::sleep(Duration::from_secs(30));
}

#[ignore = "PTY worker fixture"]
#[test]
fn resume_pty_exit_immediately_fixture() {
    println!("EXITING_NOW");
    let _ = std::io::stdout().flush();
}

fn commit(repo: &Repository, message: &str) {
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = Signature::now("Fleet Test", "fleet@example.com").unwrap();
    let parents = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .into_iter()
        .collect::<Vec<_>>();
    let parent_refs = parents.iter().collect::<Vec<_>>();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
        .unwrap();
}

async fn connect(endpoint: &OsStr) -> Connection {
    #[cfg(unix)]
    {
        Connection::connect(endpoint).await.unwrap()
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return client,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }
}

async fn send_request(endpoint: &OsStr, request: ClientRequest) -> ControlReply {
    let mut stream = connect(endpoint).await;
    let mut bytes = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
    bytes.push(b'\n');
    stream.write_all(&bytes).await.unwrap();
    stream.flush().await.unwrap();
    let mut reader = BufReader::new(stream);
    timeout(DEADLINE, async {
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "control stream closed before reply");
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            if value["response"].is_string() {
                return serde_json::from_value::<ControlMessage<ControlReply>>(value)
                    .unwrap()
                    .payload;
            }
        }
    })
    .await
    .unwrap()
}

async fn subscribe(endpoint: &OsStr) -> BufReader<Connection> {
    BufReader::new(connect(endpoint).await)
}

async fn read_event(reader: &mut BufReader<Connection>) -> ServerEvent {
    loop {
        let mut line = String::new();
        let n = timeout(DEADLINE, reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "event stream closed unexpectedly");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value["event"].is_string() {
            return serde_json::from_value::<ControlMessage<ServerEvent>>(value)
                .unwrap()
                .payload;
        }
    }
}

async fn wait_for_event(
    reader: &mut BufReader<Connection>,
    mut pred: impl FnMut(&ServerEvent) -> bool,
) -> ServerEvent {
    timeout(DEADLINE, async {
        loop {
            let ev = read_event(reader).await;
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .unwrap()
}

async fn stopped(mut receive: watch::Receiver<bool>) {
    let _ = receive.wait_for(|stop| *stop).await;
}

struct RunningDaemon {
    stop_tx: watch::Sender<bool>,
    server_task: JoinHandle<std::io::Result<()>>,
    viewport_task: JoinHandle<std::io::Result<()>>,
    dispatch_task: JoinHandle<std::io::Result<()>>,
}

impl RunningDaemon {
    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.dispatch_task.await;
        let _ = self.server_task.await;
        let _ = self.viewport_task.await;
    }
}

struct HarnessRepo {
    _temp: TempDir,
    endpoint: OsString,
    checkout: PathBuf,
    state: PathBuf,
    root: PathBuf,
}

impl HarnessRepo {
    fn new(prefix: &str, fixture_test: &str, max_workers: u32) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = temp.path().join("control.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!(r"\\.\pipe\afm116-{}-{seq}", std::process::id()).into()
        };

        let checkout = temp.path().join("repo");
        let repo = Repository::init(&checkout).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        fs::write(checkout.join("README.md"), "base\n").unwrap();
        fs::create_dir(checkout.join(".fleet")).unwrap();
        let binary = std::env::current_exe().unwrap();
        let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
        fs::write(
            checkout.join(".fleet/harnesses.toml"),
            format!(
                "[harnesses.codex]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', '{fixture_test}', '--nocapture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
            ),
        )
        .unwrap();
        fs::write(
            checkout.join(".fleet/config.toml"),
            format!("base_branch = 'main'\nmax_concurrent_workers = {max_workers}\n"),
        )
        .unwrap();
        commit(&repo, "init");

        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        let root = temp.path().join("worktrees");
        fs::create_dir(&root).unwrap();

        Self {
            _temp: temp,
            endpoint,
            checkout,
            state,
            root,
        }
    }

    fn spawn_daemon(&self, select_project: bool) -> RunningDaemon {
        let server = IpcServer::bind_with_ticket_state(&self.endpoint, &self.state).unwrap();
        let viewport = ViewportServer::bind(&self.endpoint).unwrap();
        let events = server.publisher();
        let registry = viewport.registry();
        let trusted = if select_project {
            Some(TrustedProject::new(&self.checkout).unwrap())
        } else {
            None
        };
        let projects = ProjectState::initialize(&self.state, trusted, &events).unwrap();
        let config = DispatchConfig {
            worktree_root: self.root.clone(),
            projects,
            ipc_endpoint: self.endpoint.clone(),
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let (sender, requests) = mpsc::channel(16);
        let dispatch_task = tokio::spawn(session_dispatch::run(
            None,
            config,
            registry,
            requests,
            events,
            stopped(stop_rx.clone()),
        ));
        let viewport_task = tokio::spawn(viewport.run(stopped(stop_rx.clone())));
        let server_task = tokio::spawn(server.run_with_requests(stopped(stop_rx), Some(sender)));
        RunningDaemon {
            stop_tx,
            server_task,
            viewport_task,
            dispatch_task,
        }
    }

    async fn create_ticket(&self, title: &str) -> String {
        let reply = send_request(
            &self.endpoint,
            ClientRequest::CreateTicket {
                title: title.into(),
                harness_id: "codex".into(),
                base_branch: "main".into(),
                prompt: "Work on ticket".into(),
                mode: CreateTicketMode::Interactive,
                parent_id: None,
                client_request_key: None,
                expected_project_revision: None,
                verify_cmd: None,
                goldfish_review: false,
                max_retries: None,
            },
        )
        .await;
        match reply {
            ControlReply::Ok {
                ticket_id: Some(id),
            } => id,
            other => panic!("expected Ok(ticket_id), got {other:?}"),
        }
    }
}

#[tokio::test]
async fn tc_116_03_daemon_restart_replays_detached_ticket_with_zero_worktrees() {
    let env = HarnessRepo::new("afm116-03-", "resume_pty_stay_open_fixture", 2);
    let daemon1 = env.spawn_daemon(true);
    let mut events = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Restart test").await;
    wait_for_event(&mut events, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id
                    && !ticket.detached
                    && matches!(ticket.lane, TicketLane::Working { .. })
        )
    })
    .await;
    drop(events);
    daemon1.stop().await;

    // Simulate crash where state.json still had detached: false on Working
    let state_file = env.state.join("state.json");
    let mut raw: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    if let Some(obj) = raw["tickets"][&ticket_id]["ticket"].as_object_mut() {
        obj.remove("detached");
    }
    fs::write(&state_file, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

    // Boot daemon #2
    let daemon2 = env.spawn_daemon(true);
    let mut events2 = subscribe(&env.endpoint).await;
    let count_ev = wait_for_event(&mut events2, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { .. })
    })
    .await;
    assert_eq!(count_ev, ServerEvent::ActiveWorktreeCount { count: 0 });

    let ticket_ev = wait_for_event(
        &mut events2,
        |e| matches!(e, ServerEvent::TicketUpdated { ticket } if ticket.id == ticket_id),
    )
    .await;
    match ticket_ev {
        ServerEvent::TicketUpdated { ticket } => {
            assert!(ticket.detached, "replayed ticket must be detached");
            assert!(matches!(ticket.lane, TicketLane::Working { .. }));
        }
        _ => unreachable!(),
    }

    drop(events2);
    daemon2.stop().await;
}

#[tokio::test]
async fn tc_116_04_natural_pty_exit_and_abort_detach_ticket_immediately() {
    // Sub-case A: natural PTY exit
    let env = HarnessRepo::new("afm116-04a-", "resume_pty_exit_immediately_fixture", 2);
    let daemon = env.spawn_daemon(true);
    let mut events = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Natural exit").await;

    wait_for_event(&mut events, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id && ticket.detached
        )
    })
    .await;
    wait_for_event(&mut events, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 0 })
    })
    .await;
    let state_json: serde_json::Value =
        serde_json::from_slice(&fs::read(env.state.join("state.json")).unwrap()).unwrap();
    assert_eq!(
        state_json["tickets"][&ticket_id]["ticket"]["detached"],
        true
    );
    drop(events);
    daemon.stop().await;

    // Sub-case B: AbortTicket
    let env_b = HarnessRepo::new("afm116-04b-", "resume_pty_stay_open_fixture", 2);
    let daemon_b = env_b.spawn_daemon(true);
    let mut events_b = subscribe(&env_b.endpoint).await;
    let id_b = env_b.create_ticket("Abort exit").await;
    wait_for_event(&mut events_b, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 1 })
    })
    .await;
    let reply = send_request(
        &env_b.endpoint,
        ClientRequest::TriageAction {
            ticket_id: id_b.clone(),
            action: TriageAction::AbortTicket,
        },
    )
    .await;
    assert_eq!(reply, ControlReply::Ok { ticket_id: None });
    wait_for_event(&mut events_b, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket } if ticket.id == id_b && ticket.detached
        )
    })
    .await;
    wait_for_event(&mut events_b, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 0 })
    })
    .await;
    drop(events_b);
    daemon_b.stop().await;
}

#[tokio::test]
async fn tc_116_05_happy_path_resume_in_existing_worktree_with_viewport_and_input() {
    let env = HarnessRepo::new("afm116-05-", "resume_pty_echo_fixture", 2);
    let daemon1 = env.spawn_daemon(true);
    let mut events1 = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Resume happy path").await;
    let created = wait_for_event(&mut events1, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id && ticket.worktree_path.is_some()
        )
    })
    .await;
    let worktree_path = match created {
        ServerEvent::TicketUpdated { ticket } => ticket.worktree_path.unwrap(),
        _ => unreachable!(),
    };
    let marker = worktree_path.join("uncommitted_marker.txt");
    fs::write(&marker, "keep-me\n").unwrap();
    drop(events1);
    daemon1.stop().await;

    // Restart daemon
    let daemon2 = env.spawn_daemon(true);
    let mut events2 = subscribe(&env.endpoint).await;
    wait_for_event(&mut events2, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket } if ticket.id == ticket_id && ticket.detached
        )
    })
    .await;

    // Resume ticket
    let reply = send_request(
        &env.endpoint,
        ClientRequest::ResumeTicket {
            ticket_id: ticket_id.clone(),
        },
    )
    .await;
    assert_eq!(
        reply,
        ControlReply::Ok {
            ticket_id: Some(ticket_id.clone())
        }
    );

    wait_for_event(&mut events2, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 1 })
    })
    .await;
    let resumed_ev = wait_for_event(&mut events2, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id
                    && !ticket.detached
                    && matches!(ticket.lane, TicketLane::Working { .. })
        )
    })
    .await;
    if let ServerEvent::TicketUpdated { ticket } = resumed_ev {
        assert_eq!(ticket.title, "Resume happy path");
        assert_eq!(ticket.worktree_path.as_ref(), Some(&worktree_path));
    }
    assert_eq!(fs::read_to_string(&marker).unwrap(), "keep-me\n");

    // Attach viewport stream, resize, and send input
    let mut vp_endpoint = env.endpoint.clone();
    vp_endpoint.push(".viewport");
    let mut vp = connect(&vp_endpoint).await;
    vp.write_all(format!("{ticket_id}\n").as_bytes())
        .await
        .unwrap();
    vp.flush().await.unwrap();

    // Read viewport frames until we see RESUMED_READY
    let codec = ViewportCodec::default();
    timeout(DEADLINE, async {
        let mut payload = Vec::new();
        loop {
            let mut prefix = [0u8; ViewportCodec::PREFIX_LEN];
            vp.read_exact(&mut prefix).await.unwrap();
            let header = codec.decode_header(prefix).unwrap();
            payload.resize(header.payload_len, 0);
            vp.read_exact(&mut payload).await.unwrap();
            let snap = codec.decode_payload(header, &payload).unwrap();
            let text: String = snap
                .rows
                .iter()
                .flat_map(|row| row.iter().map(|run| run.text.as_str()))
                .collect();
            if text.contains("RESUMED_READY") {
                break;
            }
        }
    })
    .await
    .unwrap();

    let resize_reply = send_request(
        &env.endpoint,
        ClientRequest::PtyResize {
            ticket_id: ticket_id.clone(),
            rows: 30,
            cols: 100,
        },
    )
    .await;
    assert_eq!(resize_reply, ControlReply::Ok { ticket_id: None });

    let input_reply = send_request(
        &env.endpoint,
        ClientRequest::PtyInputBytes {
            ticket_id: ticket_id.clone(),
            raw_bytes: b"WRITE:hello-from-resume\n".to_vec(),
        },
    )
    .await;
    assert_eq!(input_reply, ControlReply::Ok { ticket_id: None });

    // Wait for child to write file and exit, detaching ticket and dropping count to 0
    wait_for_event(&mut events2, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket } if ticket.id == ticket_id && ticket.detached
        )
    })
    .await;
    wait_for_event(&mut events2, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 0 })
    })
    .await;
    assert_eq!(
        fs::read_to_string(worktree_path.join("resumed_input.txt")).unwrap(),
        "hello-from-resume"
    );

    drop(vp);
    drop(events2);
    daemon2.stop().await;
}

#[tokio::test]
async fn tc_116_06_rejects_live_session_with_busy() {
    let env = HarnessRepo::new("afm116-06-", "resume_pty_stay_open_fixture", 2);
    let daemon = env.spawn_daemon(true);
    let mut events = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Live busy").await;
    wait_for_event(&mut events, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 1 })
    })
    .await;

    let reply = send_request(
        &env.endpoint,
        ClientRequest::ResumeTicket {
            ticket_id: ticket_id.clone(),
        },
    )
    .await;
    assert_eq!(
        reply,
        ControlReply::Error {
            code: RequestError::Busy
        }
    );

    drop(events);
    daemon.stop().await;
}

#[tokio::test]
async fn tc_116_07_rejects_unknown_invalid_merged_unverified_and_no_project() {
    let env = HarnessRepo::new("afm116-07-", "resume_pty_exit_immediately_fixture", 2);
    let daemon = env.spawn_daemon(true);
    let mut events = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Seed ticket").await;
    wait_for_event(&mut events, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket } if ticket.id == ticket_id && ticket.detached
        )
    })
    .await;
    drop(events);

    // Unknown ticket
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: "T-999999".into()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    // Malformed IDs
    for bad in ["", "../escape", "bad/id"] {
        assert_eq!(
            send_request(
                &env.endpoint,
                ClientRequest::ResumeTicket {
                    ticket_id: bad.into()
                }
            )
            .await,
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
    }

    daemon.stop().await;

    // Seed Merged and teardown_unverified states in state.json
    let state_file = env.state.join("state.json");
    let mut raw: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    let mut merged_record = raw["tickets"][&ticket_id].clone();
    merged_record["ticket"]["id"] = serde_json::json!("T-901");
    merged_record["ticket"]["lane"] = serde_json::json!({ "type": "Merged" });
    raw["tickets"]["T-901"] = merged_record;

    let mut unverified_record = raw["tickets"][&ticket_id].clone();
    unverified_record["ticket"]["id"] = serde_json::json!("T-902");
    unverified_record["teardown_unverified"] = serde_json::json!(true);
    raw["tickets"]["T-902"] = unverified_record;
    fs::write(&state_file, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

    // Boot without active project first
    let daemon_no_proj = env.spawn_daemon(false);
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::UnsupportedRequest
        }
    );
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: "T-901".into()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: "T-902".into()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    daemon_no_proj.stop().await;
}

#[tokio::test]
async fn tc_116_08_ownership_path_missing_branch_tamper_and_spaces() {
    // 1. Path with spaces succeeds when valid
    let env = HarnessRepo::new("afm116 spaces ", "resume_pty_exit_immediately_fixture", 2);
    let daemon1 = env.spawn_daemon(true);
    let mut events1 = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Spaces test").await;
    let created = wait_for_event(&mut events1, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id && ticket.detached && ticket.worktree_path.is_some()
        )
    })
    .await;
    let worktree_path = match created {
        ServerEvent::TicketUpdated { ticket } => ticket.worktree_path.unwrap(),
        _ => unreachable!(),
    };
    drop(events1);
    daemon1.stop().await;

    let daemon2 = env.spawn_daemon(true);
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Ok {
            ticket_id: Some(ticket_id.clone())
        }
    );
    // Wait for exit so it detaches again
    let mut events2 = subscribe(&env.endpoint).await;
    wait_for_event(&mut events2, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 0 })
    })
    .await;
    drop(events2);

    // 2. Foreign branch checkout -> InvalidRequest
    {
        let wt_repo = Repository::open(&worktree_path).unwrap();
        let head_commit = wt_repo.head().unwrap().peel_to_commit().unwrap();
        wt_repo
            .branch("foreign-branch", &head_commit, true)
            .unwrap();
        wt_repo.set_head("refs/heads/foreign-branch").unwrap();
    }
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );

    // Restore branch, then tamper ownership receipt -> InvalidRequest
    {
        let wt_repo = Repository::open(&worktree_path).unwrap();
        let branch_ref = format!(
            "refs/heads/{}",
            wt_repo
                .branches(Some(git2::BranchType::Local))
                .unwrap()
                .filter_map(Result::ok)
                .map(|(b, _)| b.name().unwrap().unwrap().to_owned())
                .find(|name| name.starts_with("fleet/"))
                .unwrap()
        );
        wt_repo.set_head(&branch_ref).unwrap();
    }
    let primary = env.checkout.canonicalize().unwrap();
    let admin = primary.join(".git/worktrees").join(&ticket_id);
    let receipt_path = admin.join("fleet-ownership.json");
    let orig_receipt = fs::read(&receipt_path).unwrap();
    fs::write(&receipt_path, b"{\"version\":999}").unwrap();
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    fs::write(&receipt_path, orig_receipt).unwrap();

    // 3. Missing worktree directory -> InvalidRequest
    let backup = worktree_path.with_extension("bak");
    fs::rename(&worktree_path, &backup).unwrap();
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );

    // 4. Unix symlinked worktree -> InvalidRequest
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&backup, &worktree_path).unwrap();
        assert_eq!(
            send_request(
                &env.endpoint,
                ClientRequest::ResumeTicket {
                    ticket_id: ticket_id.clone()
                }
            )
            .await,
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
    }

    daemon2.stop().await;
}

#[tokio::test]
async fn tc_116_09_rejects_unavailable_harness_and_respects_max_workers() {
    // Part A: HarnessUnavailable
    let env = HarnessRepo::new("afm116-09a-", "resume_pty_exit_immediately_fixture", 1);
    let daemon1 = env.spawn_daemon(true);
    let mut events1 = subscribe(&env.endpoint).await;
    let ticket_id = env.create_ticket("Harness missing").await;
    let created = wait_for_event(&mut events1, |e| {
        matches!(
            e,
            ServerEvent::TicketUpdated { ticket }
                if ticket.id == ticket_id && ticket.detached && ticket.worktree_path.is_some()
        )
    })
    .await;
    let worktree_path = match created {
        ServerEvent::TicketUpdated { ticket } => ticket.worktree_path.unwrap(),
        _ => unreachable!(),
    };
    drop(events1);
    daemon1.stop().await;

    // Point harness binary to a missing executable inside the worktree
    fs::write(
        worktree_path.join(".fleet/harnesses.toml"),
        "[harnesses.codex]\nbinary = '/nonexistent/fleet-missing-harness-bin'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
    )
    .unwrap();

    let daemon2 = env.spawn_daemon(true);
    assert_eq!(
        send_request(
            &env.endpoint,
            ClientRequest::ResumeTicket {
                ticket_id: ticket_id.clone()
            }
        )
        .await,
        ControlReply::Error {
            code: RequestError::HarnessUnavailable
        }
    );
    daemon2.stop().await;

    // Part B: max_concurrent_workers = 1 -> Busy when another ticket is live
    let env_b = HarnessRepo::new("afm116-09b-", "resume_pty_stay_open_fixture", 1);
    let daemon_b1 = env_b.spawn_daemon(true);
    let mut events_b1 = subscribe(&env_b.endpoint).await;
    let t1 = env_b.create_ticket("First").await;
    wait_for_event(&mut events_b1, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 1 })
    })
    .await;
    drop(events_b1);
    daemon_b1.stop().await;

    let daemon_b2 = env_b.spawn_daemon(true);
    let mut events_b2 = subscribe(&env_b.endpoint).await;
    let _t2 = env_b.create_ticket("Second live").await;
    wait_for_event(&mut events_b2, |e| {
        matches!(e, ServerEvent::ActiveWorktreeCount { count: 1 })
    })
    .await;
    assert_eq!(
        send_request(
            &env_b.endpoint,
            ClientRequest::ResumeTicket { ticket_id: t1 }
        )
        .await,
        ControlReply::Error {
            code: RequestError::Busy
        }
    );
    drop(events_b2);
    daemon_b2.stop().await;
}
