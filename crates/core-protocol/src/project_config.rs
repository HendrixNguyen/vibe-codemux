use std::{
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

/// Settings from a project's `.fleet/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub base_branch: String,
    /// No verification command is configured when omitted.
    pub verify_cmd: Option<String>,
    /// Additional verification attempts; zero disables automatic relaunch.
    pub retry_max: u8,
    /// The worker must explicitly support this protocol before it can be relaunched.
    pub retry_protocol: Option<RetryProtocol>,
    /// No dependency paths are linked when omitted.
    pub junction_paths: Vec<PathBuf>,
    pub max_depth: u32,
    pub max_concurrent_workers: u32,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            base_branch: "main".into(),
            verify_cmd: None,
            retry_max: 0,
            retry_protocol: None,
            junction_paths: Vec::new(),
            max_depth: 1,
            max_concurrent_workers: 5,
        }
    }
}

impl ProjectConfig {
    /// Loads settings from the given repository root. A missing file or field
    /// uses the default; a malformed or unreadable file returns an error.
    /// This does not run commands, touch junction targets, or enforce limits.
    pub fn load(repo_root: &Path) -> Result<Self, ProjectConfigError> {
        let path = repo_root.join(".fleet").join("config.toml");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => return Err(ProjectConfigError::Read { path, source }),
        };
        let config: Self = toml::from_str(&text).map_err(|source| ProjectConfigError::Toml {
            path: path.clone(),
            source,
        })?;
        if config.retry_max == u8::MAX {
            return Err(ProjectConfigError::Invalid {
                path,
                message: "retry_max must be at most 254",
            });
        }
        if config.retry_max > 0
            && (config.retry_protocol.is_none()
                || config
                    .verify_cmd
                    .as_ref()
                    .is_none_or(|cmd| cmd.trim().is_empty()))
        {
            return Err(ProjectConfigError::Invalid {
                path,
                message: "retry requires retry_protocol and verify_cmd",
            });
        }
        Ok(config)
    }
}

/// Explicitly supported worker feedback protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RetryProtocol {
    #[serde(rename = "fleet-pty-v1")]
    FleetPtyV1,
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
    Invalid {
        path: PathBuf,
        message: &'static str,
    },
}

impl fmt::Display for ProjectConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Toml { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Invalid { path, message } => write!(f, "{}: {message}", path.display()),
        }
    }
}

impl Error for ProjectConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Toml { source, .. } => Some(source),
            Self::Invalid { .. } => None,
        }
    }
}
