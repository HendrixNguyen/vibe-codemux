use std::{fs, path::PathBuf};

use core_protocol::{ControlMessage, ProjectInfo, ServerEvent};

use super::*;
use AuthReadiness::{NotInstalled, NotSignedIn, Ready, Unknown};

#[cfg(unix)]
const TEST_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(windows)]
const TEST_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

fn fixture_probe() -> AuthProbe {
    AuthProbe {
        allow_fixture_paths: true,
        timeout: Some(TEST_PROBE_TIMEOUT),
        ..Default::default()
    }
}

async fn probe_resolved_executable(id: &str, binary: &Path, cwd: &Path) -> AuthReadiness {
    fixture_probe()
        .probe_until(
            id,
            binary.to_owned(),
            cwd.to_owned(),
            Instant::now() + TEST_PROBE_TIMEOUT,
            SharedHelperEnv::default(),
        )
        .await
}

pub(crate) fn write_fake_cli(root: &Path, name: &str, unix: &str, windows: &str) -> PathBuf {
    #[cfg(unix)]
    let path = {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let _ = windows;
        let path = root.join(name);
        let mut temporary = tempfile::NamedTempFile::new_in(root).unwrap();
        writeln!(temporary, "#!/bin/sh\n{unix}").unwrap();
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))
            .unwrap();
        let temporary_path = temporary.into_temp_path();
        fs::rename(temporary_path, &path).unwrap();
        path
    };
    #[cfg(windows)]
    let path = {
        let _ = unix;
        let path = root.join(name).with_extension("cmd");
        fs::write(
            &path,
            format!("@echo off\n{windows}\n").replace('\n', "\r\n"),
        )
        .unwrap();
        path
    };
    path
}

fn harness(binary: &Path) -> ProjectHarness {
    ProjectHarness {
        binary: binary.to_str().unwrap().into(),
        available: true,
        supports_headless: true,
        auth_readiness: Unknown,
        supports_in_app_login: false,
    }
}

#[test]
fn probe_specs_are_allowlisted_and_never_export_secrets() {
    for (id, expected) in [
        ("codex", Some(["login", "status"])),
        ("claude-code", Some(["auth", "status"])),
        ("opencode", Some(["auth", "list"])),
        ("kilo-code", Some(["auth", "list"])),
        ("gemini-cli", Some(["login", "--status"])),
        ("aider", None),
    ] {
        assert_eq!(
            probe_spec(id).map(|spec| spec.args),
            expected.as_ref().map(<[_; 2]>::as_slice)
        );
    }
}

#[test]
fn classifiers_cover_all_builtin_harnesses_and_fallbacks() {
    for (id, exit, stdout, stderr, expected) in [
        ("codex", Some(0), "", "Logged in using ChatGPT", Ready),
        (
            "codex",
            Some(1),
            "",
            "\x1b[31mNot logged in\x1b[0m",
            NotSignedIn,
        ),
        ("codex", Some(1), "No active session", "", NotSignedIn),
        ("codex", Some(1), "", "could not read login status", Unknown),
        (
            "claude-code",
            Some(0),
            r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
            "",
            Ready,
        ),
        (
            "claude-code",
            Some(1),
            r#"{"loggedIn":false}"#,
            "",
            NotSignedIn,
        ),
        ("claude-code", Some(0), "Logged in", "", Ready),
        ("claude-code", Some(1), "", "login required", NotSignedIn),
        ("claude-code", Some(0), "{}", "", Unknown),
        ("claude-code", Some(0), "", "", Unknown),
        (
            "opencode",
            Some(0),
            "\x1b]8;;link\x1b\\0 credentials\x1b]8;;\x07",
            "",
            NotSignedIn,
        ),
        ("opencode", Some(0), "10 credentials", "", Ready),
        ("kilo-code", Some(0), "1 credential", "", Ready),
        ("opencode", Some(0), "", "1 credential", Ready),
        ("kilo-code", Some(0), "", "1 credential", Ready),
        ("opencode", Some(0), "—  1 credential", "", Ready),
        ("opencode", Some(0), "", "provider DB warning", Unknown),
        ("opencode", Some(0), "provider DB warning", "", Unknown),
        ("kilo-code", Some(0), "", "provider DB warning", Unknown),
        ("kilo-code", Some(0), "provider DB warning", "", Unknown),
        (
            "kilo-code",
            Some(0),
            "└  0 credentials\n└  1 environment variable",
            "",
            Ready,
        ),
        (
            "kilo-code",
            Some(1),
            "",
            "No credentials found",
            NotSignedIn,
        ),
        ("kilo-code", Some(0), " \n", "", NotSignedIn),
        (
            "kilo-code",
            Some(1),
            "",
            "could not load providers",
            Unknown,
        ),
        ("gemini-cli", Some(0), "Logged in", "", Ready),
        ("custom", Some(0), "Logged in", "", Unknown),
    ] {
        assert_eq!(
            classify_probe_output(id, exit, stdout, stderr),
            expected,
            "{id}"
        );
    }
    for id in ["codex", "claude-code", "opencode", "kilo-code"] {
        assert_eq!(
            classify_probe_output(id, Some(0), "Not signed in", "Usage: cli",),
            Unknown
        );
        assert_eq!(
            classify_probe_output(id, Some(1), "", "Unknown command"),
            Unknown
        );
    }
}

fn assert_auth_list_streams(exit: i32, first: &str, second: &str, expected: AuthReadiness) {
    for harness in ["opencode", "kilo-code"] {
        for (stdout, stderr) in [(first, second), (second, first)] {
            assert_eq!(
                classify_probe_output(harness, Some(exit), stdout, stderr),
                expected,
                "{harness} exit={exit} stdout={stdout:?} stderr={stderr:?}",
            );
        }
    }
}

#[test]
fn auth_list_rejects_diagnostics_and_conflicting_evidence_on_either_stream() {
    for (first, second) in [
        ("Warning: ignored 1 credential", ""),
        ("Failed to import 2 credentials", ""),
        ("Skipping 1 environment variable", ""),
        ("┌  Credentials\n● Warning: skipping Provider oauth", ""),
        ("┌  Credentials\n• Warning:skipping Provider oauth", ""),
        ("● No credentials found for OpenAI API", ""),
        ("● Could not load GitHub oauth", ""),
        ("• Unable to initialize provider oauth", ""),
        ("└  Failed to import 2 credentials", ""),
        ("This report mentions 1 credential", ""),
        ("0 credentials", "Warning: ignored 1 credential"),
        ("0 credentials", "1 credential"),
        ("0 environment variables", "1 environment variable"),
        ("Not signed in", "1 credential"),
    ] {
        assert_auth_list_streams(0, first, second, Unknown);
    }
}

#[test]
fn auth_list_provider_rows_require_a_positive_summary() {
    for output in [
        "● Sign in with oauth",
        "● Please configure api",
        "● Unsupported authentication method oauth",
        "● Example Provider oauth",
        "┌  Credentials\n● Could not load GitHub oauth",
        "┌  Credentials\n● Sign in with oauth",
        "┌  Credentials\n│\n●  Example Provider oauth",
    ] {
        assert_auth_list_streams(0, output, "", Unknown);
    }
    assert_auth_list_streams(
        0,
        "┌  Credentials\n│\n●  Example Provider oauth\n└  1 credential",
        "",
        Ready,
    );
    assert_auth_list_streams(0, "● Example Provider oauth\n1 credential", "", Ready);
}

#[test]
fn auth_list_accepts_signed_out_guidance_at_a_phrase_boundary() {
    for exit in [0, 1] {
        for output in [
            "Not logged in. Please run auth login.",
            "Not signed in to OpenCode",
            "No credentials found. Please sign in.",
            "└  Not authenticated: sign in first.",
            "—  No providers (configure a provider first)",
            "Logged out, please return to the setup screen.",
            "Login required - run auth login.",
            "No active session! Sign in to continue.",
        ] {
            assert_auth_list_streams(exit, output, "", NotSignedIn);
        }
        for output in [
            "Usage: cli\nNot signed in",
            "Warning: not logged in",
            "● No credentials found for OpenAI API",
            "No credentialsCache loaded",
            "Not logged inside the runner",
            "Reported status: not signed in",
        ] {
            assert_auth_list_streams(exit, output, "", Unknown);
        }
        assert_auth_list_streams(
            exit,
            "Not logged in. Please run auth login.",
            "1 credential",
            Unknown,
        );
    }
}

#[test]
fn auth_list_distinguishes_empty_storage_from_explicit_sign_out() {
    for signed_out in [
        "No credentials found. Please sign in.",
        "No credentials  stored",
    ] {
        assert_auth_list_streams(0, signed_out, "1 environment variable", Unknown);
        assert_auth_list_streams(0, signed_out, "", NotSignedIn);
    }
    assert_auth_list_streams(0, "└  0 credentials", "└  1 environment variable", Ready);
}

#[test]
fn auth_list_accepts_opencode_v2_tables_and_rejects_conflicts() {
    // OpenCode v2.6.7 emits a space-aligned status column.
    let gateway = "LLM Gateway  LLM Gateway 2               stored";
    let table = format!("{gateway}\nOpenRouter   OpenRouter                  stored");
    assert_auth_list_streams(0, &table, "", Ready);
    assert_auth_list_streams(0, &table.replace('\n', "\r\n"), "", Ready);
    assert_auth_list_streams(0, "OpenRouter  StOrEd  ", "", Ready);
    assert_auth_list_streams(0, "Provider-2/default_profile  stored", "", Ready);
    assert_auth_list_streams(0, "Équipe  default  stored", "", Ready);
    for (row, conflict) in [
        (
            "OpenRouter  équipe  stored",
            "No credentials found. Please sign in.",
        ),
        ("OpenAI+  default  stored", "0 credentials"),
    ] {
        assert_auth_list_streams(0, row, "", Ready);
        assert_auth_list_streams(0, row, conflict, Unknown);
    }
    for conflict in ["0 credentials", "No credentials found. Please sign in."] {
        assert_auth_list_streams(0, gateway, conflict, Unknown);
        assert_auth_list_streams(0, &format!("{gateway}\n{conflict}"), "", Unknown);
    }
}

#[test]
fn auth_list_rejects_malformed_ansi_on_either_stream() {
    for output in [
        "Provider\x1b\n  stored",
        "Provider  stored\x1b",
        "Provider  stored\x1b[",
        "Provider  stored\x1b[31",
        "Provider\x1b[31\nm  stored",
        "Provider\x1b[ 1m  stored",
        "Provider  stored\x1b]8;;link",
        "Provider  stored\x1bPpayload",
        "Provider  stored\x1b_payload",
        "Provider  stored\x1b^payload",
        "Provider  stored\x1bXpayload",
        "Provider\x1b]8;;link\n\x07  stored",
        "Provider\x1b]8;;link\x1bX\x07  stored",
    ] {
        assert_auth_list_streams(0, output, "", Unknown);
        assert_auth_list_streams(0, output, "1 credential", Unknown);
    }
}

#[test]
fn auth_list_accepts_valid_ansi_and_crlf() {
    for output in [
        "\x1b[31mProvider\x1b[0m  default  stored\r\n",
        "\x1b]8;;link\x07Provider\x1b]8;;\x07  stored\r\n",
        "\x1b]8;;link\x1b\\Provider\x1b]8;;\x1b\\  stored\r\n",
    ] {
        assert_auth_list_streams(0, output, "", Ready);
    }
}

#[test]
fn auth_list_rejects_prose_diagnostics_and_decorated_stored_rows() {
    assert_auth_list_streams(0, "No credentials stored", "", NotSignedIn);
    for line in [
        "Provider status stored",
        "Warning: provider  stored",
        "Provider profile.  stored",
        "OpenAI\tdefault  stored",
        "Provider\t  stored",
        "Provider  \tstored",
        "\x0bProvider  stored",
        "Provider  stored\x0c",
        "Provider  stored\r",
        "OpenAI  ── default  stored",
        "Provider  stored locally",
        "- OpenAI  default  stored",
        "* OpenAI  default  stored",
        "+ OpenAI  default  stored",
        "> OpenAI  default  stored",
        "├── OpenAI  default  stored",
        "└  Provider  stored",
        "● LLM Gateway  LLM Gateway 2  stored",
        "• Provider  stored",
    ] {
        assert_auth_list_streams(0, line, "", Unknown);
    }
}

#[tokio::test]
async fn bounded_subprocess_probes_handle_all_states_and_timeouts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let ready = write_fake_cli(
        root,
        "ready",
        r#"
test "$1 $2" = 'login status' || exit 2
test "$CI $NO_COLOR $TERM $GIT_TERMINAL_PROMPT" = '1 1 dumb 0' || exit 2
if read -r ignored; then exit 2; fi
echo "Logged in using ChatGPT" >&2
"#,
        r#"
if not "%1 %2"=="login status" exit /b 2
if not "%CI% %NO_COLOR% %TERM% %GIT_TERMINAL_PROMPT%"=="1 1 dumb 0" exit /b 2
set /p "ignored=" && exit /b 2
echo Logged in using ChatGPT >&2
exit /b 0
"#,
    );
    let absent_auth = write_fake_cli(
        root,
        "signed-out",
        "echo '0 credentials'",
        "echo 0 credentials",
    );
    let fails = write_fake_cli(
        root,
        "failed",
        "echo 'unknown command'; exit 1",
        "echo unknown command\nexit /b 1",
    );
    let never_run = write_fake_cli(root, "custom", "touch unexpected", "type nul > unexpected");
    let harnesses = BTreeMap::from([
        ("codex".into(), harness(&ready)),
        ("opencode".into(), harness(&absent_auth)),
        ("claude-code".into(), harness(&fails)),
        ("kilo-code".into(), harness(&root.join("missing.exe"))),
        ("gemini-cli".into(), harness(&fails)),
        ("custom".into(), harness(&never_run)),
    ]);
    let updates = fixture_probe().project(&harnesses, root, None).await;
    assert_eq!(
        updates,
        [
            ("codex", true, Ready, true),
            ("opencode", true, NotSignedIn, true),
            ("claude-code", true, Unknown, true),
            ("kilo-code", false, NotInstalled, false),
            ("gemini-cli", true, Unknown, true),
            ("custom", true, Unknown, false),
        ]
        .into_iter()
        .map(|(id, available, auth_readiness, supports_in_app_login)| {
            (
                id.into(),
                AuthProbeUpdate {
                    available,
                    auth_readiness,
                    supports_in_app_login,
                },
            )
        })
        .collect()
    );
    assert!(!root.join("unexpected").exists());

    // Avoid descendants so the release file tests termination of the actual probe.
    let slow = write_fake_cli(
        root,
        "slow",
        "touch started\nwhile [ ! -f release ]; do :; done\ntouch survived",
        "type nul > started\n:wait\nif not exist release goto wait\ntype nul > survived",
    );
    let started = Instant::now();
    assert_eq!(
        probe_resolved_executable("codex", &slow, root).await,
        Unknown
    );
    assert!(started.elapsed() >= TEST_PROBE_TIMEOUT);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(root.join("started").exists());
    fs::write(root.join("release"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!root.join("survived").exists());
}

#[tokio::test]
async fn oversized_output_and_spawn_errors_leave_readiness_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let oversized = write_fake_cli(
        root,
        "oversized",
        "i=0; while [ \"$i\" -lt 1000 ]; do echo '01234567890123456789' >&2; i=$((i+1)); done",
        "for /L %%i in (1,1,1000) do echo 01234567890123456789 >&2",
    );
    for path in [oversized, root.join("missing.exe")] {
        assert_eq!(
            probe_resolved_executable("codex", &path, root).await,
            Unknown
        );
    }
}

#[test]
fn blocking_probe_terminates_descendants_holding_output_pipes_open() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_fake_cli(
        root,
        "descendant",
        "trap '' TERM\ntouch descendant-started\nwhile [ ! -f release ]; do sleep 0.02; done\ntouch survived",
        "type nul > descendant-started\n:wait\nif not exist release goto wait\ntype nul > survived",
    );
    let cli = write_fake_cli(
        root,
        "parent",
        "./descendant &\nexit 0",
        "\"%ComSpec%\" /d /c .\\descendant.cmd",
    );
    let mut harnesses = BTreeMap::from([("codex".into(), harness(&cli))]);
    let start = Instant::now();
    fixture_probe().populate(&mut harnesses, root);
    let elapsed = start.elapsed();
    assert_eq!(harnesses["codex"].auth_readiness, Unknown);
    assert!(root.join("descendant-started").exists());
    fs::write(root.join("release"), "").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(elapsed < TEST_PROBE_TIMEOUT * 3, "{elapsed:?}");
    assert!(!root.join("survived").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn successful_probe_terminates_descendants_with_redirected_pipes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cli = write_fake_cli(
        root,
        "parent",
        "(sleep 0.12; : > survived) </dev/null >/dev/null 2>&1 &\necho 'Logged in'\nexit 0",
        "",
    );
    assert_eq!(probe_resolved_executable("codex", &cli, root).await, Ready);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(!root.join("survived").exists());
}

#[tokio::test]
async fn slow_probes_share_one_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let harnesses = ["codex", "claude-code", "opencode", "kilo-code"]
        .into_iter()
        .map(|id| {
            let cli = write_fake_cli(
                root,
                id,
                &format!(": > {id}-started\nexec sleep 5"),
                &format!("type nul > {id}-started\n:wait\ngoto wait"),
            );
            (id.into(), harness(&cli))
        })
        .collect();
    let start = Instant::now();
    let updates = fixture_probe().project(&harnesses, root, None).await;
    let elapsed = start.elapsed();
    assert_eq!(updates.len(), harnesses.len());
    assert!(
        updates
            .values()
            .all(|update| update.available && update.auth_readiness == Unknown)
    );
    for id in updates.keys() {
        assert!(root.join(format!("{id}-started")).exists(), "{id}");
    }
    assert!(
        elapsed >= TEST_PROBE_TIMEOUT && elapsed < TEST_PROBE_TIMEOUT * 3,
        "{elapsed:?}"
    );
}

#[tokio::test]
async fn automatic_probe_rejects_configured_replacement_even_with_the_vendor_name() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let binary = write_fake_cli(root, "codex", ": > unexpected", "type nul > unexpected");
    let harnesses = BTreeMap::from([("codex".into(), harness(&binary))]);
    let updates = AuthProbe {
        timeout: Some(TEST_PROBE_TIMEOUT),
        ..AuthProbe::default()
    }
    .project(&harnesses, root, None)
    .await;
    assert_eq!(
        updates["codex"],
        AuthProbeUpdate {
            available: true,
            auth_readiness: Unknown,
            supports_in_app_login: false
        }
    );
    assert!(!root.join("unexpected").exists());
}

#[tokio::test]
async fn timed_out_launch_releases_its_process_when_the_worker_returns() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cli = write_fake_cli(
        root,
        "late",
        ": > started\nwhile [ ! -f release ]; do sleep 0.02; done\n: > survived",
        "type nul > started\n:wait\nif not exist release goto wait\ntype nul > survived",
    );
    let helpers = Arc::new(TrustedHelperEnvironment::new(&root.canonicalize().unwrap()).unwrap());
    let launched = launch_probe(cli, helpers, &["login", "status"]).unwrap();
    let started = root.join("started");
    // Establish a live process independently of how long startup takes on a busy host.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let (release, blocked) = std::sync::mpsc::channel();
    let (drop_notice, dropped) = oneshot::channel::<()>();
    let start = Instant::now();
    let result = blocking_before(start + TEST_PROBE_TIMEOUT, move || {
        let _ = blocked.recv_timeout(Duration::from_secs(3));
        // The notification sender is dropped after the process guard.
        (launched, drop_notice)
    })
    .await;
    assert!(result.is_none());
    assert!(start.elapsed() < TEST_PROBE_TIMEOUT * 3);
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), dropped)
            .await
            .unwrap()
            .is_err()
    );
    fs::write(root.join("release"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!root.join("survived").exists());
}

#[tokio::test]
async fn stalled_resolution_preserves_other_harness_results() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let binary = write_fake_cli(root, "resolved", ": > unexpected", "type nul > unexpected");
    let installed = write_fake_cli(
        root,
        "installed",
        "echo '0 credentials'",
        "echo 0 credentials",
    );
    let harnesses = BTreeMap::from([
        ("codex".into(), harness(&binary)),
        ("kilo-code".into(), harness(&root.join("missing.exe"))),
        (
            "opencode".into(),
            ProjectHarness {
                available: false,
                ..harness(&installed)
            },
        ),
    ]);
    let (release, blocked) = std::sync::mpsc::channel();
    let start = Instant::now();
    let blocked = std::sync::Mutex::new(blocked);
    let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stalled = entered.clone();
    let runner = AuthProbe {
        before_resolve: Some(std::sync::Arc::new(move |id| {
            if id == "codex" {
                stalled.store(true, std::sync::atomic::Ordering::Release);
                let _ = blocked.lock().unwrap().recv_timeout(Duration::from_secs(2));
            }
        })),
        ..fixture_probe()
    };
    let updates = runner.project(&harnesses, root, None).await;
    release.send(()).unwrap();
    assert!(entered.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        updates["codex"],
        AuthProbeUpdate {
            available: true,
            auth_readiness: Unknown,
            supports_in_app_login: false
        }
    );
    assert_eq!(
        updates["kilo-code"],
        AuthProbeUpdate {
            available: false,
            auth_readiness: NotInstalled,
            supports_in_app_login: false
        }
    );
    assert_eq!(
        updates["opencode"],
        AuthProbeUpdate {
            available: true,
            auth_readiness: NotSignedIn,
            supports_in_app_login: true
        }
    );
    assert!(start.elapsed() < TEST_PROBE_TIMEOUT * 3);
    assert!(!root.join("unexpected").exists());
}

#[tokio::test]
async fn probe_output_secrets_never_leak_into_protocol_payloads() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let secrets = "sk-test-SECRET-999 Bearer eyJhbGciOiTEST ghp_SECRETTOKEN";
    let executable = write_fake_cli(
        root,
        "test-status",
        &format!("echo '{secrets}'\necho '{secrets}' >&2"),
        &format!("echo {secrets}\necho {secrets} >&2"),
    );
    let mut project = ProjectInfo {
        path: root.to_str().unwrap().into(),
        name: "fixture".into(),
        branch: None,
        default_base_branch: "main".into(),
        base_branches: vec!["main".into()],
        harnesses: BTreeMap::from([("codex".into(), harness(&executable))]),
    };
    // Exercise the blocking bridge from within an existing Tokio runtime.
    fixture_probe().populate(&mut project.harnesses, root);
    assert_eq!(project.harnesses["codex"].auth_readiness, Ready);
    let project_json = serde_json::to_string(&project).unwrap();
    let event_json = serde_json::to_string(&ControlMessage::new(ServerEvent::ProjectChanged {
        project: Some(project),
        recent_projects: vec![],
        revision: 1,
    }))
    .unwrap();
    for json in [project_json, event_json] {
        for secret in secrets.split_whitespace() {
            assert!(!json.contains(secret));
        }
    }
}

#[test]
fn tc_114_02_login_commands_and_gemini_status_are_allowlisted() {
    for (harness, binary, args) in [
        ("codex", "codex", &["login"][..]),
        ("claude-code", "claude", &["auth", "login"]),
        ("gemini-cli", "agy", &["login", "--no-browser"]),
        ("opencode", "opencode", &["auth", "login"]),
        ("kilo-code", "kilo", &["auth", "login"]),
    ] {
        assert_eq!(login_spec(harness), Some(LoginSpec { binary, args }));
    }
    assert_eq!(login_spec("aider"), None);
    for (exit, text, expected) in [
        (Some(0), "", Ready),
        (Some(0), "Not logged in", NotSignedIn),
        (Some(1), "Not signed in", NotSignedIn),
        (Some(1), "unknown option --status", Unknown),
        (Some(1), "Usage: agy login", Unknown),
        (Some(1), "Unexpected error", Unknown),
        (Some(1), "\x1b[", Unknown),
        (Some(1), "knot logged in", Unknown),
        (None, "Not signed in", Unknown),
    ] {
        assert_eq!(
            classify_probe_output("gemini-cli", exit, "", text),
            expected
        );
    }
}
