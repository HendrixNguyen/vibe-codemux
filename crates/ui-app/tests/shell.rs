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
use core_protocol::{ClientRequest, ControlReply, TicketLane, TriageAction};
use dioxus::{
    core::{AttributeValue, Mutation, VirtualDom},
    prelude::{Key, ReadableExt},
};
use ui_app::badges::{BADGE, Indicator, LaneBadgeKind, NEUTRAL, harness_style};
use ui_app::{App, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles};
use ui_app::{chrome::InputMode, drawer_footer::FooterAction};

use css::FLEET_CSS;
use fixture::{
    CANVAS, MountedApp, by_id, canvas_key, dom_id, flush, has_text, input_mode, render_until,
    with_dom_work,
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
