use serde::{Deserialize, Serialize};

/// The ticket payload shared by the daemon, CLI, and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskTicket {
    /// Fleet ticket identifier such as `T-104`.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub title: String,
    pub harness_id: String,
    pub branch_name: String,
    /// Local workspace path when available to the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<std::path::PathBuf>,
    /// Whether the ticket's session currently has no live PTY attached
    /// (e.g., after daemon restart or natural PTY exit without terminal transition).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detached: bool,
    pub lane: TicketLane,
    pub diff: TicketDiff,
    pub telemetry: TicketTelemetry,
}

/// A ticket's current lane and the information needed to display it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TicketLane {
    NeedsYou {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pending_command: Option<String>,
    },
    InReview {
        verifier: String,
        attempt: u8,
    },
    Working {
        #[serde(skip_serializing_if = "Option::is_none")]
        activity_summary: Option<String>,
    },
    ReadyToMerge,
    Merged,
    Failed {
        error: String,
    },
}

/// Aggregate line and file counts for the ticket's changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketDiff {
    pub added: u64,
    pub removed: u64,
    pub files_changed: u64,
}

/// Cost and cache telemetry carried in the ticket payload.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TicketTelemetry {
    pub cost_usd: f64,
    pub cache_hit_ratio: f64,
}

/// A per-file summary with a repository-relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub added: u64,
    pub removed: u64,
}

/// Harness configuration stored under its ID in the harness registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessProfile {
    pub binary: String,
    pub interactive_args: Vec<String>,
    pub headless_args: Vec<String>,
    pub strengths: Vec<String>,
    pub cost_tier: CostTier,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_parser: Option<String>,
    /// Regular expressions for passive PTY prompts. An empty array disables matching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_patterns: Option<Vec<String>>,
}

/// The relative cost of running a harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CostTier {
    Low,
    Medium,
    High,
}
