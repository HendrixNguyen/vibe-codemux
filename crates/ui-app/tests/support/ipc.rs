use std::ffi::{OsStr, OsString};
use std::io;
use std::time::Duration;

use core_protocol::{TaskTicket, TicketDiff, TicketLane, TicketTelemetry};
use daemon::local_ipc::{EventPublisher, IpcServer, RoutedRequest};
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
    let (requests_tx, requests) = mpsc::channel(1);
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
