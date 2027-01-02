//! Pure Rust auto-fix prompt formatter, bracketed-paste framer, and exhaustion error formatter.

use std::fmt::Write as _;

use crate::text::{
    sanitize_paste_payload, strip_terminal_noise, truncate_utf8_prefix, truncate_utf8_suffix,
};

/// Maximum framed PTY write size (matches daemon `INPUT_LIMIT` and Windows ConPTY chunk size).
pub const MAX_PTY_FRAME_BYTES: usize = 4096;
/// Bracketed paste start sequence.
pub const BRACKETED_PASTE_START: &str = "\x1b[200~";
/// Bracketed paste end sequence with trailing Enter (`\r`).
pub const BRACKETED_PASTE_END: &str = "\x1b[201~\r";
/// Maximum inner prompt byte length so framed output stays `<= MAX_PTY_FRAME_BYTES`.
pub const MAX_AUTOFIX_PROMPT_BYTES: usize =
    MAX_PTY_FRAME_BYTES - BRACKETED_PASTE_START.len() - BRACKETED_PASTE_END.len();
/// Maximum UTF-8 byte length for exhaustion `Failed { error }` messages.
pub const MAX_EXHAUSTION_ERROR_BYTES: usize = 512;

const SHORT_OUTPUT_THRESHOLD: usize = 1024;
const MAX_CMD_DISPLAY_BYTES: usize = 256;
const MAX_LOG_PATH_DISPLAY_BYTES: usize = 320;

/// Structured classification of a verification gate failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    CommandFailed { exit_code: Option<i32> },
    TimedOut { timeout_secs: u64 },
    DirtyWorktree,
    PostSnapshotDrift,
    BranchNotReady { detail: String },
}

/// Inputs for formatting a bounded auto-fix loopback prompt.
#[derive(Debug, Clone)]
pub struct AutoFixInput<'a> {
    pub kind: FailureKind,
    pub attempt: u8,
    pub max_retries: u8,
    pub verify_cmd: Option<&'a str>,
    pub log_path: Option<&'a str>,
    pub head_output: &'a str,
    pub tail_output: &'a str,
    pub total_output_bytes: usize,
}

/// Formats a bounded (`<= MAX_AUTOFIX_PROMPT_BYTES`), ANSI-stripped, UTF-8-safe auto-fix prompt.
pub fn format_autofix_prompt(input: &AutoFixInput<'_>) -> String {
    let mut header = String::new();
    match &input.kind {
        FailureKind::CommandFailed { exit_code } => {
            let reason = match exit_code {
                Some(code) => format!("exit code {code}"),
                None => "terminated by signal".to_owned(),
            };
            let _ = writeln!(
                header,
                "[fleet auto-fix attempt {}/{}] Verification failed ({reason}).",
                input.attempt, input.max_retries
            );
        }
        FailureKind::TimedOut { timeout_secs } => {
            let _ = writeln!(
                header,
                "[fleet auto-fix attempt {}/{}] Verification timed out after {timeout_secs}s.",
                input.attempt, input.max_retries
            );
        }
        FailureKind::DirtyWorktree => {
            let _ = writeln!(
                header,
                "[fleet auto-fix attempt {}/{}] Verification passed, but the worktree has uncommitted changes.",
                input.attempt, input.max_retries
            );
        }
        FailureKind::PostSnapshotDrift => {
            let _ = writeln!(
                header,
                "[fleet auto-fix attempt {}/{}] Verification modified the worktree during verification.",
                input.attempt, input.max_retries
            );
        }
        FailureKind::BranchNotReady { detail } => {
            let clean_detail = sanitize_single_line(detail, 256);
            let _ = writeln!(
                header,
                "[fleet auto-fix attempt {}/{}] Branch is not ready to merge: {clean_detail}.",
                input.attempt, input.max_retries
            );
        }
    }

    if let Some(cmd) = input.verify_cmd {
        let clean_cmd = sanitize_single_line(cmd, MAX_CMD_DISPLAY_BYTES);
        if !clean_cmd.is_empty() {
            let _ = writeln!(header, "Command: {clean_cmd}");
        }
    }
    if let Some(path) = input.log_path {
        let clean_path = sanitize_path_tail(path, MAX_LOG_PATH_DISPLAY_BYTES);
        if !clean_path.is_empty() {
            let _ = writeln!(header, "Full log: {clean_path}");
        }
    }

    let instruction = match input.kind {
        FailureKind::DirtyWorktree => {
            "Action: Review `git status`, stage and commit all intended changes (or discard temporary files), and finish again."
        }
        FailureKind::PostSnapshotDrift => {
            "Action: Ensure verification does not leave untracked or modified files in the worktree, commit any fixes, and finish again."
        }
        FailureKind::BranchNotReady { .. } => {
            "Action: Ensure your ticket branch has committed changes ahead of the base branch, then finish again."
        }
        FailureKind::CommandFailed { .. } | FailureKind::TimedOut { .. } => {
            "Action: Fix the root cause, commit your changes, and ensure verification passes."
        }
    };
    let _ = writeln!(header, "{instruction}");

    if matches!(input.kind, FailureKind::DirtyWorktree) {
        return truncate_utf8_prefix(&header, MAX_AUTOFIX_PROMPT_BYTES).to_owned();
    }

    let head_clean = strip_terminal_noise(input.head_output);
    let tail_clean = strip_terminal_noise(input.tail_output);
    let head_trimmed = head_clean.trim();
    let tail_trimmed = tail_clean.trim();

    if head_trimmed.is_empty() && tail_trimmed.is_empty() {
        return truncate_utf8_prefix(&header, MAX_AUTOFIX_PROMPT_BYTES).to_owned();
    }

    let header_prefix = truncate_utf8_prefix(&header, MAX_AUTOFIX_PROMPT_BYTES);
    let remaining = MAX_AUTOFIX_PROMPT_BYTES.saturating_sub(header_prefix.len());
    if remaining < 32 {
        return header_prefix.to_owned();
    }

    let mut out =
        String::with_capacity(MAX_AUTOFIX_PROMPT_BYTES.min(header_prefix.len() + remaining));
    out.push_str(header_prefix);

    let single_block = (input.total_output_bytes <= SHORT_OUTPUT_THRESHOLD
        && head_trimmed == tail_trimmed)
        || tail_trimmed.is_empty();

    if single_block {
        let label = "Output:\n";
        if remaining > label.len() {
            out.push_str(label);
            out.push_str(truncate_utf8_prefix(head_trimmed, remaining - label.len()));
        }
        return truncate_utf8_prefix(&out, MAX_AUTOFIX_PROMPT_BYTES).to_owned();
    }

    let marker = format!(
        "\n... [truncated; {} bytes total, see Full log] ...\n",
        input.total_output_bytes
    );
    let header_label = "First output:\n";
    let tail_label = "Final output:\n";
    let overhead = header_label.len() + marker.len() + tail_label.len();

    if remaining <= overhead + 16 {
        // Not enough room for split head+tail; prefer tail summary.
        if remaining > tail_label.len() {
            out.push_str(tail_label);
            out.push_str(truncate_utf8_suffix(
                tail_trimmed,
                remaining - tail_label.len(),
            ));
        }
        return truncate_utf8_prefix(&out, MAX_AUTOFIX_PROMPT_BYTES).to_owned();
    }

    let body_budget = remaining - overhead;
    let head_budget = body_budget / 2;
    let tail_budget = body_budget - head_budget;

    out.push_str(header_label);
    out.push_str(truncate_utf8_prefix(head_trimmed, head_budget));
    out.push_str(&marker);
    out.push_str(tail_label);
    out.push_str(truncate_utf8_suffix(tail_trimmed, tail_budget));

    truncate_utf8_prefix(&out, MAX_AUTOFIX_PROMPT_BYTES).to_owned()
}

/// Sanitizes `prompt` and wraps it in bracketed-paste framing (`\x1b[200~...\x1b[201~\r`),
/// strictly bounded to `<= MAX_PTY_FRAME_BYTES` (4096 bytes).
pub fn frame_bracketed_paste(prompt: &str) -> Vec<u8> {
    let clean = sanitize_paste_payload(prompt);
    let bounded = truncate_utf8_prefix(&clean, MAX_AUTOFIX_PROMPT_BYTES);
    let mut framed = String::with_capacity(
        BRACKETED_PASTE_START.len() + bounded.len() + BRACKETED_PASTE_END.len(),
    );
    framed.push_str(BRACKETED_PASTE_START);
    framed.push_str(bounded);
    framed.push_str(BRACKETED_PASTE_END);
    framed.into_bytes()
}

/// Formats a concise, actionable exhaustion error (`<= 512` UTF-8 bytes) with the failure
/// kind, attempt `N/M`, and `verification.log` pointer placed before any trailing output line.
pub fn format_exhaustion_error(
    kind: &FailureKind,
    attempt: u8,
    max_retries: u8,
    log_path: Option<&str>,
    tail_line: Option<&str>,
) -> String {
    let mut msg = match kind {
        FailureKind::CommandFailed {
            exit_code: Some(code),
        } => {
            format!("verification failed (exit code {code}) at attempt {attempt}/{max_retries}")
        }
        FailureKind::CommandFailed { exit_code: None } => {
            format!("verification terminated by signal at attempt {attempt}/{max_retries}")
        }
        FailureKind::TimedOut { timeout_secs } => {
            format!(
                "verification timed out after {timeout_secs}s at attempt {attempt}/{max_retries}"
            )
        }
        FailureKind::DirtyWorktree => {
            format!("worktree has uncommitted changes at attempt {attempt}/{max_retries}")
        }
        FailureKind::PostSnapshotDrift => {
            format!("worktree changed during verification at attempt {attempt}/{max_retries}")
        }
        FailureKind::BranchNotReady { detail } => {
            let clean = sanitize_single_line(detail, 160);
            format!("branch not ready ({clean}) at attempt {attempt}/{max_retries}")
        }
    };

    if let Some(path) = log_path {
        let clean_path = sanitize_path_tail(path, 220);
        if !clean_path.is_empty() {
            let _ = write!(msg, " (see {clean_path})");
        }
    }

    if let Some(line) = tail_line {
        let clean_line = sanitize_single_line(line, MAX_EXHAUSTION_ERROR_BYTES);
        if !clean_line.is_empty() && msg.len() + 2 < MAX_EXHAUSTION_ERROR_BYTES {
            let rem = MAX_EXHAUSTION_ERROR_BYTES - msg.len() - 2;
            let snippet = truncate_utf8_prefix(&clean_line, rem);
            if !snippet.is_empty() {
                msg.push_str(": ");
                msg.push_str(snippet);
            }
        }
    }

    truncate_utf8_prefix(&msg, MAX_EXHAUSTION_ERROR_BYTES).to_owned()
}

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let cleaned = sanitize_paste_payload(raw);
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8_prefix(&collapsed, max_bytes).to_owned()
}

fn sanitize_path_tail(raw: &str, max_bytes: usize) -> String {
    let cleaned = sanitize_paste_payload(raw);
    let single: String = cleaned
        .chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .collect();
    let trimmed = single.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let suffix = truncate_utf8_suffix(trimmed, max_bytes.saturating_sub(3));
    format!("...{suffix}")
}
