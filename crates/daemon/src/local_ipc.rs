//! Local, outbound-only AFM-3 event stream. Each frame is a compact UTF-8
//! `ControlMessage<ServerEvent>` JSON object followed by one LF byte. Frames
//! are delivered in publication order to clients already accepted at publish
//! time, with no replay. Clients must keep their write side open and send no data.

use std::ffi::OsStr;
use std::future::Future;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use core_protocol::{ControlMessage, ServerEvent};
#[cfg(unix)]
use interprocess::local_socket::traits::tokio::Listener as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio::task::JoinSet;

#[cfg(unix)]
#[path = "local_ipc/unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "local_ipc/windows.rs"]
mod transport;

pub use transport::DEFAULT_ENDPOINT;
pub mod viewport;

/// Maximum UTF-8 JSON payload size, excluding the trailing LF byte.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;
const EVENT_BACKLOG: usize = 32;
const MAX_CLIENTS: usize = 32;
const WRITE_DEADLINE: Duration = Duration::from_secs(1);

/// A bound listener ready to run independently of daemon startup.
pub struct IpcServer {
    listener: transport::Listener,
    publisher: EventPublisher,
}

/// Publishes events without waiting for any client's I/O.
#[derive(Clone)]
pub struct EventPublisher {
    frames: broadcast::Sender<Arc<[u8]>>,
}

impl IpcServer {
    /// Binds `endpoint` in a Tokio runtime with I/O and time enabled.
    /// Use [`DEFAULT_ENDPOINT`] for the production name. On Unix, use a path in
    /// a trusted directory such as a private directory or a root-owned sticky `/tmp`.
    /// An occupied endpoint is an error unless Unix recovery can prove it is
    /// a socket left by a previous instance of this service with no listener.
    pub fn bind(endpoint: impl AsRef<OsStr>) -> io::Result<Self> {
        let listener = transport::Listener::bind(endpoint.as_ref())?;
        let (frames, _) = broadcast::channel(EVENT_BACKLOG);
        Ok(Self {
            listener,
            publisher: EventPublisher { frames },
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
        let frames = self.publisher.frames;
        run_clients(self.listener, shutdown, |client| {
            client.serve(frames.subscribe())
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
    /// Returns the number of clients subscribed at the point of publication.
    /// `Ok(0)` means there were no subscribers. An oversized event returns
    /// `InvalidData` before any bytes are published.
    pub fn publish(&self, event: ServerEvent) -> io::Result<usize> {
        let mut frame = JsonBuffer(Vec::new());
        serde_json::to_writer(&mut frame, &ControlMessage::new(event))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        frame.0.push(b'\n');
        Ok(self.frames.send(frame.0.into()).unwrap_or(0))
    }

    /// Snapshot of the number of clients subscribed to future events.
    pub fn client_count(&self) -> usize {
        self.frames.receiver_count()
    }
}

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
    async fn serve(mut self, frames: broadcast::Receiver<Arc<[u8]>>) {
        serve_stream(&mut self.0, frames).await;
    }
}

async fn serve_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    mut frames: broadcast::Receiver<Arc<[u8]>>,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    tokio::select! {
        // EOF, an I/O error or any inbound byte ends the subscription.
        _ = reader.read_u8() => {},
        () = async {
            // A lagged receiver disconnects rather than silently skipping events.
            while let Ok(frame) = frames.recv().await {
                let result = tokio::time::timeout(WRITE_DEADLINE, writer.write_all(&frame)).await;
                if !matches!(result, Ok(Ok(()))) {
                    break;
                }
            }
        } => {},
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

    fn test_publisher() -> EventPublisher {
        let (frames, _) = broadcast::channel(EVENT_BACKLOG);
        EventPublisher { frames }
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
        let task = tokio::spawn(async move { serve_stream(&mut server, frames).await });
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
