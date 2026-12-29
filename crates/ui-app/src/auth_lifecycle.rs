use std::ffi::OsString;

use core_protocol::{AuthSessionInfo, AuthSessionState, RequestError};
use dioxus::prelude::*;

use crate::{
    auth_modal::{
        AuthCommandError, format_auth_error, start_auth_session_from_ui, stop_auth_session_from_ui,
    },
    fleet_state::FleetUiState,
};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AuthOverlay {
    pub(crate) session: AuthSessionInfo,
    pub(crate) generation: u64,
}

impl AuthOverlay {
    fn identity(&self) -> SessionIdentity {
        SessionIdentity {
            id: self.session.session_id.clone(),
            generation: self.generation,
        }
    }

    fn running(&self) -> bool {
        self.session.state == AuthSessionState::Running
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SessionIdentity {
    id: String,
    generation: u64,
}

#[derive(Clone, Copy)]
enum StopError {
    Cleanup,
    Disconnected,
    Command(AuthCommandError),
}

impl StopError {
    fn message(self) -> &'static str {
        match self {
            Self::Cleanup => "The daemon could not confirm sign-in terminal cleanup.",
            Self::Disconnected => {
                "Disconnected from the daemon. Reconnect to resume an active sign-in."
            }
            Self::Command(error) => format_auth_error(&error),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct AuthState {
    pub(crate) overlay: Signal<Option<AuthOverlay>>,
    pub(crate) starting: Signal<Option<String>>,
    pub(crate) start_error: Signal<Option<String>>,
    stop_error: Signal<Option<StopError>>,
    stopping: Signal<Option<SessionIdentity>>,
    dismissed_during_start: Signal<Vec<SessionIdentity>>,
}

impl AuthState {
    pub(crate) fn stopping(self, overlay: &AuthOverlay) -> bool {
        self.stopping.read().as_ref() == Some(&overlay.identity())
    }

    pub(crate) fn stop_error(self) -> Option<String> {
        (self.stop_error)().map(|error| error.message().into())
    }

    fn show(mut self, overlay: AuthOverlay, opened: Callback<()>) {
        let same = self
            .overlay
            .peek()
            .as_ref()
            .is_some_and(|current| current.identity() == overlay.identity());
        if !same || !overlay.running() {
            self.stopping.set(None);
            if !same || !matches!(*self.stop_error.peek(), Some(StopError::Cleanup)) {
                self.stop_error.set(None);
            }
        }
        if !same {
            opened.call(());
        }
        self.overlay.set(Some(overlay));
    }
}

pub(crate) fn use_auth_state() -> AuthState {
    AuthState {
        overlay: use_signal(|| None),
        starting: use_signal(|| None),
        start_error: use_signal(|| None),
        stop_error: use_signal(|| None),
        stopping: use_signal(|| None),
        dismissed_during_start: use_signal(Vec::new),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct AuthActions {
    pub(crate) start: Callback<String>,
    pub(crate) stop: Callback<String>,
    pub(crate) dismiss: Callback<()>,
}

pub(crate) fn use_auth_lifecycle(
    mut state: AuthState,
    fleet: FleetUiState,
    endpoint: OsString,
    can_start: Callback<(), bool>,
    opened: Callback<()>,
    closed: Callback<()>,
) -> AuthActions {
    let dismiss = use_callback(move |()| {
        let previous = state.overlay.peek().as_ref().map(AuthOverlay::identity);
        if state.starting.peek().is_some()
            && let Some(previous) = &previous
        {
            state.dismissed_during_start.write().push(previous.clone());
        }
        state.stopping.set(None);
        state.stop_error.set(None);
        if let Some(next) = latest_overlay(fleet)
            .filter(|next| next.running() && previous.as_ref() != Some(&next.identity()))
        {
            state.show(next, opened);
        } else {
            state.overlay.set(None);
            closed.call(());
        }
    });

    use_effect(move || {
        let connected = (fleet.daemon_connected)();
        let generation = (fleet.connection_generation)();
        let wire = (fleet.auth_session)();
        let local = state.overlay.peek().clone();
        if let Some(mut local) = local.clone()
            && local.running()
            && (!connected || generation != local.generation)
        {
            local.session.state = AuthSessionState::Exited { exit_code: None };
            state.show(local, opened);
            state.stop_error.set(Some(StopError::Disconnected));
        }
        if let Some(session) = wire.filter(|_| connected) {
            let next = AuthOverlay {
                session,
                generation,
            };
            let adopt = next.running() && local.is_none();
            let same = local
                .as_ref()
                .is_some_and(|local| local.identity() == next.identity());
            if (adopt || same) && state.overlay.peek().as_ref() != Some(&next) {
                state.show(next, opened);
            }
        }
    });

    let start = use_callback({
        let endpoint = endpoint.clone();
        move |harness_id: String| {
            if !can_start.call(())
                || state.starting.peek().is_some()
                || state.overlay.peek().is_some()
            {
                return;
            }
            let endpoint = endpoint.clone();
            let generation = *fleet.connection_generation.peek();
            state.starting.set(Some(harness_id.clone()));
            state.start_error.set(None);
            spawn(async move {
                let result = start_auth_session_from_ui(endpoint, harness_id).await;
                let dismissed = state.dismissed_during_start.take();
                state.starting.set(None);
                if generation != *fleet.connection_generation.peek() {
                    state.start_error.set(Some(
                        "Disconnected while opening sign-in. Reconnect and check the current session.".into(),
                    ));
                    return;
                }
                match result {
                    Ok(session) => {
                        let reply = AuthOverlay {
                            session,
                            generation,
                        };
                        let identity = reply.identity();
                        let current = state.overlay.peek().clone();
                        if dismissed.contains(&identity)
                            || current
                                .as_ref()
                                .is_some_and(|overlay| overlay.identity() != identity)
                        {
                            return;
                        }
                        let latest = latest_overlay(fleet)
                            .filter(|next| {
                                let next_id = next.identity();
                                next_id == identity
                                    || (current.is_none()
                                        && next.running()
                                        && !dismissed.contains(&next_id))
                            })
                            .or(current)
                            .unwrap_or(reply);
                        if state.overlay.peek().as_ref() != Some(&latest) {
                            state.show(latest, opened);
                        }
                    }
                    Err(error) => state
                        .start_error
                        .set(Some(format_auth_error(&error).into())),
                }
            });
        }
    });

    let stop = use_callback(move |id: String| {
        let key = state
            .overlay
            .peek()
            .as_ref()
            .filter(|overlay| overlay.running() && overlay.session.session_id == id)
            .map(AuthOverlay::identity);
        let Some(key) = key.filter(|key| {
            *fleet.daemon_connected.peek()
                && key.generation == *fleet.connection_generation.peek()
                && state.stopping.peek().as_ref() != Some(key)
        }) else {
            return;
        };
        let endpoint = endpoint.clone();
        state.stopping.set(Some(key.clone()));
        state.stop_error.set(None);
        spawn(async move {
            let result = stop_auth_session_from_ui(endpoint, id).await;
            let current = state.overlay.peek().as_ref().map(AuthOverlay::identity);
            if current.as_ref() != Some(&key)
                || key.generation != *fleet.connection_generation.peek()
                || !*fleet.daemon_connected.peek()
            {
                return;
            }
            let was_stopping = state.stopping.peek().as_ref() == Some(&key);
            state.stopping.set(None);
            match result {
                Ok(()) | Err(AuthCommandError::Rejected(RequestError::NotFound)) => {
                    dismiss.call(())
                }
                Err(AuthCommandError::Rejected(RequestError::SessionIo)) => {
                    state.stop_error.set(Some(StopError::Cleanup));
                }
                Err(error) if was_stopping => {
                    state.stop_error.set(Some(StopError::Command(error)));
                }
                Err(_) => {}
            }
        });
    });

    AuthActions {
        start,
        stop,
        dismiss,
    }
}

fn latest_overlay(fleet: FleetUiState) -> Option<AuthOverlay> {
    if !*fleet.daemon_connected.peek() {
        return None;
    }
    fleet
        .auth_session
        .peek()
        .clone()
        .map(|session| AuthOverlay {
            session,
            generation: *fleet.connection_generation.peek(),
        })
}
