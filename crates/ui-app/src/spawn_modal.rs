use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::Path,
};

use core_protocol::{
    AuthReadiness, ClientRequest, CreateTicketMode, ProjectConfig, ProjectHarness, ProjectInfo,
    RequestError, default_profiles, load_harnesses, project_harnesses,
};
use dioxus::prelude::*;

use crate::{
    badges::{AuthReadinessBadge, FAILED_TEXT, auth_readiness_style, harness_style},
    chrome::{InputMode, git_output},
    create_ticket::{
        CreateTicketError, CreateTicketOutcome, PendingSubmission, SubmitState,
        format_request_error, generate_client_request_key, matching_board_tickets,
        refresh_harness_auth_from_ui, send_from_ui,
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
pub const MODAL_AUTH_ROW_CLASS: &str = "flex flex-wrap items-center justify-between gap-2";
pub const MODAL_REFRESH_BUTTON_CLASS: &str = "rounded-md border border-zinc-700 px-2.5 py-1 text-xs font-medium text-zinc-200 hover:bg-zinc-800 disabled:opacity-50";
pub const MODAL_AUTH_ACTIONS_CLASS: &str = "mt-2 flex flex-wrap items-center gap-2";
const HEADLESS_AUTH_WARNING: &str = "Sign in to this harness interactively before running Headless Full-Auto, or switch to Interactive PTY.";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnContext {
    pub project_path: Option<String>,
    pub profiles: BTreeMap<String, ProjectHarness>,
    pub default_base_branch: String,
    pub base_branches: Vec<String>,
    pub config_warning: Option<String>,
}

impl SpawnContext {
    pub fn from_project(project: &ProjectInfo) -> Self {
        Self {
            project_path: Some(project.path.clone()),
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
            project_path: repo.and_then(|path| path.to_str().map(str::to_owned)),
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

    pub fn harness_auth_readiness(&self, harness_id: &str) -> AuthReadiness {
        match self.profiles.get(harness_id) {
            Some(profile) if profile.available => match profile.auth_readiness {
                AuthReadiness::NotInstalled => AuthReadiness::Unknown,
                readiness => readiness,
            },
            _ => AuthReadiness::NotInstalled,
        }
    }

    pub fn can_in_app_sign_in(&self, harness_id: &str) -> bool {
        self.profiles
            .get(harness_id)
            .is_some_and(|profile| profile.available && profile.supports_in_app_login)
    }

    pub fn is_headless_auth_blocked(&self, harness_id: &str, mode: CreateTicketMode) -> bool {
        self.profiles
            .get(harness_id)
            .is_some_and(|profile| headless_auth_blocked(profile, mode))
    }

    pub fn headless_auth_warning(
        &self,
        harness_id: &str,
        mode: CreateTicketMode,
    ) -> Option<String> {
        self.is_headless_auth_blocked(harness_id, mode)
            .then(|| HEADLESS_AUTH_WARNING.to_owned())
    }

    pub fn harness_option_label(&self, harness_id: &str) -> String {
        let label = harness_style(harness_id).0;
        let readiness = self.harness_auth_readiness(harness_id);
        match readiness {
            AuthReadiness::NotInstalled | AuthReadiness::NotSignedIn => {
                format!("{label} ({})", auth_readiness_style(readiness).0)
            }
            AuthReadiness::Ready | AuthReadiness::Unknown => label.into(),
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

fn headless_auth_blocked(profile: &ProjectHarness, mode: CreateTicketMode) -> bool {
    mode == CreateTicketMode::Headless
        && profile.available
        && profile.auth_readiness == AuthReadiness::NotSignedIn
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
        if headless_auth_blocked(profile, self.mode) {
            return Err(ValidationError(HEADLESS_AUTH_WARNING));
        }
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
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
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

#[derive(Clone)]
struct DraftProject {
    revision: u64,
    path: Option<String>,
}

impl DraftProject {
    fn resolve(
        &self,
        draft: &SpawnFormDraft,
        revision: u64,
        context: &SpawnContext,
    ) -> SpawnFormDraft {
        let mut effective = draft.clone();
        if self.revision != revision {
            let same_checkout = self.path.is_some()
                && self.path == context.project_path
                && draft.base_branch == context.default_base_branch;
            if let Some(profile) = context
                .profiles
                .get(&draft.harness_id)
                .filter(|_| same_checkout)
            {
                if !profile.supports_headless {
                    effective.mode = CreateTicketMode::Interactive;
                }
            } else {
                refresh_project_draft(&mut effective, context);
            }
        }
        effective
    }
}

#[derive(Clone, Copy)]
struct ProjectDraft {
    form: Signal<SpawnFormDraft>,
    project: Signal<DraftProject>,
}

impl ProjectDraft {
    fn peek(self, revision: u64, context: &SpawnContext) -> SpawnFormDraft {
        self.project
            .peek()
            .resolve(&self.form.peek(), revision, context)
    }

    fn read(self, revision: u64, context: &SpawnContext) -> SpawnFormDraft {
        self.project
            .read()
            .resolve(&self.form.read(), revision, context)
    }
}

fn use_project_draft(
    context: &SpawnContext,
    project_revision: u64,
    mut feedback: SubmissionFeedback,
    auth_refresh: AuthRefresh,
) -> ProjectDraft {
    let mut draft = ProjectDraft {
        form: use_signal(|| SpawnFormDraft::for_context(context)),
        project: use_signal(|| DraftProject {
            revision: project_revision,
            path: context.project_path.clone(),
        }),
    };
    let context = context.clone();
    use_effect(use_reactive!(|context, project_revision| {
        let state = feedback.state.read();
        let failed = matches!(*state, SubmitState::Failed { .. });
        let editable = failed || matches!(*state, SubmitState::Idle);
        drop(state);
        if editable && project_revision != 0 && draft.project.peek().revision != project_revision {
            let effective = draft.peek(project_revision, &context);
            if draft.project.peek().path != context.project_path {
                auth_refresh.clear_error();
            }
            draft.form.set(effective);
            draft.project.set(DraftProject {
                revision: project_revision,
                path: context.project_path.clone(),
            });
            feedback.clear_input_errors();
            if failed {
                feedback.state.set(SubmitState::Idle);
            }
        }
    }));
    draft
}

#[derive(Clone, Copy)]
struct SubmissionFeedback {
    state: Signal<SubmitState>,
    validation_error: Signal<Option<ValidationError>>,
    missing_cli: Signal<bool>,
    cleanup_warning: Signal<bool>,
    on_created: EventHandler<String>,
}

impl SubmissionFeedback {
    fn clear_input_errors(mut self) {
        self.validation_error.set(None);
        self.missing_cli.set(false);
    }

    fn change_harness(
        mut self,
        mut draft: Signal<SpawnFormDraft>,
        auth_refresh: AuthRefresh,
        harness_id: String,
    ) {
        if draft.peek().harness_id != harness_id {
            draft.write().harness_id = harness_id;
            self.validation_error.set(None);
            auth_refresh.clear_error();
            if *self.missing_cli.peek() && matches!(*self.state.peek(), SubmitState::Failed { .. })
            {
                self.missing_cli.set(false);
                self.state.set(SubmitState::Idle);
            }
        }
    }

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

#[derive(Clone)]
struct ModalTarget {
    endpoint: OsString,
    fleet: FleetUiState,
    revision: u64,
    generation: u64,
}

impl ModalTarget {
    fn is_current(&self) -> bool {
        self.generation == *self.fleet.connection_generation.peek()
            && self.fleet.peek_selected_revision() == Some(self.revision)
    }
}

fn use_submission(
    target: ModalTarget,
    context: &SpawnContext,
    draft: ProjectDraft,
    mut feedback: SubmissionFeedback,
    auth_refresh: AuthRefresh,
) -> Callback<SubmissionAction> {
    let fleet = target.fleet;
    use_effect(move || {
        let generation = (fleet.connection_generation)();
        let receipt_lost = matches!(
            &*feedback.state.read(),
            SubmitState::Indeterminate { pending, receipt_unavailable: false, .. }
                if pending.connection_generation != generation
        );
        if receipt_lost
            && let SubmitState::Indeterminate {
                receipt_unavailable,
                ..
            } = &mut *feedback.state.write()
        {
            *receipt_unavailable = true;
        }
    });

    let context = context.clone();
    use_callback(move |action: SubmissionAction| {
        if !*fleet.daemon_connected.peek() {
            return;
        }
        if !matches!(action, SubmissionAction::CheckStatus)
            && (*auth_refresh.in_flight.peek() || !target.is_current())
        {
            return;
        }
        let effective = draft.peek(target.revision, &context);
        let prepared = action.prepare(
            &feedback.state.peek(),
            &effective,
            &context,
            fleet,
            target.revision,
        );
        let (request, pending) = match prepared {
            Ok(Some(submission)) => submission,
            Ok(None) => return,
            Err(error) => {
                feedback.validation_error.set(Some(error));
                return;
            }
        };
        feedback.clear_input_errors();
        feedback.state.set(SubmitState::Submitting);
        spawn(submit_ticket(
            target.endpoint.clone(),
            fleet,
            action,
            request,
            pending,
            feedback,
        ));
    })
}

#[derive(Clone, Copy)]
struct AuthRefresh {
    in_flight: Signal<bool>,
    error: Signal<Option<&'static str>>,
}

impl AuthRefresh {
    fn clear_error(mut self) {
        self.error.set(None);
    }

    fn use_request(
        mut self,
        target: ModalTarget,
        draft: Signal<SpawnFormDraft>,
        harness_id: Option<String>,
    ) -> Callback<()> {
        use_callback(move |()| {
            let Some(harness_id) = harness_id.as_ref() else {
                return;
            };
            if *self.in_flight.peek()
                || !*target.fleet.daemon_connected.peek()
                || !target.is_current()
            {
                return;
            }
            self.in_flight.set(true);
            self.clear_error();
            let target = target.clone();
            let harness_id = harness_id.clone();
            spawn(async move {
                let result =
                    refresh_harness_auth_from_ui(target.endpoint.clone(), Some(harness_id.clone()))
                        .await;
                self.in_flight.set(false);
                if target.is_current() && draft.peek().harness_id == harness_id {
                    self.error.set(result.err().map(|code| match code {
                        RequestError::Busy => format_request_error(code),
                        _ => "Could not check harness auth. Try Refresh auth again.",
                    }));
                }
            });
        })
    }
}

#[component]
pub fn SpawnTicketModal(
    endpoint: OsString,
    fleet: FleetUiState,
    context: SpawnContext,
    project_revision: u64,
    submission: Signal<SubmitState>,
    on_close: EventHandler<()>,
    on_created: EventHandler<String>,
    #[props(default)] auth_action_slot: Option<Element>,
    #[props(default)] on_sign_in: Option<EventHandler<String>>,
    #[props(default)] auth_session_busy: bool,
    #[props(default)] auth_start_error: Option<String>,
) -> Element {
    let feedback = SubmissionFeedback {
        state: submission,
        validation_error: use_signal(|| None),
        missing_cli: use_signal(|| false),
        cleanup_warning: use_signal(|| false),
        on_created,
    };
    let auth_refresh = AuthRefresh {
        in_flight: use_signal(|| false),
        error: use_signal(|| None),
    };
    let target = ModalTarget {
        endpoint,
        fleet,
        revision: project_revision,
        generation: (fleet.connection_generation)(),
    };
    let draft = use_project_draft(&context, project_revision, feedback, auth_refresh);
    let submit = use_submission(target.clone(), &context, draft, feedback, auth_refresh);
    let change_harness = move |id| feedback.change_harness(draft.form, auth_refresh, id);

    let fields_disabled = matches!(
        *submission.read(),
        SubmitState::Submitting | SubmitState::Indeterminate { .. }
    );
    let values = draft.read(project_revision, &context);
    let harness_available = context.is_harness_available(&values.harness_id);
    let harness_warning = context.unavailable_harness_warning(&values.harness_id);
    let auth_warning = context.headless_auth_warning(&values.harness_id, values.mode);
    let headless_auth_blocked = auth_warning.is_some();
    let can_refresh_auth = !fields_disabled
        && (fleet.daemon_connected)()
        && project_revision != 0
        && context.profiles.contains_key(&values.harness_id);
    let sign_in = on_sign_in.filter(|_| context.can_in_app_sign_in(&values.harness_id));
    let sign_in_disabled = fields_disabled
        || !(fleet.daemon_connected)()
        || project_revision == 0
        || auth_session_busy;
    let harness_id = values.harness_id.clone();
    let guard_action = auth_action_slot.or_else(|| {
        sign_in.map(|handler| rsx! {
            SignInButton {
                id: "spawn-guard-sign-in", class: MODAL_SUBMIT_CLASS, harness_id: harness_id.clone(),
                disabled: sign_in_disabled, handler,
            }
        })
    });
    let form_action = matches!(
        context.harness_auth_readiness(&values.harness_id),
        AuthReadiness::NotSignedIn | AuthReadiness::Unknown
    ).then_some(sign_in).flatten().map(|handler| rsx! {
        SignInButton {
            id: "spawn-sign-in", class: MODAL_REFRESH_BUTTON_CLASS, harness_id: harness_id.clone(),
            disabled: sign_in_disabled, handler,
        }
    });
    let config_warning = context.config_warning.clone();
    let on_refresh_auth = auth_refresh.use_request(
        target,
        draft.form,
        can_refresh_auth.then(|| values.harness_id.clone()),
    );
    let refreshing_auth = (auth_refresh.in_flight)();
    let mut form = draft.form;
    let mut validation_error = feedback.validation_error;
    let change_mode = use_callback(move |mode| {
        form.write().mode = mode;
        validation_error.set(None);
    });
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
                    SpawnFormFields {
                        draft: form, values, context, on_harness_change: change_harness, on_mode_change: change_mode,
                        disabled: fields_disabled || project_revision == 0,
                        can_refresh_auth, refreshing_auth, on_refresh_auth, sign_in: form_action,
                    }
                    SpawnStatusBanner {
                        fleet, submission, validation_error, config_warning, harness_warning, cleanup_warning: feedback.cleanup_warning,
                        auth_warning, auth_action_slot: guard_action, fields_disabled,
                        on_switch_interactive: move |()| change_mode.call(CreateTicketMode::Interactive),
                        refresh_error: (auth_refresh.error)(),
                    }
                    if let Some(error) = auth_start_error {
                        p { role: "alert", class: FAILED_TEXT, "{error}" }
                    }
                    SpawnModalActions {
                        fleet, submission, submit, on_close, harness_available, project_revision,
                        headless_auth_blocked, refreshing_auth,
                    }
                }
            }
        }
    }
}

#[component]
fn SignInButton(
    id: &'static str,
    class: &'static str,
    harness_id: String,
    disabled: bool,
    handler: EventHandler<String>,
) -> Element {
    rsx! {
        button {
            id, class, r#type: "button", disabled,
            onclick: move |_| { if !disabled { handler.call(harness_id.clone()); } },
            "Sign in"
        }
    }
}

#[component]
fn SpawnFormFields(
    mut draft: Signal<SpawnFormDraft>,
    values: SpawnFormDraft,
    context: SpawnContext,
    on_harness_change: EventHandler<String>,
    on_mode_change: EventHandler<CreateTicketMode>,
    disabled: bool,
    can_refresh_auth: bool,
    refreshing_auth: bool,
    on_refresh_auth: EventHandler<()>,
    sign_in: Option<Element>,
) -> Element {
    let mode = if values.mode == CreateTicketMode::Headless {
        "headless"
    } else {
        "interactive"
    };
    let refresh_label = if refreshing_auth {
        "Checking…"
    } else {
        "Refresh auth"
    };

    rsx! {
        fieldset {
            class: "space-y-3",
            disabled,
            div { class: "space-y-1",
                div { class: "{MODAL_AUTH_ROW_CLASS}",
                    div { class: "flex items-center gap-2",
                        label { r#for: "spawn-harness", class: "text-zinc-300", "Harness" }
                        AuthReadinessBadge { readiness: context.harness_auth_readiness(&values.harness_id) }
                    }
                    div { class: "flex items-center gap-2",
                        button {
                            id: "spawn-refresh-auth",
                            r#type: "button",
                            class: "{MODAL_REFRESH_BUTTON_CLASS}",
                            disabled: !can_refresh_auth || refreshing_auth,
                            onclick: move |_| on_refresh_auth.call(()),
                            "{refresh_label}"
                        }
                        {sign_in}
                    }
                }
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
                        let mode = if event.value() == "headless" {
                            CreateTicketMode::Headless
                        } else {
                            CreateTicketMode::Interactive
                        };
                        on_mode_change.call(mode);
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
    auth_warning: Option<String>,
    auth_action_slot: Option<Element>,
    on_switch_interactive: EventHandler<()>,
    fields_disabled: bool,
    refresh_error: Option<&'static str>,
) -> Element {
    let state = submission.read();
    rsx! {
        if let Some(warning) = config_warning {
            p { class: "{FAILED_TEXT}", "{warning}" }
        }
        if let Some(warning) = harness_warning {
            p { role: "status", class: "{MODAL_WARNING_CLASS}", "{warning}" }
        }
        if let Some(warning) = auth_warning {
            div { id: "spawn-headless-auth-guard", class: "{MODAL_WARNING_CLASS}",
                p { role: "status", "{warning}" }
                div { id: "spawn-auth-action-slot", class: "{MODAL_AUTH_ACTIONS_CLASS}",
                    button {
                        id: "spawn-switch-interactive",
                        r#type: "button",
                        class: "{MODAL_REFRESH_BUTTON_CLASS}",
                        disabled: fields_disabled,
                        onclick: move |_| on_switch_interactive.call(()),
                        "Switch to Interactive PTY"
                    }
                    {auth_action_slot}
                }
            }
        }
        if let Some(error) = refresh_error {
            p { role: "alert", class: "{FAILED_TEXT}", "{error}" }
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
    headless_auth_blocked: bool,
    refreshing_auth: bool,
) -> Element {
    let connected = (fleet.daemon_connected)();
    let state = submission.read();
    let submitting = matches!(*state, SubmitState::Submitting);
    let can_submit = connected
        && project_revision != 0
        && harness_available
        && !headless_auth_blocked
        && !refreshing_auth;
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
