use std::{fs, path::PathBuf};

use daemon::{HarnessConfigError, load_harnesses};
use tempfile::TempDir;

struct ConfigPaths {
    _temp: TempDir,
    home: PathBuf,
    repo: PathBuf,
    global: PathBuf,
    project: PathBuf,
}

impl ConfigPaths {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("user home");
        let repo = temp.path().join("repo");
        let global = home.join(".agent-fleet").join("harnesses.toml");
        let project = repo.join(".fleet").join("harnesses.toml");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::create_dir_all(project.parent().unwrap()).unwrap();
        Self {
            _temp: temp,
            home,
            repo,
            global,
            project,
        }
    }
}

const GLOBAL: &str = r#"
[harnesses.codex]
binary = "codex-global"
interactive_args = ["--global"]
headless_args = ["exec", "{prompt}"]
strengths = ["global"]
cost_tier = "high"
log_parser = "codex-log"
prompt_patterns = ['^Proceed\?$']

[harnesses.local-agent]
binary = "local-agent"
interactive_args = []
headless_args = []
strengths = []
cost_tier = "low"
"#;

const PROJECT: &str = r#"
[harnesses.codex]
binary = "codex-project"
interactive_args = []
headless_args = ["exec", "{prompt}"]
strengths = ["project"]
cost_tier = "medium"

[harnesses.project-agent]
binary = "project-agent"
interactive_args = []
headless_args = []
strengths = []
cost_tier = "low"
"#;

#[test]
fn missing_files_leave_all_five_builtin_profiles() {
    let paths = ConfigPaths::new();
    let profiles = load_harnesses(&paths.home, &paths.repo).unwrap();
    assert_eq!(profiles.len(), 5);
    for (id, binary) in [
        ("claude-code", "claude"),
        ("codex", "codex"),
        ("gemini-cli", "gemini"),
        ("kilo-code", "kilo"),
        ("opencode", "opencode"),
    ] {
        let profile = &profiles[id];
        assert_eq!(profile.binary, binary);
        assert!(profile.headless_args.iter().any(|arg| arg == "{prompt}"));
        assert!(!profile.strengths.is_empty());
    }
}

#[test]
fn project_replaces_whole_same_id_profiles_and_keeps_other_ids() {
    let paths = ConfigPaths::new();
    fs::write(&paths.global, GLOBAL).unwrap();
    let global = load_harnesses(&paths.home, &paths.repo).unwrap();
    assert_eq!(global["codex"].binary, "codex-global");
    assert_eq!(global["codex"].log_parser.as_deref(), Some("codex-log"));
    assert_eq!(
        global["codex"].prompt_patterns.as_deref(),
        Some([r"^Proceed\?$".to_owned()].as_slice())
    );

    fs::write(&paths.project, PROJECT).unwrap();
    let merged = load_harnesses(&paths.home, &paths.repo).unwrap();
    assert_eq!(merged.len(), 7);
    assert_eq!(merged["codex"].binary, "codex-project");
    assert!(merged["codex"].interactive_args.is_empty());
    assert!(merged["codex"].log_parser.is_none());
    assert!(merged["codex"].prompt_patterns.is_none());
    assert_eq!(merged["local-agent"], global["local-agent"]);
    assert_eq!(merged["claude-code"], global["claude-code"]);
    assert_eq!(merged["project-agent"].binary, "project-agent");
}

#[test]
fn project_is_loaded_without_a_global_file() {
    let paths = ConfigPaths::new();
    fs::write(&paths.project, PROJECT).unwrap();
    let profiles = load_harnesses(&paths.home, &paths.repo).unwrap();
    assert_eq!(profiles["codex"].binary, "codex-project");
}

#[test]
fn a_comments_only_file_is_a_no_op() {
    let paths = ConfigPaths::new();
    let defaults = load_harnesses(&paths.home, &paths.repo).unwrap();
    fs::write(&paths.global, "# no global overrides\n").unwrap();
    fs::write(&paths.project, "[harnesses]\n").unwrap();
    assert_eq!(load_harnesses(&paths.home, &paths.repo).unwrap(), defaults);
}

#[test]
fn global_syntax_errors_report_file_and_line_even_with_a_project_override() {
    let paths = ConfigPaths::new();
    fs::write(
        &paths.global,
        "# config é\r\n[harnesses.codex]\r\nbinary = ]\r\n",
    )
    .unwrap();
    fs::write(&paths.project, PROJECT).unwrap();
    let error = load_harnesses(&paths.home, &paths.repo).unwrap_err();
    assert!(
        matches!(&error, HarnessConfigError::Toml { path, line: 3, .. } if path == &paths.global)
    );
    assert!(
        error
            .to_string()
            .starts_with(&format!("{}:3:", paths.global.display()))
    );
}

#[test]
fn invalid_profile_fields_report_the_project_file_and_line() {
    let paths = ConfigPaths::new();
    fs::write(&paths.project, PROJECT.replace("\"medium\"", "\"unknown\"")).unwrap();
    let error = load_harnesses(&paths.home, &paths.repo).unwrap_err();
    assert!(
        matches!(&error, HarnessConfigError::Toml { path, line: 7, .. } if path == &paths.project)
    );
    assert!(
        error
            .to_string()
            .starts_with(&format!("{}:7:", paths.project.display()))
    );
}

#[test]
fn a_path_that_cannot_be_read_is_not_treated_as_missing() {
    let paths = ConfigPaths::new();
    fs::create_dir(&paths.project).unwrap();
    let error = load_harnesses(&paths.home, &paths.repo).unwrap_err();
    assert!(matches!(&error, HarnessConfigError::Read { path, .. } if path == &paths.project));
    assert!(
        error
            .to_string()
            .contains(&paths.project.display().to_string())
    );
}
