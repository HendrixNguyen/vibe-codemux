//! The single-session approval and verification path exercised by AFM-25.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use core_protocol::{
    ProjectConfig, PtyExitOutcome, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use daemon::local_ipc::EventPublisher;
use git2::{BranchType, Oid, Repository, StatusOptions};
use state_engine::{Event, Transition, transition};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const VERIFY_DEADLINE: Duration = Duration::from_secs(300);
const OUTPUT_DRAIN_DEADLINE: Duration = Duration::from_millis(500);
const OUTPUT_LIMIT: usize = 2048;

// Always drain both pipes concurrently, including after the capture limit, so
// a verbose verifier cannot block on a full pipe. Abort on cancellation as
// descendants may retain the pipe indefinitely.
struct OutputCapture(JoinHandle<io::Result<Vec<u8>>>);

impl OutputCapture {
    fn start(mut stream: impl AsyncRead + Unpin + Send + 'static) -> Self {
        Self(tokio::spawn(async move {
            let mut captured = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    return Ok(captured);
                }
                let remaining = OUTPUT_LIMIT - captured.len();
                captured.extend_from_slice(&buf[..n.min(remaining)]);
            }
        }))
    }

    async fn finish(&mut self) -> Vec<u8> {
        match timeout(OUTPUT_DRAIN_DEADLINE, &mut self.0).await {
            Ok(Ok(Ok(bytes))) => bytes,
            _ => Vec::new(),
        }
    }
}

impl Drop for OutputCapture {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct Lanes {
    workspace: PathBuf,
    base: String,
    verifier: Vec<String>,
    ticket: TaskTicket,
    verification_attempts: u8,
    retry_max: u8,
    attempted_prompt: Option<String>,
    delivered_row: Option<usize>,
}

impl Lanes {
    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            workspace: PathBuf::new(),
            base: String::new(),
            verifier: vec![],
            ticket: new_ticket("T-23", "fixture", "ticket".into()),
            verification_attempts: 0,
            retry_max: 0,
            attempted_prompt: None,
            delivered_row: None,
        }
    }

    pub(super) fn load(workspace: &Path, ticket: &str, harness: &str) -> io::Result<Option<Self>> {
        let config = ProjectConfig::load(workspace).map_err(io::Error::other)?;
        let Some(verify_cmd) = config.verify_cmd else {
            return Ok(None);
        };
        let verifier = shell_words::split(&verify_cmd).map_err(io::Error::other)?;
        if verifier.first().is_none_or(|binary| binary.is_empty()) {
            return Err(invalid("verify_cmd must name an executable"));
        }
        let repo = Repository::open(workspace).map_err(io::Error::other)?;
        let branch_name = local_head(&repo)?.0;
        Ok(Some(Self {
            workspace: workspace.to_owned(),
            base: config.base_branch,
            verifier,
            ticket: new_ticket(ticket, harness, branch_name),
            verification_attempts: 0,
            retry_max: config.retry_max,
            attempted_prompt: None,
            delivered_row: None,
        }))
    }

    pub(super) fn publish(&self, events: &EventPublisher) -> io::Result<()> {
        events.publish_current_ticket(self.ticket.clone())
    }

    pub(super) fn update_diff(
        &mut self,
        diff: TicketDiff,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.ticket.diff = diff;
        self.publish(events)
    }

    pub(super) fn observe_prompt(
        &mut self,
        line: Option<(usize, String)>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let text = line.as_ref().map(|(_, text)| text.trim());
        // Re-observing the spent prompt is not a new approval. An identical
        // prompt on another settled row can be new only after a full delivery;
        // never use movement alone to clear an uncertain write.
        if self.attempted_prompt.as_deref().is_some_and(|prompt| {
            text != Some(prompt)
                || self
                    .delivered_row
                    .is_some_and(|previous| line.as_ref().is_some_and(|(row, _)| *row != previous))
        }) {
            self.attempted_prompt = None;
            self.delivered_row = None;
        }
        if !matches!(self.ticket.lane, TicketLane::Working { .. }) {
            return Ok(());
        }
        let prompt = text.filter(|line| line.ends_with("[y/N]"));
        if let Some(prompt) = prompt
            && self.attempted_prompt.as_deref() != Some(prompt)
        {
            let decision = transition(
                Some(&self.ticket.lane),
                &Event::Permission {
                    reason: prompt.to_owned(),
                    pending_command: None,
                },
            )
            .expect("prompt is only observed while working");
            self.apply_transition(decision, events)?;
        }
        Ok(())
    }

    pub(super) fn awaiting_approval(&self) -> bool {
        matches!(self.ticket.lane, TicketLane::NeedsYou { .. })
    }

    /// Clear an old approval as soon as its prompt is no longer visible.
    pub(super) fn invalidate_changed_prompt(
        &mut self,
        line: Option<&str>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if let TicketLane::NeedsYou { reason, .. } = &self.ticket.lane
            && line.map(str::trim) != Some(reason.as_str())
        {
            let decision = transition(Some(&self.ticket.lane), &Event::PromptInvalidated)
                .expect("only an approval can be invalidated");
            self.apply_transition(decision, events)?;
        }
        Ok(())
    }

    pub(super) fn approval(&mut self) -> Option<Transition> {
        let TicketLane::NeedsYou { reason, .. } = &self.ticket.lane else {
            return None;
        };
        if self.attempted_prompt.as_deref() == Some(reason) {
            return None;
        }
        let decision = transition(Some(&self.ticket.lane), &Event::Approve)?;
        // Reserve before writing: even an error or cancellation may have delivered bytes.
        self.attempted_prompt = Some(reason.clone());
        self.delivered_row = None;
        Some(decision)
    }

    pub(super) fn approval_delivered(
        &mut self,
        decision: Transition,
        row: usize,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.delivered_row = Some(row);
        self.apply_transition(decision, events)
    }

    pub(super) fn apply_transition(
        &mut self,
        decision: Transition,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.ticket.lane = decision.lane;
        self.publish(events)
    }

    pub(super) fn retries_enabled(&self) -> bool {
        self.retry_max > 0
    }

    pub(super) fn retry_delivered(
        &mut self,
        decision: Transition,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.attempted_prompt = None;
        self.delivered_row = None;
        self.apply_transition(decision, events)
    }

    pub(super) async fn complete(
        &mut self,
        exit: &PtyExitOutcome,
        events: &EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<Option<Transition>> {
        if exit != &(PtyExitOutcome::Exited { code: 0 }) {
            return self.fail("worker did not exit successfully", events);
        }
        if self.awaiting_approval() {
            return self.fail("worker exited with an unanswered approval", events);
        }
        tokio::pin!(shutdown);
        let before = tokio::select! {
            biased;
            () = &mut shutdown => return self.fail("verification cancelled by daemon shutdown", events),
            inspection = self.inspect_async() => match inspection {
                Ok(diff) => diff,
                Err(error) => return self.fail(&error.to_string(), events),
            },
        };
        self.ticket.diff = before.diff;
        let mut decision = transition(
            Some(&self.ticket.lane),
            &Event::AgentFinished {
                verifier: "project verify_cmd".into(),
            },
        )
        .ok_or_else(|| io::Error::other("invalid lane before verification"))?;
        let attempt = self
            .verification_attempts
            .checked_add(1)
            .ok_or_else(|| io::Error::other("verification attempt counter exhausted"))?;
        if let TicketLane::InReview { attempt: value, .. } = &mut decision.lane {
            *value = attempt;
        }
        self.verification_attempts = attempt;
        self.apply_transition(decision, events)?;
        tokio::select! {
            biased;
            () = &mut shutdown => return self.fail("verification cancelled by daemon shutdown", events),
            () = std::future::ready(()) => (),
        }
        let mut child = match Command::new(&self.verifier[0])
            .args(&self.verifier[1..])
            .current_dir(&self.workspace)
            .env("FLEET_TICKET_ID", &self.ticket.id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return self.fail(&format!("cannot start verifier: {error}"), events),
        };
        let mut stdout = OutputCapture::start(child.stdout.take().expect("piped stdout"));
        let mut stderr = OutputCapture::start(child.stderr.take().expect("piped stderr"));
        let outcome = tokio::select! {
            biased;
            () = &mut shutdown => None,
            status = timeout(VERIFY_DEADLINE, child.wait()) => Some(status),
        };
        match outcome {
            None => {
                child.kill().await?;
                return self.fail("verification cancelled by daemon shutdown", events);
            }
            Some(Err(_)) => {
                child.kill().await?;
                return self.fail("verification timed out", events);
            }
            Some(Ok(Err(error))) => {
                return self.fail(&format!("cannot wait for verifier: {error}"), events);
            }
            Some(Ok(Ok(status))) if !status.success() => {
                let (out, err) = tokio::join!(stdout.finish(), stderr.finish());
                if self.retry_max == 0 {
                    return self.fail(&format!("verification failed: {status}"), events);
                }
                let feedback = format!(
                    "Verifier {status}. stdout: {} stderr: {}",
                    String::from_utf8_lossy(&out),
                    String::from_utf8_lossy(&err),
                );
                let decision = transition(
                    Some(&self.ticket.lane),
                    &Event::VerificationFailed {
                        feedback,
                        max_retries: self.retry_max,
                    },
                )
                .ok_or_else(|| io::Error::other("invalid lane after verifier failure"))?;
                if !matches!(decision.effect, state_engine::Effect::ResumeWithFeedback(_)) {
                    self.apply_transition(decision, events)?;
                    return Ok(None);
                }
                let after = tokio::select! {
                    biased;
                    () = &mut shutdown => return self.fail("retry cancelled by daemon shutdown", events),
                    inspection = self.inspect_async() => match inspection {
                        Ok(diff) => diff,
                        Err(error) => return self.fail(&error.to_string(), events),
                    },
                };
                if before.head != after.head || before.base != after.base {
                    return self.fail("branch or base changed during failed verification", events);
                }
                return Ok(Some(decision));
            }
            Some(Ok(Ok(_))) => (),
        }
        let after = tokio::select! {
            biased;
            () = &mut shutdown => return self.fail("verification cancelled by daemon shutdown", events),
            inspection = self.inspect_async() => match inspection {
                Ok(diff) => diff,
                Err(error) => return self.fail(&error.to_string(), events),
            },
        };
        if before.head != after.head || before.base != after.base {
            return self.fail("branch or base changed during verification", events);
        }
        // Both inspections establish a clean, non-empty candidate; the head
        // and base equality check above ensures verification covered that candidate.
        let decision = transition(
            Some(&self.ticket.lane),
            &Event::VerificationPassed {
                clean: true,
                non_empty: true,
            },
        )
        .ok_or_else(|| io::Error::other("invalid lane after verification"))?;
        self.apply_transition(decision, events)?;
        Ok(None)
    }

    async fn inspect_async(&self) -> io::Result<Candidate> {
        let (workspace, base, branch) = (
            self.workspace.clone(),
            self.base.clone(),
            self.ticket.branch_name.clone(),
        );
        tokio::task::spawn_blocking(move || inspect(&workspace, &base, &branch))
            .await
            .map_err(io::Error::other)?
    }

    pub(super) fn fail(
        &mut self,
        message: &str,
        events: &EventPublisher,
    ) -> io::Result<Option<Transition>> {
        self.ticket.lane = TicketLane::Failed {
            error: message.chars().take(512).collect(),
        };
        self.publish(events)?;
        Ok(None)
    }
}

pub(super) fn new_ticket(ticket: &str, harness: &str, branch_name: String) -> TaskTicket {
    TaskTicket {
        id: ticket.to_owned(),
        parent_id: None,
        title: ticket.to_owned(),
        harness_id: harness.to_owned(),
        branch_name,
        lane: transition(None, &Event::Create)
            .expect("creation has no preconditions")
            .lane,
        diff: TicketDiff {
            added: 0,
            removed: 0,
            files_changed: 0,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.0,
            cache_hit_ratio: 0.0,
        },
    }
}

fn local_head(repo: &Repository) -> io::Result<(String, Oid)> {
    let head = repo.head().map_err(io::Error::other)?;
    if !head.is_branch() {
        return Err(invalid("ticket workspace must be on a local branch"));
    }
    Ok((
        head.shorthand().map_err(io::Error::other)?.to_owned(),
        head.target()
            .ok_or_else(|| invalid("ticket branch has no commit"))?,
    ))
}

struct Candidate {
    head: Oid,
    base: Oid,
    diff: TicketDiff,
}

fn inspect(workspace: &Path, base: &str, expected_branch: &str) -> io::Result<Candidate> {
    let repo = Repository::open(workspace).map_err(io::Error::other)?;
    let (branch, head) = local_head(&repo)?;
    if branch != expected_branch || branch == base {
        return Err(invalid("the ticket must remain on its own local branch"));
    }
    let statuses = repo
        .statuses(Some(StatusOptions::new().include_untracked(true)))
        .map_err(io::Error::other)?;
    if !statuses.is_empty() {
        return Err(invalid("ticket worktree is not clean"));
    }
    let base = repo
        .find_branch(base, BranchType::Local)
        .map_err(io::Error::other)?;
    let base = base
        .get()
        .target()
        .ok_or_else(|| invalid("the base must point directly to a local commit"))?;
    if !repo
        .graph_descendant_of(head, base)
        .map_err(io::Error::other)?
    {
        return Err(invalid(
            "ticket branch must contain new commits on the configured base",
        ));
    }
    let tree = |commit| repo.find_commit(commit)?.tree();
    let before = tree(base).map_err(io::Error::other)?;
    let after = tree(head).map_err(io::Error::other)?;
    let diff = repo
        .diff_tree_to_tree(Some(&before), Some(&after), None)
        .map_err(io::Error::other)?;
    let stats = diff.stats().map_err(io::Error::other)?;
    if stats.files_changed() == 0 {
        return Err(invalid("ticket branch has no changes to merge"));
    }
    Ok(Candidate {
        head,
        base,
        diff: TicketDiff {
            added: stats.insertions() as u64,
            removed: stats.deletions() as u64,
            files_changed: stats.files_changed() as u64,
        },
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn capture_drains_beyond_limit_and_bounds_retained_output() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut capture = OutputCapture::start(reader);
        let write = tokio::spawn(async move {
            writer
                .write_all(&vec![b'x'; OUTPUT_LIMIT * 8])
                .await
                .unwrap();
        });
        timeout(Duration::from_secs(2), write)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(capture.finish().await, vec![b'x'; OUTPUT_LIMIT]);
    }

    #[tokio::test]
    async fn capture_does_not_wait_forever_for_inherited_pipe() {
        let (_writer, reader) = tokio::io::duplex(64);
        let mut capture = OutputCapture::start(reader);
        assert!(
            timeout(Duration::from_secs(2), capture.finish())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
