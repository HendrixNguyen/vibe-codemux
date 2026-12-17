use std::{ffi::OsString, rc::Rc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dioxus::prelude::*;

use crate::chrome::{InputMode, RepositoryLabel, StatusFooterBar, TopCommandHeader};
use crate::create_ticket::SubmitState;
use crate::fleet_state::{control_endpoint, use_fleet_ui_state};
use crate::spawn_modal::{ModalKeyAction, SpawnContext, SpawnTicketModal, evaluate_modal_key};
use crate::ticket_board::TicketBoard;
use crate::ticket_navigation::{TextInputFocus, handle_navigation_keydown, reconcile_selection};
use crate::ticket_row::render_ticket_row;

pub const WINDOW_TITLE: &str = "VibeCode-Mux";
pub const INITIAL_WINDOW_SIZE: (f64, f64) = (1440.0, 900.0);
pub const MIN_WINDOW_SIZE: (f64, f64) = (1024.0, 640.0);
pub const SHELL_CLASS: &str =
    "flex h-screen flex-col overflow-hidden bg-zinc-950 font-sans text-sm text-zinc-100";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlEndpoint(pub OsString);

pub fn styles() -> String {
    let inter = STANDARD.encode(include_bytes!("../assets/fonts/inter.woff2"));
    let jetbrains = STANDARD.encode(include_bytes!("../assets/fonts/jetbrains-mono.woff2"));
    let css = include_str!("../assets/fleet.css");

    format!(
        r#"<style>
        @font-face {{ font-family: Inter; font-weight: 100 900; font-display: swap;
            src: url(data:font/woff2;base64,{inter}) format("woff2"); }}
        @font-face {{ font-family: "JetBrains Mono"; font-weight: 100 800; font-display: swap;
            src: url(data:font/woff2;base64,{jetbrains}) format("woff2"); }}
        {css}
        </style>"#
    )
}

#[component]
pub fn App() -> Element {
    let endpoint = try_use_context::<ControlEndpoint>()
        .map(|endpoint| endpoint.0)
        .unwrap_or_else(control_endpoint);
    let fleet = use_fleet_ui_state(endpoint.clone());
    use_context_provider(|| fleet);
    let mut input_mode = use_signal(InputMode::default);
    use_context_provider(|| input_mode);
    let text_input_focused = use_signal(|| false);
    use_context_provider(|| TextInputFocus(text_input_focused));
    let mut submission = use_signal(SubmitState::default);
    let mut workspace_element = use_signal(|| None::<Rc<MountedData>>);
    let detected_context = use_hook(SpawnContext::current);
    let spawn_context = try_use_context::<SpawnContext>().unwrap_or(detected_context);
    let repository = use_hook(RepositoryLabel::current);
    let mut visible_tickets = use_signal(Vec::<String>::new);
    let mut selected_ticket = use_signal(|| None::<String>);
    let can_navigate = use_memo(move || !visible_tickets.read().is_empty());

    let close_modal = use_callback(move |()| {
        submission.set(SubmitState::Idle);
        input_mode.set(InputMode::Normal);
        if let Some(element) = workspace_element.peek().clone() {
            spawn(async move {
                let _ = element.set_focus(true).await;
            });
        }
    });
    let connected = (fleet.daemon_connected)();

    rsx! {
        div {
            class: "{SHELL_CLASS}",
            tabindex: "0",
            onkeydown: move |event: KeyboardEvent| {
                let mode = *input_mode.peek();
                let in_text_input = *text_input_focused.peek();
                if !event.is_composing() && !event.is_auto_repeating() {
                    let submitting = matches!(*submission.peek(), SubmitState::Submitting);
                    match evaluate_modal_key(
                        mode,
                        &event.key(),
                        event.modifiers(),
                        in_text_input,
                        *fleet.daemon_connected.peek(),
                        submitting,
                    ) {
                        ModalKeyAction::Ignore => {}
                        ModalKeyAction::OpenModal => {
                            event.prevent_default();
                            input_mode.set(InputMode::ModalOpen);
                            return;
                        }
                        ModalKeyAction::CloseModal => {
                            event.prevent_default();
                            close_modal.call(());
                            return;
                        }
                    }
                }
                let visible = visible_tickets.peek();
                let current = selected_ticket.peek().clone();
                handle_navigation_keydown(
                    &event,
                    &visible,
                    current.as_deref(),
                    selected_ticket,
                    mode,
                    in_text_input,
                );
            },
            TopCommandHeader {
                repository,
                connected,
                on_new_ticket: Some(EventHandler::new(move |_| {
                    if *fleet.daemon_connected.peek() {
                        input_mode.set(InputMode::ModalOpen);
                    }
                })),
                active_worktrees: (fleet.active_worktree_count)(),
            }
            main {
                id: "workspace-shell",
                aria_label: "Fleet workspace",
                class: "relative flex min-h-0 flex-1 outline-none",
                tabindex: "-1",
                onmounted: move |event: MountedEvent| {
                    let element = event.data();
                    workspace_element.set(Some(element.clone()));
                    spawn(async move {
                        let _ = element.set_focus(true).await;
                    });
                },
                TicketBoard {
                    tickets: fleet.tickets,
                    selected_ticket,
                    on_select: move |id| selected_ticket.set(Some(id)),
                    on_visible_change: move |ids: Vec<String>| {
                        reconcile_selection(&ids, selected_ticket);
                        if *visible_tickets.peek() != ids {
                            visible_tickets.set(ids);
                        }
                    },
                    render_row: Some(Callback::new(render_ticket_row)),
                }
            }
            StatusFooterBar {
                mode: input_mode(),
                can_navigate: can_navigate(),
                can_create: connected,
            }
            if input_mode() == InputMode::ModalOpen {
                SpawnTicketModal {
                    endpoint,
                    fleet,
                    context: spawn_context,
                    submission,
                    on_close: close_modal,
                    on_created: move |id| {
                        selected_ticket.set(Some(id));
                        close_modal.call(());
                    },
                }
            }
        }
    }
}
