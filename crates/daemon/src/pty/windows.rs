//! Windows ConPTY uses synchronous pipes. Keep their I/O and pseudo-console
//! lifetime off of Tokio's executor, with bounded queues for terminal data.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as thread_channel};
use std::thread;
use std::time::Duration;

use portable_pty::{Child, MasterPty, PtyPair, SlavePty, native_pty_system};
use tokio::sync::{Mutex, mpsc, oneshot};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
};

use super::{PtyCommand, PtyExitEvent, PtyExitOutcome, PtySize, PtySpawnOptions, validate_size};

#[path = "windows/contained.rs"]
mod contained;

pub(crate) use contained::{JOB_DRAIN_DEADLINE, stop_job};

const CHUNK: usize = 4096;
const OUTPUT_QUEUE: usize = 16;
const EXIT_POLL: Duration = Duration::from_millis(25);
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
const HOME_CURSOR: &[u8] = b"\x1b[1;1R";
const CURSOR_STARTUP_DEADLINE: Duration = Duration::from_secs(2);

type Reply = oneshot::Sender<io::Result<()>>;
type PtyReader = Box<dyn Read + Send>;
type PtyWriter = Box<dyn Write + Send>;

enum WriteRequest {
    Data(Vec<u8>, Reply),
    Stop,
}
struct ResizeRequest(PtySize, Reply);

struct StopWriter {
    closed: Arc<AtomicBool>,
    writes: mpsc::Sender<WriteRequest>,
}

impl Drop for StopWriter {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // A full queue already wakes the writer, which checks the flag
        // before touching that request. Never block the supervisor here.
        let _ = self.writes.try_send(WriteRequest::Stop);
    }
}

struct Output {
    incoming: mpsc::Receiver<io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    offset: usize,
}

/// Bidirectional Windows PTY. Dropping the session closes subscriptions;
/// the supervisor terminates a live direct child (and any Job Object
/// descendants when `kill_process_tree` is enabled) and releases the ConPTY.
pub struct PtySession {
    pub(super) ticket_id: String,
    output: Mutex<Output>,
    writes: mpsc::Sender<WriteRequest>,
    write_order: Mutex<()>,
    controls: thread_channel::Sender<ResizeRequest>,
    resize_order: Mutex<()>,
}

enum Process {
    Ticket(Box<dyn Child + Send + Sync>),
    Contained(OwnedHandle),
}

impl Process {
    fn handle(&self) -> io::Result<HANDLE> {
        match self {
            Self::Ticket(child) => child
                .as_raw_handle()
                .ok_or_else(|| io::Error::other("ConPTY child has no process handle")),
            Self::Contained(child) => Ok(child.as_raw_handle()),
        }
    }

    fn wait(&mut self) -> io::Result<i32> {
        match self {
            Self::Ticket(child) => child.wait().map(|status| status.exit_code() as i32),
            Self::Contained(child) => {
                let handle = child.as_raw_handle();
                let mut code = 0;
                // SAFETY: the process handle and exit code pointer are live.
                if unsafe { WaitForSingleObject(handle, u32::MAX) } != WAIT_OBJECT_0
                    || unsafe { GetExitCodeProcess(handle, &mut code) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(code as i32)
            }
        }
    }
}

enum Console {
    Ticket(Box<dyn MasterPty + Send>, Option<Box<dyn SlavePty + Send>>),
    Contained(contained::Console),
}

impl Console {
    fn open(size: PtySize, contained: bool) -> io::Result<(Self, PtyReader, PtyWriter)> {
        if contained {
            let (console, reader, writer) = contained::Console::open(size)?;
            return Ok((Self::Contained(console), Box::new(reader), Box::new(writer)));
        }
        let PtyPair { master, slave } = native_pty_system()
            .openpty(size)
            .map_err(io::Error::other)?;
        let reader = master.try_clone_reader().map_err(io::Error::other)?;
        let writer = master.take_writer().map_err(io::Error::other)?;
        Ok((Self::Ticket(master, Some(slave)), reader, writer))
    }

    fn spawn(&mut self, command: PtyCommand) -> io::Result<(Process, Option<OwnedHandle>)> {
        match self {
            Self::Ticket(_, slave) => {
                let slave = slave.take().expect("unused ConPTY slave");
                let child = slave.spawn_command(command).map_err(io::Error::other)?;
                Ok((Process::Ticket(child), None))
            }
            Self::Contained(console) => {
                let (child, job) = console.spawn(&command)?;
                Ok((Process::Contained(child), Some(job)))
            }
        }
    }

    fn resize(&self, size: PtySize) -> io::Result<()> {
        match self {
            Self::Ticket(master, _) => master.resize(size).map_err(io::Error::other),
            Self::Contained(console) => console.resize(size),
        }
    }
}

struct Running {
    child: Process,
    master: Console,
    job: Option<OwnedHandle>,
}

impl PtySession {
    /// Starts a native executable with its configured argv in a ConPTY.
    /// Startup is synchronous; stream methods never block a Tokio worker.
    pub fn spawn_with_options(
        ticket_id: impl Into<String>,
        mut command: PtyCommand,
        size: PtySize,
        exits: mpsc::UnboundedSender<PtyExitEvent>,
        options: PtySpawnOptions,
    ) -> io::Result<Self> {
        validate_size(size)?;
        let ticket_id = ticket_id.into();
        if options.set_fleet_ticket_env {
            command.env("FLEET_TICKET_ID", &ticket_id);
        } else {
            command.env_remove("FLEET_TICKET_ID");
        }
        if command.get_env("TERM").is_none_or(|term| term.is_empty()) {
            command.env("TERM", "xterm-256color");
        }
        let _cwd_guard = lock_working_directory(&mut command)?;
        let (mut master, reader, writer) = Console::open(size, options.kill_process_tree)?;
        let (output, incoming) = mpsc::channel(OUTPUT_QUEUE);
        let (writes, requests) = mpsc::channel(1);
        let (controls, control) = thread_channel::channel();
        let (launch, started) = thread_channel::sync_channel::<Running>(1);
        // Rendezvous: a returned send means the writer actually received the
        // query. A buffered channel can lose it between timeout and drop.
        let (startup, cursor_query) = thread_channel::sync_channel(0);
        let closed = Arc::new(AtomicBool::new(false));
        let stop_writer = StopWriter {
            closed: Arc::clone(&closed),
            writes: writes.clone(),
        };

        thread::Builder::new()
            .name("fleet-conpty-reader".into())
            .spawn(move || drain_output(reader, output, startup))?;
        thread::Builder::new()
            .name("fleet-conpty-writer".into())
            .spawn(move || pump_input(writer, requests, cursor_query, closed))?;
        let event_ticket_id = ticket_id.clone();
        thread::Builder::new()
            .name("fleet-conpty-supervisor".into())
            .spawn(move || {
                let Ok(mut running) = started.recv() else {
                    return;
                };
                let (result, cancelled) = supervise(&mut running, &control);
                let Running { child, master, job } = running;
                let result = job
                    .map_or(Ok(()), |job| {
                        contained::stop_job(job, contained::JOB_DRAIN_DEADLINE)
                    })
                    .and(result);
                finish_supervisor(
                    event_ticket_id,
                    result,
                    cancelled,
                    &control,
                    stop_writer,
                    child,
                    master,
                    &exits,
                );
            })?;

        let (child, job) = master.spawn(command)?;
        if let Err(thread_channel::SendError(mut running)) =
            launch.send(Running { child, master, job })
        {
            if let Some(job) = running.job.take() {
                let _ = contained::stop_job(job, contained::JOB_DRAIN_DEADLINE);
            }
            let _ = terminate(&mut running.child);
            return Err(io::Error::other("ConPTY supervisor exited before startup"));
        }
        Ok(Self {
            ticket_id,
            output: Mutex::new(Output {
                incoming,
                pending: Vec::new(),
                offset: 0,
            }),
            writes,
            write_order: Mutex::new(()),
            controls,
            resize_order: Mutex::new(()),
        })
    }

    pub(super) async fn resize(&self, size: PtySize) -> io::Result<()> {
        let _order = self.resize_order.lock().await;
        let (reply, result) = oneshot::channel();
        self.controls
            .send(ResizeRequest(size, reply))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        result.await.map_err(|_| io::ErrorKind::BrokenPipe)?
    }

    /// Reads the next raw terminal bytes. Always drain output after receiving an exit event.
    pub async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut output = self.output.lock().await;
        if output.offset == output.pending.len() {
            let Some(chunk) = output.incoming.recv().await else {
                return Ok(0);
            };
            output.pending = chunk?;
            output.offset = 0;
        }
        let start = output.offset;
        let count = buffer.len().min(output.pending.len() - start);
        buffer[..count].copy_from_slice(&output.pending[start..start + count]);
        output.offset += count;
        Ok(count)
    }

    /// Writes bytes in order. If cancelled, a prefix might already have been sent.
    pub async fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let _order = self.write_order.lock().await;
        for chunk in bytes.chunks(CHUNK) {
            let (reply, result) = oneshot::channel();
            self.writes
                .send(WriteRequest::Data(chunk.to_vec(), reply))
                .await
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            result.await.map_err(|_| io::ErrorKind::BrokenPipe)??;
        }
        Ok(())
    }
}

fn lock_working_directory(command: &mut PtyCommand) -> io::Result<Option<File>> {
    let Some(directory) = command.get_cwd() else {
        return Ok(None);
    };
    let directory = fs::canonicalize(Path::new(directory))?;
    // Prevent a deleted movable cwd from becoming a fallback to USERPROFILE
    // while portable-pty resolves and creates the Windows process.
    let guard = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&directory)?;
    if !guard.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    command.cwd(dos_working_directory(&directory).unwrap_or(directory));
    Ok(Some(guard))
}

// canonicalize returns a Win32 verbatim path. Using it as the actual child
// CWD can make PowerShell treat relative paths as provider-qualified paths.
// Use the corresponding DOS/UNC path only when it still resolves to the
// exact canonical directory, retaining verbatim paths when required.
fn dos_working_directory(canonical: &Path) -> Option<PathBuf> {
    let encoded: Vec<_> = canonical.as_os_str().encode_wide().collect();
    let prefix: Vec<_> = r"\\?\".encode_utf16().collect();
    let rest = encoded.strip_prefix(prefix.as_slice())?;
    let unc: Vec<_> = "UNC\\".encode_utf16().collect();
    let native = if let Some(tail) = rest.strip_prefix(unc.as_slice()) {
        let mut path = vec![u16::from(b'\\'); 2];
        path.extend_from_slice(tail);
        OsString::from_wide(&path)
    } else if rest.get(1) == Some(&u16::from(b':')) {
        OsString::from_wide(rest)
    } else {
        return None;
    };
    let path = PathBuf::from(native);
    (path.is_absolute() && path.canonicalize().ok().as_deref() == Some(canonical)).then_some(path)
}

fn drain_output(
    mut reader: PtyReader,
    sender: mpsc::Sender<io::Result<Vec<u8>>>,
    startup: thread_channel::SyncSender<bool>,
) {
    let prefix = match take_startup_query(&mut *reader, startup) {
        Ok(prefix) => prefix,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return,
        Err(error) => {
            let _ = sender.blocking_send(Err(error));
            return;
        }
    };
    let mut buffer = [0; CHUNK];
    let mut deliver = prefix.is_empty() || sender.blocking_send(Ok(prefix)).is_ok();
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if deliver {
                    deliver = sender.blocking_send(Ok(buffer[..count].to_vec())).is_ok();
                }
                // After the receiver drops, keep draining until ConPTY closes;
                // closing the host can require its output pipe to stay drained.
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) => {
                let _ = sender.blocking_send(Err(error));
                break;
            }
        }
    }
}

// portable-pty sets PSEUDOCONSOLE_INHERIT_CURSOR. Consume just the
// leading startup query, which can be split across reads. Preserve bytes if
// there is no query, or if the writer's startup wait has already elapsed.
fn take_startup_query(
    reader: &mut dyn Read,
    startup: thread_channel::SyncSender<bool>,
) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::with_capacity(CURSOR_QUERY.len());
    let mut byte = [0_u8];
    while prefix.len() < CURSOR_QUERY.len() && CURSOR_QUERY.starts_with(&prefix) {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => prefix.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) => return Err(error),
        }
    }
    let query = prefix == CURSOR_QUERY;
    if startup.send(query).is_ok() && query {
        prefix.clear();
    }
    Ok(prefix)
}

fn pump_input(
    mut writer: PtyWriter,
    mut requests: mpsc::Receiver<WriteRequest>,
    cursor_query: thread_channel::Receiver<bool>,
    closed: Arc<AtomicBool>,
) {
    let needs_reply = matches!(cursor_query.recv_timeout(CURSOR_STARTUP_DEADLINE), Ok(true));
    drop(cursor_query);
    if closed.load(Ordering::Acquire) {
        return;
    }
    if needs_reply && writer.write_all(HOME_CURSOR).is_err() {
        return;
    }
    while let Some(request) = requests.blocking_recv() {
        if closed.load(Ordering::Acquire) {
            break;
        }
        let WriteRequest::Data(bytes, reply) = request else {
            break;
        };
        if reply.is_closed() {
            continue;
        }
        let result = writer.write_all(&bytes);
        let failed = result.is_err();
        let _ = reply.send(result);
        if failed {
            break;
        }
    }
}

fn supervise(
    running: &mut Running,
    control: &thread_channel::Receiver<ResizeRequest>,
) -> (io::Result<i32>, bool) {
    loop {
        match completed(&mut running.child) {
            Ok(Some(code)) => return (Ok(code), false),
            Err(error) => return (Err(error), false),
            Ok(None) => {}
        }
        match control.recv_timeout(EXIT_POLL) {
            Ok(ResizeRequest(size, reply)) if !reply.is_closed() => {
                let _ = reply.send(running.master.resize(size));
            }
            Ok(_) | Err(thread_channel::RecvTimeoutError::Timeout) => (),
            Err(thread_channel::RecvTimeoutError::Disconnected) => {
                let result = if let Some(job) = running.job.take() {
                    match contained::stop_job(job, contained::JOB_DRAIN_DEADLINE) {
                        Ok(()) => running.child.wait(),
                        Err(error) => {
                            let _ = terminate(&mut running.child);
                            Err(error)
                        }
                    }
                } else {
                    terminate(&mut running.child)
                };
                return (result, true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_supervisor<C, M>(
    ticket_id: String,
    result: io::Result<i32>,
    cancelled: bool,
    control: &thread_channel::Receiver<ResizeRequest>,
    stop_writer: StopWriter,
    child: C,
    master: M,
    exits: &mpsc::UnboundedSender<PtyExitEvent>,
) {
    let outcome = match result {
        Ok(code) => PtyExitOutcome::Exited { code },
        Err(error) => PtyExitOutcome::WaitFailed {
            message: error.to_string(),
        },
    };
    drop(stop_writer);
    drop(child);
    let disconnected = cancelled
        || matches!(
            control.try_recv(),
            Err(thread_channel::TryRecvError::Disconnected)
        );
    // Session fields drop in declaration order. Once controls disconnect,
    // output is already closed, so ClosePseudoConsole can finish as the reader drains.
    let master = if disconnected {
        drop(master);
        None
    } else {
        Some(master)
    };
    let _ = exits.send(PtyExitEvent { ticket_id, outcome });
    // On natural exit, notify the consumer before waiting for the last output to drain.
    drop(master);
}

fn completed(child: &mut Process) -> io::Result<Option<i32>> {
    // SAFETY: the child owns this process handle throughout the call.
    match unsafe { WaitForSingleObject(child.handle()?, 0) } {
        // 259 is a legitimate application exit code, so poll the process handle.
        WAIT_OBJECT_0 => child.wait().map(Some),
        WAIT_TIMEOUT => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

fn terminate(child: &mut Process) -> io::Result<i32> {
    if let Some(code) = completed(child)? {
        return Ok(code);
    }
    // SAFETY: the supervisor holds the owned child and targets only that handle.
    if unsafe { TerminateProcess(child.handle()?, 1) } == 0 {
        let error = io::Error::last_os_error();
        return completed(child)?.ok_or(error);
    }
    child.wait()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    struct OnDrop<F: FnMut()>(F);

    impl<F: FnMut()> Drop for OnDrop<F> {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    fn assert_supervisor_drop_order(
        control: &thread_channel::Receiver<ResizeRequest>,
        cancelled: bool,
        expected: &[&str],
    ) {
        let order = RefCell::new(Vec::new());
        let (exits, events) = mpsc::unbounded_channel::<PtyExitEvent>();
        let events = RefCell::new(events);
        let record = |dropped| {
            let mut order = order.borrow_mut();
            if let Ok(event) = events.borrow_mut().try_recv() {
                assert_eq!(event.ticket_id, "T-104");
                assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 0 });
                order.push("event");
            }
            order.extend(dropped);
        };
        let (writes, _requests) = mpsc::channel(1);
        finish_supervisor(
            "T-104".into(),
            Ok(0),
            cancelled,
            control,
            StopWriter {
                closed: Arc::new(AtomicBool::new(false)),
                writes,
            },
            OnDrop(|| record(Some("child"))),
            OnDrop(|| record(Some("master"))),
            &exits,
        );
        record(None);
        assert_eq!(order.into_inner(), expected);
    }

    #[test]
    fn cancelled_supervisor_drops_child_and_master_before_exit_event() {
        let (controls, control) = thread_channel::channel();
        drop(controls);
        // Exercise cancellation observed both in supervise and during finalization.
        for cancelled in [true, false] {
            assert_supervisor_drop_order(&control, cancelled, &["child", "master", "event"]);
        }
    }

    #[test]
    fn natural_exit_drops_child_before_and_master_after_exit_event() {
        let (_controls, control) = thread_channel::channel();
        assert_supervisor_drop_order(&control, false, &["child", "event", "master"]);
    }

    #[test]
    fn a_cursor_query_is_not_stripped_if_the_writer_has_timed_out() {
        let (startup, cursor) = thread_channel::sync_channel(0);
        assert!(matches!(
            cursor.recv_timeout(Duration::ZERO),
            Err(thread_channel::RecvTimeoutError::Timeout)
        ));
        let (done, prefix) = thread_channel::channel();
        let reader = thread::spawn(move || {
            let mut bytes = CURSOR_QUERY;
            done.send(take_startup_query(&mut bytes, startup).unwrap())
                .unwrap();
        });
        // Model preemption between the writer timing out and dropping its receiver.
        let pending = prefix.recv_timeout(Duration::from_millis(30));
        drop(cursor);
        assert!(matches!(
            pending,
            Err(thread_channel::RecvTimeoutError::Timeout)
        ));
        assert_eq!(
            prefix.recv_timeout(Duration::from_secs(3)).unwrap(),
            CURSOR_QUERY
        );
        reader.join().unwrap();
    }

    #[test]
    fn stopping_an_idle_writer_releases_it_even_if_session_is_retained() {
        struct Writer(thread_channel::Sender<()>);
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Writer {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (done, dropped) = thread_channel::channel();
        let (ready, cursor_query) = thread_channel::sync_channel(0);
        let (writes, requests) = mpsc::channel(1);
        let closed = Arc::new(AtomicBool::new(false));
        let stop = StopWriter {
            closed: Arc::clone(&closed),
            writes: writes.clone(),
        };
        let writer = thread::spawn(move || {
            pump_input(Box::new(Writer(done)), requests, cursor_query, closed)
        });
        ready.send(false).unwrap();
        drop(stop);
        dropped.recv_timeout(Duration::from_secs(3)).unwrap();
        writer.join().unwrap();
        assert!(writes.is_closed());
    }
}
