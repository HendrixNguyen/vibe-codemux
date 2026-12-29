//! Encodes terminal keys and delivers ordered input to one daemon ticket.

use std::{
    ffi::OsString,
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use core_protocol::{
    ClientRequest, ControlReply, KeyChord, KeyChordKey, KeyChordModifiers, RequestError,
};
use dioxus::prelude::*;
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::control_command::{CommandError, send_command};
use crate::worker_cleanup::join_worker_bounded;

/// Maximum raw bytes in one daemon PTY input request.
pub const MAX_PTY_INPUT_BYTES: usize = 4_096;
pub const DEFAULT_QUEUE_CAPACITY: usize = 64;
/// Deadline for each stage of a command (connect, then write and reply).
pub const DEFAULT_INPUT_TIMEOUT: Duration = Duration::from_secs(3);

const LOCKS: Modifiers = Modifiers::CAPS_LOCK
    .union(Modifiers::NUM_LOCK)
    .union(Modifiers::SCROLL_LOCK);
const OS_MODIFIERS: Modifiers = Modifiers::META
    .union(Modifiers::SUPER)
    .union(Modifiers::HYPER);
const INPUT_MODIFIERS: Modifiers = Modifiers::SHIFT
    .union(Modifiers::ALT)
    .union(Modifiers::CONTROL)
    .union(Modifiers::ALT_GRAPH);
const CTRL_ALT: Modifiers = Modifiers::CONTROL.union(Modifiers::ALT);

/// Normalizes pasted line endings and splits at UTF-8 character boundaries.
pub fn normalize_and_chunk_paste(text: &str, max_chunk_bytes: usize) -> Vec<Vec<u8>> {
    if text.is_empty() || max_chunk_bytes == 0 {
        return Vec::new();
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            chars.next_if_eq(&'\n');
        }
        normalized.push(if ch == '\n' { '\r' } else { ch });
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < normalized.len() {
        let limit = start.saturating_add(max_chunk_bytes).min(normalized.len());
        let mut end = normalized.floor_char_boundary(limit);
        if end == start {
            // A synthetic limit can be smaller than the next scalar.
            end = normalized.ceil_char_boundary(limit);
        }
        chunks.push(normalized.as_bytes()[start..end].to_vec());
        start = end;
    }
    chunks
}

/// Matches a configured chord against the logical key and exact modifiers.
pub fn matches_key_chord(chord: &KeyChord, key: &Key, modifiers: Modifiers) -> bool {
    let supported =
        Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT | Modifiers::META | Modifiers::SUPER;
    if !supported.contains(modifiers.difference(LOCKS)) {
        return false;
    }
    let actual = KeyChordModifiers {
        ctrl: modifiers.ctrl(),
        shift: modifiers.shift(),
        alt: modifiers.alt(),
        meta: modifiers.intersects(Modifiers::META | Modifiers::SUPER),
    };
    if chord.modifiers != actual {
        return false;
    }
    use KeyChordKey::*;
    match (chord.key, key) {
        (Char(expected), Key::Character(text)) => {
            let mut chars = text.chars();
            chars
                .next()
                .is_some_and(|ch| ch.to_ascii_lowercase() == expected)
                && chars.next().is_none()
        }
        (Space, Key::Character(text)) => text == " " || text == "Space",
        (Backslash, Key::Character(text)) => text == "\\",
        (Insert, Key::Insert)
        | (Enter, Key::Enter)
        | (Tab, Key::Tab)
        | (Escape, Key::Escape)
        | (Backspace, Key::Backspace)
        | (Delete, Key::Delete)
        | (Home, Key::Home)
        | (End, Key::End)
        | (PageUp, Key::PageUp)
        | (PageDown, Key::PageDown)
        | (ArrowUp, Key::ArrowUp)
        | (ArrowDown, Key::ArrowDown)
        | (ArrowLeft, Key::ArrowLeft)
        | (ArrowRight, Key::ArrowRight) => true,
        _ => false,
    }
}

/// Identifies the reserved passthrough exit chords. The caller owns composition handling.
pub fn is_passthrough_exit(key: &Key, modifiers: Modifiers) -> bool {
    modifiers.difference(LOCKS) == Modifiers::CONTROL
        && matches!(key, Key::Character(text) if text == "\\" || text == " ")
}

/// Encodes a logical keyboard key using normal CSI cursor sequences.
pub fn encode_key(key: &Key, modifiers: Modifiers, is_composing: bool) -> Option<Vec<u8>> {
    if is_composing || modifiers.intersects(OS_MODIFIERS) {
        return None;
    }
    let modifiers = modifiers.difference(LOCKS);
    if !INPUT_MODIFIERS.contains(modifiers) {
        return None;
    }

    // Resolve supported keys before applying the modifier policy.
    let named: &[u8] = match key {
        Key::Character(_) => &[],
        Key::Enter => b"\r",
        Key::Backspace => b"\x7f",
        Key::Tab => b"\t",
        Key::Escape => b"\x1b",
        Key::ArrowUp => b"\x1b[A",
        Key::ArrowDown => b"\x1b[B",
        Key::ArrowRight => b"\x1b[C",
        Key::ArrowLeft => b"\x1b[D",
        Key::Home => b"\x1b[H",
        Key::End => b"\x1b[F",
        Key::Insert => b"\x1b[2~",
        Key::Delete => b"\x1b[3~",
        Key::PageUp => b"\x1b[5~",
        Key::PageDown => b"\x1b[6~",
        _ => return None,
    };
    if is_passthrough_exit(key, modifiers) {
        return None;
    }

    let text = match key {
        Key::Character(text) if !text.is_empty() && !text.chars().any(char::is_control) => {
            Some(text.as_bytes())
        }
        Key::Character(_) => return None,
        _ => None,
    };
    if modifiers.contains(Modifiers::ALT_GRAPH) {
        return text.map(<[u8]>::to_vec);
    }
    if modifiers.contains(CTRL_ALT) {
        return None;
    }
    if let Some(bytes) = text {
        if modifiers.ctrl() {
            return match bytes {
                [letter] if letter.is_ascii_alphabetic() => {
                    Some(vec![letter.to_ascii_uppercase() & 0x1f])
                }
                _ => None,
            };
        }
        let mut result = Vec::with_capacity(bytes.len() + usize::from(modifiers.alt()));
        if modifiers.alt() {
            result.push(0x1b);
        }
        result.extend_from_slice(bytes);
        return Some(result);
    }

    if modifiers.is_empty() {
        return Some(named.to_vec());
    }
    if modifiers == Modifiers::SHIFT && matches!(key, Key::Tab) {
        return Some(b"\x1b[Z".to_vec());
    }
    if let [0x1b, b'[', direction @ b'A'..=b'D'] = named {
        let parameter = b'1'
            + u8::from(modifiers.shift())
            + 2 * u8::from(modifiers.alt())
            + 4 * u8::from(modifiers.ctrl());
        return Some(vec![0x1b, b'[', b'1', b';', parameter, *direction]);
    }
    None
}

/// Encodes a Dioxus keyboard event without changing its propagation or default action.
pub fn encode_keyboard_event(event: &KeyboardEvent) -> Option<Vec<u8>> {
    encode_key(&event.key(), event.modifiers(), event.is_composing())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtyInputConfig {
    pub queue_capacity: usize,
    pub timeout: Duration,
}

impl Default for PtyInputConfig {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            timeout: DEFAULT_INPUT_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtyInputError {
    InvalidInput,
    QueueFull,
    Closed,
    ConnectFailed,
    ReplyLost,
    Rejected(RequestError),
    Cancelled,
}

impl fmt::Display for PtyInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput => f.write_str("Invalid PTY input or dispatcher configuration"),
            Self::QueueFull => f.write_str("PTY input queue is full"),
            Self::Closed => f.write_str("PTY input dispatcher is closed"),
            Self::ConnectFailed => {
                f.write_str("Could not initialize PTY input or connect to the daemon")
            }
            Self::ReplyLost => f.write_str("PTY input delivery could not be confirmed"),
            Self::Rejected(code) => write!(f, "Daemon rejected PTY input ({code:?})"),
            Self::Cancelled => f.write_str("PTY input delivery was cancelled"),
        }
    }
}

impl std::error::Error for PtyInputError {}

impl PtyInputError {
    fn is_recoverable(self) -> bool {
        match self {
            Self::Rejected(RequestError::InvalidRequest | RequestError::Busy) => true,
            Self::Rejected(
                RequestError::NotFound
                | RequestError::SessionIo
                | RequestError::UnsupportedVersion
                | RequestError::UnsupportedRequest
                | RequestError::HarnessUnavailable
                | RequestError::AdmissionCleanupFailed,
            )
            | Self::InvalidInput
            | Self::QueueFull
            | Self::Closed
            | Self::ConnectFailed
            | Self::ReplyLost
            | Self::Cancelled => false,
        }
    }

    fn status_code(self) -> u8 {
        match self {
            Self::InvalidInput => 1,
            Self::QueueFull => 2,
            Self::Closed => 3,
            Self::ConnectFailed => 4,
            Self::ReplyLost => 5,
            Self::Cancelled => 6,
            Self::Rejected(RequestError::InvalidRequest) => 7,
            Self::Rejected(RequestError::Busy) => 8,
            Self::Rejected(RequestError::NotFound) => 9,
            Self::Rejected(RequestError::SessionIo) => 10,
            Self::Rejected(RequestError::UnsupportedVersion) => 11,
            Self::Rejected(RequestError::UnsupportedRequest) => 12,
            Self::Rejected(RequestError::HarnessUnavailable) => 13,
            Self::Rejected(RequestError::AdmissionCleanupFailed) => 14,
        }
    }

    fn from_status_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => return None,
            1 => Self::InvalidInput,
            2 => Self::QueueFull,
            3 => Self::Closed,
            4 => Self::ConnectFailed,
            5 => Self::ReplyLost,
            6 => Self::Cancelled,
            7 => Self::Rejected(RequestError::InvalidRequest),
            8 => Self::Rejected(RequestError::Busy),
            9 => Self::Rejected(RequestError::NotFound),
            10 => Self::Rejected(RequestError::SessionIo),
            11 => Self::Rejected(RequestError::UnsupportedVersion),
            12 => Self::Rejected(RequestError::UnsupportedRequest),
            13 => Self::Rejected(RequestError::HarnessUnavailable),
            14 => Self::Rejected(RequestError::AdmissionCleanupFailed),
            _ => unreachable!("invalid PTY input status"),
        })
    }
}

fn interpret_input_reply(result: Result<ControlReply, CommandError>) -> Result<(), PtyInputError> {
    match result {
        Ok(ControlReply::Ok { ticket_id: None }) => Ok(()),
        Ok(ControlReply::Error { code }) => Err(PtyInputError::Rejected(code)),
        Ok(
            ControlReply::Ok { .. }
            | ControlReply::RemoveInspection { .. }
            | ControlReply::RemoveResult { .. }
            | ControlReply::AuthSessionStarted { .. }
            | ControlReply::Harnesses { .. }
            | ControlReply::Status { .. }
            | ControlReply::Diff { .. },
        )
        | Err(CommandError::ReplyLost) => Err(PtyInputError::ReplyLost),
        Err(CommandError::InvalidRequest) => Err(PtyInputError::InvalidInput),
        Err(CommandError::ConnectFailed) => Err(PtyInputError::ConnectFailed),
    }
}

type InputResult = Result<(), PtyInputError>;
type Completion = oneshot::Sender<InputResult>;

enum Work {
    Bytes(Vec<u8>),
    Flush(Completion),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PtyTargetKind {
    #[default]
    Ticket,
    AuthSession,
}

/// Owns the FIFO input worker for an immutable endpoint and stream.
pub struct PtyInputDispatcher {
    queue: Option<mpsc::Sender<Work>>,
    cancel: Option<oneshot::Sender<()>>,
    status: Arc<AtomicU8>,
    completion: Option<oneshot::Receiver<InputResult>>,
    worker: Option<JoinHandle<()>>,
}

impl PtyInputDispatcher {
    pub fn new(endpoint: OsString, ticket_id: String) -> Result<Self, PtyInputError> {
        Self::with_config(endpoint, ticket_id, PtyInputConfig::default())
    }

    pub fn with_config(
        endpoint: OsString,
        ticket_id: String,
        config: PtyInputConfig,
    ) -> Result<Self, PtyInputError> {
        Self::for_target(endpoint, ticket_id, config, PtyTargetKind::Ticket)
    }

    pub fn for_auth_session(
        endpoint: OsString,
        session_id: String,
        config: PtyInputConfig,
    ) -> Result<Self, PtyInputError> {
        Self::for_target(endpoint, session_id, config, PtyTargetKind::AuthSession)
    }

    fn for_target(
        endpoint: OsString,
        stream_id: String,
        config: PtyInputConfig,
        target_kind: PtyTargetKind,
    ) -> Result<Self, PtyInputError> {
        if !(1..=Semaphore::MAX_PERMITS).contains(&config.queue_capacity)
            || config.timeout.is_zero()
            || endpoint.is_empty()
            || stream_id.is_empty()
        {
            return Err(PtyInputError::InvalidInput);
        }

        // Start the thread before building the runtime so a spawn failure cannot
        // drop a Tokio runtime on an async UI caller.
        let (start, startup) = std::sync::mpsc::channel::<tokio::runtime::Runtime>();
        let (queue, rx) = mpsc::channel(config.queue_capacity);
        let (cancel, cancelled) = oneshot::channel();
        let (completed, completion) = oneshot::channel();
        let status = Arc::new(AtomicU8::new(0));
        let worker_status = Arc::clone(&status);
        let worker = thread::Builder::new()
            .name("fleet-ui-pty-input".into())
            .spawn(move || {
                let Ok(runtime) = startup.recv() else {
                    return;
                };
                let result = runtime.block_on(run_worker(
                    endpoint,
                    stream_id,
                    target_kind,
                    config.timeout,
                    rx,
                    cancelled,
                    &worker_status,
                ));
                drop(runtime);
                let _ = completed.send(result);
            })
            .map_err(|_| PtyInputError::ConnectFailed)?;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build();
        match runtime {
            Ok(runtime) => {
                if let Err(error) = start.send(runtime) {
                    error.0.shutdown_background();
                    let _ = worker.join();
                    return Err(PtyInputError::ConnectFailed);
                }
            }
            Err(_) => {
                drop(start);
                let _ = worker.join();
                return Err(PtyInputError::ConnectFailed);
            }
        }

        Ok(Self {
            queue: Some(queue),
            cancel: Some(cancel),
            status,
            completion: Some(completion),
            worker: Some(worker),
        })
    }

    /// Attempts admission without blocking. Use [Self::flush] to confirm delivery.
    pub fn try_enqueue(&self, bytes: Vec<u8>) -> InputResult {
        if !(1..=MAX_PTY_INPUT_BYTES).contains(&bytes.len()) {
            return Err(PtyInputError::InvalidInput);
        }
        if Self::terminal_error(&self.status).is_some() {
            return Err(PtyInputError::Closed);
        }
        self.queue()
            .try_send(Work::Bytes(bytes))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => PtyInputError::QueueFull,
                mpsc::error::TrySendError::Closed(_) => PtyInputError::Closed,
            })
    }

    /// Reads the latest worker error without clearing it.
    pub fn last_error(&self) -> Option<PtyInputError> {
        PtyInputError::from_status_code(self.status.load(Ordering::Acquire))
    }

    /// Waits for preceding accepted input and reports its first unreported error.
    pub async fn flush(&self) -> InputResult {
        self.flush_future().await
    }

    /// Owns only the queue and status handles so the UI can still cancel the dispatcher.
    pub(crate) fn flush_future(&self) -> impl Future<Output = InputResult> + 'static {
        let queue = self.queue().clone();
        let status = Arc::clone(&self.status);
        async move {
            if let Some(error) = Self::terminal_error(&status) {
                return Err(error);
            }
            let (reply, received) = oneshot::channel();
            if queue.send(Work::Flush(reply)).await.is_ok()
                && let Ok(result) = received.await
            {
                return result;
            }
            Err(Self::terminal_error(&status).unwrap_or(PtyInputError::Closed))
        }
    }

    /// Drains accepted input and joins the worker. Dropping this future cancels delivery.
    pub async fn shutdown(mut self) -> InputResult {
        drop(self.queue.take());
        let result = self
            .completion
            .take()
            .expect("dispatcher owns its completion receiver")
            .await
            .unwrap_or(Err(PtyInputError::Closed));
        let worker = self.worker.take().expect("dispatcher owns its worker");
        self.cancel.take();
        worker.join().map_err(|_| PtyInputError::Closed)?;
        result
    }

    fn queue(&self) -> &mpsc::Sender<Work> {
        self.queue.as_ref().expect("dispatcher owns its queue")
    }

    fn terminal_error(status: &AtomicU8) -> Option<PtyInputError> {
        PtyInputError::from_status_code(status.load(Ordering::Acquire))
            .filter(|error| !error.is_recoverable())
    }
}

impl Drop for PtyInputDispatcher {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        drop(self.queue.take());
        if let Some(worker) = self.worker.take() {
            join_worker_bounded(worker, "fleet-ui-pty-input-cleanup");
        }
    }
}

fn is_cancelled(cancel: &mut oneshot::Receiver<()>) -> bool {
    !matches!(cancel.try_recv(), Err(oneshot::error::TryRecvError::Empty))
}

async fn run_worker(
    endpoint: OsString,
    stream_id: String,
    target_kind: PtyTargetKind,
    timeout: Duration,
    mut rx: mpsc::Receiver<Work>,
    mut cancel: oneshot::Receiver<()>,
    status: &AtomicU8,
) -> InputResult {
    let mut pending: Option<Vec<u8>> = None;
    let mut barrier = None;
    let mut unreported = None;

    let failure = 'worker: loop {
        if is_cancelled(&mut cancel) {
            break PtyInputError::Cancelled;
        }
        let item = if let Some(reply) = barrier.take() {
            Some(Work::Flush(reply))
        } else if let Some(bytes) = pending.take() {
            Some(Work::Bytes(bytes))
        } else {
            tokio::select! {
                biased;
                _ = &mut cancel => break PtyInputError::Cancelled,
                item = rx.recv() => item,
            }
        };
        let mut batch = match item {
            Some(Work::Bytes(bytes)) => bytes,
            Some(Work::Flush(reply)) => {
                if reply.send(unreported.map_or(Ok(()), Err)).is_ok() {
                    unreported = None;
                }
                continue;
            }
            None => return unreported.map_or(Ok(()), Err),
        };

        while batch.len() < MAX_PTY_INPUT_BYTES {
            if is_cancelled(&mut cancel) {
                break 'worker PtyInputError::Cancelled;
            }
            match rx.try_recv() {
                Ok(Work::Bytes(next)) if next.len() <= MAX_PTY_INPUT_BYTES - batch.len() => {
                    batch.extend_from_slice(&next);
                }
                Ok(Work::Bytes(next)) => {
                    pending = Some(next);
                    break;
                }
                Ok(Work::Flush(reply)) => {
                    barrier = Some(reply);
                    break;
                }
                Err(_) => break,
            }
        }

        let request = match target_kind {
            PtyTargetKind::Ticket => ClientRequest::PtyInputBytes {
                ticket_id: stream_id.clone(),
                raw_bytes: batch,
            },
            PtyTargetKind::AuthSession => ClientRequest::AuthPtyInputBytes {
                session_id: stream_id.clone(),
                raw_bytes: batch,
            },
        };
        let result = tokio::select! {
            biased;
            _ = &mut cancel => break PtyInputError::Cancelled,
            result = send_command(&endpoint, request, timeout) => interpret_input_reply(result),
        };
        if let Err(error) = result {
            if !error.is_recoverable() {
                break error;
            }
            status.store(error.status_code(), Ordering::Release);
            unreported.get_or_insert(error);
        }
    };

    // Publish the original cause before closing admission or releasing any barrier.
    status.store(failure.status_code(), Ordering::Release);
    rx.close();
    if let Some(reply) = barrier {
        let _ = reply.send(Err(failure));
    }
    while let Ok(item) = rx.try_recv() {
        if let Work::Flush(reply) = item {
            let _ = reply.send(Err(failure));
        }
    }
    Err(failure)
}
