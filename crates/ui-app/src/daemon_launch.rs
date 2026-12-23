//! Discovery and recovery for the local daemon on the default control endpoint.

use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use core_protocol::{DEFAULT_CONTROL_ENDPOINT, resolve_executable_with};
use dioxus::core::Task;
use dioxus::prelude::*;
use tokio::sync::oneshot;

mod child_cleanup;
use child_cleanup::LauncherChild;

pub const NO_AUTOSTART_ENV: &str = "FLEET_UI_NO_AUTOSTART";
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
pub const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
const DAEMON_FILENAME: &str = "fleet-daemon";
#[cfg(windows)]
const DAEMON_FILENAME: &str = "fleet-daemon.exe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchPolicy {
    pub local: bool,
    pub automatic: bool,
}

pub fn launch_policy(endpoint: &OsStr, no_autostart: Option<&OsStr>) -> LaunchPolicy {
    let local = endpoint == OsStr::new(DEFAULT_CONTROL_ENDPOINT);
    LaunchPolicy {
        local,
        automatic: local && no_autostart != Some(OsStr::new("1")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonLaunchError {
    MissingBinary,
    SpawnFailed,
    ExitFailed,
    LaunchTimedOut,
    ReconnectTimedOut,
}

impl DaemonLaunchError {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingBinary => "Install fleet-daemon beside fleet-ui or add it to PATH.",
            Self::SpawnFailed => {
                "Could not start fleet-daemon. Check its installation and try again."
            }
            Self::ExitFailed => "fleet-daemon could not finish starting. Try again.",
            Self::LaunchTimedOut => "Starting fleet-daemon timed out. Try again.",
            Self::ReconnectTimedOut => {
                "Could not connect to fleet-daemon after startup. Try again."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DaemonLaunchState {
    #[default]
    Idle,
    Starting,
    WaitingForConnection,
    Failed(DaemonLaunchError),
}

impl DaemonLaunchState {
    pub fn pending(self) -> bool {
        matches!(self, Self::Starting | Self::WaitingForConnection)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchTrigger {
    Automatic,
    Manual,
}

pub type LaunchResult = Result<(), DaemonLaunchError>;

/// Completes when the reaper has retired the launcher it took ownership of.
pub struct LaunchCleanup(Pin<Box<dyn Future<Output = ()> + Send>>);

impl LaunchCleanup {
    pub fn new(wait: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(Box::pin(wait))
    }

    pub async fn wait(self) {
        self.0.await;
    }
}

/// The bounded launch result and any child cleanup still in progress.
pub struct LaunchOutcome {
    pub result: LaunchResult,
    pub cleanup: Option<LaunchCleanup>,
}

impl From<LaunchResult> for LaunchOutcome {
    fn from(result: LaunchResult) -> Self {
        Self {
            result,
            cleanup: None,
        }
    }
}

#[derive(Clone)]
pub struct DaemonLauncher(pub Arc<dyn Fn() -> LaunchOutcome + Send + Sync>);

impl DaemonLauncher {
    pub fn native() -> Self {
        Self(Arc::new(|| match resolve_daemon_binary() {
            Ok(binary) => run_daemon_launcher(&binary, LAUNCH_TIMEOUT),
            Err(error) => Err(error).into(),
        }))
    }
}

#[derive(Clone)]
pub struct DaemonLaunchConfig {
    pub launcher: DaemonLauncher,
    pub no_autostart: Option<OsString>,
    pub reconnect_timeout: Duration,
}

impl DaemonLaunchConfig {
    pub fn native() -> Self {
        Self {
            launcher: DaemonLauncher::native(),
            no_autostart: std::env::var_os(NO_AUTOSTART_ENV),
            reconnect_timeout: RECONNECT_TIMEOUT,
        }
    }
}

pub fn resolve_daemon_binary_with(
    current_exe: Option<&Path>,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
) -> Result<PathBuf, DaemonLaunchError> {
    if let Some(sibling) = current_exe
        .and_then(Path::parent)
        .and_then(|dir| std::path::absolute(dir.join(DAEMON_FILENAME)).ok())
        && usable_sibling(&sibling)
    {
        return Ok(sibling);
    }

    #[cfg(windows)]
    let native_extensions = native_pathext(pathext_env).ok_or(DaemonLaunchError::MissingBinary)?;
    #[cfg(windows)]
    let pathext_env = Some(OsStr::new(&native_extensions));

    resolve_executable_with("fleet-daemon", Path::new("."), path_env, pathext_env)
        .ok_or(DaemonLaunchError::MissingBinary)
}

fn resolve_daemon_binary() -> Result<PathBuf, DaemonLaunchError> {
    resolve_daemon_binary_with(
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
    )
}

fn usable_sibling(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(windows)]
        {
            metadata.is_file()
        }
    })
}

#[cfg(windows)]
fn native_pathext(pathext: Option<&OsStr>) -> Option<String> {
    let pathext = pathext.unwrap_or_default().to_string_lossy();
    let mut extensions = pathext
        .split(';')
        .map(str::trim_ascii)
        .filter(|ext| !ext.is_empty())
        .peekable();
    if extensions.peek().is_none() {
        return Some(".COM;.EXE".into());
    }
    // Batch files can invoke the command interpreter even through Command::new.
    let native = extensions
        .filter(|ext| {
            let ext = ext.strip_prefix('.').unwrap_or(ext);
            ext.eq_ignore_ascii_case("EXE") || ext.eq_ignore_ascii_case("COM")
        })
        .collect::<Vec<_>>()
        .join(";");
    (!native.is_empty()).then_some(native)
}

fn daemon_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    command
}

/// Run the ordinary launcher. Its exit status reports startup, and IPC
/// independently determines whether the UI connected to the expected endpoint.
pub fn run_daemon_launcher(binary: &Path, timeout: Duration) -> LaunchOutcome {
    use DaemonLaunchError::*;

    let child = match LauncherChild::spawn(&mut daemon_command(binary)) {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(MissingBinary).into(),
        Err(_) => return Err(SpawnFailed).into(),
    };
    let (status, cleanup) = child.wait(timeout);
    let result = match status {
        Ok(status) if status.success() => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(LaunchTimedOut),
        _ => Err(ExitFailed),
    };
    LaunchOutcome {
        result,
        cleanup: cleanup.map(|waiter| {
            LaunchCleanup::new(async move {
                let _ = waiter.wait().await;
            })
        }),
    }
}

async fn launch_from_ui(launcher: DaemonLauncher) -> LaunchOutcome {
    let (send, result) = oneshot::channel();
    let worker = thread::Builder::new()
        .name("fleet-ui-daemon-launch".into())
        .spawn(move || {
            let _ = send.send((launcher.0)());
        });
    if worker.is_err() {
        return Err(DaemonLaunchError::SpawnFailed).into();
    }
    result
        .await
        .unwrap_or_else(|_| Err(DaemonLaunchError::ExitFailed).into())
}

async fn reconnect_deadline(timeout: Duration) -> DaemonLaunchError {
    // Dropping the UI task closes this channel and wakes the waiter immediately.
    let (cancel, cancelled) = mpsc::channel::<()>();
    let (send, expired) = oneshot::channel();
    let waiter = thread::Builder::new()
        .name("fleet-ui-daemon-reconnect".into())
        .spawn(move || {
            if cancelled.recv_timeout(timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = send.send(());
            }
        });
    if waiter.is_err() {
        return DaemonLaunchError::SpawnFailed;
    }
    let result = expired.await;
    drop(cancel);
    match result {
        Ok(()) => DaemonLaunchError::ReconnectTimedOut,
        Err(_) => DaemonLaunchError::ExitFailed,
    }
}

#[derive(Clone, Copy)]
pub struct DaemonLaunchController {
    pub state: ReadSignal<DaemonLaunchState>,
    pub launcher_busy: ReadSignal<bool>,
    pub start_manual: EventHandler<()>,
    pub initial_failure: EventHandler<()>,
    pub connected: EventHandler<()>,
    pub disconnected: EventHandler<()>,
}

#[derive(Default)]
struct LaunchOperation {
    state: DaemonLaunchState,
    sequence: u64,
    automatic_consumed: bool,
    connected: bool,
    // These have separate lifetimes when IPC connects before the launcher exits.
    active: Option<u64>,
    launcher: Option<u64>,
    deadline: Option<Task>,
}

impl LaunchOperation {
    fn begin(&mut self, policy: LaunchPolicy, trigger: LaunchTrigger) -> Option<u64> {
        if !policy.local || self.connected {
            return None;
        }
        if trigger == LaunchTrigger::Automatic {
            if !policy.automatic || self.automatic_consumed {
                return None;
            }
            self.automatic_consumed = true;
        }
        if self.active.is_some() || self.launcher.is_some() {
            return None;
        }
        self.automatic_consumed = true;
        self.sequence += 1;
        self.active = Some(self.sequence);
        self.launcher = self.active;
        self.state = DaemonLaunchState::Starting;
        self.active
    }

    /// Handle the launch result and return whether IPC needs a reconnect deadline.
    fn launcher_finished(&mut self, id: u64, result: LaunchResult, cleanup_pending: bool) -> bool {
        if self.launcher != Some(id) {
            return false;
        }
        if !cleanup_pending {
            self.cleanup_finished(id);
        }
        if self.active != Some(id) {
            return false;
        }
        if let Err(error) = result {
            self.fail(error);
            return false;
        }
        self.state = DaemonLaunchState::WaitingForConnection;
        true
    }

    fn cleanup_finished(&mut self, id: u64) {
        if self.launcher == Some(id) {
            self.launcher = None;
        }
    }

    fn fail(&mut self, error: DaemonLaunchError) {
        self.active = None;
        self.deadline = None;
        self.state = DaemonLaunchState::Failed(error);
    }

    fn on_connect(&mut self) {
        self.connected = true;
        self.automatic_consumed = true;
        self.active = None;
        if let Some(deadline) = self.deadline.take() {
            deadline.cancel();
        }
        self.state = DaemonLaunchState::Idle;
    }
}

async fn complete_launch(
    mut operation: Signal<LaunchOperation>,
    id: u64,
    launcher: DaemonLauncher,
    timeout: Duration,
) {
    let LaunchOutcome { result, cleanup } = launch_from_ui(launcher).await;
    let reconnect = operation
        .write()
        .launcher_finished(id, result, cleanup.is_some());
    if let Some(cleanup) = cleanup {
        spawn(async move {
            cleanup.wait().await;
            operation.write().cleanup_finished(id);
        });
    }
    if !reconnect {
        return;
    }
    let deadline = spawn(async move {
        let error = reconnect_deadline(timeout).await;
        let mut current = operation.write();
        if current.active == Some(id) {
            current.fail(error);
        }
    });
    operation.write().deadline = Some(deadline);
}

pub fn use_daemon_launch(
    policy: LaunchPolicy,
    config: DaemonLaunchConfig,
) -> DaemonLaunchController {
    let mut operation = use_signal(LaunchOperation::default);
    let state = use_hook(|| operation.map(|current| &current.state).into());
    let launcher_busy = use_memo(move || operation.read().launcher.is_some());
    let start = use_callback(move |trigger| {
        let id = operation.write().begin(policy, trigger);
        if let Some(id) = id {
            spawn(complete_launch(
                operation,
                id,
                config.launcher.clone(),
                config.reconnect_timeout,
            ));
        }
    });

    DaemonLaunchController {
        state,
        launcher_busy: launcher_busy.into(),
        start_manual: use_callback(move |()| start.call(LaunchTrigger::Manual)),
        initial_failure: use_callback(move |()| start.call(LaunchTrigger::Automatic)),
        connected: use_callback(move |()| operation.write().on_connect()),
        disconnected: use_callback(move |()| operation.write().connected = false),
    }
}
