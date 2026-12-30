//! Explicit removal of receipt-owned ticket worktrees.

use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

use core_protocol::{
    ProjectConfig, RemoveRefusalReason as Refusal, RemoveStatus, RemoveTicketInspection,
    RemoveTicketOutcome, TaskTicket, WorktreeOwnershipStatus as Ownership,
};
use git2::{
    BranchType, ErrorCode, IndexEntryExtendedFlag, IndexEntryFlag, Oid, Repository, Status,
    StatusOptions,
};
use sha2::{Digest, Sha256};

use crate::{
    project_state::{ProjectBinding, read_regular_config_file},
    ticket_session::hooks::ManagedHookFilter,
    worktree::{
        ensure_unselected, repo_hash, resolve_local_base, retry_worktree_removal, valid_ticket_id,
    },
    worktree_receipt::{self, Evidence},
    worktree_recovery::{
        managed_record, open_managed_checkout, ordinary_directory, require_absent,
        valid_ticket_branch,
    },
};

pub(crate) struct InspectParams {
    pub ticket: TaskTicket,
    pub path: Option<PathBuf>,
    pub project: Option<ProjectBinding>,
    pub root: PathBuf,
    pub other_workspaces: Vec<(String, PathBuf)>,
}

pub(crate) struct Inspection {
    pub summary: RemoveTicketInspection,
    refusal: Option<Refusal>,
    checkout: Option<tree::Directory>,
    branch_tip: Option<Oid>,
    detached_head: Option<String>,
    base_tip: Option<Oid>,
    file_risks: Option<[u8; 32]>,
}

pub(crate) enum CleanupConfirmation {
    Unforced,
    Forced(Option<String>),
}

impl Inspection {
    pub(crate) fn block(&mut self, status: Ownership, refusal: Refusal, message: String) {
        self.summary.ownership = status;
        self.summary.can_cleanup = false;
        self.summary.cleanup_blocked_reason = Some(message);
        self.summary.confirmation_token = None;
        self.refusal = Some(refusal);
    }

    fn fingerprint(&self, active_session: bool) -> String {
        let mut summary = self.summary.clone();
        summary.active_session = active_session;
        summary.confirmation_token = None;
        let risks = serde_json::to_vec(&(
            summary,
            self.branch_tip.map(|tip| tip.to_string()),
            self.detached_head.as_deref(),
            self.base_tip.map(|tip| tip.to_string()),
            self.file_risks,
        ))
        .expect("removal risks are serializable");
        format!("{:x}", Sha256::digest(risks))
    }

    pub(crate) fn refusal(
        &self,
        confirmation: &CleanupConfirmation,
        stopped_reviewed_session: bool,
    ) -> Option<RemoveTicketOutcome> {
        let reason = self.refusal.or_else(|| {
            let confirmed = match confirmation {
                CleanupConfirmation::Unforced => !self.summary.requires_force_confirmation(),
                CleanupConfirmation::Forced(token) => token.as_ref().is_some_and(|reviewed| {
                    // The operator already approved stopping this session. Account for
                    // that expected transition while comparing every other risk.
                    if stopped_reviewed_session {
                        *reviewed == self.fingerprint(true)
                    } else {
                        self.summary.confirmation_token.as_ref() == Some(reviewed)
                    }
                }),
            };
            (!confirmed).then_some(Refusal::RequiresForceConfirmation)
        })?;
        let mut outcome = removal_outcome(self.summary.ticket_id.clone(), RemoveStatus::Refused);
        outcome.refusal_reason = Some(reason);
        outcome.inspection = Some(self.summary.clone());
        Some(outcome)
    }
}

pub(crate) fn removal_outcome(ticket_id: String, status: RemoveStatus) -> RemoveTicketOutcome {
    RemoveTicketOutcome {
        ticket_id,
        status,
        worktree_removed: false,
        branch_deleted: false,
        state_removed: false,
        refusal_reason: None,
        inspection: None,
        warnings: Vec::new(),
        guidance: None,
    }
}

struct Blocked(Ownership, Refusal, String);

impl Blocked {
    fn ownership(status: Ownership, message: impl ToString) -> Self {
        Self(status, Refusal::OwnershipUnverified, message.to_string())
    }

    fn boundary(message: impl ToString) -> Self {
        Self(
            Ownership::PrimaryOrOutsideRoot,
            Refusal::PrimaryOrOutsideRoot,
            message.to_string(),
        )
    }

    fn project(message: impl ToString) -> Self {
        Self(
            Ownership::ProjectMismatch,
            Refusal::ProjectMismatch,
            message.to_string(),
        )
    }

    fn branch(message: impl ToString) -> Self {
        Self(
            Ownership::Owned,
            Refusal::InvalidBranchName,
            message.to_string(),
        )
    }

    fn inaccessible(error: impl ToString) -> Self {
        Self::ownership(Ownership::Inaccessible, error)
    }
}

struct Target {
    repo: Repository,
    primary: PathBuf,
    gitdir: PathBuf,
    admin: PathBuf,
    checkout: PathBuf,
    admin_directory: Option<tree::Directory>,
    branch_tip: Option<Oid>,
    base: BaseAncestry,
}

#[derive(PartialEq, Eq)]
struct BaseAncestry {
    name: String,
    tip: Option<Oid>,
    ahead: Option<usize>,
    protected_branches: Vec<String>,
}

impl BaseAncestry {
    fn load(primary: &Path, repo: &Repository, head: Option<Oid>) -> Result<Self, Blocked> {
        let config = ProjectConfig::load_with_reader(primary, read_regular_config_file)
            .map_err(Blocked::inaccessible)?;
        let name = config.base_branch;
        let resolved = resolve_local_base(repo, &name).map_err(Blocked::branch)?;
        let mut base = Self {
            tip: resolved.tip.ok(),
            name,
            ahead: None,
            protected_branches: resolved.branches,
        };
        base.check_ancestry(repo, head);
        Ok(base)
    }

    fn check_ancestry(&mut self, repo: &Repository, head: Option<Oid>) {
        self.ahead = head
            .zip(self.tip)
            .and_then(|(head, base)| repo.graph_ahead_behind(head, base).ok())
            .map(|(ahead, _)| ahead);
    }

    fn protects(&self, branch: &str) -> bool {
        self.protected_branches
            .iter()
            .any(|name| name.eq_ignore_ascii_case(branch))
    }
}

impl Target {
    fn verify_admin(&self, id: &str) -> Result<Option<String>, Blocked> {
        ordinary_directory(self.admin.parent().expect("admin parent"))
            .map_err(Blocked::inaccessible)?;
        self.admin_directory
            .as_ref()
            .expect("verified admin")
            .verify(&self.admin)
            .map_err(Blocked::inaccessible)?;
        let branch = worktree_receipt::owned_branch(
            &self.primary,
            &self.gitdir,
            &self.admin,
            &self.checkout,
        )
        .map_err(|(evidence, reason)| {
            let status = match evidence {
                Evidence::Owned => unreachable!("successful receipt"),
                Evidence::Legacy => Ownership::Legacy,
                Evidence::Foreign => Ownership::Foreign,
                Evidence::Ambiguous => Ownership::Ambiguous,
                Evidence::Inaccessible => Ownership::Inaccessible,
            };
            Blocked::ownership(status, reason)
        })?;
        let record = managed_record(&self.repo, &self.checkout, id).map_err(Blocked::boundary)?;
        if require_absent(&self.admin.join("locked"), "worktree is locked").is_err()
            || !matches!(record.is_locked(), Ok(git2::WorktreeLockStatus::Unlocked))
        {
            return Err(Blocked(
                Ownership::Locked,
                Refusal::WorktreeLocked,
                "Git worktree is locked or its lock could not be inspected".into(),
            ));
        }
        Ok(branch)
    }

    fn open_checkout(&self) -> Result<Option<(tree::Directory, Repository)>, Blocked> {
        let Some(directory) =
            tree::Directory::open_optional(&self.checkout).map_err(Blocked::boundary)?
        else {
            return Ok(None);
        };
        let linked = open_managed_checkout(&self.checkout, &self.gitdir, &self.admin)
            .map_err(Blocked::boundary)?;
        directory
            .verify(&self.checkout)
            .map_err(Blocked::boundary)?;
        Ok(Some((directory, linked)))
    }
}

fn check(
    params: &InspectParams,
    active_session: bool,
    hook: Option<&ManagedHookFilter>,
) -> (Inspection, Option<Target>) {
    let summary = RemoveTicketInspection {
        ticket_id: params.ticket.id.clone(),
        active_session,
        worktree_present: params
            .path
            .as_ref()
            .is_some_and(|path| path.symlink_metadata().is_ok()),
        worktree_path: params.path.as_ref().map(|path| path.display().to_string()),
        branch_name: Some(params.ticket.branch_name.clone()).filter(|branch| !branch.is_empty()),
        base_branch: None,
        ownership: Ownership::Owned,
        can_cleanup: true,
        cleanup_blocked_reason: None,
        dirty_files: 0,
        untracked_files: 0,
        unmerged_commits: 0,
        unmerged_check_indeterminate: false,
        staged_check_indeterminate: false,
        tracked_check_indeterminate: false,
        confirmation_token: None,
        warnings: Vec::new(),
    };
    let mut inspection = Inspection {
        summary,
        refusal: None,
        checkout: None,
        branch_tip: None,
        detached_head: None,
        base_tip: None,
        file_risks: None,
    };
    match check_target(params, &mut inspection, hook) {
        Ok(target) => {
            inspection.branch_tip = target.branch_tip;
            inspection.base_tip = target.base.tip;
            inspection.summary.confirmation_token = Some(inspection.fingerprint(active_session));
            (inspection, Some(target))
        }
        Err(Blocked(ownership, refusal, reason)) => {
            inspection.block(ownership, refusal, reason);
            (inspection, None)
        }
    }
}

fn locate_target(params: &InspectParams) -> Result<Target, Blocked> {
    let id = &params.ticket.id;
    if !valid_ticket_id(id) {
        return Err(Blocked::boundary("Expected a Fleet ticket ID"));
    }
    let project = params.project.as_ref().ok_or_else(|| {
        Blocked::project("Open the project that owns this ticket to delete its worktree")
    })?;
    let primary = project.trusted.checkout();
    let repo = Repository::open(primary).map_err(Blocked::inaccessible)?;
    if repo.is_worktree()
        || repo
            .workdir()
            .and_then(|p| p.canonicalize().ok())
            .as_deref()
            != Some(primary)
    {
        return Err(Blocked::boundary(
            "Active project is not a primary checkout",
        ));
    }
    let gitdir = repo
        .commondir()
        .canonicalize()
        .map_err(Blocked::inaccessible)?;
    let root = params.root.canonicalize().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Blocked::ownership(Ownership::Missing, "Managed worktree root is missing")
        } else {
            Blocked::inaccessible(error)
        }
    })?;
    if root.starts_with(primary) || root.starts_with(&gitdir) {
        return Err(Blocked::boundary(
            "Managed root is inside the primary checkout or its Git metadata",
        ));
    }
    let parent = root.join(repo_hash(primary));
    let checkout = parent.join(id);
    let recorded_path = params
        .path
        .as_ref()
        .ok_or_else(|| Blocked::project("Ticket has no recorded worktree path"))?;
    if !recorded_path.starts_with(&root)
        || primary.starts_with(&checkout)
        || gitdir.starts_with(&checkout)
    {
        return Err(Blocked::boundary(
            "Ticket worktree is the primary checkout or outside the managed root",
        ));
    }
    // Compare the parent as well when the checkout is absent. Never follow a
    // symlink at the recorded leaf to establish ownership of a different path.
    if recorded_path.file_name() != Some(OsStr::new(id))
        || recorded_path
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .as_ref()
            != Some(&parent)
    {
        return Err(Blocked::project(
            "Ticket worktree belongs to a different project or managed path",
        ));
    }
    ordinary_directory(&parent).map_err(Blocked::boundary)?;
    let admin = gitdir.join("worktrees").join(id);
    ordinary_directory(admin.parent().expect("admin parent")).map_err(Blocked::inaccessible)?;
    let admin_directory = tree::Directory::open_optional(&admin)
        .map_err(Blocked::inaccessible)?
        .ok_or_else(|| {
            Blocked::ownership(Ownership::Missing, "Git worktree metadata is missing")
        })?;
    let base = BaseAncestry::load(primary, &repo, None)?;
    Ok(Target {
        repo,
        primary: primary.to_owned(),
        gitdir,
        admin,
        checkout,
        admin_directory: Some(admin_directory),
        branch_tip: None,
        base,
    })
}

fn check_target(
    params: &InspectParams,
    inspection: &mut Inspection,
    hook: Option<&ManagedHookFilter>,
) -> Result<Target, Blocked> {
    let mut target = locate_target(params)?;
    let summary = &mut inspection.summary;
    summary.base_branch = Some(target.base.name.clone());
    let attributed = target.verify_admin(&params.ticket.id)?;
    let (branch, detached_head) = inspect_branch(params, &target, attributed.as_deref())?;
    let symbolic = detached_head.is_none();
    inspection.detached_head = detached_head;
    let linked = target.open_checkout()?;
    summary.worktree_present = linked.is_some();
    summary.worktree_path = Some(target.checkout.display().to_string());
    summary.branch_name = Some(branch.to_owned());
    target.branch_tip = local_tip(&target.repo, branch).map_err(Blocked::inaccessible)?;
    let directory = linked.as_ref().map(|(directory, _)| directory);
    if let Some((id, _)) = params
        .other_workspaces
        .iter()
        .find(|(_, path)| tree::Directory::occupies(&target.checkout, directory, path))
    {
        return Err(Blocked(
            Ownership::Owned,
            Refusal::WorktreeLocked,
            format!("Active ticket {id} is using this checkout"),
        ));
    }
    if let Some((directory, linked)) = linked {
        directory
            .scan_checkout(&target.checkout)
            .map_err(|error| Blocked::ownership(Ownership::Owned, error))?;
        inspection.file_risks = Some(
            inspect_status(&linked, &directory, &target.checkout, hook, summary)
                .map_err(Blocked::inaccessible)?,
        );
        inspection.checkout = Some(directory);
    } else {
        summary
            .warnings
            .push("The checkout directory is already absent.".into());
        inspection.file_risks = Some(inspect_retained_index(
            &target,
            inspection.detached_head.as_deref(),
            summary,
        ));
    }
    target.base.check_ancestry(&target.repo, target.branch_tip);
    inspect_ancestry(&target.base, summary, symbolic);
    Ok(target)
}

fn inspect_branch<'a>(
    params: &'a InspectParams,
    target: &Target,
    attributed: Option<&'a str>,
) -> Result<(&'a str, Option<String>), Blocked> {
    let recorded = params.ticket.branch_name.as_str();
    if let Some(attributed) = attributed
        && recorded != params.ticket.id
        && recorded != attributed
    {
        return Err(Blocked::branch(
            "The saved branch disagrees with its provisioning receipt",
        ));
    }
    let branch = attributed.unwrap_or(recorded);
    if !valid_ticket_branch(&params.ticket.id, branch) {
        return Err(Blocked::branch(
            "The saved ticket does not identify its original local Fleet branch",
        ));
    }
    if target.base.protects(branch) {
        return Err(Blocked::branch(format!(
            "Local branch {branch} is part of the configured base reference chain"
        )));
    }
    let head = read_regular_config_file(&target.admin.join("HEAD"))
        .map_err(Blocked::inaccessible)?
        .ok_or_else(|| Blocked::inaccessible("Worktree HEAD is missing"))?;
    let symbolic = head.trim_end().strip_prefix("ref: ");
    let expected = format!("refs/heads/{branch}");
    if symbolic.is_some_and(|name| name != expected) {
        return Err(Blocked::branch(
            "Worktree HEAD points to a different branch",
        ));
    }
    Ok((branch, symbolic.is_none().then(|| head.trim().to_owned())))
}

fn inspect_retained_index(
    target: &Target,
    detached_head: Option<&str>,
    summary: &mut RemoveTicketInspection,
) -> [u8; 32] {
    let mut risks = Sha256::new();
    let changes = match snapshot_retained_index(&target.admin.join("index")) {
        Ok((snapshot, digest)) => {
            risks.update(b"retained index bytes\0");
            risks.update(digest);
            staged_changes(target, detached_head, snapshot.path(), &mut risks)
                .map_err(io::Error::other)
        }
        Err(error) => {
            risks.update(b"retained index unavailable\0");
            risks.update(format!("{:?}", error.kind()));
            Err(error)
        }
    };
    match changes {
        Ok(count) => summary.dirty_files = count,
        Err(error) => {
            summary.staged_check_indeterminate = true;
            summary
                .warnings
                .push(format!("Could not verify the retained Git index: {error}"));
        }
    }
    risks.finalize().into()
}

fn verify_regular_index(metadata: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    if crate::dependency_reuse::windows::reparse(metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worktree index is a reparse point",
        ));
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worktree index is not a regular file",
        ));
    }
    Ok(())
}

fn snapshot_retained_index(path: &Path) -> io::Result<(tempfile::NamedTempFile, [u8; 32])> {
    verify_regular_index(&path.symlink_metadata()?)?;
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(windows)]
    let file: File = {
        use crate::dependency_reuse::windows::{SHARED, open_entry};
        use windows_sys::Win32::Foundation::GENERIC_READ;
        open_entry(path, GENERIC_READ, SHARED)?
    };
    let before = file.metadata()?;
    verify_regular_index(&before)?;

    // libgit2 opens indexes by path. Parse a private copy of the exact bytes we hashed.
    let mut snapshot = tempfile::NamedTempFile::new()?;
    let mut input = file.take(before.len());
    let copied = io::copy(&mut input, snapshot.as_file_mut())?;
    let after = input.get_ref().metadata()?;
    if copied != before.len()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
    {
        return Err(io::Error::other(
            "The retained Git index changed while it was inspected",
        ));
    }
    snapshot.as_file_mut().rewind()?;
    let mut digest = Sha256::new();
    io::copy(snapshot.as_file_mut(), &mut digest)?;
    Ok((snapshot, digest.finalize().into()))
}

fn staged_changes(
    target: &Target,
    detached_head: Option<&str>,
    snapshot: &Path,
    risks: &mut Sha256,
) -> Result<u64, git2::Error> {
    let tip = detached_head
        .map(Oid::from_str)
        .transpose()?
        .or(target.branch_tip)
        .ok_or_else(|| {
            git2::Error::from_str("worktree HEAD does not identify a known ticket commit")
        })?;
    let tree = target.repo.find_commit(tip)?.tree()?;
    let index = git2::Index::open_ext(snapshot, target.repo.object_format())
        .map_err(|_| git2::Error::from_str("could not parse the retained index"))?;
    let diff = target
        .repo
        .diff_tree_to_index(Some(&tree), Some(&index), None)?;
    for delta in diff.deltas() {
        record_path(risks, delta.new_file().path_bytes().unwrap_or_default());
        risks.update(delta.new_file().id().as_bytes());
    }
    Ok((diff.deltas().len() as u64).max(u64::from(index.has_conflicts())))
}

fn inspect_ancestry(base: &BaseAncestry, summary: &mut RemoveTicketInspection, symbolic: bool) {
    summary.unmerged_check_indeterminate = base.ahead.is_none() || !symbolic;
    summary.unmerged_commits = base.ahead.unwrap_or(0) as u64;
    if summary.unmerged_check_indeterminate {
        summary.warnings.push(
            "Could not verify that all worktree commits are merged into the base branch.".into(),
        );
    }
}

fn local_tip(repo: &Repository, name: &str) -> Result<Option<Oid>, git2::Error> {
    match repo.find_branch(name, BranchType::Local) {
        Ok(branch) => branch
            .get()
            .peel_to_commit()
            .map(|commit| Some(commit.id())),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn inspect_status(
    repo: &Repository,
    directory: &tree::Directory,
    checkout: &Path,
    hook: Option<&ManagedHookFilter>,
    summary: &mut RemoveTicketInspection,
) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut risks = Sha256::new();
    let statuses = repo.statuses(Some(
        StatusOptions::new()
            .include_untracked(true)
            .recurse_untracked_dirs(true),
    ))?;
    for entry in statuses.iter() {
        let status = entry.status() - Status::IGNORED;
        if status.is_empty()
            || hook.is_some_and(|filter| managed_hook_only(repo, filter, &entry))
            || managed_lead_context_only(repo, &entry)
        {
            continue;
        }
        record_path(&mut risks, entry.path_bytes());
        risks.update(status.bits().to_le_bytes());
        if let Some(staged) = entry.head_to_index() {
            risks.update(staged.new_file().id().as_bytes());
        }
        if let Some(unstaged) = entry.index_to_workdir()
            && !status.contains(Status::WT_DELETED)
        {
            let file = unstaged.new_file();
            if let Some(path) = file.path() {
                directory.hash_working_file(checkout, path, &mut risks)?;
            }
        }
        if status.contains(Status::WT_NEW) {
            summary.untracked_files += 1;
        }
        if !(status - Status::WT_NEW).is_empty() {
            summary.dirty_files += 1;
        }
    }
    // libgit2 may omit changes to entries the index tells Git to ignore.
    // Comparing raw bytes would misclassify paths using Git filters or sparse checkouts.
    let index = repo.index()?;
    let potentially_hidden = index.iter().filter(|entry| {
        IndexEntryFlag::from_bits_retain(entry.flags).contains(IndexEntryFlag::VALID)
            || IndexEntryExtendedFlag::from_bits_retain(entry.flags_extended)
                .contains(IndexEntryExtendedFlag::SKIP_WORKTREE)
    });
    for entry in potentially_hidden {
        summary.tracked_check_indeterminate = true;
        record_path(&mut risks, &entry.path);
        risks.update(entry.flags.to_le_bytes());
        risks.update(entry.flags_extended.to_le_bytes());
        directory.hash_working_file(checkout, tree::index_path(&entry.path)?, &mut risks)?;
    }
    if summary.tracked_check_indeterminate {
        summary.warnings.push(
            "Tracked files marked assume-unchanged or skip-worktree may have hidden changes."
                .into(),
        );
    }
    Ok(risks.finalize().into())
}

fn record_path(risks: &mut Sha256, path: &[u8]) {
    risks.update((path.len() as u64).to_le_bytes());
    risks.update(path);
}

fn managed_lead_context_only(repo: &Repository, entry: &git2::StatusEntry<'_>) -> bool {
    if entry.status() != Status::WT_NEW {
        return false;
    }
    let Some(relative) = entry.path().ok().map(Path::new) else {
        return false;
    };
    if relative != Path::new(crate::lead_context::LEAD_CONTEXT_REL_PATH) {
        return false;
    }
    repo.workdir()
        .is_some_and(crate::lead_context::is_managed_lead_context_file)
}

fn managed_hook_only(
    repo: &Repository,
    hook: &ManagedHookFilter,
    entry: &git2::StatusEntry<'_>,
) -> bool {
    let Some(relative) = entry
        .path()
        .ok()
        .map(Path::new)
        .filter(|path| hook.matches_path(path))
    else {
        return false;
    };
    let Some(current) = repo.workdir().and_then(|root| {
        read_regular_config_file(&root.join(relative))
            .ok()
            .flatten()
    }) else {
        return false;
    };
    let stripped = hook.strip_bytes(current.as_bytes());
    match entry.status() {
        Status::WT_NEW => stripped.is_none(),
        Status::WT_MODIFIED => {
            let original = repo
                .index()
                .ok()
                .and_then(|index| index.get_path(relative, 0))
                .and_then(|entry| repo.find_blob(entry.id).ok());
            stripped
                .as_deref()
                .zip(original.as_ref())
                .is_some_and(|(bytes, blob)| bytes == blob.content())
        }
        _ => false,
    }
}

pub(crate) fn inspect_ticket_removal(
    params: &InspectParams,
    active_session: bool,
    hook: Option<&ManagedHookFilter>,
) -> Inspection {
    check(params, active_session, hook).0
}

pub(crate) fn cleanup_ticket_worktree(
    params: &InspectParams,
    confirmation: CleanupConfirmation,
    preflight: Inspection,
    stopped_worker: bool,
) -> RemoveTicketOutcome {
    cleanup_ticket_worktree_inner(
        params,
        confirmation,
        preflight,
        stopped_worker,
        #[cfg(test)]
        |_| {},
    )
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupCheckpoint {
    BeforeCheckoutRemoval,
    BeforeAdminQuarantine,
}

fn cleanup_ticket_worktree_inner(
    params: &InspectParams,
    confirmation: CleanupConfirmation,
    preflight: Inspection,
    stopped_worker: bool,
    #[cfg(test)] checkpoint: impl Fn(CleanupCheckpoint),
) -> RemoveTicketOutcome {
    let (mut inspection, target) = check(params, false, None);
    let stopped_reviewed_session = stopped_worker && preflight.summary.active_session;
    verify_unchanged_target(&mut inspection, &preflight);
    drop(preflight);
    if let Some(outcome) = inspection.refusal(&confirmation, stopped_reviewed_session) {
        return outcome;
    }
    let mut target = target.expect("cleanup requires a verified target");
    let branch = inspection
        .summary
        .branch_name
        .clone()
        .expect("verified local branch");
    let expected_detached_head = inspection.detached_head.as_deref();
    #[cfg(test)]
    checkpoint(CleanupCheckpoint::BeforeCheckoutRemoval);
    if let Err(Blocked(status, reason, message)) =
        verify_branch(params, &target, &branch, expected_detached_head)
    {
        inspection.block(status, reason, message);
        return inspection
            .refusal(&confirmation, stopped_reviewed_session)
            .expect("verification failed");
    }

    let id = &params.ticket.id;
    let mut outcome = removal_outcome(id.clone(), RemoveStatus::PartialFailure);
    let relocated = match remove_checkout_and_quarantine_admin(
        params,
        &target,
        inspection.checkout,
        &branch,
        expected_detached_head,
        #[cfg(test)]
        || checkpoint(CleanupCheckpoint::BeforeAdminQuarantine),
    ) {
        Ok(path) => path,
        Err((warning, guidance)) => {
            outcome.warnings.push(warning);
            outcome.guidance = Some(guidance.into());
            outcome.inspection = Some(inspect_ticket_removal(params, false, None).summary);
            return outcome;
        }
    };
    outcome.worktree_removed = true;
    if let Err(error) = purge_quarantined_admin(&relocated, target.admin_directory.take()) {
        outcome.warnings.push(format!(
            "Could not fully remove quarantined Git metadata at {}: {error}. Local branch {branch} was retained.",
            relocated.display(),
        ));
        outcome.guidance = Some("Review the quarantined metadata and retained local branch before removing either manually.".into());
        outcome.inspection = Some(inspection.summary);
        return outcome;
    }
    match delete_branch(&target, id, &branch) {
        Ok(()) => {
            outcome.branch_deleted = true;
            outcome.status = RemoveStatus::Removed;
        }
        Err(error) => {
            outcome
                .warnings
                .push(format!("Local branch {branch} was retained: {error}"));
            outcome.guidance = Some(format!(
                "Review the branch and make sure it is checked out nowhere before running git branch -D {branch} in {}.",
                target.primary.display()
            ));
        }
    }
    outcome.inspection = Some(inspection.summary);
    outcome
}

fn verify_unchanged_target(inspection: &mut Inspection, preflight: &Inspection) {
    let same_checkout = match (&preflight.checkout, &inspection.checkout) {
        (Some(before), Some(after)) => before.matches(after),
        (None, None) => Ok(()),
        _ => Err(io::Error::other(
            "checkout presence changed during removal; inspect it again",
        )),
    };
    if inspection.summary.can_cleanup
        && let Err(error) = same_checkout
    {
        inspection.block(
            Ownership::Ambiguous,
            Refusal::OwnershipUnverified,
            error.to_string(),
        );
    }
    if inspection.summary.can_cleanup
        && preflight.summary.branch_name != inspection.summary.branch_name
    {
        inspection.block(
            Ownership::Ambiguous,
            Refusal::InvalidBranchName,
            "Branch attribution changed during removal".into(),
        );
    }
}

fn verify_branch(
    params: &InspectParams,
    target: &Target,
    branch: &str,
    expected_detached_head: Option<&str>,
) -> Result<(), Blocked> {
    let id = &params.ticket.id;
    // Paths and Git metadata may change independently of the dispatcher.
    let attributed = target.verify_admin(id)?;
    let (current, detached_head) = inspect_branch(params, target, attributed.as_deref())?;
    if current != branch || detached_head.as_deref() != expected_detached_head {
        return Err(Blocked::branch(
            "Branch attribution or worktree HEAD changed during cleanup",
        ));
    }
    Ok(())
}

fn remove_checkout_and_quarantine_admin(
    params: &InspectParams,
    target: &Target,
    inspected: Option<tree::Directory>,
    branch: &str,
    expected_detached_head: Option<&str>,
    #[cfg(test)] before_quarantine: impl FnOnce(),
) -> Result<PathBuf, (String, &'static str)> {
    let checkout = &target.checkout;
    remove_verified_directory(checkout, inspected).map_err(|error| {
        (
            format!("Could not fully remove {}: {error}", checkout.display()),
            "Close processes using the worktree and resolve the reported issue before retrying, or choose Dismiss only.",
        )
    })?;
    require_absent(checkout, "checkout reappeared during removal")
        .and_then(|()| {
            #[cfg(test)]
            before_quarantine();
            verify_branch(params, target, branch, expected_detached_head)
                .map_err(|Blocked(_, _, message)| io::Error::other(message))
        })
        .and_then(|_| {
            let admin = target.admin_directory.as_ref().expect("verified admin");
            admin.quarantine(&target.admin, &target.gitdir)
        })
        .map_err(|error| {
            (
                format!(
                    "Checkout removed. Could not quarantine Git metadata at {}: {error}",
                    target.admin.display()
                ),
                "Resolve the Git metadata issue and retry, or choose Dismiss only.",
            )
        })
}

fn purge_quarantined_admin(path: &Path, inspected: Option<tree::Directory>) -> io::Result<()> {
    remove_verified_directory(path, inspected)?;
    std::fs::remove_dir(path.parent().expect("quarantine parent"))
}

fn delete_branch(
    target: &Target,
    id: &str,
    name: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if !valid_ticket_branch(id, name) {
        return Err("invalid local Fleet branch".into());
    }
    require_absent(&target.checkout, "checkout reappeared during removal")?;
    require_absent(
        &target.admin,
        "Git worktree metadata reappeared during removal",
    )?;
    let mut branch = match target.repo.find_branch(name, BranchType::Local) {
        Ok(branch) => branch,
        Err(error) if error.code() == ErrorCode::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    ensure_unselected(&target.repo, &format!("refs/heads/{name}"))?;
    if Some(branch.get().peel_to_commit()?.id()) != target.branch_tip {
        return Err("branch tip changed during cleanup".into());
    }
    let base = BaseAncestry::load(&target.primary, &target.repo, target.branch_tip)
        .map_err(|Blocked(_, _, message)| message)?;
    if base != target.base || base.protects(name) {
        return Err("the configured base branch or its ancestry changed during cleanup".into());
    }
    branch.delete()?;
    Ok(())
}

fn remove_verified_directory(path: &Path, inspected: Option<tree::Directory>) -> io::Result<()> {
    if let Some(directory) = inspected {
        retry_worktree_removal(|| directory.remove(path))?;
    }
    require_absent(path, "a directory remains at the verified path")
}

mod tree;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tc_111_10_revalidates_head_before_checkout_removal_and_admin_quarantine() {
        use crate::{admission::TrustedProject, worktree::provision};
        use core_protocol::{ProjectInfo, TicketDiff, TicketLane, TicketTelemetry};

        let id = "T-111";
        for changed_at in [
            CleanupCheckpoint::BeforeCheckoutRemoval,
            CleanupCheckpoint::BeforeAdminQuarantine,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let primary = dir.path().join("primary");
            let repo = Repository::init(&primary).unwrap();
            let gitdir = repo.commondir().to_owned();
            let admin = gitdir.join("worktrees").join(id);
            repo.set_head("refs/heads/main").unwrap();
            let tree = repo
                .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
                .unwrap();
            let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            let original = repo
                .commit(Some("HEAD"), &signature, &signature, "base", &tree, &[])
                .unwrap();
            let changed = repo
                .commit(
                    None,
                    &signature,
                    &signature,
                    "unreviewed detached commit",
                    &tree,
                    &[],
                )
                .unwrap();
            let root = dir.path().join("worktrees");
            let worktree = provision(&primary, id, "fixture", Some(&root)).unwrap();
            let before_checkout = changed_at == CleanupCheckpoint::BeforeCheckoutRemoval;
            if !before_checkout {
                Repository::open(&worktree.path)
                    .unwrap()
                    .set_head_detached(original)
                    .unwrap();
            }
            let params = InspectParams {
                ticket: TaskTicket {
                    id: id.into(),
                    parent_id: None,
                    title: "Removal fixture".into(),
                    harness_id: "codex".into(),
                    branch_name: worktree.branch.clone(),
                    worktree_path: Some(worktree.path.clone()),
                    detached: false,
                    lane: TicketLane::ReadyToMerge,
                    diff: TicketDiff {
                        added: 0,
                        removed: 0,
                        files_changed: 0,
                    },
                    telemetry: TicketTelemetry {
                        cost_usd: 0.0,
                        cache_hit_ratio: 0.0,
                    },
                },
                path: Some(worktree.path.clone()),
                project: Some(ProjectBinding {
                    trusted: TrustedProject::new(&primary).unwrap(),
                    config: ProjectConfig::default(),
                    info: ProjectInfo {
                        path: primary.display().to_string(),
                        name: "primary".into(),
                        branch: Some("main".into()),
                        default_base_branch: "main".into(),
                        base_branches: vec!["main".into()],
                        harnesses: Default::default(),
                    },
                }),
                root,
                other_workspaces: Vec::new(),
            };
            let preflight = inspect_ticket_removal(&params, false, None);
            assert!(preflight.summary.can_cleanup, "{:?}", preflight.summary);
            let confirmation =
                CleanupConfirmation::Forced(preflight.summary.confirmation_token.clone());
            let written_head = format!("{changed}\n");
            let outcome = cleanup_ticket_worktree_inner(
                &params,
                confirmation,
                preflight,
                false,
                |checkpoint| {
                    if checkpoint == changed_at {
                        fs::write(admin.join("HEAD"), &written_head).unwrap();
                    }
                },
            );

            assert!(!outcome.worktree_removed && !outcome.branch_deleted && !outcome.state_removed);
            assert_eq!(worktree.path.exists(), before_checkout);
            assert_eq!(
                fs::read_to_string(admin.join("HEAD")).unwrap(),
                written_head
            );
            assert!(admin.join("fleet-ownership.json").is_file());
            assert_eq!(local_tip(&repo, &worktree.branch).unwrap(), Some(original));
            if before_checkout {
                assert_eq!(outcome.status, RemoveStatus::Refused, "{outcome:?}");
                assert_eq!(outcome.refusal_reason, Some(Refusal::InvalidBranchName));
            } else {
                assert_eq!(outcome.status, RemoveStatus::PartialFailure, "{outcome:?}");
                assert!(
                    outcome
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("worktree HEAD changed"))
                );
                let refreshed = inspect_ticket_removal(&params, false, None);
                assert_eq!(
                    refreshed.detached_head.as_deref(),
                    Some(written_head.trim())
                );
                assert_eq!(outcome.inspection, Some(refreshed.summary));
            }
        }
    }

    #[test]
    fn tc_111_05_unresolved_base_references_still_protect_local_names() {
        let stable = "refs/heads/stable";
        let alias = "refs/heads/fleet/t-111-fixture";
        let remote_alias = "refs/remotes/origin/stable";
        for next in [None, Some(stable), Some(remote_alias)] {
            let dir = tempfile::tempdir().unwrap();
            let repo = Repository::init(dir.path()).unwrap();
            fs::create_dir(dir.path().join(".fleet")).unwrap();
            fs::write(
                dir.path().join(".fleet/config.toml"),
                "base_branch = 'stable'\n",
            )
            .unwrap();
            repo.reference_symbolic(stable, alias, false, "fixture")
                .unwrap();
            if let Some(next) = next {
                repo.reference_symbolic(alias, next, false, "fixture")
                    .unwrap();
            }
            if next == Some(remote_alias) {
                repo.reference_symbolic(
                    remote_alias,
                    "refs/heads/fleet/t-112-target",
                    false,
                    "fixture",
                )
                .unwrap();
            }
            let base = BaseAncestry::load(dir.path(), &repo, None)
                .unwrap_or_else(|error| panic!("{}", error.2));
            assert!(base.tip.is_none() && base.ahead.is_none());
            assert!(base.protects("stable"));
            assert!(base.protects("fleet/T-111-fixture"));
            assert_eq!(
                base.protects("fleet/t-112-target"),
                next == Some(remote_alias)
            );
        }
    }

    #[test]
    fn tc_111_05_base_tip_change_preserves_the_local_branch() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("primary");
        let repo = Repository::init(&primary).unwrap();
        repo.set_head("refs/heads/main").unwrap();
        let branch = "fleet/t-111-fixture";
        let (head, moved_base) = {
            let tree = repo
                .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
                .unwrap();
            let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            let head = repo
                .commit(
                    Some("HEAD"),
                    &signature,
                    &signature,
                    "merged ticket",
                    &tree,
                    &[],
                )
                .unwrap();
            repo.branch(branch, &repo.find_commit(head).unwrap(), false)
                .unwrap();
            let moved_base = repo
                .commit(None, &signature, &signature, "replacement base", &tree, &[])
                .unwrap();
            (head, moved_base)
        };
        let base = BaseAncestry::load(&primary, &repo, Some(head))
            .unwrap_or_else(|error| panic!("{}", error.2));
        assert_eq!(base.ahead, Some(0));
        repo.find_reference("refs/heads/main")
            .unwrap()
            .set_target(moved_base, "move base during cleanup")
            .unwrap();
        let target = Target {
            gitdir: repo.path().to_owned(),
            admin: repo.path().join("worktrees/T-111"),
            checkout: temp.path().join("absent-checkout"),
            repo,
            primary,
            admin_directory: None,
            branch_tip: Some(head),
            base,
        };
        let error = delete_branch(&target, "T-111", branch).unwrap_err();
        assert!(error.to_string().contains("ancestry changed"));
        assert_eq!(local_tip(&target.repo, branch).unwrap(), Some(head));
    }

    #[test]
    fn tc_111_06_replacement_after_directory_inspection_is_preserved() {
        for initially_present in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let checkout = temp.path().join("checkout");
            let moved = temp.path().join("moved");
            if initially_present {
                fs::create_dir(&checkout).unwrap();
                fs::write(checkout.join("original"), "preserve").unwrap();
            }
            let inspected = tree::Directory::open_optional(&checkout).unwrap();
            if initially_present {
                fs::rename(&checkout, &moved).unwrap();
            }

            fs::create_dir(&checkout).unwrap();
            let sentinel = checkout.join("unrelated");
            fs::write(&sentinel, "preserve").unwrap();
            assert!(remove_verified_directory(&checkout, inspected).is_err());
            assert_eq!(fs::read_to_string(sentinel).unwrap(), "preserve");
            if initially_present {
                assert_eq!(
                    fs::read_to_string(moved.join("original")).unwrap(),
                    "preserve"
                );
            }
        }
    }
}
