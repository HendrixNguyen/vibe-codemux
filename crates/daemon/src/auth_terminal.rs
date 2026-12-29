//! Ephemeral login sessions with an in-memory viewport and no ticket state.

use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
    time::Duration,
};

use core_protocol::{ControlReply, ProjectHarness, PtyExitOutcome, RequestError};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

use crate::{
    auth_launch::{TrustedHelperEnvironment, path_outside_checkout},
    auth_probe::{login_spec, resolve_trusted_executable},
    local_ipc::viewport::{ViewportInput, ViewportRegistry},
    pty::{PtyCommand, PtyExitEvent, PtySession, PtySize, PtySpawnOptions},
};

#[cfg(windows)]
use crate::auth_launch::{AUTH_SHIM_ARGS, AUTH_SHIM_ENV, quoted_batch_shim};

pub const DEFAULT_AUTH_PTY_ROWS: u16 = 24;
pub const DEFAULT_AUTH_PTY_COLS: u16 = 80;
pub const MAX_AUTH_INPUT_BYTES: usize = 4_096;
const MAX_AUTH_CELLS: u32 = 16_384;
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct AuthTerminalSession {
    session_id: String,
    harness_id: String,
    pty: Option<PtySession>,
    registry: ViewportRegistry,
    viewport: ViewportInput,
    exits: mpsc::UnboundedReceiver<PtyExitEvent>,
    temp_dir: tempfile::TempDir,
}

pub(crate) struct AuthTerminalOutcome {
    pub(crate) session_id: String,
    pub(crate) harness_id: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) cleaned_up: bool,
}

pub(crate) struct AuthLaunchPlan {
    pub(crate) harness_id: String,
    pub(crate) executable: PathBuf,
    pub(crate) args: &'static [&'static str],
}

pub(crate) fn valid_auth_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

pub(crate) fn resolve_login_launch(
    harness_id: &str,
    harnesses: &BTreeMap<String, ProjectHarness>,
    checkout: &Path,
    #[cfg(test)] allow_fixture_paths: bool,
) -> Result<AuthLaunchPlan, RequestError> {
    let harness = harnesses
        .get(harness_id)
        .filter(|_| valid_auth_id(harness_id))
        .ok_or(RequestError::InvalidRequest)?;
    let spec = login_spec(harness_id).ok_or(RequestError::UnsupportedRequest)?;
    let resolved = resolve_trusted_executable(
        Some(spec.binary),
        &harness.binary,
        checkout,
        #[cfg(test)]
        allow_fixture_paths,
    )
    .ok_or(RequestError::HarnessUnavailable)?;
    if !resolved.trusted {
        return Err(RequestError::UnsupportedRequest);
    }
    Ok(AuthLaunchPlan {
        harness_id: harness_id.into(),
        executable: resolved.path,
        args: spec.args,
    })
}

pub(crate) enum AuthCommand {
    Input {
        raw_bytes: Vec<u8>,
        reply: oneshot::Sender<ControlReply>,
    },
    Resize {
        rows: u16,
        cols: u16,
        reply: oneshot::Sender<ControlReply>,
    },
}

impl AuthCommand {
    pub(crate) fn is_valid(&self) -> bool {
        match self {
            Self::Input { raw_bytes, .. } => (1..=MAX_AUTH_INPUT_BYTES).contains(&raw_bytes.len()),
            Self::Resize { rows, cols, .. } => {
                *rows > 0 && *cols > 0 && u32::from(*rows) * u32::from(*cols) <= MAX_AUTH_CELLS
            }
        }
    }

    pub(crate) fn reject(self, code: RequestError) {
        let reply = match self {
            Self::Input { reply, .. } | Self::Resize { reply, .. } => reply,
        };
        let _ = reply.send(ControlReply::Error { code });
    }

    async fn apply(self, pty: &PtySession, viewport: &ViewportInput) {
        if !self.is_valid() {
            self.reject(RequestError::InvalidRequest);
            return;
        }
        let (reply, ok) = match self {
            Self::Input { raw_bytes, reply } => (
                reply,
                matches!(
                    timeout(IO_TIMEOUT, pty.write_all(&raw_bytes)).await,
                    Ok(Ok(()))
                ),
            ),
            Self::Resize { rows, cols, reply } => (
                reply,
                matches!(
                    timeout(IO_TIMEOUT, pty.resize_to(rows, cols)).await,
                    Ok(Ok(()))
                ) && viewport.resize(rows, cols).is_ok(),
            ),
        };
        let _ = reply.send(if ok {
            ControlReply::Ok { ticket_id: None }
        } else {
            ControlReply::Error {
                code: RequestError::SessionIo,
            }
        });
    }
}

impl AuthTerminalSession {
    pub(crate) fn spawn(
        session_id: String,
        plan: AuthLaunchPlan,
        registry: ViewportRegistry,
        checkout: &Path,
    ) -> io::Result<Self> {
        let checkout = checkout.canonicalize()?;
        let temp_dir = isolated_cwd(&checkout)?;
        let command = login_command(&plan, temp_dir.path(), &checkout)?;
        let size = PtySize {
            rows: DEFAULT_AUTH_PTY_ROWS,
            cols: DEFAULT_AUTH_PTY_COLS,
            pixel_width: 0,
            pixel_height: 0,
        };
        let viewport = registry.register(&session_id, size.rows, size.cols)?;
        let (exit_tx, exits) = mpsc::unbounded_channel();
        let pty = match PtySession::spawn_with_options(
            &session_id,
            command,
            size,
            exit_tx,
            PtySpawnOptions {
                set_fleet_ticket_env: false,
                kill_process_tree: true,
            },
        ) {
            Ok(pty) => pty,
            Err(error) => {
                let _ = registry.retire(&session_id, &viewport);
                return Err(error);
            }
        };
        Ok(Self {
            session_id,
            harness_id: plan.harness_id,
            pty: Some(pty),
            registry,
            viewport,
            exits,
            temp_dir,
        })
    }

    pub(crate) async fn run(
        mut self,
        mut commands: mpsc::Receiver<AuthCommand>,
        mut stop: watch::Receiver<bool>,
    ) -> AuthTerminalOutcome {
        let pty = self.pty.as_ref().expect("auth PTY is running");
        let mut buf = [0; 4096];
        let exit = loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break None,
                exit = self.exits.recv() => {
                    let _ = timeout(Duration::from_millis(100), async {
                        while let Ok(n @ 1..) = pty.read(&mut buf).await {
                            if self.viewport.feed(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }).await;
                    break exit;
                }
                command = commands.recv() => {
                    let Some(command) = command else { break None };
                    command.apply(pty, &self.viewport).await;
                }
                read = pty.read(&mut buf) => match read {
                    Ok(n @ 1..) => {
                        if self.viewport.feed(&buf[..n]).is_err() {
                            break None;
                        }
                    }
                    _ => break timeout(Duration::from_millis(500), self.exits.recv())
                        .await.ok().flatten(),
                },
            }
        };

        commands.close();
        while let Ok(command) = commands.try_recv() {
            command.reject(RequestError::NotFound);
        }
        self.finish(exit).await
    }

    pub(crate) async fn cancel(self) -> io::Result<()> {
        if self.finish(None).await.cleaned_up {
            Ok(())
        } else {
            Err(io::Error::other(
                "auth startup cleanup could not be confirmed",
            ))
        }
    }

    async fn finish(mut self, mut exit: Option<PtyExitEvent>) -> AuthTerminalOutcome {
        drop(self.pty.take());
        if exit.is_none() {
            exit = timeout(REAP_TIMEOUT, self.exits.recv())
                .await
                .ok()
                .flatten();
        }
        let retired = matches!(
            self.registry.finish(&self.session_id, &self.viewport).await,
            Ok(true)
        );
        let cwd = self.temp_dir.keep();
        let removed = tokio::task::spawn_blocking(move || {
            crate::worktree::remove_dir_all_with_retry(&cwd).is_ok()
        })
        .await
        .unwrap_or(false);
        let reaped = exit
            .as_ref()
            .is_some_and(|event| !matches!(event.outcome, PtyExitOutcome::WaitFailed { .. }));
        let exit_code = match exit.map(|event| event.outcome) {
            Some(PtyExitOutcome::Exited { code }) => Some(code),
            _ => None,
        };
        AuthTerminalOutcome {
            session_id: self.session_id,
            harness_id: self.harness_id,
            exit_code,
            cleaned_up: reaped && retired && removed,
        }
    }
}

fn isolated_cwd(checkout: &Path) -> io::Result<tempfile::TempDir> {
    let root = env::temp_dir().canonicalize()?;
    if !root.is_dir() || !path_outside_checkout(&root, checkout) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "auth temporary root must be a directory outside the checkout",
        ));
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("fleet-auth-");
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        builder.permissions(Permissions::from_mode(0o700));
    }
    let cwd = builder.tempdir_in(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if cwd.path().metadata()?.permissions().mode() & 0o777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "auth temporary directory requires owner-only access",
            ));
        }
    }
    Ok(cwd)
}

fn login_command(plan: &AuthLaunchPlan, cwd: &Path, checkout: &Path) -> io::Result<PtyCommand> {
    let helpers = TrustedHelperEnvironment::new(checkout)?;
    let mut command = PtyCommand::new(&plan.executable);
    #[cfg(windows)]
    if let Some(shim) = quoted_batch_shim(&plan.executable) {
        command = PtyCommand::new(&helpers.shell);
        command.env(AUTH_SHIM_ENV, shim);
        command.args(AUTH_SHIM_ARGS);
    }
    #[cfg(unix)]
    command.current_dir(cwd);
    #[cfg(windows)]
    command.cwd(cwd);
    for (key, value) in helpers.vars() {
        command.env(key, value);
    }
    command.args(plan.args);
    Ok(command)
}
