//! Startup discovery and explicit maintenance of Fleet worktree records.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use core_protocol::ProjectConfig;
use git2::Repository;

use crate::worktree::{repo_hash, valid_ticket_id};
use crate::worktree_receipt::{self, Evidence};

#[derive(Debug, Eq, PartialEq)]
pub struct RecoveredWorktree {
    pub ticket_id: String,
    pub primary_repo: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
}

#[derive(Debug, Default)]
pub struct RecoveryReport {
    pub worktrees: Vec<RecoveredWorktree>,
    pub skipped: Vec<SkippedWorktree>,
}

/// Classification is diagnostic only; even a matching receipt is not deletion authority.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SkipKind {
    Legacy,
    Foreign,
    Ambiguous,
    Inaccessible,
}

#[derive(Debug)]
pub struct SkippedWorktree {
    pub name: String,
    pub kind: SkipKind,
    pub reason: String,
}

/// Move one stale admin directory out of Git's worktree list without deleting it.
///
/// The operator must have exclusive access to the repository and must verify
/// that the missing checkout was deleted rather than moved. Git's worktree
/// lock does not prevent an external repair.
pub fn quarantine_stale(primary: &Path, root: &Path, name: &str) -> io::Result<PathBuf> {
    if !valid_ticket_id(name) {
        return Err(invalid("expected a Fleet ticket ID"));
    }
    let project = crate::admission::TrustedProject::new(primary).map_err(io::Error::other)?;
    let primary = project.checkout();
    let repo = Repository::open(primary).map_err(io::Error::other)?;
    let gitdir = repo.commondir().canonicalize()?;
    let root = root.canonicalize()?;
    if root.starts_with(primary) || root.starts_with(&gitdir) {
        return Err(invalid(
            "managed root must be outside the checkout and Git metadata",
        ));
    }
    let parent = root.join(repo_hash(primary));
    ordinary_directory(&parent)?;
    let checkout = parent.join(name);
    let admin_parent = gitdir.join("worktrees");
    ordinary_directory(&admin_parent)?;
    let admin = admin_parent.join(name);
    ordinary_directory(&admin)?;
    let (evidence, reason) = worktree_receipt::inspect(primary, &gitdir, &admin, &checkout);
    if evidence != Evidence::Owned {
        return Err(invalid(reason));
    }
    managed_record(&repo, &checkout, name)?;
    require_absent(&checkout, "checkout still exists")?;
    require_absent(&admin.join("locked"), "worktree is locked")?;

    // Keep the complete Git admin record on the same filesystem, outside
    // worktrees/, so an operator can undo the operation if needed.
    let backup = quarantine_directory(&gitdir)?;
    let target = backup.join(name);
    if let Err(error) = fs::rename(&admin, &target) {
        let _ = fs::remove_dir(&backup);
        return Err(error);
    }
    Ok(target)
}

pub(crate) fn quarantine_directory(gitdir: &Path) -> io::Result<PathBuf> {
    Ok(tempfile::Builder::new()
        .prefix("fleet-worktree-quarantine-")
        .tempdir_in(gitdir)?
        .keep())
}

pub(crate) fn require_absent(path: &Path, message: &'static str) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(invalid(message)),
    }
}

/// Discover the valid Fleet worktrees owned by one known primary checkout.
/// Unknown, missing or inaccessible entries are not mutated. Locked valid
/// worktrees may be discovered, but are never unlocked or started here.
pub fn discover(primary: &Path, root: &Path) -> io::Result<RecoveryReport> {
    let primary = primary.canonicalize()?;
    let repo = Repository::open(&primary).map_err(io::Error::other)?;
    let actual = repo
        .workdir()
        .filter(|_| !repo.is_worktree())
        .ok_or_else(|| invalid("recovery requires a primary checkout"))?
        .canonicalize()?;
    if actual != primary {
        return Err(invalid("path does not identify this primary checkout"));
    }
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RecoveryReport::default());
        }
        Err(error) => return Err(error),
    };
    if !root.is_dir() || root.starts_with(&primary) {
        return Err(invalid(
            "managed root must be a directory outside the primary checkout",
        ));
    }
    let gitdir = repo.commondir().canonicalize()?;
    if root.starts_with(&gitdir) {
        return Err(invalid("managed root is inside the primary Git metadata"));
    }
    let base =
        ProjectConfig::load_with_reader(&primary, crate::project_state::read_regular_config_file)
            .map_err(io::Error::other)?
            .base_branch;
    let parent = root.join(repo_hash(&primary));
    let mut report = RecoveryReport::default();
    for name in repo.worktrees().map_err(io::Error::other)?.iter() {
        let name = match name {
            Ok(Some(name)) if valid_ticket_id(name) => name,
            _ => continue,
        };
        let admin = gitdir.join("worktrees").join(name);
        let evidence = ordinary_directory(&gitdir.join("worktrees"))
            .and_then(|()| ordinary_directory(&admin))
            .map(|()| worktree_receipt::inspect(&primary, &gitdir, &admin, &parent.join(name)));
        let (evidence, diagnostic) = match evidence {
            Ok(value) => value,
            Err(error) => {
                report.skipped.push(SkippedWorktree {
                    name: name.to_owned(),
                    kind: if error.kind() == io::ErrorKind::InvalidInput { SkipKind::Ambiguous } else { SkipKind::Inaccessible },
                    reason: format!("cannot inspect worktree metadata: {error}; preserved (automatic pruning unavailable)"),
                });
                continue;
            }
        };
        if !matches!(evidence, Evidence::Owned | Evidence::Legacy) {
            let kind = match evidence {
                Evidence::Foreign => SkipKind::Foreign,
                Evidence::Ambiguous => SkipKind::Ambiguous,
                Evidence::Inaccessible => SkipKind::Inaccessible,
                Evidence::Owned | Evidence::Legacy => unreachable!(),
            };
            report.skipped.push(SkippedWorktree {
                name: name.to_owned(),
                kind,
                reason: format!("{diagnostic}; preserved (automatic pruning unavailable)"),
            });
            continue;
        }
        match discover_one(&repo, &gitdir, &parent, name) {
            Ok((worktree, branch)) => report.worktrees.push(RecoveredWorktree {
                ticket_id: name.to_owned(),
                primary_repo: primary.clone(),
                worktree,
                branch,
                base_branch: base.clone(),
            }),
            Err(error) => report.skipped.push(SkippedWorktree {
                name: name.to_owned(),
                kind: if error.kind() == io::ErrorKind::PermissionDenied {
                    SkipKind::Inaccessible
                } else if evidence == Evidence::Legacy {
                    SkipKind::Legacy
                } else {
                    SkipKind::Ambiguous
                },
                reason: format!("{diagnostic}; checkout validation failed: {error}; preserved (automatic pruning unavailable)"),
            }),
        }
    }
    report
        .worktrees
        .sort_by(|a, b| a.ticket_id.cmp(&b.ticket_id));
    report.skipped.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(report)
}

fn discover_one(
    repo: &Repository,
    gitdir: &Path,
    parent: &Path,
    name: &str,
) -> io::Result<(PathBuf, String)> {
    ordinary_directory(parent)?;
    let expected = parent.join(name);
    ordinary_directory(&expected)?;
    let checkout = expected.canonicalize()?;
    if checkout != expected {
        return Err(invalid("checkout is not at the exact managed path"));
    }
    let expected_admin = gitdir.join("worktrees").join(name);
    ordinary_directory(&gitdir.join("worktrees"))?;
    ordinary_directory(&expected_admin)?;
    if expected_admin.canonicalize()? != expected_admin {
        return Err(invalid("worktree metadata is not at its expected path"));
    }
    managed_record(repo, &checkout, name)?
        .validate()
        .map_err(io::Error::other)?;
    let linked = open_managed_checkout(&checkout, gitdir, &expected_admin)?;
    let head = linked.head().map_err(io::Error::other)?;
    let branch = head.shorthand().map_err(io::Error::other)?;
    if !head.is_branch() || !valid_ticket_branch(name, branch) {
        return Err(invalid(
            "linked checkout is not on the expected Fleet branch",
        ));
    }
    Ok((checkout, branch.to_owned()))
}

pub(crate) fn managed_record(
    repo: &Repository,
    checkout: &Path,
    name: &str,
) -> io::Result<git2::Worktree> {
    let record = repo.find_worktree(name).map_err(io::Error::other)?;
    let path = record.path();
    // The parent can be canonicalized even when the checkout is absent.
    if path.file_name() != checkout.file_name()
        || path
            .parent()
            .ok_or_else(|| invalid("Git checkout has no parent"))?
            .canonicalize()?
            .as_path()
            != checkout.parent().expect("managed checkout parent")
    {
        return Err(invalid("Git records a different checkout path"));
    }
    Ok(record)
}

pub(crate) fn open_managed_checkout(
    checkout: &Path,
    gitdir: &Path,
    admin: &Path,
) -> io::Result<Repository> {
    let linked = Repository::open(checkout).map_err(io::Error::other)?;
    if !linked.is_worktree()
        || linked.commondir().canonicalize()? != gitdir
        || linked.path().canonicalize()? != admin
        || linked
            .workdir()
            .ok_or_else(|| invalid("linked checkout has no workdir"))?
            .canonicalize()?
            != checkout
    {
        return Err(invalid(
            "Checkout does not point to the expected Git worktree",
        ));
    }
    Ok(linked)
}

pub(crate) fn valid_ticket_branch(name: &str, branch: &str) -> bool {
    let prefix = format!("fleet/{}-", name.to_ascii_lowercase());
    branch.strip_prefix(&prefix).is_some_and(|slug| {
        !slug.is_empty()
            && slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub(crate) fn ordinary_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(invalid("expected an ordinary managed directory"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid("managed path is a Windows reparse point"));
        }
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
