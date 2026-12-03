//! Dependency reuse for workers in existing Unix worktrees.

use std::collections::HashSet;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use core_protocol::ProjectConfig;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, Stat, fstat, open, openat, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;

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

impl DependencyReuse {
    /// Validate the roots, shared target, and all configured links before
    /// creating any links. A missing source or destination parent is an error.
    /// The target directory may be absent and is created by Cargo when needed.
    pub fn prepare(
        source_repo: &Path,
        worktree: &Path,
        config: &ProjectConfig,
        shared_cargo_target: &Path,
    ) -> io::Result<Self> {
        let source = source_repo.canonicalize()?;
        let worktree: PathBuf = worktree.components().collect();
        if !worktree.symlink_metadata()?.is_dir() {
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

        let mut destinations = HashSet::new();
        let mut plans = Vec::new();
        for configured in &config.junction_paths {
            let relative = dependency_path(configured)?;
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
            if target.starts_with(&worktree) || worktree.starts_with(&target) {
                return Err(invalid(
                    &candidate,
                    "dependency target overlaps the worktree",
                ));
            }
            plans.push(LinkPlan::new(&worktree, &relative, target)?);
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
        command
            .current_dir(&self.worktree)
            .env("CARGO_TARGET_DIR", &self.cargo_target);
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
            match plan.create() {
                Ok(link) => self.owned.push(link),
                Err(error) => {
                    return match self.cleanup() {
                        Ok(()) => Err(error),
                        Err(rollback) => Err(io::Error::new(
                            error.kind(),
                            format!("{error}; rollback also failed: {rollback}"),
                        )),
                    };
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct LinkPlan {
    relative: PathBuf,
    destination: PathBuf,
    target: PathBuf,
    parent: OwnedFd,
    parent_stat: Stat,
}

impl LinkPlan {
    fn new(worktree: &Path, relative: &Path, target: PathBuf) -> io::Result<Self> {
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

    fn create(self) -> io::Result<OwnedLink> {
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
struct OwnedLink {
    relative: PathBuf,
    parent_stat: Stat,
    stat: Stat,
}

impl OwnedLink {
    fn remove(&self, worktree: &Path) -> io::Result<()> {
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

fn dependency_path(path: &Path) -> io::Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if part != ".git" => relative.push(part),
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
