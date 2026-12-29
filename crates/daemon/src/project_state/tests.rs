use std::fs;

use super::*;
use crate::vendor_profiles;

fn path_string(path: &Path) -> String {
    path.to_str().unwrap().into()
}

fn state(root: &Path) -> ProjectState {
    ProjectState {
        active: None,
        revision: 0,
        recents: RecentProjects::empty(),
        recents_path: root.join("recent-projects.json"),
        auth_probe: AuthProbe::default(),
    }
}

fn write_fixture_harnesses(checkout: &Path, extra: &str) {
    let fleet = checkout.join(".fleet");
    fs::create_dir_all(&fleet).unwrap();
    fs::write(
        fleet.join("harnesses.toml"),
        vendor_profiles::missing_vendor_profiles(&[]) + extra,
    )
    .unwrap();
}

#[test]
fn recents_use_count_and_serialized_byte_bounds() {
    let temp = tempfile::tempdir().unwrap();
    let mut recents = RecentProjects::empty();
    let paths: Vec<_> = (0..11)
        .map(|n| path_string(&temp.path().join(n.to_string())))
        .collect();
    for path in &paths {
        recents = recents.with_selection(path).unwrap();
    }
    assert_eq!(
        recents.projects,
        paths[1..].iter().rev().cloned().collect::<Vec<_>>()
    );
    recents = recents.with_selection(&paths[3]).unwrap();
    assert_eq!(recents.projects[0], paths[3]);
    assert_eq!(
        recents
            .projects
            .iter()
            .filter(|path| *path == &paths[3])
            .count(),
        1
    );

    let long = "é\\".repeat(3000);
    let a = path_string(&temp.path().join(format!("a{long}")));
    let b = path_string(&temp.path().join(format!("b{long}")));
    let recents = recents
        .with_selection(&a)
        .unwrap()
        .with_selection(&b)
        .unwrap();
    assert!(!recents.projects.contains(&a));
    assert_eq!(recents.projects[0], b);
    assert!(serde_json::to_vec(&recents).unwrap().len() <= MAX_RECENTS_BYTES);
    let oversized = path_string(&temp.path().join("é".repeat(MAX_RECENTS_BYTES)));
    assert_eq!(
        recents.with_selection(&oversized),
        Err(RequestError::InvalidRequest)
    );
}

#[test]
fn recent_recovery_is_bounded_sanitized_and_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recent-projects.json");
    assert_eq!(RecentProjects::load(&path), RecentProjects::empty());
    for data in [
        b"{".to_vec(),
        b"{\"version\":2,\"projects\":[]}".to_vec(),
        vec![b' '; MAX_RECENTS_BYTES + 1],
    ] {
        fs::write(&path, &data).unwrap();
        assert_eq!(RecentProjects::load(&path), RecentProjects::empty());
        assert_eq!(fs::read(&path).unwrap(), data);
    }
    let missing = path_string(&temp.path().join("missing"));
    let recents = RecentProjects {
        version: 1,
        projects: vec![
            "relative".into(),
            missing.clone(),
            "bad\nentry".into(),
            missing.clone(),
        ],
    };
    recents.save(&path).unwrap();
    assert_eq!(RecentProjects::load(&path).projects, [missing]);
}

#[test]
fn only_primary_absolute_checkouts_are_valid() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let primary = root.join("project");
    let bare = root.join("bare");
    let repo = Repository::init(&primary).unwrap();
    write_fixture_harnesses(&primary, "");
    Repository::init_bare(&bare).unwrap();
    fs::create_dir(primary.join("subdir")).unwrap();
    let file = root.join("file");
    fs::write(&file, "").unwrap();
    let mut paths = vec![
        String::new(),
        "relative".into(),
        path_string(&primary) + "\0",
        path_string(&primary) + "\n",
    ];
    paths.extend(
        [
            bare,
            file,
            root.to_owned(),
            root.join("missing"),
            primary.join("subdir"),
            primary.join(".git"),
        ]
        .iter()
        .map(|path| path_string(path)),
    );
    #[cfg(unix)]
    {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let broken = root.join("broken-alias");
        symlink(root.join("absent"), &broken).unwrap();
        let non_unicode = root.join(std::ffi::OsStr::from_bytes(b"repo-\xff"));
        Repository::init(&non_unicode).unwrap();
        let alias = root.join("valid-alias");
        symlink(non_unicode, &alias).unwrap();
        paths.extend([path_string(&broken), path_string(&alias)]);
    }
    let state = state(root);
    for path in paths {
        assert!(
            matches!(
                state.clone().prepare_selection(path.clone()),
                Err(RequestError::InvalidRequest)
            ),
            "{path:?}"
        );
    }
    assert!(!state.recents_path.exists());
    assert_eq!(state.revision(), 0);
    assert_eq!(repo.worktrees().unwrap().len(), 0);

    repo.set_head("refs/heads/main").unwrap();
    let tree = repo
        .find_tree(repo.index().unwrap().write_tree().unwrap())
        .unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let id = repo
        .commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
        .unwrap();
    let linked = root.join("linked");
    repo.worktree("linked", &linked, None).unwrap();
    assert!(matches!(
        state.clone().prepare_selection(path_string(&linked)),
        Err(RequestError::InvalidRequest)
    ));
    repo.set_head_detached(id).unwrap();
    let selected = state
        .prepare_selection(path_string(&primary))
        .unwrap()
        .state;
    assert_eq!(
        selected.active().unwrap().info.branch.as_deref(),
        Some(&id.to_string()[..7])
    );
}

#[test]
fn reselecting_an_unborn_checkout_reloads_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("project");
    let repo = Repository::init(&primary).unwrap();
    write_fixture_harnesses(&primary, "");
    repo.set_head("refs/heads/main").unwrap();
    let first = state(temp.path())
        .prepare_selection(path_string(&primary))
        .unwrap()
        .state;
    let binding = first.active().unwrap();
    assert_eq!(binding.info.branch.as_deref(), Some("main"));
    assert_eq!(binding.info.base_branches, ["main"]);
    for id in core_protocol::default_profiles().keys() {
        assert_eq!(
            binding.info.harnesses[id].auth_readiness,
            core_protocol::AuthReadiness::NotInstalled,
            "{id}"
        );
    }
    let config = primary.join(".fleet/config.toml");
    fs::write(
        &config,
        "base_branch = 'release'\nmax_concurrent_workers = 1\n",
    )
    .unwrap();
    let profile = |id: &str, binary: &str| {
        format!(
            "[harnesses.{id}]\nbinary = {}\ninteractive_args = []\nheadless_args = ['{{prompt}}']\nstrengths = []\ncost_tier = 'low'\n",
            serde_json::json!(binary)
        )
    };
    write_fixture_harnesses(&primary, &profile("uninstalled", "./missing-afm102.exe"));
    let next = first
        .clone()
        .prepare_selection(path_string(&primary))
        .unwrap()
        .state;
    let binding = next.active().unwrap();
    assert_eq!(binding.info.base_branches, ["release"]);
    assert_eq!(binding.config.max_concurrent_workers, 1);
    assert_eq!(next.revision(), first.revision() + 1);
    assert_eq!(next.recents.projects, first.recents.projects);
    assert!(!binding.info.harnesses["uninstalled"].available);
    assert!(binding.info.harnesses["uninstalled"].supports_headless);
    let binary = env::current_exe().unwrap();
    write_fixture_harnesses(&primary, &profile("replacement", binary.to_str().unwrap()));
    let replacement = next
        .clone()
        .prepare_selection(path_string(&primary))
        .unwrap()
        .state;
    let profiles = &replacement.active().unwrap().info.harnesses;
    assert!(!profiles.contains_key("uninstalled"));
    assert!(profiles["replacement"].available);
    assert_eq!(replacement.revision(), next.revision() + 1);
    let saved = fs::read(&next.recents_path).unwrap();
    fs::write(config, "[").unwrap();
    assert!(matches!(
        next.clone().prepare_selection(path_string(&primary)),
        Err(RequestError::InvalidRequest)
    ));
    assert_eq!(fs::read(&next.recents_path).unwrap(), saved);

    let invalid_id = "x".repeat(core_protocol::MAX_CONTROL_EVENT_BYTES);
    fs::write(primary.join(".fleet/config.toml"), "").unwrap();
    write_fixture_harnesses(
        &primary,
        &format!(
            "[harnesses.{invalid_id}]\nbinary = 'missing'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        ),
    );
    assert!(matches!(
        next.clone().prepare_selection(path_string(&primary)),
        Err(RequestError::InvalidRequest)
    ));
    assert_eq!(fs::read(&next.recents_path).unwrap(), saved);
}

#[test]
fn failed_serialization_keeps_previous_atomic_json_bytes() {
    struct Unserializable;
    impl Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom(
                "intentional serialization failure",
            ))
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("snapshot.json");
    let bytes = br#"{"version":1,"projects":[]}"#;
    fs::write(&path, bytes).unwrap();
    assert!(write_json_atomic(&path, &Unserializable).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn recent_recovery_rejects_fifo_without_waiting_for_a_writer_and_never_follows_links() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    use std::{os::unix::fs::symlink, sync::mpsc, time::Duration};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recent-projects.json");
    mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
    let fifo = path.clone();
    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = send.send(RecentProjects::load(&fifo));
    });
    assert_eq!(
        receive
            .recv_timeout(Duration::from_secs(3))
            .expect("FIFO load blocked"),
        RecentProjects::empty()
    );
    worker.join().unwrap();

    fs::remove_file(&path).unwrap();
    let target = temp.path().join("target");
    let stored = RecentProjects::empty()
        .with_selection(&path_string(temp.path()))
        .unwrap();
    stored.save(&target).unwrap();
    symlink(&target, &path).unwrap();
    assert_eq!(RecentProjects::load(&path), RecentProjects::empty());
    assert_eq!(RecentProjects::load(&target), stored);
}

#[cfg(unix)]
#[test]
fn failed_atomic_replacement_preserves_existing_document_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recent-projects.json");
    let valid = br#"{"version":1,"projects":[]}"#;
    fs::write(&path, valid).unwrap();
    // The parent still accepts the temporary file, but rename rejects a file
    // destination spelled with a trailing directory separator.
    let directory_spelling = format!("{}/", path.display());
    assert_eq!(Path::new(&directory_spelling).parent(), Some(temp.path()));
    assert!(write_json_atomic(Path::new(&directory_spelling), &RecentProjects::empty()).is_err());
    assert_eq!(fs::read(&path).unwrap(), valid);
}

#[test]
fn configuration_reader_bounds_bytes_and_rejects_invalid_utf8() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("config.toml");
    assert_eq!(read_regular_config_file(&path).unwrap(), None);

    let content = " ".repeat(MAX_CONFIG_FILE_BYTES);
    fs::write(&path, &content).unwrap();
    assert_eq!(
        read_regular_config_file(&path).unwrap().as_deref(),
        Some(content.as_str())
    );

    for invalid in [vec![b' '; MAX_CONFIG_FILE_BYTES + 1], vec![0xff]] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(
            read_regular_config_file(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
