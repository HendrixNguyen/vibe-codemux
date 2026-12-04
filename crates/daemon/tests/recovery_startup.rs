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
