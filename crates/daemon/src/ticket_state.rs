//! Latest ticket metadata owned by the daemon's state directory.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use core_protocol::{TaskTicket, TicketLane};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;

pub(crate) fn is_live_lane(lane: &TicketLane) -> bool {
    matches!(
        lane,
        TicketLane::Working { .. } | TicketLane::NeedsYou { .. } | TicketLane::InReview { .. }
    )
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct StoredTicket {
    ticket: TaskTicket,
    // Keep the native path even on systems with paths that cannot be sent
    // as a JSON string. This is metadata, never an authorization to run a worker.
    worktree: Option<OsString>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    teardown_unverified: bool,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u8,
    tickets: BTreeMap<String, StoredTicket>,
    #[serde(default)]
    completed: VecDeque<String>,
    /// All completed ticket IDs, independently of the bounded IPC replay tail.
    #[serde(default)]
    archived: VecDeque<String>,
}

pub(crate) struct TicketState {
    path: PathBuf,
    snapshot: Snapshot,
}

impl TicketState {
    pub(crate) fn open(directory: &Path) -> io::Result<Self> {
        let path = directory.join("state.json");
        let mut snapshot: Snapshot = match File::open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Snapshot {
                version: VERSION,
                tickets: BTreeMap::new(),
                completed: VecDeque::new(),
                archived: VecDeque::new(),
            },
            Err(error) => return Err(error),
        };
        // Older snapshots used `completed` as both the replay tail and the
        // durable completion index. Preserve that history when opening them.
        if snapshot.archived.is_empty() {
            snapshot.archived.clone_from(&snapshot.completed);
        }
        let mut completed_ids = BTreeSet::new();
        let archived_ids: BTreeSet<_> = snapshot.archived.iter().collect();
        if snapshot.version != VERSION
            || archived_ids.len() != snapshot.archived.len()
            || snapshot.completed.iter().any(|id| {
                !snapshot.tickets.contains_key(id)
                    || !archived_ids.contains(id)
                    || !completed_ids.insert(id)
            })
            || snapshot
                .archived
                .iter()
                .any(|id| !snapshot.tickets.contains_key(id))
            || snapshot.tickets.iter().any(|(id, record)| {
                id != &record.ticket.id
                    || record
                        .worktree
                        .as_ref()
                        .is_some_and(|path| !Path::new(path).is_absolute())
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ticket state version or ticket identity",
            ));
        }
        Ok(Self { path, snapshot })
    }

    #[cfg(test)]
    fn tickets(&self) -> impl Iterator<Item = &TaskTicket> {
        self.snapshot.tickets.values().map(|record| &record.ticket)
    }

    pub(crate) fn get(&self, id: &str) -> Option<(&TaskTicket, Option<&std::ffi::OsStr>)> {
        let record = self.snapshot.tickets.get(id)?;
        Some((&record.ticket, record.worktree.as_deref()))
    }

    pub(crate) fn teardown_unverified(&self, id: &str) -> bool {
        self.snapshot
            .tickets
            .get(id)
            .is_some_and(|record| record.teardown_unverified)
    }

    pub(crate) fn set_teardown_unverified(&mut self, id: &str, value: bool) -> io::Result<()> {
        let Some(record) = self
            .snapshot
            .tickets
            .get_mut(id)
            .filter(|r| r.teardown_unverified != value)
        else {
            return Ok(());
        };
        record.teardown_unverified = value;
        if let Err(error) = self.write_snapshot() {
            self.snapshot
                .tickets
                .get_mut(id)
                .expect("existing ticket")
                .teardown_unverified = !value;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, id: &str) -> io::Result<bool> {
        let Some(record) = self.snapshot.tickets.remove(id) else {
            return Ok(false);
        };
        let completed = self.snapshot.completed.clone();
        let archived = self.snapshot.archived.clone();
        self.snapshot.completed.retain(|old| old != id);
        self.snapshot.archived.retain(|old| old != id);
        if let Err(error) = self.write_snapshot() {
            self.snapshot.tickets.insert(id.to_owned(), record);
            self.snapshot.completed = completed;
            self.snapshot.archived = archived;
            return Err(error);
        }
        Ok(true)
    }

    pub(crate) fn completed(&self) -> &VecDeque<String> {
        &self.snapshot.completed
    }

    pub(crate) fn replayable_tickets(&self) -> impl Iterator<Item = &TaskTicket> {
        let completed: BTreeSet<_> = self.snapshot.completed.iter().collect();
        self.snapshot.tickets.values().filter_map(move |record| {
            (!self.snapshot.archived.contains(&record.ticket.id)
                || completed.contains(&record.ticket.id))
            .then_some(&record.ticket)
        })
    }

    /// A previous instance's sessions are never automatically relaunched.
    /// Reconcile any previously live lane into `detached = true`, keep their
    /// last metadata, and limit only how many are replayed to new clients.
    pub(crate) fn archive_previous_sessions(&mut self, limit: usize) -> io::Result<()> {
        let mut reconciled = false;
        for record in self.snapshot.tickets.values_mut() {
            let should_detach = is_live_lane(&record.ticket.lane);
            if record.ticket.detached != should_detach {
                record.ticket.detached = should_detach;
                reconciled = true;
            }
        }
        let archived: BTreeSet<_> = self.snapshot.archived.iter().collect();
        let restored = self
            .snapshot
            .tickets
            .keys()
            .filter(|id| !archived.contains(id))
            .cloned()
            .collect::<Vec<_>>();
        if !reconciled && restored.is_empty() && self.snapshot.completed.len() <= limit {
            return Ok(());
        }
        self.snapshot.archived.extend(restored.iter().cloned());
        self.snapshot.completed.extend(restored);
        while self.snapshot.completed.len() > limit {
            self.snapshot.completed.pop_front();
        }
        self.write_snapshot()
    }

    pub(crate) fn complete(&mut self, completed: VecDeque<String>, id: &str) -> io::Result<()> {
        let previous = std::mem::replace(&mut self.snapshot.completed, completed);
        let was_archived = self.snapshot.archived.contains(&id.to_owned());
        if !was_archived {
            self.snapshot.archived.push_back(id.to_owned());
        }
        if let Err(error) = self.write_snapshot() {
            self.snapshot.completed = previous;
            if !was_archived {
                self.snapshot.archived.pop_back();
            }
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn artifact_root(&self) -> &Path {
        self.path.parent().expect("state file has a parent")
    }

    pub(crate) fn record_admission(
        &mut self,
        ticket: TaskTicket,
        worktree: &Path,
        spec: &crate::artifact_writer::ArtifactSpec<'_>,
    ) -> io::Result<()> {
        let root = self.artifact_root();
        let published = crate::artifact_writer::publish_spec(root, spec)?;
        if let Some(warning) = published.cleanup_warning {
            eprintln!(
                "event=artifact_temp_cleanup_failed path={:?} message={:?}",
                warning.temporary,
                warning.error.to_string()
            );
        }
        if let Err(save) = self.replace(ticket, Some(worktree.as_os_str().to_owned())) {
            if let Err(cleanup) = std::fs::remove_file(&published.path) {
                return Err(io::Error::other(format!(
                    "{save}; could not roll back ticket artifact: {cleanup}"
                )));
            }
            if let Some(directory) = published.path.parent() {
                let _ = std::fs::remove_dir(directory);
            }
            return Err(save);
        }
        Ok(())
    }

    pub(crate) fn replace(
        &mut self,
        ticket: TaskTicket,
        worktree: Option<OsString>,
    ) -> io::Result<()> {
        let id = ticket.id.clone();
        let worktree = worktree.or_else(|| {
            self.snapshot
                .tickets
                .get(&id)
                .and_then(|record| record.worktree.clone())
        });
        let next = StoredTicket {
            ticket,
            worktree,
            teardown_unverified: self.teardown_unverified(&id),
        };
        let prior_completion = self.snapshot.completed.iter().position(|old| old == &id);
        let prior_archived = self.snapshot.archived.iter().position(|old| old == &id);
        if prior_completion.is_none()
            && prior_archived.is_none()
            && self.snapshot.tickets.get(&id) == Some(&next)
        {
            return Ok(());
        }
        let previous = self.snapshot.tickets.insert(id.clone(), next);
        if let Some(index) = prior_completion {
            self.snapshot.completed.remove(index);
        }
        if let Some(index) = prior_archived {
            self.snapshot.archived.remove(index);
        }
        if let Err(error) = self.write_snapshot() {
            if let Some(index) = prior_completion {
                self.snapshot.completed.insert(index, id.clone());
            }
            if let Some(index) = prior_archived {
                self.snapshot.archived.insert(index, id.clone());
            }
            match previous {
                Some(previous) => self.snapshot.tickets.insert(id, previous),
                None => self.snapshot.tickets.remove(&id),
            };
            return Err(io::Error::new(
                error.kind(),
                format!("cannot save {}: {error}", self.path.display()),
            ));
        }
        Ok(())
    }

    fn write_snapshot(&self) -> io::Result<()> {
        crate::atomic_json::write_json_atomic(&self.path, &self.snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_protocol::{TicketDiff, TicketLane, TicketTelemetry};

    fn ticket(id: &str, lane: TicketLane) -> TaskTicket {
        TaskTicket {
            id: id.to_owned(),
            parent_id: None,
            title: "Persistence fixture".to_owned(),
            harness_id: "fixture".to_owned(),
            branch_name: "fleet/fixture".to_owned(),
            worktree_path: None,
            detached: false,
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

    #[test]
    fn snapshot_retains_independent_tickets_and_rolls_back_failed_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = TicketState::open(directory.path()).unwrap();
        let active = ticket(
            "T-1",
            TicketLane::Working {
                activity_summary: None,
            },
        );
        let archived = ticket("T-2", TicketLane::Merged);
        let worktree = directory.path().join("worktree");
        state
            .replace(active.clone(), Some(worktree.clone().into_os_string()))
            .unwrap();
        state.replace(archived.clone(), None).unwrap();

        // Replacing a directory with a regular file fails on both platforms.
        // Point the writer there without removing the previous valid snapshot.
        let blocked_path = directory.path().join("blocked");
        std::fs::create_dir(&blocked_path).unwrap();
        state.path = blocked_path;
        let transition = ticket("T-1", TicketLane::ReadyToMerge);
        assert!(state.replace(transition, None).is_err());
        assert_eq!(state.tickets().collect::<Vec<_>>(), [&active, &archived]);

        let reopened = TicketState::open(directory.path()).unwrap();
        assert_eq!(reopened.tickets().collect::<Vec<_>>(), [&active, &archived]);
        assert_eq!(
            reopened.snapshot.tickets["T-1"].worktree.as_deref(),
            Some(worktree.as_os_str())
        );
    }
    #[test]
    fn tc_111_11_remove_is_atomic_and_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = TicketState::open(directory.path()).unwrap();
        let archived = ticket("T-1", TicketLane::Merged);
        let unrelated = ticket("T-2", TicketLane::ReadyToMerge);
        state.replace(archived.clone(), None).unwrap();
        state.replace(unrelated.clone(), None).unwrap();
        state.complete(["T-1".into()].into(), "T-1").unwrap();
        let path = state.path.clone();
        let before = std::fs::read(&path).unwrap();
        state.path = directory.path().join("blocked");
        std::fs::create_dir(&state.path).unwrap();

        assert!(state.remove("T-1").is_err());
        assert_eq!(state.get("T-1"), Some((&archived, None)));
        assert_eq!(state.snapshot.completed, ["T-1"]);
        assert_eq!(state.snapshot.archived, ["T-1"]);
        assert_eq!(std::fs::read(&path).unwrap(), before);

        state.path = path;
        assert!(state.remove("T-1").unwrap());
        assert!(!state.remove("T-1").unwrap());
        let reopened = TicketState::open(directory.path()).unwrap();
        assert!(reopened.get("T-1").is_none());
        assert_eq!(reopened.get("T-2"), Some((&unrelated, None)));
        assert!(reopened.snapshot.completed.is_empty());
        assert!(reopened.snapshot.archived.is_empty());
    }

    #[test]
    fn restart_replays_recent_completions_and_archives_previous_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = TicketState::open(directory.path()).unwrap();
        for id in ["old", "latest", "interrupted"] {
            state
                .replace(ticket(id, TicketLane::ReadyToMerge), None)
                .unwrap();
        }
        state.complete(["old".into()].into(), "old").unwrap();
        state
            .complete(["old".into(), "latest".into()].into(), "latest")
            .unwrap();

        let mut restored = TicketState::open(directory.path()).unwrap();
        restored.archive_previous_sessions(2).unwrap();
        assert_eq!(
            restored
                .completed()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["latest", "interrupted"]
        );
        assert_eq!(
            restored
                .tickets()
                .map(|ticket| ticket.id.as_str())
                .collect::<Vec<_>>(),
            ["interrupted", "latest", "old"]
        );
        assert_eq!(
            restored
                .replayable_tickets()
                .map(|ticket| ticket.id.as_str())
                .collect::<Vec<_>>(),
            ["interrupted", "latest"]
        );
        let reopened = TicketState::open(directory.path()).unwrap();
        assert_eq!(reopened.completed(), restored.completed());
    }

    #[test]
    fn restart_keeps_all_ticket_records_and_bounds_only_the_replay_tail() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = TicketState::open(directory.path()).unwrap();
        for index in 0..64 {
            let id = format!("T-{index:03}");
            state
                .replace(ticket(&id, TicketLane::ReadyToMerge), None)
                .unwrap();
        }
        let mut completed = VecDeque::new();
        for index in 0..64 {
            let id = format!("T-{index:03}");
            completed.push_back(id.clone());
            if completed.len() > 64 {
                completed.pop_front();
            }
            state.complete(completed.clone(), &id).unwrap();
        }
        state
            .replace(
                ticket(
                    "T-active",
                    TicketLane::Working {
                        activity_summary: None,
                    },
                ),
                None,
            )
            .unwrap();

        let mut restored = TicketState::open(directory.path()).unwrap();
        restored.archive_previous_sessions(64).unwrap();
        assert_eq!(restored.tickets().count(), 65);
        assert_eq!(restored.completed().len(), 64);
        assert!(!restored.completed().contains(&"T-000".to_owned()));
        assert_eq!(restored.replayable_tickets().count(), 64);

        let reopened = TicketState::open(directory.path()).unwrap();
        assert_eq!(reopened.tickets().count(), 65);
        assert_eq!(reopened.completed().len(), 64);
        assert!(!reopened.completed().contains(&"T-000".to_owned()));
    }

    #[test]
    fn tc_116_02_startup_reconciliation_across_all_lanes_and_pre_afm_116_state() {
        let directory = tempfile::tempdir().unwrap();
        let state_path = directory.path().join("state.json");
        // Write a pre-AFM-116 v1 state.json without "detached" across all 6 lanes,
        // including an already-archived Working ticket.
        let legacy_state = serde_json::json!({
            "version": 1,
            "tickets": {
                "T-work-active": {
                    "ticket": {
                        "id": "T-work-active",
                        "title": "Active working",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-work-active",
                        "lane": { "type": "Working", "activity_summary": "editing" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-work-archived": {
                    "ticket": {
                        "id": "T-work-archived",
                        "title": "Pre-AFM-116 archived working",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-work-archived",
                        "lane": { "type": "Working" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-needs": {
                    "ticket": {
                        "id": "T-needs",
                        "title": "Needs approval",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-needs",
                        "lane": { "type": "NeedsYou", "reason": "Approval", "prompt_id": "p-1" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-review": {
                    "ticket": {
                        "id": "T-review",
                        "title": "In review",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-review",
                        "lane": { "type": "InReview", "verifier": "cargo test", "attempt": 1 },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-ready": {
                    "ticket": {
                        "id": "T-ready",
                        "title": "Ready to merge",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-ready",
                        "lane": { "type": "ReadyToMerge" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-merged": {
                    "ticket": {
                        "id": "T-merged",
                        "title": "Merged",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-merged",
                        "lane": { "type": "Merged" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                },
                "T-failed": {
                    "ticket": {
                        "id": "T-failed",
                        "title": "Failed",
                        "harness_id": "codex",
                        "branch_name": "fleet/t-failed",
                        "lane": { "type": "Failed", "error": "boom" },
                        "diff": { "added": 0, "removed": 0, "files_changed": 0 },
                        "telemetry": { "cost_usd": 0.0, "cache_hit_ratio": 0.0 }
                    },
                    "worktree": null
                }
            },
            "completed": ["T-work-archived", "T-ready", "T-merged", "T-failed"],
            "archived": ["T-work-archived", "T-ready", "T-merged", "T-failed"]
        });
        std::fs::write(
            &state_path,
            serde_json::to_vec_pretty(&legacy_state).unwrap(),
        )
        .unwrap();

        let mut restored = TicketState::open(directory.path()).unwrap();
        restored.archive_previous_sessions(64).unwrap();

        let is_detached =
            |state: &TicketState, id: &str| state.tickets().find(|t| t.id == id).unwrap().detached;
        assert!(is_detached(&restored, "T-work-active"));
        assert!(is_detached(&restored, "T-work-archived"));
        assert!(is_detached(&restored, "T-needs"));
        assert!(is_detached(&restored, "T-review"));
        assert!(!is_detached(&restored, "T-ready"));
        assert!(!is_detached(&restored, "T-merged"));
        assert!(!is_detached(&restored, "T-failed"));

        // Verify persisted to disk and idempotent on second boot
        let mut reopened = TicketState::open(directory.path()).unwrap();
        assert!(is_detached(&reopened, "T-work-active"));
        assert!(is_detached(&reopened, "T-work-archived"));
        reopened.archive_previous_sessions(64).unwrap();
        assert!(is_detached(&reopened, "T-work-active"));
        assert!(!is_detached(&reopened, "T-ready"));
    }
}
