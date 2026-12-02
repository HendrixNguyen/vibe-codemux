use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Owns the daemon's exclusive OS lock until the instance finishes shutting down.
pub struct Lifecycle {
    lock: File,
    shutdown: Shutdown,
}

impl Lifecycle {
    /// Returns `None` when another process owns the instance for this directory.
    ///
    /// Keep the lock file in place across restarts so every contender opens the
    /// same file. Closing the handle releases the lock, including on process exit.
    pub fn try_acquire(state_dir: &Path) -> io::Result<Option<Self>> {
        fs::create_dir_all(state_dir)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(state_dir.join("daemon.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self {
                lock,
                shutdown: Shutdown::default(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn shutdown_handle(&self) -> Shutdown {
        self.shutdown.clone()
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        // Release promptly even if a child is between fork and exec.
        let _ = self.lock.unlock();
    }
}

/// A shared, one-way shutdown request for components running inside the daemon.
#[derive(Clone, Default)]
pub struct Shutdown(Arc<AtomicBool>);

impl Shutdown {
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
