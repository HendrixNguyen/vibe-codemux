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

pub use backend::PtySession;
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PtyExitOutcome {
    Exited { code: i32 },
    Signaled { signal: i32 },
    WaitFailed { message: String },
}

impl PtySession {
    /// Applies a resize request routed to this session. The transport does not
    /// yet dispatch inbound requests; callers select the associated session.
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
        let size = PtySize {
            rows: *rows,
            cols: *cols,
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
