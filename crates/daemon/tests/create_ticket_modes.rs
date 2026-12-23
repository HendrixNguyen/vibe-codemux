#![cfg(any(unix, windows))]

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, PROTOCOL_VERSION, RequestError,
    TaskTicket, TicketLane,
};
use git2::{BranchType, Repository, Signature};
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
const PROMPT: &str = "fix \"q\" & $HOME $(id); {prompt}\nline2";
const WORKER_ARGS: &[&str] = &["--ignored", "--exact", "capture_launch_args_fixture", "--"];
const INVALID_REQUEST: ControlReply = ControlReply::Error {
    code: RequestError::InvalidRequest,
};

struct Fixture {
    endpoint: OsString,
    repo: Repository,
    directory: TempDir,
}

impl Fixture {
    fn start(headless_args: &[&str]) -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm31-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let directory = builder.tempdir().unwrap();
        #[cfg(unix)]
        let endpoint = directory.path().join("c.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = format!(
            r"\\.\pipe\afm31-{}-{}",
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
        let headless = if headless_args.is_empty() {
            "[]".to_owned()
        } else {
            serde_json::to_string(&[WORKER_ARGS, headless_args].concat()).unwrap()
        };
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
        index
            .add_path(std::path::Path::new(".fleet/harnesses.toml"))
            .unwrap();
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
        let fixture = Self {
            endpoint,
            repo,
            directory,
        };
        let output = fixture
            .daemon_command()
            .args(["--run-for", "90", "--trusted-repo"])
            .arg(checkout)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("event=ready"));
        fixture
    }

    fn daemon_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fleet-daemon"));
        command
            .arg("--state-dir")
            .arg(self.directory.path().join("state"))
            .arg("--ipc-endpoint")
            .arg(&self.endpoint);
        #[cfg(unix)]
        command.env("HOME", self.directory.path());
        #[cfg(windows)]
        command.env("USERPROFILE", self.directory.path());
        command
    }

    fn assert_git_counts(&self, tickets: usize) {
        assert_eq!(self.repo.worktrees().unwrap().len(), tickets);
        assert_eq!(
            self.repo.branches(Some(BranchType::Local)).unwrap().count(),
            1 + tickets
        );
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon_command().arg("--stop").output();
        let state = self.directory.path().join("state");
        let deadline = Instant::now() + DEADLINE;
        while let Ok(None) = daemon::Lifecycle::try_acquire(&state) {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

async fn connect(endpoint: &OsStr) -> BufReader<Client> {
    #[cfg(unix)]
    let client = Client::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let client = timeout(DEADLINE, async {
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => break client,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("cannot open daemon pipe: {error}"),
            }
        }
    })
    .await
    .expect("daemon pipe stayed busy");
    BufReader::new(client)
}

async fn read_matching_frame(
    client: &mut BufReader<Client>,
    matches: impl Fn(&Value) -> bool,
) -> Value {
    timeout(DEADLINE, async {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0, "IPC closed");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if matches(&frame) {
                assert_eq!(frame["protocol_version"], PROTOCOL_VERSION);
                break frame;
            }
        }
    })
    .await
    .expect("missing matching IPC frame")
}

fn create_request(mode: CreateTicketMode, prompt: &str, key: Option<&str>) -> ClientRequest {
    ClientRequest::CreateTicket {
        title: "Capture launch arguments".into(),
        harness_id: "fixture".into(),
        base_branch: "main".into(),
        prompt: prompt.into(),
        mode,
        parent_id: None,
        client_request_key: key.map(str::to_owned),
        expected_project_revision: None,
    }
}

async fn working_ticket(events: &mut BufReader<Client>, id: &str) -> TaskTicket {
    let frame = read_matching_frame(events, |frame| {
        frame["event"] == "ticket_updated" && frame["ticket"]["id"] == id
    })
    .await;
    let ticket: TaskTicket = serde_json::from_value(frame["ticket"].clone()).unwrap();
    assert!(matches!(ticket.lane, TicketLane::Working { .. }));
    ticket
}

#[test]
#[ignore = "subprocess fixture"]
fn capture_launch_args_fixture() {
    // The extra arguments are positional exact-match filters to libtest.
    // The fixture reads the underlying process arguments after the separator.
    let Some(prompt) = env::var_os("FLEET_CREATE_PROMPT") else {
        return;
    };
    let args: Vec<_> = env::args().skip_while(|arg| arg != "--").skip(1).collect();
    fs::write("launch-prompt.txt", prompt.to_str().unwrap()).unwrap();
    fs::write("launch-args.tmp", serde_json::to_vec(&args).unwrap()).unwrap();
    fs::rename("launch-args.tmp", "launch-args.json").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

#[tokio::test]
async fn interactive_and_headless_modes_launch_with_exact_argv_and_spec_artifact() {
    let fixture = Fixture::start(&["-p", "{prompt}", "--task={prompt}"]);
    let mut events = connect(&fixture.endpoint).await;
    for (mode, expected) in [
        (
            CreateTicketMode::Interactive,
            vec!["interactive".to_owned(), "{prompt}".into()],
        ),
        (
            CreateTicketMode::Headless,
            vec!["-p".to_owned(), PROMPT.into(), format!("--task={PROMPT}")],
        ),
    ] {
        let reply = fixture.request(&create_request(mode, PROMPT, None)).await;
        let ControlReply::Ok {
            ticket_id: Some(id),
        } = reply
        else {
            panic!("expected an admitted ticket, got {reply:?}");
        };
        let ticket = working_ticket(&mut events, &id).await;
        assert_eq!(ticket.title, "Capture launch arguments");
        assert_eq!(ticket.harness_id, "fixture");
        let worktree = fixture.repo.find_worktree(&id).unwrap();
        let path = worktree.path();
        assert!(path.join(".git").is_file());
        assert_eq!(
            ticket.worktree_path.unwrap().canonicalize().unwrap(),
            path.canonicalize().unwrap()
        );
        let argv = path.join("launch-args.json");
        timeout(DEADLINE, async {
            while !argv.is_file() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker did not capture its arguments");
        let captured: Vec<String> = serde_json::from_slice(&fs::read(argv).unwrap()).unwrap();
        assert_eq!(captured, expected);
        assert_eq!(
            fs::read_to_string(path.join("launch-prompt.txt")).unwrap(),
            PROMPT
        );
        let spec = fs::read_to_string(
            fixture
                .directory
                .path()
                .join("state/.fleet/artifacts")
                .join(&id)
                .join("spec.md"),
        )
        .unwrap();
        assert_eq!(
            spec,
            format!(
                "# Ticket specification\n\n- Ticket ID: {id}\n- Harness ID: fixture\n- Base branch: main\n\n## Prompt\n\n{PROMPT}\n\n## Constraints\n\nNo separate constraints supplied.\n"
            )
        );
    }
    fixture.assert_git_counts(2);
}

#[tokio::test]
async fn headless_mode_rejects_empty_headless_args_or_blank_prompt_and_rolls_back() {
    let fixture = Fixture::start(&[]);
    for prompt in [" \t\n", PROMPT] {
        let request = create_request(CreateTicketMode::Headless, prompt, None);
        assert_eq!(fixture.request(&request).await, INVALID_REQUEST);
        fixture.assert_git_counts(0);
    }
}

#[tokio::test]
async fn headless_create_ticket_key_reconciles_dropped_reply_and_rejects_mode_mismatch() {
    let fixture = Fixture::start(&["-p", "{prompt}"]);
    let key = Some("k-headless");
    let blank = create_request(CreateTicketMode::Headless, " \t\n", key);
    assert_eq!(fixture.request(&blank).await, INVALID_REQUEST);
    fixture.assert_git_counts(0);
    let request = create_request(CreateTicketMode::Headless, PROMPT, key);
    let mut events = connect(&fixture.endpoint).await;
    let client = fixture.send(&request).await;
    let worktree = timeout(DEADLINE, async {
        loop {
            if let Some(id) = fixture.repo.worktrees().unwrap().get(0).unwrap() {
                break id.to_owned();
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("admission did not provision a worktree");
    drop(client);

    let original = working_ticket(&mut events, &worktree).await;
    assert_eq!(
        fixture.request(&request).await,
        ControlReply::Ok {
            ticket_id: Some(original.id),
        }
    );
    let mismatch = create_request(CreateTicketMode::Interactive, PROMPT, key);
    assert_eq!(fixture.request(&mismatch).await, INVALID_REQUEST);
    fixture.assert_git_counts(1);
}

#[tokio::test]
async fn lookup_create_ticket_reads_cached_receipt_and_cannot_create_on_fresh_daemon() {
    let key = "receipt-key";
    let lookup = ClientRequest::LookupCreateTicket {
        client_request_key: key.into(),
    };
    {
        let fixture = Fixture::start(&["-p", "{prompt}"]);
        let admitted = fixture
            .request(&create_request(
                CreateTicketMode::Headless,
                PROMPT,
                Some(key),
            ))
            .await;
        assert!(matches!(admitted, ControlReply::Ok { ticket_id: Some(_) }));
        assert_eq!(fixture.request(&lookup).await, admitted);
        fixture.assert_git_counts(1);
    }
    let fixture = Fixture::start(&["-p", "{prompt}"]);
    assert_eq!(
        fixture.request(&lookup).await,
        ControlReply::Error {
            code: RequestError::NotFound
        }
    );
    for invalid in ["".into(), "spaces are invalid".into(), "x".repeat(129)] {
        assert_eq!(
            fixture
                .request(&ClientRequest::LookupCreateTicket {
                    client_request_key: invalid,
                })
                .await,
            INVALID_REQUEST
        );
    }
    fixture.assert_git_counts(0);
}
