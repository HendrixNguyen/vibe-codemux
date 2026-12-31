use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use core_protocol::{AuthReadiness, CostTier, HarnessProfile};

use super::{
    ReviewPlan, ReviewRunner, is_denied_env_key, isolate_env, review_prompt, select_reviewer,
};
use crate::artifact_writer::{
    ArtifactSpec, DiffSnapshotMetadata, publish_diff_snapshot, publish_spec,
};
use crate::lead_context::HarnessCapability;

fn cap(
    id: &str,
    supports_headless: bool,
    available: bool,
    auth_readiness: AuthReadiness,
    cost_tier: CostTier,
) -> (String, HarnessCapability) {
    (
        id.to_owned(),
        HarnessCapability {
            command_name: id.to_owned(),
            supports_headless,
            available,
            auth_readiness,
            cost_tier,
            strengths: Vec::new(),
        },
    )
}

#[test]
fn tc_47_14_selects_different_ready_headless_harness() {
    let caps = BTreeMap::from([
        cap(
            "claude-code",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::High,
        ),
        cap("codex", true, true, AuthReadiness::Ready, CostTier::Medium),
    ]);
    assert_eq!(
        select_reviewer("claude-code", None, &caps).unwrap(),
        "codex"
    );
}

#[test]
fn tc_47_15_cost_tier_then_id_tie_break_and_ready_beats_unknown() {
    let caps = BTreeMap::from([
        cap(
            "claude-code",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::High,
        ),
        cap("codex", true, true, AuthReadiness::Ready, CostTier::Medium),
        cap(
            "gemini-cli",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::Low,
        ),
    ]);
    assert_eq!(
        select_reviewer("claude-code", None, &caps).unwrap(),
        "gemini-cli"
    );

    let tie = BTreeMap::from([
        cap("worker", true, true, AuthReadiness::Ready, CostTier::High),
        cap("beta", true, true, AuthReadiness::Ready, CostTier::Low),
        cap("alpha", true, true, AuthReadiness::Ready, CostTier::Low),
    ]);
    assert_eq!(select_reviewer("worker", None, &tie).unwrap(), "alpha");

    let auth_wins = BTreeMap::from([
        cap("worker", true, true, AuthReadiness::Ready, CostTier::High),
        cap(
            "cheap-unknown",
            true,
            true,
            AuthReadiness::Unknown,
            CostTier::Low,
        ),
        cap(
            "expensive-ready",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::High,
        ),
    ]);
    assert_eq!(
        select_reviewer("worker", None, &auth_wins).unwrap(),
        "expensive-ready"
    );
}

#[test]
fn tc_47_16_falls_back_to_worker_when_it_is_the_only_ready_harness() {
    let caps = BTreeMap::from([
        cap("codex", true, true, AuthReadiness::Ready, CostTier::Medium),
        cap(
            "claude-code",
            true,
            false,
            AuthReadiness::NotInstalled,
            CostTier::High,
        ),
        cap(
            "gemini-cli",
            true,
            true,
            AuthReadiness::NotSignedIn,
            CostTier::Low,
        ),
        cap(
            "no-headless",
            false,
            true,
            AuthReadiness::Ready,
            CostTier::Low,
        ),
    ]);
    assert_eq!(select_reviewer("codex", None, &caps).unwrap(), "codex");
}

#[test]
fn tc_47_17_explicit_reviewer_harness_override() {
    let caps = BTreeMap::from([
        cap("codex", true, true, AuthReadiness::Ready, CostTier::Medium),
        cap(
            "claude-code",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::High,
        ),
        cap(
            "gemini-cli",
            true,
            true,
            AuthReadiness::Ready,
            CostTier::Low,
        ),
        cap(
            "down",
            true,
            true,
            AuthReadiness::NotSignedIn,
            CostTier::Low,
        ),
        cap(
            "missing",
            true,
            false,
            AuthReadiness::NotInstalled,
            CostTier::Low,
        ),
        cap(
            "no-headless",
            false,
            true,
            AuthReadiness::Ready,
            CostTier::Low,
        ),
    ]);
    assert_eq!(
        select_reviewer("codex", Some("claude-code"), &caps).unwrap(),
        "claude-code"
    );
    assert_eq!(
        select_reviewer("codex", Some("codex"), &caps).unwrap(),
        "codex"
    );
    for bad in ["ghost", "down", "missing", "no-headless"] {
        let err = select_reviewer("codex", Some(bad), &caps).unwrap_err();
        assert!(err.contains(bad), "expected {bad} in {err}");
    }
}

#[test]
fn tc_47_18_no_ready_harness_is_explicit_error() {
    let caps = BTreeMap::from([
        cap("a", true, false, AuthReadiness::NotInstalled, CostTier::Low),
        cap("b", true, true, AuthReadiness::NotSignedIn, CostTier::Low),
        cap("c", false, true, AuthReadiness::Ready, CostTier::Low),
    ]);
    let err = select_reviewer("a", None, &caps).unwrap_err();
    assert!(err.contains("no ready headless reviewer harness"));

    let workspace = tempfile::tempdir().unwrap();
    fs::create_dir_all(workspace.path().join(".fleet")).unwrap();
    fs::write(
        workspace.path().join(".fleet/harnesses.toml"),
        "[harnesses.claude-code]\nbinary = 'missing-bin-1'\n\
         [harnesses.codex]\nbinary = 'missing-bin-2'\n\
         [harnesses.gemini-cli]\nbinary = 'missing-bin-3'\n\
         [harnesses.kilo-code]\nbinary = 'missing-bin-4'\n\
         [harnesses.opencode]\nbinary = 'missing-bin-5'\n",
    )
    .unwrap();
    let err = ReviewPlan::resolve(workspace.path(), "codex", None, None).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn tc_47_19_env_isolation_strips_case_insensitively() {
    let denied = [
        "FLEET_TICKET_ID",
        "Fleet_Create_Prompt",
        "FLEET_LEAD_CONTEXT_PATH",
        "CLAUDE_SESSION_ID",
        "codex_thread_id",
        "GEMINI_SESSION_ID",
        "OPENCODE_SESSION_ID",
        "Claude_Resume",
        "CLAUDECODE",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "PWD",
        "OLDPWD",
    ];
    let kept = [
        "PATH",
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "HTTPS_PROXY",
        "SSL_CERT_FILE",
        "CODEX_HOME",
        "XDG_CONFIG_HOME",
        "SystemRoot",
    ];
    for key in denied {
        assert!(is_denied_env_key(key.as_ref()), "expected denied: {key}");
    }
    for key in kept {
        assert!(!is_denied_env_key(key.as_ref()), "expected kept: {key}");
    }

    let mut cmd = Command::new("fake");
    let inherited: Vec<(OsString, OsString)> = denied
        .iter()
        .chain(kept.iter())
        .map(|k| (OsString::from(k), OsString::from("val")))
        .collect();
    isolate_env(&mut cmd, inherited);
    let envs: BTreeMap<String, Option<String>> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for key in denied {
        assert!(!envs.contains_key(key), "denied key leaked: {key}");
    }
    for key in kept {
        assert_eq!(envs.get(key).and_then(|v| v.as_deref()), Some("val"));
    }
    assert_eq!(envs.get("CI").and_then(|v| v.as_deref()), Some("1"));
    assert_eq!(envs.get("NO_COLOR").and_then(|v| v.as_deref()), Some("1"));
    assert_eq!(envs.get("TERM").and_then(|v| v.as_deref()), Some("dumb"));
    assert_eq!(
        envs.get("GIT_TERMINAL_PROMPT").and_then(|v| v.as_deref()),
        Some("0")
    );
}

#[test]
fn tc_47_20_argv_has_tiny_file_prompt_and_no_resume_flags() {
    let prompt = review_prompt(3, false);
    let retry_prompt = review_prompt(3, true);
    assert!(prompt.contains("./spec.md"));
    assert!(prompt.contains("./diff-attempt-3.patch"));
    assert!(prompt.len() < 1024);
    assert!(retry_prompt.len() < 1024);
    for text in [&prompt, &retry_prompt] {
        for forbidden in ['"', '&', '|', '<', '>', '^', '%', '!', '(', ')'] {
            assert!(
                !text.contains(forbidden),
                "prompt contains shell char {forbidden}"
            );
        }
    }
    assert!(serde_json::from_str::<serde_json::Value>(&prompt).is_err());

    let profiles = core_protocol::default_profiles();
    for profile in profiles.values() {
        let (_, args) = crate::ticket_session::resolve_launch_args(
            profile,
            core_protocol::CreateTicketMode::Headless,
            Some(&prompt),
        )
        .unwrap();
        for arg in &args {
            for bad in ["--resume", "--continue", "-c", "-r", "--session-id"] {
                assert_ne!(arg, bad);
            }
        }
    }

    let empty_profile = HarnessProfile {
        binary: "x".into(),
        interactive_args: vec![],
        headless_args: vec![],
        prompt_patterns: None,
        log_parser: None,
        strengths: vec![],
        cost_tier: CostTier::Low,
    };
    let err = crate::ticket_session::resolve_launch_args(
        &empty_profile,
        core_protocol::CreateTicketMode::Headless,
        Some(&prompt),
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

fn seed_artifacts(root: &Path, ticket_id: &str, attempt: u8, patch: &[u8]) {
    publish_spec(
        root,
        &ArtifactSpec {
            ticket_id,
            prompt: "Do the task",
            harness_id: "codex",
            base_branch: "main",
            constraints: "None",
        },
    )
    .unwrap();
    publish_diff_snapshot(
        root,
        ticket_id,
        patch,
        &DiffSnapshotMetadata {
            base_oid: "a".repeat(40),
            head_oid: "b".repeat(40),
            dirty: false,
            stats: core_protocol::TicketDiff {
                added: 1,
                removed: 0,
                files_changed: 1,
            },
            attempt,
        },
    )
    .unwrap();
}

#[cfg(unix)]
fn write_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(windows)]
fn write_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    fs::write(&path, format!("@echo off\r\n{body}\r\n")).unwrap();
    path
}

fn plan_for_script(script: &Path, checkout: &Path, deadline: Duration) -> ReviewPlan {
    ReviewPlan {
        executable: script.to_path_buf(),
        profile: HarnessProfile {
            binary: script.to_string_lossy().into_owned(),
            interactive_args: vec![],
            headless_args: vec!["{prompt}".into()],
            prompt_patterns: None,
            log_parser: None,
            strengths: vec![],
            cost_tier: CostTier::Low,
        },
        checkout: checkout.to_path_buf(),
        runner: ReviewRunner {
            deadline,
            max_output: super::MAX_REVIEW_OUTPUT_BYTES,
            injected_env: Vec::new(),
        },
    }
}

#[tokio::test]
async fn tc_47_21_sandbox_contains_exactly_spec_and_patch_outside_workspace() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"diff --git a/x b/x\n");
    let inputs = crate::artifact_writer::read_review_inputs(artifacts.path(), "T-47", 1).unwrap();

    let sandbox = super::Sandbox::create(&inputs, 1, workspace.path()).unwrap();
    let mut entries: Vec<String> = fs::read_dir(sandbox.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["diff-attempt-1.patch", "spec.md"]);
    assert_eq!(
        fs::read(sandbox.path().join("spec.md")).unwrap(),
        inputs.spec
    );
    assert_eq!(
        fs::read(sandbox.path().join("diff-attempt-1.patch")).unwrap(),
        inputs.patch
    );
    assert!(!sandbox.path().starts_with(workspace.path()));
    assert!(!sandbox.path().starts_with(artifacts.path()));
    let inside_err =
        super::Sandbox::create_in(Some(workspace.path()), &inputs, 1, workspace.path())
            .err()
            .expect("sandbox inside workspace must be rejected");
    assert_eq!(inside_err.kind(), std::io::ErrorKind::InvalidInput);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(sandbox.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(sandbox.path().join("spec.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn tc_47_22_reviewer_process_runs_in_sandbox_with_isolated_env() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let evidence_dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    let cwd_file = evidence_dir.path().join("cwd.txt");
    let list_file = evidence_dir.path().join("list.txt");
    let env_file = evidence_dir.path().join("env.txt");
    #[cfg(unix)]
    let script = write_script(
        bin_dir.path(),
        "reviewer",
        &format!(
            "pwd > '{}'\nls -1A > '{}'\nenv > '{}'\necho '{{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}'",
            cwd_file.display(),
            list_file.display(),
            env_file.display()
        ),
    );
    #[cfg(windows)]
    let script = write_script(
        bin_dir.path(),
        "reviewer",
        &format!(
            "cd > \"{}\"\r\ndir /b > \"{}\"\r\nset > \"{}\"\r\necho {{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}",
            cwd_file.display(),
            list_file.display(),
            env_file.display()
        ),
    );

    let mut plan = plan_for_script(&script, workspace.path(), Duration::from_secs(10));
    plan.runner.injected_env = vec![
        (
            OsString::from("FLEET_TICKET_ID"),
            OsString::from("T-LEAKED"),
        ),
        (
            OsString::from("Claude_Session_Id"),
            OsString::from("sess-leaked"),
        ),
    ];
    let mut shutdown = std::future::pending::<()>();
    plan.run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap();

    let cwd = fs::read_to_string(&cwd_file).unwrap();
    let cwd_trimmed = cwd.trim();
    assert!(
        Path::new(cwd_trimmed)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("fleet-goldfish-")
    );
    assert!(!Path::new(cwd_trimmed).starts_with(workspace.path()));

    let mut entries: Vec<String> = fs::read_to_string(&list_file)
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    entries.sort();
    assert_eq!(entries, vec!["diff-attempt-1.patch", "spec.md"]);

    let env_text = fs::read_to_string(&env_file).unwrap();
    let env_upper = env_text.to_ascii_uppercase();
    assert!(!env_upper.contains("FLEET_TICKET_ID="));
    assert!(!env_upper.contains("CLAUDE_SESSION_ID="));
    assert!(env_text.lines().any(|l| l == "CI=1"));
    #[cfg(windows)]
    assert!(
        env_text
            .lines()
            .any(|l| l.to_ascii_lowercase().starts_with("comspec=")
                && l.to_ascii_lowercase().ends_with("\\system32\\cmd.exe"))
    );
}

#[tokio::test]
async fn tc_47_23_sandbox_removed_on_success_failure_and_spawn_error() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let record_dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    let ok_cwd = record_dir.path().join("ok_cwd.txt");
    #[cfg(unix)]
    let ok_script = write_script(
        bin_dir.path(),
        "ok-rev",
        &format!(
            "pwd > '{}'\necho '{{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}'",
            ok_cwd.display()
        ),
    );
    #[cfg(windows)]
    let ok_script = write_script(
        bin_dir.path(),
        "ok-rev",
        &format!(
            "cd > \"{}\"\r\necho {{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}",
            ok_cwd.display()
        ),
    );
    let mut shutdown = std::future::pending::<()>();
    plan_for_script(&ok_script, workspace.path(), Duration::from_secs(10))
        .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap();
    assert!(!Path::new(fs::read_to_string(&ok_cwd).unwrap().trim()).exists());

    // Clear review-attempt-1.json before testing parse failure on a fresh artifact root.
    let parse_artifacts = tempfile::tempdir().unwrap();
    seed_artifacts(parse_artifacts.path(), "T-47", 1, b"patch\n");
    let parse_cwd = record_dir.path().join("parse_cwd.txt");
    #[cfg(unix)]
    let parse_script = write_script(
        bin_dir.path(),
        "parse-fail-rev",
        &format!("pwd >> '{}'\necho not-json", parse_cwd.display()),
    );
    #[cfg(windows)]
    let parse_script = write_script(
        bin_dir.path(),
        "parse-fail-rev",
        &format!("cd >> \"{}\"\r\necho not-json", parse_cwd.display()),
    );
    assert!(
        plan_for_script(&parse_script, workspace.path(), Duration::from_secs(10))
            .run("T-47", 1, Some(parse_artifacts.path()), &mut shutdown)
            .await
            .is_err()
    );
    for line in fs::read_to_string(&parse_cwd).unwrap().lines() {
        assert!(!Path::new(line.trim()).exists());
    }

    let cwd_file = record_dir.path().join("cwd.txt");
    #[cfg(unix)]
    let fail_script = write_script(
        bin_dir.path(),
        "fail-rev",
        &format!("pwd > '{}'\nexit 2", cwd_file.display()),
    );
    #[cfg(windows)]
    let fail_script = write_script(
        bin_dir.path(),
        "fail-rev",
        &format!("cd > \"{}\"\r\nexit /b 2", cwd_file.display()),
    );

    let plan = plan_for_script(&fail_script, workspace.path(), Duration::from_secs(10));
    assert!(
        plan.run("T-47", 1, Some(artifacts.path()), &mut shutdown)
            .await
            .is_err()
    );
    let recorded = fs::read_to_string(&cwd_file).unwrap();
    assert!(!Path::new(recorded.trim()).exists());

    let missing = plan_for_script(
        &bin_dir.path().join("does-not-exist"),
        workspace.path(),
        Duration::from_secs(10),
    );
    assert!(
        missing
            .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn tc_47_24_timeout_kills_entire_subtree() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let pid_dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    #[cfg(unix)]
    let pid_file = pid_dir.path().join("grandchild.pid");
    let cwd_file = pid_dir.path().join("cwd.txt");
    #[cfg(unix)]
    let script = write_script(
        bin_dir.path(),
        "hang",
        &format!(
            "pwd > '{}'\nsleep 30 &\necho $! > '{}'\nwait",
            cwd_file.display(),
            pid_file.display()
        ),
    );
    #[cfg(windows)]
    let script = write_script(
        bin_dir.path(),
        "hang",
        &format!(
            "cd > \"{}\"\r\nping -n 30 127.0.0.1 > nul",
            cwd_file.display()
        ),
    );

    let plan = plan_for_script(&script, workspace.path(), Duration::from_millis(300));
    let mut shutdown = std::future::pending::<()>();
    let started = Instant::now();
    let err = plan
        .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(err.contains("timed out"), "unexpected err: {err}");

    let sandbox_path = fs::read_to_string(&cwd_file).unwrap();
    assert!(!Path::new(sandbox_path.trim()).exists());

    #[cfg(unix)]
    {
        use rustix::process::{Pid, test_kill_process};
        let pid_num: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = Pid::from_raw(pid_num).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while test_kill_process(pid).is_ok() {
            assert!(
                Instant::now() < deadline,
                "grandchild {pid_num} still alive"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn tc_47_25_daemon_shutdown_cancels_review_and_cleans_up() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    let cwd_file = dir.path().join("cwd.txt");
    #[cfg(unix)]
    let script = write_script(
        bin_dir.path(),
        "sleep-rev",
        &format!("pwd > '{}'\nsleep 30", cwd_file.display()),
    );
    #[cfg(windows)]
    let script = write_script(
        bin_dir.path(),
        "sleep-rev",
        &format!(
            "cd > \"{}\"\r\nping -n 30 127.0.0.1 > nul",
            cwd_file.display()
        ),
    );

    let plan = plan_for_script(&script, workspace.path(), Duration::from_secs(30));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let mut shutdown = Box::pin(async move {
        let _ = rx.await;
    });
    let cwd_wait = cwd_file.clone();
    tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cwd_wait.is_file()
            || fs::read_to_string(&cwd_wait)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = tx.send(());
    });
    let err = plan
        .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap_err();
    assert_eq!(err, "goldfish review cancelled by daemon shutdown");
    assert!(
        !artifacts
            .path()
            .join(".fleet/artifacts/T-47/review-attempt-1.json")
            .exists()
    );
    let cwd = fs::read_to_string(&cwd_file).unwrap();
    assert!(!Path::new(cwd.trim()).exists());
}

#[tokio::test]
async fn tc_47_26_exactly_one_bounded_parse_retry_with_fresh_sandbox() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let count_dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    let count_file = count_dir.path().join("count.txt");
    let prompt_file = count_dir.path().join("prompt2.txt");
    #[cfg(unix)]
    let script = write_script(
        bin_dir.path(),
        "retry-rev",
        &format!(
            "echo \"$(pwd)\" >> '{}'\n\
             if [ \"$(wc -l < '{}')\" -eq 1 ]; then\n\
               echo 'not json'\n\
             else\n\
               printf '%s' \"$1\" > '{}'\n\
               echo '{{\"verdict\":\"APPROVE\",\"summary\":\"second try\"}}'\n\
             fi",
            count_file.display(),
            count_file.display(),
            prompt_file.display()
        ),
    );
    #[cfg(windows)]
    let script = write_script(
        bin_dir.path(),
        "retry-rev",
        &format!(
            "if exist \"{}.flag\" goto :second\r\n\
             echo 1 > \"{}.flag\"\r\n\
             cd >> \"{}\"\r\n\
             echo not json\r\n\
             exit /b 0\r\n\
             :second\r\n\
             cd >> \"{}\"\r\n\
             echo %~1 > \"{}\"\r\n\
             echo {{\"verdict\":\"APPROVE\",\"summary\":\"second try\"}}\r\n",
            count_file.display(),
            count_file.display(),
            count_file.display(),
            count_file.display(),
            prompt_file.display()
        ),
    );

    let plan = plan_for_script(&script, workspace.path(), Duration::from_secs(10));
    let mut shutdown = std::future::pending::<()>();
    plan.run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap();

    let lines: Vec<String> = fs::read_to_string(&count_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 2);
    assert_ne!(lines[0], lines[1]);
    let prompt2 = fs::read_to_string(&prompt_file).unwrap();
    assert!(prompt2.starts_with("Retry:"), "prompt2={prompt2}");

    // malformed x2 -> failed closed after 2 invocations
    let art2 = tempfile::tempdir().unwrap();
    seed_artifacts(art2.path(), "T-47", 1, b"patch\n");
    let mal_count = count_dir.path().join("mal2.txt");
    #[cfg(unix)]
    let mal_script = write_script(
        bin_dir.path(),
        "mal2-rev",
        &format!("echo 1 >> '{}'\necho bad", mal_count.display()),
    );
    #[cfg(windows)]
    let mal_script = write_script(
        bin_dir.path(),
        "mal2-rev",
        &format!("echo 1 >> \"{}\"\r\necho bad", mal_count.display()),
    );
    let err = plan_for_script(&mal_script, workspace.path(), Duration::from_secs(10))
        .run("T-47", 1, Some(art2.path()), &mut shutdown)
        .await
        .unwrap_err();
    assert!(err.starts_with("goldfish review failed closed"));
    assert_eq!(fs::read_to_string(&mal_count).unwrap().lines().count(), 2);

    // Non-zero exit -> 1 invocation (no retry)
    let nz_count = count_dir.path().join("nz.txt");
    #[cfg(unix)]
    let nz_script = write_script(
        bin_dir.path(),
        "nz-rev",
        &format!("echo 1 >> '{}'\nexit 1", nz_count.display()),
    );
    #[cfg(windows)]
    let nz_script = write_script(
        bin_dir.path(),
        "nz-rev",
        &format!("echo 1 >> \"{}\"\r\nexit /b 1", nz_count.display()),
    );
    assert!(
        plan_for_script(&nz_script, workspace.path(), Duration::from_secs(10))
            .run("T-47", 1, Some(art2.path()), &mut shutdown)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(&nz_count).unwrap().lines().count(), 1);

    // Timeout -> 1 invocation (no retry)
    let to_count = count_dir.path().join("to.txt");
    #[cfg(unix)]
    let to_script = write_script(
        bin_dir.path(),
        "to-rev",
        &format!("echo 1 >> '{}'\nsleep 5", to_count.display()),
    );
    #[cfg(windows)]
    let to_script = write_script(
        bin_dir.path(),
        "to-rev",
        &format!(
            "echo 1 >> \"{}\"\r\nping -n 5 127.0.0.1 > nul",
            to_count.display()
        ),
    );
    assert!(
        plan_for_script(&to_script, workspace.path(), Duration::from_millis(200))
            .run("T-47", 1, Some(art2.path()), &mut shutdown)
            .await
            .is_err()
    );
    assert_eq!(fs::read_to_string(&to_count).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn tc_47_27_oversized_output_fails_closed_without_deadlock() {
    let artifacts = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let count_dir = tempfile::tempdir().unwrap();
    seed_artifacts(artifacts.path(), "T-47", 1, b"patch\n");

    let count_file = count_dir.path().join("big_count.txt");
    #[cfg(unix)]
    let script = write_script(
        bin_dir.path(),
        "big-out",
        &format!(
            "echo 1 >> '{}'\nhead -c 2000000 /dev/zero | tr '\\0' 'x'",
            count_file.display()
        ),
    );
    #[cfg(windows)]
    let script = write_script(
        bin_dir.path(),
        "big-out",
        &format!(
            "echo 1 >> \"{}\"\r\nfor /L %%i in (1,1,20000) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            count_file.display()
        ),
    );

    let mut plan = plan_for_script(&script, workspace.path(), Duration::from_secs(10));
    plan.runner.max_output = 4096;
    let mut shutdown = std::future::pending::<()>();
    let err = plan
        .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap_err();
    assert!(err.contains("exceeds"), "unexpected err: {err}");
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Stderr overflow with valid stdout + sleeping child must short-circuit in < 5s without retry.
    let err_count = count_dir.path().join("err_count.txt");
    #[cfg(unix)]
    let err_script = write_script(
        bin_dir.path(),
        "big-err",
        &format!(
            "echo 1 >> '{}'\n\
             echo '{{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}'\n\
             head -c 20000 /dev/zero | tr '\\0' 'e' >&2\n\
             sleep 30",
            err_count.display()
        ),
    );
    #[cfg(windows)]
    let err_script = write_script(
        bin_dir.path(),
        "big-err",
        &format!(
            "echo 1 >> \"{}\"\r\n\
             echo {{\"verdict\":\"APPROVE\",\"summary\":\"ok\"}}\r\n\
             (for /L %%i in (1,1,200) do @echo eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee) >&2\r\n\
             ping -n 30 127.0.0.1 > nul",
            err_count.display()
        ),
    );
    let mut err_plan = plan_for_script(&err_script, workspace.path(), Duration::from_secs(30));
    err_plan.runner.max_output = 4096;
    let started = Instant::now();
    let err2 = err_plan
        .run("T-47", 1, Some(artifacts.path()), &mut shutdown)
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(err2.contains("exceeds"), "unexpected err: {err2}");
    assert_eq!(fs::read_to_string(&err_count).unwrap().lines().count(), 1);
}
