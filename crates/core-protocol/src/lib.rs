//! Shared ticket types, control messages, terminal frames, and project configuration.

use std::{fs, io, path::Path};

mod control;
mod harness_config;
mod keybindings;
mod project_config;
#[cfg(test)]
mod project_config_tests;
mod ticket;
mod viewport;

pub use control::{
    AuthReadiness, AuthSessionInfo, AuthSessionState, ClientRequest, ControlMessage, ControlReply,
    CreateTicketMode, DEFAULT_CONTROL_ENDPOINT, HookEvent, MAX_CONTROL_EVENT_BYTES,
    MAX_CONTROL_REQUEST_BYTES, MAX_HOOK_REASON_BYTES, PROTOCOL_VERSION, ProjectHarness,
    ProjectInfo, PtyExitOutcome, RemoveRefusalReason, RemoveStatus, RemoveTicketInspection,
    RemoveTicketOutcome, RequestError, ServerEvent, TriageAction, WorktreeOwnershipStatus,
};
pub use harness_config::{
    HarnessConfigError, default_profiles, detect_harness_availability,
    detect_harness_availability_with, load_harnesses, load_harnesses_with_reader,
    project_harnesses, resolve_executable, resolve_executable_with,
};
pub use keybindings::{
    KEYBINDINGS_FILE_NAME, KeyChord, KeyChordKey, KeyChordModifiers, KeybindingsConfig,
    KeybindingsError, KeybindingsLoadResult, TerminalKeybindings, keybindings_path,
    load_keybindings, load_keybindings_with_reader, parse_keybindings_toml,
};
pub use project_config::{ProjectConfig, ProjectConfigError};
pub use ticket::{
    CostTier, DiffFile, HarnessProfile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
pub use viewport::{
    MAX_TERMINAL_URL_BYTES, REJECTED_HYPERLINK, StyledRun, VIEWPORT_LINKS_CAPABILITY,
    ViewportCodec, ViewportFrameHeader, ViewportHyperlinkBudget, Vt100Snapshot,
};

fn read_optional_config(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
