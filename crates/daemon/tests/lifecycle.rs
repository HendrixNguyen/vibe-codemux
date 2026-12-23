// Exercise the same bounded child cleanup as the UI without a crate dependency.
#[path = "../../ui-app/src/daemon_launch/child_cleanup.rs"]
mod child_cleanup;

use std::fs::{self, File, TryLockError};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use child_cleanup::LauncherChild;
use daemon::Lifecycle;

fn tempdir() -> std::io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
    }
    #[cfg(windows)]
    {
        tempfile::tempdir()
    }
}

fn daemon(state_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fleet-daemon"));
    #[cfg(unix)]
    let endpoint = state_dir.join("ipc.sock").into_os_string();
    #[cfg(windows)]
    let endpoint: std::ffi::OsString = format!(
        r"\\.\pipe\afm8-lifecycle-{}-{}",
        std::process::id(),
        state_dir.file_name().unwrap().to_string_lossy()
    )
    .into();
    command
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--ipc-endpoint")
        .arg(endpoint);
    command
}

fn stdout(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "lifecycle condition timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

struct Foreground(Child);

impl Foreground {
    fn start(state_dir: &Path, seconds: &str) -> Self {
        let output_path = state_dir.join("foreground.out");
        let output = File::create(&output_path).unwrap();
        let mut worker = Self(
            daemon(state_dir)
                .args(["--foreground", "--run-for", seconds])
                .stdout(Stdio::from(output))
                .spawn()
                .unwrap(),
        );
        eventually(|| {
            if fs::read_to_string(&output_path)
                .unwrap()
                .contains("event=ready")
            {
                return true;
            }
            assert_eq!(
                worker.0.try_wait().unwrap(),
                None,
                "fleet-daemon exited without reporting readiness"
            );
            false
        });
        worker
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn second_invocation_reports_an_existing_daemon_in_the_same_state_directory() {
    let state = tempdir().unwrap();
    let mut first = Foreground::start(state.path(), "30");

    let second = daemon(state.path())
        .args(["--run-for", "0"])
        .output()
        .unwrap();
    assert!(
        stdout(&second).contains("event=already_running"),
        "{second:?}"
    );
    assert!(first.0.try_wait().unwrap().is_none());
}

#[test]
fn clean_shutdown_releases_the_os_lock_and_allows_restart() {
    let state = tempdir().unwrap();
    let mut first = Foreground::start(state.path(), "1");
    let lock_path = state.path().join("daemon.lock");

    let lock = File::options().write(true).open(&lock_path).unwrap();
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
    eventually(|| first.0.try_wait().unwrap().is_some());
    assert!(first.0.wait().unwrap().success());
    assert!(lock.try_lock().is_ok());
    drop(lock);
    assert!(
        fs::read_to_string(state.path().join("daemon.log"))
            .unwrap()
            .contains("event=shutdown reason=run_for_elapsed")
    );

    let next = daemon(state.path())
        .args(["--foreground", "--run-for", "0"])
        .output()
        .unwrap();
    assert!(stdout(&next).contains("event=ready"), "{next:?}");
}

#[test]
fn detached_worker_holds_lock_after_launcher_exits() {
    let state = tempdir().unwrap();
    let first = daemon(state.path())
        .args(["--run-for", "2"])
        .output()
        .unwrap();
    assert!(stdout(&first).contains("event=ready"), "{first:?}");

    let lock = File::options()
        .write(true)
        .open(state.path().join("daemon.lock"))
        .unwrap();
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
    eventually(|| match lock.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(error) => panic!("{error}"),
    });
}

#[test]
fn stop_requests_graceful_shutdown_of_a_detached_worker() {
    let state = tempdir().unwrap();
    let idle = daemon(state.path()).arg("--stop").output().unwrap();
    assert_eq!(stdout(&idle).trim(), "event=not_running", "{idle:?}");

    // Bound the safety net, not the test: the test must observe an explicit
    // shutdown before the worker's timer could fire.
    let first = daemon(state.path())
        .args(["--run-for", "30"])
        .output()
        .unwrap();
    assert!(stdout(&first).contains("event=ready pid="), "{first:?}");

    let stop = daemon(state.path()).arg("--stop").output().unwrap();
    assert_eq!(stdout(&stop).trim(), "event=shutdown_requested", "{stop:?}");
    let log = state.path().join("daemon.log");
    eventually(|| {
        fs::read_to_string(&log)
            .unwrap()
            .contains("event=shutdown reason=requested")
            && Lifecycle::try_acquire(state.path()).unwrap().is_some()
    });
    let again = daemon(state.path())
        .args(["--foreground", "--run-for", "0"])
        .output()
        .unwrap();
    assert!(stdout(&again).contains("event=ready pid="), "{again:?}");
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .trim_end()
            .ends_with("event=shutdown reason=run_for_elapsed")
    );

    // A request left behind by an interrupted prior worker must not stop a new one.
    fs::write(state.path().join("daemon.stop"), "").unwrap();
    let restart = daemon(state.path())
        .args(["--foreground", "--run-for", "0"])
        .output()
        .unwrap();
    assert!(stdout(&restart).contains("event=ready pid="), "{restart:?}");
    assert!(!state.path().join("daemon.stop").exists());
}

#[test]
fn detached_launcher_reports_worker_startup_failure_and_releases_lock() {
    let state = tempdir().unwrap();
    let log_path = state.path().join("daemon.log");
    fs::create_dir(&log_path).unwrap();

    let failed = daemon(state.path())
        .args(["--run-for", "0"])
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("daemon.log"),
        "{failed:?}"
    );
    assert!(failed.stdout.is_empty(), "{failed:?}");

    fs::remove_dir(log_path).unwrap();
    let retry = daemon(state.path())
        .args(["--run-for", "0"])
        .output()
        .unwrap();
    assert!(stdout(&retry).contains("event=ready"), "{retry:?}");
}

#[test]
fn invalid_state_directory_fails_before_readiness() {
    let state = tempdir().unwrap();
    let file = state.path().join("state-file");
    File::create(&file).unwrap();

    let output = daemon(&file).output().unwrap();
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("state-file"),
        "{output:?}"
    );
}

#[test]
fn missing_state_directory_argument_is_a_startup_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_fleet-daemon"))
        .arg("--state-dir")
        .output()
        .unwrap();
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing value for --state-dir"));
}

#[test]
fn concurrent_failed_starts_do_not_report_an_existing_daemon() {
    let state = tempdir().unwrap();
    fs::create_dir(state.path().join("daemon.log")).unwrap();

    let contenders: Vec<_> = (0..12)
        .map(|_| {
            daemon(state.path())
                .args(["--run-for", "0"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for launch in contenders {
        let output = launch.wait_with_output().unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("daemon.log"),
            "{output:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sigterm_shuts_down_a_running_worker_cleanly() {
    let state = tempdir().unwrap();
    let mut worker = Foreground::start(state.path(), "30");
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(worker.0.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    eventually(|| worker.0.try_wait().unwrap().is_some());
    assert!(worker.0.wait().unwrap().success());
    assert!(
        fs::read_to_string(state.path().join("daemon.log"))
            .unwrap()
            .contains("event=shutdown reason=signal")
    );
}

#[test]
fn shutdown_request_is_shared_and_lock_stays_held_through_teardown() {
    let state = tempdir().unwrap();
    let lifecycle = Lifecycle::try_acquire(state.path()).unwrap().unwrap();
    let request = lifecycle.shutdown_handle();
    let observer = request.clone();
    assert!(!observer.is_requested());

    request.request();
    assert!(observer.is_requested());
    assert!(Lifecycle::try_acquire(state.path()).unwrap().is_none());

    drop(lifecycle);
    assert!(Lifecycle::try_acquire(state.path()).unwrap().is_some());
}

struct DetachedStop<'a> {
    state_dir: &'a Path,
    armed: bool,
}

impl DetachedStop<'_> {
    fn stop(&self) -> std::io::Result<Output> {
        bounded_output(daemon(self.state_dir).arg("--stop"))
    }
}

impl Drop for DetachedStop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.stop();
        }
    }
}

fn bounded_output(command: &mut Command) -> std::io::Result<Output> {
    use std::io::{Error, Read, Seek};

    // Files let us collect diagnostics even if a worker inherits a handle.
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let child = LauncherChild::spawn(
        command
            .stdin(Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?),
    )?;
    let (status, cleanup) = child.wait(Duration::from_secs(15));
    if let Some(cleanup) = cleanup {
        // Give the reaper time before the fixture proceeds with its own cleanup.
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(3), cleanup.wait()).await;
            });
    }
    stdout.rewind()?;
    stderr.rewind()?;
    let (mut stdout_bytes, mut stderr_bytes) = (Vec::new(), Vec::new());
    stdout.read_to_end(&mut stdout_bytes)?;
    stderr.read_to_end(&mut stderr_bytes)?;
    let status = status.map_err(|error| {
        Error::new(
            error.kind(),
            format!(
                "{error}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&stdout_bytes),
                String::from_utf8_lossy(&stderr_bytes)
            ),
        )
    })?;
    Ok(Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

#[test]
fn concurrent_detached_launchers_start_exactly_one_worker() {
    let state = tempdir().unwrap();
    let mut cleanup = DetachedStop {
        state_dir: state.path(),
        armed: true,
    };
    let start = std::sync::Barrier::new(2);
    let launches = thread::scope(|scope| {
        let start = &start;
        let launch = || {
            let mut command = daemon(state.path());
            command.args(["--run-for", "30"]);
            scope.spawn(move || {
                start.wait();
                bounded_output(&mut command)
            })
        };
        let first = launch();
        let second = launch();
        [first.join(), second.join()]
    });
    let startup = launches.map(|launch| {
        let output = launch.unwrap().unwrap();
        let text = stdout(&output);
        let lines: Vec<_> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), 1, "{output:?}");
        lines[0].to_owned()
    });
    let ready = startup
        .iter()
        .filter_map(|line| line.strip_prefix("event=ready pid="))
        .collect::<Vec<_>>();
    assert_eq!(ready.len(), 1, "{startup:?}");
    assert!(
        ready[0].parse::<u32>().is_ok_and(|pid| pid > 0),
        "{startup:?}"
    );
    assert_eq!(
        startup
            .iter()
            .filter(|line| *line == "event=already_running")
            .count(),
        1,
        "{startup:?}"
    );
    assert!(Lifecycle::try_acquire(state.path()).unwrap().is_none());

    let stop = cleanup.stop().unwrap();
    assert_eq!(stdout(&stop).trim(), "event=shutdown_requested", "{stop:?}");
    eventually(|| {
        fs::read_to_string(state.path().join("daemon.log"))
            .unwrap()
            .contains("event=shutdown reason=requested")
            && Lifecycle::try_acquire(state.path()).unwrap().is_some()
    });

    let again =
        bounded_output(daemon(state.path()).args(["--foreground", "--run-for", "0"])).unwrap();
    assert!(stdout(&again).contains("event=ready pid="), "{again:?}");
    cleanup.armed = false;
}

struct KillDenied {
    attempts: std::rc::Rc<std::cell::Cell<usize>>,
    status: std::rc::Rc<std::cell::Cell<Result<bool, std::io::ErrorKind>>>,
    status_after_kill: Option<Result<bool, std::io::ErrorKind>>,
}

impl Default for KillDenied {
    fn default() -> Self {
        Self {
            attempts: Default::default(),
            status: std::rc::Rc::new(std::cell::Cell::new(Ok(false))),
            status_after_kill: None,
        }
    }
}

impl child_cleanup::CleanupChild for KillDenied {
    fn kill(&mut self) -> std::io::Result<()> {
        self.attempts.set(self.attempts.get() + 1);
        if let Some(status) = self.status_after_kill {
            self.status.set(status);
        }
        Err(std::io::ErrorKind::PermissionDenied.into())
    }

    fn try_reap(&mut self) -> std::io::Result<bool> {
        self.status.get().map_err(std::io::Error::from)
    }
}

#[test]
fn failed_termination_retains_child_for_retry_and_reap() {
    let child = KillDenied::default();
    let attempts = child.attempts.clone();
    let status = child.status.clone();
    let mut pending = child_cleanup::bounded_cleanup(child, Duration::ZERO)
        .expect("the bounded wait must return ownership of the living child");
    assert_eq!(attempts.get(), 1);
    assert_eq!(pending.poll(), None);
    assert_eq!(attempts.get(), 2);
    status.set(Ok(true));
    assert_eq!(pending.poll(), Some(child_cleanup::CleanupOutcome::Reaped));
    assert_eq!(attempts.get(), 2, "a reaped child needs no further kill");
}

#[test]
fn exit_racing_with_failed_kill_is_reaped_without_handoff() {
    let child = KillDenied {
        status_after_kill: Some(Ok(true)),
        ..Default::default()
    };
    let attempts = child.attempts.clone();
    assert!(child_cleanup::bounded_cleanup(child, Duration::ZERO).is_none());
    assert_eq!(attempts.get(), 1);
}

#[test]
fn transient_wait_error_defers_kill_until_status_is_known() {
    use std::io::ErrorKind;

    for error in [ErrorKind::Interrupted, ErrorKind::WouldBlock] {
        let child = KillDenied::default();
        let attempts = child.attempts.clone();
        let status = child.status.clone();
        status.set(Err(error));
        let mut pending = child_cleanup::PendingCleanup::new(child);

        assert_eq!(pending.poll(), None);
        assert_eq!(attempts.get(), 0);
        status.set(Ok(true));
        assert_eq!(pending.poll(), Some(child_cleanup::CleanupOutcome::Reaped));
        assert_eq!(attempts.get(), 0);
    }
}

#[tokio::test]
async fn terminal_wait_error_retires_entry_and_notifies_waiter() {
    use std::io::ErrorKind;

    for (status, status_after_kill, expected_kills) in [
        (Err(ErrorKind::NotFound), None, 0),
        (Ok(false), Some(Err(ErrorKind::InvalidInput)), 1),
    ] {
        let child = KillDenied {
            status_after_kill,
            ..Default::default()
        };
        let attempts = child.attempts.clone();
        child.status.set(status);
        let mut entry = child_cleanup::PendingCleanup::new(child);
        let waiter = entry.track_completion();
        let mut pending = vec![entry];

        child_cleanup::poll_pending(&mut pending);
        assert!(pending.is_empty());
        child_cleanup::poll_pending(&mut pending);
        assert_eq!(attempts.get(), expected_kills);
        assert_eq!(
            tokio::time::timeout(Duration::ZERO, waiter.wait())
                .await
                .unwrap(),
            Some(child_cleanup::CleanupOutcome::OwnershipLost),
        );
    }
}
