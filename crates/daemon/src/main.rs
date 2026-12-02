mod platform;

#[cfg(test)]
mod lifecycle_process_test;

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

use daemon::Lifecycle;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Launch,
    Foreground,
    Worker,
    Stop,
}

struct Options {
    mode: Mode,
    state_dir: PathBuf,
    run_for: Option<Duration>,
}

fn main() -> ExitCode {
    let options = match parse_options() {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!(
                "Usage: fleet-daemon [--state-dir PATH] [--foreground | --stop] [--run-for SECONDS]"
            );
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
    let mut run_for = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(None),
            Some("--foreground") if mode == Mode::Launch => mode = Mode::Foreground,
            Some("--stop") if mode == Mode::Launch => mode = Mode::Stop,
            Some("--daemon-worker") if mode == Mode::Launch => mode = Mode::Worker,
            Some("--state-dir") => {
                state_dir = Some(PathBuf::from(next_value(&mut args, "--state-dir")?));
            }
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
    let state_dir = state_dir
        .or_else(|| env::home_dir().map(|home| home.join(".agent-fleet")))
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "provide --state-dir PATH"))?;
    Ok(Some(Options {
        mode,
        state_dir,
        run_for,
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

fn launch(options: &Options) -> io::Result<()> {
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("--daemon-worker")
        .arg("--state-dir")
        .arg(&options.state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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

    trace(
        &mut log,
        format_args!("event=ready state_dir={:?}", options.state_dir),
    )?;
    // A contender can report a duplicate once initialization has succeeded.
    drop(startup);
    if let Err(error) = report(format_args!("event=ready pid={}", std::process::id()))
        && !detached
    {
        return Err(error);
    }

    let shutdown = lifecycle.shutdown_handle();
    let started = Instant::now();
    let reason = loop {
        if platform::shutdown_requested() {
            break "signal";
        }
        if shutdown.is_requested() || stop_requested(&stop_path)? {
            break "requested";
        }
        let pause = if let Some(duration) = options.run_for {
            let remaining = duration.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break "run_for_elapsed";
            }
            remaining.min(SHUTDOWN_POLL_INTERVAL)
        } else {
            SHUTDOWN_POLL_INTERVAL
        };
        thread::sleep(pause);
    };
    trace(&mut log, format_args!("event=shutdown reason={reason}"))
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
