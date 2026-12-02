//! Bounded process-tree fixture for the same native launch path as fleet-daemon.

use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const ROLE: &str = "FLEET_TEST_FIXTURE_ROLE";
const DIR: &str = "FLEET_TEST_FIXTURE_DIR";
const DEADLINE: Duration = Duration::from_secs(10);

#[cfg(windows)]
mod windows_console;

fn fixture_command(role: &str, directory: &Path) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            "lifecycle_process_test::process_fixture",
        ])
        .env(ROLE, role)
        .env(DIR, directory)
        .stdin(Stdio::null());
    command
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + DEADLINE;
    while !path.exists() {
        assert!(Instant::now() < deadline, "waiting for {}", path.display());
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn detached_worker_and_descendant_outlive_the_launcher() {
    let state = tempfile::tempdir().unwrap();
    let path = state.path();
    let launcher = fixture_command("launcher", path).output().unwrap();
    assert!(launcher.status.success(), "{launcher:?}");
    assert!(!path.join("descendant-done").exists());
    // The descendant can only complete once the launcher has exited.
    fs::write(path.join("release-descendant"), []).unwrap();
    wait_for(&path.join("descendant-done"));
    wait_for(&path.join("worker-done"));
}

#[test]
#[ignore = "subprocess fixture"]
fn process_fixture() {
    let Ok(role) = env::var(ROLE) else {
        return;
    };
    let directory = env::var_os(DIR).unwrap();
    let path = Path::new(&directory);
    match role.as_str() {
        "launcher" => start_fixture_worker(path),
        #[cfg(windows)]
        "console-launcher" => windows_console::run_console_launcher(path),
        "worker" => {
            let result = fixture_command("descendant", path).status().unwrap();
            assert!(result.success(), "{result:?}");
            fs::write(path.join("worker-done"), []).unwrap();
        }
        "descendant" => {
            fs::write(path.join("descendant-ready"), []).unwrap();
            wait_for(&path.join("release-descendant"));
            fs::write(path.join("descendant-done"), []).unwrap();
        }
        _ => panic!("unexpected lifecycle fixture role"),
    }
}

fn start_fixture_worker(path: &Path) {
    let mut command = fixture_command("worker", path);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let (mut worker, _) = super::platform::spawn_detached(&mut command).unwrap();
    let deadline = Instant::now() + DEADLINE;
    while !path.join("descendant-ready").exists() {
        assert!(worker.try_wait().unwrap().is_none());
        if Instant::now() >= deadline {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("descendant did not report readiness");
        }
        thread::sleep(Duration::from_millis(10));
    }
}
