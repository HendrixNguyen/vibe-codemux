//! The single-session approval and verification path exercised by AFM-25.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::local_ipc::EventPublisher;
use core_protocol::{
    ProjectConfig, PtyExitOutcome, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use git2::{BranchType, Oid, Repository, StatusOptions};
use tokio::process::Command;
use tokio::time::timeout;

const VERIFY_DEADLINE: Duration = Duration::from_secs(300);

pub(super) struct Lanes {
    workspace: PathBuf,
    base: String,
    verifier: Vec<String>,
    ticket: TaskTicket,
}

impl Lanes {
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
            ticket: initial_ticket(ticket, harness, branch_name, ticket),
        }))
    }

    pub(super) fn set_title(&mut self, title: &str) {
        self.ticket.title = title.to_owned();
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
        line: Option<String>,
        events: &EventPublisher,
    ) -> io::Result<()> {
        if !matches!(self.ticket.lane, TicketLane::Working { .. }) {
            return Ok(());
        }
        let prompt = line
            .as_deref()
            .map(str::trim)
            .filter(|line| line.ends_with("[y/N]"));
        if let Some(prompt) = prompt {
            self.ticket.lane = TicketLane::NeedsYou {
                reason: prompt.to_owned(),
                pending_command: None,
            };
            self.publish(events)?;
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
            self.resume(events)?;
        }
        Ok(())
    }

    pub(super) fn resume(&mut self, events: &EventPublisher) -> io::Result<()> {
        self.ticket.lane = working();
        self.publish(events)
    }

    pub(super) async fn complete(
        mut self,
        exit: &PtyExitOutcome,
        events: &EventPublisher,
        shutdown: impl Future<Output = ()>,
    ) -> io::Result<()> {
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
        self.ticket.lane = TicketLane::InReview {
            verifier: "project verify_cmd".into(),
            attempt: 1,
        };
        self.publish(events)?;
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
        self.ticket.lane = TicketLane::ReadyToMerge;
        self.publish(events)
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
) -> TaskTicket {
    TaskTicket {
        id: ticket.to_owned(),
        parent_id: None,
        title: title.to_owned(),
        harness_id: harness.to_owned(),
        branch_name,
        lane: working(),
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

fn working() -> TicketLane {
    TicketLane::Working {
        activity_summary: None,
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
