#[path = "support/click.rs"]
mod events;
#[path = "support/git_fixture.rs"]
mod git_fixture;
#[allow(dead_code)]
#[path = "support/inspection.rs"]
mod inspection;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;
#[allow(dead_code)]
#[path = "support/raw_pty.rs"]
mod raw_pty;

use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlReply, CreateTicketMode, PtyExitOutcome, RequestError, ServerEvent,
    TaskTicket, TicketLane, TriageAction,
};
use daemon::{
    Lifecycle,
    local_ipc::{IpcServer, viewport::ViewportServer},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
};
use dioxus::{
    core::{AttributeValue, Mutation, VirtualDom},
    prelude::{Key, Modifiers, ReadableExt},
};
use tokio::{
    io::{AsyncBufRead, BufReader},
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};

use git_fixture::BURST_SAMPLES;
use inspection::{
    CANVAS, KeyData, MountedApp, canvas_has_text, canvas_key, dom_id, find, flush, has_text,
    input_mode, render_until_measured, with_dom_work,
};
use raw_pty::{forward_requests, stop_when_signaled};
use ui_app::{chrome::InputMode, drawer_footer::FooterAction, pty_input::PtyInputError};

const LIVE_DEADLINE: Duration = Duration::from_secs(if cfg!(windows) { 20 } else { 10 });
const WORKTREE_READY_DEADLINE: Duration = Duration::from_secs(if cfg!(windows) { 30 } else { 15 });
// Matches the daemon viewport pacer's FRAME_SPACING.
const FRAME_SPACING: Duration = Duration::from_nanos(16_666_667);
const IDLE: &str = "e2e-idle";
const PROMPT: &str = "e2e-prompt";
const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
const ISOLATED_HOME: &str = "FLEET_MVP_TEST_HOME";
const PROBE_MARKER: &str = "FLEET_MVP_VENDOR_PROBE_MARKER";

fn install_probe_sentinel(home: &Path, command: &mut Command) -> PathBuf {
    let bin = home.join("vendor-bin");
    fs::create_dir(&bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = bin.join("codex");
        fs::write(&executable, format!("#!/bin/sh\n: > \"${PROBE_MARKER}\"\n")).unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    fs::write(
        bin.join("codex.cmd"),
        format!("@echo off\r\ntype nul > \"%{PROBE_MARKER}%\"\r\n"),
    )
    .unwrap();
    let marker = home.join("vendor-probed");
    let path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(std::iter::once(bin).chain(env::split_paths(&path))).unwrap();
    command.env("PATH", path).env(PROBE_MARKER, &marker);
    marker
}

fn isolate_test_home() -> bool {
    if let Some(home) = env::var_os(ISOLATED_HOME) {
        let home = PathBuf::from(home);
        assert_eq!(env::home_dir().unwrap(), home);
        assert!(env::vars_os().all(|(key, _)| !git_fixture::is_git_env(&key)));
        let vendor = core_protocol::resolve_executable("codex", &home).unwrap();
        assert_eq!(vendor.parent(), Some(home.join("vendor-bin").as_path()));
        return false;
    }

    // Each App and its daemon run together in a test process with its own environment.
    let home = tempfile::tempdir().unwrap();
    let test = std::thread::current();
    let mut command = Command::new(env::current_exe().unwrap());
    git_fixture::scrub_git_env(&mut command);
    let marker = install_probe_sentinel(home.path(), &mut command);
    let output = command
        .env(HOME_VAR, home.path())
        .env(ISOLATED_HOME, home.path())
        .env("FLEET_UI_NO_AUTOSTART", "1")
        .args(["--exact", test.name().unwrap(), "--nocapture"])
        .output()
        .unwrap();
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success(),
        "isolated test exited with {}",
        output.status
    );
    assert!(!marker.exists(), "the fixture ran a vendor auth probe");
    true
}

struct Fixture {
    _root: tempfile::TempDir,
    endpoint: OsString,
    repo: PathBuf,
    state: PathBuf,
    worktrees: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let (root, endpoint) = ipc::private_endpoint();
        let repo = root.path().join("repo");
        git_fixture::init_mvp_repo(&repo);
        let state = root.path().join("state");
        fs::create_dir(&state).unwrap();
        Self {
            worktrees: root.path().join("worktrees"),
            _root: root,
            endpoint,
            repo,
            state,
        }
    }

    async fn create(&self, title: &str, harness: &str) -> String {
        let request = ClientRequest::CreateTicket {
            title: title.into(),
            harness_id: harness.into(),
            base_branch: "main".into(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        };
        let reply = ipc::send_command(&self.endpoint, &request, WORKTREE_READY_DEADLINE)
            .await
            .unwrap();
        let ControlReply::Ok {
            ticket_id: Some(id),
        } = reply
        else {
            panic!("CreateTicket for {title} failed: {reply:?}");
        };
        id
    }

    async fn create_three(&self) -> [String; 3] {
        [
            self.create("First idle worker", IDLE).await,
            self.create("Prompt worker", PROMPT).await,
            self.create("Second idle worker", IDLE).await,
        ]
    }

    fn assert_worktrees(&self, tickets: [&TaskTicket; 3]) {
        let root = self.worktrees.canonicalize().unwrap();
        let mut paths = BTreeSet::new();
        for ticket in tickets {
            let path = ticket
                .worktree_path
                .as_ref()
                .unwrap()
                .canonicalize()
                .unwrap();
            assert!(
                path.starts_with(&root) && path != root,
                "{path:?} must be inside {root:?}"
            );
            assert!(
                path.join(".git").is_file(),
                "{} must be a linked Git worktree",
                path.display()
            );
            assert!(paths.insert(path), "tickets must have distinct worktrees");
        }
        let listings =
            git_fixture::fixture_git(&self.repo, &["worktree", "list", "--porcelain"], None);
        let listings = String::from_utf8(listings).unwrap();
        assert_eq!(
            listings
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            4,
            "{listings}"
        );
    }
}

struct LiveCluster {
    fixture: Fixture,
    stop: watch::Sender<bool>,
    tasks: JoinSet<io::Result<()>>,
}

impl LiveCluster {
    async fn start() -> Self {
        Self::start_with_trace(None).await
    }

    async fn start_with_trace(trace: Option<mpsc::UnboundedSender<TriageAction>>) -> Self {
        let fixture = Fixture::new();
        let server = IpcServer::bind(&fixture.endpoint).unwrap();
        let events = server.publisher();
        let viewport = ViewportServer::bind(&fixture.endpoint).unwrap();
        let registry = viewport.registry();
        let projects = ProjectState::initialize(&fixture.state, None, &events).unwrap();
        let (send, receive) = mpsc::channel(8);
        let (stop, signal) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tasks.spawn(server.run_with_requests(stop_when_signaled(signal.clone()), Some(send)));
        tasks.spawn(viewport.run(stop_when_signaled(signal.clone())));
        let receive = if let Some(trace) = trace {
            let (dispatch, routed) = mpsc::channel(8);
            tasks.spawn(forward_requests(
                receive,
                dispatch,
                move |request| {
                    if let ClientRequest::TriageAction { action, .. } = request {
                        let _ = trace.send(action.clone());
                    }
                },
                signal.clone(),
            ));
            routed
        } else {
            receive
        };
        tasks.spawn(session_dispatch::run(
            None,
            DispatchConfig {
                projects,
                worktree_root: fixture.worktrees.clone(),
                ipc_endpoint: fixture.endpoint.clone(),
            },
            registry,
            receive,
            events,
            stop_when_signaled(signal),
        ));
        let cluster = Self {
            fixture,
            stop,
            tasks,
        };
        let path = cluster.fixture.repo.to_str().unwrap().to_owned();
        let reply = ipc::send_command(
            &cluster.fixture.endpoint,
            &ClientRequest::SelectProject { path },
            LIVE_DEADLINE,
        )
        .await
        .unwrap();
        assert_eq!(reply, ControlReply::Ok { ticket_id: None });
        cluster
    }

    async fn shutdown(mut self) {
        self.stop.send_replace(true);
        timeout(LIVE_DEADLINE, async {
            while let Some(result) = self.tasks.join_next().await {
                result.unwrap().unwrap();
            }
        })
        .await
        .expect("live daemon shutdown");
    }
}

impl Drop for LiveCluster {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

async fn wait_for(
    dom: &mut VirtualDom,
    deadline: Duration,
    condition: &str,
    ready: impl Fn(&VirtualDom) -> bool,
) -> Duration {
    render_until_measured(dom, deadline, condition, ready)
        .await
        .0
}

async fn mounted_tickets(fixture: &Fixture, ids: &[String]) -> MountedApp {
    let mut app = MountedApp::mount(fixture.endpoint.clone());
    let fleet = app.fleet;
    wait_for(
        &mut app.dom,
        WORKTREE_READY_DEADLINE,
        "ticket replay and active worktree count",
        |_| {
            let tickets = fleet.tickets.peek();
            fleet.project_ready()
                && *fleet.active_worktree_count.peek() == ids.len()
                && tickets.len() == ids.len()
                && ids.iter().all(|id| tickets.contains_key(id))
        },
    )
    .await;
    app
}

async fn mounted(fixture: &Fixture, ids: &[String; 3]) -> MountedApp {
    let mut app = mounted_tickets(fixture, ids).await;
    wait_prompt(&mut app, &ids[1]).await;
    app
}

fn assert_parallel_lanes(app: &MountedApp, ids: &[String; 3]) {
    let [first, prompt, last] = ids;
    let tickets = app.fleet.tickets.peek();
    for id in [first, last] {
        assert!(matches!(tickets[id].lane, TicketLane::Working { .. }));
    }
    assert!(matches!(
        tickets[prompt].lane,
        TicketLane::NeedsYou {
            prompt_id: Some(_),
            ..
        }
    ));
}

async fn open_live_drawer(app: &mut MountedApp, id: &str, marker: &str) {
    app.click_row(id);
    app.assert_inspected(Some(id));
    wait_for(&mut app.dom, LIVE_DEADLINE, marker, |dom| {
        canvas_has_text(dom, marker)
    })
    .await;
    assert_eq!(
        *app.inspection.stream_status.peek(),
        ui_app::viewport_stream::ViewportStreamStatus::Live
    );
}

async fn assert_live_viewports(app: &mut MountedApp, ids: &[String; 3]) {
    for (id, marker) in ids.iter().zip(["READY:idle", "READY:prompt", "READY:idle"]) {
        open_live_drawer(app, id, marker).await;
    }
}

fn worktree_path(app: &MountedApp, id: &str) -> PathBuf {
    app.fleet.tickets.peek()[id].worktree_path.clone().unwrap()
}

fn enter_passthrough(app: &mut MountedApp) {
    app.click(dom_id(app, CANVAS));
    assert_eq!(*input_mode(app).peek(), InputMode::PtyPassthrough);
}

fn exit_passthrough(app: &mut MountedApp) {
    canvas_key(
        app,
        KeyData {
            modifiers: Modifiers::CONTROL,
            ..Key::Character("\\".into()).into()
        },
    );
    assert_eq!(*input_mode(app).peek(), InputMode::Normal);
}

fn has_prompt(ticket: &TaskTicket) -> bool {
    matches!(
        ticket.lane,
        TicketLane::NeedsYou {
            prompt_id: Some(_),
            ..
        }
    )
}

async fn wait_prompt(app: &mut MountedApp, id: &str) {
    let fleet = app.fleet;
    wait_for(
        &mut app.dom,
        LIVE_DEADLINE,
        "passive approval prompt",
        |_| has_prompt(&fleet.tickets.peek()[id]),
    )
    .await;
}

async fn open_prompt(app: &mut MountedApp, id: &str) {
    wait_prompt(app, id).await;
    open_live_drawer(app, id, "READY:prompt").await;
}

async fn mount_prompt(cluster: &LiveCluster) -> (MountedApp, String) {
    let id = cluster.fixture.create("Prompt worker", PROMPT).await;
    let mut app = mounted_tickets(&cluster.fixture, std::slice::from_ref(&id)).await;
    open_prompt(&mut app, &id).await;
    (app, id)
}

fn footer_click(app: &mut MountedApp, action: FooterAction) {
    app.click(dom_id(app, action.id()));
}

async fn wait_status(app: &mut MountedApp, text: &str) {
    wait_for(&mut app.dom, LIVE_DEADLINE, text, |dom| {
        find(dom, &[("id", "drawer-action-status"), ("role", "status")]).is_some()
            && has_text(dom, text)
    })
    .await;
}

async fn read_worker_file(app: &mut MountedApp, path: &Path) -> Vec<u8> {
    wait_for(
        &mut app.dom,
        LIVE_DEADLINE,
        &path.display().to_string(),
        |_| path.is_file(),
    )
    .await;
    fs::read(path).unwrap()
}

async fn subscribe(fixture: &Fixture) -> impl AsyncBufRead + Unpin + use<> {
    BufReader::new(
        ipc::connect_client(&fixture.endpoint, LIVE_DEADLINE)
            .await
            .unwrap(),
    )
}

async fn wait_event(
    reader: &mut (impl AsyncBufRead + Unpin),
    mut matches: impl FnMut(&ServerEvent) -> bool,
) {
    timeout(LIVE_DEADLINE, async {
        loop {
            let event = ipc::read_event(reader).await.unwrap();
            if matches(&event) {
                return;
            }
        }
    })
    .await
    .expect("matching daemon event");
}

#[tokio::test]
async fn tc_37_07_three_parallel_isolated_git_worktrees_and_live_ptys() {
    if isolate_test_home() {
        return;
    }
    let cluster = LiveCluster::start().await;
    let ids = cluster.fixture.create_three().await;
    let mut app = mounted(&cluster.fixture, &ids).await;
    {
        let tickets = app.fleet.tickets.peek();
        cluster
            .fixture
            .assert_worktrees(ids.each_ref().map(|id| &tickets[id]));
    }
    assert_parallel_lanes(&app, &ids);
    assert_live_viewports(&mut app, &ids).await;
    drop(app);
    cluster.shutdown().await;
}

#[tokio::test]
async fn tc_37_08_app_close_and_reopen_preserves_three_worktrees_and_viewports() {
    if isolate_test_home() {
        return;
    }
    let cluster = LiveCluster::start().await;
    let ids = cluster.fixture.create_three().await;
    let mut first = mounted(&cluster.fixture, &ids).await;
    assert_parallel_lanes(&first, &ids);
    assert_live_viewports(&mut first, &ids).await;
    let before = ids.each_ref().map(|id| {
        let tickets = first.fleet.tickets.peek();
        (tickets[id].lane.clone(), tickets[id].worktree_path.clone())
    });
    drop(first);

    let mut reopened = mounted(&cluster.fixture, &ids).await;
    assert_eq!(
        ids.each_ref().map(|id| {
            let tickets = reopened.fleet.tickets.peek();
            (tickets[id].lane.clone(), tickets[id].worktree_path.clone())
        }),
        before
    );
    assert_live_viewports(&mut reopened, &ids).await;
    drop(reopened);
    cluster.shutdown().await;
}

#[tokio::test]
async fn tc_37_09_passthrough_60fps_burst_and_keyboard_routing_without_stall() {
    if isolate_test_home() {
        return;
    }
    let cluster = LiveCluster::start().await;
    let id = cluster.fixture.create("Burst worker", "e2e-burst").await;
    let mut app = mounted_tickets(&cluster.fixture, std::slice::from_ref(&id)).await;
    let worktree = worktree_path(&app, &id);
    open_live_drawer(&mut app, &id, "READY:burst").await;
    assert!(app.key(Key::Character("i".into())));
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);

    let mut samples = Vec::new();
    for sample in 1..=BURST_SAMPLES {
        fs::write(worktree.join(format!("sample-{sample}")), []).unwrap();
        if let Some(key) = [
            Key::Character("j".into()),
            Key::Character("k".into()),
            Key::Character("n".into()),
            Key::Escape,
            Key::Character("hello".into()),
        ]
        .get(sample - 1)
        {
            let start = Instant::now();
            canvas_key(&mut app, key.clone());
            assert!(
                start.elapsed() < Duration::from_millis(100),
                "keyboard dispatch stalled during a viewport burst"
            );
            assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
            app.assert_inspected(Some(&id));
        }
        let marker = format!("SAMPLE:{sample:02}");
        samples.push(
            wait_for(&mut app.dom, LIVE_DEADLINE, &marker, |dom| {
                canvas_has_text(dom, &marker)
            })
            .await,
        );
    }
    fs::write(worktree.join("finish-burst"), []).unwrap();
    exit_passthrough(&mut app);
    wait_for(&mut app.dom, LIVE_DEADLINE, "final burst frame", |dom| {
        canvas_has_text(dom, "BURST_DONE")
    })
    .await;
    assert_eq!(
        read_worker_file(&mut app, &worktree.join("observed")).await,
        b"jkn\x1bhello"
    );

    samples.sort_unstable();
    let median = (samples[samples.len() / 2 - 1] + samples[samples.len() / 2]) / 2;
    let p95 = samples[(samples.len() * 95).div_ceil(100) - 1];
    eprintln!(
        "viewport flush n={} median={median:?} p95={p95:?}",
        samples.len()
    );
    assert!(
        median <= FRAME_SPACING,
        "viewport flush exceeded the 60 Hz budget"
    );
    drop(app);
    cluster.shutdown().await;
}

async fn subscribe_to_prompt(fixture: &Fixture, id: &str) -> impl AsyncBufRead + Unpin + use<> {
    let mut subscriber = subscribe(fixture).await;
    wait_event(&mut subscriber, |event| {
        matches!(event, ServerEvent::TicketUpdated { ticket } if ticket.id == id && has_prompt(ticket))
    }).await;
    subscriber
}

async fn assert_prompt_approved(
    app: &mut MountedApp,
    subscriber: &mut (impl AsyncBufRead + Unpin),
    id: &str,
) {
    wait_status(app, "Approval sent.").await;
    let input = worktree_path(app, id).join("approved-input");
    assert_eq!(read_worker_file(app, &input).await, b"y");
    wait_event(subscriber, |event| {
        matches!(event, ServerEvent::TicketUpdated { ticket } if ticket.id == id && matches!(ticket.lane, TicketLane::Working { .. }))
    }).await;
}

#[tokio::test]
async fn tc_37_10_live_needs_you_approve_via_wired_drawer_footer() {
    if isolate_test_home() {
        return;
    }
    let cluster = LiveCluster::start().await;
    let (mut app, id) = mount_prompt(&cluster).await;
    let mut subscriber = subscribe_to_prompt(&cluster.fixture, &id).await;

    footer_click(&mut app, FooterAction::Approve);
    assert_prompt_approved(&mut app, &mut subscriber, &id).await;
    wait_event(&mut subscriber, |event| matches!(
        event,
        ServerEvent::PtyExited { ticket_id, outcome: PtyExitOutcome::Exited { code: 0 } } if ticket_id == &id
    )).await;
    wait_active_worktrees(&mut app, 0).await;
    drop(app);
    cluster.shutdown().await;
}

async fn wait_reaped_worker(reader: &mut (impl AsyncBufRead + Unpin), id: &str) {
    wait_event(reader, |event| match event {
        ServerEvent::PtyExited { ticket_id, outcome } if ticket_id == id => {
            assert!(
                !matches!(outcome, PtyExitOutcome::WaitFailed { .. }),
                "worker was not reaped: {outcome:?}"
            );
            true
        }
        _ => false,
    })
    .await;
}

async fn wait_active_worktrees(app: &mut MountedApp, count: usize) {
    let fleet = app.fleet;
    wait_for(
        &mut app.dom,
        LIVE_DEADLINE,
        &format!("{count} active worktrees"),
        |_| *fleet.active_worktree_count.peek() == count,
    )
    .await;
}

#[tokio::test]
async fn tc_37_11_live_needs_you_reject_honest_error_and_abort_cleanup() {
    if isolate_test_home() {
        return;
    }
    let (trace, mut triage_requests) = mpsc::unbounded_channel();
    let cluster = LiveCluster::start_with_trace(Some(trace)).await;
    let (mut app, id) = mount_prompt(&cluster).await;
    let mut subscriber = subscribe(&cluster.fixture).await;

    footer_click(&mut app, FooterAction::Reject);
    let (_, edits) = render_until_measured(
        &mut app.dom,
        LIVE_DEADLINE,
        "unsupported reject alert",
        |dom| {
            find(dom, &[("id", "drawer-action-error"), ("role", "alert")]).is_some()
                && has_text(dom, "Reject is not yet supported by the running daemon.")
        },
    )
    .await;
    for action in [
        FooterAction::Approve,
        FooterAction::Reject,
        FooterAction::Abort,
    ] {
        let button = dom_id(&app, action.id());
        assert!(edits.iter().flat_map(|batch| &batch.edits).any(|edit| matches!(
            edit,
            Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(false), .. }
                if *id == button
        )), "{action:?} did not re-enable after reject");
    }
    assert_eq!(*app.fleet.active_worktree_count.peek(), 1);
    assert!(has_prompt(&app.fleet.tickets.peek()[&id]));
    assert_eq!(
        triage_requests.try_recv().unwrap(),
        TriageAction::RejectTool
    );
    assert!(
        with_dom_work(
            &mut app.dom,
            timeout(Duration::from_millis(250), triage_requests.recv())
        )
        .await
        .is_err()
    );

    footer_click(&mut app, FooterAction::Abort);
    wait_status(&mut app, "Abort requested.").await;
    wait_reaped_worker(&mut subscriber, &id).await;
    wait_active_worktrees(&mut app, 0).await;
    assert_eq!(
        triage_requests.try_recv().unwrap(),
        TriageAction::AbortTicket
    );
    assert!(triage_requests.try_recv().is_err());
    drop(app);
    cluster.shutdown().await;
}

#[tokio::test]
async fn tc_37_12_live_passthrough_footer_exit_with_daemon_prompt_protection() {
    if isolate_test_home() {
        return;
    }
    let cluster = LiveCluster::start().await;
    let working = cluster.fixture.create("Idle worker", IDLE).await;
    let prompt = cluster.fixture.create("Prompt worker", PROMPT).await;
    let mut app = mounted_tickets(&cluster.fixture, &[working.clone(), prompt.clone()]).await;
    let mut subscriber = subscribe(&cluster.fixture).await;

    open_live_drawer(&mut app, &working, "READY:idle").await;
    assert!(matches!(
        app.fleet.tickets.peek()[&working].lane,
        TicketLane::Working { .. }
    ));
    enter_passthrough(&mut app);
    footer_click(&mut app, FooterAction::Approve);
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);

    click_to_exit_passthrough(&mut app, FooterAction::Abort);
    wait_status(&mut app, "Abort requested.").await;
    wait_reaped_worker(&mut subscriber, &working).await;
    wait_active_worktrees(&mut app, 1).await;

    drop(subscriber);
    open_prompt(&mut app, &prompt).await;
    let mut subscriber = subscribe_to_prompt(&cluster.fixture, &prompt).await;
    enter_passthrough(&mut app);
    canvas_key(&mut app, Key::Character("x".into()));
    let rejection = PtyInputError::Rejected(RequestError::InvalidRequest).to_string();
    wait_for(
        &mut app.dom,
        LIVE_DEADLINE,
        "pending-prompt input rejection",
        |dom| {
            find(dom, &[("id", "drawer-input-error"), ("role", "alert")]).is_some()
                && has_text(dom, &rejection)
        },
    )
    .await;
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);

    click_to_exit_passthrough(&mut app, FooterAction::Approve);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
    assert_prompt_approved(&mut app, &mut subscriber, &prompt).await;
    drop(app);
    cluster.shutdown().await;
}

fn click_to_exit_passthrough(app: &mut MountedApp, action: FooterAction) {
    events::click(&app.dom, dom_id(app, action.id()));
    assert_eq!(*input_mode(app).peek(), InputMode::Normal);
    flush(&mut app.dom);
}

#[test]
fn tc_37_14_child_guard_reaps_process_on_drop_and_headless_compiles() {
    let mut child = sleeping_child();
    assert!(child.try_wait().unwrap().is_none());
    let pid = child.id();
    let guard = ChildGuard(Some(child));
    let started = Instant::now();
    drop(guard);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        !process_exists(pid),
        "fixture child {pid} survived guard drop"
    );

    let state = tempfile::tempdir().unwrap();
    let owner = Lifecycle::try_acquire(state.path()).unwrap().unwrap();
    // The test harness rejects --stop with a real nonzero exit and stderr.
    let test_binary = env::current_exe().unwrap();
    let deadline = Duration::from_millis(60);
    let started = Instant::now();
    let (released, result) = stop_daemon_and_verify_lock(
        &mut Command::new(&test_binary),
        state.path(),
        deadline,
        true,
    );
    assert!(!released);
    assert!(
        started.elapsed() >= deadline,
        "teardown skipped lock polling"
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("Unrecognized option: 'stop'"), "{error}");
    assert!(error.contains("daemon kept the lifecycle lock"), "{error}");

    drop(owner);
    let (released, result) = stop_daemon_and_verify_lock(
        &mut Command::new(&test_binary),
        state.path(),
        deadline,
        true,
    );
    assert!(released);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("Unrecognized option: 'stop'"), "{error}");
    assert!(error.contains("lifecycle lock was released"), "{error}");

    let mut missing = Command::new(state.path().join("missing-daemon"));
    let (released, result) =
        stop_daemon_and_verify_lock(&mut missing, state.path(), deadline, true);
    assert!(released);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(
        error.to_string().contains("could not run --stop"),
        "{error}"
    );
}

#[cfg(feature = "desktop")]
#[tokio::test]
#[ignore = "Tier 2 desktop smoke test; use Xvfb on Linux or a native Windows desktop"]
async fn tc_37_13_real_daemon_and_fleet_ui_close_reopen_twice() {
    use desktop::{DaemonGuard, assert_detached_worktrees};

    let ui = Path::new(env!("CARGO_BIN_EXE_fleet-ui"));
    let daemon_binary = ui.with_file_name(if cfg!(windows) {
        "fleet-daemon.exe"
    } else {
        "fleet-daemon"
    });
    assert!(ui.is_file(), "missing {}", ui.display());
    assert!(
        daemon_binary.is_file(),
        "build the workspace first; missing {}",
        daemon_binary.display()
    );

    let fixture = Fixture::new();
    let daemon = DaemonGuard::start(&fixture, daemon_binary);
    let ids = fixture.create_three().await;
    assert_detached_worktrees(&fixture, &ids).await;
    for launch in 1..=2 {
        daemon.check_window(ui, launch).await;
        assert_detached_worktrees(&fixture, &ids).await;
    }
    daemon.stop().unwrap();
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn child(&mut self) -> &mut std::process::Child {
        self.0.as_mut().expect("live child guard")
    }

    fn terminate(&mut self) -> io::Result<std::process::ExitStatus> {
        let child = self.child();
        if child.try_wait()?.is_none()
            && let Err(error) = child.kill()
            && child.try_wait()?.is_none()
        {
            return Err(error);
        }
        let status = child.wait()?;
        self.0 = None;
        Ok(status)
    }

    #[cfg(feature = "desktop")]
    fn close(mut self) -> io::Result<std::process::ExitStatus> {
        self.terminate()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.terminate();
        }
    }
}

#[cfg(windows)]
fn powershell(script: &str) -> Command {
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ]);
    command
}

fn sleeping_child() -> std::process::Child {
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        command
    };
    #[cfg(windows)]
    let mut command = powershell("Start-Sleep -Seconds 60");

    command.spawn().unwrap()
}

fn process_exists(pid: u32) -> bool {
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("kill");
        command.args(["-0", &pid.to_string()]);
        command
    };
    #[cfg(windows)]
    let mut command = powershell(&format!(
        "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }}; exit 1"
    ));

    command.output().unwrap().status.success()
}

fn stop_daemon_and_verify_lock(
    command: &mut Command,
    state: &Path,
    deadline: Duration,
    expect_running: bool,
) -> (bool, io::Result<()>) {
    let stop = command
        .arg("--stop")
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("could not run --stop: {error}")))
        .and_then(|output| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let acknowledged = stdout.trim() == "event=shutdown_requested"
                || (!expect_running && stdout.trim() == "event=not_running");
            if output.status.success() && acknowledged {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "--stop failed: {}",
                    describe(&output)
                )))
            }
        });
    let lock = wait_for_daemon_lock(state, deadline);
    let released = lock.is_ok();
    let result = match (stop, lock) {
        (Ok(()), lock) => lock,
        (Err(stop), Ok(())) => Err(io::Error::new(
            stop.kind(),
            format!("{stop}; lifecycle lock was released"),
        )),
        (Err(stop), Err(lock)) => Err(io::Error::new(stop.kind(), format!("{stop}; {lock}"))),
    };
    (released, result)
}

fn wait_for_daemon_lock(state: &Path, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let lock = Lifecycle::try_acquire(state).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not verify lifecycle lock: {error}"),
            )
        })?;
        if lock.is_some() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon kept the lifecycle lock",
            ));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn describe(output: &Output) -> String {
    format!(
        "{}; stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout).trim_end(),
        String::from_utf8_lossy(&output.stderr).trim_end(),
    )
}

#[cfg(feature = "desktop")]
mod desktop {
    use std::collections::BTreeMap;
    use tokio::time::sleep;
    use ui_app::WINDOW_TITLE;

    use super::*;

    const WINDOW_READY_DEADLINE: Duration = Duration::from_secs(45);
    const STOP_DEADLINE: Duration = Duration::from_secs(if cfg!(windows) { 15 } else { 10 });

    pub(super) struct DaemonGuard<'a> {
        fixture: &'a Fixture,
        binary: PathBuf,
        home: PathBuf,
        stopped: bool,
    }

    impl<'a> DaemonGuard<'a> {
        pub(super) fn start(fixture: &'a Fixture, binary: PathBuf) -> Self {
            let home = fixture._root.path().join("home");
            fs::create_dir(&home).unwrap();
            let guard = Self {
                fixture,
                binary,
                home,
                stopped: false,
            };
            let output = guard
                .command()
                .arg("--trusted-repo")
                .arg(&fixture.repo)
                .arg("--worktree-root")
                .arg(&fixture.worktrees)
                .args(["--run-for", "120"])
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|line| line.starts_with("event=ready pid=")),
                "daemon startup: {}",
                describe(&output),
            );
            eprintln!("{}", String::from_utf8_lossy(&output.stdout).trim_end());
            guard
        }

        fn command(&self) -> Command {
            let mut command = Command::new(&self.binary);
            git_fixture::scrub_git_env(&mut command);
            command
                .arg("--state-dir")
                .arg(&self.fixture.state)
                .arg("--ipc-endpoint")
                .arg(&self.fixture.endpoint)
                .env(HOME_VAR, &self.home)
                .env("FLEET_UI_NO_AUTOSTART", "1");
            command
        }

        pub(super) async fn check_window(&self, ui: &Path, launch: usize) {
            let mut command = Command::new(ui);
            command
                .env(HOME_VAR, &self.home)
                .env("FLEET_IPC_ENDPOINT", &self.fixture.endpoint)
                .env("FLEET_UI_NO_AUTOSTART", "1");
            #[cfg(windows)]
            command.env("WEBVIEW2_USER_DATA_FOLDER", self.home.join("webview2"));
            let mut guard = ChildGuard(Some(command.spawn().unwrap()));
            let pid = guard.child().id();
            timeout(WINDOW_READY_DEADLINE, async {
                loop {
                    assert!(
                        guard.child().try_wait().unwrap().is_none(),
                        "{WINDOW_TITLE} launch {launch} exited before becoming visible",
                    );
                    if window_visible(pid) {
                        return;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{WINDOW_TITLE} launch {launch} timed out (PID {pid})"));
            eprintln!("Verified {WINDOW_TITLE} launch {launch} (PID {pid})");
            guard.close().unwrap();
        }

        pub(super) fn stop(mut self) -> io::Result<()> {
            self.stop_and_wait(true)
        }

        fn stop_and_wait(&mut self, expect_running: bool) -> io::Result<()> {
            let (released, result) = stop_daemon_and_verify_lock(
                &mut self.command(),
                &self.fixture.state,
                STOP_DEADLINE,
                expect_running,
            );
            self.stopped = released;
            result
        }
    }

    impl Drop for DaemonGuard<'_> {
        fn drop(&mut self) {
            if !self.stopped
                && let Err(error) = self.stop_and_wait(false)
            {
                eprintln!("daemon teardown: {error}");
            }
        }
    }

    #[cfg(unix)]
    fn window_visible(pid: u32) -> bool {
        let tree = Command::new("xwininfo")
            .args(["-root", "-tree"])
            .output()
            .unwrap();
        assert!(tree.status.success(), "xwininfo: {}", describe(&tree));
        let title = format!("\"{WINDOW_TITLE}\"");
        for line in String::from_utf8_lossy(&tree.stdout)
            .lines()
            .filter(|line| line.contains(&title))
        {
            let Some(window) = line.split_whitespace().next() else {
                continue;
            };
            let property = Command::new("xprop")
                .args(["-id", window, "_NET_WM_PID"])
                .output()
                .unwrap();
            let matches_pid = String::from_utf8_lossy(&property.stdout)
                .split_whitespace()
                .last()
                .and_then(|value| value.parse().ok())
                == Some(pid);
            if property.status.success() && matches_pid {
                let info = Command::new("xwininfo")
                    .args(["-id", window])
                    .output()
                    .unwrap();
                if info.status.success()
                    && String::from_utf8_lossy(&info.stdout).contains("Map State: IsViewable")
                {
                    return true;
                }
            }
        }
        false
    }

    #[cfg(windows)]
    fn window_visible(pid: u32) -> bool {
        let script = format!(
            "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; \
             if ($p -and $p.MainWindowHandle -ne 0 -and $p.MainWindowTitle -eq '{WINDOW_TITLE}') {{ exit 0 }}; exit 1"
        );
        powershell(&script).output().unwrap().status.success()
    }

    pub(super) async fn assert_detached_worktrees(fixture: &Fixture, ids: &[String; 3]) {
        let mut subscriber = subscribe(fixture).await;
        let mut count = None;
        let mut tickets = BTreeMap::new();
        wait_event(&mut subscriber, |event| {
            match event {
                ServerEvent::ActiveWorktreeCount { count: active } => count = Some(*active),
                ServerEvent::TicketUpdated { ticket } if ids.contains(&ticket.id) => {
                    tickets.insert(ticket.id.clone(), ticket.clone());
                }
                _ => {}
            }
            count.is_some() && tickets.len() == ids.len()
        })
        .await;
        assert_eq!(count, Some(3));
        let tickets = ids.each_ref().map(|id| &tickets[id]);
        assert!(tickets.iter().all(|ticket| matches!(
            ticket.lane,
            TicketLane::Working { .. } | TicketLane::NeedsYou { .. }
        )));
        fixture.assert_worktrees(tickets);
    }
}
