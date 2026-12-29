use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};

use core_protocol::{ClientRequest, ControlReply, RequestError};
use dioxus::prelude::*;

use crate::{
    control_command::{CommandError, send_command, send_command_from_ui},
    create_ticket::DAEMON_BUSY_MESSAGE,
    fleet_state::FleetUiState,
    project_picker::ProjectPicker,
};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ProjectSwitchState {
    #[default]
    Idle,
    Picking,
    Selecting {
        generation: u64,
        revision: u64,
    },
    AwaitingSnapshot {
        generation: u64,
        revision: u64,
    },
    Unconfirmed {
        generation: u64,
        revision: u64,
    },
    Failed {
        message: String,
    },
}

impl ProjectSwitchState {
    pub(crate) fn pending(&self) -> bool {
        matches!(
            self,
            Self::Picking | Self::Selecting { .. } | Self::AwaitingSnapshot { .. }
        )
    }

    pub(crate) fn status(&self) -> Option<&'static str> {
        match self {
            Self::Picking => Some("Choosing a project folder…"),
            Self::Selecting { .. } | Self::AwaitingSnapshot { .. } => Some("Opening project…"),
            Self::Unconfirmed { .. } => {
                Some(format_selection_error(&SelectProjectError::ReplyLost))
            }
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SelectProjectError {
    InvalidPath,
    ConnectFailed,
    ReplyLost,
    Rejected(RequestError),
}

fn selection_request(path: &Path) -> Result<ClientRequest, SelectProjectError> {
    let path = path
        .to_str()
        .filter(|text| path.is_absolute() && !text.contains(['\0', '\r', '\n']))
        .ok_or(SelectProjectError::InvalidPath)?;
    Ok(ClientRequest::SelectProject { path: path.into() })
}

pub async fn send_select_project(
    endpoint: &OsStr,
    path: &Path,
    deadline: Duration,
) -> Result<(), SelectProjectError> {
    interpret_selection_reply(send_command(endpoint, selection_request(path)?, deadline).await)
}

fn interpret_selection_reply(
    result: Result<ControlReply, CommandError>,
) -> Result<(), SelectProjectError> {
    match result {
        Ok(ControlReply::Ok { ticket_id: None }) => Ok(()),
        Ok(ControlReply::Error { code }) => Err(SelectProjectError::Rejected(code)),
        Err(CommandError::InvalidRequest) => Err(SelectProjectError::InvalidPath),
        Err(CommandError::ConnectFailed) => Err(SelectProjectError::ConnectFailed),
        Ok(
            ControlReply::Ok { .. }
            | ControlReply::RemoveInspection { .. }
            | ControlReply::RemoveResult { .. }
            | ControlReply::AuthSessionStarted { .. }
            | ControlReply::Harnesses { .. }
            | ControlReply::Status { .. }
            | ControlReply::Diff { .. },
        )
        | Err(CommandError::ReplyLost) => Err(SelectProjectError::ReplyLost),
    }
}

pub fn format_selection_error(error: &SelectProjectError) -> &'static str {
    use SelectProjectError::*;
    match error {
        InvalidPath | Rejected(RequestError::InvalidRequest) => {
            "Choose the root of a valid Git checkout with valid Fleet configuration."
        }
        Rejected(RequestError::Busy) => DAEMON_BUSY_MESSAGE,
        Rejected(RequestError::SessionIo) => {
            "The daemon could not load or save project settings. The previous project remains active."
        }
        Rejected(RequestError::UnsupportedRequest | RequestError::UnsupportedVersion) => {
            "Update fleet-daemon and fleet-ui together to open projects."
        }
        ConnectFailed => "Could not connect to the daemon. Reconnect and try again.",
        ReplyLost => {
            "The daemon did not confirm the switch. Check the current project before trying again."
        }
        Rejected(_) => "The daemon rejected the project selection.",
    }
}

pub struct ProjectSwitchController {
    pub state: ReadSignal<ProjectSwitchState>,
    pub open_picker: EventHandler<()>,
    pub select_recent: EventHandler<String>,
}

type ProjectIdentity = (u64, Option<u64>);

#[derive(Clone, Copy)]
struct SwitchOperation {
    fleet: FleetUiState,
    state: Signal<ProjectSwitchState>,
    sequence: Signal<u64>,
    identity: Signal<ProjectIdentity>,
}

impl SwitchOperation {
    fn observe(mut self) {
        let generation = (self.fleet.connection_generation)();
        let revision = self
            .fleet
            .project_snapshot
            .read()
            .as_ref()
            .map(|snapshot| snapshot.revision);
        let previous = *self.identity.peek();
        if (generation, revision) != previous {
            self.identity.set((generation, revision));
            if generation != previous.0
                || !matches!(*self.state.peek(), ProjectSwitchState::Picking)
            {
                self.state.set(ProjectSwitchState::Idle);
            }
        }
    }

    fn start(mut self) -> Option<(u64, u64)> {
        let identity = self.current_identity();
        if !*self.fleet.daemon_connected.peek()
            || identity.1.is_none()
            || self.state.peek().pending()
        {
            return None;
        }
        let id = self.sequence.peek().checked_add(1)?;
        self.sequence.set(id);
        self.identity.set(identity);
        self.state.set(ProjectSwitchState::Picking);
        Some((id, identity.0))
    }

    fn current_identity(self) -> ProjectIdentity {
        (
            *self.fleet.connection_generation.peek(),
            self.fleet
                .project_snapshot
                .peek()
                .as_ref()
                .map(|snapshot| snapshot.revision),
        )
    }

    async fn select(
        mut self,
        id: u64,
        generation: u64,
        endpoint: OsString,
        picker: ProjectPicker,
        recent: Option<PathBuf>,
    ) {
        if !self.is_current(id, generation) {
            return;
        }
        let path = match recent {
            Some(path) => Some(path),
            None => picker.pick_folder().await,
        };
        if !self.is_current(id, generation)
            || !matches!(*self.state.peek(), ProjectSwitchState::Picking)
        {
            return;
        }
        let Some((path, revision)) = path.zip(self.current_identity().1) else {
            self.state.set(ProjectSwitchState::Idle);
            return;
        };
        let request = match selection_request(&path) {
            Ok(request) => request,
            Err(error) => {
                self.state.set(selection_failed(&error));
                return;
            }
        };

        self.identity.set((generation, Some(revision)));
        let selecting = ProjectSwitchState::Selecting {
            generation,
            revision,
        };
        self.state.set(selecting.clone());
        let result = interpret_selection_reply(send_command_from_ui(endpoint, request).await);
        if self.is_current(id, generation) && *self.state.peek() == selecting {
            let state = if self.current_identity().1 == Some(revision) {
                selection_completion(result, generation, revision)
            } else {
                ProjectSwitchState::Idle
            };
            self.state.set(state);
        }
    }

    fn is_current(self, id: u64, generation: u64) -> bool {
        id == *self.sequence.peek() && generation == *self.fleet.connection_generation.peek()
    }
}

fn selection_failed(error: &SelectProjectError) -> ProjectSwitchState {
    ProjectSwitchState::Failed {
        message: format_selection_error(error).into(),
    }
}

fn selection_completion(
    result: Result<(), SelectProjectError>,
    generation: u64,
    revision: u64,
) -> ProjectSwitchState {
    match result {
        Ok(()) => ProjectSwitchState::AwaitingSnapshot {
            generation,
            revision,
        },
        Err(SelectProjectError::ReplyLost) => ProjectSwitchState::Unconfirmed {
            generation,
            revision,
        },
        Err(error) => selection_failed(&error),
    }
}

pub fn use_project_switch(
    fleet: FleetUiState,
    endpoint: OsString,
    picker: ProjectPicker,
) -> ProjectSwitchController {
    let operation = SwitchOperation {
        fleet,
        state: use_signal(ProjectSwitchState::default),
        sequence: use_signal(|| 0),
        identity: use_signal(|| (0, None)),
    };
    use_effect(move || operation.observe());

    let start = use_callback(move |recent: Option<PathBuf>| {
        if let Some((id, generation)) = operation.start() {
            spawn(operation.select(id, generation, endpoint.clone(), picker.clone(), recent));
        }
    });
    ProjectSwitchController {
        state: operation.state.into(),
        open_picker: use_callback(move |()| start.call(None)),
        select_recent: use_callback(move |path: String| start.call(Some(path.into()))),
    }
}
