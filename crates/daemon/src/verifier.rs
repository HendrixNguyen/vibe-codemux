use std::{
    collections::VecDeque,
    future::Future,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::mpsc,
};

use crate::{
    artifact_writer::{VerificationLog, open_verification_log},
    diff_watcher::DiffSnapshot,
};

pub(crate) const HEAD_CAP: usize = 8 * 1024;
pub(crate) const TAIL_CAP: usize = 64 * 1024;
const STREAM_CHUNK: usize = 8 * 1024;
const STREAM_QUEUE: usize = 32;
const PIPE_DRAIN_DEADLINE: Duration = Duration::from_secs(1);
const SUMMARY_CAP: usize = 512;

#[derive(Debug, Clone)]
pub(crate) struct VerifyRequest {
    pub command: String,
    pub cwd: PathBuf,
    pub ticket_id: String,
    pub attempt: u8,
    pub timeout: Duration,
    pub artifact_root: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VerifyStatus {
    Passed,
    Failed { exit_code: Option<i32> },
    TimedOut,
    Cancelled,
    SpawnFailed(String),
    LogFailed(String),
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyOutcome {
    pub status: VerifyStatus,
    pub attempt: u8,
    pub log_path: Option<PathBuf>,
    pub log_truncated: bool,
    pub head: HeadBuffer,
    pub tail: TailBuffer,
    pub total_output_bytes: usize,
    pub elapsed: Duration,
}

impl VerifyOutcome {
    pub(crate) fn last_nonempty_line(&self) -> Option<String> {
        let tail_text = self.tail.text();
        tail_text
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_owned())
    }

    pub(crate) fn summary(&self) -> String {
        let base = match &self.status {
            VerifyStatus::Passed => "verification passed".to_owned(),
            VerifyStatus::Failed {
                exit_code: Some(code),
            } => format!("verification failed with exit code {code}"),
            VerifyStatus::Failed { exit_code: None } => {
                "verification failed (terminated by signal)".to_owned()
            }
            VerifyStatus::TimedOut => "verification timed out".to_owned(),
            VerifyStatus::Cancelled => "verification cancelled".to_owned(),
            VerifyStatus::SpawnFailed(msg) => format!("verification failed to start: {msg}"),
            VerifyStatus::LogFailed(msg) => format!("verification log error: {msg}"),
        };
        let last_line = self.last_nonempty_line();
        let full = match last_line {
            Some(line) if !matches!(self.status, VerifyStatus::Passed) => {
                format!("{base}: {line}")
            }
            _ => base,
        };
        truncate_utf8(&full, SUMMARY_CAP)
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct HeadBuffer(Vec<u8>);

impl HeadBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() || self.0.len() >= HEAD_CAP {
            return;
        }
        let take = chunk.len().min(HEAD_CAP - self.0.len());
        self.0.extend_from_slice(&chunk[..take]);
    }

    pub(crate) fn text(&self) -> String {
        let len = self.0.len();
        if len == 0 {
            return String::new();
        }
        // Trim a trailing incomplete UTF-8 char if HEAD_CAP split a multi-byte sequence.
        let mut lead_idx = len - 1;
        let mut back = 0;
        while back < 3 && lead_idx > 0 && (self.0[lead_idx] & 0xC0) == 0x80 {
            lead_idx -= 1;
            back += 1;
        }
        let b = self.0[lead_idx];
        let expected = if b < 0x80 {
            1
        } else if (b & 0xE0) == 0xC0 {
            2
        } else if (b & 0xF0) == 0xE0 {
            3
        } else if (b & 0xF8) == 0xF0 {
            4
        } else {
            // Orphaned continuation byte; drop it.
            return String::from_utf8_lossy(&self.0[..lead_idx]).into_owned();
        };
        let end = if lead_idx + expected > len {
            lead_idx
        } else {
            len
        };
        String::from_utf8_lossy(&self.0[..end]).into_owned()
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TailBuffer(VecDeque<u8>);

impl TailBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= TAIL_CAP {
            self.0.clear();
            self.0.extend(&chunk[chunk.len() - TAIL_CAP..]);
            return;
        }
        let excess = (self.0.len() + chunk.len()).saturating_sub(TAIL_CAP);
        if excess > 0 {
            self.0.drain(..excess);
        }
        self.0.extend(chunk);
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.0.iter().copied().collect()
    }

    pub(crate) fn text(&self) -> String {
        let bytes = self.bytes();
        // Skip up to 3 leading UTF-8 continuation bytes if the cap split a multi-byte char.
        let skip = bytes
            .iter()
            .take(3)
            .take_while(|&&b| (b & 0xC0) == 0x80)
            .count();
        String::from_utf8_lossy(&bytes[skip..]).into_owned()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PostCheck {
    pub after: Result<DiffSnapshot, String>,
    pub candidate: Result<(), String>,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyReport {
    pub outcome: VerifyOutcome,
    pub post: Option<PostCheck>,
    pub review_rejection: Option<String>,
}

pub(crate) async fn run(req: VerifyRequest, cancel: impl Future<Output = ()>) -> VerifyOutcome {
    let start = Instant::now();
    if req.command.trim().is_empty() || req.timeout.is_zero() {
        return VerifyOutcome {
            status: VerifyStatus::SpawnFailed("invalid verify request".into()),
            attempt: req.attempt,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: start.elapsed(),
        };
    }
    if !req.cwd.is_dir() {
        return VerifyOutcome {
            status: VerifyStatus::SpawnFailed(format!(
                "missing working directory: {}",
                req.cwd.display()
            )),
            attempt: req.attempt,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: start.elapsed(),
        };
    }

    let log = if let Some(root) = req.artifact_root.clone() {
        let ticket_id = req.ticket_id.clone();
        let attempt = req.attempt;
        match tokio::task::spawn_blocking(move || open_verification_log(&root, &ticket_id, attempt))
            .await
        {
            Ok(Ok(log)) => Some(log),
            Ok(Err(err)) => {
                return VerifyOutcome {
                    status: VerifyStatus::LogFailed(err.to_string()),
                    attempt: req.attempt,
                    log_path: None,
                    log_truncated: false,
                    head: HeadBuffer::default(),
                    tail: TailBuffer::default(),
                    total_output_bytes: 0,
                    elapsed: start.elapsed(),
                };
            }
            Err(err) => {
                return VerifyOutcome {
                    status: VerifyStatus::LogFailed(err.to_string()),
                    attempt: req.attempt,
                    log_path: None,
                    log_truncated: false,
                    head: HeadBuffer::default(),
                    tail: TailBuffer::default(),
                    total_output_bytes: 0,
                    elapsed: start.elapsed(),
                };
            }
        }
    } else {
        None
    };

    let log_path = log.as_ref().map(|l| l.path().to_path_buf());
    let command = shell_command(&req.command, &req.cwd, &req.ticket_id);
    let (mut child, mut tree) = match process_tree::spawn(command).await {
        Ok(spawned) => spawned,
        Err(err) => {
            return VerifyOutcome {
                status: VerifyStatus::SpawnFailed(err.to_string()),
                attempt: req.attempt,
                log_path,
                log_truncated: log.as_ref().is_some_and(VerificationLog::truncated),
                head: HeadBuffer::default(),
                tail: TailBuffer::default(),
                total_output_bytes: 0,
                elapsed: start.elapsed(),
            };
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<Vec<u8>>(STREAM_QUEUE);

    let out_task = stdout.map(|s| tokio::spawn(pump_stream(s, tx.clone())));
    let err_task = stderr.map(|s| tokio::spawn(pump_stream(s, tx.clone())));
    drop(tx);

    let sink_task = tokio::task::spawn_blocking(move || run_sink(rx, log));

    enum WaitResult {
        Exited(io::Result<ExitStatus>),
        TimedOut,
        Cancelled,
    }

    let wait_result = tokio::select! {
        biased;
        () = cancel => WaitResult::Cancelled,
        () = tokio::time::sleep(req.timeout) => WaitResult::TimedOut,
        res = tree.wait_leader(&mut child) => WaitResult::Exited(res),
    };

    let graceful = !matches!(wait_result, WaitResult::Exited(_));
    let exit_after_stop = tree.stop(&mut child, graceful).await;

    let out_abort = out_task.as_ref().map(|h| h.abort_handle());
    let err_abort = err_task.as_ref().map(|h| h.abort_handle());
    let drain_readers = async {
        if let Some(h) = out_task {
            let _ = h.await;
        }
        if let Some(h) = err_task {
            let _ = h.await;
        }
    };
    if tokio::time::timeout(PIPE_DRAIN_DEADLINE, drain_readers)
        .await
        .is_err()
    {
        if let Some(h) = out_abort {
            h.abort();
        }
        if let Some(h) = err_abort {
            h.abort();
        }
    }

    let (head, tail, total_output_bytes, log_truncated, log_err) = match sink_task.await {
        Ok((head, tail, total, truncated, err)) => (head, tail, total, truncated, err),
        Err(err) => (
            HeadBuffer::default(),
            TailBuffer::default(),
            0,
            false,
            Some(err.to_string()),
        ),
    };

    let status = match wait_result {
        WaitResult::Cancelled => VerifyStatus::Cancelled,
        WaitResult::TimedOut => VerifyStatus::TimedOut,
        WaitResult::Exited(res) => {
            let status = res.or(exit_after_stop);
            match status {
                Ok(s) if s.success() => {
                    if let Some(err) = log_err {
                        VerifyStatus::LogFailed(err)
                    } else {
                        VerifyStatus::Passed
                    }
                }
                Ok(s) => VerifyStatus::Failed {
                    exit_code: s.code(),
                },
                Err(err) => VerifyStatus::SpawnFailed(err.to_string()),
            }
        }
    };

    VerifyOutcome {
        status,
        attempt: req.attempt,
        log_path,
        log_truncated,
        head,
        tail,
        total_output_bytes,
        elapsed: start.elapsed(),
    }
}

async fn pump_stream<R: AsyncRead + Unpin>(mut reader: R, tx: mpsc::Sender<Vec<u8>>) {
    let mut buf = [0u8; STREAM_CHUNK];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        }
    }
}

fn run_sink(
    mut rx: mpsc::Receiver<Vec<u8>>,
    mut log: Option<VerificationLog>,
) -> (HeadBuffer, TailBuffer, usize, bool, Option<String>) {
    let mut head = HeadBuffer::default();
    let mut tail = TailBuffer::default();
    let mut total_output_bytes = 0usize;
    let mut log_err = None;
    while let Some(chunk) = rx.blocking_recv() {
        total_output_bytes = total_output_bytes.saturating_add(chunk.len());
        head.push(&chunk);
        tail.push(&chunk);
        if let Some(ref mut writer) = log
            && log_err.is_none()
            && let Err(err) = writer.append(&chunk)
        {
            log_err = Some(err.to_string());
        }
    }
    let truncated = log.as_ref().is_some_and(VerificationLog::truncated);
    (head, tail, total_output_bytes, truncated, log_err)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateFailure {
    CommandFailed { exit_code: Option<i32> },
    TimedOut,
    DirtyWorktree,
    PostSnapshotDrift,
    BranchNotReady(String),
    Cancelled,
    InfraError(String),
}

impl GateFailure {
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::CommandFailed { .. }
                | Self::TimedOut
                | Self::DirtyWorktree
                | Self::PostSnapshotDrift
                | Self::BranchNotReady(_)
        )
    }

    pub(crate) fn to_failure_kind(&self, timeout_secs: u64) -> Option<state_engine::FailureKind> {
        match self {
            Self::CommandFailed { exit_code } => Some(state_engine::FailureKind::CommandFailed {
                exit_code: *exit_code,
            }),
            Self::TimedOut => Some(state_engine::FailureKind::TimedOut { timeout_secs }),
            Self::DirtyWorktree => Some(state_engine::FailureKind::DirtyWorktree),
            Self::PostSnapshotDrift => Some(state_engine::FailureKind::PostSnapshotDrift),
            Self::BranchNotReady(detail) => Some(state_engine::FailureKind::BranchNotReady {
                detail: detail.clone(),
            }),
            Self::Cancelled | Self::InfraError(_) => None,
        }
    }

    pub(crate) fn infra_message(&self, outcome: &VerifyOutcome) -> String {
        match self {
            Self::Cancelled => "verification cancelled".into(),
            Self::InfraError(msg) => msg.clone(),
            _ => outcome.summary(),
        }
    }
}

pub(crate) fn gate(before: &DiffSnapshot, report: &VerifyReport) -> Result<(), GateFailure> {
    match &report.outcome.status {
        VerifyStatus::Passed => {}
        VerifyStatus::Failed { exit_code } => {
            return Err(GateFailure::CommandFailed {
                exit_code: *exit_code,
            });
        }
        VerifyStatus::TimedOut => return Err(GateFailure::TimedOut),
        VerifyStatus::Cancelled => return Err(GateFailure::Cancelled),
        VerifyStatus::SpawnFailed(_) | VerifyStatus::LogFailed(_) => {
            return Err(GateFailure::InfraError(report.outcome.summary()));
        }
    }
    if before.dirty {
        return Err(GateFailure::DirtyWorktree);
    }
    let Some(post) = &report.post else {
        return Err(GateFailure::InfraError(
            "post-verification worktree check did not run".into(),
        ));
    };
    let after = post
        .after
        .as_ref()
        .map_err(|err| GateFailure::InfraError(format!("post-verification snapshot failed: {err}")))?;
    if after != before {
        return Err(GateFailure::PostSnapshotDrift);
    }
    post.candidate
        .as_ref()
        .map_err(|err| GateFailure::BranchNotReady(format!("ticket branch is not ready to merge: {err}")))?;
    Ok(())
}

fn shell_command(command: &str, cwd: &Path, ticket_id: &str) -> Command {
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(command);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let mut c = Command::new(comspec);
        c.raw_arg(format!("/d /s /c \"{command}\""));
        c
    };
    cmd.current_dir(cwd)
        .env("FLEET_TICKET_ID", ticket_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

#[cfg(unix)]
mod process_tree {
    use std::{
        io,
        process::ExitStatus,
        time::{Duration, Instant},
    };

    use rustix::{
        io::Errno,
        process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid},
    };
    use tokio::process::{Child, Command};

    use crate::pty::GROUP_STOP_GRACE;

    const POLL_INTERVAL: Duration = Duration::from_millis(25);

    pub(super) struct ProcessTree {
        pgid: Option<Pid>,
    }

    pub(super) async fn spawn(mut command: Command) -> io::Result<(Child, ProcessTree)> {
        command.process_group(0);
        let child = command.spawn()?;
        let raw_pid = child
            .id()
            .ok_or_else(|| io::Error::other("missing child pid"))? as i32;
        let pgid = Pid::from_raw(raw_pid).ok_or_else(|| io::Error::other("invalid child pid"))?;
        Ok((child, ProcessTree { pgid: Some(pgid) }))
    }

    fn leader_exited(pgid: Pid) -> io::Result<bool> {
        loop {
            match waitid(
                WaitId::Pid(pgid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Err(Errno::INTR) => continue,
                result => return Ok(result?.is_some()),
            }
        }
    }

    impl ProcessTree {
        pub(super) async fn wait_leader(&mut self, _child: &mut Child) -> io::Result<ExitStatus> {
            let Some(pgid) = self.pgid else {
                return Err(io::Error::other("process group already stopped"));
            };
            while !leader_exited(pgid)? {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            // Do not reap here; keep leader unreaped until stop() signals the group.
            // stop() returns the actual ExitStatus from child.wait().
            Err(io::Error::other("leader exited"))
        }

        pub(super) async fn stop(
            &mut self,
            child: &mut Child,
            graceful: bool,
        ) -> io::Result<ExitStatus> {
            if let Some(pgid) = self.pgid.take() {
                if graceful {
                    let _ = kill_process_group(pgid, Signal::TERM);
                    let deadline = Instant::now() + GROUP_STOP_GRACE;
                    while !leader_exited(pgid).unwrap_or(true) && Instant::now() < deadline {
                        tokio::time::sleep(POLL_INTERVAL).await;
                    }
                }
                let _ = kill_process_group(pgid, Signal::KILL);
            }
            child.wait().await
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            if let Some(pgid) = self.pgid.take() {
                let _ = kill_process_group(pgid, Signal::KILL);
            }
        }
    }
}

#[cfg(windows)]
mod process_tree {
    use std::{io, os::windows::io::OwnedHandle, process::ExitStatus};

    use tokio::process::{Child, Command};
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

    pub(super) struct ProcessTree {
        job: Option<OwnedHandle>,
    }

    pub(super) async fn spawn(mut command: Command) -> io::Result<(Child, ProcessTree)> {
        let job = crate::auth_probe::create_kill_on_close_job()?;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        let mut child = command.spawn()?;
        let result = match (child.raw_handle(), child.id()) {
            (Some(handle), Some(pid)) => crate::auth_probe::contain_suspended(&job, handle, pid),
            _ => Err(io::Error::other("missing child handle or pid")),
        };
        if let Err(err) = result {
            drop(job);
            let _ = child.kill().await;
            return Err(err);
        }
        Ok((child, ProcessTree { job: Some(job) }))
    }

    impl ProcessTree {
        pub(super) async fn wait_leader(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
            child.wait().await
        }

        pub(super) async fn stop(
            &mut self,
            child: &mut Child,
            _graceful: bool,
        ) -> io::Result<ExitStatus> {
            if let Some(job) = self.job.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    crate::pty::stop_job(job, crate::pty::JOB_DRAIN_DEADLINE)
                })
                .await;
            }
            child.wait().await
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            drop(self.job.take());
        }
    }
}

#[cfg(test)]
mod tests;
