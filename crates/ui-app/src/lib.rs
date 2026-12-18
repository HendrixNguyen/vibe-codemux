pub mod badges;
pub mod chrome;
pub mod create_ticket;
pub mod fleet_state;
mod ipc;
pub mod launch_env;
pub mod shell;
pub mod spawn_modal;
pub mod ticket_board;
pub mod ticket_navigation;
pub mod ticket_row;

pub use shell::{
    App, ControlEndpoint, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, SHELL_CLASS, WINDOW_TITLE, styles,
};
