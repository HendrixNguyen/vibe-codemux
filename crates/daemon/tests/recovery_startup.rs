//! Startup must accept an explicit trusted repository without starting a session.

use std::{fs, process::Command};

use daemon::worktree::provision;

#[test]
fn startup_accepts_explicit_trusted_repository() {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let fixture = builder.prefix("afm19-").tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let repository = initialize_repository(&repo);
    let worktrees = fixture.path().join("worktrees");
    let worktree = provision(&repo, "T-19", "startup", Some(&worktrees)).unwrap();
    let second_repo = fixture.path().join("second-repo");
    let _second_repository = initialize_repository(&second_repo);
    let _second_worktree = provision(&second_repo, "T-19", "startup", Some(&worktrees)).unwrap();
    let stale = provision(&repo, "T-20", "missing", Some(&worktrees)).unwrap();
    let moved = fixture.path().join("moved-checkout");
    fs::write(stale.path.join("keep"), "not an orphan").unwrap();
    fs::rename(&stale.path, &moved).unwrap();
    // Recovery must not alter a dirty checkout.
    fs::write(worktree.path.join("uncommitted"), "keep").unwrap();
    let state = fixture.path().join("state");
    #[cfg(unix)]
    let endpoint = fixture.path().join("ipc.sock").into_os_string();
    #[cfg(windows)]
    let endpoint: std::ffi::OsString = format!(
        r"\\.\pipe\afm19-{}-{}",
        std::process::id(),
        fixture.path().file_name().unwrap().to_string_lossy()
    )
    .into();
    for expected in [1, 2] {
        let output = Command::new(env!("CARGO_BIN_EXE_fleet-daemon"))
            .args(["--foreground", "--run-for", "0", "--state-dir"])
            .arg(&state)
            .arg("--ipc-endpoint")
            .arg(&endpoint)
            .arg("--trusted-repo")
            .arg(&repo)
            // The same primary checkout may be repeated or lexically aliased.
            .arg("--trusted-repo")
            .arg(repo.join("."))
            .arg("--trusted-repo")
            .arg(&repo)
            // A distinct primary with the same ticket ID remains independent.
            .arg("--trusted-repo")
            .arg(&second_repo)
            .arg("--trusted-repo")
            .arg(fixture.path().join("missing-primary-a"))
            .arg("--trusted-repo")
            .arg(fixture.path().join("missing-primary-a"))
            .arg("--trusted-repo")
            .arg(fixture.path().join("missing-primary-b"))
            .arg("--worktree-root")
            .arg(&worktrees)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let log = fs::read_to_string(state.join("daemon.log")).unwrap();
        assert_eq!(
            log.matches("event=worktree_recovered ticket=\"T-19\"")
                .count(),
            expected * 2,
            "{log}"
        );
        assert_eq!(
            fs::read_to_string(worktree.path.join("uncommitted")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(moved.join("keep")).unwrap(),
            "not an orphan"
        );
        assert!(repository.path().join("worktrees/T-20").is_dir());
        assert_eq!(log.matches("name=\"T-20\"").count(), expected, "{log}");
        assert_eq!(log.matches("missing-primary-a").count(), expected, "{log}");
        assert_eq!(log.matches("missing-primary-b").count(), expected, "{log}");
    }
}

#[test]
fn missing_and_foreign_metadata_are_reported_without_pruning() {
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let repository = initialize_repository(&repo);
    let root = fixture.path().join("worktrees");
    let valid = provision(&repo, "T-21", "valid", Some(&root)).unwrap();
    let missing = provision(&repo, "T-22", "missing", Some(&root)).unwrap();
    fs::remove_dir_all(&missing.path).unwrap();
    // Native Git for Windows expects the ordinary path, not a verbatim
    // canonical path returned by Fleet provisioning.
    let foreign_checkout = root
        .join(valid.path.parent().unwrap().file_name().unwrap())
        .join("T-23");
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "add", "-b", "foreign-branch"])
        .arg(&foreign_checkout)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    fs::remove_dir_all(&foreign_checkout).unwrap();
    let foreign = repository.path().join("worktrees/T-23");
    fs::write(foreign.join("keep"), "foreign").unwrap();

    for _ in 0..2 {
        let report = daemon::worktree_recovery::discover(&repo, &root).unwrap();
        assert!(
            report
                .worktrees
                .iter()
                .any(|entry| entry.worktree == valid.path)
        );
        for name in ["T-22", "T-23"] {
            let entry = report
                .skipped
                .iter()
                .find(|entry| entry.name == name)
                .unwrap();
            assert!(
                entry.reason.contains("automatic pruning unavailable"),
                "{}",
                entry.reason
            );
            assert!(repository.path().join("worktrees").join(name).is_dir());
        }
        assert_eq!(fs::read_to_string(foreign.join("keep")).unwrap(), "foreign");
        assert!(
            repository
                .find_reference("refs/heads/fleet/t-22-missing")
                .is_ok()
        );
    }
}

#[test]
fn maintenance_quarantines_only_the_selected_unlocked_stale_record() {
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let repository = initialize_repository(&repo);
    let state = fixture.path().join("state");
    let root = fixture.path().join("worktrees");
    let stale = provision(&repo, "T-41", "stale", Some(&root)).unwrap();
    let live = provision(&repo, "T-42", "live", Some(&root)).unwrap();
    let other = provision(&repo, "T-43", "other", Some(&root)).unwrap();
    let admin = repository.path().join("worktrees");
    fs::remove_dir_all(&stale.path).unwrap();
    fs::remove_dir_all(&other.path).unwrap();
    fs::remove_file(admin.join("T-43/fleet-ownership.json")).unwrap();
    let maintenance = |ticket| {
        Command::new(env!("CARGO_BIN_EXE_fleet-daemon"))
            .args(["--quarantine-stale-worktree", ticket, "--trusted-repo"])
            .arg(&repo)
            .arg("--state-dir")
            .arg(&state)
            .arg("--worktree-root")
            .arg(&root)
            .output()
            .unwrap()
    };
    assert!(!maintenance("T-42").status.success());
    assert!(!maintenance("T-43").status.success());
    let lock = admin.join("T-41/locked");
    fs::write(&lock, "keep").unwrap();
    assert!(!maintenance("T-41").status.success());
    fs::remove_file(lock).unwrap();
    let active = daemon::Lifecycle::try_acquire(&state).unwrap().unwrap();
    assert!(!maintenance("T-41").status.success());
    drop(active);

    let output = maintenance("T-41");
    assert!(output.status.success(), "{output:?}");
    assert!(!admin.join("T-41").exists());
    assert!(live.path.is_dir());
    assert!(admin.join("T-43").is_dir());
    assert!(
        repository
            .find_branch(&stale.branch, git2::BranchType::Local)
            .is_ok()
    );
    let backup = fs::read_dir(repository.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("T-41/fleet-ownership.json").is_file())
        .expect("complete admin record is retained");
    fs::rename(backup.join("T-41"), admin.join("T-41")).unwrap();
    assert!(repository.find_worktree("T-41").is_ok());
}

#[test]
fn receipts_bind_original_paths_without_breaking_legacy_discovery() {
    use daemon::worktree_recovery::{SkipKind, discover};
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let repository = initialize_repository(&repo);
    let root = fixture.path().join("worktrees");
    let good = provision(&repo, "T-31", "good", Some(&root)).unwrap();
    let legacy = provision(&repo, "T-32", "legacy", Some(&root)).unwrap();
    let copied = provision(&repo, "T-33", "copied", Some(&root)).unwrap();
    let bad = provision(&repo, "T-34", "bad", Some(&root)).unwrap();
    let version = provision(&repo, "T-35", "version", Some(&root)).unwrap();
    let moved = provision(&repo, "T-36", "moved", Some(&root)).unwrap();
    let receipt = |id: &str| {
        repository
            .path()
            .join("worktrees")
            .join(id)
            .join("fleet-ownership.json")
    };
    fs::remove_file(receipt("T-32")).unwrap();
    fs::copy(receipt("T-31"), receipt("T-33")).unwrap();
    fs::write(receipt("T-34"), b"not json").unwrap();
    let mut future: serde_json::Value =
        serde_json::from_slice(&fs::read(receipt("T-35")).unwrap()).unwrap();
    future["version"] = 2.into();
    fs::write(receipt("T-35"), serde_json::to_vec(&future).unwrap()).unwrap();
    let destination = fixture.path().join("moved");
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "move"])
        .arg(&moved.path)
        .arg(&destination)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(daemon::worktree_recovery::quarantine_stale(&repo, &root, "T-36").is_err());
    for _ in 0..2 {
        let report = discover(&repo, &root).unwrap();
        assert_eq!(report.worktrees.len(), 2);
        assert_eq!(report.worktrees[0].worktree, good.path);
        assert_eq!(report.worktrees[1].worktree, legacy.path);
        for (id, kind) in [
            ("T-33", SkipKind::Foreign),
            ("T-34", SkipKind::Ambiguous),
            ("T-35", SkipKind::Ambiguous),
            ("T-36", SkipKind::Ambiguous),
        ] {
            assert_eq!(
                report.skipped.iter().find(|s| s.name == id).unwrap().kind,
                kind
            );
        }
        for path in [
            &legacy.path,
            &copied.path,
            &bad.path,
            &version.path,
            &destination,
        ] {
            assert!(path.is_dir());
        }
    }
}

fn initialize_repository(repo: &std::path::Path) -> git2::Repository {
    std::fs::create_dir(repo).unwrap();
    let repository = git2::Repository::init(repo).unwrap();
    repository.set_head("refs/heads/main").unwrap();
    {
        let tree = repository
            .find_tree(repository.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let who = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        repository
            .commit(Some("HEAD"), &who, &who, "base", &tree, &[])
            .unwrap();
    }
    repository
}
