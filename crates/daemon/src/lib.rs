//! Reusable daemon components shared with integration tests.

pub mod admission;
pub mod artifact_writer;
#[cfg(any(unix, windows))]
pub mod dependency_reuse;
pub mod diff_watcher;
mod harness_config;
mod lifecycle;
#[cfg(any(unix, windows))]
pub mod local_ipc;
#[cfg(any(unix, windows))]
pub mod pty;
#[cfg(any(unix, windows))]
pub mod session_dispatch;
#[cfg(any(unix, windows))]
pub mod ticket_session;
#[cfg(any(unix, windows))]
mod ticket_state;
pub mod worktree;
mod worktree_receipt;
pub mod worktree_recovery;

pub use harness_config::{HarnessConfigError, load_harnesses};
pub use lifecycle::{Lifecycle, Shutdown};

#[cfg(test)]
mod worktree_tests;
