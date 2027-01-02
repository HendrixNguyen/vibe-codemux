//! Owns the lifetime of one interactive or headless ticket session.

pub mod hooks;
mod lanes;
pub(crate) mod parent_notice;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::admission::{HarnessUnavailableError, ResolvedHarness, resolve_harness};
use crate::diff_watcher::{DiffStats, Registration, Watcher};
use crate::local_ipc::viewport::{ViewportInput, ViewportRegistry};
use crate::local_ipc::{EventPublisher, RoutedRequest};
use crate::pty::{PtyCommand, PtyExitEvent, PtySession, PtySize};
use core_protocol::{
    ClientRequest, ControlReply, CreateTicketMode, HarnessProfile, HookEvent,
    MAX_HOOK_REASON_BYTES, ProjectHarness, RequestError, ServerEvent, TaskTicket, TicketDiff,
    TriageAction,
};
use lanes::Lanes;
use state_engine::TerminalViewport;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};

pub(super) const INPUT_LIMIT: usize = 4096;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const REAP_DEADLINE: Duration = Duration::from_secs(4);

#[derive(Debug)]
pub(crate) struct AdmissionSnapshotError {
    save: io::Error,
    pub(crate) cleanup: Option<io::Error>,
}

impl fmt::Display for AdmissionSnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "cannot persist admitted ticket: {}", self.save)?;
        if let Some(error) = &self.cleanup {
            write!(formatter, "; session cleanup failed: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AdmissionSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.save)
    }
}

#[derive(Clone)]
pub struct SessionOptions {
    pub workspace: PathBuf,
    pub ticket: String,
    pub harness: String,
}

pub struct CreateSessionParams<'a> {
    pub base: &'a str,
    pub harness: &'a str,
    pub title: &'a str,
    pub prompt: &'a str,
    pub mode: CreateTicketMode,
    pub root: Option<&'a Path>,
    pub parent_id: Option<&'a str>,
    pub verify_cmd: Option<&'a str>,
    pub goldfish_review: bool,
    pub max_retries: Option<u32>,
}

struct RespawnSpec {
    options: SessionOptions,
    workspace: PathBuf,
    harness: ResolvedHarness,
    ipc_endpoint: OsString,
    is_lead: bool,
    probed_harnesses: Option<BTreeMap<String, ProjectHarness>>,
}

enum PendingStop {
    Scanning(tokio::task::JoinHandle<io::Result<lanes::StopScanResult>>),
    Publishing {
        handle: tokio::task::JoinHandle<io::Result<crate::artifact_writer::PublishedDiffSnapshot>>,
        event: state_engine::Event,
        decision: state_engine::Transition,
        diff: core_protocol::TicketDiff,
    },
}

enum PendingStopOutcome {
    Scanned(Result<io::Result<lanes::StopScanResult>, tokio::task::JoinError>),
    Published(
        Result<io::Result<crate::artifact_writer::PublishedDiffSnapshot>, tokio::task::JoinError>,
    ),
}

pub struct TicketSession {
    ticket: String,
    pty: Option<PtySession>,
    pty_size: PtySize,
    registry: ViewportRegistry,
    viewport: ViewportInput,
    exits: mpsc::UnboundedReceiver<PtyExitEvent>,
    exit: Option<PtyExitEvent>,
    reaped: Arc<AtomicBool>,
    #[cfg(test)]
    pub(crate) fail_reap: bool,
    lanes: Option<Lanes>,
    pending_stop: Option<PendingStop>,
    pending_verify: Option<lanes::PendingVerify>,
    pending_loopback: Option<lanes::LoopbackPlan>,
    respawn_spec: Option<RespawnSpec>,
    abort_requested: bool,
    watched_ticket: Option<TaskTicket>,
    watcher: Option<Watcher>,
    updates: Option<watch::Receiver<Option<DiffStats>>>,
    notices: parent_notice::ParentNoticeInbox,
    _hook_config: Option<hooks::HookConfigGuard>,
    _lead_context: Option<crate::lead_context::LeadContextGuard>,
    #[cfg(test)]
    fail_after_prefix: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    write_calls: std::sync::atomic::AtomicUsize,
}

impl TicketSession {
    /// Construct a real session under the trusted provisioning rollback guard.
    pub fn provision_and_start(
        project: &crate::admission::TrustedProject,
        params: CreateSessionParams<'_>,
        launch: (ViewportRegistry, &EventPublisher, &OsStr),
    ) -> Result<crate::admission::Admission<Self>, Box<dyn std::error::Error + Send + Sync>> {
        Self::provision_and_start_with_harnesses(project, params, launch, None)
    }

    /// Construct a real session with optional pre-probed harness metadata.
    pub(crate) fn provision_and_start_with_harnesses(
        project: &crate::admission::TrustedProject,
        params: CreateSessionParams<'_>,
        launch: (ViewportRegistry, &EventPublisher, &OsStr),
        probed_harnesses: Option<&BTreeMap<String, ProjectHarness>>,
    ) -> Result<crate::admission::Admission<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let (registry, events, ipc_endpoint) = launch;
        let CreateSessionParams {
            base,
            harness,
            title,
            prompt,
            mode,
            root,
            parent_id,
            verify_cmd,
            goldfish_review,
            max_retries,
        } = params;
        let is_lead = parent_id.is_none();
        let admission = project.provision_and_start(
            base,
            harness,
            "ticket",
            root,
            |ticket, harness, worktree, resolved| {
                let options = SessionOptions {
                    workspace: worktree.path.clone(),
                    ticket: ticket.to_owned(),
                    harness: harness.to_owned(),
                };
                let prepared = PreparedSession::prepare(
                    &options,
                    &worktree.path,
                    &resolved,
                    ipc_endpoint,
                    Some(prompt),
                    mode,
                    verify_cmd,
                    is_lead,
                    goldfish_review,
                    max_retries,
                    probed_harnesses,
                )?;
                // Attach and scan before launching: a registration failure is still
                // inside the worktree rollback transaction and owns no child.
                let mut watcher = Watcher::new();
                let registration = Registration {
                    ticket_id: ticket.to_owned(),
                    primary_repo: project.checkout().to_owned(),
                    worktree: worktree.path.clone(),
                    branch: worktree.branch.clone(),
                    base_branch: base.to_owned(),
                    managed_hook: prepared.hook_filter(),
                };
                let updates = watcher.register(registration.clone())?;
                let mut session = prepared.spawn(registry.clone())?;
                session.watcher = Some(watcher);
                session.updates = Some(updates);
                let initial = lanes::initial_ticket(
                    ticket,
                    harness,
                    worktree.branch.clone(),
                    title,
                    parent_id,
                );
                if let Some(lanes) = &mut session.lanes {
                    lanes.set_registration(registration);
                    lanes.set_title(title);
                    lanes.set_branch(worktree.branch.clone());
                    lanes.set_parent_id(parent_id);
                } else {
                    session.watched_ticket = Some(initial.clone());
                }
                let spec = crate::artifact_writer::ArtifactSpec {
                    ticket_id: ticket,
                    prompt,
                    harness_id: harness,
                    base_branch: base,
                    constraints: "No separate constraints supplied.",
                };
                if let Err(save) = events.persist_admission(initial, &worktree.path, &spec) {
                    // This callback runs on the admission blocking thread. Release
                    // the worktree to rollback only after the worker has been reaped.
                    let cleanup = tokio::runtime::Handle::current().block_on(session.cancel());
                    return match cleanup {
                        Ok(()) => Err(AdmissionSnapshotError {
                            save,
                            cleanup: None,
                        }
                        .into()),
                        // Completing the callback preserves the worktree when the
                        // worker may still own it. The outer admission still fails.
                        Err(error) => Ok(Err(AdmissionSnapshotError {
                            save,
                            cleanup: Some(error),
                        })),
                    };
                }
                Ok(Ok(session))
            },
        )?;
        Ok(crate::admission::Admission {
            ticket: admission.ticket,
            worktree: admission.worktree,
            session: admission.session?,
        })
    }

    pub(crate) fn hook_filter(&self) -> Option<hooks::ManagedHookFilter> {
        self._hook_config
            .as_ref()
            .map(hooks::HookConfigGuard::diff_filter)
    }

    pub(crate) fn diff_registration(&self) -> Option<Registration> {
        self.watcher
            .as_ref()
            .and_then(|watcher| watcher.registration(&self.ticket).cloned())
    }

    pub(crate) fn reap_confirmation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.reaped)
    }

    pub fn ticket_id(&self) -> &str {
        &self.ticket
    }

    /// Attaches the dispatcher-owned queue carrying child completion notices.
    pub(crate) fn set_notice_receiver(
        &mut self,
        receiver: mpsc::Receiver<parent_notice::ParentNotice>,
    ) {
        self.notices.set_receiver(receiver);
    }

    pub fn start(
        options: &SessionOptions,
        registry: ViewportRegistry,
        ipc_endpoint: &OsStr,
    ) -> io::Result<Self> {
        let workspace = options.workspace.canonicalize()?;
        if !workspace.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let resolved = resolve_harness(&workspace, &options.harness).map_err(|error| {
            match error.downcast::<io::Error>() {
                Ok(error) => *error,
                Err(error) if error.is::<HarnessUnavailableError>() => {
                    io::Error::new(io::ErrorKind::NotFound, error)
                }
                Err(error) => io::Error::other(error),
            }
        })?;
        PreparedSession::prepare(
            options,
            &workspace,
            &resolved,
            ipc_endpoint,
            None,
            CreateTicketMode::Interactive,
            None,
            false,
            false,
            None,
            None,
        )?
        .spawn(registry)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn resume_in_worktree(
        trusted: &crate::admission::TrustedProject,
        worktree_root: &Path,
        base_branch: &str,
        ticket: &TaskTicket,
        recorded_path: &Path,
        other_workspaces: &[PathBuf],
        registry: ViewportRegistry,
        ipc_endpoint: &OsStr,
        probed_harnesses: Option<&BTreeMap<String, ProjectHarness>>,
        reply: &tokio::sync::oneshot::Sender<ControlReply>,
    ) -> Result<(PathBuf, Self), RequestError> {
        // 1. Primary checkout verification
        let primary = trusted.checkout();
        let repo = git2::Repository::open(primary).map_err(|_| RequestError::InvalidRequest)?;
        if repo.is_worktree() {
            return Err(RequestError::InvalidRequest);
        }
        let primary_workdir = repo
            .workdir()
            .and_then(|dir| dir.canonicalize().ok())
            .ok_or(RequestError::InvalidRequest)?;
        if primary_workdir != primary {
            return Err(RequestError::InvalidRequest);
        }
        let gitdir = repo
            .commondir()
            .canonicalize()
            .map_err(|_| RequestError::InvalidRequest)?;

        // 2. Managed root & canonical path containment
        let root = worktree_root
            .canonicalize()
            .map_err(|_| RequestError::InvalidRequest)?;
        if root.starts_with(primary) || root.starts_with(&gitdir) {
            return Err(RequestError::InvalidRequest);
        }
        let parent = root.join(crate::worktree::repo_hash(primary));
        let expected_checkout = parent.join(&ticket.id);
        if !recorded_path.starts_with(&root)
            || primary.starts_with(&expected_checkout)
            || gitdir.starts_with(&expected_checkout)
        {
            return Err(RequestError::InvalidRequest);
        }
        if recorded_path.file_name() != Some(OsStr::new(&ticket.id))
            || recorded_path
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .as_ref()
                != Some(&parent)
        {
            return Err(RequestError::InvalidRequest);
        }
        crate::worktree_recovery::ordinary_directory(&parent)
            .map_err(|_| RequestError::InvalidRequest)?;
        crate::worktree_recovery::ordinary_directory(&expected_checkout)
            .map_err(|_| RequestError::InvalidRequest)?;
        let checkout = expected_checkout
            .canonicalize()
            .map_err(|_| RequestError::InvalidRequest)?;
        if checkout != expected_checkout {
            return Err(RequestError::InvalidRequest);
        }
        if other_workspaces
            .iter()
            .any(|other| other.canonicalize().is_ok_and(|path| path == checkout))
        {
            return Err(RequestError::Busy);
        }

        // 3. Git worktree admin dir & AFM-111 ownership receipt
        let worktrees_dir = gitdir.join("worktrees");
        let admin = worktrees_dir.join(&ticket.id);
        crate::worktree_recovery::ordinary_directory(&worktrees_dir)
            .map_err(|_| RequestError::InvalidRequest)?;
        crate::worktree_recovery::ordinary_directory(&admin)
            .map_err(|_| RequestError::InvalidRequest)?;
        if admin
            .canonicalize()
            .map_err(|_| RequestError::InvalidRequest)?
            != admin
        {
            return Err(RequestError::InvalidRequest);
        }
        let attributed = crate::worktree_receipt::owned_branch(primary, &gitdir, &admin, &checkout)
            .map_err(|_| RequestError::InvalidRequest)?;
        let record = crate::worktree_recovery::managed_record(&repo, &checkout, &ticket.id)
            .map_err(|_| RequestError::InvalidRequest)?;
        record
            .validate()
            .map_err(|_| RequestError::InvalidRequest)?;
        let linked = crate::worktree_recovery::open_managed_checkout(&checkout, &gitdir, &admin)
            .map_err(|_| RequestError::InvalidRequest)?;

        // 4. Branch integrity
        let head = linked.head().map_err(|_| RequestError::InvalidRequest)?;
        if !head.is_branch() {
            return Err(RequestError::InvalidRequest);
        }
        let branch = head.shorthand().map_err(|_| RequestError::InvalidRequest)?;
        if !crate::worktree_recovery::valid_ticket_branch(&ticket.id, branch) {
            return Err(RequestError::InvalidRequest);
        }
        if let Some(attributed) = attributed.as_deref()
            && branch != attributed
        {
            return Err(RequestError::InvalidRequest);
        }
        if !ticket.branch_name.is_empty()
            && ticket.branch_name != ticket.id
            && branch != ticket.branch_name
        {
            return Err(RequestError::InvalidRequest);
        }
        let base = crate::worktree::resolve_local_base(&repo, base_branch)
            .map_err(|_| RequestError::InvalidRequest)?;
        if base
            .branches
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(branch))
        {
            return Err(RequestError::InvalidRequest);
        }

        // 5. Harness preflight resolution
        let resolved = resolve_harness(&checkout, &ticket.harness_id).map_err(|error| {
            if error.is::<HarnessUnavailableError>() {
                RequestError::HarnessUnavailable
            } else {
                RequestError::InvalidRequest
            }
        })?;

        // 6. Prepare & spawn PTY inside existing worktree
        if reply.is_closed() {
            return Err(RequestError::SessionIo);
        }
        let options = SessionOptions {
            workspace: checkout.clone(),
            ticket: ticket.id.clone(),
            harness: ticket.harness_id.clone(),
        };
        let prepared = PreparedSession::prepare(
            &options,
            &checkout,
            &resolved,
            ipc_endpoint,
            None,
            CreateTicketMode::Interactive,
            None,
            ticket.parent_id.is_none(),
            false,
            None,
            probed_harnesses,
        )
        .map_err(|_| RequestError::SessionIo)?;
        let mut watcher = Watcher::new();
        let registration = Registration {
            ticket_id: ticket.id.clone(),
            primary_repo: primary.to_owned(),
            worktree: checkout.clone(),
            branch: branch.to_owned(),
            base_branch: base_branch.to_owned(),
            managed_hook: prepared.hook_filter(),
        };
        let updates = watcher
            .register(registration.clone())
            .map_err(|_| RequestError::SessionIo)?;
        let mut session = prepared
            .spawn(registry)
            .map_err(|_| RequestError::SessionIo)?;
        session.watcher = Some(watcher);
        session.updates = Some(updates);
        if let Some(lanes) = &mut session.lanes {
            lanes.set_registration(registration);
            lanes.restore_metadata(ticket, branch.to_owned());
        } else {
            let mut restored = ticket.clone();
            restored.branch_name = branch.to_owned();
            restored.detached = false;
            restored.lane = core_protocol::TicketLane::Working {
                activity_summary: None,
            };
            session.watched_ticket = Some(restored);
        }
        Ok((checkout, session))
    }

    pub async fn watch(&mut self, mut record: Registration, harness: &str) -> io::Result<()> {
        if record.managed_hook.is_none() {
            record.managed_hook = self
                ._hook_config
                .as_ref()
                .map(hooks::HookConfigGuard::diff_filter);
        }
        let branch = record.branch.clone();
        let registration_for_lanes = record.clone();
        let (watcher, updates) = tokio::task::spawn_blocking(move || {
            let mut watcher = Watcher::new();
            let updates = watcher.register(record)?;
            Ok::<_, io::Error>((watcher, updates))
        })
        .await
        .map_err(io::Error::other)??;
        if self.lanes.is_none() {
            self.watched_ticket = Some(lanes::initial_ticket(
                &self.ticket,
                harness,
                branch,
                &self.ticket,
                None,
            ));
        } else if let Some(lanes) = &mut self.lanes {
            lanes.set_registration(registration_for_lanes);
            lanes.set_branch(branch);
        }
        self.watcher = Some(watcher);
        self.updates = Some(updates);
        Ok(())
    }

    async fn stop_watcher(&mut self) -> io::Result<()> {
        self.updates = None;
        if let Some(watcher) = self.watcher.take() {
            tokio::task::spawn_blocking(move || drop(watcher))
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn publish_diff(&mut self, stats: DiffStats, events: &EventPublisher) -> io::Result<()> {
        let diff = TicketDiff {
            added: stats.added,
            removed: stats.removed,
            files_changed: stats.files_changed,
        };
        if let Some(lanes) = &mut self.lanes {
            lanes.update_diff(diff, events)
        } else if let Some(ticket) = &mut self.watched_ticket {
            ticket.diff = diff;
            events.publish_current_ticket(ticket.clone())
        } else {
            Ok(())
        }
    }

    pub async fn run(
        mut self,
        mut commands: mpsc::Receiver<RoutedRequest>,
        events: EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
        tokio::pin!(shutdown);
        let initial = self
            .updates
            .as_mut()
            .and_then(|updates| *updates.borrow_and_update());
        let published = if let Some(stats) = initial {
            self.publish_diff(stats, &events)
        } else if let Some(lanes) = &self.lanes {
            lanes.publish(&events)
        } else if let Some(ticket) = &self.watched_ticket {
            events.publish_current_ticket(ticket.clone())
        } else {
            Ok(())
        };

        let mut terminal_event: Option<PtyExitEvent> = None;
        let mut pty_exited_published = false;
        let mut run_result: io::Result<bool> = match published {
            Ok(()) => Ok(true),
            Err(error) => Err(error),
        };

        if matches!(run_result, Ok(true)) {
            loop {
                run_result = tokio::select! {
                    biased;
                    () = &mut shutdown => Ok(false),
                    result = self.pump(&mut commands, &events) => result.map(|()| true),
                };

                if let Some(pending) = self.pending_stop.take() {
                    match pending {
                        PendingStop::Scanning(handle) => handle.abort(),
                        PendingStop::Publishing {
                            handle,
                            event,
                            decision,
                            diff,
                        } => {
                            if let Ok(Ok(published)) = handle.await {
                                for warning in published.cleanup_warnings {
                                    eprintln!(
                                        "event=artifact_temp_cleanup_failed path={:?} message={:?}",
                                        warning.temporary,
                                        warning.error.to_string()
                                    );
                                }
                                if let Some(lanes) = &mut self.lanes {
                                    lanes.commit_stop_publish(event, decision, diff, &events)?;
                                }
                            }
                        }
                    }
                }

                if self.abort_requested || !matches!(&run_result, Ok(true)) {
                    break;
                }

                let event = match self.reap_current_pty().await {
                    Ok(event) => event,
                    Err(err) => {
                        run_result = Err(err);
                        break;
                    }
                };

                let can_respawn = self
                    .lanes
                    .as_ref()
                    .is_some_and(|l| l.mode() == CreateTicketMode::Headless && l.has_verify_cmd());

                if !can_respawn
                    || event.outcome != (core_protocol::PtyExitOutcome::Exited { code: 0 })
                {
                    self.stop_watcher_and_scan_final(&events).await?;
                    self.retire_and_publish_exit(&event, &events)?;
                    pty_exited_published = true;

                    let pending_verify = self.pending_verify.take();
                    if let Some(lanes) = &mut self.lanes {
                        let _ = lanes
                            .complete_step(&event.outcome, pending_verify, false, &events, async {
                                (&mut shutdown).await;
                                lanes::PostExitCancel::Shutdown
                            })
                            .await?;
                    }
                    terminal_event = Some(event);
                    break;
                }

                // Keep the live diff watcher running across headless respawns; only
                // publish the latest pre-verification diff scan before `complete_step`.
                self.scan_final_diff(&events).await?;

                if let Some(plan) = self.pending_loopback.take() {
                    if let Some(mut lanes) = self.lanes.take() {
                        let respawned = lanes.mode() == CreateTicketMode::Headless
                            && self.try_respawn_headless(&mut lanes, plan, &events)?;
                        self.lanes = Some(lanes);
                        if respawned {
                            continue;
                        }
                    }
                    terminal_event = Some(event);
                    break;
                }

                let pending_verify = self.pending_verify.take();
                if let Some(mut lanes) = self.lanes.take() {
                    let ticket_id = self.ticket.clone();
                    let aborted = Arc::new(AtomicBool::new(false));
                    let aborted_flag = Arc::clone(&aborted);
                    let cancel_fut = async {
                        loop {
                            tokio::select! {
                                biased;
                                () = &mut shutdown => return lanes::PostExitCancel::Shutdown,
                                cmd = commands.recv() => {
                                    match cmd {
                                        Some(cmd) => {
                                            let is_abort = matches!(
                                                &cmd.request,
                                                ClientRequest::TriageAction {
                                                    ticket_id: id,
                                                    action: TriageAction::AbortTicket,
                                                } if id == &ticket_id
                                            );
                                            if is_abort {
                                                aborted_flag.store(true, Ordering::Release);
                                                let _ = cmd.reply.send(ControlReply::Ok { ticket_id: None });
                                                return lanes::PostExitCancel::Abort;
                                            }
                                            let _ = cmd.reply.send(ControlReply::Error {
                                                code: RequestError::NotFound,
                                            });
                                        }
                                        None => std::future::pending::<()>().await,
                                    }
                                }
                            }
                        }
                    };
                    let step_res = lanes
                        .complete_step(&event.outcome, pending_verify, false, &events, cancel_fut)
                        .await;
                    if aborted.load(Ordering::Acquire) {
                        self.abort_requested = true;
                    }
                    match step_res {
                        Ok(lanes::CompleteOutcome::Retry(plan)) => {
                            if self.abort_requested {
                                let _ =
                                    lanes.fail_loopback_delivery("verification cancelled", &events);
                                self.lanes = Some(lanes);
                                terminal_event = Some(event);
                                break;
                            }
                            let respawned =
                                self.try_respawn_headless(&mut lanes, *plan, &events)?;
                            self.lanes = Some(lanes);
                            if respawned {
                                continue;
                            }
                            terminal_event = Some(event);
                            break;
                        }
                        Ok(lanes::CompleteOutcome::Done) => {
                            self.lanes = Some(lanes);
                            self.stop_watcher().await?;
                            self.retire_and_publish_exit(&event, &events)?;
                            pty_exited_published = true;
                            terminal_event = Some(event);
                            break;
                        }
                        Err(err) => {
                            self.lanes = Some(lanes);
                            run_result = Err(err);
                            terminal_event = Some(event);
                            break;
                        }
                    }
                } else {
                    terminal_event = Some(event);
                    break;
                }
            }
        }

        commands.close();
        self.notices.close();

        let final_scan = if matches!(&run_result, Ok(true)) && !pty_exited_published {
            self.stop_watcher_and_scan_final(&events).await
        } else {
            self.stop_watcher().await
        };

        let mut lanes = self.lanes.take();
        let mut pending_verify = self.pending_verify.take();
        let abort_requested = self.abort_requested;
        if (abort_requested || !matches!(&run_result, Ok(true)))
            && let Some(pending) = pending_verify.take()
            && let Some(result) = pending.cancel().await
            && abort_requested
            && let Some(lanes) = &mut lanes
        {
            let _ = lanes.finish_pending(result, &events);
        }

        let reaped = match terminal_event {
            Some(event) => {
                self._hook_config = None;
                self._lead_context = None;
                if pty_exited_published {
                    Ok(event)
                } else {
                    self.registry
                        .retire(&self.ticket, &self.viewport)
                        .map(|_| event)
                }
            }
            None => self.finish().await,
        };
        final_scan?;

        match run_result {
            Ok(true) => {
                let event = reaped?;
                if !pty_exited_published {
                    events.publish(ServerEvent::PtyExited {
                        ticket_id: event.ticket_id,
                        outcome: event.outcome,
                    })?;
                }
                Ok(())
            }
            Ok(false) => check_shutdown(reaped?),
            Err(error) => match reaped.and_then(check_shutdown) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::new(
                    error.kind(),
                    format!("{error}; session cleanup: {cleanup}"),
                )),
            },
        }
    }

    async fn scan_final_diff(&mut self, events: &EventPublisher) -> io::Result<()> {
        let registration = self
            .watcher
            .as_ref()
            .and_then(|watcher| watcher.registration(&self.ticket).cloned());
        if let Some(registration) = registration {
            match tokio::task::spawn_blocking(move || registration.scan()).await {
                Ok(Ok(stats)) => self.publish_diff(stats, events)?,
                Ok(Err(_)) => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        Ok(())
    }

    async fn stop_watcher_and_scan_final(&mut self, events: &EventPublisher) -> io::Result<()> {
        let registration = self
            .watcher
            .as_ref()
            .and_then(|watcher| watcher.registration(&self.ticket).cloned());
        let stopped = self.stop_watcher().await;
        let scanned = if let Some(registration) = registration {
            match tokio::task::spawn_blocking(move || registration.scan()).await {
                Ok(Ok(stats)) => self.publish_diff(stats, events),
                Ok(Err(_)) => Ok(()),
                Err(error) => Err(io::Error::other(error)),
            }
        } else {
            Ok(())
        };
        stopped?;
        scanned
    }

    fn try_respawn_headless(
        &mut self,
        lanes: &mut Lanes,
        plan: lanes::LoopbackPlan,
        events: &EventPublisher,
    ) -> io::Result<bool> {
        match self.respawn_headless(&plan.prompt) {
            Ok(()) => {
                lanes.commit_loopback(plan, events)?;
                Ok(true)
            }
            Err(err) => {
                let msg = format!("{}: headless respawn failed: {err}", plan.exhaustion_error);
                lanes.fail_loopback_delivery(&msg, events)?;
                Ok(false)
            }
        }
    }

    fn retire_and_publish_exit(
        &mut self,
        event: &PtyExitEvent,
        events: &EventPublisher,
    ) -> io::Result<()> {
        self.registry.retire(&self.ticket, &self.viewport)?;
        events
            .publish(ServerEvent::PtyExited {
                ticket_id: event.ticket_id.clone(),
                outcome: event.outcome.clone(),
            })
            .map(|_| ())
    }

    async fn reap_current_pty(&mut self) -> io::Result<PtyExitEvent> {
        let event = reap_pty_parts(
            self.pty.take(),
            &mut self.exits,
            self.exit.take(),
            &self.reaped,
            #[cfg(test)]
            self.fail_reap,
        )
        .await?;
        self._hook_config = None;
        self._lead_context = None;
        Ok(event)
    }

    fn respawn_headless(&mut self, prompt: &str) -> io::Result<()> {
        let Some(spec) = self.respawn_spec.as_ref() else {
            return Err(io::Error::other("missing headless respawn spec"));
        };
        let (command, hook_config, lead_context) = prepare_command(
            &spec.options,
            &spec.workspace,
            &spec.harness,
            &spec.ipc_endpoint,
            CreateTicketMode::Headless,
            Some(prompt),
            spec.is_lead,
            spec.probed_harnesses.as_ref(),
        )?;
        let (exit, exits) = mpsc::unbounded_channel();
        let pty = PtySession::spawn(&self.ticket, command, self.pty_size, exit)?;
        if let Some(lanes) = &mut self.lanes {
            lanes.set_managed_hook(
                hook_config
                    .as_ref()
                    .map(hooks::HookConfigGuard::diff_filter),
            );
        }
        self._hook_config = hook_config;
        self._lead_context = lead_context;
        self.pty = Some(pty);
        self.exits = exits;
        self.exit = None;
        self.reaped.store(false, Ordering::Release);
        Ok(())
    }

    /// Also used if daemon initialization fails after starting this session.
    pub async fn cancel(mut self) -> io::Result<()> {
        let stopped = self.stop_watcher().await;
        let reaped = self.finish().await;
        stopped?;
        check_shutdown(reaped?)
    }

    async fn finish(self) -> io::Result<PtyExitEvent> {
        let Self {
            ticket,
            pty,
            registry,
            viewport,
            _hook_config,
            mut exits,
            exit,
            reaped,
            #[cfg(test)]
            fail_reap,
            ..
        } = self;
        let retirement = registry.retire(&ticket, &viewport);
        let reaped = reap_pty_parts(
            pty,
            &mut exits,
            exit,
            &reaped,
            #[cfg(test)]
            fail_reap,
        )
        .await;
        drop(_hook_config);
        retirement?;
        reaped
    }

    async fn pump(
        &mut self,
        commands: &mut mpsc::Receiver<RoutedRequest>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        let mut buffer = [0u8; 8192];
        let mut eof = false;
        let drain = sleep_until(Instant::now());
        tokio::pin!(drain);
        loop {
            if eof && self.exit.is_some() {
                return Ok(());
            }
            // Buffered child notices wait for the human: a notice must never
            // clear an approval prompt or interleave with an operator answer.
            if !eof
                && self.exit.is_none()
                && !self.awaiting_approval()
                && let Some(notice) = self.notices.pop_pending()
                && self.deliver_parent_notice(&notice).await
            {
                continue;
            }
            let prompt_deadline = self
                .lanes
                .as_ref()
                .and_then(|lanes| lanes.prompt_detector.deadline());
            tokio::select! {
                status = self.exits.recv(), if self.exit.is_none() => {
                    self.exit = Some(status.ok_or_else(|| io::Error::other("PTY exited without a status"))?);
                    drain.as_mut().reset(Instant::now() + EXIT_DRAIN);
                }
                () = &mut drain, if self.exit.is_some() => return Ok(()),
                () = async {
                    if let Some(deadline) = prompt_deadline {
                        sleep_until(Instant::from_std(deadline)).await;
                    }
                }, if prompt_deadline.is_some() && !eof && self.exit.is_none() => {
                    if let Some(lanes) = &mut self.lanes
                        && lanes.prompt_detector.take_due_scan(Instant::now().into_std())
                    {
                        lanes.observe_prompt(self.viewport.last_nonblank_row_with_index()?, events)?;
                    }
                }
                changed = async { self.updates.as_mut().unwrap().changed().await }, if self.updates.is_some() && self.exit.is_none() && !eof => {
                    if changed.is_err() {
                        self.updates = None;
                    } else {
                        let stats = *self.updates.as_mut().unwrap().borrow_and_update();
                        if let Some(stats) = stats {
                            self.publish_diff(stats, events)?;
                        }
                    }
                }
                notice = self.notices.recv(), if self.notices.can_recv() && !eof && self.exit.is_none() => {
                    if let Some(notice) = notice {
                        if self.awaiting_approval() {
                            self.notices.push_pending(notice);
                        } else {
                            let _ = self.deliver_parent_notice(&notice).await;
                        }
                    }
                }
                command = commands.recv(), if !commands.is_closed() => {
                    if let Some(RoutedRequest { request, reply }) = command && !reply.is_closed() {
                        let hook_permission = matches!(request, ClientRequest::HookNotify { hook: HookEvent::Notification { permission_reason: Some(_) }, .. });
                        let resized = matches!(request, ClientRequest::PtyResize { .. });
                        let approving = matches!(request, ClientRequest::TriageAction { action: TriageAction::ApprovePrompt(_), .. });
                        let aborting = matches!(&request, ClientRequest::TriageAction {
                            ticket_id, action: TriageAction::AbortTicket
                        } if ticket_id == &self.ticket);
                        let result = if self.exit.is_some() || eof {
                            Err(RequestError::NotFound)
                        } else if aborting {
                            Ok(())
                        } else {
                            self.apply(request, events).await
                        };
                        if approving && result.is_ok() && let Some(lanes) = &mut self.lanes {
                            // Only output arriving after approval can arm a new prompt.
                            lanes.prompt_detector.clear_scan();
                        }
                        if result.is_ok() && let Some(lanes) = &mut self.lanes
                            && (hook_permission || resized && lanes.awaiting_hook_approval())
                        {
                            // A hook can arrive after the last terminal frame. Verify
                            // the visible prompt before allowing a human PTY approval.
                            lanes.prompt_detector.note_output(Instant::now().into_std());
                        }
                        let stop = aborting && result.is_ok();
                        let _ = reply.send(result.map_or_else(|code| ControlReply::Error { code }, |()| ControlReply::Ok { ticket_id: None }));
                        if stop {
                            self.abort_requested = true;
                            return Ok(());
                        }
                    }
                }
                read = async {
                    match self.pty.as_mut() {
                        Some(pty) => pty.read(&mut buffer).await,
                        None => std::future::pending().await,
                    }
                }, if !eof && self.pty.is_some() => {
                    let count = read?;
                    eof = count == 0;
                    if !eof {
                        self.viewport.feed(&buffer[..count])?;
                        if let Some(lanes) = &mut self.lanes {
                            let line = self.viewport.last_nonblank_row()?;
                            lanes.invalidate_changed_prompt(line.as_deref(), events)?;
                            lanes.prompt_detector.note_output(Instant::now().into_std());
                        }
                    }
                }
                pending = async {
                    match self.pending_stop.as_mut() {
                        Some(PendingStop::Scanning(handle)) => PendingStopOutcome::Scanned(handle.await),
                        Some(PendingStop::Publishing { handle, .. }) => PendingStopOutcome::Published(handle.await),
                        None => std::future::pending().await,
                    }
                }, if self.pending_stop.is_some() => {
                    match (self.pending_stop.take(), pending) {
                        (Some(PendingStop::Scanning(_)), PendingStopOutcome::Scanned(result)) => {
                            match result {
                                Ok(Ok(scan_result)) => {
                                    let artifact_root = events.artifact_root();
                                    if let Some(lanes) = &mut self.lanes
                                        && let Some(plan) = lanes.plan_stop_outcome(
                                            scan_result,
                                            artifact_root.clone(),
                                            events,
                                        )?
                                    {
                                        let (handle, event, decision, diff) = plan.spawn_publish();
                                        self.pending_stop = Some(PendingStop::Publishing {
                                            handle,
                                            event,
                                            decision,
                                            diff,
                                        });
                                    }
                                    if self.pending_stop.is_none()
                                        && self.pending_verify.is_none()
                                        && let Some(lanes) = &mut self.lanes
                                    {
                                        self.pending_verify =
                                            lanes.start_verification(artifact_root);
                                    }
                                }
                                Ok(Err(error)) => {
                                    if let Some(lanes) = &mut self.lanes {
                                        lanes.note_stop_error(&error, events)?;
                                    }
                                }
                                Err(error) => {
                                    if let Some(lanes) = &mut self.lanes {
                                        lanes.note_stop_error(&io::Error::other(error), events)?;
                                    }
                                }
                            }
                        }
                        (
                            Some(PendingStop::Publishing {
                                event,
                                decision,
                                diff,
                                ..
                            }),
                            PendingStopOutcome::Published(result),
                        ) => {
                            match result {
                                Ok(Ok(published)) => {
                                    for warning in published.cleanup_warnings {
                                        eprintln!(
                                            "event=artifact_temp_cleanup_failed path={:?} message={:?}",
                                            warning.temporary,
                                            warning.error.to_string()
                                        );
                                    }
                                    if let Some(lanes) = &mut self.lanes {
                                        lanes.commit_stop_publish(event, decision, diff, events)?;
                                        if self.pending_verify.is_none() {
                                            self.pending_verify =
                                                lanes.start_verification(events.artifact_root());
                                        }
                                    }
                                }
                                Ok(Err(error)) => {
                                    if let Some(lanes) = &mut self.lanes {
                                        lanes.note_stop_error(&error, events)?;
                                    }
                                }
                                Err(error) => {
                                    if let Some(lanes) = &mut self.lanes {
                                        lanes.note_stop_error(&io::Error::other(error), events)?;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                report = async {
                    match self.pending_verify.as_mut() {
                        Some(pending) => (&mut pending.handle).await,
                        None => std::future::pending().await,
                    }
                }, if self.pending_verify.is_some() => {
                    let attempt = self.pending_verify.as_ref().map_or(1, |p| p.attempt);
                    self.pending_verify = None;
                    let result = match report {
                        Ok(result) => result,
                        Err(err) => lanes::PendingResult::Verify(Box::new(
                            crate::verifier::VerifyReport {
                                outcome: crate::verifier::VerifyOutcome {
                                    status: crate::verifier::VerifyStatus::SpawnFailed(format!(
                                        "verification task failed: {err}"
                                    )),
                                    attempt,
                                    log_path: None,
                                    log_truncated: false,
                                    head: crate::verifier::HeadBuffer::default(),
                                    tail: crate::verifier::TailBuffer::default(),
                                    total_output_bytes: 0,
                                    elapsed: std::time::Duration::ZERO,
                                },
                                post: None,
                            },
                        )),
                    };
                    if let Some(lanes) = &mut self.lanes {
                        match lanes.finish_pending(result, events)? {
                            lanes::VerificationOutcome::Next(next) => {
                                self.pending_verify = Some(next);
                            }
                            lanes::VerificationOutcome::Retry(plan) => {
                                if self.abort_requested {
                                    lanes.fail_loopback_delivery("verification cancelled", events)?;
                                } else if self.exit.is_none() && !eof && !lanes.awaiting_approval()
                                {
                                    match self.write(&plan.pty_frame).await {
                                        Ok(()) => {
                                            self.lanes
                                                .as_mut()
                                                .unwrap()
                                                .commit_loopback(*plan, events)?;
                                        }
                                        Err(err) => {
                                            let msg = format!(
                                                "{}: auto-fix PTY delivery failed ({err:?})",
                                                plan.exhaustion_error
                                            );
                                            self.lanes
                                                .as_mut()
                                                .unwrap()
                                                .fail_loopback_delivery(&msg, events)?;
                                        }
                                    }
                                } else if lanes.mode() == CreateTicketMode::Headless {
                                    self.pending_loopback = Some(*plan);
                                } else {
                                    let msg = format!(
                                        "{} (interactive PTY exited before auto-fix delivery)",
                                        plan.exhaustion_error
                                    );
                                    lanes.fail_loopback_delivery(&msg, events)?;
                                }
                            }
                            lanes::VerificationOutcome::Passed
                            | lanes::VerificationOutcome::Failed => {}
                        }
                    }
                }
            }
        }
    }

    async fn apply(
        &mut self,
        request: ClientRequest,
        events: &EventPublisher,
    ) -> Result<(), RequestError> {
        match &request {
            ClientRequest::HookNotify { ticket_id, hook } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                match hook {
                    HookEvent::Notification {
                        permission_reason: Some(reason),
                    } => {
                        if reason.trim().is_empty()
                            || reason.len() > MAX_HOOK_REASON_BYTES
                            || reason.chars().any(char::is_control)
                        {
                            return Err(RequestError::InvalidRequest);
                        }
                        self.lanes
                            .as_mut()
                            .ok_or(RequestError::UnsupportedRequest)?
                            .observe_hook_permission(reason, events)
                            .map_err(|_| RequestError::SessionIo)?;
                    }
                    HookEvent::Stop => {
                        if self.pending_stop.is_none()
                            && let Some(lanes) = &self.lanes
                            && let Some(input) = lanes.prepare_stop_scan(events.artifact_root())
                        {
                            self.pending_stop = Some(PendingStop::Scanning(
                                tokio::task::spawn_blocking(move || input.scan()),
                            ));
                        }
                    }
                    HookEvent::PreToolUse | HookEvent::Notification { .. } => {}
                }
                Ok(())
            }
            ClientRequest::PtyInputBytes {
                ticket_id,
                raw_bytes,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                if raw_bytes.is_empty()
                    || raw_bytes.len() > INPUT_LIMIT
                    || self.lanes.as_ref().is_some_and(Lanes::awaiting_approval)
                {
                    return Err(RequestError::InvalidRequest);
                }
                // Cancellation can leave a partial write; clients must not
                // automatically retry an input request after an error.
                self.write(raw_bytes).await
            }
            ClientRequest::PtyResize {
                ticket_id,
                rows,
                cols,
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                TerminalViewport::validate_size(*rows, *cols)
                    .map_err(|_| RequestError::InvalidRequest)?;
                self.pty
                    .as_mut()
                    .ok_or(RequestError::SessionIo)?
                    .apply_resize(&request)
                    .await
                    .map_err(|_| RequestError::SessionIo)?;
                self.pty_size.rows = *rows;
                self.pty_size.cols = *cols;
                self.viewport
                    .resize(*rows, *cols)
                    .map_err(|_| RequestError::SessionIo)
            }
            ClientRequest::TriageAction {
                action: TriageAction::ApproveTool,
                ..
            } => Err(RequestError::InvalidRequest),
            ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::ApprovePrompt(prompt_id),
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                let Some(lanes) = &mut self.lanes else {
                    return Err(RequestError::UnsupportedRequest);
                };
                let visible = self
                    .viewport
                    .last_nonblank_row_with_index()
                    .map_err(|_| RequestError::SessionIo)?;
                lanes
                    .invalidate_changed_prompt(
                        visible.as_ref().map(|(_, text)| text.as_str()),
                        events,
                    )
                    .map_err(|_| RequestError::SessionIo)?;
                let visible = visible.ok_or(RequestError::InvalidRequest)?;
                let decision = lanes
                    .approval(prompt_id, &visible)
                    .ok_or(RequestError::InvalidRequest)?;
                let state_engine::Effect::WritePty(bytes) = &decision.effect else {
                    return Err(RequestError::SessionIo);
                };
                self.write(bytes).await?;
                self.lanes
                    .as_mut()
                    .unwrap()
                    .approval_delivered(decision, visible.0, events)
                    .map_err(|_| RequestError::SessionIo)
            }
            ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::DismissHookPrompt(prompt_id),
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                let lanes = self
                    .lanes
                    .as_mut()
                    .ok_or(RequestError::UnsupportedRequest)?;
                let visible = self
                    .viewport
                    .last_nonblank_row()
                    .map_err(|_| RequestError::SessionIo)?;
                lanes.dismiss_hook_prompt(prompt_id, visible.as_deref(), events)
            }
            ClientRequest::TriageAction {
                ticket_id,
                action: TriageAction::SendReply(text),
            } => {
                if ticket_id != &self.ticket {
                    return Err(RequestError::NotFound);
                }
                let normalized = normalize_reply(text)?;
                if let Some(lanes) = &self.lanes {
                    if lanes.awaiting_approval() {
                        let visible = self
                            .viewport
                            .last_nonblank_row_with_index()
                            .map_err(|_| RequestError::SessionIo)?;
                        let decision = lanes
                            .plan_reply(&normalized)
                            .ok_or(RequestError::InvalidRequest)?;
                        let state_engine::Effect::WritePty(bytes) = &decision.effect else {
                            return Err(RequestError::SessionIo);
                        };
                        self.write(bytes).await?;
                        self.lanes
                            .as_mut()
                            .unwrap()
                            .reply_delivered(decision, visible, events)
                            .map_err(|_| RequestError::SessionIo)
                    } else if lanes.is_working() {
                        self.write(normalized.as_bytes()).await
                    } else {
                        Err(RequestError::InvalidRequest)
                    }
                } else {
                    self.write(normalized.as_bytes()).await
                }
            }
            _ => Err(RequestError::UnsupportedRequest),
        }
    }

    /// Whether a human must resolve the parent's prompt before new input.
    fn awaiting_approval(&self) -> bool {
        self.lanes.as_ref().is_some_and(Lanes::awaiting_approval)
    }

    /// Writes one child notice; a failure is logged and dropped, never retried.
    async fn deliver_parent_notice(&self, notice: &parent_notice::ParentNotice) -> bool {
        let bytes = notice.format_pty_bytes();
        match self.write(&bytes).await {
            Ok(()) => true,
            Err(code) => {
                eprintln!(
                    "event=parent_notice_delivery_failed ticket={:?} child={:?} code={code:?}",
                    self.ticket,
                    notice.child_id(),
                );
                false
            }
        }
    }

    async fn write(&self, bytes: &[u8]) -> Result<(), RequestError> {
        let pty = self.pty.as_ref().ok_or(RequestError::SessionIo)?;
        #[cfg(test)]
        {
            self.write_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self
                .fail_after_prefix
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                pty.write_all(&bytes[..1])
                    .await
                    .map_err(|_| RequestError::SessionIo)?;
                return Err(RequestError::SessionIo);
            }
        }
        timeout(COMMAND_TIMEOUT, pty.write_all(bytes))
            .await
            .map_err(|_| RequestError::SessionIo)?
            .map_err(|_| RequestError::SessionIo)
    }
}

struct PreparedSession {
    ticket: String,
    command: PtyCommand,
    lanes: Option<Lanes>,
    hook_config: Option<hooks::HookConfigGuard>,
    lead_context: Option<crate::lead_context::LeadContextGuard>,
    respawn_spec: Option<RespawnSpec>,
}

impl PreparedSession {
    #[allow(clippy::too_many_arguments)]
    fn prepare(
        options: &SessionOptions,
        workspace: &Path,
        harness: &ResolvedHarness,
        ipc_endpoint: &OsStr,
        prompt: Option<&str>,
        mode: CreateTicketMode,
        verify_cmd: Option<&str>,
        is_lead: bool,
        goldfish_review: bool,
        max_retries: Option<u32>,
        probed_harnesses: Option<&BTreeMap<String, ProjectHarness>>,
    ) -> io::Result<Self> {
        let mut lanes = Lanes::load(
            workspace,
            &options.ticket,
            &options.harness,
            harness.profile.prompt_patterns.as_deref(),
            verify_cmd,
            mode,
            goldfish_review,
            max_retries,
            probed_harnesses,
        )?;
        let (command, hook_config, lead_context) = prepare_command(
            options,
            workspace,
            harness,
            ipc_endpoint,
            mode,
            prompt,
            is_lead,
            probed_harnesses,
        )?;
        if let Some(lanes) = &mut lanes {
            lanes.set_managed_hook(
                hook_config
                    .as_ref()
                    .map(hooks::HookConfigGuard::diff_filter),
            );
        }
        let respawn_spec = (mode == CreateTicketMode::Headless).then(|| RespawnSpec {
            options: options.clone(),
            workspace: workspace.to_owned(),
            harness: harness.clone(),
            ipc_endpoint: ipc_endpoint.to_os_string(),
            is_lead,
            probed_harnesses: probed_harnesses.cloned(),
        });
        Ok(Self {
            ticket: options.ticket.clone(),
            command,
            lanes,
            hook_config,
            lead_context,
            respawn_spec,
        })
    }

    fn hook_filter(&self) -> Option<hooks::ManagedHookFilter> {
        self.hook_config
            .as_ref()
            .map(hooks::HookConfigGuard::diff_filter)
    }

    fn spawn(self, registry: ViewportRegistry) -> io::Result<TicketSession> {
        let Self {
            ticket,
            command,
            lanes,
            hook_config,
            lead_context,
            respawn_spec,
        } = self;
        let size = PtySize::default();
        let viewport = registry.register(&ticket, size.rows, size.cols)?;
        let (exit, exits) = mpsc::unbounded_channel();
        match PtySession::spawn(&ticket, command, size, exit) {
            Ok(pty) => Ok(TicketSession {
                ticket,
                pty: Some(pty),
                pty_size: size,
                registry,
                viewport,
                exits,
                exit: None,
                reaped: Arc::default(),
                #[cfg(test)]
                fail_reap: false,
                lanes,
                pending_stop: None,
                pending_verify: None,
                pending_loopback: None,
                respawn_spec,
                abort_requested: false,
                watched_ticket: None,
                watcher: None,
                updates: None,
                notices: parent_notice::ParentNoticeInbox::default(),
                _hook_config: hook_config,
                _lead_context: lead_context,
                #[cfg(test)]
                fail_after_prefix: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                write_calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Err(error) => {
                registry.retire(&ticket, &viewport)?;
                Err(error)
            }
        }
    }
}

async fn reap_pty_parts(
    pty: Option<PtySession>,
    exits: &mut mpsc::UnboundedReceiver<PtyExitEvent>,
    exit: Option<PtyExitEvent>,
    reaped: &AtomicBool,
    #[cfg(test)] fail_reap: bool,
) -> io::Result<PtyExitEvent> {
    drop(pty);
    let event = match exit {
        Some(event) => event,
        None => timeout(REAP_DEADLINE, exits.recv())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "PTY child did not reap"))?
            .ok_or_else(|| io::Error::other("PTY reaper ended without child status"))?,
    };
    #[cfg(test)]
    if fail_reap {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "injected PTY reap timeout",
        ));
    }
    reaped.store(
        !matches!(
            event.outcome,
            core_protocol::PtyExitOutcome::WaitFailed { .. }
        ),
        Ordering::Release,
    );
    Ok(event)
}

fn check_shutdown(event: PtyExitEvent) -> io::Result<()> {
    if let core_protocol::PtyExitOutcome::WaitFailed { message } = event.outcome {
        return Err(io::Error::other(message));
    }
    Ok(())
}

pub(crate) fn resolve_launch_args<'a>(
    profile: &'a HarnessProfile,
    mode: CreateTicketMode,
    prompt: Option<&str>,
) -> io::Result<(&'a [String], Vec<String>)> {
    match mode {
        CreateTicketMode::Interactive => {
            Ok((&profile.interactive_args, profile.interactive_args.clone()))
        }
        CreateTicketMode::Headless => {
            let template = &profile.headless_args;
            if template.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "harness does not define headless_args",
                ));
            }
            let prompt = prompt
                .filter(|prompt| !prompt.trim().is_empty())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "headless mode requires a non-empty prompt",
                    )
                })?;
            let args = template
                .iter()
                .map(|arg| arg.replace("{prompt}", prompt))
                .collect();
            Ok((template, args))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_command(
    options: &SessionOptions,
    workspace: &Path,
    harness: &ResolvedHarness,
    ipc_endpoint: &OsStr,
    mode: CreateTicketMode,
    prompt: Option<&str>,
    is_lead: bool,
    probed_harnesses: Option<&BTreeMap<String, ProjectHarness>>,
) -> io::Result<(
    PtyCommand,
    Option<hooks::HookConfigGuard>,
    Option<crate::lead_context::LeadContextGuard>,
)> {
    let (template_args, mut launch_args) = resolve_launch_args(&harness.profile, mode, prompt)?;
    // An absolute filename with its extension keeps ConPTY from looking up
    // the original token again and replacing a suffix such as .tool.
    let mut command = PtyCommand::new(&harness.executable);
    let hook_config = hooks::configure(
        &mut command,
        &options.harness,
        template_args,
        ipc_endpoint,
        workspace,
        &options.ticket,
    )?;
    let lead_context = crate::lead_context::configure_command(
        &mut command,
        &options.harness,
        template_args,
        &mut launch_args,
        workspace,
        is_lead,
        probed_harnesses,
    )?;
    command.args(&launch_args);
    if let Some(prompt) = prompt {
        command.env("FLEET_CREATE_PROMPT", prompt);
    }
    set_workspace(&mut command, workspace);
    Ok((command, hook_config, lead_context))
}

fn set_workspace(command: &mut PtyCommand, workspace: &Path) {
    #[cfg(unix)]
    command.current_dir(workspace);
    #[cfg(windows)]
    command.cwd(workspace);
}

fn normalize_reply(text: &str) -> Result<String, RequestError> {
    if text.trim().is_empty() || text.contains('\0') || text.len() > INPUT_LIMIT {
        return Err(RequestError::InvalidRequest);
    }
    let mut normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if !normalized.ends_with('\r') {
        normalized.push('\r');
    }
    if normalized.len() > INPUT_LIMIT {
        return Err(RequestError::InvalidRequest);
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::local_ipc::IpcServer;
    use core_protocol::TicketLane;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn resolve_interactive_args_without_substituting() {
        let mut profile = core_protocol::default_profiles().remove("codex").unwrap();
        profile.interactive_args = vec!["--interactive".into(), "{prompt}".into()];
        let (template, args) =
            resolve_launch_args(&profile, CreateTicketMode::Interactive, Some("task")).unwrap();
        assert_eq!(template, profile.interactive_args);
        assert_eq!(args, profile.interactive_args);
    }

    #[test]
    fn resolve_headless_prompt_once_per_argument() {
        let mut profile = core_protocol::default_profiles()
            .remove("claude-code")
            .unwrap();
        profile.headless_args.push("--prompt={prompt}".into());
        let prompt = "  fix \"q\" & $HOME $(id); 'quoted' {prompt}\nline2  ";
        let (template, args) =
            resolve_launch_args(&profile, CreateTicketMode::Headless, Some(prompt)).unwrap();
        assert_eq!(template, ["-p", "{prompt}", "--prompt={prompt}"]);
        assert_eq!(
            args,
            ["-p".to_owned(), prompt.into(), format!("--prompt={prompt}")]
        );
    }

    #[test]
    fn reject_headless_without_args_or_a_nonblank_prompt() {
        let mut profile = core_protocol::default_profiles().remove("codex").unwrap();
        for prompt in [None, Some(" \t\n")] {
            let error =
                resolve_launch_args(&profile, CreateTicketMode::Headless, prompt).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        profile.headless_args.clear();
        let error =
            resolve_launch_args(&profile, CreateTicketMode::Headless, Some("task")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_settings_like_headless_prompt_preserves_managed_claude_hooks() {
        let workspace = tempfile::tempdir().unwrap();
        let options = SessionOptions {
            workspace: workspace.path().into(),
            ticket: "T-1".into(),
            harness: "claude-code".into(),
        };
        let harness = ResolvedHarness {
            profile: core_protocol::default_profiles()
                .remove("claude-code")
                .unwrap(),
            executable: workspace.path().join("custom.cli.exe"),
        };
        for prompt in ["--settings", "--settings=other.json"] {
            let (command, _, _) = prepare_command(
                &options,
                workspace.path(),
                &harness,
                OsStr::new("endpoint"),
                CreateTicketMode::Headless,
                Some(prompt),
                false,
                None,
            )
            .unwrap();
            #[cfg(unix)]
            let (program, args) = (
                command.get_program(),
                command.get_args().collect::<Vec<_>>(),
            );
            #[cfg(windows)]
            let (program, args) = (command.get_argv()[0].as_os_str(), &command.get_argv()[1..]);
            assert_eq!(program, harness.executable.as_os_str());
            assert_eq!(args[0], "--settings");
            let settings: serde_json::Value =
                serde_json::from_str(args[1].to_str().unwrap()).unwrap();
            assert!(settings["hooks"]["PreToolUse"].is_array());
            assert_eq!(args[2..], ["-p", prompt]);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn partial_approval_delivery_does_not_resume_or_retry() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let server = IpcServer::bind(dir.path().join("ipc.sock")).unwrap();
        let events = server.publisher();
        let registry = ViewportRegistry::default();
        let viewport = registry.register("T-23", 24, 80).unwrap();
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let mut command = PtyCommand::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let pty = PtySession::spawn("T-23", command, PtySize::default(), exit_tx).unwrap();
        let mut lanes = Lanes::fixture();
        viewport.feed(b"Allow? [y/N]").unwrap();
        lanes
            .observe_prompt(viewport.last_nonblank_row_with_index().unwrap(), &events)
            .unwrap();
        assert!(lanes.awaiting_approval());
        let first_prompt = lanes.prompt_id().unwrap().to_owned();
        let mut session = TicketSession {
            ticket: "T-23".into(),
            pty: Some(pty),
            pty_size: PtySize::default(),
            registry,
            viewport,
            exits,
            exit: None,
            reaped: Arc::default(),
            fail_reap: false,
            lanes: Some(lanes),
            pending_stop: None,
            pending_verify: None,
            pending_loopback: None,
            respawn_spec: None,
            abort_requested: false,
            watched_ticket: None,
            watcher: None,
            updates: None,
            notices: parent_notice::ParentNoticeInbox::default(),
            _hook_config: None,
            _lead_context: None,
            fail_after_prefix: std::sync::atomic::AtomicBool::new(true),
            write_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let request = ClientRequest::TriageAction {
            ticket_id: "T-23".into(),
            action: TriageAction::ApprovePrompt(first_prompt),
        };
        assert!(matches!(
            session.apply(request.clone(), &events).await,
            Err(RequestError::SessionIo)
        ));
        assert!(session.lanes.as_ref().unwrap().awaiting_approval());
        assert!(matches!(
            session.apply(request.clone(), &events).await,
            Err(RequestError::InvalidRequest)
        ));
        // A genuinely changed visible prompt may be approved independently.
        session.viewport.feed(b"\r\x1b[2KAnother? [y/N]").unwrap();
        let line = session.viewport.last_nonblank_row_with_index().unwrap();
        let lanes = session.lanes.as_mut().unwrap();
        lanes
            .invalidate_changed_prompt(line.as_ref().map(|(_, text)| text.as_str()), &events)
            .unwrap();
        lanes.observe_prompt(line, &events).unwrap();
        let replacement = ClientRequest::TriageAction {
            ticket_id: "T-23".into(),
            action: TriageAction::ApprovePrompt(lanes.prompt_id().unwrap().to_owned()),
        };
        session
            .fail_after_prefix
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            session.apply(request, &events).await,
            Err(RequestError::InvalidRequest)
        ));
        assert_eq!(
            session
                .write_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(session.apply(replacement.clone(), &events).await.is_ok());
        // Re-observing the same visible prompt is not a new approval.
        let line = session.viewport.last_nonblank_row_with_index().unwrap();
        session
            .lanes
            .as_mut()
            .unwrap()
            .observe_prompt(line, &events)
            .unwrap();
        assert!(matches!(
            session.apply(replacement, &events).await,
            Err(RequestError::InvalidRequest)
        ));
        assert_eq!(
            session
                .write_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            2,
            "only the original and changed prompts may be written"
        );
        session.finish().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tc_46_17_live_pty_write_failure_does_not_commit_working() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let endpoint = dir.path().join("ipc.sock");
        let server = IpcServer::bind(&endpoint).unwrap();
        let events = server.publisher();
        let server_task = tokio::spawn(server.run(std::future::pending()));
        let stream = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        let mut reader = tokio::io::BufReader::new(stream);
        let registry = ViewportRegistry::default();
        let viewport = registry.register("T-46-17", 24, 80).unwrap();
        let mut command = PtyCommand::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let pty = PtySession::spawn("T-46-17", command, PtySize::default(), exit_tx).unwrap();
        let mut lanes = Lanes::fixture();
        let pending = lanes.arm_pending_verify_for_test("T-46-17", dir.path(), "exit 7", 1);
        assert!(pending.is_some());
        let mut session = TicketSession {
            ticket: "T-46-17".into(),
            pty: Some(pty),
            pty_size: PtySize::default(),
            registry,
            viewport,
            exits,
            exit: None,
            reaped: Arc::default(),
            fail_reap: false,
            lanes: Some(lanes),
            pending_stop: None,
            pending_verify: pending,
            pending_loopback: None,
            respawn_spec: None,
            abort_requested: false,
            watched_ticket: None,
            watcher: None,
            updates: None,
            notices: parent_notice::ParentNoticeInbox::default(),
            _hook_config: None,
            _lead_context: None,
            fail_after_prefix: std::sync::atomic::AtomicBool::new(true),
            write_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        session.pty_size = PtySize::default();
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let handle = tokio::spawn(session.run(cmd_rx, events, std::future::pending()));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_failed = None;
        let mut line = String::new();
        while tokio::time::Instant::now() < deadline {
            line.clear();
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let n = tokio::time::timeout(
                remaining,
                tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
            )
            .await
            .expect("timed out waiting for Failed event")
            .unwrap();
            assert_ne!(n, 0, "IPC stream closed before Failed");
            let msg: core_protocol::ControlMessage<ServerEvent> =
                serde_json::from_str(&line).unwrap();
            if let ServerEvent::TicketUpdated { ticket } = msg.payload
                && ticket.id == "T-46-17"
            {
                assert!(
                    !matches!(ticket.lane, TicketLane::Working { .. }),
                    "failed PTY write must not commit Working: {:?}",
                    ticket.lane
                );
                if let TicketLane::Failed { error } = ticket.lane {
                    saw_failed = Some(error);
                    break;
                }
            }
        }
        let error = saw_failed.expect("expected TicketLane::Failed");
        assert!(error.contains("exit code 7"), "error: {error}");
        assert!(
            error.contains("auto-fix PTY delivery failed"),
            "error: {error}"
        );

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = cmd_tx
            .send(RoutedRequest {
                request: ClientRequest::TriageAction {
                    ticket_id: "T-46-17".into(),
                    action: TriageAction::AbortTicket,
                },
                reply: reply_tx,
            })
            .await;
        let _ = reply_rx.await;
        handle.await.unwrap().unwrap();
        server_task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tc_39_06_send_reply_failure_does_not_leave_needs_you() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let server = IpcServer::bind(dir.path().join("ipc.sock")).unwrap();
        let events = server.publisher();
        let registry = ViewportRegistry::default();
        let viewport = registry.register("T-23", 24, 80).unwrap();
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let mut command = PtyCommand::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let pty = PtySession::spawn("T-23", command, PtySize::default(), exit_tx).unwrap();
        let mut lanes = Lanes::fixture();
        viewport.feed(b"Allow command? [y/N]").unwrap();
        lanes
            .observe_prompt(viewport.last_nonblank_row_with_index().unwrap(), &events)
            .unwrap();
        assert!(lanes.awaiting_approval());
        let mut session = TicketSession {
            ticket: "T-23".into(),
            pty: Some(pty),
            pty_size: PtySize::default(),
            registry,
            viewport,
            exits,
            exit: None,
            reaped: Arc::default(),
            fail_reap: false,
            lanes: Some(lanes),
            pending_stop: None,
            pending_verify: None,
            pending_loopback: None,
            respawn_spec: None,
            abort_requested: false,
            watched_ticket: None,
            watcher: None,
            updates: None,
            notices: parent_notice::ParentNoticeInbox::default(),
            _hook_config: None,
            _lead_context: None,
            fail_after_prefix: std::sync::atomic::AtomicBool::new(true),
            write_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let request = ClientRequest::TriageAction {
            ticket_id: "T-23".into(),
            action: TriageAction::SendReply("yes".into()),
        };
        assert!(matches!(
            session.apply(request, &events).await,
            Err(RequestError::SessionIo)
        ));
        assert!(session.lanes.as_ref().unwrap().awaiting_approval());
        session.finish().await.unwrap();
    }

    #[cfg(unix)]
    fn command_env<'a>(command: &'a PtyCommand, key: &str) -> Option<Option<&'a OsStr>> {
        command
            .get_envs()
            .find(|(k, _)| *k == OsStr::new(key))
            .map(|(_, v)| v)
    }

    #[cfg(windows)]
    fn command_env<'a>(command: &'a PtyCommand, key: &str) -> Option<Option<&'a OsStr>> {
        command.get_env(key).map(Some)
    }

    #[cfg(unix)]
    fn command_args(command: &PtyCommand) -> Vec<&OsStr> {
        command.get_args().collect()
    }

    #[cfg(windows)]
    fn command_args(command: &PtyCommand) -> Vec<&OsStr> {
        command.get_argv()[1..]
            .iter()
            .map(std::ffi::OsString::as_os_str)
            .collect()
    }

    #[test]
    fn tc_41_06_lead_vs_child_command_preparation() {
        let dir = tempfile::Builder::new()
            .prefix("afm41 spaced ")
            .tempdir()
            .unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        std::fs::write(dir.path().join("README.md"), "base\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        let tree_id = index.write_tree().unwrap();
        let sig = git2::Signature::now("Test", "test@example.invalid").unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "initial",
            &repo.find_tree(tree_id).unwrap(),
            &[],
        )
        .unwrap();

        // 1. Lead claude-code (Interactive & Headless) injects env + --append-system-prompt
        let mut claude_profile = core_protocol::default_profiles()
            .remove("claude-code")
            .unwrap();
        claude_profile.interactive_args = vec!["--interactive".into(), "{prompt}".into()];
        let claude = ResolvedHarness {
            profile: claude_profile.clone(),
            executable: dir.path().join("claude.exe"),
        };
        let claude_opts = SessionOptions {
            workspace: dir.path().into(),
            ticket: "T-LEAD-1".into(),
            harness: "claude-code".into(),
        };
        let (cmd, _, guard) = prepare_command(
            &claude_opts,
            dir.path(),
            &claude,
            OsStr::new("endpoint"),
            CreateTicketMode::Interactive,
            Some("my task"),
            true,
            None,
        )
        .unwrap();
        assert!(guard.is_some());
        assert!(
            dir.path()
                .join(crate::lead_context::LEAD_CONTEXT_REL_PATH)
                .is_file()
        );
        assert_eq!(
            command_env(&cmd, crate::lead_context::FLEET_LEAD_CONTEXT_PATH_ENV),
            Some(Some(OsStr::new(crate::lead_context::LEAD_CONTEXT_REL_PATH)))
        );
        assert_eq!(
            command_env(&cmd, crate::lead_context::FLEET_LEAD_SYSTEM_PROMPT_ENV),
            Some(Some(OsStr::new(
                crate::lead_context::lead_system_prompt_directive()
            )))
        );
        assert_eq!(
            command_env(&cmd, "FLEET_CREATE_PROMPT"),
            Some(Some(OsStr::new("my task")))
        );
        let args = command_args(&cmd);
        assert!(args.contains(&OsStr::new("--append-system-prompt")));
        assert!(args.contains(&OsStr::new("--interactive")));
        assert!(args.contains(&OsStr::new("{prompt}")));
        drop(guard);

        // 2. Explicit --system-prompt before -- is preserved without duplicating
        let mut override_profile = claude_profile;
        override_profile.interactive_args =
            vec!["--system-prompt=custom".into(), "--".into(), "tail".into()];
        let claude_override = ResolvedHarness {
            profile: override_profile,
            executable: dir.path().join("claude.exe"),
        };
        let (cmd_override, _, guard_override) = prepare_command(
            &claude_opts,
            dir.path(),
            &claude_override,
            OsStr::new("endpoint"),
            CreateTicketMode::Interactive,
            None,
            true,
            None,
        )
        .unwrap();
        let args_override = command_args(&cmd_override);
        assert!(!args_override.contains(&OsStr::new("--append-system-prompt")));
        drop(guard_override);

        // 3. Lead codex sets env without extra CLI flags; Child codex removes env
        let codex = ResolvedHarness {
            profile: core_protocol::default_profiles().remove("codex").unwrap(),
            executable: dir.path().join("codex.exe"),
        };
        let codex_opts = SessionOptions {
            workspace: dir.path().into(),
            ticket: "T-CODEX".into(),
            harness: "codex".into(),
        };
        let (lead_codex, _, guard_codex) = prepare_command(
            &codex_opts,
            dir.path(),
            &codex,
            OsStr::new("endpoint"),
            CreateTicketMode::Headless,
            Some("fix bug"),
            true,
            None,
        )
        .unwrap();
        assert_eq!(
            command_env(
                &lead_codex,
                crate::lead_context::FLEET_LEAD_CONTEXT_PATH_ENV
            ),
            Some(Some(OsStr::new(crate::lead_context::LEAD_CONTEXT_REL_PATH)))
        );
        assert_eq!(
            command_args(&lead_codex),
            [OsStr::new("exec"), OsStr::new("fix bug")]
        );
        drop(guard_codex);

        let (child_codex, _, child_guard) = prepare_command(
            &codex_opts,
            dir.path(),
            &codex,
            OsStr::new("endpoint"),
            CreateTicketMode::Headless,
            Some("fix bug"),
            false,
            None,
        )
        .unwrap();
        assert!(child_guard.is_none());
        assert!(
            !dir.path()
                .join(crate::lead_context::LEAD_CONTEXT_REL_PATH)
                .exists()
        );
        assert!(matches!(
            command_env(
                &child_codex,
                crate::lead_context::FLEET_LEAD_CONTEXT_PATH_ENV
            ),
            None | Some(None)
        ));
        assert!(matches!(
            command_env(
                &child_codex,
                crate::lead_context::FLEET_LEAD_SYSTEM_PROMPT_ENV
            ),
            None | Some(None)
        ));
        assert_eq!(
            command_args(&child_codex),
            [OsStr::new("exec"), OsStr::new("fix bug")]
        );
    }

    #[test]
    #[ignore = "PTY notice pump fixture"]
    fn afm49_pump_fixture() {
        let log_path = PathBuf::from(std::env::var_os("AFM49_PUMP_LOG").expect("AFM49_PUMP_LOG"));
        parent_notice::read_delimited_lines(&log_path);
    }

    fn notice_fixture_session(
        log_path: &Path,
        fail_after_prefix: bool,
    ) -> (
        tempfile::TempDir,
        crate::local_ipc::IpcServer,
        TicketSession,
        mpsc::Sender<parent_notice::ParentNotice>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = parent_notice::test_endpoint(dir.path());
        let server = crate::local_ipc::IpcServer::bind(endpoint).unwrap();
        let registry = ViewportRegistry::default();
        let viewport = registry.register("T-23", 24, 80).unwrap();
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let mut command = PtyCommand::new(std::env::current_exe().unwrap());
        command.args([
            "--ignored",
            "--exact",
            "ticket_session::tests::afm49_pump_fixture",
            "--nocapture",
        ]);
        command.env("AFM49_PUMP_LOG", log_path);
        let pty = PtySession::spawn("T-23", command, PtySize::default(), exit_tx).unwrap();
        let (notice_tx, notice_rx) = mpsc::channel(parent_notice::PARENT_NOTICE_QUEUE);
        let mut session = TicketSession {
            ticket: "T-23".into(),
            pty: Some(pty),
            pty_size: PtySize::default(),
            registry,
            viewport,
            exits,
            exit: None,
            reaped: Arc::default(),
            fail_reap: false,
            lanes: Some(Lanes::fixture()),
            pending_stop: None,
            pending_verify: None,
            pending_loopback: None,
            respawn_spec: None,
            abort_requested: false,
            watched_ticket: None,
            watcher: None,
            updates: None,
            notices: parent_notice::ParentNoticeInbox::default(),
            _hook_config: None,
            _lead_context: None,
            fail_after_prefix: std::sync::atomic::AtomicBool::new(fail_after_prefix),
            write_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        session.set_notice_receiver(notice_rx);
        (dir, server, session, notice_tx)
    }

    fn test_notice(child_id: &str, lane: TicketLane) -> parent_notice::ParentNotice {
        let ticket = parent_notice::test_ticket(child_id, Some("T-23"), lane);
        parent_notice::ParentNotice::from_ticket(&ticket).unwrap()
    }

    async fn send_command(
        tx: &mpsc::Sender<RoutedRequest>,
        request: ClientRequest,
    ) -> ControlReply {
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.send(RoutedRequest { request, reply }).await.unwrap();
        timeout(Duration::from_secs(10), rx).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn tc_49_04_pump_delivers_working_and_buffers_needs_you_fifo() {
        let log_dir = tempfile::tempdir().unwrap();
        let log_path = log_dir.path().join("notices.log");
        let (_dir, server, mut session, notice_tx) = notice_fixture_session(&log_path, false);
        let events = server.publisher();
        parent_notice::wait_for_path(&log_path.with_extension("ready")).await;

        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let pump_events = events.clone();
        let pump = tokio::spawn(async move {
            let result = session.pump(&mut cmd_rx, &pump_events).await;
            (session, result)
        });

        notice_tx
            .send(test_notice("T-work", TicketLane::ReadyToMerge))
            .await
            .unwrap();
        let lines = parent_notice::read_log_lines(&log_path, 1).await;
        let first = parent_notice::parse_notice(&lines[0]);
        assert_eq!(first["child_id"], "T-work");
        assert_eq!(first["status"], "ReadyToMerge");
        assert_eq!(first["verification"], "passed");

        assert_eq!(
            send_command(
                &cmd_tx,
                ClientRequest::HookNotify {
                    ticket_id: "T-23".into(),
                    hook: HookEvent::Notification {
                        permission_reason: Some("Allow edit?".into()),
                    },
                },
            )
            .await,
            ControlReply::Ok { ticket_id: None }
        );
        let prompt_id = timeout(Duration::from_secs(10), async {
            loop {
                if let Some((ticket, _)) = events.ticket_record("T-23")
                    && let TicketLane::NeedsYou {
                        prompt_id: Some(prompt_id),
                        ..
                    } = ticket.lane
                {
                    return prompt_id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        notice_tx
            .send(test_notice("T-q1", TicketLane::ReadyToMerge))
            .await
            .unwrap();
        notice_tx
            .send(test_notice(
                "T-q2",
                TicketLane::Failed {
                    error: "boom".into(),
                },
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            parent_notice::current_log_lines(&log_path).len(),
            1,
            "notices must not be written to PTY while NeedsYou is active"
        );
        assert!(matches!(
            events.ticket_record("T-23").map(|(ticket, _)| ticket.lane),
            Some(TicketLane::NeedsYou { .. })
        ));

        assert_eq!(
            send_command(
                &cmd_tx,
                ClientRequest::TriageAction {
                    ticket_id: "T-23".into(),
                    action: TriageAction::DismissHookPrompt(prompt_id),
                },
            )
            .await,
            ControlReply::Ok { ticket_id: None }
        );
        let lines = parent_notice::read_log_lines(&log_path, 3).await;
        assert_eq!(lines.len(), 3);
        let second = parent_notice::parse_notice(&lines[1]);
        let third = parent_notice::parse_notice(&lines[2]);
        assert_eq!(second["child_id"], "T-q1");
        assert_eq!(second["status"], "ReadyToMerge");
        assert_eq!(third["child_id"], "T-q2");
        assert_eq!(third["status"], "Failed");
        assert_eq!(third["error"], "boom");

        assert_eq!(
            send_command(
                &cmd_tx,
                ClientRequest::TriageAction {
                    ticket_id: "T-23".into(),
                    action: TriageAction::AbortTicket,
                },
            )
            .await,
            ControlReply::Ok { ticket_id: None }
        );
        drop(notice_tx);
        let (session, result) = timeout(Duration::from_secs(10), pump)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_ok());
        session.finish().await.unwrap();
    }

    #[tokio::test]
    async fn tc_49_05_pump_drops_failed_notice_write_and_exits_cleanly() {
        let log_dir = tempfile::tempdir().unwrap();
        let log_path = log_dir.path().join("notices.log");
        let (_dir, server, mut session, notice_tx) = notice_fixture_session(&log_path, true);
        let events = server.publisher();
        parent_notice::wait_for_path(&log_path.with_extension("ready")).await;

        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let pump_events = events.clone();
        let pump = tokio::spawn(async move {
            let result = session.pump(&mut cmd_rx, &pump_events).await;
            (session, result)
        });

        notice_tx
            .send(test_notice("T-fail-1", TicketLane::ReadyToMerge))
            .await
            .unwrap();
        notice_tx
            .send(test_notice(
                "T-fail-2",
                TicketLane::Failed {
                    error: "boom".into(),
                },
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            send_command(
                &cmd_tx,
                ClientRequest::TriageAction {
                    ticket_id: "T-23".into(),
                    action: TriageAction::AbortTicket,
                },
            )
            .await,
            ControlReply::Ok { ticket_id: None }
        );
        drop(notice_tx);
        let (session, result) = timeout(Duration::from_secs(10), pump)
            .await
            .unwrap()
            .unwrap();
        assert!(
            result.is_ok(),
            "pump must not stall or fail on dropped notice"
        );
        assert_eq!(
            session
                .write_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            2,
            "each failed notice is attempted once and never retried"
        );
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            !text.contains(parent_notice::NOTICE_PREFIX),
            "partial 1-byte failure must not deliver a complete notice"
        );
        session.finish().await.unwrap();
    }
}
