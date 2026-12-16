//! Read-only subscriber for the daemon's local control stream.

use std::ffi::{OsStr, OsString};
use std::io;
use std::time::{Duration, Instant};

use core_protocol::{
    ControlMessage, MAX_CONTROL_EVENT_BYTES, PROTOCOL_VERSION, ServerEvent, TaskTicket,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::mpsc;

const RECONNECT_MIN: Duration = Duration::from_millis(100);
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const UPDATE_QUEUE_CAPACITY: usize = 64;

#[derive(Debug)]
pub(crate) enum Update {
    Connected,
    Disconnected,
    Ticket(Box<TaskTicket>),
}

/// Keep the native I/O reactor off the UI thread. Dropping the receiver
/// cancels the subscription even while the daemon is idle or unavailable.
pub(crate) fn subscribe(endpoint: OsString) -> io::Result<mpsc::Receiver<Update>> {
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
                    () = listen(&endpoint, &updates) => {},
                }
            });
        })?;
    Ok(receiver)
}

async fn listen(endpoint: &OsStr, updates: &mpsc::Sender<Update>) {
    let mut delay = RECONNECT_MIN;
    loop {
        if let Ok(stream) = connect(endpoint).await {
            let connected_at = Instant::now();
            if updates.send(Update::Connected).await.is_err() {
                return;
            }
            let mut reader = BufReader::new(stream);
            let mut frame = Vec::new();
            while let Ok(Some(event)) = read_event(&mut reader, &mut frame).await {
                // Workers may exit without changing lanes. TicketUpdated is
                // the authoritative payload for UI rows, including on replay.
                if let ServerEvent::TicketUpdated { ticket } = event
                    && updates
                        .send(Update::Ticket(Box::new(ticket)))
                        .await
                        .is_err()
                {
                    return;
                }
            }
            if updates.send(Update::Disconnected).await.is_err() {
                return;
            }
            // A stream that breaks repeatedly during startup should still
            // back off. Reset after a connection has had time to stabilize.
            if connected_at.elapsed() >= RECONNECT_MAX {
                delay = RECONNECT_MIN;
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(RECONNECT_MAX);
    }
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
async fn connect(endpoint: &OsStr) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(endpoint).await
}

#[cfg(windows)]
async fn connect(endpoint: &OsStr) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    if !endpoint.to_str().is_some_and(|endpoint| {
        endpoint
            .strip_prefix(r"\\.\pipe\")
            .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/']))
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local named pipe path",
        ));
    }
    tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)
}

#[cfg(test)]
mod tests;
