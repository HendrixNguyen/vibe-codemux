use std::{
    error::Error,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::Deserialize;

pub const LAYOUT_CONFIG_FILE_NAME: &str = "layout.toml";

pub const DEFAULT_TWO_PANE_LEFT_RATIO: f64 = 0.30;
pub const MIN_TWO_PANE_LEFT_RATIO: f64 = 0.15;
pub const MAX_TWO_PANE_LEFT_RATIO: f64 = 0.85;

pub const DEFAULT_THREE_PANE_LEFT_RATIO: f64 = 0.25;
pub const DEFAULT_THREE_PANE_RIGHT_RATIO: f64 = 0.25;
pub const MIN_THREE_PANE_LEFT_RATIO: f64 = 0.15;
pub const MIN_THREE_PANE_CENTER_RATIO: f64 = 0.25;
pub const MIN_THREE_PANE_RIGHT_RATIO: f64 = 0.15;

pub const DEFAULT_DRAWER_TERMINAL_RATIO: f64 = 0.55;
pub const MIN_DRAWER_TERMINAL_RATIO: f64 = 0.15;
pub const MAX_DRAWER_TERMINAL_RATIO: f64 = 0.85;

const RATIO_SCALE: f64 = 10_000.0;
const MAX_THREE_PANE_SIDE_SUM: f64 = 1.0 - MIN_THREE_PANE_CENTER_RATIO;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn round4(value: f64) -> f64 {
    (value * RATIO_SCALE).round() / RATIO_SCALE
}

fn floor4(value: f64) -> f64 {
    (value * RATIO_SCALE).floor() / RATIO_SCALE
}

fn finite_or_default(value: f64, default: f64) -> f64 {
    if value.is_finite() { value } else { default }
}

fn format_ratio_toml(value: f64) -> String {
    let rounded = round4(value);
    let formatted = format!("{rounded:.4}");
    let trimmed = formatted.trim_end_matches('0');
    if trimmed.ends_with('.') {
        format!("{trimmed}0")
    } else {
        trimmed.to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkspaceLayoutConfig {
    pub two_pane_left_ratio: f64,
    pub three_pane_left_ratio: f64,
    pub three_pane_right_ratio: f64,
}

impl Default for WorkspaceLayoutConfig {
    fn default() -> Self {
        Self {
            two_pane_left_ratio: DEFAULT_TWO_PANE_LEFT_RATIO,
            three_pane_left_ratio: DEFAULT_THREE_PANE_LEFT_RATIO,
            three_pane_right_ratio: DEFAULT_THREE_PANE_RIGHT_RATIO,
        }
    }
}

impl WorkspaceLayoutConfig {
    pub fn clamped(self) -> Self {
        let two_pane_left_ratio = round4(
            finite_or_default(self.two_pane_left_ratio, DEFAULT_TWO_PANE_LEFT_RATIO)
                .clamp(MIN_TWO_PANE_LEFT_RATIO, MAX_TWO_PANE_LEFT_RATIO),
        );

        let max_left = MAX_THREE_PANE_SIDE_SUM - MIN_THREE_PANE_RIGHT_RATIO;
        let max_right = MAX_THREE_PANE_SIDE_SUM - MIN_THREE_PANE_LEFT_RATIO;
        let mut left = finite_or_default(self.three_pane_left_ratio, DEFAULT_THREE_PANE_LEFT_RATIO)
            .clamp(MIN_THREE_PANE_LEFT_RATIO, max_left);
        let mut right =
            finite_or_default(self.three_pane_right_ratio, DEFAULT_THREE_PANE_RIGHT_RATIO)
                .clamp(MIN_THREE_PANE_RIGHT_RATIO, max_right);

        if left + right > MAX_THREE_PANE_SIDE_SUM {
            let budget =
                MAX_THREE_PANE_SIDE_SUM - MIN_THREE_PANE_LEFT_RATIO - MIN_THREE_PANE_RIGHT_RATIO;
            let excess_left = (left - MIN_THREE_PANE_LEFT_RATIO).max(0.0);
            let excess_right = (right - MIN_THREE_PANE_RIGHT_RATIO).max(0.0);
            let excess_sum = excess_left + excess_right;
            if excess_sum > 0.0 {
                let scale = budget / excess_sum;
                left = MIN_THREE_PANE_LEFT_RATIO + excess_left * scale;
                right = MIN_THREE_PANE_RIGHT_RATIO + excess_right * scale;
            }
        }

        let left = round4(left.clamp(MIN_THREE_PANE_LEFT_RATIO, max_left));
        let mut right = round4(right.clamp(MIN_THREE_PANE_RIGHT_RATIO, max_right));
        if left + right > MAX_THREE_PANE_SIDE_SUM {
            right = floor4(MAX_THREE_PANE_SIDE_SUM - left).max(MIN_THREE_PANE_RIGHT_RATIO);
        }

        Self {
            two_pane_left_ratio,
            three_pane_left_ratio: left,
            three_pane_right_ratio: right,
        }
    }

    pub fn two_pane_ratios(self) -> (f64, f64) {
        let clamped = self.clamped();
        (
            clamped.two_pane_left_ratio,
            round4(1.0 - clamped.two_pane_left_ratio),
        )
    }

    pub fn three_pane_ratios(self) -> (f64, f64, f64) {
        let clamped = self.clamped();
        let center = round4(1.0 - clamped.three_pane_left_ratio - clamped.three_pane_right_ratio);
        (
            clamped.three_pane_left_ratio,
            center,
            clamped.three_pane_right_ratio,
        )
    }

    pub fn set_two_pane_left(&mut self, ratio: f64) {
        self.two_pane_left_ratio = round4(
            finite_or_default(ratio, DEFAULT_TWO_PANE_LEFT_RATIO)
                .clamp(MIN_TWO_PANE_LEFT_RATIO, MAX_TWO_PANE_LEFT_RATIO),
        );
    }

    pub fn set_three_pane_left(&mut self, ratio: f64) {
        let clamped = self.clamped();
        let max_left = (MAX_THREE_PANE_SIDE_SUM - clamped.three_pane_right_ratio)
            .max(MIN_THREE_PANE_LEFT_RATIO);
        self.three_pane_right_ratio = clamped.three_pane_right_ratio;
        self.three_pane_left_ratio = round4(
            finite_or_default(ratio, DEFAULT_THREE_PANE_LEFT_RATIO)
                .clamp(MIN_THREE_PANE_LEFT_RATIO, max_left),
        );
        if self.three_pane_left_ratio + self.three_pane_right_ratio > MAX_THREE_PANE_SIDE_SUM {
            self.three_pane_left_ratio =
                floor4(MAX_THREE_PANE_SIDE_SUM - self.three_pane_right_ratio)
                    .max(MIN_THREE_PANE_LEFT_RATIO);
        }
    }

    pub fn set_three_pane_right(&mut self, ratio: f64) {
        let clamped = self.clamped();
        let max_right = (MAX_THREE_PANE_SIDE_SUM - clamped.three_pane_left_ratio)
            .max(MIN_THREE_PANE_RIGHT_RATIO);
        self.three_pane_left_ratio = clamped.three_pane_left_ratio;
        self.three_pane_right_ratio = round4(
            finite_or_default(ratio, DEFAULT_THREE_PANE_RIGHT_RATIO)
                .clamp(MIN_THREE_PANE_RIGHT_RATIO, max_right),
        );
        if self.three_pane_left_ratio + self.three_pane_right_ratio > MAX_THREE_PANE_SIDE_SUM {
            self.three_pane_right_ratio =
                floor4(MAX_THREE_PANE_SIDE_SUM - self.three_pane_left_ratio)
                    .max(MIN_THREE_PANE_RIGHT_RATIO);
        }
    }

    pub fn reset_two_pane(&mut self) {
        self.two_pane_left_ratio = DEFAULT_TWO_PANE_LEFT_RATIO;
    }

    pub fn reset_three_pane(&mut self) {
        self.three_pane_left_ratio = DEFAULT_THREE_PANE_LEFT_RATIO;
        self.three_pane_right_ratio = DEFAULT_THREE_PANE_RIGHT_RATIO;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawerLayoutConfig {
    pub terminal_ratio: f64,
}

impl Default for DrawerLayoutConfig {
    fn default() -> Self {
        Self {
            terminal_ratio: DEFAULT_DRAWER_TERMINAL_RATIO,
        }
    }
}

impl DrawerLayoutConfig {
    pub fn clamped(self) -> Self {
        Self {
            terminal_ratio: round4(
                finite_or_default(self.terminal_ratio, DEFAULT_DRAWER_TERMINAL_RATIO)
                    .clamp(MIN_DRAWER_TERMINAL_RATIO, MAX_DRAWER_TERMINAL_RATIO),
            ),
        }
    }

    pub fn ratios(self) -> (f64, f64) {
        let clamped = self.clamped();
        (clamped.terminal_ratio, round4(1.0 - clamped.terminal_ratio))
    }

    pub fn set_terminal_ratio(&mut self, ratio: f64) {
        self.terminal_ratio = round4(
            finite_or_default(ratio, DEFAULT_DRAWER_TERMINAL_RATIO)
                .clamp(MIN_DRAWER_TERMINAL_RATIO, MAX_DRAWER_TERMINAL_RATIO),
        );
    }

    pub fn reset(&mut self) {
        self.terminal_ratio = DEFAULT_DRAWER_TERMINAL_RATIO;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayoutConfig {
    pub workspace: WorkspaceLayoutConfig,
    pub drawer: DrawerLayoutConfig,
}

impl LayoutConfig {
    pub fn clamped(self) -> Self {
        Self {
            workspace: self.workspace.clamped(),
            drawer: self.drawer.clamped(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutConfigLoadResult {
    pub config: LayoutConfig,
    pub warning: Option<String>,
}

#[derive(Debug)]
pub enum LayoutConfigError {
    Read(io::Error),
    Write(io::Error),
    Toml {
        line: usize,
        source: Box<toml::de::Error>,
    },
    NonFiniteRatio {
        field: &'static str,
    },
}

impl fmt::Display for LayoutConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "could not read layout config: {error}"),
            Self::Write(error) => write!(f, "could not write layout config: {error}"),
            Self::Toml { line, source } => write!(f, "{line}: {}", source.message()),
            Self::NonFiniteRatio { field } => write!(f, "{field} must be a finite number"),
        }
    }
}

impl Error for LayoutConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(error) | Self::Write(error) => Some(error),
            Self::Toml { source, .. } => Some(source.as_ref()),
            Self::NonFiniteRatio { .. } => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LayoutConfigFile {
    workspace: WorkspaceLayoutOverrides,
    drawer: DrawerLayoutOverrides,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WorkspaceLayoutOverrides {
    two_pane_left_ratio: Option<f64>,
    three_pane_left_ratio: Option<f64>,
    three_pane_right_ratio: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DrawerLayoutOverrides {
    terminal_ratio: Option<f64>,
}

fn check_finite(value: Option<f64>, field: &'static str) -> Result<Option<f64>, LayoutConfigError> {
    if let Some(number) = value
        && !number.is_finite()
    {
        return Err(LayoutConfigError::NonFiniteRatio { field });
    }
    Ok(value)
}

pub fn layout_config_path(home_dir: &Path) -> PathBuf {
    home_dir.join(".agent-fleet").join(LAYOUT_CONFIG_FILE_NAME)
}

pub fn parse_layout_config_toml(input: &str) -> Result<LayoutConfig, LayoutConfigError> {
    let file: LayoutConfigFile = toml::from_str(input).map_err(|source| {
        let offset = source.span().map_or(0, |span| span.start).min(input.len());
        let line = 1 + input.as_bytes()[..offset]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        LayoutConfigError::Toml {
            line,
            source: Box::new(source),
        }
    })?;

    let mut config = LayoutConfig::default();
    if let Some(value) = check_finite(
        file.workspace.two_pane_left_ratio,
        "workspace.two_pane_left_ratio",
    )? {
        config.workspace.two_pane_left_ratio = value;
    }
    if let Some(value) = check_finite(
        file.workspace.three_pane_left_ratio,
        "workspace.three_pane_left_ratio",
    )? {
        config.workspace.three_pane_left_ratio = value;
    }
    if let Some(value) = check_finite(
        file.workspace.three_pane_right_ratio,
        "workspace.three_pane_right_ratio",
    )? {
        config.workspace.three_pane_right_ratio = value;
    }
    if let Some(value) = check_finite(file.drawer.terminal_ratio, "drawer.terminal_ratio")? {
        config.drawer.terminal_ratio = value;
    }

    Ok(config.clamped())
}

pub fn format_layout_config_toml(config: &LayoutConfig) -> String {
    let clamped = config.clamped();
    format!(
        "[workspace]\ntwo_pane_left_ratio = {}\nthree_pane_left_ratio = {}\nthree_pane_right_ratio = {}\n\n[drawer]\nterminal_ratio = {}\n",
        format_ratio_toml(clamped.workspace.two_pane_left_ratio),
        format_ratio_toml(clamped.workspace.three_pane_left_ratio),
        format_ratio_toml(clamped.workspace.three_pane_right_ratio),
        format_ratio_toml(clamped.drawer.terminal_ratio),
    )
}

pub fn load_layout_config(home_dir: &Path) -> LayoutConfigLoadResult {
    load_layout_config_with_reader(home_dir, crate::read_optional_config)
}

pub fn load_layout_config_with_reader<F>(home_dir: &Path, mut read: F) -> LayoutConfigLoadResult
where
    F: FnMut(&Path) -> io::Result<Option<String>>,
{
    let path = layout_config_path(home_dir);
    let loaded = read(&path)
        .map_err(LayoutConfigError::Read)
        .and_then(|text| text.as_deref().map(parse_layout_config_toml).transpose());
    match loaded {
        Ok(Some(config)) => LayoutConfigLoadResult {
            config,
            warning: None,
        },
        Ok(None) => LayoutConfigLoadResult::default(),
        Err(error) => {
            let separator = if matches!(error, LayoutConfigError::Toml { .. }) {
                ":"
            } else {
                ": "
            };
            LayoutConfigLoadResult {
                warning: Some(format!("{}{separator}{error}", path.display())),
                ..LayoutConfigLoadResult::default()
            }
        }
    }
}

pub fn save_layout_config(home_dir: &Path, config: &LayoutConfig) -> Result<(), LayoutConfigError> {
    let path = layout_config_path(home_dir);
    save_layout_config_to_path(&path, config)
}

pub fn save_layout_config_to_path(
    path: &Path,
    config: &LayoutConfig,
) -> Result<(), LayoutConfigError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(LayoutConfigError::Write)?;

    let content = format_layout_config_toml(config);
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(LAYOUT_CONFIG_FILE_NAME);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        // Drop handle before renaming so Windows does not reject the replacement.
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(LayoutConfigError::Write(error));
    }

    Ok(())
}
