//! One command per connection, independent of the read-only event subscriber.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, MAX_CONTROL_EVENT_BYTES, PROTOCOL_VERSION,
    RequestError, TaskTicket,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::oneshot,
    time::timeout,
};

pub const CREATE_TICKET_TIMEOUT: Duration = Duration::from_secs(30);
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
    send_request_with_timeout(endpoint, request, deadline).await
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
    send_request_with_timeout(endpoint, request, deadline).await
}

async fn send_request_with_timeout(
    endpoint: &OsStr,
    request: ClientRequest,
    deadline: Duration,
) -> Result<CreateTicketOutcome, CreateTicketError> {
    let mut bytes = serde_json::to_vec(&ControlMessage::new(request))
        .map_err(|_| CreateTicketError::Rejected(RequestError::InvalidRequest))?;
    bytes.push(b'\n');

    let mut stream = timeout(deadline, crate::ipc::connect(endpoint))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| CreateTicketError::ConnectFailed(CONNECT_FAILED.into()))?;

    let reply = timeout(deadline, async {
        stream.write_all(&bytes).await.ok()?;
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            (&mut reader)
                .take(MAX_CONTROL_EVENT_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)
                .await
                .ok()?;
            if line.pop() != Some(b'\n') {
                return None;
            }
            let frame: serde_json::Value = serde_json::from_slice(&line).ok()?;
            if frame["protocol_version"] != PROTOCOL_VERSION {
                return None;
            }
            if frame.get("response").is_some() {
                return serde_json::from_value::<ControlMessage<ControlReply>>(frame).ok();
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(reply_lost)?;

    match reply.payload {
        ControlReply::Ok {
            ticket_id: Some(ticket_id),
        } if !ticket_id.is_empty() => Ok(CreateTicketOutcome::Created { ticket_id }),
        ControlReply::Ok { .. } => Err(reply_lost()),
        ControlReply::Error { code } => Err(CreateTicketError::Rejected(code)),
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
    let (reply, receive) = oneshot::channel();
    std::thread::Builder::new()
        .name("fleet-ui-create-ticket".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .map_err(|_| CreateTicketError::ConnectFailed(CONNECT_FAILED.into()))
                .and_then(|runtime| {
                    runtime.block_on(async {
                        if matches!(request, ClientRequest::LookupCreateTicket { .. }) {
                            lookup_create_ticket(&endpoint, request).await
                        } else {
                            send_create_ticket(&endpoint, request).await
                        }
                    })
                });
            let _ = reply.send(result);
        })
        .map_err(|_| CreateTicketError::ConnectFailed(CONNECT_FAILED.into()))?;
    receive.await.unwrap_or_else(|_| Err(reply_lost()))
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
        RequestError::UnsupportedRequest => {
            "Ticket creation requires a daemon started with a trusted repository."
        }
        RequestError::NotFound => "The daemon could not find the requested resource.",
        RequestError::Busy => "The daemon is busy. Try again after the current admission finishes.",
        RequestError::SessionIo => "The daemon could not start the ticket session.",
        RequestError::HarnessUnavailable => {
            "The selected harness CLI is not installed or could not be found on PATH. Install it or choose another harness."
        }
        RequestError::AdmissionCleanupFailed => {
            "Creation failed and the daemon could not roll back all resources. Check the worktrees before trying again."
        }
    }
}
