use std::ffi::{OsStr, OsString};
use std::io;
use std::time::Duration;

use core_protocol::{
    AuthReadiness, ClientRequest, ControlMessage, ControlReply, MAX_CONTROL_EVENT_BYTES,
    MAX_CONTROL_REQUEST_BYTES, PROTOCOL_VERSION, ProjectHarness, ProjectInfo, ServerEvent,
    TaskTicket, TicketDiff, TicketLane, TicketTelemetry,
};
use daemon::local_ipc::{EventPublisher, IpcServer, RoutedRequest};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub const DEADLINE: Duration = Duration::from_secs(10);

pub fn ticket(number: usize, lane: TicketLane) -> TaskTicket {
    TaskTicket {
        id: format!("T-{number:03}"),
        title: format!("Ticket {number}"),
        harness_id: "codex".into(),
        branch_name: format!("work/{number}"),
        parent_id: None,
        worktree_path: None,
        detached: false,
        lane,
        diff: TicketDiff {
            added: 0,
            removed: 0,
            files_changed: 0,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.0,
            cache_hit_ratio: 0.0,
        },
    }
}

pub struct TestServer {
    pub events: EventPublisher,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
    requests: mpsc::Receiver<RoutedRequest>,
}

impl TestServer {
    #[allow(dead_code)]
    pub async fn next_request(&mut self) -> RoutedRequest {
        self.next_request_for("control request").await
    }

    pub async fn next_request_for(&mut self, context: &str) -> RoutedRequest {
        timeout(DEADLINE, self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {context}"))
            .unwrap_or_else(|| panic!("control server stopped while waiting for {context}"))
    }

    #[allow(dead_code)]
    pub async fn assert_quiet(&mut self) {
        assert!(
            timeout(Duration::from_millis(120), self.requests.recv())
                .await
                .is_err(),
            "unexpected control request"
        );
    }

    /// Stop the daemon and check that the subscriber sent no control requests.
    pub async fn shutdown(mut self) {
        self.stop.send(()).unwrap();
        timeout(DEADLINE, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            self.requests.try_recv().is_err(),
            "UI subscriber must never send a control request"
        );
    }
}

pub fn start_server(endpoint: &OsStr, seed: impl FnOnce(&EventPublisher)) -> TestServer {
    let server = IpcServer::bind(endpoint).unwrap();
    let events = server.publisher();
    seed(&events);
    let (stop, stopped) = oneshot::channel();
    let (requests_tx, requests) = mpsc::channel(16);
    let shutdown = async {
        let _ = stopped.await;
    };
    let task = tokio::spawn(server.run_with_requests(shutdown, Some(requests_tx)));
    TestServer {
        events,
        stop,
        task,
        requests,
    }
}

pub fn private_endpoint() -> (tempfile::TempDir, OsString) {
    let mut builder = tempfile::Builder::new();
    builder.prefix("fleet-ui-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let temp = builder.tempdir().unwrap();
    #[cfg(unix)]
    let endpoint = temp.path().join("ipc.sock").into_os_string();
    #[cfg(windows)]
    let endpoint: OsString = format!(
        r"\\.\pipe\fleet-ui-{}-{}",
        std::process::id(),
        temp.path().file_name().unwrap().to_string_lossy()
    )
    .into();
    (temp, endpoint)
}

// Each integration test crate imports this shared fixture module independently.
#[allow(dead_code)]
pub fn project_info(name: &str, base: &str) -> ProjectInfo {
    let path = if cfg!(windows) {
        format!(r"C:\{name}")
    } else {
        format!("/{name}")
    };
    ProjectInfo {
        path,
        name: name.into(),
        branch: Some(base.into()),
        default_base_branch: base.into(),
        base_branches: vec![base.into()],
        harnesses: [(
            "codex".into(),
            ProjectHarness {
                binary: "codex".into(),
                available: true,
                supports_headless: true,
                auth_readiness: AuthReadiness::Unknown,
                supports_in_app_login: false,
            },
        )]
        .into(),
    }
}

#[allow(dead_code)]
pub fn project_event(
    project: Option<ProjectInfo>,
    recent_projects: Vec<String>,
    revision: u64,
) -> ServerEvent {
    ServerEvent::ProjectChanged {
        project,
        recent_projects,
        revision,
    }
}

#[cfg(unix)]
type Client = tokio::net::UnixStream;
#[cfg(windows)]
type Client = tokio::net::windows::named_pipe::NamedPipeClient;

#[allow(dead_code)]
pub async fn connect_client(endpoint: &OsStr, deadline: Duration) -> io::Result<Client> {
    #[cfg(unix)]
    let connect = Client::connect(endpoint);
    #[cfg(windows)]
    let connect = async {
        let options = tokio::net::windows::named_pipe::ClientOptions::new();
        loop {
            match options.open(endpoint) {
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    };
    timeout(deadline, connect).await?
}

async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<serde_json::Value> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_CONTROL_EVENT_BYTES as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    if bytes.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete control frame",
        ));
    }
    let frame: serde_json::Value = serde_json::from_slice(&bytes)?;
    if frame["protocol_version"] != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected control protocol version",
        ));
    }
    Ok(frame)
}

#[allow(dead_code)]
pub async fn read_event(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<ServerEvent> {
    Ok(serde_json::from_value::<ControlMessage<ServerEvent>>(read_frame(reader).await?)?.payload)
}

#[allow(dead_code)]
pub async fn send_command(
    endpoint: &OsStr,
    request: &ClientRequest,
    deadline: Duration,
) -> io::Result<ControlReply> {
    timeout(deadline, async {
        let mut bytes = serde_json::to_vec(&ControlMessage::new(request))?;
        if bytes.len() > MAX_CONTROL_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "oversized control request",
            ));
        }
        bytes.push(b'\n');
        let mut client = connect_client(endpoint, deadline).await?;
        client.write_all(&bytes).await?;
        let mut reader = BufReader::new(client);
        loop {
            let frame = read_frame(&mut reader).await?;
            if frame.get("response").is_some() {
                return Ok(serde_json::from_value::<ControlMessage<ControlReply>>(frame)?.payload);
            }
            serde_json::from_value::<ControlMessage<ServerEvent>>(frame)?;
        }
    })
    .await?
}
