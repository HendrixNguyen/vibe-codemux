//! Bounded, non-interactive auth status checks. Only readiness leaves this module.

use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use core_protocol::{AuthReadiness, ProjectHarness, resolve_executable_with};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{ChildStderr, ChildStdout},
    sync::{OnceCell, Semaphore, oneshot},
    task::JoinSet,
    time::{Instant, timeout_at},
};

#[cfg(windows)]
use crate::auth_launch::{AUTH_SHIM_ARGS, AUTH_SHIM_ENV, quoted_batch_shim};
use crate::auth_launch::{TrustedHelperEnvironment, path_outside_checkout};

pub const AUTH_PROBE_TIMEOUT: Duration = Duration::from_millis(4000);
const MAX_PROBE_OUTPUT_BYTES: usize = 16 * 1024;
const REAP_TIMEOUT: Duration = Duration::from_millis(100);
// Share the cap across project selection and refresh, including expired OS calls.
static PROBE_WORKERS: Semaphore = Semaphore::const_new(16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AuthProbeUpdate {
    pub(crate) available: bool,
    pub(crate) auth_readiness: AuthReadiness,
    pub(crate) supports_in_app_login: bool,
}

pub(crate) type AuthUpdates = BTreeMap<String, AuthProbeUpdate>;
type SharedHelperEnv = Arc<OnceCell<Option<Arc<TrustedHelperEnvironment>>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoginSpec {
    pub(crate) binary: &'static str,
    pub(crate) args: &'static [&'static str],
}

pub(crate) fn login_spec(harness_id: &str) -> Option<LoginSpec> {
    let (binary, args): (_, &[_]) = match harness_id {
        "codex" => ("codex", &["login"]),
        "claude-code" => ("claude", &["auth", "login"]),
        "gemini-cli" => ("agy", &["login", "--no-browser"]),
        "opencode" => ("opencode", &["auth", "login"]),
        "kilo-code" => ("kilo", &["auth", "login"]),
        _ => return None,
    };
    Some(LoginSpec { binary, args })
}

struct ProbeSpec {
    args: &'static [&'static str],
    kind: ProbeKind,
}

enum ProbeKind {
    CodexLoginStatus,
    ClaudeAuthStatus,
    AuthList,
    AgyLoginStatus,
}

fn probe_spec(harness_id: &str) -> Option<ProbeSpec> {
    let (args, kind): (&[_], _) = match harness_id {
        "codex" => (&["login", "status"], ProbeKind::CodexLoginStatus),
        "claude-code" => (&["auth", "status"], ProbeKind::ClaudeAuthStatus),
        "gemini-cli" => (&["login", "--status"], ProbeKind::AgyLoginStatus),
        "opencode" | "kilo-code" => (&["auth", "list"], ProbeKind::AuthList),
        _ => return None,
    };
    Some(ProbeSpec { args, kind })
}

fn strip_ansi(input: &str) -> Option<String> {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            output.push(ch);
            continue;
        }
        match chars.next()? {
            '[' => {
                // CSI parameters and intermediates must precede the final byte.
                let end = chars
                    .by_ref()
                    .skip_while(|ch| ('0'..='?').contains(ch))
                    .find(|ch| !(' '..='/').contains(ch))?;
                if !('@'..='~').contains(&end) {
                    return None;
                }
            }
            kind @ (']' | 'P' | 'X' | '^' | '_') => {
                consume_terminal_string(&mut chars, kind == ']')?;
            }
            _ => return None,
        }
    }
    Some(output)
}

fn consume_terminal_string(chars: &mut std::str::Chars<'_>, allow_bel: bool) -> Option<()> {
    loop {
        match chars.next()? {
            '\x07' if allow_bel => return Some(()),
            '\x1b' => return (chars.next()? == '\\').then_some(()),
            ch if ch.is_control() => return None,
            _ => {}
        }
    }
}

pub(crate) fn classify_probe_output(
    harness_id: &str,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> AuthReadiness {
    use AuthReadiness::{NotSignedIn, Ready, Unknown};

    let Some(spec) = probe_spec(harness_id) else {
        return Unknown;
    };
    let (Some(raw_stdout), Some(raw_stderr)) = (strip_ansi(stdout), strip_ansi(stderr)) else {
        return Unknown;
    };
    let stdout = raw_stdout.trim();
    let stderr = raw_stderr.trim();
    let normalized = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    let contains_any = |phrases: &[&str]| phrases.iter().any(|phrase| normalized.contains(phrase));
    if contains_any(&[
        "unknown command",
        "unknown option",
        "unknown argument",
        "unrecognized",
        "usage:",
    ]) {
        return Unknown;
    }

    if matches!(spec.kind, ProbeKind::ClaudeAuthStatus) && stdout.starts_with('{') {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ClaudeStatus {
            logged_in: bool,
        }
        return match serde_json::from_str::<ClaudeStatus>(stdout) {
            Ok(status) if status.logged_in => Ready,
            Ok(_) => NotSignedIn,
            Err(_) => Unknown,
        };
    }
    if matches!(spec.kind, ProbeKind::AuthList) {
        return classify_auth_list(exit_code, &raw_stdout, &raw_stderr);
    }
    if matches!(spec.kind, ProbeKind::AgyLoginStatus) && exit_code.is_none() {
        return Unknown;
    }
    if SIGNED_OUT_PHRASES.iter().any(|&phrase| {
        normalized.match_indices(phrase).any(|(start, matched)| {
            let starts_at_boundary = !matches!(spec.kind, ProbeKind::AgyLoginStatus)
                || normalized[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
            starts_at_boundary && phrase_boundary(&normalized[start + matched.len()..])
        })
    }) {
        return NotSignedIn;
    }
    if matches!(spec.kind, ProbeKind::ClaudeAuthStatus) && stdout.is_empty() && stderr.is_empty() {
        return Unknown;
    }
    if exit_code == Some(0) { Ready } else { Unknown }
}

const SIGNED_OUT_PHRASES: &[&str] = &[
    "not logged in",
    "not signed in",
    "not authenticated",
    "logged out",
    "login required",
    "no active session",
];

fn phrase_boundary(rest: &str) -> bool {
    rest.chars().next().is_none_or(|ch| {
        ch.is_whitespace() || matches!(ch, '.' | ',' | ':' | '!' | ';' | '-' | '(')
    })
}

fn starts_with_phrase(line: &str, phrase: &str) -> bool {
    line.strip_prefix(phrase).is_some_and(phrase_boundary)
}

const AUTH_LIST_DECORATIONS: &[char] = &['┌', '└', '—', '●', '•', '│', '|', '▲', '■', '⚠', '✖'];

fn auth_list_diagnostic(line: &str) -> bool {
    let message = line
        .trim_start_matches(|ch: char| ch.is_whitespace() || AUTH_LIST_DECORATIONS.contains(&ch));
    let prefix = message
        .trim_start_matches(|ch: char| ch.is_ascii_punctuation())
        .split(|ch: char| !ch.is_ascii_alphabetic())
        .next();
    matches!(
        prefix,
        Some("warn" | "warning" | "error" | "failed" | "skipping" | "ignored")
    )
}

/// Recognize OpenCode v2's space-aligned credential status column.
fn opencode_v2_stored_row(line: &str) -> bool {
    if line.contains(char::is_control) {
        return false;
    }
    let line = line.trim();
    if !line.starts_with(char::is_alphanumeric) {
        return false;
    }
    let Some((left, right)) = line.rsplit_once("  ") else {
        return false;
    };
    let left = left.trim();
    right.trim().eq_ignore_ascii_case("stored")
        && !left.is_empty()
        && !left.contains(|ch| matches!(ch, ':' | '.' | '!' | '?' | '\u{2500}'..='\u{257F}'))
}

#[derive(Default)]
struct AuthListEvidence {
    stored: bool,
    empty_store: bool,
    environment: bool,
    empty_environment: bool,
    signed_out: bool,
    diagnostic: bool,
}

impl AuthListEvidence {
    fn observe_line(&mut self, raw_line: &str) {
        let line = raw_line.trim().to_ascii_lowercase();
        if auth_list_diagnostic(&line) {
            self.diagnostic = true;
            return;
        }
        let summary = line
            .strip_prefix(['└', '—'])
            .filter(|body| body.starts_with(char::is_whitespace))
            .unwrap_or(&line)
            .trim_start();
        if let Some(count) = list_count(summary, "credential") {
            self.stored |= count > 0;
            self.empty_store |= count == 0;
        } else if let Some(count) = list_count(summary, "environment variable") {
            self.environment |= count > 0;
            self.empty_environment |= count == 0;
        } else if SIGNED_OUT_PHRASES
            .iter()
            .chain(&[
                "no credentials",
                "no auth",
                "no providers",
                "none configured",
            ])
            .any(|phrase| starts_with_phrase(summary, phrase))
        {
            self.signed_out = true;
        } else if opencode_v2_stored_row(raw_line) {
            self.stored = true;
        }
    }

    fn resolve(self, exit_code: Option<i32>, empty_output: bool) -> AuthReadiness {
        use AuthReadiness::{NotSignedIn, Ready, Unknown};

        let positive = self.stored || self.environment;
        if self.diagnostic
            || (self.empty_store && self.stored)
            || (self.empty_environment && self.environment)
            || (self.signed_out && positive)
        {
            Unknown
        } else if exit_code == Some(0) && positive {
            Ready
        } else if self.empty_store || self.signed_out || (exit_code == Some(0) && empty_output) {
            NotSignedIn
        } else {
            Unknown
        }
    }
}

fn classify_auth_list(exit_code: Option<i32>, stdout: &str, stderr: &str) -> AuthReadiness {
    let mut evidence = AuthListEvidence::default();
    for line in stdout.lines().chain(stderr.lines()) {
        evidence.observe_line(line);
    }
    evidence.resolve(
        exit_code,
        stdout.trim().is_empty() && stderr.trim().is_empty(),
    )
}

fn list_count(line: &str, label: &str) -> Option<usize> {
    let (digits, unit) = line.split_once(char::is_whitespace)?;
    let unit = unit.trim_start();
    if !digits.bytes().all(|byte| byte.is_ascii_digit())
        || (unit != label && unit.strip_suffix('s') != Some(label))
    {
        return None;
    }
    digits.parse().ok()
}

async fn read_probe_output(pipe: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(MAX_PROBE_OUTPUT_BYTES as u64)
        .read_to_end(&mut bytes)
        .await?;
    // A truncated response cannot establish readiness.
    if bytes.len() == MAX_PROBE_OUTPUT_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

#[cfg(test)]
type ProbeHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
type ResolveHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct AuthProbe {
    #[cfg(test)]
    pub(crate) before_resolve: Option<ResolveHook>,
    #[cfg(test)]
    pub(crate) after_launch: Option<ProbeHook>,
    #[cfg(test)]
    pub(crate) allow_fixture_paths: bool,
    #[cfg(test)]
    pub(crate) timeout: Option<Duration>,
}

#[derive(Clone, Debug)]
pub(crate) struct TrustedExecutable {
    pub(crate) path: PathBuf,
    pub(crate) trusted: bool,
}

/// Resolve a configured binary and validate the allowlisted name, absolute PATH
/// entry, checkout boundary (including symlinks), and supported Windows extension.
pub(crate) fn resolve_trusted_executable(
    expected_binary: Option<&str>,
    configured_binary: &str,
    checkout: &Path,
    #[cfg(test)] allow_fixture_paths: bool,
) -> Option<TrustedExecutable> {
    let path = env::var_os("PATH");
    let pathext = env::var_os("PATHEXT");
    let executable = resolve_executable_with(
        configured_binary,
        checkout,
        path.as_deref(),
        pathext.as_deref(),
    )?;
    let trusted = expected_binary.is_some_and(|expected| {
        #[cfg(test)]
        if allow_fixture_paths {
            return true;
        }
        configured_binary == expected
            && path
                .as_deref()
                .into_iter()
                .flat_map(env::split_paths)
                .any(|dir| {
                    dir.is_absolute()
                        && std::path::absolute(dir).ok().as_deref() == executable.parent()
                })
            && checkout
                .canonicalize()
                .is_ok_and(|root| outside_checkout(&executable, &root))
    });
    Some(TrustedExecutable {
        path: executable,
        trusted,
    })
}

impl AuthProbe {
    pub(crate) fn timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.timeout {
            return timeout;
        }
        AUTH_PROBE_TIMEOUT
    }

    pub(crate) async fn project(
        &self,
        harnesses: &BTreeMap<String, ProjectHarness>,
        workspace: &Path,
        target: Option<&str>,
    ) -> AuthUpdates {
        let deadline = Instant::now() + self.timeout();
        let helpers = SharedHelperEnv::default();
        let mut updates = AuthUpdates::new();
        let mut probes = JoinSet::new();
        for (id, harness) in harnesses
            .iter()
            .filter(|(id, _)| target.is_none_or(|target| target == *id))
        {
            let id = id.clone();
            let binary = harness.binary.clone();
            let workspace = workspace.to_owned();
            let runner = self.clone();
            let shared_helpers = Arc::clone(&helpers);
            updates.insert(
                id.clone(),
                AuthProbeUpdate {
                    available: harness.available,
                    auth_readiness: AuthReadiness::Unknown,
                    supports_in_app_login: false,
                },
            );
            probes.spawn(async move {
                let resolver = runner.clone();
                let lookup_id = id.clone();
                let checkout = workspace.clone();
                let resolved = blocking_before(deadline, move || {
                    resolver.resolve(&lookup_id, &binary, &checkout)
                })
                .await?;
                let available = resolved.is_some();
                let trusted = resolved.as_ref().is_some_and(|r| r.trusted);
                let auth_readiness = match resolved {
                    Some(TrustedExecutable {
                        path,
                        trusted: true,
                    }) => {
                        runner
                            .probe_until(&id, path, workspace, deadline, shared_helpers)
                            .await
                    }
                    Some(_) => AuthReadiness::Unknown,
                    None => AuthReadiness::NotInstalled,
                };
                let supports_in_app_login = trusted && login_spec(&id).is_some();
                Some((
                    id,
                    AuthProbeUpdate {
                        available,
                        auth_readiness,
                        supports_in_app_login,
                    },
                ))
            });
        }
        while let Some(result) = probes.join_next().await {
            if let Ok(Some((id, update))) = result {
                updates.insert(id, update);
            }
        }
        updates
    }

    fn resolve(&self, id: &str, binary: &str, checkout: &Path) -> Option<TrustedExecutable> {
        #[cfg(test)]
        if let Some(hook) = &self.before_resolve {
            hook(id);
        }
        resolve_trusted_executable(
            login_spec(id).map(|spec| spec.binary),
            binary,
            checkout,
            #[cfg(test)]
            self.allow_fixture_paths,
        )
    }

    async fn probe_until(
        &self,
        harness_id: &str,
        executable: PathBuf,
        workspace: PathBuf,
        deadline: Instant,
        shared_helpers: SharedHelperEnv,
    ) -> AuthReadiness {
        let Some(spec) = probe_spec(harness_id) else {
            return AuthReadiness::Unknown;
        };
        let helpers = shared_helpers
            .get_or_init(|| async {
                blocking_before(deadline, move || {
                    workspace
                        .canonicalize()
                        .ok()
                        .and_then(|root| TrustedHelperEnvironment::new(&root).ok())
                        .map(Arc::new)
                })
                .await
                .flatten()
            })
            .await
            .clone();
        let Some(helpers) = helpers else {
            return AuthReadiness::Unknown;
        };
        #[cfg(test)]
        let after_launch = self.after_launch.clone();
        let Some(Ok(mut launched)) = blocking_before(deadline, move || {
            let launched = launch_probe(executable, helpers, spec.args);
            #[cfg(test)]
            if let Some(hook) = after_launch {
                hook();
            }
            launched
        })
        .await
        else {
            return AuthReadiness::Unknown;
        };

        let result = timeout_at(deadline, async {
            let child = launched.child.as_mut().expect("probe is running");
            let stdout = ChildStdout::from_std(child.stdout.take().expect("stdout is piped"))?;
            let stderr = ChildStderr::from_std(child.stderr.take().expect("stderr is piped"))?;
            // Keep the Unix group leader unreaped while descendants can hold the pipes open.
            let (stdout, stderr) =
                tokio::try_join!(read_probe_output(stdout), read_probe_output(stderr))?;
            Ok::<_, io::Error>((launched.wait().await?, stdout, stderr))
        })
        .await;
        match result {
            Ok(Ok((status, stdout, stderr))) => classify_probe_output(
                harness_id,
                status.code(),
                &String::from_utf8_lossy(&stdout),
                &String::from_utf8_lossy(&stderr),
            ),
            _ => {
                if launched.child.is_some() {
                    launched.tree.terminate().await;
                    let _ = tokio::time::timeout(REAP_TIMEOUT, launched.wait()).await;
                }
                AuthReadiness::Unknown
            }
        }
    }

    /// Populate one project snapshot on the blocking loader.
    pub(crate) fn populate(
        &self,
        harnesses: &mut BTreeMap<String, ProjectHarness>,
        workspace: &Path,
    ) {
        if harnesses.is_empty() {
            return;
        }
        let probe = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let updates = runtime.block_on(self.project(harnesses, workspace, None));
            runtime.shutdown_background();
            Some(updates)
        };
        let updates = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| scope.spawn(probe).join().ok().flatten())
        } else {
            probe()
        };
        if let Some(updates) = updates {
            apply_auth_updates(harnesses, updates);
        }
    }
}

fn outside_checkout(executable: &Path, canonical_checkout: &Path) -> bool {
    #[cfg(windows)]
    if !executable
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["exe", "cmd", "bat"]
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
    {
        return false;
    }
    path_outside_checkout(executable, canonical_checkout)
}

async fn blocking_before<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = timeout_at(deadline, PROBE_WORKERS.acquire())
        .await
        .ok()?
        .ok()?;
    let (result, receive) = oneshot::channel();
    // Detach from Tokio's shutdown path. A blocked OS call retains its slot until it returns.
    std::thread::Builder::new()
        .name("auth-probe-os".into())
        .spawn(move || {
            let _permit = permit;
            if result.is_closed() || Instant::now() >= deadline {
                return;
            }
            let value = work();
            // Late or undeliverable launch results drop their process guard on this worker.
            if Instant::now() < deadline {
                let _ = result.send(value);
            }
        })
        .ok()?;
    timeout_at(deadline, receive).await.ok()?.ok()
}

pub(crate) struct LaunchedProbe {
    pub(crate) tree: process_tree::ProbeTree,
    pub(crate) child: Option<Child>,
}

impl LaunchedProbe {
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        use rustix::{
            io::Errno,
            process::{Pid, WaitId, WaitIdOptions, waitid},
        };

        let child = self.child.as_mut().expect("probe is running");
        #[cfg(unix)]
        let pid = Pid::from_child(child);
        loop {
            #[cfg(unix)]
            let exited = match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                // Kill the group before reaping its leader so its ID cannot be reused.
                Ok(Some(_)) => {
                    self.tree.kill();
                    true
                }
                Ok(None) => false,
                Err(Errno::CHILD) => {
                    self.tree.finish();
                    self.child = None;
                    return Err(Errno::CHILD.into());
                }
                Err(error) => return Err(error.into()),
            };
            #[cfg(windows)]
            let exited = true;
            if exited && let Some(status) = child.try_wait()? {
                self.tree.finish();
                self.child = None;
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for LaunchedProbe {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            self.tree.kill();
            let _ = child.kill();
            if matches!(child.try_wait(), Ok(None)) {
                // Late launch results can outlive the async runtime that requested them.
                let _ = std::thread::Builder::new()
                    .name("auth-probe-reaper".into())
                    .spawn(move || child.wait());
            }
        }
    }
}

fn launch_probe(
    executable: PathBuf,
    helpers: Arc<TrustedHelperEnvironment>,
    args: &[&str],
) -> io::Result<LaunchedProbe> {
    // Keep implicit working-directory lookups beside the trusted vendor CLI.
    let cwd = executable.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut command = Command::new(&executable);
    #[cfg(windows)]
    if let Some(shim) = quoted_batch_shim(&executable) {
        command = Command::new(&helpers.shell);
        command.args(AUTH_SHIM_ARGS).env(AUTH_SHIM_ENV, shim);
    }
    command
        .args(args)
        .current_dir(cwd)
        .envs(helpers.vars())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs([
            ("CI", "1"),
            ("NO_COLOR", "1"),
            ("TERM", "dumb"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ]);
    spawn_contained(&mut command)
}

/// Spawns `command` inside an isolated OS process-tree container (Unix process
/// group or Windows kill-on-close Job Object).
pub(crate) fn spawn_contained(command: &mut Command) -> io::Result<LaunchedProbe> {
    let spawned = process_tree::spawn(command);
    #[cfg(all(test, unix))]
    let spawned = {
        // A concurrent fork can briefly inherit the fixture's writable descriptor.
        let mut spawned = spawned;
        for _ in 0..10 {
            if !matches!(&spawned, Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            spawned = process_tree::spawn(command);
        }
        spawned
    };
    let (child, tree) = spawned?;
    Ok(LaunchedProbe {
        tree,
        child: Some(child),
    })
}

pub(crate) fn apply_auth_updates(
    harnesses: &mut BTreeMap<String, ProjectHarness>,
    updates: AuthUpdates,
) {
    for (id, update) in updates {
        if let Some(harness) = harnesses.get_mut(&id) {
            harness.available = update.available;
            harness.auth_readiness = update.auth_readiness;
            harness.supports_in_app_login = update.supports_in_app_login;
        }
    }
}

#[cfg(unix)]
pub(crate) mod process_tree {
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::os::unix::process::CommandExt;

    use super::*;

    const TERMINATION_GRACE: Duration = Duration::from_millis(25);

    pub(crate) struct ProbeTree(Option<Pid>);

    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, ProbeTree)> {
        let child = command.process_group(0).spawn()?;
        let pid = child.id() as i32;
        Ok((child, ProbeTree(Pid::from_raw(pid))))
    }

    impl ProbeTree {
        pub(crate) fn finish(&mut self) {
            self.0 = None;
        }

        pub(crate) async fn terminate(&mut self) {
            if let Some(group) = self.0
                && kill_process_group(group, Signal::TERM).is_ok()
            {
                tokio::time::sleep(TERMINATION_GRACE).await;
            }
            self.kill();
        }

        pub(crate) fn kill(&mut self) {
            if let Some(group) = self.0.take() {
                let _ = kill_process_group(group, Signal::KILL);
            }
        }
    }

    impl Drop for ProbeTree {
        fn drop(&mut self) {
            self.kill();
        }
    }
}

#[cfg(windows)]
pub(crate) use process_tree::{contain_suspended, create_kill_on_close_job, resume_initial_thread};

#[cfg(windows)]
pub(crate) mod process_tree {
    use std::os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::CommandExt,
    };
    use std::{mem::size_of, ptr};
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };

    use super::*;

    pub(crate) struct ProbeTree(Option<OwnedHandle>);

    pub(crate) fn contain_suspended(
        job: &OwnedHandle,
        process: RawHandle,
        pid: u32,
    ) -> io::Result<()> {
        // SAFETY: both handles are live and owned for the duration of the call.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        initial_thread(pid).and_then(|thread| resume_initial_thread(&thread))
    }

    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, ProbeTree)> {
        let job = create_kill_on_close_job()?;
        // Suspend the first thread so a shim cannot spawn a descendant before assignment.
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        let result = contain_suspended(&job, child.as_raw_handle(), child.id());
        if let Err(error) = result {
            drop(job);
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((child, ProbeTree(Some(job))))
    }

    pub(crate) fn create_kill_on_close_job() -> io::Result<OwnedHandle> {
        // SAFETY: null arguments create an unnamed, non-inheritable job.
        let job = owned_handle(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits points to a correctly sized extended-limit structure.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn initial_thread(pid: u32) -> io::Result<OwnedHandle> {
        // SAFETY: this flag requests a thread snapshot and ignores the PID argument.
        let snapshot = owned_handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
        let size = size_of::<THREADENTRY32>() as u32;
        let mut entry = THREADENTRY32 {
            dwSize: size,
            ..Default::default()
        };
        // SAFETY: snapshot is live and entry has the required size.
        let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: open the suspended child's initial thread with resume access only.
                return owned_handle(unsafe {
                    OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID)
                });
            }
            entry.dwSize = size;
            // SAFETY: snapshot remains live and entry has been reset to its required size.
            found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "suspended process thread not found",
        ))
    }

    pub(crate) fn resume_initial_thread(thread: &OwnedHandle) -> io::Result<()> {
        // SAFETY: the live thread handle has THREAD_SUSPEND_RESUME access.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the caller received a new, valid Win32 handle that it owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    impl ProbeTree {
        pub(crate) fn finish(&mut self) {
            self.kill();
        }

        pub(crate) fn kill(&mut self) {
            drop(self.0.take());
        }

        pub(crate) fn terminate(&mut self) -> std::future::Ready<()> {
            self.finish();
            std::future::ready(())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
