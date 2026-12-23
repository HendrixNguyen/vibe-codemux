use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::Path,
};

use core_protocol::{
    ClientRequest, CreateTicketMode, ProjectConfig, ProjectHarness, ProjectInfo, RequestError,
    default_profiles, load_harnesses, project_harnesses,
};
use dioxus::prelude::*;

use crate::{
    badges::{FAILED_TEXT, harness_style},
    chrome::{InputMode, git_output},
    create_ticket::{
        CreateTicketError, CreateTicketOutcome, PendingSubmission, SubmitState,
        format_request_error, generate_client_request_key, matching_board_tickets, send_from_ui,
    },
    fleet_state::FleetUiState,
};

pub const MODAL_BACKDROP_CLASS: &str = "fixed inset-0 z-50 grid place-items-center bg-black/60 p-4";
pub const MODAL_PANEL_CLASS: &str = "max-h-full w-full max-w-lg overflow-y-auto rounded-xl border border-zinc-700 bg-zinc-900 p-6 shadow-xl";
pub const MODAL_INPUT_CLASS: &str = "w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 text-zinc-100 focus:border-indigo-400 focus:outline-none disabled:opacity-60";
pub const MODAL_SUBMIT_CLASS: &str = "rounded-md bg-indigo-600 px-4 py-2 font-semibold text-white hover:bg-indigo-500 disabled:opacity-50";
pub const MODAL_CANCEL_CLASS: &str = "rounded-md border border-zinc-700 px-4 py-2 text-zinc-200 hover:bg-zinc-800 disabled:opacity-50";
pub const MODAL_WARNING_CLASS: &str =
    "rounded-md border border-amber-500/30 bg-amber-500/15 px-3 py-2 text-amber-400";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnContext {
    pub profiles: BTreeMap<String, ProjectHarness>,
    pub default_base_branch: String,
    pub base_branches: Vec<String>,
    pub config_warning: Option<String>,
}

impl SpawnContext {
    pub fn from_project(project: &ProjectInfo) -> Self {
        Self {
            profiles: project.harnesses.clone(),
            default_base_branch: project.default_base_branch.clone(),
            base_branches: project.base_branches.clone(),
            config_warning: None,
        }
    }

    pub fn current() -> Self {
        let root = git_output(None, &["rev-parse", "--show-toplevel"]);
        Self::from_dirs(
            std::env::home_dir().as_deref(),
            root.as_deref().map(Path::new),
        )
    }

    pub fn from_dirs(home: Option<&Path>, repo: Option<&Path>) -> Self {
        let profiles = home
            .zip(repo)
            .and_then(|(home, repo)| load_harnesses(home, repo).ok());
        let project = repo.and_then(|repo| ProjectConfig::load(repo).ok());

        let mut warnings = Vec::new();
        if profiles.is_none() {
            warnings.push("Harness configuration is unavailable. Showing built-in harnesses.");
        }
        if project.is_none() {
            warnings.push("Project configuration is unavailable. Using the default base branch.");
        }

        let default_base_branch = project.unwrap_or_default().base_branch;
        let branches = repo.and_then(|repo| {
            git_output(
                Some(repo),
                &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
            )
        });
        let base_branches = std::iter::once(default_base_branch.clone())
            .chain(
                branches
                    .iter()
                    .flat_map(|value| value.lines())
                    .filter(|branch| *branch != default_base_branch)
                    .map(str::to_owned)
                    .collect::<BTreeSet<_>>(),
            )
            .collect();

        let profiles = profiles.unwrap_or_else(default_profiles);
        Self {
            profiles: project_harnesses(&profiles, repo.unwrap_or_else(|| Path::new("."))),
            default_base_branch,
            base_branches,
            config_warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
        }
    }

    pub fn is_harness_available(&self, harness_id: &str) -> bool {
        self.profiles
            .get(harness_id)
            .is_some_and(|profile| profile.available)
    }

    pub fn default_harness_id(&self) -> String {
        self.profiles
            .keys()
            .find(|id| self.is_harness_available(id))
            .or_else(|| self.profiles.keys().next())
            .cloned()
            .unwrap_or_default()
    }

    pub fn harness_option_label(&self, harness_id: &str) -> String {
        let label = harness_style(harness_id).0;
        if self.is_harness_available(harness_id) {
            label.into()
        } else {
            format!("{label} (Not installed)")
        }
    }

    pub fn unavailable_harness_warning(&self, harness_id: &str) -> Option<String> {
        let profile = self.profiles.get(harness_id)?;
        (!self.is_harness_available(harness_id)).then(|| {
            let label = harness_style(harness_id).0;
            format!(
                "The CLI configured for {label} ({}) was not found. Install it or choose another harness.",
                profile.binary
            )
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpawnFormDraft {
    pub harness_id: String,
    pub mode: CreateTicketMode,
    pub base_branch: String,
    pub title: String,
    pub prompt: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ValidationError(pub &'static str);

#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedCreateTicket {
    title: String,
    harness_id: String,
    base_branch: String,
    prompt: String,
    mode: CreateTicketMode,
}

impl SpawnFormDraft {
    pub fn for_context(context: &SpawnContext) -> Self {
        let mut draft = Self::default();
        refresh_project_draft(&mut draft, context);
        draft
    }

    pub fn validate(
        &self,
        profiles: &BTreeMap<String, ProjectHarness>,
    ) -> Result<ValidatedCreateTicket, ValidationError> {
        let profile = profiles
            .get(&self.harness_id)
            .ok_or(ValidationError("Select a configured harness."))?;
        if self.mode == CreateTicketMode::Headless && !profile.supports_headless {
            return Err(ValidationError(
                "This harness has no headless arguments configured.",
            ));
        }
        if self.base_branch.trim().is_empty() || self.base_branch.chars().any(char::is_control) {
            return Err(ValidationError("Select a valid base branch."));
        }
        if self.title.trim().is_empty()
            || self.title.len() > 256
            || self.title.chars().any(char::is_control)
        {
            return Err(ValidationError(
                "Enter a title of up to 256 bytes without control characters.",
            ));
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > 8192 || self.prompt.contains('\0') {
            return Err(ValidationError(
                "Enter a task prompt of up to 8192 bytes without NUL characters.",
            ));
        }
        Ok(ValidatedCreateTicket {
            title: self.title.trim().into(),
            harness_id: self.harness_id.clone(),
            base_branch: self.base_branch.clone(),
            prompt: self.prompt.clone(),
            mode: self.mode,
        })
    }
}

impl ValidatedCreateTicket {
    fn into_submission(
        self,
        fleet: FleetUiState,
        project_revision: u64,
    ) -> (ClientRequest, PendingSubmission) {
        let client_request_key = generate_client_request_key();
        let request = ClientRequest::CreateTicket {
            title: self.title.clone(),
            harness_id: self.harness_id.clone(),
            base_branch: self.base_branch,
            prompt: self.prompt,
            mode: self.mode,
            parent_id: None,
            client_request_key: Some(client_request_key.clone()),
            expected_project_revision: Some(project_revision),
        };
        let pending = PendingSubmission {
            client_request_key,
            known_ticket_ids: fleet.tickets.peek().keys().cloned().collect(),
            title: self.title,
            harness_id: self.harness_id,
            connection_generation: *fleet.connection_generation.peek(),
            project_revision,
        };
        (request, pending)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModalKeyAction {
    Ignore,
    OpenModal,
    CloseModal,
}

pub fn evaluate_modal_key(
    mode: InputMode,
    key: &Key,
    modifiers: Modifiers,
    target_is_editable: bool,
    daemon_connected: bool,
    submitting: bool,
) -> ModalKeyAction {
    if modifiers
        .intersects(Modifiers::CONTROL | Modifiers::META | Modifiers::ALT | Modifiers::SHIFT)
    {
        return ModalKeyAction::Ignore;
    }
    match (mode, key) {
        (InputMode::Normal, Key::Character(key))
            if key == "n" && !target_is_editable && daemon_connected =>
        {
            ModalKeyAction::OpenModal
        }
        (InputMode::ModalOpen, Key::Escape) if !submitting => ModalKeyAction::CloseModal,
        _ => ModalKeyAction::Ignore,
    }
}

#[derive(Clone, Copy)]
enum SubmissionAction {
    Create,
    CheckStatus,
    CreateAsNew,
}

impl SubmissionAction {
    fn prepare(
        self,
        state: &SubmitState,
        draft: &SpawnFormDraft,
        context: &SpawnContext,
        fleet: FleetUiState,
        project_revision: u64,
    ) -> Result<Option<(ClientRequest, PendingSubmission)>, ValidationError> {
        match (self, state) {
            (Self::Create, SubmitState::Idle | SubmitState::Failed { .. })
            | (
                Self::CreateAsNew,
                SubmitState::Indeterminate {
                    receipt_unavailable: true,
                    ..
                },
            ) => {
                let active = fleet.project_snapshot.peek();
                let project = active
                    .as_ref()
                    .filter(|snapshot| snapshot.selected_revision() == Some(project_revision))
                    .and_then(|snapshot| snapshot.project.as_ref())
                    .ok_or(ValidationError(
                        "The current project changed. Review the ticket settings and try again.",
                    ))?;
                if let SubmitState::Indeterminate { pending, .. } = state
                    && pending.project_revision != project_revision
                {
                    return Ok(None);
                }
                if draft.base_branch != project.default_base_branch {
                    return Err(ValidationError("Select the configured base branch."));
                }
                if !context.is_harness_available(&draft.harness_id) {
                    return Err(ValidationError(
                        "The selected harness CLI is not installed. Install it or choose another harness.",
                    ));
                }
                let validated = draft.validate(&context.profiles)?;
                Ok(Some(validated.into_submission(fleet, project_revision)))
            }
            (
                Self::CheckStatus,
                SubmitState::Indeterminate {
                    pending,
                    receipt_unavailable: false,
                    ..
                },
            ) if *fleet.connection_generation.peek() == pending.connection_generation => {
                let request = ClientRequest::LookupCreateTicket {
                    client_request_key: pending.client_request_key.clone(),
                };
                Ok(Some((request, pending.clone())))
            }
            _ => Ok(None),
        }
    }
}

type TicketResult = Result<CreateTicketOutcome, CreateTicketError>;

enum SubmissionResolution {
    Created(String),
    Update(SubmitState),
    Rejected(RequestError),
    CleanupFailed,
}

fn unconfirmed(
    pending: PendingSubmission,
    reason: String,
    generation: u64,
    receipt_missing: bool,
) -> SubmissionResolution {
    let receipt_unavailable = receipt_missing || generation != pending.connection_generation;
    SubmissionResolution::Update(SubmitState::Indeterminate {
        pending,
        reason,
        receipt_unavailable,
    })
}

fn failed(message: impl Into<String>) -> SubmitState {
    SubmitState::Failed {
        message: message.into(),
    }
}

fn resolve_create_result(
    result: TicketResult,
    pending: PendingSubmission,
    generation: u64,
) -> SubmissionResolution {
    match result {
        Ok(CreateTicketOutcome::Created { ticket_id }) => SubmissionResolution::Created(ticket_id),
        Err(CreateTicketError::ReplyLost(reason)) => {
            unconfirmed(pending, reason, generation, false)
        }
        Err(CreateTicketError::ConnectFailed(message)) => {
            SubmissionResolution::Update(failed(message))
        }
        Err(CreateTicketError::Rejected(RequestError::AdmissionCleanupFailed)) => {
            SubmissionResolution::CleanupFailed
        }
        Err(CreateTicketError::Rejected(code)) => SubmissionResolution::Rejected(code),
    }
}

fn resolve_lookup_result(
    result: TicketResult,
    pending: PendingSubmission,
    generation: u64,
) -> SubmissionResolution {
    let reason = match result {
        Err(CreateTicketError::Rejected(RequestError::NotFound)) => {
            return unconfirmed(
                pending,
                "The daemon has no receipt for this request.".into(),
                generation,
                true,
            );
        }
        Err(CreateTicketError::Rejected(
            RequestError::UnsupportedRequest | RequestError::UnsupportedVersion,
        )) => {
            return unconfirmed(
                pending,
                "The daemon cannot check this receipt.".into(),
                generation,
                true,
            );
        }
        Err(CreateTicketError::Rejected(RequestError::Busy)) => {
            "The ticket is still unconfirmed. Check status again shortly.".into()
        }
        // The IPC lookup deadline can expire before the dispatcher returns a receipt.
        Err(CreateTicketError::Rejected(RequestError::SessionIo)) => {
            "The daemon timed out checking the status. Check status again or dismiss.".into()
        }
        Err(CreateTicketError::ReplyLost(reason) | CreateTicketError::ConnectFailed(reason)) => {
            reason
        }
        // The remaining replies carry an authoritative result.
        result => return resolve_create_result(result, pending, generation),
    };
    unconfirmed(pending, reason, generation, false)
}

fn refresh_project_draft(draft: &mut SpawnFormDraft, context: &SpawnContext) {
    draft.base_branch.clone_from(&context.default_base_branch);
    draft.harness_id = context.default_harness_id();
    draft.mode = CreateTicketMode::Interactive;
}

fn effective_draft(
    draft: &SpawnFormDraft,
    draft_revision: u64,
    displayed_revision: u64,
    context: &SpawnContext,
) -> SpawnFormDraft {
    let mut effective = draft.clone();
    if draft_revision != displayed_revision {
        refresh_project_draft(&mut effective, context);
    }
    effective
}

#[derive(Clone, Copy)]
struct SubmissionFeedback {
    state: Signal<SubmitState>,
    missing_cli: Signal<bool>,
    cleanup_warning: Signal<bool>,
    on_created: EventHandler<String>,
}

impl SubmissionFeedback {
    fn finish(mut self, result: SubmissionResolution, same_project: bool) {
        match result {
            SubmissionResolution::Created(id) => self.on_created.call(id),
            SubmissionResolution::CleanupFailed => {
                self.cleanup_warning.set(true);
                self.state.set(SubmitState::Idle);
            }
            SubmissionResolution::Update(SubmitState::Failed { .. })
            | SubmissionResolution::Rejected(_)
                if !same_project =>
            {
                self.state.set(SubmitState::Idle);
            }
            SubmissionResolution::Update(state) => self.state.set(state),
            SubmissionResolution::Rejected(code) => {
                self.missing_cli
                    .set(code == RequestError::HarnessUnavailable);
                self.state.set(failed(format_request_error(code)));
            }
        }
    }
}

async fn submit_ticket(
    endpoint: OsString,
    fleet: FleetUiState,
    action: SubmissionAction,
    request: ClientRequest,
    pending: PendingSubmission,
    feedback: SubmissionFeedback,
) {
    let result = send_from_ui(endpoint, request).await;
    let generation = *fleet.connection_generation.peek();
    let same_project = generation == pending.connection_generation
        && fleet.peek_selected_revision() == Some(pending.project_revision);
    let resolve = match action {
        SubmissionAction::CheckStatus => resolve_lookup_result,
        _ => resolve_create_result,
    };
    feedback.finish(resolve(result, pending, generation), same_project);
}

#[component]
pub fn SpawnTicketModal(
    endpoint: OsString,
    fleet: FleetUiState,
    context: SpawnContext,
    project_revision: u64,
    mut submission: Signal<SubmitState>,
    on_close: EventHandler<()>,
    on_created: EventHandler<String>,
) -> Element {
    let mut draft = use_signal(|| SpawnFormDraft::for_context(&context));
    let mut validation_error = use_signal(|| None::<ValidationError>);
    let mut missing_cli_failure = use_signal(|| false);
    let mut draft_revision = use_signal(|| project_revision);
    let cleanup_warning = use_signal(|| false);
    let displayed_generation = (fleet.connection_generation)();
    let feedback = SubmissionFeedback {
        state: submission,
        missing_cli: missing_cli_failure,
        cleanup_warning,
        on_created,
    };

    use_effect(use_reactive!(|context, project_revision| {
        let state = submission.read();
        let editable = matches!(*state, SubmitState::Idle | SubmitState::Failed { .. });
        let failed = matches!(*state, SubmitState::Failed { .. });
        drop(state);
        if editable && project_revision != 0 && *draft_revision.peek() != project_revision {
            let effective = effective_draft(
                &draft.peek(),
                *draft_revision.peek(),
                project_revision,
                &context,
            );
            draft.set(effective);
            draft_revision.set(project_revision);
            validation_error.set(None);
            missing_cli_failure.set(false);
            if failed {
                submission.set(SubmitState::Idle);
            }
        }
    }));

    use_effect(move || {
        let generation = (fleet.connection_generation)();
        let receipt_lost = matches!(
            &*submission.read(),
            SubmitState::Indeterminate { pending, receipt_unavailable: false, .. }
                if pending.connection_generation != generation
        );
        if receipt_lost
            && let SubmitState::Indeterminate {
                receipt_unavailable,
                ..
            } = &mut *submission.write()
        {
            *receipt_unavailable = true;
        }
    });

    let submit = use_callback({
        let context = context.clone();
        move |action: SubmissionAction| {
            if !*fleet.daemon_connected.peek() {
                return;
            }
            if !matches!(action, SubmissionAction::CheckStatus)
                && (displayed_generation != *fleet.connection_generation.peek()
                    || fleet.peek_selected_revision() != Some(project_revision))
            {
                return;
            }
            let effective = effective_draft(
                &draft.peek(),
                *draft_revision.peek(),
                project_revision,
                &context,
            );
            let prepared = action.prepare(
                &submission.peek(),
                &effective,
                &context,
                fleet,
                project_revision,
            );
            let (request, pending) = match prepared {
                Ok(Some(submission)) => submission,
                Ok(None) => return,
                Err(error) => {
                    validation_error.set(Some(error));
                    return;
                }
            };
            validation_error.set(None);
            missing_cli_failure.set(false);
            submission.set(SubmitState::Submitting);
            spawn(submit_ticket(
                endpoint.clone(),
                fleet,
                action,
                request,
                pending,
                feedback,
            ));
        }
    });

    let change_harness = move |harness_id: String| {
        if draft.peek().harness_id == harness_id {
            return;
        }
        draft.write().harness_id = harness_id;
        validation_error.set(None);
        if *missing_cli_failure.peek() && matches!(*submission.peek(), SubmitState::Failed { .. }) {
            missing_cli_failure.set(false);
            submission.set(SubmitState::Idle);
        }
    };

    let fields_disabled = matches!(
        *submission.read(),
        SubmitState::Submitting | SubmitState::Indeterminate { .. }
    );
    let values = effective_draft(&draft.read(), draft_revision(), project_revision, &context);
    let harness_available = context.is_harness_available(&values.harness_id);
    let harness_warning = context.unavailable_harness_warning(&values.harness_id);
    let config_warning = context.config_warning.clone();
    rsx! {
        div { class: "{MODAL_BACKDROP_CLASS}",
            div {
                class: "{MODAL_PANEL_CLASS}",
                role: "dialog",
                aria_modal: "true",
                aria_labelledby: "spawn-ticket-heading",
                onkeydown: move |event: KeyboardEvent| {
                    if event.key() != Key::Escape {
                        event.stop_propagation();
                    }
                },
                h2 { id: "spawn-ticket-heading", class: "mb-4 text-lg font-semibold", "New ticket" }
                form {
                    class: "space-y-4",
                    onsubmit: move |event| {
                        event.prevent_default();
                        submit.call(SubmissionAction::Create);
                    },
                    SpawnFormFields { draft, values, context, on_harness_change: change_harness, disabled: fields_disabled || project_revision == 0 }
                    SpawnStatusBanner { fleet, submission, validation_error, config_warning, harness_warning, cleanup_warning }
                    SpawnModalActions { fleet, submission, submit, on_close, harness_available, project_revision }
                }
            }
        }
    }
}

#[component]
fn SpawnFormFields(
    mut draft: Signal<SpawnFormDraft>,
    values: SpawnFormDraft,
    context: SpawnContext,
    on_harness_change: EventHandler<String>,
    disabled: bool,
) -> Element {
    let mode = if values.mode == CreateTicketMode::Headless {
        "headless"
    } else {
        "interactive"
    };

    rsx! {
        fieldset {
            class: "space-y-3",
            disabled,
            label { class: "block space-y-1",
                span { class: "block text-zinc-300", "Harness" }
                select {
                    id: "spawn-harness",
                    class: "{MODAL_INPUT_CLASS}",
                    onchange: move |event| on_harness_change.call(event.value()),
                    for id in context.profiles.keys() {
                        option {
                            key: "{id}",
                            value: "{id}",
                            selected: *id == values.harness_id,
                            {context.harness_option_label(id)}
                        }
                    }
                }
            }
            label { class: "block space-y-1",
                span { class: "block text-zinc-300", "Mode" }
                select {
                    id: "spawn-mode",
                    class: "{MODAL_INPUT_CLASS}",
                    value: "{mode}",
                    onchange: move |event| {
                        draft.write().mode = if event.value() == "headless" {
                            CreateTicketMode::Headless
                        } else {
                            CreateTicketMode::Interactive
                        };
                    },
                    option { value: "interactive", "Interactive PTY" }
                    option { value: "headless", "Headless Full-Auto" }
                }
            }
            label { class: "block space-y-1",
                span { class: "block text-zinc-300", "Base branch" }
                select {
                    id: "spawn-base-branch",
                    class: "{MODAL_INPUT_CLASS}",
                    value: "{values.base_branch}",
                    onchange: move |event| draft.write().base_branch = event.value(),
                    for branch in &context.base_branches {
                        option { key: "{branch}", value: "{branch}", "{branch}" }
                    }
                }
            }
            label { class: "block space-y-1",
                span { class: "block text-zinc-300", "Title" }
                input {
                    id: "spawn-title",
                    class: "{MODAL_INPUT_CLASS}",
                    r#type: "text",
                    value: "{values.title}",
                    oninput: move |event| draft.write().title = event.value(),
                    onmounted: move |event| async move {
                        let _ = event.set_focus(true).await;
                    },
                }
            }
            label { class: "block space-y-1",
                span { class: "block text-zinc-300", "Task prompt" }
                textarea {
                    id: "spawn-prompt",
                    class: "{MODAL_INPUT_CLASS}",
                    rows: "5",
                    value: "{values.prompt}",
                    oninput: move |event| draft.write().prompt = event.value(),
                }
            }
        }
    }
}

#[component]
fn SpawnStatusBanner(
    fleet: FleetUiState,
    submission: ReadSignal<SubmitState>,
    validation_error: ReadSignal<Option<ValidationError>>,
    config_warning: Option<String>,
    harness_warning: Option<String>,
    cleanup_warning: ReadSignal<bool>,
) -> Element {
    let state = submission.read();
    rsx! {
        if let Some(warning) = config_warning {
            p { class: "{FAILED_TEXT}", "{warning}" }
        }
        if let Some(warning) = harness_warning {
            p { role: "status", class: "{MODAL_WARNING_CLASS}", "{warning}" }
        }
        if cleanup_warning() {
            p { role: "alert", class: "{FAILED_TEXT}", {format_request_error(RequestError::AdmissionCleanupFailed)} }
        }
        if let Some(error) = validation_error.read().as_ref() {
            p { role: "alert", class: "{FAILED_TEXT}", "{error.0}" }
        }
        match &*state {
            SubmitState::Idle => rsx! {},
            SubmitState::Failed { message } => rsx! {
                p { role: "alert", class: "{FAILED_TEXT}", "{message}" }
            },
            SubmitState::Submitting => rsx! {
                p { role: "status", "Waiting for the daemon…" }
            },
            SubmitState::Indeterminate { pending, reason, receipt_unavailable } => {
                let candidates = matching_board_tickets(pending, &fleet.tickets.read());
                let ids = candidates.join(", ");
                rsx! {
                    p { role: "alert", class: "{FAILED_TEXT}", "{reason}" }
                    if *receipt_unavailable {
                        p { class: "{FAILED_TEXT}",
                            "The original receipt is unavailable. Check the board before creating a new ticket."
                        }
                    }
                    if !candidates.is_empty() {
                        p { role: "status", class: "break-words text-zinc-300",
                            "Possible board matches (unconfirmed): {ids}"
                        }
                    }
                }
            },
        }
    }
}

#[component]
fn SpawnModalActions(
    fleet: FleetUiState,
    submission: ReadSignal<SubmitState>,
    submit: EventHandler<SubmissionAction>,
    on_close: EventHandler<()>,
    harness_available: bool,
    project_revision: u64,
) -> Element {
    let connected = (fleet.daemon_connected)();
    let state = submission.read();
    let submitting = matches!(*state, SubmitState::Submitting);
    let can_submit = connected && project_revision != 0 && harness_available;
    let can_create_as_new = can_submit
        && matches!(&*state,
            SubmitState::Indeterminate { pending, .. } if pending.project_revision == project_revision
        );
    let recovery = match *state {
        SubmitState::Indeterminate {
            receipt_unavailable: true,
            ..
        } => Some((SubmissionAction::CreateAsNew, "Create as New Ticket")),
        SubmitState::Indeterminate { .. } => Some((SubmissionAction::CheckStatus, "Check Status")),
        _ => None,
    };
    let cancel_label = if recovery.is_some() {
        "Dismiss"
    } else {
        "Cancel"
    };

    rsx! {
        div { class: "flex justify-end gap-2",
            button {
                id: "spawn-cancel",
                r#type: "button",
                class: "{MODAL_CANCEL_CLASS}",
                disabled: submitting,
                onclick: move |_| {
                    if !matches!(*submission.peek(), SubmitState::Submitting) {
                        on_close.call(());
                    }
                },
                "{cancel_label}"
            }
            if let Some((action, label)) = recovery {
                button {
                    id: "spawn-check-status",
                    r#type: "button",
                    class: "{MODAL_SUBMIT_CLASS}",
                    disabled: !connected || (matches!(action, SubmissionAction::CreateAsNew) && !can_create_as_new),
                    onclick: move |_| submit.call(action),
                    "{label}"
                }
            } else {
                button {
                    id: "spawn-submit",
                    r#type: "submit",
                    class: "{MODAL_SUBMIT_CLASS}",
                    disabled: submitting || !can_submit,
                    "Create Ticket"
                }
            }
        }
    }
}
