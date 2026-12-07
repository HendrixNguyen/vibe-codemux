//! Terminal state and ticket lifecycle logic.

mod terminal_viewport;
mod ticket_lifecycle;

pub use terminal_viewport::TerminalViewport;
pub use ticket_lifecycle::{Effect, Event, Lifecycle, Transition, transition};
