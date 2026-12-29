//! Dependency reuse for workers in existing worktrees.

#[cfg(unix)]
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use core_protocol::ProjectConfig;
#[cfg(any(windows, test))]
mod mount_point;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(unix)]
use unix::{LinkPlan, OwnedLink};
#[cfg(windows)]
use windows::{LinkPlan, OwnedLink};

use crate::pty::PtyCommand;

#[cfg(test)]
mod tests;

/// A worker's launch settings and the links created by a successful preparation.
///
/// Keep the handle until workers finish, then call [Self::cleanup]. The caller
/// coordinates filesystem changes with preparation and cleanup, which must
/// run while other processes are not editing those paths.
#[derive(Debug)]
#[must_use = "keep this handle to clean up the links after the worker exits"]
pub struct DependencyReuse {
    worktree: PathBuf,
    cargo_target: PathBuf,
    owned: Vec<OwnedLink>,
}

/// Preparation failed and some owned entries could not be rolled back.
/// Retain this error to retry cleanup without relying on path ownership alone.
#[derive(Debug)]
pub struct PrepareRollbackError {
    setup: io::Error,
    rollback: io::Error,
    pending: DependencyReuse,
}

impl std::fmt::Display for PrepareRollbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; rollback also failed: {}", self.setup, self.rollback)
    }
}

impl std::error::Error for PrepareRollbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.setup)
    }
}

impl PrepareRollbackError {
    /// Retry removing owned entries. Coordinate filesystem changes as for
    /// [`DependencyReuse::cleanup`]. Replacements are never removed.
    pub fn retry_cleanup(&mut self) -> io::Result<()> {
        self.pending.cleanup()
    }
}

impl DependencyReuse {
    /// Validate the roots, shared target, and all configured links before
    /// creating any links. A missing source or destination parent is an error.
    /// The target directory may be absent and is created by Cargo when needed.
    /// If rollback fails, downcast the inner error to [`PrepareRollbackError`]
    /// to retain ownership and retry cleanup.
    pub fn prepare(
        source_repo: &Path,
        worktree: &Path,
        config: &ProjectConfig,
        shared_cargo_target: &Path,
    ) -> io::Result<Self> {
        let source = source_repo.canonicalize()?;
        let worktree: PathBuf = worktree.components().collect();
        let root = worktree.symlink_metadata()?;
        #[cfg(windows)]
        if windows::reparse(&root) {
            return Err(invalid(&worktree, "unexpected worktree reparse point"));
        }
        if !root.is_dir() {
            return Err(invalid(&worktree, "expected a real worktree directory"));
        }
        let worktree = worktree.canonicalize()?;
        if !source.is_dir() || source == worktree {
            return Err(invalid(&source, "expected a distinct source directory"));
        }
        let cargo_target = resolve_cargo_target(shared_cargo_target)?;
        if cargo_target.starts_with(&worktree) {
            return Err(invalid(
                &cargo_target,
                "Cargo target is inside the worktree",
            ));
        }

        let metadata = git_metadata_roots(&source)?;
        #[cfg(unix)]
        let mut destinations = HashSet::new();
        let mut plans = Vec::new();
        for configured in &config.junction_paths {
            let relative = dependency_path(configured)?;
            #[cfg(unix)]
            {
                let destination = worktree.join(&relative);
                if destination.starts_with(&source) && source.starts_with(&worktree) {
                    return Err(invalid(
                        &destination,
                        "destination is inside the source repo",
                    ));
                }
                if !destinations.insert(relative.clone()) {
                    return Err(invalid(configured, "duplicate dependency path"));
                }
            }
            let candidate = source.join(&relative);
            let target = candidate
                .canonicalize()
                .map_err(|err| at_path(&candidate, err))?;
            if target == source || !target.starts_with(&source) || !target.is_dir() {
                return Err(invalid(
                    &candidate,
                    "expected a directory within the source repo",
                ));
            }
            // Check the resolved location too: a harmless-looking source alias
            // can otherwise link the worker directly into Git administration.
            if has_git_component(&target) || metadata.iter().any(|root| target.starts_with(root)) {
                return Err(invalid(&candidate, "dependency target is Git metadata"));
            }
            #[cfg(windows)]
            let plan = {
                let plan = LinkPlan::new(&worktree, &relative, target.clone())?;
                plan.validate_destination(&source, &plans)?;
                plan
            };
            if target.starts_with(&worktree) || worktree.starts_with(&target) {
                return Err(invalid(
                    &candidate,
                    "dependency target overlaps the worktree",
                ));
            }
            #[cfg(unix)]
            let plan = LinkPlan::new(&worktree, &relative, target)?;
            plans.push(plan);
        }

        let mut reuse = Self {
            worktree,
            cargo_target,
            owned: Vec::new(),
        };
        reuse.install(plans)?;
        Ok(reuse)
    }

    /// Set the working directory and Cargo target for this direct worker.
    pub fn configure_command(&self, command: &mut PtyCommand) {
        #[cfg(unix)]
        command.current_dir(&self.worktree);
        #[cfg(windows)]
        command.cwd(&self.worktree);
        command.env("CARGO_TARGET_DIR", &self.cargo_target);
    }

    /// Remove owned links still at their original locations. Missing or
    /// replaced entries are skipped. Failed removals can be retried.
    pub fn cleanup(&mut self) -> io::Result<()> {
        let mut first_error = None;
        self.owned.retain(|link| match link.remove(&self.worktree) {
            Ok(()) => false,
            Err(error) => {
                first_error.get_or_insert(error);
                true
            }
        });
        first_error.map_or(Ok(()), Err)
    }

    fn install(&mut self, plans: impl IntoIterator<Item = LinkPlan>) -> io::Result<()> {
        for plan in plans {
            let result = plan.create();
            #[cfg(unix)]
            let result = result.map_err(|error| (error, None));
            match result {
                Ok(link) => self.owned.push(link),
                Err((error, incomplete)) => return Err(self.failed_install(error, incomplete)),
            }
        }
        Ok(())
    }

    fn failed_install(&mut self, setup: io::Error, incomplete: Option<OwnedLink>) -> io::Error {
        self.owned.extend(incomplete);
        match self.cleanup() {
            Ok(()) => setup,
            Err(rollback) => io::Error::new(
                setup.kind(),
                PrepareRollbackError {
                    setup,
                    rollback,
                    pending: Self {
                        worktree: self.worktree.clone(),
                        cargo_target: self.cargo_target.clone(),
                        owned: std::mem::take(&mut self.owned),
                    },
                },
            ),
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{
        AtFlags, FileType, Mode, OFlags, Stat, fstat, open, openat, statat, symlinkat, unlinkat,
    };
    use rustix::io::Errno;
    use std::os::fd::OwnedFd;

    #[derive(Debug)]
    pub(super) struct LinkPlan {
        relative: PathBuf,
        destination: PathBuf,
        target: PathBuf,
        parent: OwnedFd,
        parent_stat: Stat,
    }

    impl LinkPlan {
        pub(super) fn new(worktree: &Path, relative: &Path, target: PathBuf) -> io::Result<Self> {
            let destination = worktree.join(relative);
            let parent =
                open_parent(worktree, relative).map_err(|err| at_path(&destination, err.into()))?;
            let parent_stat = fstat(&parent)?;
            let name = relative.file_name().unwrap();
            match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => Ok(Self {
                    relative: relative.to_owned(),
                    destination,
                    target,
                    parent,
                    parent_stat,
                }),
                Ok(_) => Err(at_path(&destination, io::ErrorKind::AlreadyExists.into())),
                Err(err) => Err(at_path(&destination, err.into())),
            }
        }

        pub(super) fn create(self) -> io::Result<OwnedLink> {
            let name = self.relative.file_name().unwrap();
            symlinkat(&self.target, &self.parent, name)
                .map_err(|err| at_path(&self.destination, err.into()))?;
            let stat = match statat(&self.parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(error) => {
                    // Creation succeeded. Under the caller's filesystem coordination
                    // contract this entry is still ours, even if stat failed.
                    if let Err(rollback) = unlinkat(&self.parent, name, AtFlags::empty())
                        && rollback != Errno::NOENT
                    {
                        return Err(io::Error::new(
                            io::Error::from(error).kind(),
                            format!(
                                "{}: {error}; rollback also failed: {rollback}",
                                self.destination.display()
                            ),
                        ));
                    }
                    return Err(at_path(&self.destination, error.into()));
                }
            };
            Ok(OwnedLink {
                relative: self.relative,
                parent_stat: self.parent_stat,
                stat,
            })
        }
    }

    #[derive(Debug)]
    pub(super) struct OwnedLink {
        relative: PathBuf,
        parent_stat: Stat,
        stat: Stat,
    }

    impl OwnedLink {
        pub(super) fn remove(&self, worktree: &Path) -> io::Result<()> {
            self.remove_at(worktree)
                .map_err(|err| at_path(&worktree.join(&self.relative), err))
        }

        fn remove_at(&self, worktree: &Path) -> io::Result<()> {
            let parent = match open_parent(worktree, &self.relative) {
                Ok(parent) => parent,
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            if !same_inode(&self.parent_stat, &fstat(&parent)?) {
                return Ok(());
            }

            let name = self.relative.file_name().unwrap();
            let stat = match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            // Check change time as well because a removed link's inode may be reused.
            if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                && same_inode(&self.stat, &stat)
                && self.stat.st_ctime == stat.st_ctime
                && self.stat.st_ctime_nsec == stat.st_ctime_nsec
            {
                unlinkat(&parent, name, AtFlags::empty())?;
            }
            Ok(())
        }
    }

    fn same_inode(left: &Stat, right: &Stat) -> bool {
        left.st_dev == right.st_dev && left.st_ino == right.st_ino
    }

    fn open_parent(worktree: &Path, relative: &Path) -> Result<OwnedFd, Errno> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = open(worktree, flags, Mode::empty())?;
        for component in relative.parent().unwrap().components() {
            dir = openat(&dir, component.as_os_str(), flags, Mode::empty())?;
        }
        Ok(dir)
    }
}

fn dependency_path(path: &Path) -> io::Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if !is_git_component(part) => {
                #[cfg(windows)]
                if !windows::safe_component(part) {
                    return Err(invalid(path, "ambiguous Windows dependency path"));
                }
                relative.push(part)
            }
            Component::CurDir => (),
            _ => return Err(invalid(path, "expected a safe relative dependency path")),
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(invalid(
            path,
            "expected a nonempty relative dependency path",
        ));
    }
    Ok(relative)
}

fn is_git_component(part: &std::ffi::OsStr) -> bool {
    part.as_encoded_bytes().eq_ignore_ascii_case(b".git")
}

fn has_git_component(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(part) => is_git_component(part),
        _ => false,
    })
}

// A linked worktree's .git is a file pointing to its private gitdir; that
// directory can in turn name a separate common directory. Both are metadata,
// even when their names do not contain ".git".
fn git_metadata_roots(source: &Path) -> io::Result<Vec<PathBuf>> {
    let dot_git = source.join(".git");
    let gitdir = match fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => Some(dot_git.canonicalize()?),
        Ok(meta) if meta.is_file() => {
            let contents = fs::read_to_string(&dot_git)?;
            let name = contents
                .trim()
                .strip_prefix("gitdir: ")
                .ok_or_else(|| invalid(&dot_git, "invalid Git metadata pointer"))?;
            let path = Path::new(name);
            let path = if path.is_absolute() {
                path.to_owned()
            } else {
                source.join(path)
            };
            Some(path.canonicalize().map_err(|err| at_path(&path, err))?)
        }
        Ok(_) => return Err(invalid(&dot_git, "invalid Git metadata entry")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(at_path(&dot_git, err)),
    };
    let Some(gitdir) = gitdir else {
        return Ok(Vec::new());
    };
    let mut roots = vec![gitdir.clone()];
    let common_file = gitdir.join("commondir");
    match fs::read_to_string(&common_file) {
        Ok(contents) => {
            let path = Path::new(contents.trim());
            let path = if path.is_absolute() {
                path.to_owned()
            } else {
                gitdir.join(path)
            };
            roots.push(path.canonicalize().map_err(|err| at_path(&path, err))?);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(at_path(&common_file, err)),
    }
    Ok(roots)
}

fn resolve_cargo_target(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(
            path,
            "expected an absolute Cargo target without '..'",
        ));
    }

    // Resolve the deepest existing ancestor so a symlink alias into the
    // worktree is rejected even if the target directory is still missing.
    let normalized: PathBuf = path.components().collect();
    let mut missing = Vec::new();
    for ancestor in normalized.ancestors() {
        match ancestor.symlink_metadata() {
            Ok(_) => {
                let mut target = ancestor
                    .canonicalize()
                    .map_err(|err| at_path(ancestor, err))?;
                if !target.is_dir() {
                    return Err(invalid(
                        ancestor,
                        "expected a directory for the Cargo target",
                    ));
                }
                target.extend(missing.into_iter().rev());
                return Ok(target);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(name) = ancestor.file_name() {
                    missing.push(name);
                }
            }
            Err(error) => return Err(at_path(ancestor, error)),
        }
    }
    Err(invalid(path, "could not resolve the Cargo target"))
}

fn invalid(path: &Path, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{}: {message}", path.display()),
    )
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}
