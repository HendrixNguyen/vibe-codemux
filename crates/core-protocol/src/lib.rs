//! Shared ticket types, control messages, and terminal frame formats.

mod control;
#[cfg(test)]
mod project_config_tests;
mod ticket;
mod viewport;

pub use control::{ClientRequest, ControlMessage, PROTOCOL_VERSION, ServerEvent, TriageAction};
pub use ticket::{
    CostTier, DiffFile, HarnessProfile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
pub use viewport::{StyledRun, ViewportCodec, Vt100Snapshot};
