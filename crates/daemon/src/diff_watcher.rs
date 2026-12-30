//! Net diff snapshots for caller-verified worktrees. No index, ref, or checkout writes.
use git2::{DiffOptions, Repository};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[cfg(any(unix, windows))]
mod clean_filter;

#[cfg(any(unix, windows))]
pub use crate::ticket_session::hooks::ManagedHookFilter;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub added: u64,
    pub removed: u64,
    pub files_changed: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffDetails {
    pub stats: DiffStats,
    pub files: Vec<core_protocol::DiffFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSnapshot {
    pub base_oid: String,
    pub head_oid: String,
    pub dirty: bool,
    pub stats: DiffStats,
    pub patch: Vec<u8>,
}

impl DiffSnapshot {
    pub fn ticket_diff(&self) -> core_protocol::TicketDiff {
        core_protocol::TicketDiff {
            added: self.stats.added,
            removed: self.stats.removed,
            files_changed: self.stats.files_changed,
        }
    }
}

/// Paths and local refs supplied by admission/recovery; this module never discovers worktrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    pub ticket_id: String,
    pub primary_repo: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
    #[cfg(any(unix, windows))]
    pub managed_hook: Option<ManagedHookFilter>,
}
impl Registration {
    pub fn scan(&self) -> io::Result<DiffStats> {
        self.scan_into(None)
    }

    pub fn scan_detailed(&self) -> io::Result<DiffDetails> {
        let mut files = Vec::new();
        let stats = self.scan_into(Some(&mut files))?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(DiffDetails { stats, files })
    }

    pub fn capture_snapshot(&self) -> io::Result<DiffSnapshot> {
        let (primary, repo) = self.open_repositories()?;
        #[cfg(any(unix, windows))]
        let managed_hook = self.managed_hook.as_ref();
        #[cfg(not(any(unix, windows)))]
        let managed_hook: Option<&()> = None;
        capture_snapshot_in_repos(
            &primary,
            &repo,
            &self.worktree,
            &self.base_branch,
            managed_hook,
        )
    }

    fn scan_into(&self, files: Option<&mut Vec<core_protocol::DiffFile>>) -> io::Result<DiffStats> {
        let (primary, repo) = self.open_repositories()?;
        let base = primary
            .find_reference(&format!("refs/heads/{}", self.base_branch))
            .map_err(io::Error::other)?;
        let tree = base.peel_to_tree().map_err(io::Error::other)?;
        #[cfg(any(unix, windows))]
        let managed_hook = self.managed_hook.as_ref();
        #[cfg(not(any(unix, windows)))]
        let managed_hook: Option<&()> = None;
        scan_repos_into(&repo, &self.worktree, &tree, managed_hook, files, None)
    }

    fn open_repositories(&self) -> io::Result<(Repository, Repository)> {
        let primary = Repository::open(&self.primary_repo).map_err(io::Error::other)?;
        let repo = Repository::open(&self.worktree).map_err(io::Error::other)?;
        if self.primary_repo.canonicalize()?
            != primary
                .workdir()
                .ok_or_else(|| io::Error::other("bare primary"))?
                .canonicalize()?
            || self.worktree.canonicalize()?
                != repo
                    .workdir()
                    .ok_or_else(|| io::Error::other("bare worktree"))?
                    .canonicalize()?
            || primary.commondir().canonicalize()? != repo.commondir().canonicalize()?
            || repo
                .head()
                .map_err(io::Error::other)?
                .name()
                .map_err(io::Error::other)?
                != format!("refs/heads/{}", self.branch)
        {
            return Err(io::Error::other("worktree identity or branch changed"));
        }
        Ok((primary, repo))
    }
}

#[cfg(any(unix, windows))]
pub(crate) fn capture_standalone_snapshot(
    workspace: &Path,
    base_branch: &str,
    expected_branch: &str,
    managed_hook: Option<&ManagedHookFilter>,
) -> io::Result<DiffSnapshot> {
    let repo = Repository::open(workspace).map_err(io::Error::other)?;
    if expected_branch == base_branch
        || repo
            .head()
            .map_err(io::Error::other)?
            .name()
            .map_err(io::Error::other)?
            != format!("refs/heads/{expected_branch}")
    {
        return Err(io::Error::other("worktree identity or branch changed"));
    }
    capture_snapshot_in_repos(&repo, &repo, workspace, base_branch, managed_hook)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_standalone_snapshot(
    workspace: &Path,
    base_branch: &str,
    expected_branch: &str,
    _managed_hook: Option<&()>,
) -> io::Result<DiffSnapshot> {
    let repo = Repository::open(workspace).map_err(io::Error::other)?;
    if expected_branch == base_branch
        || repo
            .head()
            .map_err(io::Error::other)?
            .name()
            .map_err(io::Error::other)?
            != format!("refs/heads/{expected_branch}")
    {
        return Err(io::Error::other("worktree identity or branch changed"));
    }
    capture_snapshot_in_repos(&repo, &repo, workspace, base_branch, None)
}

fn capture_snapshot_in_repos(
    primary: &Repository,
    repo: &Repository,
    worktree: &Path,
    base_branch: &str,
    #[cfg(any(unix, windows))] managed_hook: Option<&ManagedHookFilter>,
    #[cfg(not(any(unix, windows)))] managed_hook: Option<&()>,
) -> io::Result<DiffSnapshot> {
    let base_ref = primary
        .find_reference(&format!("refs/heads/{base_branch}"))
        .map_err(io::Error::other)?;
    let base_commit = base_ref.peel_to_commit().map_err(io::Error::other)?;
    let base_oid = base_commit.id().to_string();
    let base_tree = base_commit.tree().map_err(io::Error::other)?;

    let head_commit = repo
        .head()
        .map_err(io::Error::other)?
        .peel_to_commit()
        .map_err(io::Error::other)?;
    let head_oid = head_commit.id().to_string();
    let head_tree = head_commit.tree().map_err(io::Error::other)?;

    let dirty = compute_dirty(repo, worktree, &head_tree, managed_hook)?;
    let mut patch = Vec::new();
    let stats = scan_repos_into(
        repo,
        worktree,
        &base_tree,
        managed_hook,
        None,
        Some(&mut patch),
    )?;
    Ok(DiffSnapshot {
        base_oid,
        head_oid,
        dirty,
        stats,
        patch,
    })
}

fn scan_repos_into(
    repo: &Repository,
    worktree: &Path,
    base_tree: &git2::Tree<'_>,
    #[cfg(any(unix, windows))] managed_hook: Option<&ManagedHookFilter>,
    #[cfg(not(any(unix, windows)))] managed_hook: Option<&()>,
    mut files: Option<&mut Vec<core_protocol::DiffFile>>,
    mut patch_out: Option<&mut Vec<u8>>,
) -> io::Result<DiffStats> {
    let mut options = DiffOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let net = repo
        .diff_tree_to_workdir(Some(base_tree), Some(&mut options))
        .map_err(io::Error::other)?;

    let mut stats = DiffStats::default();
    let mut seen = HashSet::new();
    for (index, delta) in net.deltas().enumerate() {
        let path = delta_path(&delta);
        seen.extend(path.map(Path::to_owned));
        add_delta_stats(
            repo,
            worktree,
            managed_hook,
            &net,
            index,
            &delta,
            path,
            &mut stats,
            files.as_deref_mut(),
            patch_out.as_deref_mut(),
        )?;
    }
    add_ignored_tracked_additions(
        repo,
        worktree,
        managed_hook,
        base_tree,
        &seen,
        &mut stats,
        files,
        patch_out,
    )?;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn add_ignored_tracked_additions(
    repo: &Repository,
    worktree: &Path,
    #[cfg(any(unix, windows))] managed_hook: Option<&ManagedHookFilter>,
    #[cfg(not(any(unix, windows)))] managed_hook: Option<&()>,
    tree: &git2::Tree<'_>,
    seen: &HashSet<PathBuf>,
    stats: &mut DiffStats,
    mut files: Option<&mut Vec<core_protocol::DiffFile>>,
    mut patch_out: Option<&mut Vec<u8>>,
) -> io::Result<()> {
    // The net diff ignores index-only changes. The index-aware diff also
    // finds tracked additions under ignored names absent from the base.
    let known = repo
        .diff_tree_to_workdir_with_index(Some(tree), None)
        .map_err(io::Error::other)?;
    for (index, delta) in known
        .deltas()
        .enumerate()
        .filter(|(_, delta)| delta.status() == git2::Delta::Added)
    {
        let Some(path) = delta_path(&delta).filter(|path| !seen.contains(*path)) else {
            continue;
        };
        match worktree.join(path).symlink_metadata() {
            Ok(_) => add_delta_stats(
                repo,
                worktree,
                managed_hook,
                &known,
                index,
                &delta,
                Some(path),
                stats,
                files.as_deref_mut(),
                patch_out.as_deref_mut(),
            )?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_delta_stats(
    #[cfg_attr(not(any(unix, windows)), allow(unused_variables))] repo: &Repository,
    #[cfg_attr(not(any(unix, windows)), allow(unused_variables))] worktree: &Path,
    #[cfg(any(unix, windows))] managed_hook: Option<&ManagedHookFilter>,
    #[cfg(not(any(unix, windows)))] _managed_hook: Option<&()>,
    diff: &git2::Diff<'_>,
    index: usize,
    #[cfg_attr(not(any(unix, windows)), allow(unused_variables))] delta: &git2::DiffDelta<'_>,
    #[cfg_attr(not(any(unix, windows)), allow(unused_variables))] path: Option<&Path>,
    stats: &mut DiffStats,
    mut files: Option<&mut Vec<core_protocol::DiffFile>>,
    mut patch_out: Option<&mut Vec<u8>>,
) -> io::Result<()> {
    #[cfg(any(unix, windows))]
    if let Some(filter) = managed_hook
        && path.is_some_and(|path| filter.matches_path(path))
        && add_managed_hook_stats(
            repo,
            worktree,
            filter,
            delta,
            stats,
            files.as_deref_mut(),
            patch_out.as_deref_mut(),
        )?
    {
        return Ok(());
    }
    stats.files_changed += 1;
    let (added, removed) =
        if let Some(mut patch) = git2::Patch::from_diff(diff, index).map_err(io::Error::other)? {
            let line_stats = patch_line_stats(&patch)?;
            if let Some(out) = patch_out {
                let buf = patch.to_buf().map_err(io::Error::other)?;
                append_patch_bytes(out, &buf);
            }
            line_stats
        } else {
            (0, 0)
        };
    stats.added += added;
    stats.removed += removed;
    if let Some(files) = files {
        files.push(core_protocol::DiffFile {
            path: path.map(normalize_diff_path).unwrap_or_default(),
            added,
            removed,
        });
    }
    Ok(())
}

fn append_patch_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(bytes);
}

fn compute_dirty(
    repo: &Repository,
    #[cfg_attr(not(any(unix, windows)), allow(unused_variables))] worktree: &Path,
    head_tree: &git2::Tree<'_>,
    #[cfg(any(unix, windows))] managed_hook: Option<&ManagedHookFilter>,
    #[cfg(not(any(unix, windows)))] _managed_hook: Option<&()>,
) -> io::Result<bool> {
    let staged = repo
        .diff_tree_to_index(Some(head_tree), None, None)
        .map_err(io::Error::other)?;
    for delta in staged.deltas() {
        #[cfg(any(unix, windows))]
        if let Some(filter) = managed_hook
            && delta_path(&delta).is_some_and(|path| filter.matches_path(path))
        {
            if managed_hook_index_differs(repo, filter, &delta)? {
                return Ok(true);
            }
            continue;
        }
        return Ok(true);
    }

    let mut options = DiffOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    let unstaged = repo
        .diff_index_to_workdir(None, Some(&mut options))
        .map_err(io::Error::other)?;
    for delta in unstaged.deltas() {
        #[cfg(any(unix, windows))]
        if let Some(filter) = managed_hook
            && delta_path(&delta).is_some_and(|path| filter.matches_path(path))
        {
            if managed_hook_workdir_differs(repo, worktree, filter, &delta)? {
                return Ok(true);
            }
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

fn delta_path<'diff>(delta: &git2::DiffDelta<'diff>) -> Option<&'diff Path> {
    delta.new_file().path().or_else(|| delta.old_file().path())
}

fn normalize_diff_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn patch_line_stats(patch: &git2::Patch<'_>) -> io::Result<(u64, u64)> {
    let (_, added, removed) = patch.line_stats().map_err(io::Error::other)?;
    Ok((added as u64, removed as u64))
}

#[cfg(any(unix, windows))]
fn managed_hook_index_differs(
    repo: &Repository,
    filter: &ManagedHookFilter,
    delta: &git2::DiffDelta<'_>,
) -> io::Result<bool> {
    use git2::FileMode::{Blob, BlobExecutable, Unreadable};

    let relative = filter.relative_path();
    let old_mode = delta.old_file().mode();
    let new_mode = delta.new_file().mode();
    let base = match old_mode {
        Blob | BlobExecutable => Some(
            repo.find_blob(delta.old_file().id())
                .map_err(io::Error::other)?,
        ),
        Unreadable => None,
        _ => return Ok(true),
    };
    let current = match new_mode {
        Blob | BlobExecutable => {
            let blob = repo
                .find_blob(delta.new_file().id())
                .map_err(io::Error::other)?;
            filter
                .strip_bytes(blob.content())
                .map(|bytes| clean_filter::apply(repo, relative, bytes))
                .transpose()
                .map_err(io::Error::other)?
        }
        Unreadable => None,
        _ => return Ok(true),
    };
    let old = base.as_ref().map(git2::Blob::content);
    let new = current.as_deref();
    Ok(old != new || (new.is_some() && old_mode != new_mode))
}

#[cfg(any(unix, windows))]
fn managed_hook_workdir_differs(
    repo: &Repository,
    worktree: &Path,
    filter: &ManagedHookFilter,
    delta: &git2::DiffDelta<'_>,
) -> io::Result<bool> {
    let Some((base, current, old_mode, new_mode)) =
        read_managed_hook_sides(repo, worktree, filter, delta)?
    else {
        return Ok(true);
    };
    let old = base.as_ref().map(git2::Blob::content);
    let new = current.as_deref();
    Ok(old != new || (new.is_some() && old_mode != new_mode))
}

#[cfg(any(unix, windows))]
type ManagedHookSides<'a> = (
    Option<git2::Blob<'a>>,
    Option<Vec<u8>>,
    git2::FileMode,
    git2::FileMode,
);

#[cfg(any(unix, windows))]
fn read_managed_hook_sides<'a>(
    repo: &'a Repository,
    worktree: &Path,
    filter: &ManagedHookFilter,
    delta: &git2::DiffDelta<'_>,
) -> io::Result<Option<ManagedHookSides<'a>>> {
    use git2::FileMode::{Blob, BlobExecutable, Unreadable};

    let relative = filter.relative_path();
    let old_mode = delta.old_file().mode();
    let new_mode = delta.new_file().mode();
    let base = match old_mode {
        Blob | BlobExecutable => Some(
            repo.find_blob(delta.old_file().id())
                .map_err(io::Error::other)?,
        ),
        Unreadable => None,
        _ => return Ok(None),
    };
    let path = worktree.join(relative);
    let current = match path.symlink_metadata() {
        Ok(metadata)
            if metadata.is_file()
                && matches!(new_mode, Blob | BlobExecutable)
                && path.parent().is_some_and(|parent| {
                    parent
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_dir())
                }) =>
        {
            filter.strip_bytes(&std::fs::read(path)?)
        }
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let current = current
        .map(|bytes| clean_filter::apply(repo, relative, bytes))
        .transpose()
        .map_err(io::Error::other)?;
    Ok(Some((base, current, old_mode, new_mode)))
}

#[cfg(any(unix, windows))]
fn add_managed_hook_stats(
    repo: &Repository,
    worktree: &Path,
    filter: &ManagedHookFilter,
    delta: &git2::DiffDelta<'_>,
    stats: &mut DiffStats,
    files: Option<&mut Vec<core_protocol::DiffFile>>,
    patch_out: Option<&mut Vec<u8>>,
) -> io::Result<bool> {
    let Some((base, current, old_mode, new_mode)) =
        read_managed_hook_sides(repo, worktree, filter, delta)?
    else {
        return Ok(false);
    };
    let relative = filter.relative_path();
    let old = base.as_ref().map(git2::Blob::content);
    let new = current.as_deref();
    // Libgit2 already accounts for core.filemode in the delta's mode fields.
    let changed = old != new || (new.is_some() && old_mode != new_mode);
    if changed {
        stats.files_changed += 1;
    }
    let (added, removed) = if old != new {
        let attribute = repo
            .get_attr(relative, "diff", git2::AttrCheckFlags::FILE_THEN_INDEX)
            .map_err(io::Error::other)?;
        let mut options = DiffOptions::new();
        let options = match git2::AttrValue::from_string(attribute) {
            git2::AttrValue::False => {
                if let Some(out) = patch_out
                    && changed
                {
                    let path_str = normalize_diff_path(relative);
                    let old_label =
                        old.map_or_else(|| "/dev/null".to_string(), |_| format!("a/{path_str}"));
                    let new_label =
                        new.map_or_else(|| "/dev/null".to_string(), |_| format!("b/{path_str}"));
                    let header = format!(
                        "diff --git a/{path_str} b/{path_str}\nBinary files {old_label} and {new_label} differ\n"
                    );
                    append_patch_bytes(out, header.as_bytes());
                }
                if let (Some(files), true) = (files, changed) {
                    files.push(core_protocol::DiffFile {
                        path: normalize_diff_path(relative),
                        added: 0,
                        removed: 0,
                    });
                }
                return Ok(true);
            }
            git2::AttrValue::True => Some(options.force_text(true)),
            _ => None,
        };
        let mut patch = git2::Patch::from_buffers(
            old.unwrap_or_default(),
            old.map(|_| relative),
            new.unwrap_or_default(),
            new.map(|_| relative),
            options,
        )
        .map_err(io::Error::other)?;
        if let Some(out) = patch_out
            && changed
        {
            let buf = patch.to_buf().map_err(io::Error::other)?;
            append_patch_bytes(out, &buf);
        }
        let (added, removed) = patch_line_stats(&patch)?;
        stats.added += added;
        stats.removed += removed;
        (added, removed)
    } else {
        if let Some(out) = patch_out
            && changed
        {
            let path_str = normalize_diff_path(relative);
            let header = format!(
                "diff --git a/{path_str} b/{path_str}\nold mode {:06o}\nnew mode {:06o}\n",
                u32::from(old_mode),
                u32::from(new_mode)
            );
            append_patch_bytes(out, header.as_bytes());
        }
        (0, 0)
    };
    if let (Some(files), true) = (files, changed) {
        files.push(core_protocol::DiffFile {
            path: normalize_diff_path(relative),
            added,
            removed,
        });
    }
    Ok(true)
}

const QUIET: Duration = Duration::from_millis(300);
const MAX_BATCH: Duration = Duration::from_secs(1);
const RESCAN: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Changes {
    stopped: AtomicBool,
    times: Mutex<Option<(Instant, Instant)>>,
}

struct Active {
    registration: Registration,
    updates: watch::Receiver<Option<DiffStats>>,
    changes: Arc<Changes>,
    wake: mpsc::SyncSender<()>,
    join: Option<thread::JoinHandle<()>>,
}

impl Active {
    fn stop(&self) {
        self.changes.stopped.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

/// Per-ticket workers own OS watchers and keep recurring Git scans off the executor.
#[derive(Default)]
pub struct Watcher {
    active: HashMap<String, Active>,
}
impl Watcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Idempotent for the same record; a different record requires unregister.
    /// Setup and its initial scan are synchronous.
    pub fn register(
        &mut self,
        record: Registration,
    ) -> io::Result<watch::Receiver<Option<DiffStats>>> {
        if let Some(active) = self.active.get(&record.ticket_id) {
            return if active.registration == record {
                Ok(active.updates.clone())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "ticket already registered",
                ))
            };
        }
        let (wake, rx) = mpsc::sync_channel(1);
        let changes = Arc::new(Changes::default());
        let mut watcher = RecommendedWatcher::new(
            {
                let changes = Arc::clone(&changes);
                let signal = wake.clone();
                move |event: notify::Result<notify::Event>| {
                    // Our own reads can produce access events on some hosts.
                    if event
                        .is_ok_and(|e| matches!(e.kind, EventKind::Access(_)) && !e.need_rescan())
                    {
                        return;
                    }
                    let mut times = changes.times.lock().unwrap_or_else(|p| p.into_inner());
                    let now = Instant::now();
                    times.get_or_insert((now, now)).1 = now;
                    let _ = signal.try_send(());
                }
            },
            Config::default().with_follow_symlinks(false),
        )
        .map_err(io::Error::other)?;
        let worktree = record.worktree.canonicalize()?;
        let repo = Repository::open(&worktree).map_err(io::Error::other)?;
        let common = repo.commondir().canonicalize()?;
        let admin = repo.path().canonicalize()?;
        // Accept only isolated linked checkouts: every accepted checkout gets
        // a recursive watcher without traversing the Git object database.
        if !repo.is_worktree() || common.starts_with(&worktree) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "watching requires an isolated linked worktree",
            ));
        }
        watcher
            .watch(&worktree, RecursiveMode::Recursive)
            .map_err(io::Error::other)?;
        watcher
            .watch(&common, RecursiveMode::NonRecursive)
            .map_err(io::Error::other)?;
        if admin != common {
            watcher
                .watch(&admin, RecursiveMode::NonRecursive)
                .map_err(io::Error::other)?;
        }
        let heads = common.join("refs/heads");
        if heads.is_dir() {
            watcher
                .watch(&heads, RecursiveMode::Recursive)
                .map_err(io::Error::other)?;
        }
        // Attach before scanning so concurrent edits during setup wake the worker.
        let (updates, receiver) = watch::channel(Some(record.scan()?));
        let worker_record = record.clone();
        let worker_changes = Arc::clone(&changes);
        let join = thread::Builder::new()
            .name("fleet-diff-watcher".into())
            .spawn(move || worker(worker_record, worker_changes, rx, updates, watcher))?;
        self.active.insert(
            record.ticket_id.clone(),
            Active {
                registration: record,
                updates: receiver.clone(),
                changes,
                wake,
                join: Some(join),
            },
        );
        Ok(receiver)
    }

    /// Synchronously stop and join this watcher. Call outside the async executor.
    pub fn unregister(&mut self, ticket: &str) {
        if let Some(mut active) = self.active.remove(ticket) {
            active.stop();
            if let Some(join) = active.join.take() {
                let _ = join.join();
            }
        }
    }

    pub fn registration(&self, ticket: &str) -> Option<&Registration> {
        self.active.get(ticket).map(|a| &a.registration)
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        for active in self.active.values() {
            active.stop();
        }
        for active in self.active.values_mut() {
            if let Some(join) = active.join.take() {
                let _ = join.join();
            }
        }
    }
}

fn worker(
    record: Registration,
    changes: Arc<Changes>,
    rx: mpsc::Receiver<()>,
    updates: watch::Sender<Option<DiffStats>>,
    _watcher: RecommendedWatcher,
) {
    let mut fallback = Instant::now() + RESCAN;
    while !changes.stopped.load(Ordering::Acquire) {
        let wait = {
            let mut times = changes.times.lock().unwrap_or_else(|p| p.into_inner());
            let next = times.map_or(fallback, |(first, last)| {
                (first + MAX_BATCH).min(last + QUIET)
            });
            let wait = next.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                *times = None;
            }
            wait
        };
        if !wait.is_zero() {
            if matches!(
                rx.recv_timeout(wait),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                break;
            }
            continue;
        }
        if let Ok(stats) = record.scan() {
            updates.send_if_modified(|old| {
                if *old == Some(stats) {
                    return false;
                }
                *old = Some(stats);
                true
            });
        }
        fallback = Instant::now() + RESCAN;
    }
}
