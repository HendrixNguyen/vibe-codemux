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
  spawn --harness <ID> --title <TITLE> [--prompt-file <PATH>] [--verify-cmd <CMD>] [--base-branch <BRANCH>] [--mode interactive|headless] [--parent-id <ID>] [--goldfish-review] [--max-retries <N>] [--json]
  send --ticket <ID> <MESSAGE> [--json]
  merge --ticket <ID> [--json]
  abort --ticket <ID> [--json]
  mcp-stdio
  notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]";

const LIST_HARNESSES_USAGE: &str = "usage: fleet-ctl list-harnesses [--json]";
const STATUS_USAGE: &str = "usage: fleet-ctl status [--ticket <ID>] [--json]";
const INSPECT_DIFF_USAGE: &str = "usage: fleet-ctl inspect-diff --ticket <ID> [--json]";
const SPAWN_USAGE: &str = "usage: fleet-ctl spawn --harness <ID> --title <TITLE> [--prompt-file <PATH>] [--verify-cmd <CMD>] [--base-branch <BRANCH>] [--mode interactive|headless] [--parent-id <ID>] [--goldfish-review] [--max-retries <N>] [--json]";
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

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    pub(crate) fn with_json(mut self, json: bool) -> Self {
        self.json = json;
        self
    }

    pub(crate) fn to_error_payload(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.code,
            "message": self.message,
        })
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

#[derive(Debug, Serialize)]
pub(crate) struct HarnessesOutput {
    pub(crate) project: Option<String>,
    pub(crate) harnesses: BTreeMap<String, ProjectHarness>,
}

#[derive(Debug, Serialize)]
pub(crate) struct StatusOutput {
    pub(crate) project: Option<String>,
    pub(crate) active_worktree_count: usize,
    pub(crate) tickets: Vec<TaskTicket>,
}

#[derive(Debug, Serialize)]
pub(crate) struct DiffOutput {
    pub(crate) ticket_id: String,
    pub(crate) diff: TicketDiff,
    pub(crate) files: Vec<DiffFile>,
}

#[derive(Debug)]
pub(crate) struct SpawnRequest {
    pub(crate) harness_id: String,
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) verify_cmd: Option<String>,
    pub(crate) base_branch: Option<String>,
    pub(crate) mode: CreateTicketMode,
    pub(crate) parent_id: Option<String>,
    pub(crate) goldfish_review: bool,
    pub(crate) max_retries: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SpawnOutput {
    pub(crate) ticket_id: String,
    pub(crate) harness_id: String,
    pub(crate) title: String,
    pub(crate) mode: CreateTicketMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) goldfish_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_retries: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ActionOutput {
    pub(crate) ok: bool,
    pub(crate) action: &'static str,
    pub(crate) ticket_id: String,
}

fn build_cli_runtime(json: bool) -> Result<(OsString, tokio::runtime::Runtime), CliError> {
    let endpoint = ipc::endpoint();
    let runtime = ipc::build_runtime()
        .map_err(|err| CliError::from_ipc(json, &endpoint, IpcError::Io(err)))?;
    Ok((endpoint, runtime))
}

pub(crate) async fn exec_list_harnesses(endpoint: &OsStr) -> Result<HarnessesOutput, CliError> {
    let reply =
        ipc::send_request_with_timeout(endpoint, ClientRequest::ListHarnesses, ipc::IPC_DEADLINE)
            .await
            .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Harnesses { project, harnesses } => {
            Ok(HarnessesOutput { project, harnesses })
        }
        ControlReply::Error { code } => Err(CliError::from_request_error(false, code, None)),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_status(
    endpoint: &OsStr,
    ticket_id: Option<String>,
) -> Result<StatusOutput, CliError> {
    if let Some(ref id) = ticket_id
        && !valid_ticket_id(id)
    {
        return Err(CliError::invalid_args(false, "invalid ticket ID"));
    }
    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::GetStatus {
            ticket_id: ticket_id.clone(),
        },
        ipc::IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Status {
            project,
            active_worktree_count,
            tickets,
        } => Ok(StatusOutput {
            project,
            active_worktree_count,
            tickets,
        }),
        ControlReply::Error { code } => Err(CliError::from_request_error(
            false,
            code,
            ticket_id.as_deref(),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_inspect_diff(
    endpoint: &OsStr,
    ticket_id: String,
) -> Result<DiffOutput, CliError> {
    if !valid_ticket_id(&ticket_id) {
        return Err(CliError::invalid_args(false, "invalid ticket ID"));
    }
    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::InspectDiff {
            ticket_id: ticket_id.clone(),
        },
        ipc::IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Diff {
            ticket_id,
            diff,
            files,
        } => Ok(DiffOutput {
            ticket_id,
            diff,
            files,
        }),
        ControlReply::Error { code } => {
            Err(CliError::from_request_error(false, code, Some(&ticket_id)))
        }
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_spawn(
    endpoint: &OsStr,
    req: SpawnRequest,
    env_ticket_id: Option<OsString>,
) -> Result<SpawnOutput, CliError> {
    if !valid_harness_id(&req.harness_id) {
        return Err(CliError::invalid_args(false, "invalid harness ID"));
    }
    if !valid_title(&req.title) {
        return Err(CliError::invalid_args(false, "invalid title"));
    }
    if let Some(ref cmd) = req.verify_cmd
        && !valid_verify_cmd(cmd)
    {
        return Err(CliError::invalid_args(false, "invalid verify_cmd"));
    }
    if let Some(ref branch) = req.base_branch
        && !valid_base_branch(branch)
    {
        return Err(CliError::invalid_args(false, "invalid base_branch"));
    }
    if let Err(msg) = validate_prompt(&req.prompt) {
        return Err(CliError::invalid_args(false, msg));
    }
    if req.mode == CreateTicketMode::Headless && req.prompt.trim().is_empty() {
        return Err(CliError::invalid_args(
            false,
            "headless mode requires a non-empty prompt",
        ));
    }
    let parent_id = resolve_parent_id(req.parent_id, env_ticket_id, false)?;

    if req.max_retries.is_some_and(|v| v > u32::from(u8::MAX)) {
        return Err(CliError::invalid_args(false, "invalid --max-retries"));
    }

    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::CreateTicket {
            title: req.title.clone(),
            harness_id: req.harness_id.clone(),
            base_branch: req.base_branch.unwrap_or_default(),
            prompt: req.prompt,
            mode: req.mode,
            parent_id: parent_id.clone(),
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: req.verify_cmd,
            goldfish_review: req.goldfish_review,
            max_retries: req.max_retries,
        },
        ipc::LIFECYCLE_IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Ok {
            ticket_id: Some(ticket_id),
        } => Ok(SpawnOutput {
            ticket_id,
            harness_id: req.harness_id,
            title: req.title,
            mode: req.mode,
            parent_id,
            goldfish_review: req.goldfish_review,
            max_retries: req.max_retries,
        }),
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            false,
            ActionContext::Spawn,
            code,
            None,
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_send(
    endpoint: &OsStr,
    ticket_id: String,
    message: String,
) -> Result<ActionOutput, CliError> {
    if !valid_ticket_id(&ticket_id) {
        return Err(CliError::invalid_args(false, "invalid ticket ID"));
    }
    if let Err(err) = validate_reply_len(&message) {
        return Err(CliError::invalid_args(false, err));
    }
    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::TriageAction {
            ticket_id: ticket_id.clone(),
            action: core_protocol::TriageAction::SendReply(message),
        },
        ipc::IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => Ok(ActionOutput {
            ok: true,
            action: "send",
            ticket_id,
        }),
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            false,
            ActionContext::Send,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_merge(
    endpoint: &OsStr,
    ticket_id: String,
) -> Result<ActionOutput, CliError> {
    if !valid_ticket_id(&ticket_id) {
        return Err(CliError::invalid_args(false, "invalid ticket ID"));
    }
    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::TriageAction {
            ticket_id: ticket_id.clone(),
            action: core_protocol::TriageAction::TriggerMerge,
        },
        ipc::LIFECYCLE_IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => Ok(ActionOutput {
            ok: true,
            action: "merge",
            ticket_id,
        }),
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            false,
            ActionContext::Merge,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
}

pub(crate) async fn exec_abort(
    endpoint: &OsStr,
    ticket_id: String,
) -> Result<ActionOutput, CliError> {
    if !valid_ticket_id(&ticket_id) {
        return Err(CliError::invalid_args(false, "invalid ticket ID"));
    }
    let reply = ipc::send_request_with_timeout(
        endpoint,
        ClientRequest::TriageAction {
            ticket_id: ticket_id.clone(),
            action: core_protocol::TriageAction::AbortTicket,
        },
        ipc::IPC_DEADLINE,
    )
    .await
    .map_err(|err| CliError::from_ipc(false, endpoint, err))?;

    match reply {
        ControlReply::Ok { .. } => Ok(ActionOutput {
            ok: true,
            action: "abort",
            ticket_id,
        }),
        ControlReply::Error { code } => Err(CliError::from_request_error_for(
            false,
            ActionContext::Abort,
            code,
            Some(&ticket_id),
        )),
        _ => Err(CliError {
            code: "protocol_error",
            message: "unexpected daemon reply".into(),
            json: false,
        }),
    }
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

    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_list_harnesses(&endpoint))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        print!(
            "{}",
            format_harnesses_human(output.project.as_deref(), &output.harnesses)
        );
    }
    Ok(())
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

    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_status(&endpoint, ticket_id))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        print!(
            "{}",
            format_status_human(
                output.project.as_deref(),
                output.active_worktree_count,
                &output.tickets
            )
        );
    }
    Ok(())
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
    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_inspect_diff(&endpoint, ticket_id))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        print!(
            "{}",
            format_diff_human(&output.ticket_id, output.diff, &output.files)
        );
    }
    Ok(())
}

fn valid_ticket_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn valid_parent_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn valid_harness_id(val: &str) -> bool {
    !val.trim().is_empty() && val.len() <= 128 && !val.chars().any(char::is_control)
}

fn valid_title(val: &str) -> bool {
    !val.trim().is_empty() && val.len() <= 256 && !val.chars().any(char::is_control)
}

fn valid_verify_cmd(val: &str) -> bool {
    !val.trim().is_empty() && val.len() <= 1024 && !val.chars().any(char::is_control)
}

fn parse_max_retries(val: &str, json: bool) -> Result<u32, CliError> {
    let parsed = val
        .parse::<u32>()
        .map_err(|_| CliError::invalid_args(json, "invalid --max-retries"))?;
    if parsed > u32::from(u8::MAX) {
        return Err(CliError::invalid_args(json, "invalid --max-retries"));
    }
    Ok(parsed)
}

fn valid_base_branch(val: &str) -> bool {
    !val.trim().is_empty() && val.len() <= 256 && !val.chars().any(char::is_control)
}

fn validate_prompt(prompt: &str) -> Result<(), &'static str> {
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err("prompt exceeds 8192 bytes");
    }
    if prompt.contains('\0') {
        return Err("prompt must not contain NUL bytes");
    }
    Ok(())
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
    let mut goldfish_review = false;
    let mut max_retries: Option<u32> = None;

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
            Some("--goldfish-review") => {
                if goldfish_review {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                goldfish_review = true;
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
            Some("--max-retries") => {
                if max_retries.is_some() || i + 1 >= args.len() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = args[i + 1]
                    .to_str()
                    .ok_or_else(|| CliError::invalid_args(json, "invalid --max-retries"))?;
                let parsed = parse_max_retries(val, json)?;
                max_retries = Some(parsed);
                i += 2;
            }
            Some(arg) if arg.starts_with("--max-retries=") => {
                if max_retries.is_some() {
                    return Err(CliError::invalid_args(json, SPAWN_USAGE));
                }
                let val = &arg["--max-retries=".len()..];
                let parsed = parse_max_retries(val, json)?;
                max_retries = Some(parsed);
                i += 1;
            }
            _ => return Err(CliError::invalid_args(json, SPAWN_USAGE)),
        }
    }

    let harness_id = harness_id.ok_or_else(|| CliError::invalid_args(json, SPAWN_USAGE))?;
    let title = title.ok_or_else(|| CliError::invalid_args(json, SPAWN_USAGE))?;
    let mode = mode.unwrap_or(CreateTicketMode::Interactive);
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

    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_spawn(
            &endpoint,
            SpawnRequest {
                harness_id,
                title,
                prompt,
                verify_cmd,
                base_branch,
                mode,
                parent_id,
                goldfish_review,
                max_retries,
            },
            env::var_os("FLEET_TICKET_ID"),
        ))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else if let Some(parent) = output.parent_id.as_deref() {
        println!(
            "Spawned ticket {} (harness: {}, parent: {parent})",
            output.ticket_id, output.harness_id
        );
    } else {
        println!(
            "Spawned ticket {} (harness: {})",
            output.ticket_id, output.harness_id
        );
    }
    Ok(())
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
    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_send(&endpoint, ticket_id, message))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        println!("Sent reply to ticket {}.", output.ticket_id);
    }
    Ok(())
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
    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_merge(&endpoint, ticket_id))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        println!("Merged ticket {}.", output.ticket_id);
    }
    Ok(())
}

fn run_abort(args: &[OsString], json: bool) -> Result<(), CliError> {
    let Some(ticket_id) = parse_ticket_only_args(args, json, ABORT_USAGE)? else {
        return Ok(());
    };
    let (endpoint, runtime) = build_cli_runtime(json)?;
    let output = runtime
        .block_on(exec_abort(&endpoint, ticket_id))
        .map_err(|err| err.with_json(json))?;

    if json {
        print_json(&output)?;
    } else {
        println!("Aborted ticket {}.", output.ticket_id);
    }
    Ok(())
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

    #[test]
    fn tc_40_11_shared_validation_and_error_payloads() {
        assert!(valid_harness_id("codex"));
        assert!(!valid_harness_id("   "));
        assert!(!valid_harness_id(&"a".repeat(129)));
        assert!(!valid_harness_id("codex\n"));

        assert!(valid_title("Fix bug"));
        assert!(!valid_title(""));
        assert!(!valid_title(&"t".repeat(257)));
        assert!(!valid_title("bad\0title"));

        assert!(valid_verify_cmd("cargo test"));
        assert!(!valid_verify_cmd("  "));
        assert!(!valid_verify_cmd(&"c".repeat(1025)));
        assert!(!valid_verify_cmd("cargo\ttest"));

        assert!(valid_base_branch("main"));
        assert!(!valid_base_branch(""));
        assert!(!valid_base_branch(&"b".repeat(257)));
        assert!(!valid_base_branch("main\r"));

        assert!(validate_prompt("").is_ok());
        assert!(validate_prompt(&"p".repeat(MAX_PROMPT_BYTES)).is_ok());
        assert!(validate_prompt(&"p".repeat(MAX_PROMPT_BYTES + 1)).is_err());
        assert!(validate_prompt("hello\0world").is_err());

        let err = CliError::invalid_args(false, "bad input");
        assert_eq!(err.code(), "invalid_args");
        assert_eq!(err.message(), "bad input");
        assert_eq!(
            err.to_error_payload(),
            serde_json::json!({"error": "invalid_args", "message": "bad input"})
        );
    }
}
