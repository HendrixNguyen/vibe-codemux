//! Shared ticket types, control messages, and terminal frame formats.

mod control;
mod ticket;

pub use control::{ClientRequest, ControlMessage, PROTOCOL_VERSION, ServerEvent, TriageAction};
pub use ticket::{
    CostTier, DiffFile, HarnessProfile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
