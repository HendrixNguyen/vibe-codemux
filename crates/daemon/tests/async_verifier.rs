#![cfg(any(unix, windows))]

#[path = "support/session_fixture.rs"]
mod session_fixture;

use std::{
    fs,
    time::{Duration, Instant},
};

use core_protocol::{ClientRequest, ControlReply, CreateTicketMode, TicketLane};
use daemon::artifact_writer::DiffSnapshotMetadata;
use session_fixture::{
    TestSession, TestSessionOptions, git, private_root, verifier_fixture_cmd,
    verifier_scripts::{assert_no_survivors, subtree_wait_cmd},
    wait_for_lane,
};

#[tokio::test]
async fn tc_45_28_no_verify_cmd_stays_in_review_without_log() {
    let mut session = TestSession::start("codex", CreateTicketMode::Interactive, None).await;
    fs::write(session.worktree.join("change.txt"), "hello\n").unwrap();
    git(&session.worktree, &["add", "change.txt"]);
    git(&session.worktree, &["commit", "-qm", "commit 1"]);

    session.send_stop().await;
    let updated = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    assert!(matches!(
        updated.lane,
        TicketLane::InReview { attempt: 1, .. }
    ));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!session.verification_log().exists());
    let input = session
        .send_request(ClientRequest::PtyInputBytes {
            ticket_id: session.ticket.clone(),
            raw_bytes: b"echo hi\n".to_vec(),
        })
        .await;
    assert!(matches!(input, ControlReply::Ok { .. }));

    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert!(matches!(
        final_ticket.lane,
        TicketLane::InReview { attempt: 1, .. }
    ));
}

#[tokio::test]
async fn tc_45_33_stop_path_verifies_async_to_ready_to_merge() {
    let verify_cmd = format!(
        "git rev-parse --git-dir && {}",
        verifier_fixture_cmd(&["pass", "stop-path-ok"])
    );
    let mut session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "feature commit"]);

    session.send_stop().await;
    let _in_review = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    let ready = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(ready.lane, TicketLane::ReadyToMerge);

    // PTY is still alive after ReadyToMerge.
    let input = session
        .send_request(ClientRequest::PtyInputBytes {
            ticket_id: session.ticket.clone(),
            raw_bytes: b"echo still-alive\n".to_vec(),
        })
        .await;
    assert!(matches!(input, ControlReply::Ok { .. }));

    let artifact_dir = session.artifact_dir();
    assert!(artifact_dir.join("diff-attempt-1.patch").is_file());
    assert!(artifact_dir.join("diff-attempt-1.json").is_file());
    let log = fs::read_to_string(session.verification_log()).unwrap();
    assert_eq!(log.matches("=== Attempt 1 ===").count(), 1);
    assert!(log.contains(".git"));
    assert!(log.contains("stop-path-ok"));

    // Must never write artifacts inside the tracked git worktree.
    assert!(!session.worktree.join(".fleet/artifacts").exists());
    assert!(!session.worktree.join("verification.log").exists());

    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
}

#[tokio::test]
async fn tc_45_34_pty_exit_path_verifies_to_ready_to_merge() {
    let verify_cmd = verifier_fixture_cmd(&["pass", "pty-exit-ok"]);
    let session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("exit.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "exit.txt"]);
    git(&session.worktree, &["commit", "-qm", "exit commit"]);

    let log_path = session.verification_log();
    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);

    let log = fs::read_to_string(log_path).unwrap();
    assert!(log.contains("=== Attempt 1 ==="));
    assert!(log.contains("pty-exit-ok"));
}

#[tokio::test]
async fn tc_45_35_dirty_worktree_exit_zero_is_not_ready() {
    let verify_cmd = verifier_fixture_cmd(&["pass", "ran-on-dirty"]);
    let session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("untracked.txt"), "dirty\n").unwrap();

    let artifact_dir = session.artifact_dir();
    let log_path = session.verification_log();
    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert!(matches!(final_ticket.lane, TicketLane::Failed { .. }));

    let meta: DiffSnapshotMetadata =
        serde_json::from_slice(&fs::read(artifact_dir.join("diff-attempt-1.json")).unwrap())
            .unwrap();
    assert!(meta.dirty);
    let log = fs::read_to_string(log_path).unwrap();
    assert!(log.contains("ran-on-dirty"));
}

#[tokio::test]
async fn tc_45_36_drift_during_verify_blocks_ready_to_merge() {
    // 1. Verifier creates an untracked file.
    {
        let verify_cmd = verifier_fixture_cmd(&["touch", "drift_untracked.txt"]);
        let session =
            TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
        fs::write(session.worktree.join("base_change.txt"), "aaaa\n").unwrap();
        git(&session.worktree, &["add", "base_change.txt"]);
        git(&session.worktree, &["commit", "-qm", "clean"]);
        session.signal_exit();
        let (final_ticket, _state) = session.finish_and_check_exit().await;
        assert!(matches!(
            final_ticket.lane,
            TicketLane::Failed { ref error } if error.contains("changed")
        ));
    }

    // 2. Verifier rewrites a tracked file with exact same length.
    {
        let verify_cmd = verifier_fixture_cmd(&["rewrite", "base_change.txt"]);
        let session =
            TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
        fs::write(session.worktree.join("base_change.txt"), "aaaa\n").unwrap();
        git(&session.worktree, &["add", "base_change.txt"]);
        git(&session.worktree, &["commit", "-qm", "clean"]);
        session.signal_exit();
        let (final_ticket, _state) = session.finish_and_check_exit().await;
        assert!(matches!(
            final_ticket.lane,
            TicketLane::Failed { ref error } if error.contains("changed")
        ));
    }

    // 3. Verifier creates a new commit (HEAD moves).
    {
        let verify_cmd = verifier_fixture_cmd(&["commit"]);
        let session =
            TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
        fs::write(session.worktree.join("base_change.txt"), "aaaa\n").unwrap();
        git(&session.worktree, &["add", "base_change.txt"]);
        git(&session.worktree, &["commit", "-qm", "clean"]);
        session.signal_exit();
        let (final_ticket, _state) = session.finish_and_check_exit().await;
        assert!(matches!(
            final_ticket.lane,
            TicketLane::Failed { ref error } if error.contains("changed")
        ));
    }
}

#[tokio::test]
async fn tc_45_37_non_zero_verify_is_failed_with_exit_code_and_log() {
    let verify_cmd = verifier_fixture_cmd(&["fail", "7"]);
    let session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    let log_path = session.verification_log();
    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert!(matches!(
        final_ticket.lane,
        TicketLane::Failed { ref error } if error.contains("exit code 7")
    ));
    let log = fs::read_to_string(log_path).unwrap();
    assert!(log.contains("fixture failed with code 7"));
}

#[tokio::test]
async fn tc_45_38_config_timeout_kills_verifier_tree() {
    let markers = private_root();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let verify_cmd = subtree_wait_cmd(markers.path(), &release, &started);

    let mut session = TestSession::start_with_options(
        "codex",
        CreateTicketMode::Interactive,
        Some(&verify_cmd),
        TestSessionOptions {
            project_config: Some("verify_timeout_secs = 1\nmax_retries = 0\n".into()),
            external_shutdown: false,
            max_retries: None,
        },
    )
    .await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    let start = Instant::now();
    session.send_stop().await;
    let failed = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::Failed { .. })
    })
    .await;
    assert!(start.elapsed() < Duration::from_secs(7));
    assert!(matches!(
        failed.lane,
        TicketLane::Failed { ref error } if error.contains("timed out")
    ));
    assert!(started.is_file());

    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_no_survivors(markers.path());

    session.signal_exit();
    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert!(matches!(final_ticket.lane, TicketLane::Failed { .. }));
}

#[tokio::test]
async fn tc_45_39_abort_mid_verify_kills_subtree() {
    let markers = private_root();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let verify_cmd = subtree_wait_cmd(markers.path(), &release, &started);

    let mut session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    session.send_stop().await;
    let _ = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { .. })
    })
    .await;

    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() {
        assert!(Instant::now() < deadline, "verifier did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let abort_start = Instant::now();
    let reply = session.send_abort().await;
    assert!(matches!(reply, ControlReply::Ok { .. }), "{reply:?}");
    assert!(abort_start.elapsed() < Duration::from_secs(1));

    let (final_ticket, _state) = session.finish_any_exit().await;
    assert!(matches!(
        final_ticket.lane,
        TicketLane::Failed { ref error } if error.contains("cancelled")
    ));
    assert_ne!(final_ticket.lane, TicketLane::ReadyToMerge);

    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_no_survivors(markers.path());
}

#[tokio::test]
async fn tc_45_40_daemon_shutdown_mid_verify_kills_subtree() {
    let markers = private_root();
    let release = markers.path().join("release");
    let started = markers.path().join("started");
    let verify_cmd = subtree_wait_cmd(markers.path(), &release, &started);

    let mut session = TestSession::start_with_options(
        "codex",
        CreateTicketMode::Interactive,
        Some(&verify_cmd),
        TestSessionOptions {
            project_config: None,
            external_shutdown: true,
            max_retries: None,
        },
    )
    .await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    session.send_stop().await;
    let _ = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { .. })
    })
    .await;

    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.is_file() {
        assert!(Instant::now() < deadline, "verifier did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    session.shutdown_daemon();
    let res = tokio::time::timeout(Duration::from_secs(6), session.session)
        .await
        .expect("session did not shut down in time")
        .unwrap();
    assert!(res.is_ok(), "{res:?}");

    fs::write(&release, "").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_no_survivors(markers.path());

    let _ = session.stop.send(());
    let _ = session.server.await;
}

#[tokio::test]
async fn tc_45_41_duplicate_stop_does_not_rerun_verifier() {
    let markers = private_root();
    let count_file = markers.path().join("count.txt");
    let release = markers.path().join("release");
    let verify_cmd = format!(
        "{} && {}",
        verifier_fixture_cmd(&["count", count_file.to_str().unwrap()]),
        verifier_fixture_cmd(&["early-then-wait", release.to_str().unwrap()])
    );

    let mut session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    session.send_stop().await;
    let _ = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    // Duplicate Stop while verification is in flight.
    session.send_stop().await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    fs::write(&release, "").unwrap();
    let ready = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(ready.lane, TicketLane::ReadyToMerge);

    let count_contents = fs::read_to_string(&count_file).unwrap();
    assert_eq!(count_contents.lines().count(), 1);
    let log = fs::read_to_string(session.verification_log()).unwrap();
    assert_eq!(log.matches("=== Attempt 1 ===").count(), 1);
    assert!(!session.artifact_dir().join("diff-attempt-2.patch").exists());

    session.signal_exit();
    let _ = session.finish_and_check_exit().await;
}

#[tokio::test]
async fn tc_45_42_pty_exit_awaits_inflight_verification_without_rerun() {
    let markers = private_root();
    let count_file = markers.path().join("count.txt");
    let release = markers.path().join("release");
    let verify_cmd = format!(
        "{} && {}",
        verifier_fixture_cmd(&["count", count_file.to_str().unwrap()]),
        verifier_fixture_cmd(&["early-then-wait", release.to_str().unwrap()])
    );

    let mut session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    session.send_stop().await;
    let _ = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;

    let log_path = session.verification_log();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !log_path.is_file() {
        assert!(Instant::now() < deadline, "verifier did not open log");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Signal PTY exit while Stop verification is still running.
    session.signal_exit();
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&release, "").unwrap();

    let (final_ticket, _state) = session.finish_and_check_exit().await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);
    let log = fs::read_to_string(&log_path).unwrap();
    assert_eq!(log.matches("=== Attempt 1 ===").count(), 1);
}

#[tokio::test]
async fn tc_45_43_ready_to_merge_survives_later_abort() {
    let verify_cmd = verifier_fixture_cmd(&["pass", "settled"]);
    let mut session =
        TestSession::start("codex", CreateTicketMode::Interactive, Some(&verify_cmd)).await;
    fs::write(session.worktree.join("feature.txt"), "clean\n").unwrap();
    git(&session.worktree, &["add", "feature.txt"]);
    git(&session.worktree, &["commit", "-qm", "clean"]);

    session.send_stop().await;
    let ready = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::ReadyToMerge)
    })
    .await;
    assert_eq!(ready.lane, TicketLane::ReadyToMerge);

    let reply = session.send_abort().await;
    assert!(matches!(reply, ControlReply::Ok { .. }), "{reply:?}");

    let (final_ticket, _state) = session.finish_any_exit().await;
    assert_eq!(final_ticket.lane, TicketLane::ReadyToMerge);
}
