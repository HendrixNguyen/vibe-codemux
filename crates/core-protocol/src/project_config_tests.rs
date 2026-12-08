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
    assert_eq!(config.retry_max, 0);
    assert_eq!(config.retry_protocol, None);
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
fn retry_settings_require_a_supported_protocol_and_verifier() {
    for invalid in [
        "retry_max = 1",
        "verify_cmd = 'cargo test'\nretry_max = 1",
        "verify_cmd = '  '\nretry_max = 1\nretry_protocol = 'fleet-pty-v1'",
        "verify_cmd = 'cargo test'\nretry_max = 255\nretry_protocol = 'fleet-pty-v1'",
        "verify_cmd = 'cargo test'\nretry_max = 1\nretry_protocol = 'other'",
        "retry_max = -1",
    ] {
        let repo = tempfile::tempdir().unwrap();
        write_config(repo.path(), invalid);
        assert!(ProjectConfig::load(repo.path()).is_err(), "{invalid}");
    }
    let repo = tempfile::tempdir().unwrap();
    write_config(
        repo.path(),
        "verify_cmd = 'cargo test'\nretry_max = 254\nretry_protocol = 'fleet-pty-v1'",
    );
    let config = ProjectConfig::load(repo.path()).unwrap();
    assert_eq!(config.retry_max, 254);
    assert_eq!(
        config.retry_protocol,
        Some(super::RetryProtocol::FleetPtyV1)
    );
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
