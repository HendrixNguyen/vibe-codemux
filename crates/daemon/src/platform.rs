use std::io;
use std::process::{Child, Command};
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

    pub fn spawn_detached(command: &mut Command) -> io::Result<(Child, bool)> {
        // SAFETY: setsid is async-signal-safe and the error path only reads errno.
        unsafe {
            command.pre_exec(|| {
                if setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().map(|child| (child, false))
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
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
        fn GetStdHandle(kind: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }

    pub fn spawn_detached(command: &mut Command) -> io::Result<(Child, bool)> {
        const ERROR_ACCESS_DENIED: i32 = 5;
        // CreateProcess can inherit the launcher's original stdout/stderr
        // handles even though the child has its own stdio configured. If these
        // are pipes, the caller would see EOF only when the worker exits.
        disable_stdio_inheritance()?;
        match command
            .creation_flags(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            // A host can prohibit job breakaway. Still detach from the console,
            // but honor the enclosing job's lifetime in that case.
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => command
                .creation_flags(DETACHED_PROCESS)
                .spawn()
                .map(|child| (child, true)),
            result => result.map(|child| (child, false)),
        }
    }

    fn disable_stdio_inheritance() -> io::Result<()> {
        const HANDLE_FLAG_INHERIT: u32 = 1;
        // Win32 STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE.
        for kind in [-10_i32 as u32, -11_i32 as u32, -12_i32 as u32] {
            // SAFETY: these selectors are Win32 constants; the process still owns
            // the returned handles. This changes their flags, not their lifetime.
            let handle = unsafe { GetStdHandle(kind) };
            if handle.is_null() {
                continue;
            }
            if handle as usize == usize::MAX {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the handle above remains owned by this single-threaded
            // launcher. An invalid handle is reported by Win32, not dereferenced.
            if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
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

pub use native::{install_shutdown_handlers, spawn_detached};
