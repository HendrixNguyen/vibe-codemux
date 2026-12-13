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
}

pub(crate) struct TicketState {
    path: PathBuf,
    snapshot: Snapshot,
}

impl TicketState {
    pub(crate) fn open(directory: &Path) -> io::Result<Self> {
        let path = directory.join("state.json");
        let snapshot: Snapshot = match File::open(&path) {
            Ok(file) => serde_json::from_reader(BufReader::new(file))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Snapshot {
                version: VERSION,
                tickets: BTreeMap::new(),
                completed: VecDeque::new(),
            },
            Err(error) => return Err(error),
        };
        let mut completed_ids = BTreeSet::new();
        if snapshot.version != VERSION
            || snapshot
                .completed
                .iter()
                .any(|id| !snapshot.tickets.contains_key(id) || !completed_ids.insert(id))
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

    pub(crate) fn tickets(&self) -> impl Iterator<Item = &TaskTicket> {
        self.snapshot.tickets.values().map(|record| &record.ticket)
    }

    pub(crate) fn completed(&self) -> &VecDeque<String> {
        &self.snapshot.completed
    }

    /// A previous instance's sessions are never automatically relaunched.
    /// Keep their last metadata, but make them eligible for normal eviction.
    pub(crate) fn archive_previous_sessions(&mut self, limit: usize) -> io::Result<()> {
        let completed: BTreeSet<_> = self.snapshot.completed.iter().collect();
        let restored = self
            .snapshot
            .tickets
            .keys()
            .filter(|id| !completed.contains(id))
            .cloned()
            .collect::<Vec<_>>();
        if restored.is_empty() && self.snapshot.completed.len() <= limit {
            return Ok(());
        }
        self.snapshot.completed.extend(restored);
        while self.snapshot.completed.len() > limit {
            let id = self.snapshot.completed.pop_front().unwrap();
            self.snapshot.tickets.remove(&id);
        }
        self.write_snapshot()
    }

    pub(crate) fn complete(
        &mut self,
        completed: VecDeque<String>,
        oldest: Option<&str>,
    ) -> io::Result<()> {
        let evicted = oldest.and_then(|id| self.snapshot.tickets.remove_entry(id));
        let previous = std::mem::replace(&mut self.snapshot.completed, completed);
        if let Err(error) = self.write_snapshot() {
            self.snapshot.completed = previous;
            if let Some((id, ticket)) = evicted {
                self.snapshot.tickets.insert(id, ticket);
            }
            return Err(error);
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
        if prior_completion.is_none() && self.snapshot.tickets.get(&id) == Some(&next) {
            return Ok(());
        }
        let previous = self.snapshot.tickets.insert(id.clone(), next);
        if let Some(index) = prior_completion {
            self.snapshot.completed.remove(index);
        }
        if let Err(error) = self.write_snapshot() {
            if let Some(index) = prior_completion {
                self.snapshot.completed.insert(index, id.clone());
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
        state
            .complete(["old".into(), "latest".into()].into(), None)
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
            ["interrupted", "latest"]
        );
        let reopened = TicketState::open(directory.path()).unwrap();
        assert_eq!(reopened.completed(), restored.completed());
    }
}
