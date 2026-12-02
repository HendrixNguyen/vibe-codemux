//! Opt-in probe for a classic Win32 console, not a Windows Terminal tab.

use super::{DEADLINE, fixture_command, start_fixture_worker, wait_for};
use std::env;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io;
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CTRL_CLOSE_EVENT: u32 = 2;
const WM_CLOSE: u32 = 0x0010;
static CLOSE_MARKER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetConsoleWindow() -> *mut c_void;
    fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn WriteFile(
        file: *mut c_void,
        bytes: *const c_void,
        count: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PostMessageW(window: *mut c_void, message: u32, wparam: usize, lparam: isize) -> i32;
    fn GetClassNameW(window: *mut c_void, name: *mut u16, capacity: i32) -> i32;
    fn IsWindowVisible(window: *mut c_void) -> i32;
}

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
#[ignore = "requires a Windows runner able to open a classic console window"]
fn closing_a_win32_console_preserves_detached_worker_and_descendant() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let fixture = fixture_command("console-launcher", path);
    let system_root = PathBuf::from(env::var_os("SystemRoot").expect("Windows SystemRoot"));
    let mut launcher = Launcher(
        Command::new(system_root.join("System32").join("conhost.exe"))
            .arg(fixture.get_program())
            .args(fixture.get_args())
            .env(super::ROLE, "console-launcher")
            .env(super::DIR, path)
            .creation_flags(CREATE_NEW_CONSOLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("open a disposable classic console with conhost.exe"),
    );
    let ready = path.join("console-ready");
    let deadline = Instant::now() + DEADLINE;
    while !ready.exists() {
        assert!(
            launcher.0.try_wait().unwrap().is_none(),
            "launcher exited before publishing its console window"
        );
        assert!(Instant::now() < deadline, "console launcher was not ready");
        thread::sleep(Duration::from_millis(10));
    }
    let window = fs::read_to_string(path.join("console-window"))
        .unwrap()
        .parse::<usize>()
        .unwrap() as *mut c_void;
    assert!(launcher.0.try_wait().unwrap().is_none());
    let mut class = [0_u16; 128];
    // SAFETY: the controlled child published its HWND; the buffer fits the length passed.
    let class_len = unsafe { GetClassNameW(window, class.as_mut_ptr(), 128) } as usize;
    // SAFETY: IsWindowVisible reads the state for the HWND published by the test child.
    let visible = unsafe { IsWindowVisible(window) } != 0;
    eprintln!(
        "console class={:?}, visible={visible}",
        String::from_utf16_lossy(&class[..class_len])
    );
    // SAFETY: the controlled child published its own console window handle.
    assert_ne!(
        unsafe { PostMessageW(window, WM_CLOSE, 0, 0) },
        0,
        "post WM_CLOSE: {}",
        io::Error::last_os_error()
    );

    let deadline = Instant::now() + DEADLINE;
    while launcher.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "WM_CLOSE did not exit conhost; close handler recorded {} byte(s)",
            fs::metadata(path.join("close-event")).unwrap().len()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read(path.join("close-event")).unwrap(),
        b"1",
        "launcher did not receive CTRL_CLOSE_EVENT"
    );
    assert!(!path.join("descendant-done").exists());
    fs::write(path.join("release-descendant"), []).unwrap();
    wait_for(&path.join("descendant-done"));
    wait_for(&path.join("worker-done"));
    eprintln!(
        "Verified CTRL_CLOSE_EVENT, launcher exit, and post-close activity of both processes."
    );
}

pub(super) fn run_console_launcher(path: &Path) {
    // SAFETY: GetConsoleWindow takes no arguments and can return null.
    let window = unsafe { GetConsoleWindow() };
    assert!(!window.is_null(), "no Win32 console window");
    let marker = File::create(path.join("close-event")).unwrap();
    CLOSE_MARKER.store(marker.as_raw_handle(), Ordering::Release);
    // SAFETY: record_close has the Win32 handler ABI; marker stays open below.
    assert_ne!(unsafe { SetConsoleCtrlHandler(Some(record_close), 1) }, 0);
    start_fixture_worker(path);
    fs::write(path.join("console-window"), (window as usize).to_string()).unwrap();
    fs::write(path.join("console-ready"), []).unwrap();
    // Only the console is supposed to terminate this launcher; this longer
    // timeout is a safety net if the supervising test cannot post WM_CLOSE.
    thread::sleep(Duration::from_secs(30));
    // SAFETY: unregister the static callback before dropping its file handle.
    unsafe { SetConsoleCtrlHandler(Some(record_close), 0) };
    drop(marker);
    panic!("launcher was not closed by the console");
}

extern "system" fn record_close(event: u32) -> i32 {
    if event != CTRL_CLOSE_EVENT {
        return 0;
    }
    let file = CLOSE_MARKER.load(Ordering::Acquire);
    let mut written = 0;
    // SAFETY: the launcher keeps this synchronous file handle open, and the
    // buffer and byte count outlive the call. No console I/O in the handler.
    unsafe {
        WriteFile(
            file,
            b"1".as_ptr().cast(),
            1,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    1
}
