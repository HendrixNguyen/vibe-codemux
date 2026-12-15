use std::{
    ffi::OsStr,
    fs, io,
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
    if harness == "gemini-cli" {
        return HookConfigGuard::install_antigravity(workspace, ticket).map(Some);
    }
    if harness == "codex" {
        // Codex performs its normal trust review for project hooks. The daemon
        // must not bypass trust for unrelated user and plugin hooks in that run.
        return HookConfigGuard::install_codex(workspace, ticket).map(Some);
    }
    Ok(None)
}

pub(super) struct HookConfigGuard {
    path: PathBuf,
    directory: PathBuf,
    directory_created: bool,
    managed: ManagedEntry,
    original: Option<Vec<u8>>,
    installed: Vec<u8>,
}

enum ManagedEntry {
    Antigravity {
        key: String,
        entry: Value,
    },
    Codex {
        groups: serde_json::Map<String, Value>,
    },
}

impl HookConfigGuard {
    fn install_antigravity(workspace: &Path, ticket: &str) -> io::Result<Self> {
        let directory = workspace.join(".agents");
        let directory_created = match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => false,
            Ok(_) => return Err(invalid_config(".agents must be a real directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&directory)?;
                true
            }
            Err(error) => return Err(error),
        };
        let path = directory.join("hooks.json");
        let original = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                Some(fs::read(&path)?)
            }
            Ok(_) => {
                if directory_created {
                    let _ = fs::remove_dir(&directory);
                }
                return Err(invalid_config(".agents/hooks.json must be a regular file"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut config = match &original {
            Some(bytes) => serde_json::from_slice::<Value>(bytes)
                .map_err(|error| invalid_config(format!("invalid .agents/hooks.json: {error}")))?,
            None => json!({}),
        };
        if !config.is_object() {
            return Err(invalid_config(".agents/hooks.json must contain an object"));
        }
        let key = format!("agent-fleet-{ticket}");
        let entry = antigravity_hooks(ticket);
        let mut restore = original.clone();
        if let Some(existing) = config.get(&key) {
            if existing != &entry {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Antigravity hook name is already configured",
                ));
            }
            config.as_object_mut().unwrap().remove(&key);
            restore = if config.as_object().unwrap().is_empty() {
                None
            } else {
                Some(serde_json::to_vec_pretty(&config).map_err(io::Error::other)?)
            };
        }
        config
            .as_object_mut()
            .unwrap()
            .insert(key.clone(), entry.clone());
        let installed = serde_json::to_vec_pretty(&config).map_err(io::Error::other)?;
        if let Err(error) = fs::write(&path, &installed) {
            if directory_created {
                let _ = fs::remove_dir(&directory);
            }
            return Err(error);
        }
        Ok(Self {
            path,
            directory,
            directory_created,
            managed: ManagedEntry::Antigravity { key, entry },
            original: restore,
            installed,
        })
    }

    fn install_codex(workspace: &Path, ticket: &str) -> io::Result<Self> {
        let directory = workspace.join(".codex");
        let directory_created = match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => false,
            Ok(_) => return Err(invalid_config(".codex must be a real directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&directory)?;
                true
            }
            Err(error) => return Err(error),
        };
        let path = directory.join("hooks.json");
        let original = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                Some(fs::read(&path)?)
            }
            Ok(_) => {
                if directory_created {
                    let _ = fs::remove_dir(&directory);
                }
                return Err(invalid_config(".codex/hooks.json must be a regular file"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut config = match &original {
            Some(bytes) => match serde_json::from_slice::<Value>(bytes) {
                Ok(config) => config,
                Err(error) => {
                    if directory_created {
                        let _ = fs::remove_dir(&directory);
                    }
                    return Err(invalid_config(format!(
                        "invalid .codex/hooks.json: {error}"
                    )));
                }
            },
            None => json!({}),
        };
        if !config.is_object() {
            if directory_created {
                let _ = fs::remove_dir(&directory);
            }
            return Err(invalid_config(".codex/hooks.json must contain an object"));
        }
        let groups = codex_hooks(ticket);
        let mut restore = original.clone();
        let before_cleanup = config.clone();
        remove_codex_groups(&mut config, &groups);
        if config != before_cleanup {
            restore = if config.as_object().is_some_and(serde_json::Map::is_empty) {
                None
            } else {
                Some(serde_json::to_vec_pretty(&config).map_err(io::Error::other)?)
            };
        }
        let hooks = config
            .as_object_mut()
            .unwrap()
            .entry("hooks")
            .or_insert_with(|| json!({}));
        let hooks = hooks
            .as_object_mut()
            .ok_or_else(|| invalid_config(".codex/hooks.json hooks must contain an object"))?;
        for (event, group) in &groups {
            let entries = hooks.entry(event).or_insert_with(|| json!([]));
            let entries = entries.as_array_mut().ok_or_else(|| {
                invalid_config(format!(".codex/hooks.json hooks.{event} must be an array"))
            })?;
            entries.push(group.clone());
        }
        let installed = serde_json::to_vec_pretty(&config).map_err(io::Error::other)?;
        if let Err(error) = fs::write(&path, &installed) {
            if directory_created {
                let _ = fs::remove_dir(&directory);
            }
            return Err(error);
        }
        Ok(Self {
            path,
            directory,
            directory_created,
            managed: ManagedEntry::Codex { groups },
            original: restore,
            installed,
        })
    }
}

impl Drop for HookConfigGuard {
    fn drop(&mut self) {
        let Ok(current) = fs::read(&self.path) else {
            return;
        };
        if current == self.installed {
            match &self.original {
                Some(original) => {
                    let _ = fs::write(&self.path, original);
                }
                None => {
                    let _ = fs::remove_file(&self.path);
                }
            }
        } else if let Ok(mut config) = serde_json::from_slice::<Value>(&current) {
            match &self.managed {
                ManagedEntry::Antigravity { key, entry } => {
                    if let Some(hooks) = config.as_object_mut()
                        && hooks.get(key) == Some(entry)
                    {
                        hooks.remove(key);
                        if hooks.is_empty() && self.original.is_none() {
                            let _ = fs::remove_file(&self.path);
                        } else if let Ok(updated) = serde_json::to_vec_pretty(&config) {
                            let _ = fs::write(&self.path, updated);
                        }
                    }
                }
                ManagedEntry::Codex { groups } => {
                    remove_codex_groups(&mut config, groups);
                    if config.as_object().is_some_and(serde_json::Map::is_empty)
                        && self.original.is_none()
                    {
                        let _ = fs::remove_file(&self.path);
                    } else if let Ok(updated) = serde_json::to_vec_pretty(&config) {
                        let _ = fs::write(&self.path, updated);
                    }
                }
            }
        }
        if self.directory_created {
            let _ = fs::remove_dir(&self.directory);
        }
    }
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

fn remove_codex_groups(config: &mut Value, groups: &serde_json::Map<String, Value>) {
    let Some(root) = config.as_object_mut() else {
        return;
    };
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    for (event, managed) in groups {
        if let Some(entries) = hooks.get_mut(event).and_then(Value::as_array_mut) {
            entries.retain(|entry| entry != managed);
            if entries.is_empty() {
                hooks.remove(event);
            }
        }
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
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
