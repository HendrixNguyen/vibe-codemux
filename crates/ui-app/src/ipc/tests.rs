use std::collections::BTreeMap;

use core_protocol::{PtyExitOutcome, TicketDiff, TicketLane, TicketTelemetry};
use daemon::local_ipc::{EventPublisher, IpcServer, RoutedRequest};
use dioxus::prelude::ReadableExt;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use super::*;

const DEADLINE: Duration = Duration::from_secs(10);

fn ticket(number: usize, lane: TicketLane) -> TaskTicket {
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

struct TestServer {
    events: EventPublisher,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
    requests: mpsc::Receiver<RoutedRequest>,
}

impl TestServer {
    /// Stop the daemon and check that the subscriber sent no control requests.
    async fn shutdown(mut self) {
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

fn start_server(endpoint: &OsStr, seed: impl FnOnce(&EventPublisher)) -> TestServer {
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

async fn next(receiver: &mut mpsc::Receiver<Update>) -> Update {
    timeout(DEADLINE, receiver.recv())
        .await
        .expect("IPC update timed out")
        .expect("IPC subscriber stopped")
}

async fn snapshot(receiver: &mut mpsc::Receiver<Update>) -> BTreeMap<String, TaskTicket> {
    let mut result = BTreeMap::new();
    assert!(matches!(next(receiver).await, Update::Connected));
    for _ in 0..65 {
        let Update::Ticket(ticket) = next(receiver).await else {
            panic!("daemon disconnected during replay");
        };
        assert!(result.insert(ticket.id.clone(), *ticket).is_none());
    }
    result
}

fn populate(events: &EventPublisher) -> TaskTicket {
    for number in 0..64 {
        let ticket = ticket(number, TicketLane::Merged);
        let id = ticket.id.clone();
        events.publish_current_ticket(ticket).unwrap();
        events.complete_ticket(&id).unwrap();
    }
    let active = working_ticket(64);
    events.publish_current_ticket(active.clone()).unwrap();
    active
}

fn working_ticket(number: usize) -> TaskTicket {
    ticket(
        number,
        TicketLane::Working {
            activity_summary: None,
        },
    )
}

fn private_endpoint() -> (tempfile::TempDir, OsString) {
    let mut builder = tempfile::Builder::new();
    builder.prefix("afm27-");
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
        r"\\.\pipe\afm27-{}-{}",
        std::process::id(),
        temp.path().file_name().unwrap().to_string_lossy()
    )
    .into();
    (temp, endpoint)
}

#[cfg(unix)]
struct RawListener(UnixListener);

#[cfg(unix)]
impl RawListener {
    fn bind(endpoint: &OsStr) -> io::Result<Self> {
        UnixListener::bind(endpoint).map(Self)
    }

    async fn accept(&mut self) -> io::Result<UnixStream> {
        let (stream, _) = self.0.accept().await?;
        Ok(stream)
    }
}

#[cfg(windows)]
struct RawListener {
    endpoint: OsString,
    instance: NamedPipeServer,
}

#[cfg(windows)]
impl RawListener {
    fn bind(endpoint: &OsStr) -> io::Result<Self> {
        Ok(Self {
            endpoint: endpoint.to_os_string(),
            instance: ServerOptions::new()
                .first_pipe_instance(true)
                .create(endpoint)?,
        })
    }

    async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.instance.connect().await?;
        let next = ServerOptions::new().create(&self.endpoint)?;
        Ok(std::mem::replace(&mut self.instance, next))
    }
}

#[test]
fn backoff_doubles_to_cap_and_resets_only_after_stable_connection() {
    let mut backoff = Backoff::new();
    let delays: [Duration; 7] = std::array::from_fn(|_| backoff.next_delay());
    assert_eq!(
        delays,
        [100, 200, 400, 800, 1600, 2000, 2000].map(Duration::from_millis)
    );

    backoff.on_disconnect(Duration::from_millis(1500));
    assert_eq!(backoff.next_delay(), Duration::from_secs(2));
    backoff.on_disconnect(RECONNECT_MAX);
    assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    assert_eq!(backoff.next_delay(), Duration::from_millis(200));

    let mut fresh = Backoff::new();
    fresh.on_disconnect(Duration::ZERO);
    assert_eq!(fresh.next_delay(), Duration::from_millis(100));
}

#[tokio::test]
async fn reconnect_attempts_back_off_exponentially_and_reset_after_stable_connection() {
    let (_temp, endpoint) = private_endpoint();
    let mut listener = RawListener::bind(&endpoint).unwrap();
    let mut receiver = subscribe(endpoint).unwrap();

    let mut stream = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut accepted_at = Instant::now();
    for minimum in [100, 200, 400, 800].map(Duration::from_millis) {
        drop(stream);
        stream = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
        let next_at = Instant::now();
        let gap = next_at - accepted_at;
        assert!(
            gap >= minimum,
            "reconnect gap {gap:?} fell below {minimum:?}"
        );
        accepted_at = next_at;
    }

    tokio::time::sleep(RECONNECT_MAX + Duration::from_millis(200)).await;
    drop(stream);
    let dropped_at = Instant::now();
    let stream = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let gap = dropped_at.elapsed();
    assert!(
        gap < Duration::from_secs(1),
        "stable connection did not reset backoff, next reconnect took {gap:?}"
    );
    drop(stream);

    for _ in 0..6 {
        assert!(matches!(next(&mut receiver).await, Update::Connected));
        assert!(matches!(next(&mut receiver).await, Update::Disconnected));
    }
}

#[test]
fn named_pipe_path_validation_matches_daemon_rules() {
    for path in [r"\\.\pipe\agent-fleet", r"\\.\pipe\afm27-1-x"] {
        assert!(is_local_pipe_path(OsStr::new(path)), "rejected {path:?}");
    }
    for path in [
        r"\\.\pipe\",
        r"\\.\pipe\a\b",
        r"\\.\pipe\a/b",
        "\\\\.\\pipe\\a\0b",
        r"\\server\pipe\x",
        "/tmp/agent-fleet.sock",
        "",
    ] {
        assert!(!is_local_pipe_path(OsStr::new(path)), "accepted {path:?}");
    }
    #[cfg(windows)]
    assert!(is_local_pipe_path(OsStr::new(DEFAULT_CONTROL_ENDPOINT)));
}

#[cfg(windows)]
#[tokio::test]
async fn named_pipe_busy_is_retried_within_budget() {
    let (_temp, endpoint) = private_endpoint();
    let first = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)
        .unwrap();
    let _occupied = connect(&endpoint).await.unwrap();
    timeout(DEADLINE, first.connect()).await.unwrap().unwrap();

    let started = Instant::now();
    let error = connect(&endpoint).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() >= Duration::from_millis(90));

    let second_endpoint = endpoint.clone();
    let second = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let pipe = ServerOptions::new().create(second_endpoint).unwrap();
        timeout(DEADLINE, pipe.connect()).await.unwrap().unwrap();
        pipe
    });
    let _client = connect(&endpoint).await.unwrap();
    timeout(DEADLINE, second).await.unwrap().unwrap();
}

#[test]
fn endpoint_resolution_prefers_override_then_default() {
    assert_eq!(
        resolve_endpoint(None),
        OsString::from(DEFAULT_CONTROL_ENDPOINT)
    );
    assert_eq!(resolve_endpoint(Some("x".into())), "x");
    assert_eq!(FLEET_IPC_ENDPOINT_ENV, "FLEET_IPC_ENDPOINT");
}

#[tokio::test]
async fn reconnect_refreshes_sixty_five_unique_tickets_and_delivers_live_changes() {
    let (_temp, endpoint) = private_endpoint();
    let mut receiver = subscribe(endpoint.clone()).unwrap();
    let server = start_server(&endpoint, |events| {
        populate(events);
    });
    let initial = snapshot(&mut receiver).await;
    let mut active = initial["T-064"].clone();
    assert!(matches!(active.lane, TicketLane::Working { .. }));

    active.diff.added = 28;
    let changed_id = active.id.clone();
    // Exit notices do not overwrite the last known ticket state.
    server
        .events
        .publish(ServerEvent::PtyExited {
            ticket_id: changed_id.clone(),
            outcome: PtyExitOutcome::Exited { code: 0 },
        })
        .unwrap();
    server
        .events
        .publish_current_ticket(active.clone())
        .unwrap();
    let Update::Ticket(updated) = next(&mut receiver).await else {
        panic!("expected changed ticket");
    };
    assert_eq!(*updated, active);

    server.shutdown().await;
    assert!(matches!(next(&mut receiver).await, Update::Disconnected));

    let server = start_server(&endpoint, |events| {
        populate(events);
        events.publish_current_ticket(active.clone()).unwrap();
    });
    let replayed = snapshot(&mut receiver).await;
    assert_eq!(
        replayed.keys().collect::<Vec<_>>(),
        initial.keys().collect::<Vec<_>>()
    );
    assert_eq!(replayed[&changed_id], active);

    drop(receiver);
    server.shutdown().await;
}

#[tokio::test]
async fn frame_reader_distinguishes_version_mismatch_oversize_and_clean_eof() {
    let mut frame = Vec::new();
    let mut clean_eof = &b""[..];
    assert!(
        read_event(&mut clean_eof, &mut frame)
            .await
            .unwrap()
            .is_none()
    );

    let mut data = vec![b'a'; MAX_CONTROL_EVENT_BYTES + 1];
    data.push(b'\n');
    let mut oversized = data.as_slice();
    assert_eq!(
        read_event(&mut oversized, &mut frame)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(frame.len(), MAX_CONTROL_EVENT_BYTES);

    let mut unsupported = &b"{\"protocol_version\":42,\"event\":\"pty_exited\",\"ticket_id\":\"T-000\",\"outcome\":{\"type\":\"exited\",\"code\":0}}\n"[..];
    assert_eq!(
        read_event(&mut unsupported, &mut frame)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    let mut incomplete = &b"{}"[..];
    assert_eq!(
        read_event(&mut incomplete, &mut frame)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

mod ui_probe {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use dioxus::prelude::*;

    use crate::fleet_state::{FleetUiState, use_fleet_ui_state, use_ticket};

    use super::*;

    #[derive(Clone, Default)]
    pub(super) struct Probe {
        state: Rc<Cell<Option<FleetUiState>>>,
        pub(super) renders: Rc<RefCell<BTreeMap<String, usize>>>,
        pub(super) connection: Rc<RefCell<Vec<bool>>>,
    }

    fn root() -> Element {
        let probe = use_context::<Probe>();
        let state = use_fleet_ui_state(use_context::<OsString>());
        probe.state.set(Some(state));
        rsx! {
            Connection { state }
            TicketIds { state }
            Row { state, id: "T-000" }
            Row { state, id: "T-064" }
        }
    }

    #[component]
    fn TicketIds(state: FleetUiState) -> Element {
        let ids = use_memo(move || state.tickets.read().keys().cloned().collect::<Vec<_>>());
        let count = ids.read().len();
        rsx! { span { "{count}" } }
    }

    #[component]
    fn Connection(state: FleetUiState) -> Element {
        let connected = *state.daemon_connected.read();
        use_context::<Probe>()
            .connection
            .borrow_mut()
            .push(connected);
        let status = if connected {
            "Connected"
        } else {
            "Disconnected"
        };
        rsx! { span { "{status}" } }
    }

    #[component]
    fn Row(state: FleetUiState, id: String) -> Element {
        let probe = use_context::<Probe>();
        *probe.renders.borrow_mut().entry(id.clone()).or_default() += 1;
        let row = use_ticket(state, id);
        let added = row.read().as_ref().map_or(0, |ticket| ticket.diff.added);
        rsx! { div { "{added}" } }
    }

    pub(super) async fn render_until(mut condition: impl FnMut() -> bool, dom: &mut VirtualDom) {
        timeout(DEADLINE, async {
            while !condition() {
                dom.wait_for_work().await;
                let _ = dom.render_immediate_to_vec();
            }
        })
        .await
        .expect("UI state did not reach the expected value");
    }

    pub(super) fn mount(endpoint: OsString) -> (VirtualDom, Probe, FleetUiState) {
        let mut dom = VirtualDom::new(root);
        let probe = Probe::default();
        dom.provide_root_context(probe.clone());
        dom.provide_root_context(endpoint);
        dom.rebuild_in_place();
        let state = probe.state.get().unwrap();
        (dom, probe, state)
    }
}

use ui_probe::{mount, render_until};

#[tokio::test]
async fn dioxus_updates_the_affected_row_and_tracks_disconnect() {
    let (_temp, endpoint) = private_endpoint();
    let server = start_server(&endpoint, |events| {
        populate(events);
    });
    let (mut dom, probe, state) = mount(endpoint);
    render_until(
        || *state.daemon_connected.peek() && state.tickets.peek().len() == 65,
        &mut dom,
    )
    .await;

    let prior = probe.renders.borrow().clone();
    let mut active = state.tickets.peek()["T-064"].clone();
    active.diff.added = 42;
    server.events.publish_current_ticket(active).unwrap();
    render_until(|| state.tickets.peek()["T-064"].diff.added == 42, &mut dom).await;
    let _ = dom.render_immediate_to_vec();
    assert!(probe.renders.borrow()["T-064"] > prior["T-064"]);
    assert_eq!(probe.renders.borrow()["T-000"], prior["T-000"]);

    server.shutdown().await;
    render_until(|| !*state.daemon_connected.peek(), &mut dom).await;
}

#[tokio::test]
async fn dioxus_reconnect_flips_connection_clears_stale_ids_and_rehydrates_rows() {
    let (_temp, endpoint) = private_endpoint();
    let first = start_server(&endpoint, |events| {
        populate(events);
        events.publish_current_ticket(working_ticket(900)).unwrap();
    });
    let (mut dom, probe, state) = mount(endpoint.clone());
    render_until(
        || {
            let tickets = state.tickets.peek();
            *state.daemon_connected.peek() && tickets.len() == 66 && tickets.contains_key("T-900")
        },
        &mut dom,
    )
    .await;

    let connected_renders = probe.connection.borrow().len();
    first.shutdown().await;
    render_until(|| !*state.daemon_connected.peek(), &mut dom).await;
    assert_eq!(state.tickets.peek().len(), 66);

    let mut changed = working_ticket(64);
    changed.diff.added = 7;
    let second = start_server(&endpoint, |events| {
        populate(events);
        events.publish_current_ticket(changed.clone()).unwrap();
    });
    render_until(
        || {
            let tickets = state.tickets.peek();
            *state.daemon_connected.peek()
                && tickets.len() == 65
                && tickets.get("T-064") == Some(&changed)
        },
        &mut dom,
    )
    .await;
    let _ = dom.render_immediate_to_vec();

    assert!(!state.tickets.peek().contains_key("T-900"));
    let expected_ids: Vec<_> = (0..65).map(|n| format!("T-{n:03}")).collect();
    assert!(state.tickets.peek().keys().eq(expected_ids.iter()));
    assert!(
        probe.connection.borrow()[connected_renders..]
            .windows(2)
            .any(|pair| pair == [false, true])
    );
    assert_eq!(second.events.client_count(), 1);

    drop(dom);
    second.shutdown().await;
}
