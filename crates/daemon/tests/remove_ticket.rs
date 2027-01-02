#![cfg(any(unix, windows))]

use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, ProjectConfig,
    RemoveRefusalReason, RemoveStatus, RemoveTicketInspection, RemoveTicketOutcome, ServerEvent,
    TaskTicket, TicketDiff, TicketLane, TicketTelemetry, WorktreeOwnershipStatus,
};
use daemon::{
    admission::TrustedProject,
    dependency_reuse::DependencyReuse,
    local_ipc::{IpcServer, viewport::ViewportRegistry},
    project_state::ProjectState,
    session_dispatch::{self, DispatchConfig},
    ticket_session::{SessionOptions, TicketSession},
    worktree::{ProvisionedWorktree, provision},
};
use git2::{BranchType, Repository, Signature};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

#[cfg(unix)]
use tokio::net::UnixStream as Connection;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as Connection;

const ID: &str = "T-111";
const DEADLINE: Duration = Duration::from_secs(10);

struct Fixture {
    temp: TempDir,
    endpoint: OsString,
    repo: Repository,
    state: PathBuf,
    root: PathBuf,
    server: IpcServer,
}

impl Fixture {
    fn new(active_worker: bool) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm111-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let temp = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = temp.path().join("control").into_os_string();
        #[cfg(windows)]
        let endpoint = format!(
            r"\\.\pipe\afm111-{}-{}",
            std::process::id(),
            temp.path().file_name().unwrap().to_string_lossy()
        )
        .into();

        let checkout = temp.path().join("repo");
        let repo = Repository::init(&checkout).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        fs::write(checkout.join("tracked.txt"), "base\n").unwrap();
        if active_worker {
            let binary = std::env::current_exe().unwrap();
            let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
            fs::create_dir(checkout.join(".fleet")).unwrap();
            fs::write(
                checkout.join(".fleet/harnesses.toml"),
                format!("[harnesses.codex]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'running_pty_fixture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"),
            ).unwrap();
        }
        commit(&repo, "base");
        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        let server = IpcServer::bind_with_ticket_state(&endpoint, &state).unwrap();
        let root = temp.path().join("worktrees");
        Self {
            temp,
            endpoint,
            repo,
            state,
            root,
            server,
        }
    }

    fn provision(&self) -> ProvisionedWorktree {
        provision(
            self.repo.workdir().unwrap(),
            ID,
            "fixture",
            Some(&self.root),
        )
        .unwrap()
    }

    fn seed(&self, worktree: &ProvisionedWorktree, path: PathBuf, branch: &str) {
        self.seed_record(ID, path, branch);
        assert!(worktree.path.exists());
    }

    fn seed_record(&self, id: &str, path: PathBuf, branch: &str) {
        let publisher = self.server.publisher();
        publisher.register_ticket_workspace(id, path.clone());
        publisher
            .publish_current_ticket(TaskTicket {
                id: id.into(),
                parent_id: None,
                title: "Removal fixture".into(),
                harness_id: "codex".into(),
                branch_name: branch.into(),
                worktree_path: Some(path),
                detached: false,
                lane: TicketLane::ReadyToMerge,
                diff: TicketDiff {
                    added: 0,
                    removed: 0,
                    files_changed: 0,
                },
                telemetry: TicketTelemetry {
                    cost_usd: 0.0,
                    cache_hit_ratio: 0.0,
                },
            })
            .unwrap();
    }

    fn start(self, project: Option<&Path>) -> Running {
        self.start_with_session(project, None)
    }

    fn start_with_session(
        self,
        project: Option<&Path>,
        options: Option<SessionOptions>,
    ) -> Running {
        let Self {
            temp,
            endpoint,
            repo,
            state,
            root,
            server,
        } = self;
        let trusted =
            TrustedProject::new(project.unwrap_or_else(|| repo.workdir().unwrap())).unwrap();
        let events = server.publisher();
        let projects = ProjectState::initialize(&state, Some(trusted), &events).unwrap();
        let config = DispatchConfig {
            projects,
            worktree_root: root,
            ipc_endpoint: endpoint.clone(),
        };
        let registry = ViewportRegistry::default();
        let initial = options.map(|options| {
            let session = TicketSession::start(&options, registry.clone(), &endpoint).unwrap();
            events.register_ticket_workspace(
                &options.ticket,
                options.workspace.canonicalize().unwrap(),
            );
            session
        });
        let (stop, receive) = watch::channel(false);
        let (sender, requests) = mpsc::channel(16);
        let dispatcher = tokio::spawn(session_dispatch::run(
            initial,
            config,
            registry.clone(),
            requests,
            events,
            stopped(receive.clone()),
        ));
        let ipc = tokio::spawn(server.run_with_requests(stopped(receive), Some(sender)));
        Running {
            _temp: temp,
            endpoint,
            repo,
            state,
            stop,
            dispatcher,
            ipc,
            registry,
        }
    }
}

async fn stopped(mut receive: watch::Receiver<bool>) {
    let _ = receive.wait_for(|stop| *stop).await;
}

fn commit(repo: &Repository, message: &str) {
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        message,
        &tree,
        &parent.iter().collect::<Vec<_>>(),
    )
    .unwrap();
}

fn write_base_config(primary: &Path, base: &str) {
    fs::create_dir_all(primary.join(".fleet")).unwrap();
    fs::write(
        primary.join(".fleet/config.toml"),
        format!("base_branch = {base:?}\n"),
    )
    .unwrap();
}

struct Running {
    _temp: TempDir,
    endpoint: OsString,
    repo: Repository,
    state: PathBuf,
    stop: watch::Sender<bool>,
    dispatcher: JoinHandle<std::io::Result<()>>,
    ipc: JoinHandle<std::io::Result<()>>,
    registry: ViewportRegistry,
}

impl Running {
    async fn request(&self, request: ClientRequest) -> ControlReply {
        let mut stream = subscribe(&self.endpoint).await;
        let mut wire = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
        wire.push(b'\n');
        stream.write_all(&wire).await.unwrap();
        serde_json::from_value(frame(&mut stream, |value| value["response"].is_string()).await)
            .unwrap()
    }

    async fn inspect(&self, id: &str) -> RemoveTicketInspection {
        match self
            .request(ClientRequest::InspectRemoveTicket {
                ticket_id: id.into(),
            })
            .await
        {
            ControlReply::RemoveInspection { inspection } => inspection,
            reply => panic!("unexpected inspection reply: {reply:?}"),
        }
    }

    async fn remove(&self, id: &str, cleanup: bool, force: bool) -> RemoveTicketOutcome {
        let token = if cleanup && force {
            self.inspect(id).await.confirmation_token
        } else {
            None
        };
        self.remove_with_token(id, cleanup, force, token).await
    }

    async fn remove_with_token(
        &self,
        id: &str,
        cleanup: bool,
        force: bool,
        confirmation_token: Option<String>,
    ) -> RemoveTicketOutcome {
        match self
            .request(ClientRequest::RemoveTicket {
                ticket_id: id.into(),
                cleanup_worktree: cleanup,
                force,
                confirmation_token,
            })
            .await
        {
            ControlReply::RemoveResult { outcome } => outcome,
            reply => panic!("unexpected removal reply: {reply:?}"),
        }
    }

    fn ticket_state(&self, id: &str) -> Option<serde_json::Value> {
        let bytes = fs::read(self.state.join("state.json")).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        state["tickets"].get(id).cloned()
    }

    fn assert_ticket(&self, id: &str, present: bool) {
        assert_eq!(self.ticket_state(id).is_some(), present);
    }

    fn assert_git(&self, id: &str, worktree: &ProvisionedWorktree, presence: (bool, bool, bool)) {
        assert_eq!(worktree.path.exists(), presence.0);
        assert_eq!(
            self.repo.path().join("worktrees").join(id).exists(),
            presence.1
        );
        assert_eq!(
            self.repo
                .find_branch(&worktree.branch, BranchType::Local)
                .is_ok(),
            presence.2
        );
        assert_eq!(
            fs::read_to_string(self.repo.workdir().unwrap().join("tracked.txt")).unwrap(),
            "base\n"
        );
    }

    async fn stop(self) {
        Self::stop_tasks(self.stop, self.dispatcher, self.ipc).await;
    }

    async fn stop_tasks(
        stop: watch::Sender<bool>,
        dispatcher: JoinHandle<std::io::Result<()>>,
        ipc: JoinHandle<std::io::Result<()>>,
    ) {
        stop.send_replace(true);
        for task in [dispatcher, ipc] {
            timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
        }
    }

    async fn restart(self) -> Running {
        let Self {
            _temp: temp,
            endpoint,
            repo,
            state,
            stop,
            dispatcher,
            ipc,
            ..
        } = self;
        Self::stop_tasks(stop, dispatcher, ipc).await;
        let root = temp.path().join("worktrees");
        let server = IpcServer::bind_with_ticket_state(&endpoint, &state).unwrap();
        Fixture {
            temp,
            endpoint,
            repo,
            state,
            root,
            server,
        }
        .start(None)
    }
}

async fn subscribe(endpoint: &OsStr) -> BufReader<Connection> {
    #[cfg(unix)]
    let stream = Connection::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let stream = timeout(DEADLINE, async {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
                Ok(stream) => break stream,
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(5)).await
                }
                Err(error) => panic!("connect: {error}"),
            }
        }
    })
    .await
    .unwrap();
    BufReader::new(stream)
}

async fn frame(
    reader: &mut BufReader<Connection>,
    wanted: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    timeout(DEADLINE, async {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            let value = serde_json::from_str(&line).unwrap();
            if wanted(&value) {
                break value;
            }
        }
    })
    .await
    .expect("expected IPC frame")
}

async fn removed(reader: &mut BufReader<Connection>, id: &str) {
    let event = frame(reader, |frame| frame["event"] == "ticket_removed").await;
    assert_eq!(
        serde_json::from_value::<ControlMessage<ServerEvent>>(event)
            .unwrap()
            .payload,
        ServerEvent::TicketRemoved {
            ticket_id: id.into()
        },
    );
    frame(reader, |frame| {
        frame["event"] == "active_worktree_count" && frame["count"] == 0
    })
    .await;
}

fn seed(fixture: &Fixture) -> ProvisionedWorktree {
    let worktree = fixture.provision();
    fixture.seed(&worktree, worktree.path.clone(), &worktree.branch);
    worktree
}

fn assert_success(outcome: RemoveTicketOutcome, status: RemoveStatus, deleted: bool) {
    assert_eq!(outcome.status, status, "{outcome:?}");
    assert_eq!(
        (
            outcome.worktree_removed,
            outcome.branch_deleted,
            outcome.state_removed
        ),
        (deleted, deleted, true)
    );
}

#[tokio::test]
async fn tc_111_02_dismiss_preserves_worktree_and_branch() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let running = fixture.start(None);
    let mut events = subscribe(&running.endpoint).await;
    frame(&mut events, |frame| frame["event"] == "ticket_updated").await;
    assert_success(
        running.remove(ID, false, false).await,
        RemoveStatus::Dismissed,
        false,
    );
    removed(&mut events, ID).await;
    running.assert_ticket(ID, false);
    running.assert_git(ID, &worktree, (true, true, true));
    let mut late = subscribe(&running.endpoint).await;
    frame(&mut late, |frame| frame["event"] == "project_changed").await;
    let mut extra = String::new();
    assert!(
        timeout(Duration::from_millis(100), late.read_line(&mut extra))
            .await
            .is_err(),
        "{extra}"
    );
    running.stop().await;
}

#[tokio::test]
async fn tc_111_02_dismiss_allows_operator_session_ids() {
    let fixture = Fixture::new(false);
    let id = "T-live";
    let primary = fixture.repo.workdir().unwrap().to_owned();
    fixture.seed_record(id, primary.clone(), "main");
    let running = fixture.start(None);
    assert!(!running.inspect(id).await.can_cleanup);
    assert_success(
        running.remove(id, false, false).await,
        RemoveStatus::Dismissed,
        false,
    );
    running.assert_ticket(id, false);
    assert_eq!(
        fs::read_to_string(primary.join("tracked.txt")).unwrap(),
        "base\n"
    );
    running.stop().await;
}

#[tokio::test]
async fn tc_111_03_clean_delete_removes_worktree_branch_and_state() {
    let fixture = Fixture::new(false);
    let worktree = fixture.provision();
    // Earlier sessions saved the ticket ID as the branch label.
    fixture.seed(&worktree, worktree.path.clone(), ID);
    let running = fixture.start(None);
    let mut events = subscribe(&running.endpoint).await;
    frame(&mut events, |frame| frame["event"] == "ticket_updated").await;
    let summary = running.inspect(ID).await;
    assert!(summary.can_cleanup, "{summary:?}");
    assert_eq!(summary.ownership, WorktreeOwnershipStatus::Owned);
    assert!(!summary.requires_force_confirmation());
    assert_success(
        running.remove(ID, true, false).await,
        RemoveStatus::Removed,
        true,
    );
    removed(&mut events, ID).await;
    running.assert_ticket(ID, false);
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;
}

async fn assert_force_required(running: &Running, id: &str) {
    let outcome = running.remove(id, true, false).await;
    assert_eq!(outcome.status, RemoveStatus::Refused, "{outcome:?}");
    assert_eq!(
        outcome.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    assert!(!outcome.state_removed);
    running.assert_ticket(id, true);
}

#[tokio::test]
async fn tc_111_04_hidden_index_flags_require_force() {
    for flag in ["assume-unchanged", "skip-worktree"] {
        let fixture = Fixture::new(false);
        let worktree = seed(&fixture);
        let linked = Repository::open(&worktree.path).unwrap();
        let mut index = linked.index().unwrap();
        let tracked = Path::new("tracked.txt");
        let mut entry = index.get_path(tracked, 0).unwrap();
        if flag == "assume-unchanged" {
            entry.flags |= git2::IndexEntryFlag::VALID.bits();
        } else {
            entry.flags |= git2::IndexEntryFlag::EXTENDED.bits();
            entry.flags_extended |= git2::IndexEntryExtendedFlag::SKIP_WORKTREE.bits();
        }
        index.add(&entry).unwrap();
        index.write().unwrap();
        fs::write(worktree.path.join(tracked), "hidden change").unwrap();
        let running = fixture.start(None);

        let summary = running.inspect(ID).await;
        assert!(summary.tracked_check_indeterminate, "{flag}: {summary:?}");
        assert!(
            summary
                .warnings
                .iter()
                .any(|warning| warning.contains(flag))
        );
        assert_force_required(&running, ID).await;
        assert_eq!(
            fs::read_to_string(worktree.path.join(tracked)).unwrap(),
            "hidden change"
        );
        assert_success(
            running
                .remove_with_token(ID, true, true, summary.confirmation_token)
                .await,
            RemoveStatus::Removed,
            true,
        );
        running.stop().await;
    }
}

#[tokio::test]
async fn tc_111_04_force_requires_a_current_confirmation_token() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let notes = worktree.path.join("notes.txt");
    fs::write(&notes, "reviewed").unwrap();
    let running = fixture.start(None);
    let reviewed = running.inspect(ID).await;
    assert!(reviewed.confirmation_token.is_some());
    let missing = running.remove_with_token(ID, true, true, None).await;
    assert_eq!(
        missing.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    assert_eq!(missing.inspection.unwrap(), reviewed);

    fs::write(&notes, "new risk").unwrap();
    let stale = running
        .remove_with_token(ID, true, true, reviewed.confirmation_token.clone())
        .await;
    assert_eq!(
        stale.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    let refreshed = stale.inspection.unwrap();
    assert_eq!(refreshed.untracked_files, reviewed.untracked_files);
    assert_ne!(refreshed.confirmation_token, reviewed.confirmation_token);
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    assert_success(
        running
            .remove_with_token(ID, true, true, refreshed.confirmation_token)
            .await,
        RemoveStatus::Removed,
        true,
    );
    running.stop().await;
}

#[tokio::test]
async fn tc_111_04_confirmation_detects_same_path_unstaged_edit() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let tracked = worktree.path.join("tracked.txt");
    fs::write(&tracked, "first edit").unwrap();
    let running = fixture.start(None);
    let reviewed = running.inspect(ID).await;
    assert_eq!(reviewed.dirty_files, 1);
    fs::write(&tracked, "later edit").unwrap();
    let stale = running
        .remove_with_token(ID, true, true, reviewed.confirmation_token.clone())
        .await;
    assert_eq!(
        stale.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    let current = stale.inspection.unwrap();
    assert_eq!(current.dirty_files, reviewed.dirty_files);
    assert_ne!(current.confirmation_token, reviewed.confirmation_token);
    assert_eq!(fs::read_to_string(tracked).unwrap(), "later edit");
    running.assert_git(ID, &worktree, (true, true, true));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_04_new_detached_commit_requires_renewed_confirmation() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let linked = Repository::open(&worktree.path).unwrap();
    let original = linked.head().unwrap().target().unwrap();
    linked.set_head_detached(original).unwrap();
    let running = fixture.start(None);
    let reviewed = running.inspect(ID).await;
    assert!(reviewed.can_cleanup && reviewed.unmerged_check_indeterminate);
    assert_eq!((reviewed.dirty_files, reviewed.untracked_files), (0, 0));
    assert!(reviewed.confirmation_token.is_some());

    commit(&linked, "new detached commit");
    let detached = linked.head().unwrap().target().unwrap();
    assert!(linked.head_detached().unwrap());
    assert_ne!(detached, original);
    let result = running
        .remove_with_token(ID, true, true, reviewed.confirmation_token.clone())
        .await;
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    let refreshed = result.inspection.unwrap();
    assert_eq!((refreshed.dirty_files, refreshed.untracked_files), (0, 0));
    assert_ne!(refreshed.confirmation_token, reviewed.confirmation_token);
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    assert_eq!(linked.head().unwrap().target(), Some(detached));
    assert_eq!(
        linked.find_commit(detached).unwrap().message().unwrap(),
        "new detached commit"
    );
    running.stop().await;
}

#[tokio::test]
async fn tc_111_05_changed_project_config_protects_new_base_branch() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let primary = fixture.repo.workdir().unwrap().to_owned();
    let running = fixture.start(None);
    let reviewed = running.inspect(ID).await;
    assert_eq!(reviewed.base_branch.as_deref(), Some("main"));
    write_base_config(&primary, &worktree.branch);

    let result = running
        .remove_with_token(ID, true, true, reviewed.confirmation_token)
        .await;
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::InvalidBranchName)
    );
    assert_eq!(
        result.inspection.unwrap().base_branch.as_deref(),
        Some(worktree.branch.as_str())
    );
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    running.stop().await;
}

#[tokio::test]
async fn tc_111_05_symbolic_base_protects_underlying_ticket_branch() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let base = "refs/heads/stable";
    let target = format!("refs/heads/{}", worktree.branch);
    fixture
        .repo
        .reference_symbolic(base, &target, false, "fixture")
        .unwrap();
    let running = fixture.start(None);
    let reviewed = running.inspect(ID).await;
    assert!(reviewed.can_cleanup && reviewed.confirmation_token.is_some());
    write_base_config(running.repo.workdir().unwrap(), "stable");

    let result = running
        .remove_with_token(ID, true, true, reviewed.confirmation_token)
        .await;
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::InvalidBranchName)
    );
    let summary = result.inspection.unwrap();
    assert_eq!(summary.base_branch.as_deref(), Some("stable"));
    assert!(
        summary
            .cleanup_blocked_reason
            .unwrap()
            .contains("base reference chain")
    );
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    let resolved = running
        .repo
        .find_reference(base)
        .unwrap()
        .resolve()
        .unwrap();
    assert_eq!(resolved.name().unwrap(), target);
    drop(resolved);
    running.stop().await;
}

#[tokio::test]
async fn tc_111_04_dirty_and_untracked_refused_without_force() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    fs::write(worktree.path.join("tracked.txt"), "changed").unwrap();
    fs::create_dir(worktree.path.join("new")).unwrap();
    fs::write(worktree.path.join("new/notes"), "untracked").unwrap();
    let running = fixture.start(None);
    let summary = running.inspect(ID).await;
    assert_eq!((summary.dirty_files, summary.untracked_files), (1, 1));
    assert_force_required(&running, ID).await;
    running.assert_git(ID, &worktree, (true, true, true));
    assert_eq!(
        fs::read_to_string(worktree.path.join("new/notes")).unwrap(),
        "untracked"
    );
    assert_success(
        running.remove(ID, true, true).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_05_unmerged_commits_refused_without_force() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    fs::write(worktree.path.join("tracked.txt"), "committed change").unwrap();
    let linked = Repository::open(&worktree.path).unwrap();
    commit(&linked, "ticket commit");
    let tip = linked.head().unwrap().target().unwrap();
    drop(linked);
    let running = fixture.start(None);
    let summary = running.inspect(ID).await;
    assert_eq!(
        (
            summary.dirty_files,
            summary.untracked_files,
            summary.unmerged_commits
        ),
        (0, 0, 1)
    );
    assert_force_required(&running, ID).await;
    running.assert_git(ID, &worktree, (true, true, true));
    assert_eq!(
        running
            .repo
            .find_branch(&worktree.branch, BranchType::Local)
            .unwrap()
            .get()
            .target(),
        Some(tip)
    );
    assert_eq!(
        running.repo.find_commit(tip).unwrap().message(),
        Ok("ticket commit")
    );
    assert_success(
        running.remove(ID, true, true).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_06_ownership_lock_and_primary_guards_refuse_cleanup() {
    use WorktreeOwnershipStatus::{Foreign, Legacy, Locked, PrimaryOrOutsideRoot, ProjectMismatch};
    for expected in [
        Legacy,
        Foreign,
        Locked,
        PrimaryOrOutsideRoot,
        ProjectMismatch,
    ] {
        let fixture = Fixture::new(false);
        let worktree = fixture.provision();
        let primary = fixture.repo.workdir().unwrap().to_owned();
        let admin = fixture.repo.path().join("worktrees").join(ID);
        let receipt = admin.join("fleet-ownership.json");
        let other = fixture.temp.path().join("different");
        let stored_path = match expected {
            Legacy => {
                fs::remove_file(&receipt).unwrap();
                worktree.path.clone()
            }
            Foreign => {
                let mut content: serde_json::Value =
                    serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
                content["checkout"] = "not the ticket checkout".into();
                fs::write(&receipt, serde_json::to_vec(&content).unwrap()).unwrap();
                worktree.path.clone()
            }
            Locked => {
                fs::write(admin.join("locked"), "fixture").unwrap();
                worktree.path.clone()
            }
            PrimaryOrOutsideRoot => primary,
            ProjectMismatch => {
                let repo = Repository::init(&other).unwrap();
                repo.set_head("refs/heads/main").unwrap();
                commit(&repo, "unrelated");
                worktree.path.clone()
            }
            _ => unreachable!(),
        };
        fixture.seed(&worktree, stored_path, &worktree.branch);
        let running = fixture.start((expected == ProjectMismatch).then_some(other.as_path()));
        let summary = running.inspect(ID).await;
        assert_eq!(summary.ownership, expected, "{summary:?}");
        assert!(!summary.can_cleanup);
        let refusal = running.remove(ID, true, true).await;
        assert_eq!(refusal.status, RemoveStatus::Refused, "{refusal:?}");
        running.assert_ticket(ID, true);
        assert_success(
            running.remove(ID, false, false).await,
            RemoveStatus::Dismissed,
            false,
        );
        running.assert_git(ID, &worktree, (true, true, true));
        running.stop().await;
    }
}

#[tokio::test]
async fn tc_111_07_another_active_ticket_protects_shared_checkout() {
    for present in [true, false] {
        let fixture = Fixture::new(false);
        let worktree = seed(&fixture);
        let other = "operator-session";
        fixture.seed_record(other, worktree.path.clone(), &worktree.branch);
        if !present {
            fs::remove_dir_all(&worktree.path).unwrap();
        }
        let running = fixture.start(None);
        let summary = running.inspect(ID).await;
        assert!(!summary.can_cleanup);
        assert!(summary.cleanup_blocked_reason.unwrap().contains(other));
        let result = running.remove(ID, true, true).await;
        assert_eq!(
            result.refusal_reason,
            Some(RemoveRefusalReason::WorktreeLocked)
        );
        running.assert_git(ID, &worktree, (present, true, true));
        running.assert_ticket(ID, true);
        running.assert_ticket(other, true);
        running.stop().await;
    }
}

#[tokio::test]
async fn tc_111_07_live_descendant_workspace_blocks_forced_cleanup() {
    let fixture = Fixture::new(true);
    let worktree = seed(&fixture);
    let workspace = worktree.path.join("packages/app");
    fs::create_dir_all(workspace.join(".fleet")).unwrap();
    fs::copy(
        worktree.path.join(".fleet/harnesses.toml"),
        workspace.join(".fleet/harnesses.toml"),
    )
    .unwrap();
    let other = "operator-session";
    let running = fixture.start_with_session(
        None,
        Some(SessionOptions {
            workspace: workspace.clone(),
            ticket: other.into(),
            harness: "codex".into(),
        }),
    );
    wait_for_child(&workspace).await;
    assert!(running.registry.register(other, 10, 10).is_err());

    let result = running.remove(ID, true, true).await;
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::WorktreeLocked)
    );
    assert!(
        result
            .inspection
            .unwrap()
            .cleanup_blocked_reason
            .unwrap()
            .contains(other)
    );
    assert!(running.registry.register(other, 10, 10).is_err());
    assert_eq!(
        fs::read_to_string(workspace.join("child-ready")).unwrap(),
        "worker running"
    );
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    running.stop().await;
}

#[tokio::test]
async fn tc_111_08_ignored_nested_repository_is_preserved() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    fs::write(fixture.repo.path().join("info/exclude"), "/ignored/\n").unwrap();
    let nested_path = worktree.path.join("ignored/nested");
    fs::create_dir_all(&nested_path).unwrap();
    let nested = Repository::init(&nested_path).unwrap();
    fs::write(nested_path.join("unique.txt"), "unique repository contents").unwrap();
    commit(&nested, "unique commit");
    let tip = nested.head().unwrap().target().unwrap();
    drop(nested);
    let linked = Repository::open(&worktree.path).unwrap();
    assert!(
        linked
            .status_should_ignore(Path::new("ignored/nested/unique.txt"))
            .unwrap()
    );
    drop(linked);

    let running = fixture.start(None);
    let result = running.remove(ID, true, true).await;
    assert_eq!(result.status, RemoveStatus::Refused);
    assert!(
        result
            .inspection
            .unwrap()
            .cleanup_blocked_reason
            .unwrap()
            .contains("nested .git")
    );
    let nested = Repository::open(&nested_path).unwrap();
    assert_eq!(nested.head().unwrap().target(), Some(tip));
    assert!(nested.find_commit(tip).is_ok());
    assert_eq!(
        fs::read_to_string(nested_path.join("unique.txt")).unwrap(),
        "unique repository contents"
    );
    assert!(worktree.path.join("tracked.txt").is_file());
    running.assert_git(ID, &worktree, (true, true, true));
    running.stop().await;
}

#[test]
#[ignore = "direct PTY child fixture"]
fn running_pty_fixture() {
    fs::write("child-ready", "worker running").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

async fn wait_for_child(workspace: &Path) {
    timeout(DEADLINE, async {
        while !workspace.join("child-ready").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn start_worker(running: &Running) -> (String, ProvisionedWorktree) {
    let reply = running
        .request(ClientRequest::CreateTicket {
            title: "Live worker removal".into(),
            harness_id: "codex".into(),
            base_branch: "main".into(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(id),
    } = reply
    else {
        panic!("{reply:?}")
    };
    let summary = running.inspect(&id).await;
    assert!(summary.active_session && summary.can_cleanup, "{summary:?}");
    let path = PathBuf::from(summary.worktree_path.unwrap());
    wait_for_child(&path).await;
    assert!(path.join(".codex/hooks.json").exists());
    (
        id,
        ProvisionedWorktree {
            path,
            branch: summary.branch_name.unwrap(),
        },
    )
}

#[tokio::test]
async fn tc_111_07_active_pty_aborted_before_delete() {
    let running = Fixture::new(true).start(None);
    let mut events = subscribe(&running.endpoint).await;
    frame(&mut events, |frame| frame["event"] == "project_changed").await;
    let (id, worktree) = start_worker(&running).await;
    let dirty = running.inspect(&id).await;
    assert_eq!(
        dirty.untracked_files, 1,
        "managed hook must be excluded: {dirty:?}"
    );
    assert_force_required(&running, &id).await;
    assert!(running.inspect(&id).await.active_session);
    assert!(running.registry.register(&id, 10, 10).is_err());
    assert_success(
        running
            .remove_with_token(&id, true, true, dirty.confirmation_token)
            .await,
        RemoveStatus::Removed,
        true,
    );
    assert!(
        running.registry.register(&id, 10, 10).is_ok(),
        "viewport retired before reply"
    );
    removed(&mut events, &id).await;
    running.assert_git(&id, &worktree, (false, false, false));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_08_non_recursive_symlink_and_junction_preserves_target() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let primary = fixture.repo.workdir().unwrap();
    let source = primary.join("node_modules");
    fs::create_dir(&source).unwrap();
    let sentinel = source.join("sentinel.txt");
    fs::write(&sentinel, "shared dependency").unwrap();
    let config = ProjectConfig {
        junction_paths: vec!["node_modules".into()],
        ..ProjectConfig::default()
    };
    drop(
        DependencyReuse::prepare(
            primary,
            &worktree.path,
            &config,
            &fixture.temp.path().join("cargo-target"),
        )
        .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(worktree.path.join("node_modules/sentinel.txt")).unwrap(),
        "shared dependency"
    );
    let running = fixture.start(None);
    assert_success(
        running.remove(ID, true, true).await,
        RemoveStatus::Removed,
        true,
    );
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "shared dependency");
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_09_branch_deletion_waits_for_dir_and_reports_partial_failure() {
    let fixture = Fixture::new(false);
    let worktree = fixture.provision();
    fixture.seed(&worktree, worktree.path.clone(), "main");
    let running = fixture.start(None);
    let refusal = running.remove(ID, true, true).await;
    assert_eq!(
        refusal.refusal_reason,
        Some(RemoveRefusalReason::InvalidBranchName)
    );
    running.assert_git(ID, &worktree, (true, true, true));
    running.stop().await;

    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let other = provision(
        fixture.repo.workdir().unwrap(),
        "T-112",
        "other",
        Some(&fixture.root),
    )
    .unwrap();
    fs::write(
        fixture.repo.path().join("worktrees/T-112/HEAD"),
        format!("ref: refs/heads/{}\n", worktree.branch),
    )
    .unwrap();
    let running = fixture.start(None);
    let partial = running.remove(ID, true, false).await;
    assert_eq!(partial.status, RemoveStatus::PartialFailure, "{partial:?}");
    assert_eq!(
        (
            partial.worktree_removed,
            partial.branch_deleted,
            partial.state_removed
        ),
        (true, false, true)
    );
    assert!(
        partial
            .guidance
            .unwrap()
            .contains(&format!("git branch -D {}", worktree.branch))
    );
    running.assert_git(ID, &worktree, (false, false, true));
    assert!(other.path.join("tracked.txt").exists());
    running.assert_ticket(ID, false);
    running.stop().await;
}

#[tokio::test]
async fn tc_111_09_legacy_branch_substitution_is_refused() {
    for path_only_receipt in [true, false] {
        let fixture = Fixture::new(false);
        let worktree = fixture.provision();
        fixture.seed(&worktree, worktree.path.clone(), ID);
        let admin = fixture.repo.path().join("worktrees").join(ID);
        if path_only_receipt {
            let path = admin.join("fleet-ownership.json");
            let mut receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            receipt["version"] = 1.into();
            receipt.as_object_mut().unwrap().remove("branch");
            fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        }
        let substituted = "fleet/t-111-replacement";
        let commit = fixture.repo.head().unwrap().peel_to_commit().unwrap();
        let tip = commit.id();
        fixture.repo.branch(substituted, &commit, false).unwrap();
        drop(commit);
        fs::write(
            admin.join("HEAD"),
            format!("ref: refs/heads/{substituted}\n"),
        )
        .unwrap();
        let running = fixture.start(None);
        let refusal = running.remove(ID, true, true).await;
        assert_eq!(
            refusal.refusal_reason,
            Some(RemoveRefusalReason::InvalidBranchName)
        );
        running.assert_git(ID, &worktree, (true, true, true));
        running.assert_ticket(ID, true);
        assert_eq!(
            running
                .repo
                .find_branch(substituted, BranchType::Local)
                .unwrap()
                .get()
                .target(),
            Some(tip)
        );
        running.stop().await;
    }
}

#[tokio::test]
async fn tc_111_10_missing_checkout_preserves_staged_changes() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    fs::write(worktree.path.join("tracked.txt"), "staged").unwrap();
    let linked = Repository::open(&worktree.path).unwrap();
    let mut index = linked.index().unwrap();
    index.add_path(Path::new("tracked.txt")).unwrap();
    index.write().unwrap();
    drop(linked);
    fs::remove_dir_all(&worktree.path).unwrap();
    let running = fixture.start(None);
    assert_eq!(running.inspect(ID).await.dirty_files, 1);
    assert_force_required(&running, ID).await;
    running.assert_git(ID, &worktree, (false, true, true));
    assert_success(
        running.remove(ID, true, true).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_10_missing_checkout_binds_detached_index_to_confirmation() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let admin = fixture.repo.commondir().join("worktrees").join(ID);
    let index_path = admin.join("index");
    {
        let linked = Repository::open(&worktree.path).unwrap();
        linked
            .set_head_detached(linked.head().unwrap().target().unwrap())
            .unwrap();
        fs::write(worktree.path.join("tracked.txt"), "detached baseline").unwrap();
        commit(&linked, "detached baseline");
    }
    let head = fs::read(admin.join("HEAD")).unwrap();
    fs::remove_dir_all(&worktree.path).unwrap();
    let running = fixture.start(None);
    let baseline = running.inspect(ID).await;
    assert!(baseline.unmerged_check_indeterminate && !baseline.staged_check_indeterminate);
    assert_eq!(
        baseline.dirty_files, 0,
        "Compare the index with the detached commit"
    );

    let mut index = git2::Index::open(&index_path).unwrap();
    let mut entry = index.get_path(Path::new("tracked.txt"), 0).unwrap();
    entry.id = running.repo.blob(b"new staged content").unwrap();
    index.add(&entry).unwrap();
    index.write().unwrap();
    let result = running
        .remove_with_token(ID, true, true, baseline.confirmation_token)
        .await;
    assert_eq!(result.status, RemoveStatus::Refused, "{result:?}");
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    let refreshed = result.inspection.unwrap();
    assert_eq!(refreshed.dirty_files, 1);
    assert!(!refreshed.staged_check_indeterminate);
    assert_eq!(
        git2::Index::open(&index_path)
            .unwrap()
            .get_path(Path::new("tracked.txt"), 0)
            .unwrap()
            .id,
        entry.id
    );

    fs::write(&index_path, b"invalid index A").unwrap();
    let unreadable = running.inspect(ID).await;
    assert!(unreadable.staged_check_indeterminate);
    assert_eq!(
        running.inspect(ID).await.confirmation_token,
        unreadable.confirmation_token
    );
    fs::write(&index_path, b"invalid index B").unwrap();
    let result = running
        .remove_with_token(ID, true, true, unreadable.confirmation_token.clone())
        .await;
    assert_eq!(result.status, RemoveStatus::Refused, "{result:?}");
    assert_eq!(
        result.refusal_reason,
        Some(RemoveRefusalReason::RequiresForceConfirmation)
    );
    assert_ne!(
        result.inspection.unwrap().confirmation_token,
        unreadable.confirmation_token
    );
    assert_eq!(fs::read(&index_path).unwrap(), b"invalid index B");
    assert_eq!(fs::read(admin.join("HEAD")).unwrap(), head);
    assert!(admin.join("fleet-ownership.json").is_file());
    running.assert_git(ID, &worktree, (false, true, true));
    running.assert_ticket(ID, true);
    running.stop().await;
}

#[tokio::test]
async fn tc_111_10_partial_failure_and_already_missing_idempotency() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    fs::remove_dir_all(&worktree.path).unwrap();
    let running = fixture.start(None);
    assert_success(
        running.remove(ID, true, false).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.stop().await;

    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let Some(release) = lock_checkout_file(&worktree.path, &fixture.repo) else {
        return;
    };
    let running = fixture.start(None);
    let partial = running.remove(ID, true, true).await;
    release();
    assert_eq!(partial.status, RemoveStatus::PartialFailure, "{partial:?}");
    assert_eq!(
        (
            partial.worktree_removed,
            partial.branch_deleted,
            partial.state_removed
        ),
        (false, false, false)
    );
    assert!(
        partial
            .warnings
            .iter()
            .any(|warning| warning.contains("Could not fully remove"))
    );
    running.assert_git(ID, &worktree, (true, true, true));
    running.assert_ticket(ID, true);
    assert!(worktree.path.join(".git").is_file());
    assert_success(
        running.remove(ID, true, true).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.assert_ticket(ID, false);
    running.stop().await;
}

fn lock_checkout_file(checkout: &Path, repo: &Repository) -> Option<impl FnOnce() + use<>> {
    // Fault injection targets deletion rather than content inspection.
    fs::write(repo.path().join("info/exclude"), "/locked/\n").unwrap();
    let locked = checkout.join("locked");
    fs::create_dir(&locked).unwrap();
    let file = locked.join("file");
    fs::write(&file, "held").unwrap();
    #[cfg(unix)]
    let release = deny_directory_writes(&locked)?;
    #[cfg(windows)]
    let release = {
        use std::os::windows::fs::OpenOptionsExt;
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(file)
            .unwrap();
        move || drop(handle)
    };
    Some(release)
}

#[cfg(unix)]
fn deny_directory_writes(path: &Path) -> Option<impl FnOnce() + use<>> {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().is_root() {
        return None;
    }
    let path = path.to_owned();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
    Some(move || fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap())
}

#[tokio::test]
async fn tc_111_10_admin_relocation_failure_preserves_evidence_for_restart() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let parent = fixture.repo.path().join("worktrees");
    let admin = parent.join(ID);
    let records = ["fleet-ownership.json", "HEAD", "gitdir", "commondir"];
    let original = records.map(|name| fs::read(admin.join(name)).unwrap());
    #[cfg(unix)]
    let Some(release) = deny_directory_writes(&parent) else {
        return;
    };
    #[cfg(windows)]
    let release = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&admin)
            .unwrap();
        || drop(handle)
    };
    let running = fixture.start(None);
    let partial = running.remove(ID, true, false).await;
    release();
    assert_eq!(partial.status, RemoveStatus::PartialFailure, "{partial:?}");
    assert!(
        partial
            .warnings
            .iter()
            .any(|warning| warning.contains("quarantine Git metadata"))
    );
    assert!(!partial.state_removed && !partial.branch_deleted);
    running.assert_git(ID, &worktree, (false, true, true));
    assert_eq!(
        records.map(|name| fs::read(admin.join(name)).unwrap()),
        original
    );
    running.assert_ticket(ID, true);

    let running = running.restart().await;
    assert!(running.inspect(ID).await.can_cleanup);
    assert_success(
        running.remove(ID, true, false).await,
        RemoveStatus::Removed,
        true,
    );
    running.assert_git(ID, &worktree, (false, false, false));
    running.assert_ticket(ID, false);
    running.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn tc_111_10_admin_purge_failure_reports_the_quarantine_and_preserves_branch() {
    let fixture = Fixture::new(false);
    let worktree = seed(&fixture);
    let locked = fixture
        .repo
        .path()
        .join("worktrees")
        .join(ID)
        .join("locked-child");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("sentinel"), "quarantined").unwrap();
    let Some(_release) = deny_directory_writes(&locked) else {
        return;
    };
    let running = fixture.start(None);
    let partial = running.remove(ID, true, false).await;
    let quarantine = fs::read_dir(running.repo.path())
        .unwrap()
        .find_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("fleet-worktree-quarantine-")
                .then(|| entry.path().join(ID))
        })
        .expect("retained quarantine");
    let retained = quarantine.join("locked-child");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&retained, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(partial.status, RemoveStatus::PartialFailure, "{partial:?}");
    assert!(partial.worktree_removed && partial.state_removed && !partial.branch_deleted);
    assert!(
        partial
            .warnings
            .iter()
            .any(|warning| warning.contains(&*quarantine.to_string_lossy()))
    );
    assert_eq!(
        fs::read_to_string(retained.join("sentinel")).unwrap(),
        "quarantined"
    );
    running.assert_git(ID, &worktree, (false, false, true));
    running.stop().await;
}

#[tokio::test]
async fn tc_111_10_active_partial_failure_updates_lane_and_allows_dismissal() {
    let running = Fixture::new(true).start(None);
    let (id, worktree) = start_worker(&running).await;
    let mut events = subscribe(&running.endpoint).await;
    let Some(release) = lock_checkout_file(&worktree.path, &running.repo) else {
        running.stop().await;
        return;
    };
    let failed_event = frame(&mut events, |event| {
        event["event"] == "ticket_updated"
            && event["ticket"]["id"] == id
            && event["ticket"]["lane"]["type"] == "Failed"
    });
    let (partial, failed) = tokio::join!(running.remove(&id, true, true), failed_event);
    release();
    assert_eq!(partial.status, RemoveStatus::PartialFailure, "{partial:?}");
    assert!(!partial.worktree_removed && !partial.branch_deleted && !partial.state_removed);
    assert_eq!(
        running.ticket_state(&id).unwrap()["ticket"],
        failed["ticket"]
    );
    assert!(!running.inspect(&id).await.active_session);
    assert!(running.registry.register(&id, 10, 10).is_ok());
    running.assert_git(&id, &worktree, (true, true, true));

    let (dismissed, ()) =
        tokio::join!(running.remove(&id, false, false), removed(&mut events, &id));
    assert_success(dismissed, RemoveStatus::Dismissed, false);
    running.assert_ticket(&id, false);
    running.assert_git(&id, &worktree, (true, true, true));
    assert_eq!(
        fs::read_to_string(worktree.path.join("locked/file")).unwrap(),
        "held"
    );
    running.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn tc_43_05_unix_remove_ticket_reaps_process_group_before_worktree_delete() {
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process, test_kill_process};
    use std::time::Instant;

    struct PidGuard(Vec<Pid>);
    impl PidGuard {
        fn disarm(&mut self) {
            self.0.clear();
        }
    }
    impl Drop for PidGuard {
        fn drop(&mut self) {
            for pid in &self.0 {
                let _ = kill_process(*pid, Signal::KILL);
            }
        }
    }

    let markers = tempfile::tempdir().unwrap();
    let leader_file = markers.path().join("leader.pid");
    let child_file = markers.path().join("child.pid");

    let fixture = Fixture::new(false);
    let checkout = fixture.repo.workdir().unwrap();
    let script = r#"
trap '' TERM HUP
(
    trap '' TERM HUP
    n=0
    while [ "$n" -lt 600 ]; do
        touch grandchild-heartbeat
        n=$((n + 1))
        sleep 0.1
    done
) &
descendant=$!
printf '%s\n' "$$" > "$1"
printf '%s\n' "$descendant" > "$2"
printf 'ready\n' > child-ready
wait
"#;
    let args = vec![
        "-c".to_string(),
        script.to_string(),
        "afm43".to_string(),
        leader_file.to_str().unwrap().to_string(),
        child_file.to_str().unwrap().to_string(),
    ];
    let args_toml = serde_json::to_string(&args).unwrap();
    fs::create_dir(checkout.join(".fleet")).unwrap();
    fs::write(
        checkout.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.codex]\nbinary = \"/bin/sh\"\ninteractive_args = {args_toml}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();
    commit(&fixture.repo, "configure shell harness");

    let running = fixture.start(None);
    let reply = running
        .request(ClientRequest::CreateTicket {
            title: "Process group removal".into(),
            harness_id: "codex".into(),
            base_branch: "main".into(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(id),
    } = reply
    else {
        panic!("{reply:?}")
    };

    let summary = running.inspect(&id).await;
    assert!(summary.active_session && summary.can_cleanup, "{summary:?}");
    let worktree = ProvisionedWorktree {
        path: PathBuf::from(summary.worktree_path.unwrap()),
        branch: summary.branch_name.unwrap(),
    };

    wait_for_child(&worktree.path).await;
    timeout(DEADLINE, async {
        while !leader_file.is_file()
            || !child_file.is_file()
            || !worktree.path.join("grandchild-heartbeat").is_file()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let parse_pid = |path: &Path| {
        let raw: i32 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
        Pid::from_raw(raw).unwrap()
    };
    let leader = parse_pid(&leader_file);
    let child = parse_pid(&child_file);
    let mut guard = PidGuard(vec![leader, child]);

    kill_process(child, Signal::TERM).unwrap();
    assert_eq!(
        test_kill_process(child),
        Ok(()),
        "grandchild should ignore SIGTERM"
    );

    let dirty = running.inspect(&id).await;
    let before = Instant::now();
    let outcome = running
        .remove_with_token(&id, true, true, dirty.confirmation_token)
        .await;
    assert!(
        before.elapsed() >= Duration::from_millis(250),
        "{:?} elapsed before reaper grace",
        before.elapsed()
    );
    assert_success(outcome, RemoveStatus::Removed, true);
    assert!(!worktree.path.exists());
    assert_eq!(test_kill_process(leader), Err(Errno::SRCH));

    timeout(DEADLINE, async {
        loop {
            if test_kill_process(child) == Err(Errno::SRCH) {
                #[cfg(target_os = "linux")]
                {
                    let proc_path = format!("/proc/{}", child.as_raw_nonzero());
                    if !Path::new(&proc_path).exists() {
                        break;
                    }
                }
                #[cfg(not(target_os = "linux"))]
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "grandchild {} did not exit within {DEADLINE:?}",
            child.as_raw_nonzero()
        )
    });
    guard.disarm();

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!worktree.path.exists());
    running.assert_ticket(&id, false);
    running.assert_git(&id, &worktree, (false, false, false));
    running.stop().await;
}
