//! Unix PTY I/O and subprocess exit notifications for the daemon.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc as thread_channel;
use std::thread;
use std::time::{Duration, Instant};

use super::{PtyExitEvent, PtyExitOutcome, PtySize, PtySpawnOptions, validate_size};
use portable_pty::native_pty_system;
use rustix::fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open};
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, ioctl_tiocsctty, kill_process_group, setsid, waitid,
};
use rustix::termios::{Winsize, tcsetwinsize};
use tokio::io::unix::AsyncFd;
use tokio::sync::{Mutex, mpsc};

pub(crate) const GROUP_STOP_GRACE: Duration = Duration::from_millis(250);
const REAP_INTERVAL: Duration = Duration::from_millis(25);

/// A nonblocking bidirectional Unix PTY. Dropping the session closes the
/// master and asks its supervisor to terminate and reap the child's process
/// group when `kill_process_tree` is enabled (the default on Unix).
pub struct PtySession {
    pub(super) ticket_id: String,
    master: AsyncFd<File>,
    input: Mutex<()>,
    _keep_child: thread_channel::Sender<()>,
}

impl PtySession {
    /// Opens the controlling terminal and spawns a configured executable and
    /// its arguments (not a shell command string). Requires a Tokio runtime
    /// with I/O enabled. Setup is synchronous; stream I/O is asynchronous.
    /// A configured working directory is authoritative; failure to enter it
    /// is a startup error. An explicit nonempty `TERM` is preserved; otherwise
    /// the PTY advertises `xterm-256color`, not the host console's capabilities.
    /// Retain and drain the exit receiver for the lifecycle of the dispatcher.
    pub fn spawn_with_options(
        ticket_id: impl Into<String>,
        mut command: Command,
        size: PtySize,
        exits: mpsc::UnboundedSender<PtyExitEvent>,
        options: PtySpawnOptions,
    ) -> io::Result<Self> {
        validate_size(size)?;
        let ticket_id = ticket_id.into();
        if options.set_fleet_ticket_env {
            command.env("FLEET_TICKET_ID", &ticket_id);
        } else {
            command.env_remove("FLEET_TICKET_ID");
        }
        if !command
            .get_envs()
            .any(|(key, value)| key == "TERM" && value.is_some_and(|term| !term.is_empty()))
        {
            command.env("TERM", "xterm-256color");
        }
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

        let tty_name = pair.master.tty_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "PTY does not expose a Unix slave path",
            )
        })?;
        // Use portable-pty's PTY allocation, but std's process launcher. Its
        // exec-error pipe must remain open until exec (portable-pty 0.9.0's
        // child hook closes it), and an invalid cwd must not fall back to HOME.
        let slave = File::from(open(
            &tty_name,
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: this fork-child hook only calls setsid and a tty ioctl, with
        // no locks or allocation. std installs the slave as fd 0 before it runs.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                ioctl_tiocsctty(BorrowedFd::borrow_raw(0))?;
                Ok(())
            });
        }

        let (keep_child, cancel) = thread_channel::channel();
        let (launch, child) = thread_channel::sync_channel::<Child>(1);
        let event_ticket_id = ticket_id.clone();
        // Keep the PTY master open until the reaper finishes signalling the process group.
        let group_master = options
            .kill_process_tree
            .then(|| master.get_ref().try_clone())
            .transpose()?;
        // Start the reaper before spawning. A failed thread or program launch
        // cannot leave us with a running child and no one to wait for it.
        thread::Builder::new()
            .name("fleet-pty-reaper".into())
            .spawn(move || {
                let Ok(mut child) = child.recv() else {
                    return;
                };
                let result = if options.kill_process_tree {
                    reap_process_group(&mut child, cancel)
                } else {
                    reap(&mut child, cancel)
                };
                drop(group_master);
                let outcome = match result {
                    Ok(status) => match status.code() {
                        Some(code) => PtyExitOutcome::Exited { code },
                        None => match status.signal() {
                            Some(signal) => PtyExitOutcome::Signaled { signal },
                            None => PtyExitOutcome::WaitFailed {
                                message: "unrecognized Unix child exit status".into(),
                            },
                        },
                    },
                    Err(error) => PtyExitOutcome::WaitFailed {
                        message: error.to_string(),
                    },
                };
                // Exactly one small event per child, independent of PTY output.
                // A temporarily stalled receiver does not lose older exits.
                let _ = exits.send(PtyExitEvent {
                    ticket_id: event_ticket_id,
                    outcome,
                });
            })?;
        let child = command.spawn()?;
        // Drop both the command's stdio handles and the original slave. Only
        // the child should keep the slave open after startup.
        drop(command);
        drop(pair);
        if let Err(thread_channel::SendError(mut child)) = launch.send(child) {
            if options.kill_process_tree {
                let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("PTY child reaper exited before startup"));
        }
        Ok(Self {
            ticket_id,
            master,
            input: Mutex::new(()),
            _keep_child: keep_child,
        })
    }

    pub(super) async fn resize(&self, size: PtySize) -> io::Result<()> {
        tcsetwinsize(
            self.master.get_ref(),
            Winsize {
                ws_row: size.rows,
                ws_col: size.cols,
                ws_xpixel: size.pixel_width,
                ws_ypixel: size.pixel_height,
            },
        )?;
        Ok(())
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
            let closed = ready.ready().is_read_closed();
            match ready.try_io(|fd| fd.get_ref().read(buffer)) {
                Ok(Err(error)) if error.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    // Linux PTY masters report EIO after the last slave closes.
                    return Ok(0);
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return result,
                Err(_) if closed => return Ok(0),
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
            // A hangup is sticky readiness, even after a WouldBlock. Retrying
            // with that flag set would spin instead of letting Tokio yield.
            if ready.ready().is_write_closed() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match ready.try_io(|fd| fd.get_ref().write(bytes)) {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(written)) => bytes = &bytes[written..],
                Ok(Err(error)) if error.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(error)) => return Err(error),
                Err(_) => continue,
            }
        }
        Ok(())
    }
}

fn reap(child: &mut Child, cancel: thread_channel::Receiver<()>) -> io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Err(thread_channel::RecvTimeoutError::Timeout) = cancel.recv_timeout(REAP_INTERVAL) {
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

fn reap_process_group(
    child: &mut Child,
    cancel: thread_channel::Receiver<()>,
) -> io::Result<ExitStatus> {
    let group = Pid::from_child(child);
    let exited = || -> io::Result<bool> {
        loop {
            match waitid(
                WaitId::Pid(group),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Err(Errno::INTR) => continue,
                result => return Ok(result?.is_some()),
            }
        }
    };
    while !exited()? {
        if !matches!(
            cancel.recv_timeout(REAP_INTERVAL),
            Err(thread_channel::RecvTimeoutError::Timeout)
        ) {
            let _ = kill_process_group(group, Signal::TERM);
            let deadline = Instant::now() + GROUP_STOP_GRACE;
            while !exited()? && Instant::now() < deadline {
                thread::sleep(REAP_INTERVAL);
            }
            break;
        }
    }
    // Keep the group leader unreaped until after signalling so the group ID
    // cannot have been recycled, including when the leader exits on TERM.
    let _ = kill_process_group(group, Signal::KILL);
    child.wait()
}
