#![cfg(any(unix, windows))]

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, DiffFile, RequestError, TaskTicket, TicketDiff,
    TicketLane, TicketTelemetry,
};
use daemon::{
    admission::TrustedProject,
    diff_watcher::Registration,
    local_ipc::{EventPublisher, IpcServer, viewport::ViewportRegistry},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
    ticket_session::hooks::install_for_harness,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

const LATENCY_BUDGET: Duration = Duration::from_millis(30);

fn git(dir: &Path, args: &[&str]) {
    let result = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-qb", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "user.email", "fixture@example.invalid"]);
    git(dir, &["config", "user.name", "Fixture"]);
    fs::write(dir.join("README.md"), "hello\nworld\n").unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn one() -> u8 { 1 }\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "initial"]);
}

fn endpoint_in(dir: &Path) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sock_dir = dir.join("ipc");
        fs::create_dir_all(&sock_dir).unwrap();
        fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700)).unwrap();
        sock_dir.join("control.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        format!(
            r"\\.\pipe\afm38-{}-{}",
            std::process::id(),
            dir.file_name().unwrap().to_string_lossy()
        )
        .into()
    }
}

#[cfg(unix)]
async fn connect(endpoint: &OsStr) -> Client {
    Client::connect(endpoint).await.unwrap()
}

#[cfg(windows)]
async fn connect(endpoint: &OsStr) -> Client {
    use tokio::net::windows::named_pipe::ClientOptions;
    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(client) => return client,
            Err(err) if err.raw_os_error() == Some(231) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(err) => panic!("failed to connect to pipe: {err}"),
        }
    }
}

async fn send_once(endpoint: &OsStr, request: ClientRequest) -> (ControlReply, Duration) {
    let start = Instant::now();
    let mut stream = connect(endpoint).await;
    let mut json = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
    json.push(b'\n');
    stream.write_all(&json).await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF waiting for reply");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value.get("response").is_none() {
            continue;
        }
        let reply: ControlMessage<ControlReply> = serde_json::from_value(value).unwrap();
        assert_eq!(reply.protocol_version, core_protocol::PROTOCOL_VERSION);
        return (reply.payload, start.elapsed());
    }
}

async fn send_timed(endpoint: &OsStr, request: ClientRequest) -> (ControlReply, Duration) {
    send_once(endpoint, request).await
}

struct TestDaemon {
    endpoint: OsString,
    events: EventPublisher,
    stop_tx: oneshot::Sender<()>,
    server_task: JoinHandle<()>,
    dispatch_task: JoinHandle<()>,
}

impl TestDaemon {
    fn start(dir: &Path, trusted: Option<TrustedProject>) -> Self {
        let endpoint = endpoint_in(dir);
        let state_dir = dir.join("state");
        let worktree_root = dir.join("worktrees");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&worktree_root).unwrap();

        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let projects = ProjectState::initialize(&state_dir, trusted, &events).unwrap();
        let (req_tx, req_rx) = mpsc::channel(32);
        let (stop_tx, stop_rx) = oneshot::channel();
        let (disp_stop_tx, disp_stop_rx) = oneshot::channel();

        let server_task = tokio::spawn(async move {
            let _ = server
                .run_with_requests(
                    async {
                        let _ = stop_rx.await;
                    },
                    Some(req_tx),
                )
                .await;
            let _ = disp_stop_tx.send(());
        });

        let config = DispatchConfig {
            projects,
            worktree_root,
            ipc_endpoint: endpoint.clone(),
        };
        let dispatch_events = events.clone();
        let dispatch_task = tokio::spawn(async move {
            let _ = session_dispatch::run(
                None,
                config,
                ViewportRegistry::default(),
                req_rx,
                dispatch_events,
                async {
                    let _ = disp_stop_rx.await;
                },
            )
            .await;
        });

        Self {
            endpoint,
            events,
            stop_tx,
            server_task,
            dispatch_task,
        }
    }

    async fn warmup(&self) {
        // Ensure the newly spawned server & dispatcher tasks are scheduled before timing.
        let _ = send_once(&self.endpoint, ClientRequest::ListHarnesses).await;
    }

    async fn shutdown(self) {
        let _ = self.stop_tx.send(());
        let _ = self.server_task.await;
        let _ = self.dispatch_task.await;
    }
}

fn sample_ticket(id: &str, branch: &str, worktree_path: Option<PathBuf>) -> TaskTicket {
    TaskTicket {
        id: id.into(),
        parent_id: None,
        title: format!("Ticket {id}"),
        harness_id: "codex".into(),
        branch_name: branch.into(),
        worktree_path,
        detached: false,
        lane: TicketLane::Working {
            activity_summary: Some("running".into()),
        },
        diff: TicketDiff {
            added: 0,
            removed: 0,
            files_changed: 0,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.0,
            cache_hit_ratio: 0.0,
        },
    }
}

#[tokio::test]
async fn tc_38_02_list_harnesses_uses_cached_project_state_under_30ms() {
    let dir = TempDir::new().unwrap();
    let daemon = TestDaemon::start(dir.path(), None);
    daemon.warmup().await;

    let (reply, elapsed) = send_timed(&daemon.endpoint, ClientRequest::ListHarnesses).await;
    eprintln!("[latency] list-harnesses (no project): {elapsed:?}");
    assert!(elapsed < LATENCY_BUDGET, "unselected took {elapsed:?}");
    assert_eq!(
        reply,
        ControlReply::Harnesses {
            project: None,
            harnesses: BTreeMap::new(),
        }
    );
    daemon.shutdown().await;

    let dir2 = TempDir::new().unwrap();
    let repo = dir2.path().join("repo");
    init_git_repo(&repo);
    // Add an un-executable/missing harness override; live auth_probe would be slow if invoked.
    fs::create_dir_all(repo.join(".fleet")).unwrap();
    fs::write(
        repo.join(".fleet/harnesses.toml"),
        "[codex]\nbinary = \"nonexistent-codex-binary-afm38\"\n",
    )
    .unwrap();
    let trusted = TrustedProject::new(&repo).unwrap();
    let daemon2 = TestDaemon::start(dir2.path(), Some(trusted));
    daemon2.warmup().await;

    let (reply, elapsed) = send_timed(&daemon2.endpoint, ClientRequest::ListHarnesses).await;
    eprintln!("[latency] list-harnesses (active project): {elapsed:?}");
    assert!(elapsed < LATENCY_BUDGET, "active project took {elapsed:?}");
    match reply {
        ControlReply::Harnesses { project, harnesses } => {
            assert_eq!(
                project.as_deref(),
                Some(repo.canonicalize().unwrap().to_string_lossy().as_ref())
            );
            assert!(harnesses.contains_key("codex"));
        }
        other => panic!("expected Harnesses reply, got {other:?}"),
    }
    daemon2.shutdown().await;
}

#[tokio::test]
async fn tc_38_03_status_returns_sorted_snapshots_and_single_ticket_under_30ms() {
    let dir = TempDir::new().unwrap();
    let daemon = TestDaemon::start(dir.path(), None);
    daemon.warmup().await;

    let wt = dir.path().join("wt-10");
    fs::create_dir_all(&wt).unwrap();
    daemon.events.register_ticket_workspace("T-10", wt.clone());
    daemon
        .events
        .publish_current_ticket(sample_ticket("T-20", "agent/t-20", None))
        .unwrap();
    daemon
        .events
        .publish_current_ticket(sample_ticket("T-10", "agent/t-10", Some(wt)))
        .unwrap();

    let (reply, elapsed) = send_timed(
        &daemon.endpoint,
        ClientRequest::GetStatus { ticket_id: None },
    )
    .await;
    eprintln!("[latency] status (all): {elapsed:?}");
    assert!(elapsed < LATENCY_BUDGET, "status all took {elapsed:?}");
    match reply {
        ControlReply::Status {
            project,
            active_worktree_count,
            tickets,
        } => {
            assert!(project.is_none());
            assert_eq!(active_worktree_count, 1);
            let ids: Vec<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(ids, vec!["T-10", "T-20"]);
        }
        other => panic!("expected Status reply, got {other:?}"),
    }

    let (reply, elapsed) = send_timed(
        &daemon.endpoint,
        ClientRequest::GetStatus {
            ticket_id: Some("T-10".into()),
        },
    )
    .await;
    assert!(elapsed < LATENCY_BUDGET, "status single took {elapsed:?}");
    match reply {
        ControlReply::Status { tickets, .. } => {
            assert_eq!(tickets.len(), 1);
            assert_eq!(tickets[0].id, "T-10");
        }
        other => panic!("expected Status reply, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn tc_38_04_inspect_diff_scans_worktree_freshly_under_30ms() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("repo");
    init_git_repo(&repo);
    let worktree = dir.path().join("wt-104");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "agent/t-104",
            worktree.to_str().unwrap(),
            "main",
        ],
    );

    let trusted = TrustedProject::new(&repo).unwrap();
    let daemon = TestDaemon::start(dir.path(), Some(trusted));

    daemon
        .events
        .register_ticket_workspace("T-104", worktree.clone());
    daemon
        .events
        .publish_current_ticket(sample_ticket(
            "T-104",
            "agent/t-104",
            Some(worktree.clone()),
        ))
        .unwrap();
    daemon
        .events
        .publish_current_ticket(sample_ticket("T-NOWT", "agent/t-nowt", None))
        .unwrap();

    // Modify a tracked file and add a new untracked file, then immediately inspect-diff (no 300ms wait).
    fs::write(worktree.join("README.md"), "hello\nupdated\nextra\n").unwrap();
    fs::write(worktree.join("src/new.rs"), "pub fn two() -> u8 { 2 }\n").unwrap();

    let (reply, elapsed) = send_timed(
        &daemon.endpoint,
        ClientRequest::InspectDiff {
            ticket_id: "T-104".into(),
        },
    )
    .await;
    eprintln!("[latency] inspect-diff (live worktree): {elapsed:?}");
    assert!(elapsed < LATENCY_BUDGET, "inspect-diff took {elapsed:?}");
    match reply {
        ControlReply::Diff {
            ticket_id,
            diff,
            files,
        } => {
            assert_eq!(ticket_id, "T-104");
            assert_eq!(diff.files_changed, files.len() as u64);
            assert_eq!(
                diff.added,
                files.iter().map(|f| f.added).sum::<u64>(),
                "added mismatch"
            );
            assert_eq!(
                diff.removed,
                files.iter().map(|f| f.removed).sum::<u64>(),
                "removed mismatch"
            );
            assert_eq!(
                files,
                vec![
                    DiffFile {
                        path: "README.md".into(),
                        added: 2,
                        removed: 1,
                    },
                    DiffFile {
                        path: "src/new.rs".into(),
                        added: 1,
                        removed: 0,
                    },
                ]
            );
        }
        other => panic!("expected Diff reply, got {other:?}"),
    }

    // Known ticket with no provisioned worktree returns stored diff + empty files.
    let (reply, elapsed) = send_timed(
        &daemon.endpoint,
        ClientRequest::InspectDiff {
            ticket_id: "T-NOWT".into(),
        },
    )
    .await;
    assert!(
        elapsed < LATENCY_BUDGET,
        "no-worktree diff took {elapsed:?}"
    );
    assert_eq!(
        reply,
        ControlReply::Diff {
            ticket_id: "T-NOWT".into(),
            diff: TicketDiff {
                added: 0,
                removed: 0,
                files_changed: 0,
            },
            files: Vec::new(),
        }
    );

    // Managed-hook-only file is excluded by scan_detailed when ManagedHookFilter is attached.
    let guard = install_for_harness("codex", &worktree, "T-104").unwrap();
    let reg = Registration {
        ticket_id: "T-104".into(),
        primary_repo: repo.canonicalize().unwrap(),
        worktree: worktree.canonicalize().unwrap(),
        branch: "agent/t-104".into(),
        base_branch: "main".into(),
        managed_hook: guard.as_ref().map(|g| g.diff_filter()),
    };
    let details = reg.scan_detailed().unwrap();
    assert_eq!(details.stats.files_changed, 2);
    assert!(
        !details.files.iter().any(|f| f.path.contains("hooks.json")),
        "managed hook should be excluded: {:?}",
        details.files
    );
    drop(guard);

    daemon.shutdown().await;
}

#[tokio::test]
async fn tc_38_05_read_command_error_paths_under_30ms() {
    let dir = TempDir::new().unwrap();
    let daemon = TestDaemon::start(dir.path(), None);
    daemon.warmup().await;

    for (request, expected) in [
        (
            ClientRequest::GetStatus {
                ticket_id: Some("T-MISSING".into()),
            },
            RequestError::NotFound,
        ),
        (
            ClientRequest::InspectDiff {
                ticket_id: "T-MISSING".into(),
            },
            RequestError::NotFound,
        ),
        (
            ClientRequest::GetStatus {
                ticket_id: Some("".into()),
            },
            RequestError::InvalidRequest,
        ),
        (
            ClientRequest::InspectDiff {
                ticket_id: "bad\nid".into(),
            },
            RequestError::InvalidRequest,
        ),
    ] {
        let (reply, elapsed) = send_timed(&daemon.endpoint, request).await;
        assert!(elapsed < LATENCY_BUDGET, "error path took {elapsed:?}");
        assert_eq!(reply, ControlReply::Error { code: expected });
    }

    daemon.shutdown().await;
}
