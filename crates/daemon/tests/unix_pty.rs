#![cfg(unix)]

use std::time::Duration;

use daemon::pty::{CommandBuilder, PtyExitOutcome, PtySession, PtySize};
use tokio::sync::broadcast;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(8);

fn shell() -> CommandBuilder {
    let mut command = CommandBuilder::new("/bin/sh");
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
    let (bus, mut exits) = broadcast::channel(8);
    let mut command = shell();
    command.arg("-i");
    command.env("PS1", "afm10-ready> ");
    let session =
        PtySession::spawn("AFM-10-shell", command, PtySize::default(), bus.clone()).unwrap();

    let mut output = Vec::new();
    read_until(&session, &mut output, b"afm10-ready> ").await;
    timeout(DEADLINE, session.write_all(
        b"if test -t 0 && test -t 1 && test -t 2; then printf 'tty-ok\\n'; fi\nprintf 'ticket=%s\\n' \"$FLEET_TICKET_ID\"\nprintf 'stderr=merged\\n' >&2\nexit 7\n",
    )).await.unwrap().unwrap();
    read_until(&session, &mut output, b"tty-ok\r\n").await;
    read_until(&session, &mut output, b"ticket=AFM-10-shell\r\n").await;
    read_until(&session, &mut output, b"stderr=merged\r\n").await;
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-10-shell");
    assert_eq!(
        event.outcome,
        PtyExitOutcome::Exited {
            code: 7,
            signal: None
        }
    );
    expect_eof(&session).await;
    assert!(matches!(
        exits.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    eprintln!(
        "Interactive shell used real TTY streams, received FLEET_TICKET_ID, and published exit code 7."
    );
}

#[tokio::test]
async fn tui_fixture_receives_escape_without_enter_and_returns_vt_bytes() {
    let (bus, mut exits) = broadcast::channel(8);
    let mut command = shell();
    command.args([
        "-c",
        r#"
set -e
stty -icanon -echo min 1 time 0
printf '\033[?1049h\033[2Jtui-ready\n'
set -- $(dd bs=1 count=1 2>/dev/null | od -An -tu1)
printf 'key=%s\n\033[?1049l' "$1"
"#,
    ]);
    let session = PtySession::spawn("AFM-10-tui", command, PtySize::default(), bus).unwrap();
    let mut output = Vec::new();
    read_until(&session, &mut output, b"\x1b[?1049h\x1b[2Jtui-ready").await;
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
    assert_eq!(
        event.outcome,
        PtyExitOutcome::Exited {
            code: 0,
            signal: None
        }
    );
    expect_eof(&session).await;
    eprintln!(
        "TUI fixture entered alternate screen, received raw Escape byte 27, restored screen, and published exit code 0."
    );
}

#[tokio::test]
async fn dropping_a_session_reaps_its_child_and_reports_termination() {
    let (bus, mut exits) = broadcast::channel(8);
    let mut command = shell();
    command.args(["-c", "printf 'waiting-for-input\\n'; read value"]);
    let session = PtySession::spawn("AFM-10-drop", command, PtySize::default(), bus).unwrap();
    read_until(&session, &mut Vec::new(), b"waiting-for-input").await;
    drop(session);
    let event = timeout(DEADLINE, exits.recv()).await.unwrap().unwrap();
    assert_eq!(event.ticket_id, "AFM-10-drop");
    assert!(
        matches!(event.outcome, PtyExitOutcome::Exited { .. }),
        "{event:?}"
    );
}

#[tokio::test]
async fn spawn_error_does_not_emit_an_exit_for_a_nonexistent_child() {
    let (bus, mut exits) = broadcast::channel(8);
    let command = CommandBuilder::new("/nonexistent/afm10-test-program");
    assert!(PtySession::spawn("AFM-10-invalid", command, PtySize::default(), bus.clone()).is_err());
    assert!(matches!(
        exits.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}
