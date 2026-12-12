use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::time::Duration;

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, DEFAULT_CONTROL_ENDPOINT, HookEvent,
    MAX_CONTROL_EVENT_BYTES, MAX_HOOK_REASON_BYTES, PROTOCOL_VERSION,
};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const USAGE: &str =
    "usage: fleet-ctl notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]";
const MAX_HOOK_INPUT_BYTES: u64 = 64 * 1024;
const IPC_DEADLINE: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy)]
enum EventName {
    PreToolUse,
    Notification,
    Stop,
}

#[derive(Default, Deserialize)]
struct HookInput {
    hook_event_name: Option<String>,
    notification_type: Option<String>,
    message: Option<String>,
    tool_name: Option<String>,
}

pub(super) fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(OsStr::to_str) {
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("notify") => {}
        _ => return Err(invalid(USAGE)),
    }
    let mut ticket_id = None;
    let mut event = None;
    let mut hook_stdin = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--ticket") if ticket_id.is_none() => {
                ticket_id = Some(args.next().ok_or_else(|| invalid(USAGE))?);
            }
            Some("--event") if event.is_none() => {
                event = Some(match args.next().as_deref().and_then(OsStr::to_str) {
                    Some("PreToolUse") => EventName::PreToolUse,
                    Some("Notification") => EventName::Notification,
                    Some("Stop") => EventName::Stop,
                    _ => return Err(invalid(USAGE)),
                });
            }
            Some("--hook-stdin") if !hook_stdin => hook_stdin = true,
            _ => return Err(invalid(USAGE)),
        }
    }
    let event = event.ok_or_else(|| invalid(USAGE))?;
    let ticket_id = ticket_id
        .or_else(|| env::var_os("FLEET_TICKET_ID"))
        .and_then(|value| value.into_string().ok())
        .filter(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| invalid("provide --ticket or a valid FLEET_TICKET_ID"))?;
    let input = if hook_stdin {
        read_hook_input(io::stdin().lock())?
    } else {
        HookInput::default()
    };
    let request = ClientRequest::HookNotify {
        ticket_id,
        hook: event.into_hook(input),
    };
    let endpoint = env::var_os("FLEET_IPC_ENDPOINT")
        .unwrap_or_else(|| OsString::from(DEFAULT_CONTROL_ENDPOINT));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(IPC_DEADLINE, send(&endpoint, request))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "daemon hook acknowledgment timed out",
                )
            })?
    })
}

impl EventName {
    fn into_hook(self, input: HookInput) -> HookEvent {
        match self {
            Self::PreToolUse => HookEvent::PreToolUse,
            Self::Stop => HookEvent::Stop,
            Self::Notification => {
                let permission_reason =
                    if input.hook_event_name.as_deref() == Some("PermissionRequest") {
                        Some(
                            input
                                .tool_name
                                .as_deref()
                                .and_then(clean_reason)
                                .map(|tool| format!("Permission requested for {tool}"))
                                .and_then(|reason| clean_reason(&reason))
                                .unwrap_or_else(|| "Harness requests permission".into()),
                        )
                    } else if input.notification_type.as_deref() == Some("permission_prompt") {
                        Some(
                            input
                                .message
                                .as_deref()
                                .and_then(clean_reason)
                                .unwrap_or_else(|| "Harness requests permission".into()),
                        )
                    } else {
                        None
                    };
                HookEvent::Notification { permission_reason }
            }
        }
    }
}

fn read_hook_input(reader: impl Read) -> io::Result<HookInput> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_HOOK_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_HOOK_INPUT_BYTES {
        return Err(invalid("hook input exceeds 64 KiB"));
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("expected a hook JSON object on stdin"))
}

fn clean_reason(reason: &str) -> Option<String> {
    let reason: String = reason
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .scan(MAX_HOOK_REASON_BYTES, |remaining, character| {
            *remaining = remaining.checked_sub(character.len_utf8())?;
            Some(character)
        })
        .collect();
    (!reason.is_empty()).then_some(reason)
}

#[cfg(unix)]
async fn send(endpoint: &OsStr, request: ClientRequest) -> io::Result<()> {
    exchange(tokio::net::UnixStream::connect(endpoint).await?, request).await
}

#[cfg(windows)]
async fn send(endpoint: &OsStr, request: ClientRequest) -> io::Result<()> {
    if !endpoint.to_str().is_some_and(|path| {
        path.strip_prefix(r"\\.\pipe\")
            .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/', '\0']))
    }) {
        return Err(invalid("expected a local named pipe path"));
    }
    let pipe = tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?;
    exchange(pipe, request).await
}

async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    request: ClientRequest,
) -> io::Result<()> {
    let mut json = serde_json::to_vec(&ControlMessage::new(request))?;
    json.push(b'\n');
    stream.write_all(&json).await?;

    // A queued ticket event may precede the reply on either transport.
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        (&mut reader)
            .take(MAX_CONTROL_EVENT_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing or oversized control reply",
            ));
        }
        let frame: serde_json::Value = serde_json::from_slice(&line)?;
        if frame.get("response").is_none() {
            continue;
        }
        let reply: ControlMessage<ControlReply> = serde_json::from_value(frame)?;
        if reply.protocol_version != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported daemon protocol",
            ));
        }
        return match reply.payload {
            ControlReply::Ok => Ok(()),
            ControlReply::Error { code } => {
                Err(io::Error::other(format!("daemon rejected hook: {code:?}")))
            }
        };
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
