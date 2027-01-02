//! Shared ticket types, control messages, terminal frames, and project configuration.

use std::{fs, io, path::Path};

mod control;
mod harness_config;
mod keybindings;
mod layout_config;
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
pub use layout_config::{
    DEFAULT_DRAWER_TERMINAL_RATIO, DEFAULT_THREE_PANE_LEFT_RATIO, DEFAULT_THREE_PANE_RIGHT_RATIO,
    DEFAULT_TWO_PANE_LEFT_RATIO, DrawerLayoutConfig, LAYOUT_CONFIG_FILE_NAME, LayoutConfig,
    LayoutConfigError, LayoutConfigLoadResult, MAX_DRAWER_TERMINAL_RATIO, MAX_TWO_PANE_LEFT_RATIO,
    MIN_DRAWER_TERMINAL_RATIO, MIN_THREE_PANE_CENTER_RATIO, MIN_THREE_PANE_LEFT_RATIO,
    MIN_THREE_PANE_RIGHT_RATIO, MIN_TWO_PANE_LEFT_RATIO, WorkspaceLayoutConfig,
    format_layout_config_toml, layout_config_path, load_layout_config,
    load_layout_config_with_reader, parse_layout_config_toml, save_layout_config,
    save_layout_config_to_path,
};
pub use project_config::{DEFAULT_MAX_RETRIES, ProjectConfig, ProjectConfigError};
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
