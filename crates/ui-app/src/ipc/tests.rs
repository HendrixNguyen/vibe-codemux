use std::collections::BTreeMap;
use std::time::Duration;

use core_protocol::{PtyExitOutcome, TicketDiff, TicketLane, TicketTelemetry};
use daemon::local_ipc::{EventPublisher, IpcServer};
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

fn start_server(
    endpoint: &OsStr,
    seed: impl FnOnce(&EventPublisher),
) -> (
    EventPublisher,
    oneshot::Sender<()>,
    JoinHandle<io::Result<()>>,
) {
    let server = IpcServer::bind(endpoint).unwrap();
    let events = server.publisher();
    seed(&events);
    let (shutdown, stopped) = oneshot::channel();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    (events, shutdown, task)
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
    let active = ticket(
        64,
        TicketLane::Working {
            activity_summary: None,
        },
    );
    events.publish_current_ticket(active.clone()).unwrap();
    active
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

#[tokio::test]
async fn reconnect_refreshes_sixty_five_unique_tickets_and_delivers_live_changes() {
    let (_temp, endpoint) = private_endpoint();
    let mut receiver = subscribe(endpoint.clone()).unwrap();
    let (events, stop, server) = start_server(&endpoint, |events| {
        populate(events);
    });
    let initial = snapshot(&mut receiver).await;
    let mut active = initial["T-064"].clone();
    assert!(matches!(active.lane, TicketLane::Working { .. }));

    active.diff.added = 28;
    let changed_id = active.id.clone();
    // Exit notices do not overwrite the last known ticket state.
    events
        .publish(ServerEvent::PtyExited {
            ticket_id: changed_id.clone(),
            outcome: PtyExitOutcome::Exited { code: 0 },
        })
        .unwrap();
    events.publish_current_ticket(active.clone()).unwrap();
    let Update::Ticket(updated) = next(&mut receiver).await else {
        panic!("expected changed ticket");
    };
    assert_eq!(*updated, active);

    stop.send(()).unwrap();
    timeout(DEADLINE, server).await.unwrap().unwrap().unwrap();
    assert!(matches!(next(&mut receiver).await, Update::Disconnected));

    let (_, stop, server) = start_server(&endpoint, |events| {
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
    stop.send(()).unwrap();
    timeout(DEADLINE, server).await.unwrap().unwrap().unwrap();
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

#[tokio::test]
async fn dioxus_updates_the_affected_row_and_tracks_disconnect() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use dioxus::prelude::*;

    use crate::fleet_state::{FleetUiState, use_fleet_ui_state, use_ticket};

    #[derive(Clone, Default)]
    struct Probe {
        state: Rc<Cell<Option<FleetUiState>>>,
        renders: Rc<RefCell<BTreeMap<String, usize>>>,
    }

    fn root() -> Element {
        let probe = use_context::<Probe>();
        let state = use_fleet_ui_state(use_context::<OsString>());
        probe.state.set(Some(state));
        rsx! {
            Connection { state }
            Row { state, id: "T-000" }
            Row { state, id: "T-064" }
        }
    }

    #[component]
    fn Connection(state: FleetUiState) -> Element {
        let status = if *state.daemon_connected.read() {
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

    async fn render_until(mut condition: impl FnMut() -> bool, dom: &mut VirtualDom) {
        timeout(DEADLINE, async {
            while !condition() {
                dom.wait_for_work().await;
                let _ = dom.render_immediate_to_vec();
            }
        })
        .await
        .expect("UI state did not reach the expected value");
    }

    let (_temp, endpoint) = private_endpoint();
    let (events, stop, server) = start_server(&endpoint, |events| {
        populate(events);
    });
    let mut dom = VirtualDom::new(root);
    let probe = Probe::default();
    dom.provide_root_context(probe.clone());
    dom.provide_root_context(endpoint);
    dom.rebuild_in_place();
    let state = probe.state.get().unwrap();
    render_until(
        || *state.daemon_connected.peek() && state.tickets.peek().len() == 65,
        &mut dom,
    )
    .await;

    let prior = probe.renders.borrow().clone();
    let mut active = state.tickets.peek()["T-064"].clone();
    active.diff.added = 42;
    events.publish_current_ticket(active).unwrap();
    render_until(|| state.tickets.peek()["T-064"].diff.added == 42, &mut dom).await;
    let _ = dom.render_immediate_to_vec();
    assert!(probe.renders.borrow()["T-064"] > prior["T-064"]);
    assert_eq!(probe.renders.borrow()["T-000"], prior["T-000"]);

    stop.send(()).unwrap();
    timeout(DEADLINE, server).await.unwrap().unwrap().unwrap();
    render_until(|| !*state.daemon_connected.peek(), &mut dom).await;
}
