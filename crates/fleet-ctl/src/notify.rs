use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};

use core_protocol::{ClientRequest, ControlReply, HookEvent, MAX_HOOK_REASON_BYTES};
use serde::Deserialize;

use crate::ipc::{self, IpcError};

const USAGE: &str =
    "usage: fleet-ctl notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]";
const MAX_HOOK_INPUT_BYTES: u64 = 64 * 1024;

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

pub(super) fn run(args: Vec<OsString>) -> io::Result<()> {
    let mut args = args.into_iter();
    let mut ticket_id = None;
    let mut event = None;
    let mut hook_stdin = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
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
    let reply = ipc::send_request_sync(request).map_err(|err| match err {
        IpcError::InvalidEndpoint(msg) => invalid(&msg),
        IpcError::Unreachable(io_err) | IpcError::Io(io_err) => io_err,
        IpcError::Timeout => io::Error::new(
            io::ErrorKind::TimedOut,
            "daemon hook acknowledgment timed out",
        ),
        IpcError::Protocol(msg) => io::Error::new(io::ErrorKind::InvalidData, msg),
    })?;
    match reply {
        ControlReply::Ok { .. } => Ok(()),
        ControlReply::Error { code } => {
            Err(io::Error::other(format!("daemon rejected hook: {code:?}")))
        }
        ControlReply::RemoveInspection { .. }
        | ControlReply::RemoveResult { .. }
        | ControlReply::AuthSessionStarted { .. }
        | ControlReply::Harnesses { .. }
        | ControlReply::Status { .. }
        | ControlReply::Diff { .. } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected daemon reply",
        )),
    }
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

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
