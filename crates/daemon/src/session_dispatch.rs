//! Bounded routing for explicitly configured and newly admitted sessions.
use std::{collections::HashMap, error::Error, ffi::OsString, future::Future, io, path::PathBuf};

use core_protocol::{ClientRequest, ControlReply, CreateTicketMode, RequestError};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use crate::{
    admission::{HarnessUnavailableError, TrustedProject},
    local_ipc::{EventPublisher, RoutedRequest, viewport::ViewportRegistry},
    ticket_session::{AdmissionSnapshotError, CreateSessionParams, TicketSession},
};

pub struct DispatchConfig {
    pub project: Option<TrustedProject>,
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
        None,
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
    #[cfg(test)] admission_hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> io::Result<()> {
    let DispatchConfig {
        project,
        worktree_root,
        ipc_endpoint,
    } = config;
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
    let mut admissions: JoinSet<(
        tokio::sync::oneshot::Sender<ControlReply>,
        Option<String>,
        AdmissionResult,
    )> = JoinSet::new();
    // Never evict: otherwise an old key could silently launch a second worker.
    let mut receipts: HashMap<String, ([u8; 32], Option<ControlReply>)> = HashMap::new();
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
                    Some(Ok((id, result))) => {
                        routes.remove(&id);
                        if let Err(error) = result {
                            eprintln!("event=ticket_session_failed ticket={id:?} message={:?}", error.to_string());
                            if let Err(error) = events.fail_ticket(&id) {
                                break Err(error);
                            }
                        }
                        if let Err(error) = events.complete_ticket(&id) {
                            break Err(error);
                        }
                    }
                    Some(Err(error)) => break Err(io::Error::other(error)),
                    None => {}
                }
            }
            completed = admissions.join_next(), if !admissions.is_empty() => {
                match completed {
                    Some(Ok((reply, key, outcome))) => {
                        let response = match outcome {
                            Ok(admission) => {
                                let id = admission.ticket;
                                events.register_ticket_workspace(&id, admission.worktree.path);
                                add(admission.session, &events, &stop, &mut workers, &mut routes);
                                ControlReply::Ok { ticket_id: Some(id) }
                            }
                            Err(error) => admission_failure(error.as_ref()),
                        };
                        if let Some(key) = key {
                            receipts.get_mut(&key).expect("admission receipt exists").1 = Some(response.clone());
                        }
                        let _ = reply.send(response);
                    }
                    Some(Err(error)) => break Err(io::Error::other(error)),
                    None => {}
                }
            }
            request = requests.recv() => {
                let Some(request) = request else { break Ok(()); };
                if request.reply.is_closed() { continue; }
                match &request.request {
                    ClientRequest::LookupCreateTicket { client_request_key } => {
                        let response = if is_valid_request_key(client_request_key) {
                            receipts.get(client_request_key).map_or(
                                ControlReply::Error { code: RequestError::NotFound },
                                |(_, reply)| receipt_reply(reply.as_ref()),
                            )
                        } else {
                            ControlReply::Error { code: RequestError::InvalidRequest }
                        };
                        let _ = request.reply.send(response);
                    }
                    ClientRequest::CreateTicket {
                        title, harness_id, base_branch, parent_id, prompt, mode, client_request_key,
                    } => {
                        if let Some(key) = client_request_key {
                            if !is_valid_request_key(key) {
                                let _ = request.reply.send(ControlReply::Error { code: RequestError::InvalidRequest });
                                continue;
                            }
                            if let Some((original, response)) = receipts.get(key) {
                                let response = if *original != fingerprint(&request.request) {
                                    ControlReply::Error { code: RequestError::InvalidRequest }
                                } else {
                                    receipt_reply(response.as_ref())
                                };
                                let _ = request.reply.send(response);
                                continue;
                            }
                            if receipts.len() >= 256 {
                                let _ = request.reply.send(ControlReply::Error { code: RequestError::Busy });
                                continue;
                            }
                        }
                        let error = if title.trim().is_empty()
                            || title.len() > 256
                            || title.chars().any(char::is_control)
                            || parent_id.is_some()
                            || prompt.len() > 8192
                            || prompt.contains('\0')
                            || (*mode == CreateTicketMode::Headless && prompt.trim().is_empty())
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
                            let key = client_request_key.clone();
                            if let Some(key) = &key {
                                receipts.insert(key.clone(), (fingerprint(&request.request), None));
                            }
                            let project = project.as_ref().unwrap().clone();
                            let base = base_branch.clone();
                            let harness = harness_id.clone();
                            let title = title.clone();
                            let prompt = prompt.clone();
                            let mode = *mode;
                            let root = worktree_root.clone();
                            let ipc_endpoint = ipc_endpoint.clone();
                            let registry = registry.clone();
                            let events = events.clone();
                            #[cfg(test)]
                            let admission_hook = admission_hook.clone();
                            admissions.spawn_blocking(move || {
                                #[cfg(test)]
                                if let Some(hook) = admission_hook { hook(); }
                                let outcome = if key.is_none() && request.reply.is_closed() {
                                    Err(io::Error::new(io::ErrorKind::Interrupted, "admission requester disconnected").into())
                                } else {
                                    TicketSession::provision_and_start(
                                        &project,
                                        CreateSessionParams {
                                            base: &base,
                                            harness: &harness,
                                            title: &title,
                                            prompt: &prompt,
                                            mode,
                                            root: Some(&root),
                                        },
                                        (registry, &events, &ipc_endpoint),
                                    )
                                };
                                (request.reply, key, outcome)
                            });
                        }
                    }
                    ClientRequest::PtyInputBytes { ticket_id, .. } | ClientRequest::PtyResize { ticket_id, .. } | ClientRequest::TriageAction { ticket_id, .. } | ClientRequest::HookNotify { ticket_id, .. } => {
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
            Ok((reply, _, Ok(admission))) => {
                let _ = reply.send(ControlReply::Error {
                    code: RequestError::SessionIo,
                });
                if let Err(error) = admission.session.cancel().await
                    && result.is_ok()
                {
                    result = Err(error);
                }
            }
            Ok((reply, _, Err(error))) => {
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
            Ok((id, result)) => result.and(events.complete_ticket(&id)),
            Err(error) => Err(io::Error::other(error)),
        };
        if result.is_ok() {
            result = cleanup;
        }
    }
    result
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

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_receipt_survives_disconnect_over_ipc() {
        use crate::{
            admission::TrustedProject,
            local_ipc::{IpcServer, viewport::ViewportRegistry},
        };
        use std::os::unix::fs::PermissionsExt;
        use std::{
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixStream,
            sync::{mpsc, oneshot},
            time::timeout,
        };
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let repo_path = dir.path().join("repo");
        std::fs::create_dir_all(repo_path.join(".fleet")).unwrap();
        std::fs::write(repo_path.join(".fleet/harnesses.toml"), "[harnesses.fixture]\nbinary = '/bin/sleep'\ninteractive_args = ['60']\nheadless_args = []\nstrengths = []\ncost_tier = 'low'\n").unwrap();
        let repo = git2::Repository::init(&repo_path).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all([".fleet/*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "base", &tree, &[])
            .unwrap();
        let endpoint = dir.path().join("ipc.sock");
        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let (tx, rx) = mpsc::channel(8);
        let (server_stop, server_stopped) = oneshot::channel::<()>();
        let server_task = tokio::spawn(server.run_with_requests(
            async {
                let _ = server_stopped.await;
            },
            Some(tx),
        ));
        let (dispatcher_stop, dispatcher_stopped) = oneshot::channel::<()>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let launches = Arc::new(AtomicUsize::new(0));
        let count = launches.clone();
        let hook = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))
                .unwrap();
        });
        let dispatcher = tokio::spawn(super::run_inner(
            None,
            super::DispatchConfig {
                project: Some(TrustedProject::new(&repo_path).unwrap()),
                worktree_root: dir.path().join("worktrees"),
                ipc_endpoint: endpoint.clone().into_os_string(),
            },
            ViewportRegistry::default(),
            rx,
            events.clone(),
            async {
                let _ = dispatcher_stopped.await;
            },
            Some(hook),
        ));
        let request = serde_json::json!({"protocol_version":1,"request":"create_ticket","title":"fixture","harness_id":"fixture","base_branch":"main","prompt":"secret","client_request_key":"key"});
        let mut first = UnixStream::connect(&endpoint).await.unwrap();
        first
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || entered_rx.recv().unwrap()),
        )
        .await
        .unwrap()
        .unwrap();
        drop(first);
        timeout(Duration::from_secs(5), async {
            while events.client_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        async fn send(
            endpoint: &std::path::Path,
            request: &serde_json::Value,
        ) -> serde_json::Value {
            timeout(Duration::from_secs(5), async {
                let mut client = BufReader::new(UnixStream::connect(endpoint).await.unwrap());
                client
                    .get_mut()
                    .write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
                loop {
                    let mut line = String::new();
                    assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
                    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if value.get("response").is_some() {
                        return value;
                    }
                }
            })
            .await
            .unwrap()
        }
        assert_eq!(send(&endpoint, &request).await["code"], "busy");
        let lookup = serde_json::json!({"protocol_version":1,"request":"lookup_create_ticket","client_request_key":"key"});
        assert_eq!(send(&endpoint, &lookup).await["code"], "busy");
        let mut mismatch = request.clone();
        mismatch["prompt"] = "different".into();
        assert_eq!(send(&endpoint, &mismatch).await["code"], "invalid_request");
        release_tx.send(()).unwrap();
        // Wait for the worker's published ticket, not a guessed admission duration.
        let mut subscriber = BufReader::new(UnixStream::connect(&endpoint).await.unwrap());
        let event = timeout(Duration::from_secs(5), async {
            let mut line = String::new();
            loop {
                assert_ne!(subscriber.read_line(&mut line).await.unwrap(), 0);
                let event: serde_json::Value = serde_json::from_str(&line).unwrap();
                if event["event"] == "ticket_updated" {
                    return event;
                }
                line.clear();
            }
        })
        .await
        .expect("ticket update");
        let id = event["ticket"]["id"].as_str().unwrap();
        let reply = send(&endpoint, &request).await;
        assert_eq!(reply["response"], "ok");
        assert_eq!(reply["ticket_id"], id);
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(repo.worktrees().unwrap().len(), 1);
        dispatcher_stop.send(()).unwrap();
        timeout(Duration::from_secs(5), dispatcher)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server_stop.send(()).unwrap();
        timeout(Duration::from_secs(5), server_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn configured_limit_counts_reservations_and_zero_disables_admission() {
        assert!(!has_capacity(0, 0, 0));
        assert!(has_capacity(3, 1, 1));
        assert!(!has_capacity(3, 2, 1));
        assert!(!has_capacity(3, 3, 0));
    }
}
