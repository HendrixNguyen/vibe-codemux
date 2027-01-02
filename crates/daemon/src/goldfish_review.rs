use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use core_protocol::{
    AuthReadiness, CostTier, CreateTicketMode, HarnessProfile, ProjectHarness,
    load_harnesses_with_reader, resolve_executable,
};
use state_engine::{
    GOLDFISH_MAX_PARSE_ATTEMPTS, GoldfishDecision, GoldfishParseError, GoldfishVerdict,
    parse_goldfish_verdict,
};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::time::timeout;

use crate::artifact_writer::{self, ReviewInputs};
use crate::auth_launch::TrustedHelperEnvironment;
#[cfg(windows)]
use crate::auth_launch::{AUTH_SHIM_ARGS, AUTH_SHIM_ENV, quoted_batch_shim};
use crate::auth_probe::{self, LaunchedProbe};
use crate::lead_context::{HarnessCapability, collect_capabilities_from};
use crate::project_state::read_regular_config_file;
use crate::ticket_session::resolve_launch_args;

pub(crate) const GOLDFISH_REVIEW_LABEL: &str = "goldfish-review";
pub(crate) const REVIEW_DEADLINE: Duration = Duration::from_secs(600);
pub(crate) const MAX_REVIEW_OUTPUT_BYTES: usize = 1 << 20;
const TERMINATION_WAIT_BUDGET: Duration = Duration::from_secs(2);

const DENIED_EXACT_KEYS: &[&str] = &[
    "CLAUDE_RESUME",
    "CLAUDE_CONTINUE",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "PWD",
    "OLDPWD",
    "INIT_CWD",
];

const DENIED_SUFFIXES: &[&str] = &["_SESSION_ID", "_THREAD_ID", "_CONVERSATION_ID", "_RESUME"];

#[derive(Debug, Clone)]
pub(crate) struct ReviewRunner {
    pub(crate) deadline: Duration,
    pub(crate) max_output: usize,
    #[cfg(test)]
    pub(crate) injected_env: Vec<(OsString, OsString)>,
}

impl Default for ReviewRunner {
    fn default() -> Self {
        Self {
            deadline: REVIEW_DEADLINE,
            max_output: MAX_REVIEW_OUTPUT_BYTES,
            #[cfg(test)]
            injected_env: Vec::new(),
        }
    }
}

/// Outcome of a validated Goldfish review invocation.
#[derive(Debug, Clone)]
pub(crate) enum ReviewOutcome {
    Approved,
    ChangesRequested {
        verdict: Box<GoldfishVerdict>,
        patch: Vec<u8>,
    },
}

/// Resolved zero-context Goldfish reviewer plan ready to execute after `verify_cmd` passes.
#[derive(Debug, Clone)]
pub(crate) struct ReviewPlan {
    pub(crate) executable: PathBuf,
    pub(crate) profile: HarnessProfile,
    pub(crate) checkout: PathBuf,
    pub(crate) runner: ReviewRunner,
}

impl ReviewPlan {
    /// Resolves a ready headless reviewer harness at admission time.
    pub(crate) fn resolve(
        workspace: &Path,
        worker: &str,
        explicit: Option<&str>,
        probed: Option<&BTreeMap<String, ProjectHarness>>,
    ) -> io::Result<Self> {
        let home = env::home_dir().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "home directory is unavailable")
        })?;
        let profiles = load_harnesses_with_reader(&home, workspace, read_regular_config_file)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let caps = collect_capabilities_from(&profiles, workspace, probed);
        let harness_id = select_reviewer(worker, explicit, &caps)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let profile = profiles
            .get(&harness_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("reviewer harness `{harness_id}` profile not found"),
                )
            })?
            .clone();
        let executable = resolve_executable(&profile.binary, workspace).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("reviewer harness `{harness_id}` executable not found"),
            )
        })?;
        Ok(Self {
            executable,
            profile,
            checkout: workspace.to_path_buf(),
            runner: ReviewRunner::default(),
        })
    }

    /// Runs the isolated Goldfish review and persists `review-attempt-<n>.json`.
    pub(crate) async fn run(
        &self,
        ticket_id: &str,
        attempt: u8,
        artifact_root: Option<&Path>,
        shutdown: &mut (impl Future<Output = ()> + Unpin),
    ) -> Result<ReviewOutcome, String> {
        let Some(root) = artifact_root else {
            return Err("goldfish review failed closed: artifact root is unavailable".into());
        };
        let root_owned = root.to_path_buf();
        let ticket_owned = ticket_id.to_owned();
        let inputs = tokio::task::spawn_blocking(move || {
            artifact_writer::read_review_inputs(&root_owned, &ticket_owned, attempt)
        })
        .await
        .map_err(|error| format!("goldfish review failed closed: {error}"))?
        .map_err(|error| format!("goldfish review failed closed: {error}"))?;

        let canonical_checkout = fs::canonicalize(&self.checkout)
            .map_err(|error| format!("goldfish review failed closed: {error}"))?;
        let helpers = TrustedHelperEnvironment::new(&canonical_checkout)
            .map_err(|error| format!("goldfish review failed closed: {error}"))?;

        let mut last_parse_error: Option<GoldfishParseError> = None;
        for attempt_idx in 0..GOLDFISH_MAX_PARSE_ATTEMPTS {
            let retry = attempt_idx > 0;
            let sandbox = Sandbox::create(&inputs, attempt, &self.checkout)
                .map_err(|error| format!("goldfish review failed closed: {error}"))?;
            let output = self
                .invoke_once(&sandbox, &helpers, attempt, retry, shutdown)
                .await;
            close_sandbox(sandbox);

            let stdout = match output {
                Ok(stdout) => stdout,
                Err(InvokeError::Cancelled) => {
                    return Err("goldfish review cancelled by daemon shutdown".into());
                }
                Err(InvokeError::Failed(msg)) => {
                    return Err(format!("goldfish review failed closed: {msg}"));
                }
            };

            match parse_goldfish_verdict(&stdout) {
                Ok(verdict) => {
                    let canonical = verdict.to_canonical_json();
                    let root_owned = root.to_path_buf();
                    let ticket_owned = ticket_id.to_owned();
                    tokio::task::spawn_blocking(move || {
                        artifact_writer::publish_review_verdict(
                            &root_owned,
                            &ticket_owned,
                            attempt,
                            &canonical,
                        )
                    })
                    .await
                    .map_err(|error| format!("goldfish review failed closed: {error}"))?
                    .map_err(|error| format!("goldfish review failed closed: {error}"))?;

                    return match verdict.verdict {
                        GoldfishDecision::Approve => Ok(ReviewOutcome::Approved),
                        GoldfishDecision::RequestChanges => Ok(ReviewOutcome::ChangesRequested {
                            verdict: Box::new(verdict),
                            patch: inputs.patch,
                        }),
                    };
                }
                Err(parse_err) => {
                    last_parse_error = Some(parse_err);
                }
            }
        }

        let err = last_parse_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown parse failure".into());
        Err(format!("goldfish review failed closed: {err}"))
    }

    async fn invoke_once(
        &self,
        sandbox: &Sandbox,
        helpers: &TrustedHelperEnvironment,
        attempt: u8,
        retry: bool,
        shutdown: &mut (impl Future<Output = ()> + Unpin),
    ) -> Result<String, InvokeError> {
        let prompt = review_prompt(attempt, retry);
        let (_, launch_args) =
            resolve_launch_args(&self.profile, CreateTicketMode::Headless, Some(&prompt))
                .map_err(|error| InvokeError::Failed(error.to_string()))?;

        let mut cmd = Command::new(&self.executable);
        #[cfg(windows)]
        let shim = quoted_batch_shim(&self.executable);
        #[cfg(windows)]
        if shim.is_some() {
            cmd = Command::new(&helpers.shell);
            cmd.args(AUTH_SHIM_ARGS);
        }
        cmd.args(&launch_args)
            .current_dir(sandbox.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(not(test))]
        isolate_env(&mut cmd, env::vars_os());
        #[cfg(test)]
        isolate_env(
            &mut cmd,
            env::vars_os().chain(self.runner.injected_env.iter().cloned()),
        );
        cmd.envs(helpers.vars());
        #[cfg(windows)]
        if let Some(shim) = shim {
            cmd.env(AUTH_SHIM_ENV, shim);
        }

        let mut launched =
            tokio::task::spawn_blocking(move || auth_probe::spawn_contained(&mut cmd))
                .await
                .map_err(|error| InvokeError::Failed(error.to_string()))?
                .map_err(|error| InvokeError::Failed(error.to_string()))?;

        let (stdout, stderr) = take_pipes(&mut launched)?;
        let deadline = self.runner.deadline;
        let max_output = self.runner.max_output;

        let outcome = tokio::select! {
            biased;
            () = &mut *shutdown => Err(InvokeError::Cancelled),
            res = timeout(deadline, async {
                let (out, _err, status) = tokio::try_join!(
                    read_capped(stdout, max_output),
                    read_capped(stderr, max_output),
                    async {
                        launched
                            .wait()
                            .await
                            .map_err(|e| InvokeError::Failed(e.to_string()))
                    },
                )?;
                if !status.success() {
                    return Err(InvokeError::Failed(format!("reviewer exited with {status}")));
                }
                Ok(String::from_utf8_lossy(&out).into_owned())
            }) => match res {
                Ok(inner) => inner,
                Err(_) => Err(InvokeError::Failed(format!(
                    "reviewer timed out after {}s",
                    deadline.as_secs()
                ))),
            },
        };

        if outcome.is_err() {
            launched.tree.terminate().await;
            if launched.child.is_some() {
                let _ = timeout(TERMINATION_WAIT_BUDGET, launched.wait()).await;
            }
        }
        drop(launched);
        outcome
    }
}

enum InvokeError {
    Cancelled,
    Failed(String),
}

fn take_pipes(launched: &mut LaunchedProbe) -> Result<(ChildStdout, ChildStderr), InvokeError> {
    let child = launched
        .child
        .as_mut()
        .ok_or_else(|| InvokeError::Failed("reviewer child missing".into()))?;
    let std_out = child
        .stdout
        .take()
        .ok_or_else(|| InvokeError::Failed("reviewer stdout pipe missing".into()))?;
    let std_err = child
        .stderr
        .take()
        .ok_or_else(|| InvokeError::Failed("reviewer stderr pipe missing".into()))?;
    let stdout = ChildStdout::from_std(std_out).map_err(|e| InvokeError::Failed(e.to_string()))?;
    let stderr = ChildStderr::from_std(std_err).map_err(|e| InvokeError::Failed(e.to_string()))?;
    Ok((stdout, stderr))
}

async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    max_output: usize,
) -> Result<Vec<u8>, InvokeError> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|error| InvokeError::Failed(error.to_string()))?;
        if n == 0 {
            return Ok(buf);
        }
        if buf.len() + n > max_output {
            return Err(InvokeError::Failed(format!(
                "reviewer output exceeds {max_output} byte limit"
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

pub(crate) struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    pub(crate) fn create(inputs: &ReviewInputs, attempt: u8, workspace: &Path) -> io::Result<Self> {
        Self::create_in(None, inputs, attempt, workspace)
    }

    pub(crate) fn create_in(
        base: Option<&Path>,
        inputs: &ReviewInputs,
        attempt: u8,
        workspace: &Path,
    ) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("fleet-goldfish-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = match base {
            Some(parent) => builder.tempdir_in(parent)?,
            None => builder.tempdir()?,
        };
        let canon_dir = fs::canonicalize(dir.path())?;
        let canon_ws = fs::canonicalize(workspace)?;
        if canon_dir.starts_with(&canon_ws) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "goldfish sandbox must be outside the ticket workspace",
            ));
        }
        write_sandbox_file(&dir.path().join("spec.md"), &inputs.spec)?;
        write_sandbox_file(
            &dir.path().join(format!("diff-attempt-{attempt}.patch")),
            &inputs.patch,
        )?;
        Ok(Self { dir })
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }
}

fn write_sandbox_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn close_sandbox(sandbox: Sandbox) {
    let path = sandbox.path().to_path_buf();
    if let Err(error) = sandbox.dir.close() {
        eprintln!(
            "event=goldfish_sandbox_cleanup_failed path={:?} message={:?}",
            path,
            error.to_string()
        );
    }
}

/// Selects a ready headless reviewer harness, preferring a different harness than `worker`.
pub(crate) fn select_reviewer(
    worker: &str,
    explicit: Option<&str>,
    caps: &BTreeMap<String, HarnessCapability>,
) -> Result<String, String> {
    if let Some(id) = explicit {
        return match caps.get(id) {
            Some(cap) if is_ready_reviewer(cap) => Ok(id.to_owned()),
            _ => Err(format!(
                "explicit reviewer harness `{id}` is unavailable or not ready for headless review"
            )),
        };
    }

    let mut candidates: Vec<(&str, &HarnessCapability)> = caps
        .iter()
        .filter(|(_, c)| is_ready_reviewer(c))
        .map(|(id, c)| (id.as_str(), c))
        .collect();
    candidates.sort_by_key(|&(id, c)| {
        (
            id == worker,
            auth_rank(c.auth_readiness),
            cost_rank(c.cost_tier),
            id,
        )
    });

    candidates
        .first()
        .map(|&(id, _)| id.to_owned())
        .ok_or_else(|| "no ready headless reviewer harness available".to_owned())
}

fn is_ready_reviewer(cap: &HarnessCapability) -> bool {
    cap.supports_headless
        && cap.available
        && !matches!(
            cap.auth_readiness,
            AuthReadiness::NotInstalled | AuthReadiness::NotSignedIn
        )
}

fn auth_rank(auth: AuthReadiness) -> u8 {
    match auth {
        AuthReadiness::Ready => 0,
        AuthReadiness::Unknown => 1,
        AuthReadiness::NotSignedIn | AuthReadiness::NotInstalled => 2,
    }
}

fn cost_rank(tier: CostTier) -> u8 {
    match tier {
        CostTier::Low => 0,
        CostTier::Medium => 1,
        CostTier::High => 2,
    }
}

/// Clears `cmd`'s environment and copies only non-denied inherited variables plus isolation defaults.
pub(crate) fn isolate_env(
    cmd: &mut Command,
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
) {
    cmd.env_clear();
    for (k, v) in inherited {
        if !is_denied_env_key(&k) {
            cmd.env(k, v);
        }
    }
    cmd.envs([
        ("CI", "1"),
        ("NO_COLOR", "1"),
        ("TERM", "dumb"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ]);
}

/// Returns `true` if `key` carries worker, session, resume, or git-path context that must be stripped.
pub(crate) fn is_denied_env_key(key: &OsStr) -> bool {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    upper.starts_with("FLEET_")
        || DENIED_EXACT_KEYS.contains(&upper.as_str())
        || DENIED_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// Builds a short, shell-safe prompt instructing the reviewer to read the sandbox files.
pub(crate) fn review_prompt(attempt: u8, retry: bool) -> String {
    if retry {
        format!(
            "Retry: read ./spec.md and ./diff-attempt-{attempt}.patch in the current directory. Reply with ONLY one JSON object having fields verdict APPROVE or REQUEST_CHANGES, summary, and findings."
        )
    } else {
        format!(
            "Review ./spec.md and ./diff-attempt-{attempt}.patch in the current directory. Reply with ONLY one JSON object having fields verdict APPROVE or REQUEST_CHANGES, summary, and findings."
        )
    }
}

#[cfg(test)]
mod tests;
