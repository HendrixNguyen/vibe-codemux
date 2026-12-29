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
    path::Path,
    ptr,
};

use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{
        Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
        JobObjects::{AssignProcessToJobObject, TerminateJobObject},
        Threading::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use super::{PtyCommand, PtySize};
use crate::{
    auth_launch::AUTH_SHIM_ENV,
    auth_probe::{create_kill_on_close_job, resume_initial_thread},
};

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
        let exe = Path::new(argv.first().ok_or(io::ErrorKind::InvalidInput)?);
        let cwd = Path::new(command.get_cwd().ok_or(io::ErrorKind::InvalidInput)?);
        if !exe.is_absolute() || !cwd.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let exe = wide(exe.as_os_str())?;
        let cwd = wide(cwd.as_os_str())?;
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
                cwd.as_ptr(),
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

pub(super) fn stop_job(job: OwnedHandle) -> io::Result<()> {
    // SAFETY: the supervisor owns the live job and closes it on return.
    if unsafe { TerminateJobObject(job.as_raw_handle(), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
        if !arg.is_empty() && !arg.iter().any(|&ch| matches!(ch, 9 | 32 | QUOTE)) {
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
        .chain(std::iter::once(AUTH_SHIM_ENV.into()))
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
