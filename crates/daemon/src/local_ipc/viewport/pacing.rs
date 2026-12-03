use std::time::{Duration, Instant};

// Round 1/60 s up to the next nanosecond.
const FRAME_SPACING: Duration = Duration::from_nanos(16_666_667);

#[derive(Default)]
pub(super) struct FramePacing {
    next: Option<Instant>,
}

impl FramePacing {
    pub(super) fn wait_until(&self, now: Instant) -> Option<Instant> {
        self.next.filter(|&deadline| now < deadline)
    }

    pub(super) fn sent_at(&mut self, completed: Instant) {
        self.next = Some(completed + FRAME_SPACING);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn frame_deadline_rounds_up_and_never_banks_missed_slots() {
        let mut pacing = FramePacing::default();
        let first = Instant::now();
        assert_eq!(pacing.wait_until(first), None);

        pacing.sent_at(first);
        let deadline = first + Duration::from_nanos(16_666_667);
        assert_eq!(
            pacing.wait_until(deadline - Duration::from_nanos(1)),
            Some(deadline)
        );
        assert_eq!(pacing.wait_until(deadline), None);

        let delayed = first + Duration::from_secs(2);
        assert_eq!(pacing.wait_until(delayed), None);
        pacing.sent_at(delayed);
        assert_eq!(
            pacing.wait_until(delayed),
            Some(delayed + Duration::from_nanos(16_666_667))
        );
    }
}
