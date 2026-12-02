use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);

pub fn shutdown_requested() -> bool {
    SHUTDOWN_SIGNAL.load(Ordering::Relaxed)
}

#[cfg(unix)]
mod native {
    use super::*;
    use std::ffi::{c_int, c_void};
    use std::os::unix::process::CommandExt;

    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;

    unsafe extern "C" {
        fn setsid() -> c_int;
        fn signal(number: c_int, handler: extern "C" fn(c_int)) -> *mut c_void;
    }

    pub fn detach(command: &mut Command) {
        // SAFETY: setsid is async-signal-safe and the error path only reads errno.
        unsafe {
            command.pre_exec(|| {
                if setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub fn install_shutdown_handlers(_detached: bool) -> io::Result<()> {
        for number in [SIGINT, SIGTERM] {
            // SAFETY: the handler only stores to a lock-free atomic. POSIX signal
            // returns SIG_ERR, represented as a pointer with value -1, on failure.
            if unsafe { signal(number, request_shutdown) } as usize == usize::MAX {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    extern "C" fn request_shutdown(_number: c_int) {
        SHUTDOWN_SIGNAL.store(true, Ordering::Relaxed);
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    pub fn detach(command: &mut Command) {
        command.creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB);
    }

    pub fn install_shutdown_handlers(detached: bool) -> io::Result<()> {
        // A detached worker has no console from which to receive Ctrl+C.
        if !detached {
            // SAFETY: the callback has the Win32 handler ABI and static lifetime.
            if unsafe { SetConsoleCtrlHandler(Some(request_shutdown), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    extern "system" fn request_shutdown(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            SHUTDOWN_SIGNAL.store(true, Ordering::Relaxed);
            return 1;
        }
        0
    }
}

pub use native::{detach, install_shutdown_handlers};
