#![cfg(windows)]

use std::io;
use std::time::Duration;

use core_protocol::ClientRequest;
use daemon::pty::{PtyCommand, PtyExitOutcome, PtySession, PtySize};
use tokio::sync::mpsc;
use tokio::time::timeout;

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
