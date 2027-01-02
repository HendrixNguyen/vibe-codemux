use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{ProjectConfig, ProjectConfigError};

fn write_config(root: &Path, text: &str) -> PathBuf {
    let dir = root.join(".fleet");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, text).unwrap();
    path
}

#[test]
fn missing_project_config_uses_safe_defaults() {
    let repo = tempfile::tempdir().unwrap();
    let config = ProjectConfig::load(repo.path()).unwrap();
    assert_eq!(config.base_branch, "main");
    assert_eq!(config.max_depth, 1);
    assert_eq!(config.max_concurrent_workers, 5);
    assert_eq!(config.verify_cmd, None);
    assert!(config.junction_paths.is_empty());
}

#[test]
fn partial_project_config_defaults_only_omitted_fields() {
    let repo = tempfile::tempdir().unwrap();
    write_config(
        repo.path(),
        "verify_cmd = 'cargo test --quiet'\nmax_depth = 0\n",
    );
    let config = ProjectConfig::load(repo.path()).unwrap();
    assert_eq!(config.base_branch, "main");
    assert_eq!(config.verify_cmd.as_deref(), Some("cargo test --quiet"));
    assert!(config.junction_paths.is_empty());
    assert_eq!(config.max_depth, 0);
    assert_eq!(config.max_concurrent_workers, 5);
}

#[test]
fn complete_project_config_loads_all_five_fields() {
    let repo = tempfile::tempdir().unwrap();
    write_config(
        repo.path(),
        r#"
base_branch = "release/stable"
verify_cmd = "pnpm test"
junction_paths = ["node_modules", ".venv"]
max_depth = 2
max_concurrent_workers = 3
"#,
    );
    let config = ProjectConfig::load(repo.path()).unwrap();
    assert_eq!(config.base_branch, "release/stable");
    assert_eq!(config.verify_cmd.as_deref(), Some("pnpm test"));
    assert_eq!(
        config.junction_paths,
        [PathBuf::from("node_modules"), PathBuf::from(".venv")]
    );
    assert_eq!(config.max_depth, 2);
    assert_eq!(config.max_concurrent_workers, 3);
}

#[test]
fn invalid_toml_and_misspelled_limits_fail_instead_of_defaulting() {
    for invalid in [
        "max_depth = ]",
        "max_depth = -1",
        "max_concurrent_worker = 10",
    ] {
        let repo = tempfile::tempdir().unwrap();
        let path = write_config(repo.path(), &format!("# config\r\n{invalid}\r\n"));
        let error = ProjectConfig::load(repo.path()).unwrap_err();
        assert!(matches!(&error, ProjectConfigError::Toml { path: actual, .. } if actual == &path));
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("line 2"));
    }
}

#[test]
fn an_unreadable_config_is_not_treated_as_absent() {
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path().join(".fleet").join("config.toml");
    fs::create_dir_all(&path).unwrap();
    let error = ProjectConfig::load(repo.path()).unwrap_err();
    assert!(matches!(&error, ProjectConfigError::Read { path: actual, .. } if actual == &path));
    assert!(error.to_string().contains(&path.display().to_string()));
}

#[test]
fn tc_45_01_verify_timeout_defaults_to_300() {
    let missing = tempfile::tempdir().unwrap();
    let config = ProjectConfig::load(missing.path()).unwrap();
    assert_eq!(config.verify_timeout_secs, 300);

    let partial = tempfile::tempdir().unwrap();
    write_config(partial.path(), "base_branch = 'main'\n");
    let config = ProjectConfig::load(partial.path()).unwrap();
    assert_eq!(config.verify_timeout_secs, 300);
}

#[test]
fn tc_45_02_verify_timeout_explicit_and_backward_compatible() {
    let repo = tempfile::tempdir().unwrap();
    write_config(repo.path(), "verify_timeout_secs = 45\n");
    let config = ProjectConfig::load(repo.path()).unwrap();
    assert_eq!(config.verify_timeout_secs, 45);

    let five_field = tempfile::tempdir().unwrap();
    write_config(
        five_field.path(),
        r#"
base_branch = "release/stable"
verify_cmd = "pnpm test"
junction_paths = ["node_modules", ".venv"]
max_depth = 2
max_concurrent_workers = 3
"#,
    );
    let config = ProjectConfig::load(five_field.path()).unwrap();
    assert_eq!(config.verify_timeout_secs, 300);

    for invalid in [
        "verify_timeout_secs = -1",
        "verify_timeout_secs = \"10\"",
        "verify_timeout_sec = 30",
    ] {
        let bad = tempfile::tempdir().unwrap();
        write_config(bad.path(), &format!("{invalid}\n"));
        assert!(matches!(
            ProjectConfig::load(bad.path()),
            Err(ProjectConfigError::Toml { .. })
        ));
    }
}

#[test]
fn tc_47_10_project_config_goldfish_fields_default_and_reject_typos() {
    let defaults = ProjectConfig::default();
    assert!(!defaults.goldfish_review);
    assert_eq!(defaults.reviewer_harness, None);

    let repo = tempfile::tempdir().unwrap();
    write_config(
        repo.path(),
        "goldfish_review = true\nreviewer_harness = \"codex\"\n",
    );
    let loaded = ProjectConfig::load(repo.path()).unwrap();
    assert!(loaded.goldfish_review);
    assert_eq!(loaded.reviewer_harness.as_deref(), Some("codex"));

    let omitted = tempfile::tempdir().unwrap();
    write_config(omitted.path(), "base_branch = \"main\"\n");
    let loaded_omitted = ProjectConfig::load(omitted.path()).unwrap();
    assert!(!loaded_omitted.goldfish_review);
    assert_eq!(loaded_omitted.reviewer_harness, None);

    for invalid in ["goldfish_reveiw = true", "reviewer_harness = 3"] {
        let bad = tempfile::tempdir().unwrap();
        write_config(bad.path(), invalid);
        assert!(matches!(
            ProjectConfig::load(bad.path()),
            Err(ProjectConfigError::Toml { .. })
        ));
    }
}
