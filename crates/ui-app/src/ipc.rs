//! Read-only subscriber for the daemon's local control stream.

use std::ffi::{OsStr, OsString};
use std::io;
use std::time::{Duration, Instant};

use core_protocol::{
    AuthSessionInfo, ControlMessage, DEFAULT_CONTROL_ENDPOINT, MAX_CONTROL_EVENT_BYTES,
    PROTOCOL_VERSION, ServerEvent, TaskTicket,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::{mpsc, oneshot};

use crate::fleet_state::ProjectSnapshot;

pub(crate) const FLEET_IPC_ENDPOINT_ENV: &str = "FLEET_IPC_ENDPOINT";
const RECONNECT_MIN: Duration = Duration::from_millis(100);
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const UPDATE_QUEUE_CAPACITY: usize = 64;

#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;
#[cfg(windows)]
const PIPE_BUSY_RETRY: Duration = Duration::from_millis(5);

pub(crate) fn resolve_endpoint(configured: Option<OsString>) -> OsString {
    configured.unwrap_or_else(|| OsString::from(DEFAULT_CONTROL_ENDPOINT))
}

#[derive(Debug)]
struct Backoff {
    delay: Duration,
}

impl Backoff {
    const fn new() -> Self {
        Self {
            delay: RECONNECT_MIN,
        }
    }

    /// Return the delay before the next attempt, then double it up to the cap.
    fn next_delay(&mut self) -> Duration {
        let delay = self.delay;
        self.delay = (delay * 2).min(RECONNECT_MAX);
        delay
    }

    /// Keep backing off through short-lived connections and reset after a stable one.
    fn on_disconnect(&mut self, connected_for: Duration) {
        if connected_for >= RECONNECT_MAX {
            self.delay = RECONNECT_MIN;
        }
    }
}

#[derive(Debug)]
pub(crate) enum Update {
    Connected,
    Disconnected,
    ActiveWorktreeCount(usize),
    Ticket(Box<TaskTicket>),
    ProjectChanged(Box<ProjectSnapshot>),
    TicketRemoved(String),
    AuthSessionUpdated(Option<AuthSessionInfo>),
}

/// Keep the native I/O reactor off the UI thread. Dropping the receiver
/// cancels the subscription even while the daemon is idle or unavailable.
pub(crate) fn subscribe(endpoint: OsString) -> io::Result<mpsc::Receiver<Update>> {
    subscribe_with_initial_failure(endpoint, None)
}

pub(crate) fn subscribe_with_initial_failure(
    endpoint: OsString,
    initial_failure: Option<oneshot::Sender<()>>,
) -> io::Result<mpsc::Receiver<Update>> {
    let (updates, receiver) = mpsc::channel(UPDATE_QUEUE_CAPACITY);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    std::thread::Builder::new()
        .name("fleet-ui-ipc".into())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    () = updates.closed() => {},
                    () = listen(&endpoint, &updates, initial_failure) => {},
                }
            });
        })?;
    Ok(receiver)
}

async fn listen(
    endpoint: &OsStr,
    updates: &mpsc::Sender<Update>,
    mut initial_failure: Option<oneshot::Sender<()>>,
) {
    let mut backoff = Backoff::new();
    loop {
        match connect(endpoint).await {
            Ok(stream) => {
                initial_failure = None;
                let connected_at = Instant::now();
                if updates.send(Update::Connected).await.is_err() {
                    return;
                }
                let mut reader = BufReader::new(stream);
                let mut frame = Vec::new();
                while let Ok(Some(event)) = read_event(&mut reader, &mut frame).await {
                    let Some(update) = event_update(event) else {
                        continue;
                    };
                    if updates.send(update).await.is_err() {
                        return;
                    }
                }
                if updates.send(Update::Disconnected).await.is_err() {
                    return;
                }
                backoff.on_disconnect(connected_at.elapsed());
            }
            Err(error) => {
                if confirms_unreachable(&error)
                    && let Some(sender) = initial_failure.take()
                {
                    let _ = sender.send(());
                }
            }
        }
        tokio::time::sleep(backoff.next_delay()).await;
    }
}

fn confirms_unreachable(error: &io::Error) -> bool {
    // Both a busy pipe and its retry timeout leave availability unresolved.
    #[cfg(windows)]
    if error.raw_os_error() == Some(ERROR_PIPE_BUSY) || error.kind() == io::ErrorKind::TimedOut {
        return false;
    }
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

async fn read_event(
    reader: &mut (impl AsyncBufRead + Unpin),
    frame: &mut Vec<u8>,
) -> io::Result<Option<ServerEvent>> {
    frame.clear();
    let count = reader
        .take(MAX_CONTROL_EVENT_BYTES as u64 + 1)
        .read_until(b'\n', frame)
        .await?;
    if count == 0 {
        return Ok(None);
    }
    if frame.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "partial or oversized daemon event",
        ));
    }
    let message: ControlMessage<ServerEvent> = serde_json::from_slice(frame)?;
    if message.protocol_version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported daemon protocol version",
        ));
    }

    Ok(Some(message.payload))
}

#[cfg(unix)]
pub(crate) async fn connect(endpoint: &OsStr) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(endpoint).await
}

#[cfg(windows)]
pub(crate) async fn connect(endpoint: &OsStr) -> io::Result<NamedPipeClient> {
    if !is_local_pipe_path(endpoint) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local named pipe path",
        ));
    }
    let options = ClientOptions::new();
    tokio::time::timeout(RECONNECT_MIN, async {
        loop {
            match options.open(endpoint) {
                // The listener is between instances. The subscriber has sent no data.
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(PIPE_BUSY_RETRY).await;
                }
                result => return result,
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "named pipe stayed busy"))?
}

/// Match the local pipe name rules in `daemon::local_ipc::windows::Listener::bind`.
#[cfg(any(windows, test))]
pub(crate) fn is_local_pipe_path(endpoint: &OsStr) -> bool {
    endpoint
        .to_str()
        .and_then(|path| path.strip_prefix(r"\\.\pipe\"))
        .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/', '\0']))
}
// Private transport and subscriber tests.
#[cfg(test)]
mod tests;

fn event_update(event: ServerEvent) -> Option<Update> {
    Some(match event {
        ServerEvent::TicketUpdated { ticket } => Update::Ticket(Box::new(ticket)),
        ServerEvent::TicketRemoved { ticket_id } => Update::TicketRemoved(ticket_id),
        ServerEvent::AuthSessionUpdated { session } => Update::AuthSessionUpdated(session),
        ServerEvent::ActiveWorktreeCount { count } => Update::ActiveWorktreeCount(count),
        ServerEvent::ProjectChanged {
            project,
            recent_projects,
            revision,
        } => Update::ProjectChanged(Box::new(ProjectSnapshot {
            project,
            recent_projects,
            revision,
        })),
        // Workers may exit without changing the last ticket snapshot.
        ServerEvent::PtyExited { .. } => return None,
    })
}
