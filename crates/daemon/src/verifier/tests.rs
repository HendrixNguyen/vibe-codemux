#[path = "../../tests/support/verifier_scripts.rs"]
mod verifier_scripts;

use std::{
    fs,
    io::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use tokio::sync::oneshot;
use verifier_scripts::{
    assert_no_survivors, os_shell_quote, pipe_holding_grandchild_exit0_cmd, subtree_wait_cmd,
};

use super::{
    GateFailure, HEAD_CAP, HeadBuffer, PostCheck, TAIL_CAP, TailBuffer, VerifyOutcome,
    VerifyReport, VerifyRequest, VerifyStatus, gate, run,
};
use crate::{
    artifact_writer::{TRUNCATION_MARKER, VERIFICATION_LOG_CAP},
    diff_watcher::{DiffSnapshot, DiffStats},
};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn fixture_cmd(args: &[&str]) -> String {
    let exe = std::env::current_exe().unwrap();
    let mut parts = vec![os_shell_quote(exe.to_str().unwrap())];
    for fixed in [
        "--ignored",
        "--exact",
        "verifier::tests::verifier_unit_fixture",
        "--nocapture",
        "--",
    ] {
        parts.push(os_shell_quote(fixed));
    }
    for arg in args {
        parts.push(os_shell_quote(arg));
    }
    parts.join(" ")
}

#[test]
#[ignore = "subprocess fixture"]
fn verifier_unit_fixture() {
    let all_args: Vec<String> = std::env::args().skip(1).collect();
    let tail_start = all_args
        .iter()
        .position(|a| a == "--")
        .map_or(0, |idx| idx + 1);
    let args = &all_args[tail_start..];
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let code = match cmd {
        "pass" => {
            let marker = args.get(1).map(String::as_str).unwrap_or("ok");
            println!("{marker}");
            let _ = std::io::stdout().flush();
            0
        }
        "fail" => {
            let code: i32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
            eprintln!("unit fixture failed with code {code}");
            let _ = std::io::stderr().flush();
            code
        }
        "print-cwd-env" => {
            let cwd = std::env::current_dir().unwrap();
            let id = std::env::var("FLEET_TICKET_ID").unwrap_or_default();
            println!("cwd={}", cwd.display());
            println!("ticket={id}");
            let _ = std::io::stdout().flush();
            0
        }
        "print-literal" => {
            println!("arg={}", args.get(1).map(String::as_str).unwrap_or(""));
            let _ = std::io::stdout().flush();
            0
        }
        "early-then-wait" => {
            let release = args.get(1).expect("release path");
            println!("early");
            let _ = std::io::stdout().flush();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !Path::new(release).is_file() {
                assert!(Instant::now() < deadline, "timed out waiting for {release}");
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("released");
            let _ = std::io::stdout().flush();
            0
        }
        "flood" => {
            let total: usize = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .expect("flood bytes");
            let trailer = b"FLOOD_TAIL_MARKER\n";
            let body_target = total.saturating_sub(trailer.len());
            let chunk = [b'X'; 8192];
            let mut written = 0usize;
            let mut out = std::io::stdout().lock();
            while written < body_target {
                let take = (body_target - written).min(chunk.len());
                out.write_all(&chunk[..take]).unwrap();
                written += take;
            }
            if total >= trailer.len() {
                out.write_all(trailer).unwrap();
            }
            out.flush().unwrap();
            0
        }
        other => {
            eprintln!("unknown verifier_unit_fixture cmd: {other}");
            2
        }
    };
    std::process::exit(code);
}

fn base_req(cwd: &Path, root: Option<&Path>, command: String) -> VerifyRequest {
    VerifyRequest {
        command,
        cwd: cwd.to_path_buf(),
        ticket_id: "T-45".into(),
        attempt: 1,
        timeout: Duration::from_secs(10),
        artifact_root: root.map(Path::to_path_buf),
    }
}

async fn run_bounded(req: VerifyRequest) -> VerifyOutcome {
    tokio::time::timeout(TEST_TIMEOUT, run(req, std::future::pending()))
        .await
        .expect("verifier::run timed out in test")
}

fn sample_snapshot() -> DiffSnapshot {
    DiffSnapshot {
        base_oid: "1111111111111111111111111111111111111111".into(),
        head_oid: "2222222222222222222222222222222222222222".into(),
        dirty: false,
        stats: DiffStats {
            added: 2,
            removed: 0,
            files_changed: 1,
        },
        patch: b"diff --git a/a.txt b/a.txt\n".to_vec(),
    }
}

fn sample_report(status: VerifyStatus, after: Option<DiffSnapshot>) -> VerifyReport {
    VerifyReport {
        outcome: VerifyOutcome {
            status,
            attempt: 1,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: Duration::from_millis(10),
        },
        post: after.map(|snap| PostCheck {
            after: Ok(snap),
            candidate: Ok(()),
        }),
        review_rejection: None,
    }
}

#[tokio::test]
async fn tc_45_04_compound_command_runs_in_cwd_with_ticket_env() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let cmd = format!(
        "echo one && echo two 1>&2 && {}",
        fixture_cmd(&["print-cwd-env"])
    );
    let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    let tail = outcome.tail.text();
    assert!(tail.contains("one"), "tail={tail}");
    assert!(tail.contains("two"), "tail={tail}");
    assert!(tail.contains("ticket=T-45"), "tail={tail}");
    let canon_cwd = cwd.path().canonicalize().unwrap();
    assert!(
        tail.contains(&cwd.path().display().to_string())
            || tail.contains(&canon_cwd.display().to_string()),
        "tail={tail}"
    );
    let log = fs::read_to_string(outcome.log_path.unwrap()).unwrap();
    assert!(log.starts_with("=== Attempt 1 ===\n"));
    assert!(log.contains("one"));
    assert!(log.contains("two"));
    assert!(log.contains("ticket=T-45"));
}

#[tokio::test]
async fn tc_45_05_shell_short_circuit_semantics() {
    let cwd = tempfile::tempdir().unwrap();
    let fail_first = run_bounded(base_req(cwd.path(), None, "exit 3 && echo never".into())).await;
    assert_eq!(
        fail_first.status,
        VerifyStatus::Failed { exit_code: Some(3) }
    );
    assert!(!fail_first.tail.text().contains("never"));

    let recover = run_bounded(base_req(
        cwd.path(),
        None,
        format!("{} || echo recovered", fixture_cmd(&["fail", "4"])),
    ))
    .await;
    assert_eq!(recover.status, VerifyStatus::Passed);
    assert!(recover.tail.text().contains("recovered"));
}

#[tokio::test]
async fn tc_45_06_quoted_paths_and_metachars_are_not_expanded() {
    let cwd = tempfile::tempdir().unwrap();
    let spaced = cwd.path().join("dir with space");
    fs::create_dir_all(&spaced).unwrap();
    let pwned = cwd.path().join("PWNED");

    #[cfg(unix)]
    let arg = "$(touch PWNED)";
    #[cfg(windows)]
    let arg = "& type nul > PWNED";

    let cmd = format!(
        "cd {} && {}",
        os_shell_quote(spaced.to_str().unwrap()),
        fixture_cmd(&["print-literal", arg])
    );
    let outcome = run_bounded(base_req(cwd.path(), None, cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    assert!(!pwned.exists(), "metacharacter must not be expanded");
    assert!(outcome.tail.text().contains(&format!("arg={arg}")));
}

#[tokio::test]
async fn tc_45_07_non_zero_exit_records_code_and_tail() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let cmd = fixture_cmd(&["fail", "7"]);
    let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Failed { exit_code: Some(7) });
    assert!(outcome.tail.bytes().len() <= TAIL_CAP);
    let tail = outcome.tail.text();
    assert!(
        tail.contains("unit fixture failed with code 7"),
        "tail={tail}"
    );
    let log_bytes = fs::read(outcome.log_path.unwrap()).unwrap();
    let after_header = log_bytes
        .strip_prefix(b"=== Attempt 1 ===\n")
        .expect("attempt header");
    assert_eq!(after_header, outcome.tail.bytes().as_slice());
}

#[tokio::test]
async fn tc_45_08_unknown_command_is_shell_exit_not_spawn_failure() {
    let cwd = tempfile::tempdir().unwrap();
    let outcome = run_bounded(base_req(
        cwd.path(),
        None,
        "definitely_nonexistent_verifier_binary_xyz_45".into(),
    ))
    .await;
    #[cfg(unix)]
    assert_eq!(
        outcome.status,
        VerifyStatus::Failed {
            exit_code: Some(127)
        }
    );
    #[cfg(windows)]
    assert_eq!(
        outcome.status,
        VerifyStatus::Failed {
            exit_code: Some(9009)
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tc_45_09_unix_timeout_kills_term_ignoring_subtree() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let script = format!(
        "trap '' TERM
         echo $$ > {p}/parent.pid
         sh -c '
           trap \"\" TERM
           echo $$ > {p}/child.pid
           sh -c \"
             trap \\\"\\\" TERM
             echo \\$\\$ > {p}/grandchild.pid
             touch {p}/started
             while [ ! -f {r} ]; do sleep 0.05; done
             touch {p}/survived_grandchild
           \" &
           while [ ! -f {r} ]; do sleep 0.05; done
           touch {p}/survived_child
         ' &
         while [ ! -f {r} ]; do sleep 0.05; done
         touch {p}/survived_parent",
        p = markers.path().display(),
        r = release.display()
    );
    let mut req = base_req(cwd.path(), None, script);
    req.timeout = Duration::from_millis(500);
    let start = Instant::now();
    let outcome = run_bounded(req).await;
    assert_eq!(outcome.status, VerifyStatus::TimedOut);
    assert!(outcome.elapsed < Duration::from_secs(4));
    assert!(start.elapsed() < Duration::from_secs(4));

    assert!(markers.path().join("started").is_file());
    for name in ["parent.pid", "child.pid", "grandchild.pid"] {
        let pid: i32 = fs::read_to_string(markers.path().join(name))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match rustix::process::test_kill_process(pid) {
                Err(rustix::io::Errno::SRCH) => break,
                _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                other => panic!("{name} pid still alive: {other:?}"),
            }
        }
    }
    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!markers.path().join("survived_parent").exists());
    assert!(!markers.path().join("survived_child").exists());
    assert!(!markers.path().join("survived_grandchild").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn tc_45_10_windows_timeout_terminates_job_tree() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let cmd = subtree_wait_cmd(markers.path(), &release, &started);

    let mut req = base_req(cwd.path(), None, cmd);
    req.timeout = Duration::from_millis(500);
    let outcome = run_bounded(req).await;
    assert_eq!(outcome.status, VerifyStatus::TimedOut);
    assert!(outcome.elapsed < Duration::from_secs(6));
    assert!(started.is_file());

    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_no_survivors(markers.path());
}

#[tokio::test]
async fn tc_45_11_inherited_pipes_do_not_hang_after_leader_exit() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let cmd = pipe_holding_grandchild_exit0_cmd(markers.path(), &release);

    let start = Instant::now();
    let outcome = run_bounded(base_req(cwd.path(), None, cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    assert!(start.elapsed() < Duration::from_secs(4));
    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_no_survivors(markers.path());
}

#[tokio::test]
async fn tc_45_12_cancel_kills_subtree_and_reports_cancelled() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let cmd = subtree_wait_cmd(markers.path(), &release, &started);

    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(run(base_req(cwd.path(), None, cmd), async move {
        let _ = rx.await;
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() {
        assert!(Instant::now() < deadline, "command did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = tx.send(());
    let outcome = tokio::time::timeout(TEST_TIMEOUT, handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, VerifyStatus::Cancelled);
    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_no_survivors(markers.path());
}

#[tokio::test]
async fn tc_45_13_dropped_handle_or_aborted_task_still_kills_subtree() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let cmd = subtree_wait_cmd(markers.path(), &release, &started);

    // (a) Dropped sender triggers Cancelled.
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(run(base_req(cwd.path(), None, cmd.clone()), async move {
        let _ = rx.await;
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(tx);
    let outcome = tokio::time::timeout(TEST_TIMEOUT, handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, VerifyStatus::Cancelled);

    // (b) JoinHandle::abort kills subtree via Drop guard.
    fs::remove_file(&started).unwrap();
    let handle = tokio::spawn(run(base_req(cwd.path(), None, cmd), std::future::pending()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    handle.abort();
    let _ = handle.await;
    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_no_survivors(markers.path());
}

#[cfg(unix)]
#[tokio::test]
async fn tc_45_14_unix_term_precedes_kill_within_grace() {
    let cwd = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let started = markers.path().join("started");
    let term_file = markers.path().join("term-received");
    let cmd = format!(
        "trap 'touch {t}; exit 0' TERM; touch {s}; while true; do sleep 0.05; done",
        t = term_file.display(),
        s = started.display()
    );
    let mut req = base_req(cwd.path(), None, cmd);
    req.timeout = Duration::from_millis(300);
    let outcome = run_bounded(req).await;
    assert_eq!(outcome.status, VerifyStatus::TimedOut);
    assert!(term_file.is_file(), "TERM must be delivered before KILL");
    assert!(outcome.elapsed < Duration::from_secs(2));
}

#[tokio::test]
async fn tc_45_17_log_is_streamed_before_process_exit() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let markers = tempfile::tempdir().unwrap();
    let release = markers.path().join("release");
    let log_path = root.path().join(".fleet/artifacts/T-45/verification.log");
    let cmd = fixture_cmd(&["early-then-wait", release.to_str().unwrap()]);
    let handle = tokio::spawn(run(
        base_req(cwd.path(), Some(root.path()), cmd),
        std::future::pending(),
    ));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(content) = fs::read_to_string(&log_path)
            && content.contains("early")
        {
            break;
        }
        assert!(Instant::now() < deadline, "log was not streamed live");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    fs::write(&release, "").unwrap();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, VerifyStatus::Passed);
}

#[tokio::test]
async fn tc_45_18_ten_mib_cap_with_single_marker_and_clean_exit() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let total = 12 * 1024 * 1024usize;
    let cmd = fixture_cmd(&["flood", &total.to_string()]);
    let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    assert!(outcome.log_truncated);
    let bytes = fs::read(outcome.log_path.unwrap()).unwrap();
    assert_eq!(bytes.len() as u64, VERIFICATION_LOG_CAP);
    assert!(bytes.ends_with(TRUNCATION_MARKER));
    let marker_count = bytes
        .windows(TRUNCATION_MARKER.len())
        .filter(|w| *w == TRUNCATION_MARKER)
        .count();
    assert_eq!(marker_count, 1);
}

#[test]
fn tc_45_20_tail_buffer_keeps_exact_last_64_kib() {
    let mut small = TailBuffer::default();
    small.push(b"hello ");
    small.push(b"world");
    assert_eq!(small.bytes(), b"hello world");

    let mut exact = TailBuffer::default();
    let full = vec![b'A'; TAIL_CAP];
    exact.push(&full);
    assert_eq!(exact.bytes(), full);

    let mut multi = TailBuffer::default();
    multi.push(&vec![b'A'; 40_000]);
    multi.push(&vec![b'B'; 40_000]);
    let expected_multi = [vec![b'A'; TAIL_CAP - 40_000], vec![b'B'; 40_000]].concat();
    assert_eq!(multi.bytes(), expected_multi);

    let mut huge = TailBuffer::default();
    let mut big = vec![b'C'; TAIL_CAP * 2];
    for (i, b) in big.iter_mut().enumerate() {
        *b = b'0' + (i % 10) as u8;
    }
    huge.push(&big);
    assert_eq!(huge.bytes(), &big[big.len() - TAIL_CAP..]);
}

#[test]
fn tc_45_21_tail_text_is_valid_utf8_across_cut() {
    // "🦀" is 4 bytes (1 leading byte + 3 continuation bytes). Push it first, then
    // fill enough trailing bytes so 1, 2, or 3 continuation bytes sit at the start of the 64 KiB tail.
    for trailing_cont_bytes in [1usize, 2, 3] {
        let mut buf = TailBuffer::default();
        buf.push("🦀".as_bytes());
        let tail_len = TAIL_CAP - trailing_cont_bytes;
        let mut suffix = vec![b'a'; tail_len - 4];
        suffix.extend_from_slice(b"tail");
        buf.push(&suffix);

        let raw = buf.bytes();
        assert_eq!(raw.len(), TAIL_CAP);
        assert_eq!(raw[0] & 0xC0, 0x80, "must start on a continuation byte");

        let text = buf.text();
        assert!(
            !text.contains('\u{FFFD}'),
            "must skip leading continuation bytes (trailing={trailing_cont_bytes})"
        );
        assert!(text.ends_with("tail"));
        assert_eq!(text.len(), tail_len);
    }
}

#[tokio::test]
async fn tc_45_22_tail_captures_output_after_disk_truncation() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let total = 12 * 1024 * 1024usize;
    let cmd = fixture_cmd(&["flood", &total.to_string()]);
    let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    assert!(outcome.log_truncated);
    let tail_bytes = outcome.tail.bytes();
    assert_eq!(tail_bytes.len(), TAIL_CAP);
    assert!(tail_bytes.ends_with(b"FLOOD_TAIL_MARKER\n"));
}

#[tokio::test]
async fn tc_45_23_without_artifact_root_tail_only() {
    let cwd = tempfile::tempdir().unwrap();
    let cmd = fixture_cmd(&["pass", "tail-only-marker"]);
    let outcome = run_bounded(base_req(cwd.path(), None, cmd)).await;
    assert_eq!(outcome.status, VerifyStatus::Passed);
    assert_eq!(outcome.log_path, None);
    assert!(outcome.tail.text().contains("tail-only-marker"));
}

#[tokio::test]
async fn tc_45_25_unsafe_log_fails_closed_without_spawning() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    // Place a directory at verification.log so open fails closed on both Unix and Windows.
    let log_dir = root.path().join(".fleet/artifacts/T-45/verification.log");
    fs::create_dir_all(&log_dir).unwrap();
    let marker = cwd.path().join("must_not_run");
    #[cfg(unix)]
    let cmd = format!("touch {}", marker.display());
    #[cfg(windows)]
    let cmd = format!("type nul > \"{}\"", marker.display());

    let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), cmd)).await;
    assert!(matches!(outcome.status, VerifyStatus::LogFailed(_)));
    assert!(!marker.exists());
}

#[tokio::test]
async fn tc_45_26_blank_command_or_zero_timeout_never_spawns() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();

    for blank in ["", "   \t\n"] {
        let outcome = run_bounded(base_req(cwd.path(), Some(root.path()), blank.into())).await;
        assert!(matches!(outcome.status, VerifyStatus::SpawnFailed(_)));
    }
    let mut zero = base_req(cwd.path(), Some(root.path()), "echo ok".into());
    zero.timeout = Duration::ZERO;
    let outcome = run_bounded(zero).await;
    assert!(matches!(outcome.status, VerifyStatus::SpawnFailed(_)));
    assert!(
        !root
            .path()
            .join(".fleet/artifacts/T-45/verification.log")
            .exists()
    );
}

#[tokio::test]
async fn tc_45_27_missing_cwd_is_spawn_failure_without_log() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let root = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let outcome = run_bounded(base_req(&missing, Some(root.path()), "echo ok".into())).await;
    assert!(matches!(outcome.status, VerifyStatus::SpawnFailed(_)));
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(
        !root
            .path()
            .join(".fleet/artifacts/T-45/verification.log")
            .exists()
    );
}

#[test]
fn tc_45_29_gate_passes_only_clean_identical_candidate() {
    let snap = sample_snapshot();
    let report = sample_report(VerifyStatus::Passed, Some(snap.clone()));
    assert_eq!(gate(&snap, &report), Ok(()));
}

#[test]
fn tc_45_30_gate_rejects_every_non_passed_status() {
    let snap = sample_snapshot();
    for status in [
        VerifyStatus::Failed { exit_code: Some(1) },
        VerifyStatus::Failed { exit_code: None },
        VerifyStatus::TimedOut,
        VerifyStatus::Cancelled,
        VerifyStatus::SpawnFailed("bad cwd".into()),
        VerifyStatus::LogFailed("symlink".into()),
    ] {
        let report = sample_report(status.clone(), Some(snap.clone()));
        let err = gate(&snap, &report).unwrap_err();
        if let VerifyStatus::Failed { exit_code: Some(1) } = status {
            assert_eq!(err, GateFailure::CommandFailed { exit_code: Some(1) });
        }
    }
}

#[test]
fn tc_45_31_gate_rejects_dirty_review_snapshot() {
    let mut snap = sample_snapshot();
    snap.dirty = true;
    let report = sample_report(VerifyStatus::Passed, Some(snap.clone()));
    let err = gate(&snap, &report).unwrap_err();
    assert_eq!(err, GateFailure::DirtyWorktree);
}

#[test]
fn tc_45_32_gate_rejects_each_drift_dimension_and_post_errors() {
    let before = sample_snapshot();

    let mut head_moved = before.clone();
    head_moved.head_oid = "3333333333333333333333333333333333333333".into();
    assert!(
        gate(
            &before,
            &sample_report(VerifyStatus::Passed, Some(head_moved))
        )
        .is_err()
    );

    let mut base_moved = before.clone();
    base_moved.base_oid = "4444444444444444444444444444444444444444".into();
    assert!(
        gate(
            &before,
            &sample_report(VerifyStatus::Passed, Some(base_moved))
        )
        .is_err()
    );

    let mut became_dirty = before.clone();
    became_dirty.dirty = true;
    assert!(
        gate(
            &before,
            &sample_report(VerifyStatus::Passed, Some(became_dirty))
        )
        .is_err()
    );

    let mut stats_changed = before.clone();
    stats_changed.stats.added += 1;
    assert!(
        gate(
            &before,
            &sample_report(VerifyStatus::Passed, Some(stats_changed))
        )
        .is_err()
    );

    let mut patch_changed = before.clone();
    patch_changed.patch = b"diff --git a/b.txt b/b.txt\n".to_vec();
    assert!(
        gate(
            &before,
            &sample_report(VerifyStatus::Passed, Some(patch_changed))
        )
        .is_err()
    );

    let after_err = VerifyReport {
        outcome: VerifyOutcome {
            status: VerifyStatus::Passed,
            attempt: 1,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: Duration::from_millis(10),
        },
        post: Some(PostCheck {
            after: Err("snapshot failed".into()),
            candidate: Ok(()),
        }),
        review_rejection: None,
    };
    assert!(gate(&before, &after_err).is_err());

    let cand_err = VerifyReport {
        outcome: VerifyOutcome {
            status: VerifyStatus::Passed,
            attempt: 1,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: Duration::from_millis(10),
        },
        post: Some(PostCheck {
            after: Ok(before.clone()),
            candidate: Err("not on branch".into()),
        }),
        review_rejection: None,
    };
    assert!(gate(&before, &cand_err).is_err());
}

#[test]
fn tc_46_11_head_and_tail_buffer_capture() {
    let mut head = HeadBuffer::default();
    let mut tail = TailBuffer::default();
    let mut total_bytes = 0usize;

    let mut payload = Vec::with_capacity(128 * 1024);
    payload.extend_from_slice(b"HEAD_MARKER:");
    // Fill up to 128 KiB with multibyte UTF-8 at boundary and a distinct tail marker.
    while payload.len() < 128 * 1024 - 16 {
        payload.extend_from_slice("é".as_bytes());
    }
    payload.extend_from_slice(b":TAIL_MARKER");

    for chunk in payload.chunks(4096) {
        head.push(chunk);
        tail.push(chunk);
        total_bytes += chunk.len();
    }

    assert_eq!(total_bytes, payload.len());
    let head_text = head.text();
    let tail_text = tail.text();
    assert!(head_text.starts_with("HEAD_MARKER:"));
    assert!(head_text.len() <= HEAD_CAP);
    assert!(std::str::from_utf8(head_text.as_bytes()).is_ok());

    assert!(tail_text.ends_with(":TAIL_MARKER"));
    assert!(tail_text.len() <= TAIL_CAP);
    assert!(std::str::from_utf8(tail_text.as_bytes()).is_ok());
}

#[test]
fn tc_46_12_structured_gate_failure_classification() {
    let clean = sample_snapshot();

    let cmd_fail = sample_report(VerifyStatus::Failed { exit_code: Some(7) }, None);
    let err = gate(&clean, &cmd_fail).unwrap_err();
    assert_eq!(err, GateFailure::CommandFailed { exit_code: Some(7) });
    assert!(err.is_retryable());
    assert_eq!(
        err.to_failure_kind(30),
        Some(state_engine::FailureKind::CommandFailed { exit_code: Some(7) })
    );

    let timed_out = sample_report(VerifyStatus::TimedOut, None);
    let err = gate(&clean, &timed_out).unwrap_err();
    assert_eq!(err, GateFailure::TimedOut);
    assert!(err.is_retryable());
    assert_eq!(
        err.to_failure_kind(45),
        Some(state_engine::FailureKind::TimedOut { timeout_secs: 45 })
    );

    let mut dirty = clean.clone();
    dirty.dirty = true;
    let err = gate(
        &dirty,
        &sample_report(VerifyStatus::Passed, Some(dirty.clone())),
    )
    .unwrap_err();
    assert_eq!(err, GateFailure::DirtyWorktree);
    assert!(err.is_retryable());

    let mut drifted = clean.clone();
    drifted.stats.added = 1;
    let err = gate(&clean, &sample_report(VerifyStatus::Passed, Some(drifted))).unwrap_err();
    assert_eq!(err, GateFailure::PostSnapshotDrift);
    assert!(err.is_retryable());

    let cand_err = VerifyReport {
        outcome: VerifyOutcome {
            status: VerifyStatus::Passed,
            attempt: 1,
            log_path: None,
            log_truncated: false,
            head: HeadBuffer::default(),
            tail: TailBuffer::default(),
            total_output_bytes: 0,
            elapsed: Duration::from_millis(1),
        },
        post: Some(PostCheck {
            after: Ok(clean.clone()),
            candidate: Err("no commits".into()),
        }),
        review_rejection: None,
    };
    let err = gate(&clean, &cand_err).unwrap_err();
    assert!(matches!(err, GateFailure::BranchNotReady(_)));
    assert!(err.is_retryable());

    for non_retry in [
        sample_report(VerifyStatus::Cancelled, None),
        sample_report(VerifyStatus::SpawnFailed("enoent".into()), None),
        sample_report(VerifyStatus::LogFailed("eacces".into()), None),
        sample_report(VerifyStatus::Passed, None),
    ] {
        let err = gate(&clean, &non_retry).unwrap_err();
        assert!(!err.is_retryable(), "expected non-retryable: {err:?}");
        assert_eq!(err.to_failure_kind(30), None);
    }
}
