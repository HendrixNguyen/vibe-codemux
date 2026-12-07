//! Bounded routing for explicitly configured and newly admitted sessions.
use std::{collections::HashMap, future::Future, io, path::PathBuf};

use core_protocol::{ClientRequest, ControlReply, RequestError};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::{
    admission::TrustedProject,
    local_ipc::{EventPublisher, RoutedRequest, viewport::ViewportRegistry},
    ticket_session::TicketSession,
};

pub async fn run(
    initial: Option<TicketSession>,
    project: Option<TrustedProject>,
    root: PathBuf,
    registry: ViewportRegistry,
    mut requests: mpsc::Receiver<RoutedRequest>,
    events: EventPublisher,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    // Snapshot trusted configuration at dispatcher startup; zero disables admission.
    let limit = project
        .as_ref()
        .map(|project| project.config())
        .transpose()
        .map_err(io::Error::other)?
        .map(|config| u64::from(config.max_concurrent_workers));
    let (stop, _) = watch::channel(false);
    let mut workers = JoinSet::new();
    type AdmissionResult = Result<
        crate::admission::Admission<TicketSession>,
        Box<dyn std::error::Error + Send + Sync>,
    >;
    let mut admissions: JoinSet<(tokio::sync::oneshot::Sender<ControlReply>, AdmissionResult)> =
        JoinSet::new();
    let mut routes = HashMap::new();
    if let Some(session) = initial {
        add(session, &events, &stop, &mut workers, &mut routes);
    }
    tokio::pin!(shutdown);
    let result = loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break Ok(()),
            finished = workers.join_next(), if !workers.is_empty() => {
                match finished {
                    Some(Ok((id, result))) => { routes.remove(&id); if let Err(error) = result { break Err(error); } }
                    Some(Err(error)) => break Err(io::Error::other(error)),
                    None => {}
                }
            }
            completed = admissions.join_next(), if !admissions.is_empty() => {
                match completed {
                    Some(Ok((reply, outcome))) => {
                        match outcome {
                            Ok(admission) => {
                                let id = admission.ticket;
                                add(admission.session, &events, &stop, &mut workers, &mut routes);
                                let _ = reply.send(ControlReply::Ok { ticket_id: Some(id) });
                            }
                            Err(error) => { let _ = reply.send(admission_failure(error.as_ref())); }
                        }
                    }
                    Some(Err(error)) => break Err(io::Error::other(error)),
                    None => {}
                }
            }
            request = requests.recv() => {
                let Some(request) = request else { break Ok(()); };
                if request.reply.is_closed() { continue; }
                match &request.request {
                    ClientRequest::CreateTicket { title, harness_id, base_branch, parent_id, prompt } => {
                        let error = if title.trim().is_empty()
                            || title.len() > 256
                            || title.chars().any(char::is_control)
                            || parent_id.is_some()
                            || prompt.len() > 8192
                            || prompt.contains('\0')
                        {
                            Some(RequestError::InvalidRequest)
                        } else if let Some(limit) = limit {
                            if !has_capacity(limit, routes.len(), admissions.len()) || !admissions.is_empty() {
                                Some(RequestError::Busy)
                            } else { None }
                        } else {
                            Some(RequestError::UnsupportedRequest)
                        };
                        if let Some(code) = error {
                            let _ = request.reply.send(ControlReply::Error { code });
                        } else {
                            let project = project.as_ref().unwrap().clone();
                            let base = base_branch.clone();
                            let harness = harness_id.clone();
                            let title = title.clone();
                            let prompt = prompt.clone();
                            let root = root.clone();
                            let registry = registry.clone();
                            admissions.spawn_blocking(move || {
                                let outcome = if request.reply.is_closed() {
                                    Err(io::Error::new(io::ErrorKind::Interrupted, "admission requester disconnected").into())
                                } else {
                                    TicketSession::provision_and_start(&project, &base, &harness, &title, &prompt, Some(&root), registry)
                                };
                                (request.reply, outcome)
                            });
                        }
                    }
                    ClientRequest::PtyInputBytes { ticket_id, .. } | ClientRequest::PtyResize { ticket_id, .. } | ClientRequest::TriageAction { ticket_id, .. } => {
                        if let Some(route) = routes.get(ticket_id) {
                            if let Err(error) = route.try_send(request) {
                                let (request, code) = match error {
                                    mpsc::error::TrySendError::Full(request) => (request, RequestError::Busy),
                                    mpsc::error::TrySendError::Closed(request) => (request, RequestError::NotFound),
                                };
                                let _ = request.reply.send(ControlReply::Error { code });
                            }
                        } else {
                            let _ = request.reply.send(ControlReply::Error { code: RequestError::NotFound });
                        }
                    }
                }
            }
        }
    };
    // Blocking work cannot be cancelled safely: join it and reap any started child.
    stop.send_replace(true);
    let mut result = result;
    while let Some(joined) = admissions.join_next().await {
        match joined {
            Ok((reply, Ok(admission))) => {
                let _ = reply.send(ControlReply::Error {
                    code: RequestError::SessionIo,
                });
                if let Err(error) = admission.session.cancel().await
                    && result.is_ok()
                {
                    result = Err(error);
                }
            }
            Ok((reply, Err(error))) => {
                let _ = reply.send(admission_failure(error.as_ref()));
            }
            Err(error) => {
                if result.is_ok() {
                    result = Err(io::Error::other(error));
                }
            }
        }
    }
    while let Some(joined) = workers.join_next().await {
        let cleanup = match joined {
            Ok((_, result)) => result,
            Err(error) => Err(io::Error::other(error)),
        };
        if result.is_ok() {
            result = cleanup;
        }
    }
    result
}

fn has_capacity(limit: u64, active: usize, pending: usize) -> bool {
    (active as u64).saturating_add(pending as u64) < limit
}

pub(crate) fn admission_failure(error: &(dyn std::error::Error + 'static)) -> ControlReply {
    let code = if error
        .downcast_ref::<crate::worktree::ProvisionError>()
        .is_some_and(|error| !error.cleanup_failures().is_empty())
    {
        RequestError::AdmissionCleanupFailed
    } else {
        RequestError::InvalidRequest
    };
    // Do not expose filesystem paths or command data in replies.
    ControlReply::Error { code }
}

fn add(
    session: TicketSession,
    events: &EventPublisher,
    stop: &watch::Sender<bool>,
    workers: &mut JoinSet<(String, io::Result<()>)>,
    routes: &mut HashMap<String, mpsc::Sender<RoutedRequest>>,
) {
    let id = session.ticket_id().to_owned();
    let (sender, receiver) = mpsc::channel(8);
    routes.insert(id.clone(), sender);
    let mut shutdown = stop.subscribe();
    let events = events.clone();
    workers.spawn(async move {
        let result = session
            .run(receiver, events, async {
                let _ = shutdown.changed().await;
            })
            .await;
        (id, result)
    });
}

#[cfg(test)]
mod tests {
    use super::has_capacity;

    #[test]
    fn configured_limit_counts_reservations_and_zero_disables_admission() {
        assert!(!has_capacity(0, 0, 0));
        assert!(has_capacity(3, 1, 1));
        assert!(!has_capacity(3, 2, 1));
        assert!(!has_capacity(3, 3, 0));
    }
}
