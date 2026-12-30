use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;

use core_protocol::{
    AuthReadiness, ClientRequest, ControlReply, DiffFile, ProjectHarness, RequestError, TaskTicket,
    TicketDiff, TicketLane,
};
use serde::Serialize;

use crate::ipc::{self, IpcError};

pub(crate) const TOP_LEVEL_USAGE: &str = "\
usage: fleet-ctl <command> [options]

commands:
  list-harnesses [--json]
  status [--ticket <ID>] [--json]
  inspect-diff --ticket <ID> [--json]
  notify [--ticket ID] --event PreToolUse|Notification|Stop [--hook-stdin]";

const LIST_HARNESSES_USAGE: &str = "usage: fleet-ctl list-harnesses [--json]";
const STATUS_USAGE: &str = "usage: fleet-ctl status [--ticket <ID>] [--json]";
const INSPECT_DIFF_USAGE: &str = "usage: fleet-ctl inspect-diff --ticket <ID> [--json]";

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
        let (err_code, message) = match code {
            RequestError::NotFound => (
                "not_found",
                match ticket_id {
                    Some(id) => format!("ticket '{id}' not found"),
                    None => "requested resource not found".into(),
                },
            ),
            RequestError::InvalidRequest => ("invalid_args", "invalid request or ticket ID".into()),
            RequestError::Busy => ("busy", "daemon is busy; retry shortly".into()),
            RequestError::UnsupportedRequest => (
                "unsupported_request",
                "daemon does not support this request in its current state".into(),
            ),
            RequestError::UnsupportedVersion => (
                "unsupported_version",
                "daemon rejected protocol version".into(),
            ),
            RequestError::SessionIo => {
                ("session_io", "daemon failed to inspect ticket diff".into())
            }
            RequestError::HarnessUnavailable | RequestError::AdmissionCleanupFailed => {
                ("daemon_error", format!("daemon rejected request: {code:?}"))
            }
        };
        Self {
            code: err_code,
            message,
            json,
        }
    }
}

pub(crate) fn has_json_flag(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg.to_str() == Some("--json"))
}

pub(crate) fn run(command: &str, args: Vec<OsString>) -> Result<(), CliError> {
    let json = has_json_flag(&args);
    match command {
        "list-harnesses" => run_list_harnesses(&args, json),
        "status" => run_status(&args, json),
        "inspect-diff" => run_inspect_diff(&args, json),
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
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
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
