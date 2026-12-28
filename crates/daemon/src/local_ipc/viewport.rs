//! Local AFM-4 viewport stream. To subscribe, send a nonempty UTF-8 ticket ID
//! of at most 128 bytes, without control characters, followed by LF. Keep both
//! directions open. A known ticket receives an initial snapshot
//! and then latest-only updates. Invalid or unknown subscriptions close the
//! connection. A leading capability byte opts into link metadata and is
//! acknowledged before frames. EOF or any further inbound byte ends the stream. Reconnect to switch
//! tickets. Legacy subscriptions receive only AFM-4 frames.

mod pacing;

use std::collections::{HashMap, hash_map::Entry};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use core_protocol::{VIEWPORT_LINKS_CAPABILITY, ViewportCodec};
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

/// Daemon-local registrations. The session owner must retire each registration
/// when its session ends; dropping producer handles does not unregister it.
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
    retired: watch::Sender<bool>,
}

struct TicketState {
    terminal: TerminalViewport,
    encoded: [Option<Bytes>; 2],
    retired: bool,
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
                        encoded: [None, None],
                        retired: false,
                    }),
                    revision: watch::channel(()).0,
                    retired: watch::channel(false).0,
                }));
                entry.insert(input.clone());
                Ok(input)
            }
        }
    }

    /// Retire only the registration identified by `input`. Returns false if it
    /// is absent or has been replaced. Concurrent feeds finish before retirement;
    /// existing streams are cancelled, but bytes already written cannot be recalled.
    pub fn retire(&self, ticket_id: &str, input: &ViewportInput) -> io::Result<bool> {
        let mut tickets = lock(&self.tickets)?;
        if !tickets
            .get(ticket_id)
            .is_some_and(|current| Arc::ptr_eq(&current.0, &input.0))
        {
            return Ok(false);
        }
        let mut state = lock(&input.0.state)?;
        state.retired = true;
        input.0.retired.send_replace(true);
        tickets.remove(ticket_id);
        Ok(true)
    }
}

impl ViewportInput {
    pub fn feed(&self, bytes: &[u8]) -> io::Result<()> {
        let mut state = lock(&self.0.state)?;
        ensure_active(&state)?;
        if bytes.is_empty() {
            return Ok(());
        }
        state.terminal.feed(bytes);
        self.mark_changed(&mut state);
        Ok(())
    }

    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let mut state = lock(&self.0.state)?;
        ensure_active(&state)?;
        state.terminal.resize(rows, cols)?;
        self.mark_changed(&mut state);
        Ok(())
    }

    pub fn last_nonblank_row(&self) -> io::Result<Option<String>> {
        Ok(self.last_nonblank_row_with_index()?.map(|(_, text)| text))
    }

    pub fn last_nonblank_row_with_index(&self) -> io::Result<Option<(usize, String)>> {
        let state = lock(&self.0.state)?;
        ensure_active(&state)?;
        Ok(state.terminal.last_nonblank_row_with_index())
    }

    fn mark_changed(&self, state: &mut TicketState) {
        state.encoded = [None, None];
        self.0.revision.send_modify(|()| {});
    }

    fn latest_frame(&self, revision: &mut watch::Receiver<()>, links: bool) -> io::Result<Bytes> {
        // Read the state and mark its notification seen under the same lock
        // used by the producer, so an update arriving during a write stays pending.
        let mut state = lock(&self.0.state)?;
        ensure_active(&state)?;
        drop(revision.borrow_and_update());
        let variant = usize::from(links);
        if let Some(frame) = &state.encoded[variant] {
            return Ok(frame.clone());
        }
        let mut encoded = BytesMut::new();
        let mut codec = ViewportCodec::default();
        let snapshot = state.terminal.snapshot_for_codec(&codec, links)?;
        codec.encode(snapshot, &mut encoded)?;
        let frame = encoded.freeze();
        state.encoded[variant] = Some(frame.clone());
        Ok(frame)
    }
}

fn ensure_active(state: &TicketState) -> io::Result<()> {
    if state.retired {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "viewport retired",
        ));
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| io::Error::other("viewport state lock poisoned"))
}

fn valid_ticket_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_TICKET_ID_BYTES && !id.chars().any(char::is_control)
}

async fn read_ticket(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<(String, bool)> {
    let first = reader.read_u8().await?;
    let links = first == VIEWPORT_LINKS_CAPABILITY;
    let mut id = [0u8; MAX_TICKET_ID_BYTES];
    let mut len = 0;
    let mut byte = if links {
        reader.read_u8().await?
    } else {
        first
    };
    loop {
        if byte == b'\n' {
            if let Ok(id) = std::str::from_utf8(&id[..len])
                && valid_ticket_id(id)
            {
                return Ok((id.to_owned(), links));
            }
            break;
        }
        let Some(slot) = id.get_mut(len) else { break };
        *slot = byte;
        len += 1;
        byte = reader.read_u8().await?;
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid viewport subscription",
    ))
}

async fn serve_client(mut client: Client, registry: ViewportRegistry) {
    let (mut reader, mut writer) = tokio::io::split(&mut client.0);
    let Ok(Ok((id, links))) = timeout(HANDSHAKE_DEADLINE, read_ticket(&mut reader)).await else {
        return;
    };
    if links
        && !matches!(
            timeout(WRITE_DEADLINE, writer.write_u8(VIEWPORT_LINKS_CAPABILITY)).await,
            Ok(Ok(()))
        )
    {
        return;
    }
    let Ok(Some(ticket)) = lock(&registry.tickets).map(|tickets| tickets.get(&id).cloned()) else {
        return;
    };
    // Give EOF or additional inbound bytes priority over frame rendering.
    tokio::select! {
        biased;
        _ = reader.read_u8() => {}
        _ = send_frames(&mut writer, ticket, links) => {}
    }
}

async fn send_frames(
    writer: &mut (impl AsyncWrite + Unpin),
    ticket: ViewportInput,
    links: bool,
) -> io::Result<()> {
    let mut retired = ticket.0.retired.subscribe();
    if *retired.borrow_and_update() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = retired.changed() => Ok(()),
        result = send_active_frames(writer, ticket.clone(), links) => {
            if *retired.borrow() { Ok(()) } else { result }
        }
    }
}

async fn send_active_frames(
    writer: &mut (impl AsyncWrite + Unpin),
    ticket: ViewportInput,
    links: bool,
) -> io::Result<()> {
    let mut revision = ticket.0.revision.subscribe();
    let mut pacing = FramePacing::default();
    loop {
        while let Some(deadline) = pacing.wait_until(Instant::now()) {
            sleep_until(deadline.into()).await;
        }

        let frame = ticket.latest_frame(&mut revision, links)?;
        timeout(WRITE_DEADLINE, writer.write_all(&frame)).await??;
        // Anchor each deadline to the completed write, including backpressure.
        pacing.sent_at(Instant::now());
        revision.changed().await.map_err(io::Error::other)?;
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;

    #[test]
    fn ordinary_production_frame_has_legacy_bytes_for_both_subscriptions() {
        let input = ViewportRegistry::default()
            .register("ticket", 1, 2)
            .unwrap();
        let mut revision = input.0.revision.subscribe();
        input.feed(b"A").unwrap();
        for links in [false, true] {
            let frame = input.latest_frame(&mut revision, links).unwrap();
            let legacy = [
                0, 0, 0, 19, // AFM-4 prefix
                0, 1, 0, 0, 0, 1, // cursor and row count
                0, 1, 212, 212, 216, 5, 5, 7, 0, 0, 2, b'A', b' ',
            ];
            assert_eq!(&frame[..], legacy);
        }

        input.feed(b"\r\x1b[4m\x1b[?25lA").unwrap();
        for links in [false, true] {
            let frame = input.latest_frame(&mut revision, links).unwrap();
            // The previous decoder accepts only the hidden-cursor header bit
            // and the original style bits in underline-capable frames.
            let legacy_extended = [
                128, 0, 0, 29, 0, 1, 0, 0, 0, 1, 1, 0, 2, 212, 212, 216, 5, 5, 7, 4, 0, 1, b'A',
                212, 212, 216, 5, 5, 7, 0, 0, 1, b' ',
            ];
            assert_eq!(&frame[..], legacy_extended);
        }
    }

    #[tokio::test]
    async fn retire_is_identity_checked_and_disconnects_old_stream() {
        let registry = ViewportRegistry::default();
        let old = registry.register("ticket", 2, 20).unwrap();
        old.feed(b"old").unwrap();
        let weak = Arc::downgrade(&old.0);
        let (mut reader, mut writer) = tokio::io::duplex(4096);
        let task = tokio::spawn({
            let old = old.clone();
            async move { send_frames(&mut writer, old, false).await }
        });
        let mut initial = [0; 16];
        reader.read_exact(&mut initial).await.unwrap();
        assert!(registry.retire("ticket", &old).unwrap());
        let new = registry.register("ticket", 2, 20).unwrap();
        assert!(!registry.retire("ticket", &old).unwrap());
        assert!(old.feed(b"stale").is_err());
        assert!(old.resize(3, 3).is_err());
        new.feed(b"new").unwrap();
        let mut revision = new.0.revision.subscribe();
        let frame = new.latest_frame(&mut revision, false).unwrap();
        assert!(!frame.windows(3).any(|w| w == b"old"));
        assert!(!frame.windows(5).any(|w| w == b"stale"));
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(old);
        assert!(weak.upgrade().is_none());
        assert!(registry.retire("ticket", &new).unwrap());
    }

    #[tokio::test]
    async fn non_reading_writer_times_out() {
        let registry = ViewportRegistry::default();
        let input = registry.register("ticket", 24, 80).unwrap();
        let (_reader, mut writer) = tokio::io::duplex(1);
        let result = timeout(
            WRITE_DEADLINE + Duration::from_secs(2),
            send_frames(&mut writer, input, false),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
