#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[allow(dead_code)]
#[path = "support/inspection.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod ipc;
mod support;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use core_protocol::{
    ClientRequest, ControlReply, LayoutConfig, LayoutConfigLoadResult, TicketLane, TriageAction,
    load_layout_config, save_layout_config,
};
use dioxus::{
    core::{AttributeValue, Mutation, VirtualDom},
    prelude::*,
};
use ui_app::badges::{BADGE, Indicator, LaneBadgeKind, NEUTRAL, harness_style};
use ui_app::layout_split::{
    LayoutStorage, SPLIT_DRAGGING_CLASS, SPLIT_HANDLE_ACTIVE_CLASS, SPLIT_HANDLE_COL_CLASS,
    SPLIT_HANDLE_ROW_CLASS, WorkspaceRightPanel,
};
use ui_app::{App, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles};
use ui_app::{chrome::InputMode, drawer_footer::FooterAction};

use css::FLEET_CSS;
use fixture::{
    CANVAS, MountedApp, RectElementBacking, by_id, canvas_key, dispatch_key, dom_id, find, flush,
    has_text, input_mode, render_until, with_dom_work,
};
use ipc::private_endpoint;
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
        ui_app::shell::WORKSPACE_CLOSED_CLASS,
        ui_app::shell::WORKSPACE_SPLIT_CLASS,
        ui_app::shell::WORKSPACE_THREE_PANE_CLASS,
        SPLIT_HANDLE_COL_CLASS,
        SPLIT_HANDLE_ROW_CLASS,
        SPLIT_HANDLE_ACTIVE_CLASS,
        SPLIT_DRAGGING_CLASS,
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
    // Preserve < md stacked fallback and >= md column split rules (Tailwind minified output).
    assert!(FLEET_CSS.contains(
        ".workspace-split-2{grid-template-rows:minmax(0,var(--workspace-left,30fr)) minmax(0,var(--workspace-right,70fr))}"
    ));
    assert!(FLEET_CSS.contains(
        ".workspace-split-2,.workspace-split-3{grid-template-columns:repeat(1,minmax(0,1fr))}"
    ));
    assert!(FLEET_CSS.contains(
        ".workspace-split-3{grid-template-rows:minmax(0,var(--workspace-left,25fr)) minmax(0,var(--workspace-center,50fr)) minmax(0,var(--workspace-right,25fr))}"
    ));
    assert!(FLEET_CSS.contains(
        "@media (min-width:768px){.workspace-split-2{grid-template-columns:minmax(0,var(--workspace-left,30fr)) 6px minmax(0,var(--workspace-right,70fr))}.workspace-split-2,.workspace-split-3{grid-template-rows:repeat(1,minmax(0,1fr))}.workspace-split-3{grid-template-columns:minmax(0,var(--workspace-left,25fr)) 6px minmax(0,var(--workspace-center,50fr)) 6px minmax(0,var(--workspace-right,25fr))}}"
    ));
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

const FIRST: &str = "T-001";
const OK: ControlReply = ControlReply::Ok { ticket_id: None };

#[tokio::test]
async fn tc_37_05_app_wires_drawer_footer_and_disabled_click_keeps_passthrough() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    events::click(&app.dom, app.row(FIRST));
    let edits = app.dom.render_immediate_to_vec();
    flush(&mut app.dom);
    let footer = by_id(&app.dom, "drawer-footer")
        .find(&app.dom, &|node| {
            node.attr("id") == Some("drawer-action-footer")
        })
        .expect("missing #drawer-action-footer inside #drawer-footer");
    assert_eq!(footer.attr("data-ticket-id"), Some(FIRST));

    app.click(dom_id(&app, CANVAS));
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
    let approve = dom_id(&app, FooterAction::Approve.id());
    assert!(edits.edits.iter().any(|edit| matches!(
        edit,
        Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(true), .. }
            if *id == approve
    )));
    app.click(approve);
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
    server.assert_quiet().await;

    events::click(&app.dom, dom_id(&app, FooterAction::Abort.id()));
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    flush(&mut app.dom);
    let abort = server.next_request().await;
    assert_eq!(
        abort.request,
        ClientRequest::TriageAction {
            ticket_id: FIRST.into(),
            action: TriageAction::AbortTicket
        },
    );
    abort.reply.send(OK).unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Abort requested.")).await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_37_06_app_footer_approve_in_passthrough_exits_drains_and_dispatches() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    server
        .events
        .publish_current_ticket(ipc::ticket(
            1,
            TicketLane::NeedsYou {
                reason: "Confirm?".into(),
                prompt_id: Some("p-37".into()),
                pending_command: None,
            },
        ))
        .unwrap();
    let fleet = app.fleet;
    render_until(&mut app.dom, |_| {
        matches!(
            fleet.tickets.peek()[FIRST].lane,
            TicketLane::NeedsYou { .. }
        )
    })
    .await;
    app.click_row(FIRST);
    let approve = dom_id(&app, FooterAction::Approve.id());
    app.click(dom_id(&app, CANVAS));
    assert_eq!(*input_mode(&app).peek(), InputMode::PtyPassthrough);
    canvas_key(&mut app, Key::Character("a".into()));
    let first = with_dom_work(
        &mut app.dom,
        server.next_request_for(r#"initial PtyInputBytes("a")"#),
    )
    .await;
    assert_eq!(
        first.request,
        ClientRequest::PtyInputBytes {
            ticket_id: FIRST.into(),
            raw_bytes: b"a".to_vec()
        }
    );
    for key in ["b", "c"] {
        canvas_key(&mut app, Key::Character(key.into()));
    }

    events::click(&app.dom, approve);
    assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
    flush(&mut app.dom);
    first.reply.send(OK).unwrap();
    let mut bytes = b"a".to_vec();
    let mut approved = false;
    while bytes.len() < 3 || !approved {
        let context = match (bytes.len() < 3, approved) {
            (true, false) => "drained PtyInputBytes or ApprovePrompt(p-37)",
            (true, true) => "remaining drained PtyInputBytes",
            (false, _) => "ApprovePrompt(p-37)",
        };
        let request = with_dom_work(&mut app.dom, server.next_request_for(context)).await;
        match request.request {
            ClientRequest::PtyInputBytes {
                ticket_id,
                raw_bytes,
            } => {
                assert_eq!(ticket_id, FIRST);
                bytes.extend(raw_bytes);
            }
            ClientRequest::TriageAction { ticket_id, action } => {
                assert!(!approved);
                assert_eq!(ticket_id, FIRST);
                assert_eq!(action, TriageAction::ApprovePrompt("p-37".into()));
                approved = true;
            }
            other => panic!("unexpected control request {other:?}"),
        }
        request.reply.send(OK).unwrap();
    }
    assert_eq!(bytes, b"abc");
    render_until(&mut app.dom, |dom| has_text(dom, "Approval sent.")).await;
    assert_eq!(
        by_id(&app.dom, "drawer-action-status").attr("role"),
        Some("status")
    );
    drop(app);
    server.shutdown().await;
}

fn spy_storage(
    home: std::path::PathBuf,
    saves: std::rc::Rc<std::cell::Cell<usize>>,
) -> LayoutStorage {
    let load_home = home.clone();
    LayoutStorage::from_fns(
        move || load_layout_config(&load_home),
        move |config| {
            saves.set(saves.get() + 1);
            save_layout_config(&home, &config)
        },
    )
}

#[tokio::test]
async fn workspace_two_pane_defaults_30_70_drag_persists_on_end_and_double_click_resets() {
    let (_dir, endpoint) = private_endpoint();
    let home = tempfile::tempdir().unwrap();
    let saves = std::rc::Rc::new(std::cell::Cell::new(0_usize));
    let storage = spy_storage(home.path().to_path_buf(), std::rc::Rc::clone(&saves));
    let server = ipc::start_server(&endpoint, |events| {
        fixture::seed_project(events, Some("repo-a"))
    });
    let mut app = MountedApp::mount_with_context(endpoint.clone(), |dom| {
        dom.provide_root_context(storage);
    });
    let fleet = app.fleet;
    render_until(&mut app.dom, |dom| {
        fleet.project_ready()
            && fleet.tickets.peek().len() == 2
            && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
    })
    .await;

    app.click_row(FIRST);
    let shell = by_id(&app.dom, "workspace-shell");
    assert_eq!(
        shell.attr("class"),
        Some(ui_app::shell::WORKSPACE_SPLIT_CLASS)
    );
    assert_eq!(
        shell.attr("style"),
        Some("--workspace-left: 30fr; --workspace-right: 70fr;")
    );

    let splitter = by_id(&app.dom, "workspace-splitter-primary");
    assert_eq!(splitter.attr("role"), Some("separator"));
    assert_eq!(splitter.attr("tabindex"), Some("0"));
    assert_eq!(splitter.attr("aria-orientation"), Some("vertical"));
    assert_eq!(splitter.attr("aria-valuenow"), Some("30"));
    assert_eq!(splitter.attr("aria-valuemin"), Some("15"));
    assert_eq!(splitter.attr("aria-valuemax"), Some("85"));

    let shell_id = shell.element_id(&app.dom);
    let splitter_id = splitter.element_id(&app.dom);
    events::resize_event(&app.dom, shell_id, Some((1446.0, 900.0)), (1446.0, 900.0));
    flush(&mut app.dom);

    events::pointer_down(&app.dom, splitter_id, 1, 432.0, 100.0);
    flush(&mut app.dom);
    assert!(
        by_id(&app.dom, "workspace-shell")
            .attr("class")
            .unwrap()
            .contains(SPLIT_DRAGGING_CLASS)
    );

    // Drag +144px on 1440px usable width -> +10% (30% -> 40%), zero disk I/O mid-drag.
    events::pointer_move(&app.dom, shell_id, 1, 576.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 40fr; --workspace-right: 60fr;")
    );
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("40")
    );
    assert_eq!(saves.get(), 0);

    // Clamp beyond max bound (85%).
    events::pointer_move(&app.dom, shell_id, 1, 1800.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("85")
    );
    assert_eq!(saves.get(), 0);

    // Final release at 45% commits once to ~/.agent-fleet/layout.toml.
    events::pointer_up(&app.dom, shell_id, 1, 648.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 1);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("class"),
        Some(ui_app::shell::WORKSPACE_SPLIT_CLASS)
    );
    let reloaded = load_layout_config(home.path());
    assert!(reloaded.warning.is_none());
    assert_eq!(reloaded.config.workspace.two_pane_left_ratio, 0.45);

    // Double-click resets to 30/70 and persists.
    events::double_click(&app.dom, splitter_id);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 2);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 30fr; --workspace-right: 70fr;")
    );
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("30")
    );

    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn workspace_splitter_keyboard_accessibility_commits_without_leaking() {
    let (_dir, endpoint) = private_endpoint();
    let saves = std::rc::Rc::new(std::cell::Cell::new(0_usize));
    let saves_clone = std::rc::Rc::clone(&saves);
    let storage = LayoutStorage::from_fns(LayoutConfigLoadResult::default, move |_| {
        saves_clone.set(saves_clone.get() + 1);
        Ok(())
    });
    let server = ipc::start_server(&endpoint, |events| {
        fixture::seed_project(events, Some("repo-a"))
    });
    let mut app = MountedApp::mount_with_context(endpoint, |dom| {
        dom.provide_root_context(storage);
    });
    let fleet = app.fleet;
    render_until(&mut app.dom, |dom| {
        fleet.project_ready()
            && fleet.tickets.peek().len() == 2
            && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
    })
    .await;

    app.click_row(FIRST);
    let splitter_id = dom_id(&app, "workspace-splitter-primary");

    let key = |dom: &mut dioxus::core::VirtualDom, key: Key, modifiers: Modifiers| {
        dispatch_key(
            dom,
            splitter_id,
            fixture::KeyData {
                key,
                modifiers,
                composing: false,
                repeating: false,
            },
        );
    };

    key(&mut app.dom, Key::ArrowRight, Modifiers::empty());
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("32")
    );
    key(&mut app.dom, Key::ArrowRight, Modifiers::SHIFT);
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("37")
    );
    key(&mut app.dom, Key::ArrowLeft, Modifiers::empty());
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("35")
    );
    key(&mut app.dom, Key::End, Modifiers::empty());
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("85")
    );
    key(&mut app.dom, Key::Home, Modifiers::empty());
    assert_eq!(
        by_id(&app.dom, "workspace-splitter-primary").attr("aria-valuenow"),
        Some("15")
    );
    assert_eq!(saves.get(), 5);
    app.assert_inspected(Some(FIRST));

    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn workspace_three_pane_25_50_25_independent_splitters_and_reset() {
    let (_dir, endpoint) = private_endpoint();
    let saves = std::rc::Rc::new(std::cell::Cell::new(0_usize));
    let saves_clone = std::rc::Rc::clone(&saves);
    let storage = LayoutStorage::from_fns(LayoutConfigLoadResult::default, move |_| {
        saves_clone.set(saves_clone.get() + 1);
        Ok(())
    });
    let right_panel = WorkspaceRightPanel::new(|ticket_id| {
        ticket_id.map(|id| {
            rsx! {
                aside { id: "telemetry-panel", "data-ticket-id": "{id}", "Telemetry" }
            }
        })
    });
    let server = ipc::start_server(&endpoint, |events| {
        fixture::seed_project(events, Some("repo-a"))
    });
    let mut app = MountedApp::mount_with_context(endpoint, |dom| {
        dom.provide_root_context(storage);
        dom.provide_root_context(right_panel);
    });
    let fleet = app.fleet;
    render_until(&mut app.dom, |dom| {
        fleet.project_ready()
            && fleet.tickets.peek().len() == 2
            && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
    })
    .await;

    app.click_row(FIRST);
    let shell = by_id(&app.dom, "workspace-shell");
    assert_eq!(
        shell.attr("class"),
        Some(ui_app::shell::WORKSPACE_THREE_PANE_CLASS)
    );
    assert_eq!(
        shell.attr("style"),
        Some("--workspace-left: 25fr; --workspace-center: 50fr; --workspace-right: 25fr;")
    );
    assert_eq!(
        by_id(&app.dom, "telemetry-panel").attr("data-ticket-id"),
        Some(FIRST)
    );

    let left = by_id(&app.dom, "workspace-splitter-left");
    assert_eq!(left.attr("role"), Some("separator"));
    assert_eq!(left.attr("aria-valuenow"), Some("25"));
    assert_eq!(left.attr("aria-valuemin"), Some("15"));
    assert_eq!(left.attr("aria-valuemax"), Some("50"));

    let right = by_id(&app.dom, "workspace-splitter-right");
    assert_eq!(right.attr("role"), Some("separator"));
    assert_eq!(right.attr("aria-valuenow"), Some("75"));
    assert_eq!(right.attr("aria-valuemin"), Some("50"));
    assert_eq!(right.attr("aria-valuemax"), Some("85"));

    let shell_id = shell.element_id(&app.dom);
    let left_id = left.element_id(&app.dom);
    let right_id = right.element_id(&app.dom);
    events::resize_event(&app.dom, shell_id, Some((1012.0, 900.0)), (1012.0, 900.0));
    flush(&mut app.dom);

    // Drag left splitter +50px on 1000px usable -> 30/45/25.
    events::pointer_down(&app.dom, left_id, 1, 250.0, 100.0);
    events::pointer_move(&app.dom, shell_id, 1, 300.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 0);
    events::pointer_up(&app.dom, shell_id, 1, 300.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 1);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 30fr; --workspace-center: 45fr; --workspace-right: 25fr;")
    );

    // Drag right splitter -100px -> right grows from 25% to 35%: 30/35/35.
    events::pointer_down(&app.dom, right_id, 2, 750.0, 100.0);
    events::pointer_up(&app.dom, shell_id, 2, 650.0, 100.0);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 2);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 30fr; --workspace-center: 35fr; --workspace-right: 35fr;")
    );

    // Keyboard End on left splitter respects the 260px center min-width (26% on 1000px usable):
    // 100 - 35 - 26 = 39%.
    dispatch_key(&mut app.dom, left_id, Key::End);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 39fr; --workspace-center: 26fr; --workspace-right: 35fr;")
    );
    assert_eq!(saves.get(), 3);

    // Double-click resets both 3-pane splitters back to 25/50/25.
    events::double_click(&app.dom, right_id);
    flush(&mut app.dom);
    assert_eq!(saves.get(), 4);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 25fr; --workspace-center: 50fr; --workspace-right: 25fr;")
    );

    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn corrupted_layout_config_shows_warning_and_falls_back_to_30_70() {
    let (_dir, endpoint) = private_endpoint();
    let storage = LayoutStorage::from_fns(
        || LayoutConfigLoadResult {
            config: LayoutConfig::default(),
            warning: Some("layout.toml:2: invalid float".into()),
        },
        |_| Ok(()),
    );
    let server = ipc::start_server(&endpoint, |events| {
        fixture::seed_project(events, Some("repo-a"))
    });
    let mut app = MountedApp::mount_with_context(endpoint, |dom| {
        dom.provide_root_context(storage);
    });
    let fleet = app.fleet;
    render_until(&mut app.dom, |dom| {
        fleet.project_ready()
            && fleet.tickets.peek().len() == 2
            && find(dom, &[("type", "button"), ("aria-current", "true")]).is_some()
    })
    .await;

    assert_eq!(
        by_id(&app.dom, "layout-config-warning").attr("role"),
        Some("status")
    );
    assert!(has_text(&app.dom, "layout.toml:2: invalid float"));
    app.click_row(FIRST);
    assert_eq!(
        by_id(&app.dom, "workspace-shell").attr("style"),
        Some("--workspace-left: 30fr; --workspace-right: 70fr;")
    );

    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn workspace_drag_and_reset_sync_terminal_pty_resize() {
    use dioxus::html::geometry::{PixelsRect, PixelsSize};

    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);

    let grid = find(&app.dom, &[("data-terminal-grid", "true")])
        .expect("terminal grid")
        .element_id(&app.dom);
    let rect = std::rc::Rc::new(std::cell::Cell::new(PixelsRect::new(
        Default::default(),
        PixelsSize::new(780.0, 360.0),
    )));
    events::dispatch(
        &app.dom,
        grid,
        "mounted",
        Box::new({
            let rect = std::rc::Rc::clone(&rect);
            move || dioxus::prelude::MountedData::new(RectElementBacking(std::rc::Rc::clone(&rect)))
        }) as Box<dyn Fn() -> dioxus::prelude::MountedData>,
        false,
    );
    flush(&mut app.dom);

    // Live coalesced resize during drag via Vt100TerminalCanvas's onresize handler.
    events::resize_event(&app.dom, grid, Some((702.0, 360.0)), (702.0, 360.0));
    events::resize_event(&app.dom, grid, Some((624.0, 360.0)), (624.0, 360.0));
    flush(&mut app.dom);
    let req = with_dom_work(&mut app.dom, server.next_request_for("coalesced PtyResize")).await;
    assert_eq!(
        req.request,
        ClientRequest::PtyResize {
            ticket_id: FIRST.into(),
            rows: 20,
            cols: 80,
        }
    );
    req.reply.send(OK).unwrap();

    // Update settled rect and trigger final sync via double-click reset.
    rect.set(PixelsRect::new(
        Default::default(),
        PixelsSize::new(936.0, 450.0),
    ));
    let splitter_id = dom_id(&app, "workspace-splitter-primary");
    events::double_click(&app.dom, splitter_id);
    flush(&mut app.dom);
    let settled = with_dom_work(
        &mut app.dom,
        server.next_request_for("settled reset PtyResize"),
    )
    .await;
    assert_eq!(
        settled.request,
        ClientRequest::PtyResize {
            ticket_id: FIRST.into(),
            rows: 25,
            cols: 120,
        }
    );
    settled.reply.send(OK).unwrap();

    drop(app);
    server.shutdown().await;
}
