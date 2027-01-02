#![cfg(any(unix, windows))]

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, HookEvent, ServerEvent,
    TaskTicket, TicketLane,
};
use daemon::{
    admission::TrustedProject,
    local_ipc::{IpcServer, RoutedRequest, viewport::ViewportServer},
    ticket_session::{CreateSessionParams, TicketSession},
};
use serde::{Deserialize, Serialize};
use state_engine::{GoldfishDecision, GoldfishVerdict};
use tempfile::TempDir;
#[cfg(unix)]
use tokio::net::UnixStream as SessionClient;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as SessionClient;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

const SESSION_DEADLINE: Duration = Duration::from_secs(15);
const EXIT_WORKER: &str = "exit-worker";

#[derive(Debug, Serialize, Deserialize)]
struct ReviewerEvidence {
    cwd: String,
    entries: Vec<String>,
    argv: Vec<String>,
    env_keys: Vec<String>,
    env_values_contain_worktree: bool,
    verified_marker_present: bool,
    reviewer_id: String,
}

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

fn init_repo() -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-qb", "main"]);
    git(tmp.path(), &["config", "core.autocrlf", "false"]);
    git(
        tmp.path(),
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(tmp.path(), &["config", "user.name", "Fixture"]);
    fs::write(tmp.path().join("same.txt"), "base\n").unwrap();
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-qm", "base"]);
    tmp
}

#[test]
#[ignore = "subprocess fixture"]
fn afm47_session_worker() {
    let prompt = std::env::var("FLEET_CREATE_PROMPT").expect("fixture prompt");
    if Path::new(&prompt).is_dir() {
        wait_for_signal(Path::new(&prompt), EXIT_WORKER);
    } else if let Ok(root) = fs::read_to_string(".fleet-verify-signals") {
        let signals = PathBuf::from(root.trim());
        let mut n = 1usize;
        let out = loop {
            let candidate = signals.join(format!("received-critique-{n}.txt"));
            if !candidate.exists() {
                break candidate;
            }
            n += 1;
        };
        fs::write(out, prompt.as_bytes()).unwrap();
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm48_verify_fail_once() {
    let root = fs::read_to_string(".fleet-verify-signals").expect("verify signals path");
    let signals = PathBuf::from(root.trim());
    let marker = signals.join("verify-failed-once");
    if !marker.exists() {
        fs::write(&marker, b"1").unwrap();
        eprintln!("verify_fail_once: failing attempt 1");
        std::process::exit(1);
    }
    fs::write(signals.join("verified"), b"ok").unwrap();
}

#[test]
#[ignore = "subprocess fixture"]
fn afm47_verify_marker() {
    let root = fs::read_to_string(".fleet-verify-signals").expect("verify signals path");
    fs::write(PathBuf::from(root.trim()).join("verified"), b"ok").unwrap();
}

#[test]
#[ignore = "subprocess fixture"]
fn afm47_fake_reviewer() {
    run_fake_reviewer("fake-reviewer");
}

#[test]
#[ignore = "subprocess fixture"]
fn afm47_fake_reviewer_alt() {
    run_fake_reviewer("fake-reviewer-alt");
}

fn run_fake_reviewer(reviewer_id: &str) {
    let spec = fs::read_to_string("spec.md").expect("spec.md in sandbox");
    let signals_str = spec
        .split("## Prompt\n\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n## Constraints").next())
        .expect("prompt in spec.md")
        .trim();
    let signals = PathBuf::from(signals_str);
    let mode =
        fs::read_to_string(signals.join("reviewer-mode")).unwrap_or_else(|_| "approve".into());
    let worktree_hint = fs::read_to_string(signals.join("worktree-path")).unwrap_or_default();
    let worktree_hint = worktree_hint.trim();

    let mut entries: Vec<String> = fs::read_dir(".")
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();

    let mut env_keys = Vec::new();
    let mut env_values_contain_worktree = false;
    for (k, v) in std::env::vars() {
        env_keys.push(k);
        if !worktree_hint.is_empty() && v.contains(worktree_hint) {
            env_values_contain_worktree = true;
        }
    }

    let mut idx = 1usize;
    let ev_path = loop {
        let candidate = signals.join(format!("reviewer-evidence-{idx}.json"));
        if !candidate.exists() {
            break candidate;
        }
        idx += 1;
    };

    let evidence = ReviewerEvidence {
        cwd: std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        entries,
        argv: std::env::args().collect(),
        env_keys,
        env_values_contain_worktree,
        verified_marker_present: signals.join("verified").is_file(),
        reviewer_id: reviewer_id.to_owned(),
    };
    fs::write(&ev_path, serde_json::to_vec(&evidence).unwrap()).unwrap();

    match mode.trim() {
        "approve" => {
            println!(r#"{{"verdict":"APPROVE","summary":"clean diff","findings":[]}}"#);
        }
        "request_changes" | "request_changes_always" => {
            println!(
                r#"{{"verdict":"REQUEST_CHANGES","summary":"needs fixes","findings":[{{"file":"feat.txt","line":1,"severity":"major","message":"missing header","suggestion":"add header"}},{{"file":"feat.txt","line":null,"severity":"nit","message":"trailing space"}}]}}"#
            );
        }
        "request_changes_then_approve" => {
            if idx == 1 {
                println!(
                    r#"{{"verdict":"REQUEST_CHANGES","summary":"needs fixes","findings":[{{"file":"feat.txt","line":1,"severity":"major","message":"missing header","suggestion":"add header"}},{{"file":"feat.txt","line":null,"severity":"nit","message":"trailing space"}}]}}"#
                );
            } else {
                println!(r#"{{"verdict":"APPROVE","summary":"clean diff","findings":[]}}"#);
            }
        }
        "sleep_for_cancel" => {
            fs::write(signals.join("reviewer-started"), b"1").unwrap();
            std::thread::sleep(Duration::from_secs(30));
        }
        "malformed" => {
            println!("totally not json");
        }
        "malformed_once" => {
            if idx == 1 {
                println!("not json first");
            } else {
                println!(r#"{{"verdict":"APPROVE","summary":"ok after retry"}}"#);
            }
        }
        "mutate" => {
            fs::write("pwned.txt", b"should stay in sandbox").unwrap();
            let _ = Command::new("git").arg("status").output();
            println!(r#"{{"verdict":"APPROVE","summary":"mutated sandbox only"}}"#);
        }
        other => panic!("unknown reviewer mode: {other}"),
    }
}

fn wait_for_signal(signals: &Path, name: &str) {
    let path = signals.join(name);
    let deadline = Instant::now() + SESSION_DEADLINE * 2;
    while !path.is_file() {
        assert!(Instant::now() < deadline, "missing fixture signal {name}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn configure_harnesses(primary: &Path, config_toml: Option<&str>) {
    let binary = std::env::current_exe().unwrap();
    let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
    let worker_args =
        serde_json::to_string(&["--ignored", "--exact", "afm47_session_worker"]).unwrap();
    let rev_args = serde_json::to_string(&[
        "--ignored",
        "--exact",
        "afm47_fake_reviewer",
        "--nocapture",
        "{prompt}",
    ])
    .unwrap();
    let rev_alt_args = serde_json::to_string(&[
        "--ignored",
        "--exact",
        "afm47_fake_reviewer_alt",
        "--nocapture",
        "{prompt}",
    ])
    .unwrap();

    fs::create_dir_all(primary.join(".fleet")).unwrap();
    fs::write(
        primary.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.codex]\nbinary = {binary}\ninteractive_args = {worker_args}\nheadless_args = {worker_args}\nstrengths = []\ncost_tier = 'high'\n\
             [harnesses.fake-reviewer]\nbinary = {binary}\ninteractive_args = []\nheadless_args = {rev_args}\nstrengths = []\ncost_tier = 'low'\n\
             [harnesses.fake-reviewer-alt]\nbinary = {binary}\ninteractive_args = []\nheadless_args = {rev_alt_args}\nstrengths = []\ncost_tier = 'medium'\n\
             [harnesses.claude-code]\nbinary = 'fleet-afm47-missing-binary'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n\
             [harnesses.gemini-cli]\nbinary = 'fleet-afm47-missing-binary'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n\
             [harnesses.kilo-code]\nbinary = 'fleet-afm47-missing-binary'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n\
             [harnesses.opencode]\nbinary = 'fleet-afm47-missing-binary'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();
    if let Some(cfg) = config_toml {
        fs::write(primary.join(".fleet/config.toml"), cfg).unwrap();
    }
    git(primary, &["add", ".fleet"]);
    git(primary, &["commit", "-qm", "fixture harness"]);
}

fn verify_cmd_for(test_name: &str) -> String {
    let exe = std::env::current_exe().unwrap();
    let exe_str = exe.to_str().unwrap();
    #[cfg(unix)]
    let quoted = shell_words::quote(exe_str);
    #[cfg(windows)]
    let quoted = format!("\"{exe_str}\"");
    format!("{quoted} --ignored --exact {test_name}")
}

fn verify_marker_cmd() -> String {
    verify_cmd_for("afm47_verify_marker")
}

fn private_root() -> TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix("afm47-").tempdir().unwrap()
}

fn session_endpoint(root: &Path) -> OsString {
    #[cfg(unix)]
    {
        root.join("c.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        OsString::from(format!(
            r"\\.\pipe\afm47-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        ))
    }
}

async fn connect_events(endpoint: &OsStr) -> BufReader<SessionClient> {
    #[cfg(unix)]
    let client = SessionClient::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let client = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(endpoint)
        .unwrap();
    let mut events = BufReader::new(client);
    assert!(matches!(
        read_event(&mut events).await,
        ServerEvent::ActiveWorktreeCount { count: 0 }
    ));
    assert_eq!(
        read_event(&mut events).await,
        ServerEvent::ProjectChanged {
            project: None,
            recent_projects: vec![],
            revision: 0
        },
    );
    events
}

async fn read_event(events: &mut BufReader<SessionClient>) -> ServerEvent {
    let mut line = String::new();
    assert_ne!(
        tokio::time::timeout(SESSION_DEADLINE, events.read_line(&mut line))
            .await
            .expect("session IPC event timed out")
            .unwrap(),
        0,
        "session IPC closed"
    );
    serde_json::from_str::<ControlMessage<_>>(&line)
        .unwrap()
        .payload
}

async fn wait_for_lane(
    events: &mut BufReader<SessionClient>,
    ticket_id: &str,
    pred: impl Fn(&TicketLane) -> bool,
) -> TaskTicket {
    let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut line = String::new();
        let read = tokio::time::timeout(remaining, events.read_line(&mut line))
            .await
            .expect("timed out waiting for expected lane")
            .unwrap();
        assert_ne!(read, 0, "session IPC closed");
        if let ServerEvent::TicketUpdated { ticket } =
            serde_json::from_str::<ControlMessage<_>>(&line)
                .unwrap()
                .payload
            && ticket.id == ticket_id
            && pred(&ticket.lane)
        {
            return ticket;
        }
    }
}

struct TestSession {
    events: BufReader<SessionClient>,
    commands: mpsc::Sender<RoutedRequest>,
    ticket: String,
    worktree: PathBuf,
    state_dir: TempDir,
    signals: TempDir,
    session: JoinHandle<io::Result<()>>,
    session_shutdown: Option<oneshot::Sender<()>>,
    stop: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
    primary: TempDir,
    _root: TempDir,
}

impl TestSession {
    async fn start(
        goldfish_review: bool,
        verify_cmd: Option<&str>,
        config_toml: Option<&str>,
    ) -> Self {
        let primary = init_repo();
        configure_harnesses(primary.path(), config_toml);
        let root = private_root();
        let state_dir = private_root();
        let signals = private_root();
        let endpoint = session_endpoint(root.path());
        let server = IpcServer::bind_with_ticket_state(&endpoint, state_dir.path()).unwrap();
        let publisher = server.publisher();
        let viewport = ViewportServer::bind(&endpoint).unwrap();
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(server.run(async {
            let _ = shutdown.await;
        }));
        let mut events = connect_events(&endpoint).await;

        let admission = TicketSession::provision_and_start(
            &TrustedProject::new(primary.path()).unwrap(),
            CreateSessionParams {
                base: "main",
                harness: "codex",
                title: "AFM-47 fixture",
                prompt: signals.path().to_str().unwrap(),
                mode: CreateTicketMode::Headless,
                root: Some(root.path()),
                parent_id: None,
                verify_cmd,
                goldfish_review,
                max_retries: None,
            },
            (viewport.registry(), &publisher, &endpoint),
        )
        .unwrap();
        let ticket = admission.ticket.clone();
        let worktree = admission.worktree.path.clone();
        fs::write(
            signals.path().join("worktree-path"),
            worktree.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let (commands, requests) = mpsc::channel(16);
        let (session_shutdown, session_shutdown_rx) = oneshot::channel::<()>();
        let session = tokio::spawn(admission.session.run(
            requests,
            publisher,
            async move {
                let _ = session_shutdown_rx.await;
            },
        ));
        let started = wait_for_lane(&mut events, &ticket, |lane| {
            matches!(lane, TicketLane::Working { .. })
        })
        .await;
        assert_eq!(started.id, ticket);
        Self {
            events,
            commands,
            ticket,
            worktree,
            state_dir,
            signals,
            session,
            session_shutdown: Some(session_shutdown),
            stop,
            server,
            primary,
            _root: root,
        }
    }

    fn commit_feature(&self) {
        fs::write(self.worktree.join("feat.txt"), "feature\n").unwrap();
        fs::write(
            self.worktree.join(".fleet-verify-signals"),
            self.signals.path().to_string_lossy().as_bytes(),
        )
        .unwrap();
        git(
            &self.worktree,
            &["add", "feat.txt", ".fleet-verify-signals"],
        );
        git(&self.worktree, &["commit", "-qm", "feature"]);
    }

    fn set_reviewer_mode(&self, mode: &str) {
        fs::write(self.signals.path().join("reviewer-mode"), mode).unwrap();
    }

    fn signal_exit(&self) {
        fs::write(self.signals.path().join(EXIT_WORKER), b"exit").unwrap();
    }

    fn evidence(&self, index: usize) -> ReviewerEvidence {
        let path = self
            .signals
            .path()
            .join(format!("reviewer-evidence-{index}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn evidence_count(&self) -> usize {
        fs::read_dir(self.signals.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("reviewer-evidence-")
            })
            .count()
    }

    fn review_artifact_path(&self, attempt: u8) -> PathBuf {
        self.state_dir
            .path()
            .join(".fleet/artifacts")
            .join(&self.ticket)
            .join(format!("review-attempt-{attempt}.json"))
    }

    async fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.session.await;
        let _ = self.server.await;
    }
}

#[tokio::test]
async fn tc_47_30_approve_runs_after_verify_and_reaches_ready_to_merge() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), None).await;
    s.commit_feature();
    s.set_reviewer_mode("approve");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
    assert_eq!(s.evidence_count(), 1);
    assert!(s.evidence(1).verified_marker_present);

    let artifact = s.review_artifact_path(1);
    assert!(artifact.is_file());
    assert!(!artifact.starts_with(&s.worktree));
    let verdict: GoldfishVerdict = serde_json::from_slice(&fs::read(&artifact).unwrap()).unwrap();
    assert_eq!(verdict.verdict, GoldfishDecision::Approve);
    s.finish().await;
}

#[tokio::test]
async fn tc_47_31_request_changes_fails_ticket_and_persists_findings() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), Some("max_retries = 0\n")).await;
    s.commit_feature();
    s.set_reviewer_mode("request_changes");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        unreachable!();
    };
    assert!(error.starts_with("goldfish review requested changes (2 findings)"));

    let verdict: GoldfishVerdict =
        serde_json::from_slice(&fs::read(s.review_artifact_path(1)).unwrap()).unwrap();
    assert_eq!(verdict.verdict, GoldfishDecision::RequestChanges);
    assert_eq!(verdict.findings.len(), 2);
    s.finish().await;
}

#[tokio::test]
async fn tc_47_32_malformed_output_fails_closed_after_one_retry() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), None).await;
    s.commit_feature();
    s.set_reviewer_mode("malformed");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        unreachable!();
    };
    assert!(error.starts_with("goldfish review failed closed"));
    assert_eq!(s.evidence_count(), 2);
    assert!(!s.review_artifact_path(1).exists());
    s.finish().await;
}

#[tokio::test]
async fn tc_47_33_zero_context_proof_and_no_worktree_mutation() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), None).await;
    s.commit_feature();
    let head_before = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&s.worktree)
        .output()
        .unwrap()
        .stdout;
    s.set_reviewer_mode("mutate");
    s.signal_exit();

    let _ = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    let ev = s.evidence(1);
    assert_eq!(ev.entries, vec!["diff-attempt-1.patch", "spec.md"]);
    let cwd = PathBuf::from(&ev.cwd);
    assert!(!cwd.starts_with(s.primary.path()));
    assert!(!cwd.starts_with(&s.worktree));
    assert!(!cwd.starts_with(s.state_dir.path()));
    assert!(!cwd.exists());
    assert!(
        !ev.env_keys
            .iter()
            .any(|k| k.to_ascii_uppercase().starts_with("FLEET_"))
    );
    assert!(!ev.env_values_contain_worktree);
    let wt_str = s.worktree.to_string_lossy();
    assert!(!ev.argv.iter().any(|a| a.contains(wt_str.as_ref())));

    let head_after = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&s.worktree)
        .output()
        .unwrap()
        .stdout;
    assert_eq!(head_before, head_after);
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&s.worktree)
        .output()
        .unwrap()
        .stdout;
    assert!(status.is_empty());
    assert!(!s.worktree.join("pwned.txt").exists());
    s.finish().await;
}

#[tokio::test]
async fn tc_47_34_disabled_by_default_never_invokes_reviewer() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(false, Some(&verify), None).await;
    s.commit_feature();
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
    assert_eq!(s.evidence_count(), 0);
    assert!(!s.review_artifact_path(1).exists());
    s.finish().await;
}

#[tokio::test]
async fn tc_47_35_failing_verify_cmd_never_invokes_reviewer() {
    let mut s = TestSession::start(
        true,
        Some("git definitely-not-a-subcommand"),
        Some("max_retries = 0\n"),
    )
    .await;
    s.commit_feature();
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        unreachable!();
    };
    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&s.worktree)
        .output()
        .unwrap();
    assert!(
        error.starts_with("verification failed"),
        "unexpected error: {error}; status={}",
        String::from_utf8_lossy(&status_out.stdout)
    );
    assert_eq!(s.evidence_count(), 0);
    s.finish().await;
}

#[tokio::test]
async fn tc_47_36_enabled_without_verify_cmd_skips_review_and_never_merges() {
    let mut s = TestSession::start(true, None, None).await;
    s.commit_feature();
    s.signal_exit();

    let ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::InReview { .. })
    })
    .await;
    assert!(matches!(
        ticket.lane,
        TicketLane::InReview { attempt: 1, .. }
    ));
    let _ = s.stop.send(());
    let _ = s.session.await.unwrap();
    let _ = s.server.await;
    assert_eq!(
        fs::read_dir(s.signals.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("reviewer-evidence-")
            })
            .count(),
        0
    );
}

#[tokio::test]
async fn tc_47_37_config_opt_in_and_cross_harness_default_and_override() {
    let verify = verify_marker_cmd();
    let mut s1 = TestSession::start(false, Some(&verify), Some("goldfish_review = true\n")).await;
    s1.commit_feature();
    s1.set_reviewer_mode("approve");
    s1.signal_exit();
    let _ = wait_for_lane(&mut s1.events, &s1.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(s1.evidence(1).reviewer_id, "fake-reviewer");
    s1.finish().await;

    let mut s2 = TestSession::start(
        false,
        Some(&verify),
        Some("goldfish_review = true\nreviewer_harness = \"fake-reviewer-alt\"\n"),
    )
    .await;
    s2.commit_feature();
    s2.set_reviewer_mode("approve");
    s2.signal_exit();
    let _ = wait_for_lane(&mut s2.events, &s2.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(s2.evidence(1).reviewer_id, "fake-reviewer-alt");
    s2.finish().await;
}

#[tokio::test]
async fn tc_47_38_no_ready_reviewer_harness_rejects_admission_cleanly() {
    let primary = init_repo();
    configure_harnesses(
        primary.path(),
        Some("goldfish_review = true\nreviewer_harness = \"ghost\"\n"),
    );
    let root = private_root();
    let state_dir = private_root();
    let endpoint = session_endpoint(root.path());
    let server = IpcServer::bind_with_ticket_state(&endpoint, state_dir.path()).unwrap();
    let publisher = server.publisher();
    let viewport = ViewportServer::bind(&endpoint).unwrap();
    let (stop, shutdown) = oneshot::channel();
    let _server = tokio::spawn(server.run(async {
        let _ = shutdown.await;
    }));

    let res = TicketSession::provision_and_start(
        &TrustedProject::new(primary.path()).unwrap(),
        CreateSessionParams {
            base: "main",
            harness: "codex",
            title: "Ghost reviewer",
            prompt: "unused",
            mode: CreateTicketMode::Headless,
            root: Some(root.path()),
            parent_id: None,
            verify_cmd: None,
            goldfish_review: true,
            max_retries: None,
        },
        (viewport.registry(), &publisher, &endpoint),
    );
    let err = match res {
        Ok(_) => panic!("expected admission rejection for missing reviewer"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("ghost"));
    assert!(!state_dir.path().join(".fleet/artifacts").exists());
    let _ = stop.send(());
}

#[tokio::test]
async fn tc_47_39_stop_then_exit_reviews_lane_attempt() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), None).await;
    s.commit_feature();
    s.set_reviewer_mode("approve");

    let (reply_tx, reply_rx) = oneshot::channel();
    s.commands
        .send(RoutedRequest {
            request: ClientRequest::HookNotify {
                ticket_id: s.ticket.clone(),
                hook: HookEvent::Stop,
            },
            reply: reply_tx,
        })
        .await
        .unwrap();
    assert!(matches!(reply_rx.await.unwrap(), ControlReply::Ok { .. }));
    let _ = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;

    s.signal_exit();
    let _ = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(s.evidence_count(), 1);
    assert!(s.review_artifact_path(1).is_file());
    s.finish().await;
}

async fn collect_lanes_until(
    events: &mut BufReader<SessionClient>,
    ticket_id: &str,
    pred: impl Fn(&TicketLane) -> bool,
) -> (Vec<TicketLane>, TaskTicket) {
    let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut line = String::new();
        let read = tokio::time::timeout(remaining, events.read_line(&mut line))
            .await
            .expect("timed out waiting for expected lane")
            .unwrap();
        assert_ne!(read, 0, "session IPC closed");
        if let ServerEvent::TicketUpdated { ticket } =
            serde_json::from_str::<ControlMessage<_>>(&line)
                .unwrap()
                .payload
            && ticket.id == ticket_id
        {
            if seen.last() != Some(&ticket.lane) {
                seen.push(ticket.lane.clone());
            }
            if pred(&ticket.lane) {
                return (seen, ticket);
            }
        }
    }
}

#[tokio::test]
async fn tc_48_25_request_changes_loopback_relabels_and_approves() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), None).await;
    s.commit_feature();
    s.set_reviewer_mode("request_changes_then_approve");
    s.signal_exit();

    let (lanes, final_ticket) = collect_lanes_until(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
    let lanes: Vec<_> = lanes
        .into_iter()
        .skip_while(|l| matches!(l, TicketLane::Working { .. }))
        .collect();
    assert_eq!(
        lanes,
        vec![
            TicketLane::InReview {
                verifier: "project verify_cmd".into(),
                attempt: 1,
            },
            TicketLane::InReview {
                verifier: "goldfish-review".into(),
                attempt: 1,
            },
            TicketLane::Working {
                activity_summary: None,
            },
            TicketLane::InReview {
                verifier: "project verify_cmd".into(),
                attempt: 2,
            },
            TicketLane::InReview {
                verifier: "goldfish-review".into(),
                attempt: 2,
            },
            TicketLane::ReadyToMerge,
        ]
    );

    let received = fs::read_to_string(s.signals.path().join("received-critique-1.txt"))
        .expect("worker must receive formatted critique");
    let verdict1: GoldfishVerdict =
        serde_json::from_slice(&fs::read(s.review_artifact_path(1)).unwrap()).unwrap();
    let patch1 = fs::read_to_string(
        s.state_dir
            .path()
            .join(".fleet/artifacts")
            .join(&s.ticket)
            .join("diff-attempt-1.patch"),
    )
    .unwrap();
    let expected = state_engine::format_critique(
        &verdict1,
        &patch1,
        1,
        state_engine::MAX_AUTOFIX_PROMPT_BYTES,
    );
    assert_eq!(received, expected);
    assert_eq!(s.evidence_count(), 2);
    assert!(s.review_artifact_path(1).is_file());
    assert!(s.review_artifact_path(2).is_file());
    s.finish().await;
}

#[tokio::test]
async fn tc_48_26_shared_max_retries_across_verify_failure_and_review() {
    let verify = verify_cmd_for("afm48_verify_fail_once");
    let mut s = TestSession::start(true, Some(&verify), Some("max_retries = 3\n")).await;
    s.commit_feature();
    s.set_reviewer_mode("request_changes_always");
    s.signal_exit();

    let (lanes, final_ticket) = collect_lanes_until(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. } | TicketLane::ReadyToMerge)
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        panic!("expected Failed, got {:?}", final_ticket.lane);
    };
    assert!(
        error.starts_with("goldfish review requested changes (2 findings)"),
        "error: {error}"
    );
    assert!(error.contains("review-attempt-3.json"), "error: {error}");
    assert!(
        !s.review_artifact_path(1).exists(),
        "attempt 1 failed verify_cmd so reviewer must not run"
    );
    assert_eq!(s.evidence_count(), 2);
    assert!(lanes.contains(&TicketLane::InReview {
        verifier: "goldfish-review".into(),
        attempt: 2,
    }));
    assert!(lanes.contains(&TicketLane::InReview {
        verifier: "goldfish-review".into(),
        attempt: 3,
    }));
    s.finish().await;
}

#[tokio::test]
async fn tc_48_27_request_changes_exhaustion_transitions_to_failed_with_summary() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), Some("max_retries = 2\n")).await;
    s.commit_feature();
    s.set_reviewer_mode("request_changes_always");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        unreachable!();
    };
    assert!(
        error.starts_with("goldfish review requested changes (2 findings)"),
        "error: {error}"
    );
    assert!(error.contains("review-attempt-2.json"), "error: {error}");
    assert!(error.len() <= 512);
    assert_eq!(s.evidence_count(), 2);
    s.finish().await;
}

#[tokio::test]
async fn tc_48_28_max_retries_zero_fails_immediately_without_loopback() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), Some("max_retries = 0\n")).await;
    s.commit_feature();
    s.set_reviewer_mode("request_changes_always");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    assert!(matches!(final_ticket.lane, TicketLane::Failed { .. }));
    assert!(!s.signals.path().join("received-critique-1.txt").exists());
    assert!(s.review_artifact_path(1).is_file());
    assert_eq!(s.evidence_count(), 1);
    s.finish().await;
}

#[tokio::test]
async fn tc_48_29_fail_closed_and_shutdown_during_review_do_not_loopback() {
    let verify = verify_marker_cmd();
    let mut s = TestSession::start(true, Some(&verify), Some("max_retries = 3\n")).await;
    s.commit_feature();
    s.set_reviewer_mode("malformed");
    s.signal_exit();

    let final_ticket = wait_for_lane(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = final_ticket.lane else {
        unreachable!();
    };
    assert!(
        error.starts_with("goldfish review failed closed"),
        "error: {error}"
    );
    assert!(!s.signals.path().join("received-critique-1.txt").exists());
    assert_eq!(s.evidence_count(), 2);
    s.finish().await;

    let mut s2 = TestSession::start(true, Some(&verify), Some("max_retries = 3\n")).await;
    s2.commit_feature();
    s2.set_reviewer_mode("sleep_for_cancel");
    s2.signal_exit();

    let _ = wait_for_lane(&mut s2.events, &s2.ticket, |lane| {
        matches!(
            lane,
            TicketLane::InReview {
                verifier,
                attempt: 1,
            } if verifier == "goldfish-review"
        )
    })
    .await;
    let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
    while !s2.signals.path().join("reviewer-started").is_file() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "missing fixture signal reviewer-started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if let Some(tx) = s2.session_shutdown.take() {
        let _ = tx.send(());
    }
    let cancelled = wait_for_lane(&mut s2.events, &s2.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = cancelled.lane else {
        unreachable!();
    };
    // Note: 600s REVIEW_DEADLINE timeout fail-closed no-loopback is covered by
    // `lanes::tests::tc_48_29_review_timeout_fails_closed_without_loopback`.
    assert!(
        error.starts_with("verification cancelled")
            || error.starts_with("goldfish review cancelled"),
        "error: {error}"
    );
    assert!(!s2.signals.path().join("received-critique-1.txt").exists());
    s2.finish().await;
}

#[tokio::test]
async fn tc_48_30_goldfish_disabled_never_relabels_goldfish_review() {
    let verify = verify_cmd_for("afm48_verify_fail_once");
    let mut s = TestSession::start(false, Some(&verify), Some("max_retries = 2\n")).await;
    s.commit_feature();
    s.signal_exit();

    let (lanes, final_ticket) = collect_lanes_until(&mut s.events, &s.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
    let lanes: Vec<_> = lanes
        .into_iter()
        .skip_while(|l| matches!(l, TicketLane::Working { .. }))
        .collect();
    assert_eq!(s.evidence_count(), 0);
    assert!(!lanes.iter().any(|l| matches!(
        l,
        TicketLane::InReview { verifier, .. } if verifier == "goldfish-review"
    )));
    s.finish().await;
}
