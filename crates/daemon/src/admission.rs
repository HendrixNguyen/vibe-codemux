//! Trusted, synchronous provisioning and session construction. This does not route IPC.

use std::{
    env,
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use core_protocol::ProjectConfig;
use git2::Repository;

use crate::{
    load_harnesses,
    worktree::{self, ProvisionedWorktree},
};

type ErrorBox = Box<dyn Error + Send + Sync>;
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

/// An authority granted by the daemon operator, never by an IPC client.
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
        Ok(ProjectConfig::load(&self.checkout)?)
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
        start: impl FnOnce(&str, &str, &ProvisionedWorktree) -> Result<T, ErrorBox>,
    ) -> Result<Admission<T>, ErrorBox> {
        let config = ProjectConfig::load(&self.checkout)?;
        if config.base_branch != base {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested base does not match configured base branch",
            )
            .into());
        }
        let home = env::home_dir().ok_or_else(|| io::Error::other("home directory unavailable"))?;
        validate_harness(&home, &self.checkout, harness)?;
        let ticket = allocate_ticket()?;
        let (worktree, session) =
            worktree::provision_and_then(&self.checkout, &ticket, slug, root, base, |worktree| {
                // Session startup reads profiles from the checked-out base, which may
                // differ from the primary checkout's uncommitted configuration.
                validate_harness(&home, &worktree.path, harness)?;
                start(&ticket, harness, worktree)
            })?;
        Ok(Admission {
            ticket,
            worktree,
            session,
        })
    }
}

fn validate_harness(home: &Path, checkout: &Path, harness: &str) -> Result<(), ErrorBox> {
    let profiles = load_harnesses(home, checkout)?;
    let profile = profiles
        .get(harness)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown harness"))?;
    if profile.binary.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty harness binary").into());
    }
    Ok(())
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
