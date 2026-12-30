#![cfg(any(unix, windows))]

#[path = "support/daemon_fixture.rs"]
mod daemon_fixture;

use std::ffi::{OsStr, OsString};
use std::io;
use std::time::Duration;

use core_protocol::{
    ControlMessage, ServerEvent, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use daemon::local_ipc::viewport::{ViewportServer, viewport_endpoint};
use daemon::local_ipc::{EventPublisher, IpcServer, MAX_EVENT_BYTES};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::net::UnixStream as Client;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as Client};

const DEADLINE: Duration = Duration::from_secs(5);

struct Endpoint {
    name: OsString,
    _directory: tempfile::TempDir,
    home: std::path::PathBuf,
}

impl Endpoint {
    fn private() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm9-");
        #[cfg(unix)]
        builder.permissions(std::fs::Permissions::from_mode(0o700));
        let directory = builder.tempdir().unwrap();
        #[cfg(unix)]
        let name = directory.path().join("ipc.sock").into_os_string();
        #[cfg(windows)]
        let name = format!(
            r"\\.\pipe\afm9-test-{}-{}",
            std::process::id(),
            directory.path().file_name().unwrap().to_string_lossy()
        )
        .into();
        Self {
            name,
            home: daemon_fixture::isolated_home(directory.path()),
            _directory: directory,
        }
    }
}

fn daemon_command(endpoint: &Endpoint, state: &std::path::Path) -> std::process::Command {
    daemon_fixture::command(&endpoint.home, state, &endpoint.name)
}

const DOTTED_HARNESS_PATH: &str = "tools/my.tool.exe";

fn write_dotted_harness_fixture(workspace: &std::path::Path, cwd: &std::path::Path) {
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    std::fs::create_dir_all(workspace.join("tools")).unwrap();
    std::fs::create_dir_all(cwd.join("tools")).unwrap();
    #[cfg(unix)]
    let (binary, args) = {
        let path = workspace.join(DOTTED_HARNESS_PATH);
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s' \"$FLEET_CREATE_PROMPT\" > received-prompt\nprintf '%s' \"$0\" > harness-location\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (DOTTED_HARNESS_PATH, "[]")
    };
    #[cfg(windows)]
    let (binary, args) = {
        let fixture = std::env::current_exe().unwrap();
        std::fs::copy(&fixture, workspace.join(DOTTED_HARNESS_PATH)).unwrap();
        // A suffix-replacing lookup can select this competing binary from PATH.
        std::fs::copy(&fixture, cwd.join("tools/my.exe")).unwrap();
        (
            "tools/my.tool",
            "['--ignored', '--exact', 'create_prompt_fixture']",
        )
    };
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!(
        "[harnesses.fixture]\nbinary = './{binary}'\ninteractive_args = {args}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
    )).unwrap();
}

fn dotted_harness_daemon_command(
    endpoint: &Endpoint,
    state: &std::path::Path,
    cwd: &std::path::Path,
) -> std::process::Command {
    let mut command = daemon_command(endpoint, state);
    command.current_dir(cwd);
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(cwd.to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        command.env("PATH", path).env("PATHEXT", ".EXE");
    }
    command
}

async fn assert_dotted_harness_launched_in_worktree(worktree: &std::path::Path) {
    let marker = worktree.join("harness-location");
    let executable = timeout(DEADLINE, async {
        loop {
            if let Ok(executable) = std::fs::read_to_string(&marker)
                && let Ok(path) = std::fs::canonicalize(executable)
            {
                break path;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        executable,
        worktree.join(DOTTED_HARNESS_PATH).canonicalize().unwrap()
    );
}

#[tokio::test]
async fn create_ticket_on_normal_daemon_returns_success() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    let cwd = root.join("daemon-cwd");
    write_dotted_harness_fixture(&workspace, &cwd);
    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index
        .add_path(std::path::Path::new(DOTTED_HARNESS_PATH))
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let started = dotted_harness_daemon_command(&endpoint, &state, &cwd)
        .args(["--run-for", "60", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let state_file = state.join("state.json");
    std::fs::create_dir(&state_file).unwrap();
    let blocked_request = serde_json::json!({
        "protocol_version": 1, "request": "create_ticket", "title": "blocked snapshot",
        "harness_id": "fixture", "base_branch": "main", "prompt": "discard",
        "client_request_key": "blocked-snapshot"
    });
    let failure = session_request(&endpoint, blocked_request.clone()).await;
    assert_eq!(failure["code"], "session_io", "{failure}");
    assert!(failure.get("ticket_id").is_none(), "{failure}");
    assert!(repo.worktrees().unwrap().is_empty());
    let artifact_root = state.join(".fleet/artifacts");
    assert!(std::fs::read_dir(&artifact_root).unwrap().next().is_none());
    assert_eq!(
        repo.branches(Some(git2::BranchType::Local))
            .unwrap()
            .count(),
        1
    );
    std::fs::remove_dir(&state_file).unwrap();
    assert_eq!(session_request(&endpoint, blocked_request).await, failure);
    assert!(repo.worktrees().unwrap().is_empty());

    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "fixture",
            "harness_id": "fixture", "base_branch": "main", "prompt": "literal $(touch SHOULD_NOT_EXIST)\n'quoted'"
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let id = reply["ticket_id"].as_str().unwrap();
    let spec = std::fs::read_to_string(artifact_root.join(id).join("spec.md")).unwrap();
    assert_eq!(
        spec,
        format!(
            "# Ticket specification\n\n- Ticket ID: {id}\n- Harness ID: fixture\n- Base branch: main\n\n## Prompt\n\nliteral $(touch SHOULD_NOT_EXIST)\n'quoted'\n\n## Constraints\n\nNo separate constraints supplied.\n"
        )
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state_file).unwrap()).unwrap();
    let saved = &saved["tickets"][id]["ticket"];
    assert_eq!(saved["id"], id);
    let worktree_path = std::path::Path::new(saved["worktree_path"].as_str().unwrap());
    assert_eq!(worktree_path.file_name().unwrap(), id);
    assert!(worktree_path.is_dir());
    let mut subscriber = connect(&endpoint.name).await;
    let event = next_ticket_event(&mut subscriber).await;
    assert_eq!(event["protocol_version"], 1);
    assert_eq!(event["ticket"]["id"], id);
    assert_eq!(event["ticket"]["title"], "fixture");
    assert_eq!(event["ticket"]["harness_id"], "fixture");
    assert_eq!(event["ticket"]["lane"]["type"], "Working");
    assert_dotted_harness_launched_in_worktree(worktree_path).await;
    assert!(!cwd.join("received-prompt").exists());
    assert!(!workspace.join("received-prompt").exists());
    assert_eq!(
        std::fs::read_to_string(worktree_path.join("received-prompt")).unwrap(),
        "literal $(touch SHOULD_NOT_EXIST)\n'quoted'"
    );
    assert!(!worktree_path.join("SHOULD_NOT_EXIST").exists());
    assert!(
        !std::fs::read_to_string(state.join("daemon.log"))
            .unwrap()
            .contains("touch SHOULD_NOT_EXIST")
    );

    let second = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "restart after receipt",
            "harness_id": "fixture", "base_branch": "main", "prompt": "restart"
        }),
    )
    .await;
    assert_eq!(second["response"], "ok", "{second}");
    let restarted_id = second["ticket_id"].as_str().unwrap();
    drop(subscriber);
    drop(_stop);
    wait_for_daemon_unlock(&state).await;
    restart_without_session(&endpoint, &state);
    let _restart_stop = Stop(&endpoint, &state);
    let mut restored = connect(&endpoint.name).await;
    let tickets = timeout(DEADLINE, async {
        let mut tickets = Vec::new();
        for _ in 0..2 {
            tickets.push(next_ticket_event(&mut restored).await);
        }
        tickets
    })
    .await
    .unwrap();
    let replayed = tickets
        .iter()
        .find(|event| event["ticket"]["id"] == restarted_id)
        .expect("ticket accepted just before restart must be restored");
    let restored_worktree =
        std::path::Path::new(replayed["ticket"]["worktree_path"].as_str().unwrap());
    assert_eq!(restored_worktree.file_name().unwrap(), restarted_id);
    assert!(restored_worktree.is_dir());
    let no_worker = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_input_bytes", "ticket_id": restarted_id, "raw_bytes": [65]
    })).await;
    assert_eq!(no_worker["code"], "not_found");
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_ticket_uses_the_harness_prompt_pattern() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    let fleet = workspace.join(".fleet");
    std::fs::create_dir_all(&fleet).unwrap();
    std::fs::write(
        fleet.join("harnesses.toml"),
        r#"[harnesses.fixture]
binary = '/bin/sh'
interactive_args = ['-c', 'echo "Confirm admitted change!"; read -r reply; [ "$reply" = y ]']
headless_args = []
strengths = []
cost_tier = 'low'
prompt_patterns = ['^Confirm admitted change!$']
"#,
    )
    .unwrap();
    std::fs::write(fleet.join("config.toml"), "verify_cmd = 'git status'\n").unwrap();
    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();

    let started = daemon_command(&endpoint, &state)
        .args(["--run-for", "45", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "Prompt pattern fixture",
            "harness_id": "fixture", "base_branch": "main", "prompt": "Fixture"
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let ticket_id = reply["ticket_id"].as_str().unwrap();
    let mut events = connect(&endpoint.name).await;
    let mut line = String::new();
    let lane = timeout(DEADLINE, async {
        loop {
            line.clear();
            assert_ne!(events.read_line(&mut line).await.unwrap(), 0);
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            let ticket = &event["ticket"];
            if ticket["id"] == ticket_id && ticket["lane"]["type"] == "NeedsYou" {
                break ticket["lane"].clone();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(lane["reason"], "Confirm admitted change!");
    let prompt_id = lane["prompt_id"].as_str().unwrap();
    let approved = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "triage_action", "ticket_id": ticket_id,
            "action": {"type": "approve_prompt", "text": prompt_id}
        }),
    )
    .await;
    assert_eq!(approved["response"], "ok", "{approved}");
}

#[tokio::test]
async fn disconnected_create_reconciles_without_another_worker() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let binary = serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!("[harnesses.fixture]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'create_prompt_fixture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n")).unwrap();
    std::fs::write(
        workspace.join(".fleet/config.toml"),
        "max_concurrent_workers = 2\n",
    )
    .unwrap();
    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let output = daemon_command(&endpoint, &state)
        .args(["--run-for", "60", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let request = serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"fixture","harness_id":"fixture","base_branch":"main","prompt":"secret","client_request_key":"opaque-1"});
    let mut client = connect(&endpoint.name).await;
    client
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    timeout(DEADLINE, async {
        while repo.worktrees().unwrap().is_empty() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    drop(client);
    let reply = timeout(DEADLINE, async {
        loop {
            let reply = session_request(&endpoint, request.clone()).await;
            if reply["code"] != "busy" {
                break reply;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(reply["response"], "ok", "{reply}");
    let again = session_request(&endpoint, request.clone()).await;
    assert_eq!(again, reply);
    let mut mismatch = request;
    mismatch["prompt"] = "different".into();
    assert_eq!(
        session_request(&endpoint, mismatch).await["code"],
        "invalid_request"
    );
    let mut invalid = serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"fixture","harness_id":"fixture","base_branch":"main","prompt":"secret","client_request_key":""});
    assert_eq!(
        session_request(&endpoint, invalid.clone()).await["code"],
        "invalid_request"
    );
    invalid["client_request_key"] = "x".repeat(129).into();
    assert_eq!(
        session_request(&endpoint, invalid).await["code"],
        "invalid_request"
    );
    assert_eq!(repo.worktrees().unwrap().len(), 1);
    let id = reply["ticket_id"].as_str().unwrap();
    let worktree = repo.find_worktree(id).unwrap();
    let marker = worktree.path().join("received-prompt");
    timeout(DEADLINE, async {
        while !marker.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "secret");
    assert!(
        !std::fs::read_to_string(state.join("daemon.log"))
            .unwrap()
            .contains("secret")
    );
}

#[tokio::test]
async fn failed_create_ticket_preserves_existing_worktree() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    let managed = root.join("worktrees");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let missing_worker = root.join("does-not-exist.exe");
    let binary = serde_json::to_string(missing_worker.to_str().unwrap()).unwrap();
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!(
        "[harnesses.fixture]\nbinary = {binary}\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
    )).unwrap();
    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let base = repo
        .commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let existing = daemon::worktree::provision(&workspace, "T-11", "keep", Some(&managed)).unwrap();
    std::fs::write(existing.path.join("keep"), "untouched").unwrap();
    let started = daemon_command(&endpoint, &state)
        .args(["--run-for", "60", "--trusted-repo"])
        .arg(&workspace)
        .arg("--worktree-root")
        .arg(&managed)
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "fixture",
            "harness_id": "fixture", "base_branch": "main", "prompt": "failed start", "client_request_key": "failed-key"
        }),
    )
    .await;
    assert_eq!(
        reply,
        serde_json::json!({"protocol_version": 1, "response": "error", "code": "harness_unavailable"}),
        "a missing-CLI reply must not contain the configured binary or any host paths"
    );
    let retry = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "create_ticket", "title": "fixture",
        "harness_id": "fixture", "base_branch": "main", "prompt": "failed start", "client_request_key": "failed-key"
    })).await;
    assert_eq!(retry, reply);
    // Admission failures occupy receipts too; no key is silently evicted at capacity.
    for n in 0..255 {
        let result = session_request(&endpoint, serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "fixture",
            "harness_id": "unknown", "base_branch": "main", "prompt": "x", "client_request_key": format!("key-{n}")
        })).await;
        assert_eq!(result["code"], "invalid_request", "{n}: {result}");
    }
    let full = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "create_ticket", "title": "fixture",
        "harness_id": "unknown", "base_branch": "main", "prompt": "x", "client_request_key": "overflow"
    })).await;
    assert_eq!(full["code"], "busy");
    let retained = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "create_ticket", "title": "fixture",
        "harness_id": "fixture", "base_branch": "main", "prompt": "failed start", "client_request_key": "failed-key"
    })).await;
    assert_eq!(retained, reply);
    let unkeyed = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "fixture",
            "harness_id": "unknown", "base_branch": "main", "prompt": "x"
        }),
    )
    .await;
    assert_eq!(unkeyed["code"], "invalid_request");
    assert_eq!(
        std::fs::read_to_string(existing.path.join("keep")).unwrap(),
        "untouched"
    );
    assert_eq!(
        std::fs::read_dir(existing.path.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    let names = repo.worktrees().unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(names.get(0).unwrap().unwrap(), "T-11");
    assert_eq!(
        repo.find_reference("refs/heads/main").unwrap().target(),
        Some(base)
    );
    assert_eq!(
        repo.branches(Some(git2::BranchType::Local))
            .unwrap()
            .count(),
        2
    );
}

#[test]
#[ignore = "direct harness subprocess fixture"]
fn create_prompt_fixture() {
    std::fs::write(
        "received-prompt",
        std::env::var("FLEET_CREATE_PROMPT").unwrap(),
    )
    .unwrap();
    #[cfg(windows)]
    std::fs::write(
        "harness-location",
        std::env::current_exe().unwrap().to_str().unwrap(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
#[ignore = "direct harness subprocess fixture"]
fn routing_worker_fixture() {
    use std::io::Write;
    for line in std::io::stdin().lines() {
        let line = line.unwrap();
        if line.trim() == "quit" {
            break;
        }
        if line.trim() == "dimensions" {
            let (rows, cols) = routing_dimensions();
            println!("DIMENSIONS-{rows}-{cols}");
        } else {
            println!("OUTPUT-{}", line.trim());
        }
        std::io::stdout().flush().unwrap();
    }
}

#[cfg(unix)]
fn routing_dimensions() -> (u16, u16) {
    worker_dimensions()
}

#[cfg(windows)]
fn routing_dimensions() -> (u16, u16) {
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    let mut info = unsafe { std::mem::zeroed::<CONSOLE_SCREEN_BUFFER_INFO>() };
    assert_ne!(
        unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) },
        0
    );
    (
        (info.srWindow.Bottom - info.srWindow.Top + 1) as u16,
        (info.srWindow.Right - info.srWindow.Left + 1) as u16,
    )
}

#[tokio::test]
async fn admitted_workers_route_independently() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let binary = serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!("[harnesses.fixture]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'routing_worker_fixture', '--nocapture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n")).unwrap();
    std::fs::write(
        workspace.join(".fleet/config.toml"),
        "max_concurrent_workers = 2\nverify_cmd = 'git status --porcelain'\n",
    )
    .unwrap();
    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let output = daemon_command(&endpoint, &state)
        .args(["--run-for", "60", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let create = || serde_json::json!({"protocol_version": 1, "request":"create_ticket", "title":"fixture", "harness_id":"fixture", "base_branch":"main", "prompt":"hello"});
    let first = session_request(&endpoint, create()).await;
    let second = session_request(&endpoint, create()).await;
    let a = first["ticket_id"].as_str().unwrap();
    let b = second["ticket_id"].as_str().unwrap();
    assert_ne!(a, b);
    let full = session_request(&endpoint, create()).await;
    assert_eq!(full["code"], "busy");
    let wrong = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_resize","ticket_id":"T-999","rows":24,"cols":80})).await;
    assert_eq!(wrong["code"], "not_found");
    let viewport_name = viewport_endpoint(&endpoint.name);
    let mut display_a = connect(&viewport_name).await;
    display_a
        .write_all(format!("{a}\n").as_bytes())
        .await
        .unwrap();
    let mut display_b = connect(&viewport_name).await;
    display_b
        .write_all(format!("{b}\n").as_bytes())
        .await
        .unwrap();
    for (id, text) in [(a, "only-first"), (b, "only-second")] {
        let input = format!("{text}\r");
        let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":id,"raw_bytes":input.as_bytes()})).await;
        assert_eq!(reply["response"], "ok", "{reply}");
    }
    await_frame(&mut display_a, "first worker", |frame| {
        viewport::contains(frame, "OUTPUT-only-first")
            && !viewport::contains(frame, "OUTPUT-only-second")
    })
    .await;
    await_frame(&mut display_b, "second worker", |frame| {
        viewport::contains(frame, "OUTPUT-only-second")
            && !viewport::contains(frame, "OUTPUT-only-first")
    })
    .await;
    let resized = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_resize","ticket_id":b,"rows":36,"cols":109})).await;
    assert_eq!(resized["response"], "ok", "{resized}");
    await_frame(&mut display_b, "resized second worker", |frame| {
        frame.rows.len() == 36
            && frame.rows[35]
                .iter()
                .map(|run| run.text.len())
                .sum::<usize>()
                == 109
    })
    .await;
    let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":b,"raw_bytes":b"dimensions\r"})).await;
    assert_eq!(reply["response"], "ok", "{reply}");
    await_frame(&mut display_b, "child PTY dimensions", |frame| {
        viewport::contains(frame, "DIMENSIONS-36-109")
    })
    .await;
    let quit = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":a,"raw_bytes":b"quit\r"})).await;
    assert_eq!(quit["response"], "ok", "{quit}");
    timeout(DEADLINE, async {
        loop {
            let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_resize","ticket_id":a,"rows":24,"cols":80})).await;
            if reply["code"] == "not_found" { break; }
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":b,"raw_bytes":b"after-exit\r"})).await;
    assert_eq!(reply["response"], "ok", "{reply}");
    await_frame(&mut display_b, "surviving worker", |frame| {
        viewport::contains(frame, "OUTPUT-after-exit")
    })
    .await;
    // Closing the PTY route precedes watcher and session cleanup. The worker
    // slot remains reserved until cleanup finishes, so admission can be busy.
    let replacement = timeout(DEADLINE, async {
        loop {
            let replacement = session_request(&endpoint, create()).await;
            if replacement["code"] != "busy" {
                assert_eq!(replacement["response"], "ok", "{replacement}");
                break replacement;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("replacement worker admitted after cleanup");
    let c = replacement["ticket_id"].as_str().unwrap();
    let notification = |id| {
        serde_json::json!({
            "protocol_version": 1, "request": "hook_notify", "ticket_id": id,
            "hook": {"type": "notification", "permission_reason": "Permission requested in second worker"}
        })
    };
    let missing = session_request(&endpoint, notification(a)).await;
    assert_eq!(missing["code"], "not_found", "{missing}");
    let started = std::time::Instant::now();
    let routed = session_request(&endpoint, notification(b)).await;
    let route_elapsed = started.elapsed();
    assert_eq!(routed["response"], "ok", "{routed}");
    let mut events = connect(&endpoint.name).await;
    timeout(DEADLINE, async {
        let mut saw_second = false;
        let mut saw_replacement = false;
        let mut line = String::new();
        while !saw_second || !saw_replacement {
            line.clear();
            assert_ne!(events.read_line(&mut line).await.unwrap(), 0);
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            let ticket = &event["ticket"];
            if ticket["id"] == b {
                assert_eq!(ticket["lane"]["type"], "NeedsYou");
                assert_eq!(
                    ticket["lane"]["reason"],
                    "Permission requested in second worker"
                );
                saw_second = true;
            } else if ticket["id"] == c {
                assert_eq!(ticket["lane"]["type"], "Working");
                saw_replacement = true;
            }
        }
    })
    .await
    .expect("notification updated only the targeted worker");
    eprintln!("Admitted worker acknowledged permission in {route_elapsed:?}");
}

#[tokio::test]
async fn zero_worker_limit_disables_admission() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let workspace = root.join("project");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    std::fs::write(
        workspace.join(".fleet/config.toml"),
        "max_concurrent_workers = 0\n",
    )
    .unwrap();
    let _repo = git2::Repository::init(&workspace).unwrap();
    let output = daemon_command(&endpoint, &state)
        .args(["--run-for", "60", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"fixture","harness_id":"fixture","base_branch":"main","prompt":"hello"})).await;
    assert_eq!(reply["code"], "busy", "{reply}");
    assert!(!state.join("worktrees").exists());
}

#[tokio::test]
async fn occupied_endpoint_prevents_readiness_and_releases_instance_lock() {
    let endpoint = Endpoint::private();
    let state = endpoint._directory.path().join("daemon-state");
    let existing = IpcServer::bind(&endpoint.name).unwrap();
    let failed = daemon_command(&endpoint, &state)
        .args(["--run-for", "0"])
        .output()
        .unwrap();
    assert!(
        !failed.status.success() && failed.stdout.is_empty(),
        "{failed:?}"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("cannot bind IPC endpoint"),
        "{failed:?}"
    );
    assert!(daemon::Lifecycle::try_acquire(&state).unwrap().is_some());

    drop(existing);
    let restart = daemon_command(&endpoint, &state)
        .args(["--foreground", "--run-for", "0"])
        .output()
        .unwrap();
    assert!(restart.status.success(), "{restart:?}");
    assert!(String::from_utf8_lossy(&restart.stdout).contains("event=ready pid="));
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_claude_worktree_receives_session_hooks() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let workspace = root.join("isolated checkout");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let worker = root.join("claude fixture");
    std::fs::write(
        &worker,
        r#"#!/bin/sh
set -eu
[ "$1" = '--settings' ]
[ "$3" = '--verbose' ]
printf '%s\n' "$2" > observed-settings.json
printf '%s\n' "$FLEET_TICKET_ID" > observed-ticket
printf '%s\n' "$FLEET_IPC_ENDPOINT" > pending-endpoint
mv pending-endpoint observed-endpoint
"#,
    )
    .unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
    let binary = serde_json::to_string(&worker).unwrap();
    std::fs::write(
        workspace.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.claude-code]\nbinary = {binary}\ninteractive_args = ['--verbose']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();

    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_path(std::path::Path::new(".fleet/harnesses.toml"))
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();

    let state = root.join("daemon-state");
    let output = daemon_command(&endpoint, &state)
        .args(["--run-for", "30", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "hook test",
            "harness_id": "claude-code", "base_branch": "main", "prompt": "fixture"
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let id = reply["ticket_id"].as_str().unwrap();
    let worktree = std::fs::read_dir(state.join("worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(id);
    timeout(DEADLINE, async {
        while !worktree.join("observed-endpoint").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("admitted harness ran in its linked worktree");
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(worktree.join("observed-settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        settings["hooks"]["PermissionRequest"][0]["hooks"][0]["command"],
        "fleet-ctl notify --event Notification --hook-stdin"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("observed-ticket")).unwrap(),
        format!("{id}\n")
    );
    let expected_endpoint = format!("{}\n", endpoint.name.to_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(worktree.join("observed-endpoint")).unwrap(),
        expected_endpoint
    );
    assert!(!worktree.join(".claude").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_antigravity_worktree_receives_and_cleans_workspace_hooks() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let workspace = root.join("antigravity checkout");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let worker = root.join("agy fixture");
    std::fs::write(
        &worker,
        r#"#!/bin/sh
set -eu
cat .agents/hooks.json > "$HOOK_OUTPUT.pending"
mv "$HOOK_OUTPUT.pending" "$HOOK_OUTPUT"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
    let binary = serde_json::to_string(&worker).unwrap();
    std::fs::write(
        workspace.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.gemini-cli]\nbinary = {binary}\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();

    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_path(std::path::Path::new(".fleet/harnesses.toml"))
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();

    let snapshot = root.join("antigravity-hooks.json");
    let state = root.join("daemon-state");
    let output = daemon_command(&endpoint, &state)
        .env("HOOK_OUTPUT", &snapshot)
        .args(["--run-for", "30", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "hook test",
            "harness_id": "gemini-cli", "base_branch": "main", "prompt": "fixture"
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let id = reply["ticket_id"].as_str().unwrap();
    let worktree = std::fs::read_dir(state.join("worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(id);
    timeout(DEADLINE, async {
        while !snapshot.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Antigravity fixture observed generated workspace hooks");
    let hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    let fleet = &hooks[format!("agent-fleet-{id}")];
    assert_eq!(fleet["PreToolUse"][0]["matcher"], "*");
    assert!(
        fleet["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&format!("--ticket {id} --event PreToolUse --hook-stdin"))
    );
    assert!(
        fleet["Stop"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&format!("--ticket {id} --event Stop --hook-stdin"))
    );
    timeout(DEADLINE, async {
        while worktree.join(".agents/hooks.json").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("generated Antigravity hook config was removed after worker exit");
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_codex_worktree_receives_and_cleans_workspace_hooks() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let workspace = root.join("codex checkout");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let worker = root.join("codex fixture");
    std::fs::write(
        &worker,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$ARGS_OUTPUT.pending"
mv "$ARGS_OUTPUT.pending" "$ARGS_OUTPUT"
cat .codex/hooks.json > "$HOOK_OUTPUT.pending"
mv "$HOOK_OUTPUT.pending" "$HOOK_OUTPUT"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
    let binary = serde_json::to_string(&worker).unwrap();
    std::fs::write(
        workspace.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.codex]\nbinary = {binary}\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();

    let repo = git2::Repository::init(&workspace).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_path(std::path::Path::new(".fleet/harnesses.toml"))
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();

    let snapshot = root.join("codex-hooks.json");
    let args_snapshot = root.join("codex-args.txt");
    let vendor_bin = root.join("vendor-bin");
    std::fs::create_dir(&vendor_bin).unwrap();
    let vendor = vendor_bin.join("opencode");
    std::fs::write(&vendor, "#!/bin/sh\n: > \"$VENDOR_PROBE_MARKER\"\n").unwrap();
    std::fs::set_permissions(&vendor, std::fs::Permissions::from_mode(0o700)).unwrap();
    let probe_marker = root.join("vendor-probed");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path =
        std::env::join_paths(std::iter::once(vendor_bin).chain(std::env::split_paths(&path)))
            .unwrap();
    let state = root.join("daemon-state");
    let output = daemon_command(&endpoint, &state)
        .env("PATH", path)
        .env("VENDOR_PROBE_MARKER", &probe_marker)
        .env("HOOK_OUTPUT", &snapshot)
        .env("ARGS_OUTPUT", &args_snapshot)
        .args(["--run-for", "30", "--trusted-repo"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let mut subscriber = connect(&endpoint.name).await;
    expect_worktree_count(&mut subscriber, 0).await;
    let selected = next_event(&mut subscriber).await;
    assert_eq!(selected["event"], "project_changed");
    let profiles = &selected["project"]["harnesses"];
    assert_eq!(profiles["codex"]["available"], true);
    assert!(profiles["codex"].get("auth_readiness").is_none());
    for id in core_protocol::default_profiles()
        .keys()
        .filter(|id| *id != "codex")
    {
        assert_eq!(profiles[id]["auth_readiness"], "not_installed", "{id}");
    }
    assert!(!snapshot.exists() && !args_snapshot.exists());
    assert!(!probe_marker.exists());
    drop(subscriber);

    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "create_ticket", "title": "Codex hook test",
            "harness_id": "codex", "base_branch": "main", "prompt": "fixture"
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let id = reply["ticket_id"].as_str().unwrap();
    let worktree = std::fs::read_dir(state.join("worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(id);
    timeout(DEADLINE, async {
        while !snapshot.exists() || !args_snapshot.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Codex fixture observed generated workspace hooks and launch args");
    let hooks: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    assert!(
        hooks["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&format!("--ticket {id} --event PreToolUse --hook-stdin"))
    );
    assert!(
        hooks["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&format!("--ticket {id} --event Notification --hook-stdin"))
    );
    assert!(
        !std::fs::read_to_string(&args_snapshot)
            .unwrap()
            .lines()
            .any(|arg| arg == "--dangerously-bypass-hook-trust")
    );
    timeout(DEADLINE, async {
        while worktree.join(".codex").exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("generated Codex hook config directory was removed after worker exit");
}

#[cfg(unix)]
#[test]
#[ignore = "subprocess fixture launched by the normal daemon"]
fn interactive_worker_fixture() {
    // Gate the fixture so the no-replay exit subscription is connected before
    // the child can report a result. This is test coordination only.
    let started = std::time::Instant::now();
    while !std::path::Path::new("client-ready").exists() {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "fixture did not see client readiness in its workspace"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let id = std::env::var("FLEET_TICKET_ID").unwrap();
    assert_eq!(
        std::fs::read_to_string("workspace-marker").unwrap(),
        "isolated"
    );
    std::fs::write("worker-pid", std::process::id().to_string()).unwrap();
    let prompts = if std::path::Path::new("repeat-prompt").exists() {
        2
    } else {
        1
    };
    for _ in 0..prompts {
        if prompts == 2 || std::path::Path::new("custom-prompt").exists() {
            println!("worker {id}: confirm cleanup!");
        } else {
            println!("worker {id}: continue? [y/N]");
        }
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        assert_eq!(input.trim(), "y");
    }
    assert_eq!(worker_dimensions(), (36, 109));
}

#[cfg(unix)]
fn worker_dimensions() -> (u16, u16) {
    let size = rustix::termios::tcgetwinsize(std::io::stdout()).unwrap();
    (size.ws_row, size.ws_col)
}

#[cfg(windows)]
const POWERSHELL_FIXTURE: &str = r#"
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'worker-cwd'), $PWD.Path)
$deadline = [DateTime]::UtcNow.AddSeconds(15)
while (-not (Test-Path -LiteralPath 'client-ready')) {
    if ([DateTime]::UtcNow -gt $deadline) { throw 'missing client readiness' }
    Start-Sleep -Milliseconds 10
}
if ($env:FLEET_TICKET_ID -ne 'T-25') { throw 'wrong ticket' }
if ([IO.File]::ReadAllText((Join-Path $PWD 'workspace-marker')) -ne 'isolated') { throw 'wrong workspace' }
Set-Content -LiteralPath 'worker-pid' -Value $PID
try {
    if (Test-Path -LiteralPath 'custom-prompt') {
        [Console]::WriteLine('worker T-25: confirm cleanup!')
    } else {
        [Console]::WriteLine('worker T-25: continue? [y/N]')
    }
    $inputLine = [Console]::ReadLine()
    if ($inputLine -ne 'y') { throw "wrong input: [$inputLine]" }
    if ([Console]::WindowWidth -ne 109 -or [Console]::WindowHeight -ne 36) {
        throw "wrong dimensions: $([Console]::WindowWidth)x$([Console]::WindowHeight)"
    }
} catch {
    [IO.File]::WriteAllText((Join-Path $PSScriptRoot 'worker-error'), $_.ToString())
    throw
}
exit 0
"#;

#[cfg(unix)]
#[tokio::test]
async fn abort_reaps_explicit_session_and_emits_exit() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let workspace = root.join("workspace");
    let state = root.join("state");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    std::fs::write(workspace.join(".fleet/harnesses.toml"),
        "[harnesses.fixture]\nbinary = '/bin/sleep'\ninteractive_args = ['60']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n").unwrap();
    let output = daemon_command(&endpoint, &state)
        .args([
            "--run-for",
            "60",
            "--ticket",
            "T-25",
            "--harness",
            "fixture",
            "--workspace",
        ])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let mut events = connect(&endpoint.name).await;
    expect_lane(&mut events, "Working").await;
    let wrong = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "triage_action", "ticket_id": "T-26",
            "action": {"type": "abort_ticket"}
        }),
    )
    .await;
    assert_eq!(wrong["response"], "error");
    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "triage_action", "ticket_id": "T-25",
            "action": {"type": "abort_ticket"}
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok");
    let mut line = String::new();
    timeout(DEADLINE, events.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let event: ControlMessage<ServerEvent> = serde_json::from_str(&line).unwrap();
    assert!(
        matches!(event.payload, ServerEvent::PtyExited { ticket_id, .. } if ticket_id == "T-25")
    );
}

#[test]
#[ignore = "subprocess fixture launched by the diff integration test"]
fn idle_diff_worker_fixture() {
    let workspace = std::env::current_dir().unwrap();
    let exit_request = workspace
        .parent()
        .unwrap()
        .join("diff-worker-exit-requested");
    let deadline = std::time::Instant::now() + Duration::from_secs(25);
    while !exit_request.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "diff worker exit was not requested"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Exit immediately: polling/debounce alone cannot publish this change.
    std::fs::write(workspace.join("final-edit"), "last change\n").unwrap();
}

#[tokio::test]
async fn admitted_session_replays_final_diff_and_worktree_after_restart() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let repo_path = root.join("repo");
    let worktrees = root.join("worktrees");
    let state = root.join("state");
    std::fs::create_dir_all(repo_path.join(".fleet")).unwrap();
    let binary = serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    std::fs::write(repo_path.join(".fleet/harnesses.toml"), format!("[harnesses.fixture]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'idle_diff_worker_fixture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n")).unwrap();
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
    let output = daemon_command(&endpoint, &state)
        .args(["--run-for", "30", "--trusted-repo"])
        .arg(&repo_path)
        .arg("--worktree-root")
        .arg(&worktrees)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let stop = Stop(&endpoint, &state);
    let reply = session_request(&endpoint, serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"Chosen title","harness_id":"fixture","base_branch":"main","prompt":"hello"})).await;
    let id = reply["ticket_id"].as_str().unwrap();
    let wt = repo
        .find_worktree(repo.worktrees().unwrap().get(0).unwrap().unwrap())
        .unwrap()
        .path()
        .to_owned();
    let mut events = connect(&endpoint.name).await;
    let initial = next_ticket_event(&mut events).await;
    assert_eq!(initial["ticket"]["id"], id);
    assert_eq!(initial["ticket"]["title"], "Chosen title");
    std::fs::write(wt.join("new-file"), "one\ntwo\n").unwrap();
    let live = serde_json::json!({"added":2,"removed":0,"files_changed":1});
    timeout(DEADLINE, async {
        loop {
            if next_ticket_event(&mut events).await["ticket"]["diff"] == live {
                break;
            }
        }
    })
    .await
    .unwrap();
    let mut late = connect(&endpoint.name).await;
    assert_eq!(next_ticket_event(&mut late).await["ticket"]["diff"], live);
    std::fs::write(wt.parent().unwrap().join("diff-worker-exit-requested"), "").unwrap();
    let final_diff = serde_json::json!({"added":3,"removed":0,"files_changed":2});
    let mut seen = false;
    timeout(DEADLINE, async {
        loop {
            let e = next_event(&mut events).await;
            if e["event"] == "pty_exited" {
                assert!(seen);
                break;
            }
            seen |= e["ticket"]["diff"] == final_diff;
        }
    })
    .await
    .unwrap();
    expect_worktree_count(&mut events, 0).await;
    let mut after = connect(&endpoint.name).await;
    let snapshot = next_ticket_event(&mut after).await;
    assert_eq!(snapshot["ticket"]["diff"], final_diff);
    assert_eq!(snapshot["ticket"]["title"], "Chosen title");
    let linked = std::path::Path::new(snapshot["ticket"]["worktree_path"].as_str().unwrap());
    assert_eq!(linked.canonicalize().unwrap(), wt.canonicalize().unwrap());
    assert!(git2::Repository::open(linked).unwrap().is_worktree());

    drop(events);
    drop(late);
    drop(after);
    drop(stop);
    wait_for_daemon_unlock(&state).await;
    restart_without_session(&endpoint, &state);
    let _stop = Stop(&endpoint, &state);
    let mut restored = connect(&endpoint.name).await;
    assert_eq!(next_ticket_event(&mut restored).await, snapshot);
    let route = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1, "request": "pty_resize", "ticket_id": id, "rows": 24, "cols": 80
        }),
    )
    .await;
    assert_eq!(route["code"], "not_found", "{route}");
}

#[tokio::test]
async fn recovered_session_publishes_live_diff_without_verifier() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let repo_path = root.join("repo");
    std::fs::create_dir_all(repo_path.join(".fleet")).unwrap();
    let binary = serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    std::fs::write(repo_path.join(".fleet/harnesses.toml"), format!("[harnesses.fixture]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'idle_diff_worker_fixture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n")).unwrap();
    let repo = git2::Repository::init(&repo_path).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
        .unwrap();
    let worktrees = root.join("worktrees");
    let worktree =
        daemon::worktree::provision(&repo_path, "T-17", "diff", Some(&worktrees)).unwrap();
    let linked = git2::Repository::open(&worktree.path).unwrap();
    std::fs::write(worktree.path.join("committed"), "branch change\n").unwrap();
    let mut index = linked.index().unwrap();
    index.add_path(std::path::Path::new("committed")).unwrap();
    index.write().unwrap();
    let tree = linked.find_tree(index.write_tree().unwrap()).unwrap();
    let head = linked.head().unwrap().peel_to_commit().unwrap();
    linked
        .commit(Some("HEAD"), &sig, &sig, "worker edit", &tree, &[&head])
        .unwrap();
    let state = root.join("state");
    let output = daemon_command(&endpoint, &state)
        .args([
            "--run-for",
            "30",
            "--ticket",
            "T-17",
            "--harness",
            "fixture",
            "--workspace",
        ])
        .arg(&worktree.path)
        .arg("--trusted-repo")
        .arg(&repo_path)
        .arg("--worktree-root")
        .arg(&worktrees)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let mut events = connect(&endpoint.name).await;
    receive(&mut events, &ServerEvent::ActiveWorktreeCount { count: 1 }).await;
    let project = next_event(&mut events).await;
    assert_eq!(project["event"], "project_changed");
    assert_eq!(
        project["project"]["path"],
        serde_json::json!(repo_path.canonicalize().unwrap())
    );
    assert!(project["revision"].as_u64().unwrap() > 0);
    let initial = next_event(&mut events).await;
    assert_eq!(initial["protocol_version"], 1);
    assert_eq!(initial["event"], "ticket_updated");
    assert_eq!(
        initial["ticket"]["diff"],
        serde_json::json!({"added": 1, "removed": 0, "files_changed": 1})
    );
    std::fs::write(worktree.path.join("new-file"), "one\ntwo\n").unwrap();
    let update = timeout(Duration::from_secs(2), next_ticket_event(&mut events))
        .await
        .expect("live diff event");
    assert_eq!(
        update["ticket"]["diff"],
        serde_json::json!({"added": 3, "removed": 0, "files_changed": 2})
    );
    let mut late = connect(&endpoint.name).await;
    receive(&mut late, &ServerEvent::ActiveWorktreeCount { count: 1 }).await;
    assert_eq!(next_event(&mut late).await, project);
    let snapshot = next_event(&mut late).await;
    assert_eq!(snapshot["event"], "ticket_updated");
    assert_eq!(snapshot["ticket"]["diff"], update["ticket"]["diff"]);

    std::fs::write(
        worktree
            .path
            .parent()
            .unwrap()
            .join("diff-worker-exit-requested"),
        "",
    )
    .unwrap();
    let final_diff = serde_json::json!({"added": 4, "removed": 0, "files_changed": 3});
    let mut final_update = false;
    timeout(DEADLINE, async {
        loop {
            let event = next_event(&mut events).await;
            if event["event"] == "pty_exited" {
                assert!(
                    final_update,
                    "worker exited before its final diff was published"
                );
                break;
            }
            final_update |= event["ticket"]["diff"] == final_diff;
        }
    })
    .await
    .unwrap();
    expect_worktree_count(&mut events, 0).await;

    let mut after_exit = connect(&endpoint.name).await;
    receive(
        &mut after_exit,
        &ServerEvent::ActiveWorktreeCount { count: 0 },
    )
    .await;
    assert_eq!(next_event(&mut after_exit).await, project);
    let snapshot = next_event(&mut after_exit).await;
    assert_eq!(snapshot["event"], "ticket_updated");
    assert_eq!(snapshot["ticket"]["lane"]["type"], "InReview");
    assert_eq!(snapshot["ticket"]["diff"], final_diff);
    assert_eq!(
        snapshot["ticket"]["worktree_path"],
        serde_json::json!(worktree.path.canonicalize().unwrap())
    );
    drop(events);
    drop(late);
    drop(after_exit);
    drop(_stop);
    wait_for_daemon_unlock(&state).await;

    restart_without_session(&endpoint, &state);
    let _stop = Stop(&endpoint, &state);
    let mut restored = connect(&endpoint.name).await;
    receive(
        &mut restored,
        &ServerEvent::ActiveWorktreeCount { count: 0 },
    )
    .await;
    expect_unselected_project(&mut restored).await;
    assert_eq!(next_event(&mut restored).await, snapshot);
}

#[tokio::test]
async fn normal_daemon_routes_interactive_pty_session() {
    exercise_ticket_session(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn failing_verification_never_marks_ticket_ready_to_merge() {
    exercise_ticket_session(false, false).await;
}

#[tokio::test]
async fn hook_permission_takes_priority_without_bypassing_pty_approval() {
    exercise_ticket_session(true, true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn hook_permission_is_supported_without_a_verifier() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("daemon-state");
    let workspace = root.join("ticket-workspace");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    let binary = serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    std::fs::write(
        workspace.join(".fleet/harnesses.toml"),
        format!(
            "[harnesses.fixture]\nbinary = {binary}\ninteractive_args = ['--ignored', '--exact', 'interactive_worker_fixture', '--nocapture']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    )
    .unwrap();
    std::fs::write(workspace.join("workspace-marker"), "isolated").unwrap();

    let output = daemon_command(&endpoint, &state)
        .args([
            "--run-for",
            "60",
            "--ticket",
            "T-25",
            "--harness",
            "fixture",
            "--workspace",
        ])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let mut events = connect(&endpoint.name).await;
    expect_lane(&mut events, "Working").await;

    let reply = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 1,
            "request": "hook_notify",
            "ticket_id": "T-25",
            "hook": {
                "type": "notification",
                "permission_reason": "Permission requested for Bash"
            }
        }),
    )
    .await;
    assert_eq!(reply["response"], "ok", "{reply}");
    let lane = expect_lane(&mut events, "NeedsYou").await;
    assert_eq!(
        lane["ticket"]["lane"]["reason"],
        "Permission requested for Bash"
    );
}

async fn exercise_ticket_session(verify_ok: bool, use_hook: bool) {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("daemon-state");
    let workspace = root.join("ticket-workspace");
    std::fs::create_dir_all(workspace.join(".fleet")).unwrap();
    std::fs::write(workspace.join("workspace-marker"), "isolated").unwrap();
    #[cfg(unix)]
    let (binary, args) = (
        serde_json::to_string(std::env::current_exe().unwrap().to_str().unwrap()).unwrap(),
        "['--ignored', '--exact', 'interactive_worker_fixture', '--nocapture']".to_owned(),
    );
    #[cfg(windows)]
    let (binary, args) = {
        let fixture = workspace.join("fixture.ps1");
        std::fs::write(&fixture, POWERSHELL_FIXTURE).unwrap();
        let script = serde_json::to_string(fixture.to_str().unwrap()).unwrap();
        (
            String::from("'powershell.exe'"),
            format!("['-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', {script}]"),
        )
    };
    let (prompt, prompt_config) = if verify_ok && !use_hook {
        ("worker T-25: continue? [y/N]", "")
    } else {
        (
            "worker T-25: confirm cleanup!",
            "prompt_patterns = ['confirm cleanup!$']\n",
        )
    };
    std::fs::write(workspace.join(".fleet/harnesses.toml"), format!(
        "[harnesses.fixture]\nbinary = {binary}\ninteractive_args = {args}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n{prompt_config}"
    )).unwrap();

    let verifier = if verify_ok {
        "git tag afm25-verified"
    } else {
        "git rev-parse --verify nonexistent-afm25-ref"
    };
    std::fs::write(
        workspace.join(".fleet/config.toml"),
        format!("verify_cmd = '{verifier}'\n"),
    )
    .unwrap();
    std::fs::write(
        workspace.join(".gitignore"),
        "client-ready\ncustom-prompt\nworker-pid\nworker-cwd\nworker-error\nrepeat-prompt\n",
    )
    .unwrap();
    let repo = fixture_ticket_repo(&workspace);
    if !verify_ok {
        std::fs::write(workspace.join("repeat-prompt"), "repeat").unwrap();
    }
    if use_hook {
        std::fs::write(workspace.join("custom-prompt"), "custom").unwrap();
    }

    let start_session = || {
        let output = daemon_command(&endpoint, &state)
            .args([
                "--run-for",
                "60",
                "--ticket",
                "T-25",
                "--harness",
                "fixture",
                "--workspace",
            ])
            .arg(&workspace)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    start_session();

    struct Stop<'a>(&'a Endpoint, &'a std::path::Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let workspace = self.1.parent().unwrap().join("ticket-workspace");
                for name in ["worker-cwd", "worker-error"] {
                    if let Ok(detail) = std::fs::read_to_string(workspace.join(name)) {
                        eprintln!("{name}: {detail}");
                    }
                }
            }
            let _ = daemon_command(self.0, self.1).arg("--stop").output();
        }
    }
    let _stop = Stop(&endpoint, &state);
    let mut events = connect(&endpoint.name).await;
    expect_lane(&mut events, "Working").await;
    let dismiss = |prompt: &str| {
        session_request(
            &endpoint,
            serde_json::json!({
                "protocol_version": 1, "request": "triage_action", "ticket_id": "T-25",
                "action": {"type": "dismiss_hook_prompt", "text": prompt}
            }),
        )
    };
    let hook_prompt = if use_hook {
        for hook in [
            serde_json::json!({"type": "pre_tool_use"}),
            serde_json::json!({"type": "notification"}),
            serde_json::json!({"type": "stop"}),
        ] {
            let response = session_request(&endpoint, serde_json::json!({
                "protocol_version": 1, "request": "hook_notify", "ticket_id": "T-25", "hook": hook
            })).await;
            assert_eq!(response["response"], "ok", "{response}");
        }
        // A Claude Stop ends a model turn, not the worker session or ticket.
        // A fresh subscriber must still see Working, and the verifier must
        // wait until the worker exits successfully.
        let mut after_stop = connect(&endpoint.name).await;
        let lane_after_stop = expect_lane(&mut after_stop, "Working").await;
        assert_eq!(lane_after_stop["ticket"]["id"], "T-25");
        drop(after_stop);
        assert!(repo.find_reference("refs/tags/afm25-verified").is_err());
        let notify = || {
            session_request(
                &endpoint,
                serde_json::json!({
                    "protocol_version": 1, "request": "hook_notify", "ticket_id": "T-25",
                    "hook": {"type": "notification", "permission_reason": "Permission requested for Bash"}
                }),
            )
        };
        let started = std::time::Instant::now();
        assert_eq!(notify().await["response"], "ok");
        let unmatched = expect_lane(&mut events, "NeedsYou").await;
        assert_eq!(
            unmatched["ticket"]["lane"]["reason"],
            "Permission requested for Bash"
        );
        eprintln!(
            "Hook permission reached the event stream in {:?}",
            started.elapsed()
        );
        let prompt_id = unmatched["ticket"]["lane"]["prompt_id"].as_str().unwrap();
        assert_eq!(dismiss("stale").await["code"], "invalid_request");
        let raw = session_request(&endpoint, serde_json::json!({
            "protocol_version": 1, "request": "pty_input_bytes", "ticket_id": "T-25", "raw_bytes": [121,13]
        })).await;
        assert_eq!(raw["code"], "invalid_request");
        assert_eq!(dismiss(prompt_id).await["response"], "ok");
        expect_lane(&mut events, "Working").await;
        assert_eq!(dismiss(prompt_id).await["code"], "invalid_request");
        assert_eq!(notify().await["response"], "ok");
        let lane = expect_lane(&mut events, "NeedsYou").await;
        assert_ne!(
            lane["ticket"]["lane"]["prompt_id"],
            unmatched["ticket"]["lane"]["prompt_id"]
        );
        assert_eq!(dismiss(prompt_id).await["code"], "invalid_request");
        Some(lane)
    } else {
        None
    };
    let premature = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "triage_action", "ticket_id": "T-25", "action": {"type":"approve_prompt", "text":hook_prompt.as_ref().and_then(|event| event["ticket"]["lane"]["prompt_id"].as_str()).unwrap_or("not-current")}
    })).await;
    assert_eq!(premature["code"], "invalid_request");
    std::fs::write(workspace.join("client-ready"), "ready").unwrap();
    // Cold PowerShell startup on a Windows CI runner has a different budget
    // than protocol I/O. An observed exit still fails immediately.
    let startup_deadline = if cfg!(windows) {
        Duration::from_secs(20)
    } else {
        DEADLINE
    };
    match timeout(startup_deadline, async {
        tokio::select! {
            event = events.fill_buf() => Err(format!("control stream ended or sent an event before readiness: {:?}", event.map(String::from_utf8_lossy))),
            () = async {
                while !workspace.join("worker-pid").is_file() {
                    sleep(Duration::from_millis(10)).await;
                }
            } => Ok(()),
        }
    }).await {
        Ok(Ok(())) => (),
        Ok(Err(error)) => panic!("{error}"),
        Err(_) => panic!(
            "worker fixture did not reach its prompt in {startup_deadline:?}; reported cwd: {:?}; daemon log: {:?}",
            std::fs::read_to_string(workspace.join("worker-cwd")),
            std::fs::read_to_string(state.join("daemon.log"))
        ),
    }

    // Subscribe only when ready to read immediately. Waiting for process
    // startup after subscribing can trip the slow-reader write deadline on a pipe.
    let viewport_name = viewport_endpoint(&endpoint.name);
    let mut display = connect(&viewport_name).await;
    display.write_all(b"T-25\n").await.unwrap();
    await_frame(&mut display, "initial prompt", |frame| {
        viewport::contains(frame, prompt)
    })
    .await;

    eprintln!("Observed prompt over the viewport");
    let prompt = match hook_prompt {
        Some(prompt) => prompt,
        None => {
            let pending = expect_lane(&mut events, "NeedsYou").await;
            assert_eq!(pending["ticket"]["lane"]["reason"], prompt);
            pending
        }
    };
    let raw_approval = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_input_bytes", "ticket_id": "T-25", "raw_bytes": [121,13]
    })).await;
    assert_eq!(raw_approval["code"], "invalid_request");
    let bad_version = session_request(
        &endpoint,
        serde_json::json!({
            "protocol_version": 2, "request": "future_request"
        }),
    )
    .await;
    assert_eq!(bad_version["code"], "unsupported_version");
    assert_eq!(
        session_raw_request(&endpoint, b"not-json\n").await["code"],
        "invalid_request"
    );
    let mut oversized = vec![b' '; 32 * 1024 + 1];
    oversized.push(b'\n');
    assert_eq!(
        session_raw_request(&endpoint, &oversized).await["code"],
        "invalid_request"
    );
    let wrong = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_input_bytes", "ticket_id": "T-404", "raw_bytes": [121,13]
    })).await;
    assert_eq!(wrong["response"], "error");
    assert_eq!(wrong["code"], "not_found");
    let invalid = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_resize", "ticket_id": "T-25", "rows": 0, "cols": 109
    })).await;
    assert_eq!(invalid["code"], "invalid_request");
    let too_large = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_resize", "ticket_id": "T-25", "rows": 200, "cols": 200
    })).await;
    assert_eq!(too_large["code"], "invalid_request");
    let resized = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_resize", "ticket_id": "T-25", "rows": 36, "cols": 109
    })).await;
    assert_eq!(resized["response"], "ok", "{resized}");
    await_frame(&mut display, "resized viewport", |frame| {
        frame.rows.len() == 36
            && frame.rows[35]
                .iter()
                .map(|run| run.text.len())
                .sum::<usize>()
                == 109
    })
    .await;

    eprintln!("Observed resized viewport");
    if use_hook {
        assert_eq!(
            dismiss(prompt["ticket"]["lane"]["prompt_id"].as_str().unwrap()).await["code"],
            "invalid_request"
        );
        // The settled visible prompt corroborates the hook without changing
        // the displayed hook reason or its guarded approval identity.
        let replaced = timeout(Duration::from_millis(1750), events.fill_buf()).await;
        assert!(
            replaced.is_err(),
            "passive scan overwrote the hook: {replaced:?}"
        );
        let mut subscriber = connect(&endpoint.name).await;
        let lane = expect_lane(&mut subscriber, "NeedsYou").await;
        assert_eq!(lane, prompt);
    }
    approve_tool(
        &endpoint,
        &mut events,
        &prompt["ticket"]["lane"]["prompt_id"],
    )
    .await;
    if !verify_ok {
        let prompt = expect_lane(&mut events, "NeedsYou").await;
        approve_tool(
            &endpoint,
            &mut events,
            &prompt["ticket"]["lane"]["prompt_id"],
        )
        .await;
    }
    let mut line = String::new();
    timeout(DEADLINE, events.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let exit: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(exit["event"], "pty_exited", "{exit}");
    assert_eq!(exit["ticket_id"], "T-25");
    assert_eq!(
        exit["outcome"],
        serde_json::json!({"type":"exited", "code":0})
    );
    expect_lane(&mut events, "InReview").await;
    let terminal_lane = if verify_ok { "ReadyToMerge" } else { "Failed" };
    expect_lane(&mut events, terminal_lane).await;
    assert_eq!(
        repo.find_reference("refs/tags/afm25-verified").is_ok(),
        verify_ok
    );
    // A subscriber attaching after exit receives the latest lane, not old events.
    let mut reconnected = connect(&endpoint.name).await;
    let terminal = expect_lane(&mut reconnected, terminal_lane).await;
    drop(reconnected);
    let mut retired = connect(&viewport_name).await;
    retired.write_all(b"T-25\n").await.unwrap();
    viewport::expect_closed(&mut retired).await;
    let ended = session_request(&endpoint, serde_json::json!({
        "protocol_version": 1, "request": "pty_input_bytes", "ticket_id": "T-25", "raw_bytes": [121,13]
    })).await;
    assert_eq!(ended["code"], "not_found");
    drop(events);
    drop(display);
    drop(retired);
    drop(_stop);
    wait_for_daemon_unlock(&state).await;

    restart_without_session(&endpoint, &state);
    let replay_stop = Stop(&endpoint, &state);
    let mut restored = connect(&endpoint.name).await;
    assert_eq!(expect_lane(&mut restored, terminal_lane).await, terminal);
    let mut viewport_without_worker = connect(&viewport_name).await;
    viewport_without_worker.write_all(b"T-25\n").await.unwrap();
    viewport::expect_closed(&mut viewport_without_worker).await;
    drop(viewport_without_worker);
    drop(restored);
    drop(replay_stop);
    wait_for_daemon_unlock(&state).await;

    #[cfg(unix)]
    if verify_ok && !use_hook {
        // Restart and stop while the worker is still waiting for input. The
        // daemon must not release its lock before the direct child is gone.
        std::fs::remove_file(workspace.join("worker-pid")).unwrap();
        start_session();
        let stop = Stop(&endpoint, &state);
        let mut display = connect(&viewport_name).await;
        display.write_all(b"T-25\n").await.unwrap();
        await_frame(&mut display, "prompt before stop", |frame| {
            viewport::contains(frame, "continue? [y/N]")
        })
        .await;
        let raw_pid = std::fs::read_to_string(workspace.join("worker-pid"))
            .unwrap()
            .parse()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(raw_pid).unwrap();
        assert!(rustix::process::test_kill_process(pid).is_ok());
        drop(stop);
        wait_for_daemon_unlock(&state).await;
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH)
        );
    }
}

fn fixture_ticket_repo(workspace: &std::path::Path) -> git2::Repository {
    let repo = git2::Repository::init(workspace).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    {
        repo.set_head("refs/heads/main").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new(".gitignore")).unwrap();
        let base_tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let base_id = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "base",
                &base_tree,
                &[],
            )
            .unwrap();
        let base = repo.find_commit(base_id).unwrap();
        repo.set_head("refs/heads/fleet/t-25-fixture").unwrap();
        index
            .add_all(
                [".fleet/*", "workspace-marker", "fixture.ps1"],
                git2::IndexAddOption::DEFAULT,
                None,
            )
            .unwrap();
        index.write().unwrap();
        let worker_tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "fixture changes",
            &worker_tree,
            &[&base],
        )
        .unwrap();
    }
    repo
}

async fn approve_tool(
    endpoint: &Endpoint,
    events: &mut BufReader<Client>,
    prompt_id: &serde_json::Value,
) {
    let approved = session_request(endpoint, serde_json::json!({
        "protocol_version": 1, "request": "triage_action", "ticket_id": "T-25", "action": {"type":"approve_prompt", "text":prompt_id.as_str().unwrap()}
    })).await;
    assert_eq!(approved["response"], "ok", "{approved}");
    expect_lane(events, "Working").await;
}

fn restart_without_session(endpoint: &Endpoint, state: &std::path::Path) {
    let output = daemon_command(endpoint, state)
        .args(["--run-for", "30"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

async fn next_event(client: &mut BufReader<Client>) -> serde_json::Value {
    let mut line = String::new();
    timeout(DEADLINE, client.read_line(&mut line))
        .await
        .expect("control event")
        .unwrap();
    assert!(line.ends_with('\n'), "expected a complete event frame");
    serde_json::from_str(&line).unwrap()
}

async fn expect_unselected_project(client: &mut BufReader<Client>) {
    receive(
        client,
        &ServerEvent::ProjectChanged {
            project: None,
            recent_projects: vec![],
            revision: 0,
        },
    )
    .await;
}

async fn next_ticket_event(client: &mut BufReader<Client>) -> serde_json::Value {
    timeout(DEADLINE, async {
        loop {
            let event = next_event(client).await;
            if !matches!(
                event["event"].as_str(),
                Some("active_worktree_count" | "project_changed")
            ) {
                assert_eq!(event["event"], "ticket_updated", "{event}");
                return event;
            }
        }
    })
    .await
    .expect("ticket update")
}

async fn expect_worktree_count(client: &mut BufReader<Client>, expected: u64) {
    timeout(DEADLINE, async {
        loop {
            let event = next_event(client).await;
            if event["event"] == "active_worktree_count" {
                assert_eq!(event["count"], expected, "{event}");
                return;
            }
        }
    })
    .await
    .expect("active worktree count");
}

async fn expect_lane(client: &mut BufReader<Client>, expected: &str) -> serde_json::Value {
    let event = next_ticket_event(client).await;
    assert_eq!(event["ticket"]["id"], "T-25");
    assert_eq!(event["ticket"]["lane"]["type"], expected, "{event}");
    eprintln!("Observed ticket lane: {expected}");
    event
}

async fn wait_for_daemon_unlock(state: &std::path::Path) {
    timeout(DEADLINE, async {
        while daemon::Lifecycle::try_acquire(state).unwrap().is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn await_frame(
    client: &mut BufReader<Client>,
    target: &str,
    predicate: impl Fn(&core_protocol::Vt100Snapshot) -> bool,
) {
    let mut last = None;
    let result = timeout(DEADLINE, async {
        loop {
            let frame = viewport::snapshot(client).await;
            if predicate(&frame) {
                break;
            }
            last = Some(
                frame
                    .rows
                    .iter()
                    .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
                    .map(|row| row.trim_end().to_owned())
                    .collect::<Vec<_>>(),
            );
        }
    })
    .await;
    assert!(result.is_ok(), "missing {target}; last frame: {last:?}");
}

async fn session_request(endpoint: &Endpoint, request: serde_json::Value) -> serde_json::Value {
    session_raw_request(endpoint, format!("{request}\n").as_bytes()).await
}

async fn session_raw_request(endpoint: &Endpoint, bytes: &[u8]) -> serde_json::Value {
    let mut client = connect(&endpoint.name).await;
    timeout(DEADLINE, async {
        client.write_all(bytes).await.unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                client.read_line(&mut line).await.unwrap(),
                0,
                "missing command reply"
            );
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message.get("response").is_some() {
                return message;
            }
        }
    })
    .await
    .unwrap()
}

fn event(title: &str) -> ServerEvent {
    ServerEvent::TicketUpdated {
        ticket: TaskTicket {
            worktree_path: None,
            detached: false,
            id: "AFM-9".into(),
            parent_id: None,
            title: title.into(),
            harness_id: "codex".into(),
            branch_name: "afm-9/local-ipc".into(),
            lane: TicketLane::Working {
                activity_summary: None,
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
        },
    }
}

async fn connect(name: &OsStr) -> BufReader<Client> {
    #[cfg(unix)]
    let stream = Client::connect(name).await;
    #[cfg(windows)]
    let stream = timeout(DEADLINE, async {
        loop {
            match ClientOptions::new().open(name) {
                // ERROR_PIPE_BUSY while the listener creates the next instance.
                Err(error) if error.raw_os_error() == Some(231) => {
                    sleep(Duration::from_millis(5)).await;
                }
                result => break result,
            }
        }
    })
    .await
    .expect("named pipe instance available");
    BufReader::new(stream.unwrap())
}

async fn wait_for_clients(publisher: &EventPublisher, expected: usize) {
    timeout(DEADLINE, async {
        while publisher.client_count() != expected {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("connected client count");
}

async fn receive(client: &mut BufReader<Client>, event: &ServerEvent) {
    let frame = next_event(client).await;
    assert_eq!(
        serde_json::from_value::<ControlMessage<ServerEvent>>(frame).unwrap(),
        ControlMessage::new(event.clone())
    );
}

fn start(server: IpcServer) -> (oneshot::Sender<()>, JoinHandle<io::Result<()>>) {
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    (stop, task)
}

async fn stop_server(stop: oneshot::Sender<()>, task: JoinHandle<io::Result<()>>) {
    stop.send(()).unwrap();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn reconnect_replays_latest_state_for_each_ticket() {
    let endpoint = Endpoint::private();
    let server = IpcServer::bind(&endpoint.name).unwrap();
    let publisher = server.publisher();
    let ServerEvent::TicketUpdated { mut ticket } = event("first") else {
        unreachable!()
    };
    ticket.id = "T-1".into();
    publisher.publish_current_ticket(ticket.clone()).unwrap();
    let first = ServerEvent::TicketUpdated {
        ticket: ticket.clone(),
    };
    ticket.id = "T-2".into();
    ticket.title = "second".into();
    publisher.publish_current_ticket(ticket.clone()).unwrap();
    ticket.title = "second updated".into();
    publisher.publish_current_ticket(ticket.clone()).unwrap();
    let second = ServerEvent::TicketUpdated { ticket };
    let (stop, task) = start(server);
    let mut client = connect(&endpoint.name).await;
    receive(&mut client, &ServerEvent::ActiveWorktreeCount { count: 0 }).await;
    expect_unselected_project(&mut client).await;
    receive(&mut client, &first).await;
    receive(&mut client, &second).await;
    stop_server(stop, task).await;
}

#[tokio::test]
async fn three_clients_receive_versioned_events_and_a_disconnect_does_not_stall_broadcast() {
    let endpoint = Endpoint::private();
    let server = IpcServer::bind(&endpoint.name).unwrap();
    assert!(IpcServer::bind(&endpoint.name).is_err());
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&endpoint.name)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let publisher = server.publisher();
    assert_eq!(publisher.publish(event("before connect")).unwrap(), 0);
    let (stop, task) = start(server);

    let (mut first, mut second, mut third) = tokio::join!(
        connect(&endpoint.name),
        connect(&endpoint.name),
        connect(&endpoint.name)
    );
    wait_for_clients(&publisher, 3).await;
    for client in [&mut first, &mut second, &mut third] {
        receive(client, &ServerEvent::ActiveWorktreeCount { count: 0 }).await;
        expect_unselected_project(client).await;
    }
    let initial = event("first line\nsecond line: Tiếng Việt");
    let next = event("second event in the same stream");
    assert_eq!(publisher.publish(initial.clone()).unwrap(), 3);
    assert_eq!(publisher.publish(next.clone()).unwrap(), 3);
    for event in [&initial, &next] {
        tokio::join!(
            receive(&mut first, event),
            receive(&mut second, event),
            receive(&mut third, event)
        );
    }
    eprintln!("Three clients decoded both AFM-3 events in order.");
    drop(second);
    wait_for_clients(&publisher, 2).await;

    let update = event("after disconnect");
    assert_eq!(publisher.publish(update.clone()).unwrap(), 2);
    tokio::join!(receive(&mut first, &update), receive(&mut third, &update));
    eprintln!("Both remaining clients decoded the next event after one disconnected.");

    stop_server(stop, task).await;
    assert_eq!(
        timeout(DEADLINE, first.read_u8())
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        timeout(DEADLINE, third.read_u8())
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(publisher.client_count(), 0);
    drop((first, third));
    #[cfg(unix)]
    assert!(!std::path::Path::new(&endpoint.name).exists());
    assert!(IpcServer::bind(&endpoint.name).is_ok());
    eprintln!("Shutdown closed the clients and released the endpoint.");
}

#[tokio::test]
async fn oversized_event_is_rejected_and_slow_reader_is_disconnected() {
    let endpoint = Endpoint::private();
    let server = IpcServer::bind(&endpoint.name).unwrap();
    let publisher = server.publisher();
    let (stop, task) = start(server);
    let (_slow, mut fast) = tokio::join!(connect(&endpoint.name), connect(&endpoint.name));
    wait_for_clients(&publisher, 2).await;
    receive(&mut fast, &ServerEvent::ActiveWorktreeCount { count: 0 }).await;
    expect_unselected_project(&mut fast).await;

    let overhead = serde_json::to_vec(&ControlMessage::new(event("")))
        .unwrap()
        .len();
    let full_size = "x".repeat(MAX_EVENT_BYTES - overhead);
    let too_large = event(&(full_size.clone() + "x"));
    assert_eq!(
        publisher.publish(too_large).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let update = event(&full_size);
    for _ in 0..64 {
        publisher.publish(update.clone()).unwrap();
        receive(&mut fast, &update).await;
        if publisher.client_count() == 1 {
            break;
        }
    }
    wait_for_clients(&publisher, 1).await;
    let tail = event("after slow reader eviction");
    assert_eq!(publisher.publish(tail.clone()).unwrap(), 1);
    receive(&mut fast, &tail).await;
    stop_server(stop, task).await;
}

#[cfg(feature = "ipc-demo")]
#[tokio::test]
async fn detached_daemon_publishes_to_three_clients_and_stops_cleanly() {
    struct Running<'a>(&'a Endpoint, std::path::PathBuf);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, &self.1).arg("--stop").output();
        }
    }

    let endpoint = Endpoint::private();
    let daemon = Running(&endpoint, endpoint._directory.path().join("daemon-state"));
    let launch = daemon_command(&endpoint, &daemon.1)
        .args(["--ipc-demo", "--run-for", "20"])
        .output()
        .unwrap();
    assert!(launch.status.success(), "{launch:?}");
    assert!(String::from_utf8_lossy(&launch.stdout).contains("event=ready pid="));

    let viewport_name = viewport_endpoint(&endpoint.name);
    let mut viewport_client = connect(&viewport_name).await;
    viewport_client.write_all(b"AFM-13\n").await.unwrap();
    let frame = viewport::snapshot(&mut viewport_client).await;
    assert!(viewport::contains(&frame, "Compiling viewport-fixture"));

    let (mut first, mut second, mut third) = tokio::join!(
        connect(&endpoint.name),
        connect(&endpoint.name),
        connect(&endpoint.name)
    );
    for client in [&mut first, &mut second, &mut third] {
        receive(client, &ServerEvent::ActiveWorktreeCount { count: 0 }).await;
        expect_unselected_project(client).await;
    }
    let ready = event("IPC demo: three clients connected");
    tokio::join!(
        receive(&mut first, &ready),
        receive(&mut second, &ready),
        receive(&mut third, &ready)
    );
    eprintln!("Real daemon delivered a versioned fixture event to three clients.");
    drop(second);
    let after = event("IPC demo: one client disconnected");
    tokio::join!(receive(&mut first, &after), receive(&mut third, &after));
    eprintln!("Both remaining clients received the update after disconnect.");

    let stop = daemon_command(&endpoint, &daemon.1)
        .arg("--stop")
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert!(String::from_utf8_lossy(&stop.stdout).contains("event=shutdown_requested"));
    for client in [&mut first, &mut third] {
        let result = timeout(DEADLINE, client.read_u8()).await.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
    drop((first, third));
    timeout(DEADLINE, async {
        loop {
            if daemon::Lifecycle::try_acquire(&daemon.1).unwrap().is_some() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    viewport::expect_closed(&mut viewport_client).await;
    drop(viewport_client);
    assert!(ViewportServer::bind(&endpoint.name).is_ok());
    #[cfg(unix)]
    assert!(!std::path::Path::new(&endpoint.name).exists());
    assert!(IpcServer::bind(&endpoint.name).is_ok());
    eprintln!("Daemon shutdown closed both clients and released the endpoint and instance lock.");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_cleanup_preserves_existing_files_and_a_replacement_socket() {
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let endpoint = Endpoint::private();
    let path = Path::new(&endpoint.name);
    let lock_path = path.with_extension("sock.lock");
    let unrelated = path.with_extension("unrelated");
    fs::write(&unrelated, "unchanged").unwrap();
    std::os::unix::fs::symlink(&unrelated, &lock_path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "unchanged");
    fs::remove_file(lock_path).unwrap();

    fs::write(path, "existing file").unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "existing file");
    fs::remove_file(path).unwrap();

    std::os::unix::fs::symlink(endpoint._directory.path(), path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert!(fs::symlink_metadata(path).unwrap().file_type().is_symlink());
    fs::remove_file(path).unwrap();

    let live = UnixListener::bind(path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert!(path.exists());
    drop(live);

    // A stale socket that was not created by fleet is not ours to reclaim.
    assert!(IpcServer::bind(path).is_err());
    assert!(path.exists());
    fs::remove_file(path).unwrap();

    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "unix_crash_fixture"])
        .env("AFM9_CRASH_FIXTURE_ENDPOINT", path)
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(path.exists(), "forced exit left the socket behind");

    let server = IpcServer::bind(path).unwrap();
    fs::remove_file(path).unwrap();
    let _replacement = UnixListener::bind(path).unwrap();
    server.run(async {}).await.unwrap();
    assert!(path.exists());
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "subprocess fixture"]
async fn unix_crash_fixture() {
    let Some(path) = std::env::var_os("AFM9_CRASH_FIXTURE_ENDPOINT") else {
        return;
    };
    let _server = IpcServer::bind(path).unwrap();
    // Exit without running destructors, like a daemon crash after binding.
    std::process::exit(0);
}

mod viewport {
    use super::*;
    use bytes::BytesMut;
    use core_protocol::{ViewportCodec, Vt100Snapshot};
    use tokio_util::codec::Decoder;

    pub(super) async fn snapshot(client: &mut BufReader<Client>) -> Vt100Snapshot {
        timeout(DEADLINE, async {
            let prefix = client.read_u32().await.unwrap();
            // AFM-12 reserves the high bit for the extended frame header.
            let size = prefix & 0x7fff_ffff;
            assert!(size <= 1024 * 1024);
            let mut frame = BytesMut::from(prefix.to_be_bytes().as_slice());
            frame.resize(4 + size as usize, 0);
            client.read_exact(&mut frame[4..]).await.unwrap();
            let decoded = ViewportCodec::default()
                .decode(&mut frame)
                .unwrap()
                .unwrap();
            assert!(frame.is_empty());
            decoded
        })
        .await
        .unwrap()
    }

    async fn expect_silent(client: &mut BufReader<Client>) {
        assert!(
            timeout(Duration::from_millis(50), client.fill_buf())
                .await
                .is_err()
        );
    }

    pub(super) async fn expect_closed(client: &mut BufReader<Client>) {
        let error = timeout(DEADLINE, client.read_u8())
            .await
            .unwrap()
            .unwrap_err();
        // Closing a socket with unconsumed input (such as an attempted
        // second subscription) can reset the connection rather than yield EOF.
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ),
            "{error}"
        );
    }

    pub(super) fn contains(snapshot: &Vt100Snapshot, text: &str) -> bool {
        snapshot.rows.iter().any(|row| {
            row.iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
                .contains(text)
        })
    }

    #[tokio::test]
    async fn native_viewport_delivers_latest_build_output_only_to_the_inspected_ticket() {
        let control = Endpoint::private();
        let endpoint = viewport_endpoint(&control.name);
        let server = ViewportServer::bind(&control.name).unwrap();
        let registry = server.registry();
        let inspected = registry.register("AFM-13", 6, 80).unwrap();
        let other = registry.register("AFM-other", 6, 80).unwrap();
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&endpoint).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        let mut client = connect(&endpoint).await;
        other.feed(b"other ticket before subscription").unwrap();
        expect_silent(&mut client).await;

        client.write_all(b"AFM-13\n").await.unwrap();
        snapshot(&mut client).await;
        for index in 0..20_000 {
            let line = format!("\x1b[32m   Compiling\x1b[0m fixture-crate-{index} v0.1.0\r\n");
            inspected.feed(line.as_bytes()).unwrap();
            other.feed(line.as_bytes()).unwrap();
        }
        inspected
            .feed(b"\x1b[4m    Finished dev profile [unoptimized]\x1b[0m\x1b[?25l")
            .unwrap();
        other.feed(b"private output of other ticket").unwrap();
        let latest = snapshot(&mut client).await;
        assert!(contains(&latest, "Finished dev profile"));
        assert!(!latest.cursor_visible);
        assert!(latest.rows.iter().flatten().any(|run| run.underline));
        assert!(!contains(&latest, "private output"));
        // An update to the other ticket alone must send no bytes to this client.
        other.feed(b"\r\nother ticket only").unwrap();
        expect_silent(&mut client).await;

        // Sending a second subscription closes this connection.
        client.write_all(b"AFM-other\n").await.unwrap();
        expect_closed(&mut client).await;
        drop(client);
        let mut reconnected = connect(&endpoint).await;
        reconnected.write_all(b"AFM-other\n").await.unwrap();
        let latest = snapshot(&mut reconnected).await;
        assert!(contains(&latest, "other ticket only"));
        assert!(!contains(&latest, "Finished dev profile"));
        inspected.resize(4, 40).unwrap();
        expect_silent(&mut reconnected).await;

        stop_server(stop, task).await;
        expect_closed(&mut reconnected).await;
        drop(reconnected);
        #[cfg(unix)]
        assert!(!std::path::Path::new(&endpoint).exists());
        assert!(ViewportServer::bind(&control.name).is_ok());
    }

    #[tokio::test]
    async fn native_viewport_rate_stays_at_most_sixty_under_sustained_output() {
        let control = Endpoint::private();
        let endpoint = viewport_endpoint(&control.name);
        let server = ViewportServer::bind(&control.name).unwrap();
        let ticket = server.registry().register("build", 3, 80).unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        let mut client = connect(&endpoint).await;
        client.write_all(b"build\n").await.unwrap();
        snapshot(&mut client).await;
        let producer = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            for sequence in 0..2_000 {
                tick.tick().await;
                let build = format!("\r\n\x1b[32m   Compiling\x1b[0m fixture-crate-{sequence}");
                ticket.feed(build.as_bytes()).unwrap();
            }
        });
        let mut count = 0;
        assert!(
            timeout(Duration::from_secs(1), async {
                loop {
                    let frame = snapshot(&mut client).await;
                    assert!(contains(&frame, "Compiling fixture-crate-"));
                    count += 1;
                    assert!(
                        count <= 60,
                        "received {count} frames before one second elapsed"
                    );
                }
            })
            .await
            .is_err()
        );
        assert!(
            count >= 2,
            "sustained stream must deliver updates, received {count}"
        );
        eprintln!(
            "Native viewport: {count} frames in one second under sustained build output (limit 60)."
        );
        producer.abort();
        let _ = producer.await;
        stop_server(stop, task).await;
    }

    #[tokio::test]
    async fn bounded_handshake_closes_unknown_oversized_and_idle_clients() {
        let control = Endpoint::private();
        let endpoint = viewport_endpoint(&control.name);
        let server = ViewportServer::bind(&control.name).unwrap();
        let registry = server.registry();
        let valid = "x".repeat(128);
        registry.register(&valid, 2, 20).unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));

        let mut idle = connect(&endpoint).await;
        let mut unknown = connect(&endpoint).await;
        unknown.write_all(b"unknown\n").await.unwrap();
        expect_closed(&mut unknown).await;
        let mut oversized = connect(&endpoint).await;
        oversized.write_all(&[b'x'; 129]).await.unwrap();
        expect_closed(&mut oversized).await;
        let mut client = connect(&endpoint).await;
        client
            .write_all(format!("{valid}\n").as_bytes())
            .await
            .unwrap();
        snapshot(&mut client).await;
        expect_closed(&mut idle).await;

        stop_server(stop, task).await;
    }

    #[tokio::test]
    async fn occupied_viewport_prevents_readiness_and_releases_control_and_instance_lock() {
        let control = Endpoint::private();
        let state = control._directory.path().join("daemon-state");
        let viewport = ViewportServer::bind(&control.name).unwrap();
        let failed = daemon_command(&control, &state)
            .args(["--foreground", "--run-for", "0"])
            .output()
            .unwrap();
        assert!(
            !failed.status.success() && failed.stdout.is_empty(),
            "{failed:?}"
        );
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("cannot bind viewport endpoint"),
            "{failed:?}"
        );
        assert!(daemon::Lifecycle::try_acquire(&state).unwrap().is_some());
        assert!(IpcServer::bind(&control.name).is_ok());

        drop(viewport);
        let restart = daemon_command(&control, &state)
            .args(["--foreground", "--run-for", "0"])
            .output()
            .unwrap();
        assert!(restart.status.success(), "{restart:?}");
        assert!(String::from_utf8_lossy(&restart.stdout).contains("event=ready pid="));
        let _lock = daemon::Lifecycle::try_acquire(&state).unwrap().unwrap();
        assert!(ViewportServer::bind(&control.name).is_ok());
    }
}

#[path = "local_ipc/project_switch.rs"]
mod project_switch;
