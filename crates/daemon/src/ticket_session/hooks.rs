use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::pty::PtyCommand;

pub(super) fn configure(
    command: &mut PtyCommand,
    harness: &str,
    args: &[String],
    endpoint: &OsStr,
    workspace: &Path,
    ticket: &str,
) -> io::Result<Option<HookConfigGuard>> {
    command.env("FLEET_IPC_ENDPOINT", endpoint);

    // Preserve an explicitly selected settings source, including its hooks.
    let has_settings = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--settings" || arg.starts_with("--settings="));
    if harness == "claude-code" && !has_settings {
        command.arg("--settings");
        command.arg(claude_settings().to_string());
    }
    install_for_harness(harness, workspace, ticket)
}

/// Install temporary project hooks for harnesses that use a worktree config.
pub fn install_for_harness(
    harness: &str,
    workspace: &Path,
    ticket: &str,
) -> io::Result<Option<HookConfigGuard>> {
    let (relative_path, managed) = match harness {
        "gemini-cli" => (
            ".agents/hooks.json",
            ManagedEntry::Antigravity {
                key: format!("agent-fleet-{ticket}"),
                entry: antigravity_hooks(ticket),
            },
        ),
        // Keep Codex's normal trust review for project hooks.
        "codex" => (
            ".codex/hooks.json",
            ManagedEntry::Codex {
                groups: codex_hooks(ticket),
            },
        ),
        _ => return Ok(None),
    };
    HookConfigGuard::install(workspace, relative_path, managed).map(Some)
}

pub struct HookConfigGuard {
    path: PathBuf,
    directory_created: bool,
    filter: ManagedHookFilter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedHookFilter {
    relative_path: &'static str,
    managed: ManagedEntry,
    original: Option<Vec<u8>>,
    installed: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ManagedEntry {
    Antigravity {
        key: String,
        entry: Value,
    },
    Codex {
        groups: serde_json::Map<String, Value>,
    },
}

impl ManagedHookFilter {
    pub fn relative_path(&self) -> &Path {
        Path::new(self.relative_path)
    }

    pub fn matches_path(&self, path: &Path) -> bool {
        self.relative_path() == path
    }

    /// Return the worktree content as it would appear after hook cleanup.
    pub fn strip_bytes(&self, current: &[u8]) -> Option<Vec<u8>> {
        if current == self.installed {
            return self.original.clone();
        }
        if let Ok(mut config) = serde_json::from_slice(current) {
            let original = self
                .original
                .as_deref()
                .and_then(|bytes| serde_json::from_slice(bytes).ok());
            if self.managed.remove(&mut config, original.as_ref()) {
                if self.original.is_none()
                    && config.as_object().is_some_and(serde_json::Map::is_empty)
                {
                    return None;
                }
                if let Ok(bytes) = serde_json::to_vec_pretty(&config) {
                    return Some(bytes);
                }
            }
        }
        Some(current.to_vec())
    }
}

impl ManagedEntry {
    fn remove(&self, config: &mut Value, original: Option<&Value>) -> bool {
        match self {
            Self::Antigravity { key, entry } => {
                if let Some(hooks) = config.as_object_mut()
                    && hooks.get(key) == Some(entry)
                {
                    hooks.remove(key);
                    return true;
                }
                false
            }
            Self::Codex { groups } => remove_codex_groups(config, groups, original),
        }
    }

    fn insert(&self, config: &mut serde_json::Map<String, Value>) -> io::Result<()> {
        match self {
            Self::Antigravity { key, entry } => {
                if config.contains_key(key) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "Antigravity hook name is already configured",
                    ));
                }
                config.insert(key.clone(), entry.clone());
            }
            Self::Codex { groups } => {
                let hooks = config
                    .entry("hooks")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(|| {
                        invalid_config(".codex/hooks.json hooks must contain an object")
                    })?;
                for (event, group) in groups {
                    let entries = hooks.entry(event).or_insert_with(|| json!([]));
                    let entries = entries.as_array_mut().ok_or_else(|| {
                        invalid_config(format!(".codex/hooks.json hooks.{event} must be an array"))
                    })?;
                    entries.push(group.clone());
                }
            }
        }
        Ok(())
    }
}

impl HookConfigGuard {
    fn install(
        workspace: &Path,
        relative_path: &'static str,
        managed: ManagedEntry,
    ) -> io::Result<Self> {
        let path = workspace.join(relative_path);
        let directory = path.parent().expect("hook path has a parent directory");
        let mut directory_created = false;
        let mut original = match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => Some(fs::read(&path)?),
                Ok(_) => {
                    return Err(invalid_config(format!(
                        "{relative_path} must be a regular file"
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            },
            Ok(_) => {
                return Err(invalid_config(format!(
                    "parent of {relative_path} must be a real directory"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                directory_created = true;
                None
            }
            Err(error) => return Err(error),
        };
        let mut config = match &original {
            Some(bytes) => serde_json::from_slice::<Value>(bytes)
                .map_err(|error| invalid_config(format!("invalid {relative_path}: {error}")))?,
            None => json!({}),
        };
        if managed.remove(&mut config, None) {
            original = if config.as_object().is_some_and(serde_json::Map::is_empty) {
                None
            } else {
                Some(serde_json::to_vec_pretty(&config).map_err(io::Error::other)?)
            };
        }
        let root = config
            .as_object_mut()
            .ok_or_else(|| invalid_config(format!("{relative_path} must contain an object")))?;
        managed.insert(root)?;
        let installed = serde_json::to_vec_pretty(&config).map_err(io::Error::other)?;
        if directory_created {
            fs::create_dir(directory)?;
        }
        if let Err(error) = fs::write(&path, &installed) {
            if directory_created {
                let _ = fs::remove_dir(directory);
            }
            return Err(error);
        }
        Ok(Self {
            path,
            directory_created,
            filter: ManagedHookFilter {
                relative_path,
                managed,
                original,
                installed,
            },
        })
    }

    pub fn diff_filter(&self) -> ManagedHookFilter {
        self.filter.clone()
    }
}

impl Drop for HookConfigGuard {
    fn drop(&mut self) {
        let directory = self
            .path
            .parent()
            .expect("hook path has a parent directory");
        let workspace = directory.parent().expect("hook directory has a workspace");
        #[cfg(windows)]
        let (Ok(_workspace), Ok(directory_handle)) = (
            crate::dependency_reuse::windows::lock_directory(workspace),
            crate::dependency_reuse::windows::lock_directory(directory),
        ) else {
            return;
        };
        #[cfg(unix)]
        if crate::worktree_recovery::ordinary_directory(workspace)
            .and_then(|()| crate::worktree_recovery::ordinary_directory(directory))
            .is_err()
        {
            return;
        }

        if let Ok(metadata) = self.path.symlink_metadata()
            && metadata.is_file()
        {
            #[cfg(windows)]
            if crate::dependency_reuse::windows::reparse(&metadata) {
                return;
            }
            if let Ok(current) = fs::read(&self.path) {
                match self.filter.strip_bytes(&current) {
                    Some(bytes) if bytes != current => {
                        let _ = restore_hook_file(&self.path, &bytes, metadata.permissions());
                    }
                    None => {
                        let _ = fs::remove_file(&self.path);
                    }
                    Some(_) => {}
                }
            }
        }
        #[cfg(windows)]
        drop(directory_handle);
        if self.directory_created {
            let _ = fs::remove_dir(directory);
        }
    }
}

fn restore_hook_file(path: &Path, bytes: &[u8], permissions: fs::Permissions) -> io::Result<()> {
    // Replace the worktree entry without rewriting the contents of hard links.
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().expect("hook parent"))?;
    temporary.write_all(bytes)?;
    temporary.as_file().set_permissions(permissions)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn antigravity_hooks(ticket: &str) -> Value {
    json!({
        "PreToolUse": [{
            "matcher": "*",
            "hooks": [antigravity_notify(ticket, "PreToolUse")],
        }],
        "Stop": [antigravity_notify(ticket, "Stop")],
    })
}

fn codex_hooks(ticket: &str) -> serde_json::Map<String, Value> {
    let marker = format!("Agent Fleet ticket {ticket}");
    let mut groups = serde_json::Map::new();
    groups.insert(
        "PreToolUse".into(),
        json!({
            "matcher": "Bash",
            "hooks": [codex_notify(ticket, "PreToolUse", &marker)],
        }),
    );
    groups.insert(
        "PermissionRequest".into(),
        json!({
            "matcher": "Bash",
            "hooks": [codex_notify(ticket, "Notification", &marker)],
        }),
    );
    groups.insert(
        "Stop".into(),
        json!({"hooks": [codex_notify(ticket, "Stop", &marker)]}),
    );
    groups
}

fn codex_notify(ticket: &str, event: &str, marker: &str) -> Value {
    let ticket = shell_words::quote(ticket);
    json!({
        "type": "command",
        "command": format!("fleet-ctl notify --ticket {ticket} --event {event} --hook-stdin"),
        "statusMessage": marker,
        "timeout": 2,
    })
}

fn remove_codex_groups(
    config: &mut Value,
    groups: &serde_json::Map<String, Value>,
    original: Option<&Value>,
) -> bool {
    let Some(root) = config.as_object_mut() else {
        return false;
    };
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let original_hooks = original
        .and_then(|config| config.get("hooks"))
        .and_then(Value::as_object);
    let mut removed = false;
    for (event, managed) in groups {
        if let Some(entries) = hooks.get_mut(event).and_then(Value::as_array_mut) {
            let before = entries.len();
            entries.retain(|entry| entry != managed);
            if entries.len() != before {
                removed = true;
                let was_empty = original_hooks
                    .and_then(|hooks| hooks.get(event))
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty);
                if entries.is_empty() && !was_empty {
                    hooks.remove(event);
                }
            }
        }
    }
    if removed && hooks.is_empty() && original_hooks.is_none() {
        root.remove("hooks");
    }
    removed
}

fn antigravity_notify(ticket: &str, event: &str) -> Value {
    let ticket = shell_words::quote(ticket);
    json!({
        "type": "command",
        "command": format!("fleet-ctl notify --ticket {ticket} --event {event} --hook-stdin"),
        "timeout": 2,
    })
}

fn invalid_config(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn claude_settings() -> Value {
    json!({
        "hooks": {
            "PreToolUse": [notify("PreToolUse")],
            // Claude's permission notifications are delayed. PermissionRequest
            // observes the pending dialog without making a permission decision.
            "PermissionRequest": [notify("Notification")],
            "Stop": [notify("Stop")],
        },
    })
}

fn notify(event: &str) -> Value {
    json!({ "hooks": [{
        "type": "command",
        "command": format!("fleet-ctl notify --event {event} --hook-stdin"),
        "timeout": 2,
    }] })
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};

    use super::*;

    fn launch(harness: &str, args: &[&str]) -> Vec<OsString> {
        let workspace = tempfile::tempdir().unwrap();
        let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
        let mut command = PtyCommand::new("fixture");
        let endpoint = OsStr::new("endpoint with spaces");
        let _hooks = configure(
            &mut command,
            harness,
            &args,
            endpoint,
            workspace.path(),
            "T-1",
        )
        .unwrap();
        command.args(&args);

        #[cfg(unix)]
        {
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| { key == "FLEET_IPC_ENDPOINT" && value == Some(endpoint) })
            );
            command.get_args().map(OsStr::to_owned).collect()
        }
        #[cfg(windows)]
        {
            assert_eq!(command.get_env("FLEET_IPC_ENDPOINT"), Some(endpoint));
            command.get_argv()[1..].to_vec()
        }
    }

    #[test]
    fn hook_teardown_preserves_other_hard_links() {
        let workspace = tempfile::tempdir().unwrap();
        let hook_path = workspace.path().join(".codex/hooks.json");
        fs::create_dir(hook_path.parent().unwrap()).unwrap();
        let original = br#"{"user":true}"#;
        fs::write(&hook_path, original).unwrap();
        let guard = install_for_harness("codex", workspace.path(), "T-1")
            .unwrap()
            .unwrap();
        let linked = workspace.path().join("linked.json");
        fs::hard_link(&hook_path, &linked).unwrap();
        let installed = fs::read(&linked).unwrap();
        drop(guard);
        assert_eq!(fs::read(&hook_path).unwrap(), original);
        assert_eq!(fs::read(linked).unwrap(), installed);
    }

    #[test]
    fn managed_hook_filter_preserves_user_bytes_and_strips_only_managed_entries() {
        for harness in ["codex", "gemini-cli"] {
            let workspace = tempfile::tempdir().unwrap();
            let install = || {
                install_for_harness(harness, workspace.path(), "T-1")
                    .unwrap()
                    .unwrap()
            };
            let guard = install();
            let filter = guard.diff_filter();
            let path = workspace.path().join(filter.relative_path());
            let installed = fs::read(&path).unwrap();
            assert_eq!(filter.strip_bytes(&installed), None);
            let mut reformatted = installed;
            reformatted.push(b'\n');
            assert_eq!(filter.strip_bytes(&reformatted), None);
            drop(guard);

            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = br#"{"user":{"Stop":[]}}"#;
            fs::write(&path, original).unwrap();
            let guard = install();
            let filter = guard.diff_filter();
            let installed = fs::read(&path).unwrap();
            assert_eq!(
                filter.strip_bytes(&installed).as_deref(),
                Some(original.as_slice())
            );

            let mut config: Value = serde_json::from_slice(&installed).unwrap();
            config["extra"] = json!({"enabled": true});
            let edited = serde_json::to_vec(&config).unwrap();
            let expected = json!({"user": {"Stop": []}, "extra": {"enabled": true}});
            let stripped = filter.strip_bytes(&edited).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&stripped).unwrap(),
                expected
            );
            for bytes in [b"{\"new\": []}\n".as_slice(), b"{ broken\n", b"{}"] {
                assert_eq!(filter.strip_bytes(bytes).as_deref(), Some(bytes));
            }
            fs::write(&path, edited).unwrap();
            drop(guard);
            assert_eq!(fs::read(path).unwrap(), stripped);
        }
    }

    #[test]
    fn claude_observes_hooks_without_shell_interpolation_or_worktree_writes() {
        let args = launch("claude-code", &["--", "inspect this worktree"]);
        assert_eq!(args[0], "--settings");
        assert_eq!(args[2..], ["--", "inspect this worktree"]);
        let settings: Value = serde_json::from_str(args[1].to_str().unwrap()).unwrap();
        for (hook, event) in [
            ("PreToolUse", "PreToolUse"),
            ("PermissionRequest", "Notification"),
            ("Stop", "Stop"),
        ] {
            let hook = &settings["hooks"][hook][0]["hooks"][0];
            assert_eq!(hook["type"], "command");
            assert_eq!(
                hook["command"].as_str().unwrap(),
                format!("fleet-ctl notify --event {event} --hook-stdin")
            );
        }
    }

    #[test]
    fn keeps_explicit_claude_settings_and_unmodified_args_for_other_harnesses() {
        for args in [
            ["--settings", "user settings.json"],
            ["--settings=user settings.json", "--verbose"],
        ] {
            assert_eq!(launch("claude-code", &args), args);
        }
        for harness in ["gemini-cli", "kilo-code", "custom"] {
            assert_eq!(launch(harness, &["--verbose"]), ["--verbose"]);
        }
    }

    #[test]
    fn codex_installs_ticket_hooks_without_bypassing_hook_trust() {
        let workspace = tempfile::tempdir().unwrap();
        let codex_dir = workspace.path().join(".codex");
        std::fs::create_dir(&codex_dir).unwrap();
        let hooks_path = codex_dir.join("hooks.json");
        let original = json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{"type": "command", "command": "existing-hook"}]
                }]
            }
        });
        std::fs::write(&hooks_path, serde_json::to_vec(&original).unwrap()).unwrap();

        let mut command = PtyCommand::new("codex");
        let hooks = configure(
            &mut command,
            "codex",
            &[],
            OsStr::new("endpoint"),
            workspace.path(),
            "T-44",
        )
        .unwrap();
        #[cfg(unix)]
        assert!(
            !command
                .get_args()
                .any(|arg| arg == "--dangerously-bypass-hook-trust")
        );
        #[cfg(windows)]
        assert!(
            !command
                .get_argv()
                .iter()
                .any(|arg| arg == "--dangerously-bypass-hook-trust")
        );

        let config: Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            config["hooks"]["SessionStart"],
            original["hooks"]["SessionStart"]
        );
        let pre_tool = &config["hooks"]["PreToolUse"][0];
        assert_eq!(pre_tool["matcher"], "Bash");
        assert!(
            pre_tool["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--ticket T-44 --event PreToolUse --hook-stdin")
        );
        assert!(
            config["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--ticket T-44 --event Notification --hook-stdin")
        );
        assert!(
            config["hooks"]["Stop"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--ticket T-44 --event Stop --hook-stdin")
        );

        drop(hooks);
        let restored: Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn antigravity_installs_workspace_hooks_and_removes_only_its_entry() {
        let workspace = tempfile::tempdir().unwrap();
        let agents = workspace.path().join(".agents");
        std::fs::create_dir(&agents).unwrap();
        let hooks_path = agents.join("hooks.json");
        let original = br#"{"existing":{"Stop":[]}}"#;
        std::fs::write(&hooks_path, original).unwrap();

        let args = Vec::new();
        let mut command = PtyCommand::new("agy");
        let endpoint = OsStr::new("endpoint with spaces");
        let hooks = configure(
            &mut command,
            "gemini-cli",
            &args,
            endpoint,
            workspace.path(),
            "T-42",
        )
        .unwrap()
        .unwrap();

        let config: Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(config["existing"]["Stop"], json!([]));
        let fleet = &config["agent-fleet-T-42"];
        assert_eq!(fleet["PreToolUse"][0]["matcher"], "*");
        assert_eq!(fleet["Stop"][0]["type"], "command");
        assert!(
            fleet["PreToolUse"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("--event PreToolUse --hook-stdin")
        );
        drop(hooks);
        assert_eq!(std::fs::read(&hooks_path).unwrap(), original);
    }

    #[test]
    fn antigravity_recovers_a_stale_managed_hook_from_a_previous_session() {
        let workspace = tempfile::tempdir().unwrap();
        let agents = workspace.path().join(".agents");
        std::fs::create_dir(&agents).unwrap();
        let hooks_path = agents.join("hooks.json");
        let stale = json!({"agent-fleet-T-43": antigravity_hooks("T-43")});
        std::fs::write(&hooks_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let mut command = PtyCommand::new("agy");
        let hooks = configure(
            &mut command,
            "gemini-cli",
            &[],
            OsStr::new("endpoint"),
            workspace.path(),
            "T-43",
        )
        .unwrap()
        .unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(config["agent-fleet-T-43"]["Stop"][0]["type"], "command");
        drop(hooks);
        assert!(!hooks_path.exists());
    }
}
