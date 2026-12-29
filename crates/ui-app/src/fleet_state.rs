use std::collections::BTreeMap;
use std::ffi::OsString;

use core_protocol::{AuthSessionInfo, ProjectInfo, TaskTicket};
use dioxus::prelude::*;

use crate::daemon_launch::DaemonLaunchController;
use crate::ipc::{self, Update};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSnapshot {
    pub project: Option<ProjectInfo>,
    pub recent_projects: Vec<String>,
    pub revision: u64,
}

impl ProjectSnapshot {
    pub(crate) fn selected_revision(&self) -> Option<u64> {
        self.project
            .as_ref()
            .and((self.revision != 0).then_some(self.revision))
    }
}

/// Read-only signals owned by the app. Components should subscribe only to
/// the slice they render, using a memo to compare any derived data.
#[derive(Clone, Copy, PartialEq)]
pub struct FleetUiState {
    /// Starts false, turns true on connect, and returns to false on disconnect
    /// or when the subscriber exits.
    pub daemon_connected: ReadSignal<bool>,
    pub auth_session: ReadSignal<Option<AuthSessionInfo>>,
    pub project_snapshot: ReadSignal<Option<ProjectSnapshot>>,
    /// Advances on disconnect even if the UI renders after a subsequent reconnect.
    pub(crate) connection_generation: ReadSignal<u64>,
    /// The daemon's count of distinct live worktrees, independent of tickets and filters.
    /// Starts at zero, resets before each connection's replay, and returns to zero
    /// on disconnect or subscriber exit. The first replay event supplies the live count.
    pub active_worktree_count: ReadSignal<usize>,
    /// The latest ticket for each `TaskTicket::id`, in lexicographic ID order.
    /// Each changed `TicketUpdated` payload replaces its entry by ID.
    /// Identical payloads leave the signal untouched.
    ///
    /// Rows stay visible while disconnected. On reconnect the map clears and
    /// fills progressively as replay arrives. The protocol has no end-of-replay
    /// marker. Views that group by lane or priority apply their own ordering.
    pub tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
}

impl FleetUiState {
    pub fn project_ready(&self) -> bool {
        (self.daemon_connected)() && self.project_snapshot.read().is_some()
    }

    pub fn selected_project_revision(&self) -> Option<u64> {
        self.project_snapshot
            .read()
            .as_ref()
            .and_then(ProjectSnapshot::selected_revision)
    }

    pub(crate) fn peek_selected_revision(&self) -> Option<u64> {
        self.project_snapshot
            .peek()
            .as_ref()
            .and_then(ProjectSnapshot::selected_revision)
    }
}

/// Return `FLEET_IPC_ENDPOINT` when set, or the platform's
/// [default control endpoint](core_protocol::DEFAULT_CONTROL_ENDPOINT).
pub fn control_endpoint() -> OsString {
    ipc::resolve_endpoint(std::env::var_os(ipc::FLEET_IPC_ENDPOINT_ENV))
}

/// Call once at the app root. The hook uses the endpoint from its first call.
///
/// The subscriber is read-only. Submit `CreateTicket` on a separate one-shot
/// command connection and never retry the submission on reconnect.
pub fn use_fleet_ui_state(endpoint: OsString) -> FleetUiState {
    use_fleet_ui_state_inner(endpoint, None, None)
}

pub fn use_fleet_ui_state_with_launch(
    endpoint: OsString,
    launch: DaemonLaunchController,
) -> FleetUiState {
    use_fleet_ui_state_inner(endpoint, Some(launch), None)
}

pub(crate) fn use_fleet_ui_state_inner(
    endpoint: OsString,
    launch: Option<DaemonLaunchController>,
    on_ticket_removed: Option<EventHandler<String>>,
) -> FleetUiState {
    let mut daemon_connected = use_signal(|| false);
    let mut connection_generation = use_signal(|| 0_u64);
    let mut active_worktree_count = use_signal(|| 0);
    let mut auth_session = use_signal(|| None::<AuthSessionInfo>);
    let mut project_snapshot = use_signal(|| None::<ProjectSnapshot>);
    let mut tickets = use_signal(BTreeMap::new);

    use_coroutine(move |_: UnboundedReceiver<()>| {
        let endpoint = endpoint.clone();
        async move {
            let mut initial_failure = None;
            let subscription = if launch.is_some() {
                let (send, receive) = tokio::sync::oneshot::channel();
                initial_failure = Some(receive);
                ipc::subscribe_with_initial_failure(endpoint, Some(send))
            } else {
                ipc::subscribe(endpoint)
            };
            let mut updates = match subscription {
                Ok(updates) => updates,
                Err(error) => {
                    eprintln!("unable to start fleet-ui control subscriber: {error}");
                    return;
                }
            };
            let mut set_worktree_count = |count| {
                if *active_worktree_count.peek() != count {
                    active_worktree_count.set(count);
                }
            };
            loop {
                let update = tokio::select! {
                    // A queued connection supersedes any older failure notification.
                    biased;
                    update = updates.recv() => update,
                    result = async { initial_failure.as_mut().unwrap().await }, if initial_failure.is_some() => {
                        initial_failure = None;
                        if result.is_ok() && let Some(launch) = launch {
                            launch.initial_failure.call(());
                        }
                        continue;
                    }
                };
                match update {
                    Some(Update::Connected) => {
                        // The wire replays retained tickets without removals.
                        // Start fresh on each connection so expired IDs cannot
                        // linger when the daemon's replay set shrinks.
                        if !tickets.peek().is_empty() {
                            tickets.write().clear();
                        }
                        set_worktree_count(0);
                        project_snapshot.set(None);
                        auth_session.set(None);
                        daemon_connected.set(true);
                        if let Some(launch) = launch {
                            launch.connected.call(());
                        }
                    }
                    disconnected @ (Some(Update::Disconnected) | None) => {
                        project_snapshot.set(None);
                        auth_session.set(None);
                        *connection_generation.write() += 1;
                        daemon_connected.set(false);
                        if let Some(launch) = launch {
                            launch.disconnected.call(());
                        }
                        set_worktree_count(0);
                        if disconnected.is_none() {
                            break;
                        }
                    }
                    Some(Update::ActiveWorktreeCount(count)) => set_worktree_count(count),
                    Some(Update::ProjectChanged(project)) => {
                        let newer = project_snapshot
                            .peek()
                            .as_ref()
                            .is_none_or(|current| current.revision < project.revision);
                        if newer {
                            project_snapshot.set(Some(*project));
                        }
                    }
                    Some(Update::AuthSessionUpdated(session)) => {
                        if *auth_session.peek() != session {
                            auth_session.set(session);
                        }
                    }
                    Some(Update::TicketRemoved(id)) => {
                        tickets.write().remove(&id);
                        if let Some(on_ticket_removed) = on_ticket_removed {
                            on_ticket_removed.call(id);
                        }
                    }
                    Some(Update::Ticket(ticket)) => {
                        let ticket = *ticket;
                        if tickets.peek().get(&ticket.id) != Some(&ticket) {
                            tickets.write().insert(ticket.id.clone(), ticket);
                        }
                    }
                }
            }
        }
    });

    FleetUiState {
        daemon_connected: daemon_connected.into(),
        auth_session: auth_session.into(),
        project_snapshot: project_snapshot.into(),
        connection_generation: connection_generation.into(),
        active_worktree_count: active_worktree_count.into(),
        tickets: tickets.into(),
    }
}

/// Subscribe to one ticket by its stable ID. The memo invalidates consumers
/// only when that ticket changes.
///
/// List views can memoize the IDs with
/// `use_memo(move || state.tickets.read().keys().cloned().collect::<Vec<_>>())`
/// and key each row by its ID. With `use_ticket` in the rows, changing one
/// ticket's fields leaves the parent list and unrelated rows intact.
pub fn use_ticket(state: FleetUiState, id: String) -> Memo<Option<TaskTicket>> {
    use_memo(move || state.tickets.read().get(&id).cloned())
}
