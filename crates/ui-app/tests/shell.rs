#[path = "support/css.rs"]
mod css;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc_fixture;
mod support;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dioxus::core::VirtualDom;
use ui_app::badges::{BADGE, Indicator, LaneBadgeKind, NEUTRAL, harness_style};
use ui_app::{App, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles};

use css::FLEET_CSS;
use ipc_fixture::private_endpoint;
use support::render;
use ui_app::shell::ControlEndpoint;

#[test]
fn app_shell_renders_dark_canvas_and_title() {
    let (_endpoint_dir, endpoint) = private_endpoint();
    let dom = VirtualDom::new(App);
    dom.provide_root_context(ControlEndpoint(endpoint));
    let (classes, texts) = render(dom);
    assert!(classes.iter().any(|class| class == SHELL_CLASS));
    for label in ["All", "Needs You", "In Review", "Working", "Ready to Merge"] {
        assert!(
            texts.iter().any(|text| text.trim() == label),
            "missing {label}"
        );
    }

    for token in [
        "bg-zinc-950",
        "font-sans",
        "text-zinc-100",
        "h-screen",
        "flex-col",
    ] {
        assert!(SHELL_CLASS.split_whitespace().any(|class| class == token));
    }
}

#[test]
fn styles_embeds_fonts_and_stylesheet() {
    let head = styles();
    let head = head.trim();
    assert!(head.starts_with("<style>"));
    assert!(head.ends_with("</style>"));
    assert_eq!(head.matches("@font-face").count(), 2);
    assert_eq!(head.matches("data:font/woff2;base64,").count(), 2);

    for (family, font) in [
        (
            "Inter",
            include_bytes!("../assets/fonts/inter.woff2").as_slice(),
        ),
        (
            r#""JetBrains Mono""#,
            include_bytes!("../assets/fonts/jetbrains-mono.woff2").as_slice(),
        ),
    ] {
        assert!(head.contains(&format!("font-family: {family};")));
        assert!(head.contains(&STANDARD.encode(font)));
    }
    assert!(head.contains(FLEET_CSS));
}

#[test]
fn fleet_css_covers_every_token_class() {
    let lane_colors = LaneBadgeKind::ALL.map(LaneBadgeKind::color);
    let indicators = LaneBadgeKind::ALL.into_iter().filter_map(|kind| {
        if let Indicator::Dot(class) = kind.indicator() {
            Some(class)
        } else {
            None
        }
    });
    let harness_colors = [
        "claude-code",
        "codex",
        "gemini-cli",
        "kilo-code",
        "opencode",
        "aider",
    ]
    .map(|id| harness_style(id).1);

    for class in [
        BADGE,
        NEUTRAL,
        SHELL_CLASS,
        ui_app::shell::OPEN_PROJECT_CLASS,
        ui_app::shell::PROJECT_STATUS_CLASS,
        ui_app::chrome::DAEMON_STATUS_CLASS,
        ui_app::chrome::DAEMON_ERROR_CLASS,
        ui_app::chrome::START_DAEMON_BUTTON_CLASS,
        ui_app::chrome::PROJECT_TRIGGER_CLASS,
        ui_app::chrome::PROJECT_MENU_CLASS,
        ui_app::chrome::PROJECT_ACTION_CLASS,
    ]
    .into_iter()
    .chain(lane_colors)
    .chain(indicators)
    .chain(harness_colors)
    .flat_map(str::split_whitespace)
    {
        css::assert_class(class);
    }

    assert!(FLEET_CSS.contains("color-scheme:dark"));
    assert!(FLEET_CSS.contains(".font-sans{font-family:Inter,system-ui,sans-serif}"));
}

#[test]
fn window_contract_matches_ci_and_layout() {
    let (width, height) = INITIAL_WINDOW_SIZE;
    let (min_width, min_height) = MIN_WINDOW_SIZE;
    assert_eq!(WINDOW_TITLE, "VibeCode-Mux");
    assert_eq!((width, height), (1440.0, 900.0));
    assert_eq!((min_width, min_height), (1024.0, 640.0));
    assert!(width >= 1280.0);
    assert!(min_width <= width && min_height <= height);
}
