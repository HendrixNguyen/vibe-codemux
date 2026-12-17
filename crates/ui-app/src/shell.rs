use std::ffi::OsString;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use dioxus::prelude::*;

use crate::chrome::{InputMode, RepositoryLabel, StatusFooterBar, TopCommandHeader};
use crate::fleet_state::{control_endpoint, use_fleet_ui_state};
use crate::ticket_board::TicketBoard;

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
    let repository = use_hook(RepositoryLabel::current);
    let mut selected_ticket = use_signal(|| None::<String>);

    rsx! {
        div { class: "{SHELL_CLASS}",
            TopCommandHeader {
                repository,
                connected: (fleet.daemon_connected)(),
                active_worktrees: (fleet.active_worktree_count)(),
            }
            main {
                id: "workspace-shell",
                aria_label: "Fleet workspace",
                class: "relative flex min-h-0 flex-1",
                TicketBoard {
                    tickets: fleet.tickets,
                    selected_ticket,
                    on_select: move |id| selected_ticket.set(Some(id)),
                }
            }
            StatusFooterBar { mode: input_mode(), can_navigate: false, can_create: false }
        }
    }
}
