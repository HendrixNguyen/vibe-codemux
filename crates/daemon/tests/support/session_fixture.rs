#![cfg(any(unix, windows))]
#![allow(dead_code)]

#[path = "verifier_scripts.rs"]
pub mod verifier_scripts;

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, HookEvent, PtyExitOutcome,
    ServerEvent, TaskTicket, TicketLane, TriageAction,
};
use daemon::{
    admission::TrustedProject,
    local_ipc::{IpcServer, RoutedRequest, viewport::ViewportServer},
    ticket_session::{CreateSessionParams, TicketSession},
};
use tempfile::TempDir;
#[cfg(unix)]
use tokio::net::UnixStream as SessionClient;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as SessionClient;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

pub const SESSION_DEADLINE: Duration = Duration::from_secs(10);
pub const EXIT_WORKER: &str = "exit-worker";

pub fn git(dir: &Path, args: &[&str]) {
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

pub fn init_repo() -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-qb", "main"]);
    git(tmp.path(), &["config", "core.autocrlf", "false"]);
    git(
        tmp.path(),
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(tmp.path(), &["config", "user.name", "Fixture"]);
    fs::write(tmp.path().join("same.txt"), "base\n").unwrap();
    fs::write(tmp.path().join("delete.txt"), "gone\n").unwrap();
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-qm", "base"]);
    tmp
}

#[test]
#[ignore = "subprocess fixture"]
pub fn afm44_session_worker() {
    let signals = PathBuf::from(std::env::var_os("FLEET_CREATE_PROMPT").expect("fixture signals"));
    wait_for_signal(&signals, EXIT_WORKER);
}

#[test]
#[ignore = "subprocess fixture"]
pub fn verifier_fixture() {
    let all_args: Vec<String> = std::env::args().skip(1).collect();
    let tail_start = all_args
        .iter()
        .position(|a| a == "--")
        .map_or(0, |idx| idx + 1);
    let args = &all_args[tail_start..];
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let code = match cmd {
        "pass" => {
            let marker = args.get(1).map(String::as_str).unwrap_or("ok");
            println!("{marker}");
            let _ = io::stdout().flush();
            0
        }
        "fail" => {
            let code: i32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            eprintln!("fixture failed with code {code}");
            let _ = io::stderr().flush();
            code
        }
        "touch" => {
            let path = args.get(1).expect("touch requires path");
            fs::write(path, "touched\n").unwrap();
            0
        }
        "rewrite" => {
            let path = args.get(1).expect("rewrite requires path");
            let existing = fs::read(path).unwrap();
            let flipped: Vec<u8> = existing
                .into_iter()
                .map(|b| if b == b'a' { b'b' } else { b'a' })
                .collect();
            fs::write(path, flipped).unwrap();
            0
        }
        "commit" => {
            let cwd = std::env::current_dir().unwrap();
            fs::write(cwd.join("verifier_committed.txt"), "drift\n").unwrap();
            git(&cwd, &["add", "verifier_committed.txt"]);
            git(&cwd, &["commit", "-qm", "verifier drift commit"]);
            0
        }
        "count" => {
            let path = args.get(1).expect("count requires path");
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(f, "run").unwrap();
            0
        }
        "early-then-wait" => {
            let release = args.get(1).expect("early-then-wait requires release path");
            println!("early");
            let _ = io::stdout().flush();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !Path::new(release).is_file() {
                assert!(Instant::now() < deadline, "timed out waiting for {release}");
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("released");
            let _ = io::stdout().flush();
            0
        }
        "flood" => {
            let total: usize = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .expect("flood requires byte count");
            let trailer = b"FLOOD_TAIL_MARKER\n";
            let body_target = total.saturating_sub(trailer.len());
            let chunk = [b'X'; 8192];
            let mut written = 0usize;
            let mut out = io::stdout().lock();
            while written < body_target {
                let take = (body_target - written).min(chunk.len());
                out.write_all(&chunk[..take]).unwrap();
                written += take;
            }
            if total >= trailer.len() {
                out.write_all(trailer).unwrap();
            }
            out.flush().unwrap();
            0
        }
        other => {
            eprintln!("unknown verifier_fixture subcommand: {other}");
            2
        }
    };
    std::process::exit(code);
}

pub use verifier_scripts::os_shell_quote;

pub fn verifier_fixture_cmd(args: &[&str]) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut parts = vec![os_shell_quote(exe.to_str().unwrap())];
    for fixed in [
        "--ignored",
        "--exact",
        "session_fixture::verifier_fixture",
        "--nocapture",
        "--",
    ] {
        parts.push(os_shell_quote(fixed));
    }
    for arg in args {
        parts.push(os_shell_quote(arg));
    }
    parts.join(" ")
}

pub fn wait_for_signal(signals: &Path, name: &str) {
    let path = signals.join(name);
    let deadline = Instant::now() + SESSION_DEADLINE * 2;
    while !path.is_file() {
        assert!(Instant::now() < deadline, "missing fixture signal {name}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn configure_harness(primary: &Path, harness: &str) {
    let binary = std::env::current_exe().unwrap();
    let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
    let args = serde_json::to_string(&[
        "--ignored",
        "--exact",
        "session_fixture::afm44_session_worker",
    ])
    .unwrap();
    fs::create_dir_all(primary.join(".fleet")).unwrap();
    fs::write(
        primary.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.{harness}]\nbinary = {binary}\ninteractive_args = {args}\nheadless_args = {args}\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();
    git(primary, &["add", ".fleet/harnesses.toml"]);
    git(primary, &["commit", "-qm", "fixture harness"]);
}

pub fn private_root() -> TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix("afm44-").tempdir().unwrap()
}

pub fn session_endpoint(root: &Path) -> OsString {
    #[cfg(unix)]
    {
        root.join("c.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        OsString::from(format!(
            r"\\.\pipe\afm44-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        ))
    }
}

pub async fn connect_events(endpoint: &OsStr) -> BufReader<SessionClient> {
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

pub async fn read_event(events: &mut BufReader<SessionClient>) -> ServerEvent {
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

pub async fn next_ticket_update(
    events: &mut BufReader<SessionClient>,
    ticket_id: &str,
) -> TaskTicket {
    let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut line = String::new();
        let read = tokio::time::timeout(remaining, events.read_line(&mut line))
            .await
            .expect("timed out waiting for TicketUpdated")
            .unwrap();
        assert_ne!(read, 0, "session IPC closed");
        if let ServerEvent::TicketUpdated { ticket } =
            serde_json::from_str::<ControlMessage<_>>(&line)
                .unwrap()
                .payload
            && ticket.id == ticket_id
        {
            return ticket;
        }
    }
}

pub async fn wait_for_lane(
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

#[derive(Default)]
pub struct TestSessionOptions {
    pub project_config: Option<String>,
    pub external_shutdown: bool,
    pub max_retries: Option<u32>,
}

pub struct TestSession {
    pub events: BufReader<SessionClient>,
    pub commands: mpsc::Sender<RoutedRequest>,
    pub ticket: String,
    pub worktree: PathBuf,
    pub state_dir: TempDir,
    pub signals: TempDir,
    pub session: JoinHandle<io::Result<()>>,
    pub stop: oneshot::Sender<()>,
    pub server: JoinHandle<io::Result<()>>,
    pub primary: TempDir,
    pub _root: TempDir,
    pub endpoint: OsString,
    pub session_shutdown_tx: Option<watch::Sender<bool>>,
}

impl TestSession {
    pub async fn start(harness: &str, mode: CreateTicketMode, verify_cmd: Option<&str>) -> Self {
        Self::start_with_options(harness, mode, verify_cmd, TestSessionOptions::default()).await
    }

    pub async fn start_with_options(
        harness: &str,
        mode: CreateTicketMode,
        verify_cmd: Option<&str>,
        options: TestSessionOptions,
    ) -> Self {
        let primary = init_repo();
        configure_harness(primary.path(), harness);
        if let Some(config_toml) = options.project_config {
            fs::create_dir_all(primary.path().join(".fleet")).unwrap();
            fs::write(primary.path().join(".fleet/config.toml"), config_toml).unwrap();
            git(primary.path(), &["add", ".fleet/config.toml"]);
            git(primary.path(), &["commit", "-qm", "project config"]);
        }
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
                harness,
                title: "AFM-44 fixture",
                prompt: signals.path().to_str().unwrap(),
                mode,
                root: Some(root.path()),
                parent_id: None,
                verify_cmd,
                goldfish_review: false,
                max_retries: options.max_retries,
            },
            (viewport.registry(), &publisher, &endpoint),
        )
        .unwrap();
        let ticket = admission.ticket.clone();
        let worktree = admission.worktree.path.clone();
        let (commands, requests) = mpsc::channel(16);
        let (session_shutdown_tx, session) = if options.external_shutdown {
            let (tx, mut rx) = watch::channel(false);
            let handle = tokio::spawn(admission.session.run(requests, publisher, async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }));
            (Some(tx), handle)
        } else {
            let handle = tokio::spawn(admission.session.run(
                requests,
                publisher,
                std::future::pending(),
            ));
            (None, handle)
        };
        let initial = next_ticket_update(&mut events, &ticket).await;
        assert!(matches!(initial.lane, TicketLane::Working { .. }));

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
            endpoint,
            session_shutdown_tx,
        }
    }

    pub async fn send_request(&self, request: ClientRequest) -> ControlReply {
        let (reply, rx) = oneshot::channel();
        self.commands
            .send(RoutedRequest { request, reply })
            .await
            .unwrap();
        tokio::time::timeout(SESSION_DEADLINE, rx)
            .await
            .expect("IPC reply timed out")
            .unwrap()
    }

    pub async fn send_stop(&self) {
        let reply = self
            .send_request(ClientRequest::HookNotify {
                ticket_id: self.ticket.clone(),
                hook: HookEvent::Stop,
            })
            .await;
        assert!(matches!(reply, ControlReply::Ok { .. }), "{reply:?}");
    }

    pub async fn send_abort(&self) -> ControlReply {
        self.send_request(ClientRequest::TriageAction {
            ticket_id: self.ticket.clone(),
            action: TriageAction::AbortTicket,
        })
        .await
    }

    pub fn shutdown_daemon(&self) {
        if let Some(tx) = &self.session_shutdown_tx {
            let _ = tx.send(true);
        }
    }

    pub fn signal_exit(&self) {
        fs::write(self.signals.path().join(EXIT_WORKER), "").unwrap();
    }

    pub fn artifact_dir(&self) -> PathBuf {
        self.state_dir
            .path()
            .join(".fleet/artifacts")
            .join(&self.ticket)
    }

    pub fn verification_log(&self) -> PathBuf {
        self.artifact_dir().join("verification.log")
    }

    pub async fn finish_and_check_exit(self) -> (TaskTicket, TempDir) {
        self.finish_inner(Some(0)).await
    }

    pub async fn finish_any_exit(self) -> (TaskTicket, TempDir) {
        self.finish_inner(None).await
    }

    async fn finish_inner(mut self, expected_code: Option<i32>) -> (TaskTicket, TempDir) {
        let mut last_ticket = None;
        let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let mut line = String::new();
            let read = tokio::time::timeout(remaining, self.events.read_line(&mut line))
                .await
                .expect("timed out waiting for exit")
                .unwrap();
            assert_ne!(read, 0, "IPC closed");
            match serde_json::from_str::<ControlMessage<_>>(&line)
                .unwrap()
                .payload
            {
                ServerEvent::TicketUpdated { ticket } if ticket.id == self.ticket => {
                    last_ticket = Some(ticket);
                }
                ServerEvent::PtyExited { ticket_id, outcome } if ticket_id == self.ticket => {
                    if let Some(code) = expected_code {
                        assert_eq!(outcome, PtyExitOutcome::Exited { code });
                    }
                    break;
                }
                _ => {}
            }
        }
        self.session.await.unwrap().unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, {
            let mut line = String::new();
            let events = &mut self.events;
            async move {
                let n = events.read_line(&mut line).await?;
                Ok::<_, io::Error>((n, line))
            }
        })
        .await
        {
            if n.0 == 0 {
                break;
            }
            if let Ok(msg) = serde_json::from_str::<ControlMessage<ServerEvent>>(&n.1)
                && let ServerEvent::TicketUpdated { ticket } = msg.payload
                && ticket.id == self.ticket
            {
                last_ticket = Some(ticket);
            }
        }
        self.stop.send(()).unwrap();
        self.server.await.unwrap().unwrap();
        (
            last_ticket.expect("expected final TicketUpdated"),
            self.state_dir,
        )
    }
}
