//! Standalone triage controls for the inspection drawer footer slot.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlReply, RequestError, TaskTicket, TicketLane, TriageAction,
};
use dioxus::prelude::*;

use crate::{
    badges::FAILED_TEXT,
    control_command::{COMMAND_TIMEOUT, CommandError, send_command, send_command_from_ui},
    ticket_navigation::stop_activation_keydown,
};

pub const FOOTER_CONTAINER_CLASS: &str = "flex flex-col gap-2";
pub const FOOTER_ACTIONS_CLASS: &str = "flex flex-wrap items-center gap-2";
pub const FOOTER_APPROVE_CLASS: &str = "rounded-md bg-emerald-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-emerald-500 disabled:cursor-not-allowed disabled:opacity-50";
pub const FOOTER_REJECT_CLASS: &str = "rounded-md border border-amber-500/40 bg-amber-500/15 px-3 py-1.5 text-xs font-semibold text-amber-300 hover:bg-amber-500/25 disabled:cursor-not-allowed disabled:opacity-50";
pub const FOOTER_ABORT_CLASS: &str = "rounded-md border border-rose-500/40 bg-rose-500/15 px-3 py-1.5 text-xs font-semibold text-rose-300 hover:bg-rose-500/25 disabled:cursor-not-allowed disabled:opacity-50";
pub const FOOTER_RESUME_ID: &str = "drawer-action-resume";
pub const FOOTER_RESUME_CLASS: &str = "rounded-md bg-indigo-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-50";
pub const FOOTER_STATUS_CLASS: &str = "text-xs text-zinc-400";
pub const FOOTER_ERROR_BASE_CLASS: &str = "text-xs";

pub const TRIAGE_ACTION_TIMEOUT: Duration = COMMAND_TIMEOUT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FooterAction {
    Approve,
    Reject,
    Abort,
}

impl FooterAction {
    pub const ALL: [Self; 3] = [Self::Approve, Self::Reject, Self::Abort];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Approve => "drawer-action-approve",
            Self::Reject => "drawer-action-reject",
            Self::Abort => "drawer-action-abort",
        }
    }

    pub const fn data_action(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Abort => "abort",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Approve => "Approve",
            Self::Reject => "Reject",
            Self::Abort => "Abort",
        }
    }

    pub const fn pending_message(self) -> &'static str {
        match self {
            Self::Approve => "Sending approval…",
            Self::Reject => "Sending rejection…",
            Self::Abort => "Sending abort…",
        }
    }

    pub const fn success_message(self) -> &'static str {
        match self {
            Self::Approve => "Approval sent.",
            Self::Reject => "Rejection sent.",
            Self::Abort => "Abort requested.",
        }
    }

    const fn class(self) -> &'static str {
        match self {
            Self::Approve => FOOTER_APPROVE_CLASS,
            Self::Reject => FOOTER_REJECT_CLASS,
            Self::Abort => FOOTER_ABORT_CLASS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FooterButtonStates {
    pub approve: bool,
    pub reject: bool,
    pub abort: bool,
}

impl FooterButtonStates {
    fn enabled(self, action: FooterAction) -> bool {
        match action {
            FooterAction::Approve => self.approve,
            FooterAction::Reject => self.reject,
            FooterAction::Abort => self.abort,
        }
    }
}

pub fn build_triage_action(
    ticket: Option<&TaskTicket>,
    action: FooterAction,
) -> Option<TriageAction> {
    let ticket = ticket?;
    if ticket.detached {
        return None;
    }
    match (action, &ticket.lane) {
        (
            FooterAction::Approve,
            TicketLane::NeedsYou {
                prompt_id: Some(id),
                ..
            },
        ) if !id.is_empty() => Some(TriageAction::ApprovePrompt(id.clone())),
        (FooterAction::Reject, TicketLane::NeedsYou { .. }) => Some(TriageAction::RejectTool),
        (FooterAction::Abort, TicketLane::Working { .. } | TicketLane::NeedsYou { .. }) => {
            Some(TriageAction::AbortTicket)
        }
        _ => None,
    }
}

pub fn evaluate_button_states(
    ticket: Option<&TaskTicket>,
    daemon_connected: bool,
    pending_for_ticket: bool,
) -> FooterButtonStates {
    if !daemon_connected || pending_for_ticket {
        return FooterButtonStates::default();
    }
    FooterButtonStates {
        approve: build_triage_action(ticket, FooterAction::Approve).is_some(),
        reject: build_triage_action(ticket, FooterAction::Reject).is_some(),
        abort: build_triage_action(ticket, FooterAction::Abort).is_some(),
    }
}

pub fn can_resume_ticket(ticket: Option<&TaskTicket>) -> bool {
    let Some(ticket) = ticket else {
        return false;
    };
    if matches!(ticket.lane, TicketLane::Merged) {
        return false;
    }
    ticket.detached
        || (matches!(
            ticket.lane,
            TicketLane::Failed { .. } | TicketLane::ReadyToMerge
        ) && ticket.worktree_path.is_some())
}

pub fn evaluate_resume_enabled(
    ticket: Option<&TaskTicket>,
    daemon_connected: bool,
    pending_for_ticket: bool,
) -> bool {
    daemon_connected && !pending_for_ticket && can_resume_ticket(ticket)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriageActionError {
    InvalidRequest,
    ConnectFailed,
    ReplyLost,
    Rejected(RequestError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriageActionOutcome {
    pub ticket_id: String,
    pub action: FooterAction,
    pub result: Result<(), TriageActionError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeActionOutcome {
    pub ticket_id: String,
    pub result: Result<(), TriageActionError>,
}

fn interpret_triage_reply(
    result: Result<ControlReply, CommandError>,
) -> Result<(), TriageActionError> {
    match result {
        Ok(ControlReply::Ok { .. }) => Ok(()),
        Ok(ControlReply::Error { code }) => Err(TriageActionError::Rejected(code)),
        Err(CommandError::InvalidRequest) => Err(TriageActionError::InvalidRequest),
        Err(CommandError::ConnectFailed) => Err(TriageActionError::ConnectFailed),
        Ok(
            ControlReply::RemoveInspection { .. }
            | ControlReply::RemoveResult { .. }
            | ControlReply::AuthSessionStarted { .. }
            | ControlReply::Harnesses { .. }
            | ControlReply::Status { .. }
            | ControlReply::Diff { .. },
        )
        | Err(CommandError::ReplyLost) => Err(TriageActionError::ReplyLost),
    }
}

pub fn format_request_error(action: FooterAction, error: RequestError) -> &'static str {
    match error {
        RequestError::UnsupportedRequest if action == FooterAction::Reject => {
            "Reject is not yet supported by the running daemon."
        }
        RequestError::UnsupportedRequest => {
            "This triage action is not supported by the running daemon."
        }
        RequestError::InvalidRequest => {
            "The prompt changed, was already answered, or the action is invalid for this ticket state."
        }
        RequestError::UnsupportedVersion => "The UI and daemon use different protocol versions.",
        RequestError::NotFound => "The ticket session is no longer running or could not be found.",
        RequestError::Busy => "The daemon session queue is busy. Try again shortly.",
        RequestError::SessionIo => {
            "The daemon encountered a session I/O error. Check the terminal before trying again."
        }
        RequestError::HarnessUnavailable => "The harness for this ticket is unavailable.",
        RequestError::AdmissionCleanupFailed => "The daemon failed to clean up session resources.",
    }
}

pub fn format_triage_error(action: FooterAction, error: &TriageActionError) -> &'static str {
    match error {
        TriageActionError::InvalidRequest => "Invalid triage request.",
        TriageActionError::ConnectFailed => {
            "Could not connect to the daemon. Try again when it is connected."
        }
        TriageActionError::ReplyLost => {
            "The daemon did not confirm the action. Check the ticket status before trying again."
        }
        TriageActionError::Rejected(code) => format_request_error(action, *code),
    }
}

pub fn format_resume_request_error(error: RequestError) -> &'static str {
    match error {
        RequestError::HarnessUnavailable => {
            "The configured harness CLI is unavailable. Check Harness Setup and try again."
        }
        RequestError::Busy => {
            "A session is already running or another daemon operation is in progress."
        }
        RequestError::NotFound => "Ticket could not be found in the running daemon.",
        RequestError::InvalidRequest => {
            "Cannot resume session: the ticket worktree is missing, unverified, or not resumable."
        }
        RequestError::UnsupportedRequest => {
            "Open the project that owns this ticket before resuming its session."
        }
        RequestError::UnsupportedVersion => "The UI and daemon use different protocol versions.",
        RequestError::SessionIo => {
            "The daemon encountered an I/O error while resuming the session."
        }
        RequestError::AdmissionCleanupFailed => "The daemon failed to clean up session resources.",
    }
}

pub fn format_resume_error(error: &TriageActionError) -> &'static str {
    match error {
        TriageActionError::InvalidRequest => "Invalid resume request.",
        TriageActionError::ConnectFailed => {
            "Could not connect to the daemon. Try again when it is connected."
        }
        TriageActionError::ReplyLost => {
            "The daemon did not confirm the resume request. Check the ticket status before trying again."
        }
        TriageActionError::Rejected(code) => format_resume_request_error(*code),
    }
}

pub async fn send_triage_action(
    endpoint: &OsStr,
    ticket_id: &str,
    action: TriageAction,
) -> Result<(), TriageActionError> {
    send_triage_action_with_timeout(endpoint, ticket_id, action, TRIAGE_ACTION_TIMEOUT).await
}

pub async fn send_triage_action_with_timeout(
    endpoint: &OsStr,
    ticket_id: &str,
    action: TriageAction,
    deadline: Duration,
) -> Result<(), TriageActionError> {
    let request = triage_request(ticket_id.to_owned(), action);
    interpret_triage_reply(send_command(endpoint, request, deadline).await)
}

async fn send_triage_action_from_ui(
    endpoint: OsString,
    ticket_id: String,
    action: TriageAction,
) -> Result<(), TriageActionError> {
    let request = triage_request(ticket_id, action);
    interpret_triage_reply(send_command_from_ui(endpoint, request).await)
}

fn triage_request(ticket_id: String, action: TriageAction) -> ClientRequest {
    ClientRequest::TriageAction { ticket_id, action }
}

pub async fn send_resume_ticket(
    endpoint: &OsStr,
    ticket_id: &str,
) -> Result<(), TriageActionError> {
    send_resume_ticket_with_timeout(endpoint, ticket_id, TRIAGE_ACTION_TIMEOUT).await
}

pub async fn send_resume_ticket_with_timeout(
    endpoint: &OsStr,
    ticket_id: &str,
    deadline: Duration,
) -> Result<(), TriageActionError> {
    let request = ClientRequest::ResumeTicket {
        ticket_id: ticket_id.to_owned(),
    };
    interpret_triage_reply(send_command(endpoint, request, deadline).await)
}

async fn send_resume_ticket_from_ui(
    endpoint: OsString,
    ticket_id: String,
) -> Result<(), TriageActionError> {
    let request = ClientRequest::ResumeTicket { ticket_id };
    interpret_triage_reply(send_command_from_ui(endpoint, request).await)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingOp {
    Triage(FooterAction),
    Resume,
}

impl PendingOp {
    const fn pending_message(self) -> &'static str {
        match self {
            Self::Triage(action) => action.pending_message(),
            Self::Resume => "Resuming session…",
        }
    }

    const fn success_message(self) -> &'static str {
        match self {
            Self::Triage(action) => action.success_message(),
            Self::Resume => "Session resumed.",
        }
    }
}

#[derive(Clone, Copy)]
struct PendingAction {
    seq: u64,
    op: PendingOp,
}

#[derive(Clone, Copy)]
enum FeedbackKind {
    Status(&'static str),
    Error(&'static str),
}

#[derive(Clone, Copy)]
struct FooterState {
    pending: Signal<BTreeMap<String, PendingAction>>,
    next_seq: Signal<u64>,
    selected_ticket: Signal<String>,
    feedback: Signal<Option<FeedbackKind>>,
}

fn use_footer_state(ticket_id: &str) -> FooterState {
    FooterState {
        pending: use_signal(BTreeMap::new),
        next_seq: use_signal(|| 0),
        selected_ticket: use_signal(|| ticket_id.to_owned()),
        feedback: use_signal(|| None),
    }
}

impl FooterState {
    fn select(mut self, ticket_id: &str) {
        if *self.selected_ticket.peek() != ticket_id {
            self.selected_ticket.set(ticket_id.to_owned());
            self.feedback.set(None);
        }
    }

    fn pending_op(self, ticket_id: &str) -> Option<PendingOp> {
        self.pending.read().get(ticket_id).map(|entry| entry.op)
    }

    fn feedback(self, pending: Option<PendingOp>) -> Option<FeedbackKind> {
        pending
            .map(PendingOp::pending_message)
            .map(FeedbackKind::Status)
            .or_else(|| *self.feedback.read())
    }

    fn submit(
        mut self,
        endpoint: &OsStr,
        ticket: &TaskTicket,
        action: FooterAction,
        on_action_triggered: Option<EventHandler<FooterAction>>,
        on_action_result: Option<EventHandler<TriageActionOutcome>>,
    ) {
        // The guard also covers clicks dispatched before the buttons rerender.
        if self.pending.peek().contains_key(&ticket.id) {
            return;
        }
        let Some(wire_action) = build_triage_action(Some(ticket), action) else {
            return;
        };

        let seq = self.next_seq.peek().wrapping_add(1);
        self.next_seq.set(seq);
        let pending = PendingAction {
            seq,
            op: PendingOp::Triage(action),
        };
        let ticket_id = ticket.id.clone();
        self.pending.write().insert(ticket_id.clone(), pending);
        let endpoint = endpoint.to_owned();
        if let Some(handler) = on_action_triggered {
            handler.call(action);
        }

        spawn(async move {
            let result = send_triage_action_from_ui(endpoint, ticket_id.clone(), wire_action).await;
            self.complete(ticket_id, pending, action, result, on_action_result);
        });
    }

    fn submit_resume(
        mut self,
        endpoint: &OsStr,
        ticket: &TaskTicket,
        on_resume_result: Option<EventHandler<ResumeActionOutcome>>,
        on_resumed: Option<EventHandler<String>>,
    ) {
        if self.pending.peek().contains_key(&ticket.id) || !can_resume_ticket(Some(ticket)) {
            return;
        }
        let seq = self.next_seq.peek().wrapping_add(1);
        self.next_seq.set(seq);
        let pending = PendingAction {
            seq,
            op: PendingOp::Resume,
        };
        let ticket_id = ticket.id.clone();
        self.pending.write().insert(ticket_id.clone(), pending);
        let endpoint = endpoint.to_owned();

        spawn(async move {
            let result = send_resume_ticket_from_ui(endpoint, ticket_id.clone()).await;
            self.complete_resume(ticket_id, pending, result, on_resume_result, on_resumed);
        });
    }

    fn complete(
        mut self,
        ticket_id: String,
        pending: PendingAction,
        action: FooterAction,
        result: Result<(), TriageActionError>,
        on_action_result: Option<EventHandler<TriageActionOutcome>>,
    ) {
        if self
            .pending
            .peek()
            .get(&ticket_id)
            .is_none_or(|entry| entry.seq != pending.seq)
        {
            return;
        }
        self.pending.write().remove(&ticket_id);
        if *self.selected_ticket.peek() != ticket_id {
            return;
        }

        self.feedback.set(Some(match &result {
            Ok(()) => FeedbackKind::Status(pending.op.success_message()),
            Err(error) => FeedbackKind::Error(format_triage_error(action, error)),
        }));
        if let Some(handler) = on_action_result {
            handler.call(TriageActionOutcome {
                ticket_id,
                action,
                result,
            });
        }
    }

    fn complete_resume(
        mut self,
        ticket_id: String,
        pending: PendingAction,
        result: Result<(), TriageActionError>,
        on_resume_result: Option<EventHandler<ResumeActionOutcome>>,
        on_resumed: Option<EventHandler<String>>,
    ) {
        if self
            .pending
            .peek()
            .get(&ticket_id)
            .is_none_or(|entry| entry.seq != pending.seq)
        {
            return;
        }
        self.pending.write().remove(&ticket_id);
        if *self.selected_ticket.peek() != ticket_id {
            return;
        }

        self.feedback.set(Some(match &result {
            Ok(()) => FeedbackKind::Status(pending.op.success_message()),
            Err(error) => FeedbackKind::Error(format_resume_error(error)),
        }));
        if result.is_ok()
            && let Some(handler) = on_resumed
        {
            handler.call(ticket_id.clone());
        }
        if let Some(handler) = on_resume_result {
            handler.call(ResumeActionOutcome { ticket_id, result });
        }
    }
}

/// Pass the same ticket identity, snapshot, and connection state as the drawer.
#[component]
pub fn DrawerActionFooter(
    endpoint: OsString,
    ticket_id: String,
    ticket: Option<TaskTicket>,
    daemon_connected: bool,
    #[props(default)] on_action_triggered: Option<EventHandler<FooterAction>>,
    #[props(default)] on_action_result: Option<EventHandler<TriageActionOutcome>>,
    #[props(default)] on_resume_result: Option<EventHandler<ResumeActionOutcome>>,
    #[props(default)] on_resumed: Option<EventHandler<String>>,
    #[props(default)] on_request_remove: Option<EventHandler<String>>,
) -> Element {
    let state = use_footer_state(&ticket_id);
    state.select(&ticket_id);
    let pending_op = state.pending_op(&ticket_id);
    let ticket = ticket.filter(|ticket| ticket.id == ticket_id);
    let states = evaluate_button_states(ticket.as_ref(), daemon_connected, pending_op.is_some());
    let show_resume = can_resume_ticket(ticket.as_ref()) || pending_op == Some(PendingOp::Resume);
    let resume_enabled =
        evaluate_resume_enabled(ticket.as_ref(), daemon_connected, pending_op.is_some());
    let feedback_kind = state.feedback(pending_op);
    let can_remove = daemon_connected && ticket.is_some();
    let remove_ticket_id = ticket_id.clone();
    let trigger_ticket = ticket.clone();
    let trigger_endpoint = endpoint.clone();
    let trigger = use_callback(move |action| {
        if daemon_connected && let Some(ticket) = &trigger_ticket {
            state.submit(
                &trigger_endpoint,
                ticket,
                action,
                on_action_triggered,
                on_action_result,
            );
        }
    });
    let trigger_resume = use_callback(move |_| {
        if daemon_connected && let Some(ticket) = &ticket {
            state.submit_resume(&endpoint, ticket, on_resume_result, on_resumed);
        }
    });

    rsx! {
        div {
            id: "drawer-action-footer",
            "data-ticket-id": "{ticket_id}",
            class: FOOTER_CONTAINER_CLASS,
            onkeydown: stop_activation_keydown,
            div {
                role: "group",
                aria_label: "Ticket triage actions",
                class: FOOTER_ACTIONS_CLASS,
                for action in FooterAction::ALL {
                    button {
                        key: "{action.id()}",
                        id: action.id(),
                        r#type: "button",
                        "data-action": action.data_action(),
                        disabled: !states.enabled(action),
                        aria_busy: (pending_op == Some(PendingOp::Triage(action))).then_some("true"),
                        class: action.class(),
                        onclick: move |_| trigger.call(action),
                        {action.label()}
                    }
                }
                if show_resume {
                    button {
                        id: FOOTER_RESUME_ID,
                        r#type: "button",
                        "data-action": "resume",
                        disabled: !resume_enabled,
                        aria_busy: (pending_op == Some(PendingOp::Resume)).then_some("true"),
                        class: FOOTER_RESUME_CLASS,
                        onclick: move |_| trigger_resume.call(()),
                        "Resume Session"
                    }
                }
                if let Some(remove) = on_request_remove {
                    button {
                        id: "drawer-action-remove",
                        r#type: "button",
                        class: FOOTER_ABORT_CLASS,
                        disabled: !can_remove,
                        onclick: move |_| {
                            if can_remove {
                                remove.call(remove_ticket_id.clone());
                            }
                        },
                        "Remove"
                    }
                }
            }
            match feedback_kind {
                Some(FeedbackKind::Status(message)) => rsx! {
                    p { id: "drawer-action-status", role: "status", class: FOOTER_STATUS_CLASS, {message} }
                },
                Some(FeedbackKind::Error(message)) => rsx! {
                    p {
                        id: "drawer-action-error",
                        role: "alert",
                        class: "{FOOTER_ERROR_BASE_CLASS} {FAILED_TEXT}",
                        {message}
                    }
                },
                None => rsx! {},
            }
        }
    }
}
