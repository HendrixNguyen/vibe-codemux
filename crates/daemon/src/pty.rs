//! Native PTY sessions and the daemon's internal process-exit events.

use std::io;

use core_protocol::ClientRequest;
pub use portable_pty::PtySize;

#[cfg(unix)]
#[path = "pty/unix.rs"]
mod backend;
#[cfg(windows)]
#[path = "pty/windows.rs"]
mod backend;

#[cfg(unix)]
pub(crate) use backend::GROUP_STOP_GRACE;
pub use backend::PtySession;
#[cfg(windows)]
pub(crate) use backend::{JOB_DRAIN_DEADLINE, stop_job};
#[cfg(windows)]
pub use portable_pty::CommandBuilder as PtyCommand;
#[cfg(unix)]
pub use std::process::Command as PtyCommand;

/// One event per successfully spawned direct child, for the lifecycle consumer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PtyExitEvent {
    pub ticket_id: String,
    pub outcome: PtyExitOutcome,
}

pub use core_protocol::PtyExitOutcome;

#[derive(Clone, Copy, Debug, Default)]
pub struct PtySpawnOptions {
    /// Set the ticket identifier in the child environment.
    pub set_fleet_ticket_env: bool,
    /// Terminate the Unix process group or Windows job on exit or cancellation.
    pub kill_process_tree: bool,
}

impl PtySession {
    pub fn spawn(
        ticket_id: impl Into<String>,
        command: PtyCommand,
        size: PtySize,
        exits: tokio::sync::mpsc::UnboundedSender<PtyExitEvent>,
    ) -> io::Result<Self> {
        Self::spawn_with_options(
            ticket_id,
            command,
            size,
            exits,
            PtySpawnOptions {
                set_fleet_ticket_env: true,
                kill_process_tree: true,
            },
        )
    }

    /// Applies a resize request after the caller selects the associated session.
    pub async fn apply_resize(&self, request: &ClientRequest) -> io::Result<()> {
        let ClientRequest::PtyResize {
            ticket_id,
            rows,
            cols,
        } = request
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a PTY resize request",
            ));
        };
        if ticket_id != &self.ticket_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "PTY resize ticket does not match this session",
            ));
        }
        self.resize_to(*rows, *cols).await
    }

    /// Applies a validated terminal size to the underlying PTY.
    pub async fn resize_to(&self, rows: u16, cols: u16) -> io::Result<()> {
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        validate_size(size)?;
        self.resize(size).await
    }
}

fn validate_size(size: PtySize) -> io::Result<()> {
    if size.rows == 0
        || size.cols == 0
        || i16::try_from(size.rows).is_err()
        || i16::try_from(size.cols).is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PTY dimensions must be between 1 and 32767",
        ));
    }
    Ok(())
}
