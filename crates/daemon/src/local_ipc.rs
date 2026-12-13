//! Local AFM-3 control stream. Subscribers keep their write side open and send
//! no data. Events are compact LF-terminated JSON. Tracked sessions send the
//! latest state for active tickets and the 64 most recently completed tickets
//! to new subscribers; older completed metadata is evicted from memory. Replay
//! lasts only for this daemon process. Other events are not replayed. If a request
//! handler is enabled, an inbound line switches that connection to handling one
//! command and returning a reply before closing. A previously queued event
//! may arrive before the reply; command clients identify replies by their tag.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, PROTOCOL_VERSION, RequestError, ServerEvent,
    TaskTicket,
};
#[cfg(unix)]
use interprocess::local_socket::traits::tokio::Listener as _;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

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
const MAX_REQUEST_BYTES: u64 = 32 * 1024;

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

#[derive(Default)]
struct Snapshots {
    frames: BTreeMap<String, EventFrame>,
    completed: VecDeque<String>,
}

impl IpcServer {
    /// Binds `endpoint` in a Tokio runtime with I/O and time enabled.
    /// Use [`DEFAULT_ENDPOINT`] for the production name. On Unix, use a path in
    /// a trusted directory such as a private directory or a root-owned sticky `/tmp`.
    /// An occupied endpoint is an error unless Unix recovery can prove it is
    /// a socket left by a previous instance of this service with no listener.
    pub fn bind(endpoint: impl AsRef<OsStr>) -> io::Result<Self> {
        let listener = transport::Listener::bind(endpoint.as_ref())?;
        Ok(Self {
            listener,
            publisher: EventPublisher::new(),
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
        (
            self.frames.subscribe(),
            current.frames.values().cloned().collect(),
        )
    }

    /// Store each ticket's latest state and broadcast it. The same lock
    /// during subscription prevents a gap or duplicate snapshot.
    pub fn publish_current_ticket(&self, ticket: TaskTicket) -> io::Result<()> {
        let id = ticket.id.clone();
        let frame = encode(ServerEvent::TicketUpdated { ticket })?;
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        current.completed.retain(|old| old != &id);
        current.frames.insert(id, frame.clone());
        let _ = self.frames.send(frame);
        Ok(())
    }

    pub(crate) fn fail_ticket(&self, id: &str) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(frame) = current.frames.get_mut(id) else {
            return;
        };
        let Ok(ControlMessage {
            payload: ServerEvent::TicketUpdated { mut ticket },
            ..
        }) = serde_json::from_slice(frame)
        else {
            return;
        };
        ticket.lane = core_protocol::TicketLane::Failed {
            error: "Ticket session I/O failed".into(),
        };
        if let Ok(failed) = encode(ServerEvent::TicketUpdated { ticket }) {
            *frame = failed.clone();
            let _ = self.frames.send(failed);
        }
    }

    /// Retain the last final snapshot until displaced by newer completions.
    /// Active tickets are never selected for eviction.
    pub fn complete_ticket(&self, id: &str) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !current.frames.contains_key(id) {
            return;
        }
        current.completed.retain(|old| old != id);
        current.completed.push_back(id.to_owned());
        while current.completed.len() > COMPLETED_SNAPSHOT_LIMIT {
            let oldest = current.completed.pop_front().unwrap();
            current.frames.remove(&oldest);
        }
    }

    /// Returns the number of clients subscribed at the point of publication.
    /// `Ok(0)` means there were no subscribers. An oversized event returns
    /// `InvalidData` before any bytes are published.
    pub fn publish(&self, event: ServerEvent) -> io::Result<usize> {
        Ok(self.frames.send(encode(event)?).unwrap_or(0))
    }

    /// Snapshot of the number of clients subscribed to future events.
    pub fn client_count(&self) -> usize {
        self.frames.receiver_count()
    }
}

fn encode(event: ServerEvent) -> io::Result<Arc<[u8]>> {
    let mut frame = JsonBuffer(Vec::new());
    serde_json::to_writer(&mut frame, &ControlMessage::new(event))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    frame.0.push(b'\n');
    Ok(frame.0.into())
}

type EventFrame = Arc<[u8]>;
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
        // Permit at most MAX_REQUEST_BYTES payload bytes plus the LF. One
        // payload byte was already read. A partial line is never dispatched.
        let mut line = vec![first];
        let mut bounded = reader.take(MAX_REQUEST_BYTES);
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
        // An admission may require arbitrarily slow Git/process setup. Once
        // dispatched, do not manufacture a timeout while it is still running.
        let admission = matches!(envelope.payload, ClientRequest::CreateTicket { .. });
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
                if admission {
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
    async fn admission_reply_does_not_expire_during_setup() {
        let (mut client, server) = tokio::io::duplex(512);
        let (queue, mut requests) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(server);
            let first = reader.read_u8().await.unwrap();
            command_reply(first, &mut reader, &queue).await
        });
        client.write_all(b"{\"protocol_version\":1,\"request\":\"create_ticket\",\"title\":\"x\",\"harness_id\":\"x\",\"base_branch\":\"main\",\"prompt\":\"x\"}\n").await.unwrap();
        let waiting = requests.recv().await.unwrap();
        tokio::time::sleep(REQUEST_DEADLINE + Duration::from_millis(100)).await;
        assert!(!waiting.reply.is_closed());
        waiting
            .reply
            .send(ControlReply::Ok {
                ticket_id: Some("T-1".into()),
            })
            .unwrap();
        assert_eq!(
            task.await.unwrap(),
            ControlReply::Ok {
                ticket_id: Some("T-1".into())
            }
        );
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
        publisher.fail_ticket("failed");
        publisher.complete_ticket("failed");
        let (_, frames) = publisher.subscribe();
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
            publisher.complete_ticket(&id);
        }
        let (_, frames) = publisher.subscribe();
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
