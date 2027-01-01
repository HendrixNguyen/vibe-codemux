#![cfg(any(unix, windows))]

#[path = "support/session_fixture.rs"]
mod session_fixture;

use std::{fs, time::Duration};

use core_protocol::{
    ClientRequest, ControlMessage, ControlReply, CreateTicketMode, HookEvent, ServerEvent,
    TicketDiff, TicketLane,
};
use daemon::{
    admission::TrustedProject,
    artifact_writer::DiffSnapshotMetadata,
    diff_watcher::{DiffStats, Registration},
    local_ipc::{IpcServer, RoutedRequest, viewport::ViewportServer},
    ticket_session::{
        TicketSession,
        hooks::{HookConfigGuard, install_for_harness},
    },
};
use session_fixture::{
    EXIT_WORKER, SESSION_DEADLINE, TestSession, connect_events, git, init_repo, private_root,
    wait_for_lane,
};
use tokio::{
    io::AsyncBufReadExt,
    sync::{mpsc, oneshot},
};

#[test]
fn tc_44_06_capture_snapshot_strips_managed_hooks_and_computes_dirty_and_patch() {
    let primary = init_repo();
    let wt_root = private_root();
    let worktree = wt_root.path().join("T-44");
    git(
        primary.path(),
        &[
            "worktree",
            "add",
            "-b",
            "fleet/t-44",
            worktree.to_str().unwrap(),
            "main",
        ],
    );

    let guard: HookConfigGuard = install_for_harness("codex", &worktree, "T-44")
        .unwrap()
        .expect("codex installs managed hook");
    let reg = Registration {
        ticket_id: "T-44".into(),
        primary_repo: primary.path().canonicalize().unwrap(),
        worktree: worktree.canonicalize().unwrap(),
        branch: "fleet/t-44".into(),
        base_branch: "main".into(),
        managed_hook: Some(guard.diff_filter()),
    };

    // With only the managed hook on disk, snapshot must be empty and clean (dirty == false).
    let clean_snap = reg.capture_snapshot().unwrap();
    assert_eq!(clean_snap.stats, DiffStats::default());
    assert!(!clean_snap.dirty);
    assert!(clean_snap.patch.is_empty());

    // Add committed change.
    fs::write(worktree.join("same.txt"), "committed\n").unwrap();
    git(&worktree, &["add", "same.txt"]);
    git(&worktree, &["commit", "-qm", "commit 1"]);

    // Still clean working tree (only managed hook on disk).
    let committed_only = reg.capture_snapshot().unwrap();
    assert!(!committed_only.dirty);
    assert_ne!(committed_only.base_oid, committed_only.head_oid);
    assert_eq!(committed_only.stats.files_changed, 1);

    // Add staged, unstaged, nested untracked, deleted, and binary changes.
    fs::write(worktree.join("same.txt"), "staged\n").unwrap();
    git(&worktree, &["add", "same.txt"]);
    fs::write(worktree.join("same.txt"), "unstaged\nextra\n").unwrap();
    fs::create_dir_all(worktree.join("nested/dir")).unwrap();
    fs::write(worktree.join("nested/dir/new.txt"), "hello\n").unwrap();
    fs::remove_file(worktree.join("delete.txt")).unwrap();
    fs::write(worktree.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

    // Also add a user key to the managed hook file.
    let hook_path = worktree.join(".codex/hooks.json");
    let mut hook_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&hook_path).unwrap()).unwrap();
    hook_json["user_setting"] = serde_json::json!(true);
    fs::write(&hook_path, serde_json::to_vec_pretty(&hook_json).unwrap()).unwrap();

    let snap = reg.capture_snapshot().unwrap();
    assert!(snap.dirty);
    let patch_text = String::from_utf8_lossy(&snap.patch);
    assert!(patch_text.contains("same.txt"));
    assert!(patch_text.contains("nested/dir/new.txt"));
    assert!(patch_text.contains("delete.txt"));
    assert!(patch_text.contains("bin.dat"));
    assert!(patch_text.contains("user_setting"));
    assert!(!patch_text.contains("fleet-ctl"));
}

#[tokio::test]
async fn tc_44_07_empty_stop_keeps_working_with_idle_summary_and_live_pty() {
    let mut session = TestSession::start("codex", CreateTicketMode::Interactive, None).await;
    session.send_stop().await;

    let updated = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(
            lane,
            TicketLane::Working {
                activity_summary: Some(summary)
            } if summary == "Idle — no changes to verify"
        )
    })
    .await;
    assert_eq!(
        updated.diff,
        TicketDiff {
            added: 0,
            removed: 0,
            files_changed: 0,
        }
    );
    assert!(!session.artifact_dir().join("diff-attempt-1.patch").exists());

    // PTY stays alive after empty Stop.
    let input_reply = session
        .send_request(ClientRequest::PtyInputBytes {
            ticket_id: session.ticket.clone(),
            raw_bytes: b"echo hi\n".to_vec(),
        })
        .await;
    assert!(matches!(input_reply, ControlReply::Ok { .. }));

    session.signal_exit();
    let _ = session.finish_and_check_exit().await;
}

#[tokio::test]
async fn tc_44_08_non_empty_stop_transitions_to_in_review_writes_artifacts_and_guards_duplicates() {
    let mut session = TestSession::start("codex", CreateTicketMode::Interactive, None).await;
    fs::write(session.worktree.join("change.txt"), "hello\nworld\n").unwrap();

    session.send_stop().await;
    let updated = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    assert_eq!(
        updated.diff,
        TicketDiff {
            added: 2,
            removed: 0,
            files_changed: 1,
        }
    );

    let artifact_dir = session.artifact_dir();
    assert!(artifact_dir.join("diff-attempt-1.patch").is_file());
    assert!(artifact_dir.join("diff-attempt-1.json").is_file());
    // Must NEVER write artifacts inside the tracked git worktree.
    assert!(!session.worktree.join(".fleet/artifacts").exists());

    let meta: DiffSnapshotMetadata =
        serde_json::from_slice(&fs::read(artifact_dir.join("diff-attempt-1.json")).unwrap())
            .unwrap();
    assert_eq!(meta.attempt, 1);
    assert!(meta.dirty);
    assert_eq!(meta.stats, updated.diff);

    // PTY stays alive during InReview.
    let input_reply = session
        .send_request(ClientRequest::PtyInputBytes {
            ticket_id: session.ticket.clone(),
            raw_bytes: b"x".to_vec(),
        })
        .await;
    assert!(matches!(input_reply, ControlReply::Ok { .. }));

    // Duplicate Stop while InReview must not create attempt 2.
    session.send_stop().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!artifact_dir.join("diff-attempt-2.patch").exists());

    session.signal_exit();
    let _ = session.finish_and_check_exit().await;
}

#[tokio::test]
async fn tc_44_09_stop_then_pty_exit_zero_preserves_attempt_1_without_error() {
    let mut session = TestSession::start("codex", CreateTicketMode::Interactive, None).await;
    fs::write(session.worktree.join("change.txt"), "hello\n").unwrap();

    session.send_stop().await;
    let _ = wait_for_lane(&mut session.events, &session.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    let artifact_dir = session.artifact_dir();
    let patch_before = fs::read(artifact_dir.join("diff-attempt-1.patch")).unwrap();

    session.signal_exit();
    let (final_ticket, _state_dir) = session.finish_and_check_exit().await;
    assert!(matches!(
        final_ticket.lane,
        TicketLane::InReview { attempt: 1, .. }
    ));
    assert!(!artifact_dir.join("diff-attempt-2.patch").exists());
    assert_eq!(
        fs::read(artifact_dir.join("diff-attempt-1.patch")).unwrap(),
        patch_before
    );
}

#[tokio::test]
async fn tc_44_10_empty_pty_exit_zero_skips_verifier_for_interactive_and_headless() {
    // Interactive mode -> NeedsYou with exact reason, verifier NOT executed.
    let interactive = TestSession::start(
        "codex",
        CreateTicketMode::Interactive,
        Some("nonexistent-verifier-must-not-run"),
    )
    .await;
    let artifact_dir = interactive.artifact_dir();
    interactive.signal_exit();
    let (final_interactive, _state_dir_i) = interactive.finish_and_check_exit().await;
    assert!(matches!(
        final_interactive.lane,
        TicketLane::NeedsYou { ref reason, .. }
            if reason == "No changes detected — verification skipped"
    ));
    assert!(!artifact_dir.join("diff-attempt-1.patch").exists());

    // Headless mode -> Failed with exact reason, verifier NOT executed.
    let headless = TestSession::start(
        "codex",
        CreateTicketMode::Headless,
        Some("nonexistent-verifier-must-not-run"),
    )
    .await;
    let artifact_dir = headless.artifact_dir();
    headless.signal_exit();
    let (final_headless, _state_dir_h) = headless.finish_and_check_exit().await;
    assert!(matches!(
        final_headless.lane,
        TicketLane::Failed { ref error }
            if error == "No changes detected — verification skipped"
    ));
    assert!(!artifact_dir.join("diff-attempt-1.patch").exists());
}

#[tokio::test]
async fn tc_44_11_clean_commit_guard_blocks_dirty_worktree_and_allows_clean_commit_to_ready_to_merge()
 {
    // (a) Dirty uncommitted diff + passing verify_cmd -> InReview snapshot (dirty: true) -> Failed.
    let dirty_session = TestSession::start(
        "codex",
        CreateTicketMode::Interactive,
        Some("git rev-parse --git-dir"),
    )
    .await;
    let dirty_artifacts = dirty_session.artifact_dir();
    fs::write(dirty_session.worktree.join("uncommitted.txt"), "dirty\n").unwrap();
    dirty_session.signal_exit();
    let (final_dirty, _dirty_state_dir) = dirty_session.finish_and_check_exit().await;
    assert!(matches!(final_dirty.lane, TicketLane::Failed { .. }));
    let dirty_meta: DiffSnapshotMetadata =
        serde_json::from_slice(&fs::read(dirty_artifacts.join("diff-attempt-1.json")).unwrap())
            .unwrap();
    assert!(dirty_meta.dirty);

    // (b) Clean committed diff + passing verify_cmd -> InReview snapshot (dirty: false) -> ReadyToMerge.
    let clean_session = TestSession::start(
        "codex",
        CreateTicketMode::Interactive,
        Some("git rev-parse --git-dir"),
    )
    .await;
    let clean_artifacts = clean_session.artifact_dir();
    fs::write(clean_session.worktree.join("committed.txt"), "clean\n").unwrap();
    git(&clean_session.worktree, &["add", "committed.txt"]);
    git(&clean_session.worktree, &["commit", "-qm", "clean change"]);
    clean_session.signal_exit();
    let (final_clean, _clean_state_dir) = clean_session.finish_and_check_exit().await;
    assert_eq!(final_clean.lane, TicketLane::ReadyToMerge);
    let clean_meta: DiffSnapshotMetadata =
        serde_json::from_slice(&fs::read(clean_artifacts.join("diff-attempt-1.json")).unwrap())
            .unwrap();
    assert!(!clean_meta.dirty);
}

#[tokio::test]
async fn tc_44_12_resumed_session_increments_attempt_past_existing_snapshot() {
    let mut session1 = TestSession::start("codex", CreateTicketMode::Interactive, None).await;
    fs::write(session1.worktree.join("first.txt"), "one\n").unwrap();
    session1.send_stop().await;
    let ticket_after_s1 = wait_for_lane(&mut session1.events, &session1.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 1, .. })
    })
    .await;
    session1.signal_exit();

    // Wait for session 1 to finish, keeping primary, worktree, state_dir, root alive.
    let mut last_ticket = ticket_after_s1;
    let deadline = tokio::time::Instant::now() + SESSION_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut line = String::new();
        let read = tokio::time::timeout(remaining, session1.events.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(read, 0);
        match serde_json::from_str::<ControlMessage<ServerEvent>>(&line)
            .unwrap()
            .payload
        {
            ServerEvent::TicketUpdated { ticket } if ticket.id == session1.ticket => {
                last_ticket = ticket;
            }
            ServerEvent::PtyExited { ticket_id, .. } if ticket_id == session1.ticket => break,
            _ => {}
        }
    }
    let artifact_dir = session1.artifact_dir();
    session1.session.await.unwrap().unwrap();
    session1.stop.send(()).unwrap();
    session1.server.await.unwrap().unwrap();

    // Start fresh server on the same state_dir and resume_in_worktree.
    fs::remove_file(session1.signals.path().join(EXIT_WORKER)).unwrap();
    let server2 =
        IpcServer::bind_with_ticket_state(&session1.endpoint, session1.state_dir.path()).unwrap();
    let publisher2 = server2.publisher();
    let viewport2 = ViewportServer::bind(&session1.endpoint).unwrap();
    let (stop2, shutdown2) = oneshot::channel();
    let server2 = tokio::spawn(server2.run(async {
        let _ = shutdown2.await;
    }));
    let mut events2 = connect_events(&session1.endpoint).await;

    let (reply_tx, _reply_rx) = oneshot::channel();
    let (_checkout, session2) = TicketSession::resume_in_worktree(
        &TrustedProject::new(session1.primary.path()).unwrap(),
        session1._root.path(),
        "main",
        &last_ticket,
        &session1.worktree,
        &[],
        viewport2.registry(),
        &session1.endpoint,
        None,
        &reply_tx,
    )
    .unwrap();
    let (commands2, requests2) = mpsc::channel(16);
    let session2_handle = tokio::spawn(session2.run(requests2, publisher2, std::future::pending()));

    fs::write(session1.worktree.join("second.txt"), "two\n").unwrap();
    let (reply, rx) = oneshot::channel();
    commands2
        .send(RoutedRequest {
            request: ClientRequest::HookNotify {
                ticket_id: session1.ticket.clone(),
                hook: HookEvent::Stop,
            },
            reply,
        })
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(SESSION_DEADLINE, rx)
            .await
            .unwrap()
            .unwrap(),
        ControlReply::Ok { .. }
    ));

    let resumed_review = wait_for_lane(&mut events2, &session1.ticket, |lane| {
        matches!(lane, TicketLane::InReview { attempt: 2, .. })
    })
    .await;
    assert_eq!(
        resumed_review.lane,
        TicketLane::InReview {
            verifier: "pending verifier".into(),
            attempt: 2,
        }
    );
    assert!(artifact_dir.join("diff-attempt-1.patch").is_file());
    assert!(artifact_dir.join("diff-attempt-2.patch").is_file());
    let meta2: DiffSnapshotMetadata =
        serde_json::from_slice(&fs::read(artifact_dir.join("diff-attempt-2.json")).unwrap())
            .unwrap();
    assert_eq!(meta2.attempt, 2);

    fs::write(session1.signals.path().join(EXIT_WORKER), "").unwrap();
    session2_handle.await.unwrap().unwrap();
    stop2.send(()).unwrap();
    server2.await.unwrap().unwrap();
}
