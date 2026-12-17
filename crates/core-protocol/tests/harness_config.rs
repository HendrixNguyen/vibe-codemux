use std::fs;

use core_protocol::{HarnessConfigError, default_profiles, load_harnesses};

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
