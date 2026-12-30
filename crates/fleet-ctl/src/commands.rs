use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::path::Path;

use core_protocol::{
    AuthReadiness, ClientRequest, ControlReply, CreateTicketMode, DiffFile, ProjectHarness,
    RequestError, TaskTicket, TicketDiff, TicketLane,
};
use serde::Serialize;

use crate::ipc::{self, IpcError};

const MAX_PROMPT_BYTES: usize = 8192;
const MAX_REPLY_BYTES: usize = 4096;

pub(crate) const TOP_LEVEL_USAGE: &str = "\
usage: fleet-ctl <command> [options]

commands:
  list-harnesses [--json]
  status [--ticket <ID>] [--json]
  inspect-diff --ticket <ID> [--json]
  spawn --harness <ID> --title <TITLE> [--prompt-file <PATH>] [--verify-cmd <CMD>] [--base-branch <BRANCH>] [--mode interactive|headless] [--parent-id <ID>] [--json]
  send --ticket <ID> <MESSAGE> [--json]
  merge --ticket <ID> [--json]
  abort --ticket <ID> [--json]
  notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]";

const LIST_HARNESSES_USAGE: &str = "usage: fleet-ctl list-harnesses [--json]";
const STATUS_USAGE: &str = "usage: fleet-ctl status [--ticket <ID>] [--json]";
const INSPECT_DIFF_USAGE: &str = "usage: fleet-ctl inspect-diff --ticket <ID> [--json]";
const SPAWN_USAGE: &str = "usage: fleet-ctl spawn --harness <ID> --title <TITLE> [--prompt-file <PATH>] [--verify-cmd <CMD>] [--base-branch <BRANCH>] [--mode interactive|headless] [--parent-id <ID>] [--json]";
const SEND_USAGE: &str =
    "usage: fleet-ctl send (--ticket <ID> | <ID>) (--message <MSG> | [--] <MSG>) [--json]";
const MERGE_USAGE: &str = "usage: fleet-ctl merge (--ticket <ID> | <ID>) [--json]";
const ABORT_USAGE: &str = "usage: fleet-ctl abort (--ticket <ID> | <ID>) [--json]";

#[derive(Debug)]
pub(crate) struct CliError {
    code: &'static str,
    message: String,
    json: bool,
}

impl CliError {
    pub(crate) fn invalid_args(json: bool, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_args",
            message: message.into(),
            json,
        }
    }

    pub(crate) fn emit(&self) {
        if self.json {
            #[derive(Serialize)]
            struct JsonError<'a> {
                error: &'a str,
                message: &'a str,
            }
            let payload = JsonError {
                error: self.code,
                message: &self.message,
            };
            match serde_json::to_string(&payload) {
                Ok(line) => eprintln!("{line}"),
                Err(_) => eprintln!(
                    "{{\"error\":{:?},\"message\":\"internal error\"}}",
                    self.code
                ),
            }
        } else {
            eprintln!("fleet-ctl: {}", self.message);
        }
    }

    fn from_ipc(json: bool, endpoint: &OsStr, err: IpcError) -> Self {
        let endpoint_display = endpoint.to_string_lossy();
        match err {
            IpcError::InvalidEndpoint(msg) => Self {
                code: "daemon_unreachable",
                message: format!("invalid fleet-daemon endpoint {endpoint_display}: {msg}"),
                json,
            },
            IpcError::Unreachable(io_err) => Self {
                code: "daemon_unreachable",
                message: format!("cannot connect to fleet-daemon at {endpoint_display}: {io_err}"),
                json,
            },
            IpcError::Timeout => Self {
                code: "timeout",
                message: "daemon request timed out".into(),
                json,
            },
            IpcError::Protocol(msg) => Self {
                code: "protocol_error",
                message: msg,
                json,
            },
            IpcError::Io(io_err) => Self {
                code: "protocol_error",
                message: format!("daemon IPC I/O error: {io_err}"),
                json,
            },
        }
    }

    fn from_request_error(json: bool, code: RequestError, ticket_id: Option<&str>) -> Self {
        Self::from_request_error_for(json, ActionContext::Read, code, ticket_id)
    }

    fn from_request_error_for(
        json: bool,
        context: ActionContext,
        code: RequestError,
        ticket_id: Option<&str>,
    ) -> Self {
        let (err_code, message) = match code {
            RequestError::NotFound => (
                "not_found",
                match ticket_id {
                    Some(id) => format!("ticket '{id}' not found"),
                    None => "requested resource not found".into(),
                },
            ),
            RequestError::InvalidRequest => (
                "invalid_args",
                match context {
                    ActionContext::Read => "invalid request or ticket ID".into(),
                    ActionContext::Spawn => "daemon rejected spawn parameters".into(),
                    ActionContext::Send => "daemon rejected reply for ticket".into(),
                    ActionContext::Merge => {
                        "ticket is not ready for a clean fast-forward merge".into()
                    }
                    ActionContext::Abort => "invalid abort request or ticket ID".into(),
                },
            ),
            RequestError::Busy => ("busy", "daemon is busy; retry shortly".into()),
            RequestError::UnsupportedRequest => (
                "unsupported_request",
                "daemon does not support this request in its current state".into(),
            ),
            RequestError::UnsupportedVersion => (
                "unsupported_version",
                "daemon rejected protocol version".into(),
            ),
            RequestError::SessionIo => (
                "session_io",
                match context {
                    ActionContext::Read => "daemon failed to inspect ticket diff".into(),
                    ActionContext::Spawn => "daemon failed to start ticket session".into(),
                    ActionContext::Send => "daemon failed to write reply to ticket PTY".into(),
                    ActionContext::Merge => {
                        "daemon failed while updating primary checkout during merge".into()
                    }
                    ActionContext::Abort => "daemon failed to abort ticket session".into(),
                },
            ),
            RequestError::HarnessUnavailable => (
                "harness_unavailable",
                "selected harness CLI is unavailable".into(),
            ),
            RequestError::AdmissionCleanupFailed => (
                "admission_cleanup_failed",
                "daemon failed to roll back admission resources".into(),
            ),
        };
        Self {
            code: err_code,
            message,
            json,
        }
    }
}

#[derive(Clone, Copy)]
enum ActionContext {
    Read,
    Spawn,
    Send,
    Merge,
    Abort,
}

pub(crate) fn has_json_flag(args: &[OsString]) -> bool {
    let mut positional_only = false;
    for arg in args {
        if positional_only {
            continue;
        }
        match arg.to_str() {
            Some("--") => positional_only = true,
            Some("--json") => return true,
            _ => {}
        }
    }
    false
}

pub(crate) fn run(command: &str, args: Vec<OsString>) -> Result<(), CliError> {
    let json = has_json_flag(&args);
    match command {
        "list-harnesses" => run_list_harnesses(&args, json),
        "status" => run_status(&args, json),
        "inspect-diff" => run_inspect_diff(&args, json),
        "spawn" => run_spawn(&args, json),
        "send" => run_send(&args, json),
        "merge" => run_merge(&args, json),
        "abort" => run_abort(&args, json),
        _ => Err(CliError::invalid_args(json, TOP_LEVEL_USAGE)),
    }
}

fn run_list_harnesses(args: &[OsString], json: bool) -> Result<(), CliError> {
    for arg in args {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!("{LIST_HARNESSES_USAGE}");
                return Ok(());
            }
            Some("--json") => {}
            _ => return Err(CliError::invalid_args(json, LIST_HARNESSES_USAGE)),
        }
    }

    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync(ClientRequest::ListHarnesses)
        .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Harnesses { project, harnesses } => {
            if json {
                #[derive(Serialize)]
                struct HarnessesOutput<'a> {
                    project: Option<&'a str>,
                    harnesses: &'a BTreeMap<String, ProjectHarness>,
                }
                print_json(&HarnessesOutput {
                    project: project.as_deref(),
                    harnesses: &harnesses,
                })?;
            } else {
                print!("{}", format_harnesses_human(project.as_deref(), &harnesses));
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error(json, code, None)),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn run_status(args: &[OsString], json: bool) -> Result<(), CliError> {
    let mut ticket_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--help" | "-h") => {
                println!("{STATUS_USAGE}");
                return Ok(());
            }
            Some("--json") => {
                i += 1;
            }
            Some("--ticket") => {
                if ticket_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, STATUS_USAGE));
                }
                let raw = args[i + 1].to_str().unwrap_or("");
                if raw.starts_with('-') {
                    return Err(CliError::invalid_args(json, STATUS_USAGE));
                }
                if !valid_ticket_id(raw) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(raw.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--ticket=") => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, STATUS_USAGE));
                }
                let val = &arg["--ticket=".len()..];
                if !valid_ticket_id(val) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(val.to_owned());
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, STATUS_USAGE)),
        }
    }

    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync(ClientRequest::GetStatus {
        ticket_id: ticket_id.clone(),
    })
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Status {
            project,
            active_worktree_count,
            tickets,
        } => {
            if json {
                #[derive(Serialize)]
                struct StatusOutput<'a> {
                    project: Option<&'a str>,
                    active_worktree_count: usize,
                    tickets: &'a [TaskTicket],
                }
                print_json(&StatusOutput {
                    project: project.as_deref(),
                    active_worktree_count,
                    tickets: &tickets,
                })?;
            } else {
                print!(
                    "{}",
                    format_status_human(project.as_deref(), active_worktree_count, &tickets)
                );
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error(
            json,
            code,
            ticket_id.as_deref(),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn run_inspect_diff(args: &[OsString], json: bool) -> Result<(), CliError> {
    let mut ticket_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--help" | "-h") => {
                println!("{INSPECT_DIFF_USAGE}");
                return Ok(());
            }
            Some("--json") => {
                i += 1;
            }
            Some("--ticket") => {
                if ticket_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, INSPECT_DIFF_USAGE));
                }
                let raw = args[i + 1].to_str().unwrap_or("");
                if raw.starts_with('-') {
                    return Err(CliError::invalid_args(json, INSPECT_DIFF_USAGE));
                }
                if !valid_ticket_id(raw) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(raw.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--ticket=") => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, INSPECT_DIFF_USAGE));
                }
                let val = &arg["--ticket=".len()..];
                if !valid_ticket_id(val) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(val.to_owned());
                i += 1;
            }
            Some(arg) if !arg.starts_with('-') => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, INSPECT_DIFF_USAGE));
                }
                if !valid_ticket_id(arg) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(arg.to_owned());
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, INSPECT_DIFF_USAGE)),
        }
    }

    let ticket_id = ticket_id.ok_or_else(|| CliError::invalid_args(json, INSPECT_DIFF_USAGE))?;
    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync(ClientRequest::InspectDiff {
        ticket_id: ticket_id.clone(),
    })
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Diff {
            ticket_id,
            diff,
            files,
        } => {
            if json {
                #[derive(Serialize)]
                struct DiffOutput<'a> {
                    ticket_id: &'a str,
                    diff: TicketDiff,
                    files: &'a [DiffFile],
                }
                print_json(&DiffOutput {
                    ticket_id: &ticket_id,
                    diff,
                    files: &files,
                })?;
            } else {
                print!("{}", format_diff_human(&ticket_id, diff, &files));
            }
            Ok(())
        }
        ControlReply::Error { code } => {
            Err(CliError::from_request_error(json, code, Some(&ticket_id)))
        }
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn valid_ticket_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn valid_parent_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn validate_reply_len(text: &str) -> Result<(), &'static str> {
    if text.trim().is_empty() || text.contains('\0') || text.len() > MAX_REPLY_BYTES {
        return Err("reply message must be non-empty UTF-8 <= 4096 bytes without NUL");
    }
    let mut normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !normalized.ends_with('\r') {
        normalized.push('\r');
    }
    if normalized.len() > MAX_REPLY_BYTES {
        return Err("reply message exceeds 4096 bytes after newline normalization");
    }
    Ok(())
}

fn resolve_parent_id(
    explicit: Option<String>,
    env_value: Option<OsString>,
    json: bool,
) -> Result<Option<String>, CliError> {
    if let Some(id) = explicit {
        if !valid_parent_id(&id) {
            return Err(CliError::invalid_args(json, "invalid --parent-id"));
        }
        return Ok(Some(id));
    }
    let Some(raw) = env_value else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let id = raw.into_string().map_err(|_| {
        CliError::invalid_args(json, "invalid FLEET_TICKET_ID environment variable")
    })?;
    if !valid_parent_id(&id) {
        return Err(CliError::invalid_args(
            json,
            "invalid FLEET_TICKET_ID environment variable",
        ));
    }
    Ok(Some(id))
}

fn read_prompt_file(path: &Path, json: bool) -> Result<String, CliError> {
    let meta = fs::metadata(path)
        .map_err(|err| CliError::invalid_args(json, format!("cannot read --prompt-file: {err}")))?;
    if !meta.is_file() {
        return Err(CliError::invalid_args(
            json,
            "--prompt-file must be a regular file",
        ));
    }
    let file = fs::File::open(path)
        .map_err(|err| CliError::invalid_args(json, format!("cannot open --prompt-file: {err}")))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROMPT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| CliError::invalid_args(json, format!("cannot read --prompt-file: {err}")))?;
    if bytes.len() > MAX_PROMPT_BYTES {
        return Err(CliError::invalid_args(
            json,
            "--prompt-file exceeds 8192 bytes",
        ));
    }
    let prompt = String::from_utf8(bytes)
        .map_err(|_| CliError::invalid_args(json, "--prompt-file must be valid UTF-8"))?;
    if prompt.contains('\0') {
        return Err(CliError::invalid_args(
            json,
            "--prompt-file must not contain NUL bytes",
        ));
    }
    Ok(prompt)
}

fn run_spawn(args: &[OsString], json: bool) -> Result<(), CliError> {
    let mut harness_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut prompt_file: Option<OsString> = None;
    let mut verify_cmd: Option<String> = None;
    let mut base_branch: Option<String> = None;
    let mut mode: Option<CreateTicketMode> = None;
    let mut parent_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--help" | "-h") => {
                println!("{SPAWN_USAGE}");
                return Ok(());
            }
            Some("--json") => {
                i += 1;
            }
            Some("--harness") => {
                if harness_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --harness"))?;
                if val.starts_with('-')
                    || val.trim().is_empty()
                    || val.len() > 128
                    || val.chars().any(char::is_control)
                {
                    return Err(CliError::invalid_args(json, "invalid --harness"));
                }
                harness_id = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--harness=") => {
                if harness_id.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--harness=".len()..];
                if val.trim().is_empty() || val.len() > 128 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --harness"));
                }
                harness_id = Some(val.to_owned());
                i += 1;
            }
            Some("--title") => {
                if title.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --title"))?;
                if val.trim().is_empty() || val.len() > 256 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --title"));
                }
                title = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--title=") => {
                if title.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--title=".len()..];
                if val.trim().is_empty() || val.len() > 256 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --title"));
                }
                title = Some(val.to_owned());
                i += 1;
            }
            Some("--prompt-file") => {
                if prompt_file.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                if args[i + 1].is_empty() {
                    return Err(CliError::invalid_args(json, "invalid --prompt-file"));
                }
                prompt_file = Some(args[i + 1].clone());
                i += 2;
            }
            Some(arg) if arg.starts_with("--prompt-file=") => {
                if prompt_file.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let raw = &arg["--prompt-file=".len()..];
                if raw.is_empty() {
                    return Err(CliError::invalid_args(json, "invalid --prompt-file"));
                }
                prompt_file = Some(OsString::from(raw));
                i += 1;
            }
            Some("--verify-cmd") => {
                if verify_cmd.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --verify-cmd"))?;
                if val.trim().is_empty() || val.len() > 1024 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --verify-cmd"));
                }
                verify_cmd = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--verify-cmd=") => {
                if verify_cmd.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--verify-cmd=".len()..];
                if val.trim().is_empty() || val.len() > 1024 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --verify-cmd"));
                }
                verify_cmd = Some(val.to_owned());
                i += 1;
            }
            Some("--base-branch") => {
                if base_branch.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --base-branch"))?;
                if val.starts_with('-')
                    || val.trim().is_empty()
                    || val.len() > 256
                    || val.chars().any(char::is_control)
                {
                    return Err(CliError::invalid_args(json, "invalid --base-branch"));
                }
                base_branch = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--base-branch=") => {
                if base_branch.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--base-branch=".len()..];
                if val.trim().is_empty() || val.len() > 256 || val.chars().any(char::is_control) {
                    return Err(CliError::invalid_args(json, "invalid --base-branch"));
                }
                base_branch = Some(val.to_owned());
                i += 1;
            }
            Some("--mode") => {
                if mode.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let parsed = match args[i + 1].to_str() {
                    Some("interactive") => CreateTicketMode::Interactive,
                    Some("headless") => CreateTicketMode::Headless,
                    _ => return Err(CliError::invalid_args(json, "invalid --mode")),
                };
                mode = Some(parsed);
                i += 2;
            }
            Some(arg) if arg.starts_with("--mode=") => {
                if mode.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let parsed = match &arg["--mode=".len()..] {
                    "interactive" => CreateTicketMode::Interactive,
                    "headless" => CreateTicketMode::Headless,
                    _ => return Err(CliError::invalid_args(json, "invalid --mode")),
                };
                mode = Some(parsed);
                i += 1;
            }
            Some("--parent-id") => {
                if parent_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --parent-id"))?;
                if !valid_parent_id(val) {
                    return Err(CliError::invalid_args(json, "invalid --parent-id"));
                }
                parent_id = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--parent-id=") => {
                if parent_id.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--parent-id=".len()..];
                if !valid_parent_id(val) {
                    return Err(CliError::invalid_args(json, "invalid --parent-id"));
                }
                parent_id = Some(val.to_owned());
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, SPAWN_USAGE)),
        }
    }

    let harness_id = harness_id.ok_or_else(|| CliError::invalid_args(json, SPAWN_USAGE))?;
    let title = title.ok_or_else(|| CliError::invalid_args(json, SPAWN_USAGE))?;
    let mode = mode.unwrap_or(CreateTicketMode::Interactive);
    let parent_id = resolve_parent_id(parent_id, env::var_os("FLEET_TICKET_ID"), json)?;
    let prompt = match prompt_file {
        Some(path) => read_prompt_file(Path::new(&path), json)?,
        None => String::new(),
    };
    if mode == CreateTicketMode::Headless && prompt.trim().is_empty() {
        return Err(CliError::invalid_args(
            json,
            "--mode headless requires a non-empty --prompt-file",
        ));
    }

    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync_with_timeout(
        ClientRequest::CreateTicket {
            title: title.clone(),
            harness_id: harness_id.clone(),
            base_branch: base_branch.unwrap_or_default(),
            prompt,
            mode,
            parent_id: parent_id.clone(),
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd,
        },
        ipc::LIFECYCLE_IPC_DEADLINE,
    )
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Ok {
            ticket_id: Some(ticket_id),
        } => {
            if json {
                #[derive(Serialize)]
                struct SpawnOutput<'a> {
                    ticket_id: &'a str,
                    harness_id: &'a str,
                    title: &'a str,
                    mode: CreateTicketMode,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    parent_id: Option<&'a str>,
                }
                print_json(&SpawnOutput {
                    ticket_id: &ticket_id,
                    harness_id: &harness_id,
                    title: &title,
                    mode,
                    parent_id: parent_id.as_deref(),
                })?;
            } else if let Some(parent) = parent_id.as_deref() {
                println!("Spawned ticket {ticket_id} (harness: {harness_id}, parent: {parent})");
            } else {
                println!("Spawned ticket {ticket_id} (harness: {harness_id})");
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            json,
            ActionContext::Spawn,
            code,
            None,
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn run_send(args: &[OsString], json: bool) -> Result<(), CliError> {
    let mut ticket_id: Option<String> = None;
    let mut message: Option<String> = None;
    let mut positional_only = false;
    let mut i = 0;
    while i < args.len() {
        if positional_only {
            let val = args[i]
                .to_str()
                .ok_or_else(|| CliError::invalid_args(json, "message must be valid UTF-8"))?;
            if ticket_id.is_none() {
                if !valid_ticket_id(val) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(val.to_owned());
            } else if message.is_none() {
                message = Some(val.to_owned());
            } else {
                return Err(CliError::invalid_args(json, SEND_USAGE));
            }
            i += 1;
            continue;
        }

        match args[i].to_str() {
            Some("--help" | "-h") => {
                println!("{SEND_USAGE}");
                return Ok(());
            }
            Some("--json") => {
                i += 1;
            }
            Some("--") => {
                positional_only = true;
                i += 1;
            }
            Some("--ticket") => {
                if ticket_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                let raw = args[i + 1].to_str().unwrap_or("");
                if raw.starts_with('-') {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                if !valid_ticket_id(raw) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(raw.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--ticket=") => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                let val = &arg["--ticket=".len()..];
                if !valid_ticket_id(val) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(val.to_owned());
                i += 1;
            }
            Some("--message") => {
                if message.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "message must be valid UTF-8"))?;
                message = Some(val.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--message=") => {
                if message.is_some() {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                let val = &arg["--message=".len()..];
                message = Some(val.to_owned());
                i += 1;
            }
            Some(arg) if !arg.starts_with('-') => {
                if ticket_id.is_none() {
                    if !valid_ticket_id(arg) {
                        return Err(CliError::invalid_args(json, "invalid ticket ID"));
                    }
                    ticket_id = Some(arg.to_owned());
                } else if message.is_none() {
                    message = Some(arg.to_owned());
                } else {
                    return Err(CliError::invalid_args(json, SEND_USAGE));
                }
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, SEND_USAGE)),
        }
    }

    let ticket_id = ticket_id.ok_or_else(|| CliError::invalid_args(json, SEND_USAGE))?;
    let message = message.ok_or_else(|| CliError::invalid_args(json, SEND_USAGE))?;
    if let Err(err) = validate_reply_len(&message) {
        return Err(CliError::invalid_args(json, err));
    }

    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync(ClientRequest::TriageAction {
        ticket_id: ticket_id.clone(),
        action: core_protocol::TriageAction::SendReply(message),
    })
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => {
            if json {
                #[derive(Serialize)]
                struct ActionOutput<'a> {
                    ok: bool,
                    action: &'a str,
                    ticket_id: &'a str,
                }
                print_json(&ActionOutput {
                    ok: true,
                    action: "send",
                    ticket_id: &ticket_id,
                })?;
            } else {
                println!("Sent reply to ticket {ticket_id}.");
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            json,
            ActionContext::Send,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn parse_ticket_only_args(
    args: &[OsString],
    json: bool,
    usage: &str,
) -> Result<Option<String>, CliError> {
    let mut ticket_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--help" | "-h") => {
                println!("{usage}");
                return Ok(None);
            }
            Some("--json") => {
                i += 1;
            }
            Some("--ticket") => {
                if ticket_id.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, usage));
                }
                let raw = args[i + 1].to_str().unwrap_or("");
                if raw.starts_with('-') {
                    return Err(CliError::invalid_args(json, usage));
                }
                if !valid_ticket_id(raw) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(raw.to_owned());
                i += 2;
            }
            Some(arg) if arg.starts_with("--ticket=") => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, usage));
                }
                let val = &arg["--ticket=".len()..];
                if !valid_ticket_id(val) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(val.to_owned());
                i += 1;
            }
            Some(arg) if !arg.starts_with('-') => {
                if ticket_id.is_some() {
                    return Err(CliError::invalid_args(json, usage));
                }
                if !valid_ticket_id(arg) {
                    return Err(CliError::invalid_args(json, "invalid ticket ID"));
                }
                ticket_id = Some(arg.to_owned());
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, usage)),
        }
    }
    ticket_id
        .map(Some)
        .ok_or_else(|| CliError::invalid_args(json, usage))
}

fn run_merge(args: &[OsString], json: bool) -> Result<(), CliError> {
    let Some(ticket_id) = parse_ticket_only_args(args, json, MERGE_USAGE)? else {
        return Ok(());
    };
    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync_with_timeout(
        ClientRequest::TriageAction {
            ticket_id: ticket_id.clone(),
            action: core_protocol::TriageAction::TriggerMerge,
        },
        ipc::LIFECYCLE_IPC_DEADLINE,
    )
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => {
            if json {
                #[derive(Serialize)]
                struct ActionOutput<'a> {
                    ok: bool,
                    action: &'a str,
                    ticket_id: &'a str,
                }
                print_json(&ActionOutput {
                    ok: true,
                    action: "merge",
                    ticket_id: &ticket_id,
                })?;
            } else {
                println!("Merged ticket {ticket_id}.");
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            json,
            ActionContext::Merge,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn run_abort(args: &[OsString], json: bool) -> Result<(), CliError> {
    let Some(ticket_id) = parse_ticket_only_args(args, json, ABORT_USAGE)? else {
        return Ok(());
    };
    let endpoint = ipc::endpoint();
    let reply = ipc::send_request_sync(ClientRequest::TriageAction {
        ticket_id: ticket_id.clone(),
        action: core_protocol::TriageAction::AbortTicket,
    })
    .map_err(|err| CliError::from_ipc(json, &endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => {
            if json {
                #[derive(Serialize)]
                struct ActionOutput<'a> {
                    ok: bool,
                    action: &'a str,
                    ticket_id: &'a str,
                }
                print_json(&ActionOutput {
                    ok: true,
                    action: "abort",
                    ticket_id: &ticket_id,
                })?;
            } else {
                println!("Aborted ticket {ticket_id}.");
            }
            Ok(())
        }
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            json,
            ActionContext::Abort,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json,
        }),
    }
}

fn print_json(value: &impl Serialize) -> Result<(), CliError> {
    let encoded = serde_json::to_string(value).map_err(|err| CliError {
        code: "protocol_error",
        message: err.to_string(),
        json: true,
    })?;
    println!("{encoded}");
    Ok(())
}

fn format_harnesses_human(
    project: Option<&str>,
    harnesses: &BTreeMap<String, ProjectHarness>,
) -> String {
    if project.is_none() && harnesses.is_empty() {
        return "No active project selected.\n".into();
    }
    let mut out = String::new();
    let _ = writeln!(out, "Project: {}", project.unwrap_or("(none)"));
    if harnesses.is_empty() {
        out.push_str("No harnesses configured.\n");
        return out;
    }
    let _ = writeln!(
        out,
        "{:<12} {:<16} {:<10} {:<9} AUTH",
        "ID", "BINARY", "AVAILABLE", "HEADLESS"
    );
    for (id, harness) in harnesses {
        let auth = match harness.auth_readiness {
            AuthReadiness::Ready => "ready",
            AuthReadiness::NotSignedIn => "not_signed_in",
            AuthReadiness::NotInstalled => "not_installed",
            AuthReadiness::Unknown => "unknown",
        };
        let _ = writeln!(
            out,
            "{:<12} {:<16} {:<10} {:<9} {}",
            id, harness.binary, harness.available, harness.supports_headless, auth
        );
    }
    out
}

fn format_status_human(
    project: Option<&str>,
    active_worktree_count: usize,
    tickets: &[TaskTicket],
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Project: {}  Active worktrees: {}  Tickets: {}",
        project.unwrap_or("(none)"),
        active_worktree_count,
        tickets.len()
    );
    for ticket in tickets {
        let lane = if ticket.detached {
            "detached"
        } else {
            match &ticket.lane {
                TicketLane::NeedsYou { .. } => "needs_you",
                TicketLane::InReview { .. } => "in_review",
                TicketLane::Working { .. } => "working",
                TicketLane::ReadyToMerge => "ready_to_merge",
                TicketLane::Merged => "merged",
                TicketLane::Failed { .. } => "failed",
            }
        };
        let _ = writeln!(
            out,
            "{}  {:<14} {:<10} {:<24} +{}/-{} ({} files)  {}",
            ticket.id,
            lane,
            ticket.harness_id,
            ticket.branch_name,
            ticket.diff.added,
            ticket.diff.removed,
            ticket.diff.files_changed,
            ticket.title
        );
    }
    out
}

fn format_diff_human(ticket_id: &str, diff: TicketDiff, files: &[DiffFile]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Ticket: {} (+{} / -{}, {} files)",
        ticket_id, diff.added, diff.removed, diff.files_changed
    );
    if files.is_empty() {
        out.push_str("No changed files.\n");
        return out;
    }
    for file in files {
        let _ = writeln!(out, "  +{} -{}  {}", file.added, file.removed, file.path);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_id_resolution_and_validation() {
        assert_eq!(
            resolve_parent_id(None, Some(OsString::from("T-42")), false).unwrap(),
            Some("T-42".into())
        );
        assert_eq!(
            resolve_parent_id(None, Some(OsString::from("")), false).unwrap(),
            None
        );
        assert_eq!(
            resolve_parent_id(Some("T-99".into()), Some(OsString::from("bad\n")), false).unwrap(),
            Some("T-99".into())
        );
        assert!(resolve_parent_id(None, Some(OsString::from("   ")), false).is_err());
        assert!(resolve_parent_id(None, Some(OsString::from("T-1\n")), false).is_err());
        assert!(resolve_parent_id(Some(" ".into()), None, false).is_err());
    }

    #[test]
    fn reply_validation_checks_bounds_and_control_chars() {
        assert!(validate_reply_len("hello").is_ok());
        assert!(validate_reply_len("").is_err());
        assert!(validate_reply_len("   ").is_err());
        assert!(validate_reply_len("hi\0").is_err());
        assert!(validate_reply_len(&"a".repeat(MAX_REPLY_BYTES + 1)).is_err());
        assert!(validate_reply_len(&"a".repeat(MAX_REPLY_BYTES)).is_err());
        assert!(validate_reply_len(&format!("{}\r", "a".repeat(MAX_REPLY_BYTES - 1))).is_ok());
    }
}
