//! The single-session approval and verification path exercised by AFM-25.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::local_ipc::EventPublisher;
use core_protocol::{
    ProjectConfig, PtyExitOutcome, RequestError, TaskTicket, TicketDiff, TicketLane,
    TicketTelemetry,
};
use git2::{BranchType, Oid, Repository, StatusOptions};
use state_engine::{Event, PtyPromptDetector, Transition, transition};
use tokio::process::Command;
use tokio::time::timeout;

static PROMPT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const VERIFY_DEADLINE: Duration = Duration::from_secs(300);

pub(super) struct Lanes {
    workspace: PathBuf,
    base: String,
    verifier: Vec<String>,
    passive_detection: bool,
    ticket: TaskTicket,
    pub(super) prompt_detector: PtyPromptDetector,
    attempted_prompt: Option<String>,
    delivered_row: Option<usize>,
    hook_pending: bool,
    hook_prompt: Option<(usize, String)>,
}

impl Lanes {
    #[cfg(all(test, unix))]
    pub(super) fn fixture() -> Self {
        Self {
            workspace: PathBuf::new(),
            base: String::new(),
            verifier: vec![],
            passive_detection: true,
            ticket: initial_ticket("T-23", "fixture", "ticket".into(), "T-23", None),
            prompt_detector: PtyPromptDetector::new(None).unwrap(),
            attempted_prompt: None,
            delivered_row: None,
            hook_pending: false,
            hook_prompt: None,
        }
    }

    pub(super) fn load(
        workspace: &Path,
        ticket: &str,
        harness: &str,
        prompt_patterns: Option<&[String]>,
        verify_cmd_override: Option<&str>,
    ) -> io::Result<Option<Self>> {
        let config = ProjectConfig::load_with_reader(
            workspace,
            crate::project_state::read_regular_config_file,
        )
        .map_err(io::Error::other)?;
        let effective_verify_cmd = verify_cmd_override.or(config.verify_cmd.as_deref());
        let verifier = effective_verify_cmd
            .map(shell_words::split)
            .transpose()
            .map_err(io::Error::other)?
            .unwrap_or_default();
        if effective_verify_cmd.is_some() && verifier.first().is_none_or(|binary| binary.is_empty())
        {
            return Err(invalid("verify_cmd must name an executable"));
        }
        let branch_name = if verifier.is_empty() {
            ticket.to_owned()
        } else {
            let repo = Repository::open(workspace).map_err(io::Error::other)?;
            local_head(&repo)?.0
        };
        let prompt_detector = PtyPromptDetector::new(prompt_patterns).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid prompt_patterns for {harness}: {error}"),
            )
        })?;
        Ok(Some(Self {
            workspace: workspace.to_owned(),
            base: config.base_branch,
            verifier,
            passive_detection: effective_verify_cmd.is_some(),
            ticket: initial_ticket(ticket, harness, branch_name, ticket, None),
            prompt_detector,
            attempted_prompt: None,
            delivered_row: None,
            hook_pending: false,
            hook_prompt: None,
        }))
    }

    pub(super) fn set_title(&mut self, title: &str) {
        self.ticket.title = title.to_owned();
    }

    pub(super) fn set_branch(&mut self, branch: String) {
        self.ticket.branch_name = branch;
    }

    pub(super) fn restore_metadata(&mut self, prior: &TaskTicket, branch: String) {
        self.ticket.parent_id = prior.parent_id.clone();
        self.ticket.title = prior.title.clone();
        self.ticket.branch_name = branch;
        self.ticket.worktree_path = prior.worktree_path.clone();
        self.ticket.detached = false;
        self.ticket.lane = TicketLane::Working {
            activity_summary: None,
        };
        self.ticket.diff = prior.diff;
        self.ticket.telemetry = prior.telemetry;
    }

    pub(super) fn set_parent_id(&mut self, parent_id: Option<&str>) {
        self.ticket.parent_id = parent_id.map(str::to_owned);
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
        if !self.passive_detection {
            return Ok(());
        }
        let text = line.as_ref().map(|(_, text)| text.trim());
        if self.hook_pending {
            // Passive output can corroborate a PTY approval, but it cannot
            // replace a hook's reason or put the ticket back into Working.
            self.hook_prompt = line.filter(|(_, text)| self.prompt_detector.matches(text.trim()));
            return Ok(());
        }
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
        let prompt = text.filter(|line| self.prompt_detector.matches(line));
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

    pub(super) fn observe_hook_permission(
        &mut self,
        reason: &str,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let replaced = transition(Some(&self.ticket.lane), &Event::PromptInvalidated);
        let current = replaced
            .as_ref()
            .map_or(&self.ticket.lane, |step| &step.lane);
        if let Some(decision) = transition(
            Some(current),
            &Event::Permission {
                reason: reason.into(),
                pending_command: None,
            },
        ) {
            self.hook_pending = true;
            self.hook_prompt = None;
            self.apply_transition(decision, events)?;
        }
        Ok(())
    }

    pub(super) fn awaiting_approval(&self) -> bool {
        matches!(self.ticket.lane, TicketLane::NeedsYou { .. })
    }

    pub(super) fn awaiting_hook_approval(&self) -> bool {
        self.hook_pending
    }

    /// Release an unmatched hook alert by its current ID without writing to the PTY.
    pub(super) fn dismiss_hook_prompt(
        &mut self,
        prompt_id: &str,
        visible: Option<&str>,
        events: &EventPublisher,
    ) -> Result<(), RequestError> {
        // Check the current viewport even if its quiet-period scan is still pending.
        if !self.hook_pending
            || self.prompt_id() != Some(prompt_id)
            || self.hook_prompt.is_some()
            || visible.is_some_and(|line| self.prompt_detector.matches(line.trim()))
        {
            return Err(RequestError::InvalidRequest);
        }
        self.prompt_detector.clear_scan();
        self.clear_prompt(events)
            .map_err(|_| RequestError::SessionIo)
    }

    /// Clear an old approval as soon as its prompt is no longer visible.
    pub(super) fn invalidate_changed_prompt(
        &mut self,
        line: Option<&str>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let changed = if self.hook_pending {
            self.hook_prompt
                .as_ref()
                .is_some_and(|(_, prompt)| line != Some(prompt))
        } else {
            matches!(&self.ticket.lane, TicketLane::NeedsYou { reason, .. }
                if line.map(str::trim) != Some(reason.as_str()))
        };
        if changed {
            // A corroborated hook must never authorize a different prompt.
            self.clear_prompt(events)?;
        }
        Ok(())
    }

    fn clear_prompt(&mut self, events: &EventPublisher) -> io::Result<()> {
        self.hook_pending = false;
        self.hook_prompt = None;
        let decision = transition(Some(&self.ticket.lane), &Event::PromptInvalidated)
            .expect("only an approval can be invalidated");
        self.apply_transition(decision, events)
    }

    pub(super) fn prompt_id(&self) -> Option<&str> {
        match &self.ticket.lane {
            TicketLane::NeedsYou { prompt_id, .. } => prompt_id.as_deref(),
            _ => None,
        }
    }

    pub(super) fn approval(
        &mut self,
        prompt_id: &str,
        visible: &(usize, String),
    ) -> Option<Transition> {
        if self.prompt_id() != Some(prompt_id) {
            return None;
        }
        let TicketLane::NeedsYou { reason, .. } = &self.ticket.lane else {
            return None;
        };
        let prompt = if self.hook_pending {
            (self.hook_prompt.as_ref() == Some(visible)).then_some(visible.1.trim())?
        } else {
            reason.as_str()
        };
        if self.attempted_prompt.as_deref() == Some(prompt) {
            return None;
        }
        let decision = transition(Some(&self.ticket.lane), &Event::Approve)?;
        // Reserve before writing: even an error or cancellation may have delivered bytes.
        self.attempted_prompt = Some(prompt.into());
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
        self.hook_pending = false;
        self.hook_prompt = None;
        self.apply_transition(decision, events)
    }

    pub(super) fn is_working(&self) -> bool {
        matches!(self.ticket.lane, TicketLane::Working { .. })
    }

    pub(super) fn plan_reply(&self, normalized: &str) -> Option<Transition> {
        transition(
            Some(&self.ticket.lane),
            &Event::Reply(normalized.to_owned()),
        )
    }

    pub(super) fn reply_delivered(
        &mut self,
        decision: Transition,
        visible: Option<(usize, String)>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let prompt = match &self.ticket.lane {
            TicketLane::NeedsYou { reason, .. } => Some(reason.clone()),
            _ => None,
        };
        if self.hook_pending {
            if let Some((row, _)) = visible
                .as_ref()
                .filter(|v| self.hook_prompt.as_ref() == Some(v))
            {
                self.delivered_row = Some(*row);
                self.attempted_prompt = Some(visible.as_ref().unwrap().1.trim().to_owned());
            }
        } else if let (Some(reason), Some((row, text))) = (prompt, visible)
            && text.trim() == reason
        {
            self.delivered_row = Some(row);
            self.attempted_prompt = Some(reason);
        }
        self.hook_pending = false;
        self.hook_prompt = None;
        self.prompt_detector.clear_scan();
        self.apply_transition(decision, events)
    }

    pub(super) fn apply_transition(
        &mut self,
        mut decision: Transition,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if let TicketLane::NeedsYou { prompt_id, .. } = &mut decision.lane {
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let sequence = PROMPT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            *prompt_id = Some(format!("{time}-{}-{sequence}", std::process::id()));
        }
        self.ticket.lane = decision.lane;
        self.publish(events)
    }

    pub(super) async fn complete(
        mut self,
        exit: &PtyExitOutcome,
        events: &EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        if self.verifier.is_empty() {
            return Ok(());
        }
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
        let decision = transition(
            Some(&self.ticket.lane),
            &Event::AgentFinished {
                verifier: "project verify_cmd".into(),
            },
        )
        .ok_or_else(|| io::Error::other("invalid lane before verification"))?;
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
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return self.fail(&format!("cannot start verifier: {error}"), events),
        };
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
                return self.fail(&format!("verification failed: {status}"), events);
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
        self.apply_transition(decision, events)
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

    fn fail(mut self, message: &str, events: &EventPublisher) -> io::Result<()> {
        self.ticket.lane = TicketLane::Failed {
            error: message.chars().take(512).collect(),
        };
        self.publish(events)
    }
}

pub(super) fn initial_ticket(
    ticket: &str,
    harness: &str,
    branch_name: String,
    title: &str,
    parent_id: Option<&str>,
) -> TaskTicket {
    TaskTicket {
        id: ticket.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        title: title.to_owned(),
        harness_id: harness.to_owned(),
        branch_name,
        worktree_path: None,
        detached: false,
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
