//! Bounded routing for explicitly configured and newly admitted sessions.
use std::{collections::HashMap, error::Error, ffi::OsString, future::Future, io, path::PathBuf};

use core_protocol::{ClientRequest, ControlReply, CreateTicketMode, RequestError};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::{
    admission::HarnessUnavailableError,
    auth_probe::AuthUpdates,
    local_ipc::{EventPublisher, RoutedRequest, viewport::ViewportRegistry},
    project_state::{PreparedSelection, ProjectState},
    ticket_session::{AdmissionSnapshotError, CreateSessionParams, TicketSession},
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
    let mut dispatch = Dispatcher {
        config,
        registry,
        events,
        selection: None,
        auth_refresh: None,
        stop: watch::channel(false).0,
        workers: JoinSet::new(),
        admissions: JoinSet::new(),
        receipts: HashMap::new(),
        routes: HashMap::new(),
        #[cfg(test)]
        hooks,
    };
    if let Some(session) = initial {
        dispatch.add_worker(session);
    }
    tokio::pin!(shutdown);
    let result = loop {
        let step = tokio::select! {
            biased;
            () = &mut shutdown => break Ok(()),
            finished = dispatch.workers.join_next(), if !dispatch.workers.is_empty() => {
                dispatch.finish_worker(finished.expect("worker completed"))
            }
            completed = dispatch.admissions.join_next(), if !dispatch.admissions.is_empty() => {
                completed.expect("admission completed").map(|admission| {
                    dispatch.finish_admission(admission);
                }).map_err(io::Error::other)
            }
            outcome = wait_for_project_request(&mut dispatch.selection) => {
                dispatch.complete_selection(outcome);
                Ok(())
            }
            outcome = wait_for_project_request(&mut dispatch.auth_refresh) => {
                dispatch.complete_auth_refresh(outcome);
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

struct Dispatcher {
    config: DispatchConfig,
    registry: ViewportRegistry,
    events: EventPublisher,
    selection: Option<PendingSelection>,
    auth_refresh: Option<PendingAuthRefresh>,
    stop: watch::Sender<bool>,
    workers: JoinSet<WorkerResult>,
    admissions: JoinSet<CompletedAdmission>,
    // Keep old keys reserved for the daemon's lifetime.
    receipts: HashMap<String, Receipt>,
    routes: HashMap<String, mpsc::Sender<RoutedRequest>>,
    #[cfg(test)]
    hooks: DispatchHooks,
}

impl Dispatcher {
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
            ClientRequest::PtyInputBytes { ref ticket_id, .. }
            | ClientRequest::PtyResize { ref ticket_id, .. }
            | ClientRequest::TriageAction { ref ticket_id, .. }
            | ClientRequest::HookNotify { ref ticket_id, .. } => {
                route_request(self.routes.get(ticket_id), RoutedRequest { request, reply });
            }
        }
    }

    fn project_request_pending(&self) -> bool {
        self.selection.is_some() || self.auth_refresh.is_some()
    }

    fn select_project(&mut self, path: String, reply: ReplySender) {
        if self.project_request_pending() || !self.admissions.is_empty() {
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

    fn refresh_harness_auth(&mut self, harness_id: Option<String>, reply: ReplySender) {
        if self.project_request_pending() || !self.admissions.is_empty() {
            let _ = reply.send(error_reply(RequestError::Busy));
            return;
        }
        let plan = match self.config.projects.plan_auth_refresh(harness_id) {
            Ok(plan) => plan,
            Err(code) => {
                let _ = reply.send(error_reply(code));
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

    fn receipt(&self, key: &str) -> Result<Option<&Receipt>, RequestError> {
        if !is_valid_request_key(key) {
            return Err(RequestError::InvalidRequest);
        }
        Ok(self.receipts.get(key))
    }

    fn check_admission(
        &self,
        request: &ClientRequest,
    ) -> Result<&crate::admission::TrustedProject, ControlReply> {
        let ClientRequest::CreateTicket {
            title,
            parent_id,
            prompt,
            mode,
            client_request_key,
            expected_project_revision,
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
        if self.project_request_pending() {
            return Err(error_reply(RequestError::Busy));
        }
        check_project_revision(&self.config.projects, *expected_project_revision)
            .map_err(error_reply)?;
        if title.trim().is_empty()
            || title.len() > 256
            || title.chars().any(char::is_control)
            || parent_id.is_some()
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
            || !has_capacity(limit, self.routes.len(), self.admissions.len())
        {
            return Err(error_reply(RequestError::Busy));
        }
        Ok(&project.trusted)
    }

    fn admit(&mut self, request: ClientRequest, reply: ReplySender) {
        let project = match self.check_admission(&request) {
            Ok(project) => project.clone(),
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
            client_request_key: key,
            ..
        } = request
        else {
            unreachable!("admission requires CreateTicket");
        };
        if let Some((key, hash)) = key.as_ref().zip(hash) {
            self.receipts.insert(key.clone(), (hash, None));
        }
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
                TicketSession::provision_and_start(
                    &project,
                    CreateSessionParams {
                        base: &base_branch,
                        harness: &harness_id,
                        title: &title,
                        prompt: &prompt,
                        mode,
                        root: Some(&root),
                    },
                    (registry, &events, &endpoint),
                )
            };
            (reply, key, outcome)
        });
    }

    fn complete_selection(&mut self, outcome: Result<SelectionResult, tokio::task::JoinError>) {
        let preparing = self.selection.take().expect("selection completed");
        finish_selection(
            &mut self.config.projects,
            &self.events,
            preparing.reply,
            outcome,
        );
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
        let _ = pending.reply.send(response);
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
    }

    fn finish_worker(
        &mut self,
        finished: Result<WorkerResult, tokio::task::JoinError>,
    ) -> io::Result<()> {
        let (id, result) = finished.map_err(io::Error::other)?;
        self.routes.remove(&id);
        if let Err(error) = result {
            eprintln!(
                "event=ticket_session_failed ticket={id:?} message={:?}",
                error.to_string()
            );
            self.events.fail_ticket(&id)?;
        }
        self.events.complete_ticket(&id)
    }

    fn add_worker(&mut self, session: TicketSession) {
        let id = session.ticket_id().to_owned();
        let (sender, receiver) = mpsc::channel(8);
        self.routes.insert(id.clone(), sender);
        let mut shutdown = self.stop.subscribe();
        let events = self.events.clone();
        self.workers.spawn(async move {
            let result = session
                .run(receiver, events, async {
                    let _ = shutdown.changed().await;
                })
                .await;
            (id, result)
        });
    }

    async fn shutdown(mut self) -> io::Result<()> {
        // Join blocking work before releasing the daemon instance lock.
        if let Some(preparing) = self.selection.as_mut() {
            let outcome = (&mut preparing.task).await;
            self.complete_selection(outcome);
        }
        if let Some(refreshing) = self.auth_refresh.as_mut() {
            let outcome = (&mut refreshing.task).await;
            self.complete_auth_refresh(outcome);
        }
        self.stop.send_replace(true);
        let mut result = Ok(());
        while let Some(joined) = self.admissions.join_next().await {
            result = result.and(cancel_admission(joined).await);
        }
        while let Some(joined) = self.workers.join_next().await {
            let cleanup = joined
                .map_err(io::Error::other)
                .and_then(|(id, stopped)| stopped.and_then(|()| self.events.complete_ticket(&id)));
            result = result.and(cleanup);
        }
        result
    }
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

async fn wait_for_project_request<T>(
    pending: &mut Option<PendingProjectRequest<T>>,
) -> Result<T, tokio::task::JoinError> {
    match pending {
        Some(preparing) => (&mut preparing.task).await,
        None => std::future::pending().await,
    }
}

type ReplySender = tokio::sync::oneshot::Sender<ControlReply>;
type SelectionResult = Result<PreparedSelection, RequestError>;
type PendingSelection = PendingProjectRequest<SelectionResult>;
type PendingAuthRefresh = PendingProjectRequest<AuthUpdates>;

struct PendingProjectRequest<T> {
    reply: ReplySender,
    task: tokio::task::JoinHandle<T>,
}

#[cfg(test)]
#[derive(Default)]
struct DispatchHooks {
    admission: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    selection: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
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
    PendingProjectRequest { reply, task }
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
}

#[cfg(test)]
mod project_tests;
