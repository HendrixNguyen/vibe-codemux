use std::ffi::OsString;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dioxus::prelude::*;

use crate::chrome::{InputMode, RepositoryLabel, StatusFooterBar, TopCommandHeader};
use crate::fleet_state::{control_endpoint, use_fleet_ui_state};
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
    let fleet = use_fleet_ui_state(endpoint);
    use_context_provider(|| fleet);
    let input_mode = use_signal(InputMode::default);
    use_context_provider(|| input_mode);
    let text_input_focused = use_signal(|| false);
    use_context_provider(|| TextInputFocus(text_input_focused));
    let repository = use_hook(RepositoryLabel::current);
    let mut visible_tickets = use_signal(Vec::<String>::new);
    let mut selected_ticket = use_signal(|| None::<String>);
    let can_navigate = use_memo(move || !visible_tickets.read().is_empty());

    rsx! {
        div { class: "{SHELL_CLASS}",
            onkeydown: move |event: KeyboardEvent| {
                let visible = visible_tickets.peek();
                let current = selected_ticket.peek().clone();
                handle_navigation_keydown(
                    &event,
                    &visible,
                    current.as_deref(),
                    selected_ticket,
                    input_mode(),
                    text_input_focused(),
                );
            },
            TopCommandHeader {
                repository,
                connected: (fleet.daemon_connected)(),
                active_worktrees: (fleet.active_worktree_count)(),
            }
            main {
                id: "workspace-shell",
                aria_label: "Fleet workspace",
                class: "relative flex min-h-0 flex-1 outline-none",
                tabindex: "-1",
                onmounted: move |event| {
                    let element = event.data();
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
            StatusFooterBar { mode: input_mode(), can_navigate: can_navigate(), can_create: false }
        }
    }
}
