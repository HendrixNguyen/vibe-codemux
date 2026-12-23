use std::{ffi::OsStr, path::Path, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream as TestClient;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as TestClient;

use tokio::{sync::oneshot, time::timeout};

use super::*;
use crate::local_ipc::IpcServer;

const DEADLINE: Duration = Duration::from_secs(10);

fn route(
    queue: &mpsc::Sender<RoutedRequest>,
    request: ClientRequest,
) -> oneshot::Receiver<ControlReply> {
    let (reply, response) = oneshot::channel();
    queue.try_send(RoutedRequest { request, reply }).unwrap();
    response
}

async fn reply(response: oneshot::Receiver<ControlReply>) -> ControlReply {
    timeout(DEADLINE, response).await.unwrap().unwrap()
}

#[test]
#[ignore = "PTY worker fixture"]
fn held_project_switch_worker() {
    std::thread::sleep(DEADLINE * 2);
}

fn private_endpoint(root: &Path) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
        root.join("ipc.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        format!(
            r"\\.\pipe\afm102-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy(),
        )
        .into()
    }
}

async fn connect(endpoint: &OsStr) -> BufReader<TestClient> {
    #[cfg(unix)]
    let client = TestClient::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let client = timeout(DEADLINE, async {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
                Ok(client) => break client,
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("could not open private pipe: {error}"),
            }
        }
    })
    .await
    .unwrap();
    BufReader::new(client)
}

async fn read_frame(client: &mut BufReader<TestClient>) -> Value {
    let mut line = String::new();
    assert_ne!(
        timeout(DEADLINE, client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    serde_json::from_str(&line).unwrap()
}

async fn send_command(endpoint: &OsStr, request: &Value) -> BufReader<TestClient> {
    let mut client = connect(endpoint).await;
    client
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    client
}

async fn find_frame(
    client: &mut BufReader<TestClient>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    timeout(DEADLINE, async {
        loop {
            let frame = read_frame(client).await;
            if predicate(&frame) {
                return frame;
            }
        }
    })
    .await
    .unwrap()
}

async fn request(endpoint: &OsStr, request: &Value) -> Value {
    let mut client = send_command(endpoint, request).await;
    find_frame(&mut client, |frame| frame.get("response").is_some()).await
}

async fn wait_for_client_count(events: &EventPublisher, expected: usize) {
    timeout(DEADLINE, async {
        while events.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn write_worker_config(workspace: &Path, harness: &str) {
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let binary = json!(std::env::current_exe().unwrap());
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!(
        "[harnesses.{harness}]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'session_dispatch::project_tests::held_project_switch_worker']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
    )).unwrap();
}

#[tokio::test]
async fn selection_reservation_survives_command_disconnect_and_publishes_once() {
    exercise_selection_barrier(false).await;
}

#[tokio::test]
async fn shutdown_joins_reserved_project_selection() {
    exercise_selection_barrier(true).await;
}

async fn exercise_selection_barrier(shutdown_before_release: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let endpoint = private_endpoint(root);
    let server = IpcServer::bind(&endpoint).unwrap();
    let events = server.publisher();
    let projects = ProjectState::initialize(root, None, &events).unwrap();
    let path = root.join("new");
    git2::Repository::init(&path).unwrap();
    let select = ClientRequest::SelectProject {
        path: path.to_str().unwrap().into(),
    };
    let workspace = root.join("running");
    write_worker_config(&workspace, "switch-test");
    let registry = ViewportRegistry::default();
    let session = TicketSession::start(
        &crate::ticket_session::SessionOptions {
            workspace,
            ticket: "T-live".into(),
            harness: "switch-test".into(),
        },
        registry.clone(),
        &endpoint,
    )
    .unwrap();
    let (queue, requests) = mpsc::channel(8);
    let (server_stop, server_stopped) = oneshot::channel();
    let server_task = tokio::spawn(server.run_with_requests(
        async {
            let _ = server_stopped.await;
        },
        Some(queue.clone()),
    ));
    let (entered, waiting) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let barrier = std::sync::Mutex::new(Some((entered, blocked)));
    let (stop, stopped) = oneshot::channel();
    let dispatcher = tokio::spawn(run_inner(
        Some(session),
        DispatchConfig {
            projects,
            worktree_root: root.join("worktrees"),
            ipc_endpoint: endpoint.clone(),
        },
        registry,
        requests,
        events.clone(),
        async {
            let _ = stopped.await;
        },
        DispatchHooks {
            selection: Some(Arc::new(move || {
                let (entered, blocked) = barrier.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                blocked.recv_timeout(DEADLINE).unwrap();
            })),
            ..DispatchHooks::default()
        },
    ));
    let mut early = connect(&endpoint).await;
    let initial = find_frame(&mut early, |frame| frame["event"] == "project_changed").await;
    assert_eq!(initial["revision"], 0);
    let original = send_command(
        &endpoint,
        &json!(core_protocol::ControlMessage::new(select.clone())),
    )
    .await;
    timeout(DEADLINE, waiting).await.unwrap().unwrap();
    let busy = ControlReply::Error {
        code: RequestError::Busy,
    };
    assert_eq!(reply(route(&queue, select)).await, busy);
    let create = ClientRequest::CreateTicket {
        title: "fixture".into(),
        harness_id: "fixture".into(),
        base_branch: "main".into(),
        prompt: "fixture".into(),
        mode: CreateTicketMode::Interactive,
        parent_id: None,
        client_request_key: Some("fresh".into()),
        expected_project_revision: Some(0),
    };
    assert_eq!(reply(route(&queue, create)).await, busy);
    assert_eq!(
        reply(route(
            &queue,
            ClientRequest::LookupCreateTicket {
                client_request_key: "fresh".into()
            }
        ))
        .await,
        ControlReply::Error {
            code: RequestError::NotFound
        },
    );
    assert_eq!(
        reply(route(
            &queue,
            ClientRequest::PtyResize {
                ticket_id: "T-live".into(),
                rows: 30,
                cols: 100
            }
        ))
        .await,
        ControlReply::Ok { ticket_id: None },
    );
    let recents = root.join("recent-projects.json");
    assert!(!recents.exists());
    drop(original);
    wait_for_client_count(&events, 1).await;
    if shutdown_before_release {
        stop.send(()).unwrap();
        timeout(DEADLINE, queue.closed()).await.unwrap();
        assert!(!dispatcher.is_finished());
        release.send(()).unwrap();
    } else {
        release.send(()).unwrap();
        let committed = find_frame(&mut early, |frame| frame["event"] == "project_changed").await;
        assert_eq!(
            committed["project"]["path"],
            json!(path.canonicalize().unwrap())
        );
        assert!(committed["revision"].as_u64().unwrap() > 0);
        let mut reconnected = connect(&endpoint).await;
        assert_eq!(
            find_frame(&mut reconnected, |frame| frame["event"]
                == "project_changed")
            .await,
            committed
        );
        // Drain any live frames and fail if the same selection is broadcast again.
        let duplicate = timeout(Duration::from_millis(100), async {
            loop {
                let frame = read_frame(&mut early).await;
                if frame["event"] == "project_changed" {
                    break;
                }
            }
        })
        .await;
        assert!(duplicate.is_err());
        stop.send(()).unwrap();
    }
    timeout(DEADLINE, dispatcher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server_stop.send(()).unwrap();
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(recents).unwrap()).unwrap();
    assert_eq!(
        saved["projects"],
        serde_json::json!([path.canonicalize().unwrap()])
    );
}

#[tokio::test]
async fn pending_receipt_survives_disconnect_over_native_ipc() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo_path = root.join("repo");
    write_worker_config(&repo_path, "fixture");
    let endpoint = private_endpoint(root);
    let repo = git2::Repository::init(&repo_path).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let server = IpcServer::bind(&endpoint).unwrap();
    let events = server.publisher();
    let projects = ProjectState::initialize(
        root,
        Some(crate::admission::TrustedProject::new(&repo_path).unwrap()),
        &events,
    )
    .unwrap();
    let (tx, rx) = mpsc::channel(8);
    let (server_stop, server_stopped) = oneshot::channel::<()>();
    let server_task = tokio::spawn(server.run_with_requests(
        async {
            let _ = server_stopped.await;
        },
        Some(tx),
    ));
    let (dispatcher_stop, dispatcher_stopped) = oneshot::channel::<()>();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let launches = Arc::new(AtomicUsize::new(0));
    let count = launches.clone();
    let hook = Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        entered_tx.send(()).unwrap();
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
    });
    let dispatcher = tokio::spawn(run_inner(
        None,
        DispatchConfig {
            projects,
            worktree_root: root.join("worktrees"),
            ipc_endpoint: endpoint.clone(),
        },
        ViewportRegistry::default(),
        rx,
        events.clone(),
        async {
            let _ = dispatcher_stopped.await;
        },
        DispatchHooks {
            admission: Some(hook),
            ..Default::default()
        },
    ));
    let create = serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"fixture","harness_id":"fixture","base_branch":"main","prompt":"secret","client_request_key":"key"});
    let first = send_command(&endpoint, &create).await;
    timeout(
        DEADLINE,
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    drop(first);
    wait_for_client_count(&events, 0).await;
    let select =
        serde_json::json!({"protocol_version":1,"request":"select_project","path":repo_path});
    assert_eq!(request(&endpoint, &select).await["code"], "busy");
    assert!(!root.join("recent-projects.json").exists());
    assert_eq!(request(&endpoint, &create).await["code"], "busy");
    let lookup = serde_json::json!({"protocol_version":1,"request":"lookup_create_ticket","client_request_key":"key"});
    assert_eq!(request(&endpoint, &lookup).await["code"], "busy");
    let mut mismatch = create.clone();
    mismatch["prompt"] = "different".into();
    assert_eq!(
        request(&endpoint, &mismatch).await["code"],
        "invalid_request"
    );
    release_tx.send(()).unwrap();
    let mut subscriber = connect(&endpoint).await;
    let event = find_frame(&mut subscriber, |frame| frame["event"] == "ticket_updated").await;
    let id = event["ticket"]["id"].as_str().unwrap();
    let reply = request(&endpoint, &create).await;
    assert_eq!(reply["response"], "ok");
    assert_eq!(reply["ticket_id"], id);
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert_eq!(repo.worktrees().unwrap().len(), 1);
    dispatcher_stop.send(()).unwrap();
    timeout(Duration::from_secs(5), dispatcher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server_stop.send(()).unwrap();
    timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
