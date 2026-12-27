use std::{
    collections::HashSet,
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub const KEYBINDINGS_FILE_NAME: &str = "keybindings.toml";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyChordKey {
    Char(char),
    Space,
    Backslash,
    Insert,
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

const NAMED_KEYS: &[(KeyChordKey, &str, &str)] = &[
    (KeyChordKey::Space, "Space", " "),
    (KeyChordKey::Backslash, "\\", "Backslash"),
    (KeyChordKey::Insert, "Insert", "Ins"),
    (KeyChordKey::Enter, "Enter", "Return"),
    (KeyChordKey::Tab, "Tab", "Tab"),
    (KeyChordKey::Escape, "Escape", "Esc"),
    (KeyChordKey::Backspace, "Backspace", "Backspace"),
    (KeyChordKey::Delete, "Delete", "Del"),
    (KeyChordKey::Home, "Home", "Home"),
    (KeyChordKey::End, "End", "End"),
    (KeyChordKey::PageUp, "PageUp", "PageUp"),
    (KeyChordKey::PageDown, "PageDown", "PageDown"),
    (KeyChordKey::ArrowUp, "ArrowUp", "Up"),
    (KeyChordKey::ArrowDown, "ArrowDown", "Down"),
    (KeyChordKey::ArrowLeft, "ArrowLeft", "Left"),
    (KeyChordKey::ArrowRight, "ArrowRight", "Right"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeyChordModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub modifiers: KeyChordModifiers,
    pub key: KeyChordKey,
}

impl KeyChord {
    pub fn parse(raw: &str) -> Result<Self, KeybindingsError> {
        let invalid = || KeybindingsError::InvalidChord(raw.into());
        let (prefix, key) = raw.rsplit_once('+').ok_or_else(invalid)?;
        let mut modifiers = KeyChordModifiers::default();
        for token in prefix.split('+') {
            let flag = match token.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => &mut modifiers.ctrl,
                "shift" => &mut modifiers.shift,
                "alt" | "option" => &mut modifiers.alt,
                "meta" | "cmd" | "command" | "super" => &mut modifiers.meta,
                _ => return Err(invalid()),
            };
            if std::mem::replace(flag, true) {
                return Err(invalid());
            }
        }

        let key = if key == " " { key } else { key.trim() };
        let key = match key.as_bytes() {
            [c] if c.is_ascii_alphanumeric() => KeyChordKey::Char(c.to_ascii_lowercase().into()),
            _ => NAMED_KEYS
                .iter()
                .find(|(_, name, alias)| {
                    key.eq_ignore_ascii_case(name) || key.eq_ignore_ascii_case(alias)
                })
                .map(|&(key, _, _)| key)
                .ok_or_else(invalid)?,
        };
        Ok(Self { modifiers, key })
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modifiers = self.modifiers;
        for (enabled, name) in [
            (modifiers.ctrl, "Ctrl+"),
            (modifiers.shift, "Shift+"),
            (modifiers.alt, "Alt+"),
            (modifiers.meta, "Meta+"),
        ] {
            if enabled {
                f.write_str(name)?;
            }
        }
        if let KeyChordKey::Char(c) = self.key {
            return write!(f, "{}", c.to_ascii_uppercase());
        }
        let (_, name, _) = NAMED_KEYS
            .iter()
            .find(|(key, _, _)| *key == self.key)
            .ok_or(fmt::Error)?;
        f.write_str(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalKeybindings {
    pub paste: Vec<KeyChord>,
    pub copy: Vec<KeyChord>,
    pub exit_passthrough: Vec<KeyChord>,
}

impl Default for TerminalKeybindings {
    fn default() -> Self {
        let ctrl = KeyChordModifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift = KeyChordModifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl_shift = KeyChordModifiers {
            ctrl: true,
            ..shift
        };
        let meta = KeyChordModifiers {
            meta: true,
            ..Default::default()
        };
        let chord = |modifiers, key| KeyChord { modifiers, key };
        Self {
            paste: vec![
                chord(ctrl_shift, KeyChordKey::Char('v')),
                chord(shift, KeyChordKey::Insert),
                chord(meta, KeyChordKey::Char('v')),
            ],
            copy: vec![
                chord(ctrl_shift, KeyChordKey::Char('c')),
                chord(meta, KeyChordKey::Char('c')),
            ],
            exit_passthrough: vec![
                chord(ctrl, KeyChordKey::Backslash),
                chord(ctrl, KeyChordKey::Space),
            ],
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeybindingsConfig {
    pub terminal: TerminalKeybindings,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeybindingsLoadResult {
    pub config: KeybindingsConfig,
    pub warning: Option<String>,
}

#[derive(Debug)]
pub enum KeybindingsError {
    Read(io::Error),
    Toml {
        line: usize,
        source: Box<toml::de::Error>,
    },
    InvalidChord(String),
    EmptyExitPassthrough,
    ConflictingChord(KeyChord),
}

impl fmt::Display for KeybindingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "could not read keybindings: {error}"),
            Self::Toml { line, source } => write!(f, "{line}: {}", source.message()),
            Self::InvalidChord(raw) => write!(f, "invalid chord {raw:?}"),
            Self::EmptyExitPassthrough => f.write_str("exit_passthrough must contain a chord"),
            Self::ConflictingChord(chord) => {
                write!(f, "{chord} is assigned to multiple terminal actions")
            }
        }
    }
}

impl Error for KeybindingsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Toml { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct KeybindingsFile {
    terminal: TerminalOverrides,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TerminalOverrides {
    paste: Option<Vec<String>>,
    copy: Option<Vec<String>>,
    exit_passthrough: Option<Vec<String>>,
}

pub fn keybindings_path(home_dir: &Path) -> PathBuf {
    home_dir.join(".agent-fleet").join(KEYBINDINGS_FILE_NAME)
}

pub fn parse_keybindings_toml(input: &str) -> Result<KeybindingsConfig, KeybindingsError> {
    let file: KeybindingsFile = toml::from_str(input).map_err(|source| {
        let offset = source.span().map_or(0, |span| span.start).min(input.len());
        let line = 1 + input.as_bytes()[..offset]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        KeybindingsError::Toml {
            line,
            source: Box::new(source),
        }
    })?;
    let mut terminal = TerminalKeybindings::default();
    let mut assigned = HashSet::new();
    for (overrides, chords) in [
        (file.terminal.paste, &mut terminal.paste),
        (file.terminal.copy, &mut terminal.copy),
        (
            file.terminal.exit_passthrough,
            &mut terminal.exit_passthrough,
        ),
    ] {
        if let Some(overrides) = overrides {
            let mut seen = HashSet::new();
            chords.clear();
            for raw in overrides {
                let chord = KeyChord::parse(&raw)?;
                if seen.insert(chord) {
                    chords.push(chord);
                }
            }
        }
        for &chord in chords.iter() {
            if !assigned.insert(chord) {
                return Err(KeybindingsError::ConflictingChord(chord));
            }
        }
    }
    if terminal.exit_passthrough.is_empty() {
        return Err(KeybindingsError::EmptyExitPassthrough);
    }
    Ok(KeybindingsConfig { terminal })
}

pub fn load_keybindings(home_dir: &Path) -> KeybindingsLoadResult {
    load_keybindings_with_reader(home_dir, crate::read_optional_config)
}

pub fn load_keybindings_with_reader<F>(home_dir: &Path, mut read: F) -> KeybindingsLoadResult
where
    F: FnMut(&Path) -> io::Result<Option<String>>,
{
    let path = keybindings_path(home_dir);
    let loaded = read(&path)
        .map_err(KeybindingsError::Read)
        .and_then(|text| text.as_deref().map(parse_keybindings_toml).transpose());
    match loaded {
        Ok(Some(config)) => KeybindingsLoadResult {
            config,
            warning: None,
        },
        Ok(None) => KeybindingsLoadResult::default(),
        Err(error) => {
            let separator = if matches!(error, KeybindingsError::Toml { .. }) {
                ":"
            } else {
                ": "
            };
            KeybindingsLoadResult {
                warning: Some(format!("{}{separator}{error}", path.display())),
                ..KeybindingsLoadResult::default()
            }
        }
    }
}
