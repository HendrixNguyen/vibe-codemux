use std::{fs, io, path::PathBuf, process::Command, sync::Barrier, thread};

use git2::{BranchType, Oid, Repository, Signature};
use tempfile::TempDir;

use crate::worktree::{Stage, provision, provision_with};

const ID: &str = "T-104";
const SLUG: &str = "isolate";
const BRANCH: &str = "fleet/t-104-isolate";

struct Fixture {
    _temp: TempDir,
    repo: Repository,
    checkout: PathBuf,
    root: PathBuf,
    base: Oid,
    main: Oid,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("primary");
        let root = temp.path().join("worktrees");
        let repo = Repository::init(&checkout).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let base = commit_file(&repo, "configured base");
        repo.branch("release/stable", &repo.find_commit(base).unwrap(), false)
            .unwrap();
        let main = commit_file(&repo, "current HEAD");
        fs::create_dir(checkout.join(".fleet")).unwrap();
        fs::write(
            checkout.join(".fleet/config.toml"),
            "base_branch = 'release/stable'\n",
        )
        .unwrap();
        Self {
            _temp: temp,
            repo,
            checkout,
            root,
            base,
            main,
        }
    }

    fn assert_primary_unchanged(&self) {
        let head = self.repo.head().unwrap();
        assert_eq!(head.name().unwrap(), "refs/heads/main");
        assert_eq!(head.target(), Some(self.main));
        assert_eq!(
            fs::read_to_string(self.checkout.join("file")).unwrap(),
            "current HEAD"
        );
    }

    fn assert_no_branch(&self) {
        assert_eq!(
            self.repo
                .find_branch(BRANCH, BranchType::Local)
                .err()
                .unwrap()
                .code(),
            git2::ErrorCode::NotFound,
        );
    }

    fn metadata(&self) -> PathBuf {
        self.repo.path().join("worktrees").join(ID)
    }
}

fn commit_file(repo: &Repository, contents: &str) -> Oid {
    let mut builder = repo.treebuilder(None).unwrap();
    builder
        .insert("file", repo.blob(contents.as_bytes()).unwrap(), 0o100644)
        .unwrap();
    let tree = repo.find_tree(builder.write().unwrap()).unwrap();
    let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
    let signature = Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let parents: Vec<_> = parent.iter().collect();
    let oid = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            contents,
            &tree,
            &parents,
        )
        .unwrap();
    repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .unwrap();
    oid
}

#[test]
fn creates_a_linked_worktree_from_configured_local_base() {
    let fixture = Fixture::new();
    let result = provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).unwrap();
    assert_eq!(result.branch, BRANCH);
    assert_eq!(result.path.file_name().unwrap(), ID);
    let repo_directory = result.path.parent().unwrap();
    assert_eq!(
        repo_directory.parent().unwrap(),
        fixture.root.canonicalize().unwrap()
    );
    let hash = repo_directory.file_name().unwrap().to_str().unwrap();
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(
        fs::read_to_string(result.path.join("file")).unwrap(),
        "configured base"
    );
    let linked = Repository::open(&result.path).unwrap();
    assert!(linked.is_worktree());
    let head = linked.head().unwrap();
    assert_eq!(head.name().unwrap(), "refs/heads/fleet/t-104-isolate");
    assert_eq!(head.target(), Some(fixture.base));
    let second = provision(
        &fixture.checkout.join("."),
        "T-105",
        SLUG,
        Some(&fixture.root),
    )
    .unwrap();
    assert_eq!(second.path.parent(), Some(repo_directory));
    fixture.assert_primary_unchanged();
}

#[test]
fn native_git_recognizes_and_removes_the_linked_checkout() {
    let fixture = Fixture::new();
    let result = provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).unwrap();
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&fixture.checkout)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(
        run_git(&["worktree", "list", "--porcelain"])
            .contains("branch refs/heads/fleet/t-104-isolate")
    );
    run_git(&["worktree", "remove", result.path.to_str().unwrap()]);
    assert!(!result.path.exists());
    assert!(!fixture.metadata().exists());
    fixture.assert_primary_unchanged();
}

#[test]
fn leaves_an_unborn_primary_head_unchanged() {
    let fixture = Fixture::new();
    fixture
        .repo
        .set_head("refs/heads/fleet/t-104-isolate")
        .unwrap();
    assert!(provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).is_err());
    fixture.assert_no_branch();
    assert!(!fixture.root.exists());
}

#[test]
fn preserves_an_existing_branch() {
    let fixture = Fixture::new();
    fixture
        .repo
        .branch(
            BRANCH,
            &fixture.repo.find_commit(fixture.main).unwrap(),
            false,
        )
        .unwrap();
    assert!(provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).is_err());
    let branch = fixture.repo.find_branch(BRANCH, BranchType::Local).unwrap();
    assert_eq!(branch.get().target(), Some(fixture.main));
    assert!(!fixture.metadata().exists());
    fixture.assert_primary_unchanged();
}

#[test]
fn preserves_an_existing_target_directory() {
    let fixture = Fixture::new();
    let other = provision(&fixture.checkout, "T-105", SLUG, Some(&fixture.root)).unwrap();
    let occupied = other.path.with_file_name(ID);
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("keep"), "existing checkout").unwrap();
    assert!(provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).is_err());
    fixture.assert_no_branch();
    assert!(!fixture.metadata().exists());
    assert_eq!(
        fs::read_to_string(occupied.join("keep")).unwrap(),
        "existing checkout"
    );
}

#[test]
fn preserves_foreign_metadata_even_without_a_valid_worktree() {
    let fixture = Fixture::new();
    let metadata = fixture.metadata();
    fs::create_dir_all(&metadata).unwrap();
    fs::write(metadata.join("keep"), "foreign").unwrap();
    assert!(provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).is_err());
    fixture.assert_no_branch();
    assert_eq!(
        fs::read_to_string(metadata.join("keep")).unwrap(),
        "foreign"
    );
}

#[test]
fn rejects_invalid_components_and_roots_inside_the_checkout() {
    let fixture = Fixture::new();
    for id in [
        "../T-104",
        "T-104/other",
        "T-104\\other",
        "T-104:stream",
        "T-104.",
        "T-foo",
    ] {
        assert!(
            provision(&fixture.checkout, id, SLUG, Some(&fixture.root)).is_err(),
            "{id}"
        );
    }
    for slug in [
        "", "../foo", "one/two", "one\\two", "one.lock", "one@{two", "one\0two",
    ] {
        assert!(
            provision(&fixture.checkout, ID, slug, Some(&fixture.root)).is_err(),
            "{slug}"
        );
    }
    let inside = fixture.checkout.join("would-create").join("nested");
    assert!(provision(&fixture.checkout, ID, SLUG, Some(&inside)).is_err());
    assert!(!fixture.checkout.join("would-create").exists());
    assert!(!fixture.root.exists());
    fixture.assert_no_branch();
}

#[cfg(unix)]
#[test]
fn rejects_an_alias_into_the_checkout() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink(&fixture.checkout, &fixture.root).unwrap();
    assert!(
        provision(
            &fixture.checkout,
            ID,
            SLUG,
            Some(&fixture.root.join("nested"))
        )
        .is_err()
    );
    assert!(!fixture.checkout.join("nested").exists());
    fixture.assert_no_branch();
}

#[test]
fn rejects_missing_or_nonlocal_base() {
    let fixture = Fixture::new();
    fixture
        .repo
        .reference("refs/remotes/origin/stable", fixture.main, false, "fixture")
        .unwrap();
    for base in [
        "origin/stable",
        "@{-1}",
        "release/../main",
        "refs/remotes/origin/stable",
    ] {
        fs::write(
            fixture.checkout.join(".fleet/config.toml"),
            format!("base_branch = '{base}'\n"),
        )
        .unwrap();
        assert!(
            provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).is_err(),
            "{base}"
        );
    }
    fixture.assert_no_branch();
    assert!(!fixture.root.exists());
    fixture.assert_primary_unchanged();
}

#[test]
fn rolls_back_after_branch_and_after_metadata_acquisition() {
    for fail_at in [Stage::Branch, Stage::Metadata] {
        let fixture = Fixture::new();
        let error = provision_with(
            &fixture.checkout,
            ID,
            SLUG,
            Some(&fixture.root),
            |stage, path| {
                if stage != fail_at {
                    return Ok(());
                }
                assert!(fixture.repo.find_branch(BRANCH, BranchType::Local).is_ok());
                if stage == Stage::Metadata {
                    assert!(fixture.metadata().is_dir());
                    assert!(path.exists());
                }
                Err(io::Error::other("fixture failure"))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("fixture failure"));
        assert!(error.cleanup_failures().is_empty());
        fixture.assert_no_branch();
        assert!(!fixture.metadata().exists());
        assert!(
            fs::read_dir(&fixture.root)
                .unwrap()
                .all(|entry| { !entry.unwrap().path().join(ID).exists() })
        );
        fixture.assert_primary_unchanged();
        provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).unwrap();
    }
}

#[test]
fn reports_cleanup_failure_without_losing_the_original_error() {
    let fixture = Fixture::new();
    let error = provision_with(
        &fixture.checkout,
        ID,
        SLUG,
        Some(&fixture.root),
        |stage, _| {
            if stage == Stage::Branch {
                let mut reference = fixture
                    .repo
                    .find_reference("refs/heads/fleet/t-104-isolate")
                    .unwrap();
                reference
                    .set_target(fixture.main, "changed during provision")
                    .unwrap();
                return Err(io::Error::other("fixture failure"));
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("fixture failure"));
    assert_eq!(error.cleanup_failures().len(), 1);
    assert_eq!(
        fixture
            .repo
            .find_branch(BRANCH, BranchType::Local)
            .unwrap()
            .get()
            .target(),
        Some(fixture.main)
    );
}

#[test]
fn concurrent_calls_leave_exactly_one_worktree() {
    let fixture = Fixture::new();
    let barrier = Barrier::new(2);
    thread::scope(|scope| {
        let spawn = || {
            scope.spawn(|| {
                barrier.wait();
                provision(&fixture.checkout, ID, SLUG, Some(&fixture.root))
            })
        };
        let first = spawn();
        let second = spawn();
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let winner = results.into_iter().find_map(Result::ok).unwrap();
        let linked = Repository::open(winner.path).unwrap();
        assert_eq!(linked.head().unwrap().target(), Some(fixture.base));
    });
    fixture.assert_primary_unchanged();
}
