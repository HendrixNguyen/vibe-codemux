#![cfg(unix)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use core_protocol::ClientRequest;
use daemon::pty::{PtyExitOutcome, PtySession, PtySize};
use tokio::sync::mpsc;
use tokio::time::timeout;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, getpgid, kill_process, test_kill_process};

const DEADLINE: Duration = Duration::from_secs(8);

/// Helper: read PID from file
fn read_pid(path: &std::path::Path) -> Pid {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read pid file {}: {e}", path.display()));
    let raw: i32 = text.trim().parse().unwrap();
    Pid::from_raw(raw).unwrap()
}

/// Helper: wait for a process to be completely gone (no /proc entry on Linux)
async fn wait_for_process_gone(pid: Pid) {
    timeout(DEADLINE, async {
        loop {
            if test_kill_process(pid) == Err(Errno::SRCH) {
                #[cfg(target_os = "linux")]
                {
                    let proc_path = format!("/proc/{}", pid.as_raw_nonzero());
                    if !std::path::Path::new(&proc_path).exists() {
                        break;
                    }
                }
                #[cfg(not(target_os = "linux"))]
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "process {} did not exit within {DEADLINE:?}",
            pid.as_raw_nonzero()
        )
    });
}

/// Helper: wait for a marker file to appear within `DEADLINE`.
async fn wait_for_file(path: &std::path::Path) {
    timeout(DEADLINE, async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "marker file {} did not appear within {DEADLINE:?}",
            path.display()
        )
    });
}

/// Guard that kills a set of PIDs on drop so RED runs never leak processes.
struct PidGuard(Vec<Pid>);

impl PidGuard {
    fn new(pid: Pid) -> Self {
        Self(vec![pid])
    }
    fn extend(&mut self, pid: Pid) {
        self.0.push(pid);
    }
    fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = kill_process(*pid, Signal::KILL);
        }
    }
}

fn shell() -> Command {
    let mut command = Command::new("/bin/sh");
    command.env("ENV", "/dev/null");
    command.env("BASH_ENV", "/dev/null");
    command.env("LC_ALL", "C");
    command.env("PATH", "/usr/bin:/bin");
    command.env("FLEET_TICKET_ID", "must-be-overridden");
    command
}

async fn read_until(session: &PtySession, output: &mut Vec<u8>, marker: &[u8]) {
    timeout(DEADLINE, async {
        let mut chunk = [0; 1024];
        while !output.windows(marker.len()).any(|bytes| bytes == marker) {
            let count = session.read(&mut chunk).await.unwrap();
            assert!(count > 0, "PTY closed before marker: {output:?}");
            output.extend_from_slice(&chunk[..count]);
            assert!(output.len() < 64 * 1024, "fixture flooded the terminal");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "waiting for terminal bytes: {:?}",
            String::from_utf8_lossy(output)
        )
    });
}

async fn expect_eof(session: &PtySession) {
    let mut bytes = [0; 1024];
    timeout(DEADLINE, async {
        while session.read(&mut bytes).await.unwrap() > 0 {}
    })
    .await
    .expect("PTY eventually closes");
}

#[tokio::test]
async fn interactive_shell_exchanges_bytes_and_emits_nonzero_exit_code() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.arg("-i");
    command.env_remove("TERM");
    command.env("PS1", "afm10-ready> ");
    let session =
        PtySession::spawn("AFM-10-shell", command, PtySize::default(), bus.clone()).unwrap();

    let mut output = Vec::new();
    read_until(&session, &mut output, b"afm10-ready> ").await;
    timeout(DEADLINE, session.write_all(
        b"if test -t 0 && test -t 1 && test -t 2; then printf 'tty-ok\\n'; fi\nprintf 'ticket=%s\\n' \"$FLEET_TICKET_ID\"\nprintf 'stderr=merged\\n' >&2\nprintf 'term=%s\\n' \"$TERM\"\nexit 7\n",
    )).await.unwrap().unwrap();
    read_until(&session, &mut output, b"tty-ok\r\n").await;
    read_until(&session, &mut output, b"ticket=AFM-10-shell\r\n").await;
    read_until(&session, &mut output, b"stderr=merged\r\n").await;
    read_until(&session, &mut output, b"term=xterm-256color\r\n").await;
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-10-shell");
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 7 });
    expect_eof(&session).await;
    assert!(matches!(
        exits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    eprintln!(
        "Interactive shell used real TTY streams, received FLEET_TICKET_ID, and published exit code 7."
    );
}

#[tokio::test]
async fn tui_fixture_receives_escape_without_enter_and_returns_vt_bytes() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.env("TERM", "vt100");
    command.args([
        "-c",
        r#"
set -e
stty -icanon -echo min 1 time 0
printf 'term=%s\n\033[?1049h\033[2Jtui-ready\n' "$TERM"
set -- $(dd bs=1 count=1 2>/dev/null | od -An -tu1)
printf 'key=%s\n\033[?1049l' "$1"
"#,
    ]);
    let session = PtySession::spawn("AFM-10-tui", command, PtySize::default(), bus).unwrap();
    let mut output = Vec::new();
    read_until(
        &session,
        &mut output,
        b"term=vt100\r\n\x1b[?1049h\x1b[2Jtui-ready",
    )
    .await;
    tokio::join!(
        read_until(&session, &mut output, b"key=27\r\n\x1b[?1049l"),
        async {
            // Let the pending read yield on the current-thread runtime before
            // sending a single raw key, with no trailing newline.
            tokio::time::sleep(Duration::from_millis(10)).await;
            timeout(DEADLINE, session.write_all(b"\x1b"))
                .await
                .unwrap()
                .unwrap();
        },
    );
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-10-tui");
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 0 });
    expect_eof(&session).await;
    eprintln!(
        "TUI fixture entered alternate screen, received raw Escape byte 27, restored screen, and published exit code 0."
    );
}

#[tokio::test]
async fn real_vi_changes_screen_and_saves_file_over_the_pty() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixture.txt");
    fs::write(&path, "AFM10 fixture before\n").unwrap();
    let mut command = Command::new("/usr/bin/vi");
    command.current_dir(directory.path());
    command.env("LC_ALL", "C");
    command.env_remove("TERM");
    command.args(["-u", "NONE", "-i", "NONE", "-n", "--", "fixture.txt"]);
    let (bus, mut exits) = mpsc::unbounded_channel();
    let session = PtySession::spawn("vim", command, PtySize::default(), bus).unwrap();
    let mut output = Vec::new();
    read_until(&session, &mut output, b"AFM10 fixture before").await;
    // Ctrl-L forces a full redraw; a normal redraw might update just the
    // changed cells, not emit the whole replacement line contiguously.
    timeout(
        DEADLINE,
        session.write_all(b"ggccAFM10 fixture after\x1b\x0c"),
    )
    .await
    .unwrap()
    .unwrap();
    read_until(&session, &mut output, b"AFM10 fixture after").await;
    timeout(DEADLINE, session.write_all(b":wq\r"))
        .await
        .unwrap()
        .unwrap();
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.outcome, PtyExitOutcome::Exited { code: 0 });
    assert_eq!(fs::read_to_string(path).unwrap(), "AFM10 fixture after\n");
    expect_eof(&session).await;
    eprintln!(
        "Real vi rendered the original line, accepted a key-driven edit, saved it, and exited 0."
    );
}

#[test]
fn closing_a_backpressured_pty_write_does_not_starve_the_runtime() {
    // If the inner current-thread runtime spins, a separate process can still
    // time out and turn the regression into a bounded test failure.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "backpressured_write_fixture",
            "--nocapture",
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "PTY writer fixture failed: {status}");
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("PTY writer starved its current-thread runtime");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
#[ignore = "subprocess fixture with an external watchdog"]
async fn backpressured_write_fixture() {
    let temp = tempfile::tempdir().unwrap();
    let release = temp.path().join("exit-worker");
    let mut command = shell();
    command.args([
        "-c",
        r#"stty raw -echo; printf READY; while [ ! -f "$1" ]; do sleep 1; done"#,
        "fixture",
    ]);
    command.arg(&release);
    let (bus, mut exits) = mpsc::unbounded_channel();
    let session = PtySession::spawn("backpressure", command, PtySize::default(), bus).unwrap();
    read_until(&session, &mut Vec::new(), b"READY").await;
    let bytes = vec![b'x'; 512 * 1024];
    let write = session.write_all(&bytes);
    tokio::pin!(write);
    tokio::select! {
        result = &mut write => panic!("expected a pending write before closing the slave: {result:?}"),
        () = tokio::time::sleep(Duration::from_millis(40)) => (),
    }
    fs::write(release, []).unwrap();
    let error = timeout(Duration::from_secs(3), write)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(
        timeout(DEADLINE, exits.recv())
            .await
            .unwrap()
            .unwrap()
            .ticket_id,
        "backpressure"
    );
}

#[tokio::test]
async fn explicit_missing_cwd_never_falls_back_to_home() {
    let directory = tempfile::tempdir().unwrap();
    let mut command = Command::new("/bin/pwd");
    command.env("HOME", directory.path());
    command.current_dir(directory.path().join("removed-worktree"));
    let (bus, mut exits) = mpsc::unbounded_channel();
    let result = PtySession::spawn("missing-worktree", command, PtySize::default(), bus.clone());
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
    assert!(matches!(
        exits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn exec_error_after_executable_path_resolution_is_a_startup_error() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("missing-interpreter");
    fs::write(&path, "#!/nonexistent/afm10-shebang-interpreter\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let (bus, mut exits) = mpsc::unbounded_channel();
    let result = PtySession::spawn(
        "bad-exec",
        Command::new(&path),
        PtySize::default(),
        bus.clone(),
    );
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
    assert!(matches!(
        exits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn stalled_exit_consumer_still_receives_every_child_status() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let sessions: Vec<_> = (0..4)
        .map(|code| {
            let mut command = shell();
            command.args(["-c", &format!("exit {code}")]);
            PtySession::spawn(
                format!("ticket-{code}"),
                command,
                PtySize::default(),
                bus.clone(),
            )
            .unwrap()
        })
        .collect();
    for session in &sessions {
        expect_eof(session).await;
    }
    timeout(DEADLINE, async {
        while exits.len() < sessions.len() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut observed = Vec::new();
    for _ in sessions {
        let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
        let PtyExitOutcome::Exited { code } = event.outcome else {
            panic!("{event:?}")
        };
        assert_eq!(event.ticket_id, format!("ticket-{code}"));
        observed.push(code);
    }
    observed.sort_unstable();
    assert_eq!(observed, [0, 1, 2, 3]);
}

#[tokio::test]
async fn dropping_a_session_reaps_its_child_and_reports_termination() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args(["-c", "printf 'waiting-for-input\\n'; read value"]);
    let session = PtySession::spawn("AFM-10-drop", command, PtySize::default(), bus).unwrap();
    read_until(&session, &mut Vec::new(), b"waiting-for-input").await;
    drop(session);
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-10-drop");
    assert!(
        matches!(
            event.outcome,
            PtyExitOutcome::Exited { .. } | PtyExitOutcome::Signaled { .. }
        ),
        "{event:?}"
    );
}

#[tokio::test]
async fn pty_resize_request_signals_unix_child_and_keeps_terminal_bytes_intact() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args([
        "-c",
        r#"
trap 'printf "WINCH=%s\n" "$(stty size)"' WINCH
printf 'INITIAL=%s\n' "$(stty size)"
while :; do
    if IFS= read -r input && [ "$input" = 'done' ]; then
        printf 'AFTER_RESIZE\n'; exit 0
    fi
done
"#,
    ]);
    let session = PtySession::spawn("resize", command, PtySize::default(), bus).unwrap();
    let mut output = Vec::new();
    read_until(&session, &mut output, b"INITIAL=24 80").await;
    for request in [
        ClientRequest::PtyResize {
            ticket_id: "wrong".into(),
            rows: 35,
            cols: 103,
        },
        ClientRequest::PtyResize {
            ticket_id: "resize".into(),
            rows: 0,
            cols: 103,
        },
        ClientRequest::PtyResize {
            ticket_id: "resize".into(),
            rows: 35,
            cols: u16::MAX,
        },
    ] {
        assert_eq!(
            session.apply_resize(&request).await.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    timeout(
        DEADLINE,
        session.apply_resize(&ClientRequest::PtyResize {
            ticket_id: "resize".into(),
            rows: 35,
            cols: 103,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    read_until(&session, &mut output, b"WINCH=35 103").await;
    timeout(DEADLINE, session.write_all(b"done\n"))
        .await
        .unwrap()
        .unwrap();
    read_until(&session, &mut output, b"AFTER_RESIZE").await;
    assert_eq!(
        timeout(DEADLINE, exits.recv())
            .await
            .unwrap()
            .unwrap()
            .outcome,
        PtyExitOutcome::Exited { code: 0 }
    );
    eprintln!("Unix SIGWINCH observed: 24x80 -> 35x103, with intact post-resize I/O.");
}

#[tokio::test]
async fn spawn_error_does_not_emit_an_exit_for_a_nonexistent_child() {
    let (bus, mut exits) = mpsc::unbounded_channel();
    let command = Command::new("/nonexistent/afm10-test-program");
    assert!(PtySession::spawn("AFM-10-invalid", command, PtySize::default(), bus.clone()).is_err());
    assert!(matches!(
        exits.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn tc_43_01_sigterm_cooperative_grandchild_exits_gracefully_in_process_group() {
    let directory = tempfile::tempdir().unwrap();
    let clean = directory.path().join("grandchild-clean");
    let leader_file = directory.path().join("leader");
    let child_file = directory.path().join("child");
    let gc_ready = directory.path().join("grandchild-ready");
    let script = r#"
clean=$1
leader_file=$2
child_file=$3
gc_ready=$4
(
    trap 'printf clean > "$clean"; exit 0' TERM
    sleep 60 &
    printf ready > "$gc_ready.tmp" && mv "$gc_ready.tmp" "$gc_ready"
    wait
) &
descendant=$!
trap 'wait "$descendant"; exit 0' TERM
printf '%s\n' "$$" > "$leader_file"
printf '%s\n' "$descendant" > "$child_file"
printf 'READY\n'
wait "$descendant"
"#;
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args([
        "-c",
        script,
        "afm43",
        clean.to_str().unwrap(),
        leader_file.to_str().unwrap(),
        child_file.to_str().unwrap(),
        gc_ready.to_str().unwrap(),
    ]);
    let session =
        PtySession::spawn("AFM-43-coop", command, PtySize::default(), bus.clone()).unwrap();
    let mut output = Vec::new();
    read_until(&session, &mut output, b"READY").await;
    wait_for_file(&gc_ready).await;
    let leader = read_pid(&leader_file);
    let grandchild = read_pid(&child_file);
    let mut guard = PidGuard::new(leader);
    guard.extend(grandchild);

    // Dedicated process group: leader is the group leader and grandchild shares it.
    assert_eq!(getpgid(Some(leader)).unwrap(), leader);
    assert_eq!(getpgid(Some(grandchild)).unwrap(), leader);

    drop(session);

    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(
        event.outcome,
        PtyExitOutcome::Exited { code: 0 },
        "{event:?}"
    );

    assert!(clean.exists(), "grandchild clean file not created");
    assert_eq!(test_kill_process(leader), Err(Errno::SRCH));
    wait_for_process_gone(grandchild).await;
    guard.disarm();
}

#[cfg(unix)]
#[tokio::test]
async fn tc_43_02_sigterm_ignoring_grandchild_is_force_killed_after_grace_period() {
    let directory = tempfile::tempdir().unwrap();
    let leader_file = directory.path().join("leader");
    let child_file = directory.path().join("child");
    let script = r#"
trap '' TERM HUP
sleep 60 &
descendant=$!
printf '%s\n' "$$" > "$1"
printf '%s\n' "$descendant" > "$2"
printf 'READY\n'
wait
"#;
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args([
        "-c",
        script,
        "afm43",
        leader_file.to_str().unwrap(),
        child_file.to_str().unwrap(),
    ]);
    let session =
        PtySession::spawn("AFM-43-ignore", command, PtySize::default(), bus.clone()).unwrap();
    read_until(&session, &mut Vec::new(), b"READY").await;
    let leader = read_pid(&leader_file);
    let grandchild = read_pid(&child_file);
    let mut guard = PidGuard::new(leader);
    guard.extend(grandchild);

    // The grandchild genuinely ignores SIGTERM.
    kill_process(grandchild, Signal::TERM).unwrap();
    assert_eq!(
        test_kill_process(grandchild),
        Ok(()),
        "grandchild should be alive after TERM"
    );

    let before = Instant::now();
    drop(session);
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert!(
        before.elapsed() >= Duration::from_millis(250),
        "{:?} elapsed before reaper grace",
        before.elapsed()
    );
    assert_eq!(
        event.outcome,
        PtyExitOutcome::Signaled {
            signal: Signal::KILL.as_raw()
        },
        "{event:?}"
    );
    assert_eq!(test_kill_process(leader), Err(Errno::SRCH));
    wait_for_process_gone(grandchild).await;
    guard.disarm();
}

#[cfg(unix)]
#[tokio::test]
async fn tc_43_03_natural_leader_exit_reaps_surviving_grandchild_before_exit_event() {
    let directory = tempfile::tempdir().unwrap();
    let child_file = directory.path().join("child");
    let gc_ready = directory.path().join("grandchild-ready");
    let script = r#"
(trap '' TERM HUP; printf ready > "$2.tmp" && mv "$2.tmp" "$2"; exec sleep 60) &
descendant=$!
printf '%s\n' "$descendant" > "$1"
printf 'READY\n'
IFS= read -r _
exit 0
"#;
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args([
        "-c",
        script,
        "afm43",
        child_file.to_str().unwrap(),
        gc_ready.to_str().unwrap(),
    ]);
    let session = PtySession::spawn("AFM-43-natural", command, PtySize::default(), bus).unwrap();
    let mut output = Vec::new();
    read_until(&session, &mut output, b"READY").await;
    wait_for_file(&gc_ready).await;
    let grandchild = read_pid(&child_file);
    let mut guard = PidGuard::new(grandchild);
    timeout(DEADLINE, session.write_all(b"go\n"))
        .await
        .unwrap()
        .unwrap();

    // Keep `session` alive until the exit event arrives; natural leader exit must still
    // kill the surviving grandchild before emitting PtyExitEvent.
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(
        event.outcome,
        PtyExitOutcome::Exited { code: 0 },
        "{event:?}"
    );
    expect_eof(&session).await;
    wait_for_process_gone(grandchild).await;
    guard.disarm();
}

#[cfg(unix)]
#[tokio::test]
async fn tc_43_04_fast_leader_term_exit_still_kills_sigterm_ignoring_grandchild() {
    let directory = tempfile::tempdir().unwrap();
    let leader_file = directory.path().join("leader");
    let child_file = directory.path().join("child");
    let gc_ready = directory.path().join("grandchild-ready");
    let script = r#"
(trap '' TERM HUP; printf ready > "$3.tmp" && mv "$3.tmp" "$3"; exec sleep 60) &
descendant=$!
printf '%s\n' "$$" > "$1"
printf '%s\n' "$descendant" > "$2"
printf 'READY\n'
exec sleep 60
"#;
    let (bus, mut exits) = mpsc::unbounded_channel();
    let mut command = shell();
    command.args([
        "-c",
        script,
        "afm43",
        leader_file.to_str().unwrap(),
        child_file.to_str().unwrap(),
        gc_ready.to_str().unwrap(),
    ]);
    let session = PtySession::spawn("AFM-43-fast-term", command, PtySize::default(), bus).unwrap();
    read_until(&session, &mut Vec::new(), b"READY").await;
    wait_for_file(&gc_ready).await;
    let leader = read_pid(&leader_file);
    let grandchild = read_pid(&child_file);
    let mut guard = PidGuard::new(leader);
    guard.extend(grandchild);

    kill_process(grandchild, Signal::TERM).unwrap();
    assert_eq!(
        test_kill_process(grandchild),
        Ok(()),
        "grandchild should ignore SIGTERM"
    );

    drop(session);
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert!(
        matches!(
            event.outcome,
            PtyExitOutcome::Signaled { .. } | PtyExitOutcome::Exited { .. }
        ),
        "{event:?}"
    );
    assert_eq!(test_kill_process(leader), Err(Errno::SRCH));
    wait_for_process_gone(grandchild).await;
    guard.disarm();
}
