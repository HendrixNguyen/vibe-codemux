use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{DiffFile, TaskTicket, TicketDiff};

/// The wire version used when creating a control message.
pub const PROTOCOL_VERSION: u16 = 1;
/// The daemon's local control endpoint when no custom endpoint is configured.
#[cfg(unix)]
pub const DEFAULT_CONTROL_ENDPOINT: &str = "/tmp/agent-fleet.sock";
#[cfg(windows)]
pub const DEFAULT_CONTROL_ENDPOINT: &str = r"\\.\pipe\agent-fleet";

/// Maximum bytes in a control event before its LF terminator.
pub const MAX_CONTROL_EVENT_BYTES: usize = 64 * 1024;
/// Maximum bytes in a control request before its LF terminator.
pub const MAX_CONTROL_REQUEST_BYTES: usize = 32 * 1024;
/// Maximum UTF-8 bytes in a hook permission notice shown in the Ticket Table.
pub const MAX_HOOK_REASON_BYTES: usize = 256;

/// Versioned JSON envelope for a [`ClientRequest`] or [`ServerEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlMessage<T> {
    /// Receivers can inspect the incoming version before dispatching the payload.
    pub protocol_version: u16,
    #[serde(flatten)]
    pub payload: T,
}

impl<T> ControlMessage<T> {
    pub fn new(payload: T) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            payload,
        }
    }
}

/// Execution mode for a newly created ticket session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateTicketMode {
    /// Launch the harness with its interactive arguments.
    #[default]
    Interactive,
    /// Launch the harness with its headless arguments and substitute the prompt.
    Headless,
}

impl CreateTicketMode {
    /// Whether this mode can be omitted from the wire representation.
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Interactive)
    }
}

/// Control requests sent to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum ClientRequest {
    CreateTicket {
        title: String,
        harness_id: String,
        base_branch: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "CreateTicketMode::is_default")]
        mode: CreateTicketMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// Optional opaque process-local admission reconciliation key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_request_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_project_revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verify_cmd: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        goldfish_review: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_retries: Option<u32>,
    },
    SelectProject {
        path: String,
    },
    /// Read an admission receipt from the current daemon without starting a session.
    LookupCreateTicket {
        client_request_key: String,
    },
    PtyInputBytes {
        ticket_id: String,
        raw_bytes: Vec<u8>,
    },
    PtyResize {
        ticket_id: String,
        rows: u16,
        cols: u16,
    },
    TriageAction {
        ticket_id: String,
        action: TriageAction,
    },
    HookNotify {
        ticket_id: String,
        hook: HookEvent,
    },
    /// Re-run bounded auth readiness probes for the active project.
    RefreshHarnessAuth {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness_id: Option<String>,
    },
    // AFM-111: Ticket removal inspection & cleanup
    InspectRemoveTicket {
        ticket_id: String,
    },
    RemoveTicket {
        ticket_id: String,
        cleanup_worktree: bool,
        #[serde(default)]
        force: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmation_token: Option<String>,
    },
    /// Open an ephemeral PTY for an allowlisted harness login command.
    StartAuthSession {
        harness_id: String,
    },
    StopAuthSession {
        session_id: String,
    },
    AuthPtyInputBytes {
        session_id: String,
        raw_bytes: Vec<u8>,
    },
    AuthPtyResize {
        session_id: String,
        rows: u16,
        cols: u16,
    },
    /// Read cached harness availability and auth readiness for the active project.
    ListHarnesses,
    /// Read in-memory ticket snapshots (all replayable tickets or one ticket by ID).
    GetStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket_id: Option<String>,
    },
    /// Inspect aggregate and per-file diff statistics for a ticket's worktree.
    InspectDiff {
        ticket_id: String,
    },
    /// Resume or relaunch a detached/stopped ticket session in its existing verified worktree.
    ResumeTicket {
        ticket_id: String,
    },
}

/// Advisory signals from a running harness. Hooks never carry operator approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookEvent {
    PreToolUse,
    Notification {
        #[serde(skip_serializing_if = "Option::is_none")]
        permission_reason: Option<String>,
    },
    Stop,
}

/// Operator actions on an existing ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "text", rename_all = "snake_case")]
pub enum TriageAction {
    ApproveTool,
    ApprovePrompt(String),
    DismissHookPrompt(String),
    RejectTool,
    SendReply(String),
    TriggerMerge,
    AbortTicket,
}

/// Control events broadcast by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
// Ticket updates are serialized before they are queued. Keep their payload
// inline instead of allocating a box for each event.
#[allow(clippy::large_enum_variant)]
pub enum ServerEvent {
    TicketUpdated {
        ticket: TaskTicket,
    },
    PtyExited {
        ticket_id: String,
        outcome: PtyExitOutcome,
    },
    /// Distinct workspace paths registered to live sessions.
    ActiveWorktreeCount {
        count: usize,
    },
    ProjectChanged {
        project: Option<ProjectInfo>,
        recent_projects: Vec<String>,
        revision: u64,
    },
    // AFM-111: Ticket removal inspection & cleanup
    TicketRemoved {
        ticket_id: String,
    },
    AuthSessionUpdated {
        session: Option<AuthSessionInfo>,
    },
}

/// Lifecycle state of the daemon's single-slot ephemeral auth terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuthSessionState {
    Running,
    Exited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

/// Metadata describing an active or recently exited ephemeral auth terminal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuthSessionInfo {
    pub session_id: String,
    pub harness_id: String,
    pub state: AuthSessionState,
}

/// Non-interactive authentication readiness state for a configured harness CLI.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthReadiness {
    NotInstalled,
    NotSignedIn,
    Ready,
    #[default]
    Unknown,
}

impl AuthReadiness {
    /// Whether this state can be omitted on the wire for v1 backward compatibility.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectHarness {
    pub binary: String,
    pub available: bool,
    pub supports_headless: bool,
    #[serde(default, skip_serializing_if = "AuthReadiness::is_unknown")]
    pub auth_readiness: AuthReadiness,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_in_app_login: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub path: String,
    pub name: String,
    pub branch: Option<String>,
    pub default_base_branch: String,
    pub base_branches: Vec<String>,
    pub harnesses: BTreeMap<String, ProjectHarness>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyExitOutcome {
    Exited { code: i32 },
    Signaled { signal: i32 },
    WaitFailed { message: String },
}

/// Reply to one request on a command connection, separate from event frames.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "response", rename_all = "snake_case")]
pub enum ControlReply {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket_id: Option<String>,
    },
    Error {
        code: RequestError,
    },
    // AFM-111: Ticket removal inspection & cleanup
    RemoveInspection {
        inspection: RemoveTicketInspection,
    },
    RemoveResult {
        outcome: RemoveTicketOutcome,
    },
    AuthSessionStarted {
        session: AuthSessionInfo,
    },
    Harnesses {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        harnesses: BTreeMap<String, ProjectHarness>,
    },
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        active_worktree_count: usize,
        tickets: Vec<TaskTicket>,
    },
    Diff {
        ticket_id: String,
        diff: TicketDiff,
        files: Vec<DiffFile>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestError {
    InvalidRequest,
    UnsupportedVersion,
    UnsupportedRequest,
    NotFound,
    Busy,
    SessionIo,
    /// The selected harness executable was not found at admission.
    HarnessUnavailable,
    /// Admission failed and at least one owned resource could not be rolled back.
    AdmissionCleanupFailed,
}

// AFM-111: Ticket removal inspection & cleanup

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOwnershipStatus {
    Owned,
    Legacy,
    Foreign,
    Ambiguous,
    Inaccessible,
    Missing,
    ProjectMismatch,
    PrimaryOrOutsideRoot,
    Locked,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoveTicketInspection {
    pub ticket_id: String,
    pub active_session: bool,
    pub worktree_present: bool,
    pub worktree_path: Option<String>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub ownership: WorktreeOwnershipStatus,
    pub can_cleanup: bool,
    pub cleanup_blocked_reason: Option<String>,
    pub dirty_files: u64,
    pub untracked_files: u64,
    pub unmerged_commits: u64,
    pub unmerged_check_indeterminate: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub staged_check_indeterminate: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tracked_check_indeterminate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_token: Option<String>,
    pub warnings: Vec<String>,
}

impl RemoveTicketInspection {
    pub fn requires_force_confirmation(&self) -> bool {
        self.dirty_files > 0
            || self.untracked_files > 0
            || self.unmerged_commits > 0
            || self.unmerged_check_indeterminate
            || self.staged_check_indeterminate
            || self.tracked_check_indeterminate
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveRefusalReason {
    OwnershipUnverified,
    WorktreeLocked,
    PrimaryOrOutsideRoot,
    ProjectMismatch,
    InvalidBranchName,
    RequiresForceConfirmation,
    SessionTeardownUnverified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveStatus {
    Dismissed,
    Removed,
    Refused,
    PartialFailure,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoveTicketOutcome {
    pub ticket_id: String,
    pub status: RemoveStatus,
    pub worktree_removed: bool,
    pub branch_deleted: bool,
    pub state_removed: bool,
    pub refusal_reason: Option<RemoveRefusalReason>,
    pub inspection: Option<RemoveTicketInspection>,
    pub warnings: Vec<String>,
    pub guidance: Option<String>,
}
