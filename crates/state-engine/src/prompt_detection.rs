use std::time::{Duration, Instant};

use regex::RegexSet;

const QUIET_PERIOD: Duration = Duration::from_millis(1500);
const DEFAULT_PATTERNS: &[&str] = &[r"\[y/N\]$", r"Allow\?$"];

/// Schedules one scan of the visible PTY output after each quiet period.
pub struct PtyPromptDetector {
    patterns: RegexSet,
    deadline: Option<Instant>,
}

impl PtyPromptDetector {
    /// Configured expressions replace the defaults. An empty list disables scans.
    pub fn new(patterns: Option<&[String]>) -> Result<Self, regex::Error> {
        let patterns = match patterns {
            Some(patterns) => RegexSet::new(patterns),
            None => RegexSet::new(DEFAULT_PATTERNS),
        }?;
        Ok(Self {
            patterns,
            deadline: None,
        })
    }

    pub fn note_output(&mut self, now: Instant) {
        if !self.patterns.is_empty() {
            self.deadline = Some(now + QUIET_PERIOD);
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn clear_scan(&mut self) {
        self.deadline = None;
    }

    pub fn take_due_scan(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.clear_scan();
            return true;
        }
        false
    }

    pub fn matches(&self, line: &str) -> bool {
        !line.is_empty() && self.patterns.is_match(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ongoing_output_postpones_prompt_scan_until_full_quiet_period() {
        let mut detector = PtyPromptDetector::new(None).unwrap();
        let start = Instant::now();
        let interval = Duration::from_millis(500);
        assert_eq!(detector.deadline(), None);
        for read in 0..8 {
            let now = start + interval * read;
            assert!(!detector.take_due_scan(now));
            detector.note_output(now);
        }

        let last_output = start + interval * 7;
        assert_eq!(
            detector.deadline(),
            Some(last_output + Duration::from_millis(1500))
        );
        assert!(!detector.take_due_scan(last_output + Duration::from_millis(1499)));
        assert!(detector.take_due_scan(last_output + Duration::from_millis(1500)));
        assert!(!detector.take_due_scan(last_output + Duration::from_millis(1501)));
    }

    #[test]
    fn matches_default_and_configured_prompt_patterns() {
        let detector = PtyPromptDetector::new(None).unwrap();
        assert!(detector.matches("Run cargo test? [y/N]"));
        assert!(detector.matches("Write configuration. Allow?"));
        assert!(!detector.matches("The prompt will end in [y/N] when ready"));
        assert!(!detector.matches("Compiling state-engine"));

        let detector = PtyPromptDetector::new(Some(&[r"^Confirm [a-z]+!$".into()])).unwrap();
        assert!(detector.matches("Confirm deploy!"));
        assert!(!detector.matches("Allow?"));
        assert!(PtyPromptDetector::new(Some(&["[".into()])).is_err());
    }

    #[test]
    fn an_empty_pattern_list_disables_detection() {
        let mut detector = PtyPromptDetector::new(Some(&[])).unwrap();
        detector.note_output(Instant::now());
        assert_eq!(detector.deadline(), None);
        assert!(!detector.matches("Allow?"));
    }
}
