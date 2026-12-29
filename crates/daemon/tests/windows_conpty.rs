#![cfg(windows)]

use std::fs;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use core_protocol::{ClientRequest, resolve_executable};
use daemon::pty::{PtyCommand, PtyExitOutcome, PtySession, PtySize};
use tokio::sync::mpsc;
use tokio::time::timeout;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const DEADLINE: Duration = Duration::from_secs(20);

async fn collect_through(session: &PtySession, output: &mut Vec<u8>, marker: &[u8]) {
    timeout(DEADLINE, async {
        let mut chunk = [0; 113];
        while !output.windows(marker.len()).any(|part| part == marker) {
            let read = session.read(&mut chunk).await.unwrap();
            assert!(
                read > 0,
                "EOF before {marker:?}: {:?}",
                String::from_utf8_lossy(output)
            );
            output.extend_from_slice(&chunk[..read]);
            assert!(output.len() < 128 * 1024);
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "waiting for {marker:?}: {:?}",
            String::from_utf8_lossy(output)
        )
    });
}

#[tokio::test]
async fn native_powershell_conpty_keeps_rgb_alt_screen_and_output_through_resize() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = PtyCommand::new("powershell.exe");
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", r#"
$ErrorActionPreference = 'Stop'
$code = @'
using System;
using System.Runtime.InteropServices;
public static class FleetVt {
    [DllImport("kernel32.dll")] public static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll")] public static extern bool GetConsoleMode(IntPtr handle, out uint mode);
    [DllImport("kernel32.dll")] public static extern bool SetConsoleMode(IntPtr handle, uint mode);
}
'@
Add-Type -TypeDefinition $code;
$out = [FleetVt]::GetStdHandle(-11);
[uint32]$mode = 0;
if (-not [FleetVt]::GetConsoleMode($out, [ref]$mode)) { throw 'GetConsoleMode failed' };
if (-not [FleetVt]::SetConsoleMode($out, $mode -bor 4)) { throw 'SetConsoleMode failed' };
$esc = [char]27;
[Console]::Write("${esc}[?1049h${esc}[38;2;19;83;197mAFM_RGB${esc}[0m");
[Console]::WriteLine();
[Console]::WriteLine('AFM_TICKET=' + $env:FLEET_TICKET_ID);
[Console]::WriteLine(('AFM_INITIAL={0}x{1}' -f [Console]::WindowWidth,[Console]::WindowHeight));
$line = [Console]::ReadLine();
if ($line -ne 'probe') { throw ('unexpected input: ' + $line) };
[Console]::WriteLine(('AFM_RESIZED={0}x{1}' -f [Console]::WindowWidth,[Console]::WindowHeight));
$line = [Console]::ReadLine();
if ($line -ne 'quit') { throw ('unexpected input: ' + $line) };
[Console]::Write("${esc}[?1049l");
[Console]::WriteLine('AFM_AFTER_RESIZE');
exit 7
"#]);
    command.env("FLEET_TICKET_ID", "must-be-overridden");
    let session = PtySession::spawn(
        "AFM-11",
        command,
        PtySize {
            rows: 24,
            cols: 76,
            ..PtySize::default()
        },
        bus,
    )
    .unwrap();
    let mut output = Vec::new();
    collect_through(&session, &mut output, b"AFM_INITIAL=76x24").await;
    assert!(
        output
            .windows(b"\x1b[?1049h".len())
            .any(|bytes| bytes == b"\x1b[?1049h"),
        "alternate screen entry missing: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        output
            .windows(b"\x1b[38;2;19;83;197mAFM_RGB".len())
            .any(|bytes| bytes == b"\x1b[38;2;19;83;197mAFM_RGB"),
        "RGB marker missing: {:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        output
            .windows(b"AFM_TICKET=AFM-11".len())
            .any(|bytes| bytes == b"AFM_TICKET=AFM-11")
    );
    timeout(
        DEADLINE,
        session.apply_resize(&ClientRequest::PtyResize {
            ticket_id: "AFM-11".into(),
            rows: 36,
            cols: 109,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    timeout(DEADLINE, session.write_all(b"probe\r"))
        .await
        .unwrap()
        .unwrap();
    collect_through(&session, &mut output, b"AFM_RESIZED=109x36").await;
    timeout(DEADLINE, session.write_all(b"quit\r"))
        .await
        .unwrap()
        .unwrap();
    collect_through(&session, &mut output, b"AFM_AFTER_RESIZE").await;
    assert!(
        output
            .windows(b"\x1b[?1049l".len())
            .any(|bytes| bytes == b"\x1b[?1049l"),
        "alternate screen exit missing: {:?}",
        String::from_utf8_lossy(&output)
    );
    let exit = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(exit.ticket_id, "AFM-11");
    assert_eq!(exit.outcome, PtyExitOutcome::Exited { code: 7 });
    timeout(DEADLINE, async {
        let mut buffer = [0; 256];
        while session.read(&mut buffer).await.unwrap() != 0 {}
    })
    .await
    .expect("ConPTY released its output pipe");
    assert_eq!(
        session.write_all(b"late-input").await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    eprintln!(
        "Native PowerShell: exact RGB bytes, alternate screen enter/leave, input after resize, 76x24 -> 109x36, and exit 7 verified."
    );
}

#[tokio::test]
async fn windows_exit_code_259_is_not_mistaken_for_a_live_process() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = PtyCommand::new("cmd.exe");
    command.args(["/d", "/c", "exit", "/b", "259"]);
    let session = PtySession::spawn("exit-259", command, PtySize::default(), bus).unwrap();
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "exit-259");
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 259 });
    drop(session);
}

#[tokio::test]
async fn missing_windows_work_directory_fails_before_spawning() {
    let temp = tempfile::tempdir().unwrap();
    let mut command = PtyCommand::new("powershell.exe");
    command.cwd(temp.path().join("missing-worktree"));
    let (bus, mut exits) = mpsc::unbounded_channel();
    let result = PtySession::spawn("bad-cwd", command, PtySize::default(), bus.clone());
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
    assert!(matches!(
        exits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

fn write_grandchild_script(meta: &Path) -> PathBuf {
    let script = meta.join("grandchild.ps1");
    fs::write(
        &script,
        r#"param([string]$LockPath, [string]$ReadyPath)
$ErrorActionPreference = 'Stop'
$stream = [System.IO.File]::Open($LockPath, 'Create', 'ReadWrite', 'None')
$tmp = "$ReadyPath.tmp"
[System.IO.File]::WriteAllText($tmp, "$PID")
Move-Item -Force $tmp $ReadyPath
Start-Sleep -Seconds 60
[GC]::KeepAlive($stream)
"#,
    )
    .unwrap();
    script
}

async fn wait_for_grandchild_ready(ready_path: &Path) -> u32 {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if let Ok(text) = fs::read_to_string(ready_path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "timed out waiting for grandchild ready marker at {}",
        ready_path.display()
    );
}

fn open_process_for_sync(pid: u32) -> OwnedHandle {
    // SAFETY: OpenProcess returns null on failure or an owned handle on success.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(
        !handle.is_null(),
        "OpenProcess({pid}) failed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: handle was checked non-null and is uniquely owned here.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn assert_process_exited(handle: &OwnedHandle) {
    // SAFETY: handle is a live PROCESS_SYNCHRONIZE handle.
    let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
    assert_eq!(status, WAIT_OBJECT_0, "grandchild process is still alive");
}

#[tokio::test]
async fn windows_job_object_releases_grandchild_file_lock_immediately_on_drop() {
    let temp = tempfile::tempdir().unwrap();
    let worktree = temp.path().join("worktree");
    let meta = temp.path().join("meta");
    fs::create_dir_all(&worktree).unwrap();
    fs::create_dir_all(&meta).unwrap();

    let grandchild_script = write_grandchild_script(&meta);
    let parent_script = meta.join("parent-drop.ps1");
    fs::write(
        &parent_script,
        r#"param([string]$ScriptPath, [string]$LockPath, [string]$ReadyPath)
$ErrorActionPreference = 'Stop'
Start-Process -FilePath powershell.exe -ArgumentList @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', ('"{0}"' -f $ScriptPath), '-LockPath', ('"{0}"' -f $LockPath), '-ReadyPath', ('"{0}"' -f $ReadyPath)) -WindowStyle Hidden
Start-Sleep -Seconds 60
"#,
    )
    .unwrap();

    let lock_path = worktree.join("locked.dat");
    let ready_path = meta.join("ready");
    let mut command = PtyCommand::new("powershell.exe");
    command.cwd(&worktree);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-File",
        parent_script.to_str().unwrap(),
        "-ScriptPath",
        grandchild_script.to_str().unwrap(),
        "-LockPath",
        lock_path.to_str().unwrap(),
        "-ReadyPath",
        ready_path.to_str().unwrap(),
    ]);

    let (bus, mut exits) = mpsc::unbounded_channel();
    let session = PtySession::spawn("AFM-42-drop", command, PtySize::default(), bus).unwrap();

    let grandchild_pid = wait_for_grandchild_ready(&ready_path).await;
    let grandchild_handle = open_process_for_sync(grandchild_pid);
    assert!(
        fs::OpenOptions::new().write(true).open(&lock_path).is_err(),
        "grandchild must hold an exclusive NTFS lock before kill"
    );

    drop(session);
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-42-drop");
    assert!(
        matches!(event.outcome, PtyExitOutcome::Exited { .. }),
        "expected Exited outcome, got {:?}",
        event.outcome
    );
    assert_process_exited(&grandchild_handle);

    fs::remove_dir_all(&worktree)
        .expect("worktree deletes immediately with zero Access Denied and zero retry");
    assert!(!worktree.exists());
}

#[tokio::test]
async fn windows_job_object_releases_stray_grandchild_file_lock_on_natural_parent_exit() {
    let temp = tempfile::tempdir().unwrap();
    let worktree = temp.path().join("worktree");
    let meta = temp.path().join("meta");
    fs::create_dir_all(&worktree).unwrap();
    fs::create_dir_all(&meta).unwrap();

    let grandchild_script = write_grandchild_script(&meta);
    let parent_script = meta.join("parent-exit.ps1");
    fs::write(
        &parent_script,
        r#"param([string]$ScriptPath, [string]$LockPath, [string]$ReadyPath, [string]$ExitFlag)
$ErrorActionPreference = 'Stop'
Start-Process -FilePath powershell.exe -ArgumentList @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', ('"{0}"' -f $ScriptPath), '-LockPath', ('"{0}"' -f $LockPath), '-ReadyPath', ('"{0}"' -f $ReadyPath)) -WindowStyle Hidden
while (-not (Test-Path $ExitFlag)) {
    Start-Sleep -Milliseconds 25
}
exit 0
"#,
    )
    .unwrap();

    let lock_path = worktree.join("locked.dat");
    let ready_path = meta.join("ready");
    let exit_flag = meta.join("parent-exit");
    let mut command = PtyCommand::new("powershell.exe");
    command.cwd(&worktree);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-File",
        parent_script.to_str().unwrap(),
        "-ScriptPath",
        grandchild_script.to_str().unwrap(),
        "-LockPath",
        lock_path.to_str().unwrap(),
        "-ReadyPath",
        ready_path.to_str().unwrap(),
        "-ExitFlag",
        exit_flag.to_str().unwrap(),
    ]);

    let (bus, mut exits) = mpsc::unbounded_channel();
    let session = PtySession::spawn("AFM-42-natural", command, PtySize::default(), bus).unwrap();

    let grandchild_pid = wait_for_grandchild_ready(&ready_path).await;
    let grandchild_handle = open_process_for_sync(grandchild_pid);
    assert!(
        fs::OpenOptions::new().write(true).open(&lock_path).is_err(),
        "grandchild must hold an exclusive NTFS lock before parent exits"
    );

    fs::write(&exit_flag, "exit").unwrap();
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-42-natural");
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 0 });
    assert_process_exited(&grandchild_handle);

    fs::remove_dir_all(&worktree)
        .expect("worktree deletes immediately after natural parent exit with zero retry");
    assert!(!worktree.exists());
    drop(session);
}

#[tokio::test]
async fn windows_job_contained_ticket_pty_strips_verbatim_cwd_and_preserves_env_and_args() {
    let temp = tempfile::tempdir().unwrap();
    let worktree = temp.path().join("worktree");
    let meta = temp.path().join("meta");
    fs::create_dir_all(&worktree).unwrap();
    fs::create_dir_all(&meta).unwrap();

    let powershell = resolve_executable("powershell.exe", &worktree)
        .expect("powershell.exe must resolve on Windows PATH");
    let script = meta.join("echo.ps1");
    fs::write(
        &script,
        r#"param([string]$Value)
$ErrorActionPreference = 'Stop'
[Console]::WriteLine('CWD=' + $PWD.Path)
[Console]::WriteLine('TICKET=' + $env:FLEET_TICKET_ID)
[Console]::WriteLine('ARG=' + $Value)
[Console]::WriteLine('AFM_42_DONE')
exit 0
"#,
    )
    .unwrap();

    let expected_arg = r#"arg with "quotes" and slash\"#;
    let mut command = PtyCommand::new(powershell);
    command.cwd(&worktree);
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-File",
        script.to_str().unwrap(),
        "-Value",
        expected_arg,
    ]);

    let (bus, mut exits) = mpsc::unbounded_channel();
    let session = PtySession::spawn(
        "AFM-42-args",
        command,
        PtySize {
            rows: 24,
            cols: 240,
            ..PtySize::default()
        },
        bus,
    )
    .unwrap();

    let mut output = Vec::new();
    collect_through(&session, &mut output, b"AFM_42_DONE").await;
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-42-args");
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 0 });

    let text = String::from_utf8_lossy(&output);
    let canonical = fs::canonicalize(&worktree).unwrap();
    let canonical_str = canonical.to_string_lossy();
    let expected_cwd = canonical_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&canonical_str);
    assert!(
        !text.contains(r"CWD=\\?\"),
        "CWD must strip verbatim prefix: {text:?}"
    );
    assert!(
        text.contains(&format!("CWD={expected_cwd}")),
        "expected CWD={expected_cwd} in {text:?}"
    );
    assert!(
        text.contains("TICKET=AFM-42-args"),
        "expected TICKET=AFM-42-args in {text:?}"
    );
    assert!(
        text.contains(&format!("ARG={expected_arg}")),
        "expected ARG={expected_arg} in {text:?}"
    );
}
