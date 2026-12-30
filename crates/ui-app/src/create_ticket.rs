//! One command per connection, independent of the read-only event subscriber.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use core_protocol::{ClientRequest, ControlReply, RequestError, TaskTicket};

use crate::control_command::{COMMAND_TIMEOUT, CommandError, send_command, send_command_from_ui};

pub const CREATE_TICKET_TIMEOUT: Duration = COMMAND_TIMEOUT;
pub const DAEMON_BUSY_MESSAGE: &str = "The daemon is busy admitting a ticket, switching projects, or checking harness auth. Try again shortly.";
const CONNECT_FAILED: &str = "Could not connect to the daemon. Try again when it is connected.";
const REPLY_LOST: &str = "The daemon did not confirm creation. Check the board for the ticket.";

#[derive(Debug, PartialEq, Eq)]
pub enum CreateTicketOutcome {
    Created { ticket_id: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum CreateTicketError {
    ConnectFailed(String),
    ReplyLost(String),
    Rejected(RequestError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSubmission {
    pub client_request_key: String,
    pub known_ticket_ids: BTreeSet<String>,
    pub title: String,
    pub harness_id: String,
    pub connection_generation: u64,
    pub project_revision: u64,
}

#[derive(Default, PartialEq, Eq)]
pub enum SubmitState {
    #[default]
    Idle,
    Submitting,
    Indeterminate {
        pending: PendingSubmission,
        reason: String,
        receipt_unavailable: bool,
    },
    Failed {
        message: String,
    },
}

pub fn generate_client_request_key() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ui-{}-{nanos:x}-{sequence:x}", std::process::id())
}

pub async fn send_create_ticket(
    endpoint: &OsStr,
    request: ClientRequest,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    send_create_ticket_with_timeout(endpoint, request, CREATE_TICKET_TIMEOUT).await
}

pub async fn send_create_ticket_with_timeout(
    endpoint: &OsStr,
    request: ClientRequest,
    deadline: Duration,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    if !matches!(request, ClientRequest::CreateTicket { .. }) {
        return Err(CreateTicketError::Rejected(
            RequestError::UnsupportedRequest,
        ));
    }
    interpret_ticket_reply(send_command(endpoint, request, deadline).await)
}

pub async fn lookup_create_ticket(
    endpoint: &OsStr,
    request: ClientRequest,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    lookup_create_ticket_with_timeout(endpoint, request, CREATE_TICKET_TIMEOUT).await
}

pub async fn lookup_create_ticket_with_timeout(
    endpoint: &OsStr,
    request: ClientRequest,
    deadline: Duration,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    if !matches!(request, ClientRequest::LookupCreateTicket { .. }) {
        return Err(CreateTicketError::Rejected(
            RequestError::UnsupportedRequest,
        ));
    }
    interpret_ticket_reply(send_command(endpoint, request, deadline).await)
}

fn interpret_ticket_reply(
    result: Result<ControlReply, CommandError>,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    let reply = result.map_err(|error| match error {
        CommandError::InvalidRequest => CreateTicketError::Rejected(RequestError::InvalidRequest),
        CommandError::ConnectFailed => CreateTicketError::ConnectFailed(CONNECT_FAILED.into()),
        CommandError::ReplyLost => reply_lost(),
    })?;
    match reply {
        ControlReply::Ok {
            ticket_id: Some(ticket_id),
        } if !ticket_id.is_empty() => Ok(CreateTicketOutcome::Created { ticket_id }),

        ControlReply::Error { code } => Err(CreateTicketError::Rejected(code)),
        ControlReply::Ok { .. }
        | ControlReply::RemoveInspection { .. }
        | ControlReply::RemoveResult { .. }
        | ControlReply::AuthSessionStarted { .. }
        | ControlReply::Harnesses { .. }
        | ControlReply::Status { .. }
        | ControlReply::Diff { .. } => Err(reply_lost()),
    }
}

fn reply_lost() -> CreateTicketError {
    CreateTicketError::ReplyLost(REPLY_LOST.into())
}

/// Give the desktop event loop a future without requiring a Tokio I/O reactor on it.
pub(crate) async fn send_from_ui(
    endpoint: OsString,
    request: ClientRequest,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    interpret_ticket_reply(send_command_from_ui(endpoint, request).await)
}

pub async fn send_refresh_harness_auth(
    endpoint: &OsStr,
    harness_id: Option<String>,
) -> Result<(), RequestError> {
    send_refresh_harness_auth_with_timeout(endpoint, harness_id, COMMAND_TIMEOUT).await
}

pub async fn send_refresh_harness_auth_with_timeout(
    endpoint: &OsStr,
    harness_id: Option<String>,
    deadline: Duration,
) -> Result<(), RequestError> {
    let request = ClientRequest::RefreshHarnessAuth { harness_id };
    interpret_refresh_reply(send_command(endpoint, request, deadline).await)
}

pub(crate) async fn refresh_harness_auth_from_ui(
    endpoint: OsString,
    harness_id: Option<String>,
) -> Result<(), RequestError> {
    let request = ClientRequest::RefreshHarnessAuth { harness_id };
    interpret_refresh_reply(send_command_from_ui(endpoint, request).await)
}

fn interpret_refresh_reply(result: Result<ControlReply, CommandError>) -> Result<(), RequestError> {
    match result {
        Ok(ControlReply::Ok { ticket_id: None }) => Ok(()),
        Ok(ControlReply::Error { code }) => Err(code),
        Err(CommandError::InvalidRequest) => Err(RequestError::InvalidRequest),
        Ok(
            ControlReply::Ok { .. }
            | ControlReply::RemoveInspection { .. }
            | ControlReply::RemoveResult { .. }
            | ControlReply::AuthSessionStarted { .. }
            | ControlReply::Harnesses { .. }
            | ControlReply::Status { .. }
            | ControlReply::Diff { .. },
        )
        | Err(_) => Err(RequestError::SessionIo),
    }
}

/// Board matches are hints only. Ticket snapshots carry no admission receipt key.
pub fn matching_board_tickets(
    pending: &PendingSubmission,
    tickets: &BTreeMap<String, TaskTicket>,
) -> Vec<String> {
    tickets
        .iter()
        .filter(|(id, ticket)| {
            !pending.known_ticket_ids.contains(*id)
                && ticket.title == pending.title
                && ticket.harness_id == pending.harness_id
        })
        .map(|(id, _)| id.clone())
        .collect()
}

pub fn format_request_error(error: RequestError) -> &'static str {
    match error {
        RequestError::InvalidRequest => {
            "The daemon rejected the ticket. Check the project's configured base branch and harness."
        }
        RequestError::UnsupportedVersion => "The UI and daemon use different protocol versions.",
        RequestError::UnsupportedRequest => "Open a project before creating a ticket.",
        RequestError::NotFound => "The daemon could not find the requested resource.",
        RequestError::Busy => DAEMON_BUSY_MESSAGE,
        RequestError::SessionIo => "The daemon could not start the ticket session.",
        RequestError::HarnessUnavailable => {
            "The selected harness CLI is not installed or could not be found on PATH. Install it or choose another harness."
        }
        RequestError::AdmissionCleanupFailed => {
            "Creation failed and the daemon could not roll back all resources. Check the worktrees before trying again."
        }
    }
}
