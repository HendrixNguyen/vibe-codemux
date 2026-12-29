#[path = "support/click.rs"]
mod events;
#[allow(dead_code)]
#[path = "support/inspection.rs"]
mod fixture;
#[path = "support/ipc.rs"]
mod ipc;

use std::ffi::OsString;

use core_protocol::{
    AuthReadiness, AuthSessionInfo, AuthSessionState, ClientRequest, ControlReply, ProjectInfo,
    RequestError, TerminalKeybindings,
};
use daemon::local_ipc::viewport::ViewportServer;
use dioxus::{
    dioxus_core::{DynamicNode, ElementId},
    prelude::*,
};
use tokio::sync::oneshot;
use ui_app::{
    auth_modal::{AuthTerminalKeyAction, evaluate_auth_terminal_key},
    chrome::InputMode,
    create_ticket::SubmitState,
    fleet_state::use_fleet_ui_state,
    shell::ControlEndpoint,
    spawn_modal::{SpawnContext, SpawnTicketModal},
    terminal_canvas::{
        DomPasteRequest, DomPasteStatus, TERMINAL_LINK_CLASS, TerminalDomPasteDispatcher,
    },
};

use fixture::{
    KeyData, MemoryClipboard, MountedApp, by_id, check_consumed, dom_id, find, flush, has_text,
    input_mode, render_until, with_dom_work,
};
use ipc::{TestServer, private_endpoint, project_event, project_info, start_server};

const CANVAS: &str = "auth-terminal-canvas";
const OAUTH: &str = "https://example.invalid/oauth";
const OK: ControlReply = ControlReply::Ok { ticket_id: None };
const CLEANUP_ERROR: &str = "The daemon could not confirm sign-in terminal cleanup.";

fn project(readiness: AuthReadiness) -> ProjectInfo {
    let mut project = project_info("auth-fixture", "main");
    let default = project.harnesses["codex"].clone();
    let mut codex = default.clone();
    codex.auth_readiness = readiness;
    codex.supports_in_app_login = true;
    let mut gemini = codex.clone();
    gemini.binary = "agy".into();
    gemini.auth_readiness = AuthReadiness::Unknown;
    let mut missing = default.clone();
    missing.binary = "claude".into();
    missing.available = false;
    missing.auth_readiness = AuthReadiness::NotInstalled;
    let mut custom = default;
    custom.binary = "./fixture".into();
    project.harnesses = [
        ("codex".into(), codex),
        ("gemini-cli".into(), gemini),
        ("claude-code".into(), missing),
        ("custom".into(), custom),
    ]
    .into();
    project
}

fn publish_project(server: &TestServer, readiness: AuthReadiness, revision: u64) {
    server
        .events
        .publish(project_event(
            Some(project(readiness)),
            Vec::new(),
            revision,
        ))
        .unwrap();
}

fn session(harness: &str, seq: u64, state: AuthSessionState) -> AuthSessionInfo {
    AuthSessionInfo {
        session_id: format!("auth:{seq}"),
        harness_id: harness.into(),
        state,
    }
}

async fn mount(
    endpoint: OsString,
    with_tickets: bool,
) -> (MountedApp, TestServer, MemoryClipboard) {
    let server = start_server(&endpoint, |publisher| {
        publisher
            .publish(project_event(
                Some(project(AuthReadiness::NotSignedIn)),
                vec![],
                1,
            ))
            .unwrap();
        if with_tickets {
            for number in [1, 2] {
                publisher
                    .publish_current_ticket(fixture::working_ticket(number))
                    .unwrap();
            }
        }
    });
    let clipboard = MemoryClipboard::default();
    let mut app = MountedApp::mount_with_context(endpoint, |dom| {
        dom.provide_root_context(clipboard.service());
        dom.provide_root_context(ui_app::clipboard::SelectionReader::from_fn(|| async {
            Some(OAUTH.into())
        }));
    });
    render_until(&mut app.dom, |dom| {
        find(dom, &[("id", "open-harness-setup")])
            .is_some_and(|button| button.bool_attr("disabled") == Some(false))
            && (!with_tickets || find(dom, &[("aria-current", "true")]).is_some())
    })
    .await;
    (app, server, clipboard)
}

fn exists(dom: &VirtualDom, id: &str) -> bool {
    find(dom, &[("id", id)]).is_some()
}

fn click(app: &mut MountedApp, id: &str) {
    app.click(dom_id(app, id));
}

fn form(app: &mut MountedApp, id: &str, event: &str, value: &str) {
    events::dispatch(&app.dom, dom_id(app, id), event, value.to_owned(), true);
    flush(&mut app.dom);
}

async fn reply(
    app: &mut MountedApp,
    server: &mut TestServer,
    expected: ClientRequest,
    reply: ControlReply,
) {
    let request = with_dom_work(&mut app.dom, server.next_request_for("auth request")).await;
    assert_eq!(request.request, expected);
    request.reply.send(reply).unwrap();
}

async fn sign_in(
    app: &mut MountedApp,
    server: &mut TestServer,
    button: &str,
    harness: &str,
    seq: u64,
) -> AuthSessionInfo {
    let info = session(harness, seq, AuthSessionState::Running);
    click(app, button);
    reply(
        app,
        server,
        ClientRequest::StartAuthSession {
            harness_id: harness.into(),
        },
        ControlReply::AuthSessionStarted {
            session: info.clone(),
        },
    )
    .await;
    server
        .events
        .publish_auth_session(Some(info.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    info
}

fn key(text: &str, modifiers: Modifiers) -> KeyData {
    KeyData {
        modifiers,
        ..Key::Character(text.into()).into()
    }
}

#[tokio::test]
async fn tc_114_11_spawn_sign_in_keeps_the_headless_draft_mounted() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    assert!(app.key(Key::Character("n".into())));
    let sign_in_visible =
        |dom: &VirtualDom| exists(dom, "spawn-sign-in") && exists(dom, "spawn-refresh-auth");
    assert!(sign_in_visible(&app.dom));
    form(&mut app, "spawn-harness", "change", "gemini-cli");
    assert!(sign_in_visible(&app.dom));
    for selection in ["claude-code", "custom"] {
        form(&mut app, "spawn-harness", "change", selection);
        assert!(!exists(&app.dom, "spawn-sign-in"));
    }
    form(&mut app, "spawn-harness", "change", "codex");
    publish_project(&server, AuthReadiness::Ready, 2);
    render_until(&mut app.dom, |dom| !exists(dom, "spawn-sign-in")).await;
    publish_project(&server, AuthReadiness::NotSignedIn, 3);
    render_until(&mut app.dom, sign_in_visible).await;

    form(&mut app, "spawn-title", "input", "Keep this title");
    form(&mut app, "spawn-prompt", "input", "Keep this prompt");
    form(&mut app, "spawn-mode", "change", "headless");
    let guard = by_id(&app.dom, "spawn-auth-action-slot");
    assert!(
        guard
            .find(&app.dom, &|node| node.attr("id")
                == Some("spawn-guard-sign-in"))
            .is_some()
    );
    let title = dom_id(&app, "spawn-title");
    let info = sign_in(&mut app, &mut server, "spawn-guard-sign-in", "codex", 1).await;
    assert_eq!(dom_id(&app, "spawn-title"), title);
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(0) },
            ..info
        }))
        .unwrap();
    publish_project(&server, AuthReadiness::Ready, 4);
    render_until(&mut app.dom, |dom| {
        has_text(dom, "Exited (code 0)") && has_text(dom, "Ready")
    })
    .await;
    click(&mut app, "auth-terminal-close");
    assert!(!exists(&app.dom, CANVAS));
    assert_eq!(input_mode(&app)(), InputMode::ModalOpen);
    assert_eq!(
        by_id(&app.dom, "spawn-title").attr("value"),
        Some("Keep this title")
    );
    assert_eq!(
        by_id(&app.dom, "spawn-prompt").attr("value"),
        Some("Keep this prompt")
    );
    assert_eq!(
        by_id(&app.dom, "spawn-submit").bool_attr("disabled"),
        Some(false)
    );
    assert!(!exists(&app.dom, "spawn-headless-auth-guard"));
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_11_existing_auth_action_slot_takes_precedence() {
    fn slot_fixture() -> Element {
        let ControlEndpoint(endpoint) = consume_context();
        let fleet = use_fleet_ui_state(endpoint.clone());
        let submission = use_signal(SubmitState::default);
        let context = SpawnContext::from_project(&project(AuthReadiness::NotSignedIn));
        rsx! {
            SpawnTicketModal {
                endpoint, fleet, context, submission, project_revision: 1,
                on_close: |_| {}, on_created: |_| {}, on_sign_in: Some(EventHandler::new(|_: String| {})),
                auth_action_slot: Some(rsx! { span { id: "custom-auth-action", "Custom action" } }),
            }
        }
    }
    let (_directory, endpoint) = private_endpoint();
    let mut dom = VirtualDom::new(slot_fixture);
    dom.provide_root_context(ControlEndpoint(endpoint));
    dom.rebuild_to_vec();
    let mode = by_id(&dom, "spawn-mode").element_id(&dom);
    events::dispatch(&dom, mode, "change", "headless".to_owned(), true);
    flush(&mut dom);
    let slot = by_id(&dom, "spawn-auth-action-slot");
    assert!(
        slot.find(&dom, &|node| node.attr("id") == Some("custom-auth-action"))
            .is_some()
    );
    assert!(!exists(&dom, "spawn-guard-sign-in"));
}

#[tokio::test]
async fn tc_114_12_harness_setup_works_without_tickets() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    assert!(app.fleet.tickets.peek().is_empty());
    click(&mut app, "open-harness-setup");
    assert!(exists(&app.dom, "harness-setup-heading"));
    for (id, status, disabled) in [
        ("codex", "not_signed_in", false),
        ("gemini-cli", "unknown", false),
        ("claude-code", "not_installed", true),
        ("custom", "unknown", true),
    ] {
        let row = by_id(&app.dom, &format!("harness-row-{id}"));
        assert!(
            row.find(&app.dom, &|node| node.attr("data-auth-readiness")
                == Some(status))
                .is_some()
        );
        assert!(exists(&app.dom, &format!("harness-refresh-{id}")));
        assert_eq!(
            by_id(&app.dom, &format!("harness-sign-in-{id}")).bool_attr("disabled"),
            Some(disabled)
        );
    }
    for label in [
        "Codex CLI",
        "Not signed in",
        "Auth unknown",
        "Not installed",
    ] {
        assert!(has_text(&app.dom, label), "missing {label}");
    }
    for (button, harness_id) in [
        ("harness-setup-refresh-all", None),
        ("harness-refresh-gemini-cli", Some("gemini-cli".into())),
    ] {
        click(&mut app, button);
        reply(
            &mut app,
            &mut server,
            ClientRequest::RefreshHarnessAuth { harness_id },
            OK,
        )
        .await;
        render_until(&mut app.dom, |dom| {
            by_id(dom, "harness-setup-refresh-all").bool_attr("disabled") == Some(false)
        })
        .await;
    }
    assert!(app.key(Key::Escape));
    assert_eq!(input_mode(&app)(), InputMode::Normal);
    assert!(!exists(&app.dom, "harness-setup-heading"));

    click(&mut app, "open-harness-setup");
    sign_in(
        &mut app,
        &mut server,
        "harness-sign-in-gemini-cli",
        "gemini-cli",
        1,
    )
    .await;
    assert!(exists(&app.dom, "harness-setup-heading"));
    click(&mut app, "auth-terminal-close");
    reply(
        &mut app,
        &mut server,
        ClientRequest::StopAuthSession {
            session_id: "auth:1".into(),
        },
        OK,
    )
    .await;
    render_until(&mut app.dom, |dom| !exists(dom, CANVAS)).await;
    assert!(app.key(Key::Escape));
    assert_eq!(input_mode(&app)(), InputMode::Normal);
    server.shutdown().await;
}

async fn expect_input(app: &mut MountedApp, server: &mut TestServer, bytes: &[u8]) {
    reply(
        app,
        server,
        ClientRequest::AuthPtyInputBytes {
            session_id: "auth:1".into(),
            raw_bytes: bytes.to_vec(),
        },
        OK,
    )
    .await;
}

fn element_scope(
    dom: &VirtualDom,
    vnode: &VNode,
    scope: ScopeId,
    element: ElementId,
) -> Option<ScopeId> {
    if (0..vnode.dynamic_attrs.len())
        .any(|index| vnode.mounted_dynamic_attribute(index, dom) == Some(element))
    {
        return Some(scope);
    }
    vnode
        .dynamic_nodes
        .iter()
        .enumerate()
        .find_map(|(index, node)| match node {
            DynamicNode::Component(component) => {
                let child = component.mounted_scope(index, vnode, dom)?;
                element_scope(dom, child.root_node(), child.id(), element)
            }
            DynamicNode::Fragment(nodes) => nodes
                .iter()
                .find_map(|node| element_scope(dom, node, scope, element)),
            _ => None,
        })
}

#[tokio::test]
async fn tc_114_13_mounted_auth_dom_paste_routes_normalized_bytes_to_the_session() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    server
        .events
        .publish_auth_session(Some(session("codex", 1, AuthSessionState::Running)))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    assert_eq!(
        by_id(&app.dom, CANVAS).attr("data-ticket-id"),
        Some("auth:1")
    );
    let root = app.dom.base_scope();
    let scope = element_scope(&app.dom, root.root_node(), root.id(), dom_id(&app, CANVAS))
        .expect("mounted auth canvas scope");
    let status = app.dom.in_scope(scope, || {
        let TerminalDomPasteDispatcher(dispatch) = consume_context();
        dispatch.call(DomPasteRequest::Payload(b"first\r\nsecond\r\n".to_vec()))
    });
    assert_eq!(status, DomPasteStatus::Accepted);
    expect_input(&mut app, &mut server, b"first\rsecond\r").await;
    // The exact auth request above is the only input the server should receive.
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_13_terminal_owns_keys_paste_resize_links_and_stop() {
    let (_directory, endpoint) = private_endpoint();
    let viewport = ViewportServer::bind(&endpoint).unwrap();
    let terminal = viewport.registry().register("auth:1", 24, 80).unwrap();
    let next_viewport = viewport.registry().register("auth:2", 24, 80).unwrap();
    next_viewport
        .feed(format!("\x1b]8;;{OAUTH}\x07Waiting for sign-in\x1b]8;;\x07\r\n").as_bytes())
        .unwrap();
    terminal
        .feed(format!("\x1b]8;;{OAUTH}\x07Open sign-in\x1b]8;;\x07\r\n").as_bytes())
        .unwrap();
    let (close_viewport, closed) = oneshot::channel();
    let view_task = tokio::spawn(viewport.run(async {
        let _ = closed.await;
    }));
    let (mut app, mut server, clipboard) = mount(endpoint, false).await;
    let info = session("codex", 1, AuthSessionState::Running);
    server
        .events
        .publish_auth_session(Some(info.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| {
        find(
            dom,
            &[("data-link-url", OAUTH), ("class", TERMINAL_LINK_CLASS)],
        )
        .is_some()
    })
    .await;
    let canvas = dom_id(&app, CANVAS);
    let focus = fixture::FocusLog::default();
    fixture::mount_element(&app.dom, canvas, focus.clone());
    flush(&mut app.dom);
    assert_eq!(focus.0.get(), 1);
    assert_eq!(
        by_id(&app.dom, CANVAS).attr("data-terminal-canvas"),
        Some("true")
    );

    check_consumed(&mut app, canvas, Key::Escape);
    expect_input(&mut app, &mut server, b"\x1b").await;
    assert!(exists(&app.dom, CANVAS));
    check_consumed(&mut app, canvas, Key::Character("x".into()));
    expect_input(&mut app, &mut server, b"x").await;

    clipboard.set(Some("clip\n".into()));
    check_consumed(
        &mut app,
        canvas,
        key("v", Modifiers::CONTROL | Modifiers::SHIFT),
    );
    expect_input(&mut app, &mut server, b"clip\r").await;
    clipboard.set(Some("menu".into()));
    let event = events::dispatch(&app.dom, canvas, "contextmenu", (), true);
    assert!(!event.default_action_enabled());
    expect_input(&mut app, &mut server, b"menu").await;
    let grid = by_id(&app.dom, CANVAS)
        .find(&app.dom, &|node| {
            node.attr("data-terminal-grid") == Some("true")
        })
        .unwrap()
        .element_id(&app.dom);
    events::resize_event(&app.dom, grid, Some((788.0, 541.0)), (788.0, 541.0));
    reply(
        &mut app,
        &mut server,
        ClientRequest::AuthPtyResize {
            session_id: "auth:1".into(),
            rows: 30,
            cols: 101,
        },
        OK,
    )
    .await;

    check_consumed(&mut app, canvas, key("\\", Modifiers::CONTROL));
    let stop = with_dom_work(&mut app.dom, server.next_request_for("auth stop")).await;
    assert_eq!(
        stop.request,
        ClientRequest::StopAuthSession {
            session_id: "auth:1".into()
        }
    );
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(0) },
            ..info
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
    stop.reply.send(OK).unwrap();
    render_until(&mut app.dom, |dom| !exists(dom, CANVAS)).await;

    let next = session("codex", 2, AuthSessionState::Running);
    server
        .events
        .publish_auth_session(Some(next.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| {
        find(dom, &[("data-link-url", OAUTH)]).is_some()
    })
    .await;
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(0) },
            ..next
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
    // The receiver can decode a frame after the separate control event is rendered.
    let final_link = "https://example.invalid/finished";
    next_viewport
        .feed(format!("\x1b]8;;{final_link}\x07Finished\x1b]8;;\x07\r\n").as_bytes())
        .unwrap();
    render_until(&mut app.dom, |dom| {
        find(dom, &[("data-link-url", final_link)]).is_some()
    })
    .await;
    let canvas = dom_id(&app, CANVAS);
    check_consumed(
        &mut app,
        canvas,
        key("c", Modifiers::CONTROL | Modifiers::SHIFT),
    );
    assert_eq!(clipboard.text().as_deref(), Some(OAUTH));
    check_consumed(&mut app, canvas, Key::Escape);
    assert!(!exists(&app.dom, CANVAS));
    assert_eq!(input_mode(&app)(), InputMode::Normal);
    close_viewport.send(()).unwrap();
    view_task.await.unwrap().unwrap();
    server.shutdown().await;
}

#[test]
fn tc_114_13_key_policy_honors_composition_repeat_and_exit_bindings() {
    use AuthTerminalKeyAction::*;
    let bindings = TerminalKeybindings::default();
    let escape = Key::Escape;
    let backslash = Key::Character("\\".into());
    for (running, key, modifiers, composing, repeat, expected) in [
        (
            true,
            &escape,
            Modifiers::empty(),
            false,
            false,
            ForwardBytes(vec![27]),
        ),
        (true, &escape, Modifiers::empty(), true, false, Composing),
        (
            true,
            &backslash,
            Modifiers::CONTROL,
            false,
            false,
            StopAndClose,
        ),
        (true, &backslash, Modifiers::CONTROL, false, true, Swallow),
        (
            false,
            &escape,
            Modifiers::empty(),
            false,
            false,
            CloseExited,
        ),
        (false, &escape, Modifiers::empty(), false, true, Swallow),
    ] {
        assert_eq!(
            evaluate_auth_terminal_key(running, key, modifiers, composing, repeat, &bindings),
            expected
        );
    }
}

#[tokio::test]
async fn tc_114_14_recovers_from_command_errors_and_disconnect_with_hotkey_isolation() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, true).await;
    let board_selection = |app: &MountedApp| {
        find(&app.dom, &[("aria-current", "true")])
            .unwrap()
            .attr("data-ticket-id")
            .unwrap()
            .to_owned()
    };
    let initial = board_selection(&app);
    click(&mut app, "open-harness-setup");
    for (code, message) in [
        (
            RequestError::Busy,
            "The daemon is busy. Try signing in again when the current operation finishes.",
        ),
        (
            RequestError::HarnessUnavailable,
            "Install the harness on the daemon's PATH, then refresh auth and try again.",
        ),
    ] {
        click(&mut app, "harness-sign-in-codex");
        reply(
            &mut app,
            &mut server,
            ClientRequest::StartAuthSession {
                harness_id: "codex".into(),
            },
            ControlReply::Error { code },
        )
        .await;
        render_until(&mut app.dom, |dom| has_text(dom, message)).await;
        assert!(!has_text(&app.dom, "Opening…"));
        assert_eq!(
            by_id(&app.dom, "harness-sign-in-codex").bool_attr("disabled"),
            Some(false)
        );
    }
    for with_auth in [false, true] {
        if with_auth {
            sign_in(&mut app, &mut server, "harness-sign-in-codex", "codex", 1).await;
        }
        for key in ["n", "j", "k", "i"] {
            app.key(Key::Character(key.into()));
        }
        assert_eq!(board_selection(&app), initial);
        app.assert_inspected(None);
        assert!(!exists(&app.dom, "spawn-ticket-heading"));
        server.assert_quiet().await;
    }
    server.shutdown().await;
    render_until(&mut app.dom, |dom| has_text(dom, "Session ended")).await;
    assert!(has_text(
        &app.dom,
        "Disconnected from the daemon. Reconnect to resume an active sign-in."
    ));
    let canvas = dom_id(&app, CANVAS);
    check_consumed(&mut app, canvas, Key::Escape);
    assert!(!exists(&app.dom, CANVAS));
    assert!(exists(&app.dom, "harness-setup-heading"));
    assert!(app.key(Key::Escape));
    assert_eq!(input_mode(&app)(), InputMode::Normal);
}

#[tokio::test]
async fn tc_114_14_stop_cleanup_failure_survives_either_event_order() {
    for exit_first in [true, false] {
        let (_directory, endpoint) = private_endpoint();
        let (mut app, mut server, _) = mount(endpoint, false).await;
        click(&mut app, "open-harness-setup");
        let first = sign_in(&mut app, &mut server, "harness-sign-in-codex", "codex", 1).await;
        click(&mut app, "auth-terminal-close");
        let stop = with_dom_work(&mut app.dom, server.next_request_for("auth stop")).await;
        assert_eq!(
            stop.request,
            ClientRequest::StopAuthSession {
                session_id: first.session_id.clone(),
            }
        );
        render_until(&mut app.dom, |dom| has_text(dom, "Stopping…")).await;
        let publish_exit = || {
            server
                .events
                .publish_auth_session(Some(AuthSessionInfo {
                    state: AuthSessionState::Exited { exit_code: Some(0) },
                    ..first.clone()
                }))
                .unwrap();
        };
        if exit_first {
            publish_exit();
            render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
        }
        stop.reply
            .send(ControlReply::Error {
                code: RequestError::SessionIo,
            })
            .unwrap();
        render_until(&mut app.dom, |dom| has_text(dom, CLEANUP_ERROR)).await;
        if !exit_first {
            assert!(has_text(&app.dom, "Signing in…"));
            publish_exit();
            render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
        }
        assert!(has_text(&app.dom, CLEANUP_ERROR));
        click(&mut app, "auth-terminal-close");
        assert!(!exists(&app.dom, CANVAS));
        assert!(!has_text(&app.dom, CLEANUP_ERROR));
        server.shutdown().await;
    }
}

#[tokio::test]
async fn tc_114_14_late_start_reply_leaves_a_dismissed_overlay_closed() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    click(&mut app, "open-harness-setup");
    click(&mut app, "harness-sign-in-codex");
    let delayed = with_dom_work(&mut app.dom, server.next_request_for("auth start")).await;
    assert_eq!(
        delayed.request,
        ClientRequest::StartAuthSession {
            harness_id: "codex".into()
        }
    );

    let info = session("codex", 1, AuthSessionState::Running);
    server
        .events
        .publish_auth_session(Some(info.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(0) },
            ..info.clone()
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
    click(&mut app, "auth-terminal-close");
    assert!(!exists(&app.dom, CANVAS));
    assert!(has_text(&app.dom, "Opening…"));

    delayed
        .reply
        .send(ControlReply::AuthSessionStarted { session: info })
        .unwrap();
    render_until(&mut app.dom, |dom| !has_text(dom, "Opening…")).await;
    assert!(!exists(&app.dom, CANVAS));
    assert_eq!(
        by_id(&app.dom, "harness-sign-in-codex").bool_attr("disabled"),
        Some(false)
    );
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_14_late_cleanup_failure_leaves_a_dismissed_overlay_closed() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    let info = session("codex", 1, AuthSessionState::Running);
    server
        .events
        .publish_auth_session(Some(info.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    click(&mut app, "auth-terminal-close");
    let stop = with_dom_work(&mut app.dom, server.next_request_for("auth stop")).await;
    assert_eq!(
        stop.request,
        ClientRequest::StopAuthSession {
            session_id: info.session_id.clone(),
        }
    );
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: None },
            ..info
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Session ended")).await;
    click(&mut app, "auth-terminal-close");
    stop.reply
        .send(ControlReply::Error {
            code: RequestError::SessionIo,
        })
        .unwrap();
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    assert!(!exists(&app.dom, CANVAS));
    assert!(!has_text(&app.dom, CLEANUP_ERROR));
    assert_eq!(input_mode(&app)(), InputMode::Normal);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_14_fresh_input_recovers_after_a_fatal_delivery_error() {
    const INPUT_ERROR: &str = "Daemon rejected PTY input (SessionIo)";
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, clipboard) = mount(endpoint, false).await;
    server
        .events
        .publish_auth_session(Some(session("codex", 1, AuthSessionState::Running)))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    let canvas = dom_id(&app, CANVAS);
    check_consumed(&mut app, canvas, Key::Character("x".into()));
    let failed = with_dom_work(&mut app.dom, server.next_request_for("first auth input")).await;
    assert_eq!(
        failed.request,
        ClientRequest::AuthPtyInputBytes {
            session_id: "auth:1".into(),
            raw_bytes: b"x".to_vec(),
        }
    );
    check_consumed(&mut app, canvas, Key::Character("y".into()));
    failed
        .reply
        .send(ControlReply::Error {
            code: RequestError::SessionIo,
        })
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, INPUT_ERROR)).await;
    assert!(has_text(&app.dom, "Signing in…"));
    assert!((app.fleet.daemon_connected)());
    with_dom_work(&mut app.dom, server.assert_quiet()).await;

    clipboard.set(Some("fresh".into()));
    check_consumed(
        &mut app,
        canvas,
        key("v", Modifiers::CONTROL | Modifiers::SHIFT),
    );
    expect_input(&mut app, &mut server, b"fresh").await;
    render_until(&mut app.dom, |dom| !has_text(dom, INPUT_ERROR)).await;
    assert!(has_text(&app.dom, "Signing in…"));
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_14_exit_before_stop_reply_does_not_disable_the_next_session() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, mut server, _) = mount(endpoint, false).await;
    click(&mut app, "open-harness-setup");
    let first = sign_in(&mut app, &mut server, "harness-sign-in-codex", "codex", 1).await;
    click(&mut app, "auth-terminal-close");
    let delayed = with_dom_work(&mut app.dom, server.next_request_for("first auth stop")).await;
    assert_eq!(
        delayed.request,
        ClientRequest::StopAuthSession {
            session_id: first.session_id.clone()
        }
    );
    render_until(&mut app.dom, |dom| has_text(dom, "Stopping…")).await;
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(0) },
            ..first
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 0)")).await;
    click(&mut app, "auth-terminal-close");
    let second = sign_in(&mut app, &mut server, "harness-sign-in-codex", "codex", 2).await;

    delayed
        .reply
        .send(ControlReply::Error {
            code: RequestError::SessionIo,
        })
        .unwrap();
    let canvas = dom_id(&app, CANVAS);
    check_consumed(&mut app, canvas, Key::Escape);
    reply(
        &mut app,
        &mut server,
        ClientRequest::AuthPtyInputBytes {
            session_id: second.session_id.clone(),
            raw_bytes: vec![0x1b],
        },
        OK,
    )
    .await;
    assert_eq!(
        by_id(&app.dom, "auth-terminal-close").bool_attr("disabled"),
        Some(false)
    );
    assert!(!has_text(&app.dom, CLEANUP_ERROR));
    click(&mut app, "auth-terminal-close");
    reply(
        &mut app,
        &mut server,
        ClientRequest::StopAuthSession {
            session_id: second.session_id,
        },
        OK,
    )
    .await;
    render_until(&mut app.dom, |dom| !exists(dom, CANVAS)).await;
    server.shutdown().await;
}

#[tokio::test]
async fn tc_114_14_dismissing_an_exit_reveals_another_clients_running_session() {
    let (_directory, endpoint) = private_endpoint();
    let (mut app, server, _) = mount(endpoint.clone(), false).await;
    let first = session("codex", 1, AuthSessionState::Running);
    server
        .events
        .publish_auth_session(Some(first.clone()))
        .unwrap();
    render_until(&mut app.dom, |dom| exists(dom, CANVAS)).await;
    server
        .events
        .publish_auth_session(Some(AuthSessionInfo {
            state: AuthSessionState::Exited { exit_code: Some(8) },
            ..first
        }))
        .unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, "Exited (code 8)")).await;

    let second = session("gemini-cli", 2, AuthSessionState::Running);
    server.events.publish_auth_session(Some(second)).unwrap();
    let mut other = MountedApp::mount(endpoint);
    let second_visible =
        |dom: &VirtualDom| find(dom, &[("id", CANVAS), ("data-ticket-id", "auth:2")]).is_some();
    render_until(&mut other.dom, second_visible).await;
    let retained = app.fleet.auth_session;
    render_until(&mut app.dom, |dom| {
        has_text(dom, "Exited (code 8)")
            && retained
                .peek()
                .as_ref()
                .is_some_and(|wire| wire.session_id == "auth:2")
    })
    .await;
    click(&mut app, "auth-terminal-close");
    render_until(&mut app.dom, second_visible).await;
    assert_eq!(input_mode(&app)(), InputMode::ModalOpen);
    drop(other);
    server.shutdown().await;
}
