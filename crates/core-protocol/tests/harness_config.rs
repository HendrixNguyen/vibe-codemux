use std::{collections::BTreeMap, ffi::OsStr, fs, path::Path};

use core_protocol::{
    AuthReadiness, HarnessConfigError, default_profiles, detect_harness_availability_with,
    load_harnesses, project_harnesses, resolve_executable_with,
};

fn executable_fixture(path: &Path) {
    fs::write(path, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn executable_lookup_checks_path_and_rejects_invalid_names_and_directories() {
    let temp = tempfile::tempdir().unwrap();
    let path = std::env::join_paths([temp.path()]).unwrap();
    let binary = temp.path().join("test tool.EXE");
    executable_fixture(&binary);
    fs::create_dir(temp.path().join("directory.EXE")).unwrap();

    let resolve = |binary| resolve_executable_with(binary, temp.path(), Some(&path), None);
    assert_eq!(resolve("test tool.EXE"), Some(binary.clone()));
    assert_eq!(
        resolve_executable_with(binary.to_str().unwrap(), temp.path(), None, None),
        Some(binary)
    );
    for name in ["missing", "", "   ", "test\0tool.EXE", "directory.EXE"] {
        assert_eq!(resolve(name), None, "{name:?}");
    }
    for path in [None, Some(OsStr::new(""))] {
        assert_eq!(
            resolve_executable_with("test tool.EXE", temp.path(), path, None),
            None
        );
    }
    // An explicit path never falls back to PATH, even if its basename is installed.
    assert_eq!(resolve("absent/test tool.EXE"), None);
}

#[test]
fn explicit_relative_lookup_uses_only_the_supplied_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("checkout");
    let worktree = temp.path().join("worktree");
    for root in [&checkout, &worktree] {
        fs::create_dir_all(root.join("tools")).unwrap();
        executable_fixture(&root.join("tools/afm101-harness.exe"));
    }
    let binary = "./tools/afm101-harness.exe";
    let path = std::env::join_paths([checkout.join("tools")]).unwrap();
    let lookup = |root| resolve_executable_with(binary, root, Some(&path), None);
    for root in [&checkout, &worktree] {
        let executable = lookup(root).unwrap();
        assert!(executable.is_absolute());
        assert_eq!(executable, root.join("tools/afm101-harness.exe"));
    }
    fs::remove_file(worktree.join(binary)).unwrap();
    assert_eq!(lookup(&worktree), None);
}

#[cfg(unix)]
#[test]
fn unix_lookup_checks_execute_bits_and_follows_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path();
    let executable = path.join("exec");
    executable_fixture(&executable);
    let plain = path.join("plain");
    fs::write(&plain, "").unwrap();
    fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&executable, path.join("link")).unwrap();
    symlink(path.join("missing"), path.join("broken")).unwrap();
    symlink(path, path.join("dirlink")).unwrap();

    assert_eq!(
        resolve_executable_with(executable.to_str().unwrap(), path, None, None),
        Some(executable)
    );
    let env = std::env::join_paths([path]).unwrap();
    for (name, found) in [
        ("link", true),
        ("plain", false),
        ("broken", false),
        ("dirlink", false),
    ] {
        assert_eq!(
            resolve_executable_with(name, path, Some(&env), None),
            found.then(|| path.join(name)),
            "{name}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_lookup_checks_pathext_and_explicit_paths() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = std::env::join_paths([dir]).unwrap();
    for name in [
        "app.exe",
        "script.cmd",
        "script.bat",
        "my.tool.EXE",
        "my.exe",
    ] {
        executable_fixture(&dir.join(name));
    }
    fs::create_dir(dir.join("directory.EXE")).unwrap();

    let pathext = Some(OsStr::new(" .EXE ; cmd ; .bat "));
    let resolve = |name: &str| resolve_executable_with(name, dir, Some(&path), pathext);
    for (name, expected) in [
        ("app.exe", "app.exe"),
        ("script", "script.cmd"),
        ("script.bat", "script.bat"),
        ("my.tool", "my.tool.EXE"),
        (r".\my.tool", "my.tool.EXE"),
    ] {
        assert_eq!(resolve(name), Some(dir.join(expected)));
    }
    let explicit = dir.join("my.tool");
    assert_eq!(
        resolve_executable_with(explicit.to_str().unwrap(), dir, None, pathext),
        Some(dir.join("my.tool.EXE"))
    );
    assert_eq!(resolve(r"absent\app.exe"), None);
    if let Some(std::path::Component::Prefix(prefix)) = dir.components().next()
        && let std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) =
            prefix.kind()
    {
        assert_eq!(
            resolve(&format!("{}:my.tool", char::from(drive))),
            Some(dir.join("my.tool.EXE"))
        );
    }
    assert_eq!(resolve("directory"), None);
    assert_eq!(
        resolve_executable_with("my.tool", dir, Some(&path), Some(OsStr::new(".BAT"))),
        None,
    );
}

#[test]
fn availability_maps_each_profile_id_to_its_binary_status() {
    let temp = tempfile::tempdir().unwrap();
    executable_fixture(&temp.path().join("installed.EXE"));
    let path = std::env::join_paths([temp.path()]).unwrap();
    let mut profiles = default_profiles().remove("codex").unwrap();
    profiles.binary = "missing.EXE".into();
    let mut installed = profiles.clone();
    installed.binary = "installed.EXE".into();
    let profiles = BTreeMap::from([("one".into(), installed), ("two".into(), profiles)]);

    assert_eq!(
        detect_harness_availability_with(&profiles, temp.path(), Some(&path), None),
        BTreeMap::from([("one".into(), true), ("two".into(), false)]),
    );
}

#[test]
fn project_harnesses_set_readiness_from_availability_without_spawning() {
    let temp = tempfile::tempdir().unwrap();
    // This file satisfies lookup but cannot run as an auth probe.
    executable_fixture(&temp.path().join("installed.exe"));
    let mut installed = default_profiles().remove("codex").unwrap();
    installed.binary = "./installed.exe".into();
    let mut missing = installed.clone();
    missing.binary = "./missing.exe".into();
    let profiles = BTreeMap::from([("codex".into(), installed), ("missing".into(), missing)]);
    let harnesses = project_harnesses(&profiles, temp.path());
    assert!(harnesses["codex"].available);
    assert_eq!(harnesses["codex"].auth_readiness, AuthReadiness::Unknown);
    assert!(!harnesses["missing"].available);
    assert_eq!(
        harnesses["missing"].auth_readiness,
        AuthReadiness::NotInstalled
    );
}

#[test]
fn shared_defaults_include_all_five_harnesses() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = default_profiles();
    assert_eq!(
        defaults.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "claude-code",
            "codex",
            "gemini-cli",
            "kilo-code",
            "opencode"
        ]
    );
    assert_eq!(
        load_harnesses(
            &directory.path().join("home"),
            &directory.path().join("repo")
        )
        .unwrap(),
        defaults
    );
}

#[test]
fn shared_loader_applies_overrides_and_reports_file_errors() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let repo = directory.path().join("repo");
    let global = home.join(".agent-fleet/harnesses.toml");
    let project = repo.join(".fleet/harnesses.toml");
    for path in [&global, &project] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    let profile = |binary: &str| {
        format!(
            "[harnesses.codex]\nbinary = '{binary}'\ninteractive_args = []\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n"
        )
    };
    fs::write(&global, profile("global")).unwrap();
    assert_eq!(
        load_harnesses(&home, &repo).unwrap()["codex"].binary,
        "global"
    );
    fs::write(&project, profile("project")).unwrap();
    let merged = load_harnesses(&home, &repo).unwrap();
    assert_eq!(merged["codex"].binary, "project");
    assert_eq!(merged["claude-code"], default_profiles()["claude-code"]);

    fs::write(&project, "[harnesses.codex]\nbinary = ]\n").unwrap();
    assert!(matches!(
        load_harnesses(&home, &repo),
        Err(HarnessConfigError::Toml { path, line: 2, .. }) if path == project
    ));
    fs::write(&project, [0xff]).unwrap();
    assert!(matches!(
        load_harnesses(&home, &repo),
        Err(HarnessConfigError::Read { path, .. }) if path == project
    ));
}
