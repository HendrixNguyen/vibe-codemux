use core_protocol::{CreateTicketMode, TicketLane};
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

#[test]
fn tc_44_01_agent_idle_keeps_working_with_summary_and_rejects_non_working() {
    let mut model = Lifecycle::from_state(working(), 0);
    let idle = Event::AgentIdle {
        summary: "Idle — no changes to verify".into(),
    };
    let decision = model.plan(&idle).unwrap();
    assert_eq!(decision.effect, Effect::None);
    assert_eq!(
        decision.lane,
        TicketLane::Working {
            activity_summary: Some("Idle — no changes to verify".into()),
        }
    );
    assert!(model.commit(&idle, decision));
    assert_eq!(model.attempts(), 0);

    for non_working in [review(), needs()] {
        assert!(transition(Some(&non_working), &idle).is_none());
        assert!(
            transition(
                Some(&non_working),
                &Event::AgentFinished {
                    verifier: "verify".into()
                }
            )
            .is_none()
        );
    }
}

#[test]
fn tc_44_02_agent_exited_empty_maps_interactive_and_headless_modes() {
    let reason = "No changes detected — verification skipped".to_string();
    let interactive = Event::AgentExitedEmpty {
        mode: CreateTicketMode::Interactive,
        reason: reason.clone(),
    };
    let interactive_decision = transition(Some(&working()), &interactive).unwrap();
    assert_eq!(interactive_decision.effect, Effect::Alert);
    assert_eq!(
        interactive_decision.lane,
        TicketLane::NeedsYou {
            prompt_id: None,
            reason: reason.clone(),
            pending_command: None,
        }
    );

    let headless = Event::AgentExitedEmpty {
        mode: CreateTicketMode::Headless,
        reason: reason.clone(),
    };
    let headless_decision = transition(Some(&working()), &headless).unwrap();
    assert_eq!(headless_decision.effect, Effect::None);
    assert_eq!(headless_decision.lane, TicketLane::Failed { error: reason });

    for non_working in [review(), needs()] {
        assert!(transition(Some(&non_working), &interactive).is_none());
        assert!(transition(Some(&non_working), &headless).is_none());
    }
}

#[test]
fn tc_44_03_lifecycle_attempt_monotonicity_overflow_and_clean_commit_guard() {
    let mut model = Lifecycle::from_state(working(), 0);
    model.advance_attempts_to(2);
    model.reset_to_working();
    let finished = Event::AgentFinished {
        verifier: "project verify_cmd".into(),
    };
    let decision = model.plan(&finished).unwrap();
    assert_eq!(
        decision.lane,
        TicketLane::InReview {
            verifier: "project verify_cmd".into(),
            attempt: 3,
        }
    );
    assert!(model.commit(&finished, decision));
    assert_eq!(model.attempts(), 3);

    let saturated = Lifecycle::from_state(working(), u8::MAX);
    assert!(saturated.plan(&finished).is_none());

    assert!(
        transition(
            Some(&review()),
            &Event::VerificationPassed {
                clean: false,
                non_empty: true,
            }
        )
        .is_none()
    );
    assert!(
        transition(
            Some(&review()),
            &Event::VerificationPassed {
                clean: true,
                non_empty: false,
            }
        )
        .is_none()
    );
}

#[test]
fn tc_46_09_lifecycle_retry_progression_survives_prompts() {
    let mut model = Lifecycle::default();
    let step = |model: &mut Lifecycle, event: Event| {
        let decision = model.plan(&event).expect("planned transition");
        assert!(model.commit(&event, decision));
    };

    step(&mut model, Event::Create);
    for expected_attempt in 1..=3_u8 {
        step(
            &mut model,
            Event::AgentFinished {
                verifier: "verify_cmd".into(),
            },
        );
        assert_eq!(
            model.lane(),
            Some(&TicketLane::InReview {
                verifier: "verify_cmd".into(),
                attempt: expected_attempt,
            })
        );
        if expected_attempt < 3 {
            let retry = Event::VerificationFailed {
                feedback: format!("retry {expected_attempt}"),
                max_retries: 3,
            };
            let planned = model.plan(&retry).expect("retry should be planned");
            assert_eq!(
                planned.effect,
                Effect::WritePty(format!("retry {expected_attempt}").into_bytes())
            );
            assert!(model.commit(&retry, planned));
            assert!(matches!(model.lane(), Some(TicketLane::Working { .. })));

            step(
                &mut model,
                Event::Permission {
                    reason: "Allow edit?".into(),
                    pending_command: None,
                },
            );
            step(&mut model, Event::Approve);
        }
    }
}

#[test]
fn tc_46_10_lifecycle_exhaustion_guard() {
    // max_retries = 0 disables auto-fix immediately at attempt 1.
    let mut zero = Lifecycle::from_state(
        TicketLane::InReview {
            verifier: "verify_cmd".into(),
            attempt: 1,
        },
        1,
    );
    let fail_zero = Event::VerificationFailed {
        feedback: "fix".into(),
        max_retries: 0,
    };
    assert!(zero.plan(&fail_zero).is_none());
    let exhaust_zero = Event::VerificationExhausted {
        error: "exhausted at 1/0".into(),
        max_retries: 0,
    };
    let decision = zero.plan(&exhaust_zero).expect("exhaustion transitions");
    assert_eq!(
        decision.lane,
        TicketLane::Failed {
            error: "exhausted at 1/0".into(),
        }
    );
    assert!(zero.commit(&exhaust_zero, decision));

    // When attempt < max_retries, VerificationExhausted must be rejected.
    let under_budget = Lifecycle::from_state(
        TicketLane::InReview {
            verifier: "verify_cmd".into(),
            attempt: 2,
        },
        2,
    );
    assert!(
        under_budget
            .plan(&Event::VerificationExhausted {
                error: "too early".into(),
                max_retries: 3,
            })
            .is_none()
    );

    // At attempt == max_retries, VerificationFailed is rejected and VerificationExhausted succeeds.
    let mut at_budget = Lifecycle::from_state(
        TicketLane::InReview {
            verifier: "verify_cmd".into(),
            attempt: 3,
        },
        3,
    );
    assert!(
        at_budget
            .plan(&Event::VerificationFailed {
                feedback: "fix".into(),
                max_retries: 3,
            })
            .is_none()
    );
    let exhaust = Event::VerificationExhausted {
        error: "exhausted at 3/3".into(),
        max_retries: 3,
    };
    let planned = at_budget.plan(&exhaust).expect("exhaustion at budget");
    assert!(matches!(planned.lane, TicketLane::Failed { .. }));
    assert!(at_budget.commit(&exhaust, planned));
}

#[test]
fn tc_48_23_review_started_relabels_in_review_without_changing_attempt() {
    let mut model = Lifecycle::from_state(
        TicketLane::InReview {
            verifier: "project verify_cmd".into(),
            attempt: 2,
        },
        2,
    );
    let event = Event::ReviewStarted {
        verifier: "goldfish-review".into(),
    };
    let decision = model.plan(&event).expect("InReview -> ReviewStarted valid");
    assert_eq!(decision.effect, Effect::None);
    assert_eq!(
        decision.lane,
        TicketLane::InReview {
            verifier: "goldfish-review".into(),
            attempt: 2,
        }
    );
    assert!(model.commit(&event, decision));
    assert_eq!(model.attempts(), 2);

    for non_review in [working(), needs(), TicketLane::ReadyToMerge] {
        assert!(transition(Some(&non_review), &event).is_none());
    }
    assert!(transition(None, &event).is_none());
}
