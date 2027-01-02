//! Terminal state and ticket lifecycle logic.

pub mod autofix;
mod critique;
mod goldfish;
mod prompt_detection;
mod terminal_viewport;
mod text;
mod ticket_lifecycle;
mod unified_diff;

pub use autofix::{
    AutoFixInput, BRACKETED_PASTE_END, BRACKETED_PASTE_START, FailureKind,
    MAX_AUTOFIX_PROMPT_BYTES, MAX_EXHAUSTION_ERROR_BYTES, MAX_PTY_FRAME_BYTES,
    format_autofix_prompt, format_exhaustion_error, frame_bracketed_paste,
};
pub use critique::{CRITIQUE_MAX_BYTES, critique_failure_summary, format_critique};
pub use goldfish::{
    GOLDFISH_MAX_PARSE_ATTEMPTS, GoldfishDecision, GoldfishFinding, GoldfishParseError,
    GoldfishVerdict, parse_goldfish_verdict,
};
pub use prompt_detection::PtyPromptDetector;
pub use terminal_viewport::TerminalViewport;
pub use ticket_lifecycle::{Effect, Event, Lifecycle, Transition, transition};
