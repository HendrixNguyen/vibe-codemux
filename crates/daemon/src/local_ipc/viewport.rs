//! Local AFM-4 viewport stream. To subscribe, send a nonempty UTF-8 ticket ID
//! of at most 128 bytes, without control characters, followed by LF. Keep both
//! directions open. A known ticket receives an initial snapshot
//! and then latest-only updates. Invalid or unknown subscriptions close the
//! connection. EOF or any further inbound byte ends the stream. Reconnect to switch
//! tickets. The server sends only AFM-4 frames, with no separate acknowledgment.

mod pacing;

use std::collections::{HashMap, hash_map::Entry};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use core_protocol::ViewportCodec;
use state_engine::TerminalViewport;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::{sleep_until, timeout};
use tokio_util::codec::Encoder;

use super::{Client, WRITE_DEADLINE, run_clients, transport};
use pacing::FramePacing;

const MAX_TICKET_ID_BYTES: usize = 128;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(1);

/// Appends the viewport suffix to the full native control endpoint name.
pub fn viewport_endpoint(control_endpoint: impl AsRef<OsStr>) -> OsString {
    let mut endpoint = control_endpoint.as_ref().to_os_string();
    endpoint.push(".viewport");
    endpoint
}

pub struct ViewportServer {
    listener: transport::Listener,
    registry: ViewportRegistry,
}

/// Daemon-local registrations. Tickets stay registered for the registry's
/// lifetime. Callers supply the terminal output and dimensions.
#[derive(Clone, Default)]
pub struct ViewportRegistry {
    tickets: Arc<Mutex<HashMap<String, ViewportInput>>>,
}

/// Feeds one ticket's retained terminal state in producer order.
#[derive(Clone)]
pub struct ViewportInput(Arc<Ticket>);

struct Ticket {
    state: Mutex<TicketState>,
    revision: watch::Sender<()>,
}

struct TicketState {
    terminal: TerminalViewport,
    encoded: Option<Bytes>,
}

impl ViewportServer {
    /// Binds in a Tokio runtime with I/O and time enabled, using the native
    /// AFM-9 permissions and endpoint ownership rules.
    pub fn bind(control_endpoint: impl AsRef<OsStr>) -> io::Result<Self> {
        Ok(Self {
            listener: transport::Listener::bind(&viewport_endpoint(control_endpoint))?,
            registry: ViewportRegistry::default(),
        })
    }

    pub fn registry(&self) -> ViewportRegistry {
        self.registry.clone()
    }

    /// Serves up to 32 clients. The handshake and each frame write have
    /// one-second deadlines. Shutdown cancels and joins all clients.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> io::Result<()> {
        run_clients(self.listener, shutdown, |client| {
            serve_client(client, self.registry.clone())
        })
        .await
    }
}

impl ViewportRegistry {
    pub fn register(&self, ticket_id: &str, rows: u16, cols: u16) -> io::Result<ViewportInput> {
        if !valid_ticket_id(ticket_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ticket ID",
            ));
        }

        match lock(&self.tickets)?.entry(ticket_id.to_owned()) {
            Entry::Occupied(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "ticket already has a viewport",
            )),
            Entry::Vacant(entry) => {
                let input = ViewportInput(Arc::new(Ticket {
                    state: Mutex::new(TicketState {
                        terminal: TerminalViewport::new(rows, cols)?,
                        encoded: None,
                    }),
                    revision: watch::channel(()).0,
                }));
                entry.insert(input.clone());
                Ok(input)
            }
        }
    }
}

impl ViewportInput {
    pub fn feed(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = lock(&self.0.state)?;
        state.terminal.feed(bytes);
        self.mark_changed(&mut state);
        Ok(())
    }

    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let mut state = lock(&self.0.state)?;
        state.terminal.resize(rows, cols)?;
        self.mark_changed(&mut state);
        Ok(())
    }

    fn mark_changed(&self, state: &mut TicketState) {
        state.encoded = None;
        self.0.revision.send_modify(|()| {});
    }

    fn latest_frame(&self, revision: &mut watch::Receiver<()>) -> io::Result<Bytes> {
        // Read the state and mark its notification seen under the same lock
        // used by the producer, so an update arriving during a write stays pending.
        let mut state = lock(&self.0.state)?;
        drop(revision.borrow_and_update());
        if let Some(frame) = &state.encoded {
            return Ok(frame.clone());
        }
        let mut encoded = BytesMut::new();
        ViewportCodec::default().encode(state.terminal.snapshot(), &mut encoded)?;
        let frame = encoded.freeze();
        state.encoded = Some(frame.clone());
        Ok(frame)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| io::Error::other("viewport state lock poisoned"))
}

fn valid_ticket_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_TICKET_ID_BYTES && !id.chars().any(char::is_control)
}

async fn read_ticket(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let mut id = [0u8; MAX_TICKET_ID_BYTES];
    for len in 0..=id.len() {
        let byte = reader.read_u8().await?;
        if byte == b'\n' {
            if let Ok(id) = std::str::from_utf8(&id[..len])
                && valid_ticket_id(id)
            {
                return Ok(id.to_owned());
            }
            break;
        }
        if let Some(slot) = id.get_mut(len) {
            *slot = byte;
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid viewport subscription",
    ))
}

async fn serve_client(mut client: Client, registry: ViewportRegistry) {
    let (mut reader, mut writer) = tokio::io::split(&mut client.0);
    let Ok(Ok(id)) = timeout(HANDSHAKE_DEADLINE, read_ticket(&mut reader)).await else {
        return;
    };
    let Ok(Some(ticket)) = lock(&registry.tickets).map(|tickets| tickets.get(&id).cloned()) else {
        return;
    };
    // Give EOF or additional inbound bytes priority over frame rendering.
    tokio::select! {
        biased;
        _ = reader.read_u8() => {}
        _ = send_frames(&mut writer, ticket) => {}
    }
}

async fn send_frames(
    writer: &mut (impl AsyncWrite + Unpin),
    ticket: ViewportInput,
) -> io::Result<()> {
    let mut revision = ticket.0.revision.subscribe();
    let mut pacing = FramePacing::default();
    loop {
        while let Some(deadline) = pacing.wait_until(Instant::now()) {
            sleep_until(deadline.into()).await;
        }

        let frame = ticket.latest_frame(&mut revision)?;
        timeout(WRITE_DEADLINE, writer.write_all(&frame)).await??;
        // Anchor each deadline to the completed write, including backpressure.
        pacing.sent_at(Instant::now());
        revision.changed().await.map_err(io::Error::other)?;
    }
}
