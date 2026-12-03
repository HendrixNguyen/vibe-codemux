#![cfg(unix)]

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use core_protocol::ProjectConfig;
use daemon::dependency_reuse::DependencyReuse;
use daemon::pty::{PtyCommand, PtyExitOutcome, PtySession, PtySize};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    source: PathBuf,
    worktree: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let worktree = root.path().join("worktree");
        let target = root.path().join("shared-target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&worktree).unwrap();
        Self {
            root,
            source,
            worktree,
            target,
        }
    }

    fn prepare(&self, paths: &[&str]) -> std::io::Result<DependencyReuse> {
        let config = ProjectConfig {
            junction_paths: paths.iter().map(PathBuf::from).collect(),
            ..ProjectConfig::default()
        };
        DependencyReuse::prepare(&self.source, &self.worktree, &config, &self.target)
    }
}

#[test]
fn rejects_unsafe_paths_and_missing_dependencies_before_creating_any_links() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.source.join("node_modules")).unwrap();
    fs::write(fixture.source.join("file"), "not a directory").unwrap();
    symlink(fixture.root.path(), fixture.source.join("escape")).unwrap();

    for path in [
        "",
        ".",
        "..",
        "a/../node_modules",
        "/tmp",
        ".git",
        ".GIT",
        "nested/.GiT/deps",
        "escape",
        "file",
        "node_modules/",
    ] {
        assert!(fixture.prepare(&["node_modules", path]).is_err(), "{path}");
        assert!(
            fixture
                .worktree
                .join("node_modules")
                .symlink_metadata()
                .is_err()
        );
    }
    assert_eq!(
        fixture
            .prepare(&["node_modules", ".venv"])
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert!(
        fixture
            .worktree
            .join("node_modules")
            .symlink_metadata()
            .is_err()
    );
}

#[test]
fn rejects_resolved_git_metadata_aliases_without_creating_links() {
    let fixture = Fixture::new();
    let git = fixture.source.join(".git");
    fs::create_dir_all(git.join("objects")).unwrap();
    fs::create_dir(fixture.source.join("node_modules")).unwrap();
    symlink(".git", fixture.source.join("admin-alias")).unwrap();
    fs::create_dir(fixture.source.join("nested")).unwrap();
    symlink("../.git", fixture.source.join("nested/admin-alias")).unwrap();
    fs::create_dir(fixture.worktree.join("nested")).unwrap();

    for path in ["admin-alias", "nested/admin-alias", "admin-alias/objects"] {
        assert_eq!(
            fixture.prepare(&["node_modules", path]).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{path}"
        );
        assert!(
            fixture
                .worktree
                .join("node_modules")
                .symlink_metadata()
                .is_err()
        );
        assert!(fixture.worktree.join(path).symlink_metadata().is_err());
    }
    // No writes are performed through an alias to the metadata directory.
    assert!(git.join("objects").is_dir());

    // A regular source alias still resolves inside the source and is reusable.
    symlink("node_modules", fixture.source.join("valid-alias")).unwrap();
    let mut reuse = fixture.prepare(&["valid-alias"]).unwrap();
    assert_eq!(
        fixture.worktree.join("valid-alias").canonicalize().unwrap(),
        fixture.source.join("node_modules").canonicalize().unwrap()
    );
    reuse.cleanup().unwrap();
    assert!(
        fixture
            .worktree
            .join("valid-alias")
            .symlink_metadata()
            .is_err()
    );
}

#[test]
fn rejects_aliases_to_linked_worktree_gitdir_and_common_dir() {
    let fixture = Fixture::new();
    let gitdir = fixture.source.join("admin-private");
    let common = fixture.source.join("admin-common");
    fs::create_dir(&gitdir).unwrap();
    fs::create_dir(&common).unwrap();
    fs::write(fixture.source.join(".git"), "gitdir: admin-private\n").unwrap();
    fs::write(gitdir.join("commondir"), "../admin-common\n").unwrap();
    symlink("admin-private", fixture.source.join("private-alias")).unwrap();
    symlink("admin-common", fixture.source.join("common-alias")).unwrap();
    for path in ["private-alias", "common-alias"] {
        assert_eq!(
            fixture.prepare(&[path]).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert!(fixture.worktree.join(path).symlink_metadata().is_err());
    }
}

#[test]
fn rejects_occupied_destinations_and_symlink_parents() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.source.join("node_modules")).unwrap();
    fs::create_dir_all(fixture.source.join("nested/deps")).unwrap();
    let leaf = fixture.worktree.join("node_modules");
    fs::write(&leaf, "keep").unwrap();
    assert!(fixture.prepare(&["node_modules"]).is_err());
    assert_eq!(fs::read_to_string(&leaf).unwrap(), "keep");
    fs::remove_file(&leaf).unwrap();

    for target in [
        fixture.source.join("node_modules"),
        fixture.root.path().join("missing"),
    ] {
        symlink(&target, &leaf).unwrap();
        assert!(fixture.prepare(&["node_modules"]).is_err());
        assert_eq!(fs::read_link(&leaf).unwrap(), target);
        fs::remove_file(&leaf).unwrap();
    }

    symlink(&fixture.source, fixture.worktree.join("nested")).unwrap();
    assert!(fixture.prepare(&["node_modules", "nested/deps"]).is_err());
    assert!(leaf.symlink_metadata().is_err());
    assert!(fixture.source.join("nested/deps").is_dir());
}

#[test]
fn rejects_invalid_roots_and_shared_targets() {
    let fixture = Fixture::new();
    let config = ProjectConfig::default();
    let alias = fixture.root.path().join("alias");
    symlink(&fixture.worktree, &alias).unwrap();
    for worktree in [
        &fixture.source,
        &alias,
        &fixture.root.path().join("missing"),
    ] {
        assert!(
            DependencyReuse::prepare(&fixture.source, worktree, &config, &fixture.target).is_err()
        );
    }
    for target in [
        Path::new("relative"),
        &fixture.worktree.join("target"),
        &alias.join("target"),
        &fixture.root.path().join("none/../worktree/target"),
    ] {
        assert!(
            DependencyReuse::prepare(&fixture.source, &fixture.worktree, &config, target).is_err()
        );
    }

    // A distinct worktree directory may contain the source repo. The API still
    // must not create a destination inside that repo.
    let nested_source = fixture.worktree.join("repo");
    fs::create_dir_all(nested_source.join("repo/deps")).unwrap();
    let config = ProjectConfig {
        junction_paths: vec!["repo/deps".into()],
        ..config
    };
    assert!(
        DependencyReuse::prepare(&nested_source, &fixture.worktree, &config, &fixture.target)
            .is_err()
    );
    assert!(nested_source.join("deps").symlink_metadata().is_err());
}

#[test]
fn cleanup_preserves_replacements_and_removes_other_owned_links() {
    let fixture = Fixture::new();
    for name in ["node_modules", ".venv", "extra"] {
        fs::create_dir(fixture.source.join(name)).unwrap();
    }
    let mut links = fixture
        .prepare(&["node_modules", ".venv", "extra"])
        .unwrap();
    let replaced = fixture.worktree.join("node_modules");
    let originally_linked = fs::read_link(&replaced).unwrap();
    fs::remove_file(&replaced).unwrap();
    symlink(&originally_linked, &replaced).unwrap();
    fs::remove_file(fixture.worktree.join(".venv")).unwrap();
    fs::write(fixture.worktree.join(".venv"), "keep").unwrap();

    links.cleanup().unwrap();
    links.cleanup().unwrap();
    assert_eq!(fs::read_link(&replaced).unwrap(), originally_linked);
    assert_eq!(
        fs::read_to_string(fixture.worktree.join(".venv")).unwrap(),
        "keep"
    );
    assert!(fixture.worktree.join("extra").symlink_metadata().is_err());
    assert!(fixture.source.join("extra").is_dir());
}

#[test]
fn cleanup_removes_an_owned_dangling_link_through_a_real_nested_parent() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.source.join("nested")).unwrap();
    let actual = fixture.source.join("actual-dependency");
    fs::create_dir(&actual).unwrap();
    symlink("../actual-dependency", fixture.source.join("nested/deps")).unwrap();
    fs::create_dir(fixture.worktree.join("nested")).unwrap();
    let mut links = fixture.prepare(&["nested/deps"]).unwrap();
    let destination = fixture.worktree.join("nested/deps");
    assert_eq!(
        destination.read_link().unwrap(),
        actual.canonicalize().unwrap()
    );

    fs::remove_dir(&actual).unwrap();
    assert!(destination.is_symlink());
    links.cleanup().unwrap();
    assert_eq!(
        destination.symlink_metadata().unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(fixture.worktree.join("nested").is_dir());
    assert!(fixture.source.join("nested/deps").is_symlink());
}

#[test]
fn cleanup_does_not_follow_a_replaced_parent() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.source.join("nested/deps")).unwrap();
    fs::create_dir(fixture.worktree.join("nested")).unwrap();
    let mut links = fixture.prepare(&["nested/deps"]).unwrap();
    fs::rename(
        fixture.worktree.join("nested"),
        fixture.worktree.join("moved"),
    )
    .unwrap();
    let outside = fixture.root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(fixture.source.join("nested/deps"), outside.join("deps")).unwrap();
    symlink(&outside, fixture.worktree.join("nested")).unwrap();

    links.cleanup().unwrap();
    assert!(outside.join("deps").is_symlink());
    assert!(fixture.worktree.join("moved/deps").is_symlink());
}

#[tokio::test]
async fn real_node_pty_worker_runs_tests_and_worktree_removal_preserves_source() {
    let fixture = Fixture::new();
    let dependency = fixture.source.join("node_modules/local-fixture");
    fs::create_dir_all(&dependency).unwrap();
    fs::write(
        dependency.join("index.js"),
        "module.exports = 'local-node-ok';",
    )
    .unwrap();
    fs::write(
        fixture.worktree.join("worker.test.cjs"),
        "require('node:test')('local-node-ok', () => require('node:assert/strict').equal(require('local-fixture'), 'local-node-ok'));",
    )
    .unwrap();
    let mut links = fixture.prepare(&["node_modules"]).unwrap();

    let mut command = PtyCommand::new("node");
    command
        .args(["--test", "worker.test.cjs"])
        .env_remove("NODE_PATH")
        .env_remove("NODE_OPTIONS");
    links.configure_command(&mut command);
    let (sender, mut exits) = tokio::sync::mpsc::unbounded_channel();
    let session = PtySession::spawn("AFM-15-node", command, PtySize::default(), sender).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut output = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let count = session.read(&mut chunk).await.unwrap();
            if count == 0 {
                break;
            }
            output.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(
            exits.recv().await.unwrap().outcome,
            PtyExitOutcome::Exited { code: 0 }
        );
        assert!(String::from_utf8(output).unwrap().contains("local-node-ok"));
    })
    .await
    .unwrap();

    // Worktree deletion itself must also leave the source intact.
    drop(session);
    fs::remove_dir_all(&fixture.worktree).unwrap();
    links.cleanup().unwrap();
    assert!(!fixture.worktree.exists());
    assert!(dependency.join("index.js").is_file());
}

#[test]
fn real_cargo_worker_tests_local_path_dependency_offline_in_shared_target() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.source.join("local-dep/src")).unwrap();
    fs::create_dir(fixture.worktree.join("src")).unwrap();
    fs::write(
        fixture.source.join("local-dep/Cargo.toml"),
        "[package]\nname = 'local-dep'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(
        fixture.source.join("local-dep/src/lib.rs"),
        "pub fn value() -> &'static str { \"local-rust-ok\" }",
    )
    .unwrap();
    fs::write(fixture.worktree.join("Cargo.toml"), "[package]\nname = 'afm15-worker'\nversion = '0.1.0'\nedition = '2021'\n[dependencies]\nlocal-dep = { path = 'local-dep' }\n").unwrap();
    fs::write(
        fixture.worktree.join("src/main.rs"),
        "fn main() {}\n#[test] fn local_dependency() { assert_eq!(local_dep::value(), \"local-rust-ok\"); }",
    )
    .unwrap();
    let mut links = fixture.prepare(&["local-dep"]).unwrap();
    assert!(!fixture.target.exists());

    let mut command = PtyCommand::new(env!("CARGO"));
    command.args(["test", "--offline", "--quiet"]);
    links.configure_command(&mut command);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("1 passed")
    );
    assert!(fixture.target.read_dir().unwrap().next().is_some());
    assert!(!fixture.worktree.join("target").exists());

    links.cleanup().unwrap();
    assert!(
        fixture
            .worktree
            .join("local-dep")
            .symlink_metadata()
            .is_err()
    );
    assert!(fixture.source.join("local-dep/src/lib.rs").is_file());
    assert!(fixture.target.read_dir().unwrap().next().is_some());
}
