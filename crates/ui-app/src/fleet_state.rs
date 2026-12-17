use std::collections::BTreeMap;
use std::ffi::OsString;

use core_protocol::TaskTicket;
use dioxus::prelude::*;

use crate::ipc::{self, Update};

/// Read-only signals owned by the app. Components should subscribe only to
/// the slice they render, using a memo to compare any derived data.
#[derive(Clone, Copy, PartialEq)]
pub struct FleetUiState {
    /// Starts false, turns true on connect, and returns to false on disconnect
    /// or when the subscriber exits.
    pub daemon_connected: ReadSignal<bool>,
    /// The latest ticket for each `TaskTicket::id`, in lexicographic ID order.
    /// Each changed `TicketUpdated` payload replaces its entry by ID.
    /// Identical payloads leave the signal untouched.
    ///
    /// Rows stay visible while disconnected. On reconnect the map clears and
    /// fills progressively as replay arrives. The protocol has no end-of-replay
    /// marker. Views that group by lane or priority apply their own ordering.
    pub tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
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
    let mut daemon_connected = use_signal(|| false);
    let mut tickets = use_signal(BTreeMap::new);

    use_coroutine(move |_: UnboundedReceiver<()>| {
        let endpoint = endpoint.clone();
        async move {
            let mut updates = match ipc::subscribe(endpoint) {
                Ok(updates) => updates,
                Err(error) => {
                    eprintln!("unable to start fleet-ui control subscriber: {error}");
                    return;
                }
            };
            while let Some(update) = updates.recv().await {
                match update {
                    Update::Connected => {
                        // The wire replays retained tickets without removals.
                        // Start fresh on each connection so expired IDs cannot
                        // linger when the daemon's replay set shrinks.
                        if !tickets.peek().is_empty() {
                            tickets.write().clear();
                        }
                        daemon_connected.set(true);
                    }
                    Update::Disconnected => daemon_connected.set(false),
                    Update::Ticket(ticket) => {
                        let ticket = *ticket;
                        if tickets.peek().get(&ticket.id) != Some(&ticket) {
                            tickets.write().insert(ticket.id.clone(), ticket);
                        }
                    }
                }
            }
            daemon_connected.set(false);
        }
    });

    FleetUiState {
        daemon_connected: daemon_connected.into(),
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
