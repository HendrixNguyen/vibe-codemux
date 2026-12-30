use core_protocol::{DiffFile, HarnessProfile, TaskTicket, TicketLane};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn ticket_updated_example() -> Value {
    json!({
        "event": "ticket_updated",
        "ticket": {
            "id": "T-104",
            "parent_id": "T-100",
            "title": "Implement JWT middleware & unit tests",
            "harness_id": "codex",
            "branch_name": "fleet/t-104-jwt-middleware",
            "lane": {"type": "InReview", "verifier": "cargo test", "attempt": 1},
            "diff": {"added": 148, "removed": 12, "files_changed": 3},
            "telemetry": {"cost_usd": 0.084, "cache_hit_ratio": 0.962}
        }
    })
}

fn round_trip<T: DeserializeOwned + Serialize>(value: Value) -> T {
    let decoded: T = serde_json::from_value(value.clone()).expect("decode wire value");
    assert_eq!(
        serde_json::to_value(&decoded).expect("encode wire value"),
        value
    );
    decoded
}

#[test]
fn ticket_payload_matches_the_technical_spec() {
    let example = ticket_updated_example();
    let ticket = round_trip::<TaskTicket>(example["ticket"].clone());

    assert_eq!(ticket.id, "T-104");
    assert_eq!(ticket.parent_id.as_deref(), Some("T-100"));
    assert_eq!(
        ticket.lane,
        TicketLane::InReview {
            verifier: "cargo test".into(),
            attempt: 1,
        }
    );
    assert_eq!(ticket.diff.files_changed, 3);
    assert_eq!(ticket.telemetry.cost_usd, 0.084);
}

#[test]
fn a_root_ticket_accepts_absent_or_null_parent_and_encodes_without_one() {
    let mut ticket = ticket_updated_example()["ticket"].clone();
    ticket.as_object_mut().unwrap().remove("parent_id");
    assert!(round_trip::<TaskTicket>(ticket.clone()).parent_id.is_none());

    let mut explicit_null = ticket.clone();
    explicit_null["parent_id"] = Value::Null;
    let decoded = serde_json::from_value::<TaskTicket>(explicit_null).unwrap();
    assert!(decoded.parent_id.is_none());
    assert_eq!(serde_json::to_value(decoded).unwrap(), ticket);
}

#[test]
fn every_lane_uses_the_type_discriminator_and_round_trips_its_fields() {
    let lanes = [
        json!({"type": "NeedsYou", "reason": "Approval", "pending_command": "cargo test"}),
        json!({"type": "NeedsYou", "reason": "Clarify the target"}),
        json!({"type": "InReview", "verifier": "cargo test", "attempt": 1}),
        json!({"type": "Working", "activity_summary": "Editing the test"}),
        json!({"type": "Working"}),
        json!({"type": "ReadyToMerge"}),
        json!({"type": "Merged"}),
        json!({"type": "Failed", "error": "Worker exited with code 1"}),
    ];
    for lane in lanes {
        round_trip::<TicketLane>(lane);
    }
}

#[test]
fn harness_profile_round_trips_the_configuration_fields() {
    let profile = json!({
        "binary": "codex",
        "interactive_args": [],
        "headless_args": ["--quiet", "{prompt}"],
        "strengths": ["fast-implementation", "unit-testing"],
        "cost_tier": "medium",
        "log_parser": "codex-log"
    });
    assert_eq!(
        round_trip::<HarnessProfile>(profile.clone()).binary,
        "codex"
    );

    let mut without_parser = profile;
    without_parser.as_object_mut().unwrap().remove("log_parser");
    assert!(
        round_trip::<HarnessProfile>(without_parser)
            .log_parser
            .is_none()
    );
}

#[test]
fn per_file_summary_keeps_the_path_and_line_counts() {
    let file = round_trip::<DiffFile>(json!({"path": "src/lib.rs", "added": 5, "removed": 2}));
    assert_eq!(
        (file.path.as_str(), file.added, file.removed),
        ("src/lib.rs", 5, 2)
    );
}

#[test]
fn tc_116_01_detached_field_is_backward_compatible_and_omitted_when_false() {
    let legacy_json = ticket_updated_example()["ticket"].clone();
    assert!(legacy_json.get("detached").is_none());

    let decoded: TaskTicket = serde_json::from_value(legacy_json.clone()).unwrap();
    assert!(!decoded.detached);

    let reserialized = serde_json::to_value(&decoded).unwrap();
    assert_eq!(reserialized, legacy_json);
    assert!(reserialized.get("detached").is_none());

    let mut detached_json = legacy_json;
    detached_json["detached"] = json!(true);
    let detached_ticket = round_trip::<TaskTicket>(detached_json);
    assert!(detached_ticket.detached);
}
