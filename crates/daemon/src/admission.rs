//! Trusted, synchronous provisioning and session construction. This does not route IPC.

use std::{
    env,
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use core_protocol::{
    HarnessProfile, ProjectConfig, load_harnesses_with_reader, resolve_executable,
};
use git2::Repository;

use crate::{
    project_state::read_regular_config_file,
    worktree::{self, ProvisionedWorktree},
};

type ErrorBox = Box<dyn Error + Send + Sync>;
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

/// The configured harness executable did not pass the admission preflight.
#[derive(Debug)]
pub struct HarnessUnavailableError {
    harness_id: String,
}

impl HarnessUnavailableError {
    pub(crate) fn new(harness_id: &str) -> Self {
        Self {
            harness_id: harness_id.to_owned(),
        }
    }
}

impl fmt::Display for HarnessUnavailableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "harness '{}' CLI is unavailable", self.harness_id)
    }
}

impl Error for HarnessUnavailableError {}

/// The profile and absolute executable path selected by preflight.
#[derive(Clone)]
pub struct ResolvedHarness {
    pub profile: HarnessProfile,
    pub executable: PathBuf,
}

/// Admission authority established by operator startup configuration or deliberate same-user IPC selection.
#[derive(Debug, Clone)]
pub struct TrustedProject {
    checkout: PathBuf,
}

impl TrustedProject {
    pub fn new(path: &Path) -> Result<Self, ErrorBox> {
        let repo = Repository::open(path)?;
        if repo.is_worktree() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "expected primary checkout").into(),
            );
        }
        let checkout = repo
            .workdir()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "expected primary checkout")
            })?
            .canonicalize()?;
        if path.canonicalize()? != checkout {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "trusted path must be the checkout root",
            )
            .into());
        }
        Ok(Self { checkout })
    }

    pub(crate) fn checkout(&self) -> &Path {
        &self.checkout
    }

    /// Load the operator-controlled configuration from the trusted checkout.
    pub fn config(&self) -> Result<ProjectConfig, Box<dyn Error + Send + Sync>> {
        Ok(ProjectConfig::load_with_reader(
            &self.checkout,
            read_regular_config_file,
        )?)
    }

    /// Allocate a ticket and construct its session before relinquishing rollback ownership.
    /// The caller must stop any partially started session before returning an error.
    /// IDs are process-monotonic; pre-existing or concurrently allocated Git names
    /// cause a safe failure, not reuse or deletion.
    pub fn provision_and_start<T>(
        &self,
        base: &str,
        harness: &str,
        slug: &str,
        root: Option<&Path>,
        start: impl FnOnce(&str, &str, &ProvisionedWorktree, ResolvedHarness) -> Result<T, ErrorBox>,
    ) -> Result<Admission<T>, ErrorBox> {
        let config = self.config()?;
        if config.base_branch != base {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested base does not match configured base branch",
            )
            .into());
        }
        resolve_harness(&self.checkout, harness)?;
        let ticket = allocate_ticket()?;
        let (worktree, session) =
            worktree::provision_and_then(&self.checkout, &ticket, slug, root, base, |worktree| {
                // The base checkout can differ from the primary. Launch with the
                // profile and executable resolved here, while rollback is still armed.
                let resolved = resolve_harness(&worktree.path, harness)?;
                start(&ticket, harness, worktree, resolved)
            })?;
        Ok(Admission {
            ticket,
            worktree,
            session,
        })
    }
}

pub(crate) fn resolve_harness(
    workspace: &Path,
    harness: &str,
) -> Result<ResolvedHarness, ErrorBox> {
    let home = env::home_dir().ok_or_else(|| io::Error::other("home directory unavailable"))?;
    let profile = load_harnesses_with_reader(&home, workspace, read_regular_config_file)?
        .remove(harness)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown harness"))?;
    if profile.binary.trim().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty harness binary").into());
    }
    let executable = resolve_executable(&profile.binary, workspace)
        .ok_or_else(|| HarnessUnavailableError::new(harness))?;
    Ok(ResolvedHarness {
        profile,
        executable,
    })
}

fn allocate_ticket() -> io::Result<String> {
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos(),
    )
    .map_err(io::Error::other)?;
    let mut last = NEXT_TICKET.load(Ordering::SeqCst);
    loop {
        let id = last
            .checked_add(1)
            .ok_or_else(|| io::Error::other("ticket ID space exhausted"))?
            .max(now);
        match NEXT_TICKET.compare_exchange_weak(last, id, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(format!("T-{id}")),
            Err(current) => last = current,
        }
    }
}

pub struct Admission<T> {
    pub ticket: String,
    pub worktree: ProvisionedWorktree,
    pub session: T,
}
