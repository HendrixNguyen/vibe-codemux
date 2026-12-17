use std::{
    collections::BTreeMap,
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use crate::{CostTier, HarnessProfile};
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
    let mut profiles = default_profiles();
    for path in [
        home_dir.join(".agent-fleet").join("harnesses.toml"),
        repo_root.join(".fleet").join("harnesses.toml"),
    ] {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) if source.kind() == io::ErrorKind::NotFound => continue,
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
