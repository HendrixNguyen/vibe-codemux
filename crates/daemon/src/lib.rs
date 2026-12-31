//! Reusable daemon components shared with integration tests.

pub mod admission;
pub mod artifact_writer;
#[cfg(any(unix, windows))]
mod atomic_json;
mod auth_launch;
pub mod auth_probe;
pub mod auth_terminal;
#[cfg(any(unix, windows))]
pub mod dependency_reuse;
pub mod diff_watcher;
#[cfg(any(unix, windows))]
mod goldfish_review;
#[cfg(any(unix, windows))]
pub mod lead_context;
mod lifecycle;
#[cfg(any(unix, windows))]
pub mod local_ipc;
#[cfg(any(unix, windows))]
pub mod project_state;
#[cfg(any(unix, windows))]
pub mod pty;
#[cfg(any(unix, windows))]
pub mod session_dispatch;
#[cfg(any(unix, windows))]
pub(crate) mod ticket_merge;
#[cfg(any(unix, windows))]
pub mod ticket_session;
#[cfg(any(unix, windows))]
mod ticket_state;
#[cfg(any(unix, windows))]
pub(crate) mod verifier;
pub mod worktree;
#[cfg(any(unix, windows))]
pub(crate) mod worktree_cleanup;
mod worktree_receipt;
pub mod worktree_recovery;

pub use core_protocol::{HarnessConfigError, default_profiles, load_harnesses};
pub use lifecycle::{Lifecycle, Shutdown};

#[cfg(all(test, any(unix, windows)))]
#[path = "../tests/support/vendor_profiles.rs"]
mod vendor_profiles;
#[cfg(test)]
mod worktree_tests;
