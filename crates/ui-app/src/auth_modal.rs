use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    rc::Rc,
};

use core_protocol::{
    AuthSessionInfo, AuthSessionState, ClientRequest, ControlReply, ProjectHarness, RequestError,
    TerminalKeybindings, Vt100Snapshot,
};
use dioxus::prelude::*;

use crate::{
    badges::{AuthReadinessBadge, FAILED_TEXT, HarnessPill, auth_readiness_style},
    clipboard::{ClipboardService, SelectionReader},
    control_command::{COMMAND_TIMEOUT, CommandError, send_command, send_command_from_ui},
    create_ticket::refresh_harness_auth_from_ui,
    fleet_state::FleetUiState,
    pty_input::{PtyTargetKind, encode_key, matches_key_chord},
    spawn_modal::{MODAL_BACKDROP_CLASS, MODAL_PANEL_CLASS, MODAL_REFRESH_BUTTON_CLASS},
    terminal_canvas::{DomPasteRequest, DomPasteStatus, Vt100TerminalCanvas},
    terminal_input::{
        PtyInputController, clipboard_paste, copy_terminal_selection, deliver_dom_paste,
        use_input_controller,
    },
    viewport_stream::use_viewport_stream,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthCommandError {
    Rejected(RequestError),
    ConnectFailed,
    ReplyLost,
}

impl From<CommandError> for AuthCommandError {
    fn from(error: CommandError) -> Self {
        match error {
            CommandError::InvalidRequest => Self::Rejected(RequestError::InvalidRequest),
            CommandError::ConnectFailed => Self::ConnectFailed,
            CommandError::ReplyLost => Self::ReplyLost,
        }
    }
}

fn start_reply(
    reply: Result<ControlReply, CommandError>,
    harness_id: &str,
) -> Result<AuthSessionInfo, AuthCommandError> {
    match reply? {
        ControlReply::AuthSessionStarted { session }
            if session.harness_id == harness_id
                && session.state == AuthSessionState::Running
                && session
                    .session_id
                    .strip_prefix("auth:")
                    .is_some_and(|seq| seq.parse::<u64>().is_ok()) =>
        {
            Ok(session)
        }
        ControlReply::Error { code } => Err(AuthCommandError::Rejected(code)),
        _ => Err(AuthCommandError::ReplyLost),
    }
}

fn stop_reply(reply: Result<ControlReply, CommandError>) -> Result<(), AuthCommandError> {
    match reply? {
        ControlReply::Ok { ticket_id: None } => Ok(()),
        ControlReply::Error { code } => Err(AuthCommandError::Rejected(code)),
        _ => Err(AuthCommandError::ReplyLost),
    }
}

pub async fn send_start_auth_session(
    endpoint: &OsStr,
    harness_id: String,
) -> Result<AuthSessionInfo, AuthCommandError> {
    let request = ClientRequest::StartAuthSession {
        harness_id: harness_id.clone(),
    };
    start_reply(
        send_command(endpoint, request, COMMAND_TIMEOUT).await,
        &harness_id,
    )
}

pub async fn send_stop_auth_session(
    endpoint: &OsStr,
    session_id: String,
) -> Result<(), AuthCommandError> {
    stop_reply(
        send_command(
            endpoint,
            ClientRequest::StopAuthSession { session_id },
            COMMAND_TIMEOUT,
        )
        .await,
    )
}

pub(crate) async fn start_auth_session_from_ui(
    endpoint: OsString,
    harness_id: String,
) -> Result<AuthSessionInfo, AuthCommandError> {
    let request = ClientRequest::StartAuthSession {
        harness_id: harness_id.clone(),
    };
    start_reply(send_command_from_ui(endpoint, request).await, &harness_id)
}

pub(crate) async fn stop_auth_session_from_ui(
    endpoint: OsString,
    session_id: String,
) -> Result<(), AuthCommandError> {
    stop_reply(send_command_from_ui(endpoint, ClientRequest::StopAuthSession { session_id }).await)
}

pub fn format_auth_error(error: &AuthCommandError) -> &'static str {
    match error {
        AuthCommandError::Rejected(RequestError::Busy) => {
            "The daemon is busy. Try signing in again when the current operation finishes."
        }
        AuthCommandError::Rejected(RequestError::HarnessUnavailable) => {
            "Install the harness on the daemon's PATH, then refresh auth and try again."
        }
        AuthCommandError::Rejected(RequestError::UnsupportedRequest) => {
            "In-app sign-in requires a selected project and a supported harness on the daemon's PATH."
        }
        AuthCommandError::Rejected(RequestError::NotFound) => {
            "The sign-in session has already ended."
        }
        AuthCommandError::ConnectFailed => {
            "Could not connect to the daemon. Reconnect and try again."
        }
        AuthCommandError::ReplyLost => {
            "The daemon's sign-in reply was lost. Check the current session before retrying."
        }
        AuthCommandError::Rejected(RequestError::SessionIo) => {
            "The daemon could not complete the sign-in terminal operation."
        }
        AuthCommandError::Rejected(_) => "The daemon rejected the sign-in request.",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthTerminalKeyAction {
    Composing,
    StopAndClose,
    CloseExited,
    Paste,
    Copy,
    ForwardBytes(Vec<u8>),
    Swallow,
}

pub fn evaluate_auth_terminal_key(
    running: bool,
    key: &Key,
    modifiers: Modifiers,
    is_composing: bool,
    is_auto_repeating: bool,
    bindings: &TerminalKeybindings,
) -> AuthTerminalKeyAction {
    use AuthTerminalKeyAction::*;
    let matches = |chord| matches_key_chord(chord, key, modifiers);
    if is_composing {
        return if running { Composing } else { Swallow };
    }
    let stop = modifiers
        .difference(Modifiers::CAPS_LOCK | Modifiers::NUM_LOCK | Modifiers::SCROLL_LOCK)
        == Modifiers::CONTROL
        && matches!(key, Key::Character(value) if value == "\\");
    let shortcut = if running && (stop || bindings.exit_passthrough.iter().any(matches)) {
        StopAndClose
    } else if running && bindings.paste.iter().any(matches) {
        Paste
    } else if bindings.copy.iter().any(matches) {
        Copy
    } else if !running && *key == Key::Escape && modifiers.is_empty() {
        CloseExited
    } else if running {
        return encode_key(key, modifiers, false).map_or(Swallow, ForwardBytes);
    } else {
        return Swallow;
    };
    if is_auto_repeating { Swallow } else { shortcut }
}

#[component]
pub fn HarnessSetupModal(
    endpoint: OsString,
    fleet: FleetUiState,
    harnesses: BTreeMap<String, ProjectHarness>,
    project_revision: u64,
    auth_session_busy: bool,
    starting_harness: Option<String>,
    start_error: Option<String>,
    on_sign_in: EventHandler<String>,
    on_close: EventHandler<()>,
) -> Element {
    let connected = (fleet.daemon_connected)();
    let mut refreshing = use_signal(|| false);
    let mut refresh_error = use_signal(|| None);
    let on_refresh = use_callback(move |harness: Option<String>| {
        if *refreshing.peek() || !*fleet.daemon_connected.peek() || project_revision == 0 {
            return;
        }
        let endpoint = endpoint.clone();
        refreshing.set(true);
        refresh_error.set(None);
        spawn(async move {
            let result = refresh_harness_auth_from_ui(endpoint, harness).await;
            refreshing.set(false);
            refresh_error.set(
                result
                    .err()
                    .map(|error| format_auth_error(&AuthCommandError::Rejected(error))),
            );
        });
    });
    let can_refresh = connected && project_revision != 0 && !refreshing();
    rsx! {
        div { class: MODAL_BACKDROP_CLASS,
            div {
                class: MODAL_PANEL_CLASS,
                role: "dialog",
                aria_modal: "true",
                aria_labelledby: "harness-setup-heading",
                div { class: "mb-4 flex flex-wrap items-center justify-between gap-2",
                    h2 {
                        id: "harness-setup-heading", class: "text-lg font-semibold", tabindex: "-1",
                        onmounted: move |event| async move { let _ = event.set_focus(true).await; },
                        "Harness Setup"
                    }
                    div { class: "flex items-center gap-2",
                        button {
                            id: "harness-setup-refresh-all", class: MODAL_REFRESH_BUTTON_CLASS, r#type: "button",
                            disabled: !can_refresh,
                            onclick: move |_| on_refresh.call(None),
                            "Refresh all"
                        }
                        button {
                            id: "harness-setup-close", class: MODAL_REFRESH_BUTTON_CLASS, r#type: "button",
                            onclick: move |_| on_close.call(()),
                            "Close"
                        }
                    }
                }
                if refreshing() {
                    p { role: "status", class: "text-xs text-zinc-400", "Checking auth…" }
                }
                if let Some(error) = refresh_error() {
                    p { role: "alert", class: FAILED_TEXT, "{error}" }
                }
                if let Some(error) = start_error {
                    p { role: "alert", class: FAILED_TEXT, "{error}" }
                }
                div { class: "space-y-3",
                    for (id, harness) in harnesses {
                        HarnessSetupRow {
                            key: "{id}", id: id.clone(), harness, can_refresh,
                            connected,
                            busy: auth_session_busy || starting_harness.is_some(),
                            starting: starting_harness.as_ref() == Some(&id),
                            on_refresh, on_sign_in,
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn HarnessSetupRow(
    id: String,
    harness: ProjectHarness,
    connected: bool,
    busy: bool,
    starting: bool,
    can_refresh: bool,
    on_refresh: EventHandler<Option<String>>,
    on_sign_in: EventHandler<String>,
) -> Element {
    let title = if !connected {
        "Connect to the daemon to sign in."
    } else if !harness.available
        || harness.auth_readiness == core_protocol::AuthReadiness::NotInstalled
    {
        "Install this harness on the daemon's PATH."
    } else if !harness.supports_in_app_login {
        "This harness does not support in-app sign-in."
    } else if busy {
        "Wait for the current sign-in session to finish."
    } else {
        "Open an interactive sign-in terminal."
    };
    let can_sign_in = connected
        && harness.available
        && harness.auth_readiness != core_protocol::AuthReadiness::NotInstalled
        && harness.supports_in_app_login
        && !busy;
    let refresh_id = id.clone();
    rsx! {
        div { id: "harness-row-{id}", class: "flex flex-wrap items-center justify-between gap-2 rounded-md border border-zinc-700 p-3",
            div { class: "min-w-0 space-y-1",
                div { class: "flex flex-wrap items-center gap-2",
                    HarnessPill { harness_id: id.clone() }
                    AuthStatus { readiness: harness.auth_readiness }
                }
                p { class: "truncate font-mono text-xs text-zinc-500", "{harness.binary}" }
            }
            div { class: "flex items-center gap-2",
                button {
                    id: "harness-refresh-{id}", class: MODAL_REFRESH_BUTTON_CLASS, r#type: "button",
                    disabled: !can_refresh,
                    onclick: move |_| on_refresh.call(Some(refresh_id.clone())),
                    "Refresh auth"
                }
                button {
                    id: "harness-sign-in-{id}", class: MODAL_REFRESH_BUTTON_CLASS, r#type: "button",
                    disabled: !can_sign_in, title,
                    onclick: move |_| { if can_sign_in { on_sign_in.call(id.clone()); } },
                    if starting { "Opening…" } else { "Sign in" }
                }
            }
        }
    }
}

#[component]
fn AuthStatus(readiness: core_protocol::AuthReadiness) -> Element {
    rsx! {
        span { class: "inline-flex items-center gap-1.5 text-xs text-zinc-300",
            AuthReadinessBadge { readiness }
            {auth_readiness_style(readiness).0}
        }
    }
}

#[component]
pub fn AuthTerminalModal(
    endpoint: OsString,
    fleet: FleetUiState,
    session: AuthSessionInfo,
    stopping: bool,
    stop_error: Option<String>,
    on_stop_and_close: EventHandler<String>,
    on_close_exited: EventHandler<()>,
) -> Element {
    let running = session.state == AuthSessionState::Running;
    let generation = (fleet.connection_generation)();
    let can_input = running && !stopping && (fleet.daemon_connected)();
    let snapshot = use_auth_viewport(endpoint.clone(), fleet, &session.session_id, running);
    let close_id = session.session_id.clone();
    let close = use_callback(move |()| {
        if !running {
            on_close_exited.call(());
        } else if !stopping {
            on_stop_and_close.call(close_id.clone());
        }
    });
    let terminal = use_auth_terminal_input(
        endpoint.clone(),
        fleet,
        &session.session_id,
        running,
        can_input,
        close,
    );
    let status = match session.state {
        AuthSessionState::Running if stopping => "Stopping…".into(),
        AuthSessionState::Running => "Signing in…".into(),
        AuthSessionState::Exited {
            exit_code: Some(code),
        } => format!("Exited (code {code})"),
        AuthSessionState::Exited { exit_code: None } => "Session ended".into(),
    };
    let readiness = fleet
        .project_snapshot
        .read()
        .as_ref()
        .and_then(|snapshot| snapshot.project.as_ref())
        .and_then(|project| project.harnesses.get(&session.harness_id))
        .map(|harness| harness.auth_readiness)
        .unwrap_or_default();
    rsx! {
        div { class: MODAL_BACKDROP_CLASS,
            div {
                class: "flex max-h-full w-full flex-col overflow-hidden rounded-xl border border-zinc-700 bg-zinc-900 shadow-xl",
                style: "max-width: 56rem; height: 75vh;",
                role: "dialog", aria_modal: "true", aria_labelledby: "auth-terminal-heading",
                onkeydown: move |event: KeyboardEvent| {
                    if event.key() == Key::Escape || event.modifiers().ctrl() {
                        terminal.keydown.call(event);
                    }
                },
                div { class: "flex flex-wrap items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2",
                    div { class: "flex flex-wrap items-center gap-2",
                        h2 { id: "auth-terminal-heading", class: "font-semibold", "Auth Terminal" }
                        HarnessPill { harness_id: session.harness_id }
                        span { id: "auth-terminal-status", role: "status", class: "text-xs text-zinc-300", "{status}" }
                    }
                    button {
                        id: "auth-terminal-close", class: MODAL_REFRESH_BUTTON_CLASS, r#type: "button",
                        disabled: running && stopping,
                        onclick: move |_| close.call(()),
                        "Close"
                    }
                }
                if running {
                    p { class: "px-4 py-1 text-xs text-zinc-400", "Ctrl+Click links · Ctrl+\\ or Close to stop" }
                }
                if let Some(error) = stop_error.or_else(|| terminal.error.read().clone()) {
                    p { role: "alert", class: "{FAILED_TEXT} px-4 py-1", "{error}" }
                }
                div { class: "min-h-0 min-w-0 flex-1 overflow-hidden",
                    Vt100TerminalCanvas {
                        snapshot,
                        ticket_id: if running { session.session_id } else { String::new() },
                        endpoint,
                        canvas_id: Some("auth-terminal-canvas"),
                        target_kind: PtyTargetKind::AuthSession,
                        passthrough_active: can_input,
                        paste_epoch: generation,
                        on_dom_paste: Some(terminal.dom_paste),
                        on_context_paste: Some(terminal.paste),
                        on_keydown: Some(terminal.keydown),
                        on_mounted: Some(EventHandler::new(move |event: MountedEvent| {
                            spawn(async move { let _ = event.set_focus(true).await; });
                        })),
                    }
                }
                div { class: "flex flex-wrap items-center justify-between gap-2 border-t border-zinc-800 px-4 py-2",
                    p { class: "text-xs text-zinc-400", "Ephemeral session · No ticket or Git worktree created" }
                    AuthStatus { readiness }
                }
            }
        }
    }
}

fn use_auth_viewport(
    endpoint: OsString,
    fleet: FleetUiState,
    id: &str,
    running: bool,
) -> ReadSignal<Option<Vt100Snapshot>> {
    let mut subscribed = use_signal(|| running.then(|| id.to_owned()));
    let generation = use_hook(|| *fleet.connection_generation.peek());
    let target = use_memo(move || {
        if (fleet.connection_generation)() == generation {
            subscribed()
        } else {
            None
        }
    });
    let id = id.to_owned();
    use_effect(use_reactive((&running, &id), move |(running, id)| {
        if running && subscribed.peek().is_none() {
            subscribed.set(Some(id));
        }
    }));
    let stream = use_viewport_stream(
        endpoint,
        target.into(),
        fleet.daemon_connected,
        fleet.connection_generation,
    );
    // The control exit event can arrive before the viewport reader consumes
    // the final frame. Keep the subscription until it reaches EOF or unmounts.
    let mut snapshot = use_signal(|| None);
    use_effect(move || {
        if let Some(frame) = (stream.snapshot)() {
            snapshot.set(Some(frame));
        }
    });
    snapshot.into()
}

struct AuthTerminalInput {
    error: ReadSignal<Option<String>>,
    paste: Callback<()>,
    dom_paste: Callback<(u64, DomPasteRequest), DomPasteStatus>,
    keydown: Callback<KeyboardEvent>,
}

fn use_auth_terminal_input(
    endpoint: OsString,
    fleet: FleetUiState,
    id: &str,
    running: bool,
    can_input: bool,
    close: Callback<()>,
) -> AuthTerminalInput {
    let input = use_input_controller(PtyTargetKind::AuthSession);
    let mut error = use_signal(|| None);
    let generation = (fleet.connection_generation)();
    let id = id.to_owned();
    use_effect({
        let input = input.clone();
        use_reactive(
            (&can_input, &id, &generation),
            move |(active, id, generation)| {
                let mut input = input.borrow_mut();
                input.cancel();
                input.active_target = active.then_some((id, generation));
            },
        )
    });
    let current =
        move || *fleet.daemon_connected.peek() && *fleet.connection_generation.peek() == generation;
    let send = use_callback(move |chunks: Vec<Vec<u8>>| {
        if can_input && current() {
            let delivery = Rc::clone(&input);
            PtyInputController::send(&input, &endpoint, chunks, move |seq, result| {
                if current() {
                    let mut delivery = delivery.borrow_mut();
                    if delivery.error_seq.is_none_or(|latest| latest <= seq) {
                        delivery.error_seq = result.as_ref().err().map(|_| seq);
                        error.set(result.err().map(|err| err.to_string()));
                    }
                }
            });
        }
    });
    let deliver = use_callback(move |result: Result<Vec<Vec<u8>>, String>| match result {
        Ok(chunks) => send.call(chunks),
        Err(message) => error.set(Some(message)),
    });
    let clipboard = use_hook(|| try_consume_context().unwrap_or_else(ClipboardService::native));
    let selection = use_hook(|| try_consume_context().unwrap_or_else(SelectionReader::native));
    let bindings =
        use_hook(|| try_consume_context::<Rc<TerminalKeybindings>>().unwrap_or_default());
    let paste = use_callback({
        let clipboard = clipboard.clone();
        move |()| {
            if can_input && current() {
                deliver.call(clipboard_paste(&clipboard).map_err(|err| err.to_string()));
            }
        }
    });
    let dom_paste = use_callback(move |(epoch, request)| {
        if !can_input || !current() || epoch != generation {
            return DomPasteStatus::Obsolete;
        }
        deliver_dom_paste(request, |result| deliver.call(result))
    });
    let keydown = use_callback(move |event: KeyboardEvent| {
        use AuthTerminalKeyAction::*;
        event.stop_propagation();
        let action = evaluate_auth_terminal_key(
            running,
            &event.key(),
            event.modifiers(),
            event.is_composing(),
            event.is_auto_repeating(),
            &bindings,
        );
        if action == Composing {
            return;
        }
        event.prevent_default();
        match action {
            StopAndClose | CloseExited => close.call(()),
            Paste => paste.call(()),
            Copy => {
                let clipboard = clipboard.clone();
                let selection = selection.clone();
                spawn(async move {
                    // The session's retained output remains copyable after disconnect.
                    if let Err(err) = copy_terminal_selection(&clipboard, &selection, || true).await
                    {
                        error.set(Some(err.to_string()));
                    }
                });
            }
            ForwardBytes(bytes) => send.call(vec![bytes]),
            Swallow | Composing => {}
        }
    });
    AuthTerminalInput {
        error: error.into(),
        paste,
        dom_paste,
        keydown,
    }
}
