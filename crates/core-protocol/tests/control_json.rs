use std::fmt::Debug;

use core_protocol::{
    AuthReadiness, ClientRequest, ControlMessage, ControlReply, CreateTicketMode, PROTOCOL_VERSION,
    ProjectHarness, RequestError, ServerEvent, TriageAction,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn assert_message<T>(payload: T, expected_json: Value)
where
    T: Debug + PartialEq + Serialize + DeserializeOwned,
{
    let message = ControlMessage::new(payload);
    let json = serde_json::to_string(&message).expect("encode control message");
    assert_eq!(
        serde_json::from_str::<Value>(&json).expect("parse wire JSON"),
        expected_json
    );
    assert_eq!(
        serde_json::from_value::<ControlMessage<T>>(expected_json).expect("decode control message"),
        message
    );
}

#[test]
fn create_ticket_preserves_parent_and_accepts_a_root_ticket() {
    let mut wire = json!({
        "protocol_version": 1,
        "request": "create_ticket",
        "title": "Run workspace tests",
        "harness_id": "codex",
        "base_branch": "main",
        "prompt": "Run the tests and report the result."
    });
    for parent_id in [None, Some("T-100")] {
        if let Some(parent) = parent_id {
            wire["parent_id"] = json!(parent);
        }
        assert_message(
            ClientRequest::CreateTicket {
                title: "Run workspace tests".into(),
                harness_id: "codex".into(),
                base_branch: "main".into(),
                prompt: "Run the tests and report the result.".into(),
                mode: CreateTicketMode::Interactive,
                parent_id: parent_id.map(str::to_owned),
                client_request_key: None,
                expected_project_revision: None,
                verify_cmd: None,
                goldfish_review: false,
                max_retries: None,
            },
            wire.clone(),
        );
    }
}

#[test]
fn create_ticket_mode_defaults_to_interactive_and_round_trips_headless() {
    let default_wire = json!({
        "protocol_version": 1,
        "request": "create_ticket",
        "title": "Run workspace tests",
        "harness_id": "codex",
        "base_branch": "main",
        "prompt": "Run the tests."
    });
    let decode = |wire| serde_json::from_value::<ControlMessage<ClientRequest>>(wire);
    let default = decode(default_wire.clone()).unwrap();
    assert!(matches!(
        default.payload,
        ClientRequest::CreateTicket {
            mode: CreateTicketMode::Interactive,
            ..
        }
    ));

    let mut wire = default_wire.clone();
    wire["mode"] = json!("interactive");
    let interactive = decode(wire.clone()).unwrap();
    assert_eq!(interactive, default);
    assert_eq!(serde_json::to_value(interactive).unwrap(), default_wire);

    wire["mode"] = json!("headless");
    let headless = decode(wire.clone()).unwrap();
    assert!(matches!(
        headless.payload,
        ClientRequest::CreateTicket {
            mode: CreateTicketMode::Headless,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(headless).unwrap(), wire);

    wire["mode"] = json!("auto");
    assert!(decode(wire).is_err());
}

#[test]
fn harness_unavailable_round_trips_as_a_v1_error() {
    assert_message(
        ControlReply::Error {
            code: RequestError::HarnessUnavailable,
        },
        json!({
            "protocol_version": 1,
            "response": "error",
            "code": "harness_unavailable",
        }),
    );
}

#[test]
fn lookup_create_ticket_round_trips_receipt_key() {
    assert_message(
        ClientRequest::LookupCreateTicket {
            client_request_key: "receipt-key".into(),
        },
        json!({
            "protocol_version": 1,
            "request": "lookup_create_ticket",
            "client_request_key": "receipt-key",
        }),
    );
}

#[test]
fn pty_input_round_trips_non_text_bytes() {
    assert_message(
        ClientRequest::PtyInputBytes {
            ticket_id: "T-104".into(),
            raw_bytes: vec![0, 3, 27, 255],
        },
        json!({
            "protocol_version": 1,
            "request": "pty_input_bytes",
            "ticket_id": "T-104",
            "raw_bytes": [0, 3, 27, 255]
        }),
    );
}

#[test]
fn pty_resize_preserves_rows_and_columns() {
    assert_message(
        ClientRequest::PtyResize {
            ticket_id: "T-104".into(),
            rows: 42,
            cols: 300,
        },
        json!({
            "protocol_version": 1,
            "request": "pty_resize",
            "ticket_id": "T-104",
            "rows": 42,
            "cols": 300
        }),
    );
}

#[test]
fn triage_request_round_trips_every_action() {
    let actions = [
        (TriageAction::ApproveTool, json!({"type": "approve_tool"})),
        (
            TriageAction::ApprovePrompt("prompt-1".into()),
            json!({"type": "approve_prompt", "text": "prompt-1"}),
        ),
        (
            TriageAction::DismissHookPrompt("prompt-1".into()),
            json!({"type": "dismiss_hook_prompt", "text": "prompt-1"}),
        ),
        (TriageAction::RejectTool, json!({"type": "reject_tool"})),
        (
            TriageAction::SendReply("Tiếp tục\r\n".into()),
            json!({"type": "send_reply", "text": "Tiếp tục\r\n"}),
        ),
        (TriageAction::TriggerMerge, json!({"type": "trigger_merge"})),
        (TriageAction::AbortTicket, json!({"type": "abort_ticket"})),
    ];

    for (action, wire_action) in actions {
        assert_message(
            ClientRequest::TriageAction {
                ticket_id: "T-104".into(),
                action,
            },
            json!({
                "protocol_version": 1,
                "request": "triage_action",
                "ticket_id": "T-104",
                "action": wire_action
            }),
        );
    }
}

#[test]
fn ticket_updated_keeps_the_spec_event_shape_and_adds_version() {
    let ticket = json!({
        "id": "T-104",
        "parent_id": "T-100",
        "title": "Implement JWT middleware & unit tests",
        "harness_id": "codex",
        "branch_name": "fleet/t-104-jwt-middleware",
        "lane": {"type": "InReview", "verifier": "cargo test", "attempt": 1},
        "diff": {"added": 148, "removed": 12, "files_changed": 3},
        "telemetry": {"cost_usd": 0.084, "cache_hit_ratio": 0.962}
    });
    let event = ServerEvent::TicketUpdated {
        ticket: serde_json::from_value(ticket.clone()).expect("decode AFM-2 ticket payload"),
    };
    assert_message(
        event,
        json!({"protocol_version": 1, "event": "ticket_updated", "ticket": ticket}),
    );
}

#[test]
fn active_worktree_count_event_round_trips() {
    assert_message(
        ServerEvent::ActiveWorktreeCount { count: 3 },
        json!({"protocol_version": 1, "event": "active_worktree_count", "count": 3}),
    );
}

#[test]
fn received_version_is_preserved_for_the_caller() {
    let wire = json!({
        "protocol_version": PROTOCOL_VERSION + 1,
        "request": "pty_resize",
        "ticket_id": "T-104",
        "rows": 42,
        "cols": 120
    });
    let message = serde_json::from_value::<ControlMessage<ClientRequest>>(wire.clone()).unwrap();
    assert_eq!(message.protocol_version, PROTOCOL_VERSION + 1);
    assert_eq!(serde_json::to_value(message).unwrap(), wire);
}

#[test]
fn message_requires_a_version_and_a_known_discriminator() {
    let missing_version = json!({
        "request": "pty_resize", "ticket_id": "T-104", "rows": 42, "cols": 120
    });
    assert!(serde_json::from_value::<ControlMessage<ClientRequest>>(missing_version).is_err());

    let unknown_request = json!({"protocol_version": 1, "request": "unknown"});
    assert!(serde_json::from_value::<ControlMessage<ClientRequest>>(unknown_request).is_err());

    let unknown_event = json!({"protocol_version": 1, "event": "unknown"});
    assert!(serde_json::from_value::<ControlMessage<ServerEvent>>(unknown_event).is_err());
}

#[test]
fn selection_request_replies_and_project_snapshots_round_trip_in_v1() {
    assert_message(
        ClientRequest::SelectProject {
            path: "/repo".into(),
        },
        json!({"protocol_version":1,"request":"select_project","path":"/repo"}),
    );
    assert_message(
        ControlReply::Ok { ticket_id: None },
        json!({"protocol_version":1,"response":"ok"}),
    );
    for (code, wire) in [
        (RequestError::InvalidRequest, "invalid_request"),
        (RequestError::Busy, "busy"),
        (RequestError::SessionIo, "session_io"),
    ] {
        assert_message(
            ControlReply::Error { code },
            json!({"protocol_version":1,"response":"error","code":wire}),
        );
    }
    assert_message(
        ServerEvent::ProjectChanged {
            project: None,
            recent_projects: vec![],
            revision: 0,
        },
        json!({"protocol_version":1,"event":"project_changed","project":null,"recent_projects":[],"revision":0}),
    );
    assert_message(
        ServerEvent::ProjectChanged {
            project: Some(core_protocol::ProjectInfo {
                path: "/repo".into(),
                name: "repo".into(),
                branch: Some("feature/ui".into()),
                default_base_branch: "main".into(),
                base_branches: vec!["main".into()],
                harnesses: [(
                    "codex".into(),
                    core_protocol::ProjectHarness {
                        binary: "codex".into(),
                        available: true,
                        supports_headless: true,
                        auth_readiness: AuthReadiness::Unknown,
                        supports_in_app_login: false,
                    },
                )]
                .into(),
            }),
            recent_projects: vec!["/repo".into()],
            revision: 7,
        },
        json!({
            "protocol_version":1,"event":"project_changed","recent_projects":["/repo"],"revision":7,
            "project":{
                "path":"/repo","name":"repo","branch":"feature/ui",
                "default_base_branch":"main","base_branches":["main"],
                "harnesses":{"codex":{"binary":"codex","available":true,"supports_headless":true}}
            }
        }),
    );
}

#[test]
fn auth_readiness_and_refresh_preserve_the_v1_wire_contract() {
    let legacy = json!({"binary":"codex","available":true,"supports_headless":true});
    let harness: ProjectHarness = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(harness.auth_readiness, AuthReadiness::Unknown);
    assert_eq!(serde_json::to_value(harness).unwrap(), legacy);

    for (state, wire) in [
        (AuthReadiness::NotInstalled, "not_installed"),
        (AuthReadiness::NotSignedIn, "not_signed_in"),
        (AuthReadiness::Ready, "ready"),
        (AuthReadiness::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<AuthReadiness>(json!(wire)).unwrap(),
            state
        );
    }
    assert_message(
        ClientRequest::RefreshHarnessAuth { harness_id: None },
        json!({"protocol_version":1,"request":"refresh_harness_auth"}),
    );
    assert_message(
        ClientRequest::RefreshHarnessAuth {
            harness_id: Some("codex".into()),
        },
        json!({"protocol_version":1,"request":"refresh_harness_auth","harness_id":"codex"}),
    );
}

#[test]
fn create_ticket_revision_is_optional_and_validated() {
    let legacy = json!({
        "protocol_version":1,"request":"create_ticket","title":"test",
        "harness_id":"codex","base_branch":"main","prompt":"test"
    });
    let decode = |wire| serde_json::from_value::<ControlMessage<ClientRequest>>(wire);
    assert_eq!(
        serde_json::to_value(decode(legacy.clone()).unwrap()).unwrap(),
        legacy
    );
    let mut wire = legacy;
    wire["expected_project_revision"] = json!(7);
    let decoded = decode(wire.clone()).unwrap();
    assert!(matches!(
        decoded.payload,
        ClientRequest::CreateTicket {
            expected_project_revision: Some(7),
            ..
        }
    ));
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    for invalid in [json!(-1), json!("7"), json!(7.5), json!(false)] {
        wire["expected_project_revision"] = invalid;
        assert!(decode(wire.clone()).is_err());
    }
}

#[test]
fn tc_111_01_ticket_removal_wire_tags_and_default_force() {
    use core_protocol::{
        RemoveRefusalReason, RemoveStatus, RemoveTicketInspection, RemoveTicketOutcome,
        WorktreeOwnershipStatus,
    };

    assert_message(
        ClientRequest::InspectRemoveTicket {
            ticket_id: "T-1".into(),
        },
        json!({"protocol_version": 1, "request": "inspect_remove_ticket", "ticket_id": "T-1"}),
    );
    let mut wire = json!({
        "protocol_version": 1, "request": "remove_ticket", "ticket_id": "T-1",
        "cleanup_worktree": true
    });
    assert_eq!(
        serde_json::from_value::<ControlMessage<ClientRequest>>(wire.clone())
            .unwrap()
            .payload,
        ClientRequest::RemoveTicket {
            ticket_id: "T-1".into(),
            cleanup_worktree: true,
            force: false,
            confirmation_token: None,
        },
    );
    for force in [false, true] {
        wire["force"] = force.into();
        if force {
            wire["confirmation_token"] = "reviewed-risk".into();
        }
        assert_message(
            ClientRequest::RemoveTicket {
                ticket_id: "T-1".into(),
                cleanup_worktree: true,
                force,
                confirmation_token: force.then(|| "reviewed-risk".into()),
            },
            wire.clone(),
        );
    }
    assert_message(
        ServerEvent::TicketRemoved {
            ticket_id: "T-1".into(),
        },
        json!({"protocol_version": 1, "event": "ticket_removed", "ticket_id": "T-1"}),
    );

    let inspection = RemoveTicketInspection {
        ticket_id: "T-1".into(),
        active_session: true,
        worktree_present: true,
        worktree_path: Some("/managed/T-1".into()),
        branch_name: Some("fleet/t-1-fixture".into()),
        base_branch: Some("main".into()),
        ownership: WorktreeOwnershipStatus::Owned,
        can_cleanup: true,
        cleanup_blocked_reason: None,
        dirty_files: 1,
        untracked_files: 2,
        unmerged_commits: 3,
        unmerged_check_indeterminate: false,
        staged_check_indeterminate: false,
        tracked_check_indeterminate: false,
        confirmation_token: None,
        warnings: vec![],
    };
    let summary = json!({
        "ticket_id": "T-1", "active_session": true, "worktree_present": true,
        "worktree_path": "/managed/T-1", "branch_name": "fleet/t-1-fixture", "base_branch": "main",
        "ownership": "owned", "can_cleanup": true, "cleanup_blocked_reason": null,
        "dirty_files": 1, "untracked_files": 2, "unmerged_commits": 3,
        "unmerged_check_indeterminate": false, "warnings": []
    });
    assert_message(
        ControlReply::RemoveInspection {
            inspection: inspection.clone(),
        },
        json!({"protocol_version": 1, "response": "remove_inspection", "inspection": summary}),
    );
    let mut with_token = summary.clone();
    with_token["confirmation_token"] = "reviewed-risk".into();
    assert_message(
        ControlReply::RemoveInspection {
            inspection: RemoveTicketInspection {
                confirmation_token: Some("reviewed-risk".into()),
                ..inspection.clone()
            },
        },
        json!({"protocol_version": 1, "response": "remove_inspection", "inspection": with_token}),
    );
    assert_message(
        ControlReply::RemoveResult {
            outcome: RemoveTicketOutcome {
                ticket_id: "T-1".into(),
                status: RemoveStatus::Refused,
                worktree_removed: false,
                branch_deleted: false,
                state_removed: false,
                refusal_reason: Some(RemoveRefusalReason::RequiresForceConfirmation),
                inspection: Some(inspection),
                warnings: vec![],
                guidance: None,
            },
        },
        json!({
            "protocol_version": 1, "response": "remove_result",
            "outcome": {
                "ticket_id": "T-1", "status": "refused", "worktree_removed": false,
                "branch_deleted": false, "state_removed": false, "refusal_reason": "requires_force_confirmation",
                "inspection": summary, "warnings": [], "guidance": null
            }
        }),
    );
}

#[test]
fn tc_114_01_ephemeral_auth_is_additive_v1() {
    use core_protocol::{AuthSessionInfo, AuthSessionState};

    let id = || "auth:1".to_owned();
    for (request, wire) in [
        (
            ClientRequest::StartAuthSession {
                harness_id: "codex".into(),
            },
            json!({"protocol_version":1,"request":"start_auth_session","harness_id":"codex"}),
        ),
        (
            ClientRequest::StopAuthSession { session_id: id() },
            json!({"protocol_version":1,"request":"stop_auth_session","session_id":"auth:1"}),
        ),
        (
            ClientRequest::AuthPtyInputBytes {
                session_id: id(),
                raw_bytes: vec![27],
            },
            json!({"protocol_version":1,"request":"auth_pty_input_bytes","session_id":"auth:1","raw_bytes":[27]}),
        ),
        (
            ClientRequest::AuthPtyResize {
                session_id: id(),
                rows: 24,
                cols: 80,
            },
            json!({"protocol_version":1,"request":"auth_pty_resize","session_id":"auth:1","rows":24,"cols":80}),
        ),
    ] {
        assert_message(request, wire);
    }

    for (state, wire) in [
        (AuthSessionState::Running, json!({"status":"running"})),
        (
            AuthSessionState::Exited { exit_code: Some(0) },
            json!({"status":"exited","exit_code":0}),
        ),
        (
            AuthSessionState::Exited { exit_code: None },
            json!({"status":"exited"}),
        ),
    ] {
        let session = AuthSessionInfo {
            session_id: id(),
            harness_id: "codex".into(),
            state,
        };
        let session_wire = json!({"session_id":"auth:1","harness_id":"codex","state":wire});
        if session.state == AuthSessionState::Running {
            let reply = ControlReply::AuthSessionStarted {
                session: session.clone(),
            };
            let reply_wire = json!({"response":"auth_session_started","session":session_wire});
            assert_eq!(serde_json::to_value(&reply).unwrap(), reply_wire);
            assert_eq!(
                serde_json::from_value::<ControlReply>(reply_wire).unwrap(),
                reply
            );
        }
        assert_message(
            ServerEvent::AuthSessionUpdated {
                session: Some(session),
            },
            json!({"protocol_version":1,"event":"auth_session_updated","session":session_wire}),
        );
    }
    assert_message(
        ServerEvent::AuthSessionUpdated { session: None },
        json!({"protocol_version":1,"event":"auth_session_updated","session":null}),
    );

    let mut legacy = json!({"binary":"codex","available":true,"supports_headless":true});
    let mut harness = serde_json::from_value::<ProjectHarness>(legacy.clone()).unwrap();
    assert!(!harness.supports_in_app_login);
    assert_eq!(serde_json::to_value(&harness).unwrap(), legacy);
    harness.supports_in_app_login = true;
    legacy["supports_in_app_login"] = json!(true);
    assert_eq!(serde_json::to_value(&harness).unwrap(), legacy);
    assert_eq!(
        serde_json::from_value::<ProjectHarness>(legacy).unwrap(),
        harness
    );
}

#[test]
fn tc_38_01_read_commands_are_additive_v1() {
    use std::collections::BTreeMap;

    use core_protocol::{DiffFile, TaskTicket, TicketDiff, TicketLane, TicketTelemetry};

    for (request, wire) in [
        (
            ClientRequest::ListHarnesses,
            json!({"protocol_version": 1, "request": "list_harnesses"}),
        ),
        (
            ClientRequest::GetStatus { ticket_id: None },
            json!({"protocol_version": 1, "request": "get_status"}),
        ),
        (
            ClientRequest::GetStatus {
                ticket_id: Some("T-104".into()),
            },
            json!({"protocol_version": 1, "request": "get_status", "ticket_id": "T-104"}),
        ),
        (
            ClientRequest::InspectDiff {
                ticket_id: "T-104".into(),
            },
            json!({"protocol_version": 1, "request": "inspect_diff", "ticket_id": "T-104"}),
        ),
    ] {
        assert_message(request, wire);
    }

    let mut harnesses = BTreeMap::new();
    harnesses.insert(
        "codex".into(),
        ProjectHarness {
            binary: "codex".into(),
            available: true,
            supports_headless: true,
            auth_readiness: AuthReadiness::Ready,
            supports_in_app_login: true,
        },
    );
    assert_message(
        ControlReply::Harnesses {
            project: None,
            harnesses: BTreeMap::new(),
        },
        json!({"protocol_version": 1, "response": "harnesses", "harnesses": {}}),
    );
    assert_message(
        ControlReply::Harnesses {
            project: Some("/repo".into()),
            harnesses,
        },
        json!({
            "protocol_version": 1,
            "response": "harnesses",
            "project": "/repo",
            "harnesses": {
                "codex": {
                    "binary": "codex",
                    "available": true,
                    "supports_headless": true,
                    "auth_readiness": "ready",
                    "supports_in_app_login": true
                }
            }
        }),
    );

    let ticket = TaskTicket {
        id: "T-104".into(),
        parent_id: None,
        title: "Read commands".into(),
        harness_id: "codex".into(),
        branch_name: "agent/t-104".into(),
        worktree_path: None,
        detached: false,
        lane: TicketLane::Working {
            activity_summary: Some("running checks".into()),
        },
        diff: TicketDiff {
            added: 12,
            removed: 3,
            files_changed: 2,
        },
        telemetry: TicketTelemetry {
            cost_usd: 0.04,
            cache_hit_ratio: 0.75,
        },
    };
    assert_message(
        ControlReply::Status {
            project: None,
            active_worktree_count: 0,
            tickets: Vec::new(),
        },
        json!({
            "protocol_version": 1,
            "response": "status",
            "active_worktree_count": 0,
            "tickets": []
        }),
    );
    assert_message(
        ControlReply::Status {
            project: Some("/repo".into()),
            active_worktree_count: 1,
            tickets: vec![ticket.clone()],
        },
        json!({
            "protocol_version": 1,
            "response": "status",
            "project": "/repo",
            "active_worktree_count": 1,
            "tickets": [serde_json::to_value(&ticket).unwrap()]
        }),
    );

    assert_message(
        ControlReply::Diff {
            ticket_id: "T-104".into(),
            diff: TicketDiff {
                added: 12,
                removed: 3,
                files_changed: 2,
            },
            files: vec![
                DiffFile {
                    path: "README.md".into(),
                    added: 2,
                    removed: 1,
                },
                DiffFile {
                    path: "src/lib.rs".into(),
                    added: 10,
                    removed: 2,
                },
            ],
        },
        json!({
            "protocol_version": 1,
            "response": "diff",
            "ticket_id": "T-104",
            "diff": {"added": 12, "removed": 3, "files_changed": 2},
            "files": [
                {"path": "README.md", "added": 2, "removed": 1},
                {"path": "src/lib.rs", "added": 10, "removed": 2}
            ]
        }),
    );

    assert_message(
        ClientRequest::ResumeTicket {
            ticket_id: "T-104".into(),
        },
        json!({
            "protocol_version": 1,
            "request": "resume_ticket",
            "ticket_id": "T-104"
        }),
    );
}

#[test]
fn tc_39_01_create_ticket_verify_cmd_and_triage_actions() {
    let legacy_wire = json!({
        "protocol_version": 1,
        "request": "create_ticket",
        "title": "Child task",
        "harness_id": "codex",
        "base_branch": "main",
        "prompt": "Run checks"
    });
    let legacy_msg = serde_json::from_value::<ControlMessage<ClientRequest>>(legacy_wire.clone())
        .expect("decode legacy create_ticket without verify_cmd");
    assert_eq!(
        legacy_msg.payload,
        ClientRequest::CreateTicket {
            title: "Child task".into(),
            harness_id: "codex".into(),
            base_branch: "main".into(),
            prompt: "Run checks".into(),
            mode: CreateTicketMode::Interactive,
            parent_id: None,
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: None,
            goldfish_review: false,
            max_retries: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&legacy_msg).expect("encode legacy"),
        legacy_wire
    );

    assert_message(
        ClientRequest::CreateTicket {
            title: "Child task".into(),
            harness_id: "codex".into(),
            base_branch: "main".into(),
            prompt: "Run checks".into(),
            mode: CreateTicketMode::Headless,
            parent_id: Some("T-100".into()),
            client_request_key: None,
            expected_project_revision: None,
            verify_cmd: Some("cargo test --locked".into()),
            goldfish_review: false,
            max_retries: None,
        },
        json!({
            "protocol_version": 1,
            "request": "create_ticket",
            "title": "Child task",
            "harness_id": "codex",
            "base_branch": "main",
            "prompt": "Run checks",
            "mode": "headless",
            "parent_id": "T-100",
            "verify_cmd": "cargo test --locked"
        }),
    );

    assert_message(
        ClientRequest::TriageAction {
            ticket_id: "T-101".into(),
            action: TriageAction::SendReply("continue".into()),
        },
        json!({
            "protocol_version": 1,
            "request": "triage_action",
            "ticket_id": "T-101",
            "action": {"type": "send_reply", "text": "continue"}
        }),
    );

    assert_message(
        ClientRequest::TriageAction {
            ticket_id: "T-101".into(),
            action: TriageAction::TriggerMerge,
        },
        json!({
            "protocol_version": 1,
            "request": "triage_action",
            "ticket_id": "T-101",
            "action": {"type": "trigger_merge"}
        }),
    );

    assert_message(
        ClientRequest::TriageAction {
            ticket_id: "T-101".into(),
            action: TriageAction::AbortTicket,
        },
        json!({
            "protocol_version": 1,
            "request": "triage_action",
            "ticket_id": "T-101",
            "action": {"type": "abort_ticket"}
        }),
    );
}

#[test]
fn tc_47_11_create_ticket_goldfish_review_is_wire_v1_compatible() {
    let legacy_wire = json!({
        "protocol_version": 1,
        "request": "create_ticket",
        "title": "Review me",
        "harness_id": "codex",
        "base_branch": "main",
        "prompt": "Do work."
    });
    let decoded: ControlMessage<ClientRequest> =
        serde_json::from_value(legacy_wire.clone()).unwrap();
    assert!(matches!(
        decoded.payload,
        ClientRequest::CreateTicket {
            goldfish_review: false,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), legacy_wire);

    let mut enabled_wire = legacy_wire.clone();
    enabled_wire["goldfish_review"] = json!(true);
    let enabled: ControlMessage<ClientRequest> =
        serde_json::from_value(enabled_wire.clone()).unwrap();
    assert!(matches!(
        enabled.payload,
        ClientRequest::CreateTicket {
            goldfish_review: true,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&enabled).unwrap(), enabled_wire);

    let mut bad_wire = legacy_wire;
    bad_wire["goldfish_review"] = json!("yes");
    assert!(serde_json::from_value::<ControlMessage<ClientRequest>>(bad_wire).is_err());
}

#[test]
fn tc_46_07_max_retries_wire_v1_and_project_config_compat() {
    use core_protocol::{DEFAULT_MAX_RETRIES, ProjectConfig};

    assert_eq!(DEFAULT_MAX_RETRIES, 3);
    let default_cfg = ProjectConfig::default();
    assert_eq!(default_cfg.max_retries, None);
    assert_eq!(default_cfg.effective_max_retries(), 3);

    let cfg_zero = ProjectConfig::load_with_reader(std::path::Path::new("/tmp/repo"), |_| {
        Ok(Some("max_retries = 0\n".into()))
    })
    .unwrap();
    assert_eq!(cfg_zero.max_retries, Some(0));
    assert_eq!(cfg_zero.effective_max_retries(), 0);

    let cfg_five = ProjectConfig::load_with_reader(std::path::Path::new("/tmp/repo"), |_| {
        Ok(Some("max_retries = 5\n".into()))
    })
    .unwrap();
    assert_eq!(cfg_five.max_retries, Some(5));
    assert_eq!(cfg_five.effective_max_retries(), 5);

    let legacy_wire = json!({
        "protocol_version": 1,
        "request": "create_ticket",
        "title": "Retry me",
        "harness_id": "codex",
        "base_branch": "main",
        "prompt": "Do work."
    });
    let decoded: ControlMessage<ClientRequest> =
        serde_json::from_value(legacy_wire.clone()).unwrap();
    assert!(matches!(
        decoded.payload,
        ClientRequest::CreateTicket {
            max_retries: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), legacy_wire);

    for retries in [0_u32, 2_u32] {
        let mut wire = legacy_wire.clone();
        wire["max_retries"] = json!(retries);
        let msg: ControlMessage<ClientRequest> = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(
            msg.payload,
            ClientRequest::CreateTicket {
                max_retries: Some(r),
                ..
            } if r == retries
        ));
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
    }

    let mut bad_wire = legacy_wire;
    bad_wire["max_retries"] = json!(-1);
    assert!(serde_json::from_value::<ControlMessage<ClientRequest>>(bad_wire).is_err());
}
