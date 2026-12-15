//! Latest ticket metadata owned by the daemon's state directory.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use core_protocol::TaskTicket;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

const VERSION: u8 = 1;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct StoredTicket {
    ticket: TaskTicket,
    // Keep the native path even on systems with paths that cannot be sent
    // as a JSON string. This is metadata, never an authorization to run a worker.
    worktree: Option<OsString>,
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
    /// Keep their last metadata and limit only how many are replayed to new clients.
    pub(crate) fn archive_previous_sessions(&mut self, limit: usize) -> io::Result<()> {
        let archived: BTreeSet<_> = self.snapshot.archived.iter().collect();
        let restored = self
            .snapshot
            .tickets
            .keys()
            .filter(|id| !archived.contains(id))
            .cloned()
            .collect::<Vec<_>>();
        if restored.is_empty() && self.snapshot.completed.len() <= limit {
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

    pub(crate) fn record_admission(
        &mut self,
        ticket: TaskTicket,
        worktree: &Path,
        spec: &crate::artifact_writer::ArtifactSpec<'_>,
    ) -> io::Result<()> {
        let root = self.path.parent().expect("state file has a parent");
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
        let next = StoredTicket { ticket, worktree };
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
        let directory = self.path.parent().expect("ticket state has a parent");
        let mut temporary = NamedTempFile::new_in(directory)?;
        {
            let mut writer = BufWriter::new(temporary.as_file_mut());
            serde_json::to_writer(&mut writer, &self.snapshot)?;
            writer.flush()?;
        }
        temporary.as_file().sync_all()?;
        temporary.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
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
}
