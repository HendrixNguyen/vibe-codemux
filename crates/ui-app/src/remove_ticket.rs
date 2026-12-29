//! Ticket removal commands and their confirmation data.

use std::ffi::OsString;

use dioxus::prelude::*;

use core_protocol::{
    ClientRequest, ControlReply, RemoveRefusalReason, RemoveStatus, RemoveTicketInspection,
    RemoveTicketOutcome, RequestError,
};

use crate::control_command::{CommandError, send_command_from_ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveModalPhase {
    Inspecting,
    Ready,
    Removing,
    Finished,
}

impl RemoveModalPhase {
    pub(crate) fn accepts_removal(self) -> bool {
        matches!(self, Self::Inspecting | Self::Ready)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveTicketError {
    InvalidRequest,
    ConnectFailed,
    ReplyLost,
    Rejected(RequestError),
}

impl RemoveTicketError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidRequest | Self::Rejected(RequestError::InvalidRequest) => {
                "The daemon could not validate this ticket removal request."
            }
            Self::ConnectFailed => "Could not connect to the daemon.",
            Self::ReplyLost => {
                "The daemon did not confirm the result. Check the board before retrying."
            }
            Self::Rejected(RequestError::NotFound) => "The daemon could not find this ticket.",
            Self::Rejected(RequestError::Busy) => "The daemon is busy. Try again shortly.",
            Self::Rejected(RequestError::SessionIo) => {
                "The daemon could not finish recording ticket removal. Check the worktree and board before retrying."
            }
            Self::Rejected(_) => "The running daemon rejected the ticket removal request.",
        }
    }
}

impl From<CommandError> for RemoveTicketError {
    fn from(value: CommandError) -> Self {
        match value {
            CommandError::InvalidRequest => Self::InvalidRequest,
            CommandError::ConnectFailed => Self::ConnectFailed,
            CommandError::ReplyLost => Self::ReplyLost,
        }
    }
}

fn inspection(reply: ControlReply, id: &str) -> Result<RemoveTicketInspection, RemoveTicketError> {
    match reply {
        ControlReply::RemoveInspection { inspection } if inspection.ticket_id == id => {
            Ok(inspection)
        }
        ControlReply::Error { code } => Err(RemoveTicketError::Rejected(code)),
        ControlReply::Ok { .. }
        | ControlReply::RemoveInspection { .. }
        | ControlReply::RemoveResult { .. }
        | ControlReply::AuthSessionStarted { .. }
        | ControlReply::Harnesses { .. }
        | ControlReply::Status { .. }
        | ControlReply::Diff { .. } => Err(RemoveTicketError::ReplyLost),
    }
}

fn outcome(reply: ControlReply, id: &str) -> Result<RemoveTicketOutcome, RemoveTicketError> {
    match reply {
        ControlReply::RemoveResult { outcome } if outcome.ticket_id == id => Ok(outcome),
        ControlReply::Error { code } => Err(RemoveTicketError::Rejected(code)),
        ControlReply::Ok { .. }
        | ControlReply::RemoveInspection { .. }
        | ControlReply::RemoveResult { .. }
        | ControlReply::AuthSessionStarted { .. }
        | ControlReply::Harnesses { .. }
        | ControlReply::Status { .. }
        | ControlReply::Diff { .. } => Err(RemoveTicketError::ReplyLost),
    }
}

fn inspect_request(id: &str) -> ClientRequest {
    ClientRequest::InspectRemoveTicket {
        ticket_id: id.to_owned(),
    }
}

async fn inspect_from_ui(
    endpoint: OsString,
    id: &str,
) -> Result<RemoveTicketInspection, RemoveTicketError> {
    inspection(
        send_command_from_ui(endpoint, inspect_request(id)).await?,
        id,
    )
}

async fn remove_from_ui(
    endpoint: OsString,
    id: &str,
    cleanup: bool,
    confirmation_token: Option<String>,
) -> Result<RemoveTicketOutcome, RemoveTicketError> {
    outcome(
        send_command_from_ui(
            endpoint,
            ClientRequest::RemoveTicket {
                ticket_id: id.to_owned(),
                cleanup_worktree: cleanup,
                force: confirmation_token.is_some(),
                confirmation_token,
            },
        )
        .await?,
        id,
    )
}

pub(crate) struct RemoveCommand {
    pub endpoint: OsString,
    pub ticket_id: String,
    pub connected: bool,
    pub phase: Signal<RemoveModalPhase>,
    pub on_removed: EventHandler<(String, bool)>,
}

pub(crate) struct RemoveConfirmation {
    pub inspection: Signal<Option<RemoveTicketInspection>>,
    pub confirmed: Signal<bool>,
    pub alert: Signal<Vec<String>>,
    pub retry_cleanup: Signal<bool>,
    pub submit: Callback<bool>,
}

pub(crate) fn use_remove_confirmation(command: RemoveCommand) -> RemoveConfirmation {
    let mut phase = command.phase;
    let mut inspection = use_signal(|| None);
    let mut confirmed = use_signal(|| false);
    let mut alert = use_signal(Vec::new);
    let retry_cleanup = use_signal(|| false);
    use_future({
        let endpoint = command.endpoint.clone();
        let ticket_id = command.ticket_id.clone();
        move || {
            let endpoint = endpoint.clone();
            let ticket_id = ticket_id.clone();
            async move {
                let result = inspect_from_ui(endpoint, &ticket_id).await;
                if *phase.peek() != RemoveModalPhase::Inspecting {
                    return;
                }
                match result {
                    Ok(summary) => inspection.set(Some(summary)),
                    Err(error) => alert.set(vec![error.message().into()]),
                }
                phase.set(RemoveModalPhase::Ready);
            }
        }
    });
    let submit = use_callback(move |cleanup: bool| {
        if !command.connected || !phase.peek().accepts_removal() {
            return;
        }
        let confirmation_token = if cleanup {
            let summary = inspection.peek();
            match cleanup_approval(summary.as_ref(), *confirmed.peek()) {
                Some(CleanupApproval::Unforced) => None,
                Some(CleanupApproval::Confirmed(token)) => Some(token.to_owned()),
                None => return,
            }
        } else {
            None
        };
        let endpoint = command.endpoint.clone();
        let ticket_id = command.ticket_id.clone();
        phase.set(RemoveModalPhase::Removing);
        alert.set(Vec::new());
        spawn(async move {
            let result = remove_from_ui(endpoint, &ticket_id, cleanup, confirmation_token).await;
            confirmed.set(false);
            let completion = apply_remove_result(result, inspection, alert, retry_cleanup);
            if let Some(partial) = completion {
                phase.set(RemoveModalPhase::Finished);
                command.on_removed.call((ticket_id, partial));
            } else {
                phase.set(RemoveModalPhase::Ready);
            }
        });
    });
    RemoveConfirmation {
        inspection,
        confirmed,
        alert,
        retry_cleanup,
        submit,
    }
}

fn apply_remove_result(
    result: Result<RemoveTicketOutcome, RemoveTicketError>,
    mut inspection: Signal<Option<RemoveTicketInspection>>,
    mut alert: Signal<Vec<String>>,
    mut retry_cleanup: Signal<bool>,
) -> Option<bool> {
    match result {
        Ok(outcome) => {
            retry_cleanup
                .set(outcome.status == RemoveStatus::PartialFailure && !outcome.state_removed);
            if let Some(summary) = outcome.inspection {
                inspection.set(Some(summary));
            }
            let mut messages = outcome.warnings;
            messages.extend(outcome.guidance);
            if outcome.refusal_reason == Some(RemoveRefusalReason::RequiresForceConfirmation) {
                messages.push(
                    "Review the current worktree warnings and confirm deletion to continue.".into(),
                );
            }
            alert.set(messages);
            outcome
                .state_removed
                .then_some(outcome.status == RemoveStatus::PartialFailure)
        }
        Err(error) => {
            alert.set(vec![error.message().into()]);
            None
        }
    }
}

pub(crate) enum CleanupApproval<'a> {
    Unforced,
    Confirmed(&'a str),
}

pub(crate) fn cleanup_approval(
    summary: Option<&RemoveTicketInspection>,
    confirmed: bool,
) -> Option<CleanupApproval<'_>> {
    let summary = summary.filter(|summary| summary.can_cleanup)?;
    if !summary.requires_force_confirmation() {
        return Some(CleanupApproval::Unforced);
    }
    summary
        .confirmation_token
        .as_deref()
        .filter(|_| confirmed)
        .map(CleanupApproval::Confirmed)
}
