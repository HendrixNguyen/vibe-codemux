//! Terminal state and ticket lifecycle logic.

mod goldfish;
mod prompt_detection;
mod terminal_viewport;
mod ticket_lifecycle;

pub use goldfish::{
    GOLDFISH_MAX_PARSE_ATTEMPTS, GoldfishDecision, GoldfishFinding, GoldfishParseError,
    GoldfishVerdict, parse_goldfish_verdict,
};
pub use prompt_detection::PtyPromptDetector;
pub use terminal_viewport::TerminalViewport;
pub use ticket_lifecycle::{Effect, Event, Lifecycle, Transition, transition};
