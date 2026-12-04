//! Net diff snapshots for caller-verified worktrees. No index, ref, or checkout writes.
use git2::{DiffOptions, Repository};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub added: u64,
    pub removed: u64,
    pub files_changed: u64,
}

/// Paths and local refs supplied by admission/recovery; this module never discovers worktrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registration {
    pub ticket_id: String,
    pub primary_repo: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
}
impl Registration {
    pub fn scan(&self) -> io::Result<DiffStats> {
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
        let base = primary
            .find_reference(&format!("refs/heads/{}", self.base_branch))
            .map_err(io::Error::other)?;
        let tree = base.peel_to_tree().map_err(io::Error::other)?;
        let mut options = DiffOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        let net = repo
            .diff_tree_to_workdir(Some(&tree), Some(&mut options))
            .map_err(io::Error::other)?;
        let seen: HashSet<_> = net
            .deltas()
            .filter_map(|delta| {
                delta
                    .new_file()
                    .path()
                    .or_else(|| delta.old_file().path())
                    .map(|path| path.to_owned())
            })
            .collect();

        // The net diff deliberately ignores index deltas like a staged deletion
        // followed by recreation. Its directory walk also omits ignored names
        // absent from the base tree, even if they are currently tracked. Add
        // only those missing tracked additions from a second, index-aware diff.
        // Do not disable the ignore rules or descend through ignored caches.
        let known = repo
            .diff_tree_to_workdir_with_index(Some(&tree), None)
            .map_err(io::Error::other)?;
        let mut extra = HashSet::new();
        for delta in known
            .deltas()
            .filter(|delta| delta.status() == git2::Delta::Added)
        {
            let file = delta.new_file();
            let Some(path) = file.path().filter(|path| !seen.contains(*path)) else {
                continue;
            };
            match self.worktree.join(path).symlink_metadata() {
                Ok(_) => {
                    extra.insert(path.to_owned());
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        let mut stats = DiffStats::default();
        add_stats(&net, |_| true, &mut stats)?;
        add_stats(
            &known,
            |delta| {
                delta
                    .new_file()
                    .path()
                    .is_some_and(|path| extra.contains(path))
            },
            &mut stats,
        )?;
        Ok(stats)
    }
}

fn add_stats(
    diff: &git2::Diff<'_>,
    relevant: impl Fn(&git2::DiffDelta<'_>) -> bool,
    stats: &mut DiffStats,
) -> io::Result<()> {
    stats.files_changed += diff.deltas().filter(|delta| relevant(delta)).count() as u64;
    diff.foreach(
        &mut |_, _| true,
        None,
        None,
        Some(&mut |delta, _, line| {
            if relevant(&delta) {
                match line.origin() {
                    '+' => stats.added += 1,
                    '-' => stats.removed += 1,
                    _ => {}
                }
            }
            true
        }),
    )
    .map_err(io::Error::other)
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
        // A real linked checkout has a .git file, so recursive watching there
        // preserves prompt nested edits without descending into Git metadata.
        // If a primary checkout is supplied, avoid recursively watching its
        // object database; nested edits there rely on the fallback scan.
        let worktree_mode = if common.starts_with(&worktree) {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        };
        watcher
            .watch(&worktree, worktree_mode)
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
