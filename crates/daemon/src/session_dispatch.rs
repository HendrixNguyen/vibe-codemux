//! Bounded routing for explicitly configured and newly admitted sessions.
use std::{collections::HashMap, error::Error, ffi::OsString, future::Future, io, path::PathBuf};

use core_protocol::{
    AuthSessionInfo, AuthSessionState, ClientRequest, ControlReply, CreateTicketMode, RemoveStatus,
    RemoveTicketOutcome, RequestError, TicketLane, TriageAction,
};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinError, JoinHandle, JoinSet},
};

use crate::{
    admission::HarnessUnavailableError,
    auth_probe::AuthUpdates,
    auth_terminal::{
        AuthCommand, AuthTerminalOutcome, AuthTerminalSession, resolve_login_launch, valid_auth_id,
    },
    local_ipc::{EventPublisher, RoutedRequest, viewport::ViewportRegistry},
    project_state::{PreparedSelection, ProjectState},
    ticket_merge::{self, MergeParams},
    ticket_session::{
        AdmissionSnapshotError, CreateSessionParams, TicketSession,
        hooks::ManagedHookFilter,
        parent_notice::{PARENT_NOTICE_QUEUE, ParentNotice},
    },
    worktree::valid_ticket_id,
    worktree_cleanup::{self, CleanupConfirmation, InspectParams, Inspection},
};

pub struct DispatchConfig {
    pub projects: ProjectState,
    pub worktree_root: PathBuf,
    pub ipc_endpoint: OsString,
}

pub async fn run(
    initial: Option<TicketSession>,
    config: DispatchConfig,
    registry: ViewportRegistry,
    requests: mpsc::Receiver<RoutedRequest>,
    events: EventPublisher,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    run_inner(
        initial,
        config,
        registry,
        requests,
        events,
        shutdown,
        #[cfg(test)]
        DispatchHooks::default(),
    )
    .await
}

async fn run_inner(
    initial: Option<TicketSession>,
    config: DispatchConfig,
    registry: ViewportRegistry,
    mut requests: mpsc::Receiver<RoutedRequest>,
    events: EventPublisher,
    shutdown: impl Future<Output = ()>,
    #[cfg(test)] hooks: DispatchHooks,
) -> io::Result<()> {
    let mut dispatch = Dispatcher::new(
        config,
        registry,
        events,
        #[cfg(test)]
        hooks,
    );
    if let Some(session) = initial {
        dispatch.add_worker(session);
    }
    tokio::pin!(shutdown);
    let result = loop {
        let step = tokio::select! {
            biased;
            () = &mut shutdown => break Ok(()),
            finished = dispatch.workers.join_next(), if !dispatch.workers.is_empty() => {
                dispatch.finish_worker(finished.expect("worker completed"), false)
            }
            completed = dispatch.admissions.join_next(), if !dispatch.admissions.is_empty() => {
                completed.expect("admission completed").map(|admission| {
                    dispatch.finish_admission(admission);
                }).map_err(io::Error::other)
            }
            completed = dispatch.resumes.join_next(), if !dispatch.resumes.is_empty() => {
                completed.expect("resume completed").map(|resumed| {
                    dispatch.finish_resume(resumed);
                }).map_err(io::Error::other)
            }
            finished = dispatch.inspections.join_next(), if !dispatch.inspections.is_empty() => {
                finished.expect("inspection completed").map(|inspection| {
                    dispatch.finish_inspection(inspection);
                    dispatch.maybe_start_pending_auth_reprobe();
                }).map_err(io::Error::other)
            }
            finished = dispatch.diff_inspections.join_next(), if !dispatch.diff_inspections.is_empty() => {
                finished.expect("diff inspection completed").map(|(reply, response)| {
                    let _ = reply.send(response);
                }).map_err(io::Error::other)
            }
            finished = dispatch.removals.join_next(), if !dispatch.removals.is_empty() => {
                finished.expect("removal completed").map(|(reply, outcome, stopped_worker)| {
                    dispatch.finish_removal(reply, outcome, stopped_worker);
                }).map_err(io::Error::other)
            }
            outcome = wait_for_task(dispatch.selection.as_mut().map(|pending| &mut pending.task)) => {
                dispatch.complete_selection(outcome);
                Ok(())
            }
            outcome = wait_for_task(dispatch.merge.as_mut().map(|pending| &mut pending.task)) => {
                dispatch.complete_merge(outcome);
                Ok(())
            }
            outcome = wait_for_task(dispatch.auth_refresh.as_mut().map(|pending| &mut pending.task)) => {
                dispatch.complete_auth_refresh(outcome);
                Ok(())
            }
            outcome = wait_for_task(dispatch.auth_start.as_mut()) => {
                dispatch.complete_auth_start(outcome)
            }
            outcome = wait_for_task(dispatch.auth_session.as_mut().map(|active| &mut active.task)) => {
                dispatch.complete_auth_session(outcome);
                Ok(())
            }
            request = requests.recv() => {
                let Some(request) = request else { break Ok(()); };
                dispatch.handle(request);
                Ok(())
            }
        };
        if step.is_err() {
            break step;
        }
    };
    requests.close();
    result.and(dispatch.shutdown().await)
}

type WorkerResult = (String, io::Result<()>);
type AdmissionResult =
    Result<crate::admission::Admission<TicketSession>, Box<dyn Error + Send + Sync>>;
type CompletedAdmission = (ReplySender, Option<String>, AdmissionResult);
type Receipt = ([u8; 32], Option<ControlReply>);

struct WorkerHandle {
    route: mpsc::Sender<RoutedRequest>,
    notices: mpsc::Sender<ParentNotice>,
    cancel: Option<oneshot::Sender<()>>,
    hook_filter: Option<ManagedHookFilter>,
    reaped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    prior_teardown_unverified: bool,
}

struct PendingRemoval {
    reply: ReplySender,
    cleanup: Option<(InspectParams, Inspection, CleanupConfirmation)>,
    id: String,
}

enum CompletedInspection {
    Preview(ReplySender, Inspection),
    Preflight(
        ReplySender,
        Box<InspectParams>,
        CleanupConfirmation,
        Inspection,
    ),
}

struct ActiveAuthSession {
    info: AuthSessionInfo,
    commands: mpsc::Sender<AuthCommand>,
    stop: watch::Sender<bool>,
    stopping_replies: Vec<ReplySender>,
    task: JoinHandle<AuthTerminalOutcome>,
}

enum AuthStartOutcome {
    Launched {
        seq: u64,
        info: AuthSessionInfo,
        reply: ReplySender,
        result: Result<Box<AuthTerminalSession>, RequestError>,
    },
    Cancelled(io::Result<()>),
}

struct Dispatcher {
    config: DispatchConfig,
    registry: ViewportRegistry,
    events: EventPublisher,
    selection: Option<PendingSelection>,
    merge: Option<PendingMerge>,
    auth_refresh: Option<PendingAuthRefresh>,
    auth_start: Option<JoinHandle<AuthStartOutcome>>,
    auth_session: Option<ActiveAuthSession>,
    next_auth_seq: u64,
    pending_auth_reprobe: Option<String>,
    stop: watch::Sender<bool>,
    workers: JoinSet<WorkerResult>,
    admissions: JoinSet<CompletedAdmission>,
    resumes: JoinSet<CompletedResume>,
    pending_resumes: std::collections::HashSet<String>,
    // Keep old keys reserved for the daemon's lifetime.
    receipts: HashMap<String, Receipt>,
    routes: HashMap<String, WorkerHandle>,
    inspections: JoinSet<CompletedInspection>,
    diff_registrations: HashMap<String, crate::diff_watcher::Registration>,
    diff_inspections: JoinSet<(ReplySender, ControlReply)>,
    removals: JoinSet<(ReplySender, RemoveTicketOutcome, bool)>,
    removal_preflight: bool,
    pending_removals: HashMap<String, PendingRemoval>,
    unverified_teardowns: std::collections::HashSet<String>,
    #[cfg(test)]
    hooks: DispatchHooks,
}

impl Dispatcher {
    fn new(
        config: DispatchConfig,
        registry: ViewportRegistry,
        events: EventPublisher,
        #[cfg(test)] hooks: DispatchHooks,
    ) -> Self {
        Self {
            config,
            registry,
            events,
            selection: None,
            merge: None,
            auth_refresh: None,
            auth_start: None,
            auth_session: None,
            next_auth_seq: 0,
            pending_auth_reprobe: None,
            stop: watch::channel(false).0,
            workers: JoinSet::new(),
            admissions: JoinSet::new(),
            resumes: JoinSet::new(),
            pending_resumes: std::collections::HashSet::new(),
            inspections: JoinSet::new(),
            diff_registrations: HashMap::new(),
            diff_inspections: JoinSet::new(),
            removals: JoinSet::new(),
            removal_preflight: false,
            pending_removals: HashMap::new(),
            unverified_teardowns: std::collections::HashSet::new(),
            receipts: HashMap::new(),
            routes: HashMap::new(),
            #[cfg(test)]
            hooks,
        }
    }

    fn handle(&mut self, command: RoutedRequest) {
        if command.reply.is_closed() {
            return;
        }
        let RoutedRequest { request, reply } = command;
        match request {
            ClientRequest::SelectProject { path } => {
                self.select_project(path, reply);
            }
            ClientRequest::LookupCreateTicket { client_request_key } => {
                let response = self
                    .receipt(&client_request_key)
                    .map(|entry| {
                        entry.map_or(error_reply(RequestError::NotFound), |(_, response)| {
                            receipt_reply(response.as_ref())
                        })
                    })
                    .unwrap_or_else(error_reply);
                let _ = reply.send(response);
            }
            ClientRequest::CreateTicket { .. } => {
                self.admit(request, reply);
            }
            ClientRequest::RefreshHarnessAuth { harness_id } => {
                self.refresh_harness_auth(harness_id, reply);
            }
            ClientRequest::StartAuthSession { harness_id } => {
                self.start_auth_session(harness_id, reply);
            }
            ClientRequest::StopAuthSession { session_id } => {
                self.stop_auth_session(&session_id, reply);
            }
            ClientRequest::AuthPtyInputBytes {
                session_id,
                raw_bytes,
            } => {
                self.route_auth_command(&session_id, AuthCommand::Input { raw_bytes, reply });
            }
            ClientRequest::AuthPtyResize {
                session_id,
                rows,
                cols,
            } => {
                self.route_auth_command(&session_id, AuthCommand::Resize { rows, cols, reply });
            }
            ClientRequest::InspectRemoveTicket { ticket_id } => {
                self.inspect_removal(ticket_id, reply);
            }
            ClientRequest::RemoveTicket {
                ticket_id,
                cleanup_worktree,
                force,
                confirmation_token,
            } => {
                let confirmation = if force {
                    CleanupConfirmation::Forced(confirmation_token)
                } else {
                    CleanupConfirmation::Unforced
                };
                self.remove_ticket(ticket_id, cleanup_worktree, confirmation, reply);
            }
            ClientRequest::ListHarnesses => {
                self.list_harnesses(reply);
            }
            ClientRequest::GetStatus { ticket_id } => {
                self.get_status(ticket_id.as_deref(), reply);
            }
            ClientRequest::InspectDiff { ticket_id } => {
                self.inspect_diff(ticket_id, reply);
            }
            ClientRequest::ResumeTicket { ticket_id } => {
                self.resume_ticket(ticket_id, reply);
            }
            ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::TriggerMerge,
            } => {
                self.trigger_merge(ticket_id, reply);
            }
            ClientRequest::PtyInputBytes { ref ticket_id, .. }
            | ClientRequest::PtyResize { ref ticket_id, .. }
            | ClientRequest::TriageAction { ref ticket_id, .. }
            | ClientRequest::HookNotify { ref ticket_id, .. } => {
                if self.pending_removals.contains_key(ticket_id) {
                    let _ = reply.send(error_reply(RequestError::Busy));
                } else {
                    route_request(
                        self.routes.get(ticket_id).map(|worker| &worker.route),
                        RoutedRequest { request, reply },
                    );
                }
            }
        }
    }

    fn project_request_pending(&self) -> bool {
        self.selection.is_some() || self.auth_refresh.is_some()
    }

    fn merge_in_progress(&self) -> bool {
        self.merge.is_some()
    }

    fn removal_in_progress(&self) -> bool {
        self.removal_preflight || !self.pending_removals.is_empty() || !self.removals.is_empty()
    }

    fn removal_params(&self, id: &str) -> Result<InspectParams, RequestError> {
        let (ticket, path) = self
            .events
            .ticket_record(id)
            .ok_or(RequestError::NotFound)?;
        Ok(InspectParams {
            ticket,
            path,
            project: self.config.projects.active().cloned(),
            root: self.config.worktree_root.clone(),
            other_workspaces: self.events.other_active_workspaces(id),
        })
    }

    fn removal_session(&self, id: &str) -> (bool, Option<ManagedHookFilter>) {
        self.routes
            .get(id)
            .map_or((false, None), |worker| (true, worker.hook_filter.clone()))
    }

    fn inspect_removal(&mut self, id: String, reply: ReplySender) {
        if self.removal_in_progress()
            || self.project_request_pending()
            || self.merge_in_progress()
            || self.inspections.len() >= 8
        {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let params = match self.removal_params(&id) {
            Ok(params) => params,
            Err(error) => {
                let _ = reply.send(error_reply(error));
                return;
            }
        };
        let (active, filter) = self.removal_session(&id);
        self.inspections.spawn_blocking(move || {
            CompletedInspection::Preview(
                reply,
                worktree_cleanup::inspect_ticket_removal(&params, active, filter.as_ref()),
            )
        });
    }

    fn remove_ticket(
        &mut self,
        id: String,
        cleanup: bool,
        confirmation: CleanupConfirmation,
        reply: ReplySender,
    ) {
        if self.removal_in_progress()
            || self.project_request_pending()
            || self.merge_in_progress()
            || !self.admissions.is_empty()
            || !self.resumes.is_empty()
        {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let params = match self.removal_params(&id) {
            Ok(params) => params,
            Err(error) => {
                let _ = reply.send(error_reply(error));
                return;
            }
        };
        if !cleanup {
            self.stop_for_removal(PendingRemoval {
                reply,
                id,
                cleanup: None,
            });
            return;
        }
        if !valid_ticket_id(&id) {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        self.removal_preflight = true;
        let (active, filter) = self.removal_session(&id);
        self.inspections.spawn_blocking(move || {
            let check = worktree_cleanup::inspect_ticket_removal(&params, active, filter.as_ref());
            CompletedInspection::Preflight(reply, Box::new(params), confirmation, check)
        });
    }

    fn check_teardown(&self, inspection: &mut Inspection) {
        let id = &inspection.summary.ticket_id;
        if self.unverified_teardowns.contains(id) || self.events.teardown_unverified(id) {
            inspection.block(
                inspection.summary.ownership,
                core_protocol::RemoveRefusalReason::SessionTeardownUnverified,
                "The daemon could not verify that the ticket's PTY child exited. Dismiss the ticket to preserve the worktree and branch.".into(),
            );
        }
    }

    fn finish_inspection(&mut self, completed: CompletedInspection) {
        match completed {
            CompletedInspection::Preview(reply, mut inspection) => {
                self.check_teardown(&mut inspection);
                let _ = reply.send(ControlReply::RemoveInspection {
                    inspection: inspection.summary,
                });
            }
            CompletedInspection::Preflight(reply, params, confirmation, mut inspection) => {
                self.removal_preflight = false;
                if reply.is_closed() {
                    return;
                }
                self.check_teardown(&mut inspection);
                if let Some(outcome) = inspection.refusal(&confirmation, false) {
                    let _ = reply.send(ControlReply::RemoveResult { outcome });
                } else {
                    self.stop_for_removal(PendingRemoval {
                        reply,
                        id: params.ticket.id.clone(),
                        cleanup: Some((*params, inspection, confirmation)),
                    });
                }
            }
        }
    }

    fn stop_for_removal(&mut self, removal: PendingRemoval) {
        let id = &removal.id;
        if let Some(worker) = self.routes.get_mut(id) {
            if removal.cleanup.is_some()
                && let Err(error) = self.events.set_teardown_unverified(id, true)
            {
                eprintln!("event=removal_teardown_save_failed ticket={id:?} message={error:?}");
                let _ = removal.reply.send(error_reply(RequestError::SessionIo));
                return;
            }
            if let Some(cancel) = worker.cancel.take() {
                let _ = cancel.send(());
            }
            self.pending_removals.insert(id.clone(), removal);
        } else {
            self.start_removal(removal, false);
        }
    }

    fn start_removal(&mut self, removal: PendingRemoval, stopped_worker: bool) {
        let PendingRemoval { reply, id, cleanup } = removal;
        if let Some((mut params, inspection, confirmation)) = cleanup {
            #[cfg(test)]
            if let Some(hook) = &self.hooks.before_removal {
                hook();
            }
            params.other_workspaces = self.events.other_active_workspaces(&id);
            self.removals.spawn_blocking(move || {
                (
                    reply,
                    worktree_cleanup::cleanup_ticket_worktree(
                        &params,
                        confirmation,
                        inspection,
                        stopped_worker,
                    ),
                    stopped_worker,
                )
            });
        } else {
            self.finish_removal(
                reply,
                worktree_cleanup::removal_outcome(id, RemoveStatus::Dismissed),
                false,
            );
        }
    }

    fn finish_removal(
        &mut self,
        reply: ReplySender,
        mut outcome: RemoveTicketOutcome,
        stopped_worker: bool,
    ) {
        let id = &outcome.ticket_id;
        let reconcile = if outcome.status == RemoveStatus::Dismissed || outcome.worktree_removed {
            self.events
                .remove_ticket(id)
                .map(|removed| outcome.state_removed = removed)
        } else {
            Ok(())
        };
        let unregister = if outcome.state_removed {
            self.unverified_teardowns.remove(id);
            self.diff_registrations.remove(id);
            Ok(())
        } else {
            let lane = if stopped_worker {
                self.events.fail_stopped_removal(id)
            } else {
                Ok(())
            };
            lane.and(self.events.unregister_ticket_workspace(id))
        };
        let response = match reconcile.and(unregister) {
            Ok(()) => ControlReply::RemoveResult { outcome },
            Err(error) => {
                eprintln!("event=ticket_removal_snapshot_failed ticket={id:?} message={error:?}");
                error_reply(RequestError::SessionIo)
            }
        };
        let _ = reply.send(response);
        self.maybe_start_pending_auth_reprobe();
    }

    fn select_project(&mut self, path: String, reply: ReplySender) {
        if self.auth_slot_reserved() || self.project_change_blocked() {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        self.selection = Some(begin_selection(
            &self.config.projects,
            path,
            reply,
            #[cfg(test)]
            self.hooks.selection.clone(),
        ));
    }

    fn project_change_blocked(&self) -> bool {
        self.project_request_pending()
            || self.merge_in_progress()
            || !self.admissions.is_empty()
            || !self.resumes.is_empty()
            || self.removal_in_progress()
    }

    fn refresh_harness_auth(&mut self, harness_id: Option<String>, reply: ReplySender) {
        if self.project_change_blocked() {
            let _ = reply.send(error_reply(RequestError::Busy));
        } else {
            self.start_auth_refresh(harness_id, Some(reply));
        }
    }

    fn start_auth_refresh(&mut self, harness_id: Option<String>, reply: Option<ReplySender>) {
        let plan = match self.config.projects.plan_auth_refresh(harness_id) {
            Ok(plan) => plan,
            Err(code) => {
                if let Some(reply) = reply {
                    let _ = reply.send(error_reply(code));
                }
                return;
            }
        };
        let auth_probe = self.config.projects.auth_probe.clone();
        let task = tokio::spawn(async move {
            auth_probe
                .project(&plan.harnesses, &plan.checkout, plan.harness_id.as_deref())
                .await
        });
        self.auth_refresh = Some(PendingProjectRequest { reply, task });
    }

    fn maybe_start_pending_auth_reprobe(&mut self) {
        if !self.project_change_blocked()
            && let Some(harness_id) = self.pending_auth_reprobe.take()
        {
            self.start_auth_refresh(Some(harness_id), None);
        }
    }

    fn auth_slot_reserved(&self) -> bool {
        self.auth_start.is_some() || self.auth_session.is_some()
    }

    fn start_auth_session(&mut self, harness_id: String, reply: ReplySender) {
        if self.auth_slot_reserved() || self.project_change_blocked() {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let Some(project) = self.config.projects.active() else {
            let _ = reply.send(error_reply(RequestError::UnsupportedRequest));
            return;
        };
        let Some(seq) = self.next_auth_seq.checked_add(1) else {
            let _ = reply.send(error_reply(RequestError::SessionIo));
            return;
        };
        let harnesses = project.info.harnesses.clone();
        let checkout = project.trusted.checkout().to_path_buf();
        let registry = self.registry.clone();
        #[cfg(test)]
        let allow_fixture_paths = self.config.projects.auth_probe.allow_fixture_paths;
        #[cfg(test)]
        let after_spawn = self.hooks.after_auth_spawn.clone();
        self.auth_start = Some(tokio::task::spawn_blocking(move || {
            let session_id = format!("auth:{seq}");
            let result = resolve_login_launch(
                &harness_id,
                &harnesses,
                &checkout,
                #[cfg(test)]
                allow_fixture_paths,
            )
            .and_then(|plan| {
                AuthTerminalSession::spawn(session_id.clone(), plan, registry, &checkout)
                    .map(Box::new)
                    .map_err(|_| RequestError::SessionIo)
            });
            #[cfg(test)]
            if result.is_ok()
                && let Some(after_spawn) = after_spawn
            {
                after_spawn();
            }
            let info = AuthSessionInfo {
                session_id,
                harness_id,
                state: AuthSessionState::Running,
            };
            AuthStartOutcome::Launched {
                seq,
                info,
                reply,
                result,
            }
        }));
    }

    fn complete_auth_start(
        &mut self,
        outcome: Result<AuthStartOutcome, JoinError>,
    ) -> io::Result<()> {
        self.auth_start = None;
        let (seq, info, reply, result) = match outcome.map_err(io::Error::other)? {
            AuthStartOutcome::Launched {
                seq,
                info,
                reply,
                result,
            } => (seq, info, reply, result),
            AuthStartOutcome::Cancelled(result) => return result,
        };
        let session = match result {
            Ok(session) => session,
            Err(code) => {
                let _ = reply.send(error_reply(code));
                return Ok(());
            }
        };
        if reply
            .send(ControlReply::AuthSessionStarted {
                session: info.clone(),
            })
            .is_err()
        {
            // Hold the slot until the uncommitted viewport ID can safely be reused.
            self.auth_start = Some(tokio::spawn(async move {
                AuthStartOutcome::Cancelled(session.cancel().await)
            }));
            return Ok(());
        }
        self.next_auth_seq = seq;
        let (commands, rx) = mpsc::channel(8);
        let (stop, stop_rx) = watch::channel(false);
        let _ = self.events.publish_auth_session(Some(info.clone()));
        self.auth_session = Some(ActiveAuthSession {
            info,
            commands,
            stop,
            stopping_replies: Vec::new(),
            task: tokio::spawn(session.run(rx, stop_rx)),
        });
        Ok(())
    }

    fn stop_auth_session(&mut self, session_id: &str, reply: ReplySender) {
        let code = if !valid_auth_id(session_id) {
            RequestError::InvalidRequest
        } else if let Some(active) = self
            .auth_session
            .as_mut()
            .filter(|active| active.info.session_id == session_id)
        {
            active.stop.send_replace(true);
            active.stopping_replies.push(reply);
            return;
        } else {
            RequestError::NotFound
        };
        let _ = reply.send(error_reply(code));
    }

    fn route_auth_command(&self, session_id: &str, command: AuthCommand) {
        if !valid_auth_id(session_id) || !command.is_valid() {
            command.reject(RequestError::InvalidRequest);
            return;
        }
        let Some(active) = self
            .auth_session
            .as_ref()
            .filter(|active| active.info.session_id == session_id && !*active.stop.borrow())
        else {
            command.reject(RequestError::NotFound);
            return;
        };
        match active.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => command.reject(RequestError::Busy),
            Err(mpsc::error::TrySendError::Closed(command)) => {
                command.reject(RequestError::NotFound)
            }
        }
    }

    fn complete_auth_session(
        &mut self,
        outcome: Result<AuthTerminalOutcome, tokio::task::JoinError>,
    ) {
        let active = self.auth_session.take().expect("auth session completed");
        let (session_id, harness_id, exit_code, cleaned_up) = match outcome {
            Ok(outcome) => (
                outcome.session_id,
                outcome.harness_id,
                outcome.exit_code,
                outcome.cleaned_up,
            ),
            Err(_) => (active.info.session_id, active.info.harness_id, None, false),
        };
        let _ = self.events.publish_auth_session(Some(AuthSessionInfo {
            session_id,
            harness_id: harness_id.clone(),
            state: AuthSessionState::Exited { exit_code },
        }));
        self.pending_auth_reprobe = Some(harness_id);
        self.maybe_start_pending_auth_reprobe();
        for reply in active.stopping_replies {
            let _ = reply.send(if cleaned_up {
                ControlReply::Ok { ticket_id: None }
            } else {
                error_reply(RequestError::SessionIo)
            });
        }
    }

    fn receipt(&self, key: &str) -> Result<Option<&Receipt>, RequestError> {
        if !is_valid_request_key(key) {
            return Err(RequestError::InvalidRequest);
        }
        Ok(self.receipts.get(key))
    }

    // Admission reuses the existing wire reply and only returns Ok/Error variants.
    #[allow(clippy::result_large_err)]
    #[allow(clippy::type_complexity)]
    fn check_admission(
        &self,
        request: &ClientRequest,
    ) -> Result<
        (
            &crate::admission::TrustedProject,
            &str,
            &std::collections::BTreeMap<String, core_protocol::ProjectHarness>,
        ),
        ControlReply,
    > {
        let ClientRequest::CreateTicket {
            title,
            base_branch,
            parent_id,
            prompt,
            mode,
            client_request_key,
            expected_project_revision,
            verify_cmd,
            max_retries,
            ..
        } = request
        else {
            unreachable!("admission requires CreateTicket");
        };
        if let Some(key) = client_request_key
            && let Some((original, response)) = self.receipt(key).map_err(error_reply)?
        {
            return Err(if *original == fingerprint(request) {
                receipt_reply(response.as_ref())
            } else {
                error_reply(RequestError::InvalidRequest)
            });
        }
        if self.project_request_pending() || self.merge_in_progress() || self.removal_in_progress()
        {
            return Err(error_reply(RequestError::Busy));
        }
        check_project_revision(&self.config.projects, *expected_project_revision)
            .map_err(error_reply)?;
        let invalid_base = !base_branch.is_empty()
            && (base_branch.trim().is_empty()
                || base_branch.len() > 256
                || base_branch.chars().any(char::is_control));
        if title.trim().is_empty()
            || title.len() > 256
            || title.chars().any(char::is_control)
            || invalid_base
            || parent_id.as_deref().is_some_and(|id| !valid_parent_id(id))
            || verify_cmd
                .as_deref()
                .is_some_and(|cmd| !valid_verify_cmd(cmd))
            || max_retries.is_some_and(|retries| retries > u32::from(u8::MAX))
            || prompt.len() > 8192
            || prompt.contains('\0')
            || (*mode == CreateTicketMode::Headless && prompt.trim().is_empty())
        {
            return Err(error_reply(RequestError::InvalidRequest));
        }
        let project = self
            .config
            .projects
            .active()
            .ok_or(error_reply(RequestError::UnsupportedRequest))?;
        let limit = u64::from(project.config.max_concurrent_workers);
        if (client_request_key.is_some() && self.receipts.len() >= 256)
            || !self.admissions.is_empty()
            || !has_capacity(
                limit,
                self.routes.len(),
                self.admissions.len() + self.resumes.len(),
            )
        {
            return Err(error_reply(RequestError::Busy));
        }
        Ok((
            &project.trusted,
            project.config.base_branch.as_str(),
            &project.info.harnesses,
        ))
    }

    fn admit(&mut self, request: ClientRequest, reply: ReplySender) {
        let (project, default_base, probed_harnesses) = match self.check_admission(&request) {
            Ok((project, default_base, harnesses)) => {
                (project.clone(), default_base.to_owned(), harnesses.clone())
            }
            Err(response) => {
                let _ = reply.send(response);
                return;
            }
        };
        let hash = match &request {
            ClientRequest::CreateTicket {
                client_request_key: Some(_),
                ..
            } => Some(fingerprint(&request)),
            _ => None,
        };
        let ClientRequest::CreateTicket {
            title,
            harness_id,
            base_branch,
            prompt,
            mode,
            parent_id,
            client_request_key: key,
            verify_cmd,
            goldfish_review,
            max_retries,
            ..
        } = request
        else {
            unreachable!("admission requires CreateTicket");
        };
        if let Some((key, hash)) = key.as_ref().zip(hash) {
            self.receipts.insert(key.clone(), (hash, None));
        }
        let effective_base = if base_branch.is_empty() {
            default_base
        } else {
            base_branch
        };
        let root = self.config.worktree_root.clone();
        let endpoint = self.config.ipc_endpoint.clone();
        let registry = self.registry.clone();
        let events = self.events.clone();
        #[cfg(test)]
        let hook = self.hooks.admission.clone();
        self.admissions.spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hook) = hook {
                hook();
            }
            let outcome = if key.is_none() && reply.is_closed() {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "admission requester disconnected",
                )
                .into())
            } else {
                TicketSession::provision_and_start_with_harnesses(
                    &project,
                    CreateSessionParams {
                        base: &effective_base,
                        harness: &harness_id,
                        title: &title,
                        prompt: &prompt,
                        mode,
                        root: Some(&root),
                        parent_id: parent_id.as_deref(),
                        verify_cmd: verify_cmd.as_deref(),
                        goldfish_review,
                        max_retries,
                    },
                    (registry, &events, &endpoint),
                    Some(&probed_harnesses),
                )
            };
            (reply, key, outcome)
        });
    }

    fn trigger_merge(&mut self, ticket_id: String, reply: ReplySender) {
        if !valid_read_ticket_id(&ticket_id) {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        if self.project_change_blocked() || self.pending_removals.contains_key(&ticket_id) {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let Some((ticket, worktree_path)) = self.events.ticket_record(&ticket_id) else {
            let _ = reply.send(error_reply(RequestError::NotFound));
            return;
        };
        let Some(active) = self.config.projects.active() else {
            let _ = reply.send(error_reply(RequestError::UnsupportedRequest));
            return;
        };
        if self.routes.contains_key(&ticket_id) || ticket.lane != TicketLane::ReadyToMerge {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        let Some(worktree_path) = worktree_path else {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        };
        let params = MergeParams {
            ticket,
            primary_checkout: active.trusted.checkout().to_owned(),
            worktree_path,
            base_branch: active.config.base_branch.clone(),
        };
        let task = tokio::task::spawn_blocking(move || ticket_merge::merge_ready_ticket(&params));
        self.merge = Some(PendingMerge {
            ticket_id,
            reply: Some(reply),
            task,
        });
    }

    fn complete_merge(&mut self, outcome: Result<Result<(), RequestError>, JoinError>) {
        let mut pending = self.merge.take().expect("merge completed");
        let reply = pending.reply.take().expect("merge has a reply");
        let response = match outcome {
            Ok(Ok(())) => {
                if let Some((mut ticket, _)) = self.events.ticket_record(&pending.ticket_id) {
                    if let Some(transition) =
                        state_engine::transition(Some(&ticket.lane), &state_engine::Event::Merge)
                    {
                        ticket.lane = transition.lane;
                        ticket.detached = false;
                        let _ = self.events.publish_current_ticket(ticket);
                    }
                    let _ = self.events.complete_ticket(&pending.ticket_id);
                }
                ControlReply::Ok { ticket_id: None }
            }
            Ok(Err(code)) => error_reply(code),
            Err(_) => error_reply(RequestError::SessionIo),
        };
        let _ = reply.send(response);
        self.maybe_start_pending_auth_reprobe();
    }

    fn complete_selection(&mut self, outcome: Result<SelectionResult, tokio::task::JoinError>) {
        let preparing = self.selection.take().expect("selection completed");
        finish_selection(
            &mut self.config.projects,
            &self.events,
            preparing.reply.expect("selection has a reply"),
            outcome,
        );
        self.maybe_start_pending_auth_reprobe();
    }

    fn complete_auth_refresh(&mut self, outcome: Result<AuthUpdates, tokio::task::JoinError>) {
        let pending = self.auth_refresh.take().expect("auth refresh completed");
        let response = outcome
            .map_err(|_| RequestError::SessionIo)
            .and_then(|updates| self.config.projects.commit_auth_refresh(updates))
            .map(|frame| {
                self.events.commit_project_frame(frame);
                ControlReply::Ok { ticket_id: None }
            })
            .unwrap_or_else(error_reply);
        if let Some(reply) = pending.reply {
            let _ = reply.send(response);
        }
        self.maybe_start_pending_auth_reprobe();
    }

    fn finish_admission(&mut self, (reply, key, outcome): CompletedAdmission) {
        let response = match outcome {
            Ok(admission) => {
                let id = admission.ticket;
                self.events
                    .register_ticket_workspace(&id, admission.worktree.path);
                self.add_worker(admission.session);
                ControlReply::Ok {
                    ticket_id: Some(id),
                }
            }
            Err(error) => admission_failure(error.as_ref()),
        };
        if let Some(key) = key {
            self.receipts
                .get_mut(&key)
                .expect("admission receipt exists")
                .1 = Some(response.clone());
        }
        let _ = reply.send(response);
        self.maybe_start_pending_auth_reprobe();
    }

    fn resume_ticket(&mut self, ticket_id: String, reply: ReplySender) {
        if !valid_ticket_id(&ticket_id) {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        let Some((ticket, worktree_path)) = self.events.ticket_record(&ticket_id) else {
            let _ = reply.send(error_reply(RequestError::NotFound));
            return;
        };
        if self.routes.contains_key(&ticket_id)
            || self.pending_resumes.contains(&ticket_id)
            || self.pending_removals.contains_key(&ticket_id)
            || self.project_request_pending()
            || self.removal_in_progress()
        {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        if matches!(ticket.lane, core_protocol::TicketLane::Merged)
            || self.unverified_teardowns.contains(&ticket_id)
            || self.events.teardown_unverified(&ticket_id)
        {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        let Some(recorded_path) = worktree_path else {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        };
        let Some(project) = self.config.projects.active() else {
            let _ = reply.send(error_reply(RequestError::UnsupportedRequest));
            return;
        };
        let limit = u64::from(project.config.max_concurrent_workers);
        if !has_capacity(
            limit,
            self.routes.len(),
            self.admissions.len() + self.resumes.len(),
        ) {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        self.pending_resumes.insert(ticket_id.clone());
        let other_workspaces: Vec<PathBuf> = self
            .events
            .other_active_workspaces(&ticket_id)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let trusted = project.trusted.clone();
        let base_branch = project.config.base_branch.clone();
        let probed_harnesses = project.info.harnesses.clone();
        let root = self.config.worktree_root.clone();
        let endpoint = self.config.ipc_endpoint.clone();
        let registry = self.registry.clone();
        self.resumes.spawn_blocking(move || {
            let result = TicketSession::resume_in_worktree(
                &trusted,
                &root,
                &base_branch,
                &ticket,
                &recorded_path,
                &other_workspaces,
                registry,
                &endpoint,
                Some(&probed_harnesses),
                &reply,
            );
            (reply, ticket_id, result)
        });
    }

    fn finish_resume(&mut self, completed: CompletedResume) {
        let (reply, ticket_id, result) = completed;
        self.pending_resumes.remove(&ticket_id);
        match result {
            Ok((checkout, session)) => {
                self.events.register_ticket_workspace(&ticket_id, checkout);
                self.add_worker(session);
                let _ = reply.send(ControlReply::Ok {
                    ticket_id: Some(ticket_id),
                });
            }
            Err(code) => {
                let _ = reply.send(error_reply(code));
            }
        }
        self.maybe_start_pending_auth_reprobe();
    }

    fn finish_worker(
        &mut self,
        finished: Result<WorkerResult, tokio::task::JoinError>,
        shutting_down: bool,
    ) -> io::Result<()> {
        let (id, result) = finished.map_err(io::Error::other)?;
        if let Some(reg) = self.diff_registrations.get_mut(&id) {
            #[cfg(any(unix, windows))]
            {
                reg.managed_hook = None;
            }
        }
        let reaped = self.routes.remove(&id).is_some_and(|worker| {
            !worker.prior_teardown_unverified
                && worker.reaped.load(std::sync::atomic::Ordering::Acquire)
        });
        if !reaped {
            self.unverified_teardowns.insert(id.clone());
        }
        let persisted = self.events.set_teardown_unverified(&id, !reaped);
        if let Some(removal) = self.pending_removals.remove(&id) {
            if removal.cleanup.is_none() || (reaped && result.is_ok() && persisted.is_ok()) {
                self.start_removal(removal, true);
            } else {
                let diagnostic = result.and(persisted).err().map_or_else(
                    || "no exit status reported".into(),
                    |error| error.to_string(),
                );
                let mut outcome =
                    worktree_cleanup::removal_outcome(id, RemoveStatus::PartialFailure);
                outcome.warnings.push(format!(
                    "Ticket worker teardown could not be verified: {diagnostic}"
                ));
                outcome.guidance = Some("Inspect the session status before trying cleanup again, or choose Dismiss only.".into());
                self.finish_removal(removal.reply, outcome, true);
            }
            return Ok(());
        }
        persisted?;
        if let Err(error) = result {
            if shutting_down {
                return Err(error);
            }
            eprintln!(
                "event=ticket_session_failed ticket={id:?} message={:?}",
                error.to_string()
            );
            self.events.fail_ticket(&id)?;
        } else {
            self.events.detach_ticket(&id)?;
        }
        self.events.complete_ticket(&id)?;
        if !shutting_down && !*self.stop.borrow() {
            self.notify_parent(&id);
        }
        Ok(())
    }

    /// Pushes the finished child's summary into its parent's PTY queue.
    /// Never blocks: a missing, full, or closing parent queue drops the notice.
    fn notify_parent(&self, child_id: &str) {
        let Some((ticket, _)) = self.events.ticket_record(child_id) else {
            return;
        };
        let Some(parent_id) = ticket.parent_id.as_deref() else {
            return;
        };
        if parent_id == ticket.id || self.pending_removals.contains_key(parent_id) {
            return;
        }
        let Some(notice) = ParentNotice::from_ticket(&ticket) else {
            return;
        };
        let Some(parent) = self.routes.get(parent_id) else {
            return;
        };
        if let Err(error) = parent.notices.try_send(notice) {
            eprintln!(
                "event=parent_notice_dropped parent={parent_id:?} child={child_id:?} reason={:?}",
                error.to_string(),
            );
        }
    }

    fn add_worker(&mut self, mut session: TicketSession) {
        let id = session.ticket_id().to_owned();
        if let Some(reg) = session.diff_registration() {
            self.diff_registrations.insert(id.clone(), reg);
        }
        let (sender, receiver) = mpsc::channel(8);
        let (notices, notice_queue) = mpsc::channel(PARENT_NOTICE_QUEUE);
        session.set_notice_receiver(notice_queue);
        let (cancel, cancelled) = oneshot::channel();
        self.routes.insert(
            id.clone(),
            WorkerHandle {
                route: sender,
                notices,
                cancel: Some(cancel),
                hook_filter: session.hook_filter(),
                reaped: session.reap_confirmation(),
                prior_teardown_unverified: self.events.teardown_unverified(&id)
                    || self.unverified_teardowns.contains(&id),
            },
        );
        let mut shutdown = self.stop.subscribe();
        let events = self.events.clone();
        self.workers.spawn(async move {
            let result = session
                .run(receiver, events, async {
                    tokio::select! {
                        _ = shutdown.changed() => {}
                        _ = cancelled => {}
                    }
                })
                .await;
            (id, result)
        });
    }

    async fn shutdown(mut self) -> io::Result<()> {
        self.pending_auth_reprobe = None;
        let mut result = Ok(());
        if let Some(starting) = self.auth_start.take() {
            result = match starting.await.map_err(io::Error::other) {
                Ok(AuthStartOutcome::Launched { reply, result, .. }) => {
                    let cleanup = match result {
                        Ok(session) => session.cancel().await,
                        Err(_) => Ok(()),
                    };
                    let _ = reply.send(error_reply(RequestError::SessionIo));
                    cleanup
                }
                Ok(AuthStartOutcome::Cancelled(cleanup)) => cleanup,
                Err(error) => Err(error),
            };
        }
        if let Some(active) = self.auth_session.take() {
            active.stop.send_replace(true);
            let _ = active.task.await;
            let _ = self.events.publish_auth_session(None);
            for reply in active.stopping_replies {
                let _ = reply.send(error_reply(RequestError::SessionIo));
            }
        }
        // Join blocking work before releasing the daemon instance lock.
        if let Some(preparing) = self.selection.as_mut() {
            let outcome = (&mut preparing.task).await;
            self.complete_selection(outcome);
        }
        if let Some(merging) = self.merge.as_mut() {
            let outcome = (&mut merging.task).await;
            self.complete_merge(outcome);
        }
        if let Some(refreshing) = self.auth_refresh.as_mut() {
            let outcome = (&mut refreshing.task).await;
            self.complete_auth_refresh(outcome);
        }
        self.stop.send_replace(true);
        while let Some(joined) = self.admissions.join_next().await {
            result = result.and(cancel_admission(joined).await);
        }
        while let Some(joined) = self.resumes.join_next().await {
            result = result.and(cancel_resume(joined).await);
        }
        while let Some(joined) = self.workers.join_next().await {
            let cleanup = self.finish_worker(joined, true);
            result = result.and(cleanup);
        }
        while let Some(joined) = self.inspections.join_next().await {
            result = result.and(joined.map_err(io::Error::other).map(
                |completed| match completed {
                    CompletedInspection::Preview(reply, inspection) => {
                        let _ = reply.send(ControlReply::RemoveInspection {
                            inspection: inspection.summary,
                        });
                    }
                    CompletedInspection::Preflight(reply, _, _, _) => {
                        let _ = reply.send(error_reply(RequestError::SessionIo));
                    }
                },
            ));
        }
        while let Some(joined) = self.removals.join_next().await {
            result = result.and(joined.map_err(io::Error::other).map(
                |(reply, outcome, stopped_worker)| {
                    self.finish_removal(reply, outcome, stopped_worker)
                },
            ));
        }
        while let Some(joined) = self.diff_inspections.join_next().await {
            result = result.and(joined.map_err(io::Error::other).map(|(reply, response)| {
                let _ = reply.send(response);
            }));
        }
        result
    }

    fn list_harnesses(&self, reply: ReplySender) {
        let (project, harnesses) = self.config.projects.active().map_or_else(
            || (None, std::collections::BTreeMap::new()),
            |binding| {
                (
                    Some(binding.info.path.clone()),
                    binding.info.harnesses.clone(),
                )
            },
        );
        let _ = reply.send(ControlReply::Harnesses { project, harnesses });
    }

    fn get_status(&self, ticket_id: Option<&str>, reply: ReplySender) {
        if let Some(id) = ticket_id
            && !valid_read_ticket_id(id)
        {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        let project = self.config.projects.active().map(|b| b.info.path.clone());
        let response = match self.events.status_snapshot(ticket_id) {
            Ok((active_worktree_count, tickets)) => ControlReply::Status {
                project,
                active_worktree_count,
                tickets,
            },
            Err(code) => error_reply(code),
        };
        let _ = reply.send(response);
    }

    fn inspect_diff(&mut self, ticket_id: String, reply: ReplySender) {
        if !valid_read_ticket_id(&ticket_id) {
            let _ = reply.send(error_reply(RequestError::InvalidRequest));
            return;
        }
        let Some((ticket, worktree_path)) = self.events.ticket_record(&ticket_id) else {
            let _ = reply.send(error_reply(RequestError::NotFound));
            return;
        };
        if self.diff_inspections.len() >= 8 {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let cached_reg = self
            .diff_registrations
            .get(&ticket_id)
            .cloned()
            .map(|mut reg| {
                #[cfg(any(unix, windows))]
                if !self.routes.contains_key(&ticket_id) {
                    reg.managed_hook = None;
                }
                reg
            });
        if cached_reg.is_none() && worktree_path.is_none() {
            let _ = reply.send(ControlReply::Diff {
                ticket_id,
                diff: ticket.diff,
                files: Vec::new(),
            });
            return;
        }
        let active_project = self.config.projects.active().map(|b| {
            (
                PathBuf::from(&b.info.path),
                b.info.default_base_branch.clone(),
            )
        });
        self.diff_inspections.spawn_blocking(move || {
            let response = match resolve_diff_registration(
                cached_reg,
                &ticket_id,
                worktree_path,
                &ticket.branch_name,
                active_project,
            )
            .and_then(|reg| reg.scan_detailed())
            {
                Ok(details) => ControlReply::Diff {
                    ticket_id,
                    diff: core_protocol::TicketDiff {
                        added: details.stats.added,
                        removed: details.stats.removed,
                        files_changed: details.stats.files_changed,
                    },
                    files: details.files,
                },
                Err(_) => error_reply(RequestError::SessionIo),
            };
            (reply, response)
        });
    }
}

fn valid_read_ticket_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn resolve_diff_registration(
    cached: Option<crate::diff_watcher::Registration>,
    ticket_id: &str,
    worktree_path: Option<PathBuf>,
    branch_name: &str,
    active_project: Option<(PathBuf, String)>,
) -> io::Result<crate::diff_watcher::Registration> {
    if let Some(reg) = cached {
        return Ok(reg);
    }
    let worktree = worktree_path.ok_or_else(|| io::Error::other("missing worktree path"))?;
    let (primary_repo, base_branch) = if let Some((repo, base)) = active_project {
        (repo, base)
    } else {
        let repo = git2::Repository::open(&worktree).map_err(io::Error::other)?;
        let common = repo.commondir().to_path_buf();
        let primary_git = git2::Repository::open(&common).map_err(io::Error::other)?;
        let primary = primary_git
            .workdir()
            .ok_or_else(|| io::Error::other("bare primary repository"))?
            .to_path_buf();
        let config = core_protocol::ProjectConfig::load_with_reader(
            &primary,
            crate::project_state::read_regular_config_file,
        )
        .map_err(io::Error::other)?;
        (primary, config.base_branch)
    };
    Ok(crate::diff_watcher::Registration {
        ticket_id: ticket_id.to_owned(),
        primary_repo,
        worktree,
        branch: branch_name.to_owned(),
        base_branch,
        #[cfg(any(unix, windows))]
        managed_hook: None,
    })
}

async fn cancel_admission(
    joined: Result<CompletedAdmission, tokio::task::JoinError>,
) -> io::Result<()> {
    let (reply, _, admission) = joined.map_err(io::Error::other)?;
    match admission {
        Ok(admission) => {
            let _ = reply.send(error_reply(RequestError::SessionIo));
            admission.session.cancel().await
        }
        Err(error) => {
            let _ = reply.send(admission_failure(error.as_ref()));
            Ok(())
        }
    }
}

fn route_request(route: Option<&mpsc::Sender<RoutedRequest>>, request: RoutedRequest) {
    let (request, code) = match route {
        Some(route) => match route.try_send(request) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(request)) => (request, RequestError::Busy),
            Err(mpsc::error::TrySendError::Closed(request)) => (request, RequestError::NotFound),
        },
        None => (request, RequestError::NotFound),
    };
    let _ = request.reply.send(error_reply(code));
}

fn error_reply(code: RequestError) -> ControlReply {
    ControlReply::Error { code }
}

async fn wait_for_task<T>(task: Option<&mut JoinHandle<T>>) -> Result<T, JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

async fn cancel_resume(joined: Result<CompletedResume, tokio::task::JoinError>) -> io::Result<()> {
    let (reply, _, resumed) = joined.map_err(io::Error::other)?;
    match resumed {
        Ok((_, session)) => {
            let _ = reply.send(error_reply(RequestError::SessionIo));
            session.cancel().await
        }
        Err(code) => {
            let _ = reply.send(error_reply(code));
            Ok(())
        }
    }
}

type CompletedResume = (
    ReplySender,
    String,
    Result<(PathBuf, TicketSession), RequestError>,
);
type ReplySender = tokio::sync::oneshot::Sender<ControlReply>;
type SelectionResult = Result<PreparedSelection, RequestError>;
type PendingSelection = PendingProjectRequest<SelectionResult>;
type PendingAuthRefresh = PendingProjectRequest<AuthUpdates>;

struct PendingProjectRequest<T> {
    reply: Option<ReplySender>,
    task: tokio::task::JoinHandle<T>,
}

#[cfg(test)]
#[derive(Default)]
struct DispatchHooks {
    admission: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    selection: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    before_removal: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    after_auth_spawn: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

fn begin_selection(
    projects: &ProjectState,
    path: String,
    reply: ReplySender,
    #[cfg(test)] hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> PendingSelection {
    let projects = projects.clone();
    let task = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = hook {
            hook();
        }
        projects.prepare_selection(path)
    });
    PendingProjectRequest {
        reply: Some(reply),
        task,
    }
}

fn finish_selection(
    projects: &mut ProjectState,
    events: &EventPublisher,
    reply: ReplySender,
    result: Result<SelectionResult, tokio::task::JoinError>,
) {
    let response = match result {
        Ok(Ok(prepared)) => {
            *projects = prepared.state;
            events.commit_project_frame(prepared.frame);
            ControlReply::Ok { ticket_id: None }
        }
        Ok(Err(code)) => ControlReply::Error { code },
        Err(_) => {
            eprintln!("event=project_selection_task_failed");
            ControlReply::Error {
                code: RequestError::SessionIo,
            }
        }
    };
    let _ = reply.send(response);
}

fn check_project_revision(
    projects: &ProjectState,
    expected: Option<u64>,
) -> Result<(), RequestError> {
    if expected
        .is_some_and(|revision| projects.active().is_none() || revision != projects.revision())
    {
        return Err(RequestError::InvalidRequest);
    }
    Ok(())
}

fn is_valid_request_key(key: &str) -> bool {
    (1..=128).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_graphic())
}

fn receipt_reply(reply: Option<&ControlReply>) -> ControlReply {
    reply.cloned().unwrap_or(ControlReply::Error {
        code: RequestError::Busy,
    })
}

struct PendingMerge {
    ticket_id: String,
    reply: Option<ReplySender>,
    task: JoinHandle<Result<(), RequestError>>,
}

fn valid_parent_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn valid_verify_cmd(cmd: &str) -> bool {
    let basic = !cmd.trim().is_empty() && cmd.len() <= 1024 && !cmd.chars().any(char::is_control);
    #[cfg(unix)]
    {
        basic
            && shell_words::split(cmd)
                .is_ok_and(|parts| parts.first().is_some_and(|bin| !bin.is_empty()))
    }
    #[cfg(windows)]
    {
        basic
    }
}

// Serialization of the typed request has a fixed field order and no map-valued fields.
fn fingerprint(request: &ClientRequest) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(request).expect("typed request serializes")).into()
}

fn has_capacity(limit: u64, active: usize, pending: usize) -> bool {
    (active as u64).saturating_add(pending as u64) < limit
}

fn find_error<'a, E: Error + 'static>(mut error: &'a (dyn Error + 'static)) -> Option<&'a E> {
    loop {
        if let Some(found) = error.downcast_ref() {
            return Some(found);
        }
        error = error.source()?;
    }
}

pub(crate) fn admission_failure(error: &(dyn Error + 'static)) -> ControlReply {
    let provisioning = find_error::<crate::worktree::ProvisionError>(error);
    let snapshot = find_error::<AdmissionSnapshotError>(error);
    let code = if provisioning.is_some_and(|error| !error.cleanup_failures().is_empty())
        || snapshot.is_some_and(|error| error.cleanup.is_some())
    {
        RequestError::AdmissionCleanupFailed
    } else if find_error::<HarnessUnavailableError>(error).is_some() {
        RequestError::HarnessUnavailable
    } else if snapshot.is_some() {
        RequestError::SessionIo
    } else {
        RequestError::InvalidRequest
    };
    // Do not expose filesystem paths or command data in replies.
    ControlReply::Error { code }
}

#[cfg(test)]
mod tests {
    use super::{ClientRequest, fingerprint, has_capacity};

    #[test]
    fn create_ticket_fingerprint_distinguishes_headless_from_interactive() {
        let mut wire = serde_json::json!({
            "request": "create_ticket",
            "title": "Fixture",
            "harness_id": "codex",
            "base_branch": "main",
            "prompt": "Run the tests.",
            "client_request_key": "test-key"
        });
        let hash = |wire| fingerprint(&serde_json::from_value::<ClientRequest>(wire).unwrap());
        let default = hash(wire.clone());
        wire["mode"] = "interactive".into();
        assert_eq!(hash(wire.clone()), default);
        wire["mode"] = "headless".into();
        assert_ne!(hash(wire), default);
    }

    #[test]
    fn configured_limit_counts_reservations_and_zero_disables_admission() {
        assert!(!has_capacity(0, 0, 0));
        assert!(has_capacity(3, 1, 1));
        assert!(!has_capacity(3, 2, 1));
        assert!(!has_capacity(3, 3, 0));
    }

    #[test]
    fn tc_39_02_parent_id_verify_cmd_and_fingerprint() {
        use super::{valid_parent_id, valid_verify_cmd};

        assert!(valid_parent_id("T-100"));
        assert!(valid_parent_id(&"a".repeat(128)));
        assert!(!valid_parent_id(""));
        assert!(!valid_parent_id("   "));
        assert!(!valid_parent_id(&"a".repeat(129)));
        assert!(!valid_parent_id("T-1\n"));
        assert!(!valid_parent_id("T-1\0"));

        assert!(valid_verify_cmd("cargo test --locked"));
        assert!(valid_verify_cmd("script.sh 'arg with spaces'"));
        assert!(!valid_verify_cmd(""));
        assert!(!valid_verify_cmd("   "));
        assert!(!valid_verify_cmd(&"a".repeat(1025)));
        assert!(!valid_verify_cmd("cmd\n"));
        #[cfg(unix)]
        {
            assert!(!valid_verify_cmd("echo \"unterminated"));
            assert!(!valid_verify_cmd("\"\""));
        }
        #[cfg(windows)]
        {
            assert!(valid_verify_cmd(r#""C:\Program Files\x\""#));
            assert!(valid_verify_cmd("echo it's fine"));
        }

        let base = serde_json::json!({
            "request": "create_ticket",
            "title": "Fixture",
            "harness_id": "codex",
            "base_branch": "main",
            "prompt": "Run the tests.",
            "client_request_key": "test-key"
        });
        let hash = |wire| fingerprint(&serde_json::from_value::<ClientRequest>(wire).unwrap());
        let default = hash(base.clone());

        let mut with_parent = base.clone();
        with_parent["parent_id"] = "T-100".into();
        assert_ne!(hash(with_parent), default);

        let mut with_verify = base;
        with_verify["verify_cmd"] = "cargo test".into();
        assert_ne!(hash(with_verify), default);
    }
}

#[cfg(test)]
mod parent_notice_tests;
#[cfg(test)]
mod project_tests;
