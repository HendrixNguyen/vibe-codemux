//! Terminal state and ticket lifecycle logic.

mod prompt_detection;
mod terminal_viewport;
mod ticket_lifecycle;

pub use prompt_detection::PtyPromptDetector;
pub use terminal_viewport::TerminalViewport;
pub use ticket_lifecycle::{Effect, Event, Lifecycle, Transition, transition};
