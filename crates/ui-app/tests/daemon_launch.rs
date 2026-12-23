#[path = "support/click.rs"]
mod click_fixture;

#[allow(dead_code)]
#[path = "support/ipc.rs"]
mod fixtures;

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, ThreadId};
use std::time::Duration;

use core_protocol::DEFAULT_CONTROL_ENDPOINT;
use dioxus::core::{AttributeValue, ElementId, Mutation};
use dioxus::prelude::*;
use tokio::sync::{mpsc as async_mpsc, oneshot};
use tokio::time::{sleep, timeout};
use ui_app::chrome::{DAEMON_ERROR_CLASS, START_DAEMON_BUTTON_CLASS, TopCommandHeader};
use ui_app::daemon_launch::{
    DaemonLaunchConfig, DaemonLaunchController, DaemonLaunchError, DaemonLaunchState,
    DaemonLauncher, LaunchCleanup, LaunchOutcome, LaunchTrigger, launch_policy,
    resolve_daemon_binary_with, run_daemon_launcher, use_daemon_launch,
};
use ui_app::fleet_state::{FleetUiState, use_fleet_ui_state_with_launch};

use DaemonLaunchError::*;
use DaemonLaunchState::*;
use fixtures::{DEADLINE, private_endpoint, start_server};

const EXE_SUFFIX: &str = env::consts::EXE_SUFFIX;

struct Discovery {
    _dir: tempfile::TempDir,
    ui: PathBuf,
    sibling: PathBuf,
    fallback: PathBuf,
    path: OsString,
}

impl Discovery {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sibling_dir = dir.path().join("fleet tools hé");
        let path_dir = dir.path().join("PATH tools");
        fs::create_dir(&sibling_dir).unwrap();
        fs::create_dir(&path_dir).unwrap();
        Self {
            ui: sibling_dir.join(format!("fleet-ui{EXE_SUFFIX}")),
            sibling: sibling_dir.join(format!("fleet-daemon{EXE_SUFFIX}")),
            // PATH results preserve the resolver's extension spelling.
            fallback: path_dir.join(format!("fleet-daemon{}", EXE_SUFFIX.to_ascii_uppercase())),
            path: env::join_paths([path_dir]).unwrap(),
            _dir: dir,
        }
    }

    fn resolve(&self, pathext: Option<&str>) -> Result<PathBuf, DaemonLaunchError> {
        resolve_daemon_binary_with(Some(&self.ui), Some(&self.path), pathext.map(OsStr::new))
    }
}

fn write_fixture(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn sibling_precedes_path() {
    let f = Discovery::new();
    write_fixture(&f.sibling, "");
    write_fixture(&f.fallback, "");
    assert_eq!(f.resolve(None), Ok(f.sibling));
}

#[test]
fn unusable_sibling_falls_back_to_path() {
    let f = Discovery::new();
    write_fixture(&f.fallback, "");
    assert_eq!(f.resolve(None), Ok(f.fallback.clone()));
    fs::create_dir(&f.sibling).unwrap();
    assert_eq!(f.resolve(None), Ok(f.fallback.clone()));
    assert_eq!(
        resolve_daemon_binary_with(None, Some(&f.path), None),
        Ok(f.fallback)
    );
}

#[cfg(unix)]
#[test]
fn unix_requires_executable_file() {
    use std::os::unix::fs::PermissionsExt;
    let f = Discovery::new();
    write_fixture(&f.fallback, "");
    fs::write(&f.sibling, "").unwrap();
    fs::set_permissions(&f.sibling, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(f.resolve(None), Ok(f.fallback.clone()));
    write_fixture(&f.sibling, "");
    assert_eq!(f.resolve(None), Ok(f.sibling));
}

#[cfg(windows)]
#[test]
fn windows_exact_sibling_and_native_pathext() {
    let f = Discovery::new();
    write_fixture(&f.sibling, "");
    assert_eq!(f.resolve(Some(".CMD")), Ok(f.sibling.clone()));
    fs::remove_file(&f.sibling).unwrap();
    write_fixture(&f.sibling.with_extension("exe.cmd"), "");
    write_fixture(&f.fallback.with_extension("cmd"), "");
    assert_eq!(f.resolve(Some(".CMD; .BAT")), Err(MissingBinary));

    let com = f.fallback.with_extension("COM");
    write_fixture(&com, "");
    write_fixture(&f.fallback, "");
    assert_eq!(f.resolve(Some(" ; ")), Ok(com.clone()));
    assert_eq!(f.resolve(Some(".BAT; COM ; .EXE")), Ok(com.clone()));
    assert_eq!(f.resolve(Some(".CMD; .EXE; .COM")), Ok(f.fallback.clone()));
    assert_eq!(f.resolve(Some(".CMD")), Err(MissingBinary));
}

#[test]
fn absent_binary_is_typed() {
    let f = Discovery::new();
    fs::create_dir(&f.fallback).unwrap();
    let path = env::join_paths([Path::new(""), f.fallback.parent().unwrap()]).unwrap();
    for path in [None, Some(path.as_os_str())] {
        assert_eq!(
            resolve_daemon_binary_with(Some(&f.ui), path, None),
            Err(MissingBinary)
        );
    }
}

const NATIVE_HELPER: &str = r#"
use std::{env, fs, io::{self, Read, Write}, process, thread, time::Duration};

#[cfg(windows)]
fn verify_stdio() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleWindow() -> *mut std::ffi::c_void;
        fn GetStdHandle(kind: u32) -> *mut std::ffi::c_void;
        fn GetFileType(handle: *mut std::ffi::c_void) -> u32;
    }
    unsafe {
        assert!(GetConsoleWindow().is_null());
        for kind in [10, 11, 12] {
            assert_eq!(GetFileType(GetStdHandle((-kind as i32) as u32)), 2);
        }
    }
}

#[cfg(target_os = "linux")]
fn verify_stdio() {
    for fd in 0..=2 {
        assert_eq!(fs::read_link(format!("/proc/self/fd/{fd}")).unwrap().to_str(), Some("/dev/null"));
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn verify_stdio() {}

fn main() {
    verify_stdio();
    let mut input = [0];
    assert_eq!(io::stdin().read(&mut input).unwrap(), 0);
    io::stdout().write_all(b"stdout").unwrap();
    io::stderr().write_all(b"stderr").unwrap();

    let exe = env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    fs::write(dir.join("observed"), format!("{} {}", env::args_os().skip(1).count(), process::id())).unwrap();
    match fs::read_to_string(dir.join("mode")).unwrap().as_str() {
        "success" => {}
        "failure" => process::exit(7),
        "delay" => thread::sleep(Duration::from_secs(10)),
        other => panic!("unexpected helper mode {other}"),
    }
}
"#;

struct NativeHelper {
    dir: tempfile::TempDir,
    exe: PathBuf,
}

impl NativeHelper {
    fn compile() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("fleet helper ")
            .tempdir()
            .unwrap();
        let source = dir.path().join("probe.rs");
        let exe = dir.path().join(format!("probe{EXE_SUFFIX}"));
        fs::write(&source, NATIVE_HELPER).unwrap();
        let output = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        Self { dir, exe }
    }

    fn configure(&self, mode: &str) {
        let _ = fs::remove_file(self.dir.path().join("observed"));
        fs::write(self.dir.path().join("mode"), mode).unwrap();
    }

    fn observed(&self) -> (usize, u32) {
        let text = fs::read_to_string(self.dir.path().join("observed")).unwrap();
        let (argc, pid) = text.split_once(' ').unwrap();
        (argc.parse().unwrap(), pid.parse().unwrap())
    }
}

#[test]
fn launcher_uses_zero_arguments_and_null_stdio() {
    let helper = NativeHelper::compile();
    helper.configure("success");
    assert_eq!(run_daemon_launcher(&helper.exe, DEADLINE).result, Ok(()));
    assert_eq!(helper.observed().0, 0);
}

#[tokio::test]
async fn launcher_errors_are_bounded_and_reaped() {
    let helper = NativeHelper::compile();
    assert_eq!(
        run_daemon_launcher(&helper.exe.with_extension("missing"), DEADLINE).result,
        Err(MissingBinary)
    );
    let invalid = helper.dir.path().join(format!("invalid{EXE_SUFFIX}"));
    write_fixture(&invalid, "invalid executable");
    assert_eq!(
        run_daemon_launcher(&invalid, DEADLINE).result,
        Err(SpawnFailed)
    );

    helper.configure("failure");
    assert_eq!(
        run_daemon_launcher(&helper.exe, DEADLINE).result,
        Err(ExitFailed)
    );
    helper.configure("delay");
    let started = std::time::Instant::now();
    let outcome = run_daemon_launcher(&helper.exe, Duration::from_secs(2));
    assert_eq!(outcome.result, Err(LaunchTimedOut));
    assert!(started.elapsed() < Duration::from_secs(8));
    if let Some(cleanup) = outcome.cleanup {
        timeout(DEADLINE, cleanup.wait()).await.unwrap();
    }
    let (_, pid) = helper.observed();
    assert_reaped(pid);
}

#[cfg(target_os = "linux")]
fn assert_reaped(pid: u32) {
    assert!(!Path::new("/proc").join(pid.to_string()).exists());
}

#[cfg(windows)]
fn assert_reaped(pid: u32) {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    unsafe {
        let handle = OpenProcess(0x0010_0000, 0, pid);
        if !handle.is_null() {
            let result = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            assert_eq!(result, 0, "launcher is still running");
        } else {
            assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(87));
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn assert_reaped(_pid: u32) {}

#[derive(Clone)]
struct Inputs {
    policy_endpoint: OsString,
    config: DaemonLaunchConfig,
}

struct Invocation {
    thread: ThreadId,
    complete: mpsc::SyncSender<LaunchOutcome>,
}

impl Invocation {
    fn finish(self, outcome: impl Into<LaunchOutcome>) {
        assert!(
            self.complete.send(outcome.into()).is_ok(),
            "fake launcher stopped"
        );
    }

    fn time_out_with_cleanup(self) -> oneshot::Sender<()> {
        let (release, cleanup) = oneshot::channel();
        self.finish(LaunchOutcome {
            result: Err(LaunchTimedOut),
            cleanup: Some(LaunchCleanup::new(async move {
                let _ = cleanup.await;
            })),
        });
        release
    }
}

struct FakeLauncher {
    count: Arc<AtomicUsize>,
    invocations: async_mpsc::UnboundedReceiver<Invocation>,
}

impl FakeLauncher {
    fn new(endpoint: &OsStr, opt_out: Option<&str>, reconnect_timeout: Duration) -> (Self, Inputs) {
        let count = Arc::new(AtomicUsize::new(0));
        let (entered, invocations) = async_mpsc::unbounded_channel();
        let launcher = DaemonLauncher(Arc::new({
            let count = count.clone();
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                let (complete, result) = mpsc::sync_channel(1);
                let _ = entered.send(Invocation {
                    thread: thread::current().id(),
                    complete,
                });
                result
                    .recv_timeout(DEADLINE)
                    .unwrap_or_else(|_| Err(LaunchTimedOut).into())
            }
        }));
        let inputs = Inputs {
            policy_endpoint: endpoint.to_owned(),
            config: DaemonLaunchConfig {
                launcher,
                no_autostart: opt_out.map(OsString::from),
                reconnect_timeout,
            },
        };
        (Self { count, invocations }, inputs)
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    async fn next(&mut self, app: &mut Mounted) -> Invocation {
        timeout(DEADLINE, async {
            loop {
                app.dom.render_immediate_to_vec();
                tokio::select! {
                    invocation = self.invocations.recv() => break invocation.unwrap(),
                    () = app.dom.wait_for_work() => {},
                }
            }
        })
        .await
        .expect("fake launcher did not start")
    }
}

fn fixture_controller() -> DaemonLaunchController {
    let inputs = use_context::<Inputs>();
    let policy = launch_policy(
        &inputs.policy_endpoint,
        inputs.config.no_autostart.as_deref(),
    );
    let controller = use_daemon_launch(policy, inputs.config);
    use_context_provider(|| controller);
    controller
}

fn controller_root() -> Element {
    let launch = fixture_controller();
    let changed = use_signal(|| false);
    use_context_provider(|| changed);
    let state = (launch.state)();
    rsx! { div { "{state:?} {changed}" } }
}

fn subscriber_root() -> Element {
    let launch = fixture_controller();
    let fleet = use_fleet_ui_state_with_launch(use_context::<OsString>(), launch);
    use_context_provider(|| fleet);
    let connected = (fleet.daemon_connected)();
    let ready = fleet.project_ready();
    let state = (launch.state)();
    rsx! {
        TopCommandHeader {
            connected,
            active_worktrees: 0,
            can_create: false,
            can_switch: false,
            recent_projects: vec![],
            daemon_local: true,
            daemon_launch: state,
            daemon_launcher_busy: (launch.launcher_busy)(),
            on_start_daemon: Some(launch.start_manual),
        }
        div { "{ready}" }
    }
}

struct Mounted {
    dom: VirtualDom,
    launch: DaemonLaunchController,
}

impl Mounted {
    fn new(inputs: Inputs, private_endpoint: Option<OsString>) -> Self {
        Self::with_initial_edits(inputs, private_endpoint).0
    }

    fn with_initial_edits(
        inputs: Inputs,
        private_endpoint: Option<OsString>,
    ) -> (Self, Vec<Mutation>) {
        let mut dom = match private_endpoint {
            Some(endpoint) => {
                let dom = VirtualDom::new(subscriber_root);
                dom.provide_root_context(endpoint);
                dom
            }
            None => VirtualDom::new(controller_root),
        };
        dom.provide_root_context(inputs);
        let edits = dom.rebuild_to_vec().edits;
        let launch = dom.in_scope(ScopeId::APP, consume_context::<DaemonLaunchController>);
        (Self { dom, launch }, edits)
    }

    fn trigger(&self, trigger: LaunchTrigger) {
        let callback = match trigger {
            LaunchTrigger::Automatic => self.launch.initial_failure,
            LaunchTrigger::Manual => self.launch.start_manual,
        };
        self.dom.in_scope(ScopeId::APP, || callback.call(()));
    }

    fn connection(&self, connected: bool) {
        let callback = if connected {
            self.launch.connected
        } else {
            self.launch.disconnected
        };
        self.dom.in_scope(ScopeId::APP, || callback.call(()));
    }

    fn state(&self) -> DaemonLaunchState {
        *self.launch.state.peek()
    }

    async fn until(&mut self, condition: impl Fn(&Self) -> bool) -> Vec<Mutation> {
        timeout(DEADLINE, async {
            let mut edits = Vec::new();
            loop {
                edits.extend(self.dom.render_immediate_to_vec().edits);
                if condition(self) {
                    return edits;
                }
                self.dom.wait_for_work().await;
            }
        })
        .await
        .expect("UI did not reach the expected state")
    }

    async fn expect(&mut self, state: DaemonLaunchState) {
        self.until(|app| app.state() == state).await;
    }

    fn fleet(&self) -> FleetUiState {
        self.dom
            .in_scope(ScopeId::APP, consume_context::<FleetUiState>)
    }

    async fn drive_for(&mut self, duration: Duration) {
        let elapsed = sleep(duration);
        tokio::pin!(elapsed);
        loop {
            self.dom.render_immediate_to_vec();
            tokio::select! {
                () = &mut elapsed => break,
                () = self.dom.wait_for_work() => {},
            }
        }
    }
}

fn local_fake(reconnect_timeout: Duration) -> (FakeLauncher, Inputs) {
    FakeLauncher::new(
        OsStr::new(DEFAULT_CONTROL_ENDPOINT),
        None,
        reconnect_timeout,
    )
}

#[tokio::test]
async fn launch_does_not_block_ui() {
    let (mut fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, None);
    assert_eq!(app.state(), Idle);
    app.trigger(LaunchTrigger::Manual);
    let invocation = fake.next(&mut app).await;
    assert_ne!(invocation.thread, thread::current().id());
    let mut changed = app
        .dom
        .in_scope(ScopeId::APP, consume_context::<Signal<bool>>);
    changed.set(true);
    let edits = app.dom.render_immediate_to_vec().edits;
    assert!(edits.iter().any(|edit| matches!(edit, dioxus::core::Mutation::SetText { value, .. } if value.contains("true"))));
    assert_eq!(app.state(), Starting);
    invocation.finish(Err(SpawnFailed));
    app.expect(Failed(SpawnFailed)).await;
}

#[tokio::test]
async fn automatic_and_manual_share_one_guard() {
    use LaunchTrigger::*;
    for (first, second) in [(Automatic, Manual), (Manual, Automatic)] {
        let (mut fake, inputs) = local_fake(DEADLINE);
        let mut app = Mounted::new(inputs, None);
        app.trigger(first);
        for trigger in [second, Manual, Automatic] {
            app.trigger(trigger);
        }
        assert_eq!(app.state(), Starting);
        fake.next(&mut app).await.finish(Err(SpawnFailed));
        app.expect(Failed(SpawnFailed)).await;
        app.trigger(Automatic);
        assert_eq!(app.state(), Failed(SpawnFailed));
        assert_eq!(fake.count(), 1);
    }
}

#[tokio::test]
async fn missing_binary_allows_retry() {
    let (mut fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, None);
    app.trigger(LaunchTrigger::Automatic);
    fake.next(&mut app).await.finish(Err(MissingBinary));
    app.expect(Failed(MissingBinary)).await;
    assert_eq!(
        MissingBinary.message(),
        "Install fleet-daemon beside fleet-ui or add it to PATH."
    );
    app.trigger(LaunchTrigger::Manual);
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;
    app.connection(true);
    assert_eq!(app.state(), Idle);
    assert_eq!(fake.count(), 2);
}

#[tokio::test]
async fn launch_failures_are_sanitized_and_retryable() {
    let (mut fake, inputs) = local_fake(Duration::from_millis(20));
    let mut app = Mounted::new(inputs, None);
    for (error, result, message) in [
        (
            SpawnFailed,
            Err(SpawnFailed),
            "Could not start fleet-daemon. Check its installation and try again.",
        ),
        (
            ExitFailed,
            Err(ExitFailed),
            "fleet-daemon could not finish starting. Try again.",
        ),
        (
            LaunchTimedOut,
            Err(LaunchTimedOut),
            "Starting fleet-daemon timed out. Try again.",
        ),
        (
            ReconnectTimedOut,
            Ok(()),
            "Could not connect to fleet-daemon after startup. Try again.",
        ),
    ] {
        app.trigger(LaunchTrigger::Manual);
        fake.next(&mut app).await.finish(result);
        app.expect(Failed(error)).await;
        assert!(!app.state().pending());
        assert_eq!(error.message(), message);
    }
    app.trigger(LaunchTrigger::Manual);
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;
    app.connection(true);
    assert_eq!(app.state(), Idle);
    assert_eq!(fake.count(), 5);
}

fn start_button(edits: &[Mutation]) -> ElementId {
    edits
        .iter()
        .find_map(|edit| match edit {
            Mutation::SetAttribute {
                name: "class",
                id,
                value: AttributeValue::Text(class),
                ..
            } if class == START_DAEMON_BUTTON_CLASS => Some(*id),
            _ => None,
        })
        .expect("start daemon button")
}

fn sets_button_disabled(edits: &[Mutation], button: ElementId, disabled: bool) -> bool {
    edits.iter().any(|edit| {
        matches!(edit,
            Mutation::SetAttribute { name: "disabled", id, value: AttributeValue::Bool(value), .. }
                if *id == button && *value == disabled
        )
    })
}

fn renders_text(edits: &[Mutation], text: &str) -> bool {
    edits.iter().any(|edit| matches!(edit,
        Mutation::CreateTextNode { value, .. } | Mutation::SetText { value, .. } if value == text
    ))
}

#[tokio::test]
async fn obsolete_launcher_keeps_header_disabled_until_cleanup_finishes() {
    let (_dir, endpoint) = private_endpoint();
    let (mut fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, Some(endpoint.clone()));
    let first = fake.next(&mut app).await;

    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    assert!(*app.launch.launcher_busy.peek());
    server.shutdown().await;

    let edits = app.until(|app| !*app.fleet().daemon_connected.peek()).await;
    let button = start_button(&edits);
    assert!(sets_button_disabled(&edits, button, true));
    assert!(edits.iter().any(|edit| matches!(edit,
        Mutation::CreateTextNode { value, .. } if value == "Finishing the previous daemon launch…"
    )));
    click_fixture::click(&app.dom, button);
    assert_eq!(app.state(), Idle);
    assert_eq!(fake.count(), 1);

    first.finish(Err(ExitFailed));
    let edits = app.until(|app| !*app.launch.launcher_busy.peek()).await;
    assert_eq!(app.state(), Idle, "obsolete failure surfaced");
    assert!(!*app.fleet().daemon_connected.peek());
    assert!(sets_button_disabled(&edits, button, false));

    click_fixture::click(&app.dom, button);
    assert_eq!(
        app.state(),
        Starting,
        "the first available click must start a retry"
    );
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;
    assert_eq!(fake.count(), 2);
}

#[tokio::test]
async fn handed_off_launcher_blocks_retry_until_cleanup_completes() {
    let (_dir, endpoint) = private_endpoint();
    let (mut fake, inputs) = local_fake(DEADLINE);
    let (mut app, edits) = Mounted::with_initial_edits(inputs, Some(endpoint.clone()));
    let button = start_button(&edits);
    let edits = app.until(|app| app.state() == Starting).await;
    assert!(sets_button_disabled(&edits, button, true));
    let release = fake.next(&mut app).await.time_out_with_cleanup();

    let edits = app.until(|app| app.state() == Failed(LaunchTimedOut)).await;
    assert!(*app.launch.launcher_busy.peek());
    assert!(!sets_button_disabled(&edits, button, false));
    assert!(renders_text(&edits, "Finishing…"));
    assert!(renders_text(&edits, LaunchTimedOut.message()));
    assert!(edits.iter().any(|edit| matches!(edit,
        Mutation::SetAttribute {
            name: "class", value: AttributeValue::Text(class), ..
        } if class.split_whitespace().any(|word| word == DAEMON_ERROR_CLASS)
    )));
    click_fixture::click(&app.dom, button);
    app.trigger(LaunchTrigger::Manual);
    assert_eq!(app.state(), Failed(LaunchTimedOut));
    assert_eq!(fake.count(), 1);

    release.send(()).unwrap();
    let edits = app.until(|app| !*app.launch.launcher_busy.peek()).await;
    assert!(sets_button_disabled(&edits, button, false));
    assert!(renders_text(&edits, "Start Daemon"));
    click_fixture::click(&app.dom, button);
    assert_eq!(app.state(), Starting);

    let release = fake.next(&mut app).await.time_out_with_cleanup();
    app.expect(Failed(LaunchTimedOut)).await;
    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    assert!(*app.launch.launcher_busy.peek());

    release.send(()).unwrap();
    app.until(|app| !*app.launch.launcher_busy.peek()).await;
    assert!(*app.fleet().daemon_connected.peek());
    assert_eq!(app.state(), Idle);
    app.trigger(LaunchTrigger::Manual);
    assert_eq!(app.state(), Idle);
    assert_eq!(fake.count(), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn stale_reconnect_deadline_cannot_override_retry() {
    let deadline = Duration::from_millis(100);
    let (mut fake, inputs) = local_fake(deadline);
    let mut app = Mounted::new(inputs, None);
    app.trigger(LaunchTrigger::Automatic);
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;
    app.connection(true);
    app.connection(false);
    app.trigger(LaunchTrigger::Manual);
    let retry = fake.next(&mut app).await;
    app.drive_for(deadline * 2).await;
    assert_eq!(
        app.state(),
        Starting,
        "previous reconnect deadline changed the retry"
    );
    retry.finish(Err(MissingBinary));
    app.expect(Failed(MissingBinary)).await;
    assert_eq!(fake.count(), 2);
}

#[test]
fn opt_out_requires_exact_one() {
    let endpoint = OsStr::new(DEFAULT_CONTROL_ENDPOINT);
    for (value, automatic) in [
        (None, true),
        (Some("1"), false),
        (Some("0"), true),
        (Some(""), true),
        (Some("true"), true),
        (Some(" 1 "), true),
        (Some("1\0"), true),
    ] {
        let policy = launch_policy(endpoint, value.map(OsStr::new));
        assert!(policy.local);
        assert_eq!(policy.automatic, automatic, "{value:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        assert!(launch_policy(endpoint, Some(OsStr::from_bytes(b"1\xff"))).automatic);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let value = OsString::from_wide(&[b'1' as u16, 0xd800]);
        assert!(launch_policy(endpoint, Some(&value)).automatic);
    }
}

#[tokio::test]
async fn endpoint_and_manual_policy_are_independent() {
    let (_dir, private) = private_endpoint();
    for endpoint in [private.as_os_str(), OsStr::new(""), OsStr::new("\0")] {
        let (fake, inputs) = FakeLauncher::new(endpoint, None, DEADLINE);
        let mut app = Mounted::new(inputs, None);
        for trigger in [LaunchTrigger::Automatic, LaunchTrigger::Manual] {
            app.trigger(trigger);
        }
        app.dom.render_immediate_to_vec();
        assert_eq!(app.state(), Idle);
        assert_eq!(fake.count(), 0);
    }
    let explicit = OsString::from(DEFAULT_CONTROL_ENDPOINT);
    assert!(launch_policy(&explicit, None).automatic);
    let (mut fake, inputs) = FakeLauncher::new(&explicit, Some("1"), DEADLINE);
    let mut app = Mounted::new(inputs, None);
    app.trigger(LaunchTrigger::Automatic);
    assert_eq!(app.state(), Idle);
    app.trigger(LaunchTrigger::Manual);
    fake.next(&mut app).await.finish(Err(SpawnFailed));
    app.expect(Failed(SpawnFailed)).await;
    assert_eq!(fake.count(), 1);
}

fn start_replay_server(endpoint: &OsStr) -> fixtures::TestServer {
    start_server(endpoint, |events| {
        events
            .publish(fixtures::project_event(None, vec![], 0))
            .unwrap();
    })
}

async fn expect_replay(app: &mut Mounted) {
    app.until(|app| {
        let fleet = app.fleet();
        *fleet.daemon_connected.peek()
            && fleet
                .project_snapshot
                .peek()
                .as_ref()
                .is_some_and(|snapshot| snapshot.revision == 0)
            && app.state() == Idle
    })
    .await;
}

async fn expect_disconnect(app: &mut Mounted) {
    app.until(|app| !*app.fleet().daemon_connected.peek()).await;
}

#[tokio::test]
async fn first_failure_launches_once_and_reconnects() {
    let (_dir, endpoint) = private_endpoint();
    let (mut fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, Some(endpoint.clone()));
    assert_eq!(app.state(), Idle);
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;

    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    server.shutdown().await;
    expect_disconnect(&mut app).await;

    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    assert_eq!(fake.count(), 1);
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn existing_connection_consumes_startup_opportunity() {
    let (_dir, endpoint) = private_endpoint();
    let server = start_replay_server(&endpoint);
    let (fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, Some(endpoint.clone()));
    assert!(!*app.fleet().daemon_connected.peek());
    expect_replay(&mut app).await;
    server.shutdown().await;
    expect_disconnect(&mut app).await;

    app.drive_for(Duration::from_millis(350)).await;
    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    assert_eq!(fake.count(), 0);
    drop(app);
    server.shutdown().await;
}

#[tokio::test]
async fn reconnect_timeout_does_not_repeat_autostart() {
    let (_dir, endpoint) = private_endpoint();
    let (mut fake, inputs) = local_fake(Duration::from_millis(350));
    let mut app = Mounted::new(inputs, Some(endpoint.clone()));
    fake.next(&mut app).await.finish(Ok(()));
    app.expect(WaitingForConnection).await;
    app.expect(Failed(ReconnectTimedOut)).await;
    assert_eq!(fake.count(), 1);

    let server = start_replay_server(&endpoint);
    expect_replay(&mut app).await;
    assert_eq!(fake.count(), 1);
    drop(app);
    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_busy_pipe_never_autostarts() {
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    let (_dir, endpoint) = private_endpoint();
    let first = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)
        .unwrap();
    let _occupied = ClientOptions::new().open(&endpoint).unwrap();
    timeout(DEADLINE, first.connect()).await.unwrap().unwrap();

    let (fake, inputs) = local_fake(DEADLINE);
    let mut app = Mounted::new(inputs, Some(endpoint.clone()));
    app.drive_for(Duration::from_millis(350)).await;
    assert_eq!(app.state(), Idle);
    assert!(!*app.fleet().daemon_connected.peek());
    assert_eq!(fake.count(), 0);

    let second = ServerOptions::new().create(&endpoint).unwrap();
    app.until(|app| *app.fleet().daemon_connected.peek()).await;
    timeout(DEADLINE, second.connect()).await.unwrap().unwrap();
    assert_eq!(fake.count(), 0);
}
