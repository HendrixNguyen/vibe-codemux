pub mod badges;
pub mod chrome;
mod control_command;
pub mod create_ticket;
pub mod daemon_launch;
pub mod fleet_state;
mod ipc;
pub mod launch_env;
pub mod project_picker;
pub mod project_switch;
pub mod pty_input;
pub mod shell;
pub mod spawn_modal;
pub mod ticket_board;
pub mod ticket_navigation;
pub mod ticket_row;

pub use shell::{
    App, ControlEndpoint, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles,
};
