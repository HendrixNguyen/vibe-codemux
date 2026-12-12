use core_protocol::TicketLane;
use state_engine::{Effect, Event, Lifecycle, transition};

fn working() -> TicketLane {
    TicketLane::Working {
        activity_summary: None,
    }
}
fn needs() -> TicketLane {
    TicketLane::NeedsYou {
        prompt_id: None,
        reason: "Allow?".into(),
        pending_command: None,
    }
}
fn review() -> TicketLane {
    TicketLane::InReview {
        verifier: "verify".into(),
        attempt: 1,
    }
}

#[test]
fn specified_transitions_and_effects() {
    let cases = vec![
        (None, Event::Create, Some(working()), Effect::StartSession),
        (
            Some(working()),
            Event::Permission {
                reason: "Allow?".into(),
                pending_command: None,
            },
            Some(needs()),
            Effect::Alert,
        ),
        (
            Some(needs()),
            Event::Approve,
            Some(working()),
            Effect::WritePty(b"y\r".to_vec()),
        ),
        (
            Some(needs()),
            Event::Reply("hello\r".into()),
            Some(working()),
            Effect::WritePty(b"hello\r".to_vec()),
        ),
        (
            Some(needs()),
            Event::PromptInvalidated,
            Some(working()),
            Effect::None,
        ),
        (
            Some(working()),
            Event::AgentFinished {
                verifier: "verify".into(),
            },
            Some(review()),
            Effect::StartVerification,
        ),
        (
            Some(review()),
            Event::VerificationFailed {
                feedback: "failed".into(),
                max_retries: 2,
            },
            Some(working()),
            Effect::WritePty(b"failed".to_vec()),
        ),
        (
            Some(review()),
            Event::VerificationPassed {
                clean: true,
                non_empty: true,
            },
            Some(TicketLane::ReadyToMerge),
            Effect::ReadyToMerge,
        ),
        (
            Some(TicketLane::ReadyToMerge),
            Event::Merge,
            Some(TicketLane::Merged),
            Effect::Merge,
        ),
    ];
    for (lane, event, expected, effect) in cases {
        let result = transition(lane.as_ref(), &event).unwrap();
        assert_eq!(Some(result.lane), expected, "{event:?}");
        assert_eq!(result.effect, effect, "{event:?}");
    }
}

#[test]
fn approval_is_a_plan_until_delivery_succeeds() {
    let current = needs();
    let decision = transition(Some(&current), &Event::Approve).unwrap();
    assert_eq!(decision.effect, Effect::WritePty(b"y\r".to_vec()));
    // A failed delivery discards the plan; computing it cannot mutate the lane.
    assert_eq!(current, needs());
    // Only a successful delivery permits the caller to commit the proposed lane.
    assert_eq!(decision.lane, working());
}

#[test]
fn retry_history_survives_cycles_and_intervening_prompts() {
    let mut model = Lifecycle::default();
    let step = |model: &mut Lifecycle, event: Event| {
        let decision = model.plan(&event).unwrap();
        assert!(model.commit(&event, decision));
    };
    step(&mut model, Event::Create);
    for attempt in 1..=3 {
        step(
            &mut model,
            Event::AgentFinished {
                verifier: "verify".into(),
            },
        );
        assert!(
            matches!(model.lane(), Some(TicketLane::InReview { attempt: n, .. }) if *n == attempt)
        );
        let failed = Event::VerificationFailed {
            feedback: "fix".into(),
            max_retries: 3,
        };
        if attempt == 3 {
            assert!(model.plan(&failed).is_none());
        } else {
            let planned = model.plan(&failed).unwrap();
            assert_eq!(planned.effect, Effect::WritePty(b"fix".to_vec()));
            assert!(model.commit(&failed, planned));
            step(
                &mut model,
                Event::Permission {
                    reason: "Allow?".into(),
                    pending_command: None,
                },
            );
            step(&mut model, Event::Approve);
        }
    }
}

#[test]
fn rejects_invalid_or_ineligible_events() {
    let cases = vec![
        (Some(working()), Event::Approve),
        (None, Event::Merge),
        (
            Some(review()),
            Event::VerificationPassed {
                clean: false,
                non_empty: true,
            },
        ),
        (
            Some(review()),
            Event::VerificationPassed {
                clean: true,
                non_empty: false,
            },
        ),
        (
            Some(review()),
            Event::VerificationFailed {
                feedback: "failed".into(),
                max_retries: 1,
            },
        ),
        (Some(TicketLane::Merged), Event::Merge),
    ];
    for (lane, event) in cases {
        assert!(transition(lane.as_ref(), &event).is_none(), "{event:?}");
    }
}
