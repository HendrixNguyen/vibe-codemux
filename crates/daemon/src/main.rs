mod platform;

#[cfg(feature = "ipc-demo")]
mod ipc_demo;

#[cfg(test)]
mod lifecycle_process_test;

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use daemon::diff_watcher::Registration;
use daemon::local_ipc::viewport::{ViewportServer, viewport_endpoint};
use daemon::local_ipc::{DEFAULT_ENDPOINT, IpcServer};
use daemon::ticket_session::{SessionOptions, TicketSession};
use daemon::worktree_recovery::{RecoveredWorktree, discover};
use daemon::{Lifecycle, Shutdown};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Launch,
    Foreground,
    Worker,
    Stop,
    Quarantine,
}

struct Options {
    mode: Mode,
    state_dir: PathBuf,
    ipc_endpoint: OsString,
    run_for: Option<Duration>,
    session: Option<SessionOptions>,
    trusted_repos: Vec<PathBuf>,
    worktree_root: Option<PathBuf>,
    quarantine_ticket: Option<String>,
    #[cfg(feature = "ipc-demo")]
    ipc_demo: bool,
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!(
                "Usage: fleet-daemon [--state-dir PATH] [--ipc-endpoint NAME] [--foreground | --stop] [--run-for SECONDS] [--workspace DIR --ticket ID --harness ID] [--trusted-repo DIR]... [--worktree-root DIR]"
            );
            println!(
                "Maintenance: fleet-daemon [--state-dir PATH] --quarantine-stale-worktree ID --trusted-repo DIR [--worktree-root DIR]"
            );
            #[cfg(feature = "ipc-demo")]
            println!("Demo build: --ipc-demo requires explicit --state-dir and --ipc-endpoint.");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("event=startup_error message={:?}", error.to_string());
            return ExitCode::FAILURE;
        }
    };

    let result = match options.mode {
        Mode::Launch => launch(&options),
        Mode::Foreground | Mode::Worker => serve(&options),
        Mode::Stop => request_stop(&options.state_dir),
        Mode::Quarantine => quarantine_worktree(&options),
    };
    if let Err(error) = result {
        let message = error.to_string();
        if options.mode == Mode::Worker {
            let _ = report(format_args!("event=startup_error message={message:?}"));
        } else {
            eprintln!("event=error message={message:?}");
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn parse_options() -> io::Result<Option<Options>> {
    let mut args = env::args_os().skip(1);
    let mut mode = Mode::Launch;
    let mut state_dir = None;
    let mut ipc_endpoint = None;
    let mut run_for = None;
    let mut workspace = None;
    let mut ticket = None;
    let mut harness = None;
    let mut trusted_repos = Vec::new();
    let mut worktree_root = None;
    let mut quarantine_ticket = None;
    #[cfg(feature = "ipc-demo")]
    let mut ipc_demo = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--foreground") if mode == Mode::Launch => mode = Mode::Foreground,
            Some("--stop") if mode == Mode::Launch => mode = Mode::Stop,
            Some("--quarantine-stale-worktree") if mode == Mode::Launch => {
                mode = Mode::Quarantine;
                quarantine_ticket = Some(next_id(&mut args, "--quarantine-stale-worktree")?);
            }
            Some("--daemon-worker") if mode == Mode::Launch => mode = Mode::Worker,
            Some("--state-dir") => {
                state_dir = Some(PathBuf::from(next_value(&mut args, "--state-dir")?));
            }
            Some("--ipc-endpoint") => {
                ipc_endpoint = Some(next_value(&mut args, "--ipc-endpoint")?);
            }
            Some("--workspace") => {
                workspace = Some(PathBuf::from(next_value(&mut args, "--workspace")?))
            }
            Some("--ticket") => ticket = Some(next_id(&mut args, "--ticket")?),
            Some("--harness") => harness = Some(next_id(&mut args, "--harness")?),
            Some("--trusted-repo") => {
                trusted_repos.push(PathBuf::from(next_value(&mut args, "--trusted-repo")?))
            }
            Some("--worktree-root") => {
                worktree_root = Some(PathBuf::from(next_value(&mut args, "--worktree-root")?))
            }
            #[cfg(feature = "ipc-demo")]
            Some("--ipc-demo") => ipc_demo = true,
            Some("--run-for") => {
                let value = next_value(&mut args, "--run-for")?;
                let seconds =
                    value
                        .to_str()
                        .and_then(|value| value.parse().ok())
                        .ok_or(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "invalid --run-for seconds",
                        ))?;
                run_for = Some(Duration::from_secs(seconds));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unexpected argument {arg:?}; use --help"),
                ));
            }
        }
    }
    if mode == Mode::Stop && run_for.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--stop cannot be combined with --run-for",
        ));
    }
    if mode == Mode::Quarantine
        && (trusted_repos.len() != 1
            || run_for.is_some()
            || workspace.is_some()
            || ticket.is_some()
            || harness.is_some()
            || ipc_endpoint.is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "quarantine requires exactly one trusted repository and no session or IPC options",
        ));
    }
    if (!trusted_repos.is_empty() && mode == Mode::Stop)
        || (worktree_root.is_some() && trusted_repos.is_empty())
        || trusted_repos
            .iter()
            .chain(worktree_root.iter())
            .any(|path| path.as_os_str().is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recovery requires --trusted-repo in run mode; --worktree-root is optional",
        ));
    }
    let session = match (workspace, ticket, harness) {
        (None, None, None) => None,
        (Some(workspace), Some(ticket), Some(harness))
            if mode != Mode::Stop && !workspace.as_os_str().is_empty() =>
        {
            Some(SessionOptions {
                workspace,
                ticket,
                harness,
            })
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session requires --workspace, --ticket and --harness together in run mode",
            ));
        }
    };
    #[cfg(feature = "ipc-demo")]
    if ipc_demo {
        if matches!(mode, Mode::Stop | Mode::Quarantine)
            || session.is_some()
            || state_dir.is_none()
            || ipc_endpoint.is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--ipc-demo requires a run mode without a ticket session, --state-dir and --ipc-endpoint",
            ));
        }
        run_for = Some(
            run_for
                .unwrap_or(Duration::from_secs(20))
                .min(Duration::from_secs(30)),
        );
    }
    let ipc_endpoint = ipc_endpoint.unwrap_or_else(|| DEFAULT_ENDPOINT.into());
    if ipc_endpoint.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty --ipc-endpoint",
        ));
    }
    let state_dir = state_dir
        .or_else(|| env::home_dir().map(|home| home.join(".agent-fleet")))
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "provide --state-dir PATH"))?;
    Ok(Some(Options {
        mode,
        state_dir,
        ipc_endpoint,
        run_for,
        session,
        trusted_repos,
        worktree_root,
        quarantine_ticket,
        #[cfg(feature = "ipc-demo")]
        ipc_demo,
    }))
}

fn next_value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> io::Result<OsString> {
    args.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("missing value for {flag}"),
        )
    })
}

fn next_id(args: &mut impl Iterator<Item = OsString>, flag: &str) -> io::Result<String> {
    next_value(args, flag)?
        .into_string()
        .ok()
        .filter(|value| {
            !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {flag} ID")))
}

fn launch(options: &Options) -> io::Result<()> {
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("--daemon-worker")
        .arg("--state-dir")
        .arg(&options.state_dir)
        .arg("--ipc-endpoint")
        .arg(&options.ipc_endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(feature = "ipc-demo")]
    if options.ipc_demo {
        command.arg("--ipc-demo");
    }
    if let Some(session) = &options.session {
        command
            .arg("--workspace")
            .arg(&session.workspace)
            .arg("--ticket")
            .arg(&session.ticket)
            .arg("--harness")
            .arg(&session.harness);
    }
    for repo in &options.trusted_repos {
        command.arg("--trusted-repo").arg(repo);
    }
    if let Some(root) = &options.worktree_root {
        command.arg("--worktree-root").arg(root);
    }
    if let Some(duration) = options.run_for {
        command.arg("--run-for").arg(duration.as_secs().to_string());
    }
    let (mut child, inherited_job) = platform::spawn_detached(&mut command)
        .map_err(|error| io::Error::other(format!("cannot detach fleet-daemon: {error}")))?;
    match wait_for_startup(&mut child) {
        Ok(line) => {
            if inherited_job && line.starts_with("event=ready ") {
                eprintln!(
                    "event=warning reason=job_breakaway_denied message=\"worker detached from console but may stop if the host terminates its job\""
                );
            }
            report(format_args!("{line}"))
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

fn wait_for_startup(child: &mut Child) -> io::Result<String> {
    // This one reply uses the child's startup stdout. The worker logs to disk
    // from then on and can continue even if the launcher goes away.
    let stdout = child.stdout.take().expect("worker stdout is piped");
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = sender.send(result);
    })?;
    let mut line = receiver.recv_timeout(STARTUP_TIMEOUT).map_err(|error| {
        io::Error::other(format!("waiting for fleet-daemon startup: {error}"))
    })??;

    if !line.ends_with('\n') {
        return Err(io::Error::other(
            "fleet-daemon closed its startup output before reporting readiness",
        ));
    }
    line.truncate(line.trim_end().len());
    if line.starts_with("event=ready ") {
        return Ok(line);
    }
    if line == "event=already_running" && child.wait()?.success() {
        return Ok(line);
    }
    // Reap normal startup failures before returning them to the caller.
    if line.starts_with("event=startup_error ") {
        child.wait()?;
    }
    Err(io::Error::other(format!("fleet-daemon startup: {line}")))
}

fn serve(options: &Options) -> io::Result<()> {
    let detached = options.mode == Mode::Worker;
    let startup = lock_startup(&options.state_dir)?;
    let Some(lifecycle) = Lifecycle::try_acquire(&options.state_dir).map_err(|error| {
        io::Error::other(format!(
            "cannot acquire daemon.lock in {}: {error}",
            options.state_dir.display()
        ))
    })?
    else {
        return report(format_args!("event=already_running"));
    };
    // This worker owns both the startup gate and the lifetime lock. An old
    // request can only refer to an earlier worker and must not stop this one.
    let stop_path = options.state_dir.join("daemon.stop");
    if stop_requested(&stop_path)? {
        fs::remove_file(&stop_path)?;
    }
    platform::install_shutdown_handlers(detached)?;
    let log_path = options.state_dir.join("daemon.log");
    let mut log = File::options()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| {
            io::Error::other(format!("cannot open {}: {error}", log_path.display()))
        })?;

    // Recovery alone never creates ticket state or starts a worker.
    let recovered = recover_known_worktrees(options, &mut log)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let server = runtime
        .block_on(async {
            IpcServer::bind_with_ticket_state(&options.ipc_endpoint, &options.state_dir)
        })
        .map_err(|error| {
            io::Error::other(format!(
                "cannot bind IPC endpoint {:?}: {error}",
                options.ipc_endpoint
            ))
        })?;
    let viewport = runtime
        .block_on(async { ViewportServer::bind(&options.ipc_endpoint) })
        .map_err(|error| {
            io::Error::other(format!(
                "cannot bind viewport endpoint {:?}: {error}",
                viewport_endpoint(&options.ipc_endpoint)
            ))
        })?;
    #[cfg(feature = "ipc-demo")]
    if options.ipc_demo {
        ipc_demo::seed_viewport(&viewport.registry())?;
    }
    // Recovery may inspect many repositories; admission is enabled only when
    // the operator explicitly supplies exactly one trusted checkout.
    let project = match options.trusted_repos.as_slice() {
        [path] => daemon::admission::TrustedProject::new(path).ok(),
        _ => None,
    };
    let projects = daemon::project_state::ProjectState::initialize(
        &options.state_dir,
        project,
        &server.publisher(),
    )?;
    let session = match &options.session {
        Some(config) => {
            let workspace = config.workspace.canonicalize()?;
            let matches: Vec<_> = recovered
                .iter()
                .filter(|record| record.ticket_id == config.ticket && record.worktree == workspace)
                .collect();
            if matches.len() > 1 {
                return Err(io::Error::other("ambiguous recovered worktree identity"));
            }
            let mut session = runtime.block_on(async {
                TicketSession::start(config, viewport.registry(), &options.ipc_endpoint)
            })?;
            if let Some(record) = matches.first() {
                let registration = Registration {
                    ticket_id: record.ticket_id.clone(),
                    primary_repo: record.primary_repo.clone(),
                    worktree: record.worktree.clone(),
                    branch: record.branch.clone(),
                    base_branch: record.base_branch.clone(),
                    managed_hook: None,
                };
                if let Err(error) = runtime.block_on(session.watch(registration, &config.harness)) {
                    let cleanup = runtime.block_on(session.cancel());
                    return match cleanup {
                        Ok(()) => Err(error),
                        Err(cleanup) => Err(io::Error::new(
                            error.kind(),
                            format!("{error}; session cleanup: {cleanup}"),
                        )),
                    };
                }
            }
            server
                .publisher()
                .register_ticket_workspace(&config.ticket, workspace);
            Some(session)
        }
        None => None,
    };
    let ready = (|| {
        trace(
            &mut log,
            format_args!(
                "event=ready state_dir={:?} ipc_endpoint={:?}",
                options.state_dir, options.ipc_endpoint
            ),
        )?;
        // A contender can report a duplicate once initialization has succeeded.
        drop(startup);
        let report = report(format_args!("event=ready pid={}", std::process::id()));
        if detached { Ok(()) } else { report }
    })();
    if let Err(error) = ready {
        if let Some(session) = session
            && let Err(cleanup) = runtime.block_on(session.cancel())
        {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; session cleanup: {cleanup}"),
            ));
        }
        return Err(error);
    }

    let shutdown = lifecycle.shutdown_handle();
    let publisher = server.publisher();
    let registry = viewport.registry();
    let root = options
        .worktree_root
        .clone()
        .unwrap_or_else(|| options.state_dir.join("worktrees"));
    let (requests, commands) = tokio::sync::mpsc::channel(8);
    #[cfg(feature = "ipc-demo")]
    let demo = options.ipc_demo.then(|| server.publisher());
    let result = runtime.block_on(async {
        let shutdown = wait_for_shutdown(&shutdown, &stop_path, options.run_for);
        #[cfg(feature = "ipc-demo")]
        let shutdown = async {
            if let Some(publisher) = demo {
                ipc_demo::run(publisher, shutdown).await
            } else {
                shutdown.await
            }
        };

        let (stop, mut shutdown_stop) = tokio::sync::watch::channel(());
        let mut control_stop = shutdown_stop.clone();
        let mut viewport_stop = shutdown_stop.clone();
        let mut session_stop = shutdown_stop.clone();
        // A listener error also signals shutdown, so its peer cancels and
        // joins all clients before the daemon releases the instance lock.
        let (control_result, viewport_result, session_result, reason) = tokio::join!(
            async {
                let result = server
                    .run_with_requests(
                        async {
                            let _ = control_stop.changed().await;
                        },
                        Some(requests),
                    )
                    .await;
                stop.send_replace(());
                result
            },
            async {
                let result = viewport
                    .run(async {
                        let _ = viewport_stop.changed().await;
                    })
                    .await;
                stop.send_replace(());
                result
            },
            async {
                let result = daemon::session_dispatch::run(
                    session,
                    daemon::session_dispatch::DispatchConfig {
                        projects,
                        worktree_root: root,
                        ipc_endpoint: options.ipc_endpoint.clone(),
                    },
                    registry,
                    commands,
                    publisher,
                    async {
                        let _ = session_stop.changed().await;
                    },
                )
                .await;
                if result.is_err() {
                    stop.send_replace(());
                }
                result
            },
            async {
                tokio::select! {
                    reason = shutdown => {
                        stop.send_replace(());
                        Some(reason)
                    }
                    _ = shutdown_stop.changed() => None,
                }
            },
        );
        control_result?;
        viewport_result?;
        session_result?;
        reason.ok_or_else(|| io::Error::other("IPC ended without a shutdown reason"))?
    });

    // The listener and all client tasks are dropped before the instance lock.
    match result {
        Ok(reason) => trace(&mut log, format_args!("event=shutdown reason={reason}")),
        Err(error) => {
            let _ = trace(
                &mut log,
                format_args!("event=error message={:?}", error.to_string()),
            );
            Err(error)
        }
    }
}

fn recover_known_worktrees(
    options: &Options,
    log: &mut File,
) -> io::Result<Vec<RecoveredWorktree>> {
    let default_root = options.state_dir.join("worktrees");
    let root = options.worktree_root.as_deref().unwrap_or(&default_root);
    let mut recovered = Vec::new();
    let mut supplied = HashSet::new();
    let mut primary_repos = HashSet::new();
    for repo in &options.trusted_repos {
        // An inaccessible path has no canonical identity. Also deduplicate
        // identical inputs so that its diagnostic is emitted once.
        if !supplied.insert(repo) {
            continue;
        }
        let primary = match repo.canonicalize() {
            Ok(primary) if primary_repos.insert(primary.clone()) => primary,
            Ok(_) => continue,
            Err(error) => {
                trace(
                    log,
                    format_args!(
                        "event=worktree_recovery_skipped repo={repo:?} reason={:?}",
                        error.to_string()
                    ),
                )?;
                continue;
            }
        };
        match discover(&primary, root) {
            Ok(report) => {
                for skipped in report.skipped {
                    trace(
                        log,
                        format_args!(
                            "event=worktree_recovery_skipped repo={repo:?} name={:?} kind={:?} reason={:?}",
                            skipped.name, skipped.kind, skipped.reason
                        ),
                    )?;
                }
                for record in report.worktrees {
                    if recovered.contains(&record) {
                        continue;
                    }
                    trace(
                        log,
                        format_args!(
                            "event=worktree_recovered ticket={:?} branch={:?} path={:?}",
                            record.ticket_id, record.branch, record.worktree
                        ),
                    )?;
                    recovered.push(record);
                }
            }
            Err(error) => trace(
                log,
                format_args!(
                    "event=worktree_recovery_skipped repo={repo:?} reason={:?}",
                    error.to_string()
                ),
            )?,
        }
    }
    Ok(recovered)
}

async fn wait_for_shutdown(
    shutdown: &Shutdown,
    stop_path: &Path,
    run_for: Option<Duration>,
) -> io::Result<&'static str> {
    let started = Instant::now();
    loop {
        if platform::shutdown_requested() {
            return Ok("signal");
        }
        if shutdown.is_requested() || stop_requested(stop_path)? {
            return Ok("requested");
        }
        let pause = if let Some(duration) = run_for {
            let remaining = duration.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Ok("run_for_elapsed");
            }
            remaining.min(SHUTDOWN_POLL_INTERVAL)
        } else {
            SHUTDOWN_POLL_INTERVAL
        };
        tokio::time::sleep(pause).await;
    }
}

fn request_stop(state_dir: &Path) -> io::Result<()> {
    // The same gate protects startup from racing with stop requests.
    let _startup = lock_startup(state_dir)?;
    if Lifecycle::try_acquire(state_dir)?.is_some() {
        return report(format_args!("event=not_running"));
    }

    let path = state_dir.join("daemon.stop");
    match File::options().write(true).create_new(true).open(&path) {
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && stop_requested(&path)? => (),
        Err(error) => return Err(error),
    }
    report(format_args!("event=shutdown_requested"))
}

fn quarantine_worktree(options: &Options) -> io::Result<()> {
    let _startup = lock_startup(&options.state_dir)?;
    let _lifecycle = Lifecycle::try_acquire(&options.state_dir)?
        .ok_or_else(|| io::Error::other("stop the daemon before worktree maintenance"))?;
    let default_root = options.state_dir.join("worktrees");
    let root = options.worktree_root.as_deref().unwrap_or(&default_root);
    let ticket = options
        .quarantine_ticket
        .as_deref()
        .expect("quarantine requires a ticket");
    let backup =
        daemon::worktree_recovery::quarantine_stale(&options.trusted_repos[0], root, ticket)?;
    report(format_args!(
        "event=worktree_metadata_quarantined ticket={ticket:?} backup={backup:?}"
    ))
}

fn stop_requested(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} must be a regular shutdown request file", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn lock_startup(state_dir: &Path) -> io::Result<File> {
    let path = state_dir.join("daemon.start.lock");
    let acquire = || {
        fs::create_dir_all(state_dir)?;
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.lock()?;
        Ok(file)
    };
    acquire().map_err(|error: io::Error| {
        io::Error::other(format!("cannot lock {}: {error}", path.display()))
    })
}

fn report(fields: fmt::Arguments<'_>) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{fields}")?;
    output.flush()
}

fn trace(log: &mut File, fields: fmt::Arguments<'_>) -> io::Result<()> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    writeln!(
        log,
        "timestamp_unix_ms={time} level=INFO pid={pid} {fields}"
    )
}
