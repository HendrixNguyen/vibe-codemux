use std::{fs, path::Path};

use serde_json::{Value, json};

use super::*;

struct RunningDaemon<'a> {
    endpoint: &'a Endpoint,
    state: &'a Path,
}

impl<'a> RunningDaemon<'a> {
    fn start(endpoint: &'a Endpoint, state: &'a Path) -> Self {
        let home = endpoint._directory.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let output = daemon_command(endpoint, state)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .args(["--run-for", "60"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        Self { endpoint, state }
    }
}

impl Drop for RunningDaemon<'_> {
    fn drop(&mut self) {
        let _ = daemon_command(self.endpoint, self.state)
            .arg("--stop")
            .output();
    }
}

fn seed_project(root: &Path, base: &str, harness: &str, limit: u32) {
    fs::create_dir_all(root.join(".fleet")).unwrap();
    fs::write(
        root.join(".fleet/config.toml"),
        format!("base_branch = '{base}'\nmax_concurrent_workers = {limit}\n"),
    )
    .unwrap();
    let binary = json!(std::env::current_exe().unwrap());
    let args = "['--ignored', '--exact', 'routing_worker_fixture', '--nocapture']";
    let headless = if base == "main" { "[]" } else { args };
    fs::write(root.join(".fleet/harnesses.toml"), format!(
        "[harnesses.{harness}]\nbinary = {binary}\ninteractive_args = {args}\nheadless_args = {headless}\nstrengths = []\ncost_tier = 'low'\n"
    )).unwrap();
    let repo = git2::Repository::init(root).unwrap();
    repo.set_head(&format!("refs/heads/{base}")).unwrap();
    let mut index = repo.index().unwrap();
    index
        .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let id = repo
        .commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();
    repo.branch("other", &repo.find_commit(id).unwrap(), false)
        .unwrap();
}

async fn select_project(endpoint: &Endpoint, path: &Path) -> Value {
    session_request(
        endpoint,
        json!({"protocol_version":1,"request":"select_project","path":path}),
    )
    .await
}

async fn read_project(client: &mut BufReader<Client>) -> Value {
    let event = next_event(client).await;
    assert_eq!(event["event"], "project_changed");
    event
}

fn create(harness: &str, base: &str, key: &str) -> Value {
    json!({
        "protocol_version":1,"request":"create_ticket","title":"project fixture","harness_id":harness,
        "base_branch":base,"prompt":"fixture","client_request_key":key
    })
}

fn at_revision(mut create: Value, revision: &Value) -> Value {
    create["expected_project_revision"] = revision.clone();
    create
}

#[tokio::test]
async fn switching_keeps_live_workers_receipts_and_recents() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let a = root.join("Project Á");
    let b = root.join("Project B");
    seed_project(&a, "main", "alpha", 2);
    seed_project(&b, "release", "beta", 1);
    let harnesses = b.join(".fleet/harnesses.toml");
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(harnesses)
        .unwrap();
    use std::io::Write;
    writeln!(config, "[harnesses.missing]\nbinary = './uninstalled-afm102.exe'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'").unwrap();
    drop(config);
    let guard = RunningDaemon::start(&endpoint, &state);
    let mut early = connect(&endpoint.name).await;
    expect_worktree_count(&mut early, 0).await;
    expect_unselected_project(&mut early).await;

    let a_request = create("alpha", "main", "alpha");
    assert_eq!(
        session_request(&endpoint, a_request.clone()).await["code"],
        "unsupported_request"
    );
    assert_eq!(
        session_request(&endpoint, at_revision(a_request.clone(), &json!(0))).await["code"],
        "invalid_request"
    );
    let ok = json!({"protocol_version":1,"response":"ok"});
    assert_eq!(select_project(&endpoint, &a).await, ok);
    let first = read_project(&mut early).await;
    assert_eq!(first["project"]["name"], "Project Á");
    assert_eq!(first["project"]["branch"], "main");
    assert_eq!(first["project"]["base_branches"], json!(["main"]));
    assert_eq!(first["project"]["harnesses"]["alpha"]["available"], true);
    assert_eq!(
        first["project"]["harnesses"]["alpha"]["supports_headless"],
        false
    );
    assert!(first["revision"].as_u64().unwrap() > 0);

    let request = at_revision(a_request, &first["revision"]);
    let admission = session_request(&endpoint, request.clone()).await;
    assert_eq!(admission["response"], "ok", "{admission}");
    let id = admission["ticket_id"].as_str().unwrap();
    let mut current = connect(&endpoint.name).await;
    expect_worktree_count(&mut current, 1).await;
    assert_eq!(read_project(&mut current).await, first);
    let ticket = next_ticket_event(&mut current).await;
    assert_eq!(ticket["ticket"]["id"], id);

    assert_eq!(select_project(&endpoint, &b).await, ok);
    let second = read_project(&mut current).await;
    assert_eq!(second["project"]["base_branches"], json!(["release"]));
    assert_eq!(
        second["project"]["harnesses"]["missing"]["available"],
        false
    );
    assert!(second["project"]["harnesses"].get("alpha").is_none());
    assert_eq!(second["project"]["harnesses"]["beta"]["available"], true);
    assert_eq!(
        second["project"]["harnesses"]["beta"]["supports_headless"],
        true
    );
    assert_eq!(second["revision"], first["revision"].as_u64().unwrap() + 1);
    assert_eq!(session_request(&endpoint, request.clone()).await, admission);
    assert_eq!(
        session_request(&endpoint, at_revision(request, &second["revision"])).await["code"],
        "invalid_request"
    );
    let stale = at_revision(create("beta", "release", "stale"), &first["revision"]);
    assert_eq!(
        session_request(&endpoint, stale).await["code"],
        "invalid_request"
    );
    let lookup =
        json!({"protocol_version":1,"request":"lookup_create_ticket","client_request_key":"stale"});
    assert_eq!(
        session_request(&endpoint, lookup).await["code"],
        "not_found"
    );

    let b_request = at_revision(create("beta", "release", "beta"), &second["revision"]);
    assert_eq!(
        session_request(&endpoint, b_request.clone()).await["code"],
        "busy"
    );

    let resize =
        json!({"protocol_version":1,"request":"pty_resize","ticket_id":id,"rows":36,"cols":109});
    assert_eq!(session_request(&endpoint, resize).await["response"], "ok");
    let mut display = connect(&viewport_endpoint(&endpoint.name)).await;
    display
        .write_all(format!("{id}\n").as_bytes())
        .await
        .unwrap();
    let input = |bytes: &[u8]| json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":id,"raw_bytes":bytes});
    assert_eq!(
        session_request(&endpoint, input(b"dimensions\r")).await["response"],
        "ok"
    );
    await_frame(&mut display, "worker input after switch", |frame| {
        viewport::contains(frame, "DIMENSIONS-36-109")
    })
    .await;
    let worktree = Path::new(ticket["ticket"]["worktree_path"].as_str().unwrap());
    fs::write(worktree.join("watcher-update"), "after switch\n").unwrap();
    timeout(DEADLINE, async {
        loop {
            if next_ticket_event(&mut current).await["ticket"]["diff"]["added"] == 1 {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        session_request(&endpoint, input(b"quit\r")).await["response"],
        "ok"
    );
    expect_worktree_count(&mut current, 0).await;
    let b_reply = session_request(&endpoint, b_request).await;
    assert_eq!(b_reply["response"], "ok");
    let b_id = b_reply["ticket_id"].as_str().unwrap();
    let repo_b = git2::Repository::open(&b).unwrap();
    assert!(repo_b.find_worktree(b_id).is_ok());
    assert!(
        git2::Repository::open(&a)
            .unwrap()
            .find_worktree(b_id)
            .is_err()
    );

    // Free the only worker slot before setting the limit to zero.
    let quit_b = json!({"protocol_version":1,"request":"pty_input_bytes","ticket_id":b_id,"raw_bytes":b"quit\r"});
    assert_eq!(session_request(&endpoint, quit_b).await["response"], "ok");
    expect_worktree_count(&mut current, 1).await;
    expect_worktree_count(&mut current, 0).await;
    fs::write(
        b.join(".fleet/config.toml"),
        "base_branch = 'release'\nmax_concurrent_workers = 0\n",
    )
    .unwrap();
    assert_eq!(select_project(&endpoint, &b).await, ok);
    let mut zero = connect(&endpoint.name).await;
    expect_worktree_count(&mut zero, 0).await;
    let zero_project = read_project(&mut zero).await;
    assert_eq!(
        zero_project["revision"],
        second["revision"].as_u64().unwrap() + 1
    );
    let disabled = at_revision(
        create("beta", "release", "disabled"),
        &zero_project["revision"],
    );
    assert_eq!(session_request(&endpoint, disabled).await["code"], "busy");
    assert_eq!(repo_b.worktrees().unwrap().len(), 1);

    let alias = root.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&a, &alias).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&alias)
            .arg(&a)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(select_project(&endpoint, &alias).await, ok);
    let mut late = connect(&endpoint.name).await;
    expect_worktree_count(&mut late, 0).await;
    let last = read_project(&mut late).await;
    let recents = json!([a.canonicalize().unwrap(), b.canonicalize().unwrap()]);
    assert_eq!(last["recent_projects"], recents);
    assert_eq!(last["project"], first["project"]);
    assert_eq!(
        last["revision"],
        zero_project["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(state.join("recent-projects.json")).unwrap())
            .unwrap(),
        json!({"version":1,"projects":recents}),
    );

    drop(guard);
    wait_for_daemon_unlock(&state).await;
    let _restarted = RunningDaemon::start(&endpoint, &state);
    let mut replay = connect(&endpoint.name).await;
    expect_worktree_count(&mut replay, 0).await;
    let replayed = read_project(&mut replay).await;
    assert_eq!(replayed["project"], Value::Null);
    assert_eq!(replayed["revision"], 0);
    assert_eq!(replayed["recent_projects"], recents);
    assert_eq!(
        session_request(&endpoint, create("alpha", "main", "fresh")).await["code"],
        "unsupported_request"
    );
}

#[tokio::test]
async fn validation_and_persistence_failure_preserve_the_retained_binding() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let a = root.join("a");
    let b = root.join("b");
    seed_project(&a, "main", "alpha", 2);
    seed_project(&b, "release", "beta", 1);
    let _guard = RunningDaemon::start(&endpoint, &state);
    assert_eq!(select_project(&endpoint, &a).await["response"], "ok");
    let mut early = connect(&endpoint.name).await;
    expect_worktree_count(&mut early, 0).await;
    let first = read_project(&mut early).await;
    assert_eq!(
        select_project(&endpoint, &a.join(".git")).await["code"],
        "invalid_request"
    );

    let saved = state.join("recent-projects.json");
    let committed = fs::read(&saved).unwrap();
    let harnesses = b.join(".fleet/harnesses.toml");
    let valid_harnesses = fs::read(&harnesses).unwrap();
    fs::write(&harnesses, "[harnesses.unclosed").unwrap();
    assert_eq!(
        select_project(&endpoint, &b).await["code"],
        "invalid_request"
    );
    fs::remove_file(&harnesses).unwrap();
    fs::create_dir(&harnesses).unwrap();
    assert_eq!(select_project(&endpoint, &b).await["code"], "session_io");
    fs::remove_dir(&harnesses).unwrap();
    fs::write(&harnesses, valid_harnesses).unwrap();
    assert_eq!(fs::read(&saved).unwrap(), committed);
    let backup = state.join("backup");
    fs::rename(&saved, &backup).unwrap();
    fs::create_dir(&saved).unwrap();
    assert_eq!(select_project(&endpoint, &b).await["code"], "session_io");
    assert!(saved.is_dir());
    fs::remove_dir(&saved).unwrap();
    fs::rename(backup, &saved).unwrap();
    assert_eq!(fs::read(&saved).unwrap(), committed);
    let mut late = connect(&endpoint.name).await;
    expect_worktree_count(&mut late, 0).await;
    assert_eq!(read_project(&mut late).await, first);
    assert_eq!(select_project(&endpoint, &b).await["response"], "ok");
    assert_eq!(
        read_project(&mut early).await["revision"],
        first["revision"].as_u64().unwrap() + 1
    );
}

#[tokio::test]
async fn corrupt_recents_allow_ticket_replay_and_are_repaired_by_selection() {
    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let repo = root.join("project");
    seed_project(&repo, "main", "alpha", 2);
    let daemon = RunningDaemon::start(&endpoint, &state);
    assert_eq!(select_project(&endpoint, &repo).await["response"], "ok");
    let created = session_request(&endpoint, create("alpha", "main", "persist-ticket")).await;
    assert_eq!(created["response"], "ok");
    drop(daemon);
    wait_for_daemon_unlock(&state).await;
    let recents = state.join("recent-projects.json");
    let corrupt = br#"{"version":1,"#;
    fs::write(&recents, corrupt).unwrap();

    let _daemon = RunningDaemon::start(&endpoint, &state);
    let mut events = connect(&endpoint.name).await;
    expect_worktree_count(&mut events, 0).await;
    expect_unselected_project(&mut events).await;
    assert_eq!(
        next_ticket_event(&mut events).await["ticket"]["id"],
        created["ticket_id"]
    );
    assert_eq!(fs::read(&recents).unwrap(), corrupt);
    assert_eq!(select_project(&endpoint, &repo).await["response"], "ok");
    let repaired = read_project(&mut events).await;
    assert_eq!(
        repaired["recent_projects"],
        json!([repo.canonicalize().unwrap()])
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&recents).unwrap()).unwrap(),
        json!({"version":1,"projects":repaired["recent_projects"]}),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_configuration_rejects_selection_without_stalling_the_dispatcher() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    use std::os::unix::fs::symlink;

    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let a = root.join("a");
    let b = root.join("b");
    seed_project(&a, "main", "alpha", 2);
    seed_project(&b, "release", "beta", 1);
    let daemon = RunningDaemon::start(&endpoint, &state);
    assert_eq!(select_project(&endpoint, &a).await["response"], "ok");
    let mut subscriber = connect(&endpoint.name).await;
    expect_worktree_count(&mut subscriber, 0).await;
    let original = read_project(&mut subscriber).await;
    let recents = state.join("recent-projects.json");
    let committed = fs::read(&recents).unwrap();

    for name in ["config.toml", "harnesses.toml"] {
        let config = b.join(".fleet").join(name);
        let regular = root.join(name);
        fs::rename(&config, &regular).unwrap();
        let fifo = root.join("config-fifo");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        for link in [false, true] {
            if link {
                symlink(&fifo, &config).unwrap();
            } else {
                mkfifoat(CWD, &config, Mode::RUSR | Mode::WUSR).unwrap();
            }
            let result = timeout(DEADLINE, select_project(&endpoint, &b))
                .await
                .unwrap_or_else(|_| panic!("selection blocked reading {name}, symlink={link}"));
            assert_eq!(result["code"], "session_io", "{name}, symlink={link}");
            assert_eq!(fs::read(&recents).unwrap(), committed);
            let mut replay = connect(&endpoint.name).await;
            expect_worktree_count(&mut replay, 0).await;
            assert_eq!(read_project(&mut replay).await, original);
            fs::remove_file(&config).unwrap();
        }
        fs::remove_file(&fifo).unwrap();
        symlink(regular, config).unwrap();
    }

    // Both configuration paths now link to regular files.
    assert_eq!(select_project(&endpoint, &b).await["response"], "ok");
    let selected = read_project(&mut subscriber).await;
    assert_eq!(
        selected["revision"],
        original["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(selected["project"]["default_base_branch"], "release");
    assert!(selected["project"]["harnesses"].get("beta").is_some());
    assert_eq!(
        selected["recent_projects"],
        json!([b.canonicalize().unwrap(), a.canonicalize().unwrap()])
    );
    drop(daemon);
    wait_for_daemon_unlock(&state).await;
}

#[tokio::test]
async fn oversized_config_rejects_primary_reread_and_rolls_back_worktree_admission() {
    // This remains valid TOML if read without the byte limit.
    let config = format!("base_branch = 'main'\n#{}", " ".repeat(256 * 1024));
    exercise_admission_config_rejection(|path| fs::write(path, &config).unwrap()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_config_rejects_primary_reread_and_rolls_back_worktree_admission() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    use std::os::unix::fs::symlink;

    let scratch = tempfile::tempdir().unwrap();
    let fifo = scratch.path().join("config-fifo");
    mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
    // Git can carry the symlink into a worktree without opening its target.
    exercise_admission_config_rejection(|path| {
        fs::remove_file(path).unwrap();
        symlink(&fifo, path).unwrap();
    })
    .await;
}

async fn exercise_admission_config_rejection(replace_config: impl FnOnce(&Path)) {
    use std::error::Error;

    use core_protocol::ProjectConfigError;
    use daemon::{admission::TrustedProject, worktree::provision_and_then};

    let endpoint = Endpoint::private();
    let root = endpoint._directory.path();
    let state = root.join("state");
    let worktrees = state.join("worktrees");
    let a = root.join("a");
    let b = root.join("b");
    seed_project(&a, "main", "alpha", 2);
    seed_project(&b, "release", "beta", 1);
    let daemon = RunningDaemon::start(&endpoint, &state);
    assert_eq!(select_project(&endpoint, &a).await["response"], "ok");

    let repo = git2::Repository::open(&a).unwrap();
    let original = repo.head().unwrap().peel_to_commit().unwrap();
    let config_relative = Path::new(".fleet/config.toml");
    let config_path = a.join(config_relative);
    let valid_config = fs::read(&config_path).unwrap();

    // Split the existing preflight and provisioning entry points so the file
    // change between those reads is deterministic.
    let base = TrustedProject::new(&a)
        .unwrap()
        .config()
        .unwrap()
        .base_branch;
    replace_config(&config_path);
    let (send, receive) = oneshot::channel();
    std::thread::spawn({
        let a = a.clone();
        let worktrees = worktrees.clone();
        move || {
            let result = provision_and_then(&a, "T-1", "test", Some(&worktrees), &base, |_| Ok(()));
            let _ = send.send(result);
        }
    });
    let error = timeout(DEADLINE, receive)
        .await
        .expect("primary config reread blocked")
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error.source().and_then(|cause| cause.downcast_ref::<ProjectConfigError>()),
        Some(ProjectConfigError::Read { source, .. }) if source.kind() == io::ErrorKind::InvalidData
    ));
    assert!(error.cleanup_failures().is_empty());
    assert_no_admitted_worktrees(&repo, &worktrees);

    // Keep the invalid config in the provisioned base, while restoring the
    // primary file so that both primary admission reads succeed.
    let mut index = repo.index().unwrap();
    index.add_path(config_relative).unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signer = original.author();
    repo.commit(
        Some("HEAD"),
        &signer,
        &signer,
        "worktree config",
        &tree,
        &[&original],
    )
    .unwrap();
    fs::remove_file(&config_path).unwrap();
    fs::write(&config_path, valid_config).unwrap();

    let rejected = session_request(&endpoint, create("alpha", "main", "invalid-config")).await;
    assert_eq!(rejected["code"], "invalid_request", "{rejected}");
    assert!(worktrees.is_dir(), "admission never reached provisioning");
    assert_no_admitted_worktrees(&repo, &worktrees);
    assert_eq!(select_project(&endpoint, &b).await["response"], "ok");

    drop(daemon);
    wait_for_daemon_unlock(&state).await;
}

fn assert_no_admitted_worktrees(repo: &git2::Repository, managed_root: &Path) {
    assert!(repo.worktrees().unwrap().is_empty());
    let refs = repo.references_glob("refs/heads/fleet/*").unwrap();
    assert_eq!(refs.count(), 0);
    if managed_root.is_dir() {
        for project in fs::read_dir(managed_root).unwrap() {
            assert_eq!(fs::read_dir(project.unwrap().path()).unwrap().count(), 0);
        }
    }
}
