#![cfg(any(unix, windows))]

#[path = "support/daemon_fixture.rs"]
mod daemon_fixture;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, PROTOCOL_VERSION, TaskTicket,
    TicketLane, TriageAction,
};
use daemon::diff_watcher::Registration;
use daemon::lead_context::{
    FLEET_LEAD_CONTEXT_PATH_ENV, FLEET_LEAD_SYSTEM_PROMPT_ENV, LEAD_CONTEXT_REL_PATH,
    MANAGED_HEADER, select_harness_from_context,
};
use git2::{Repository, Signature, StatusOptions};
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::{sleep, timeout},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::net::UnixStream as Client;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as Client};
#[cfg(windows)]
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

const DEADLINE: Duration = Duration::from_secs(10);
const WORKER_ARGS: &[&str] = &["--ignored", "--exact", "lead_context_worker_fixture", "--"];

struct Fixture {
    endpoint: OsString,
    repo: Repository,
    checkout: PathBuf,
    _directory: TempDir,
    home: PathBuf,
    state_dir: PathBuf,
    worktree_root: PathBuf,
}

impl Fixture {
    fn start(
        extra_env: &[(&str, &OsStr)],
        path_override: Option<&OsStr>,
        use_default_profiles: bool,
    ) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm41 spaced ");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let directory = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = directory.path().join("c.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = format!(
            r"\\.\pipe\afm41-{}-{}",
            std::process::id(),
            directory.path().file_name().unwrap().to_string_lossy()
        )
        .into();

        let checkout = directory.path().join("repo");
        fs::create_dir_all(checkout.join(".fleet")).unwrap();
        let binary = env::current_exe().unwrap();
        let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
        let interactive =
            serde_json::to_string(&[WORKER_ARGS, &["interactive", "{prompt}"]].concat()).unwrap();
        let headless = serde_json::to_string(&[WORKER_ARGS, &["-p", "{prompt}"]].concat()).unwrap();
        fs::write(
            checkout.join(".fleet/harnesses.toml"),
            format!(
                "[harnesses.fixture]\nbinary = {binary}\ninteractive_args = {interactive}\nheadless_args = {headless}\nstrengths = []\ncost_tier = 'low'\n"
            ),
        )
        .unwrap();
        let repo = Repository::init(&checkout).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(".fleet/harnesses.toml")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let signature = Signature::now("Fixture", "fixture@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "base",
            &repo.find_tree(tree_id).unwrap(),
            &[],
        )
        .unwrap();

        let state_dir = directory.path().join("state");
        let worktree_root = directory.path().join("worktrees");
        let home = daemon_fixture::isolated_home(directory.path());
        if use_default_profiles {
            let _ = fs::remove_file(home.join(".agent-fleet/harnesses.toml"));
        }
        let fixture = Self {
            endpoint,
            repo,
            checkout: checkout.clone(),
            home,
            state_dir,
            worktree_root,
            _directory: directory,
        };
        let mut cmd = fixture.daemon_command(extra_env, path_override);
        let output = cmd
            .args(["--run-for", "90", "--trusted-repo"])
            .arg(&checkout)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("event=ready"));
        fixture
    }

    fn daemon_command(
        &self,
        extra_env: &[(&str, &OsStr)],
        path_override: Option<&OsStr>,
    ) -> Command {
        let mut cmd = daemon_fixture::command(&self.home, &self.state_dir, &self.endpoint);
        cmd.arg("--worktree-root").arg(&self.worktree_root);
        if let Some(path) = path_override {
            cmd.env("PATH", path);
        }
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd
    }

    async fn send(&self, request: &ClientRequest) -> BufReader<Client> {
        let mut client = connect(&self.endpoint).await;
        let mut bytes = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
        bytes.push(b'\n');
        timeout(DEADLINE, client.write_all(&bytes))
            .await
            .unwrap()
            .unwrap();
        client
    }

    async fn request(&self, request: &ClientRequest) -> ControlReply {
        let mut client = self.send(request).await;
        serde_json::from_value(
            read_matching_frame(&mut client, |frame| frame["response"].is_string()).await,
        )
        .unwrap()
    }

    fn worktree_path(&self, ticket_id: &str) -> PathBuf {
        let wt = self.repo.find_worktree(ticket_id).unwrap();
        wt.path().to_path_buf()
    }
}

fn create_request(
    title: &str,
    mode: CreateTicketMode,
    prompt: &str,
    parent_id: Option<&str>,
    verify_cmd: Option<&str>,
) -> ClientRequest {
    ClientRequest::CreateTicket {
        title: title.into(),
        harness_id: "fixture".into(),
        base_branch: "main".into(),
        prompt: prompt.into(),
        mode,
        parent_id: parent_id.map(str::to_owned),
        client_request_key: None,
        expected_project_revision: None,
        verify_cmd: verify_cmd.map(str::to_owned),
        goldfish_review: false,
        max_retries: None,
    }
}

#[test]
#[ignore = "worker fixture spawned by lead_context integration tests"]
fn lead_context_worker_fixture() {
    let mode = env::var("AFM41_MODE").unwrap_or_default();
    let cwd = env::current_dir().unwrap();
    let context_path = cwd.join(LEAD_CONTEXT_REL_PATH);

    if let Ok(sleep_secs) = env::var("AFM41_SLEEP_SECS")
        && let Ok(secs) = sleep_secs.parse::<u64>()
    {
        std::thread::sleep(Duration::from_secs(secs));
        return;
    }

    if let Ok(commit_file) = env::var("AFM41_COMMIT_FILE") {
        let file_path = cwd.join(&commit_file);
        fs::write(&file_path, "committed work\n").unwrap();
        let repo = Repository::open(&cwd).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(&commit_file)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = Signature::now("Worker", "worker@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "worker commit",
            &repo.find_tree(tree_id).unwrap(),
            &[&head],
        )
        .unwrap();
        return;
    }

    let report_path = env::var_os("AFM41_REPORT_PATH").expect("AFM41_REPORT_PATH required");
    if mode == "delegate" {
        let rel = env::var(FLEET_LEAD_CONTEXT_PATH_ENV).unwrap();
        let markdown = fs::read_to_string(cwd.join(&rel)).unwrap();
        let unit_testing =
            select_harness_from_context(&markdown, &["unit-testing", "isolated-bugfix"], true);
        let large_context =
            select_harness_from_context(&markdown, &["large-context-reading", "frontend-ui"], true);
        let payload = serde_json::json!({
            "context_rel_path": rel,
            "has_codex_installed": markdown.contains("| codex | codex | installed |"),
            "has_gemini_installed": markdown.contains("| gemini-cli | agy | installed |"),
            "has_claude_missing": markdown.contains("| claude-code | claude | missing |"),
            "unit_testing": unit_testing,
            "large_context_reading": large_context,
        });
        fs::write(report_path, serde_json::to_vec(&payload).unwrap()).unwrap();
        return;
    }

    // Default "capture" mode: record env + file presence using ticket id suffix
    let ticket_id = env::var("FLEET_TICKET_ID").unwrap_or_else(|_| "unknown".into());
    let suffix = if context_path.is_file() {
        "lead"
    } else {
        "child"
    };
    let out_dir = PathBuf::from(&report_path);
    fs::create_dir_all(&out_dir).unwrap();
    let count = fs::read_dir(&out_dir).unwrap().count();
    let payload = serde_json::json!({
        "ticket_id": ticket_id,
        "context_file_exists": context_path.is_file(),
        "lead_context_path_env": env::var(FLEET_LEAD_CONTEXT_PATH_ENV).ok(),
        "lead_system_prompt_env": env::var(FLEET_LEAD_SYSTEM_PROMPT_ENV).ok(),
        "create_prompt_env": env::var("FLEET_CREATE_PROMPT").ok(),
        "cwd": cwd.to_string_lossy(),
        "kind": suffix,
    });
    fs::write(
        out_dir.join(format!("{ticket_id}-{count}.json")),
        serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();
}

async fn connect(endpoint: &OsStr) -> BufReader<Client> {
    let deadline = Instant::now() + DEADLINE;
    #[cfg(unix)]
    let client = loop {
        match Client::connect(endpoint).await {
            Ok(stream) => break stream,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("connect failed: {error}"),
        }
    };
    #[cfg(windows)]
    let client = loop {
        match ClientOptions::new().open(endpoint) {
            Ok(client) => break client,
            Err(error)
                if (matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) || error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32))
                    && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("connect failed: {error}"),
        }
    };
    let mut reader = BufReader::new(client);
    let _hello = read_frame(&mut reader).await;
    reader
}

async fn read_frame(reader: &mut BufReader<Client>) -> Value {
    let mut line = String::new();
    let bytes = timeout(DEADLINE, reader.read_line(&mut line))
        .await
        .expect("timed out waiting for frame")
        .unwrap();
    assert!(bytes > 0, "EOF before frame");
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["protocol_version"], PROTOCOL_VERSION);
    frame
}

async fn read_matching_frame(
    reader: &mut BufReader<Client>,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    timeout(DEADLINE, async {
        loop {
            let frame = read_frame(reader).await;
            if predicate(&frame) {
                return frame;
            }
        }
    })
    .await
    .expect("timed out waiting for matching frame")
}

async fn wait_for_lane(
    events: &mut BufReader<Client>,
    ticket_id: &str,
    predicate: impl Fn(&TicketLane) -> bool,
) -> TaskTicket {
    timeout(DEADLINE, async {
        loop {
            let frame = read_frame(events).await;
            if frame["event"] == "ticket_updated" {
                let ticket: TaskTicket = serde_json::from_value(frame["ticket"].clone()).unwrap();
                if ticket.id == ticket_id && predicate(&ticket.lane) {
                    return ticket;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for ticket lane")
}

async fn wait_for_reports(dir: &Path, expected: usize) -> Vec<Value> {
    timeout(DEADLINE, async {
        loop {
            let mut entries = Vec::new();
            if let Ok(rd) = fs::read_dir(dir) {
                for entry in rd.flatten() {
                    if let Ok(bytes) = fs::read(entry.path())
                        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
                    {
                        entries.push(val);
                    }
                }
            }
            if entries.len() >= expected {
                return entries;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for worker reports")
}

async fn wait_for_pty_exit(events: &mut BufReader<Client>, ticket_id: &str) {
    read_matching_frame(events, |frame| {
        frame["event"] == "pty_exited" && frame["ticket_id"] == ticket_id
    })
    .await;
}

#[tokio::test]
async fn tc_41_08_git_cleanliness_active_remove_and_merge() {
    // Part 1: Live session cleanliness (git status, diff_watcher, InspectRemoveTicket, RemoveTicket)
    let fixture_live = Fixture::start(&[("AFM41_SLEEP_SECS", OsStr::new("15"))], None, false);
    let reply = fixture_live
        .request(&create_request(
            "Lead live",
            CreateTicketMode::Interactive,
            "live",
            None,
            None,
        ))
        .await;
    let ControlReply::Ok {
        ticket_id: Some(live_id),
    } = reply
    else {
        panic!("unexpected reply: {reply:?}");
    };
    let wt_path = fixture_live.worktree_path(&live_id);
    assert!(wt_path.join(LEAD_CONTEXT_REL_PATH).is_file());

    // 1. git2 status (excluding ignored) is empty
    let wt_repo = Repository::open(&wt_path).unwrap();
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    assert_eq!(wt_repo.statuses(Some(&mut opts)).unwrap().len(), 0);

    // 2. diff_watcher::Registration::scan reports 0 changes
    let wt_branch = wt_repo.head().unwrap().shorthand().unwrap().to_owned();
    let reg = Registration {
        ticket_id: live_id.clone(),
        primary_repo: fixture_live.checkout.clone(),
        worktree: wt_path.clone(),
        branch: wt_branch,
        base_branch: "main".into(),
        managed_hook: None,
    };
    let stats = reg.scan().unwrap();
    assert_eq!(stats.files_changed, 0);
    assert_eq!(stats.added, 0);
    assert_eq!(stats.removed, 0);

    // 3. InspectRemoveTicket reports 0 untracked_files & 0 dirty_files while live
    let inspect = fixture_live
        .request(&ClientRequest::InspectRemoveTicket {
            ticket_id: live_id.clone(),
        })
        .await;
    let ControlReply::RemoveInspection { inspection } = inspect else {
        panic!("unexpected inspection reply: {inspect:?}");
    };
    assert_eq!(inspection.ticket_id, live_id);
    assert!(inspection.active_session);
    assert_eq!(inspection.untracked_files, 0);
    assert_eq!(inspection.dirty_files, 0);
    assert!(inspection.can_cleanup);

    // 4. RemoveTicket clean-delete succeeds without force
    let remove = fixture_live
        .request(&ClientRequest::RemoveTicket {
            ticket_id: live_id.clone(),
            cleanup_worktree: true,
            force: false,
            confirmation_token: None,
        })
        .await;
    let ControlReply::RemoveResult { outcome } = remove else {
        panic!("unexpected remove reply: {remove:?}");
    };
    assert_eq!(outcome.ticket_id, live_id);
    assert!(outcome.state_removed);
    assert!(outcome.worktree_removed);

    // Part 2: Commit + ReadyToMerge + TriggerMerge with stale .fleet/LEAD_CONTEXT.md on disk
    let fixture_merge = Fixture::start(
        &[("AFM41_COMMIT_FILE", OsStr::new("work.txt"))],
        None,
        false,
    );
    let mut events = connect(&fixture_merge.endpoint).await;
    #[cfg(unix)]
    let verify_cmd = "true";
    #[cfg(windows)]
    let verify_cmd = "cmd /c exit 0";
    let reply = fixture_merge
        .request(&create_request(
            "Lead merge",
            CreateTicketMode::Headless,
            "commit work",
            None,
            Some(verify_cmd),
        ))
        .await;
    let ControlReply::Ok {
        ticket_id: Some(merge_id),
    } = reply
    else {
        panic!("unexpected reply: {reply:?}");
    };
    wait_for_lane(&mut events, &merge_id, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;

    // Simulate a leftover managed .fleet/LEAD_CONTEXT.md after crash before TriggerMerge
    let merge_wt = fixture_merge.worktree_path(&merge_id);
    assert!(merge_wt.join("work.txt").is_file(), "work.txt missing");
    fs::create_dir_all(merge_wt.join(".fleet")).unwrap();
    fs::write(
        merge_wt.join(LEAD_CONTEXT_REL_PATH),
        format!("{MANAGED_HEADER}\nstale\n"),
    )
    .unwrap();
    let merge_repo = Repository::open(&merge_wt).unwrap();
    let mut merge_opts = StatusOptions::new();
    merge_opts
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    assert_eq!(
        merge_repo.statuses(Some(&mut merge_opts)).unwrap().len(),
        0,
        "merge worktree not clean"
    );
    assert_eq!(
        fixture_merge
            .repo
            .statuses(Some(&mut merge_opts))
            .unwrap()
            .len(),
        0,
        "primary repo not clean"
    );
    assert_ne!(
        fixture_merge.repo.head().unwrap().target(),
        merge_repo.head().unwrap().target(),
        "worker did not advance branch"
    );

    let ControlReply::RemoveInspection {
        inspection: merge_inspect,
    } = fixture_merge
        .request(&ClientRequest::InspectRemoveTicket {
            ticket_id: merge_id.clone(),
        })
        .await
    else {
        panic!("inspect failed");
    };
    assert!(
        !merge_inspect.active_session,
        "session still active before merge: {merge_inspect:?}"
    );

    let merge_reply = fixture_merge
        .request(&ClientRequest::TriageAction {
            ticket_id: merge_id.clone(),
            action: TriageAction::TriggerMerge,
        })
        .await;
    assert_eq!(
        merge_reply,
        ControlReply::Ok { ticket_id: None },
        "inspect={merge_inspect:?}"
    );
}

#[tokio::test]
async fn tc_41_09_lead_vs_child_launch_isolation() {
    let report_dir = tempfile::Builder::new()
        .prefix("afm41 spaced ")
        .tempdir()
        .unwrap();
    // Seed stale Lead env vars in daemon parent env to prove Child env_remove strips them!
    let fixture = Fixture::start(
        &[
            ("AFM41_MODE", OsStr::new("capture")),
            ("AFM41_REPORT_PATH", report_dir.path().as_os_str()),
            (FLEET_LEAD_CONTEXT_PATH_ENV, OsStr::new("/stale/parent")),
            (FLEET_LEAD_SYSTEM_PROMPT_ENV, OsStr::new("stale-parent")),
        ],
        None,
        false,
    );

    let ControlReply::Ok {
        ticket_id: Some(lead_interactive),
    } = fixture
        .request(&create_request(
            "Lead interactive",
            CreateTicketMode::Interactive,
            "lead int",
            None,
            None,
        ))
        .await
    else {
        panic!("lead interactive failed");
    };
    let ControlReply::Ok {
        ticket_id: Some(lead_headless),
    } = fixture
        .request(&create_request(
            "Lead headless",
            CreateTicketMode::Headless,
            "lead head",
            None,
            None,
        ))
        .await
    else {
        panic!("lead headless failed");
    };
    let ControlReply::Ok {
        ticket_id: Some(child_id),
    } = fixture
        .request(&create_request(
            "Child worker",
            CreateTicketMode::Headless,
            "child work",
            Some(&lead_interactive),
            None,
        ))
        .await
    else {
        panic!("child failed");
    };

    let reports = wait_for_reports(report_dir.path(), 3).await;
    for id in [&lead_interactive, &lead_headless] {
        let r = reports
            .iter()
            .find(|v| v["ticket_id"] == id.as_str())
            .expect("missing lead report");
        assert_eq!(r["context_file_exists"], true);
        assert_eq!(r["lead_context_path_env"], LEAD_CONTEXT_REL_PATH);
        assert!(
            r["lead_system_prompt_env"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }
    let child_r = reports
        .iter()
        .find(|v| v["ticket_id"] == child_id.as_str())
        .expect("missing child report");
    assert_eq!(child_r["context_file_exists"], false);
    assert!(child_r["lead_context_path_env"].is_null());
    assert!(child_r["lead_system_prompt_env"].is_null());
}

#[tokio::test]
async fn tc_41_10_lead_vs_child_resume_behavior() {
    let report_dir = tempfile::Builder::new()
        .prefix("afm41 spaced ")
        .tempdir()
        .unwrap();
    let fixture = Fixture::start(
        &[
            ("AFM41_MODE", OsStr::new("capture")),
            ("AFM41_REPORT_PATH", report_dir.path().as_os_str()),
        ],
        None,
        false,
    );
    let mut events = connect(&fixture.endpoint).await;

    let ControlReply::Ok {
        ticket_id: Some(lead_id),
    } = fixture
        .request(&create_request(
            "Lead resume",
            CreateTicketMode::Headless,
            "lead",
            None,
            None,
        ))
        .await
    else {
        panic!("lead create failed");
    };
    let ControlReply::Ok {
        ticket_id: Some(child_id),
    } = fixture
        .request(&create_request(
            "Child resume",
            CreateTicketMode::Headless,
            "child",
            Some(&lead_id),
            None,
        ))
        .await
    else {
        panic!("child create failed");
    };

    wait_for_pty_exit(&mut events, &lead_id).await;
    wait_for_pty_exit(&mut events, &child_id).await;
    let _ = wait_for_reports(report_dir.path(), 2).await;

    // Simulate a leftover managed .fleet/LEAD_CONTEXT.md on Lead worktree (crash scenario)
    let lead_wt = fixture.worktree_path(&lead_id);
    fs::create_dir_all(lead_wt.join(".fleet")).unwrap();
    fs::write(
        lead_wt.join(LEAD_CONTEXT_REL_PATH),
        format!("{MANAGED_HEADER}\nstale\n"),
    )
    .unwrap();

    assert_eq!(
        fixture
            .request(&ClientRequest::ResumeTicket {
                ticket_id: lead_id.clone(),
            })
            .await,
        ControlReply::Ok {
            ticket_id: Some(lead_id.clone()),
        }
    );
    assert_eq!(
        fixture
            .request(&ClientRequest::ResumeTicket {
                ticket_id: child_id.clone(),
            })
            .await,
        ControlReply::Ok {
            ticket_id: Some(child_id.clone()),
        }
    );

    let reports = wait_for_reports(report_dir.path(), 4).await;
    let lead_resumed = reports
        .iter()
        .filter(|v| v["ticket_id"] == lead_id.as_str())
        .count();
    assert_eq!(lead_resumed, 2);
    for r in reports
        .iter()
        .filter(|v| v["ticket_id"] == lead_id.as_str())
    {
        assert_eq!(r["context_file_exists"], true);
        assert_eq!(r["lead_context_path_env"], LEAD_CONTEXT_REL_PATH);
    }
    for r in reports
        .iter()
        .filter(|v| v["ticket_id"] == child_id.as_str())
    {
        assert_eq!(r["context_file_exists"], false);
        assert!(r["lead_context_path_env"].is_null());
        assert!(r["lead_system_prompt_env"].is_null());
    }
}

#[tokio::test]
async fn tc_41_12_ac1_mock_lead_worker_delegation_smoke_test() {
    let temp = tempfile::Builder::new()
        .prefix("afm41 spaced ")
        .tempdir()
        .unwrap();
    let shim_dir = temp.path().join("shims");
    fs::create_dir_all(&shim_dir).unwrap();

    #[cfg(unix)]
    {
        for name in ["codex", "agy"] {
            let p = shim_dir.join(name);
            fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    #[cfg(windows)]
    {
        for name in ["codex.cmd", "agy.cmd"] {
            let p = shim_dir.join(name);
            fs::write(&p, "@echo off\r\nexit /b 0\r\n").unwrap();
        }
    }

    // Build PATH with shim_dir first and without any directory containing `claude`
    let existing_path = env::var_os("PATH").unwrap_or_default();
    let filtered_dirs = env::split_paths(&existing_path).filter(|dir| {
        !dir.join("claude").is_file()
            && !dir.join("claude.exe").is_file()
            && !dir.join("claude.cmd").is_file()
            && !dir.join("claude.bat").is_file()
    });
    let combined_path = env::join_paths(std::iter::once(shim_dir).chain(filtered_dirs)).unwrap();

    let report_file = temp.path().join("delegation-result.json");
    let fixture = Fixture::start(
        &[
            ("AFM41_MODE", OsStr::new("delegate")),
            ("AFM41_REPORT_PATH", report_file.as_os_str()),
        ],
        Some(&combined_path),
        true,
    );

    let ControlReply::Ok {
        ticket_id: Some(_lead_id),
    } = fixture
        .request(&create_request(
            "Lead delegation smoke",
            CreateTicketMode::Headless,
            "delegate subtasks",
            None,
            None,
        ))
        .await
    else {
        panic!("lead delegation create failed");
    };

    let bytes = timeout(DEADLINE, async {
        loop {
            if let Ok(data) = fs::read(&report_file)
                && !data.is_empty()
            {
                return data;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for delegation report");
    let report: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(report["context_rel_path"], LEAD_CONTEXT_REL_PATH);
    assert_eq!(report["has_codex_installed"], true);
    assert_eq!(report["has_gemini_installed"], true);
    assert_eq!(report["has_claude_missing"], true);
    assert_eq!(report["unit_testing"], "codex");
    assert_eq!(report["large_context_reading"], "gemini-cli");
}

#[cfg(windows)]
#[test]
fn tc_41_13_windows_ntfs_junction_guard() {
    let temp = tempfile::Builder::new()
        .prefix("afm41 spaced ")
        .tempdir()
        .unwrap();
    let repo_dir = temp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let repo = Repository::init(&repo_dir).unwrap();
    repo.set_head("refs/heads/main").unwrap();
    fs::write(repo_dir.join("README.md"), "base\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("README.md")).unwrap();
    let tree_id = index.write_tree().unwrap();
    let sig = Signature::now("Test", "test@example.invalid").unwrap();
    repo.commit(
        Some("HEAD"),
        &sig,
        &sig,
        "initial",
        &repo.find_tree(tree_id).unwrap(),
        &[],
    )
    .unwrap();

    let target = temp.path().join("junction-target");
    fs::create_dir_all(&target).unwrap();
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(repo_dir.join(".fleet"))
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());

    let err = daemon::lead_context::LeadContextGuard::install(
        &repo_dir,
        format!("{MANAGED_HEADER}\ntest\n"),
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}
