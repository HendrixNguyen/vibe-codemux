use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use daemon::Lifecycle;

fn main() -> io::Result<()> {
    let binary = env::args_os().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "provide the path to the built fleet-daemon binary",
        )
    })?;
    let binary = fs::canonicalize(binary)?;
    #[cfg(unix)]
    let state = {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?
    };
    #[cfg(windows)]
    let state = tempfile::tempdir()?;
    #[cfg(unix)]
    let endpoint = state.path().join("ipc.sock").into_os_string();
    #[cfg(windows)]
    let endpoint: std::ffi::OsString = format!(r"\\.\pipe\afm8-demo-{}", std::process::id()).into();
    let daemon = || {
        let mut command = Command::new(&binary);
        command
            .arg("--state-dir")
            .arg(state.path())
            .arg("--ipc-endpoint")
            .arg(&endpoint);
        command
    };

    // A timer is only a cleanup safety net if the demo fails early.
    let first = run(daemon().args(["--run-for", "10"]))?;
    if !first.starts_with("event=ready pid=") {
        return Err(io::Error::other(format!("expected readiness, got {first}")));
    }
    let duplicate = run(daemon().args(["--run-for", "0"]))?;
    if duplicate != "event=already_running" {
        return Err(io::Error::other(format!(
            "expected a live worker after launcher exit, got {duplicate}"
        )));
    }

    let stop = run(daemon().arg("--stop"))?;
    if stop != "event=shutdown_requested" {
        return Err(io::Error::other(format!(
            "expected a stop request, got {stop}"
        )));
    }
    wait_for_shutdown(state.path())?;
    let log = state.path().join("daemon.log");
    if !fs::read_to_string(&log)?.contains("event=shutdown reason=requested") {
        return Err(io::Error::other("worker did not stop on request"));
    }
    let restart = run(daemon().args(["--foreground", "--run-for", "0"]))?;
    if !restart.starts_with("event=ready pid=") {
        return Err(io::Error::other(format!("expected restart, got {restart}")));
    }
    println!("Restarted using the same state directory. Trace:");
    print!("{}", fs::read_to_string(log)?);
    Ok(())
}

fn run(command: &mut Command) -> io::Result<String> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    println!("{line}");
    Ok(line)
}

fn wait_for_shutdown(state_dir: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Lifecycle::try_acquire(state_dir)?.is_none() {
        if Instant::now() >= deadline {
            return Err(io::Error::other("worker did not release its lock"));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
