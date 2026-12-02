//! Reusable daemon components shared with integration tests.

mod harness_config;
#[cfg(any(unix, windows))]
pub mod local_ipc;

pub use harness_config::{HarnessConfigError, load_harnesses};
