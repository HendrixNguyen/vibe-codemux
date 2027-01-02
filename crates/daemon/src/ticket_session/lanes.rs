//! The single-session approval and verification path exercised by AFM-25.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::artifact_writer::{self, DiffSnapshotMetadata, PublishedDiffSnapshot};
use crate::diff_watcher::{self, DiffSnapshot, ManagedHookFilter, Registration};
use crate::goldfish_review::{GOLDFISH_REVIEW_LABEL, ReviewOutcome};
use crate::local_ipc::EventPublisher;
use crate::verifier::{self, PostCheck, VerifyReport, VerifyRequest, VerifyStatus};
use core_protocol::{
    CreateTicketMode, ProjectConfig, PtyExitOutcome, RequestError, TaskTicket, TicketDiff,
    TicketLane, TicketTelemetry,
};
use git2::{BranchType, Oid, Repository};
use state_engine::{
    AutoFixInput, Event, Lifecycle, PtyPromptDetector, Transition, format_autofix_prompt,
    format_exhaustion_error, frame_bracketed_paste, transition,
};
use tokio::sync::watch;

static PROMPT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const IDLE_NO_CHANGES: &str = "Idle — no changes to verify";
const EMPTY_EXIT_REASON: &str = "No changes detected — verification skipped";

pub(super) enum PendingResult {
    Verify(Box<VerifyReport>),
    Review(Box<Result<ReviewOutcome, String>>),
}

pub(super) struct PendingVerify {
    pub(super) attempt: u8,
    cancel: Option<tokio::sync::watch::Sender<bool>>,
    pub(super) handle: tokio::task::JoinHandle<PendingResult>,
}

pub(super) enum PostExitCancel {
    Shutdown,
    Abort,
}

async fn await_or_cancel(
    mut pending: PendingVerify,
    cancel: impl Future<Output = PostExitCancel>,
) -> Result<PendingResult, PostExitCancel> {
    let mut handle = pending.handle;
    tokio::select! {
        biased;
        reason = cancel => {
            if let Some(tx) = pending.cancel.take() {
                let _ = tx.send(true);
            }
            let _ = handle.await;
            Err(reason)
        }
        res = &mut handle => match res {
            Ok(result) => Ok(result),
            Err(err) => Ok(PendingResult::Verify(Box::new(VerifyReport {
                outcome: crate::verifier::VerifyOutcome {
                    status: VerifyStatus::SpawnFailed(format!("verification task failed: {err}")),
                    attempt: pending.attempt,
                    log_path: None,
                    log_truncated: false,
                    head: crate::verifier::HeadBuffer::default(),
                    tail: crate::verifier::TailBuffer::default(),
                    total_output_bytes: 0,
                    elapsed: Duration::ZERO,
                },
                post: None,
            }))),
        },
    }
}

impl PendingVerify {
    pub(super) async fn cancel(mut self) -> Option<PendingResult> {
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(true);
        }
        self.handle.await.ok()
    }
}

#[derive(Clone)]
struct SnapshotSource {
    workspace: PathBuf,
    base: String,
    branch: String,
    registration: Option<Registration>,
    managed_hook: Option<ManagedHookFilter>,
}

impl SnapshotSource {
    fn capture(&self) -> io::Result<DiffSnapshot> {
        match &self.registration {
            Some(registration) => registration.capture_snapshot(),
            None => diff_watcher::capture_standalone_snapshot(
                &self.workspace,
                &self.base,
                &self.branch,
                self.managed_hook.as_ref(),
            ),
        }
    }
}

pub(super) struct Lanes {
    workspace: PathBuf,
    base: String,
    verify_cmd: Option<String>,
    verify_timeout: Duration,
    max_retries: u8,
    review_snapshot: Option<DiffSnapshot>,
    verification_attempt: Option<u8>,
    passive_detection: bool,
    mode: CreateTicketMode,
    lifecycle: Lifecycle,
    registration: Option<Registration>,
    managed_hook: Option<ManagedHookFilter>,
    ticket: TaskTicket,
    pub(super) prompt_detector: PtyPromptDetector,
    attempted_prompt: Option<String>,
    delivered_row: Option<usize>,
    hook_pending: bool,
    hook_prompt: Option<(usize, String)>,
    goldfish: Option<crate::goldfish_review::ReviewPlan>,
}

pub(super) struct LoopbackRequest {
    pub(super) attempt: u8,
    pub(super) retryable: bool,
    pub(super) prompt: String,
    pub(super) exhaustion_error: String,
}

pub(super) struct LoopbackPlan {
    pub(super) event: Event,
    pub(super) decision: Transition,
    pub(super) pty_frame: Vec<u8>,
    pub(super) prompt: String,
    pub(super) exhaustion_error: String,
}

pub(super) enum LoopbackDecision {
    Retry(Box<LoopbackPlan>),
    Exhausted,
}

pub(super) enum VerificationOutcome {
    Passed,
    Failed,
    Retry(Box<LoopbackPlan>),
    Next(PendingVerify),
}

pub(super) enum CompleteOutcome {
    Done,
    Retry(Box<LoopbackPlan>),
}

pub(super) struct StopScanInput {
    ticket_id: String,
    source: SnapshotSource,
    artifact_root: Option<PathBuf>,
}

impl StopScanInput {
    pub(super) fn scan(self) -> io::Result<StopScanResult> {
        let snapshot = self.source.capture()?;
        let existing_max_attempt = match self.artifact_root.as_deref() {
            Some(root) => artifact_writer::highest_diff_attempt(root, &self.ticket_id)?,
            None => 0,
        };
        Ok(StopScanResult {
            snapshot,
            existing_max_attempt,
        })
    }
}

pub(super) struct StopScanResult {
    pub(super) snapshot: DiffSnapshot,
    pub(super) existing_max_attempt: u8,
}

pub(super) struct StopPublishPlan {
    artifact_root: PathBuf,
    ticket_id: String,
    patch: Vec<u8>,
    metadata: DiffSnapshotMetadata,
    pub(super) event: Event,
    pub(super) decision: Transition,
    pub(super) diff: TicketDiff,
}

impl StopPublishPlan {
    pub(super) fn spawn_publish(
        self,
    ) -> (
        tokio::task::JoinHandle<io::Result<PublishedDiffSnapshot>>,
        Event,
        Transition,
        TicketDiff,
    ) {
        let Self {
            artifact_root,
            ticket_id,
            patch,
            metadata,
            event,
            decision,
            diff,
        } = self;
        let handle = tokio::task::spawn_blocking(move || {
            artifact_writer::publish_diff_snapshot(&artifact_root, &ticket_id, &patch, &metadata)
        });
        (handle, event, decision, diff)
    }
}

impl Lanes {
    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        let ticket = initial_ticket("T-23", "fixture", "ticket".into(), "T-23", None);
        let lifecycle = Lifecycle::from_state(ticket.lane.clone(), 0);
        Self {
            workspace: PathBuf::new(),
            base: String::new(),
            verify_cmd: None,
            verify_timeout: Duration::from_secs(300),
            max_retries: core_protocol::DEFAULT_MAX_RETRIES as u8,
            review_snapshot: None,
            verification_attempt: None,
            passive_detection: true,
            mode: CreateTicketMode::Interactive,
            lifecycle,
            registration: None,
            managed_hook: None,
            ticket,
            prompt_detector: PtyPromptDetector::new(None).unwrap(),
            attempted_prompt: None,
            delivered_row: None,
            hook_pending: false,
            hook_prompt: None,
            goldfish: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn load(
        workspace: &Path,
        ticket: &str,
        harness: &str,
        prompt_patterns: Option<&[String]>,
        verify_cmd_override: Option<&str>,
        mode: CreateTicketMode,
        goldfish_review: bool,
        max_retries_override: Option<u32>,
        probed_harnesses: Option<
            &std::collections::BTreeMap<String, core_protocol::ProjectHarness>,
        >,
    ) -> io::Result<Option<Self>> {
        let config = ProjectConfig::load_with_reader(
            workspace,
            crate::project_state::read_regular_config_file,
        )
        .map_err(io::Error::other)?;
        if config.verify_timeout_secs == 0 {
            return Err(invalid("verify_timeout_secs must be at least 1"));
        }
        let effective_max_retries =
            max_retries_override.unwrap_or_else(|| config.effective_max_retries());
        let max_retries = u8::try_from(effective_max_retries)
            .map_err(|_| invalid("max_retries must be at most 255"))?;
        let effective_verify_cmd = verify_cmd_override.or(config.verify_cmd.as_deref());
        if effective_verify_cmd.is_some_and(|cmd| cmd.trim().is_empty()) {
            return Err(invalid("verify_cmd must not be blank"));
        }
        let verify_cmd = effective_verify_cmd.map(str::to_owned);
        let branch_name = if verify_cmd.is_none() {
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
        let goldfish = (goldfish_review || config.goldfish_review)
            .then(|| {
                crate::goldfish_review::ReviewPlan::resolve(
                    workspace,
                    harness,
                    config.reviewer_harness.as_deref(),
                    probed_harnesses,
                )
            })
            .transpose()?;
        let ticket = initial_ticket(ticket, harness, branch_name, ticket, None);
        let lifecycle = Lifecycle::from_state(ticket.lane.clone(), 0);
        Ok(Some(Self {
            workspace: workspace.to_owned(),
            base: config.base_branch,
            verify_cmd: verify_cmd.clone(),
            verify_timeout: Duration::from_secs(config.verify_timeout_secs),
            max_retries,
            review_snapshot: None,
            verification_attempt: None,
            passive_detection: verify_cmd.is_some(),
            mode,
            lifecycle,
            registration: None,
            managed_hook: None,
            ticket,
            prompt_detector,
            attempted_prompt: None,
            delivered_row: None,
            hook_pending: false,
            hook_prompt: None,
            goldfish,
        }))
    }

    pub(super) fn set_registration(&mut self, registration: Registration) {
        self.registration = Some(registration);
    }

    pub(super) fn set_managed_hook(&mut self, filter: Option<ManagedHookFilter>) {
        self.managed_hook = filter;
    }

    pub(super) fn set_title(&mut self, title: &str) {
        self.ticket.title = title.to_owned();
    }

    pub(super) fn set_branch(&mut self, branch: String) {
        self.ticket.branch_name = branch;
    }

    pub(super) fn restore_metadata(&mut self, prior: &TaskTicket, branch: String) {
        if let TicketLane::InReview { attempt, .. } = prior.lane {
            self.lifecycle.advance_attempts_to(attempt);
        }
        self.lifecycle.reset_to_working();
        self.ticket.parent_id = prior.parent_id.clone();
        self.ticket.title = prior.title.clone();
        self.ticket.branch_name = branch;
        self.ticket.worktree_path = prior.worktree_path.clone();
        self.ticket.detached = false;
        self.ticket.lane = self
            .lifecycle
            .lane()
            .cloned()
            .unwrap_or(TicketLane::Working {
                activity_summary: None,
            });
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
            let event = Event::Permission {
                reason: prompt.to_owned(),
                pending_command: None,
            };
            let decision = self
                .lifecycle
                .plan(&event)
                .expect("prompt is only observed while working");
            self.apply_lifecycle_transition(&event, decision, events)?;
        }
        Ok(())
    }

    pub(super) fn observe_hook_permission(
        &mut self,
        reason: &str,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if let Some(inv) = self.lifecycle.plan(&Event::PromptInvalidated) {
            let _ = self.lifecycle.commit(&Event::PromptInvalidated, inv);
        }
        let event = Event::Permission {
            reason: reason.into(),
            pending_command: None,
        };
        if let Some(decision) = self.lifecycle.plan(&event) {
            self.hook_pending = true;
            self.hook_prompt = None;
            self.apply_lifecycle_transition(&event, decision, events)?;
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
        let event = Event::PromptInvalidated;
        let decision = self
            .lifecycle
            .plan(&event)
            .expect("only an approval can be invalidated");
        self.apply_lifecycle_transition(&event, decision, events)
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
        let decision = self.lifecycle.plan(&Event::Approve)?;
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
        self.apply_lifecycle_transition(&Event::Approve, decision, events)
    }

    pub(super) fn is_working(&self) -> bool {
        matches!(self.ticket.lane, TicketLane::Working { .. })
    }

    pub(super) fn plan_reply(&self, normalized: &str) -> Option<Transition> {
        self.lifecycle.plan(&Event::Reply(normalized.to_owned()))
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
        let reply_text = match &decision.effect {
            state_engine::Effect::WritePty(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            _ => String::new(),
        };
        self.apply_lifecycle_transition(&Event::Reply(reply_text), decision, events)
    }

    fn verifier_label(&self) -> String {
        if self.verify_cmd.is_none() {
            "pending verifier".into()
        } else {
            "project verify_cmd".into()
        }
    }

    fn snapshot_source(&self) -> SnapshotSource {
        SnapshotSource {
            workspace: self.workspace.clone(),
            base: self.base.clone(),
            branch: self.ticket.branch_name.clone(),
            registration: self.registration.clone(),
            managed_hook: self.managed_hook.clone(),
        }
    }

    pub(super) fn prepare_stop_scan(
        &self,
        artifact_root: Option<PathBuf>,
    ) -> Option<StopScanInput> {
        if !self.is_working() {
            return None;
        }
        Some(self.stop_scan_input(artifact_root))
    }

    fn stop_scan_input(&self, artifact_root: Option<PathBuf>) -> StopScanInput {
        StopScanInput {
            ticket_id: self.ticket.id.clone(),
            source: self.snapshot_source(),
            artifact_root,
        }
    }

    pub(super) fn plan_stop_outcome(
        &mut self,
        scan: StopScanResult,
        artifact_root: Option<PathBuf>,
        events: &EventPublisher,
    ) -> io::Result<Option<StopPublishPlan>> {
        if !self.is_working() {
            return Ok(None);
        }
        let diff = scan.snapshot.ticket_diff();
        self.ticket.diff = diff;
        if scan.snapshot.stats.files_changed == 0 {
            let event = Event::AgentIdle {
                summary: IDLE_NO_CHANGES.into(),
            };
            let decision = self
                .lifecycle
                .plan(&event)
                .ok_or_else(|| io::Error::other("invalid lane for idle stop"))?;
            self.apply_lifecycle_transition(&event, decision, events)?;
            return Ok(None);
        }

        self.lifecycle
            .advance_attempts_to(scan.existing_max_attempt);
        let event = Event::AgentFinished {
            verifier: self.verifier_label(),
        };
        let decision = self
            .lifecycle
            .plan(&event)
            .ok_or_else(|| io::Error::other("invalid lane for InReview"))?;
        let TicketLane::InReview { attempt, .. } = decision.lane else {
            unreachable!("AgentFinished always produces InReview");
        };
        self.review_snapshot = Some(scan.snapshot.clone());

        if let Some(root) = artifact_root {
            Ok(Some(StopPublishPlan {
                artifact_root: root,
                ticket_id: self.ticket.id.clone(),
                patch: scan.snapshot.patch,
                metadata: DiffSnapshotMetadata {
                    base_oid: scan.snapshot.base_oid,
                    head_oid: scan.snapshot.head_oid,
                    dirty: scan.snapshot.dirty,
                    stats: diff,
                    attempt,
                },
                event,
                decision,
                diff,
            }))
        } else {
            self.apply_lifecycle_transition(&event, decision, events)?;
            Ok(None)
        }
    }

    pub(super) fn commit_stop_publish(
        &mut self,
        event: Event,
        decision: Transition,
        diff: TicketDiff,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if !self.is_working() {
            return Ok(());
        }
        self.ticket.diff = diff;
        self.apply_lifecycle_transition(&event, decision, events)
    }

    pub(super) fn note_stop_error(
        &mut self,
        error: &io::Error,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if !self.is_working() {
            return Ok(());
        }
        let summary: String = format!("Diff snapshot failed: {error}")
            .chars()
            .take(512)
            .collect();
        let event = Event::AgentIdle { summary };
        if let Some(decision) = self.lifecycle.plan(&event) {
            self.apply_lifecycle_transition(&event, decision, events)?;
        }
        Ok(())
    }

    fn apply_lifecycle_transition(
        &mut self,
        event: &Event,
        decision: Transition,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if !self.lifecycle.commit(event, decision.clone()) {
            return Err(io::Error::other("stale lifecycle transition"));
        }
        self.apply_transition(decision, matches!(event, Event::Permission { .. }), events)
    }

    pub(super) fn apply_transition(
        &mut self,
        mut decision: Transition,
        mint_prompt_id: bool,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if mint_prompt_id && let TicketLane::NeedsYou { prompt_id, .. } = &mut decision.lane {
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

    pub(super) fn start_verification(
        &mut self,
        artifact_root: Option<PathBuf>,
    ) -> Option<PendingVerify> {
        let TicketLane::InReview { attempt, .. } = self.ticket.lane else {
            return None;
        };
        let command = self.verify_cmd.clone()?;
        self.review_snapshot.as_ref()?;
        if self.verification_attempt == Some(attempt) {
            return None;
        }
        self.verification_attempt = Some(attempt);
        let req = VerifyRequest {
            command,
            cwd: self.workspace.clone(),
            ticket_id: self.ticket.id.clone(),
            attempt,
            timeout: self.verify_timeout,
            artifact_root,
        };
        let source = self.snapshot_source();
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let outcome = verifier::run(req, async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            let post = if outcome.status == VerifyStatus::Passed {
                let post_source = source.clone();
                let post_res = tokio::task::spawn_blocking(move || {
                    let after = post_source.capture().map_err(|e| e.to_string());
                    let candidate = inspect(
                        &post_source.workspace,
                        &post_source.base,
                        &post_source.branch,
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                    PostCheck { after, candidate }
                })
                .await;
                Some(match post_res {
                    Ok(post) => post,
                    Err(err) => PostCheck {
                        after: Err(err.to_string()),
                        candidate: Err(err.to_string()),
                    },
                })
            } else {
                None
            };
            PendingResult::Verify(Box::new(VerifyReport { outcome, post }))
        });
        Some(PendingVerify {
            attempt,
            cancel: Some(tx),
            handle,
        })
    }

    fn start_goldfish_review(
        &self,
        attempt: u8,
        artifact_root: Option<PathBuf>,
    ) -> Option<PendingVerify> {
        let review = self.goldfish.clone()?;
        let ticket_id = self.ticket.id.clone();
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let mut review_cancel = std::pin::pin!(async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            let outcome = review
                .run(
                    &ticket_id,
                    attempt,
                    artifact_root.as_deref(),
                    &mut review_cancel,
                )
                .await;
            PendingResult::Review(Box::new(outcome))
        });
        Some(PendingVerify {
            attempt,
            cancel: Some(tx),
            handle,
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn arm_pending_verify_for_test(
        &mut self,
        ticket_id: &str,
        workspace: &Path,
        verify_cmd: &str,
        attempt: u8,
    ) -> Option<PendingVerify> {
        self.ticket.id = ticket_id.to_owned();
        self.workspace = workspace.to_owned();
        self.verify_cmd = Some(verify_cmd.to_owned());
        self.set_in_review_for_test("verify_cmd", attempt);
        self.review_snapshot = Some(DiffSnapshot {
            base_oid: "1111111111111111111111111111111111111111".into(),
            head_oid: "2222222222222222222222222222222222222222".into(),
            dirty: false,
            stats: Default::default(),
            patch: Vec::new(),
        });
        self.start_verification(None)
    }

    #[cfg(all(test, unix))]
    pub(super) fn set_in_review_for_test(&mut self, verifier: &str, attempt: u8) {
        self.ticket.lane = TicketLane::InReview {
            verifier: verifier.to_owned(),
            attempt,
        };
        self.lifecycle = Lifecycle::from_state(self.ticket.lane.clone(), attempt);
    }

    pub(super) fn mode(&self) -> CreateTicketMode {
        self.mode
    }

    pub(super) fn has_verify_cmd(&self) -> bool {
        self.verify_cmd.is_some()
    }

    /// Shared loopback decision entry point for verifier failures and AFM-48 Goldfish critiques.
    pub(super) fn plan_loopback_or_fail(
        &mut self,
        req: LoopbackRequest,
        events: &EventPublisher,
    ) -> io::Result<LoopbackDecision> {
        if req.retryable && req.attempt < self.max_retries {
            let event = Event::VerificationFailed {
                feedback: req.prompt.clone(),
                max_retries: self.max_retries,
            };
            if let Some(decision) = self.lifecycle.plan(&event) {
                let pty_frame = frame_bracketed_paste(&req.prompt);
                return Ok(LoopbackDecision::Retry(Box::new(LoopbackPlan {
                    event,
                    decision,
                    pty_frame,
                    prompt: req.prompt,
                    exhaustion_error: req.exhaustion_error,
                })));
            }
        }
        let exhausted = Event::VerificationExhausted {
            error: req.exhaustion_error.clone(),
            max_retries: self.max_retries,
        };
        if let Some(decision) = self.lifecycle.plan(&exhausted) {
            self.apply_lifecycle_transition(&exhausted, decision, events)?;
        } else {
            self.fail(&req.exhaustion_error, events)?;
        }
        Ok(LoopbackDecision::Exhausted)
    }

    pub(super) fn commit_loopback(
        &mut self,
        plan: LoopbackPlan,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.review_snapshot = None;
        self.verification_attempt = None;
        self.hook_pending = false;
        self.hook_prompt = None;
        self.attempted_prompt = None;
        self.delivered_row = None;
        self.apply_lifecycle_transition(&plan.event, plan.decision, events)
    }

    pub(super) fn fail_loopback_delivery(
        &mut self,
        reason: &str,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.fail(reason, events)
    }

    pub(super) fn finish_pending(
        &mut self,
        result: PendingResult,
        events: &EventPublisher,
    ) -> io::Result<VerificationOutcome> {
        let TicketLane::InReview { attempt, .. } = self.ticket.lane else {
            return Ok(VerificationOutcome::Failed);
        };
        match result {
            PendingResult::Verify(report) => self.finish_verify_report(*report, attempt, events),
            PendingResult::Review(outcome) => self.finish_review_outcome(*outcome, attempt, events),
        }
    }

    fn finish_verify_report(
        &mut self,
        report: VerifyReport,
        attempt: u8,
        events: &EventPublisher,
    ) -> io::Result<VerificationOutcome> {
        let (status_label, exit_code) = match &report.outcome.status {
            VerifyStatus::Passed => ("passed", None),
            VerifyStatus::Failed { exit_code } => ("failed", *exit_code),
            VerifyStatus::TimedOut => ("timed_out", None),
            VerifyStatus::Cancelled => ("cancelled", None),
            VerifyStatus::SpawnFailed(_) => ("spawn_failed", None),
            VerifyStatus::LogFailed(_) => ("log_failed", None),
        };
        eprintln!(
            "event=verification_finished ticket={} attempt={} status={} exit_code={:?} truncated={} tail_bytes={} elapsed_ms={}",
            self.ticket.id,
            report.outcome.attempt,
            status_label,
            exit_code,
            report.outcome.log_truncated,
            report.outcome.tail.bytes().len(),
            report.outcome.elapsed.as_millis()
        );
        let Some(before) = self.review_snapshot.as_ref() else {
            self.fail("missing review snapshot", events)?;
            return Ok(VerificationOutcome::Failed);
        };
        match verifier::gate(before, &report) {
            Ok(()) => {
                if self.goldfish.is_some() {
                    let event = Event::ReviewStarted {
                        verifier: GOLDFISH_REVIEW_LABEL.into(),
                    };
                    let decision = self
                        .lifecycle
                        .plan(&event)
                        .ok_or_else(|| io::Error::other("invalid lane before goldfish review"))?;
                    self.apply_lifecycle_transition(&event, decision, events)?;
                    if let Some(pending) =
                        self.start_goldfish_review(attempt, events.artifact_root())
                    {
                        return Ok(VerificationOutcome::Next(pending));
                    }
                }
                self.commit_verification_passed(events)
            }
            Err(gate_failure) => {
                let req = if let Some(kind) =
                    gate_failure.to_failure_kind(self.verify_timeout.as_secs())
                {
                    let head_output = report.outcome.head.text();
                    let tail_output = report.outcome.tail.text();
                    let log_path_str = report
                        .outcome
                        .log_path
                        .as_ref()
                        .map(|p| p.display().to_string());
                    let prompt = format_autofix_prompt(&AutoFixInput {
                        kind: kind.clone(),
                        attempt: report.outcome.attempt,
                        max_retries: self.max_retries,
                        verify_cmd: self.verify_cmd.as_deref(),
                        log_path: log_path_str.as_deref(),
                        head_output: &head_output,
                        tail_output: &tail_output,
                        total_output_bytes: report.outcome.total_output_bytes,
                    });
                    let tail_line = report.outcome.last_nonempty_line();
                    let exhaustion_error = format_exhaustion_error(
                        &kind,
                        report.outcome.attempt,
                        self.max_retries,
                        log_path_str.as_deref(),
                        tail_line.as_deref(),
                    );
                    LoopbackRequest {
                        attempt: report.outcome.attempt,
                        retryable: gate_failure.is_retryable(),
                        prompt,
                        exhaustion_error,
                    }
                } else {
                    LoopbackRequest {
                        attempt: report.outcome.attempt,
                        retryable: false,
                        prompt: String::new(),
                        exhaustion_error: gate_failure.infra_message(&report.outcome),
                    }
                };
                match self.plan_loopback_or_fail(req, events)? {
                    LoopbackDecision::Retry(plan) => Ok(VerificationOutcome::Retry(plan)),
                    LoopbackDecision::Exhausted => Ok(VerificationOutcome::Failed),
                }
            }
        }
    }

    fn finish_review_outcome(
        &mut self,
        outcome: Result<ReviewOutcome, String>,
        attempt: u8,
        events: &EventPublisher,
    ) -> io::Result<VerificationOutcome> {
        match outcome {
            Ok(ReviewOutcome::Approved) => self.commit_verification_passed(events),
            Ok(ReviewOutcome::ChangesRequested { verdict, patch }) => {
                let patch_text = String::from_utf8_lossy(&patch);
                let prompt = state_engine::format_critique(
                    &verdict,
                    &patch_text,
                    attempt,
                    state_engine::MAX_AUTOFIX_PROMPT_BYTES,
                );
                let exhaustion_error = state_engine::critique_failure_summary(&verdict, attempt);
                let req = LoopbackRequest {
                    attempt,
                    retryable: true,
                    prompt,
                    exhaustion_error,
                };
                match self.plan_loopback_or_fail(req, events)? {
                    LoopbackDecision::Retry(plan) => Ok(VerificationOutcome::Retry(plan)),
                    LoopbackDecision::Exhausted => Ok(VerificationOutcome::Failed),
                }
            }
            Err(err) => {
                self.fail(&err, events)?;
                Ok(VerificationOutcome::Failed)
            }
        }
    }

    fn commit_verification_passed(
        &mut self,
        events: &EventPublisher,
    ) -> io::Result<VerificationOutcome> {
        let event = Event::VerificationPassed {
            clean: true,
            non_empty: true,
        };
        let decision = self
            .lifecycle
            .plan(&event)
            .ok_or_else(|| io::Error::other("invalid lane after verification"))?;
        self.apply_lifecycle_transition(&event, decision, events)?;
        Ok(VerificationOutcome::Passed)
    }

    async fn await_and_finish_pending(
        &mut self,
        mut pending: PendingVerify,
        abort_requested: bool,
        events: &EventPublisher,
        mut cancel: impl Future<Output = PostExitCancel> + Unpin,
    ) -> io::Result<CompleteOutcome> {
        loop {
            match await_or_cancel(pending, &mut cancel).await {
                Ok(result) => match self.finish_pending(result, events)? {
                    VerificationOutcome::Next(next) => {
                        pending = next;
                    }
                    VerificationOutcome::Retry(plan) => {
                        if abort_requested {
                            self.fail_loopback_delivery("verification cancelled", events)?;
                            return Ok(CompleteOutcome::Done);
                        } else if self.mode == CreateTicketMode::Headless {
                            return Ok(CompleteOutcome::Retry(plan));
                        } else {
                            let msg = format!(
                                "{} (interactive PTY exited before auto-fix delivery)",
                                plan.exhaustion_error
                            );
                            self.fail_loopback_delivery(&msg, events)?;
                            return Ok(CompleteOutcome::Done);
                        }
                    }
                    VerificationOutcome::Passed | VerificationOutcome::Failed => {
                        return Ok(CompleteOutcome::Done);
                    }
                },
                Err(reason) => {
                    self.fail_cancelled(reason, events)?;
                    return Ok(CompleteOutcome::Done);
                }
            }
        }
    }

    pub(super) async fn complete_step(
        &mut self,
        exit: &PtyExitOutcome,
        pending: Option<PendingVerify>,
        abort_requested: bool,
        events: &EventPublisher,
        cancel: impl Future<Output = PostExitCancel>,
    ) -> io::Result<CompleteOutcome> {
        if matches!(
            self.ticket.lane,
            TicketLane::ReadyToMerge | TicketLane::Failed { .. }
        ) {
            return Ok(CompleteOutcome::Done);
        }
        if exit != &(PtyExitOutcome::Exited { code: 0 }) {
            if let Some(pending) = pending
                && let Some(result) = pending.cancel().await
            {
                let _ = self.finish_pending(result, events);
            }
            if self.verify_cmd.is_none()
                || matches!(
                    self.ticket.lane,
                    TicketLane::ReadyToMerge | TicketLane::Failed { .. }
                )
            {
                return Ok(CompleteOutcome::Done);
            }
            self.fail("worker did not exit successfully", events)?;
            return Ok(CompleteOutcome::Done);
        }
        if self.awaiting_approval() {
            if let Some(pending) = pending {
                let _ = pending.cancel().await;
            }
            if self.verify_cmd.is_none() {
                return Ok(CompleteOutcome::Done);
            }
            self.fail("worker exited with an unanswered approval", events)?;
            return Ok(CompleteOutcome::Done);
        }
        tokio::pin!(cancel);
        if let Some(pending) = pending {
            return self
                .await_and_finish_pending(pending, abort_requested, events, &mut cancel)
                .await;
        }
        let artifact_root = events.artifact_root();
        match self.ticket.lane {
            TicketLane::Working { .. } => {
                let scan_input = self.stop_scan_input(artifact_root.clone());
                let scan = tokio::select! {
                    biased;
                    reason = &mut cancel => {
                        if self.verify_cmd.is_none() {
                            return Ok(CompleteOutcome::Done);
                        }
                        self.fail_cancelled(reason, events)?;
                        return Ok(CompleteOutcome::Done);
                    }
                    result = tokio::task::spawn_blocking(move || scan_input.scan()) => match result {
                        Ok(Ok(scan)) => scan,
                        Ok(Err(error)) => {
                            self.fail(&error.to_string(), events)?;
                            return Ok(CompleteOutcome::Done);
                        }
                        Err(error) => {
                            self.fail(&error.to_string(), events)?;
                            return Ok(CompleteOutcome::Done);
                        }
                    },
                };
                self.ticket.diff = scan.snapshot.ticket_diff();
                if scan.snapshot.stats.files_changed == 0 {
                    self.hook_pending = false;
                    self.hook_prompt = None;
                    let event = Event::AgentExitedEmpty {
                        mode: self.mode,
                        reason: EMPTY_EXIT_REASON.into(),
                    };
                    let decision = self
                        .lifecycle
                        .plan(&event)
                        .ok_or_else(|| io::Error::other("invalid lane for empty exit"))?;
                    self.apply_lifecycle_transition(&event, decision, events)?;
                    return Ok(CompleteOutcome::Done);
                }

                self.lifecycle
                    .advance_attempts_to(scan.existing_max_attempt);
                let event = Event::AgentFinished {
                    verifier: self.verifier_label(),
                };
                let decision = self
                    .lifecycle
                    .plan(&event)
                    .ok_or_else(|| io::Error::other("invalid lane before verification"))?;
                let TicketLane::InReview { attempt, .. } = decision.lane else {
                    unreachable!("AgentFinished always produces InReview");
                };
                self.review_snapshot = Some(scan.snapshot.clone());
                if let Some(root) = artifact_root {
                    let ticket_id = self.ticket.id.clone();
                    let patch = scan.snapshot.patch;
                    let metadata = DiffSnapshotMetadata {
                        base_oid: scan.snapshot.base_oid,
                        head_oid: scan.snapshot.head_oid,
                        dirty: scan.snapshot.dirty,
                        stats: self.ticket.diff,
                        attempt,
                    };
                    let published = tokio::select! {
                        biased;
                        reason = &mut cancel => {
                            if self.verify_cmd.is_none() {
                                return Ok(CompleteOutcome::Done);
                            }
                            self.fail_cancelled(reason, events)?;
                            return Ok(CompleteOutcome::Done);
                        }
                        result = tokio::task::spawn_blocking(move || {
                            artifact_writer::publish_diff_snapshot(&root, &ticket_id, &patch, &metadata)
                        }) => match result {
                            Ok(Ok(published)) => published,
                            Ok(Err(error)) => {
                                self.fail(&error.to_string(), events)?;
                                return Ok(CompleteOutcome::Done);
                            }
                            Err(error) => {
                                self.fail(&error.to_string(), events)?;
                                return Ok(CompleteOutcome::Done);
                            }
                        },
                    };
                    for warning in published.cleanup_warnings {
                        eprintln!(
                            "event=artifact_temp_cleanup_failed path={:?} message={:?}",
                            warning.temporary,
                            warning.error.to_string()
                        );
                    }
                }
                self.apply_lifecycle_transition(&event, decision, events)?;
            }
            TicketLane::InReview { .. } => {
                if self.verify_cmd.is_none() {
                    return Ok(CompleteOutcome::Done);
                }
            }
            _ => return Ok(CompleteOutcome::Done),
        }
        if self.verify_cmd.is_none() {
            return Ok(CompleteOutcome::Done);
        }
        let Some(pending) = self.start_verification(events.artifact_root()) else {
            return Ok(CompleteOutcome::Done);
        };
        self.await_and_finish_pending(pending, abort_requested, events, &mut cancel)
            .await
    }

    fn fail_cancelled(
        &mut self,
        reason: PostExitCancel,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let msg = match reason {
            PostExitCancel::Abort => "verification cancelled by abort",
            PostExitCancel::Shutdown => "verification cancelled by daemon shutdown",
        };
        self.fail(msg, events)
    }

    fn fail(&mut self, message: &str, events: &EventPublisher) -> io::Result<()> {
        let error: String = message.chars().take(512).collect();
        self.lifecycle.fail(error.clone());
        self.ticket.lane = TicketLane::Failed { error };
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

fn inspect(workspace: &Path, base: &str, expected_branch: &str) -> io::Result<()> {
    let repo = Repository::open(workspace).map_err(io::Error::other)?;
    let (branch, head) = local_head(&repo)?;
    if branch != expected_branch || branch == base {
        return Err(invalid("the ticket must remain on its own local branch"));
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
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tc_45_03_load_rejects_zero_timeout_and_blank_verify_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.invalid").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let fleet = dir.path().join(".fleet");
        std::fs::create_dir_all(&fleet).unwrap();

        std::fs::write(
            fleet.join("config.toml"),
            "verify_timeout_secs = 0\nverify_cmd = \"echo ok\"\n",
        )
        .unwrap();
        let err = Lanes::load(
            dir.path(),
            "T-45",
            "codex",
            None,
            None,
            CreateTicketMode::Interactive,
            false,
            None,
            None,
        )
        .err()
        .expect("zero verify_timeout_secs must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        std::fs::write(
            fleet.join("config.toml"),
            "verify_timeout_secs = 45\nverify_cmd = \"   \"\n",
        )
        .unwrap();
        let err = Lanes::load(
            dir.path(),
            "T-45",
            "codex",
            None,
            None,
            CreateTicketMode::Interactive,
            false,
            None,
            None,
        )
        .err()
        .expect("blank verify_cmd must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        std::fs::write(
            fleet.join("config.toml"),
            "verify_timeout_secs = 45\nverify_cmd = \"echo ok\"\n",
        )
        .unwrap();
        let lanes = Lanes::load(
            dir.path(),
            "T-45",
            "codex",
            None,
            None,
            CreateTicketMode::Interactive,
            false,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(lanes.verify_timeout, Duration::from_secs(45));
    }

    #[tokio::test]
    async fn tc_46_23_shared_loopback_hook_retries_and_exhausts() {
        let mut lanes = Lanes::fixture();
        lanes.max_retries = 2;
        lanes.ticket.lane = TicketLane::InReview {
            verifier: "goldfish-review".into(),
            attempt: 1,
        };
        lanes.lifecycle = Lifecycle::from_state(lanes.ticket.lane.clone(), 1);
        lanes.verification_attempt = Some(1);

        #[cfg(unix)]
        let dir = {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            dir
        };
        #[cfg(unix)]
        let endpoint = dir.path().join("lanes-test.sock").into_os_string();
        #[cfg(windows)]
        let endpoint =
            std::ffi::OsString::from(format!(r"\\.\pipe\afm46-lanes-test-{}", std::process::id()));
        let server = crate::local_ipc::IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();

        // Attempt 1 < 2 -> plans Retry with bracketed-paste frame.
        let decision = lanes
            .plan_loopback_or_fail(
                LoopbackRequest {
                    attempt: 1,
                    retryable: true,
                    prompt: "Goldfish finding: fix src/lib.rs:10".into(),
                    exhaustion_error: "goldfish exhausted at 1/2".into(),
                },
                &events,
            )
            .unwrap();
        let LoopbackDecision::Retry(plan) = decision else {
            panic!("expected Retry at attempt 1/2");
        };
        assert!(plan.pty_frame.starts_with(b"\x1b[200~"));
        assert!(plan.pty_frame.ends_with(b"\x1b[201~\r"));
        lanes.commit_loopback(*plan, &events).unwrap();
        assert!(matches!(lanes.ticket.lane, TicketLane::Working { .. }));
        assert_eq!(lanes.verification_attempt, None);
        assert!(lanes.review_snapshot.is_none());

        // Attempt 2 >= 2 -> transitions directly to Failed.
        lanes.ticket.lane = TicketLane::InReview {
            verifier: "goldfish-review".into(),
            attempt: 2,
        };
        lanes.lifecycle = Lifecycle::from_state(lanes.ticket.lane.clone(), 2);
        let decision = lanes
            .plan_loopback_or_fail(
                LoopbackRequest {
                    attempt: 2,
                    retryable: true,
                    prompt: "Goldfish finding 2".into(),
                    exhaustion_error: "goldfish exhausted at 2/2".into(),
                },
                &events,
            )
            .unwrap();
        assert!(matches!(decision, LoopbackDecision::Exhausted));
        assert_eq!(
            lanes.ticket.lane,
            TicketLane::Failed {
                error: "goldfish exhausted at 2/2".into(),
            }
        );
    }

    #[tokio::test]
    async fn tc_48_29_review_timeout_fails_closed_without_loopback() {
        #[cfg(unix)]
        let dir = {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            dir
        };
        #[cfg(unix)]
        let endpoint = dir.path().join("lanes-timeout-test.sock").into_os_string();
        #[cfg(windows)]
        let endpoint = std::ffi::OsString::from(format!(
            r"\\.\pipe\afm48-lanes-timeout-{}",
            std::process::id()
        ));
        let server = crate::local_ipc::IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let mut lanes = Lanes::fixture();
        lanes.max_retries = 3;
        lanes.ticket.lane = TicketLane::InReview {
            verifier: "goldfish-review".into(),
            attempt: 1,
        };
        lanes.lifecycle = Lifecycle::from_state(lanes.ticket.lane.clone(), 1);

        let timeout_err = "goldfish review failed closed: timed out after 600s".to_owned();
        let outcome = lanes
            .finish_pending(
                PendingResult::Review(Box::new(Err(timeout_err.clone()))),
                &events,
            )
            .unwrap();
        assert!(matches!(outcome, VerificationOutcome::Failed));
        assert_eq!(
            lanes.ticket.lane,
            TicketLane::Failed { error: timeout_err }
        );
        assert_eq!(lanes.lifecycle.attempts(), 1);
    }
}
