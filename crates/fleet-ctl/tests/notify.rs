#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use core_protocol::{ClientRequest, ControlMessage, HookEvent};

#[test]
fn notify_sends_the_permission_to_the_selected_local_endpoint() {
    let directory = tempfile::tempdir().unwrap();
    let endpoint = directory.path().join("test socket.sock");
    let server = UnixListener::bind(&endpoint).unwrap();
    server.set_nonblocking(true).unwrap();
    let receive = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut stream = loop {
            match server.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no notify connection");
                    std::thread::sleep(Duration::from_millis(5));
                }
                result => panic!("unexpected accept result: {result:?}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(&mut stream).read_line(&mut line).unwrap();
        writeln!(
            stream,
            r#"{{"protocol_version":1,"event":"ticket_updated"}}"#
        )
        .unwrap();
        writeln!(stream, r#"{{"protocol_version":1,"response":"ok"}}"#).unwrap();
        serde_json::from_str::<ControlMessage<ClientRequest>>(&line).unwrap()
    });
    let mut process = Command::new(env!("CARGO_BIN_EXE_fleet-ctl"))
        .args(["notify", "--event", "Notification", "--hook-stdin"])
        .env("FLEET_TICKET_ID", "T-21")
        .env("FLEET_IPC_ENDPOINT", endpoint)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(
        br#"{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"private"}}"#,
    ).unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    assert_eq!(
        receive.join().unwrap(),
        ControlMessage::new(ClientRequest::HookNotify {
            ticket_id: "T-21".into(),
            hook: HookEvent::Notification {
                permission_reason: Some("Permission requested for Bash".into())
            },
        }),
    );
}
