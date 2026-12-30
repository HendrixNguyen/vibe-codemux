use std::{fs, io, path::Path};

use core_protocol::{
    DEFAULT_DRAWER_TERMINAL_RATIO, DEFAULT_THREE_PANE_LEFT_RATIO, DEFAULT_THREE_PANE_RIGHT_RATIO,
    DEFAULT_TWO_PANE_LEFT_RATIO, DrawerLayoutConfig, LAYOUT_CONFIG_FILE_NAME, LayoutConfig,
    LayoutConfigError, LayoutConfigLoadResult, MAX_DRAWER_TERMINAL_RATIO, MAX_TWO_PANE_LEFT_RATIO,
    MIN_DRAWER_TERMINAL_RATIO, MIN_THREE_PANE_CENTER_RATIO, MIN_THREE_PANE_LEFT_RATIO,
    MIN_THREE_PANE_RIGHT_RATIO, MIN_TWO_PANE_LEFT_RATIO, WorkspaceLayoutConfig,
    format_layout_config_toml, layout_config_path, load_layout_config,
    load_layout_config_with_reader, parse_layout_config_toml, save_layout_config,
};

fn load(input: &str) -> LayoutConfigLoadResult {
    load_layout_config_with_reader(Path::new("test-home"), |_| Ok(Some(input.into())))
}

fn assert_warned_default(result: LayoutConfigLoadResult, reason: &str) {
    assert_eq!(result.config, LayoutConfig::default());
    let warning = result.warning.expect("fallback warning");
    assert!(
        warning.contains(
            &layout_config_path(Path::new("test-home"))
                .display()
                .to_string()
        )
    );
    assert!(warning.contains(reason), "{warning}");
}

#[test]
fn defaults_match_30_70_25_50_25_and_55_45() {
    let config = LayoutConfig::default();
    assert_eq!(
        config.workspace.two_pane_left_ratio,
        DEFAULT_TWO_PANE_LEFT_RATIO
    );
    assert_eq!(config.workspace.two_pane_ratios(), (0.30, 0.70));
    assert_eq!(
        config.workspace.three_pane_left_ratio,
        DEFAULT_THREE_PANE_LEFT_RATIO
    );
    assert_eq!(
        config.workspace.three_pane_right_ratio,
        DEFAULT_THREE_PANE_RIGHT_RATIO
    );
    assert_eq!(config.workspace.three_pane_ratios(), (0.25, 0.50, 0.25));
    assert_eq!(config.drawer.terminal_ratio, DEFAULT_DRAWER_TERMINAL_RATIO);
    assert_eq!(config.drawer.ratios(), (0.55, 0.45));
}

#[test]
fn toml_roundtrip_and_partial_overrides() {
    let custom = LayoutConfig {
        workspace: WorkspaceLayoutConfig {
            two_pane_left_ratio: 0.375,
            three_pane_left_ratio: 0.22,
            three_pane_right_ratio: 0.31,
        },
        drawer: DrawerLayoutConfig {
            terminal_ratio: 0.625,
        },
    };
    let serialized = format_layout_config_toml(&custom);
    let parsed = parse_layout_config_toml(&serialized).unwrap();
    assert_eq!(parsed, custom);

    let partial = load("[workspace]\ntwo_pane_left_ratio = 0.42\n");
    assert!(partial.warning.is_none());
    assert_eq!(partial.config.workspace.two_pane_left_ratio, 0.42);
    assert_eq!(
        partial.config.workspace.three_pane_ratios(),
        (0.25, 0.50, 0.25)
    );
    assert_eq!(partial.config.drawer.ratios(), (0.55, 0.45));
    assert_eq!(load("").config, LayoutConfig::default());
}

#[test]
fn clamping_enforces_min_max_and_three_pane_center_invariant() {
    let parsed = parse_layout_config_toml(
        r#"
[workspace]
two_pane_left_ratio = 0.01
three_pane_left_ratio = 0.70
three_pane_right_ratio = 0.70

[drawer]
terminal_ratio = 0.99
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.workspace.two_pane_left_ratio,
        MIN_TWO_PANE_LEFT_RATIO
    );
    assert_eq!(parsed.drawer.terminal_ratio, MAX_DRAWER_TERMINAL_RATIO);
    let (l, c, r) = parsed.workspace.three_pane_ratios();
    assert!(l >= MIN_THREE_PANE_LEFT_RATIO);
    assert!(r >= MIN_THREE_PANE_RIGHT_RATIO);
    assert!(
        c >= MIN_THREE_PANE_CENTER_RATIO,
        "center={c} < {MIN_THREE_PANE_CENTER_RATIO}"
    );
    assert_eq!(parsed.clamped(), parsed);

    let mut ws = WorkspaceLayoutConfig::default();
    ws.set_two_pane_left(f64::NAN);
    assert_eq!(ws.two_pane_left_ratio, DEFAULT_TWO_PANE_LEFT_RATIO);
    ws.set_two_pane_left(2.0);
    assert_eq!(ws.two_pane_left_ratio, MAX_TWO_PANE_LEFT_RATIO);

    ws.set_three_pane_right(0.30);
    ws.set_three_pane_left(0.90);
    assert_eq!(ws.three_pane_right_ratio, 0.30);
    let (l, c, r) = ws.three_pane_ratios();
    assert!((l - 0.45).abs() < 1e-9);
    assert!((c - MIN_THREE_PANE_CENTER_RATIO).abs() < 1e-9);
    assert!((r - 0.30).abs() < 1e-9);

    ws.set_three_pane_right(0.90);
    assert_eq!(ws.three_pane_left_ratio, l);
    let (_, c, r) = ws.three_pane_ratios();
    assert!((c - MIN_THREE_PANE_CENTER_RATIO).abs() < 1e-9);
    assert!((r - 0.30).abs() < 1e-9);

    let mut drawer = DrawerLayoutConfig::default();
    drawer.set_terminal_ratio(-5.0);
    assert_eq!(drawer.terminal_ratio, MIN_DRAWER_TERMINAL_RATIO);
    drawer.set_terminal_ratio(f64::INFINITY);
    assert_eq!(drawer.terminal_ratio, DEFAULT_DRAWER_TERMINAL_RATIO);

    let non_finite_direct = LayoutConfig {
        workspace: WorkspaceLayoutConfig {
            two_pane_left_ratio: f64::NAN,
            three_pane_left_ratio: f64::NEG_INFINITY,
            three_pane_right_ratio: f64::INFINITY,
        },
        drawer: DrawerLayoutConfig {
            terminal_ratio: f64::NAN,
        },
    };
    assert_eq!(non_finite_direct.clamped(), LayoutConfig::default());
}

#[test]
fn missing_file_returns_silent_defaults() {
    let home = Path::new("test-home");
    let loaded = load_layout_config_with_reader(home, |path| {
        assert_eq!(
            path,
            home.join(".agent-fleet").join(LAYOUT_CONFIG_FILE_NAME)
        );
        Ok(None)
    });
    assert_eq!(loaded, LayoutConfigLoadResult::default());
}

#[test]
fn corrupted_unknown_non_finite_and_io_errors_fallback_with_warning() {
    assert_warned_default(load("[workspace]\ntwo_pane_left_ratio = ["), ":2:");

    for input in [
        "two_pane_left_ratio = 0.4",
        "[workspace]\nunknown_key = 0.4",
        "[drawer]\nother = 0.5",
    ] {
        assert!(matches!(
            parse_layout_config_toml(input),
            Err(LayoutConfigError::Toml { .. })
        ));
        assert_warned_default(load(input), "unknown field");
    }

    for literal in ["nan", "inf", "-inf"] {
        let input = format!("[workspace]\ntwo_pane_left_ratio = {literal}");
        assert!(matches!(
            parse_layout_config_toml(&input),
            Err(LayoutConfigError::NonFiniteRatio { .. })
        ));
        assert_warned_default(load(&input), "finite number");
    }

    let unreadable = load_layout_config_with_reader(Path::new("test-home"), |_| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "layout fixture denied",
        ))
    });
    assert_warned_default(unreadable, "layout fixture denied");
}

#[test]
fn atomic_save_creates_clamps_overwrites_and_leaves_no_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let unclamped = LayoutConfig {
        workspace: WorkspaceLayoutConfig {
            two_pane_left_ratio: 0.99,
            three_pane_left_ratio: 0.75,
            three_pane_right_ratio: 0.75,
        },
        drawer: DrawerLayoutConfig {
            terminal_ratio: 0.01,
        },
    };
    save_layout_config(home, &unclamped).unwrap();

    let path = layout_config_path(home);
    assert!(path.exists());
    let loaded = load_layout_config(home);
    assert!(loaded.warning.is_none());
    assert_eq!(loaded.config, unclamped.clamped());

    let updated = LayoutConfig {
        workspace: WorkspaceLayoutConfig {
            two_pane_left_ratio: 0.35,
            three_pane_left_ratio: 0.22,
            three_pane_right_ratio: 0.28,
        },
        drawer: DrawerLayoutConfig {
            terminal_ratio: 0.60,
        },
    };
    save_layout_config(home, &updated).unwrap();
    let reloaded = load_layout_config(home);
    assert!(reloaded.warning.is_none());
    assert_eq!(reloaded.config, updated);

    let entries: Vec<String> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![LAYOUT_CONFIG_FILE_NAME]);
}
