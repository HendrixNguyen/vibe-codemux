//! Shared ticket types, control messages, terminal frames, and project configuration.

mod control;
mod harness_config;
mod project_config;
#[cfg(test)]
mod project_config_tests;
mod ticket;
mod viewport;

pub use control::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, DEFAULT_CONTROL_ENDPOINT,
    HookEvent, MAX_CONTROL_EVENT_BYTES, MAX_HOOK_REASON_BYTES, PROTOCOL_VERSION, PtyExitOutcome,
    RequestError, ServerEvent, TriageAction,
};
pub use harness_config::{
    HarnessConfigError, default_profiles, detect_harness_availability,
    detect_harness_availability_with, load_harnesses, resolve_executable, resolve_executable_with,
};
pub use project_config::{ProjectConfig, ProjectConfigError};
pub use ticket::{
    CostTier, DiffFile, HarnessProfile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
pub use viewport::{StyledRun, ViewportCodec, Vt100Snapshot};
