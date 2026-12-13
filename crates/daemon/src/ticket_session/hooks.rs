use std::ffi::OsStr;

use serde_json::{Value, json};

use crate::pty::PtyCommand;

pub(super) fn configure(
    command: &mut PtyCommand,
    harness: &str,
    args: &[String],
    endpoint: &OsStr,
) {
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
        let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
        let mut command = PtyCommand::new("fixture");
        let endpoint = OsStr::new("endpoint with spaces");
        configure(&mut command, harness, &args, endpoint);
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
        for harness in ["codex", "gemini-cli", "kilo-code", "custom"] {
            assert_eq!(launch(harness, &["--verbose"]), ["--verbose"]);
        }
    }
}
