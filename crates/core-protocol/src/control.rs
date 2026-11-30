use serde::{Deserialize, Serialize};

use crate::TaskTicket;

/// The wire version used when creating a control message.
pub const PROTOCOL_VERSION: u16 = 1;

/// Versioned JSON envelope for a [`ClientRequest`] or [`ServerEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlMessage<T> {
    /// Receivers can inspect the incoming version before dispatching the payload.
    pub protocol_version: u16,
    #[serde(flatten)]
    pub payload: T,
}

impl<T> ControlMessage<T> {
    pub fn new(payload: T) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            payload,
        }
    }
}

/// Control requests sent to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum ClientRequest {
    CreateTicket {
        title: String,
        harness_id: String,
        base_branch: String,
        prompt: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
    },
    PtyInputBytes {
        ticket_id: String,
        raw_bytes: Vec<u8>,
    },
    PtyResize {
        ticket_id: String,
        rows: u16,
        cols: u16,
    },
    TriageAction {
        ticket_id: String,
        action: TriageAction,
    },
}

/// Operator actions on an existing ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "text", rename_all = "snake_case")]
pub enum TriageAction {
    ApproveTool,
    RejectTool,
    SendReply(String),
    TriggerMerge,
    AbortTicket,
}

/// Control events broadcast by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServerEvent {
    TicketUpdated { ticket: TaskTicket },
}
