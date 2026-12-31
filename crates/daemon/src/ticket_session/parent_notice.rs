//! Structured child completion notices pushed into a parent Lead Agent's PTY.

use std::collections::VecDeque;

use core_protocol::{TaskTicket, TicketDiff, TicketLane};
use serde::Serialize;
use tokio::sync::mpsc;

use super::INPUT_LIMIT;

/// Notices buffered in flight before the parent is allowed to receive more.
pub(crate) const PARENT_NOTICE_QUEUE: usize = 32;
/// Marks the first line-framed notice on the parent's stdin.
pub(crate) const NOTICE_PREFIX: &str = "[fleet-notice] ";
const CHILD_ID_LIMIT: usize = 128;
const TITLE_LIMIT: usize = 256;
const BRANCH_LIMIT: usize = 256;
const ERROR_LIMIT: usize = 512;

/// The terminal lane a child reported to its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum ParentNoticeStatus {
    ReadyToMerge,
    Failed,
}

/// One child completion summary, detached from the persisted ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParentNotice {
    child_id: String,
    status: ParentNoticeStatus,
    title: String,
    branch: String,
    diff: TicketDiff,
    error: Option<String>,
}

impl ParentNotice {
    /// Summarises a child only when it reached a terminal, reportable lane.
    pub(crate) fn from_ticket(ticket: &TaskTicket) -> Option<Self> {
        let (status, error) = match &ticket.lane {
            TicketLane::ReadyToMerge => (ParentNoticeStatus::ReadyToMerge, None),
            TicketLane::Failed { error } => (ParentNoticeStatus::Failed, Some(error.clone())),
            TicketLane::Working { .. }
            | TicketLane::NeedsYou { .. }
            | TicketLane::InReview { .. }
            | TicketLane::Merged => return None,
        };
        Some(Self {
            child_id: ticket.id.clone(),
            status,
            title: ticket.title.clone(),
            branch: ticket.branch_name.clone(),
            diff: ticket.diff,
            error,
        })
    }

    pub(crate) fn child_id(&self) -> &str {
        &self.child_id
    }

    /// A single `[fleet-notice] {...}\r` line bounded by [`INPUT_LIMIT`].
    pub(crate) fn format_pty_bytes(&self) -> Vec<u8> {
        let mut fields = Fields {
            child_id: sanitize_field(&self.child_id, CHILD_ID_LIMIT),
            title: sanitize_field(&self.title, TITLE_LIMIT),
            branch: sanitize_field(&self.branch, BRANCH_LIMIT),
            error: self
                .error
                .as_deref()
                .map(|error| sanitize_field(error, ERROR_LIMIT)),
        };
        loop {
            let bytes = encode(&fields, self.status, self.diff);
            if bytes.len() <= INPUT_LIMIT || !fields.shrink() {
                return bytes;
            }
        }
    }
}

/// Sanitized, still-shrinkable string fields of one notice.
struct Fields {
    child_id: String,
    title: String,
    branch: String,
    error: Option<String>,
}

impl Fields {
    /// Halves the largest-priority field; returns false once nothing shrinks.
    fn shrink(&mut self) -> bool {
        if let Some(error) = self.error.as_mut()
            && truncate_half(error)
        {
            return true;
        }
        truncate_half(&mut self.title)
            || truncate_half(&mut self.branch)
            || truncate_half(&mut self.child_id)
    }
}

#[derive(Serialize)]
struct WireNotice<'a> {
    child_id: &'a str,
    status: ParentNoticeStatus,
    title: &'a str,
    branch: &'a str,
    diff: TicketDiff,
    verification: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

fn encode(fields: &Fields, status: ParentNoticeStatus, diff: TicketDiff) -> Vec<u8> {
    let wire = WireNotice {
        child_id: &fields.child_id,
        status,
        title: &fields.title,
        branch: &fields.branch,
        diff,
        verification: match status {
            ParentNoticeStatus::ReadyToMerge => "passed",
            ParentNoticeStatus::Failed => "failed",
        },
        error: fields.error.as_deref(),
    };
    // Every field is a plain string or number, so this only fails on a
    // serialiser invariant we cannot recover from; the prefix still frames it.
    let json = serde_json::to_string(&wire).unwrap_or_else(|_| "{}".into());
    format!("{NOTICE_PREFIX}{json}\r").into_bytes()
}

/// Replaces control characters with spaces, collapses whitespace, truncates.
fn sanitize_field(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|value| if value.is_control() { ' ' } else { value })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_bytes(&collapsed, max_bytes)
}

/// Truncates on a UTF-8 boundary without leaving a trailing space.
fn truncate_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].trim_end().to_owned()
}

fn truncate_half(value: &mut String) -> bool {
    let end = value
        .char_indices()
        .nth(value.chars().count() / 2)
        .map_or(value.len(), |(index, _)| index);
    if end == value.len() {
        return false;
    }
    value.truncate(end);
    true
}

/// Notices awaiting delivery while the parent is blocked on an approval.
#[derive(Default)]
pub(crate) struct ParentNoticeInbox {
    receiver: Option<mpsc::Receiver<ParentNotice>>,
    pending: VecDeque<ParentNotice>,
}

impl ParentNoticeInbox {
    pub(crate) fn set_receiver(&mut self, receiver: mpsc::Receiver<ParentNotice>) {
        self.receiver = Some(receiver);
    }

    /// Drops the channel so senders observe a closed queue instead of backing up.
    pub(crate) fn close(&mut self) {
        self.receiver = None;
        self.pending.clear();
    }

    /// False once the sender side is gone or the buffer is full.
    pub(crate) fn can_recv(&self) -> bool {
        self.receiver.is_some() && self.pending.len() < PARENT_NOTICE_QUEUE
    }

    pub(crate) async fn recv(&mut self) -> Option<ParentNotice> {
        let notice = self.receiver.as_mut()?.recv().await;
        if notice.is_none() {
            self.receiver = None;
        }
        notice
    }

    pub(crate) fn push_pending(&mut self, notice: ParentNotice) {
        if self.pending.len() < PARENT_NOTICE_QUEUE {
            self.pending.push_back(notice);
        }
    }

    pub(crate) fn pop_pending(&mut self) -> Option<ParentNotice> {
        self.pending.pop_front()
    }
}

/// Reads `\r`- or `\n`-delimited lines so PTY fixtures behave identically
/// under Unix PTY (`ICRNL`) and Windows ConPTY.
#[cfg(test)]
pub(crate) fn read_delimited_lines(log_path: &std::path::Path) {
    use std::io::{self, Read, Write};

    fn flush_line(output: &mut std::fs::File, line: &mut Vec<u8>) {
        if !line.is_empty() {
            let text = String::from_utf8_lossy(line).trim().to_owned();
            line.clear();
            if !text.is_empty() {
                writeln!(output, "{text}").unwrap();
                output.flush().unwrap();
            }
        }
    }

    std::fs::write(log_path.with_extension("ready"), []).unwrap();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut buf = [0u8; 1024];
    let mut line = Vec::new();
    let mut output = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .unwrap();
    loop {
        let count = input.read(&mut buf).unwrap();
        if count == 0 {
            flush_line(&mut output, &mut line);
            break;
        }
        for &byte in &buf[..count] {
            if byte == b'\r' || byte == b'\n' {
                flush_line(&mut output, &mut line);
            } else {
                line.push(byte);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn test_endpoint(root: &std::path::Path) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
        root.join("ipc.sock").into_os_string()
    }
    #[cfg(windows)]
    {
        format!(
            r"\\.\pipe\afm102-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy(),
        )
        .into()
    }
}

#[cfg(test)]
pub(crate) async fn wait_for_path(path: &std::path::Path) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(test)]
pub(crate) fn current_log_lines(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
pub(crate) async fn read_log_lines(path: &std::path::Path, expected: usize) -> Vec<String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let lines = current_log_lines(path);
            if lines.len() >= expected {
                return lines;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[cfg(test)]
pub(crate) fn parse_notice(line: &str) -> serde_json::Value {
    let json = line
        .strip_prefix(NOTICE_PREFIX)
        .unwrap_or_else(|| panic!("missing {NOTICE_PREFIX:?} prefix in {line:?}"));
    serde_json::from_str(json).unwrap_or_else(|err| panic!("invalid JSON in {line:?}: {err}"))
}

#[cfg(test)]
pub(crate) fn test_ticket(id: &str, parent_id: Option<&str>, lane: TicketLane) -> TaskTicket {
    TaskTicket {
        id: id.into(),
        parent_id: parent_id.map(str::to_owned),
        title: "Fix parser".into(),
        harness_id: "codex".into(),
        branch_name: id.into(),
        worktree_path: None,
        detached: false,
        lane,
        diff: TicketDiff {
            added: 14,
            removed: 3,
            files_changed: 2,
        },
        telemetry: core_protocol::TicketTelemetry {
            cost_usd: 0.0,
            cache_hit_ratio: 0.0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(id: &str, lane: TicketLane) -> TaskTicket {
        test_ticket(id, Some("T-1"), lane)
    }

    fn payload(notice: &ParentNotice) -> serde_json::Value {
        let bytes = notice.format_pty_bytes();
        let text = std::str::from_utf8(&bytes).unwrap();
        parse_notice(text.strip_suffix('\r').unwrap())
    }

    #[test]
    fn tc_49_01_notice_mirrors_terminal_child_lanes_only() {
        let ready = ParentNotice::from_ticket(&ticket("T-12", TicketLane::ReadyToMerge)).unwrap();
        assert_eq!(ready.child_id(), "T-12");
        assert_eq!(ready.status, ParentNoticeStatus::ReadyToMerge);
        assert_eq!(ready.title, "Fix parser");
        assert_eq!(ready.branch, "T-12");
        assert_eq!(ready.diff.files_changed, 2);
        assert_eq!(ready.error, None);
        let json = payload(&ready);
        assert_eq!(json["child_id"], "T-12");
        assert_eq!(json["status"], "ReadyToMerge");
        assert_eq!(json["verification"], "passed");
        assert_eq!(json["diff"]["added"], 14);
        assert_eq!(json["diff"]["removed"], 3);
        assert_eq!(json["diff"]["files_changed"], 2);
        assert!(json.get("error").is_none());

        let failed = ParentNotice::from_ticket(&ticket(
            "T-13",
            TicketLane::Failed {
                error: "verification failed: exit status: 1".into(),
            },
        ))
        .unwrap();
        assert_eq!(failed.status, ParentNoticeStatus::Failed);
        assert_eq!(
            failed.error.as_deref(),
            Some("verification failed: exit status: 1")
        );
        let json = payload(&failed);
        assert_eq!(json["status"], "Failed");
        assert_eq!(json["verification"], "failed");
        assert_eq!(json["error"], "verification failed: exit status: 1");

        for lane in [
            TicketLane::Working {
                activity_summary: None,
            },
            TicketLane::NeedsYou {
                reason: "Allow?".into(),
                prompt_id: None,
                pending_command: None,
            },
            TicketLane::InReview {
                verifier: "project verify_cmd".into(),
                attempt: 1,
            },
            TicketLane::Merged,
        ] {
            assert!(ParentNotice::from_ticket(&ticket("T-14", lane)).is_none());
        }
    }

    #[test]
    fn tc_49_02_notice_is_single_line_sanitized_and_bounded() {
        let mut child = ticket(
            "T-15",
            TicketLane::Failed {
                error: "boom\r\ninjected\u{1b}[2K\u{9b}31m".into(),
            },
        );
        child.title = "Fix\r\n\tparser\u{0}now".into();
        child.branch_name = "feat/afm-49\u{1b}[31m".into();
        let notice = ParentNotice::from_ticket(&child).unwrap();
        let bytes = notice.format_pty_bytes();
        assert!(bytes.len() <= INPUT_LIMIT);
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.starts_with(NOTICE_PREFIX));
        assert_eq!(text.matches('\r').count(), 1);
        assert!(text.ends_with('\r'));
        assert!(
            !text
                .chars()
                .any(|value| value.is_control() && value != '\r')
        );
        let json = payload(&notice);
        assert_eq!(json["title"], "Fix parser now");
        assert_eq!(json["branch"], "feat/afm-49 [31m");
        assert_eq!(json["error"], "boom injected [2K 31m");

        // Adversarial multi-byte and quote-heavy fields stay valid and bounded.
        let mut child = ticket(
            "T-16",
            TicketLane::Failed {
                error: "\"\\".repeat(4096),
            },
        );
        child.id = "🎫".repeat(200);
        child.title = "é\"\\".repeat(400);
        child.branch_name = "\u{30c6}\u{30b9}\u{30c8}".repeat(300);
        let bytes = ParentNotice::from_ticket(&child)
            .unwrap()
            .format_pty_bytes();
        assert!(bytes.len() <= INPUT_LIMIT, "{} bytes", bytes.len());
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(text.matches('\r').count(), 1);
        assert!(text.ends_with('\r'));
        let json = payload(&ParentNotice::from_ticket(&child).unwrap());
        assert!(json["child_id"].as_str().unwrap().len() <= CHILD_ID_LIMIT);
        assert!(json["title"].as_str().unwrap().len() <= TITLE_LIMIT);
        assert!(json["branch"].as_str().unwrap().len() <= BRANCH_LIMIT);
    }

    #[tokio::test]
    async fn tc_49_03_inbox_preserves_order_caps_buffer_and_closes() {
        let mut inbox = ParentNoticeInbox::default();
        assert!(!inbox.can_recv());
        assert!(inbox.recv().await.is_none());

        let (sender, receiver) = mpsc::channel(PARENT_NOTICE_QUEUE);
        inbox.set_receiver(receiver);
        assert!(inbox.can_recv());
        for index in 0..PARENT_NOTICE_QUEUE {
            let mut child = ticket(&format!("T-{index}"), TicketLane::ReadyToMerge);
            child.title = format!("child {index}");
            inbox.push_pending(ParentNotice::from_ticket(&child).unwrap());
        }
        assert!(!inbox.can_recv(), "a full buffer stops new receives");
        inbox.push_pending(
            ParentNotice::from_ticket(&ticket("T-overflow", TicketLane::ReadyToMerge)).unwrap(),
        );
        for index in 0..PARENT_NOTICE_QUEUE {
            assert_eq!(
                inbox.pop_pending().unwrap().child_id(),
                format!("T-{index}"),
                "pending notices flush in arrival order"
            );
        }
        assert!(inbox.pop_pending().is_none());

        inbox.push_pending(
            ParentNotice::from_ticket(&ticket("T-1", TicketLane::ReadyToMerge)).unwrap(),
        );
        drop(sender);
        assert!(inbox.recv().await.is_none());
        assert!(!inbox.can_recv(), "a dropped sender disables the arm");
        assert!(inbox.pop_pending().is_some(), "buffered notices survive");

        let (sender, receiver) = mpsc::channel(1);
        inbox.set_receiver(receiver);
        inbox.close();
        drop(sender);
        assert!(!inbox.can_recv());
        assert!(inbox.pop_pending().is_none(), "close clears the buffer");
        assert!(inbox.recv().await.is_none());
    }
}
