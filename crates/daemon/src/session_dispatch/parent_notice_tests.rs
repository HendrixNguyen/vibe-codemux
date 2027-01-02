//! AFM-49 parent notice integration fixtures and Dispatcher E2E coverage.
//!
//! Uses the current test binary as ignored PTY harness/verifier fixtures so the
//! same tests run cleanly on both Unix PTY and Windows ConPTY.

use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlReply, CreateTicketMode, RemoveStatus, TaskTicket, TicketLane,
};
use git2::{Repository, Signature};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::project_tests::{
    DEADLINE, commit_worker_repo, harness_profile, private_endpoint, reply, route,
    write_harness_fixtures,
};
use super::{DispatchConfig, DispatchHooks, Dispatcher, RoutedRequest, WorkerHandle, run_inner};
use crate::{
    local_ipc::{EventPublisher, IpcServer, viewport::ViewportRegistry},
    project_state::ProjectState,
    ticket_session::parent_notice::{
        PARENT_NOTICE_QUEUE, ParentNotice, current_log_lines, parse_notice, read_delimited_lines,
        read_log_lines, test_ticket, wait_for_path,
    },
};

const LEAD_FIXTURE: &str = "session_dispatch::parent_notice_tests::afm49_lead_agent_fixture";
const WORKER_FIXTURE: &str = "session_dispatch::parent_notice_tests::afm49_worker_fixture";
const VERIFY_PASS_FIXTURE: &str =
    "session_dispatch::parent_notice_tests::afm49_verify_pass_fixture";
const VERIFY_FAIL_FIXTURE: &str =
    "session_dispatch::parent_notice_tests::afm49_verify_fail_fixture";

fn toml_args(args: &[&str]) -> String {
    serde_json::to_string(args).unwrap()
}

fn fixture_profile(id: &str, exact_test: &str) -> String {
    let binary = env::current_exe().unwrap();
    let args = toml_args(&["--ignored", "--exact", exact_test, "--nocapture"]);
    harness_profile(id, &binary, &args, &args)
}

fn verify_cmd(fixture: &str) -> String {
    let exe = env::current_exe().unwrap();
    shell_words::join([
        exe.to_str().unwrap(),
        "--ignored",
        "--exact",
        fixture,
        "--nocapture",
    ])
}

fn commit_change(repo_path: &Path) {
    let repo = Repository::open(repo_path).unwrap();
    fs::write(
        repo_path.join("change.txt"),
        "deterministic child change\nsecond line\n",
    )
    .unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("change.txt")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let signature = Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "child change",
        &tree,
        &[&parent],
    )
    .unwrap();
}

#[test]
#[ignore = "PTY lead fixture"]
fn afm49_lead_agent_fixture() {
    let log_path = PathBuf::from(env::var("FLEET_CREATE_PROMPT").expect("FLEET_CREATE_PROMPT"));
    read_delimited_lines(&log_path);
}

#[test]
#[ignore = "PTY worker fixture"]
fn afm49_worker_fixture() {
    let prompt = env::var("FLEET_CREATE_PROMPT").unwrap_or_default();
    if let Some(ready_path) = prompt.strip_prefix("wait:") {
        fs::write(ready_path, []).unwrap();
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    match prompt.as_str() {
        "commit" => commit_change(&env::current_dir().unwrap()),
        "fail-exit" => {
            commit_change(&env::current_dir().unwrap());
            std::process::exit(1);
        }
        "noop" => {}
        other if other.starts_with("[fleet auto-fix attempt") => {
            commit_change(&env::current_dir().unwrap());
        }
        other => panic!("unexpected afm49 worker prompt: {other}"),
    }
}

#[test]
#[ignore = "verification fixture"]
fn afm49_verify_pass_fixture() {}

#[test]
#[ignore = "verification fixture"]
fn afm49_verify_fail_fixture() {
    std::process::exit(1);
}

struct NoticeHarness {
    _root: tempfile::TempDir,
    _repo: tempfile::TempDir,
    _endpoint: OsString,
    events: EventPublisher,
    queue: mpsc::Sender<RoutedRequest>,
    dispatcher_stop: Option<oneshot::Sender<()>>,
    dispatcher: tokio::task::JoinHandle<io::Result<()>>,
    server_stop: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

impl NoticeHarness {
    fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        write_harness_fixtures(
            repo.path(),
            &[
                (
                    "lead-fixture",
                    fixture_profile("lead-fixture", LEAD_FIXTURE),
                ),
                (
                    "worker-fixture",
                    fixture_profile("worker-fixture", WORKER_FIXTURE),
                ),
            ],
        );
        let _git = commit_worker_repo(repo.path());
        let endpoint = private_endpoint(root.path());
        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let project = crate::admission::TrustedProject::new(repo.path()).unwrap();
        let projects = ProjectState::initialize(root.path(), Some(project), &events).unwrap();
        let (queue, requests) = mpsc::channel(16);
        let (server_stop, server_stopped) = oneshot::channel();
        let server = tokio::spawn(server.run_with_requests(
            async {
                let _ = server_stopped.await;
            },
            Some(queue.clone()),
        ));
        let (stop, stopped) = oneshot::channel();
        let dispatcher = tokio::spawn(run_inner(
            None,
            DispatchConfig {
                projects,
                worktree_root: root.path().join("worktrees"),
                ipc_endpoint: endpoint.clone(),
            },
            ViewportRegistry::default(),
            requests,
            events.clone(),
            async {
                let _ = stopped.await;
            },
            DispatchHooks::default(),
        ));
        Self {
            _root: root,
            _repo: repo,
            _endpoint: endpoint,
            events,
            queue,
            dispatcher_stop: Some(stop),
            dispatcher,
            server_stop,
            server,
        }
    }

    async fn create_ticket(
        &self,
        title: &str,
        harness_id: &str,
        prompt: &str,
        parent_id: Option<&str>,
        verify_cmd: Option<String>,
    ) -> String {
        self.create_ticket_with(
            title,
            harness_id,
            prompt,
            CreateTicketMode::Interactive,
            parent_id,
            verify_cmd,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_ticket_with(
        &self,
        title: &str,
        harness_id: &str,
        prompt: &str,
        mode: CreateTicketMode,
        parent_id: Option<&str>,
        verify_cmd: Option<String>,
        max_retries: Option<u32>,
    ) -> String {
        let response = reply(route(
            &self.queue,
            ClientRequest::CreateTicket {
                title: title.into(),
                harness_id: harness_id.into(),
                base_branch: "main".into(),
                prompt: prompt.into(),
                mode,
                parent_id: parent_id.map(str::to_owned),
                client_request_key: None,
                expected_project_revision: None,
                verify_cmd,
                goldfish_review: false,
                max_retries,
            },
        ))
        .await;
        match response {
            ControlReply::Ok {
                ticket_id: Some(id),
            } => id,
            other => panic!("expected CreateTicket Ok with id, got {other:?}"),
        }
    }

    async fn start_lead(&self, log_path: &Path) -> String {
        let id = self
            .create_ticket(
                "Lead Agent",
                "lead-fixture",
                &log_path.to_string_lossy(),
                None,
                None,
            )
            .await;
        wait_for_path(&log_path.with_extension("ready")).await;
        id
    }

    async fn wait_for_lane(
        &self,
        ticket_id: &str,
        predicate: impl Fn(&TaskTicket) -> bool,
    ) -> TaskTicket {
        timeout(DEADLINE, async {
            loop {
                if let Some((ticket, _)) = self.events.ticket_record(ticket_id)
                    && predicate(&ticket)
                {
                    return ticket;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn finish(mut self) {
        if let Some(stop) = self.dispatcher_stop.take() {
            let _ = stop.send(());
            timeout(DEADLINE, self.queue.closed()).await.unwrap();
        }
        timeout(DEADLINE, self.dispatcher)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let _ = self.server_stop.send(());
        timeout(DEADLINE, self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

fn unit_dispatcher() -> (tempfile::TempDir, IpcServer, Dispatcher) {
    let root = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let _git = commit_worker_repo(repo.path());
    let server = IpcServer::bind(private_endpoint(root.path())).unwrap();
    let events = server.publisher();
    let projects = ProjectState::initialize(repo.path(), None, &events).unwrap();
    let dispatcher = Dispatcher::new(
        DispatchConfig {
            projects,
            worktree_root: root.path().join("worktrees"),
            ipc_endpoint: private_endpoint(root.path()),
        },
        ViewportRegistry::default(),
        events,
        DispatchHooks::default(),
    );
    (root, server, dispatcher)
}

fn seed_ticket(events: &EventPublisher, id: &str, parent_id: Option<&str>, lane: TicketLane) {
    events
        .publish_current_ticket(test_ticket(id, parent_id, lane))
        .unwrap();
}

fn insert_route(dispatcher: &mut Dispatcher, id: &str) -> mpsc::Receiver<ParentNotice> {
    let (route_tx, _route_rx) = mpsc::channel(8);
    let (notice_tx, notice_rx) = mpsc::channel(PARENT_NOTICE_QUEUE);
    dispatcher.routes.insert(
        id.into(),
        WorkerHandle {
            route: route_tx,
            notices: notice_tx,
            cancel: None,
            hook_filter: None,
            reaped: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            prior_teardown_unverified: false,
        },
    );
    notice_rx
}

#[tokio::test]
async fn tc_49_06_parent_receives_ready_and_failed_child_notices_e2e() {
    let log_dir = tempfile::tempdir().unwrap();
    let log_path = log_dir.path().join("lead.log");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&log_path).await;

    let pass_child = harness
        .create_ticket(
            "Pass Child",
            "worker-fixture",
            "commit",
            Some(&parent_id),
            Some(verify_cmd(VERIFY_PASS_FIXTURE)),
        )
        .await;
    let fail_child = harness
        .create_ticket(
            "Fail Child",
            "worker-fixture",
            "commit",
            Some(&parent_id),
            Some(verify_cmd(VERIFY_FAIL_FIXTURE)),
        )
        .await;

    let lines = read_log_lines(&log_path, 2).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        current_log_lines(&log_path).len(),
        2,
        "parent must receive exactly one notice per finished child"
    );

    let pass_ticket = harness
        .wait_for_lane(&pass_child, |ticket| {
            matches!(ticket.lane, TicketLane::ReadyToMerge)
        })
        .await;
    let fail_ticket = harness
        .wait_for_lane(&fail_child, |ticket| {
            matches!(ticket.lane, TicketLane::Failed { .. })
        })
        .await;

    let parsed: Vec<Value> = lines.iter().map(|line| parse_notice(line)).collect();
    let pass_notice = parsed
        .iter()
        .find(|n| n["child_id"] == pass_child)
        .expect("ReadyToMerge notice for passing child");
    assert_eq!(pass_notice["status"], "ReadyToMerge");
    assert_eq!(pass_notice["title"], "Pass Child");
    assert_eq!(pass_notice["branch"], pass_ticket.branch_name);
    assert_eq!(pass_notice["verification"], "passed");
    assert!(pass_notice.get("error").is_none());
    assert!(pass_notice["diff"]["added"].as_u64().unwrap() > 0);
    assert_eq!(pass_notice["diff"]["files_changed"], 1);

    let fail_notice = parsed
        .iter()
        .find(|n| n["child_id"] == fail_child)
        .expect("Failed notice for failing child");
    assert_eq!(fail_notice["status"], "Failed");
    assert_eq!(fail_notice["title"], "Fail Child");
    assert_eq!(fail_notice["branch"], fail_ticket.branch_name);
    assert_eq!(fail_notice["verification"], "failed");
    assert!(!fail_notice["error"].as_str().unwrap_or_default().is_empty());
    assert!(fail_notice["diff"]["added"].as_u64().unwrap() > 0);
    assert_eq!(fail_notice["diff"]["files_changed"], 1);

    harness.finish().await;
}

#[tokio::test]
async fn tc_49_07_nonzero_exit_and_worker_io_error_notify_failed() {
    let log_dir = tempfile::tempdir().unwrap();
    let log_path = log_dir.path().join("lead.log");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&log_path).await;

    let fail_child = harness
        .create_ticket(
            "Exit Failure",
            "worker-fixture",
            "fail-exit",
            Some(&parent_id),
            Some(verify_cmd(VERIFY_PASS_FIXTURE)),
        )
        .await;

    let lines = read_log_lines(&log_path, 1).await;
    let notice = parse_notice(&lines[0]);
    assert_eq!(notice["child_id"], fail_child);
    assert_eq!(notice["status"], "Failed");
    assert_eq!(notice["verification"], "failed");
    assert_eq!(notice["error"], "worker did not exit successfully");
    harness.finish().await;

    // Also verify Dispatcher::finish_worker with Err(io::Error) (fail_ticket path).
    let (_root, _server, mut dispatcher) = unit_dispatcher();
    let mut parent_rx = insert_route(&mut dispatcher, "T-parent");
    let _child_rx = insert_route(&mut dispatcher, "T-io-child");
    seed_ticket(
        &dispatcher.events,
        "T-io-child",
        Some("T-parent"),
        TicketLane::Working {
            activity_summary: None,
        },
    );
    dispatcher
        .finish_worker(
            Ok(("T-io-child".into(), Err(io::Error::other("broken pipe")))),
            false,
        )
        .unwrap();
    let notice = parent_rx.try_recv().expect("I/O failure notice");
    let text = String::from_utf8(notice.format_pty_bytes()).unwrap();
    let json = parse_notice(text.trim_end_matches('\r'));
    assert_eq!(json["child_id"], "T-io-child");
    assert_eq!(json["status"], "Failed");
    assert_eq!(json["error"], "Ticket session I/O failed");
}

#[tokio::test]
async fn tc_49_08_no_verifier_and_self_parent_emit_no_notice() {
    let log_dir = tempfile::tempdir().unwrap();
    let log_path = log_dir.path().join("lead.log");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&log_path).await;

    let detached_child = harness
        .create_ticket(
            "No Verifier",
            "worker-fixture",
            "noop",
            Some(&parent_id),
            None,
        )
        .await;
    harness
        .wait_for_lane(&detached_child, |ticket| ticket.detached)
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        current_log_lines(&log_path).is_empty(),
        "detached child without verify_cmd must emit 0 notices"
    );
    harness.finish().await;

    // Self-parenting guard.
    let (_root, _server, mut dispatcher) = unit_dispatcher();
    let mut self_rx = insert_route(&mut dispatcher, "T-self");
    seed_ticket(
        &dispatcher.events,
        "T-self",
        Some("T-self"),
        TicketLane::ReadyToMerge,
    );
    dispatcher.notify_parent("T-self");
    assert!(
        self_rx.try_recv().is_err(),
        "self-parented ticket must not notify itself"
    );
}

#[tokio::test]
async fn tc_49_09_detached_parent_and_full_queue_do_not_block() {
    let (_root, _server, mut dispatcher) = unit_dispatcher();

    // (a) Missing/detached parent route.
    let _child_rx = insert_route(&mut dispatcher, "T-orphan");
    seed_ticket(
        &dispatcher.events,
        "T-orphan",
        Some("T-gone"),
        TicketLane::ReadyToMerge,
    );
    dispatcher
        .finish_worker(Ok(("T-orphan".into(), Ok(()))), false)
        .unwrap();

    // (b) Full parent notice queue.
    let mut parent_rx = insert_route(&mut dispatcher, "T-parent");
    for idx in 0..PARENT_NOTICE_QUEUE {
        let id = format!("T-fill-{idx}");
        seed_ticket(
            &dispatcher.events,
            &id,
            Some("T-parent"),
            TicketLane::ReadyToMerge,
        );
        dispatcher.notify_parent(&id);
    }
    let _overflow_rx = insert_route(&mut dispatcher, "T-overflow");
    seed_ticket(
        &dispatcher.events,
        "T-overflow",
        Some("T-parent"),
        TicketLane::ReadyToMerge,
    );
    dispatcher
        .finish_worker(Ok(("T-overflow".into(), Ok(()))), false)
        .unwrap();
    let mut drained = 0;
    while parent_rx.try_recv().is_ok() {
        drained += 1;
    }
    assert_eq!(drained, PARENT_NOTICE_QUEUE);
}

#[tokio::test]
async fn tc_49_10_shutdown_and_operator_removal_emit_no_notice() {
    // (a) Operator RemoveTicket emits no notice and actually removes state.
    let log_dir = tempfile::tempdir().unwrap();
    let remove_log = log_dir.path().join("lead-remove.log");
    let remove_ready = log_dir.path().join("child-remove.ready");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&remove_log).await;
    let active_child = harness
        .create_ticket(
            "Active Child",
            "worker-fixture",
            &format!("wait:{}", remove_ready.display()),
            Some(&parent_id),
            Some(verify_cmd(VERIFY_PASS_FIXTURE)),
        )
        .await;
    wait_for_path(&remove_ready).await;
    let removal = reply(route(
        &harness.queue,
        ClientRequest::RemoveTicket {
            ticket_id: active_child.clone(),
            cleanup_worktree: false,
            force: false,
            confirmation_token: None,
        },
    ))
    .await;
    match removal {
        ControlReply::RemoveResult { outcome } => {
            assert_eq!(outcome.status, RemoveStatus::Dismissed);
            assert!(outcome.state_removed);
        }
        other => panic!("expected RemoveResult, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        current_log_lines(&remove_log).is_empty(),
        "operator RemoveTicket must not notify parent"
    );
    harness.finish().await;

    // (b) Live Dispatcher shutdown with an active child completes cleanly with 0 notices.
    let shutdown_log = log_dir.path().join("lead-shutdown.log");
    let shutdown_ready = log_dir.path().join("child-shutdown.ready");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&shutdown_log).await;
    let _running_child = harness
        .create_ticket(
            "Shutdown Child",
            "worker-fixture",
            &format!("wait:{}", shutdown_ready.display()),
            Some(&parent_id),
            Some(verify_cmd(VERIFY_PASS_FIXTURE)),
        )
        .await;
    wait_for_path(&shutdown_ready).await;
    harness.finish().await;
    assert!(
        current_log_lines(&shutdown_log).is_empty(),
        "daemon shutdown must not send parent notice"
    );

    // (c) Guard branch: stop flag set even when shutting_down is false.
    let (_root, _server, mut dispatcher) = unit_dispatcher();
    let mut parent_rx = insert_route(&mut dispatcher, "T-parent");
    let _child_rx = insert_route(&mut dispatcher, "T-stopping");
    seed_ticket(
        &dispatcher.events,
        "T-stopping",
        Some("T-parent"),
        TicketLane::ReadyToMerge,
    );
    dispatcher.stop.send_replace(true);
    dispatcher
        .finish_worker(Ok(("T-stopping".into(), Ok(()))), false)
        .unwrap();
    assert!(
        parent_rx.try_recv().is_err(),
        "stop=true finish_worker must not send parent notice"
    );
}

#[tokio::test]
async fn tc_46_22_parent_receives_single_failed_notice_after_retry_exhaustion() {
    let log_dir = tempfile::tempdir().unwrap();
    let log_path = log_dir.path().join("lead-exhaust.log");
    let harness = NoticeHarness::start();
    let parent_id = harness.start_lead(&log_path).await;

    let fail_child = harness
        .create_ticket_with(
            "Exhaust Child",
            "worker-fixture",
            "commit",
            CreateTicketMode::Headless,
            Some(&parent_id),
            Some(verify_cmd(VERIFY_FAIL_FIXTURE)),
            Some(2),
        )
        .await;

    let lines = read_log_lines(&log_path, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        current_log_lines(&log_path).len(),
        1,
        "parent must receive exactly one notice after retry exhaustion"
    );

    let fail_ticket = harness
        .wait_for_lane(&fail_child, |ticket| {
            matches!(ticket.lane, TicketLane::Failed { .. })
        })
        .await;
    let TicketLane::Failed { error } = fail_ticket.lane else {
        unreachable!();
    };
    assert!(error.contains("exit code 1"), "error: {error}");
    assert!(error.contains("attempt 2/2"), "error: {error}");

    let notice = parse_notice(&lines[0]);
    assert_eq!(notice["child_id"], fail_child);
    assert_eq!(notice["status"], "Failed");
    assert_eq!(notice["verification"], "failed");
    let notice_err = notice["error"].as_str().unwrap();
    assert!(notice_err.contains("exit code 1"), "notice: {notice_err}");
    assert!(notice_err.contains("attempt 2/2"), "notice: {notice_err}");

    harness.finish().await;
}
