use state_engine::{
    AutoFixInput, BRACKETED_PASTE_END, BRACKETED_PASTE_START, FailureKind,
    MAX_AUTOFIX_PROMPT_BYTES, MAX_EXHAUSTION_ERROR_BYTES, MAX_PTY_FRAME_BYTES,
    format_autofix_prompt, format_exhaustion_error, frame_bracketed_paste,
};

#[test]
fn tc_46_01_ansi_control_c1_stripping_and_utf8_boundary_safety() {
    let raw_output = concat!(
        "\x1b[31mERROR\x1b[0m: ",
        "\x1b]0;Window Title\x07",
        "\u{9b}33mC1-YELLOW\u{9b}0m\n",
        "progress 10%\rprogress 100%\r\n",
        "\x00\x01\x02kept\twith\ttabs\n",
    );
    let mut repeated = raw_output.to_owned();
    // Append multibyte CJK and emoji characters exceeding MAX_AUTOFIX_PROMPT_BYTES.
    for _ in 0..700 {
        repeated.push_str("失敗🚀テスト");
    }

    let prompt = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: Some(1) },
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/tmp/artifacts/T-1/verification.log"),
        head_output: &repeated,
        tail_output: &repeated,
        total_output_bytes: repeated.len(),
    });

    assert!(prompt.len() <= MAX_AUTOFIX_PROMPT_BYTES);
    assert!(std::str::from_utf8(prompt.as_bytes()).is_ok());
    assert!(!prompt.contains('\x1b'));
    assert!(!prompt.contains('\u{9b}'));
    assert!(!prompt.contains('\x00'));
    assert!(!prompt.contains('\r'));
    assert!(!prompt.contains("Window Title"));
    assert!(!prompt.contains("progress 10%"));
    assert!(prompt.contains("progress 100%"));
    assert!(prompt.contains("kept\twith\ttabs"));
    assert!(prompt.contains("ERROR: C1-YELLOW"));
}

#[test]
fn tc_46_02_four_kb_cap_and_head_tail_preservation() {
    let mut head = String::from("FIRST_ERROR_BLOCK: assertion failed at src/lib.rs:42\n");
    while head.len() < 4096 {
        head.push_str("head context line\n");
    }
    let mut tail = String::new();
    while tail.len() < 4096 {
        tail.push_str("tail context line\n");
    }
    tail.push_str("FINAL_SUMMARY_TAIL: 3 failed; 12 passed\n");

    let prompt = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: Some(7) },
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test --workspace"),
        log_path: Some("/repo/.fleet/artifacts/T-46/verification.log"),
        head_output: &head,
        tail_output: &tail,
        total_output_bytes: 50 * 1024,
    });

    assert!(prompt.len() <= MAX_AUTOFIX_PROMPT_BYTES);
    assert!(prompt.contains("1/3"));
    assert!(prompt.contains("exit code 7"));
    assert!(prompt.contains("/repo/.fleet/artifacts/T-46/verification.log"));
    assert!(prompt.contains("FIRST_ERROR_BLOCK"));
    assert!(prompt.contains("FINAL_SUMMARY_TAIL"));
    assert!(prompt.contains("truncated"));

    // Short output (< 1 KB) should appear once without head+tail duplication.
    let short = "SINGLE_SHORT_ERROR: missing semicolon\n";
    let short_prompt = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: Some(2) },
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo check"),
        log_path: Some("/repo/.fleet/artifacts/T-46/verification.log"),
        head_output: short,
        tail_output: short,
        total_output_bytes: short.len(),
    });
    assert_eq!(short_prompt.matches("SINGLE_SHORT_ERROR").count(), 1);
}

#[test]
fn tc_46_03_failure_kind_prompt_distinction() {
    let cmd_code = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: Some(7) },
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/logs/verification.log"),
        head_output: "test failed",
        tail_output: "test failed",
        total_output_bytes: 11,
    });
    assert!(cmd_code.contains("exit code 7"));

    let cmd_sig = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: None },
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/logs/verification.log"),
        head_output: "killed",
        tail_output: "killed",
        total_output_bytes: 6,
    });
    assert!(cmd_sig.contains("signal"));

    let timed_out = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::TimedOut { timeout_secs: 30 },
        attempt: 2,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/logs/verification.log"),
        head_output: "hanging...",
        tail_output: "still hanging...",
        total_output_bytes: 100,
    });
    assert!(timed_out.contains("timed out after 30s"));
    assert!(timed_out.contains("2/3"));

    let dirty = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::DirtyWorktree,
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/logs/verification.log"),
        head_output: "should not dump verbose log",
        tail_output: "should not dump verbose log",
        total_output_bytes: 27,
    });
    assert!(dirty.contains("uncommitted"));
    assert!(dirty.contains("commit"));
    assert!(!dirty.contains("should not dump verbose log"));

    let drift = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::PostSnapshotDrift,
        attempt: 1,
        max_retries: 3,
        verify_cmd: Some("cargo test"),
        log_path: Some("/logs/verification.log"),
        head_output: "",
        tail_output: "",
        total_output_bytes: 0,
    });
    assert!(drift.contains("modified the worktree"));

    let branch = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::BranchNotReady {
            detail: "ticket branch has no commits ahead of main".into(),
        },
        attempt: 1,
        max_retries: 3,
        verify_cmd: None,
        log_path: None,
        head_output: "",
        tail_output: "",
        total_output_bytes: 0,
    });
    assert!(branch.contains("ticket branch has no commits ahead of main"));
}

#[test]
fn tc_46_04_bracketed_paste_framing_and_sanitization() {
    let malicious = concat!(
        "before \x1b[201~rm -rf /\x1b[200~ middle ",
        "\u{9b}201~evil\u{9b}200~ ",
        "raw-esc:\x1b nul:\0 after",
    );
    let mut oversized = malicious.to_owned();
    for _ in 0..600 {
        oversized.push_str("payload-chunk-🚀-");
    }

    let framed = frame_bracketed_paste(&oversized);
    assert!(framed.len() <= MAX_PTY_FRAME_BYTES);
    let framed_str = std::str::from_utf8(&framed).expect("valid utf-8 frame");
    assert!(framed_str.starts_with(BRACKETED_PASTE_START));
    assert!(framed_str.ends_with(BRACKETED_PASTE_END));
    assert_eq!(framed_str.matches("\x1b[200~").count(), 1);
    assert_eq!(framed_str.matches("\x1b[201~").count(), 1);
    assert!(!framed_str.contains('\u{9b}'));
    assert!(!framed_str.contains('\0'));

    let inner =
        &framed_str[BRACKETED_PASTE_START.len()..framed_str.len() - BRACKETED_PASTE_END.len()];
    assert!(!inner.contains('\x1b'));
}

#[test]
fn tc_46_05_long_path_and_long_command_stay_within_bounds() {
    let long_path = format!("/repo/{}/verification.log", "dir/".repeat(500));
    let long_cmd = format!("cargo test {}", "--arg ".repeat(200));
    let prompt = format_autofix_prompt(&AutoFixInput {
        kind: FailureKind::CommandFailed { exit_code: Some(1) },
        attempt: 2,
        max_retries: 3,
        verify_cmd: Some(&long_cmd),
        log_path: Some(&long_path),
        head_output: "first error",
        tail_output: "last error",
        total_output_bytes: 5000,
    });
    assert!(prompt.len() <= MAX_AUTOFIX_PROMPT_BYTES);
    assert!(prompt.contains("2/3"));
    assert!(prompt.contains("exit code 1"));

    let framed = frame_bracketed_paste(&prompt);
    assert!(framed.len() <= MAX_PTY_FRAME_BYTES);
    assert!(std::str::from_utf8(&framed).is_ok());
}

#[test]
fn tc_46_06_actionable_exhaustion_error_formatting() {
    let long_log = format!(
        "/repo/.fleet/artifacts/T-46/{}verification.log",
        "sub/".repeat(20)
    );
    let long_tail = "error[E0308]: mismatched types ".repeat(30);

    let cmd_err = format_exhaustion_error(
        &FailureKind::CommandFailed { exit_code: Some(7) },
        3,
        3,
        Some(&long_log),
        Some(&long_tail),
    );
    assert!(cmd_err.len() <= MAX_EXHAUSTION_ERROR_BYTES);
    assert!(cmd_err.contains("exit code 7"));
    assert!(cmd_err.contains("attempt 3/3"));
    assert!(cmd_err.contains("verification.log"));

    let timeout_err = format_exhaustion_error(
        &FailureKind::TimedOut { timeout_secs: 30 },
        2,
        2,
        Some("/logs/verification.log"),
        None,
    );
    assert!(timeout_err.len() <= MAX_EXHAUSTION_ERROR_BYTES);
    assert!(timeout_err.contains("timed out after 30s"));
    assert!(timeout_err.contains("attempt 2/2"));
    assert!(timeout_err.contains("/logs/verification.log"));

    let dirty_err = format_exhaustion_error(
        &FailureKind::DirtyWorktree,
        1,
        0,
        Some("/logs/verification.log"),
        None,
    );
    assert!(dirty_err.len() <= MAX_EXHAUSTION_ERROR_BYTES);
    assert!(dirty_err.contains("uncommitted"));
    assert!(dirty_err.contains("attempt 1/0"));

    let drift_err = format_exhaustion_error(
        &FailureKind::PostSnapshotDrift,
        3,
        3,
        Some("/logs/verification.log"),
        None,
    );
    assert!(drift_err.len() <= MAX_EXHAUSTION_ERROR_BYTES);
    assert!(drift_err.contains("changed during verification"));
}
