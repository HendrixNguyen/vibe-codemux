use std::{io, path::Path};

use core_protocol::{
    KeyChord, KeyChordKey, KeybindingsError, KeybindingsLoadResult, TerminalKeybindings,
    keybindings_path, load_keybindings_with_reader, parse_keybindings_toml,
};

fn labels(chords: &[KeyChord]) -> Vec<String> {
    chords.iter().map(ToString::to_string).collect()
}

fn load(input: &str) -> KeybindingsLoadResult {
    load_keybindings_with_reader(Path::new("test-home"), |_| Ok(Some(input.into())))
}

fn assert_warned_default(result: KeybindingsLoadResult, reason: &str) {
    assert_eq!(result.config, KeybindingsLoadResult::default().config);
    let warning = result.warning.expect("fallback warning");
    assert!(
        warning.contains(
            &keybindings_path(Path::new("test-home"))
                .display()
                .to_string()
        )
    );
    assert!(warning.contains(reason), "{warning}");
}

#[test]
fn tc_109_01_default_keybindings_match_spec() {
    let defaults = TerminalKeybindings::default();
    assert_eq!(
        labels(&defaults.paste),
        ["Ctrl+Shift+V", "Shift+Insert", "Meta+V"]
    );
    assert_eq!(labels(&defaults.copy), ["Ctrl+Shift+C", "Meta+C"]);
    assert_eq!(
        labels(&defaults.exit_passthrough),
        ["Ctrl+\\", "Ctrl+Space"]
    );
    assert!(!defaults.paste.contains(&KeyChord::parse("Ctrl+V").unwrap()));
}

#[test]
fn tc_109_02_load_valid_custom_keybindings_and_partial_overrides() {
    let custom = load(
        r#"
[terminal]
paste = ["Ctrl+V"]
copy = ["Alt+C"]
exit_passthrough = ["Ctrl+Escape"]
"#,
    );
    assert!(custom.warning.is_none());
    let terminal = custom.config.terminal;
    assert_eq!(labels(&terminal.paste), ["Ctrl+V"]);
    assert_eq!(labels(&terminal.copy), ["Alt+C"]);
    assert_eq!(labels(&terminal.exit_passthrough), ["Ctrl+Escape"]);

    let partial = load("[terminal]\npaste = []\ncopy = []");
    assert!(partial.warning.is_none());
    let terminal = partial.config.terminal;
    assert!(terminal.paste.is_empty());
    assert!(terminal.copy.is_empty());
    assert_eq!(
        terminal.exit_passthrough,
        TerminalKeybindings::default().exit_passthrough
    );
    assert_eq!(load("").config, KeybindingsLoadResult::default().config);
}

#[test]
fn tc_109_03_missing_file_returns_silent_defaults() {
    let home = Path::new("test-home");
    let loaded = load_keybindings_with_reader(home, |path| {
        assert_eq!(path, home.join(".agent-fleet").join("keybindings.toml"));
        Ok(None)
    });
    assert_eq!(loaded, KeybindingsLoadResult::default());
}

#[test]
fn tc_109_04_malformed_toml_and_io_error_fallback_with_warning() {
    let malformed = load("[terminal]\npaste = [!");
    assert_warned_default(malformed, ":2:");
    let unreadable = load_keybindings_with_reader(Path::new("test-home"), |_| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "fixture denied",
        ))
    });
    assert_warned_default(unreadable, "fixture denied");
}

#[test]
fn tc_109_05_unknown_fields_and_invalid_chords_fallback_with_warning() {
    for input in ["paste = []", "[terminal]\npatse = []"] {
        assert!(matches!(
            parse_keybindings_toml(input),
            Err(KeybindingsError::Toml { .. })
        ));
        assert_warned_default(load(input), "unknown field");
    }
    for chord in [
        "V",
        "Insert",
        "Ctrl+Ctrl+V",
        "Ctrl+Control+V",
        "",
        "Ctrl+",
        "Ctrl++V",
        "Ctrl+F12",
    ] {
        let input = format!("[terminal]\npaste = ['{chord}']");
        assert!(matches!(
            parse_keybindings_toml(&input),
            Err(KeybindingsError::InvalidChord(_))
        ));
        assert_warned_default(load(&input), "invalid chord");
    }
}

#[test]
fn tc_109_06_empty_exit_passthrough_and_cross_action_duplicate_fallback() {
    let empty = "[terminal]\nexit_passthrough = []";
    assert!(matches!(
        parse_keybindings_toml(empty),
        Err(KeybindingsError::EmptyExitPassthrough)
    ));
    assert_warned_default(load(empty), "exit_passthrough");
    for conflict in [
        "[terminal]\npaste = ['control+shift+c']",
        "[terminal]\ncopy = ['Ctrl+Space']",
        "[terminal]\nexit_passthrough = ['Cmd+V']",
    ] {
        assert!(matches!(
            parse_keybindings_toml(conflict),
            Err(KeybindingsError::ConflictingChord(_))
        ));
        assert_warned_default(load(conflict), "multiple terminal actions");
    }
    let dedup = load("[terminal]\npaste = ['Ctrl+V', 'Shift+Insert', 'control+v']");
    assert!(dedup.warning.is_none());
    assert_eq!(
        labels(&dedup.config.terminal.paste),
        ["Ctrl+V", "Shift+Insert"]
    );
}

#[test]
fn tc_109_07_case_insensitive_normalization_and_aliases() {
    for (input, label) in [
        ("ctrl+shift+v", "Ctrl+Shift+V"),
        ("Ctrl+\\", "Ctrl+\\"),
        ("Control+Backslash", "Ctrl+\\"),
        ("Ctrl+Space", "Ctrl+Space"),
        ("Ctrl+ ", "Ctrl+Space"),
        ("Shift+Ins", "Shift+Insert"),
        ("Meta+V", "Meta+V"),
        ("Cmd+V", "Meta+V"),
        ("Command+C", "Meta+C"),
        ("Super+V", "Meta+V"),
        ("option+return", "Alt+Enter"),
        ("Meta+Alt+Shift+Control+1", "Ctrl+Shift+Alt+Meta+1"),
        ("Alt+Left", "Alt+ArrowLeft"),
    ] {
        let chord = KeyChord::parse(input).unwrap();
        assert_eq!(chord.to_string(), label);
        assert_eq!(KeyChord::parse(label).unwrap(), chord);
    }
    assert_eq!(
        KeyChord::parse("Ctrl+V").unwrap().key,
        KeyChordKey::Char('v')
    );
}
