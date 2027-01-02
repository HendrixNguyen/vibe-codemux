use std::{ffi::OsStr, path::Path, sync::Arc, time::Duration};

use core_protocol::ControlMessage;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream as TestClient;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as TestClient;

use tokio::{sync::oneshot, time::timeout};

use super::*;
use crate::{auth_probe::AuthProbe, local_ipc::IpcServer, vendor_profiles};

pub(super) const DEADLINE: Duration = Duration::from_secs(10);

pub(super) fn route(
    queue: &mpsc::Sender<RoutedRequest>,
    request: ClientRequest,
) -> oneshot::Receiver<ControlReply> {
    let (reply, response) = oneshot::channel();
    queue.try_send(RoutedRequest { request, reply }).unwrap();
    response
}

pub(super) async fn reply(response: oneshot::Receiver<ControlReply>) -> ControlReply {
    timeout(DEADLINE, response).await.unwrap().unwrap()
}

#[test]
#[ignore = "PTY worker fixture"]
fn held_project_switch_worker() {
    std::thread::sleep(DEADLINE * 2);
}

pub(super) fn private_endpoint(root: &Path) -> OsString {
    crate::ticket_session::parent_notice::test_endpoint(root)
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

async fn read_reply(client: &mut BufReader<TestClient>) -> Value {
    find_frame(client, |frame| frame.get("response").is_some()).await
}

async fn request(endpoint: &OsStr, request: &Value) -> Value {
    let mut client = send_command(endpoint, request).await;
    read_reply(&mut client).await
}

async fn read_project(client: &mut BufReader<TestClient>) -> Value {
    find_frame(client, |frame| frame["event"] == "project_changed").await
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

pub(super) fn harness_profile(
    id: &str,
    binary: &Path,
    interactive: &str,
    headless: &str,
) -> String {
    format!(
        "[harnesses.{id}]\nbinary = {}\ninteractive_args = {interactive}\nheadless_args = {headless}\nstrengths = []\ncost_tier = 'low'\n",
        json!(binary),
    )
}

pub(super) fn write_harness_fixtures(workspace: &Path, overrides: &[(&str, String)]) {
    let fleet = workspace.join(".fleet");
    std::fs::create_dir_all(&fleet).unwrap();
    let excluded: Vec<_> = overrides.iter().map(|(id, _)| *id).collect();
    let mut config = vendor_profiles::missing_vendor_profiles(&excluded);
    for (_, profile) in overrides {
        config.push_str(profile);
    }
    std::fs::write(fleet.join("harnesses.toml"), config).unwrap();
}

fn worker_profile(harness: &str) -> String {
    let binary = std::env::current_exe().unwrap();
    let args =
        "['--ignored', '--exact', 'session_dispatch::project_tests::held_project_switch_worker']";
    harness_profile(harness, &binary, args, "[]")
}

fn write_worker_config(workspace: &Path, harness: &str) {
    write_harness_fixtures(workspace, &[(harness, worker_profile(harness))]);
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
    write_harness_fixtures(&path, &[]);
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
    assert_eq!(
        reply(route(
            &queue,
            ClientRequest::RefreshHarnessAuth { harness_id: None }
        ))
        .await,
        busy
    );
    let create = ClientRequest::CreateTicket {
        title: "fixture".into(),
        harness_id: "fixture".into(),
        base_branch: "main".into(),
        prompt: "fixture".into(),
        mode: CreateTicketMode::Interactive,
        parent_id: None,
        client_request_key: Some("fresh".into()),
        expected_project_revision: Some(0),
        verify_cmd: None,
        goldfish_review: false,
        max_retries: None,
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

struct ProjectIpcFixture {
    endpoint: OsString,
    registry: ViewportRegistry,
    queue: mpsc::Sender<RoutedRequest>,
    dispatcher_stop: Option<oneshot::Sender<()>>,
    dispatcher: tokio::task::JoinHandle<io::Result<()>>,
    server_stop: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

impl ProjectIpcFixture {
    fn start(root: &Path, auth_probe: AuthProbe) -> Self {
        Self::start_with_hooks(root, auth_probe, DispatchHooks::default())
    }

    fn start_with_hooks(root: &Path, auth_probe: AuthProbe, hooks: DispatchHooks) -> Self {
        let endpoint = private_endpoint(root);
        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let mut projects = ProjectState::initialize(root, None, &events).unwrap();
        projects.auth_probe = auth_probe;
        let (queue, requests) = mpsc::channel(8);
        let (server_stop, server_stopped) = oneshot::channel();
        let server = tokio::spawn(server.run_with_requests(
            async {
                let _ = server_stopped.await;
            },
            Some(queue.clone()),
        ));
        let (stop, stopped) = oneshot::channel();
        let registry = ViewportRegistry::default();
        let dispatcher = tokio::spawn(run_inner(
            None,
            DispatchConfig {
                projects,
                worktree_root: root.join("worktrees"),
                ipc_endpoint: endpoint.clone(),
            },
            registry.clone(),
            requests,
            events,
            async {
                let _ = stopped.await;
            },
            hooks,
        ));
        Self {
            endpoint,
            registry,
            queue,
            dispatcher_stop: Some(stop),
            dispatcher,
            server_stop,
            server,
        }
    }

    async fn start_shutdown(&mut self) {
        self.dispatcher_stop.take().unwrap().send(()).unwrap();
        timeout(DEADLINE, self.queue.closed()).await.unwrap();
    }

    async fn finish(mut self) {
        if self.dispatcher_stop.is_some() {
            self.start_shutdown().await;
        }
        timeout(DEADLINE, self.dispatcher)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.server_stop.send(()).unwrap();
        timeout(DEADLINE, self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

fn seed_auth_project(repo: &Path) {
    use crate::auth_probe::tests::write_fake_cli;

    git2::Repository::init(repo).unwrap();
    let codex = write_fake_cli(
        repo,
        "codex fixture",
        "echo 'Not logged in' >&2; exit 1",
        "echo Not logged in >&2\nexit /b 1",
    );
    let opencode = write_fake_cli(repo, "opencode fixture", "", "");
    std::fs::remove_file(&opencode).unwrap();
    write_harness_fixtures(
        repo,
        &[
            (
                "codex",
                harness_profile("codex", &codex, "[]", "['{prompt}']"),
            ),
            (
                "opencode",
                harness_profile("opencode", &opencode, "[]", "['{prompt}']"),
            ),
        ],
    );
}

fn refresh_request(harness_id: Option<&str>) -> Value {
    json!(ControlMessage::new(ClientRequest::RefreshHarnessAuth {
        harness_id: harness_id.map(str::to_owned),
    }))
}

fn select_request(repo: &Path) -> Value {
    json!(ControlMessage::new(ClientRequest::SelectProject {
        path: repo.to_str().unwrap().into(),
    }))
}

struct HeldAuthProbe {
    started: PathBuf,
    release: PathBuf,
}

impl HeldAuthProbe {
    fn install(repo: &Path, secret: &str) -> Self {
        crate::auth_probe::tests::write_fake_cli(
            repo,
            "codex fixture",
            &format!(
                "touch refresh-started\nwhile [ ! -f refresh-release ]; do sleep 0.02; done\necho '{secret}' >&2"
            ),
            &format!(
                "type nul > refresh-started\n:wait\nif not exist refresh-release goto wait\necho {secret} >&2"
            ),
        );
        Self {
            started: repo.join("refresh-started"),
            release: repo.join("refresh-release"),
        }
    }

    async fn begin(&self, endpoint: &OsStr, harness_id: Option<&str>) -> BufReader<TestClient> {
        let pending = send_command(endpoint, &refresh_request(harness_id)).await;
        timeout(DEADLINE, async {
            while !self.started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        pending
    }

    fn release(&self) {
        std::fs::write(&self.release, "").unwrap();
    }

    fn reset(&self) {
        std::fs::remove_file(&self.release).unwrap();
        std::fs::remove_file(&self.started).unwrap();
    }
}

async fn assert_overlapping_requests_are_busy(endpoint: &OsStr, select: &Value, revision: u64) {
    let refresh = refresh_request(Some("codex"));
    let create = json!(ControlMessage::new(ClientRequest::CreateTicket {
        title: "Fixture".into(),
        harness_id: "codex".into(),
        base_branch: "main".into(),
        prompt: "Fixture".into(),
        mode: CreateTicketMode::Headless,
        parent_id: None,
        client_request_key: None,
        expected_project_revision: Some(revision),
        verify_cmd: None,
        goldfish_review: false,
        max_retries: None,
    }));
    let (refresh_busy, select_busy, create_busy) = tokio::join!(
        request(endpoint, &refresh),
        request(endpoint, select),
        request(endpoint, &create),
    );
    let busy = json!(ControlMessage::new(error_reply(RequestError::Busy)));
    for reply in [refresh_busy, select_busy, create_busy] {
        assert_eq!(reply, busy);
    }
}

#[tokio::test]
async fn refresh_harness_auth_over_native_ipc_publishes_scoped_updates_and_reserves_project() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("repo");
    seed_auth_project(&repo);
    let mut fixture = ProjectIpcFixture::start(
        root,
        AuthProbe {
            allow_fixture_paths: true,
            ..Default::default()
        },
    );
    let endpoint = fixture.endpoint.clone();
    let error = |code: RequestError| json!(ControlMessage::new(error_reply(code)));
    let ok = json!(ControlMessage::new(ControlReply::Ok { ticket_id: None }));
    let select = select_request(&repo);
    let mut subscriber = connect(&endpoint).await;
    assert_eq!(read_project(&mut subscriber).await["revision"], 0);
    assert_eq!(
        request(&endpoint, &refresh_request(None)).await,
        error(RequestError::UnsupportedRequest),
    );
    assert_eq!(request(&endpoint, &select).await, ok);
    let selected = read_project(&mut subscriber).await;
    let revision = selected["revision"].as_u64().unwrap();
    let selected_harnesses = &selected["project"]["harnesses"];
    assert_eq!(
        selected_harnesses["codex"]["auth_readiness"],
        "not_signed_in"
    );
    assert_eq!(
        selected_harnesses["opencode"]["auth_readiness"],
        "not_installed"
    );
    for invalid in ["", "missing", "codex\n", &"x".repeat(129)] {
        assert_eq!(
            request(&endpoint, &refresh_request(Some(invalid))).await,
            error(RequestError::InvalidRequest),
        );
    }

    let secret = "test-only-ghp_SYNTHETIC";
    let probe = HeldAuthProbe::install(&repo, secret);
    crate::auth_probe::tests::write_fake_cli(
        &repo,
        "opencode fixture",
        "echo '1 credential'",
        "echo 1 credential",
    );
    let mut pending = probe.begin(&endpoint, Some("codex")).await;
    assert_overlapping_requests_are_busy(&endpoint, &select, revision).await;
    probe.release();
    assert_eq!(read_reply(&mut pending).await, ok);
    let refreshed = read_project(&mut subscriber).await;
    assert_eq!(refreshed["revision"], revision + 1);
    let harnesses = &refreshed["project"]["harnesses"];
    assert_eq!(harnesses["codex"]["auth_readiness"], "ready");
    assert_eq!(harnesses["opencode"], selected_harnesses["opencode"]);
    assert!(!refreshed.to_string().contains(secret));

    probe.reset();
    let mut pending = probe.begin(&endpoint, None).await;
    fixture.start_shutdown().await;
    assert!(!fixture.dispatcher.is_finished());
    probe.release();
    assert_eq!(read_reply(&mut pending).await, ok);
    let refreshed = read_project(&mut subscriber).await;
    assert_eq!(refreshed["revision"], revision + 2);
    let opencode = &refreshed["project"]["harnesses"]["opencode"];
    assert_eq!(opencode["auth_readiness"], "ready");
    assert_eq!(opencode["available"], true);
    assert_eq!(refreshed["recent_projects"], selected["recent_projects"]);
    assert!(!refreshed.to_string().contains(secret));

    fixture.finish().await;
}

#[derive(Clone, Copy)]
enum DelayedProbeStage {
    SelectionResolution,
    RefreshResolution,
    RefreshLaunch,
}

#[tokio::test]
async fn initial_selection_lookup_shares_the_probe_deadline_and_leaves_ipc_responsive() {
    verify_auth_deadline(DelayedProbeStage::SelectionResolution).await;
}

#[tokio::test]
async fn delayed_refresh_resolution_leaves_ipc_responsive() {
    verify_auth_deadline(DelayedProbeStage::RefreshResolution).await;
}

#[tokio::test]
async fn delayed_refresh_launch_leaves_ipc_responsive() {
    verify_auth_deadline(DelayedProbeStage::RefreshLaunch).await;
}

#[derive(Clone, Copy)]
enum PendingStartAction {
    Commit,
    Disconnect,
    Shutdown,
}

#[tokio::test]
async fn delayed_auth_start_leaves_ipc_responsive_and_reserves_the_slot() {
    exercise_pending_auth_start(PendingStartAction::Commit).await;
}

#[tokio::test]
async fn disconnect_during_auth_start_cleans_up_and_preserves_the_sequence() {
    exercise_pending_auth_start(PendingStartAction::Disconnect).await;
}

#[tokio::test]
async fn shutdown_cleans_up_a_pending_auth_start() {
    exercise_pending_auth_start(PendingStartAction::Shutdown).await;
}

async fn exercise_pending_auth_start(action: PendingStartAction) {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    seed_auth_project(&repo);
    let cli = crate::auth_probe::tests::write_fake_cli(
        &repo,
        "codex fixture",
        "if [ \"$2\" = status ]; then exit 1; fi\nprintf '%s\\n' \"$PWD\" > \"${0%/*}/auth-cwd\"\nread -r input",
        "if \"%2\"==\"status\" exit /b 1\ncd > \"%~dp0auth-cwd\"\nset /p \"input=\"",
    );
    let marker = cli.with_file_name("auth-cwd");
    let (entered, waiting) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let barrier = std::sync::Mutex::new(Some((entered, blocked)));
    let mut fixture = ProjectIpcFixture::start_with_hooks(
        temp.path(),
        AuthProbe {
            allow_fixture_paths: true,
            ..Default::default()
        },
        DispatchHooks {
            after_auth_spawn: Some(Arc::new(move || {
                let barrier = barrier.lock().unwrap().take();
                if let Some((entered, blocked)) = barrier {
                    let _ = entered.send(());
                    let _ = blocked.recv_timeout(DEADLINE);
                }
            })),
            ..DispatchHooks::default()
        },
    );
    let endpoint = fixture.endpoint.clone();
    let select = select_request(&repo);
    assert_eq!(request(&endpoint, &select).await["response"], "ok");
    let start = || ClientRequest::StartAuthSession {
        harness_id: "codex".into(),
    };
    let start_wire = json!(ControlMessage::new(start()));
    // Use the reply receiver directly to make the disconnect observable before releasing startup.
    let pending = route(&fixture.queue, start());
    timeout(DEADLINE, waiting).await.unwrap().unwrap();
    let cwd = timeout(DEADLINE, async {
        loop {
            if let Ok(path) = std::fs::read_to_string(&marker) {
                let path = PathBuf::from(path.trim());
                if path.is_absolute() && path.is_dir() {
                    break path;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let lookup = json!(ControlMessage::new(ClientRequest::LookupCreateTicket {
        client_request_key: "unrelated".into(),
    }));
    let response = timeout(Duration::from_secs(1), request(&endpoint, &lookup))
        .await
        .unwrap();
    assert_eq!(response["code"], "not_found");
    assert_eq!(request(&endpoint, &start_wire).await["code"], "busy");
    assert_eq!(request(&endpoint, &select).await["code"], "busy");
    assert_eq!(
        fixture
            .registry
            .register("auth:1", 24, 80)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::AlreadyExists,
    );

    match action {
        PendingStartAction::Commit => {
            release.send(()).unwrap();
            let ControlReply::AuthSessionStarted { session } = reply(pending).await else {
                panic!("auth start did not commit");
            };
            assert_eq!(session.session_id, "auth:1");
            assert_eq!(
                reply(route(
                    &fixture.queue,
                    ClientRequest::StopAuthSession {
                        session_id: session.session_id,
                    }
                ))
                .await,
                ControlReply::Ok { ticket_id: None }
            );
        }
        PendingStartAction::Disconnect => {
            drop(pending);
            release.send(()).unwrap();
            let started = timeout(DEADLINE, async {
                loop {
                    let response = request(&endpoint, &start_wire).await;
                    if response["code"] != "busy" {
                        break response;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(started["response"], "auth_session_started");
            assert_eq!(started["session"]["session_id"], "auth:1");
            assert!(!cwd.exists());
        }
        PendingStartAction::Shutdown => {
            fixture.start_shutdown().await;
            assert!(!fixture.dispatcher.is_finished());
            release.send(()).unwrap();
            assert_eq!(reply(pending).await, error_reply(RequestError::SessionIo));
        }
    }
    let registry = fixture.registry.clone();
    fixture.finish().await;
    assert!(!cwd.exists());
    let viewport = registry.register("auth:1", 24, 80).unwrap();
    assert!(registry.retire("auth:1", &viewport).unwrap());
}

async fn verify_auth_deadline(stage: DelayedProbeStage) {
    let (release, blocked) = std::sync::mpsc::channel();
    let (finished, shutdown) = oneshot::channel();
    let daemon = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(exercise_auth_deadline(stage, blocked));
        drop(runtime);
        finished.send(()).unwrap();
    });
    // Keep the OS worker blocked through both dispatcher and Tokio runtime shutdown.
    let shutdown = timeout(DEADLINE, shutdown).await;
    let released = release.send(());
    assert!(
        shutdown.is_ok(),
        "probe worker blocked daemon runtime shutdown"
    );
    daemon.join().unwrap();
    shutdown.unwrap().unwrap();
    released.expect("daemon shut down while the probe worker was blocked");
}

async fn exercise_auth_deadline(stage: DelayedProbeStage, blocked: std::sync::mpsc::Receiver<()>) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    seed_auth_project(&repo);
    let (entered, waiting) = oneshot::channel();
    let barrier = std::sync::Mutex::new(Some((entered, blocked)));
    let initial_selection = matches!(stage, DelayedProbeStage::SelectionResolution);
    let armed = Arc::new(AtomicBool::new(initial_selection));
    let pause = {
        let armed = armed.clone();
        Arc::new(move || {
            if armed.swap(false, Ordering::SeqCst) {
                let (entered, blocked) = barrier.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                let _ = blocked.recv();
            }
        })
    };
    let mut auth_probe = AuthProbe {
        allow_fixture_paths: true,
        timeout: Some(Duration::from_millis(200)),
        ..AuthProbe::default()
    };
    match stage {
        DelayedProbeStage::SelectionResolution | DelayedProbeStage::RefreshResolution => {
            auth_probe.before_resolve = Some(Arc::new(move |id| {
                if id == "codex" {
                    pause();
                }
            }));
        }
        DelayedProbeStage::RefreshLaunch => auth_probe.after_launch = Some(pause),
    }
    let fixture = ProjectIpcFixture::start(temp.path(), auth_probe);
    let endpoint = &fixture.endpoint;
    let mut subscriber = connect(endpoint).await;
    assert_eq!(read_project(&mut subscriber).await["revision"], 0);
    let select = select_request(&repo);
    let ok = json!(ControlMessage::new(ControlReply::Ok { ticket_id: None }));
    let command = if initial_selection {
        select
    } else {
        assert_eq!(request(endpoint, &select).await, ok);
        let snapshot = read_project(&mut subscriber).await;
        assert_eq!(
            snapshot["project"]["harnesses"]["codex"]["auth_readiness"],
            "not_signed_in"
        );
        armed.store(true, Ordering::SeqCst);
        refresh_request(Some("codex"))
    };

    let mut pending = send_command(endpoint, &command).await;
    timeout(DEADLINE, waiting).await.unwrap().unwrap();
    let lookup = json!(ControlMessage::new(ClientRequest::LookupCreateTicket {
        client_request_key: "unrelated".into(),
    }));
    let response = timeout(Duration::from_secs(1), request(endpoint, &lookup))
        .await
        .unwrap();
    assert_eq!(response["code"], "not_found");
    assert_eq!(read_reply(&mut pending).await, ok,);
    let snapshot = read_project(&mut subscriber).await;
    let codex = &snapshot["project"]["harnesses"]["codex"];
    assert_eq!(codex["available"], !initial_selection);
    assert!(codex.get("auth_readiness").is_none());
    fixture.finish().await;
}

pub(super) fn commit_worker_repo(repo_path: &Path) -> git2::Repository {
    let repo = git2::Repository::init(repo_path).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    drop(tree);
    repo
}

#[tokio::test]
async fn pending_receipt_survives_disconnect_over_native_ipc() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo_path = root.join("repo");
    write_worker_config(&repo_path, "fixture");
    let endpoint = private_endpoint(root);
    let repo = commit_worker_repo(&repo_path);
    let server = IpcServer::bind(&endpoint).unwrap();
    let events = server.publisher();
    let mut projects = ProjectState::initialize(
        root,
        Some(crate::admission::TrustedProject::new(&repo_path).unwrap()),
        &events,
    )
    .unwrap();
    let (probe_entered, probe_waiting) = oneshot::channel();
    let (release_probe, blocked_probe) = std::sync::mpsc::channel();
    let probe_barrier = std::sync::Mutex::new(Some((probe_entered, blocked_probe)));
    projects.auth_probe = AuthProbe {
        timeout: Some(DEADLINE),
        before_resolve: Some(Arc::new(move |_| {
            let (entered, blocked) = probe_barrier.lock().unwrap().take().unwrap();
            entered.send(()).unwrap();
            let _ = blocked.recv();
        })),
        ..AuthProbe::default()
    };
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
    let refresh = serde_json::json!({"protocol_version":1,"request":"refresh_harness_auth"});
    assert_eq!(request(&endpoint, &refresh).await["code"], "busy");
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

    let mut refresh = send_command(&endpoint, &refresh_request(Some("codex"))).await;
    timeout(DEADLINE, probe_waiting).await.unwrap().unwrap();
    assert_receipt_reconciliation_during_refresh(&endpoint, &create, &reply).await;
    release_probe.send(()).unwrap();
    assert_eq!(read_reply(&mut refresh).await["response"], "ok");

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

async fn assert_receipt_reconciliation_during_refresh(
    endpoint: &OsStr,
    original: &Value,
    cached_reply: &Value,
) {
    assert_eq!(&request(endpoint, original).await, cached_reply);

    let mut retry = original.clone();
    retry["prompt"] = "different".into();
    assert_eq!(request(endpoint, &retry).await["code"], "invalid_request");

    retry["client_request_key"] = "invalid key".into();
    assert_eq!(request(endpoint, &retry).await["code"], "invalid_request");

    retry["client_request_key"] = "fresh".into();
    assert_eq!(request(endpoint, &retry).await["code"], "busy");
    retry.as_object_mut().unwrap().remove("client_request_key");
    assert_eq!(request(endpoint, &retry).await["code"], "busy");
}

#[tokio::test]
async fn tc_111_07_failed_reap_blocks_cleanup_retries() {
    check_active_removal_failure(true).await;
}

#[tokio::test]
async fn tc_111_07_post_stop_risk_refuses_deletion_and_updates_lane() {
    check_active_removal_failure(false).await;
}

async fn check_active_removal_failure(fail_reap: bool) {
    use crate::{
        admission::TrustedProject, ticket_state::TicketState, worktree::ProvisionedWorktree,
    };
    use core_protocol::{RemoveRefusalReason, RemoveStatus, TicketLane};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project_path = root.join("repo");
    write_worker_config(&project_path, "codex");
    let repo = commit_worker_repo(&project_path);
    let endpoint = private_endpoint(root);
    let server = IpcServer::bind_with_ticket_state(&endpoint, root).unwrap();
    let events = server.publisher();
    let project = TrustedProject::new(&project_path).unwrap();
    let projects = ProjectState::initialize(root, Some(project.clone()), &events).unwrap();
    let worktree_root = root.join("worktrees");
    let registry = ViewportRegistry::default();
    let admission = TicketSession::provision_and_start(
        &project,
        CreateSessionParams {
            base: "main",
            harness: "codex",
            title: "Reap failure",
            prompt: "",
            mode: CreateTicketMode::Interactive,
            root: Some(&worktree_root),
            parent_id: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        },
        (registry.clone(), &events, &endpoint),
    )
    .unwrap();
    let id = admission.ticket;
    let ProvisionedWorktree { path, branch } = admission.worktree;
    let mut session = admission.session;
    session.fail_reap = fail_reap;
    events.register_ticket_workspace(&id, path.clone());
    assert!(path.join(".codex/hooks.json").is_file());
    let (tx, rx) = mpsc::channel(8);
    let late_file = path.join("late-risk.txt");
    let before_removal = if fail_reap {
        None
    } else {
        std::fs::write(&late_file, "written before shutdown").unwrap();
        let late_file = late_file.clone();
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            std::fs::write(&late_file, "changed during shutdown").unwrap();
        });
        Some(hook)
    };
    let task = tokio::spawn(run_inner(
        Some(session),
        DispatchConfig {
            projects,
            worktree_root,
            ipc_endpoint: endpoint,
        },
        registry.clone(),
        rx,
        events.clone(),
        std::future::pending(),
        DispatchHooks {
            before_removal,
            ..Default::default()
        },
    ));
    let inspect = ClientRequest::InspectRemoveTicket {
        ticket_id: id.clone(),
    };
    let ControlReply::RemoveInspection { inspection } = reply(route(&tx, inspect)).await else {
        panic!("expected an active inspection");
    };
    assert!(
        inspection.active_session && inspection.can_cleanup,
        "{inspection:?}"
    );
    let cleanup = ClientRequest::RemoveTicket {
        ticket_id: id.clone(),
        cleanup_worktree: true,
        force: true,
        confirmation_token: inspection.confirmation_token.clone(),
    };
    let ControlReply::RemoveResult { outcome } = reply(route(&tx, cleanup.clone())).await else {
        panic!("expected a structured teardown result");
    };
    assert!(!outcome.state_removed);
    assert!(registry.register(&id, 10, 10).is_ok());
    assert!(
        !path.join(".codex/hooks.json").exists(),
        "managed hooks restored before returning"
    );
    let state = TicketState::open(root).unwrap();
    assert_eq!(state.teardown_unverified(&id), fail_reap);
    assert!(matches!(
        state.get(&id).unwrap().0.lane,
        TicketLane::Failed { .. }
    ));
    if fail_reap {
        assert_eq!(outcome.status, RemoveStatus::PartialFailure);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("injected PTY reap timeout"))
        );
        let ControlReply::RemoveResult { outcome } = reply(route(&tx, cleanup)).await else {
            panic!("expected a structured refusal");
        };
        assert_eq!(
            outcome.refusal_reason,
            Some(RemoveRefusalReason::SessionTeardownUnverified)
        );
    } else {
        assert_eq!(outcome.status, RemoveStatus::Refused);
        assert_eq!(
            outcome.refusal_reason,
            Some(RemoveRefusalReason::RequiresForceConfirmation)
        );
        let refreshed = outcome.inspection.unwrap();
        assert!(!refreshed.active_session);
        assert_eq!(refreshed.untracked_files, inspection.untracked_files);
        assert_ne!(refreshed.confirmation_token, inspection.confirmation_token);
        assert_eq!(
            std::fs::read_to_string(late_file).unwrap(),
            "changed during shutdown"
        );
    }
    assert!(path.join(".git").is_file());
    assert!(repo.find_worktree(&id).is_ok());
    assert!(repo.find_branch(&branch, git2::BranchType::Local).is_ok());
    drop(tx);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tc_114_07_auth_reprobe_waits_for_all_removal_phases() {
    use crate::{admission::TrustedProject, auth_probe::tests::write_fake_cli};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("repo");
    let cli = write_fake_cli(
        root,
        "agy fixture",
        r#"if [ "$2" = --status ]; then exit 0; fi; read -r finish"#,
        "if \"%~2\"==\"--status\" exit /b 0\nset /p \"finish=\"",
    );
    write_harness_fixtures(
        &repo,
        &[
            ("codex", worker_profile("codex")),
            (
                "gemini-cli",
                harness_profile("gemini-cli", &cli, "[]", "[]"),
            ),
        ],
    );
    let _repo = commit_worker_repo(&repo);
    let endpoint = private_endpoint(root);
    let server = IpcServer::bind_with_ticket_state(&endpoint, root).unwrap();
    let events = server.publisher();
    let trusted = TrustedProject::new(&repo).unwrap();
    let mut projects = ProjectState::initialize(root, Some(trusted.clone()), &events).unwrap();
    projects.auth_probe.allow_fixture_paths = true;
    let registry = ViewportRegistry::default();
    let worktree_root = root.join("worktrees");
    let admission = TicketSession::provision_and_start(
        &trusted,
        CreateSessionParams {
            base: "main",
            harness: "codex",
            title: "Auth overlap",
            prompt: "",
            mode: CreateTicketMode::Interactive,
            root: Some(&worktree_root),
            parent_id: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        },
        (registry.clone(), &events, &endpoint),
    )
    .unwrap();
    let id = admission.ticket;
    events.register_ticket_workspace(&id, admission.worktree.path);
    let mut dispatcher = Dispatcher::new(
        DispatchConfig {
            projects,
            worktree_root,
            ipc_endpoint: endpoint,
        },
        registry,
        events,
        DispatchHooks::default(),
    );
    dispatcher.add_worker(admission.session);

    let send = |dispatcher: &mut Dispatcher, request| {
        let (reply, response) = oneshot::channel();
        dispatcher.handle(RoutedRequest { request, reply });
        response
    };
    let start = ClientRequest::StartAuthSession {
        harness_id: "gemini-cli".into(),
    };
    let starting = send(&mut dispatcher, start.clone());
    let outcome = timeout(DEADLINE, wait_for_task(dispatcher.auth_start.as_mut()))
        .await
        .unwrap();
    dispatcher.complete_auth_start(outcome).unwrap();
    let ControlReply::AuthSessionStarted { session } = reply(starting).await else {
        panic!("fixture login did not start");
    };
    let inspection = send(
        &mut dispatcher,
        ClientRequest::InspectRemoveTicket {
            ticket_id: id.clone(),
        },
    );
    let completed = dispatcher.inspections.join_next().await.unwrap().unwrap();
    dispatcher.finish_inspection(completed);
    let ControlReply::RemoveInspection { inspection } = reply(inspection).await else {
        panic!("expected removal inspection");
    };
    assert!(
        inspection.active_session && inspection.can_cleanup,
        "{inspection:?}"
    );

    let removal = send(
        &mut dispatcher,
        ClientRequest::RemoveTicket {
            ticket_id: id.clone(),
            cleanup_worktree: true,
            force: true,
            confirmation_token: inspection.confirmation_token,
        },
    );
    assert!(dispatcher.removal_preflight);
    let stopped = send(
        &mut dispatcher,
        ClientRequest::StopAuthSession {
            session_id: session.session_id,
        },
    );
    let outcome = timeout(
        DEADLINE,
        wait_for_task(
            dispatcher
                .auth_session
                .as_mut()
                .map(|active| &mut active.task),
        ),
    )
    .await
    .unwrap();
    dispatcher.complete_auth_session(outcome);
    assert_eq!(reply(stopped).await, ControlReply::Ok { ticket_id: None });

    let assert_blocked = |dispatcher: &mut Dispatcher| {
        dispatcher.maybe_start_pending_auth_reprobe();
        assert_eq!(
            dispatcher.pending_auth_reprobe.as_deref(),
            Some("gemini-cli")
        );
        assert!(dispatcher.auth_refresh.is_none());
        for request in [
            start.clone(),
            ClientRequest::SelectProject {
                path: repo.to_str().unwrap().into(),
            },
        ] {
            assert_eq!(
                send(dispatcher, request).try_recv().unwrap(),
                error_reply(RequestError::Busy),
            );
        }
    };
    assert_blocked(&mut dispatcher);

    // Drive the same completion handlers as the dispatcher loop, holding each
    // completion until the auth requests have exercised its reservation.
    let completed = dispatcher.inspections.join_next().await.unwrap().unwrap();
    dispatcher.finish_inspection(completed);
    assert!(dispatcher.pending_removals.contains_key(&id));
    assert_blocked(&mut dispatcher);

    let finished = timeout(DEADLINE, dispatcher.workers.join_next())
        .await
        .unwrap()
        .unwrap();
    dispatcher.finish_worker(finished, false).unwrap();
    assert!(!dispatcher.removals.is_empty());
    assert_blocked(&mut dispatcher);

    let (response, outcome, stopped_worker) =
        dispatcher.removals.join_next().await.unwrap().unwrap();
    dispatcher.finish_removal(response, outcome, stopped_worker);
    let ControlReply::RemoveResult { outcome } = reply(removal).await else {
        panic!("expected removal result");
    };
    assert!(outcome.state_removed, "{outcome:?}");
    assert!(dispatcher.pending_auth_reprobe.is_none());
    let outcome = timeout(
        DEADLINE,
        wait_for_task(
            dispatcher
                .auth_refresh
                .as_mut()
                .map(|refresh| &mut refresh.task),
        ),
    )
    .await
    .unwrap();
    dispatcher.complete_auth_refresh(outcome);
    let project = dispatcher.config.projects.active().unwrap();
    assert_eq!(
        project.info.harnesses["gemini-cli"].auth_readiness,
        core_protocol::AuthReadiness::Ready
    );
    dispatcher.shutdown().await.unwrap();
}

#[tokio::test]
async fn tc_47_40_create_ticket_goldfish_review_plumbs_and_changes_fingerprint() {
    use crate::auth_probe::tests::write_fake_cli;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = root.join("repo");
    let git_repo = git2::Repository::init(&repo).unwrap();
    {
        let mut cfg = git_repo.config().unwrap();
        cfg.set_str("user.name", "Fixture").unwrap();
        cfg.set_str("user.email", "fixture@example.invalid")
            .unwrap();
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        let mut index = git_repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = git_repo.find_tree(tree_id).unwrap();
        let sig = git_repo.signature().unwrap();
        git_repo
            .commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
            .unwrap();
        let _ = git_repo.set_head("refs/heads/master");
        git_repo
            .branch(
                "main",
                &git_repo.head().unwrap().peel_to_commit().unwrap(),
                true,
            )
            .unwrap();
        git_repo.set_head("refs/heads/main").unwrap();
    }
    let codex = write_fake_cli(
        &repo,
        "codex fixture",
        "echo '1 credential'",
        "echo 1 credential",
    );
    let reviewer = write_fake_cli(
        &repo,
        "reviewer fixture",
        "echo '{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}'",
        "echo {\"verdict\":\"APPROVE\",\"summary\":\"ok\"}",
    );
    write_harness_fixtures(
        &repo,
        &[
            (
                "codex",
                harness_profile("codex", &codex, "[]", "['{prompt}']"),
            ),
            (
                "claude-code",
                harness_profile("claude-code", &reviewer, "[]", "['{prompt}']"),
            ),
        ],
    );
    {
        let mut index = git_repo.index().unwrap();
        index.add_path(Path::new(".fleet/harnesses.toml")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = git_repo.find_tree(tree_id).unwrap();
        let parent = git_repo.head().unwrap().peel_to_commit().unwrap();
        let sig = git_repo.signature().unwrap();
        git_repo
            .commit(Some("HEAD"), &sig, &sig, "harnesses", &tree, &[&parent])
            .unwrap();
    }
    let fixture = ProjectIpcFixture::start(
        root,
        AuthProbe {
            allow_fixture_paths: true,
            ..Default::default()
        },
    );
    let endpoint = fixture.endpoint.clone();
    let mut subscriber = connect(&endpoint).await;
    assert_eq!(read_project(&mut subscriber).await["revision"], 0);
    assert_eq!(
        request(&endpoint, &select_request(&repo)).await,
        json!(ControlMessage::new(ControlReply::Ok { ticket_id: None }))
    );
    let selected = read_project(&mut subscriber).await;
    let revision = selected["revision"].as_u64().unwrap();

    let mut create_true = json!(ControlMessage::new(ClientRequest::CreateTicket {
        title: "Goldfish".into(),
        harness_id: "codex".into(),
        base_branch: "main".into(),
        prompt: "Work".into(),
        mode: CreateTicketMode::Headless,
        parent_id: None,
        client_request_key: Some("k-47-40".into()),
        expected_project_revision: Some(revision),
        verify_cmd: None,
        goldfish_review: true,
        max_retries: None,
    }));
    let first = request(&endpoint, &create_true).await;
    assert_eq!(first["response"], "ok", "first reply: {first:?}");

    let replay = request(&endpoint, &create_true).await;
    assert_eq!(replay, first);

    create_true["goldfish_review"] = json!(false);
    let mismatch = request(&endpoint, &create_true).await;
    assert_eq!(
        mismatch,
        json!(ControlMessage::new(error_reply(
            RequestError::InvalidRequest
        )))
    );

    fixture.dispatcher.abort();
}
