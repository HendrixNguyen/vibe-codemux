#![cfg(any(unix, windows))]

#[path = "support/daemon_fixture.rs"]
mod daemon_fixture;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use core_protocol::{
    AuthReadiness, AuthSessionInfo, AuthSessionState, ClientRequest, ControlMessage, ControlReply,
    ProjectInfo, RequestError, ServerEvent, StyledRun, VIEWPORT_LINKS_CAPABILITY, ViewportCodec,
    Vt100Snapshot,
};
use daemon::local_ipc::viewport::viewport_endpoint;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    time::{sleep, timeout},
};

#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

const DEADLINE: Duration = Duration::from_secs(12);
const QUIET: Duration = Duration::from_millis(120);
const OK: ControlReply = ControlReply::Ok { ticket_id: None };
const OAUTH: &str = "https://example.invalid/oauth";
const TOKEN: &str = "synthetic-afm114-secret";

struct Fixture {
    _directory: tempfile::TempDir,
    endpoint: OsString,
    repo: PathBuf,
    state: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    temp: PathBuf,
    path: Vec<PathBuf>,
    #[cfg(windows)]
    comspec: Option<PathBuf>,
    running: bool,
    #[cfg(unix)]
    umask: Option<rustix::fs::Mode>,
}

impl Fixture {
    fn new(overrides: &str) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm114-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir().unwrap();
        let root = directory.path();
        #[cfg(unix)]
        let endpoint = root.join("control.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = format!(
            r"\\.\pipe\afm114-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        )
        .into();

        let repo = root.join("repo");
        let bin = root.join("trusted bin");
        let temp = root.join("temp");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(repo.join(".fleet")).unwrap();
        fs::write(repo.join(".fleet/harnesses.toml"), overrides).unwrap();
        fs::write(repo.join(".fleet/config.toml"), "base_branch = 'main'\n").unwrap();
        let git = git2::Repository::init(&repo).unwrap();
        git.set_head("refs/heads/main").unwrap();
        let mut index = git.index().unwrap();
        index
            .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        git.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
            .unwrap();
        let hooks = git.path().join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("post-checkout"), "# fixture hook\n").unwrap();
        let home = daemon_fixture::isolated_home(root);
        // Restore only the allowlisted names under test. Other vendors remain isolated.
        let mut profiles = String::new();
        for id in ["claude-code", "kilo-code", "opencode"] {
            profiles.push_str(&profile(id, "./missing-fixture-vendor.exe"));
        }
        fs::write(home.join(".agent-fleet/harnesses.toml"), profiles).unwrap();
        let mut path = vec![bin.clone()];
        #[cfg(unix)]
        path.extend([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
        #[cfg(windows)]
        {
            let system = PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32");
            path.push(system.join(r"WindowsPowerShell\v1.0"));
            path.push(system);
        }
        Self {
            endpoint,
            repo,
            state: root.join("state"),
            home,
            bin,
            temp,
            path,
            #[cfg(windows)]
            comspec: None,
            _directory: directory,
            running: false,
            #[cfg(unix)]
            umask: None,
        }
    }

    fn command(&self) -> Command {
        let mut command = daemon_fixture::command(&self.home, &self.state, &self.endpoint);
        command
            .env("PATH", env::join_paths(&self.path).unwrap())
            .env("PATHEXT", ".COM;.EXE;.CMD;.BAT")
            .env("TMPDIR", &self.temp)
            .env("TEMP", &self.temp)
            .env("TMP", &self.temp)
            .env("AFM114_FIXTURE", &self.bin)
            .env("FLEET_TICKET_ID", "inherited-fixture");
        #[cfg(windows)]
        if let Some(shell) = &self.comspec {
            command.env("COMSPEC", shell);
        }
        #[cfg(unix)]
        if let Some(mask) = self.umask {
            use std::os::unix::process::CommandExt;
            // SAFETY: umask is a simple syscall and changes only the spawned process.
            unsafe {
                command.pre_exec(move || {
                    rustix::process::umask(mask);
                    Ok(())
                });
            }
        }
        command
    }

    fn start(&mut self, selected: bool) {
        let mut command = self.command();
        command.args(["--run-for", "120"]);
        if selected {
            command.arg("--trusted-repo").arg(&self.repo);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        self.running = true;
    }

    async fn shutdown(&mut self) {
        let output = self.command().arg("--stop").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        timeout(DEADLINE, async {
            while daemon::Lifecycle::try_acquire(&self.state)
                .unwrap()
                .is_none()
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        self.running = false;
    }

    async fn request(&self, request: ClientRequest) -> ControlReply {
        let mut reader = connect(&self.endpoint).await;
        let mut frame = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
        frame.push(b'\n');
        reader.write_all(&frame).await.unwrap();
        timeout(DEADLINE, async {
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                if frame.get("response").is_some() {
                    return serde_json::from_value::<ControlMessage<ControlReply>>(frame)
                        .unwrap()
                        .payload;
                }
            }
        })
        .await
        .expect("command reply")
    }

    async fn subscribe(&self) -> (BufReader<Client>, Option<ProjectInfo>, u64) {
        let mut events = connect(&self.endpoint).await;
        assert_eq!(
            event(&mut events).await,
            ServerEvent::ActiveWorktreeCount { count: 0 }
        );
        let (project, revision) = project_event(&mut events).await;
        (events, project, revision)
    }

    async fn login(&self) -> AuthSessionInfo {
        let ControlReply::AuthSessionStarted { session } = self.request(start("codex")).await
        else {
            panic!("codex login did not start");
        };
        assert_eq!(session.state, AuthSessionState::Running);
        session
    }

    async fn display(&self, id: &str) -> BufReader<Client> {
        let mut display = connect(&viewport_endpoint(&self.endpoint)).await;
        display.write_u8(VIEWPORT_LINKS_CAPABILITY).await.unwrap();
        display
            .write_all(format!("{id}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(
            timeout(DEADLINE, display.read_u8()).await.unwrap().unwrap(),
            VIEWPORT_LINKS_CAPABILITY
        );
        display
    }

    async fn assert_retired(&self, display: &mut BufReader<Client>, id: &str) {
        timeout(DEADLINE, async {
            while snapshot(display).await.is_some() {}
        })
        .await
        .expect("viewport stayed open");
        let mut late = self.display(id).await;
        assert!(
            timeout(DEADLINE, snapshot(&mut late))
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn marker(&self, name: &str) -> String {
        timeout(DEADLINE, async {
            loop {
                if let Ok(text) = fs::read_to_string(self.bin.join(name))
                    && !text.trim().is_empty()
                {
                    return text.trim().into();
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing fixture marker {name}"))
    }

    async fn cwd(&self) -> PathBuf {
        PathBuf::from(self.marker("cwd").await)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.running {
            let _ = self.command().arg("--stop").output();
            let deadline = std::time::Instant::now() + DEADLINE;
            while matches!(daemon::Lifecycle::try_acquire(&self.state), Ok(None))
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn profile(id: &str, binary: &str) -> String {
    format!(
        "[harnesses.{id}]\nbinary = {}\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n",
        serde_json::json!(binary)
    )
}

fn write_cli(dir: &Path, name: &str, unix: &str, windows: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = windows;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{unix}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let _ = unix;
        let path = dir.join(name).with_extension("cmd");
        fs::write(
            &path,
            format!("@echo off\n{windows}\n").replace('\n', "\r\n"),
        )
        .unwrap();
        path
    }
}

fn install_login(f: &Fixture, unix: &str, windows: &str) {
    let unix = format!(
        r#"
root="$AFM114_FIXTURE"
if [ "$1 $2" = 'login status' ]; then
    if [ -e "$root/block" ]; then
        if [ -e "$root/ready" ]; then ready=1; fi
        printf 'entered\n' > "$root/entered"
        while [ ! -e "$root/release" ]; do sleep 0.02; done
        if [ "$ready" = 1 ]; then exit 0; fi
    elif [ -e "$root/ready" ]; then exit 0
    fi
    echo 'Not signed in'
    exit 1
fi
[ "$#" = 1 ] && [ "$1" = login ] || exit 2
[ -z "${{FLEET_TICKET_ID+x}}" ] || exit 3
[ -z "$(ls -A)" ] || exit 4
pwd > "$root/cwd"
echo TICKET_ENV_UNSET
{unix}
"#
    );
    let windows = format!(
        r#"
set "root=%AFM114_FIXTURE%"
if "%~1 %~2"=="login status" goto status
if not "%~1"=="login" exit /b 2
if not "%~2"=="" exit /b 2
if defined FLEET_TICKET_ID exit /b 3
for /f %%f in ('dir /a /b 2^>nul') do exit /b 4
cd > "%root%\cwd"
echo TICKET_ENV_UNSET
{windows}
exit /b 0
:status
if exist "%root%\block" goto blocked
if exist "%root%\ready" exit /b 0
goto signedout
:blocked
if exist "%root%\ready" set "ready=1"
echo entered > "%root%\entered"
:wait
if not exist "%root%\release" goto wait
if defined ready exit /b 0
:signedout
echo Not signed in
exit /b 1
"#
    );
    write_cli(&f.bin, "codex", &unix, &windows);
}

fn install_prompt(f: &Fixture) {
    #[cfg(windows)]
    fs::write(f.bin.join("link.ps1"), r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ConsoleMode {
    [DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int kind);
    [DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr output, out uint mode);
    [DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr output, uint mode);
}
'@
$output = [ConsoleMode]::GetStdHandle(-11)
$mode = 0
if (![ConsoleMode]::GetConsoleMode($output, [ref]$mode) -or ![ConsoleMode]::SetConsoleMode($output, $mode -bor 4)) { exit 6 }
[Console]::WriteLine(([char]27 + ']8;;https://example.invalid/oauth' + [char]7 + 'Sign-in URL' + [char]27 + ']8;;' + [char]7))
[Console]::WriteLine(('https://example.invalid/oauth' + '/x' * 45 + '/done'))
"#).unwrap();

    install_login(
        f,
        r#"
printf '\033]8;;https://example.invalid/oauth\007Sign-in URL\033]8;;\007\n'
read -r reply
[ "$reply" = synthetic-afm114-secret ] || exit 5
stty size > "$root/grid"
echo CONFIRMED
read -r finish
"#,
        r#"
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%root%\link.ps1"
set /p "reply="
if not "%reply%"=="synthetic-afm114-secret" exit /b 5
powershell.exe -NoLogo -NoProfile -Command "'{0} {1}' -f [Console]::WindowHeight,[Console]::WindowWidth" > "%root%\grid"
echo CONFIRMED
set /p "finish="
"#,
    );
}

fn start(harness_id: &str) -> ClientRequest {
    ClientRequest::StartAuthSession {
        harness_id: harness_id.into(),
    }
}

fn stop(id: &str) -> ClientRequest {
    ClientRequest::StopAuthSession {
        session_id: id.into(),
    }
}

fn input(id: &str, bytes: impl Into<Vec<u8>>) -> ClientRequest {
    ClientRequest::AuthPtyInputBytes {
        session_id: id.into(),
        raw_bytes: bytes.into(),
    }
}

fn resize(id: &str, rows: u16, cols: u16) -> ClientRequest {
    ClientRequest::AuthPtyResize {
        session_id: id.into(),
        rows,
        cols,
    }
}

fn select(path: &Path) -> ClientRequest {
    ClientRequest::SelectProject {
        path: path.to_str().unwrap().into(),
    }
}

fn error(code: RequestError) -> ControlReply {
    ControlReply::Error { code }
}

async fn connect(endpoint: &OsStr) -> BufReader<Client> {
    #[cfg(unix)]
    let client = Client::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let client = timeout(DEADLINE, async {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint) {
                Ok(client) => break client,
                Err(e) if e.raw_os_error() == Some(231) => sleep(Duration::from_millis(10)).await,
                Err(e) => panic!("connect to {endpoint:?}: {e}"),
            }
        }
    })
    .await
    .unwrap();
    BufReader::new(client)
}

async fn event(reader: &mut BufReader<Client>) -> ServerEvent {
    let mut line = String::new();
    assert_ne!(
        timeout(DEADLINE, reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    serde_json::from_str::<ControlMessage<ServerEvent>>(&line)
        .unwrap()
        .payload
}

async fn project_event(reader: &mut BufReader<Client>) -> (Option<ProjectInfo>, u64) {
    let ServerEvent::ProjectChanged {
        project, revision, ..
    } = event(reader).await
    else {
        panic!("expected project snapshot");
    };
    (project, revision)
}

async fn expect_auth(
    reader: &mut BufReader<Client>,
    info: &AuthSessionInfo,
    state: AuthSessionState,
) {
    let session = AuthSessionInfo {
        state,
        ..info.clone()
    };
    assert_eq!(
        event(reader).await,
        ServerEvent::AuthSessionUpdated {
            session: Some(session)
        }
    );
}

async fn assert_no_event(reader: &mut BufReader<Client>) {
    let mut line = String::new();
    assert!(
        timeout(QUIET, reader.read_line(&mut line)).await.is_err(),
        "unexpected event: {line}"
    );
}

async fn snapshot(reader: &mut BufReader<Client>) -> Option<Vt100Snapshot> {
    let mut prefix = [0; ViewportCodec::PREFIX_LEN];
    match reader.read_exact(&mut prefix).await {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
            ) =>
        {
            return None;
        }
        Err(e) => panic!("viewport read: {e}"),
    };
    let codec = ViewportCodec::default();
    let header = codec.decode_header(prefix).unwrap();
    let mut payload = vec![0; header.payload_len];
    reader.read_exact(&mut payload).await.unwrap();
    Some(codec.decode_payload(header, &payload).unwrap())
}

async fn display_until(
    reader: &mut BufReader<Client>,
    predicate: impl Fn(&Vt100Snapshot) -> bool,
) -> Vt100Snapshot {
    timeout(DEADLINE, async {
        loop {
            let frame = snapshot(reader).await.expect("viewport closed");
            if predicate(&frame) {
                return frame;
            }
        }
    })
    .await
    .expect("expected viewport frame")
}

fn row_text(row: &[StyledRun]) -> String {
    row.iter().map(|run| run.text.as_str()).collect()
}

fn display_text(frame: &Vt100Snapshot, needle: &str) -> bool {
    frame.rows.iter().any(|row| row_text(row).contains(needle))
}

#[tokio::test]
async fn tc_114_03_trusted_executable_refusals() {
    let config = profile("aider", "aider");
    let mut unselected = Fixture::new(&config);
    unselected.start(false);
    assert_eq!(
        unselected.request(start("codex")).await,
        error(RequestError::UnsupportedRequest)
    );
    unselected.shutdown().await;

    let mut local = Fixture::new(&config);
    let local_bin = local.repo.join("bin");
    write_cli(&local_bin, "codex", "exit 7", "exit /b 7");
    local.path.insert(0, local_bin);
    local.start(true);
    let (_, project, _) = local.subscribe().await;
    assert!(!project.unwrap().harnesses["codex"].supports_in_app_login);
    for (harness, code) in [
        ("codex", RequestError::UnsupportedRequest),
        ("aider", RequestError::UnsupportedRequest),
        ("does-not-exist", RequestError::InvalidRequest),
        ("", RequestError::InvalidRequest),
        ("kilo-code", RequestError::HarnessUnavailable),
    ] {
        assert_eq!(local.request(start(harness)).await, error(code));
    }
    local.shutdown().await;

    let mut overridden = Fixture::new(&profile("codex", "./codex"));
    write_cli(&overridden.repo, "codex", "exit 7", "exit /b 7");
    overridden.start(true);
    let (_, project, _) = overridden.subscribe().await;
    assert!(!project.unwrap().harnesses["codex"].supports_in_app_login);
    assert_eq!(
        overridden.request(start("codex")).await,
        error(RequestError::UnsupportedRequest)
    );
    overridden.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn tc_114_03_symlink_into_checkout_is_ineligible() {
    let mut f = Fixture::new("");
    let target = write_cli(&f.repo, "fixture", "exit 7", "");
    std::os::unix::fs::symlink(target, f.bin.join("codex")).unwrap();
    f.start(true);
    let (_, project, _) = f.subscribe().await;
    assert!(!project.unwrap().harnesses["codex"].supports_in_app_login);
    assert_eq!(
        f.request(start("codex")).await,
        error(RequestError::UnsupportedRequest)
    );
}

#[cfg(windows)]
#[tokio::test]
async fn tc_114_03_windows_rejects_noninteractive_executable_extension() {
    let mut f = Fixture::new("");
    fs::write(f.bin.join("codex.com"), "").unwrap();
    f.start(true);
    let (_, project, _) = f.subscribe().await;
    assert!(!project.unwrap().harnesses["codex"].supports_in_app_login);
    assert_eq!(
        f.request(start("codex")).await,
        error(RequestError::UnsupportedRequest)
    );
}

#[tokio::test]
async fn tc_114_04_ephemeral_viewport_input_and_resize() {
    let mut f = Fixture::new("");
    install_prompt(&f);
    f.start(true);
    let (mut events, project, _) = f.subscribe().await;
    assert!(project.unwrap().harnesses["codex"].supports_in_app_login);
    let session = f.login().await;
    assert_eq!(session.session_id, "auth:1");
    let id = &session.session_id;
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    let cwd = f.cwd().await;
    let mut display = f.display(id).await;
    display_until(&mut display, |frame| {
        let osc8 =
            frame.rows.iter().flatten().any(|run| {
                run.text.contains("Sign-in URL") && run.hyperlink.as_deref() == Some(OAUTH)
            });
        // Legacy ConPTY can omit OSC-8. Require transmitted soft-wrap metadata
        // joining the two URL fragments in that case.
        #[cfg(windows)]
        if !osc8 {
            return frame.rows.windows(2).enumerate().any(|(row, pair)| {
                frame.is_row_wrapped(row)
                    && row_text(&pair[0]).starts_with(OAUTH)
                    && row_text(&pair[1]).contains("/done")
            });
        }
        osc8
    })
    .await;
    assert_eq!(f.request(resize(id, 29, 101)).await, OK);
    display_until(&mut display, |frame| frame.rows.len() == 29).await;
    assert_eq!(
        f.request(input(id, format!("{TOKEN}\r").into_bytes()))
            .await,
        OK
    );
    display_until(&mut display, |frame| display_text(frame, "CONFIRMED")).await;
    assert_eq!(f.marker("grid").await, "29 101");
    assert_eq!(f.request(input(id, b"finish\r")).await, OK);
    expect_auth(
        &mut events,
        &session,
        AuthSessionState::Exited { exit_code: Some(0) },
    )
    .await;
    f.assert_retired(&mut display, id).await;
    assert!(!cwd.exists());
}

fn git_snapshot(repo: &Path) -> Vec<Vec<u8>> {
    let git = git2::Repository::open(repo).unwrap();
    let statuses: Vec<_> = git
        .statuses(None)
        .unwrap()
        .iter()
        .map(|entry| (entry.path_bytes().to_vec(), entry.status().bits()))
        .collect();
    let mut refs: Vec<_> = git
        .references()
        .unwrap()
        .map(|reference| {
            let reference = reference.unwrap();
            (
                reference.name_bytes().to_vec(),
                reference.target().map(|oid| oid.to_string()),
                reference.symbolic_target_bytes().map(<[u8]>::to_vec),
            )
        })
        .collect();
    refs.sort();
    let worktrees = git.worktrees().unwrap();
    let mut worktrees: Vec<_> = worktrees.iter().flatten().collect();
    worktrees.sort_unstable();
    let mut snapshots = vec![
        serde_json::to_vec(&(statuses, refs, worktrees)).unwrap(),
        fs::read(git.path().join("config")).unwrap(),
    ];
    let mut hooks: Vec<_> = fs::read_dir(git.path().join("hooks"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    hooks.sort();
    snapshots.extend(hooks.iter().map(|hook| fs::read(hook).unwrap()));
    snapshots
}

fn contains_token(root: &Path) -> bool {
    fs::read_dir(root).unwrap().any(|entry| {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            contains_token(&entry.path())
        } else {
            fs::read(entry.path()).is_ok_and(|bytes| {
                bytes
                    .windows(TOKEN.len())
                    .any(|slice| slice == TOKEN.as_bytes())
            })
        }
    })
}

#[tokio::test]
async fn tc_114_05_no_ticket_git_or_secret_artifacts() {
    let mut f = Fixture::new("");
    install_prompt(&f);
    f.start(true);
    let before = git_snapshot(&f.repo);
    assert!(!f.state.join("state.json").exists());
    let (mut events, _, _) = f.subscribe().await;
    let session = f.login().await;
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    let cwd = f.cwd().await;
    assert!(
        cwd.canonicalize()
            .unwrap()
            .starts_with(f.temp.canonicalize().unwrap())
    );
    assert!(!cwd.starts_with(&f.repo));
    assert_eq!(fs::read_dir(&cwd).unwrap().count(), 0);
    let id = &session.session_id;
    let mut display = f.display(id).await;
    display_until(&mut display, |frame| {
        display_text(frame, "TICKET_ENV_UNSET")
    })
    .await;
    assert_eq!(
        f.request(input(id, format!("{TOKEN}\rfinish\r").into_bytes()))
            .await,
        OK
    );
    expect_auth(
        &mut events,
        &session,
        AuthSessionState::Exited { exit_code: Some(0) },
    )
    .await;
    project_event(&mut events).await;
    assert_no_event(&mut events).await;
    f.subscribe().await;
    f.shutdown().await;
    assert_eq!(git_snapshot(&f.repo), before);
    assert!(!f.state.join("state.json").exists());
    assert!(!cwd.exists());
    assert!(!contains_token(&f.state));
    assert!(!contains_token(&f.temp));
}

#[tokio::test]
async fn tc_114_05_rejects_a_checkout_local_temp_root() {
    let mut f = Fixture::new("");
    f.temp = f.repo.join("temp");
    fs::create_dir(&f.temp).unwrap();
    install_login(&f, "exit 0", "exit /b 0");
    f.start(true);
    let (mut events, project, _) = f.subscribe().await;
    assert!(project.unwrap().harnesses["codex"].supports_in_app_login);
    assert_eq!(
        f.request(start("codex")).await,
        error(RequestError::SessionIo)
    );
    assert_eq!(fs::read_dir(&f.temp).unwrap().count(), 0);
    assert!(!f.bin.join("cwd").exists());
    assert_no_event(&mut events).await;
}

#[cfg(unix)]
#[tokio::test]
async fn tc_114_05_auth_cwd_is_private_with_a_permissive_umask() {
    use std::os::unix::fs::PermissionsExt;

    let mut f = Fixture::new("");
    f.umask = Some(rustix::fs::Mode::empty());
    install_login(&f, "umask > \"$root/umask\"; read -r finish", "");
    f.start(true);
    let session = f.login().await;
    let cwd = f.cwd().await;
    assert_eq!(f.marker("umask").await, "0000");
    assert_eq!(cwd.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(f.request(stop(&session.session_id)).await, OK);
    assert!(!cwd.exists());
}

#[tokio::test]
async fn tc_114_04_delivers_final_output_to_subscribers_before_exit() {
    let mut f = Fixture::new("");
    install_login(
        &f,
        "echo WAITING; read -r finish; echo FINAL_CONFIRMATION",
        "echo WAITING\nset /p \"finish=\"\necho FINAL_CONFIRMATION",
    );
    f.start(true);
    let (mut events, _, _) = f.subscribe().await;
    let session = f.login().await;
    let id = &session.session_id;
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    let mut first = f.display(id).await;
    let mut second = f.display(id).await;
    for display in [&mut first, &mut second] {
        display_until(display, |frame| display_text(frame, "WAITING")).await;
    }
    assert_eq!(f.request(input(id, b"finish\r")).await, OK);
    expect_auth(
        &mut events,
        &session,
        AuthSessionState::Exited { exit_code: Some(0) },
    )
    .await;
    for display in [&mut first, &mut second] {
        display_until(display, |frame| display_text(frame, "FINAL_CONFIRMATION")).await;
        f.assert_retired(display, id).await;
    }
}

#[tokio::test]
async fn tc_114_06_reprobes_only_the_login_harness_even_after_a_busy_refresh() {
    for queued in [false, true] {
        let mut f = Fixture::new("");
        install_login(
            &f,
            r#"read -r reply; touch "$root/ready""#,
            "set /p \"reply=\"\ntype nul > \"%root%\\ready\"",
        );
        write_cli(
            &f.bin,
            "agy",
            "echo Not signed in; exit 1",
            "echo Not signed in\nexit /b 1",
        );
        f.start(true);
        let (mut events, initial, revision) = f.subscribe().await;
        let initial = initial.unwrap();
        assert_eq!(
            initial.harnesses["codex"].auth_readiness,
            AuthReadiness::NotSignedIn
        );
        let session = f.login().await;
        expect_auth(&mut events, &session, AuthSessionState::Running).await;
        let refresh = f.request(ClientRequest::RefreshHarnessAuth {
            harness_id: Some("codex".into()),
        });
        tokio::pin!(refresh);
        if queued {
            fs::write(f.bin.join("block"), "").unwrap();
            tokio::select! {
                _ = f.marker("entered") => {}
                _ = &mut refresh => panic!("explicit probe did not wait"),
            }
        }
        // If a full refresh were triggered after login, this second harness would change.
        write_cli(&f.bin, "agy", "exit 0", "exit /b 0");
        assert_eq!(f.request(input(&session.session_id, b"finish\r")).await, OK);
        expect_auth(
            &mut events,
            &session,
            AuthSessionState::Exited { exit_code: Some(0) },
        )
        .await;
        if queued {
            fs::write(f.bin.join("release"), "").unwrap();
            assert_eq!(refresh.await, OK);
            let (stale, rev) = project_event(&mut events).await;
            assert_eq!(stale.unwrap().harnesses, initial.harnesses);
            assert_eq!(rev, revision + 1);
        }
        let (ready, rev) = project_event(&mut events).await;
        assert_eq!(rev, revision + 1 + u64::from(queued));
        let mut expected = initial.harnesses;
        expected.get_mut("codex").unwrap().auth_readiness = AuthReadiness::Ready;
        assert_eq!(ready.unwrap().harnesses, expected);
    }
}

#[tokio::test]
async fn tc_114_06_probes_exclude_checkout_and_relative_helper_paths() {
    let mut f = Fixture::new("");
    let local = f.repo.join("bin");
    let relative = f.repo.join("relative-bin");
    let trusted = f.bin.with_file_name("trusted helpers");
    for (dir, name) in [
        (&local, "fixture-checkout-helper"),
        (&relative, "fixture-relative-helper"),
        (&f.repo, "fixture-cwd-helper"),
        (&trusted, "fixture-trusted-helper"),
    ] {
        write_cli(dir, name, "exit 0", "exit /b 0");
    }
    f.path.splice(
        ..0,
        [
            local.clone(),
            PathBuf::from("../repo/relative-bin"),
            PathBuf::from("."),
            trusted,
        ],
    );
    #[cfg(windows)]
    {
        f.comspec = Some(local.join("fixture-checkout-helper.cmd"));
    }
    write_cli(
        &f.bin,
        "codex",
        r#"
if [ "$1 $2" = 'login status' ]; then
    for name in checkout relative cwd; do
        if command -v "fixture-$name-helper" >/dev/null; then exit 2; fi
    done
    fixture-trusted-helper || exit 2
    [ -f "$AFM114_FIXTURE/ready" ] && exit 0
    echo 'Not signed in'
    exit 1
fi
read -r finish
: > "$AFM114_FIXTURE/ready"
"#,
        r#"
if "%~1 %~2"=="login status" goto status
set /p "finish="
type nul > "%AFM114_FIXTURE%\ready"
exit /b 0
:status
for %%H in (checkout relative cwd) do (
    where /q fixture-%%H-helper
    if not errorlevel 1 exit /b 2
)
"%ComSpec%" /d /c exit 27
if not "%errorlevel%"=="27" exit /b 2
call fixture-trusted-helper.cmd
if errorlevel 1 exit /b 2
if exist "%AFM114_FIXTURE%\ready" exit /b 0
echo Not signed in
exit /b 1
"#,
    );
    f.start(true);
    let (mut events, initial, revision) = f.subscribe().await;
    assert_eq!(
        initial.unwrap().harnesses["codex"].auth_readiness,
        AuthReadiness::NotSignedIn
    );

    assert_eq!(
        f.request(ClientRequest::RefreshHarnessAuth {
            harness_id: Some("codex".into()),
        })
        .await,
        OK
    );
    let (refreshed, refreshed_revision) = project_event(&mut events).await;
    assert_eq!(refreshed_revision, revision + 1);
    assert_eq!(
        refreshed.unwrap().harnesses["codex"].auth_readiness,
        AuthReadiness::NotSignedIn
    );

    let session = f.login().await;
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    assert_eq!(f.request(input(&session.session_id, b"finish\r")).await, OK);
    expect_auth(
        &mut events,
        &session,
        AuthSessionState::Exited { exit_code: Some(0) },
    )
    .await;
    let (ready, ready_revision) = project_event(&mut events).await;
    assert_eq!(ready_revision, revision + 2);
    assert_eq!(
        ready.unwrap().harnesses["codex"].auth_readiness,
        AuthReadiness::Ready
    );
}

#[tokio::test]
async fn tc_114_07_single_slot_serializes_project_operations() {
    let mut f = Fixture::new("");
    install_prompt(&f);
    f.start(true);
    let (mut events, _, _) = f.subscribe().await;
    let session = f.login().await;
    assert_eq!(session.session_id, "auth:1");
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    for request in [start("codex"), select(&f.repo)] {
        assert_eq!(f.request(request).await, error(RequestError::Busy));
    }
    for request in [
        stop("auth:99"),
        input("auth:99", b"x"),
        resize("auth:99", 24, 80),
    ] {
        assert_eq!(f.request(request).await, error(RequestError::NotFound));
    }
    for request in [
        stop(""),
        input("auth:1", b""),
        input("auth:1", vec![0; 4097]),
        resize("auth:1", 0, 0),
        resize("auth:1", 129, 128),
    ] {
        assert_eq!(
            f.request(request).await,
            error(RequestError::InvalidRequest)
        );
    }
    assert_eq!(f.request(stop("auth:1")).await, OK);
    assert!(matches!(
        event(&mut events).await,
        ServerEvent::AuthSessionUpdated {
            session: Some(AuthSessionInfo {
                state: AuthSessionState::Exited { .. },
                ..
            })
        }
    ));
    // The automatic single-flight refresh runs immediately after teardown.
    project_event(&mut events).await;
    let next = f.login().await;
    assert_eq!(next.session_id, "auth:2");
    expect_auth(&mut events, &next, AuthSessionState::Running).await;
    assert_eq!(f.request(stop("auth:2")).await, OK);
    let _ = event(&mut events).await;
    project_event(&mut events).await;
    for pending in [
        select(&f.repo),
        ClientRequest::RefreshHarnessAuth {
            harness_id: Some("codex".into()),
        },
    ] {
        let _ = fs::remove_file(f.bin.join("entered"));
        let _ = fs::remove_file(f.bin.join("release"));
        fs::write(f.bin.join("block"), "").unwrap();
        let request = f.request(pending);
        tokio::pin!(request);
        tokio::select! {
            _ = f.marker("entered") => {}
            _ = &mut request => panic!("project request did not wait"),
        }
        assert_eq!(f.request(start("codex")).await, error(RequestError::Busy));
        fs::write(f.bin.join("release"), "").unwrap();
        assert_eq!(request.await, OK);
        project_event(&mut events).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tc_114_08_stop_and_shutdown_reap_the_process_group() {
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };
    for shutdown in [false, true] {
        let mut f = Fixture::new("");
        install_login(
            &f,
            r#"
sleep 60 &
descendant=$!
trap 'wait "$descendant"; exit 0' TERM HUP
printf '%s\n' "$$" > "$root/leader"
printf '%s\n' "$descendant" > "$root/child"
wait "$descendant"
"#,
            "",
        );
        f.start(true);
        let (mut events, _, _) = f.subscribe().await;
        let session = f.login().await;
        expect_auth(&mut events, &session, AuthSessionState::Running).await;
        let mut display = f.display(&session.session_id).await;
        let cwd = f.cwd().await;
        let leader = f.marker("leader").await;
        let descendant = f.marker("child").await;
        if shutdown {
            f.shutdown().await;
        } else {
            assert_eq!(f.request(stop(&session.session_id)).await, OK);
            expect_auth(
                &mut events,
                &session,
                AuthSessionState::Exited { exit_code: Some(0) },
            )
            .await;
            f.assert_retired(&mut display, &session.session_id).await;
        }
        for id in [leader, descendant] {
            let pid = Pid::from_raw(id.parse().unwrap()).unwrap();
            assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        }
        assert!(!cwd.exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tc_114_08_escalation_kills_a_term_ignoring_descendant() {
    use rustix::{
        io::Errno,
        process::{Pid, Signal, kill_process, test_kill_process},
    };

    let mut f = Fixture::new("");
    install_login(
        &f,
        r#"
trap '' TERM HUP
sleep 60 &
printf '%s\n' "$!" > "$root/child"
printf '%s\n' "$$" > "$root/leader"
wait
"#,
        "",
    );
    f.start(true);
    let (mut events, _, _) = f.subscribe().await;
    let session = f.login().await;
    expect_auth(&mut events, &session, AuthSessionState::Running).await;
    let cwd = f.cwd().await;
    let child = Pid::from_raw(f.marker("child").await.parse().unwrap()).unwrap();
    let leader = Pid::from_raw(f.marker("leader").await.parse().unwrap()).unwrap();
    kill_process(child, Signal::TERM).unwrap();
    assert_eq!(test_kill_process(child), Ok(()));
    let before = std::time::Instant::now();
    assert_eq!(f.request(stop(&session.session_id)).await, OK);
    assert!(before.elapsed() >= Duration::from_millis(250));
    expect_auth(
        &mut events,
        &session,
        AuthSessionState::Exited { exit_code: None },
    )
    .await;
    assert_eq!(test_kill_process(leader), Err(Errno::SRCH));
    timeout(DEADLINE, async {
        loop {
            if test_kill_process(child) == Err(Errno::SRCH) {
                break;
            }
            // An orphan can briefly remain a zombie awaiting the system reaper.
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", &child.as_raw_nonzero().to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&state.stdout)
                .trim_start()
                .starts_with('Z')
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!cwd.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn tc_114_03_shim_paths_and_helper_lookup_respect_the_checkout_boundary() {
    for extension in ["cmd", "bat"] {
        let mut f = Fixture::new("");
        f.bin = f
            .bin
            .with_file_name("trusted bin & (fixture) %AFM114_NOEXPAND% ! ^");
        fs::create_dir(&f.bin).unwrap();
        f.path[0] = f.bin.clone();
        let local = f.repo.join("bin");
        write_cli(&local, "fixture-helper", "", "echo CHECKOUT_HELPER");
        write_cli(&f.bin, "fixture-helper", "", "echo TRUSTED_HELPER");
        f.path.insert(0, local.clone());
        f.path.insert(1, PathBuf::from("bin"));
        f.comspec = Some(local.join("fixture-helper.cmd"));
        install_login(&f, "", "set /p \"start=\"\nfixture-helper.cmd");
        if extension == "bat" {
            fs::rename(f.bin.join("codex.cmd"), f.bin.join("codex.bat")).unwrap();
        }
        f.start(true);
        let (mut events, _, _) = f.subscribe().await;
        let session = f.login().await;
        expect_auth(&mut events, &session, AuthSessionState::Running).await;
        let id = &session.session_id;
        let mut display = f.display(id).await;
        display_until(&mut display, |frame| {
            display_text(frame, "TICKET_ENV_UNSET")
        })
        .await;
        assert_eq!(f.request(input(id, b"finish\r")).await, OK);
        let frame =
            display_until(&mut display, |frame| display_text(frame, "TRUSTED_HELPER")).await;
        assert!(!display_text(&frame, "CHECKOUT_HELPER"));
        expect_auth(
            &mut events,
            &session,
            AuthSessionState::Exited { exit_code: Some(0) },
        )
        .await;
        f.assert_retired(&mut display, id).await;
    }
}

#[cfg(windows)]
#[tokio::test]
async fn tc_114_09_conpty_job_reaps_the_shim_and_its_immediate_descendant() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    for ending in ["exit", "stop", "shutdown"] {
        let mut f = Fixture::new("");
        fs::write(
            f.bin.join("worker.ps1"),
            r#"
$self = Get-CimInstance Win32_Process -Filter "ProcessId = $PID"
$self.ParentProcessId | Set-Content -Encoding ascii (Join-Path $env:AFM114_FIXTURE leader)
$PID | Set-Content -Encoding ascii (Join-Path $env:AFM114_FIXTURE child)
Start-Sleep -Seconds 60
"#,
        )
        .unwrap();
        let shim = write_cli(
            &f.bin,
            "codex",
            "",
            r#"
if "%~2"=="status" exit /b 1
start "" /b powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%AFM114_FIXTURE%\worker.ps1"
cd > "%AFM114_FIXTURE%\cwd"
echo JOB_CHILD_STARTED
set /p "finish="
exit /b 0
"#,
        );
        assert!(shim.is_file());
        f.start(true);
        let (mut events, _, _) = f.subscribe().await;
        let session = f.login().await;
        expect_auth(&mut events, &session, AuthSessionState::Running).await;
        let mut display = f.display(&session.session_id).await;
        display_until(&mut display, |frame| {
            display_text(frame, "JOB_CHILD_STARTED")
        })
        .await;
        let mut processes = Vec::new();
        for name in ["leader", "child"] {
            let pid = f.marker(name).await.parse::<u32>().unwrap();
            // SAFETY: this opens only the fixture process with wait access.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(!handle.is_null(), "{name} was not running");
            // SAFETY: OpenProcess returned a valid handle owned by the test.
            processes.push(unsafe { OwnedHandle::from_raw_handle(handle) });
        }
        let cwd = f.cwd().await;
        match ending {
            "exit" => {
                assert_eq!(f.request(input(&session.session_id, b"finish\r")).await, OK);
                expect_auth(
                    &mut events,
                    &session,
                    AuthSessionState::Exited { exit_code: Some(0) },
                )
                .await;
            }
            "stop" => assert_eq!(f.request(stop(&session.session_id)).await, OK),
            _ => f.shutdown().await,
        }
        for handle in processes {
            // SAFETY: handle remains owned by the test until after the wait.
            assert_eq!(
                unsafe { WaitForSingleObject(handle.as_raw_handle(), 2_000) },
                WAIT_OBJECT_0
            );
        }
        if ending != "shutdown" {
            f.assert_retired(&mut display, &session.session_id).await;
        }
        assert!(!cwd.exists());
    }
}

#[tokio::test]
async fn tc_114_10_replay_includes_only_a_running_auth_session() {
    let mut f = Fixture::new("");
    install_prompt(&f);
    f.start(true);
    let (mut before, _, _) = f.subscribe().await;
    assert_no_event(&mut before).await;
    let session = f.login().await;
    expect_auth(&mut before, &session, AuthSessionState::Running).await;
    let (mut during, _, _) = f.subscribe().await;
    expect_auth(&mut during, &session, AuthSessionState::Running).await;
    assert_eq!(f.request(stop(&session.session_id)).await, OK);
    assert!(matches!(
        event(&mut during).await,
        ServerEvent::AuthSessionUpdated {
            session: Some(AuthSessionInfo {
                state: AuthSessionState::Exited { .. },
                ..
            })
        }
    ));
    project_event(&mut during).await;
    let (mut after, _, _) = f.subscribe().await;
    assert_no_event(&mut after).await;
}
