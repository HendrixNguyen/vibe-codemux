use std::{
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

/// Default auto-fix retry budget when neither project config nor ticket specifies one.
pub const DEFAULT_MAX_RETRIES: u32 = 3;

/// Settings from a project's `.fleet/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub base_branch: String,
    /// No verification command is configured when omitted.
    pub verify_cmd: Option<String>,
    /// No dependency paths are linked when omitted.
    pub junction_paths: Vec<PathBuf>,
    pub max_depth: u32,
    pub max_concurrent_workers: u32,
    /// Seconds before `verify_cmd` and its subtree are killed. The daemon rejects 0.
    pub verify_timeout_secs: u64,
    /// Run a zero-context Goldfish reviewer after `verify_cmd` passes.
    pub goldfish_review: bool,
    /// Optional explicit reviewer harness override (defaults to a different ready harness).
    pub reviewer_harness: Option<String>,
    /// Auto-fix retry budget (`0` disables auto-fix; `None` uses [`DEFAULT_MAX_RETRIES`]).
    pub max_retries: Option<u32>,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            base_branch: "main".into(),
            verify_cmd: None,
            junction_paths: Vec::new(),
            max_depth: 1,
            max_concurrent_workers: 5,
            verify_timeout_secs: 300,
            goldfish_review: false,
            reviewer_harness: None,
            max_retries: None,
        }
    }
}

impl ProjectConfig {
    /// Returns the configured auto-fix retry budget or [`DEFAULT_MAX_RETRIES`].
    pub fn effective_max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(DEFAULT_MAX_RETRIES)
    }

    /// Loads settings from the given repository root. A missing file or field
    /// uses the default; a malformed or unreadable file returns an error.
    /// This does not run commands, touch junction targets, or enforce limits.
    pub fn load(repo_root: &Path) -> Result<Self, ProjectConfigError> {
        Self::load_with_reader(repo_root, crate::read_optional_config)
    }

    /// Loads settings using a caller-supplied reader. `None` uses the defaults.
    pub fn load_with_reader<F>(repo_root: &Path, read: F) -> Result<Self, ProjectConfigError>
    where
        F: FnOnce(&Path) -> io::Result<Option<String>>,
    {
        let path = repo_root.join(".fleet").join("config.toml");
        let text = match read(&path) {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(Self::default()),
            Err(source) => return Err(ProjectConfigError::Read { path, source }),
        };
        toml::from_str(&text).map_err(|source| ProjectConfigError::Toml { path, source })
    }
}

/// Failure to read or parse a project's configuration file.
#[derive(Debug)]
pub enum ProjectConfigError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Toml {
        path: PathBuf,
        source: toml::de::Error,
    },
}

impl fmt::Display for ProjectConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Toml { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl Error for ProjectConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Toml { source, .. } => Some(source),
        }
    }
}
