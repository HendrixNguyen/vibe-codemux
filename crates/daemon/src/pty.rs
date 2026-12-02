//! Unix PTY I/O and subprocess exit notifications for the daemon.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use portable_pty::{Child, ExitStatus, native_pty_system};
pub use portable_pty::{CommandBuilder, PtySize};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use tokio::io::unix::AsyncFd;
use tokio::sync::{Mutex, broadcast};

const REAP_INTERVAL: Duration = Duration::from_millis(25);

/// A single internal-bus event for a successfully spawned PTY child.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PtyExitEvent {
    pub ticket_id: String,
    pub outcome: PtyExitOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PtyExitOutcome {
    Exited {
        code: u32,
        /// For a signaled child, `code` is the portable-pty fallback, not a
        /// normal exit code. Do not infer the signal number from it.
        signal: Option<String>,
    },
    WaitFailed {
        message: String,
    },
}

/// A nonblocking bidirectional Unix PTY. Dropping the session closes the
/// master and asks its supervisor to terminate and reap the direct child.
pub struct PtySession {
    master: AsyncFd<File>,
    input: Mutex<()>,
    _keep_child: mpsc::Sender<()>,
}

impl PtySession {
    /// Opens the controlling terminal and spawns a configured executable and
    /// its arguments (not a shell command string). Requires a Tokio runtime
    /// with I/O enabled. Setup is synchronous; stream I/O is asynchronous.
    /// Subscribe to `exits` before calling this method to observe fast exits.
    pub fn spawn(
        ticket_id: impl Into<String>,
        mut command: CommandBuilder,
        size: PtySize,
        exits: broadcast::Sender<PtyExitEvent>,
    ) -> io::Result<Self> {
        let ticket_id = ticket_id.into();
        command.env("FLEET_TICKET_ID", &ticket_id);
        tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let pair = native_pty_system()
            .openpty(size)
            .map_err(io::Error::other)?;
        let raw = pair.master.as_raw_fd().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY does not expose a Unix master fd",
            )
        })?;
        // SAFETY: the portable-pty master owns this fd and stays alive through
        // the CLOEXEC duplication. We never take ownership of its raw fd.
        let owned = fcntl_dupfd_cloexec(unsafe { BorrowedFd::borrow_raw(raw) }, 0)?;
        fcntl_setfl(&owned, fcntl_getfl(&owned)? | OFlags::NONBLOCK)?;
        // SAFETY: AsyncFd owns this File, which retains one stable, open fd
        // until deregistration and is never replaced or exposed.
        let master = unsafe { AsyncFd::register(File::from(owned)) }?;

        let (keep_child, cancel) = mpsc::channel();
        let (launch, child) = mpsc::sync_channel::<Box<dyn Child + Send + Sync>>(1);
        // Start the reaper before spawning. A failed thread or program launch
        // cannot leave us with a running child and no one to wait for it.
        thread::Builder::new()
            .name("fleet-pty-reaper".into())
            .spawn(move || {
                let Ok(mut child) = child.recv() else {
                    return;
                };
                let outcome = match reap(child.as_mut(), cancel) {
                    Ok(status) => PtyExitOutcome::Exited {
                        code: status.exit_code(),
                        signal: status.signal().map(str::to_owned),
                    },
                    Err(error) => PtyExitOutcome::WaitFailed {
                        message: error.to_string(),
                    },
                };
                let _ = exits.send(PtyExitEvent { ticket_id, outcome });
            })?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(io::Error::other)?;
        // Do not keep the slave open: after the child closes it, the master
        // must report EOF. The Tokio fd is the sole remaining master handle.
        drop(pair);
        if let Err(mpsc::SendError(mut child)) = launch.send(child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("PTY child reaper exited before startup"));
        }
        Ok(Self {
            master,
            input: Mutex::new(()),
            _keep_child: keep_child,
        })
    }

    /// Reads merged terminal output; zero denotes hangup/EOF for a nonempty
    /// buffer. The exit event can arrive before buffered output is drained.
    /// Use one reader per session.
    pub async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let mut ready = self.master.readable().await?;
            match ready.try_io(|fd| fd.get_ref().read(buffer)) {
                Ok(Err(error)) if error.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    // Linux PTY masters report EIO after the last slave closes.
                    return Ok(0);
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return result,
                Err(_) => continue,
            }
        }
    }

    /// Writes raw input bytes. Normal tty line discipline is still applied by
    /// the child terminal. Concurrent calls are serialized per session.
    /// Cancelling a write can leave a prefix already delivered to the terminal.
    pub async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        let _input = self.input.lock().await;
        while !bytes.is_empty() {
            let mut ready = self.master.writable().await?;
            match ready.try_io(|fd| fd.get_ref().write(bytes)) {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(written)) => bytes = &bytes[written..],
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(error)) => return Err(error),
                Err(_) => continue,
            }
        }
        Ok(())
    }
}

fn reap(child: &mut dyn Child, cancel: mpsc::Receiver<()>) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Err(mpsc::RecvTimeoutError::Timeout) = cancel.recv_timeout(REAP_INTERVAL) {
            continue;
        }
        // Only this thread waits or signals. Check completion before trying
        // to terminate, then reap the child and publish its real status.
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Err(error) = child.kill() {
            return child.try_wait()?.ok_or(error);
        }
        return child.wait();
    }
}
