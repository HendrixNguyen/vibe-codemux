#![cfg(any(unix, windows))]

#[path = "support/session_fixture.rs"]
mod session_fixture;

use std::{
    fs,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, HookEvent, ServerEvent,
    TicketLane, TriageAction,
};
use daemon::{
    admission::TrustedProject,
    local_ipc::{IpcServer, RoutedRequest, viewport::ViewportServer},
    ticket_session::{CreateSessionParams, TicketSession},
};
use session_fixture::{
    SESSION_DEADLINE, connect_events, git, init_repo, private_root, session_endpoint, wait_for_lane,
};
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

#[test]
#[ignore = "subprocess fixture"]
fn afm46_interactive_worker() {
    let signals = PathBuf::from(std::env::var_os("FLEET_CREATE_PROMPT").expect("signals"));
    fs::write(signals.join("ready"), "1").unwrap();

    let reader_signals = signals.clone();
    std::thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 256];
        let mut acc = Vec::new();
        let mut count = 0usize;
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    acc.extend_from_slice(&buf[..n]);
                    fs::write(reader_signals.join("pty_received.bin"), &acc).unwrap();
                    let text = String::from_utf8_lossy(&acc);
                    let seen = text.matches("\x1b[201~").count();
                    while count < seen {
                        count += 1;
                        fs::write(
                            reader_signals.join(format!("autofix_received_{count}")),
                            "1",
                        )
                        .unwrap();
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + SESSION_DEADLINE * 2;
    let exit_marker = signals.join("exit-worker");
    while !exit_marker.is_file() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for exit-worker"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn git_dir(cwd: &Path) -> PathBuf {
    let out = Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success());
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { cwd.join(p) }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_headless_worker() {
    let prompt = std::env::var("FLEET_CREATE_PROMPT").unwrap_or_default();
    let cwd = std::env::current_dir().unwrap();
    let marker_link = git_dir(&cwd).join("afm46-marker-dir");
    let marker_dir = if !prompt.contains("[fleet auto-fix attempt") && Path::new(&prompt).is_dir() {
        fs::write(&marker_link, &prompt).unwrap();
        PathBuf::from(&prompt)
    } else {
        PathBuf::from(fs::read_to_string(&marker_link).expect("marker_link"))
    };

    let count_file = marker_dir.join("run_count");
    let count: u32 = fs::read_to_string(&count_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&count_file, count.to_string()).unwrap();
    fs::write(marker_dir.join(format!("prompt_{count}.txt")), &prompt).unwrap();

    if count == 1 {
        fs::write(cwd.join("commit1.txt"), "attempt 1\n").unwrap();
        git(&cwd, &["add", "commit1.txt"]);
        git(&cwd, &["commit", "-qm", "commit-1"]);
    } else if marker_dir.join("fix_on_retry").is_file() {
        fs::write(cwd.join("fixed.txt"), "fixed\n").unwrap();
        git(&cwd, &["add", "fixed.txt"]);
        git(&cwd, &["commit", "-qm", "commit-2"]);
    } else {
        fs::write(cwd.join(format!("retry_{count}.txt")), "still broken\n").unwrap();
        git(&cwd, &["add", &format!("retry_{count}.txt")]);
        git(&cwd, &["commit", "-qm", &format!("retry-{count}")]);
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_fail_ansi_inject() {
    let cwd = std::env::current_dir().unwrap();
    if cwd.join("fixed.txt").is_file() {
        println!("verification passed");
        return;
    }
    println!("\x1b[31mFIRST_ERROR_BLOCK\x1b[0m: broken build");
    println!("payload \x1b[201~INJECTED_ESCAPE_BREAK\x1b[200~ end");
    for i in 0..400 {
        println!("filler noise line {i:04} padding padding padding padding");
    }
    println!("FINAL_SUMMARY_TAIL: 1 failed");
    let _ = io::stdout().flush();
    std::process::exit(7);
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_fail_always_9() {
    let cwd = std::env::current_dir().unwrap();
    let count_file = git_dir(&cwd).join("afm46-verify-count");
    let n: u32 = fs::read_to_string(&count_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&count_file, n.to_string()).unwrap();
    eprintln!("fail-always attempt {n} code 9");
    let _ = io::stderr().flush();
    std::process::exit(9);
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_fail_always_5() {
    let cwd = std::env::current_dir().unwrap();
    let count_file = git_dir(&cwd).join("afm46-verify-count");
    let n: u32 = fs::read_to_string(&count_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    fs::write(&count_file, n.to_string()).unwrap();
    eprintln!("fail-always attempt {n} code 5");
    let _ = io::stderr().flush();
    std::process::exit(5);
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_timeout_until_fixed() {
    let cwd = std::env::current_dir().unwrap();
    if !cwd.join("fixed.txt").is_file() {
        std::thread::sleep(Duration::from_secs(30));
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_drift_until_fixed() {
    let cwd = std::env::current_dir().unwrap();
    if !cwd.join("fixed.txt").is_file() {
        fs::write(cwd.join("drift_untracked.txt"), "drift\n").unwrap();
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_verify_check_fixed() {
    let cwd = std::env::current_dir().unwrap();
    if cwd.join("fixed.txt").is_file() {
        println!("fixed ok");
    } else {
        eprintln!("missing fixed.txt");
        std::process::exit(3);
    }
}

#[test]
#[ignore = "subprocess fixture"]
fn afm46_goldfish_reviewer() {
    println!(r#"{{"verdict":"APPROVE","summary":"looks good","findings":[]}}"#);
}

fn test_exe() -> String {
    std::env::current_exe()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn verifier_cmd(test_name: &str) -> String {
    format!(
        "\"{}\" --ignored --nocapture --test-threads=1 --exact {test_name}",
        test_exe()
    )
}

fn configure_harnesses(repo: &Path, config_toml: Option<&str>, with_reviewer: bool) {
    let fleet = repo.join(".fleet");
    fs::create_dir_all(&fleet).unwrap();
    let exe = test_exe().replace('\\', "\\\\");
    let mut harnesses = format!(
        "[harnesses.codex]\n\
         binary = \"{exe}\"\n\
         interactive_args = [\"--ignored\", \"--nocapture\", \"--test-threads=1\", \"--exact\", \"afm46_interactive_worker\"]\n\
         headless_args = [\"--ignored\", \"--nocapture\", \"--test-threads=1\", \"--exact\", \"afm46_headless_worker\"]\n\
         prompt_env_var = \"FLEET_CREATE_PROMPT\"\n\
         strengths = []\n\
         cost_tier = \"low\"\n\
         supports_hook_flag = false\n"
    );
    if with_reviewer {
        harnesses.push_str(&format!(
            "\n[harnesses.claude]\n\
             binary = \"{exe}\"\n\
             interactive_args = [\"--ignored\", \"--nocapture\", \"--test-threads=1\", \"--exact\", \"afm46_interactive_worker\"]\n\
             headless_args = [\"--ignored\", \"--nocapture\", \"--test-threads=1\", \"--exact\", \"afm46_goldfish_reviewer\"]\n\
             prompt_env_var = \"FLEET_CREATE_PROMPT\"\n\
             strengths = []\n\
             cost_tier = \"low\"\n\
             supports_hook_flag = false\n"
        ));
    }
    fs::write(fleet.join("harnesses.toml"), harnesses).unwrap();
    git(repo, &["add", ".fleet/harnesses.toml"]);

    if let Some(cfg) = config_toml {
        fs::write(fleet.join("config.toml"), cfg).unwrap();
        git(repo, &["add", ".fleet/config.toml"]);
    }
    git(repo, &["commit", "-qm", "configure afm46 fixtures"]);
}

struct LoopbackHarness {
    events: BufReader<SessionClient>,
    commands: mpsc::Sender<RoutedRequest>,
    ticket: String,
    worktree: PathBuf,
    state_dir: TempDir,
    signals: TempDir,
    session: JoinHandle<io::Result<()>>,
    stop: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
    primary: TempDir,
    _root: TempDir,
}

impl LoopbackHarness {
    async fn start(
        mode: CreateTicketMode,
        verify_cmd: Option<&str>,
        config_toml: Option<&str>,
        max_retries: Option<u32>,
        goldfish_review: bool,
    ) -> Self {
        let primary = init_repo();
        configure_harnesses(primary.path(), config_toml, goldfish_review);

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
                title: "AFM-46 loopback",
                prompt: signals.path().to_str().unwrap(),
                mode,
                root: Some(root.path()),
                parent_id: None,
                verify_cmd,
                goldfish_review,
                max_retries,
            },
            (viewport.registry(), &publisher, &endpoint),
        )
        .unwrap();
        let ticket = admission.ticket.clone();
        let worktree = admission.worktree.path.clone();
        let (commands, requests) = mpsc::channel(16);
        let session = tokio::spawn(admission.session.run(requests, publisher, async {
            std::future::pending::<()>().await
        }));
        wait_for_lane(&mut events, &ticket, |lane| {
            matches!(lane, TicketLane::Working { .. })
        })
        .await;

        Self {
            events,
            commands,
            ticket,
            worktree,
            state_dir,
            signals,
            session,
            stop,
            server,
            primary,
            _root: root,
        }
    }

    async fn send_stop(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(RoutedRequest {
                request: ClientRequest::HookNotify {
                    ticket_id: self.ticket.clone(),
                    hook: HookEvent::Stop,
                },
                reply: reply_tx,
            })
            .await
            .unwrap();
        assert!(matches!(reply_rx.await.unwrap(), ControlReply::Ok { .. }));
    }

    async fn send_abort(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(RoutedRequest {
                request: ClientRequest::TriageAction {
                    ticket_id: self.ticket.clone(),
                    action: TriageAction::AbortTicket,
                },
                reply: reply_tx,
            })
            .await
            .unwrap();
        assert!(matches!(reply_rx.await.unwrap(), ControlReply::Ok { .. }));
    }

    async fn wait_signal(&self, name: &str) {
        let path = self.signals.path().join(name);
        let deadline = Instant::now() + SESSION_DEADLINE;
        while !path.is_file() {
            assert!(Instant::now() < deadline, "timed out waiting for {name}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn signal_exit(&self) {
        fs::write(self.signals.path().join("exit-worker"), "1").unwrap();
    }

    fn verification_log_path(&self) -> PathBuf {
        self.state_dir
            .path()
            .join(".fleet/artifacts")
            .join(&self.ticket)
            .join("verification.log")
    }

    async fn finish_and_count_pty_exited(mut self) -> usize {
        let _ = fs::write(self.signals.path().join("exit-worker"), "1");
        let res = tokio::time::timeout(SESSION_DEADLINE, self.session)
            .await
            .expect("session did not finish")
            .unwrap();
        res.unwrap();
        let _ = self.stop.send(());
        let _ = self.server.await;
        let mut count = 0usize;
        let mut line = String::new();
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(200), self.events.read_line(&mut line)).await
        {
            if n == 0 {
                break;
            }
            if let Ok(msg) = serde_json::from_str::<ControlMessage<ServerEvent>>(&line)
                && matches!(
                    msg.payload,
                    ServerEvent::PtyExited { ref ticket_id, .. } if ticket_id == &self.ticket
                )
            {
                count += 1;
            }
            line.clear();
        }
        drop(self.primary);
        count
    }

    async fn finish(self) {
        let _ = self.finish_and_count_pty_exited().await;
    }
}

#[tokio::test]
async fn tc_46_13_interactive_live_pty_loopback_fail_then_pass() {
    let cmd = verifier_cmd("afm46_verify_fail_ansi_inject");
    let mut h =
        LoopbackHarness::start(CreateTicketMode::Interactive, Some(&cmd), None, None, false).await;
    h.wait_signal("ready").await;

    fs::write(h.worktree.join("broken.txt"), "broken\n").unwrap();
    git(&h.worktree, &["add", "broken.txt"]);
    git(&h.worktree, &["commit", "-qm", "broken"]);

    h.send_stop().await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::Working { .. })
    })
    .await;
    h.wait_signal("autofix_received_1").await;

    let raw = fs::read(h.signals.path().join("pty_received.bin")).unwrap();
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(raw.len() <= 4096);
    assert!(text.starts_with("\x1b[200~"), "text: {text:?}");
    assert!(text.contains("\x1b[201~"), "text: {text:?}");
    assert_eq!(text.matches("\x1b[201~").count(), 1);
    assert!(!text.contains("INJECTED_ESCAPE_BREAK\x1b"));
    assert!(text.contains("1/3"));
    assert!(text.contains("exit code 7"));
    assert!(text.contains("FIRST_ERROR_BLOCK"));
    assert!(text.contains("FINAL_SUMMARY_TAIL"));
    assert!(text.contains("verification.log"));

    fs::write(h.worktree.join("fixed.txt"), "fixed\n").unwrap();
    git(&h.worktree, &["add", "fixed.txt"]);
    git(&h.worktree, &["commit", "-qm", "fix"]);

    h.send_stop().await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 2, .. })
    })
    .await;
    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);

    let log = fs::read_to_string(h.verification_log_path()).unwrap();
    assert!(log.contains("=== Attempt 1 ==="));
    assert!(log.contains("=== Attempt 2 ==="));

    h.finish().await;
}

#[tokio::test]
async fn tc_46_14_dirty_worktree_commit_reminder_loopback() {
    let cmd = verifier_cmd("afm46_verify_check_fixed");
    let mut h =
        LoopbackHarness::start(CreateTicketMode::Interactive, Some(&cmd), None, None, false).await;
    h.wait_signal("ready").await;

    // Committed fixed.txt so verify_cmd exits 0, plus an uncommitted file -> dirty == true.
    fs::write(h.worktree.join("fixed.txt"), "fixed\n").unwrap();
    git(&h.worktree, &["add", "fixed.txt"]);
    git(&h.worktree, &["commit", "-qm", "fixed"]);
    fs::write(h.worktree.join("uncommitted.txt"), "wip\n").unwrap();

    h.send_stop().await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::Working { .. })
    })
    .await;
    h.wait_signal("autofix_received_1").await;

    let text =
        String::from_utf8(fs::read(h.signals.path().join("pty_received.bin")).unwrap()).unwrap();
    assert!(text.contains("uncommitted"));
    assert!(text.contains("commit"));

    git(&h.worktree, &["add", "uncommitted.txt"]);
    git(&h.worktree, &["commit", "-qm", "commit wip"]);

    h.send_stop().await;
    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);
    h.finish().await;
}

#[tokio::test]
async fn tc_46_15_timeout_loopback_then_pass() {
    let cmd = verifier_cmd("afm46_verify_timeout_until_fixed");
    let mut h = LoopbackHarness::start(
        CreateTicketMode::Interactive,
        Some(&cmd),
        Some("verify_timeout_secs = 1\n"),
        None,
        false,
    )
    .await;
    h.wait_signal("ready").await;

    fs::write(h.worktree.join("hang.txt"), "hang\n").unwrap();
    git(&h.worktree, &["add", "hang.txt"]);
    git(&h.worktree, &["commit", "-qm", "hang"]);

    h.send_stop().await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::Working { .. })
    })
    .await;
    h.wait_signal("autofix_received_1").await;

    let text =
        String::from_utf8(fs::read(h.signals.path().join("pty_received.bin")).unwrap()).unwrap();
    assert!(text.contains("timed out after 1s"));

    fs::write(h.worktree.join("fixed.txt"), "fixed\n").unwrap();
    git(&h.worktree, &["add", "fixed.txt"]);
    git(&h.worktree, &["commit", "-qm", "fix timeout"]);

    h.send_stop().await;
    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);
    h.finish().await;
}

#[tokio::test]
async fn tc_46_16_post_snapshot_drift_loopback_then_pass() {
    let cmd = verifier_cmd("afm46_verify_drift_until_fixed");
    let mut h =
        LoopbackHarness::start(CreateTicketMode::Interactive, Some(&cmd), None, None, false).await;
    h.wait_signal("ready").await;

    fs::write(h.worktree.join("base.txt"), "base\n").unwrap();
    git(&h.worktree, &["add", "base.txt"]);
    git(&h.worktree, &["commit", "-qm", "base change"]);

    h.send_stop().await;
    wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::Working { .. })
    })
    .await;
    h.wait_signal("autofix_received_1").await;

    let text =
        String::from_utf8(fs::read(h.signals.path().join("pty_received.bin")).unwrap()).unwrap();
    assert!(text.contains("modified the worktree"));

    let _ = fs::remove_file(h.worktree.join("drift_untracked.txt"));
    fs::write(h.worktree.join("fixed.txt"), "fixed\n").unwrap();
    git(&h.worktree, &["add", "fixed.txt"]);
    git(&h.worktree, &["commit", "-qm", "fix drift"]);

    h.send_stop().await;
    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);
    h.finish().await;
}

#[tokio::test]
async fn tc_46_18_headless_respawn_in_same_worktree_preserves_commits() {
    let cmd = verifier_cmd("afm46_verify_check_fixed");
    let mut h =
        LoopbackHarness::start(CreateTicketMode::Headless, Some(&cmd), None, None, false).await;
    fs::write(h.signals.path().join("fix_on_retry"), "1").unwrap();

    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);

    assert_eq!(
        fs::read_to_string(h.signals.path().join("run_count")).unwrap(),
        "2"
    );
    let p2 = fs::read_to_string(h.signals.path().join("prompt_2.txt")).unwrap();
    assert!(p2.contains("[fleet auto-fix attempt 1/3]"));
    assert!(p2.contains("exit code 3"));
    assert!(h.worktree.join("commit1.txt").is_file());
    assert!(h.worktree.join("fixed.txt").is_file());

    let log_out = Command::new("git")
        .args(["log", "--oneline", "-n", "5"])
        .current_dir(&h.worktree)
        .output()
        .unwrap();
    let log_str = String::from_utf8_lossy(&log_out.stdout);
    assert!(log_str.contains("commit-1"));
    assert!(log_str.contains("commit-2"));

    assert_eq!(h.finish_and_count_pty_exited().await, 1);
}

#[tokio::test]
async fn tc_46_19_retry_exhaustion_and_per_ticket_zero_override() {
    // (a) Project max_retries = 2 -> fails at attempt 2/2, never runs attempt 3.
    let cmd_a = verifier_cmd("afm46_verify_fail_always_9");
    let mut h_a = LoopbackHarness::start(
        CreateTicketMode::Headless,
        Some(&cmd_a),
        Some("max_retries = 2\n"),
        None,
        false,
    )
    .await;

    let failed_a = wait_for_lane(&mut h_a.events, &h_a.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = failed_a.lane else {
        unreachable!();
    };
    assert!(error.contains("exit code 9"), "error: {error}");
    assert!(error.contains("attempt 2/2"), "error: {error}");
    assert!(error.contains("verification.log"), "error: {error}");
    assert_eq!(
        fs::read_to_string(git_dir(&h_a.worktree).join("afm46-verify-count")).unwrap(),
        "2"
    );
    h_a.finish().await;

    // (b) Per-ticket max_retries = Some(0) overrides project max_retries = 3.
    let cmd_b = verifier_cmd("afm46_verify_fail_always_5");
    let mut h_b = LoopbackHarness::start(
        CreateTicketMode::Headless,
        Some(&cmd_b),
        Some("max_retries = 3\n"),
        Some(0),
        false,
    )
    .await;

    let failed_b = wait_for_lane(&mut h_b.events, &h_b.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = failed_b.lane else {
        unreachable!();
    };
    assert!(error.contains("exit code 5"), "error: {error}");
    assert!(error.contains("attempt 1/0"), "error: {error}");
    assert_eq!(
        fs::read_to_string(git_dir(&h_b.worktree).join("afm46-verify-count")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(h_b.signals.path().join("run_count")).unwrap(),
        "1"
    );
    h_b.finish().await;
}

#[tokio::test]
async fn tc_46_20_abort_race_cancels_live_and_headless_loopback() {
    // (a) Interactive AbortTicket mid-verifier -> immediate Failed, zero PTY auto-fix writes.
    let cmd = verifier_cmd("afm46_verify_timeout_until_fixed");
    let mut h_int = LoopbackHarness::start(
        CreateTicketMode::Interactive,
        Some(&cmd),
        None,
        Some(3),
        false,
    )
    .await;
    h_int.wait_signal("ready").await;
    fs::write(h_int.worktree.join("hang.txt"), "hang\n").unwrap();
    git(&h_int.worktree, &["add", "hang.txt"]);
    git(&h_int.worktree, &["commit", "-qm", "hang"]);

    h_int.send_stop().await;
    wait_for_lane(&mut h_int.events, &h_int.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    h_int.send_abort().await;
    let failed_int = wait_for_lane(&mut h_int.events, &h_int.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error: int_err } = failed_int.lane else {
        unreachable!();
    };
    assert!(int_err.contains("cancelled"), "int_err: {int_err}");
    assert!(!int_err.contains("shutdown"), "int_err: {int_err}");
    assert!(!h_int.signals.path().join("autofix_received_1").is_file());
    h_int.finish().await;

    // (b) Headless AbortTicket while post-exit verifier is running -> zero respawn.
    let mut h_head =
        LoopbackHarness::start(CreateTicketMode::Headless, Some(&cmd), None, Some(3), false).await;
    wait_for_lane(&mut h_head.events, &h_head.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    h_head.send_abort().await;
    let failed_head = wait_for_lane(&mut h_head.events, &h_head.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error: head_err } = failed_head.lane else {
        unreachable!();
    };
    assert!(head_err.contains("cancelled"), "head_err: {head_err}");
    assert!(!head_err.contains("shutdown"), "head_err: {head_err}");
    assert_eq!(
        fs::read_to_string(h_head.signals.path().join("run_count")).unwrap(),
        "1"
    );
    h_head.finish().await;
}

#[tokio::test]
async fn tc_46_21_exited_interactive_worker_fails_cleanly_without_headless_respawn() {
    let cmd = verifier_cmd("afm46_verify_check_fixed");
    let mut h = LoopbackHarness::start(
        CreateTicketMode::Interactive,
        Some(&cmd),
        None,
        Some(3),
        false,
    )
    .await;
    h.wait_signal("ready").await;

    fs::write(h.worktree.join("broken.txt"), "broken\n").unwrap();
    git(&h.worktree, &["add", "broken.txt"]);
    git(&h.worktree, &["commit", "-qm", "broken"]);
    h.signal_exit();

    let failed = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    let TicketLane::Failed { error } = failed.lane else {
        unreachable!();
    };
    assert!(error.contains("exit code 3"), "error: {error}");
    assert!(error.contains("verification.log"), "error: {error}");
    assert!(
        error.contains("interactive PTY exited before auto-fix delivery"),
        "error: {error}"
    );
    assert!(!h.signals.path().join("run_count").is_file());
    h.finish().await;
}

#[tokio::test]
async fn tc_46_24_goldfish_review_plan_preserved_across_retry() {
    let cmd = verifier_cmd("afm46_verify_check_fixed");
    let mut h = LoopbackHarness::start(
        CreateTicketMode::Headless,
        Some(&cmd),
        Some("max_retries = 2\n"),
        None,
        true,
    )
    .await;
    fs::write(h.signals.path().join("fix_on_retry"), "1").unwrap();

    let done = wait_for_lane(&mut h.events, &h.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge | TicketLane::Failed { .. })
    })
    .await;
    assert_eq!(done.lane, TicketLane::ReadyToMerge);

    let review_attempt_1 = h
        .state_dir
        .path()
        .join(".fleet/artifacts")
        .join(&h.ticket)
        .join("review-attempt-1.json");
    assert!(
        !review_attempt_1.exists(),
        "attempt 1 must not invoke reviewer"
    );
    let review_attempt_2 = h
        .state_dir
        .path()
        .join(".fleet/artifacts")
        .join(&h.ticket)
        .join("review-attempt-2.json");
    assert!(review_attempt_2.is_file(), "missing {review_attempt_2:?}");
    h.finish().await;
}
