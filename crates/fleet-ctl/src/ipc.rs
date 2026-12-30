use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::time::Duration;

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, DEFAULT_CONTROL_ENDPOINT, PROTOCOL_VERSION,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub(crate) const IPC_DEADLINE: Duration = Duration::from_millis(1500);
pub(crate) const LIFECYCLE_IPC_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const MAX_CONTROL_REPLY_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) enum IpcError {
    #[cfg_attr(not(windows), allow(dead_code))]
    InvalidEndpoint(String),
    Unreachable(io::Error),
    Timeout,
    Protocol(String),
    Io(io::Error),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint(msg) | Self::Protocol(msg) => f.write_str(msg),
            Self::Unreachable(err) | Self::Io(err) => write!(f, "{err}"),
            Self::Timeout => f.write_str("daemon request timed out"),
        }
    }
}

pub(crate) fn endpoint() -> OsString {
    env::var_os("FLEET_IPC_ENDPOINT").unwrap_or_else(|| OsString::from(DEFAULT_CONTROL_ENDPOINT))
}

pub(crate) fn send_request_sync(request: ClientRequest) -> Result<ControlReply, IpcError> {
    send_request_sync_with_timeout(request, IPC_DEADLINE)
}

pub(crate) fn build_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
}

pub(crate) async fn send_request_with_timeout(
    endpoint: &OsStr,
    request: ClientRequest,
    deadline: Duration,
) -> Result<ControlReply, IpcError> {
    tokio::time::timeout(deadline, send_request(endpoint, request))
        .await
        .map_err(|_| IpcError::Timeout)?
}

pub(crate) fn send_request_sync_with_timeout(
    request: ClientRequest,
    deadline: Duration,
) -> Result<ControlReply, IpcError> {
    let endpoint = endpoint();
    let runtime = build_runtime().map_err(IpcError::Io)?;
    runtime.block_on(send_request_with_timeout(&endpoint, request, deadline))
}

#[cfg(unix)]
pub(crate) async fn send_request(
    endpoint: &OsStr,
    request: ClientRequest,
) -> Result<ControlReply, IpcError> {
    let stream = tokio::net::UnixStream::connect(endpoint)
        .await
        .map_err(IpcError::Unreachable)?;
    exchange(stream, request).await
}

#[cfg(windows)]
pub(crate) async fn send_request(
    endpoint: &OsStr,
    request: ClientRequest,
) -> Result<ControlReply, IpcError> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;

    if !endpoint.to_str().is_some_and(|path| {
        path.strip_prefix(r"\\.\pipe\")
            .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/', '\0']))
    }) {
        return Err(IpcError::InvalidEndpoint(
            "expected a local named pipe path".into(),
        ));
    }
    let options = ClientOptions::new();
    let pipe = loop {
        match options.open(endpoint) {
            Ok(pipe) => break pipe,
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                // The listener is between instances. No request has been written.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(error) => return Err(IpcError::Unreachable(error)),
        }
    };
    exchange(pipe, request).await
}

async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    request: ClientRequest,
) -> Result<ControlReply, IpcError> {
    let mut json = serde_json::to_vec(&ControlMessage::new(request))
        .map_err(|err| IpcError::Protocol(err.to_string()))?;
    json.push(b'\n');
    if json.len() > core_protocol::MAX_CONTROL_REQUEST_BYTES + 1 {
        return Err(IpcError::Protocol(
            "control request exceeds maximum size".into(),
        ));
    }
    stream.write_all(&json).await.map_err(IpcError::Io)?;

    // A queued ticket event may precede the reply on either transport.
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        (&mut reader)
            .take(MAX_CONTROL_REPLY_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(IpcError::Io)?;
        if line.last() != Some(&b'\n') {
            return Err(IpcError::Protocol(
                "missing or oversized control reply".into(),
            ));
        }
        let frame: serde_json::Value =
            serde_json::from_slice(&line).map_err(|err| IpcError::Protocol(err.to_string()))?;
        if frame.get("response").is_none() {
            continue;
        }
        let reply: ControlMessage<ControlReply> =
            serde_json::from_value(frame).map_err(|err| IpcError::Protocol(err.to_string()))?;
        if reply.protocol_version != PROTOCOL_VERSION {
            return Err(IpcError::Protocol("unsupported daemon protocol".into()));
        }
        return Ok(reply.payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn tc_38_06_ipc_round_trip_skips_queued_events_under_30ms() {
        use std::collections::BTreeMap;
        use std::time::Instant;

        use core_protocol::{TicketDiff, TicketLane, TicketTelemetry};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("fleet.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = UnixListener::bind(&sock_path).unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..3 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut line = String::new();
                    BufReader::new(&mut stream)
                        .read_line(&mut line)
                        .await
                        .unwrap();
                    let env: ControlMessage<ClientRequest> = serde_json::from_str(&line).unwrap();
                    // Emit a leading ServerEvent frame before the ControlReply.
                    let event_frame = b"{\"protocol_version\":1,\"event\":\"active_worktree_count\",\"count\":1}\n";
                    stream.write_all(event_frame).await.unwrap();
                    let reply = match env.payload {
                        ClientRequest::ListHarnesses => ControlReply::Harnesses {
                            project: Some("/repo".into()),
                            harnesses: BTreeMap::new(),
                        },
                        ClientRequest::GetStatus { .. } => ControlReply::Status {
                            project: Some("/repo".into()),
                            active_worktree_count: 1,
                            tickets: vec![core_protocol::TaskTicket {
                                id: "T-1".into(),
                                parent_id: None,
                                title: "Test".into(),
                                harness_id: "codex".into(),
                                branch_name: "agent/t-1".into(),
                                worktree_path: None,
                                detached: false,
                                lane: TicketLane::Working {
                                    activity_summary: None,
                                },
                                diff: TicketDiff {
                                    added: 0,
                                    removed: 0,
                                    files_changed: 0,
                                },
                                telemetry: TicketTelemetry {
                                    cost_usd: 0.0,
                                    cache_hit_ratio: 0.0,
                                },
                            }],
                        },
                        ClientRequest::InspectDiff { ticket_id } => ControlReply::Diff {
                            ticket_id,
                            diff: TicketDiff {
                                added: 2,
                                removed: 1,
                                files_changed: 1,
                            },
                            files: vec![],
                        },
                        other => panic!("unexpected request: {other:?}"),
                    };
                    let mut bytes = serde_json::to_vec(&ControlMessage::new(reply)).unwrap();
                    bytes.push(b'\n');
                    stream.write_all(&bytes).await.unwrap();
                }
            });

            for request in [
                ClientRequest::ListHarnesses,
                ClientRequest::GetStatus { ticket_id: None },
                ClientRequest::InspectDiff {
                    ticket_id: "T-1".into(),
                },
            ] {
                let start = Instant::now();
                let reply = send_request(sock_path.as_os_str(), request).await.unwrap();
                let elapsed = start.elapsed();
                assert!(
                    elapsed < Duration::from_millis(30),
                    "IPC round-trip took {elapsed:?}, expected < 30ms"
                );
                assert!(!matches!(reply, ControlReply::Error { .. }));
            }
            server.await.unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn notify_retries_while_the_only_named_pipe_instance_is_occupied() {
        use core_protocol::HookEvent;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let endpoint = format!(r"\\.\pipe\fleet-ctl-afm21-{}", std::process::id());
            let mut server = ServerOptions::new()
                .max_instances(1)
                .create(&endpoint)
                .unwrap();
            let occupant = ClientOptions::new().open(&endpoint).unwrap();
            server.connect().await.unwrap();

            let request = ClientRequest::HookNotify {
                ticket_id: "T-21".into(),
                hook: HookEvent::PreToolUse,
            };
            let notify = tokio::spawn(async move {
                tokio::time::timeout(IPC_DEADLINE, send_request(OsStr::new(&endpoint), request))
                    .await
                    .unwrap()
            });
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert!(!notify.is_finished(), "notify abandoned the busy pipe");
            server.disconnect().unwrap();
            drop(occupant);
            tokio::time::timeout(IPC_DEADLINE, server.connect())
                .await
                .unwrap()
                .unwrap();
            let mut line = String::new();
            BufReader::new(&mut server)
                .read_line(&mut line)
                .await
                .unwrap();
            let envelope: ControlMessage<ClientRequest> = serde_json::from_str(&line).unwrap();
            assert_eq!(envelope.protocol_version, PROTOCOL_VERSION);
            assert!(matches!(envelope.payload, ClientRequest::HookNotify { .. }));
            server
                .write_all(b"{\"protocol_version\":1,\"response\":\"ok\"}\n")
                .await
                .unwrap();
            assert!(matches!(
                notify.await.unwrap().unwrap(),
                ControlReply::Ok { .. }
            ));
        });
    }
}
