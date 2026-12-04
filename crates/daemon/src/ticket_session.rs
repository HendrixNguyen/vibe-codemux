//! Owns the lifetime of one explicitly configured interactive ticket.

use std::env;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use core_protocol::{ClientRequest, ControlReply, RequestError, ServerEvent};
use daemon::load_harnesses;
use daemon::local_ipc::viewport::{ViewportInput, ViewportRegistry};
use daemon::local_ipc::{EventPublisher, RoutedRequest};
use daemon::pty::{PtyCommand, PtyExitEvent, PtySession, PtySize};
use state_engine::TerminalViewport;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};

const INPUT_LIMIT: usize = 4096;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const REAP_DEADLINE: Duration = Duration::from_secs(4);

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
        let mut command = PtyCommand::new(&harness.binary);
        command.args(&harness.interactive_args);
        set_workspace(&mut command, &workspace);
        let size = PtySize::default();
        let viewport = registry.register(&options.ticket, size.rows, size.cols)?;
        let (exit, exits) = mpsc::unbounded_channel();
        match PtySession::spawn(&options.ticket, command, size, exit) {
            Ok(pty) => Ok(Self {
                ticket: options.ticket.clone(),
                pty,
                registry,
                viewport,
                exits,
                exit: None,
            }),
            Err(error) => {
                registry.retire(&options.ticket, &viewport)?;
                Err(error)
            }
        }
    }

    pub async fn run(
        mut self,
        mut commands: mpsc::Receiver<RoutedRequest>,
        events: EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        let result = tokio::select! {
            biased;
            () = shutdown => Ok(false),
            result = self.pump(&mut commands) => result.map(|()| true),
        };
        commands.close();
        let reaped = self.finish().await;
        match result {
            Ok(true) => {
                let event = reaped?;
                events.publish(ServerEvent::PtyExited {
                    ticket_id: event.ticket_id,
                    outcome: event.outcome,
                })?;
                Ok(())
            }
            Ok(false) => check_shutdown(reaped?),
            Err(error) => match reaped.and_then(check_shutdown) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::new(
                    error.kind(),
                    format!("{error}; session cleanup: {cleanup}"),
                )),
            },
        }
    }

    /// Also used if daemon initialization fails after starting this session.
    pub async fn cancel(self) -> io::Result<()> {
        check_shutdown(self.finish().await?)
    }

    async fn finish(self) -> io::Result<PtyExitEvent> {
        let Self {
            ticket,
            pty,
            registry,
            viewport,
            mut exits,
            exit,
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

    async fn pump(&mut self, commands: &mut mpsc::Receiver<RoutedRequest>) -> io::Result<()> {
        let mut buffer = [0u8; 8192];
        let mut eof = false;
        let drain = sleep_until(Instant::now());
        tokio::pin!(drain);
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
                command = commands.recv(), if !commands.is_closed() => {
                    if let Some(RoutedRequest { request, reply }) = command && !reply.is_closed() {
                        let result = if self.exit.is_some() || eof {
                            Err(RequestError::NotFound)
                        } else {
                            self.apply(request).await
                        };
                        let _ = reply.send(result.map_or_else(|code| ControlReply::Error { code }, |()| ControlReply::Ok));
                    }
                }
                read = self.pty.read(&mut buffer), if !eof => {
                    let count = read?;
                    eof = count == 0;
                    if !eof {
                        self.viewport.feed(&buffer[..count])?;
                    }
                }
            }
        }
    }

    async fn apply(&self, request: ClientRequest) -> Result<(), RequestError> {
        match &request {
            ClientRequest::PtyInputBytes {
                ticket_id,
                raw_bytes,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                if raw_bytes.is_empty() || raw_bytes.len() > INPUT_LIMIT {
                    return Err(RequestError::InvalidRequest);
                }
                // Cancellation can leave a partial write; clients must not
                // automatically retry an input request after an error.
                timeout(COMMAND_TIMEOUT, self.pty.write_all(raw_bytes))
                    .await
                    .map_err(|_| RequestError::SessionIo)?
                    .map_err(|_| RequestError::SessionIo)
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
            _ => Err(RequestError::UnsupportedRequest),
        }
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
