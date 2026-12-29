use std::{
    collections::BTreeMap,
    env,
    error::Error,
    ffi::OsStr,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use crate::{AuthReadiness, CostTier, HarnessProfile, ProjectHarness};
use serde::Deserialize;

/// A failure to read or parse a harness configuration file.
#[derive(Debug)]
pub enum HarnessConfigError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Toml {
        path: PathBuf,
        /// One-based line number in the original file.
        line: usize,
        source: Box<toml::de::Error>,
    },
}

impl fmt::Display for HarnessConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Toml { path, line, source } => {
                write!(f, "{}:{line}: {}", path.display(), source.message())
            }
        }
    }
}

impl Error for HarnessConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Toml { source, .. } => Some(source.as_ref()),
        }
    }
}

#[derive(Deserialize)]
struct HarnessConfigFile {
    #[serde(default)]
    harnesses: BTreeMap<String, HarnessProfile>,
}

/// Loads built-in profiles, then global and project overrides, in that order.
///
/// `home_dir` is the user's home and `repo_root` is the repository root. Missing
/// files are optional. An override replaces the entire profile with the same ID.
/// This only loads configuration; it does not check for or launch any binaries.
pub fn load_harnesses(
    home_dir: &Path,
    repo_root: &Path,
) -> Result<BTreeMap<String, HarnessProfile>, HarnessConfigError> {
    load_harnesses_with_reader(home_dir, repo_root, crate::read_optional_config)
}

/// Loads the same profiles and overrides using a caller-supplied reader.
/// A reader returns `None` for an absent override file.
pub fn load_harnesses_with_reader<F>(
    home_dir: &Path,
    repo_root: &Path,
    mut read: F,
) -> Result<BTreeMap<String, HarnessProfile>, HarnessConfigError>
where
    F: FnMut(&Path) -> io::Result<Option<String>>,
{
    let mut profiles = default_profiles();
    for path in [
        home_dir.join(".agent-fleet").join("harnesses.toml"),
        repo_root.join(".fleet").join("harnesses.toml"),
    ] {
        let text = match read(&path) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(source) => return Err(HarnessConfigError::Read { path, source }),
        };
        let config: HarnessConfigFile = toml::from_str(&text).map_err(|source| {
            // TOML spans are byte offsets, so count newlines in the byte prefix.
            let offset = source.span().map_or(0, |span| span.start).min(text.len());
            let line = 1 + text.as_bytes()[..offset]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
            HarnessConfigError::Toml {
                path,
                line,
                source: Box::new(source),
            }
        })?;
        profiles.extend(config.harnesses);
    }
    Ok(profiles)
}

/// Find the absolute path of a regular executable using the supplied environment.
/// Explicit relative paths are anchored to `workspace`. Bare names search PATH,
/// ignoring empty entries; relative PATH entries use the process working directory.
pub fn resolve_executable_with(
    binary: &str,
    workspace: &Path,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if binary.trim().is_empty() || binary.contains('\0') {
        return None;
    }
    let path = Path::new(binary);
    let explicit = binary.contains('/');
    #[cfg(windows)]
    let explicit = explicit
        || binary.contains('\\')
        || matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        );

    #[cfg(windows)]
    let pathext = parse_pathext(pathext_env);
    #[cfg(windows)]
    let check = |candidate: &Path| check_windows_executable(candidate, &pathext);
    #[cfg(unix)]
    let _ = pathext_env;
    #[cfg(unix)]
    let check = |candidate: &Path| {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(candidate)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .then(|| candidate.to_owned())
    };

    if explicit {
        return check(&explicit_executable_path(workspace, path)?);
    }
    env::split_paths(path_env?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| check(&std::path::absolute(dir.join(path)).ok()?))
}

fn explicit_executable_path(workspace: &Path, path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return std::path::absolute(path).ok();
    }
    let workspace = std::path::absolute(workspace).ok()?;
    #[cfg(windows)]
    let path = workspace_relative_path(&workspace, path)?;
    std::path::absolute(workspace.join(path)).ok()
}

#[cfg(windows)]
fn workspace_relative_path<'a>(workspace: &Path, path: &'a Path) -> Option<&'a Path> {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Some(path);
    };
    // Joining C:tool as-is would discard the workspace and use the process's
    // per-drive working directory. Anchor it only when the workspace is on C:.
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    let Some(Component::Prefix(base)) = workspace.components().next() else {
        return None;
    };
    match base.kind() {
        Prefix::Disk(base) | Prefix::VerbatimDisk(base) if base == drive => {
            Some(components.as_path())
        }
        _ => None,
    }
}

/// Find a configured executable using this process's PATH and PATHEXT.
pub fn resolve_executable(binary: &str, workspace: &Path) -> Option<PathBuf> {
    resolve_executable_with(
        binary,
        workspace,
        env::var_os("PATH").as_deref(),
        env::var_os("PATHEXT").as_deref(),
    )
}

/// Check every configured profile using the supplied environment values.
pub fn detect_harness_availability_with(
    profiles: &BTreeMap<String, HarnessProfile>,
    workspace: &Path,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
) -> BTreeMap<String, bool> {
    profiles
        .iter()
        .map(|(id, profile)| {
            let available =
                resolve_executable_with(&profile.binary, workspace, path_env, pathext_env)
                    .is_some();
            (id.clone(), available)
        })
        .collect()
}

/// Check every configured profile using this process's environment.
pub fn detect_harness_availability(
    profiles: &BTreeMap<String, HarnessProfile>,
    workspace: &Path,
) -> BTreeMap<String, bool> {
    detect_harness_availability_with(
        profiles,
        workspace,
        env::var_os("PATH").as_deref(),
        env::var_os("PATHEXT").as_deref(),
    )
}

/// Project configured profiles into the metadata needed by a selection client.
pub fn project_harnesses(
    profiles: &BTreeMap<String, HarnessProfile>,
    workspace: &Path,
) -> BTreeMap<String, ProjectHarness> {
    let availability = detect_harness_availability(profiles, workspace);
    profiles
        .iter()
        .map(|(id, profile)| {
            let available = availability[id];
            let mut harness = ProjectHarness::from(profile);
            harness.available = available;
            if !available {
                harness.auth_readiness = AuthReadiness::NotInstalled;
            }
            (id.clone(), harness)
        })
        .collect()
}

impl From<&HarnessProfile> for ProjectHarness {
    /// Build metadata before executable discovery has established availability.
    fn from(profile: &HarnessProfile) -> Self {
        Self {
            binary: profile.binary.clone(),
            available: false,
            supports_headless: !profile.headless_args.is_empty(),
            auth_readiness: AuthReadiness::Unknown,
            supports_in_app_login: false,
        }
    }
}

#[cfg(any(windows, test))]
fn parse_pathext(pathext_env: Option<&OsStr>) -> Vec<String> {
    let value = pathext_env.unwrap_or_default().to_string_lossy();
    let extensions: Vec<_> = value
        .split(';')
        .map(str::trim_ascii)
        .filter(|extension| !extension.is_empty())
        .map(|extension| {
            if extension.starts_with('.') {
                extension.to_owned()
            } else {
                format!(".{extension}")
            }
        })
        .collect();
    if extensions.is_empty() {
        [".COM", ".EXE", ".BAT", ".CMD"].map(str::to_owned).into()
    } else {
        extensions
    }
}

#[cfg(windows)]
fn check_windows_executable(candidate: &Path, pathext: &[String]) -> Option<PathBuf> {
    let is_file = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.is_file());
    if let Some(ext) = candidate.extension().and_then(OsStr::to_str)
        && pathext
            .iter()
            .any(|allowed| allowed[1..].eq_ignore_ascii_case(ext))
        && is_file(candidate)
    {
        return Some(candidate.to_owned());
    }
    pathext.iter().find_map(|ext| {
        let mut path = candidate.as_os_str().to_os_string();
        path.push(ext);
        let path = PathBuf::from(path);
        is_file(&path).then_some(path)
    })
}

/// Returns the built-in harness profiles before applying any overrides.
pub fn default_profiles() -> BTreeMap<String, HarnessProfile> {
    use CostTier::{High, Low, Medium};

    [
        (
            "claude-code",
            "claude",
            ["-p", "{prompt}"],
            &["architecture", "complex-refactoring", "multi-step-planning"][..],
            High,
            Some("claude-jsonl"),
        ),
        (
            "codex",
            "codex",
            ["exec", "{prompt}"],
            &["fast-implementation", "unit-testing", "isolated-bugfix"][..],
            Medium,
            Some("codex-log"),
        ),
        (
            // Keep the existing profile ID for config compatibility; Google's
            // current Gemini-derived terminal agent is launched as `agy`.
            "gemini-cli",
            "agy",
            ["-p", "{prompt}"],
            &["large-context-reading", "frontend-ui", "documentation"][..],
            Low,
            Some("gemini-json"),
        ),
        (
            "kilo-code",
            "kilo",
            ["run", "{prompt}"],
            &["implementation", "refactoring"][..],
            Medium,
            None,
        ),
        (
            "opencode",
            "opencode",
            ["run", "{prompt}"],
            &["implementation", "code-navigation"][..],
            Medium,
            None,
        ),
    ]
    .into_iter()
    .map(
        |(id, binary, headless_args, strengths, cost_tier, log_parser)| {
            (
                id.into(),
                HarnessProfile {
                    binary: binary.into(),
                    interactive_args: Vec::new(),
                    headless_args: headless_args.into_iter().map(str::to_owned).collect(),
                    strengths: strengths.iter().copied().map(str::to_owned).collect(),
                    cost_tier,
                    log_parser: log_parser.map(str::to_owned),
                    prompt_patterns: None,
                },
            )
        },
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pathext_defaults_when_unset_or_empty() {
        for value in [None, Some(OsStr::new("")), Some(OsStr::new(" ; ; "))] {
            assert_eq!(parse_pathext(value), [".COM", ".EXE", ".BAT", ".CMD"]);
        }
    }

    #[test]
    fn pathext_trims_entries_and_normalizes_missing_dots() {
        assert_eq!(
            parse_pathext(Some(OsStr::new(" .eXe ;; cmd;\t.BAT "))),
            [".eXe", ".cmd", ".BAT"]
        );
    }
}
