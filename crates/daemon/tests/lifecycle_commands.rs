#![cfg(any(unix, windows))]

#[path = "support/daemon_fixture.rs"]
mod daemon_fixture;
#[path = "support/verifier_scripts.rs"]
mod verifier_scripts;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, PROTOCOL_VERSION, RequestError,
    TriageAction,
};
use git2::{BranchType, Repository, Signature, build::CheckoutBuilder};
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

const DEADLINE: Duration = Duration::from_secs(15);
const WORKER_ARGS: &[&str] = &[
    "--ignored",
    "--exact",
    "lifecycle_worker_fixture",
    "--nocapture",
    "--",
];
const VERIFIER_ARGS: &[&str] = &["--ignored", "--exact", "lifecycle_verifier_fixture", "--"];

struct Fixture {
    endpoint: OsString,
    checkout: PathBuf,
    repo: Repository,
    directory: TempDir,
    home: PathBuf,
}

impl Fixture {
    fn start(config_toml: Option<&str>) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm39-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let directory = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = directory.path().join("c.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = format!(
            r"\\.\pipe\afm39-{}-{}",
            std::process::id(),
            directory.path().file_name().unwrap().to_string_lossy()
        )
        .into();

        let checkout = directory.path().join("repo");
        fs::create_dir_all(checkout.join(".fleet")).unwrap();
        let binary = env::current_exe().unwrap();
        let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
        let interactive = serde_json::to_string(&[WORKER_ARGS, &["interactive"]].concat()).unwrap();
        let headless =
            serde_json::to_string(&[WORKER_ARGS, &["headless", "{prompt}"]].concat()).unwrap();
        fs::write(
            checkout.join(".fleet/harnesses.toml"),
            format!(
                "[harnesses.fixture]\nbinary = {binary}\ninteractive_args = {interactive}\nheadless_args = {headless}\nstrengths = []\ncost_tier = 'low'\n"
            ),
        )
        .unwrap();
        if let Some(config) = config_toml {
            fs::write(checkout.join(".fleet/config.toml"), config).unwrap();
        }
        let repo = Repository::init(&checkout).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "Fixture").unwrap();
            cfg.set_str("user.email", "fixture@example.invalid")
                .unwrap();
        }
        repo.set_head("refs/heads/main").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(".fleet/harnesses.toml")).unwrap();
        if config_toml.is_some() {
            index.add_path(Path::new(".fleet/config.toml")).unwrap();
        }
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let signature = Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let oid = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "base",
                &repo.find_tree(tree_id).unwrap(),
                &[],
            )
            .unwrap();
        let commit = repo.find_commit(oid).unwrap();
        repo.branch("other", &commit, false).unwrap();
        drop(commit);

        let fixture = Self {
            endpoint,
            checkout: checkout.clone(),
            repo,
            home: daemon_fixture::isolated_home(directory.path()),
            directory,
        };
        let output = fixture
            .daemon_command()
            .args(["--run-for", "90", "--trusted-repo"])
            .arg(&checkout)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("event=ready"));
        fixture
    }

    fn daemon_command(&self) -> Command {
        daemon_fixture::command(
            &self.home,
            &self.directory.path().join("state"),
            &self.endpoint,
        )
    }

    fn state_dir(&self) -> PathBuf {
        self.directory.path().join("state")
    }

    async fn send(&self, request: &ClientRequest) -> BufReader<Client> {
        let mut client = connect(&self.endpoint).await;
        let mut bytes = serde_json::to_vec(&ControlMessage::new(request)).unwrap();
        bytes.push(b'\n');
        timeout(DEADLINE, client.write_all(&bytes))
            .await
            .unwrap()
            .unwrap();
        BufReader::new(client)
    }

    async fn request_reply(&self, request: &ClientRequest) -> ControlReply {
        let mut reader = self.send(request).await;
        read_reply(&mut reader).await
    }

    async fn events(&self) -> BufReader<Client> {
        BufReader::new(connect(&self.endpoint).await)
    }

    async fn shutdown(&self) {
        let output = self.daemon_command().arg("--stop").output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

async fn connect(endpoint: &OsStr) -> Client {
    #[cfg(unix)]
    {
        timeout(DEADLINE, Client::connect(endpoint))
            .await
            .unwrap()
            .unwrap()
    }
    #[cfg(windows)]
    {
        let start = std::time::Instant::now();
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return client,
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && start.elapsed() < DEADLINE =>
                {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!(
                    "failed to connect to {}: {error}",
                    endpoint.to_string_lossy()
                ),
            }
        }
    }
}

async fn read_reply(reader: &mut BufReader<Client>) -> ControlReply {
    timeout(DEADLINE, async {
        loop {
            let mut line = String::new();
            let count = reader.read_line(&mut line).await.unwrap();
            assert!(count > 0, "unexpected EOF waiting for reply");
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["protocol_version"], PROTOCOL_VERSION);
            if frame.get("response").is_some() {
                return serde_json::from_value::<ControlMessage<ControlReply>>(frame)
                    .unwrap()
                    .payload;
            }
        }
    })
    .await
    .unwrap()
}

async fn read_matching_frame(
    reader: &mut BufReader<Client>,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let mut seen = Vec::new();
    match timeout(DEADLINE, async {
        loop {
            let mut line = String::new();
            let count = reader.read_line(&mut line).await.unwrap();
            assert!(count > 0, "unexpected EOF waiting for event");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if predicate(&frame) {
                return frame;
            }
            seen.push(frame);
        }
    })
    .await
    {
        Ok(frame) => frame,
        Err(_) => panic!("timed out waiting for matching frame; seen={seen:#?}"),
    }
}

fn verifier_cmd_str(args: &[&str]) -> String {
    let exe = env::current_exe().unwrap();
    let mut parts = vec![verifier_scripts::os_shell_quote(exe.to_str().unwrap())];
    for arg in VERIFIER_ARGS.iter().chain(args.iter()) {
        parts.push(verifier_scripts::os_shell_quote(arg));
    }
    parts.join(" ")
}

#[ignore]
#[test]
fn lifecycle_worker_fixture() {
    let all_args: Vec<String> = env::args().skip(1).collect();
    let tail_start = all_args
        .iter()
        .position(|a| a == "--")
        .map_or(0, |idx| idx + 1);
    let args = &all_args[tail_start..];
    let mode = args.first().map(String::as_str).unwrap_or("interactive");
    let prompt = args.get(1).map(String::as_str).unwrap_or("");
    let cwd = env::current_dir().unwrap();

    if mode == "headless" && prompt.starts_with("commit:") {
        let file = prompt.trim_start_matches("commit:");
        fs::write(cwd.join(file), "ticket change\n").unwrap();
        let repo = Repository::open(&cwd).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(file)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = Signature::now("Worker", "worker@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "worker commit", &tree, &[&parent])
            .unwrap();
        return;
    }

    if mode == "headless" && prompt == "needs_you" {
        print!("Allow action? [y/N]");
        let _ = std::io::stdout().flush();
        let mut buf = [0u8; 64];
        let mut collected = Vec::new();
        while let Ok(n) = std::io::stdin().read(&mut buf) {
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
            if collected.contains(&b'\r') || collected.contains(&b'\n') {
                fs::write(cwd.join("reply_received.bin"), &collected).unwrap();
                break;
            }
        }
        return;
    }

    if mode == "headless" && prompt == "echo_reply" {
        let mut buf = [0u8; 128];
        let mut collected = Vec::new();
        while let Ok(n) = std::io::stdin().read(&mut buf) {
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
            fs::write(cwd.join("reply_received.bin"), &collected).unwrap();
            if collected.windows(4).any(|w| w == b"done") {
                break;
            }
        }
        return;
    }

    std::thread::sleep(Duration::from_secs(30));
}

#[ignore]
#[test]
fn lifecycle_verifier_fixture() {
    let args: Vec<String> = env::args().skip(1).collect();
    let ticket_id = env::var("FLEET_TICKET_ID").expect("FLEET_TICKET_ID must be set");
    if args.iter().any(|a| a == "mark") {
        fs::write(
            env::temp_dir().join(format!("{ticket_id}-verifier.txt")),
            format!("ticket={ticket_id}\nargs={args:?}\n"),
        )
        .unwrap();
    }
    if args.iter().any(|a| a == "fail") {
        std::process::exit(1);
    }
}

#[tokio::test]
async fn tc_39_03_parent_id_and_default_base_branch_propagation() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;

    // Invalid parent_id is rejected before creating a worktree.
    for bad in ["", "   ", &"a".repeat(129), "T-1\r"] {
        let reply = fixture
            .request_reply(&ClientRequest::CreateTicket {
                title: "Bad parent".into(),
                harness_id: "fixture".into(),
                base_branch: String::new(),
                prompt: String::new(),
                mode: CreateTicketMode::Interactive,
                parent_id: Some(bad.into()),
                client_request_key: None,
                expected_project_revision: None,
                verify_cmd: None,
                goldfish_review: false,
                max_retries: None,
            })
            .await;
        assert_eq!(
            reply,
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
    }
    assert_eq!(fixture.repo.worktrees().unwrap().len(), 0);

    // Valid parent_id + empty base_branch resolves to active project's base_branch ("main").
    let reply = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Child task".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: Some("T-100".into()),
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(ticket_id),
    } = reply
    else {
        panic!("{reply:?}");
    };

    let updated = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated" && frame["ticket"]["id"] == ticket_id
    })
    .await;
    assert_eq!(updated["ticket"]["parent_id"], "T-100");

    let status = fixture
        .request_reply(&ClientRequest::GetStatus {
            ticket_id: Some(ticket_id.clone()),
        })
        .await;
    let ControlReply::Status { tickets, .. } = status else {
        panic!("{status:?}");
    };
    assert_eq!(tickets[0].parent_id.as_deref(), Some("T-100"));

    // Persisted state.json also preserves parent_id.
    let state_json: Value =
        serde_json::from_str(&fs::read_to_string(fixture.state_dir().join("state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state_json["tickets"][&ticket_id]["ticket"]["parent_id"],
        "T-100"
    );

    let _ = fixture
        .request_reply(&ClientRequest::TriageAction {
            ticket_id,
            action: TriageAction::AbortTicket,
        })
        .await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_04_verify_cmd_override_no_shell_expansion_and_lanes() {
    // Repo has a failing config verify_cmd; CreateTicket overrides it with a passing one.
    let failing_cfg = format!(
        "verify_cmd = {:?}\nmax_retries = 0\n",
        verifier_cmd_str(&["fail"])
    );
    let fixture = Fixture::start(Some(&failing_cfg));
    let mut events = fixture.events().await;

    // Malformed verify_cmd fails before worktree allocation (Unix shell-words preflight).
    #[cfg(unix)]
    {
        let bad = fixture
            .request_reply(&ClientRequest::CreateTicket {
                title: "Malformed verify".into(),
                harness_id: "fixture".into(),
                base_branch: String::new(),
                prompt: "commit:ok.txt".into(),
                mode: CreateTicketMode::Headless,
                parent_id: None,
                client_request_key: None,
                expected_project_revision: None,
                verify_cmd: Some("echo \"unterminated".into()),
                goldfish_review: false,
                max_retries: None,
            })
            .await;
        assert_eq!(
            bad,
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
        assert_eq!(fixture.repo.worktrees().unwrap().len(), 0);
    }

    // Passing verify_cmd with shell metacharacter argument that must NOT be expanded.
    #[cfg(unix)]
    let pwned_arg = "$(touch PWNED)";
    #[cfg(windows)]
    let pwned_arg = "& type nul > PWNED";
    let pass_cmd = verifier_cmd_str(&["mark", pwned_arg]);
    let reply = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Verified task".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "commit:ok.txt".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(pass_cmd),
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(ticket_id),
    } = reply
    else {
        panic!("{reply:?}");
    };

    let ready = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == ticket_id
            && frame["ticket"]["lane"]["type"] == "ReadyToMerge"
    })
    .await;
    let wt_path = PathBuf::from(ready["ticket"]["worktree_path"].as_str().unwrap());
    assert!(!wt_path.join("PWNED").exists());
    let marker_path = env::temp_dir().join(format!("{ticket_id}-verifier.txt"));
    let ran = fs::read_to_string(&marker_path).unwrap();
    let _ = fs::remove_file(&marker_path);
    assert!(ran.contains(&format!("ticket={ticket_id}")));
    assert!(ran.contains(pwned_arg));

    // Failing verify_cmd transitions to Failed.
    let fail_cmd = verifier_cmd_str(&["fail"]);
    let reply2 = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Failing verify".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "commit:fail.txt".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(fail_cmd),
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(ticket_id2),
    } = reply2
    else {
        panic!("{reply2:?}");
    };
    read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == ticket_id2
            && frame["ticket"]["lane"]["type"] == "Failed"
    })
    .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_05_send_reply_on_working_ticket_and_validation() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;

    let reply = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Echo worker".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "echo_reply".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(ticket_id),
    } = reply
    else {
        panic!("{reply:?}");
    };
    let working = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated" && frame["ticket"]["id"] == ticket_id
    })
    .await;
    let wt_path = PathBuf::from(working["ticket"]["worktree_path"].as_str().unwrap());

    // Invalid payloads rejected.
    for bad in ["", "   ", "hi\0", &"a".repeat(4097)] {
        let err = fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::SendReply(bad.into()),
            })
            .await;
        assert_eq!(
            err,
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
    }

    // Valid reply normalizes \r\n -> \r and appends single \r, then "done\r" exits cleanly.
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::SendReply("line1\r\nline2".into()),
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::SendReply("done\r".into()),
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "pty_exited" && frame["ticket_id"] == ticket_id
    })
    .await;

    let received = fs::read(wt_path.join("reply_received.bin")).unwrap();
    let text = String::from_utf8_lossy(&received);
    assert!(text.contains("line1"), "got {text:?}");
    assert!(text.contains("line2"), "got {text:?}");
    assert!(text.contains("done"), "got {text:?}");
    assert!(!text.contains("\r\r"), "unexpected doubled CR in {text:?}");

    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_06_send_reply_on_needs_you_and_not_found() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;

    // Unknown ticket -> NotFound.
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: "T-99999".into(),
                action: TriageAction::SendReply("yes".into()),
            })
            .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    let reply = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Prompt worker".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "needs_you".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(verifier_cmd_str(&[])),
            goldfish_review: false,
            max_retries: Some(0),
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(ticket_id),
    } = reply
    else {
        panic!("{reply:?}");
    };

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == ticket_id
            && frame["ticket"]["lane"]["type"] == "NeedsYou"
    })
    .await;

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::SendReply("yes".into()),
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == ticket_id
            && frame["ticket"]["lane"]["type"] == "Working"
    })
    .await;

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "pty_exited" && frame["ticket_id"] == ticket_id
    })
    .await;

    // Sending to an exited ticket returns NotFound.
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::SendReply("late".into()),
            })
            .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_07_trigger_merge_happy_path_and_alternate_head() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;
    let verify_cmd = verifier_cmd_str(&[]);

    // 1. Primary HEAD on main -> fast-forwards main and updates primary workdir.
    let reply = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Mergeable 1".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "commit:merged_one.txt".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(verify_cmd.clone()),
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(t1),
    } = reply
    else {
        panic!("{reply:?}");
    };

    let ready1 = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == t1
            && frame["ticket"]["lane"]["type"] == "ReadyToMerge"
    })
    .await;
    let wt1 = PathBuf::from(ready1["ticket"]["worktree_path"].as_str().unwrap());

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: t1.clone(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );
    read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == t1
            && frame["ticket"]["lane"]["type"] == "Merged"
    })
    .await;
    assert!(fixture.checkout.join("merged_one.txt").exists());
    assert!(wt1.exists(), "merge must preserve worktree");
    let t1_branch = ready1["ticket"]["branch_name"].as_str().unwrap();
    assert!(
        fixture
            .repo
            .find_branch(t1_branch, BranchType::Local)
            .is_ok(),
        "merge must preserve ticket branch"
    );

    // 2. Primary HEAD on "other" -> fast-forwards refs/heads/main without touching primary workdir.
    let reply2 = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Mergeable 2".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "commit:merged_two.txt".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(verify_cmd),
            goldfish_review: false,
            max_retries: None,
        })
        .await;
    let ControlReply::Ok {
        ticket_id: Some(t2),
    } = reply2
    else {
        panic!("{reply2:?}");
    };
    let ready2 = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == t2
            && frame["ticket"]["lane"]["type"] == "ReadyToMerge"
    })
    .await;
    let t2_branch = ready2["ticket"]["branch_name"].as_str().unwrap();

    fixture.repo.set_head("refs/heads/other").unwrap();
    fixture
        .repo
        .checkout_head(Some(CheckoutBuilder::new().force()))
        .unwrap();
    assert!(!fixture.checkout.join("merged_two.txt").exists());

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: t2.clone(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );
    assert!(!fixture.checkout.join("merged_two.txt").exists());
    let main_oid = fixture
        .repo
        .find_reference("refs/heads/main")
        .unwrap()
        .target()
        .unwrap();
    let t2_oid = fixture
        .repo
        .find_reference(&format!("refs/heads/{t2_branch}"))
        .unwrap()
        .target()
        .unwrap();
    assert_eq!(main_oid, t2_oid);

    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_08_trigger_merge_safety_refusals() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;
    let verify_cmd = verifier_cmd_str(&[]);

    // Unknown ticket -> NotFound.
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: "T-99999".into(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    // Working ticket -> InvalidRequest.
    let ControlReply::Ok {
        ticket_id: Some(live_id),
    } = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Live".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await
    else {
        panic!("expected Ok");
    };
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: live_id.clone(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    let _ = fixture
        .request_reply(&ClientRequest::TriageAction {
            ticket_id: live_id,
            action: TriageAction::AbortTicket,
        })
        .await;

    // Create a ReadyToMerge ticket for dirty/diverged checks.
    let ControlReply::Ok {
        ticket_id: Some(t_id),
    } = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Safety".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: "commit:safe.txt".into(),
            mode: CreateTicketMode::Headless,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some(verify_cmd),
            goldfish_review: false,
            max_retries: None,
        })
        .await
    else {
        panic!("expected Ok");
    };
    let ready = read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated"
            && frame["ticket"]["id"] == t_id
            && frame["ticket"]["lane"]["type"] == "ReadyToMerge"
    })
    .await;
    let wt = PathBuf::from(ready["ticket"]["worktree_path"].as_str().unwrap());

    // Dirty worktree -> InvalidRequest.
    fs::write(wt.join("dirty.txt"), "dirty").unwrap();
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: t_id.clone(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    fs::remove_file(wt.join("dirty.txt")).unwrap();

    // Dirty primary -> InvalidRequest.
    fs::write(fixture.checkout.join("dirty.txt"), "dirty").unwrap();
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: t_id.clone(),
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
    fs::remove_file(fixture.checkout.join("dirty.txt")).unwrap();

    // Diverged main -> InvalidRequest.
    fs::write(fixture.checkout.join("main_diverge.txt"), "advance").unwrap();
    let mut index = fixture.repo.index().unwrap();
    index.add_path(Path::new("main_diverge.txt")).unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = fixture.repo.find_tree(tree_id).unwrap();
    let parent = fixture.repo.head().unwrap().peel_to_commit().unwrap();
    let sig = Signature::now("Fixture", "fixture@example.invalid").unwrap();
    fixture
        .repo
        .commit(Some("HEAD"), &sig, &sig, "advance main", &tree, &[&parent])
        .unwrap();
    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: t_id,
                action: TriageAction::TriggerMerge,
            })
            .await,
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );

    fixture.shutdown().await;
}

#[tokio::test]
async fn tc_39_09_abort_ticket_reaps_pty_and_returns_not_found_after_exit() {
    let fixture = Fixture::start(None);
    let mut events = fixture.events().await;

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: "T-99999".into(),
                action: TriageAction::AbortTicket,
            })
            .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    let ControlReply::Ok {
        ticket_id: Some(ticket_id),
    } = fixture
        .request_reply(&ClientRequest::CreateTicket {
            title: "Abortable".into(),
            harness_id: "fixture".into(),
            base_branch: String::new(),
            prompt: String::new(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        })
        .await
    else {
        panic!("expected Ok");
    };

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "ticket_updated" && frame["ticket"]["id"] == ticket_id
    })
    .await;

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::AbortTicket,
            })
            .await,
        ControlReply::Ok { ticket_id: None }
    );

    read_matching_frame(&mut events, |frame| {
        frame["event"] == "pty_exited" && frame["ticket_id"] == ticket_id
    })
    .await;

    // Poll briefly until dispatcher removes route after pump exit.
    let mut second_abort = None;
    for _ in 0..20 {
        let reply = fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id: ticket_id.clone(),
                action: TriageAction::AbortTicket,
            })
            .await;
        if reply
            == (ControlReply::Error {
                code: RequestError::NotFound,
            })
        {
            second_abort = Some(reply);
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        second_abort,
        Some(ControlReply::Error {
            code: RequestError::NotFound
        })
    );

    assert_eq!(
        fixture
            .request_reply(&ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::SendReply("late".into()),
            })
            .await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );

    fixture.shutdown().await;
}
