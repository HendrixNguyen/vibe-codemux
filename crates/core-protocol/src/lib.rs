//! Shared ticket types, control messages, and terminal frame formats.

mod ticket;

pub use ticket::{
    CostTier, DiffFile, HarnessProfile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
