#![cfg(any(unix, windows))]

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use core_protocol::{ControlMessage, CreateTicketMode, PtyExitOutcome, ServerEvent, TicketDiff};
use daemon::{
    admission::TrustedProject,
    diff_watcher::{DiffStats, Registration, Watcher},
    local_ipc::{IpcServer, viewport::ViewportServer},
    ticket_session::{
        CreateSessionParams, TicketSession,
        hooks::{HookConfigGuard, install_for_harness},
    },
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

const MANAGED_HOOKS: [(&str, &str); 2] = [
    ("codex", ".codex/hooks.json"),
    ("gemini-cli", ".agents/hooks.json"),
];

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
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-qb", "main"]);
    git(tmp.path(), &["config", "core.autocrlf", "false"]);
    git(
        tmp.path(),
        &["config", "user.email", "fixture@example.invalid"],
    );
    git(tmp.path(), &["config", "user.name", "Fixture"]);
    fs::write(tmp.path().join("same"), "base\n").unwrap();
    fs::write(tmp.path().join("delete"), "gone\n").unwrap();
    fs::write(tmp.path().join(".gitignore"), "ignored\n").unwrap();
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-qm", "base"]);
    tmp
}
fn reg(path: &Path) -> Registration {
    Registration {
        ticket_id: "T-1".into(),
        primary_repo: path.canonicalize().unwrap(),
        worktree: path.canonicalize().unwrap(),
        branch: "topic".into(),
        base_branch: "base".into(),
        managed_hook: None,
    }
}
fn branches(path: &Path) {
    git(path, &["branch", "base"]);
    git(path, &["checkout", "-qb", "topic"]);
}

#[test]
fn net_diff_counts_final_content_only() {
    let tmp = fixture();
    let p = tmp.path();
    branches(p);
    fs::write(p.join("same"), "committed\n").unwrap();
    git(p, &["add", "same"]);
    git(p, &["commit", "-qm", "changed"]);
    fs::write(p.join("same"), "staged\n").unwrap();
    git(p, &["add", "same"]);
    fs::write(p.join("same"), "final\nextra\n").unwrap();
    fs::remove_file(p.join("delete")).unwrap();
    git(p, &["add", "delete"]);
    fs::write(p.join("new"), "new\n").unwrap();
    fs::write(p.join("ignored"), "ignored\n").unwrap();
    fs::write(p.join("binary"), [0, 1, 2, 3]).unwrap();
    let before = fs::read(p.join(".git/index")).unwrap();
    assert_eq!(
        reg(p).scan().unwrap(),
        DiffStats {
            added: 3,
            removed: 2,
            files_changed: 4
        }
    );
    assert_eq!(fs::read(p.join(".git/index")).unwrap(), before);
    fs::write(p.join("same"), "base\n").unwrap();
    assert_eq!(
        reg(p).scan().unwrap(),
        DiffStats {
            added: 1,
            removed: 1,
            files_changed: 3
        }
    );
}

#[test]
fn ignored_tracked_files_and_recreated_deletion_are_net_counted() {
    let tmp = fixture();
    let p = tmp.path();
    branches(p);
    fs::write(p.join("ignored"), "first\n").unwrap();
    git(p, &["add", "-f", "ignored"]);
    let expected = DiffStats {
        added: 1,
        removed: 0,
        files_changed: 1,
    };
    assert_eq!(reg(p).scan().unwrap(), expected);
    git(p, &["commit", "-qm", "track ignored"]);
    assert_eq!(reg(p).scan().unwrap(), expected);
    fs::write(p.join("ignored"), "final\nextra\n").unwrap();
    git(p, &["rm", "-q", "delete"]);
    fs::write(p.join("delete"), "gone\n").unwrap();
    assert_eq!(
        reg(p).scan().unwrap(),
        DiffStats {
            added: 2,
            removed: 0,
            files_changed: 1
        }
    );
    fs::write(p.join("delete"), "replacement\n").unwrap();
    assert_eq!(
        reg(p).scan().unwrap(),
        DiffStats {
            added: 3,
            removed: 1,
            files_changed: 2
        }
    );
}

#[test]
fn tracked_files_inside_ignored_directory() {
    let tmp = fixture();
    let p = tmp.path();
    branches(p);
    fs::write(p.join(".gitignore"), "ignored\ncache/\n").unwrap();
    fs::create_dir(p.join("cache")).unwrap();
    fs::write(p.join("cache/tracked"), "one\n").unwrap();
    fs::write(p.join("cache/other"), "ignored\n").unwrap();
    git(p, &["add", "-f", "cache/tracked"]);
    assert_eq!(
        reg(p).scan().unwrap(),
        DiffStats {
            added: 2,
            removed: 0,
            files_changed: 2
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn linked_worktree_observes_changes_to_its_local_base() {
    let primary = fixture();
    let root = tempfile::tempdir().unwrap();
    let record = linked_registration(primary.path(), &root.path().join("linked test"));
    let linked = record.worktree.clone();
    fs::create_dir(linked.join("nested")).unwrap();
    let mut watcher = Watcher::new();
    let mut updates = watcher.register(record).unwrap();
    assert_eq!(*updates.borrow(), Some(DiffStats::default()));
    let start = std::time::Instant::now();
    fs::write(primary.path().join("same"), "new base\n").unwrap();
    git(primary.path(), &["add", "same"]);
    git(primary.path(), &["commit", "-qm", "next base"]);
    git(primary.path(), &["branch", "-f", "base", "HEAD"]);
    tokio::time::timeout(Duration::from_secs(3), updates.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        *updates.borrow(),
        Some(DiffStats {
            added: 1,
            removed: 1,
            files_changed: 1
        })
    );
    eprintln!(
        "Observed linked worktree diff update after {:?}",
        start.elapsed()
    );
    updates.borrow_and_update();
    fs::write(linked.join("nested/added"), "nested\n").unwrap();
    // The nested edit must arrive via the native watcher, before the 5s fallback.
    tokio::time::timeout(Duration::from_secs(3), updates.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        *updates.borrow(),
        Some(DiffStats {
            added: 2,
            removed: 1,
            files_changed: 2
        })
    );
    watcher.unregister("T-1");
}

#[tokio::test(flavor = "current_thread")]
async fn watcher_initial_burst_last_write_and_failure_retains_snapshot() {
    let primary = fixture();
    let root = tempfile::tempdir().unwrap();
    let p = &root.path().join("watch fixtures");
    let mut watcher = Watcher::new();
    assert_eq!(
        watcher.register(reg(primary.path())).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    let record = linked_registration(primary.path(), p);
    let mut updates = watcher.register(record.clone()).unwrap();
    assert_eq!(
        *watcher.register(record).unwrap().borrow(),
        Some(DiffStats::default())
    );
    assert_eq!(*updates.borrow(), Some(DiffStats::default()));
    for n in 0..8 {
        fs::write(p.join("same"), format!("line {n}\n")).unwrap();
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            updates.changed().await.unwrap();
            if *updates.borrow_and_update()
                == Some(DiffStats {
                    added: 1,
                    removed: 1,
                    files_changed: 1,
                })
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    fs::write(p.join("same"), "base\n").unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            updates.changed().await.unwrap();
            if *updates.borrow_and_update() == Some(DiffStats::default()) {
                break;
            }
        }
    })
    .await
    .unwrap();
    // Invalid base must not publish a false zero.
    git(p, &["branch", "-D", "base"]);
    fs::write(p.join("same"), "broken\n").unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(*updates.borrow(), Some(DiffStats::default()));
    watcher.unregister("T-1");
    assert!(updates.changed().await.is_err());
}

fn linked_registration(primary: &Path, worktree: &Path) -> Registration {
    git(primary, &["branch", "base"]);
    git(
        primary,
        &[
            "worktree",
            "add",
            "-qb",
            "topic",
            worktree.to_str().unwrap(),
            "base",
        ],
    );
    let mut record = reg(worktree);
    record.primary_repo = primary.canonicalize().unwrap();
    record
}

fn install_hook(record: &mut Registration, harness: &str) -> HookConfigGuard {
    let guard = install_for_harness(harness, &record.worktree, &record.ticket_id)
        .unwrap()
        .unwrap();
    record.managed_hook = Some(guard.diff_filter());
    guard
}

fn track_hook(worktree: &Path, relative: &str, config: &str) {
    let path = worktree.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, config).unwrap();
    git(worktree, &["add", relative]);
    git(worktree, &["commit", "-qm", "user hooks"]);
}

fn edit_hook(path: &Path, key: &str, value: &str) {
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    config[key] = serde_json::json!(value);
    fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
}

#[test]
fn codex_preserves_original_empty_hook_containers_after_unrelated_edit() {
    let relative = ".codex/hooks.json";
    for hooks in [serde_json::json!({"Stop": []}), serde_json::json!({})] {
        let tmp = fixture();
        let worktree = tmp.path();
        let mut original = serde_json::json!({"hooks": hooks});
        track_hook(
            worktree,
            relative,
            &serde_json::to_string_pretty(&original).unwrap(),
        );
        branches(worktree);
        let mut record = reg(worktree);
        let guard = install_hook(&mut record, "codex");
        let path = worktree.join(relative);
        edit_hook(&path, "agent", "user edit");
        let expected = DiffStats {
            added: 1,
            removed: 0,
            files_changed: 1,
        };
        assert_eq!(record.scan().unwrap(), expected);
        drop(guard);
        record.managed_hook = None;
        original["agent"] = serde_json::json!("user edit");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            serde_json::to_string_pretty(&original).unwrap()
        );
        assert_eq!(record.scan().unwrap(), expected);
    }
}

#[test]
fn managed_hooks_respect_git_line_ending_normalization() {
    let original = "{\n  \"setting\": \"base\"\n}";
    for (harness, relative) in MANAGED_HOOKS {
        for autocrlf in [true, false] {
            let primary = fixture();
            let checkout = primary.path();
            if autocrlf {
                git(checkout, &["config", "core.autocrlf", "true"]);
            } else {
                fs::write(
                    checkout.join(".gitattributes"),
                    "hooks.json text eol=crlf\n",
                )
                .unwrap();
                git(checkout, &["add", ".gitattributes"]);
            }
            track_hook(checkout, relative, original);
            let root = tempfile::tempdir().unwrap();
            let worktree = root.path().join("crlf");
            let mut record = linked_registration(checkout, &worktree);
            let path = worktree.join(relative);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                original.replace('\n', "\r\n")
            );

            let guard = install_hook(&mut record, harness);
            assert_eq!(record.scan().unwrap(), DiffStats::default());
            edit_hook(&path, "setting", "user edit");
            let expected = DiffStats {
                added: 1,
                removed: 1,
                files_changed: 1,
            };
            assert_eq!(record.scan().unwrap(), expected);
            drop(guard);
            record.managed_hook = None;
            assert_eq!(record.scan().unwrap(), expected);
        }
    }
}

#[test]
fn managed_hooks_respect_git_diff_attribute() {
    for (harness, relative) in MANAGED_HOOKS {
        for (attribute, added, removed) in [("-diff", 0, 0), ("diff", 1, 3)] {
            let tmp = fixture();
            let worktree = tmp.path();
            fs::write(
                worktree.join(".gitattributes"),
                format!("{relative} {attribute}\n"),
            )
            .unwrap();
            git(worktree, &["add", ".gitattributes"]);
            track_hook(worktree, relative, "{\n  \"setting\": \"base\"\n}");
            branches(worktree);
            let mut record = reg(worktree);
            let guard = install_hook(&mut record, harness);
            assert_eq!(record.scan().unwrap(), DiffStats::default());

            let path = worktree.join(relative);
            if attribute == "diff" {
                // Explicit text mode also applies to a user edit containing a NUL byte.
                fs::write(path, b"edited\0\n").unwrap();
            } else {
                edit_hook(&path, "setting", "user edit");
            }
            let live = record.scan().unwrap();
            assert_eq!(
                live,
                DiffStats {
                    added,
                    removed,
                    files_changed: 1
                },
                "{harness} with {attribute}"
            );
            drop(guard);
            record.managed_hook = None;
            assert_eq!(record.scan().unwrap(), live);
        }
    }
}

#[cfg(unix)]
#[test]
fn managed_hooks_respect_git_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    for (harness, relative) in MANAGED_HOOKS {
        let tmp = fixture();
        let worktree = tmp.path();
        track_hook(worktree, relative, "{}");
        branches(worktree);
        let mut record = reg(worktree);
        let _guard = install_hook(&mut record, harness);
        let path = worktree.join(relative);
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(permissions.mode() | 0o100);
        fs::set_permissions(path, permissions).unwrap();

        git(worktree, &["config", "core.filemode", "true"]);
        assert_eq!(
            record.scan().unwrap(),
            DiffStats {
                files_changed: 1,
                ..DiffStats::default()
            }
        );
        git(worktree, &["config", "core.filemode", "false"]);
        assert_eq!(record.scan().unwrap(), DiffStats::default());
    }
}

#[test]
fn managed_hooks_excluded_while_real_changes_counted() {
    for (harness, relative) in MANAGED_HOOKS {
        let tmp = fixture();
        let worktree = tmp.path();
        branches(worktree);
        let mut record = reg(worktree);
        let _guard = install_hook(&mut record, harness);
        assert!(worktree.join(relative).is_file());
        assert_eq!(record.scan().unwrap(), DiffStats::default());

        // Exercise the index-aware fallback for a staged addition in an ignored directory.
        let ignored_dir = relative.split_once('/').unwrap().0;
        fs::write(
            worktree.join(".git/info/exclude"),
            format!(
                "/{ignored_dir}/
"
            ),
        )
        .unwrap();
        git(worktree, &["add", "-f", relative]);

        fs::write(
            worktree.join("real.txt"),
            "one
two
",
        )
        .unwrap();
        assert_eq!(
            record.scan().unwrap(),
            DiffStats {
                added: 2,
                removed: 0,
                files_changed: 1
            }
        );
    }
}

#[test]
fn pre_existing_and_user_edited_hooks_are_not_masked() {
    for (harness, relative) in MANAGED_HOOKS {
        for tracked in [false, true] {
            let tmp = fixture();
            let worktree = tmp.path();
            let path = worktree.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut user_config = if harness == "codex" {
                serde_json::json!({"hooks": {"Stop": []}})
            } else {
                serde_json::json!({"user": {"Stop": []}})
            };
            fs::write(&path, serde_json::to_vec(&user_config).unwrap()).unwrap();
            if tracked {
                git(worktree, &["add", relative]);
                git(worktree, &["commit", "-qm", "user hooks"]);
            }
            branches(worktree);
            let mut record = reg(worktree);
            let before = record.scan().unwrap();
            assert_eq!(
                before,
                if tracked {
                    DiffStats::default()
                } else {
                    DiffStats {
                        added: 1,
                        removed: 0,
                        files_changed: 1,
                    }
                }
            );

            let guard = install_hook(&mut record, harness);
            assert_eq!(record.scan().unwrap(), before);
            let mut config: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            for config in [&mut config, &mut user_config] {
                let hook = serde_json::json!({"type": "command", "command": "user-hook"});
                if harness == "codex" {
                    config["hooks"]["Stop"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({"hooks": [hook]}));
                } else {
                    config["agent"] = serde_json::json!({"Stop": [hook]});
                }
            }
            fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
            let edited = record.scan().unwrap();
            let expected = serde_json::to_string_pretty(&user_config).unwrap();
            assert_eq!(
                edited,
                DiffStats {
                    added: expected.lines().count() as u64,
                    removed: u64::from(tracked),
                    files_changed: 1
                }
            );
            drop(guard);
            record.managed_hook = None;
            assert_eq!(record.scan().unwrap(), edited);
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);

            let guard = install_hook(&mut record, harness);
            let invalid = b"{invalid
";
            fs::write(&path, invalid).unwrap();
            assert_eq!(
                record.scan().unwrap(),
                DiffStats {
                    added: 1,
                    removed: u64::from(tracked),
                    files_changed: 1
                }
            );
            drop(guard);
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
    }
}

#[tokio::test]
async fn live_watcher_ignores_managed_hook_file() {
    for (harness, _) in MANAGED_HOOKS {
        let primary = fixture();
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("watched");
        let mut record = linked_registration(primary.path(), &worktree);
        let _guard = install_hook(&mut record, harness);
        let mut watcher = Watcher::new();
        let mut updates = watcher.register(record).unwrap();
        assert_eq!(*updates.borrow(), Some(DiffStats::default()));

        fs::write(
            worktree.join("same"),
            "user edit
",
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(4), updates.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *updates.borrow(),
            Some(DiffStats {
                added: 1,
                removed: 1,
                files_changed: 1
            })
        );
    }
}

const SESSION_DEADLINE: Duration = Duration::from_secs(10);
const START_EDIT: &str = "start-edit";
const EXIT_WORKER: &str = "exit-worker";

#[test]
#[ignore = "subprocess fixture"]
fn diff_session_worker() {
    let signals = PathBuf::from(std::env::var_os("FLEET_CREATE_PROMPT").expect("fixture signals"));
    let mut args = std::env::args().skip_while(|arg| arg != "--").skip(1);
    let hook_path = args.next().expect("fixture hook path");
    assert!(
        Path::new(&hook_path).is_file(),
        "{hook_path} was not installed"
    );
    if args.next().as_deref() == Some("edit") {
        wait_for_signal(&signals, START_EDIT);
        fs::write("agent_change.txt", "one\ntwo\n").unwrap();
    }
    wait_for_signal(&signals, EXIT_WORKER);
}

fn wait_for_signal(signals: &Path, name: &str) {
    let path = signals.join(name);
    let deadline = Instant::now() + SESSION_DEADLINE * 2;
    while !path.is_file() {
        assert!(Instant::now() < deadline, "missing fixture signal {name}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn configure_session_harness(primary: &Path, harness: &str, relative: &str, edit: bool) {
    let binary = std::env::current_exe().unwrap();
    let binary = serde_json::to_string(binary.to_str().unwrap()).unwrap();
    let args = serde_json::to_string(&[
        "--ignored",
        "--exact",
        "diff_session_worker",
        "--",
        relative,
        if edit { "edit" } else { "clean" },
    ])
    .unwrap();
    fs::create_dir(primary.join(".fleet")).unwrap();
    fs::write(
        primary.join(".fleet/harnesses.toml"),
        format!("[harnesses.{harness}]\nbinary = {binary}\ninteractive_args = {args}\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"),
    )
    .unwrap();
    git(primary, &["add", ".fleet/harnesses.toml"]);
    git(primary, &["commit", "-qm", "fixture harness"]);
}

fn private_session_root() -> TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix("afm100-").tempdir().unwrap()
}

fn session_endpoint(root: &Path) -> OsString {
    #[cfg(unix)]
    {
        root.join("c.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        OsString::from(format!(
            r"\\.\pipe\afm100-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        ))
    }
}

async fn connect_session_events(endpoint: &OsStr) -> BufReader<SessionClient> {
    #[cfg(unix)]
    let client = SessionClient::connect(endpoint).await.unwrap();
    #[cfg(windows)]
    let client = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(endpoint)
        .unwrap();
    let mut events = BufReader::new(client);
    assert!(matches!(
        read_session_event(&mut events).await,
        ServerEvent::ActiveWorktreeCount { count: 0 }
    ));
    assert_eq!(
        read_session_event(&mut events).await,
        ServerEvent::ProjectChanged {
            project: None,
            recent_projects: vec![],
            revision: 0
        },
    );
    events
}

async fn read_session_event(events: &mut BufReader<SessionClient>) -> ServerEvent {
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

struct SessionFixture {
    events: BufReader<SessionClient>,
    ticket: String,
    hook_path: PathBuf,
    session: JoinHandle<io::Result<()>>,
    stop: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
    root: TempDir,
    _primary: TempDir,
}

impl SessionFixture {
    async fn start(harness: &str, relative: &str, edit: bool) -> Self {
        let primary = fixture();
        configure_session_harness(primary.path(), harness, relative, edit);
        let root = private_session_root();
        let endpoint = session_endpoint(root.path());
        let server = IpcServer::bind(&endpoint).unwrap();
        let publisher = server.publisher();
        let viewport = ViewportServer::bind(&endpoint).unwrap();
        let (stop, shutdown) = oneshot::channel();
        let server = tokio::spawn(server.run(async {
            let _ = shutdown.await;
        }));
        let events = connect_session_events(&endpoint).await;

        let admission = TicketSession::provision_and_start(
            &TrustedProject::new(primary.path()).unwrap(),
            CreateSessionParams {
                base: "main",
                harness,
                title: "diff fixture",
                prompt: root.path().to_str().unwrap(),
                mode: CreateTicketMode::Interactive,
                root: Some(root.path()),
                parent_id: None,
                verify_cmd: None,
                goldfish_review: false,
                max_retries: None,
            },
            (viewport.registry(), &publisher, &endpoint),
        )
        .unwrap();
        let (_commands, requests) = mpsc::channel(1);
        let session = tokio::spawn(admission.session.run(
            requests,
            publisher,
            std::future::pending(),
        ));
        Self {
            events,
            ticket: admission.ticket,
            hook_path: admission.worktree.path.join(relative),
            session,
            stop,
            server,
            root,
            _primary: primary,
        }
    }

    async fn assert_diff(&mut self, expected: TicketDiff) {
        let ServerEvent::TicketUpdated { ticket } = read_session_event(&mut self.events).await
        else {
            panic!("expected a diff update for {}", self.ticket);
        };
        assert_eq!(ticket.id, self.ticket);
        assert_eq!(ticket.diff, expected);
    }

    fn signal(&self, name: &str) {
        fs::write(self.root.path().join(name), "").unwrap();
    }

    async fn assert_exited(mut self) {
        assert!(matches!(
            read_session_event(&mut self.events).await,
            ServerEvent::PtyExited { ticket_id, outcome: PtyExitOutcome::Exited { code: 0 } }
                if ticket_id == self.ticket
        ));
        self.session.await.unwrap().unwrap();
        assert!(!self.hook_path.exists());
        self.stop.send(()).unwrap();
        self.server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn ticket_session_live_and_final_exit_scans_exclude_managed_hooks() {
    let clean = TicketDiff {
        added: 0,
        removed: 0,
        files_changed: 0,
    };
    let edited = TicketDiff {
        added: 2,
        removed: 0,
        files_changed: 1,
    };
    for (harness, relative) in MANAGED_HOOKS {
        for edit in [false, true] {
            let mut fixture = SessionFixture::start(harness, relative, edit).await;
            fixture.assert_diff(clean).await;
            let expected = if edit {
                fixture.signal(START_EDIT);
                fixture.assert_diff(edited).await;
                edited
            } else {
                clean
            };
            assert!(fixture.hook_path.is_file());
            fixture.signal(EXIT_WORKER);
            fixture.assert_diff(expected).await;
            fixture.assert_exited().await;
        }
    }
}
