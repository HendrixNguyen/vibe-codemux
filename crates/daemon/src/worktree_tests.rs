use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Barrier,
    thread,
    time::Duration,
};

use core_protocol::{ControlReply, RequestError};
use git2::{BranchType, Oid, Repository, Signature};
use tempfile::TempDir;

use crate::{
    admission::{HarnessUnavailableError, TrustedProject},
    session_dispatch::admission_failure,
    worktree::{
        ProvisionError, Stage, is_transient_remove_error, provision, provision_and_then,
        provision_with, remove_dir_all_retrying,
    },
};

const ID: &str = "T-104";
const SLUG: &str = "isolate";
const BRANCH: &str = "fleet/t-104-isolate";

#[test]
fn remove_dir_all_retrying_succeeds_after_transient_errors() {
    let mut attempts = [
        Err(io::ErrorKind::PermissionDenied.into()),
        Err(io::ErrorKind::DirectoryNotEmpty.into()),
        Ok(()),
    ]
    .into_iter();
    remove_dir_all_retrying(
        || attempts.next().unwrap(),
        is_transient_remove_error,
        &[Duration::ZERO; 2],
    )
    .unwrap();
    assert!(attempts.next().is_none());
}

#[test]
fn remove_dir_all_retrying_treats_not_found_as_success() {
    remove_dir_all_retrying(
        || Err(io::ErrorKind::NotFound.into()),
        |_| panic!("NotFound should bypass retry classification"),
        &[Duration::ZERO],
    )
    .unwrap();
}

#[test]
fn remove_dir_all_retrying_stops_on_non_retryable_error() {
    let mut calls = 0;
    let error = remove_dir_all_retrying(
        || {
            calls += 1;
            Err(io::ErrorKind::InvalidInput.into())
        },
        is_transient_remove_error,
        &[Duration::ZERO],
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn remove_dir_all_retrying_returns_last_error_after_exhaustion() {
    let mut calls = 0;
    let error = remove_dir_all_retrying(
        || {
            calls += 1;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("attempt {calls}"),
            ))
        },
        is_transient_remove_error,
        &[Duration::ZERO; 2],
    )
    .unwrap_err();
    assert_eq!(calls, 3);
    assert_eq!(error.to_string(), "attempt 3");
}

#[test]
fn is_transient_remove_error_matches_expected_kinds_and_os_codes() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::DirectoryNotEmpty,
    ] {
        assert!(is_transient_remove_error(&kind.into()));
    }
    for code in [5, 32, 145] {
        let error = io::Error::from_raw_os_error(code);
        assert!(is_transient_remove_error(&error));
    }
    assert!(!is_transient_remove_error(
        &io::ErrorKind::InvalidInput.into()
    ));
    assert!(!is_transient_remove_error(&io::Error::from_raw_os_error(2)));
}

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
        // Three distinct versions: HEAD, the primary index, and the work file.
        fs::write(checkout.join("file"), "staged").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path("file".as_ref()).unwrap();
        index.write().unwrap();
        fs::write(checkout.join("file"), "unstaged").unwrap();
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

    fn configure_harness_binaries(&mut self, primary: &Path, base: &Path) {
        fs::write(
            self.checkout.join(".fleet/harnesses.toml"),
            harness_config(primary),
        )
        .unwrap();

        let parent = self.repo.find_commit(self.base).unwrap();
        let base_tree = parent.tree().unwrap();
        let mut tree = self.repo.treebuilder(Some(&base_tree)).unwrap();
        let mut fleet = self.repo.treebuilder(None).unwrap();
        fleet
            .insert(
                "harnesses.toml",
                self.repo.blob(harness_config(base).as_bytes()).unwrap(),
                0o100644,
            )
            .unwrap();
        tree.insert(".fleet", fleet.write().unwrap(), 0o040000)
            .unwrap();
        let sig = Signature::now("Fixture", "fixture@example.invalid").unwrap();
        self.base = self
            .repo
            .commit(
                Some("refs/heads/release/stable"),
                &sig,
                &sig,
                "Configure fixture harness",
                &self.repo.find_tree(tree.write().unwrap()).unwrap(),
                &[&parent],
            )
            .unwrap();
    }

    fn assert_primary_unchanged(&self) {
        let head = self.repo.head().unwrap();
        assert_eq!(head.name().unwrap(), "refs/heads/main");
        assert_eq!(head.target(), Some(self.main));
        assert_eq!(
            fs::read_to_string(self.checkout.join("file")).unwrap(),
            "unstaged"
        );
        let mut index = self.repo.index().unwrap();
        index.read(true).unwrap();
        let staged = index.get_path("file".as_ref(), 0).unwrap();
        assert_eq!(self.repo.find_blob(staged.id).unwrap().content(), b"staged");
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

fn harness_config(binary: &Path) -> String {
    let binary = serde_json::json!(binary.to_str().unwrap());
    format!(
        "[harnesses.codex]\nbinary = {binary}\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
    )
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
fn trusted_admission_rolls_back_failed_start_without_touching_existing_state() {
    let mut f = Fixture::new();
    let installed = std::env::current_exe().unwrap();
    f.configure_harness_binaries(&installed, &installed);
    let existing = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap();
    fs::write(existing.path.join("keep"), "existing").unwrap();
    let project = TrustedProject::new(&f.checkout).unwrap();
    let mut attempted = None;
    let result = project.provision_and_start(
        "release/stable",
        "codex",
        "new",
        Some(&f.root),
        |ticket, _, wt, _| {
            assert!(wt.path.join("file").exists());
            attempted = Some((ticket.to_owned(), wt.branch.clone(), wt.path.clone()));
            Err::<(), _>(io::Error::other("injected startup failure").into())
        },
    );
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("injected startup failure")
    );
    let (ticket, branch, path) = attempted.unwrap();
    assert!(!path.exists());
    assert!(!f.repo.path().join("worktrees").join(ticket).exists());
    assert!(f.repo.find_branch(&branch, BranchType::Local).is_err());
    assert_eq!(
        fs::read_to_string(existing.path.join("keep")).unwrap(),
        "existing"
    );
    assert!(f.repo.find_branch(BRANCH, BranchType::Local).is_ok());
    assert!(f.metadata().exists());
    f.assert_primary_unchanged();
}

#[test]
fn trusted_admission_validates_and_retains_success() {
    let mut f = Fixture::new();
    let installed = std::env::current_exe().unwrap();
    f.configure_harness_binaries(&installed, &installed);
    let project = TrustedProject::new(&f.checkout).unwrap();
    for (base, harness) in [("main", "codex"), ("release/stable", "not-a-harness")] {
        let result = project.provision_and_start(
            base,
            harness,
            "new",
            Some(&f.root),
            |_, _, _, _| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                panic!("must not start")
            },
        );
        assert_eq!(
            admission_failure(result.err().unwrap().as_ref()),
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
    }
    let admission = project
        .provision_and_start(
            "release/stable",
            "codex",
            "new",
            Some(&f.root),
            |ticket, harness, wt, resolved| {
                assert!(wt.path.exists());
                assert_eq!(
                    resolved.executable.canonicalize().unwrap(),
                    installed.canonicalize().unwrap()
                );
                Ok((ticket.to_owned(), harness.to_owned()))
            },
        )
        .unwrap();
    assert_eq!(admission.ticket, admission.session.0);
    assert_eq!(admission.session.1, "codex");
    assert!(admission.worktree.path.exists());
    assert!(
        f.repo
            .find_branch(&admission.worktree.branch, BranchType::Local)
            .is_ok()
    );
}

fn reject_before_start(f: &Fixture) -> Box<dyn Error + Send + Sync> {
    TrustedProject::new(&f.checkout)
        .unwrap()
        .provision_and_start::<()>(
            "release/stable",
            "codex",
            "new",
            Some(&f.root),
            |_, _, _, _| panic!("must not start an unavailable harness"),
        )
        .err()
        .expect("admission must reject the harness")
}

#[test]
fn missing_harness_is_rejected_before_provisioning() {
    let mut f = Fixture::new();
    let missing = f._temp.path().join("private").join("missing.exe");
    f.configure_harness_binaries(&missing, &std::env::current_exe().unwrap());

    let error = reject_before_start(&f);
    assert!(error.is::<HarnessUnavailableError>());
    assert_eq!(error.to_string(), "harness 'codex' CLI is unavailable");
    assert_eq!(
        admission_failure(error.as_ref()),
        ControlReply::Error {
            code: RequestError::HarnessUnavailable
        }
    );
    assert!(!f.root.exists());
    assert!(f.repo.worktrees().unwrap().is_empty());
    assert_eq!(f.repo.branches(Some(BranchType::Local)).unwrap().count(), 2);
    f.assert_primary_unchanged();

    fs::write(
        f.checkout.join(".fleet/harnesses.toml"),
        harness_config(Path::new("   ")),
    )
    .unwrap();
    let error = reject_before_start(&f);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        admission_failure(error.as_ref()),
        ControlReply::Error {
            code: RequestError::InvalidRequest
        }
    );
}

#[test]
fn missing_harness_in_base_checkout_rolls_back_only_the_new_worktree() {
    let mut f = Fixture::new();
    let installed = Path::new("./tools/checkout-only.exe");
    let path = f.checkout.join(installed);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    f.configure_harness_binaries(installed, Path::new("./tools/missing-in-base.exe"));
    let existing = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap();
    fs::write(existing.path.join("keep"), "existing").unwrap();

    let error = reject_before_start(&f);
    let provision = error.downcast_ref::<ProvisionError>().unwrap();
    assert!(provision.source().unwrap().is::<HarnessUnavailableError>());
    assert!(provision.cleanup_failures().is_empty());
    assert_eq!(
        admission_failure(error.as_ref()),
        ControlReply::Error {
            code: RequestError::HarnessUnavailable
        }
    );
    let names = f.repo.worktrees().unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(names.get(0).unwrap().unwrap(), ID);
    assert_eq!(f.repo.branches(Some(BranchType::Local)).unwrap().count(), 3);
    assert!(f.repo.find_branch(BRANCH, BranchType::Local).is_ok());
    assert_eq!(
        fs::read_dir(existing.path.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(existing.path.join("keep")).unwrap(),
        "existing"
    );
    f.assert_primary_unchanged();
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

fn other_checkout(f: &Fixture) -> Repository {
    let result = provision(&f.checkout, "T-105", SLUG, Some(&f.root)).unwrap();
    Repository::open(result.path).unwrap()
}

#[test]
fn unborn_head_in_a_linked_checkout_reserves_its_branch() {
    let f = Fixture::new();
    let linked = other_checkout(&f);
    let name = format!("refs/heads/{BRANCH}");
    linked.set_head(&name).unwrap();
    let error = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap_err();
    assert!(error.to_string().contains("selected by checkout"));
    assert_eq!(
        linked.head().err().unwrap().code(),
        git2::ErrorCode::UnbornBranch
    );
    f.assert_no_branch();
}

#[test]
fn case_alias_of_unborn_branch_is_reserved() {
    for linked in [false, true] {
        let f = Fixture::new();
        let owner = if linked {
            other_checkout(&f)
        } else {
            Repository::open(&f.checkout).unwrap()
        };
        owner.set_head("refs/heads/Fleet/T-104-Isolate").unwrap();
        let error = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap_err();
        assert!(error.to_string().contains("selected by checkout"));
        assert_eq!(
            owner.head().err().unwrap().code(),
            git2::ErrorCode::UnbornBranch
        );
        f.assert_no_branch();
    }
}

#[test]
fn rollback_retains_branch_selected_by_a_surviving_checkout() {
    for linked in [false, true] {
        let f = Fixture::new();
        let owner = if linked {
            other_checkout(&f)
        } else {
            Repository::open(&f.checkout).unwrap()
        };
        let name = format!("refs/heads/{BRANCH}");
        let err = provision_with(&f.checkout, ID, SLUG, Some(&f.root), |stage, _| {
            if stage == Stage::Metadata {
                // Model an external checkout with --ignore-other-worktrees.
                owner
                    .reference_symbolic("HEAD", &name, true, "fixture")
                    .unwrap();
                return Err(io::Error::other("fixture failure"));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            std::error::Error::source(&err).unwrap().to_string(),
            "fixture failure"
        );
        assert_eq!(err.cleanup_failures().len(), 1);
        assert!(err.cleanup_failures()[0].contains("selected by checkout"));
        assert_eq!(owner.head().unwrap().target(), Some(f.base));
        assert!(!f.metadata().exists());
    }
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
fn symbolic_base_chains_must_stay_local_and_acyclic() {
    let base = "refs/heads/release/stable";
    let alias = "refs/heads/alias";
    for target in ["refs/heads/main", "refs/remotes/origin/main", base] {
        let f = Fixture::new();
        f.repo
            .reference("refs/remotes/origin/main", f.main, false, "fixture")
            .unwrap();
        f.repo
            .reference_symbolic(alias, target, false, "fixture")
            .unwrap();
        f.repo
            .reference_symbolic(base, alias, true, "fixture")
            .unwrap();
        let result = provision(&f.checkout, ID, SLUG, Some(&f.root));
        if target == "refs/heads/main" {
            assert_eq!(
                Repository::open(result.unwrap().path)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target(),
                Some(f.main)
            );
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("nonlocal or cyclic")
            );
            f.assert_no_branch();
        }
        f.assert_primary_unchanged();
    }
}

#[test]
fn applicable_required_filter_in_base_tree_blocks_checkout() {
    let f = Fixture::new();
    let repo = &f.repo;
    // Only the base has nested attributes. Neither a real driver nor LFS is needed.
    let mut nested = repo.treebuilder(None).unwrap();
    nested
        .insert(
            ".gitattributes",
            repo.blob(b"*.bin filter=fixture-driver\n").unwrap(),
            0o100644,
        )
        .unwrap();
    nested
        .insert("asset.bin", repo.blob(b"pointer").unwrap(), 0o100644)
        .unwrap();
    let mut root = repo.treebuilder(None).unwrap();
    root.insert("assets", nested.write().unwrap(), 0o040000)
        .unwrap();
    let tree = repo.find_tree(root.write().unwrap()).unwrap();
    let sig = Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let commit = repo
        .commit(None, &sig, &sig, "filtered", &tree, &[])
        .unwrap();
    repo.reference("refs/heads/release/stable", commit, true, "fixture")
        .unwrap();
    let mut config = repo.config().unwrap();
    // Keep the witness outside the checkout so rollback cannot erase it.
    let marker = f.root.with_file_name("filter-invoked");
    let quoted = marker
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .replace('\'', "'\\''");
    config
        .set_str(
            "filter.fixture-driver.smudge",
            &format!("echo ran > '{quoted}'; exit 97"),
        )
        .unwrap();
    config
        .set_bool("filter.fixture-driver.required", true)
        .unwrap();
    let error = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported required filter fixture-driver"),
        "{error}"
    );
    assert!(error.cleanup_failures().is_empty());
    f.assert_no_branch();
    assert!(!f.metadata().exists());
    f.assert_primary_unchanged();
    assert!(!marker.exists());
    config.set_bool("filter.unused.required", true).unwrap();
    config
        .set_bool("filter.fixture-driver.required", false)
        .unwrap();
    let result = provision(&f.checkout, ID, SLUG, Some(&f.root)).unwrap();
    assert_eq!(
        fs::read(result.path.join("assets/asset.bin")).unwrap(),
        b"pointer"
    );
    assert!(!marker.exists());
    f.assert_primary_unchanged();
}

#[test]
fn rolls_back_after_branch_and_after_metadata_acquisition() {
    for fail_at in [Stage::Branch, Stage::Metadata, Stage::Receipt] {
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
    let error = provision_and_then::<()>(
        &fixture.checkout,
        ID,
        SLUG,
        Some(&fixture.root),
        "release/stable",
        |worktree| {
            fixture
                .repo
                .find_reference(&format!("refs/heads/{}", worktree.branch))
                .unwrap()
                .set_target(fixture.main, "changed during provision")
                .unwrap();
            Err(HarnessUnavailableError::new("codex").into())
        },
    )
    .unwrap_err();
    assert!(error.source().unwrap().is::<HarnessUnavailableError>());
    assert_eq!(error.cleanup_failures().len(), 1);
    assert_eq!(
        admission_failure(&error),
        ControlReply::Error {
            code: RequestError::AdmissionCleanupFailed
        }
    );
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

#[test]
fn prunable_linked_worktree_allows_provisioning_unless_branch_selected() {
    let fixture = Fixture::new();
    let stale_path = fixture._temp.path().join("stale-detached");
    let stale_wt = fixture
        .repo
        .worktree("stale-detached", &stale_path, None)
        .unwrap();
    let stale_repo = Repository::open_from_worktree(&stale_wt).unwrap();
    stale_repo.set_head_detached(fixture.main).unwrap();
    drop(stale_repo);
    drop(stale_wt);
    fs::remove_dir_all(&stale_path).unwrap();
    assert!(
        fixture
            .repo
            .find_worktree("stale-detached")
            .unwrap()
            .is_prunable(None)
            .unwrap()
    );

    let created = provision(&fixture.checkout, ID, SLUG, Some(&fixture.root)).unwrap();
    assert!(created.path.exists());

    // A prunable linked worktree whose admin HEAD still points at a branch must remain protected.
    let protected_branch = "refs/heads/fleet/t-105-slug";
    let admin_head = fixture
        .repo
        .commondir()
        .join("worktrees")
        .join("stale-detached")
        .join("HEAD");
    fs::write(&admin_head, format!("ref: {protected_branch}\n")).unwrap();
    let err = crate::worktree::ensure_unselected(&fixture.repo, protected_branch).unwrap_err();
    assert!(
        err.to_string().contains("selected by checkout"),
        "unexpected error: {err}"
    );
}
