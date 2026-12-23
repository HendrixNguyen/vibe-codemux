//! Bounded wait and cleanup for directly spawned launcher processes.

use std::io::{self, ErrorKind};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const CLEANUP_GRACE: Duration = Duration::from_millis(250);
const REAPER_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct LauncherChild {
    child: Child,
    reaper: mpsc::Sender<PendingCleanup<Child>>,
}

impl LauncherChild {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        // Reserve a reaper before creating the child so even a failed kill has
        // somewhere to transfer ownership without starting another thread.
        let reaper = reaper()?;
        let child = command.spawn()?;
        Ok(Self { child, reaper })
    }

    pub(crate) fn wait(
        mut self,
        timeout: Duration,
    ) -> (io::Result<ExitStatus>, Option<CleanupWaiter>) {
        let started = Instant::now();
        let error = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return (Ok(status), None),
                Err(error) if !is_transient_wait_error(&error) => return (Err(error), None),
                Ok(None) | Err(_) => {
                    if !poll_again(started, timeout) {
                        break io::Error::new(ErrorKind::TimedOut, "daemon command timed out");
                    }
                }
            }
        };

        let cleanup = bounded_cleanup(self.child, CLEANUP_GRACE).map(|mut pending| {
            let waiter = pending.track_completion();
            // A closed reaper drops the entry and closes the completion channel.
            let _ = self.reaper.send(pending);
            waiter
        });
        (Err(error), cleanup)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanupOutcome {
    Reaped,
    OwnershipLost,
}

pub(crate) struct CleanupWaiter(oneshot::Receiver<CleanupOutcome>);

impl CleanupWaiter {
    pub(crate) async fn wait(self) -> Option<CleanupOutcome> {
        self.0.await.ok()
    }
}

fn is_transient_wait_error(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock)
}

fn poll_again(started: Instant, timeout: Duration) -> bool {
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return false;
    }
    thread::sleep(remaining.min(POLL_INTERVAL));
    true
}

pub(crate) trait CleanupChild {
    fn kill(&mut self) -> io::Result<()>;
    fn try_reap(&mut self) -> io::Result<bool>;
}

impl CleanupChild for Child {
    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn try_reap(&mut self) -> io::Result<bool> {
        self.try_wait().map(|status| status.is_some())
    }
}

pub(crate) struct PendingCleanup<C> {
    child: C,
    kill_sent: bool,
    completion: Option<oneshot::Sender<CleanupOutcome>>,
}

impl<C: CleanupChild> PendingCleanup<C> {
    pub(crate) fn new(child: C) -> Self {
        Self {
            child,
            kill_sent: false,
            completion: None,
        }
    }

    pub(crate) fn track_completion(&mut self) -> CleanupWaiter {
        let (send, receive) = oneshot::channel();
        self.completion = Some(send);
        CleanupWaiter(receive)
    }

    pub(crate) fn poll(&mut self) -> Option<CleanupOutcome> {
        match self.child.try_reap() {
            Ok(true) => return Some(CleanupOutcome::Reaped),
            Err(error) if is_transient_wait_error(&error) => return None,
            Err(_) => return Some(CleanupOutcome::OwnershipLost),
            Ok(false) => {}
        }
        if self.kill_sent {
            return None;
        }
        self.kill_sent = self.child.kill().is_ok();
        // Either result can race with exit or loss of child ownership.
        match self.child.try_reap() {
            Ok(true) => Some(CleanupOutcome::Reaped),
            Err(error) if !is_transient_wait_error(&error) => Some(CleanupOutcome::OwnershipLost),
            _ => None,
        }
    }
}

pub(crate) fn bounded_cleanup<C: CleanupChild>(
    child: C,
    grace: Duration,
) -> Option<PendingCleanup<C>> {
    let mut pending = PendingCleanup::new(child);
    let started = Instant::now();
    loop {
        if pending.poll().is_some() {
            return None;
        }
        if !poll_again(started, grace) {
            return Some(pending);
        }
    }
}

pub(crate) fn poll_pending<C: CleanupChild>(pending: &mut Vec<PendingCleanup<C>>) {
    pending.retain_mut(|child| {
        let Some(outcome) = child.poll() else {
            return true;
        };
        if let Some(completion) = child.completion.take() {
            let _ = completion.send(outcome);
        }
        false
    });
}

type Reaper = mpsc::Sender<PendingCleanup<Child>>;

fn reaper() -> io::Result<Reaper> {
    static REAPER: Mutex<Option<Reaper>> = Mutex::new(None);

    let mut slot = REAPER.lock().expect("launcher reaper lock poisoned");
    if let Some(sender) = slot.as_ref() {
        return Ok(sender.clone());
    }

    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("fleet-launcher-reaper".into())
        .spawn(move || {
            let mut pending: Vec<PendingCleanup<Child>> = Vec::new();
            loop {
                let incoming = if pending.is_empty() {
                    receiver
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                } else {
                    receiver.recv_timeout(REAPER_INTERVAL)
                };
                match incoming {
                    Ok(child) => pending.push(child),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                poll_pending(&mut pending);
            }
        })?;
    *slot = Some(sender.clone());
    Ok(sender)
}
