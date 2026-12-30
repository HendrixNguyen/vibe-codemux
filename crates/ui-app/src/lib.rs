mod auth_lifecycle;
pub mod auth_modal;
pub mod badges;
pub mod chrome;
pub mod clipboard;
mod control_command;
pub mod create_ticket;
pub mod daemon_launch;
pub mod drawer_footer;
pub mod fleet_state;
pub mod inspection_drawer;
mod ipc;
pub mod launch_env;
pub mod layout_split;
pub mod modal_router;
pub mod project_picker;
pub mod project_switch;
pub mod pty_input;
pub mod remove_modal;
pub mod remove_ticket;
pub mod shell;
pub mod spawn_modal;
pub mod terminal_canvas;
mod terminal_input;
pub mod terminal_links;
pub mod ticket_board;
pub mod ticket_navigation;
pub mod ticket_row;
pub mod viewport_stream;
mod worker_cleanup;

pub use shell::{
    App, ControlEndpoint, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles,
};
