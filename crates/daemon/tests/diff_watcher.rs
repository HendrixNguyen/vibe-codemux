use daemon::diff_watcher::{DiffStats, Registration, Watcher};
use std::{fs, path::Path, process::Command, time::Duration};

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
    git(primary.path(), &["branch", "base"]);
    let linked = root.path().join("linked test");
    git(
        primary.path(),
        &[
            "worktree",
            "add",
            "-qb",
            "topic",
            linked.to_str().unwrap(),
            "base",
        ],
    );
    fs::create_dir(linked.join("nested")).unwrap();
    let mut watcher = Watcher::new();
    let mut record = reg(&linked);
    record.primary_repo = primary.path().canonicalize().unwrap();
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
    git(primary.path(), &["branch", "base"]);
    let mut watcher = Watcher::new();
    assert_eq!(
        watcher.register(reg(primary.path())).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    git(
        primary.path(),
        &[
            "worktree",
            "add",
            "-qb",
            "topic",
            p.to_str().unwrap(),
            "base",
        ],
    );
    let mut record = reg(p);
    record.primary_repo = primary.path().canonicalize().unwrap();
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
