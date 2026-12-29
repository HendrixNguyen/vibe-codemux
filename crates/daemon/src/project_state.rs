//! Validated project binding and independent recent-project persistence.

use std::{
    collections::{BTreeMap, HashSet},
    env,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use core_protocol::{
    HarnessConfigError, ProjectConfig, ProjectConfigError, ProjectHarness, ProjectInfo,
    RequestError, ServerEvent, load_harnesses_with_reader,
};
use git2::{ErrorCode, Repository};
use serde::{Deserialize, Serialize};

use crate::{
    admission::TrustedProject,
    atomic_json::write_json_atomic,
    auth_probe::{AuthProbe, AuthUpdates, apply_auth_updates},
    local_ipc::{EventFrame, EventPublisher, encode},
};

const RECENTS_VERSION: u8 = 1;
const MAX_RECENT_PROJECTS: usize = 10;
const MAX_RECENTS_BYTES: usize = 16 * 1024;
const MAX_CONFIG_FILE_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecentProjects {
    version: u8,
    projects: Vec<String>,
}

impl RecentProjects {
    fn empty() -> Self {
        Self {
            version: RECENTS_VERSION,
            projects: Vec::new(),
        }
    }

    fn load(path: &Path) -> Self {
        let result: io::Result<Self> = (|| {
            let mut bytes = Vec::new();
            open_recent_file(path)?
                .take(MAX_RECENTS_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_RECENTS_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut recents: Self = serde_json::from_slice(&bytes)?;
            if recents.version != RECENTS_VERSION {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut seen = HashSet::new();
            recents
                .projects
                .retain(|entry| valid_absolute_path(entry) && seen.insert(entry.clone()));
            recents.projects.truncate(MAX_RECENT_PROJECTS);
            Ok(recents)
        })();
        match result {
            Ok(recents) => recents,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("event=recent_projects_load_failed kind={:?}", error.kind());
                }
                Self::empty()
            }
        }
    }

    fn with_selection(&self, path: &str) -> Result<Self, RequestError> {
        let mut recents = Self {
            version: RECENTS_VERSION,
            projects: std::iter::once(path.to_owned())
                .chain(self.projects.iter().filter(|entry| *entry != path).cloned())
                .take(MAX_RECENT_PROJECTS)
                .collect(),
        };
        while serde_json::to_vec(&recents)
            .map_err(|_| RequestError::SessionIo)?
            .len()
            > MAX_RECENTS_BYTES
        {
            if recents.projects.len() == 1 {
                return Err(RequestError::InvalidRequest);
            }
            recents.projects.pop();
        }
        Ok(recents)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        write_json_atomic(path, self)
    }
}

/// Refuse nonregular files and links before reading untrusted recovery data.
fn open_recent_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        let regular = |metadata: &std::fs::Metadata| {
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        };
        if !regular(&std::fs::symlink_metadata(path)?) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !regular(&file.metadata()?) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        file
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

/// Read optional configuration without waiting for a writer on a special file.
/// Symlinks to regular files are valid configuration sources.
pub(crate) fn read_regular_config_file(path: &Path) -> io::Result<Option<String>> {
    #[cfg(unix)]
    let opened = {
        use rustix::fs::{Mode, OFlags, open};
        open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(io::Error::from)
    };
    #[cfg(windows)]
    let opened = std::fs::metadata(path).and_then(|metadata| {
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        File::open(path)
    });
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CONFIG_FILE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[derive(Clone)]
pub(crate) struct ProjectBinding {
    pub(crate) trusted: TrustedProject,
    pub(crate) config: ProjectConfig,
    pub(crate) info: ProjectInfo,
}

#[derive(Clone)]
pub struct ProjectState {
    active: Option<ProjectBinding>,
    revision: u64,
    recents: RecentProjects,
    recents_path: PathBuf,
    pub(crate) auth_probe: AuthProbe,
}

pub(crate) struct PreparedSelection {
    pub(crate) state: ProjectState,
    pub(crate) frame: EventFrame,
}

pub(crate) struct AuthRefreshPlan {
    pub(crate) checkout: PathBuf,
    pub(crate) harnesses: BTreeMap<String, ProjectHarness>,
    pub(crate) harness_id: Option<String>,
}

impl ProjectState {
    pub fn initialize(
        state_dir: &Path,
        trusted: Option<TrustedProject>,
        events: &EventPublisher,
    ) -> io::Result<Self> {
        let recents_path = state_dir.join("recent-projects.json");
        let recents = RecentProjects::load(&recents_path);
        let map_error =
            |code: RequestError| io::Error::other(format!("cannot initialize project: {code:?}"));
        let auth_probe = AuthProbe::default();
        let active = trusted
            .map(|trusted| load_binding(trusted, &auth_probe))
            .transpose()
            .map_err(map_error)?;
        let revision = if active.is_some() {
            next_revision(0).map_err(map_error)?
        } else {
            0
        };
        let state = Self {
            active,
            revision,
            recents,
            recents_path,
            auth_probe,
        };
        events.commit_project_frame(encode(state.event())?);
        Ok(state)
    }

    pub(crate) fn active(&self) -> Option<&ProjectBinding> {
        self.active.as_ref()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn prepare_selection(
        mut self,
        path: String,
    ) -> Result<PreparedSelection, RequestError> {
        if !valid_absolute_path(&path) || !Path::new(&path).is_dir() {
            return Err(RequestError::InvalidRequest);
        }
        let trusted =
            TrustedProject::new(Path::new(&path)).map_err(|_| RequestError::InvalidRequest)?;
        let binding = load_binding(trusted, &self.auth_probe)?;
        self.revision = next_revision(self.revision)?;
        self.recents = self.recents.with_selection(&binding.info.path)?;
        self.active = Some(binding);
        let frame = encode(self.event()).map_err(|_| RequestError::InvalidRequest)?;
        self.recents.save(&self.recents_path).map_err(|error| {
            eprintln!("event=recent_projects_save_failed kind={:?}", error.kind());
            RequestError::SessionIo
        })?;
        Ok(PreparedSelection { state: self, frame })
    }

    pub(crate) fn plan_auth_refresh(
        &self,
        harness_id: Option<String>,
    ) -> Result<AuthRefreshPlan, RequestError> {
        let active = self.active().ok_or(RequestError::UnsupportedRequest)?;
        if harness_id.as_ref().is_some_and(|id| {
            id.is_empty()
                || id.len() > 128
                || id.chars().any(char::is_control)
                || !active.info.harnesses.contains_key(id)
        }) {
            return Err(RequestError::InvalidRequest);
        }
        Ok(AuthRefreshPlan {
            checkout: active.trusted.checkout().to_owned(),
            harnesses: active.info.harnesses.clone(),
            harness_id,
        })
    }

    pub(crate) fn commit_auth_refresh(
        &mut self,
        updates: AuthUpdates,
    ) -> Result<EventFrame, RequestError> {
        // Stage the change so a failed encode cannot advance the published revision.
        let mut updated = self.clone();
        let active = updated
            .active
            .as_mut()
            .ok_or(RequestError::UnsupportedRequest)?;
        apply_auth_updates(&mut active.info.harnesses, updates);
        updated.revision = next_revision(updated.revision)?;
        let frame = encode(updated.event()).map_err(|_| RequestError::InvalidRequest)?;
        *self = updated;
        Ok(frame)
    }

    fn event(&self) -> ServerEvent {
        ServerEvent::ProjectChanged {
            project: self.active.as_ref().map(|binding| binding.info.clone()),
            recent_projects: self.recents.projects.clone(),
            revision: self.revision,
        }
    }
}

fn valid_absolute_path(path: &str) -> bool {
    !path.contains(['\0', '\r', '\n']) && Path::new(path).is_absolute()
}

fn load_binding(
    trusted: TrustedProject,
    auth_probe: &AuthProbe,
) -> Result<ProjectBinding, RequestError> {
    let checkout = trusted.checkout();
    let path = checkout
        .to_str()
        .filter(|path| valid_absolute_path(path))
        .ok_or(RequestError::InvalidRequest)?;
    let repo = Repository::open(checkout).map_err(|_| RequestError::InvalidRequest)?;
    let config =
        ProjectConfig::load_with_reader(checkout, read_regular_config_file).map_err(|error| {
            match error {
                ProjectConfigError::Read { .. } => RequestError::SessionIo,
                ProjectConfigError::Toml { .. } => RequestError::InvalidRequest,
            }
        })?;
    if config.base_branch.is_empty() || config.base_branch.chars().any(char::is_control) {
        return Err(RequestError::InvalidRequest);
    }
    let home = env::home_dir().ok_or(RequestError::SessionIo)?;
    let profiles =
        load_harnesses_with_reader(&home, checkout, read_regular_config_file).map_err(|error| {
            match error {
                HarnessConfigError::Read { .. } => RequestError::SessionIo,
                HarnessConfigError::Toml { .. } => RequestError::InvalidRequest,
            }
        })?;
    let mut info = ProjectInfo {
        path: path.into(),
        name: checkout
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .into(),
        branch: checkout_branch(&repo)?,
        default_base_branch: config.base_branch.clone(),
        base_branches: vec![config.base_branch.clone()],
        harnesses: profiles
            .into_iter()
            .map(|(id, profile)| (id, ProjectHarness::from(&profile)))
            .collect(),
    };
    auth_probe.populate(&mut info.harnesses, checkout);
    Ok(ProjectBinding {
        trusted,
        config,
        info,
    })
}

fn checkout_branch(repo: &Repository) -> Result<Option<String>, RequestError> {
    match repo.find_reference("HEAD") {
        Ok(head) => Ok(if let Ok(Some(target)) = head.symbolic_target() {
            target.strip_prefix("refs/heads/").map(str::to_owned)
        } else {
            head.target().map(|id| id.to_string()[..7].to_owned())
        }),
        Err(error) if error.code() == ErrorCode::NotFound => Ok(None),
        Err(_) => Err(RequestError::SessionIo),
    }
}

fn next_revision(current: u64) -> Result<u64, RequestError> {
    if current == 0 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| RequestError::SessionIo)?;
        return u64::try_from(elapsed.as_nanos())
            .map(|seed| seed.max(1))
            .map_err(|_| RequestError::SessionIo);
    }
    current.checked_add(1).ok_or(RequestError::SessionIo)
}

#[cfg(test)]
mod tests;
