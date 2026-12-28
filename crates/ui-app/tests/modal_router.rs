#[path = "support/css.rs"]
mod css;
#[path = "support/click.rs"]
mod events;
#[path = "support/inspection.rs"]
mod fixture;
#[path = "support/ipc.rs"]
mod ipc;
#[cfg(any(unix, windows))]
#[path = "support/raw_pty.rs"]
mod raw_pty;
#[path = "support/mod.rs"]
mod support;

use std::{
    ffi::OsStr,
    time::{Duration, Instant},
};

use core_protocol::{ClientRequest, ControlReply, RequestError, ServerEvent, TriageAction};
use daemon::local_ipc::RoutedRequest;
use dioxus::{
    core::{ElementId, Mutation, ScopeId},
    prelude::*,
};
use tokio::io::AsyncWriteExt;
use ui_app::{
    chrome::{
        FOOTER_MODE_CLASS, FOOTER_PASSTHROUGH_MODE_CLASS, InputMode, NEW_TICKET_BUTTON_CLASS,
        StatusFooterBar, StatusFooterBarProps, footer_hints,
    },
    inspection_drawer::{
        DRAWER_MODE_BADGE_CLASS, DRAWER_PASSTHROUGH_BADGE_CLASS, DrawerToolbar, DrawerView,
    },
    modal_router::{
        DRAWER_INPUT_ERROR_CLASS, DRAWER_STREAM_STATUS_CLASS, DRAWER_TERMINAL_PANE_CLASS,
        DRAWER_TERMINAL_PASSTHROUGH_CLASS, DispatchErrorPolicy, PassthroughContext,
        PassthroughKeyAction, can_enter_passthrough_by_click, canvas_mount_key,
        classify_dispatch_error, evaluate_enter_passthrough_key, evaluate_passthrough_key,
        reconcile_passthrough_state,
    },
    pty_input::{PtyInputConfig, PtyInputError},
    ticket_navigation::{NavKeyEvent, TextInputFocus, navigation_direction},
};

use fixture::*;
use ipc::{TestServer, private_endpoint, project_event, project_info, start_server};

const FIRST: &str = "T-001";
const SECOND: &str = "T-002";
const NONE: Modifiers = Modifiers::empty();
const CTRL: Modifiers = Modifiers::CONTROL;
const LOCKS: Modifiers = Modifiers::CAPS_LOCK
    .union(Modifiers::NUM_LOCK)
    .union(Modifiers::SCROLL_LOCK);
const PASSTHROUGH: InputMode = InputMode::PtyPassthrough;

fn char_key(text: &str) -> Key {
    Key::Character(text.into())
}

#[test]
fn tc_35_01_footer_mode_and_exit_hints() {
    assert_eq!(PASSTHROUGH.label(), "PASSTHROUGH PTY MODE");
    for can_navigate in [true, false] {
        for can_create in [true, false] {
            assert_eq!(
                footer_hints(PASSTHROUGH, can_navigate, can_create),
                [("Ctrl+\\", "Exit"), ("Ctrl+Space", "Exit")]
            );
            let (classes, text) = support::render(VirtualDom::new_with_props(
                StatusFooterBar,
                StatusFooterBarProps {
                    mode: PASSTHROUGH,
                    can_navigate,
                    can_create,
                },
            ));
            assert!(
                classes
                    .iter()
                    .any(|class| class == FOOTER_PASSTHROUGH_MODE_CLASS)
            );
            assert!(text.iter().any(|text| text == PASSTHROUGH.label()));
        }
    }
}

#[component]
fn ToolbarFixture(mode: InputMode) -> Element {
    rsx! {
        DrawerToolbar {
            ticket_id: FIRST,
            ticket: None,
            mode,
            view: DrawerView::Split,
            on_view_change: |_| {},
            on_close: |()| {},
            daemon_connected: true,
        }
    }
}

#[test]
fn tc_35_02_toolbar_badge() {
    for (mode, class) in [
        (InputMode::Normal, DRAWER_MODE_BADGE_CLASS),
        (InputMode::ModalOpen, DRAWER_MODE_BADGE_CLASS),
        (PASSTHROUGH, DRAWER_PASSTHROUGH_BADGE_CLASS),
    ] {
        let mut dom = VirtualDom::new_with_props(ToolbarFixture, ToolbarFixtureProps { mode });
        dom.rebuild_to_vec();
        let badge = by_id(&dom, "drawer-input-mode");
        assert_eq!(badge.attr("class"), Some(class));
        assert!(has_text(&dom, mode.label()));
    }
}

#[test]
fn tc_35_03_css_and_test_boundaries() {
    for class in [
        FOOTER_MODE_CLASS,
        FOOTER_PASSTHROUGH_MODE_CLASS,
        DRAWER_PASSTHROUGH_BADGE_CLASS,
        DRAWER_TERMINAL_PANE_CLASS,
        DRAWER_TERMINAL_PASSTHROUGH_CLASS,
        DRAWER_STREAM_STATUS_CLASS,
        DRAWER_INPUT_ERROR_CLASS,
    ]
    .into_iter()
    .flat_map(str::split_whitespace)
    {
        css::assert_class(class);
    }
    css::assert_terminal_animations();

    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut dirs = vec![src.clone()];
    let mut hits = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in dir.read_dir().unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                for (index, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
                    if line.contains("#[cfg(test)]") {
                        hits.push((path.strip_prefix(&src).unwrap().to_owned(), index + 1));
                    }
                }
            }
        }
    }
    assert_eq!(hits, [("ipc.rs".into(), 218)]);
}

#[test]
fn tc_35_04_navigation_keys_are_reserved_for_terminal_input() {
    for key in ["j", "k", "ArrowDown", "ArrowUp"] {
        let event = NavKeyEvent {
            key,
            ctrl: false,
            alt: false,
            meta: false,
            is_composing: false,
            in_text_input: false,
        };
        assert_eq!(navigation_direction(PASSTHROUGH, event), None);
    }
}

const READY: PassthroughContext = PassthroughContext {
    mode: InputMode::Normal,
    drawer_open: true,
    drawer_view: DrawerView::Split,
    daemon_connected: true,
    in_text_input: false,
};

#[test]
fn tc_35_05_entry_in_both_terminal_views_with_lock_modifiers() {
    for drawer_view in [DrawerView::Split, DrawerView::Terminal] {
        for locks in [
            NONE,
            Modifiers::CAPS_LOCK,
            Modifiers::NUM_LOCK,
            Modifiers::SCROLL_LOCK,
            LOCKS,
        ] {
            assert!(evaluate_enter_passthrough_key(
                PassthroughContext {
                    drawer_view,
                    ..READY
                },
                &char_key("i"),
                locks,
                false,
                false,
            ));
        }
    }
}

#[test]
fn tc_35_06_entry_guards() {
    for ctx in [
        PassthroughContext {
            drawer_open: false,
            ..READY
        },
        PassthroughContext {
            drawer_view: DrawerView::Diff,
            ..READY
        },
        PassthroughContext {
            daemon_connected: false,
            ..READY
        },
        PassthroughContext {
            mode: InputMode::ModalOpen,
            ..READY
        },
        PassthroughContext {
            mode: PASSTHROUGH,
            ..READY
        },
        PassthroughContext {
            in_text_input: true,
            ..READY
        },
    ] {
        assert!(!evaluate_enter_passthrough_key(
            ctx,
            &char_key("i"),
            NONE,
            false,
            false
        ));
    }
    for modifier in [
        Modifiers::SHIFT,
        CTRL,
        Modifiers::ALT,
        Modifiers::META,
        Modifiers::SUPER,
        Modifiers::HYPER,
        Modifiers::ALT_GRAPH,
    ] {
        assert!(!evaluate_enter_passthrough_key(
            READY,
            &char_key("i"),
            modifier,
            false,
            false
        ));
    }
    for key in [char_key("I"), char_key("a"), char_key("j"), Key::Enter] {
        assert!(!evaluate_enter_passthrough_key(
            READY, &key, NONE, false, false
        ));
    }
    for (composing, repeating) in [(true, false), (false, true)] {
        assert!(!evaluate_enter_passthrough_key(
            READY,
            &char_key("i"),
            NONE,
            composing,
            repeating
        ));
    }
}

#[test]
fn tc_35_07_click_entry_guards() {
    for mode in [InputMode::Normal, InputMode::ModalOpen, PASSTHROUGH] {
        for view in DrawerView::ALL {
            for drawer_open in [true, false] {
                for connected in [true, false] {
                    assert_eq!(
                        can_enter_passthrough_by_click(mode, drawer_open, view, connected),
                        mode == InputMode::Normal
                            && drawer_open
                            && view != DrawerView::Diff
                            && connected,
                    );
                }
            }
        }
    }
}

#[test]
fn tc_35_08_reserved_exit_chords() {
    for key in [char_key("\\"), char_key(" ")] {
        for modifiers in [CTRL, CTRL | LOCKS] {
            assert_eq!(
                evaluate_passthrough_key(&key, modifiers, false, false),
                PassthroughKeyAction::ExitPassthrough
            );
        }
        for modifiers in [
            NONE,
            CTRL | Modifiers::SHIFT,
            CTRL | Modifiers::ALT,
            Modifiers::ALT,
        ] {
            assert_ne!(
                evaluate_passthrough_key(&key, modifiers, false, false),
                PassthroughKeyAction::ExitPassthrough
            );
        }
    }
}

#[test]
fn tc_35_09_composition_and_repeat() {
    for (key, modifiers) in [
        (char_key("\\"), CTRL),
        (char_key(" "), CTRL),
        (char_key("a"), NONE),
    ] {
        assert_eq!(
            evaluate_passthrough_key(&key, modifiers, true, false),
            PassthroughKeyAction::Composing
        );
    }
    for key in [char_key("\\"), char_key(" ")] {
        assert_eq!(
            evaluate_passthrough_key(&key, CTRL, false, true),
            PassthroughKeyAction::Swallow
        );
    }
    for (key, bytes) in [
        (char_key("a"), &b"a"[..]),
        (Key::Backspace, b"\x7f"),
        (Key::ArrowLeft, b"\x1b[D"),
    ] {
        assert_eq!(
            evaluate_passthrough_key(&key, NONE, false, true),
            PassthroughKeyAction::ForwardBytes(bytes.to_vec())
        );
    }
}

fn terminal_keys() -> [(Key, Modifiers, &'static [u8]); 9] {
    [
        (char_key("j"), NONE, b"j"),
        (char_key("k"), NONE, b"k"),
        (Key::ArrowDown, NONE, b"\x1b[B"),
        (Key::ArrowUp, NONE, b"\x1b[A"),
        (char_key("n"), NONE, b"n"),
        (Key::Enter, NONE, b"\r"),
        (char_key(" "), NONE, b" "),
        (Key::Escape, NONE, b"\x1b"),
        (char_key("c"), CTRL, b"\x03"),
    ]
}

#[test]
fn tc_35_10_forwarding_reuses_pty_encoder() {
    for (key, modifiers, bytes) in terminal_keys().into_iter().chain([
        (Key::Tab, NONE, &b"\t"[..]),
        (Key::Tab, Modifiers::SHIFT, b"\x1b[Z"),
        (Key::ArrowLeft, CTRL, b"\x1b[1;5D"),
        (Key::ArrowRight, NONE, b"\x1b[C"),
        (char_key("a"), Modifiers::ALT, b"\x1ba"),
        (char_key("ế"), NONE, "ế".as_bytes()),
    ]) {
        assert_eq!(
            evaluate_passthrough_key(&key, modifiers, false, false),
            PassthroughKeyAction::ForwardBytes(bytes.to_vec())
        );
    }
    for (key, modifiers) in [
        (Key::F1, NONE),
        (Key::Shift, Modifiers::SHIFT),
        (char_key("a"), CTRL | Modifiers::ALT),
        (char_key("a"), Modifiers::META),
    ] {
        assert_eq!(
            evaluate_passthrough_key(&key, modifiers, false, false),
            PassthroughKeyAction::Swallow
        );
    }
}

#[test]
fn tc_35_11_target_reconciliation() {
    let mut active = None;
    for view in [DrawerView::Split, DrawerView::Terminal] {
        assert_eq!(
            reconcile_passthrough_state(PASSTHROUGH, &mut active, Some(FIRST), view, true, 1),
            PASSTHROUGH
        );
        assert_eq!(active, Some((FIRST.into(), 1)));
    }
    for (mode, id, view, connected, generation, expected) in [
        (
            PASSTHROUGH,
            None,
            DrawerView::Split,
            true,
            1,
            InputMode::Normal,
        ),
        (
            PASSTHROUGH,
            Some(FIRST),
            DrawerView::Split,
            false,
            1,
            InputMode::Normal,
        ),
        (
            PASSTHROUGH,
            Some(SECOND),
            DrawerView::Split,
            true,
            1,
            InputMode::Normal,
        ),
        (
            PASSTHROUGH,
            Some(FIRST),
            DrawerView::Diff,
            true,
            1,
            InputMode::Normal,
        ),
        (
            PASSTHROUGH,
            Some(FIRST),
            DrawerView::Split,
            true,
            2,
            InputMode::Normal,
        ),
        (
            InputMode::ModalOpen,
            Some(FIRST),
            DrawerView::Split,
            true,
            1,
            InputMode::ModalOpen,
        ),
    ] {
        let mut target = active.clone();
        assert_eq!(
            reconcile_passthrough_state(mode, &mut target, id, view, connected, generation),
            expected
        );
        assert!(target.is_none());
    }
}

#[test]
fn tc_35_12_dispatch_error_policy() {
    use PtyInputError::*;
    for error in [
        QueueFull,
        Rejected(RequestError::Busy),
        Rejected(RequestError::InvalidRequest),
    ] {
        assert_eq!(
            classify_dispatch_error(error),
            DispatchErrorPolicy::KeepPassthrough(error.to_string())
        );
    }
    for error in [
        Closed,
        ConnectFailed,
        ReplyLost,
        Cancelled,
        InvalidInput,
        Rejected(RequestError::NotFound),
        Rejected(RequestError::SessionIo),
        Rejected(RequestError::UnsupportedVersion),
        Rejected(RequestError::UnsupportedRequest),
        Rejected(RequestError::HarnessUnavailable),
        Rejected(RequestError::AdmissionCleanupFailed),
    ] {
        assert_eq!(
            classify_dispatch_error(error),
            DispatchErrorPolicy::ExitPassthrough(error.to_string())
        );
    }
}

async fn setup(endpoint: &OsStr) -> (MountedApp, TestServer) {
    MountedApp::hydrate(endpoint, Some("repo-a")).await
}

fn canvas_exists(app: &MountedApp) -> bool {
    find(&app.dom, &[("id", CANVAS)]).is_some()
}

fn assert_mode(app: &MountedApp, expected: InputMode) {
    assert_eq!(*input_mode(app).peek(), expected);
    assert!(has_text(&app.dom, expected.label()));
}

fn change_view(app: &mut MountedApp, view: DrawerView) {
    app.click(
        find(
            &app.dom,
            &[("data-view", view.data_view()), ("type", "button")],
        )
        .unwrap()
        .element_id(&app.dom),
    );
}

fn enter_by_click(app: &mut MountedApp) {
    app.click(dom_id(app, CANVAS));
    assert_mode(app, PASSTHROUGH);
}

fn enter_by_key(app: &mut MountedApp) {
    assert!(app.key(char_key("i")));
    assert_mode(app, PASSTHROUGH);
}

fn reply_ok(command: RoutedRequest) {
    command
        .reply
        .send(ControlReply::Ok { ticket_id: None })
        .unwrap();
}

fn assert_input(request: ClientRequest, target: &str) -> Vec<u8> {
    let ClientRequest::PtyInputBytes {
        ticket_id,
        raw_bytes,
    } = request
    else {
        panic!("expected PTY input");
    };
    assert_eq!(ticket_id, target);
    raw_bytes
}

async fn expect_bytes(server: &mut TestServer, target: &str, expected: &[u8]) {
    let mut actual = Vec::new();
    while actual.len() < expected.len() {
        let request = server.next_request().await;
        actual.extend(assert_input(request.request.clone(), target));
        reply_ok(request);
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn tc_35_13_key_entry_focuses_canvas_from_both_views() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    app.click_row(FIRST);
    let focus = FocusLog::default();
    mount_element(&app.dom, dom_id(&app, CANVAS), focus.clone());
    let TextInputFocus(text_input) = app.dom.in_scope(ScopeId::APP, consume_context);
    for (index, view) in [DrawerView::Split, DrawerView::Terminal]
        .into_iter()
        .enumerate()
    {
        change_view(&mut app, view);
        enter_by_key(&mut app);
        assert_eq!(focus.0.get(), index + 1);
        assert!(!*text_input.peek());
        assert_eq!(
            by_id(&app.dom, "drawer-input-mode").attr("class"),
            Some(DRAWER_PASSTHROUGH_BADGE_CLASS)
        );
        assert!(find(&app.dom, &[("class", FOOTER_PASSTHROUGH_MODE_CLASS)]).is_some());
        server.assert_quiet().await;
        let workspace = app.workspace;
        check_consumed(
            &mut app,
            workspace,
            KeyData {
                modifiers: CTRL,
                ..char_key("\\").into()
            },
        );
    }
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_14_click_focus_and_guarded_entry() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    assert!(!app.key(char_key("i")));
    app.click_row(FIRST);
    change_view(&mut app, DrawerView::Diff);
    assert!(!app.key(char_key("i")));
    change_view(&mut app, DrawerView::Split);
    let TextInputFocus(mut text_input) = app.dom.in_scope(ScopeId::APP, consume_context);
    text_input.set(true);
    assert!(!app.key(char_key("i")));
    text_input.set(false);
    let workspace = app.workspace;
    for (composing, repeating) in [(true, false), (false, true)] {
        assert!(
            dispatch_key(
                &mut app.dom,
                workspace,
                KeyData {
                    composing,
                    repeating,
                    ..char_key("i").into()
                }
            )
            .default_action_enabled()
        );
    }
    assert!(app.key(char_key("n")));
    assert_mode(&app, InputMode::ModalOpen);
    assert!(!app.key(char_key("i")));
    app.click(dom_id(&app, CANVAS));
    assert_mode(&app, InputMode::ModalOpen);
    assert!(app.key(Key::Escape));

    enter_by_click(&mut app);
    check_consumed(
        &mut app,
        workspace,
        KeyData {
            modifiers: CTRL,
            ..char_key(" ").into()
        },
    );
    events::dispatch(&app.dom, dom_id(&app, CANVAS), "focus", (), false);
    flush(&mut app.dom);
    assert_mode(&app, PASSTHROUGH);
    server.assert_quiet().await;
    server.shutdown().await;
    let connected = app.fleet.daemon_connected;
    render_until(&mut app.dom, |_| !*connected.peek()).await;
    app.click(dom_id(&app, CANVAS));
    assert!(!app.key(char_key("i")));
    assert_mode(&app, InputMode::Normal);
}

fn activation_controls(app: &MountedApp) -> [ElementId; 3] {
    [
        find(&app.dom, &[("class", NEW_TICKET_BUTTON_CLASS)]).unwrap(),
        find(&app.dom, &[("type", "button"), ("aria-pressed", "true")])
            .filter(|node| node.attr("id").is_none())
            .unwrap(),
        find(&app.dom, &[("type", "button"), ("aria-expanded", "true")]).unwrap(),
    ]
    .map(|node| node.element_id(&app.dom))
}

#[tokio::test]
async fn modified_activation_keys_keep_their_mode_specific_routing() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    app.click_row(FIRST);
    let [header, filter, collapse] = activation_controls(&app);
    for mode in [InputMode::Normal, InputMode::ModalOpen] {
        input_mode(&app).set(mode);
        flush(&mut app.dom);
        for target in [header, filter, collapse] {
            for key in [Key::Enter, char_key(" ")] {
                let event = dispatch_key(
                    &mut app.dom,
                    target,
                    KeyData {
                        modifiers: Modifiers::ALT,
                        ..key.into()
                    },
                );
                assert!(!event.propagates());
                assert!(event.default_action_enabled());
            }
        }
        assert_mode(&app, mode);
    }
    assert!(app.key(Key::Escape));
    enter_by_click(&mut app);
    for target in [header, filter, collapse] {
        check_consumed(
            &mut app,
            target,
            KeyData {
                modifiers: Modifiers::ALT,
                ..Key::Enter.into()
            },
        );
        check_consumed(
            &mut app,
            target,
            KeyData {
                modifiers: Modifiers::ALT,
                ..char_key(" ").into()
            },
        );
    }
    expect_bytes(&mut server, FIRST, b"\x1b \x1b \x1b ").await;
    assert_mode(&app, PASSTHROUGH);
    server.assert_quiet().await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_15_hotkeys_forward_once_from_canvas_workspace_and_controls() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    app.click_row(FIRST);
    enter_by_key(&mut app);
    for target in [dom_id(&app, CANVAS), app.workspace]
        .into_iter()
        .chain(activation_controls(&app))
    {
        events::dispatch(&app.dom, target, "focus", (), false);
        let mut expected = Vec::new();
        for (key, modifiers, bytes) in terminal_keys() {
            check_consumed(
                &mut app,
                target,
                KeyData {
                    modifiers,
                    ..key.into()
                },
            );
            expected.extend_from_slice(bytes);
        }
        expect_bytes(&mut server, FIRST, &expected).await;
        app.assert_inspected(Some(FIRST));
        assert!(
            find(
                &app.dom,
                &[("data-ticket-id", FIRST), ("aria-current", "true")]
            )
            .is_some()
        );
        assert_mode(&app, PASSTHROUGH);
    }
    server.assert_quiet().await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_16_exits_do_not_send_bytes_and_restore_hotkeys() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    for (key, modifiers, reenter) in [
        (char_key("\\"), CTRL, false),
        (char_key(" "), CTRL | Modifiers::CAPS_LOCK, true),
    ] {
        app.click_row(FIRST);
        enter_by_click(&mut app);
        let [header, filter, collapse] = activation_controls(&app);
        let target = if reenter { collapse } else { header };
        events::dispatch(&app.dom, target, "focus", (), false);
        let focus = app.focus.0.get();
        let event = dispatch_key(
            &mut app.dom,
            target,
            KeyData {
                modifiers,
                composing: true,
                ..key.clone().into()
            },
        );
        assert!(!event.propagates());
        assert!(event.default_action_enabled());
        check_consumed(
            &mut app,
            target,
            KeyData {
                modifiers,
                repeating: true,
                ..key.clone().into()
            },
        );
        assert_mode(&app, PASSTHROUGH);
        check_consumed(&mut app, filter, Key::Enter);
        let first = server.next_request().await;
        assert_eq!(assert_input(first.request.clone(), FIRST), b"\r");
        check_consumed(&mut app, target, char_key(" "));
        canvas_key(&mut app, char_key("queued"));
        check_consumed(
            &mut app,
            target,
            KeyData {
                modifiers,
                ..key.into()
            },
        );
        assert_mode(&app, InputMode::Normal);
        assert_eq!(app.focus.0.get(), focus + 1);

        if reenter {
            enter_by_key(&mut app);
            canvas_key(&mut app, char_key("next"));
            check_consumed(
                &mut app,
                filter,
                KeyData {
                    modifiers: CTRL,
                    ..char_key(" ").into()
                },
            );
            assert_mode(&app, InputMode::Normal);
        }
        // The first answer is still withheld at both exits. Later requests must
        // stay behind it, even if input resumes on the same ticket in the interim.
        server.assert_quiet().await;
        reply_ok(first);
        let expected = if reenter {
            &b" queuednext"[..]
        } else {
            &b" queued"[..]
        };
        expect_bytes(&mut server, FIRST, expected).await;
        server.assert_quiet().await;
        flush(&mut app.dom);

        assert!(app.key(char_key("j")));
        assert!(
            find(
                &app.dom,
                &[("data-ticket-id", SECOND), ("aria-current", "true")]
            )
            .is_some()
        );
        assert!(app.key(char_key("k")));
        assert!(
            find(
                &app.dom,
                &[("data-ticket-id", FIRST), ("aria-current", "true")]
            )
            .is_some()
        );
        assert!(app.key(char_key("n")));
        assert_mode(&app, InputMode::ModalOpen);
        assert!(app.key(Key::Escape));
        assert!(app.key(Key::Escape));
        app.assert_inspected(None);
        server.assert_quiet().await;
    }
    drop(app);
    server.shutdown().await;
}

async fn active_input(app: &mut MountedApp, server: &mut TestServer) -> RoutedRequest {
    app.click_row(FIRST);
    enter_by_click(app);
    canvas_key(app, char_key("x"));
    let command = server.next_request().await;
    assert_eq!(assert_input(command.request.clone(), FIRST), b"x");
    command
}

async fn assert_cancelled_input(mut input: RoutedRequest) {
    // Observe the client's EOF before the daemon's two-second reply deadline.
    tokio::time::timeout(Duration::from_secs(1), input.reply.closed())
        .await
        .expect("the UI must cancel the in-flight command");
}

#[tokio::test]
async fn tc_35_17_drawer_close_cancels_old_target() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    for draining in [false, true] {
        let in_flight = active_input(&mut app, &mut server).await;
        canvas_key(&mut app, char_key("y"));
        if draining {
            canvas_key(
                &mut app,
                KeyData {
                    modifiers: CTRL,
                    ..char_key(" ").into()
                },
            );
            assert_mode(&app, InputMode::Normal);
        }
        let focus = app.focus.0.get();
        assert!(!in_flight.reply.is_closed());
        app.click(dom_id(&app, "drawer-close"));
        app.assert_inspected(None);
        assert_mode(&app, InputMode::Normal);
        assert_eq!(app.focus.0.get(), focus + 1);
        assert!(!app.key(char_key("x")));
        assert_cancelled_input(in_flight).await;
        server.assert_quiet().await;
    }
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_18_disconnect_restores_workspace_focus() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, char_key("y"));
    let focus = app.focus.0.get();
    assert!(!input.reply.is_closed());
    // Overflow the subscriber's broadcast backlog without stopping the server
    // or closing the independent command socket while its reply is withheld.
    for count in 1..=128 {
        server
            .events
            .publish(ServerEvent::ActiveWorktreeCount { count })
            .unwrap();
    }
    with_dom_work(&mut app.dom, assert_cancelled_input(input)).await;
    let mode = input_mode(&app);
    render_until(&mut app.dom, |_| *mode.peek() == InputMode::Normal).await;
    assert!(has_text(&app.dom, "Daemon disconnected"));
    assert_eq!(
        by_id(&app.dom, "drawer-stream-status").attr("role"),
        Some("status")
    );
    assert_eq!(app.focus.0.get(), focus + 1);
    app.assert_inspected(Some(FIRST));
    server.assert_quiet().await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_19_project_change_closes_drawer() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, char_key("y"));
    assert!(!input.reply.is_closed());
    let focus = app.focus.0.get();
    server
        .events
        .publish(project_event(
            Some(project_info("repo-b", "main")),
            vec![],
            2,
        ))
        .unwrap();
    with_dom_work(&mut app.dom, assert_cancelled_input(input)).await;
    render_until(&mut app.dom, |dom| {
        find(dom, &[("id", "inspection-drawer")]).is_none()
    })
    .await;
    assert_mode(&app, InputMode::Normal);
    app.assert_inspected(None);
    assert_eq!(app.focus.0.get(), focus + 1);
    server.assert_quiet().await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_20_ticket_switch_never_retargets_input() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, char_key("y"));
    assert!(!input.reply.is_closed());
    app.click_row(SECOND);
    assert_mode(&app, InputMode::Normal);
    app.assert_inspected(Some(SECOND));
    let _ = app.key(char_key("j"));
    assert!(!app.key(char_key("x")));
    assert_cancelled_input(input).await;
    server.assert_quiet().await;
    enter_by_click(&mut app);
    canvas_key(&mut app, char_key("z"));
    expect_bytes(&mut server, SECOND, b"z").await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_21_terminal_tab_preserves_mode_and_diff_exits() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    let canvas = dom_id(&app, CANVAS);
    change_view(&mut app, DrawerView::Terminal);
    assert_mode(&app, PASSTHROUGH);
    assert_eq!(dom_id(&app, CANVAS), canvas);
    check_consumed(&mut app, canvas, char_key("y"));
    assert!(!input.reply.is_closed());
    let focus = app.focus.0.get();
    change_view(&mut app, DrawerView::Diff);
    assert_mode(&app, InputMode::Normal);
    assert!(!canvas_exists(&app));
    assert!(find(&app.dom, &[("id", "drawer-diff-pane")]).is_some());
    assert_eq!(app.focus.0.get(), focus + 1);
    assert_cancelled_input(input).await;
    server.assert_quiet().await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_22_modal_open_and_unmount_cancel_pending_input() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, char_key("y"));
    assert!(!input.reply.is_closed());
    let start = Instant::now();
    input_mode(&app).set(InputMode::ModalOpen);
    flush(&mut app.dom);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_mode(&app, InputMode::ModalOpen);
    assert_cancelled_input(input).await;
    server.assert_quiet().await;

    assert!(app.key(Key::Escape));
    let input = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, char_key("y"));
    assert!(!input.reply.is_closed());
    let start = Instant::now();
    drop(app);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_cancelled_input(input).await;
    server.assert_quiet().await;
    server.shutdown().await;
}

#[tokio::test]
async fn tc_35_23_body_status_layout_and_resize_after_reconnect() {
    const FRAME: [u8; 10] = [0, 0, 0, 6, 0, 0, 0, 0, 0, 0];
    let (_dir, endpoint) = private_endpoint();
    let mut viewport = MockViewport::bind(&endpoint);
    let (mut app, mut server) = setup(&endpoint).await;
    app.click_row(FIRST);
    assert!(has_text(&app.dom, "Connecting…"));
    let mut stream = viewport.subscriber(FIRST).await;
    stream.write_all(&FRAME).await.unwrap();
    app.wait_for_snapshot("").await;
    assert!(find(&app.dom, &[("id", "drawer-stream-status")]).is_none());
    drop(stream);
    render_until(&mut app.dom, |dom| has_text(dom, "Viewport stream closed")).await;
    let first_focus = FocusLog::default();
    let first_canvas = dom_id(&app, CANVAS);
    mount_element(&app.dom, first_canvas, first_focus.clone());
    expect_resize(&app, &mut server).await;

    server.shutdown().await;
    let connected = app.fleet.daemon_connected;
    let mut mutations = Vec::new();
    render_until_with(
        &mut app.dom,
        |_| !*connected.peek(),
        |dom| {
            for _ in 0..2 {
                mutations.extend(dom.render_immediate_to_vec().edits);
            }
        },
    )
    .await;
    let new_canvas = dom_id(&app, CANVAS);
    assert_ne!(
        first_canvas, new_canvas,
        "the generation must replace the canvas"
    );
    assert!(mutations.iter().any(|edit| matches!(
        edit, Mutation::ReplaceWith { id, .. } | Mutation::Remove { id } if *id == first_canvas
    )));
    assert!(
        mutations.iter().any(|edit| matches!(
            edit, Mutation::NewEventListener { name, id } if name == "mounted" && *id == new_canvas
        )),
        "the renderer must register a fresh mounted listener"
    );
    assert_eq!(
        by_id(&app.dom, "drawer-stream-status").attr("role"),
        Some("status")
    );
    assert!(has_text(&app.dom, "Daemon disconnected"));
    let mut server = start_server(&endpoint, |events| seed_project(events, Some("repo-a")));
    render_until(&mut app.dom, |_| *connected.peek()).await;
    let mut stream = viewport.subscriber(FIRST).await;
    stream
        .write_all(&[128, 0, 0, 7, 0, 0, 0, 0, 0, 0, 16])
        .await
        .unwrap();
    render_until(&mut app.dom, |dom| {
        has_text(dom, "Viewport error: unknown viewport header flags")
    })
    .await;

    enter_by_key(&mut app);
    assert_eq!(
        first_focus.0.get(),
        0,
        "focus must never use the prior mount"
    );
    let workspace = app.workspace;
    check_consumed(
        &mut app,
        workspace,
        KeyData {
            modifiers: CTRL,
            ..char_key("\\").into()
        },
    );
    let new_focus = FocusLog::default();
    assert_eq!(
        dom_id(&app, CANVAS),
        new_canvas,
        "reconnect keeps the new-generation mount"
    );
    mount_element(&app.dom, new_canvas, new_focus.clone());
    enter_by_key(&mut app);
    assert_eq!(new_focus.0.get(), 1);
    assert_ne!(canvas_mount_key(FIRST, 0), canvas_mount_key(FIRST, 1));
    assert_ne!(canvas_mount_key(FIRST, 1), canvas_mount_key(SECOND, 1));
    server.assert_quiet().await;
    expect_resize(&app, &mut server).await;
    check_consumed(
        &mut app,
        workspace,
        KeyData {
            modifiers: CTRL,
            ..char_key(" ").into()
        },
    );
    for view in DrawerView::ALL {
        change_view(&mut app, view);
        assert_eq!(
            by_id(&app.dom, "drawer-panes").attr("class"),
            Some(view.panes_class())
        );
        assert_eq!(canvas_exists(&app), view != DrawerView::Diff);
        assert_eq!(
            find(&app.dom, &[("id", "drawer-diff-pane")]).is_some(),
            view != DrawerView::Terminal
        );
    }
    drop(app);
    server.shutdown().await;
}

async fn expect_resize(app: &MountedApp, server: &mut TestServer) {
    let grid = find(&app.dom, &[("data-terminal-grid", "true")])
        .unwrap()
        .element_id(&app.dom);
    events::resize_event(&app.dom, grid, Some((800.0, 480.0)), (800.0, 480.0));
    let command = server.next_request().await;
    assert!(
        matches!(&command.request, ClientRequest::PtyResize { ticket_id, .. } if ticket_id == FIRST)
    );
    reply_ok(command);
}

#[tokio::test]
async fn tc_35_24_terminal_dispatch_error_restores_normal_and_reports_cause() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let input = active_input(&mut app, &mut server).await;
    let code = RequestError::NotFound;
    input.reply.send(ControlReply::Error { code }).unwrap();
    let wanted = PtyInputError::Rejected(code).to_string();
    let focus = app.focus.0.get();
    render_until(&mut app.dom, |dom| has_text(dom, &wanted)).await;
    assert_mode(&app, InputMode::Normal);
    assert_eq!(app.focus.0.get(), focus + 1);
    assert_eq!(
        by_id(&app.dom, "drawer-input-error").attr("role"),
        Some("alert")
    );
    assert!(has_text(&app.dom, &wanted));
    server.assert_quiet().await;
    enter_by_click(&mut app);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
    canvas_key(&mut app, char_key("z"));
    expect_bytes(&mut server, FIRST, b"z").await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn queue_full_alert_survives_delivery_of_older_input() {
    let (_dir, endpoint) = private_endpoint();
    let mut server = start_server(&endpoint, |events| seed_project(events, Some("repo-a")));
    let mut app = MountedApp::mount_with_context(endpoint, |dom| {
        dom.provide_root_context(PtyInputConfig {
            queue_capacity: 2,
            ..Default::default()
        });
    });
    render_until(&mut app.dom, |dom| {
        find(dom, &[("data-ticket-id", FIRST), ("type", "button")]).is_some()
    })
    .await;
    let first = active_input(&mut app, &mut server).await;
    let warning = PtyInputError::QueueFull.to_string();
    let mut queued = Vec::new();
    // The flush barrier can claim one slot while the first reply is withheld.
    // Fill the available slots regardless of when that task is polled.
    for key in ["a", "b", "c"] {
        canvas_key(&mut app, char_key(key));
        if has_text(&app.dom, &warning) {
            break;
        }
        queued.extend_from_slice(key.as_bytes());
    }
    assert!(!queued.is_empty());
    assert!(has_text(&app.dom, &warning));
    assert_eq!(
        by_id(&app.dom, "drawer-input-error").attr("role"),
        Some("alert")
    );
    assert_mode(&app, PASSTHROUGH);

    reply_ok(first);
    expect_bytes(&mut server, FIRST, &queued).await;
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    flush(&mut app.dom);
    assert!(
        has_text(&app.dom, &warning),
        "old flushes must preserve the newer alert"
    );

    canvas_key(&mut app, char_key("recovered"));
    let recovery = server.next_request().await;
    assert_eq!(assert_input(recovery.request.clone(), FIRST), b"recovered");
    assert!(
        has_text(&app.dom, &warning),
        "admission alone must not clear the alert"
    );
    reply_ok(recovery);
    render_until(&mut app.dom, |dom| {
        find(dom, &[("id", "drawer-input-error")]).is_none()
    })
    .await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn transient_dispatch_rejections_reappear_after_recovery() {
    for code in [RequestError::Busy, RequestError::InvalidRequest] {
        let (_dir, endpoint) = private_endpoint();
        let (mut app, mut server) = setup(&endpoint).await;
        let first = active_input(&mut app, &mut server).await;
        let message = PtyInputError::Rejected(code).to_string();
        first.reply.send(ControlReply::Error { code }).unwrap();
        render_until(&mut app.dom, |dom| has_text(dom, &message)).await;
        assert_mode(&app, PASSTHROUGH);
        assert_eq!(
            by_id(&app.dom, "drawer-input-error").attr("role"),
            Some("alert")
        );

        canvas_key(&mut app, char_key("ok"));
        let success = server.next_request().await;
        assert_eq!(assert_input(success.request.clone(), FIRST), b"ok");
        assert!(has_text(&app.dom, &message));
        reply_ok(success);
        render_until(&mut app.dom, |dom| {
            find(dom, &[("id", "drawer-input-error")]).is_none()
        })
        .await;

        canvas_key(&mut app, char_key("again"));
        let repeated = server.next_request().await;
        assert_eq!(assert_input(repeated.request.clone(), FIRST), b"again");
        repeated.reply.send(ControlReply::Error { code }).unwrap();
        render_until(&mut app.dom, |dom| has_text(dom, &message)).await;
        assert_mode(&app, PASSTHROUGH);
        assert_eq!(
            by_id(&app.dom, "drawer-input-error").attr("role"),
            Some("alert")
        );
        drop(app);
        server.shutdown().await;
    }
}

#[tokio::test]
async fn delayed_transient_rejection_does_not_reappear_after_intentional_exit() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    let code = RequestError::Busy;
    let message = PtyInputError::Rejected(code).to_string();
    let exit_chord = KeyData {
        modifiers: CTRL,
        ..char_key("\\").into()
    };

    // Part 1: delayed Busy arriving while back in Normal must stay suppressed.
    let first = active_input(&mut app, &mut server).await;
    canvas_key(&mut app, exit_chord.clone());
    assert_mode(&app, InputMode::Normal);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
    first.reply.send(ControlReply::Error { code }).unwrap();
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    flush(&mut app.dom);
    assert_mode(&app, InputMode::Normal);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());

    // Part 2: rapid re-entry before the exited session's Busy completes must not resurrect it.
    enter_by_click(&mut app);
    canvas_key(&mut app, char_key("y"));
    let second = server.next_request().await;
    assert_eq!(assert_input(second.request.clone(), FIRST), b"y");
    canvas_key(&mut app, exit_chord);
    assert_mode(&app, InputMode::Normal);
    enter_by_key(&mut app);
    assert_mode(&app, PASSTHROUGH);
    second.reply.send(ControlReply::Error { code }).unwrap();
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    flush(&mut app.dom);
    assert_mode(&app, PASSTHROUGH);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());

    // A rejection belonging to the new passthrough session must still surface.
    canvas_key(&mut app, char_key("z"));
    let third = server.next_request().await;
    assert_eq!(assert_input(third.request.clone(), FIRST), b"z");
    third.reply.send(ControlReply::Error { code }).unwrap();
    render_until(&mut app.dom, |dom| has_text(dom, &message)).await;
    assert_mode(&app, PASSTHROUGH);
    assert_eq!(
        by_id(&app.dom, "drawer-input-error").attr("role"),
        Some("alert")
    );
    drop(app);
    server.shutdown().await;
}

#[test]
fn tc_35_25_resize_worker_shares_bounded_cleanup() {
    let source = include_str!("../src/terminal_canvas.rs");
    assert!(source.contains("join_worker_bounded(worker, \"fleet-ui-pty-resize-cleanup\")"));
    assert!(!source.contains("worker.is_finished()"));
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn tc_35_26_mounted_app_round_trip_through_native_daemon_pty() {
    let expected = b"jkn\x1bhelloagain";
    let mut live =
        raw_pty::LiveDaemon::start(private_endpoint(), FIRST, expected.len(), |events| {
            seed_project(events, Some("repo-a"));
        })
        .await;
    let mut app = MountedApp::connect(&live.endpoint).await;
    app.click_row(FIRST);
    render_until(&mut app.dom, |dom| canvas_has_text(dom, "PTY ready")).await;

    enter_by_key(&mut app);
    for key in [
        char_key("j"),
        char_key("k"),
        char_key("n"),
        Key::Escape,
        char_key("hello"),
    ] {
        canvas_key(&mut app, key);
    }
    canvas_key(
        &mut app,
        KeyData {
            modifiers: CTRL,
            ..char_key("\\").into()
        },
    );
    assert_mode(&app, InputMode::Normal);
    assert!(app.key(char_key("j")));
    assert!(
        find(
            &app.dom,
            &[("data-ticket-id", SECOND), ("aria-current", "true")]
        )
        .is_some()
    );
    assert!(app.key(char_key("k")));
    assert!(
        find(
            &app.dom,
            &[("data-ticket-id", FIRST), ("aria-current", "true")]
        )
        .is_some()
    );

    enter_by_click(&mut app);
    canvas_key(&mut app, char_key("again"));
    canvas_key(
        &mut app,
        KeyData {
            modifiers: CTRL,
            ..char_key(" ").into()
        },
    );
    assert_mode(&app, InputMode::Normal);
    assert_eq!(
        with_dom_work(&mut app.dom, live.observed_bytes()).await,
        expected
    );
    let bytes: Vec<_> = live
        .requests()
        .into_iter()
        .flat_map(|request| assert_input(request, FIRST))
        .collect();
    assert_eq!(bytes, expected);
    live.assert_quiet().await;
    drop(app);
    live.stop().await;
}

async fn expect_footer_abort(server: &mut TestServer) {
    let request = server.next_request().await;
    assert_eq!(
        request.request,
        ClientRequest::TriageAction {
            ticket_id: FIRST.into(),
            action: TriageAction::AbortTicket,
        },
    );
    reply_ok(request);
}

#[tokio::test]
async fn tc_37_03_exit_intentionally_callback_is_guarded_to_passthrough() {
    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = setup(&endpoint).await;
    app.click_row(FIRST);
    let abort = "drawer-action-abort";
    let focus = app.focus.0.get();

    for mode in [InputMode::Normal, InputMode::ModalOpen] {
        // Deliver the click even with the modal overlay present to exercise the router guard.
        input_mode(&app).set(mode);
        flush(&mut app.dom);
        app.click(dom_id(&app, abort));
        assert_eq!(*input_mode(&app).peek(), mode);
        assert_eq!(app.focus.0.get(), focus);
        expect_footer_abort(&mut server).await;
        render_until(&mut app.dom, |dom| has_text(dom, "Abort requested.")).await;
    }

    input_mode(&app).set(InputMode::Normal);
    flush(&mut app.dom);
    enter_by_click(&mut app);
    canvas_key(&mut app, char_key("x"));
    let input = server.next_request().await;
    assert_eq!(assert_input(input.request, FIRST), b"x");
    let code = RequestError::Busy;
    input.reply.send(ControlReply::Error { code }).unwrap();
    let warning = PtyInputError::Rejected(code).to_string();
    render_until(&mut app.dom, |dom| has_text(dom, &warning)).await;
    assert_mode(&app, PASSTHROUGH);
    let focus = app.focus.0.get();

    app.click(dom_id(&app, abort));
    assert_mode(&app, InputMode::Normal);
    assert_eq!(app.focus.0.get(), focus + 1);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
    expect_footer_abort(&mut server).await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_37_04_footer_click_exit_drains_queued_pty_bytes_and_suppresses_stale_alert() {
    for first_reply in [
        ControlReply::Ok { ticket_id: None },
        ControlReply::Error {
            code: RequestError::Busy,
        },
    ] {
        let (_dir, endpoint) = private_endpoint();
        let (mut app, mut server) = setup(&endpoint).await;
        let first = active_input(&mut app, &mut server).await;
        for key in ["queue", "d"] {
            canvas_key(&mut app, char_key(key));
        }

        events::click(&app.dom, dom_id(&app, "drawer-action-abort"));
        assert_eq!(*input_mode(&app).peek(), InputMode::Normal);
        flush(&mut app.dom);
        expect_footer_abort(&mut server).await;
        first.reply.send(first_reply).unwrap();
        expect_bytes(&mut server, FIRST, b"queued").await;
        with_dom_work(&mut app.dom, server.assert_quiet()).await;
        assert_mode(&app, InputMode::Normal);
        assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
        drop(app);
        server.shutdown().await;
    }
}

#[test]
fn tc_109_12_evaluate_passthrough_key_chords_precedence_and_defaults() {
    use PassthroughKeyAction::*;
    use core_protocol::{KeyChord, parse_keybindings_toml};
    use ui_app::modal_router::evaluate_passthrough_key_with_bindings;

    let shift = Modifiers::SHIFT;
    for (key, modifiers, expected) in [
        (char_key("V"), CTRL | shift | LOCKS, Paste),
        (Key::Insert, shift, Paste),
        (char_key("v"), Modifiers::META, Paste),
        (char_key("C"), CTRL | shift, Copy),
        (char_key("c"), Modifiers::SUPER, Copy),
        (char_key("v"), CTRL, ForwardBytes(vec![0x16])),
        (char_key(" "), CTRL, ExitPassthrough),
    ] {
        assert_eq!(
            evaluate_passthrough_key(&key, modifiers, false, false),
            expected
        );
        assert_eq!(
            evaluate_passthrough_key(&key, modifiers, true, false),
            Composing
        );
        if !matches!(expected, ForwardBytes(_)) {
            assert_eq!(
                evaluate_passthrough_key(&key, modifiers, false, true),
                Swallow
            );
        }
    }

    let mut custom =
        parse_keybindings_toml("[terminal]\npaste = ['Ctrl+V']\nexit_passthrough = ['Alt+X']")
            .unwrap()
            .terminal;
    let evaluate = |key, modifiers, bindings: &core_protocol::TerminalKeybindings| {
        evaluate_passthrough_key_with_bindings(&char_key(key), modifiers, false, false, bindings)
    };
    assert_eq!(evaluate("v", CTRL, &custom), Paste);
    assert_eq!(evaluate(" ", CTRL, &custom), Swallow);
    assert_eq!(evaluate("x", Modifiers::ALT, &custom), ExitPassthrough);
    custom
        .exit_passthrough
        .push(KeyChord::parse("Ctrl+V").unwrap());
    assert_eq!(evaluate("v", CTRL, &custom), ExitPassthrough);
    custom.exit_passthrough.pop();
    custom.copy.push(KeyChord::parse("Ctrl+V").unwrap());
    assert_eq!(evaluate("v", CTRL, &custom), Paste);
}

fn clipboard_key(key: &str) -> KeyData {
    KeyData {
        modifiers: CTRL | Modifiers::SHIFT,
        ..char_key(key).into()
    }
}

async fn receive_paste(server: &mut TestServer) -> Vec<u8> {
    let RoutedRequest { request, reply } = server.next_request().await;
    let raw_bytes = assert_input(request, FIRST);
    assert!(raw_bytes.len() <= ui_app::pty_input::MAX_PTY_INPUT_BYTES);
    reply.send(ControlReply::Ok { ticket_id: None }).unwrap();
    raw_bytes
}

#[tokio::test]
async fn tc_109_13_mounted_app_keyboard_paste_and_copy_with_injectable_clipboard() {
    use ui_app::clipboard::SelectionReader;

    let (_dir, endpoint) = private_endpoint();
    let mut server = start_server(&endpoint, |events| seed_project(events, Some("repo-a")));
    let clipboard = MemoryClipboard::default();
    let selection = MemoryClipboard::default();
    let reader = SelectionReader::from_fn({
        let selection = selection.clone();
        move || std::future::ready(selection.text())
    });
    let mut app =
        MountedApp::connect_with(&endpoint, Default::default(), clipboard.service(), reader).await;
    app.click_row(FIRST);
    enter_by_click(&mut app);

    let prefix = "a".repeat(4095);
    clipboard.set(Some([prefix.as_str(), "é\r\nend\n"].concat()));
    canvas_key(&mut app, clipboard_key("V"));
    assert!(receive_paste(&mut server).await == prefix.as_bytes());
    assert!(receive_paste(&mut server).await == "é\rend\r".as_bytes());

    for empty in [None, Some(String::new())] {
        clipboard.set(empty);
        canvas_key(&mut app, clipboard_key("V"));
        with_dom_work(&mut app.dom, server.assert_quiet()).await;
        assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());
    }

    selection.set(Some("selection fixture".into()));
    canvas_key(&mut app, clipboard_key("C"));
    render_until(&mut app.dom, |_| {
        clipboard.text().as_deref() == Some("selection fixture")
    })
    .await;
    selection.set(Some(String::new()));
    canvas_key(&mut app, clipboard_key("C"));
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    assert!(clipboard.text().as_deref() == Some("selection fixture"));

    let first = active_input(&mut app, &mut server).await;
    let blocks: Vec<_> = ('A'..='Z')
        .cycle()
        .take(67)
        .map(|ch| ch.to_string().repeat(4096))
        .collect();
    clipboard.set(Some(blocks.concat()));
    canvas_key(&mut app, clipboard_key("V"));
    let warning = PtyInputError::QueueFull.to_string();
    assert!(has_text(&app.dom, &warning));
    assert_eq!(
        by_id(&app.dom, "drawer-input-error").attr("role"),
        Some("alert")
    );
    assert_mode(&app, PASSTHROUGH);
    reply_ok(first);

    let mut accepted = 0;
    while let Ok(bytes) =
        tokio::time::timeout(Duration::from_secs(1), receive_paste(&mut server)).await
    {
        assert!(
            bytes == blocks[accepted].as_bytes(),
            "paste chunk out of order"
        );
        accepted += 1;
    }
    assert!(
        (63..=64).contains(&accepted),
        "unexpected number of admitted chunks"
    );
    flush(&mut app.dom);
    assert!(has_text(&app.dom, &warning));
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_109_14_dom_paste_guard_isolation_and_abort_controller_cleanup() {
    use ui_app::{
        modal_router::TerminalPasteDispatcher,
        terminal_canvas::{DomPasteRequest, DomPasteStatus},
    };

    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    let paste = app
        .dom
        .in_scope(ScopeId::APP, consume_context::<TerminalPasteDispatcher>);
    let generation = 0_u64; // This fixture has never reconnected.
    let emit = |ticket: &str, listener_generation, epoch| {
        paste.request.call((
            ticket.into(),
            listener_generation,
            epoch,
            DomPasteRequest::Payload(b"dom\r\npaste".to_vec()),
        ))
    };

    assert_eq!(
        emit(FIRST, generation, *paste.epoch.peek()),
        DomPasteStatus::Obsolete
    );
    enter_by_click(&mut app);
    let first_epoch = *paste.epoch.peek();
    assert_eq!(
        emit(SECOND, generation, first_epoch),
        DomPasteStatus::Obsolete
    );
    assert_eq!(
        emit(FIRST, generation + 1, first_epoch),
        DomPasteStatus::Obsolete
    );

    canvas_key(
        &mut app,
        KeyData {
            modifiers: CTRL,
            ..char_key(" ").into()
        },
    );
    assert_eq!(
        emit(FIRST, generation, first_epoch),
        DomPasteStatus::Obsolete
    );
    input_mode(&app).set(InputMode::ModalOpen);
    flush(&mut app.dom);
    assert_eq!(
        emit(FIRST, generation, first_epoch),
        DomPasteStatus::Obsolete
    );
    input_mode(&app).set(InputMode::Normal);
    flush(&mut app.dom);
    enter_by_click(&mut app);
    let second_epoch = *paste.epoch.peek();
    assert_ne!(first_epoch, second_epoch);
    assert_eq!(
        emit(FIRST, generation, first_epoch),
        DomPasteStatus::Obsolete
    );

    app.click_row(SECOND);
    enter_by_click(&mut app);
    assert_eq!(
        emit(FIRST, generation, second_epoch),
        DomPasteStatus::Obsolete
    );
    app.click_row(FIRST);
    enter_by_click(&mut app);
    assert_eq!(
        emit(FIRST, generation, second_epoch),
        DomPasteStatus::Obsolete
    );

    let before_unmount = *paste.epoch.peek();
    app.click(dom_id(&app, "drawer-close"));
    assert!(find(&app.dom, &[("id", CANVAS)]).is_none());
    assert_eq!(
        emit(FIRST, generation, before_unmount),
        DomPasteStatus::Obsolete
    );
    app.click_row(FIRST);
    enter_by_click(&mut app);
    assert_eq!(
        emit(FIRST, generation, before_unmount),
        DomPasteStatus::Obsolete
    );
    with_dom_work(&mut app.dom, server.assert_quiet()).await;

    assert_eq!(
        emit(FIRST, generation, *paste.epoch.peek()),
        DomPasteStatus::Accepted
    );
    assert!(receive_paste(&mut server).await == b"dom\rpaste");
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn dom_paste_rejections_and_transport_errors_are_payload_free() {
    use ui_app::{
        modal_router::TerminalPasteDispatcher,
        terminal_canvas::{DomPasteRequest, DomPasteStatus},
    };

    let (_dir, endpoint) = private_endpoint();
    let (mut app, mut server) = MountedApp::hydrate(&endpoint, Some("repo-a")).await;
    app.click_row(FIRST);
    enter_by_click(&mut app);
    let paste = app
        .dom
        .in_scope(ScopeId::APP, consume_context::<TerminalPasteDispatcher>);
    let epoch = *paste.epoch.peek();
    let request = |epoch, message| paste.request.call((FIRST.into(), 0, epoch, message));
    let mut invalid = b"synthetic-private-token".to_vec();
    invalid.push(0xff);
    for body in [Vec::new(), invalid] {
        assert_eq!(
            request(epoch, DomPasteRequest::Payload(body)),
            DomPasteStatus::Invalid
        );
    }
    assert_eq!(
        request(epoch.wrapping_sub(1), DomPasteRequest::DeliveryFailed),
        DomPasteStatus::Obsolete
    );
    flush(&mut app.dom);
    assert!(find(&app.dom, &[("id", "drawer-input-error")]).is_none());

    assert_eq!(
        request(epoch, DomPasteRequest::DeliveryFailed),
        DomPasteStatus::Accepted
    );
    flush(&mut app.dom);
    assert_eq!(
        by_id(&app.dom, "drawer-input-error").attr("role"),
        Some("alert")
    );
    assert!(has_text(&app.dom, "Terminal paste could not be delivered."));
    assert!(!has_text(&app.dom, "synthetic-private-token"));
    assert_mode(&app, PASSTHROUGH);
    with_dom_work(&mut app.dom, server.assert_quiet()).await;
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn tc_109_15_malformed_keybindings_renders_non_blocking_status_warning() {
    use core_protocol::load_keybindings_with_reader;

    let (_dir, endpoint) = private_endpoint();
    let mut server = start_server(&endpoint, |events| seed_project(events, Some("repo-a")));
    let result = load_keybindings_with_reader(std::path::Path::new("fixture-home"), |_| {
        Ok(Some("[terminal]\npaste = [!".into()))
    });
    let clipboard = MemoryClipboard::default();
    clipboard.set(Some("default paste".into()));
    let mut app =
        MountedApp::connect_with(&endpoint, result, clipboard.service(), empty_selection()).await;
    let warning = by_id(&app.dom, "keybindings-config-warning");
    assert_eq!(warning.attr("role"), Some("status"));
    assert_eq!(warning.attr("class"), Some(DRAWER_STREAM_STATUS_CLASS));
    app.click_row(FIRST);
    enter_by_click(&mut app);
    canvas_key(&mut app, clipboard_key("V"));
    assert!(receive_paste(&mut server).await == b"default paste");
    canvas_key(
        &mut app,
        KeyData {
            modifiers: CTRL,
            ..char_key(" ").into()
        },
    );
    assert_mode(&app, InputMode::Normal);
    drop(app);
    server.shutdown().await;
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn tc_109_16_live_daemon_pty_multi_chunk_paste_round_trip() {
    let prefix = "a".repeat(4095);
    let suffix = "🔑".repeat(260);
    let expected = [prefix.as_str(), "é\r", suffix.as_str(), "\rz"].concat();
    let clipboard = MemoryClipboard::default();
    clipboard.set(Some(
        [prefix.as_str(), "é\r\n", suffix.as_str(), "\nz"].concat(),
    ));
    let mut live =
        raw_pty::LiveDaemon::start(private_endpoint(), FIRST, expected.len(), |events| {
            seed_project(events, Some("repo-a"));
        })
        .await;
    let mut app = MountedApp::connect_with(
        &live.endpoint,
        Default::default(),
        clipboard.service(),
        empty_selection(),
    )
    .await;
    app.click_row(FIRST);
    render_until(&mut app.dom, |dom| canvas_has_text(dom, "PTY ready")).await;
    enter_by_key(&mut app);
    canvas_key(&mut app, clipboard_key("V"));
    let bytes = with_dom_work(&mut app.dom, live.observed_bytes()).await;
    assert!(
        bytes == expected.as_bytes(),
        "native PTY received different bytes"
    );
    let requests = live.requests();
    assert_eq!(requests.len(), 2);
    let mut forwarded = Vec::new();
    for request in requests {
        let raw_bytes = assert_input(request, FIRST);
        assert!(str::from_utf8(&raw_bytes).is_ok());
        forwarded.extend(raw_bytes);
    }
    assert!(forwarded == expected.as_bytes());
    live.assert_quiet().await;
    drop(app);
    live.stop().await;
}
