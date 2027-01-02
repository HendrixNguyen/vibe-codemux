//! Pure lifecycle decisions. Callers execute effects and only commit a lane after
//! any required effect succeeds; a failed or partial PTY write must not be retried automatically.
use core_protocol::{CreateTicketMode, TicketLane};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Create,
    Permission {
        reason: String,
        pending_command: Option<String>,
    },
    Approve,
    Reply(String),
    PromptInvalidated,
    AgentIdle {
        summary: String,
    },
    AgentExitedEmpty {
        mode: CreateTicketMode,
        reason: String,
    },
    AgentFinished {
        verifier: String,
    },
    ReviewStarted {
        verifier: String,
    },
    VerificationFailed {
        feedback: String,
        max_retries: u8,
    },
    VerificationExhausted {
        error: String,
        max_retries: u8,
    },
    VerificationPassed {
        clean: bool,
        non_empty: bool,
    },
    Merge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    StartSession,
    Alert,
    WritePty(Vec<u8>),
    StartVerification,
    ReadyToMerge,
    Merge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub lane: TicketLane,
    pub effect: Effect,
}

/// A lifecycle with retry history kept outside the wire-format lane. Plan effects
/// first; commit only after successful delivery. Do not automatically replay an
/// uncertain write. The owner must retain this model across all lane changes.
#[derive(Debug, Clone, Default)]
pub struct Lifecycle {
    lane: Option<TicketLane>,
    attempts: u8,
}

impl Lifecycle {
    pub fn from_state(lane: TicketLane, attempts: u8) -> Self {
        Self {
            lane: Some(lane),
            attempts,
        }
    }

    pub fn lane(&self) -> Option<&TicketLane> {
        self.lane.as_ref()
    }

    pub fn attempts(&self) -> u8 {
        self.attempts
    }

    pub fn advance_attempts_to(&mut self, floor: u8) {
        self.attempts = self.attempts.max(floor);
    }

    pub fn reset_to_working(&mut self) {
        self.lane = Some(TicketLane::Working {
            activity_summary: None,
        });
    }

    pub fn fail(&mut self, error: String) {
        self.lane = Some(TicketLane::Failed { error });
    }

    pub fn plan(&self, event: &Event) -> Option<Transition> {
        let mut decision = transition(self.lane(), event)?;
        if let Event::AgentFinished { .. } = event {
            let next = self.attempts.checked_add(1)?;
            if let TicketLane::InReview { attempt, .. } = &mut decision.lane {
                *attempt = next;
            }
        }
        Some(decision)
    }

    /// Commit the planned event after its effect succeeds. Recomputing ensures
    /// stale plans cannot silently replace a newer state.
    pub fn commit(&mut self, event: &Event, decision: Transition) -> bool {
        if self.plan(event).as_ref() != Some(&decision) {
            return false;
        }
        if let TicketLane::InReview { attempt, .. } = &decision.lane {
            self.attempts = *attempt;
        }
        self.lane = Some(decision.lane);
        true
    }
}

/// Stateless single-step decision. Use `Lifecycle` for bounded multi-cycle retries.
pub fn transition(lane: Option<&TicketLane>, event: &Event) -> Option<Transition> {
    use TicketLane as L;
    let working = || L::Working {
        activity_summary: None,
    };
    let (lane, effect) = match (lane, event) {
        (None, Event::Create) => (working(), Effect::StartSession),
        (
            Some(L::Working { .. }),
            Event::Permission {
                reason,
                pending_command,
            },
        ) => (
            L::NeedsYou {
                reason: reason.clone(),
                prompt_id: None,
                pending_command: pending_command.clone(),
            },
            Effect::Alert,
        ),
        (Some(L::NeedsYou { .. }), Event::Approve) => {
            (working(), Effect::WritePty(b"y\r".to_vec()))
        }
        (Some(L::NeedsYou { .. }), Event::Reply(reply)) => {
            (working(), Effect::WritePty(reply.as_bytes().to_vec()))
        }
        (Some(L::NeedsYou { .. }), Event::PromptInvalidated) => (working(), Effect::None),
        (Some(L::Working { .. }), Event::AgentIdle { summary }) => (
            L::Working {
                activity_summary: Some(summary.clone()),
            },
            Effect::None,
        ),
        (
            Some(L::Working { .. }),
            Event::AgentExitedEmpty {
                mode: CreateTicketMode::Interactive,
                reason,
            },
        ) => (
            L::NeedsYou {
                reason: reason.clone(),
                prompt_id: None,
                pending_command: None,
            },
            Effect::Alert,
        ),
        (
            Some(L::Working { .. }),
            Event::AgentExitedEmpty {
                mode: CreateTicketMode::Headless,
                reason,
            },
        ) => (
            L::Failed {
                error: reason.clone(),
            },
            Effect::None,
        ),
        (Some(L::Working { .. }), Event::AgentFinished { verifier }) => (
            L::InReview {
                verifier: verifier.clone(),
                attempt: 1,
            },
            Effect::StartVerification,
        ),
        (Some(L::InReview { attempt, .. }), Event::ReviewStarted { verifier }) => (
            L::InReview {
                verifier: verifier.clone(),
                attempt: *attempt,
            },
            Effect::None,
        ),
        (
            Some(L::InReview { attempt, .. }),
            Event::VerificationFailed {
                feedback,
                max_retries,
            },
        ) if attempt < max_retries => (working(), Effect::WritePty(feedback.as_bytes().to_vec())),
        (
            Some(L::InReview { attempt, .. }),
            Event::VerificationExhausted { error, max_retries },
        ) if attempt >= max_retries => (
            L::Failed {
                error: error.clone(),
            },
            Effect::None,
        ),
        (
            Some(L::InReview { .. }),
            Event::VerificationPassed {
                clean: true,
                non_empty: true,
            },
        ) => (L::ReadyToMerge, Effect::ReadyToMerge),
        (Some(L::ReadyToMerge), Event::Merge) => (L::Merged, Effect::Merge),
        _ => return None,
    };
    Some(Transition { lane, effect })
}
