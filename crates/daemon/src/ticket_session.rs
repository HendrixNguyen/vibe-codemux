//! Owns the lifetime of one explicitly configured interactive ticket.

mod lanes;

use std::env;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use core_protocol::{
    ClientRequest, ControlReply, RequestError, ServerEvent, TaskTicket, TicketDiff, TriageAction,
};
use daemon::diff_watcher::{DiffStats, Registration, Watcher};
use daemon::load_harnesses;
use daemon::local_ipc::viewport::{ViewportInput, ViewportRegistry};
use daemon::local_ipc::{EventPublisher, RoutedRequest};
use daemon::pty::{PtyCommand, PtyExitEvent, PtySession, PtySize};
use lanes::Lanes;
use state_engine::TerminalViewport;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};

const INPUT_LIMIT: usize = 4096;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const REAP_DEADLINE: Duration = Duration::from_secs(4);
const PROMPT_QUIET: Duration = Duration::from_millis(1500);
const RETRY_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
const RETRY_HANDSHAKE_OUTPUT_LIMIT: usize = 64 * 1024;

struct RetryWorker {
    workspace: PathBuf,
    harness: String,
    binary: String,
    arguments: Vec<String>,
}

impl RetryWorker {
    fn command(&self) -> PtyCommand {
        let mut command = PtyCommand::new(&self.binary);
        command.args(&self.arguments);
        command.env("FLEET_RETRY", "1");
        set_workspace(&mut command, &self.workspace);
        command
    }
}

pub struct SessionOptions {
    pub(crate) workspace: PathBuf,
    pub(crate) ticket: String,
    pub(crate) harness: String,
}

pub struct TicketSession {
    ticket: String,
    pty: PtySession,
    registry: ViewportRegistry,
    viewport: ViewportInput,
    exits: mpsc::UnboundedReceiver<PtyExitEvent>,
    exit: Option<PtyExitEvent>,
    lanes: Option<Lanes>,
    watched_ticket: Option<TaskTicket>,
    watcher: Option<Watcher>,
    updates: Option<watch::Receiver<Option<DiffStats>>>,
    retry: Option<RetryWorker>,
    #[cfg(test)]
    fail_after_prefix: std::cell::Cell<bool>,
    #[cfg(test)]
    write_calls: std::cell::Cell<usize>,
}

impl TicketSession {
    pub fn start(options: &SessionOptions, registry: ViewportRegistry) -> io::Result<Self> {
        let workspace = options.workspace.canonicalize()?;
        if !workspace.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let home = env::home_dir().ok_or_else(|| io::Error::other("home directory unavailable"))?;
        let profiles = load_harnesses(&home, &workspace).map_err(io::Error::other)?;
        let harness = profiles.get(&options.harness).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown harness {:?}", options.harness),
            )
        })?;
        if harness.binary.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty harness binary",
            ));
        }
        let lanes = Lanes::load(&workspace, &options.ticket, &options.harness)?;
        let retry = lanes
            .as_ref()
            .filter(|lanes| lanes.retries_enabled())
            .map(|_| RetryWorker {
                workspace: workspace.clone(),
                harness: options.harness.clone(),
                binary: harness.binary.clone(),
                arguments: harness.interactive_args.clone(),
            });
        let mut command = PtyCommand::new(&harness.binary);
        command.args(&harness.interactive_args);
        set_workspace(&mut command, &workspace);
        let mut session = Self::spawn_worker(&options.ticket, registry, command)?;
        session.lanes = lanes;
        session.retry = retry;
        Ok(session)
    }

    fn spawn_worker(
        ticket: &str,
        registry: ViewportRegistry,
        command: PtyCommand,
    ) -> io::Result<Self> {
        let size = PtySize::default();
        let viewport = registry.register(ticket, size.rows, size.cols)?;
        let (exit, exits) = mpsc::unbounded_channel();
        match PtySession::spawn(ticket, command, size, exit) {
            Ok(pty) => Ok(Self {
                ticket: ticket.to_owned(),
                pty,
                registry,
                viewport,
                exits,
                exit: None,
                lanes: None,
                watched_ticket: None,
                watcher: None,
                updates: None,
                retry: None,
                #[cfg(test)]
                fail_after_prefix: std::cell::Cell::new(false),
                #[cfg(test)]
                write_calls: std::cell::Cell::new(0),
            }),
            Err(error) => {
                registry.retire(ticket, &viewport)?;
                Err(error)
            }
        }
    }

    pub async fn watch(&mut self, record: Registration, harness: &str) -> io::Result<()> {
        let branch = record.branch.clone();
        let (watcher, updates) = tokio::task::spawn_blocking(move || {
            let mut watcher = Watcher::new();
            let updates = watcher.register(record)?;
            Ok::<_, io::Error>((watcher, updates))
        })
        .await
        .map_err(io::Error::other)??;
        if self.lanes.is_none() {
            self.watched_ticket = Some(lanes::new_ticket(&self.ticket, harness, branch));
        }
        self.watcher = Some(watcher);
        self.updates = Some(updates);
        Ok(())
    }

    async fn stop_watcher(&mut self) -> io::Result<()> {
        self.updates = None;
        if let Some(watcher) = self.watcher.take() {
            tokio::task::spawn_blocking(move || drop(watcher))
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn publish_diff(&mut self, stats: DiffStats, events: &EventPublisher) -> io::Result<()> {
        let diff = TicketDiff {
            added: stats.added,
            removed: stats.removed,
            files_changed: stats.files_changed,
        };
        if let Some(lanes) = &mut self.lanes {
            lanes.update_diff(diff, events)
        } else if let Some(ticket) = &mut self.watched_ticket {
            ticket.diff = diff;
            events.publish_current_ticket(ticket.clone())
        } else {
            Ok(())
        }
    }

    pub async fn run(
        mut self,
        mut commands: mpsc::Receiver<RoutedRequest>,
        events: EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        tokio::pin!(shutdown);
        loop {
            let initial = self
                .updates
                .as_mut()
                .and_then(|updates| *updates.borrow_and_update());
            let published = if let Some(stats) = initial {
                self.publish_diff(stats, &events)
            } else {
                self.lanes
                    .as_ref()
                    .map_or(Ok(()), |lanes| lanes.publish(&events))
            };
            let result = match published {
                Ok(()) => tokio::select! {
                    biased;
                    () = &mut shutdown => Ok(false),
                    result = self.pump(&mut commands, &events) => result.map(|()| true),
                },
                Err(error) => Err(error),
            };
            if self.retry.is_none() {
                commands.close();
            }
            let final_registration = if matches!(&result, Ok(true)) {
                // A successful pump has already received the worker exit. The
                // last edit can precede it by less than the watcher's debounce.
                self.watcher
                    .as_ref()
                    .and_then(|watcher| watcher.registration(&self.ticket).cloned())
            } else {
                None
            };
            let watcher_stopped = self.stop_watcher().await;
            let final_update = if let Some(registration) = final_registration.clone() {
                match tokio::task::spawn_blocking(move || registration.scan()).await {
                    Ok(Ok(stats)) => self.publish_diff(stats, &events),
                    // Like the watcher, preserve the last valid diff on a scan error.
                    Ok(Err(_)) => Ok(()),
                    Err(error) => Err(io::Error::other(error)),
                }
            } else {
                Ok(())
            };
            let lanes = self.lanes.take();
            let retry = self.retry.take();
            let registry = self.registry.clone();
            let reaped = self.finish().await;
            watcher_stopped?;
            final_update?;
            match result {
                Ok(true) => {
                    let event = reaped?;
                    events.publish(ServerEvent::PtyExited {
                        ticket_id: event.ticket_id.clone(),
                        outcome: event.outcome.clone(),
                    })?;
                    let Some(mut lanes) = lanes else {
                        return Ok(());
                    };
                    let Some(decision) = lanes
                        .complete(&event.outcome, &events, &mut shutdown)
                        .await?
                    else {
                        return Ok(());
                    };
                    let (Some(retry), state_engine::Effect::ResumeWithFeedback(feedback)) =
                        (retry, &decision.effect)
                    else {
                        return Err(io::Error::other("missing configured retry worker"));
                    };
                    let mut next =
                        match Self::spawn_worker(&event.ticket_id, registry, retry.command()) {
                            Ok(session) => session,
                            Err(_) => {
                                lanes.fail("cannot relaunch configured retry worker", &events)?;
                                return Ok(());
                            }
                        };
                    let delivery = tokio::select! {
                        biased;
                        () = &mut shutdown => Err(io::Error::new(io::ErrorKind::Interrupted, "retry cancelled by daemon shutdown")),
                        result = next.deliver_retry_feedback(feedback) => result,
                    };
                    if let Err(error) = delivery {
                        let cleanup = next.cancel().await;
                        lanes.fail(
                            &format!("worker retry did not receive feedback: {error}"),
                            &events,
                        )?;
                        return cleanup;
                    }
                    next.lanes = Some(lanes);
                    if let Some(registration) = final_registration
                        && let Err(error) = next.watch(registration, &retry.harness).await
                    {
                        let lane = next.lanes.as_mut().expect("retained retry lane");
                        let publication =
                            lane.fail("cannot reattach worktree watcher for retry", &events);
                        next.cancel().await?;
                        publication?;
                        return Err(error);
                    }
                    let published = next
                        .lanes
                        .as_mut()
                        .expect("retained retry lane")
                        .retry_delivered(decision, &events);
                    if let Err(error) = published {
                        next.cancel().await?;
                        return Err(error);
                    }
                    next.retry = Some(retry);
                    self = next;
                }
                Ok(false) => return check_shutdown(reaped?),
                Err(error) => {
                    return match reaped.and_then(check_shutdown) {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(io::Error::new(
                            error.kind(),
                            format!("{error}; session cleanup: {cleanup}"),
                        )),
                    };
                }
            }
        }
    }

    async fn deliver_retry_feedback(&self, feedback: &[u8]) -> io::Result<()> {
        timeout(RETRY_HANDSHAKE_DEADLINE, async {
            let mut output = [0; 4096];
            let mut total = 0;
            loop {
                let count = self.pty.read(&mut output).await?;
                if count == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "retry worker exited before READY",
                    ));
                }
                total += count;
                if total > RETRY_HANDSHAKE_OUTPUT_LIMIT {
                    return Err(io::Error::other(
                        "retry handshake output exceeded the limit",
                    ));
                }
                self.viewport.feed(&output[..count])?;
                if self.viewport.last_nonblank_row()?.as_deref().map(str::trim)
                    == Some("FLEET_RETRY_READY_V1")
                {
                    break;
                }
            }
            // JSON line framing prevents verifier output from injecting PTY
            // control characters or multiple submissions. The opt-in adapter
            // interprets the feedback field as data, not a command.
            let feedback: String = String::from_utf8_lossy(feedback)
                .chars()
                .take(700)
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let mut line = serde_json::to_vec(&serde_json::json!({"feedback": feedback}))
                .map_err(io::Error::other)?;
            line.push(b'\r');
            self.pty.write_all(&line).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "retry handshake timed out"))?
    }

    /// Also used if daemon initialization fails after starting this session.
    pub async fn cancel(mut self) -> io::Result<()> {
        let stopped = self.stop_watcher().await;
        let reaped = self.finish().await;
        stopped?;
        check_shutdown(reaped?)
    }

    async fn finish(self) -> io::Result<PtyExitEvent> {
        let Self {
            ticket,
            pty,
            registry,
            viewport,
            mut exits,
            exit,
            ..
        } = self;
        // Native backends request termination on drop but reap on a thread.
        // Wait for the direct child's status while the daemon is still alive.
        drop(pty);
        let retirement = registry.retire(&ticket, &viewport);
        let event = match exit {
            Some(event) => event,
            None => timeout(REAP_DEADLINE, exits.recv())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "PTY child did not reap"))?
                .ok_or_else(|| io::Error::other("PTY reaper ended without child status"))?,
        };
        retirement?;
        Ok(event)
    }

    async fn pump(
        &mut self,
        commands: &mut mpsc::Receiver<RoutedRequest>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let mut buffer = [0u8; 8192];
        let mut eof = false;
        let drain = sleep_until(Instant::now());
        let prompt = sleep_until(Instant::now());
        tokio::pin!(drain, prompt);
        let mut pending_scan = false;
        loop {
            if eof && self.exit.is_some() {
                return Ok(());
            }
            tokio::select! {
                status = self.exits.recv(), if self.exit.is_none() => {
                    self.exit = Some(status.ok_or_else(|| io::Error::other("PTY exited without a status"))?);
                    drain.as_mut().reset(Instant::now() + EXIT_DRAIN);
                }
                () = &mut drain, if self.exit.is_some() => return Ok(()),
                () = &mut prompt, if pending_scan && !eof && self.exit.is_none() => {
                    pending_scan = false;
                    if let Some(lanes) = &mut self.lanes {
                        lanes.observe_prompt(self.viewport.last_nonblank_row_with_index()?, events)?;
                    }
                }
                changed = async { self.updates.as_mut().unwrap().changed().await }, if self.updates.is_some() && self.exit.is_none() && !eof => {
                    if changed.is_err() {
                        self.updates = None;
                    } else {
                        let stats = *self.updates.as_mut().unwrap().borrow_and_update();
                        if let Some(stats) = stats {
                            self.publish_diff(stats, events)?;
                        }
                    }
                }
                command = commands.recv(), if !commands.is_closed() => {
                    if let Some(RoutedRequest { request, reply }) = command && !reply.is_closed() {
                        let approving = matches!(request, ClientRequest::TriageAction { action: TriageAction::ApproveTool, .. });
                        let result = if self.exit.is_some() || eof {
                            Err(RequestError::NotFound)
                        } else {
                            self.apply(request, events).await
                        };
                        if approving && result.is_ok() {
                            // Only output arriving after approval can arm a new prompt.
                            pending_scan = false;
                        }
                        let _ = reply.send(result.map_or_else(|code| ControlReply::Error { code }, |()| ControlReply::Ok));
                    }
                }
                read = self.pty.read(&mut buffer), if !eof => {
                    let count = read?;
                    eof = count == 0;
                    if !eof {
                        self.viewport.feed(&buffer[..count])?;
                        if let Some(lanes) = &mut self.lanes {
                            let line = self.viewport.last_nonblank_row()?;
                            lanes.invalidate_changed_prompt(line.as_deref(), events)?;
                            pending_scan = true;
                            prompt.as_mut().reset(Instant::now() + PROMPT_QUIET);
                        }
                    }
                }
            }
        }
    }

    async fn apply(
        &mut self,
        request: ClientRequest,
        events: &EventPublisher,
    ) -> Result<(), RequestError> {
        match &request {
            ClientRequest::PtyInputBytes {
                ticket_id,
                raw_bytes,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                if raw_bytes.is_empty()
                    || raw_bytes.len() > INPUT_LIMIT
                    || self.lanes.as_ref().is_some_and(Lanes::awaiting_approval)
                {
                    return Err(RequestError::InvalidRequest);
                }
                // Cancellation can leave a partial write; clients must not
                // automatically retry an input request after an error.
                self.write(raw_bytes).await
            }
            ClientRequest::PtyResize {
                ticket_id,
                rows,
                cols,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                TerminalViewport::validate_size(*rows, *cols)
                    .map_err(|_| RequestError::InvalidRequest)?;
                self.pty
                    .apply_resize(&request)
                    .await
                    .map_err(|_| RequestError::SessionIo)?;
                self.viewport
                    .resize(*rows, *cols)
                    .map_err(|_| RequestError::SessionIo)
            }
            ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::ApproveTool,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                let Some(lanes) = &mut self.lanes else {
                    return Err(RequestError::UnsupportedRequest);
                };
                let visible = self
                    .viewport
                    .last_nonblank_row_with_index()
                    .map_err(|_| RequestError::SessionIo)?;
                lanes
                    .invalidate_changed_prompt(
                        visible.as_ref().map(|(_, text)| text.as_str()),
                        events,
                    )
                    .map_err(|_| RequestError::SessionIo)?;
                let (row, _) = visible.ok_or(RequestError::InvalidRequest)?;
                let decision = lanes.approval().ok_or(RequestError::InvalidRequest)?;
                let state_engine::Effect::WritePty(bytes) = &decision.effect else {
                    return Err(RequestError::SessionIo);
                };
                self.write(bytes).await?;
                self.lanes
                    .as_mut()
                    .unwrap()
                    .approval_delivered(decision, row, events)
                    .map_err(|_| RequestError::SessionIo)
            }
            _ => Err(RequestError::UnsupportedRequest),
        }
    }

    async fn write(&self, bytes: &[u8]) -> Result<(), RequestError> {
        #[cfg(test)]
        {
            self.write_calls.set(self.write_calls.get() + 1);
            if self.fail_after_prefix.get() {
                self.pty
                    .write_all(&bytes[..1])
                    .await
                    .map_err(|_| RequestError::SessionIo)?;
                return Err(RequestError::SessionIo);
            }
        }
        timeout(COMMAND_TIMEOUT, self.pty.write_all(bytes))
            .await
            .map_err(|_| RequestError::SessionIo)?
            .map_err(|_| RequestError::SessionIo)
    }
}

fn check_shutdown(event: PtyExitEvent) -> io::Result<()> {
    if let core_protocol::PtyExitOutcome::WaitFailed { message } = event.outcome {
        return Err(io::Error::other(message));
    }
    Ok(())
}

fn set_workspace(command: &mut PtyCommand, workspace: &Path) {
    #[cfg(unix)]
    command.current_dir(workspace);
    #[cfg(windows)]
    command.cwd(workspace);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use daemon::local_ipc::IpcServer;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn partial_approval_delivery_does_not_resume_or_retry() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let server = IpcServer::bind(dir.path().join("ipc.sock")).unwrap();
        let events = server.publisher();
        let registry = ViewportRegistry::default();
        let viewport = registry.register("T-23", 24, 80).unwrap();
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let mut command = PtyCommand::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let pty = PtySession::spawn("T-23", command, PtySize::default(), exit_tx).unwrap();
        let mut lanes = Lanes::fixture();
        viewport.feed(b"Allow? [y/N]").unwrap();
        lanes
            .observe_prompt(viewport.last_nonblank_row_with_index().unwrap(), &events)
            .unwrap();
        assert!(lanes.awaiting_approval());
        let mut session = TicketSession {
            ticket: "T-23".into(),
            pty,
            registry,
            viewport,
            exits,
            exit: None,
            lanes: Some(lanes),
            watched_ticket: None,
            watcher: None,
            updates: None,
            retry: None,
            fail_after_prefix: std::cell::Cell::new(true),
            write_calls: std::cell::Cell::new(0),
        };
        let request = ClientRequest::TriageAction {
            ticket_id: "T-23".into(),
            action: TriageAction::ApproveTool,
        };
        assert!(matches!(
            session.apply(request.clone(), &events).await,
            Err(RequestError::SessionIo)
        ));
        assert!(session.lanes.as_ref().unwrap().awaiting_approval());
        assert!(matches!(
            session.apply(request.clone(), &events).await,
            Err(RequestError::InvalidRequest)
        ));
        // A genuinely changed visible prompt may be approved independently.
        session.viewport.feed(b"\r\x1b[2KAnother? [y/N]").unwrap();
        let line = session.viewport.last_nonblank_row_with_index().unwrap();
        let lanes = session.lanes.as_mut().unwrap();
        lanes
            .invalidate_changed_prompt(line.as_ref().map(|(_, text)| text.as_str()), &events)
            .unwrap();
        lanes.observe_prompt(line, &events).unwrap();
        session.fail_after_prefix.set(false);
        assert!(session.apply(request.clone(), &events).await.is_ok());
        // Re-observing the same visible prompt is not a new approval.
        let line = session.viewport.last_nonblank_row_with_index().unwrap();
        session
            .lanes
            .as_mut()
            .unwrap()
            .observe_prompt(line, &events)
            .unwrap();
        assert!(matches!(
            session.apply(request, &events).await,
            Err(RequestError::InvalidRequest)
        ));
        assert_eq!(
            session.write_calls.get(),
            2,
            "only the original and changed prompts may be written"
        );
        session.finish().await.unwrap();
    }
}
