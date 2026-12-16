use std::collections::BTreeMap;
use std::ffi::OsString;

use core_protocol::TaskTicket;
use dioxus::prelude::*;

use crate::ipc::{self, Update};

/// Read-only signals owned by the app. Components should subscribe only to
/// the slice they render, using a memo to compare any derived data.
#[derive(Clone, Copy, PartialEq)]
pub struct FleetUiState {
    pub daemon_connected: ReadSignal<bool>,
    pub tickets: ReadSignal<BTreeMap<String, TaskTicket>>,
}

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

/// Read one row by its stable ID. The caller should key the row by that ID.
pub fn use_ticket(state: FleetUiState, id: String) -> Memo<Option<TaskTicket>> {
    use_memo(move || state.tickets.read().get(&id).cloned())
}
