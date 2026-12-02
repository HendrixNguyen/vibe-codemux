#![cfg(any(unix, windows))]

use std::ffi::{OsStr, OsString};
use std::io;
use std::time::Duration;

use core_protocol::{
    ControlMessage, ServerEvent, TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use daemon::local_ipc::{EventPublisher, IpcServer, MAX_EVENT_BYTES};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use tokio::net::UnixStream as Client;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as Client};

const DEADLINE: Duration = Duration::from_secs(5);

struct Endpoint {
    name: OsString,
    _directory: tempfile::TempDir,
}

impl Endpoint {
    fn private() -> Self {
        let mut builder = tempfile::Builder::new();
        builder.prefix("afm9-");
        #[cfg(unix)]
        builder.permissions(std::fs::Permissions::from_mode(0o700));
        let directory = builder.tempdir().unwrap();
        #[cfg(unix)]
        let name = directory.path().join("ipc.sock").into_os_string();
        #[cfg(windows)]
        let name = format!(
            r"\\.\pipe\afm9-test-{}-{}",
            std::process::id(),
            directory.path().file_name().unwrap().to_string_lossy()
        )
        .into();
        Self {
            name,
            _directory: directory,
        }
    }
}

fn daemon_command(endpoint: &Endpoint, state: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_fleet-daemon"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--ipc-endpoint")
        .arg(&endpoint.name);
    command
}

#[tokio::test]
async fn occupied_endpoint_prevents_readiness_and_releases_instance_lock() {
    let endpoint = Endpoint::private();
    let state = endpoint._directory.path().join("daemon-state");
    let existing = IpcServer::bind(&endpoint.name).unwrap();
    let failed = daemon_command(&endpoint, &state)
        .args(["--run-for", "0"])
        .output()
        .unwrap();
    assert!(
        !failed.status.success() && failed.stdout.is_empty(),
        "{failed:?}"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("cannot bind IPC endpoint"),
        "{failed:?}"
    );
    assert!(daemon::Lifecycle::try_acquire(&state).unwrap().is_some());

    drop(existing);
    let restart = daemon_command(&endpoint, &state)
        .args(["--foreground", "--run-for", "0"])
        .output()
        .unwrap();
    assert!(restart.status.success(), "{restart:?}");
    assert!(String::from_utf8_lossy(&restart.stdout).contains("event=ready pid="));
}

fn event(title: &str) -> ServerEvent {
    ServerEvent::TicketUpdated {
        ticket: TaskTicket {
            id: "AFM-9".into(),
            parent_id: None,
            title: title.into(),
            harness_id: "codex".into(),
            branch_name: "afm-9/local-ipc".into(),
            lane: TicketLane::Working {
                activity_summary: None,
            },
            diff: TicketDiff {
                added: 0,
                removed: 0,
                files_changed: 0,
            },
            telemetry: TicketTelemetry {
                cost_usd: 0.0,
                cache_hit_ratio: 0.0,
            },
        },
    }
}

async fn connect(name: &OsStr) -> BufReader<Client> {
    #[cfg(unix)]
    let stream = Client::connect(name).await;
    #[cfg(windows)]
    let stream = timeout(DEADLINE, async {
        loop {
            match ClientOptions::new().open(name) {
                // ERROR_PIPE_BUSY while the listener creates the next instance.
                Err(error) if error.raw_os_error() == Some(231) => {
                    sleep(Duration::from_millis(5)).await;
                }
                result => break result,
            }
        }
    })
    .await
    .expect("named pipe instance available");
    BufReader::new(stream.unwrap())
}

async fn wait_for_clients(publisher: &EventPublisher, expected: usize) {
    timeout(DEADLINE, async {
        while publisher.client_count() != expected {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("connected client count");
}

async fn receive(client: &mut BufReader<Client>, event: &ServerEvent) {
    let mut line = String::new();
    timeout(DEADLINE, client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(line.ends_with('\n'));
    assert_eq!(
        serde_json::from_str::<ControlMessage<ServerEvent>>(&line).unwrap(),
        ControlMessage::new(event.clone())
    );
}

fn start(server: IpcServer) -> (oneshot::Sender<()>, JoinHandle<io::Result<()>>) {
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    (stop, task)
}

async fn stop_server(stop: oneshot::Sender<()>, task: JoinHandle<io::Result<()>>) {
    stop.send(()).unwrap();
    timeout(DEADLINE, task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn three_clients_receive_versioned_events_and_a_disconnect_does_not_stall_broadcast() {
    let endpoint = Endpoint::private();
    let server = IpcServer::bind(&endpoint.name).unwrap();
    assert!(IpcServer::bind(&endpoint.name).is_err());
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&endpoint.name)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let publisher = server.publisher();
    assert_eq!(publisher.publish(event("before connect")).unwrap(), 0);
    let (stop, task) = start(server);

    let (mut first, mut second, mut third) = tokio::join!(
        connect(&endpoint.name),
        connect(&endpoint.name),
        connect(&endpoint.name)
    );
    wait_for_clients(&publisher, 3).await;
    let initial = event("first line\nsecond line: Tiếng Việt");
    let next = event("second event in the same stream");
    assert_eq!(publisher.publish(initial.clone()).unwrap(), 3);
    assert_eq!(publisher.publish(next.clone()).unwrap(), 3);
    for event in [&initial, &next] {
        tokio::join!(
            receive(&mut first, event),
            receive(&mut second, event),
            receive(&mut third, event)
        );
    }
    eprintln!("Three clients decoded both AFM-3 events in order.");
    drop(second);
    wait_for_clients(&publisher, 2).await;

    let update = event("after disconnect");
    assert_eq!(publisher.publish(update.clone()).unwrap(), 2);
    tokio::join!(receive(&mut first, &update), receive(&mut third, &update));
    eprintln!("Both remaining clients decoded the next event after one disconnected.");

    stop_server(stop, task).await;
    assert_eq!(
        timeout(DEADLINE, first.read_u8())
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        timeout(DEADLINE, third.read_u8())
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(publisher.client_count(), 0);
    drop((first, third));
    #[cfg(unix)]
    assert!(!std::path::Path::new(&endpoint.name).exists());
    assert!(IpcServer::bind(&endpoint.name).is_ok());
    eprintln!("Shutdown closed the clients and released the endpoint.");
}

#[tokio::test]
async fn oversized_event_is_rejected_and_slow_reader_is_disconnected() {
    let endpoint = Endpoint::private();
    let server = IpcServer::bind(&endpoint.name).unwrap();
    let publisher = server.publisher();
    let (stop, task) = start(server);
    let (_slow, mut fast) = tokio::join!(connect(&endpoint.name), connect(&endpoint.name));
    wait_for_clients(&publisher, 2).await;

    let overhead = serde_json::to_vec(&ControlMessage::new(event("")))
        .unwrap()
        .len();
    let full_size = "x".repeat(MAX_EVENT_BYTES - overhead);
    let too_large = event(&(full_size.clone() + "x"));
    assert_eq!(
        publisher.publish(too_large).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let update = event(&full_size);
    for _ in 0..64 {
        publisher.publish(update.clone()).unwrap();
        receive(&mut fast, &update).await;
        if publisher.client_count() == 1 {
            break;
        }
    }
    wait_for_clients(&publisher, 1).await;
    let tail = event("after slow reader eviction");
    assert_eq!(publisher.publish(tail.clone()).unwrap(), 1);
    receive(&mut fast, &tail).await;
    stop_server(stop, task).await;
}

#[cfg(feature = "ipc-demo")]
#[tokio::test]
async fn detached_daemon_publishes_to_three_clients_and_stops_cleanly() {
    struct Running<'a>(&'a Endpoint, std::path::PathBuf);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            let _ = daemon_command(self.0, &self.1).arg("--stop").output();
        }
    }

    let endpoint = Endpoint::private();
    let daemon = Running(&endpoint, endpoint._directory.path().join("daemon-state"));
    let launch = daemon_command(&endpoint, &daemon.1)
        .args(["--ipc-demo", "--run-for", "20"])
        .output()
        .unwrap();
    assert!(launch.status.success(), "{launch:?}");
    assert!(String::from_utf8_lossy(&launch.stdout).contains("event=ready pid="));

    let (mut first, mut second, mut third) = tokio::join!(
        connect(&endpoint.name),
        connect(&endpoint.name),
        connect(&endpoint.name)
    );
    let ready = event("IPC demo: three clients connected");
    tokio::join!(
        receive(&mut first, &ready),
        receive(&mut second, &ready),
        receive(&mut third, &ready)
    );
    eprintln!("Real daemon delivered a versioned fixture event to three clients.");
    drop(second);
    let after = event("IPC demo: one client disconnected");
    tokio::join!(receive(&mut first, &after), receive(&mut third, &after));
    eprintln!("Both remaining clients received the update after disconnect.");

    let stop = daemon_command(&endpoint, &daemon.1)
        .arg("--stop")
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert!(String::from_utf8_lossy(&stop.stdout).contains("event=shutdown_requested"));
    for client in [&mut first, &mut third] {
        let result = timeout(DEADLINE, client.read_u8()).await.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
    drop((first, third));
    timeout(DEADLINE, async {
        loop {
            if daemon::Lifecycle::try_acquire(&daemon.1).unwrap().is_some() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    #[cfg(unix)]
    assert!(!std::path::Path::new(&endpoint.name).exists());
    assert!(IpcServer::bind(&endpoint.name).is_ok());
    eprintln!("Daemon shutdown closed both clients and released the endpoint and instance lock.");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_cleanup_preserves_existing_files_and_a_replacement_socket() {
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let endpoint = Endpoint::private();
    let path = Path::new(&endpoint.name);
    let lock_path = path.with_extension("sock.lock");
    let unrelated = path.with_extension("unrelated");
    fs::write(&unrelated, "unchanged").unwrap();
    std::os::unix::fs::symlink(&unrelated, &lock_path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "unchanged");
    fs::remove_file(lock_path).unwrap();

    fs::write(path, "existing file").unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "existing file");
    fs::remove_file(path).unwrap();

    std::os::unix::fs::symlink(endpoint._directory.path(), path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert!(fs::symlink_metadata(path).unwrap().file_type().is_symlink());
    fs::remove_file(path).unwrap();

    let live = UnixListener::bind(path).unwrap();
    assert!(IpcServer::bind(path).is_err());
    assert!(path.exists());
    drop(live);

    // A stale socket that was not created by fleet is not ours to reclaim.
    assert!(IpcServer::bind(path).is_err());
    assert!(path.exists());
    fs::remove_file(path).unwrap();

    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "unix_crash_fixture"])
        .env("AFM9_CRASH_FIXTURE_ENDPOINT", path)
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(path.exists(), "forced exit left the socket behind");

    let server = IpcServer::bind(path).unwrap();
    fs::remove_file(path).unwrap();
    let _replacement = UnixListener::bind(path).unwrap();
    server.run(async {}).await.unwrap();
    assert!(path.exists());
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "subprocess fixture"]
async fn unix_crash_fixture() {
    let Some(path) = std::env::var_os("AFM9_CRASH_FIXTURE_ENDPOINT") else {
        return;
    };
    let _server = IpcServer::bind(path).unwrap();
    // Exit without running destructors, like a daemon crash after binding.
    std::process::exit(0);
}
