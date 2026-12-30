//! Local AFM-3 control stream. Subscribers keep their write side open and send
//! no data. Events are compact LF-terminated JSON. Subscribers first receive
//! the number of distinct live worktrees, followed by the latest state for
//! active tickets and the 64 most recently completed tickets, including recovered
//! snapshots. The daemon broadcasts the count again whenever it changes.
//! With a request handler enabled, an inbound line switches that
//! connection to handling one command and returning a reply before closing.
//! A queued event may arrive first, so command clients match the reply tag.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_protocol::{
    AuthSessionInfo, AuthSessionState, ClientRequest, ControlMessage, ControlReply,
    MAX_CONTROL_REQUEST_BYTES, PROTOCOL_VERSION, RequestError, ServerEvent, TaskTicket, TicketLane,
};
#[cfg(unix)]
use interprocess::local_socket::traits::tokio::Listener as _;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::ticket_state::TicketState;

#[cfg(unix)]
#[path = "local_ipc/unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "local_ipc/windows.rs"]
mod transport;

pub use core_protocol::DEFAULT_CONTROL_ENDPOINT as DEFAULT_ENDPOINT;
pub mod viewport;

/// Maximum UTF-8 JSON payload size, excluding the trailing LF byte.
pub use core_protocol::MAX_CONTROL_EVENT_BYTES as MAX_EVENT_BYTES;
const EVENT_BACKLOG: usize = 32;
const COMPLETED_SNAPSHOT_LIMIT: usize = 64;
const MAX_CLIENTS: usize = 32;
const WRITE_DEADLINE: Duration = Duration::from_secs(1);
const REQUEST_DEADLINE: Duration = Duration::from_secs(2);

pub struct RoutedRequest {
    pub request: ClientRequest,
    pub reply: oneshot::Sender<ControlReply>,
}

/// A bound listener ready to run independently of daemon startup.
pub struct IpcServer {
    listener: transport::Listener,
    publisher: EventPublisher,
}

/// Publishes events without waiting for any client's I/O.
#[derive(Clone)]
pub struct EventPublisher {
    frames: broadcast::Sender<EventFrame>,
    current: Arc<Mutex<Snapshots>>,
}

struct Snapshots {
    project_frame: EventFrame,
    auth_session_frame: Option<EventFrame>,
    frames: BTreeMap<String, EventFrame>,
    worktrees: BTreeMap<String, PathBuf>,
    completed: VecDeque<String>,
    state: Option<TicketState>,
}

fn unselected_project() -> ServerEvent {
    ServerEvent::ProjectChanged {
        project: None,
        recent_projects: Vec::new(),
        revision: 0,
    }
}

impl Default for Snapshots {
    fn default() -> Self {
        Self {
            project_frame: encode(unselected_project())
                .expect("unselected project fits in a frame"),
            auth_session_frame: None,
            frames: BTreeMap::new(),
            worktrees: BTreeMap::new(),
            completed: VecDeque::new(),
            state: None,
        }
    }
}

impl IpcServer {
    /// Binds `endpoint` in a Tokio runtime with I/O and time enabled.
    /// Use [`DEFAULT_ENDPOINT`] for the production name. On Unix, use a path in
    /// a trusted directory such as a private directory or a root-owned sticky `/tmp`.
    /// An occupied endpoint is an error unless Unix recovery can prove it is
    /// a socket left by a previous instance of this service with no listener.
    pub fn bind(endpoint: impl AsRef<OsStr>) -> io::Result<Self> {
        Self::bind_with_publisher(endpoint, EventPublisher::new())
    }

    /// Bind with previously published ticket metadata. The caller must hold
    /// the daemon's state-directory lifetime lock.
    pub fn bind_with_ticket_state(
        endpoint: impl AsRef<OsStr>,
        state_dir: &Path,
    ) -> io::Result<Self> {
        let state = TicketState::open(state_dir)
            .and_then(|mut state| {
                state.archive_previous_sessions(COMPLETED_SNAPSHOT_LIMIT)?;
                Ok(state)
            })
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "cannot load {}: {error}",
                        state_dir.join("state.json").display()
                    ),
                )
            })?;
        let publisher = EventPublisher::new();
        {
            let mut current = publisher.current.lock().unwrap();
            for ticket in state.replayable_tickets() {
                let event = ServerEvent::TicketUpdated {
                    ticket: ticket.clone(),
                };
                current.frames.insert(ticket.id.clone(), encode(event)?);
            }
            current.completed = state.completed().clone();
            current.state = Some(state);
        }
        Self::bind_with_publisher(endpoint, publisher)
    }

    fn bind_with_publisher(
        endpoint: impl AsRef<OsStr>,
        publisher: EventPublisher,
    ) -> io::Result<Self> {
        let listener = transport::Listener::bind(endpoint.as_ref())?;
        Ok(Self {
            listener,
            publisher,
        })
    }

    pub fn publisher(&self) -> EventPublisher {
        self.publisher.clone()
    }

    /// Accepts up to 32 clients at once. A client that falls behind the 32-frame
    /// backlog or takes over one second to write a frame is disconnected.
    /// When `shutdown` resolves, stop accepting and close and join all client
    /// tasks. Pending writes can be discarded during shutdown.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        self.run_with_requests(shutdown, None).await
    }

    pub async fn run_with_requests(
        self,
        shutdown: impl Future<Output = ()>,
        requests: Option<mpsc::Sender<RoutedRequest>>,
    ) -> io::Result<()> {
        run_clients(self.listener, shutdown, |client| {
            let (frames, current) = self.publisher.subscribe();
            client.serve(frames, current, requests.clone())
        })
        .await
    }
}

async fn run_clients<F>(
    listener: transport::Listener,
    shutdown: impl Future<Output = ()>,
    mut serve: impl FnMut(Client) -> F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::pin!(shutdown);
    let mut clients = JoinSet::new();
    let result = loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break Ok(()),
            _ = clients.join_next(), if !clients.is_empty() => {},
            accepted = listener.inner.accept(), if clients.len() < MAX_CLIENTS => {
                match accepted {
                    Ok(stream) => {
                        clients.spawn(serve(Client(stream)));
                    }
                    Err(error) if matches!(error.kind(), io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset | io::ErrorKind::Interrupted) => {},
                    Err(error) => break Err(error),
                }
            }
        }
    };
    clients.shutdown().await;
    result
}

impl EventPublisher {
    fn new() -> Self {
        Self {
            frames: broadcast::channel(EVENT_BACKLOG).0,
            current: Arc::default(),
        }
    }

    fn subscribe(&self) -> (broadcast::Receiver<EventFrame>, VecDeque<EventFrame>) {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let count = encode(ServerEvent::ActiveWorktreeCount {
            count: current.active_worktree_count(),
        })
        .expect("worktree count fits in an IPC frame");
        let initial = std::iter::once(count)
            .chain(std::iter::once(current.project_frame.clone()))
            .chain(current.auth_session_frame.clone())
            .chain(current.frames.values().cloned())
            .collect();
        (self.frames.subscribe(), initial)
    }

    pub(crate) fn artifact_root(&self) -> Option<PathBuf> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        current
            .state
            .as_ref()
            .map(|state| state.artifact_root().to_path_buf())
    }

    pub fn publish_auth_session(&self, session: Option<AuthSessionInfo>) -> io::Result<usize> {
        let running = session
            .as_ref()
            .is_some_and(|info| info.state == AuthSessionState::Running);
        let frame = encode(ServerEvent::AuthSessionUpdated { session })?;
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        current.auth_session_frame = running.then(|| frame.clone());
        Ok(self.frames.send(frame).unwrap_or_default())
    }

    /// Associate an operator-selected or provisioned workspace with a live session.
    pub fn register_ticket_workspace(&self, id: &str, workspace: PathBuf) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // The session will publish its own lane. Until then keep its saved
        // record on disk, but do not replay stale metadata to new subscribers.
        current.frames.remove(id);
        current.completed.retain(|old| old != id);
        if let Some(count) = current.change_worktrees(|worktrees| {
            worktrees.insert(id.to_owned(), workspace);
        }) {
            self.broadcast_worktree_count(count)
                .expect("worktree count fits in an IPC frame");
        }
    }

    fn broadcast_worktree_count(&self, count: usize) -> io::Result<()> {
        self.publish(ServerEvent::ActiveWorktreeCount { count })?;
        Ok(())
    }

    /// Save admission metadata before the dispatcher exposes the route or receipt.
    /// The routed session publishes the first live event when it starts pumping.
    pub(crate) fn persist_admission(
        &self,
        mut ticket: TaskTicket,
        worktree: &Path,
        spec: &crate::artifact_writer::ArtifactSpec<'_>,
    ) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(state) = &mut current.state {
            ticket.worktree_path = worktree.to_str().map(|_| worktree.to_owned());
            state.record_admission(ticket, worktree, spec)?;
        }
        Ok(())
    }

    /// Store the ticket's latest state and broadcast it. The same lock
    /// during subscription prevents a gap or duplicate snapshot.
    pub fn publish_current_ticket(&self, ticket: TaskTicket) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let frame = current.update(ticket)?;
        let _ = self.frames.send(frame);
        Ok(())
    }

    pub(crate) fn teardown_unverified(&self, id: &str) -> bool {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        current
            .state
            .as_ref()
            .is_some_and(|state| state.teardown_unverified(id))
    }

    pub(crate) fn set_teardown_unverified(&self, id: &str, value: bool) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(state) = &mut current.state {
            state.set_teardown_unverified(id, value)?;
        }
        Ok(())
    }

    pub(crate) fn ticket_record(&self, id: &str) -> Option<(TaskTicket, Option<PathBuf>)> {
        self.current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .ticket_record(id)
    }

    pub(crate) fn status_snapshot(
        &self,
        ticket_id: Option<&str>,
    ) -> Result<(usize, Vec<TaskTicket>), RequestError> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let active_worktree_count = current.active_worktree_count();
        if let Some(id) = ticket_id {
            let Some((ticket, _)) = current.ticket_record(id) else {
                return Err(RequestError::NotFound);
            };
            return Ok((active_worktree_count, vec![ticket]));
        }
        let tickets = if let Some(state) = &current.state {
            state.replayable_tickets().cloned().collect()
        } else {
            current
                .frames
                .keys()
                .filter_map(|id| current.ticket_record(id).map(|(ticket, _)| ticket))
                .collect()
        };
        Ok((active_worktree_count, tickets))
    }

    pub(crate) fn remove_ticket(&self, id: &str) -> io::Result<bool> {
        let frame = encode(ServerEvent::TicketRemoved {
            ticket_id: id.to_owned(),
        })?;
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let persisted = match &mut current.state {
            Some(state) => state.remove(id)?,
            None => false,
        };
        let replayed = current.frames.remove(id).is_some();
        current.completed.retain(|old| old != id);
        current.worktrees.remove(id);
        if persisted || replayed {
            let _ = self.frames.send(frame);
            self.broadcast_worktree_count(current.active_worktree_count())?;
        }
        Ok(persisted || replayed)
    }

    pub(crate) fn unregister_ticket_workspace(&self, id: &str) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(count) = current.change_worktrees(|worktrees| {
            worktrees.remove(id);
        }) {
            self.broadcast_worktree_count(count)?;
        }
        Ok(())
    }

    pub(crate) fn other_active_workspaces(&self, id: &str) -> Vec<(String, PathBuf)> {
        self.current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .worktrees
            .iter()
            .filter(|(ticket, _)| ticket.as_str() != id)
            .map(|(ticket, path)| (ticket.clone(), path.clone()))
            .collect()
    }

    pub(crate) fn fail_ticket(&self, id: &str) -> io::Result<()> {
        self.fail_ticket_if(id, "Ticket session I/O failed", |_| true)
    }

    pub(crate) fn fail_stopped_removal(&self, id: &str) -> io::Result<()> {
        self.fail_ticket_if(
            id,
            "Ticket session stopped before removal finished",
            |lane| {
                matches!(
                    lane,
                    TicketLane::Working { .. } | TicketLane::NeedsYou { .. }
                )
            },
        )
    }

    fn fail_ticket_if(
        &self,
        id: &str,
        error: &str,
        should_fail: impl FnOnce(&TicketLane) -> bool,
    ) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((mut ticket, _)) = current
            .ticket_record(id)
            .filter(|(ticket, _)| should_fail(&ticket.lane))
        else {
            return Ok(());
        };
        ticket.detached = false;
        ticket.lane = TicketLane::Failed {
            error: error.into(),
        };
        let frame = current.update(ticket)?;
        let _ = self.frames.send(frame);
        Ok(())
    }

    pub(crate) fn detach_ticket(&self, id: &str) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((mut ticket, _)) = current.ticket_record(id).filter(|(ticket, _)| {
            crate::ticket_state::is_live_lane(&ticket.lane) && !ticket.detached
        }) else {
            return Ok(());
        };
        ticket.detached = true;
        let frame = current.update(ticket)?;
        let _ = self.frames.send(frame);
        Ok(())
    }

    /// Retain the last final snapshot until displaced by newer completions.
    /// Active tickets are never selected for eviction.
    pub fn complete_ticket(&self, id: &str) -> io::Result<()> {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(count) = current.change_worktrees(|worktrees| {
            worktrees.remove(id);
        }) {
            self.broadcast_worktree_count(count)?;
        }
        if !current.frames.contains_key(id) {
            return Ok(());
        }
        let mut completed = current.completed.clone();
        completed.retain(|old| old != id);
        completed.push_back(id.to_owned());
        let oldest =
            (completed.len() > COMPLETED_SNAPSHOT_LIMIT).then(|| completed.pop_front().unwrap());
        if let Some(state) = &mut current.state {
            state.complete(completed.clone(), id)?;
        }
        if let Some(oldest) = oldest {
            current.frames.remove(&oldest);
        }
        current.completed = completed;
        Ok(())
    }

    /// Returns the number of clients subscribed at the point of publication.
    /// `Ok(0)` means there were no subscribers. An oversized event returns
    /// `InvalidData` before any bytes are published.
    pub fn publish(&self, event: ServerEvent) -> io::Result<usize> {
        let retain = matches!(event, ServerEvent::ProjectChanged { .. });
        let frame = encode(event)?;
        if retain {
            return Ok(self.retain_project_frame(frame));
        }
        Ok(self.frames.send(frame).unwrap_or(0))
    }

    pub(crate) fn commit_project_frame(&self, frame: EventFrame) {
        self.retain_project_frame(frame);
    }

    fn retain_project_frame(&self, frame: EventFrame) -> usize {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        current.project_frame = frame.clone();
        self.frames.send(frame).unwrap_or(0)
    }

    /// Snapshot of the number of clients subscribed to future events.
    pub fn client_count(&self) -> usize {
        self.frames.receiver_count()
    }
}

impl Snapshots {
    fn ticket_record(&self, id: &str) -> Option<(TaskTicket, Option<PathBuf>)> {
        if let Some((ticket, path)) = self.state.as_ref().and_then(|state| state.get(id)) {
            return Some((
                ticket.clone(),
                path.map(PathBuf::from)
                    .or_else(|| ticket.worktree_path.clone()),
            ));
        }
        let ControlMessage {
            payload: ServerEvent::TicketUpdated { ticket },
            ..
        } = serde_json::from_slice(self.frames.get(id)?).ok()?
        else {
            return None;
        };
        let path = self
            .worktrees
            .get(id)
            .cloned()
            .or_else(|| ticket.worktree_path.clone());
        Some((ticket, path))
    }

    fn active_worktree_count(&self) -> usize {
        self.worktrees.values().collect::<BTreeSet<_>>().len()
    }

    fn change_worktrees(
        &mut self,
        change: impl FnOnce(&mut BTreeMap<String, PathBuf>),
    ) -> Option<usize> {
        let before = self.active_worktree_count();
        change(&mut self.worktrees);
        let after = self.active_worktree_count();
        (after != before).then_some(after)
    }

    fn update(&mut self, mut ticket: TaskTicket) -> io::Result<EventFrame> {
        let worktree = self
            .worktrees
            .get(&ticket.id)
            .cloned()
            .or_else(|| ticket.worktree_path.take());
        ticket.worktree_path = worktree
            .as_ref()
            .filter(|path| path.to_str().is_some())
            .cloned();
        let frame = encode(ServerEvent::TicketUpdated {
            ticket: ticket.clone(),
        })?;
        let id = ticket.id.clone();
        if let Some(state) = &mut self.state {
            state.replace(ticket, worktree.map(PathBuf::into_os_string))?;
        }
        self.completed.retain(|old| old != &id);
        self.frames.insert(id, frame.clone());
        Ok(frame)
    }
}

pub(crate) fn encode(event: ServerEvent) -> io::Result<EventFrame> {
    let mut frame = JsonBuffer(Vec::new());
    serde_json::to_writer(&mut frame, &ControlMessage::new(event))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    frame.0.push(b'\n');
    Ok(frame.0.into())
}

pub(crate) type EventFrame = Arc<[u8]>;
struct JsonBuffer(Vec<u8>);

impl Write for JsonBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_EVENT_BYTES - self.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC event exceeds 64 KiB",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Client(transport::Stream);

impl Client {
    async fn serve(
        mut self,
        frames: broadcast::Receiver<EventFrame>,
        initial: VecDeque<EventFrame>,
        requests: Option<mpsc::Sender<RoutedRequest>>,
    ) {
        serve_stream(&mut self.0, frames, initial, requests.as_ref()).await;
    }
}

async fn serve_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    mut frames: broadcast::Receiver<EventFrame>,
    mut initial: VecDeque<EventFrame>,
    requests: Option<&mpsc::Sender<RoutedRequest>>,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    tokio::select! {
        biased;
        first = reader.read_u8() => {
            if let (Ok(first), Some(requests)) = (first, requests) {
                let reply = command_reply(first, &mut reader, requests).await;
                if let Ok(mut json) = serde_json::to_vec(&ControlMessage::new(reply)) {
                    json.push(b'\n');
                    if matches!(tokio::time::timeout(WRITE_DEADLINE, writer.write_all(&json)).await, Ok(Ok(()))) {
                        // Named pipe teardown can discard unread bytes. Give
                        // the client a bounded opportunity to read and close.
                        let _ = tokio::time::timeout(
                            WRITE_DEADLINE,
                            tokio::io::copy(&mut reader, &mut tokio::io::sink()),
                        ).await;
                    }
                }
            }
        },
        () = async {
            // A lagged receiver disconnects rather than silently skipping events.
            loop {
                let frame = match initial.pop_front() {
                    Some(frame) => frame,
                    None => match frames.recv().await {
                        Ok(frame) => frame,
                        Err(_) => break,
                    },
                };
                let result = tokio::time::timeout(WRITE_DEADLINE, writer.write_all(&frame)).await;
                if !matches!(result, Ok(Ok(()))) {
                    break;
                }
            }
        } => {},
    }
}

async fn command_reply(
    first: u8,
    reader: &mut (impl AsyncBufRead + Unpin),
    requests: &mpsc::Sender<RoutedRequest>,
) -> ControlReply {
    let result = async {
        if first == b'\n' {
            return Err(RequestError::InvalidRequest);
        }
        // Permit at most MAX_CONTROL_REQUEST_BYTES payload bytes plus the LF. One
        // payload byte was already read. A partial line is never dispatched.
        let mut line = vec![first];
        let mut bounded = reader.take(MAX_CONTROL_REQUEST_BYTES as u64);
        tokio::time::timeout(REQUEST_DEADLINE, bounded.read_until(b'\n', &mut line))
            .await
            .map_err(|_| RequestError::InvalidRequest)?
            .map_err(|_| RequestError::InvalidRequest)?;
        if line.last() != Some(&b'\n') {
            return Err(RequestError::InvalidRequest);
        }
        #[derive(serde::Deserialize)]
        struct Version {
            protocol_version: u16,
        }
        let version: Version =
            serde_json::from_slice(&line).map_err(|_| RequestError::InvalidRequest)?;
        if version.protocol_version != PROTOCOL_VERSION {
            return Err(RequestError::UnsupportedVersion);
        }
        let envelope: ControlMessage<ClientRequest> =
            serde_json::from_slice(&line).map_err(|_| RequestError::InvalidRequest)?;
        // Project preparation, admission, and auth probes can outlast this deadline.
        let wait_for_completion = matches!(
            envelope.payload,
            ClientRequest::CreateTicket { .. }
                | ClientRequest::ResumeTicket { .. }
                | ClientRequest::SelectProject { .. }
                | ClientRequest::RefreshHarnessAuth { .. }
                | ClientRequest::InspectRemoveTicket { .. }
                | ClientRequest::RemoveTicket { .. }
                | ClientRequest::StartAuthSession { .. }
                | ClientRequest::StopAuthSession { .. }
                | ClientRequest::TriageAction {
                    action: core_protocol::TriageAction::TriggerMerge,
                    ..
                }
        );
        let (reply, receive) = oneshot::channel();
        requests
            .try_send(RoutedRequest {
                request: envelope.payload,
                reply,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => RequestError::Busy,
                mpsc::error::TrySendError::Closed(_) => RequestError::NotFound,
            })?;
        tokio::select! {
            biased;
            // EOF drops the receiver; already-started admissions must still be joined.
            _ = reader.read_u8() => Err(RequestError::InvalidRequest),
            reply = async {
                if wait_for_completion {
                    receive.await.map_err(|_| RequestError::NotFound)
                } else {
                    tokio::time::timeout(REQUEST_DEADLINE, receive).await
                        .map_err(|_| RequestError::SessionIo)?
                        .map_err(|_| RequestError::NotFound)
                }
            } => reply,
        }
    }
    .await;
    match result {
        Ok(reply) => reply,
        Err(code) => ControlReply::Error { code },
    }
}

#[cfg(windows)]
impl Drop for Client {
    fn drop(&mut self) {
        // Keep pipe closure bounded even when a peer stops reading or shutdown
        // cancels a write. The interprocess default flush could wait indefinitely.
        self.0.assume_flushed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, duplex};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn disconnect_cancels_queued_command_reply() {
        let (mut client, server) = tokio::io::duplex(256);
        let (queue, mut requests) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(server);
            let first = reader.read_u8().await.unwrap();
            command_reply(first, &mut reader, &queue).await
        });
        client.write_all(b"{\"protocol_version\":1,\"request\":\"pty_resize\",\"ticket_id\":\"T-1\",\"rows\":24,\"cols\":80}\n").await.unwrap();
        let waiting = tokio::time::timeout(Duration::from_secs(1), requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(client);
        assert_eq!(
            task.await.unwrap(),
            ControlReply::Error {
                code: RequestError::InvalidRequest
            }
        );
        assert!(waiting.reply.is_closed());
    }

    #[tokio::test]
    async fn admission_selection_and_auth_refresh_wait_past_the_command_deadline() {
        for (request, wait_for_completion) in [
            (
                serde_json::json!({"request":"create_ticket","title":"x","harness_id":"x","base_branch":"main","prompt":"x"}),
                true,
            ),
            (
                serde_json::json!({"request":"select_project","path":"/repo"}),
                true,
            ),
            (serde_json::json!({"request":"refresh_harness_auth"}), true),
            (
                serde_json::json!({"request":"start_auth_session","harness_id":"codex"}),
                true,
            ),
            (
                serde_json::json!({"request":"stop_auth_session","session_id":"auth:1"}),
                true,
            ),
            (
                serde_json::json!({"request":"lookup_create_ticket","client_request_key":"x"}),
                false,
            ),
        ] {
            let (mut client, server) = duplex(512);
            let (queue, mut requests) = mpsc::channel(1);
            let task = tokio::spawn(async move {
                let mut reader = BufReader::new(server);
                let first = reader.read_u8().await.unwrap();
                command_reply(first, &mut reader, &queue).await
            });
            let mut request = request;
            request["protocol_version"] = PROTOCOL_VERSION.into();
            client
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let waiting = timeout(TEST_DEADLINE, requests.recv())
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(REQUEST_DEADLINE + Duration::from_millis(100)).await;
            let reply = ControlReply::Ok { ticket_id: None };
            if wait_for_completion {
                waiting.reply.send(reply.clone()).unwrap();
                assert_eq!(task.await.unwrap(), reply);
            } else {
                assert_eq!(
                    task.await.unwrap(),
                    ControlReply::Error {
                        code: RequestError::SessionIo
                    }
                );
                assert!(waiting.reply.is_closed());
            }
        }
    }

    fn test_publisher() -> EventPublisher {
        EventPublisher::new()
    }

    fn event(title: &str) -> ServerEvent {
        serde_json::from_value(serde_json::json!({
            "event": "ticket_updated",
            "ticket": {
                "id": "AFM-9", "title": title, "harness_id": "codex", "branch_name": "afm-9",
                "lane": {"type": "ReadyToMerge"},
                "diff": {"added": 0, "removed": 0, "files_changed": 0},
                "telemetry": {"cost_usd": 0.0, "cache_hit_ratio": 0.0}
            }
        }))
        .unwrap()
    }

    fn connect(
        publisher: &EventPublisher,
        capacity: usize,
    ) -> (BufReader<DuplexStream>, JoinHandle<()>) {
        let (mut server, client) = duplex(capacity);
        let frames = publisher.frames.subscribe();
        let task =
            tokio::spawn(
                async move { serve_stream(&mut server, frames, VecDeque::new(), None).await },
            );
        (BufReader::new(client), task)
    }

    async fn receive(client: &mut BufReader<DuplexStream>, event: ServerEvent) {
        let mut line = String::new();
        timeout(TEST_DEADLINE, client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<ControlMessage<ServerEvent>>(&line).unwrap(),
            ControlMessage::new(event)
        );
    }

    fn assert_worktree_count_frame(frame: &[u8], count: usize) {
        let message: ControlMessage<ServerEvent> = serde_json::from_slice(frame).unwrap();
        assert_eq!(
            message,
            ControlMessage::new(ServerEvent::ActiveWorktreeCount { count })
        );
    }

    fn assert_project_frame(frame: &[u8], expected: ServerEvent) {
        let message: ControlMessage<ServerEvent> = serde_json::from_slice(frame).unwrap();
        assert_eq!(message, ControlMessage::new(expected));
    }

    #[test]
    fn active_worktree_count_deduplicates_paths_and_pushes_transitions() {
        let publisher = test_publisher();
        let (mut live, mut initial) = publisher.subscribe();
        assert_worktree_count_frame(&initial.pop_front().unwrap(), 0);
        assert_project_frame(&initial.pop_front().unwrap(), unselected_project());

        let mut expect_count = |count, changed| {
            if changed {
                assert_worktree_count_frame(&live.try_recv().unwrap(), count);
            }
            assert!(matches!(
                live.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            let (_, mut initial) = publisher.subscribe();
            assert_worktree_count_frame(&initial.pop_front().unwrap(), count);
        };

        publisher.register_ticket_workspace("a", PathBuf::from("shared"));
        expect_count(1, true);
        publisher.register_ticket_workspace("b", PathBuf::from("shared"));
        expect_count(1, false);
        publisher.register_ticket_workspace("c", PathBuf::from("distinct"));
        expect_count(2, true);

        publisher.complete_ticket("c").unwrap();
        expect_count(1, true);
        publisher.complete_ticket("a").unwrap();
        expect_count(1, false);
        publisher.complete_ticket("b").unwrap();
        expect_count(0, true);
    }

    #[test]
    fn complete_ticket_without_registered_worktree_does_not_broadcast_count() {
        let publisher = test_publisher();
        let ServerEvent::TicketUpdated { ticket } = event("stopped") else {
            unreachable!();
        };
        let id = ticket.id.clone();
        publisher.publish_current_ticket(ticket).unwrap();
        let (mut live, _) = publisher.subscribe();

        publisher.complete_ticket(&id).unwrap();
        assert!(matches!(
            live.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn failed_ticket_updates_only_its_own_snapshot() {
        let publisher = test_publisher();
        for id in ["failed", "surviving"] {
            let ServerEvent::TicketUpdated { mut ticket } = event(id) else {
                unreachable!();
            };
            ticket.id = id.into();
            ticket.lane = core_protocol::TicketLane::Working {
                activity_summary: None,
            };
            publisher.publish_current_ticket(ticket).unwrap();
        }
        publisher.fail_ticket("failed").unwrap();
        publisher.complete_ticket("failed").unwrap();
        let (_, mut frames) = publisher.subscribe();
        assert_worktree_count_frame(&frames.pop_front().unwrap(), 0);
        assert_project_frame(&frames.pop_front().unwrap(), unselected_project());
        let tickets: std::collections::HashMap<_, _> = frames
            .iter()
            .map(|frame| {
                let message: ControlMessage<ServerEvent> = serde_json::from_slice(frame).unwrap();
                let ServerEvent::TicketUpdated { ticket } = message.payload else {
                    unreachable!();
                };
                (ticket.id, ticket.lane)
            })
            .collect();
        assert!(matches!(
            tickets["failed"],
            core_protocol::TicketLane::Failed { .. }
        ));
        assert!(matches!(
            tickets["surviving"],
            core_protocol::TicketLane::Working { .. }
        ));
    }

    #[test]
    fn completed_snapshots_are_bounded_without_evicting_active() {
        let publisher = test_publisher();
        let ticket = |id: &str| match event(id) {
            ServerEvent::TicketUpdated { mut ticket } => {
                ticket.id = id.into();
                ticket
            }
            _ => unreachable!(),
        };
        publisher.publish_current_ticket(ticket("active")).unwrap();
        for n in 0..(COMPLETED_SNAPSHOT_LIMIT * 3) {
            let id = format!("done-{n}");
            publisher.publish_current_ticket(ticket(&id)).unwrap();
            publisher.complete_ticket(&id).unwrap();
        }
        let (_, mut frames) = publisher.subscribe();
        assert_worktree_count_frame(&frames.pop_front().unwrap(), 0);
        assert_project_frame(&frames.pop_front().unwrap(), unselected_project());
        let ids: Vec<_> = frames
            .iter()
            .map(|frame| {
                let message: ControlMessage<ServerEvent> = serde_json::from_slice(frame).unwrap();
                match message.payload {
                    ServerEvent::TicketUpdated { ticket } => ticket.id,
                    _ => unreachable!(),
                }
            })
            .collect();
        assert_eq!(ids.len(), COMPLETED_SNAPSHOT_LIMIT + 1);
        assert!(ids.contains(&"active".to_owned()));
        assert!(!ids.contains(&"done-0".to_owned()));
        assert!(ids.contains(&format!("done-{}", COMPLETED_SNAPSHOT_LIMIT * 3 - 1)));
    }

    #[test]
    fn retained_project_publication_is_seen_once_by_early_and_late_subscribers() {
        let publisher = test_publisher();
        let (mut early, initial) = publisher.subscribe();
        assert_project_frame(&initial[1], unselected_project());
        let event = ServerEvent::ProjectChanged {
            project: None,
            revision: 0,
            recent_projects: vec!["recent".into()],
        };
        assert_eq!(publisher.publish(event.clone()).unwrap(), 1);
        let (mut late, initial) = publisher.subscribe();
        assert_project_frame(&early.try_recv().unwrap(), event.clone());
        assert_project_frame(&initial[1], event);
        assert!(matches!(
            early.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            late.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn three_subscribers_receive_versioned_frames_then_continue_after_disconnect() {
        let publisher = test_publisher();
        let (mut a, a_task) = connect(&publisher, 256);
        let (mut b, b_task) = connect(&publisher, 256);
        let (mut c, c_task) = connect(&publisher, 256);
        let initial = event("one line\nwith an escaped newline");
        assert_eq!(publisher.publish(initial.clone()).unwrap(), 3);
        tokio::join!(
            receive(&mut a, initial.clone()),
            receive(&mut b, initial.clone()),
            receive(&mut c, initial)
        );

        drop(b);
        timeout(TEST_DEADLINE, b_task).await.unwrap().unwrap();
        let update = event("after disconnect");
        assert_eq!(publisher.publish(update.clone()).unwrap(), 2);
        tokio::join!(receive(&mut a, update.clone()), receive(&mut c, update));

        drop((a, c));
        timeout(TEST_DEADLINE, a_task).await.unwrap().unwrap();
        timeout(TEST_DEADLINE, c_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn bounded_frame_and_write_deadline_keep_another_subscriber_responsive() {
        let publisher = test_publisher();
        let (_slow, slow_task) = connect(&publisher, 1);
        let (mut fast, fast_task) = connect(&publisher, MAX_EVENT_BYTES + 1);

        let overhead = serde_json::to_vec(&ControlMessage::new(event("")))
            .unwrap()
            .len();
        let title = "x".repeat(MAX_EVENT_BYTES - overhead);
        assert_eq!(
            publisher
                .publish(event(&(title.clone() + "x")))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let full_frame = event(&title);
        assert_eq!(publisher.publish(full_frame.clone()).unwrap(), 2);
        receive(&mut fast, full_frame).await;

        timeout(TEST_DEADLINE, slow_task).await.unwrap().unwrap();
        let update = event("after write timeout");
        assert_eq!(publisher.publish(update.clone()).unwrap(), 1);
        receive(&mut fast, update).await;
        drop(fast);
        timeout(TEST_DEADLINE, fast_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn lagged_subscriber_closes_without_resuming_at_a_later_frame() {
        let publisher = test_publisher();
        let (mut client, task) = connect(&publisher, 512);
        // The current-thread runtime has yet to poll the spawned client.
        for _ in 0..=EVENT_BACKLOG {
            assert_eq!(publisher.publish(event("queued update")).unwrap(), 1);
        }
        timeout(TEST_DEADLINE, task).await.unwrap().unwrap();
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(publisher.client_count(), 0);
    }
}
