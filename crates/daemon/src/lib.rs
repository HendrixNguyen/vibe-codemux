//! Reusable daemon components shared with integration tests.

#[cfg(unix)]
pub mod dependency_reuse;
mod harness_config;
mod lifecycle;
#[cfg(any(unix, windows))]
pub mod local_ipc;
#[cfg(any(unix, windows))]
pub mod pty;

pub use harness_config::{HarnessConfigError, load_harnesses};
pub use lifecycle::{Lifecycle, Shutdown};
