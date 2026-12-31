//! Native ConPTY startup for sessions that must join a job before running.

use std::{
    env,
    ffi::OsStr,
    io::{self, PipeReader, PipeWriter, pipe},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr, thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{ERROR_MORE_DATA, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
        JobObjects::{
            AssignProcessToJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicAccountingInformation,
            JobObjectBasicProcessIdList, QueryInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

use super::{PtyCommand, PtySize};
use crate::{
    auth_launch::AUTH_SHIM_ENV,
    auth_probe::{create_kill_on_close_job, resume_initial_thread},
};

pub(crate) const JOB_DRAIN_DEADLINE: Duration = Duration::from_secs(3);
const JOB_DRAIN_POLL: Duration = Duration::from_millis(10);

pub(super) struct Console(HPCON);

impl Console {
    pub(super) fn open(size: PtySize) -> io::Result<(Self, PipeReader, PipeWriter)> {
        let (input, writer) = pipe()?;
        let (reader, output) = pipe()?;
        let mut console = 0;
        // SAFETY: the synchronous pipes and out pointer are valid during creation.
        let result = unsafe {
            CreatePseudoConsole(
                dimensions(size),
                input.as_raw_handle(),
                output.as_raw_handle(),
                1, // PSEUDOCONSOLE_INHERIT_CURSOR, handled by the shared I/O pumps.
                &mut console,
            )
        };
        hresult(result)?;
        Ok((Self(console), reader, writer))
    }

    pub(super) fn resize(&self, size: PtySize) -> io::Result<()> {
        // SAFETY: this supervisor owns the live pseudo console.
        hresult(unsafe { ResizePseudoConsole(self.0, dimensions(size)) })
    }

    pub(super) fn spawn(&self, command: &PtyCommand) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let job = create_kill_on_close_job()?;
        let mut attributes = Attributes::new()?;
        // SAFETY: the attribute list and pseudo console outlive CreateProcessW.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                self.0 as *const _,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        startup.lpAttributeList = attributes.as_mut_ptr();

        let argv = command.get_argv();
        let cwd = command.get_cwd().map(Path::new);
        if cwd.is_some_and(|dir| !dir.is_absolute()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let exe = resolve_spawn_executable(command, argv.first().map(OsStr::new), cwd)?;
        let exe = wide(exe.as_os_str())?;
        let cwd_wide = cwd.map(|dir| wide(dir.as_os_str())).transpose()?;
        let cwd_ptr = cwd_wide.as_ref().map_or(ptr::null(), Vec::as_ptr);
        let mut line = command_line(argv)?;
        let environment = environment_block(command)?;
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: startup holds the initialized list. All strings are NUL-terminated,
        // the command line is writable, and process receives newly owned handles.
        if unsafe {
            CreateProcessW(
                exe.as_ptr(),
                line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                environment.as_ptr().cast(),
                cwd_ptr,
                &startup.StartupInfo,
                &mut process,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: CreateProcessW returned two distinct, owned handles.
        let (child, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(process.hProcess),
                OwnedHandle::from_raw_handle(process.hThread),
            )
        };
        // SAFETY: the suspended process and job handles are both live.
        let result =
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0
            {
                Err(io::Error::last_os_error())
            } else {
                resume_initial_thread(&thread)
            };
        if let Err(error) = result {
            // SAFETY: the process never had permission to run if assignment failed.
            unsafe {
                TerminateProcess(child.as_raw_handle(), 1);
                WaitForSingleObject(child.as_raw_handle(), 2_000);
            }
            return Err(error);
        }
        Ok((child, job))
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        // SAFETY: self owns this pseudo console. Its output is drained by the reader pump.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

pub(crate) fn stop_job(job: OwnedHandle, deadline: Duration) -> io::Result<()> {
    let end = Instant::now() + deadline;
    // Snapshot live process handles before TerminateJobObject so we also wait
    // for every process kernel object to signal WAIT_OBJECT_0 after
    // ActiveProcesses drops to 0.
    let handles = snapshot_job_processes(&job)?;
    // SAFETY: the supervisor owns the live job and keeps it open until
    // all processes in the job have exited or the deadline expires.
    if unsafe { TerminateJobObject(job.as_raw_handle(), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let remaining = end.saturating_duration_since(Instant::now());
    drain_active_processes(
        remaining,
        JOB_DRAIN_POLL,
        || active_job_processes(&job),
        thread::sleep,
    )?;
    wait_for_process_handles(&handles, end)
}

fn snapshot_job_processes(job: &OwnedHandle) -> io::Result<Vec<OwnedHandle>> {
    let list_offset = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
    let pid_start = list_offset / size_of::<usize>();
    let mut capacity = 64usize;
    for _ in 0..8 {
        let mut buffer = vec![0usize; pid_start + capacity];
        let byte_len = (buffer.len() * size_of::<usize>()) as u32;
        let mut returned = 0u32;
        // SAFETY: buffer is usize-aligned and sized for JOBOBJECT_BASIC_PROCESS_ID_LIST
        // plus `capacity` trailing process IDs.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                byte_len,
                &raw mut returned,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                // SAFETY: header is initialized when ERROR_MORE_DATA is returned.
                let assigned = unsafe {
                    buffer
                        .as_ptr()
                        .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                        .read()
                        .NumberOfAssignedProcesses
                } as usize;
                capacity = capacity.saturating_mul(2).max(assigned.saturating_add(16));
                continue;
            }
            return Err(error);
        }
        // SAFETY: QueryInformationJobObject succeeded and filled the header and ID list.
        let header = unsafe {
            buffer
                .as_ptr()
                .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()
                .read()
        };
        let in_list = (header.NumberOfProcessIdsInList as usize).min(capacity);
        let mut handles = Vec::with_capacity(in_list);
        for &pid in &buffer[pid_start..pid_start + in_list] {
            let Ok(pid) = u32::try_from(pid) else {
                continue;
            };
            // SAFETY: OpenProcess returns null if the process already exited, or an owned handle.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if !handle.is_null() {
                // SAFETY: non-null handle is uniquely owned here.
                handles.push(unsafe { OwnedHandle::from_raw_handle(handle) });
            }
        }
        return Ok(handles);
    }
    Err(io::Error::other(
        "Windows job process list kept growing while stopping",
    ))
}

fn wait_for_process_handles(handles: &[OwnedHandle], end: Instant) -> io::Result<()> {
    for handle in handles {
        let remaining = end.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: each handle is a live PROCESS_SYNCHRONIZE handle owned by the caller.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows job process handle remained unsignaled after termination",
                ));
            }
            _ => return Err(io::Error::last_os_error()),
        }
    }
    Ok(())
}

fn active_job_processes(job: &OwnedHandle) -> io::Result<u32> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    let mut returned = 0;
    // SAFETY: job is a live handle and info matches JobObjectBasicAccountingInformation.
    if unsafe {
        QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            &raw mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ActiveProcesses)
}

fn drain_active_processes<Q, S>(
    deadline: Duration,
    poll_interval: Duration,
    mut query_active: Q,
    mut sleep: S,
) -> io::Result<()>
where
    Q: FnMut() -> io::Result<u32>,
    S: FnMut(Duration),
{
    let mut active = query_active()?;
    if active == 0 {
        return Ok(());
    }
    let end = Instant::now() + deadline;
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Windows job still has {active} active process(es) after termination"),
            ));
        }
        sleep(poll_interval.min(remaining));
        active = query_active()?;
        if active == 0 {
            return Ok(());
        }
    }
}

fn resolve_spawn_executable(
    command: &PtyCommand,
    binary: Option<&OsStr>,
    cwd: Option<&Path>,
) -> io::Result<PathBuf> {
    let binary = binary.ok_or(io::ErrorKind::InvalidInput)?;
    let path = Path::new(binary);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let binary = binary.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let search_base = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => env::current_dir()?,
    };
    core_protocol::resolve_executable_with(
        binary,
        &search_base,
        command.get_env("PATH"),
        command.get_env("PATHEXT"),
    )
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("executable not found: {binary}"),
        )
    })
}

fn dimensions(size: PtySize) -> COORD {
    COORD {
        X: size.cols as i16,
        Y: size.rows as i16,
    }
}

fn hresult(result: i32) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    Ok(())
}

struct Attributes(Vec<usize>);

impl Attributes {
    fn new() -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: the sizing call takes a null list and writes to bytes.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut bytes) };
        let mut storage = vec![0; bytes.div_ceil(size_of::<usize>())];
        // SAFETY: storage is aligned and covers the size reported by Windows.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(storage))
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in this allocation.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    units.push(0);
    Ok(units)
}

fn command_line(argv: &[std::ffi::OsString]) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line = Vec::new();
    for arg in argv {
        if !line.is_empty() {
            line.push(u16::from(b' '));
        }
        let units = wide(arg)?;
        let arg = &units[..units.len() - 1];
        // Leave simple tokens bare, including cmd's single expansion after /c.
        if !arg.is_empty() && !arg.iter().any(|&ch| matches!(ch, 9 | 10 | 11 | 32 | QUOTE)) {
            line.extend(arg);
            continue;
        }
        line.push(QUOTE);
        let mut slashes = 0;
        for &ch in arg {
            if ch == SLASH {
                slashes += 1;
                continue;
            }
            let count = if ch == QUOTE {
                2 * slashes + 1
            } else {
                slashes
            };
            line.extend(std::iter::repeat_n(SLASH, count));
            line.push(ch);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n(SLASH, 2 * slashes));
        line.push(QUOTE);
    }
    line.push(0);
    Ok(line)
}

fn environment_block(command: &PtyCommand) -> io::Result<Vec<u16>> {
    use std::collections::BTreeMap;

    // The public builder iterator skips non-Unicode entries. Recover those
    // inherited names and values, plus the only path-derived extra key.
    let mut environment = BTreeMap::new();
    for key in env::vars_os()
        .map(|(key, _)| key)
        .chain(command.iter_full_env_as_str().map(|(key, _)| key.into()))
        .chain(
            [AUTH_SHIM_ENV, "FLEET_IPC_ENDPOINT"]
                .into_iter()
                .map(Into::into),
        )
    {
        if let Some(value) = command.get_env(&key) {
            environment.insert(key.to_ascii_uppercase(), (key, value));
        }
    }
    let mut block = Vec::new();
    for (_, (key, value)) in environment {
        let mut key = wide(&key)?;
        *key.last_mut().expect("wide key terminates with NUL") = u16::from(b'=');
        block.extend(key);
        block.extend(wide(value)?);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    #[test]
    fn drain_active_processes_returns_immediately_when_already_zero() {
        let mut sleeps = 0usize;
        drain_active_processes(
            Duration::from_secs(1),
            Duration::from_millis(10),
            || Ok(0),
            |_| sleeps += 1,
        )
        .unwrap();
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn drain_active_processes_polls_until_zero() {
        let mut counts = VecDeque::from([2, 1, 0]);
        let mut sleeps = 0usize;
        drain_active_processes(
            Duration::from_secs(1),
            Duration::from_millis(10),
            || Ok(counts.pop_front().expect("count")),
            |_| sleeps += 1,
        )
        .unwrap();
        assert_eq!(sleeps, 2);
        assert!(counts.is_empty());
    }

    #[test]
    fn drain_active_processes_propagates_query_error() {
        let mut sleeps = 0usize;
        let error = drain_active_processes(
            Duration::from_secs(1),
            Duration::from_millis(10),
            || Err(io::Error::from_raw_os_error(5)),
            |_| sleeps += 1,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn drain_active_processes_times_out_with_remaining_count() {
        let error = drain_active_processes(
            Duration::from_millis(20),
            Duration::from_millis(10),
            || Ok(3),
            thread::sleep,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("3 active process(es)"));
    }

    #[test]
    fn command_line_quotes_spaces_quotes_backslashes_and_newlines() {
        let argv = [
            OsString::from(r"C:\Program Files\PowerShell\powershell.exe"),
            OsString::from("%FLEET_AUTH_SHIM%"),
            OsString::from(r#"arg with "quotes" and slash\"#),
            OsString::from("line1\nline2"),
        ];
        let encoded = command_line(&argv).unwrap();
        assert_eq!(encoded.last(), Some(&0));
        let decoded = OsString::from_wide(&encoded[..encoded.len() - 1])
            .into_string()
            .unwrap();
        assert_eq!(
            decoded,
            r#""C:\Program Files\PowerShell\powershell.exe" %FLEET_AUTH_SHIM% "arg with \"quotes\" and slash\\" "line1"#
                .to_owned()
                + "\nline2\""
        );

        let with_nul = [OsString::from("bad\0arg")];
        assert_eq!(
            command_line(&with_nul).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
