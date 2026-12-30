//! Provision a ticket branch and linked worktree in a local Git repository.

use std::{
    collections::HashSet,
    env,
    error::Error,
    fmt, fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use core_protocol::ProjectConfig;
use git2::{ErrorCode, Oid, Reference, Repository};
use sha2::{Digest, Sha256};

type Cause = Box<dyn Error + Send + Sync>;

#[derive(Debug, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub branch: String,
    pub path: PathBuf,
}

/// The provisioning error, with diagnostics for any rollback steps that failed.
#[derive(Debug)]
pub struct ProvisionError {
    cause: Cause,
    cleanup: Vec<String>,
}

impl ProvisionError {
    pub fn cleanup_failures(&self) -> &[String] {
        &self.cleanup
    }
}

impl fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.cause)?;
        for failure in &self.cleanup {
            write!(f, "; rollback failed: {failure}")?;
        }
        Ok(())
    }
}

impl Error for ProvisionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Read the primary checkout's project config and provision from its local base branch.
/// Pass a root to override `~/.agent-fleet/worktrees`. The ticket ID has the form
/// `T-104` and the slug consists of lowercase ASCII letters, digits, and hyphens.
pub fn provision(
    repo_path: &Path,
    ticket_id: &str,
    slug: &str,
    root: Option<&Path>,
) -> Result<ProvisionedWorktree, ProvisionError> {
    provision_with(repo_path, ticket_id, slug, root, |_, _| Ok(()))
}

/// Run admission while this request still owns the newly created Git resources.
/// An error rolls back only resources acquired by this invocation. The callback
/// must clean up any side effects it creates before returning an error.
pub fn provision_and_then<T>(
    repo_path: &Path,
    ticket_id: &str,
    slug: &str,
    root: Option<&Path>,
    expected_base: &str,
    admit: impl FnOnce(&ProvisionedWorktree) -> Result<T, Box<dyn Error + Send + Sync>>,
) -> Result<(ProvisionedWorktree, T), ProvisionError> {
    provision_guarded(
        repo_path,
        ticket_id,
        slug,
        root,
        Some(expected_base),
        |_, _| Ok(()),
        admit,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Branch,
    Metadata,
    Receipt,
}

pub(crate) fn provision_with(
    repo_path: &Path,
    ticket_id: &str,
    slug: &str,
    root: Option<&Path>,
    checkpoint: impl Fn(Stage, &Path) -> io::Result<()>,
) -> Result<ProvisionedWorktree, ProvisionError> {
    provision_guarded(repo_path, ticket_id, slug, root, None, checkpoint, |_| {
        Ok(())
    })
    .map(|(worktree, ())| worktree)
}

fn provision_guarded<T>(
    repo_path: &Path,
    ticket_id: &str,
    slug: &str,
    root: Option<&Path>,
    expected_base: Option<&str>,
    checkpoint: impl Fn(Stage, &Path) -> io::Result<()>,
    admit: impl FnOnce(&ProvisionedWorktree) -> Result<T, Cause>,
) -> Result<(ProvisionedWorktree, T), ProvisionError> {
    let repo = Repository::open(repo_path).map_err(|cause| ProvisionError {
        cause: cause.into(),
        cleanup: Vec::new(),
    })?;
    let mut owned = Acquired::default();
    let result = provision_inner(
        &repo,
        ticket_id,
        slug,
        root,
        expected_base,
        checkpoint,
        &mut owned,
    )
    .and_then(|worktree| admit(&worktree).map(|session| (worktree, session)));
    result.map_err(|cause| ProvisionError {
        cause,
        cleanup: owned.rollback(&repo),
    })
}

fn provision_inner<'repo>(
    repo: &'repo Repository,
    ticket_id: &str,
    slug: &str,
    root: Option<&Path>,
    expected_base: Option<&str>,
    checkpoint: impl Fn(Stage, &Path) -> io::Result<()>,
    owned: &mut Acquired<'repo>,
) -> Result<ProvisionedWorktree, Cause> {
    if !valid_ticket_id(ticket_id) {
        return Err(invalid("ticket ID must have the form T-104").into());
    }
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(
            invalid("slug must contain lowercase ASCII letters, digits, or hyphens").into(),
        );
    }

    let checkout = repo
        .workdir()
        .filter(|_| !repo.is_worktree())
        .ok_or_else(|| invalid("worktree provisioning requires a primary checkout"))?
        .canonicalize()?;
    let git_dir = repo.commondir().canonicalize()?;
    let branch = format!("fleet/{}-{slug}", ticket_id.to_ascii_lowercase());
    let head = format!("refs/heads/{branch}");
    ensure_unselected(repo, &head)?;
    let config =
        ProjectConfig::load_with_reader(&checkout, crate::project_state::read_regular_config_file)?;
    if expected_base.is_some_and(|base| base != config.base_branch) {
        return Err(invalid("requested base does not match configured base branch").into());
    }
    let base = resolve_local_base(repo, &config.base_branch)?;
    let commit = repo.find_commit(base.tip?)?;

    let default_root;
    let root = match root {
        Some(root) => root,
        None => {
            default_root = env::home_dir()
                .ok_or_else(|| io::Error::other("home directory unavailable"))?
                .join(".agent-fleet")
                .join("worktrees");
            &default_root
        }
    };
    if root
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(invalid("worktree root cannot contain parent traversal").into());
    }
    let root = std::path::absolute(root)?;
    let forbidden = [checkout.as_path(), git_dir.as_path()];
    let root = create_root(&root, &forbidden)?;
    let parent = create_child_directory(&root, repo_hash(&checkout), &forbidden)?;
    let path = parent.join(ticket_id);
    let metadata_parent = create_child_directory(&git_dir, "worktrees", &[])?;
    let metadata = metadata_parent.join(ticket_id);
    let worktree_link = git_path(&metadata)?;
    let metadata_link = git_path(&path.join(".git"))?;

    let reference = repo.branch(&branch, &commit, false)?;
    // The original reference carries the expected object ID for compare-and-delete.
    owned.branch = Some(reference.into_reference());
    checkpoint(Stage::Branch, &path)?;

    // Reserve both leaf directories exclusively. libgit2's worktree_add does
    // not expose which of these directories it created when an error occurs.
    fs::create_dir(&path)?;
    owned.checkout = Some(path.clone());
    fs::create_dir(&metadata)?;
    owned.metadata = Some(metadata.clone());

    write_git_file(&metadata.join("commondir"), b"", b"../..")?;
    write_git_file(&metadata.join("gitdir"), b"", &metadata_link)?;
    write_git_file(&metadata.join("HEAD"), b"ref: ", head.as_bytes())?;
    write_git_file(&path.join(".git"), b"gitdir: ", &worktree_link)?;
    checkpoint(Stage::Metadata, &path)?;

    let linked = Repository::open(&path)?;
    check_filters(&linked, &commit.tree()?)?;
    linked.checkout_head(None)?;
    repo.find_worktree(ticket_id)?.validate()?;
    crate::worktree_receipt::write(&checkout, &git_dir, &metadata, &path, &branch)?;
    checkpoint(Stage::Receipt, &path)?;
    Ok(ProvisionedWorktree { branch, path })
}

pub(crate) fn valid_ticket_id(ticket_id: &str) -> bool {
    ticket_id.strip_prefix("T-").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub(crate) struct LocalBase {
    pub(crate) tip: Result<Oid, Cause>,
    pub(crate) branches: Vec<String>,
}

/// Preserve local names even when the configured base cannot resolve to a commit.
pub(crate) fn resolve_local_base(repo: &Repository, branch: &str) -> io::Result<LocalBase> {
    let mut name = format!("refs/heads/{branch}");
    if !Reference::is_valid_name(&name) {
        return Err(invalid("invalid configured base branch"));
    }
    let mut branches = Vec::new();
    let mut stayed_local = true;
    let invalid_chain = || invalid("nonlocal or cyclic configured base branch");
    let tip = (|| {
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(name.clone()) {
                return Err(invalid_chain().into());
            }
            if let Some(branch) = name.strip_prefix("refs/heads/") {
                branches.push(branch.to_owned());
            } else {
                stayed_local = false;
            }
            let reference = repo.find_reference(&name)?;
            if let Some(next) = reference.symbolic_target()? {
                name = next.to_owned();
            } else {
                let tip = reference
                    .target()
                    .ok_or_else(|| invalid("invalid base branch"))?;
                return Ok(repo.find_commit(tip)?.id());
            }
        }
    })();
    let tip = if stayed_local {
        tip
    } else {
        Err(invalid_chain().into())
    };
    Ok(LocalBase { tip, branches })
}

pub(crate) fn repo_hash(checkout: &Path) -> String {
    format!(
        "{:x}",
        Sha256::digest(checkout.as_os_str().as_encoded_bytes())
    )
}

fn check_symbolic_chain(
    repo: &Repository,
    mut target: String,
    branch: &str,
    checkout_label: &Path,
) -> Result<(), Cause> {
    let mut seen = HashSet::new();
    loop {
        // The filesystem housing Git's loose refs can be case-insensitive
        // regardless of OS (including mounted filesystems).
        if target.eq_ignore_ascii_case(branch) {
            return Err(
                format!("{branch} selected by checkout {}", checkout_label.display()).into(),
            );
        }
        if !seen.insert(target.clone()) {
            return Err(invalid("cyclic checkout HEAD").into());
        }
        let reference = match repo.find_reference(&target) {
            Err(e) if e.code() == ErrorCode::NotFound => break,
            result => result?,
        };
        match reference.symbolic_target()? {
            Some(next) => target = next.to_owned(),
            None => break,
        }
    }
    Ok(())
}

/// Follow HEAD one hop at a time: resolving it outright loses unborn targets.
fn check_head(repo: &Repository, branch: &str) -> Result<(), Cause> {
    let reference = repo.find_reference("HEAD")?;
    if let Some(target) = reference.symbolic_target()? {
        check_symbolic_chain(repo, target.to_owned(), branch, repo.path())?;
    }
    Ok(())
}

/// Read a prunable linked worktree's admin `HEAD` directly so missing external
/// checkout directories (e.g. deleted `/tmp` worktrees) do not break unrelated
/// provisioning, merge, or cleanup while still protecting selected branches.
fn check_worktree_admin_head(repo: &Repository, name: &str, branch: &str) -> Result<(), Cause> {
    let admin_dir = repo.commondir().join("worktrees").join(name);
    let head = fs::read_to_string(admin_dir.join("HEAD"))?;
    let trimmed = head.trim_end_matches(['\r', '\n']);
    if let Some(target) = trimmed.strip_prefix("ref:").map(str::trim) {
        if target.is_empty() {
            return Err(invalid("invalid worktree HEAD").into());
        }
        check_symbolic_chain(repo, target.to_owned(), branch, &admin_dir)?;
    }
    Ok(())
}

pub(crate) fn ensure_unselected_linked(repo: &Repository, branch: &str) -> Result<(), Cause> {
    for name in repo.worktrees()?.iter() {
        let name = name?.ok_or_else(|| invalid("invalid linked checkout name"))?;
        let wt = repo.find_worktree(name)?;
        match Repository::open_from_worktree(&wt) {
            Ok(wt_repo) => check_head(&wt_repo, branch)?,
            Err(open_err) => {
                if wt.is_prunable(None).unwrap_or(false) {
                    check_worktree_admin_head(repo, name, branch)?;
                } else {
                    return Err(open_err.into());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn ensure_unselected(repo: &Repository, branch: &str) -> Result<(), Cause> {
    check_head(repo, branch)?;
    ensure_unselected_linked(repo, branch)
}

/// Use the target tree's attributes, not files or index entries from the primary.
pub(crate) fn check_filters(repo: &Repository, tree: &git2::Tree<'_>) -> Result<(), Cause> {
    let config = repo.config()?.snapshot()?;
    let mut index = repo.index()?;
    index.read_tree(tree)?;
    for entry in index.iter().filter(|e| e.mode >> 12 == 0o10) {
        #[cfg(unix)]
        let path = Path::new({
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(&entry.path)
        });
        #[cfg(windows)]
        let path = Path::new(std::str::from_utf8(&entry.path)?);
        let attr = repo.get_attr_bytes(path, "filter", git2::AttrCheckFlags::INDEX_ONLY)?;
        match git2::AttrValue::from_bytes(attr) {
            git2::AttrValue::String(driver) => {
                match config.get_bool(&format!("filter.{driver}.required")) {
                    Ok(true) => {
                        return Err(format!(
                            "unsupported required filter {driver} for {}",
                            path.display()
                        )
                        .into());
                    }
                    Ok(false) => (),
                    Err(e) if e.code() == ErrorCode::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            git2::AttrValue::Bytes(_) => return Err(invalid("invalid filter driver name").into()),
            _ => (),
        }
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn outside(path: &Path, forbidden: &[&Path]) -> io::Result<()> {
    if forbidden.iter().any(|parent| path.starts_with(parent)) {
        return Err(invalid(
            "worktree location must be outside the primary checkout and Git directory",
        ));
    }
    Ok(())
}

fn create_root(path: &Path, forbidden: &[&Path]) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(canonical) if canonical.is_dir() => {
            outside(&canonical, forbidden)?;
            Ok(canonical)
        }
        Ok(_) => Err(invalid("worktree root must be a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            let name = path
                .file_name()
                .ok_or_else(|| invalid("invalid worktree root"))?;
            let parent = create_root(parent, forbidden)?;
            create_child_directory(&parent, name, forbidden)
        }
        Err(error) => Err(error),
    }
}

fn create_child_directory(
    parent: &Path,
    name: impl AsRef<Path>,
    forbidden: &[&Path],
) -> io::Result<PathBuf> {
    let dir = parent.join(name);
    outside(&dir, forbidden)?;
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    let canonical = dir.canonicalize()?;
    if !metadata.is_dir()
        || canonical.parent() != Some(parent)
        || canonical.file_name() != dir.file_name()
    {
        return Err(invalid(
            "worktree directory must be a regular directory at the expected path",
        ));
    }
    outside(&canonical, forbidden)?;
    Ok(canonical)
}

fn git_path(path: &Path) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let bytes = path.as_os_str().as_encoded_bytes().to_vec();

    #[cfg(windows)]
    let bytes = {
        let path = path
            .to_str()
            .ok_or_else(|| invalid("Git paths must be valid Unicode on Windows"))?;
        let path = path.replace('\\', "/");
        if let Some(unc) = path.strip_prefix("//?/UNC/") {
            format!("//{unc}").into_bytes()
        } else {
            path.strip_prefix("//?/")
                .unwrap_or(&path)
                .as_bytes()
                .to_vec()
        }
    };

    if bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
        return Err(invalid(
            "Git worktree paths cannot include line breaks or NUL",
        ));
    }
    Ok(bytes)
}

fn write_git_file(path: &Path, prefix: &[u8], value: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    file.write_all(prefix)?;
    file.write_all(value)?;
    file.write_all(b"\n")
}

pub(super) fn remove_dir_all_retrying<F, P>(
    mut remove: F,
    is_retryable: P,
    delays: &[Duration],
) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
    P: Fn(&io::Error) -> bool,
{
    let mut delays = delays.iter();
    loop {
        match remove() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                let Some(delay) = delays.next().filter(|_| is_retryable(&error)) else {
                    return Err(error);
                };
                std::thread::sleep(*delay);
            }
        }
    }
}

#[cfg(any(windows, test))]
pub(super) fn is_transient_remove_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::DirectoryNotEmpty
    ) || matches!(error.raw_os_error(), Some(5 | 32 | 145))
}

// Windows can briefly retain process, working directory, or executable handles.
#[cfg(windows)]
pub(crate) const WINDOWS_ROLLBACK_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(150),
    Duration::from_millis(250),
    Duration::from_millis(450),
];
pub(crate) fn retry_worktree_removal(remove: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    #[cfg(windows)]
    let (is_retryable, delays) = (is_transient_remove_error, WINDOWS_ROLLBACK_RETRY_DELAYS);
    #[cfg(not(windows))]
    let (is_retryable, delays) = (|_: &io::Error| false, &[][..]);
    remove_dir_all_retrying(remove, is_retryable, delays)
}

pub(crate) fn remove_dir_all_with_retry(path: &Path) -> io::Result<()> {
    retry_worktree_removal(|| fs::remove_dir_all(path))
}

#[derive(Default)]
struct Acquired<'repo> {
    branch: Option<Reference<'repo>>,
    checkout: Option<PathBuf>,
    metadata: Option<PathBuf>,
}

impl Acquired<'_> {
    fn rollback(self, repo: &Repository) -> Vec<String> {
        let mut failures = Vec::new();
        for path in [self.metadata, self.checkout].into_iter().flatten() {
            if let Err(error) = remove_dir_all_with_retry(&path) {
                failures.push(format!("remove {}: {error}", path.display()));
            }
        }
        if let Some(mut branch) = self.branch {
            let name = String::from_utf8_lossy(branch.name_bytes()).into_owned();
            if let Err(error) = ensure_unselected(repo, &name) {
                failures.push(format!("retain {name}: {error}"));
            } else if let Err(error) = branch.delete()
                && error.code() != ErrorCode::NotFound
            {
                failures.push(format!("delete {name}: {error}"));
            }
        }
        failures
    }
}
