use std::fmt;

use serde::{Deserialize, Serialize};

/// Decision returned by a zero-context Goldfish reviewer invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GoldfishDecision {
    Approve,
    RequestChanges,
}

/// Structured review finding produced by the Goldfish reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldfishFinding {
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Structured verdict returned by the Goldfish reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldfishVerdict {
    pub verdict: GoldfishDecision,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<GoldfishFinding>,
}

/// Maximum number of reviewer attempts allowed when parsing fails (1 initial + 1 retry).
pub const GOLDFISH_MAX_PARSE_ATTEMPTS: u8 = 2;

/// Fail-closed error returned when reviewer output cannot be parsed into a valid verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoldfishParseError {
    Empty,
    NoVerdictObject,
    Malformed(String),
    UnknownVerdict(String),
    Invalid(&'static str),
    Ambiguous,
}

impl fmt::Display for GoldfishParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "reviewer output was empty"),
            Self::NoVerdictObject => write!(f, "no verdict JSON object found in reviewer output"),
            Self::Malformed(detail) => write!(f, "malformed verdict JSON: {detail}"),
            Self::UnknownVerdict(value) => write!(f, "unknown verdict value: {value}"),
            Self::Invalid(reason) => write!(f, "invalid verdict field: {reason}"),
            Self::Ambiguous => write!(f, "conflicting verdict objects found in reviewer output"),
        }
    }
}

impl std::error::Error for GoldfishParseError {}

/// Strips terminal noise, extracts the structured verdict JSON, and validates all fields.
pub fn parse_goldfish_verdict(raw: &str) -> Result<GoldfishVerdict, GoldfishParseError> {
    let cleaned = strip_terminal_noise(raw);
    if cleaned.trim().is_empty() {
        return Err(GoldfishParseError::Empty);
    }

    let candidates = verdict_candidates(&cleaned);
    let Some(last) = candidates.last() else {
        return Err(GoldfishParseError::NoVerdictObject);
    };

    let last_verdict = decode_and_validate(last)?;
    for prior in &candidates[..candidates.len() - 1] {
        if let Ok(parsed) = decode_and_validate(prior)
            && parsed.verdict != last_verdict.verdict
        {
            return Err(GoldfishParseError::Ambiguous);
        }
    }

    Ok(last_verdict)
}

impl GoldfishVerdict {
    /// Serializes the verdict to canonical pretty JSON ending with a newline.
    pub fn to_canonical_json(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("GoldfishVerdict is serializable");
        bytes.push(b'\n');
        bytes
    }
}

fn decode_and_validate(value: &serde_json::Value) -> Result<GoldfishVerdict, GoldfishParseError> {
    if let Some(raw_verdict) = value.get("verdict").and_then(|v| v.as_str())
        && raw_verdict != "APPROVE"
        && raw_verdict != "REQUEST_CHANGES"
    {
        return Err(GoldfishParseError::UnknownVerdict(raw_verdict.to_owned()));
    }

    let verdict: GoldfishVerdict = serde_json::from_value(value.clone())
        .map_err(|e| GoldfishParseError::Malformed(e.to_string()))?;

    if verdict.summary.trim().is_empty() {
        return Err(GoldfishParseError::Invalid("summary must be non-empty"));
    }
    for finding in &verdict.findings {
        if finding.file.trim().is_empty() {
            return Err(GoldfishParseError::Invalid(
                "finding file must be non-empty",
            ));
        }
        if finding.line == Some(0) {
            return Err(GoldfishParseError::Invalid("finding line must be >= 1"));
        }
        if finding.severity.trim().is_empty() {
            return Err(GoldfishParseError::Invalid(
                "finding severity must be non-empty",
            ));
        }
        if finding.message.trim().is_empty() {
            return Err(GoldfishParseError::Invalid(
                "finding message must be non-empty",
            ));
        }
    }
    Ok(verdict)
}

fn verdict_candidates(cleaned: &str) -> Vec<serde_json::Value> {
    let mut candidates = Vec::new();
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut stream =
                serde_json::Deserializer::from_str(&cleaned[i..]).into_iter::<serde_json::Value>();
            if let Some(Ok(value)) = stream.next() {
                let consumed = stream.byte_offset();
                if value
                    .as_object()
                    .is_some_and(|obj| obj.contains_key("verdict"))
                {
                    candidates.push(value);
                }
                i += consumed.max(1);
                continue;
            }
        }
        i += 1;
    }
    candidates
}

fn strip_terminal_noise(raw: &str) -> String {
    let mut no_ansi = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        no_ansi.push(ch);
    }

    let normalized = no_ansi.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len());
    for (idx, line) in normalized.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let visible = line.rsplit('\r').next().unwrap_or("");
        for ch in visible.chars() {
            if !ch.is_control() || ch == '\t' {
                out.push(ch);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tc_47_01_parses_clean_approve() {
        let v = parse_goldfish_verdict(r#"{"verdict":"APPROVE","summary":"ok","findings":[]}"#)
            .unwrap();
        assert_eq!(v.verdict, GoldfishDecision::Approve);
        assert_eq!(v.summary, "ok");
        assert!(v.findings.is_empty());

        let omitted =
            parse_goldfish_verdict(r#"{"verdict":"APPROVE","summary":"looks good"}"#).unwrap();
        assert_eq!(omitted.verdict, GoldfishDecision::Approve);
        assert!(omitted.findings.is_empty());
    }

    #[test]
    fn tc_47_02_parses_request_changes_with_structured_findings() {
        let raw = r#"{
            "verdict": "REQUEST_CHANGES",
            "summary": "two issues found",
            "findings": [
                {
                    "file": "src/lib.rs",
                    "line": 42,
                    "severity": "major",
                    "message": "missing check",
                    "suggestion": "add guard"
                },
                {
                    "file": "README.md",
                    "line": null,
                    "severity": "nit",
                    "message": "typo"
                }
            ]
        }"#;
        let v = parse_goldfish_verdict(raw).unwrap();
        assert_eq!(v.verdict, GoldfishDecision::RequestChanges);
        assert_eq!(v.summary, "two issues found");
        assert_eq!(
            v.findings,
            vec![
                GoldfishFinding {
                    file: "src/lib.rs".into(),
                    line: Some(42),
                    severity: "major".into(),
                    message: "missing check".into(),
                    suggestion: Some("add guard".into()),
                },
                GoldfishFinding {
                    file: "README.md".into(),
                    line: None,
                    severity: "nit".into(),
                    message: "typo".into(),
                    suggestion: None,
                },
            ]
        );
    }

    #[test]
    fn tc_47_03_strips_ansi_banners_spinners_and_libtest_noise() {
        let raw = "\x1b]0;Reviewer\x07\x1b]2;Title\x1b\\\
            \x1b[32mStarting review...\x1b[0m\n\
            spinner 1\rspinner 2\r\x1b[1mDone\x1b[0m\n\
            running 1 test\n\
            {\"verdict\":\"APPROVE\",\"summary\":\"clean\",\"findings\":[]}\n\
            test afm47_fake_reviewer ... ok\n\
            test result: ok. 1 passed; 0 failed\n";
        let v = parse_goldfish_verdict(raw).unwrap();
        assert_eq!(v.verdict, GoldfishDecision::Approve);
        assert_eq!(v.summary, "clean");
    }

    #[test]
    fn tc_47_04_extracts_markdown_fenced_json() {
        for (open, close) in [
            ("```json\r\n", "\r\n```"),
            ("```\n", "\n```"),
            ("~~~\n", "\n~~~"),
        ] {
            let raw = format!(
                "Here is my review:\r\n{open}{{\"verdict\":\"APPROVE\",\"summary\":\"fenced\"}}{close}\r\nThanks!"
            );
            let v = parse_goldfish_verdict(&raw).unwrap();
            assert_eq!(v.verdict, GoldfishDecision::Approve);
            assert_eq!(v.summary, "fenced");
        }
    }

    #[test]
    fn tc_47_05_ignores_prompt_echo_and_braces_in_strings() {
        let raw = "Review ./spec.md and ./diff-attempt-1.patch.\n\
            {\"progress\":1}\n\
            {\"verdict\":\"APPROVE\",\"summary\":\"brace { inside } string\",\"findings\":[{\"file\":\"a.rs\",\"line\":1,\"severity\":\"minor\",\"message\":\"note {x}\",\"suggestion\":null}]}";
        let v = parse_goldfish_verdict(raw).unwrap();
        assert_eq!(v.verdict, GoldfishDecision::Approve);
        assert_eq!(v.summary, "brace { inside } string");
        assert_eq!(v.findings.len(), 1);
    }

    #[test]
    fn tc_47_06_fails_closed_on_malformed_empty_or_unknown() {
        assert_eq!(parse_goldfish_verdict(""), Err(GoldfishParseError::Empty));
        assert_eq!(
            parse_goldfish_verdict("   \n\t "),
            Err(GoldfishParseError::Empty)
        );
        assert_eq!(
            parse_goldfish_verdict("looks good to me"),
            Err(GoldfishParseError::NoVerdictObject)
        );
        assert_eq!(
            parse_goldfish_verdict(r#"{"verdict":"APPROVE""#),
            Err(GoldfishParseError::NoVerdictObject)
        );
        assert_eq!(
            parse_goldfish_verdict(r#"{"summary":"missing verdict"}"#),
            Err(GoldfishParseError::NoVerdictObject)
        );
        assert!(matches!(
            parse_goldfish_verdict(r#"{"verdict":"approve","summary":"ok"}"#),
            Err(GoldfishParseError::UnknownVerdict(v)) if v == "approve"
        ));
        assert!(matches!(
            parse_goldfish_verdict(r#"{"verdict":"LGTM","summary":"ok"}"#),
            Err(GoldfishParseError::UnknownVerdict(v)) if v == "LGTM"
        ));
        assert!(matches!(
            parse_goldfish_verdict(r#"{"verdict":null,"summary":"ok"}"#),
            Err(GoldfishParseError::Malformed(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(r#"{"verdict":"APPROVE","summary":"ok","findings":"none"}"#),
            Err(GoldfishParseError::Malformed(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":"a","line":-1,"severity":"major","message":"m"}]}"#
            ),
            Err(GoldfishParseError::Malformed(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":"a","line":"3","severity":"major","message":"m"}]}"#
            ),
            Err(GoldfishParseError::Malformed(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":"a","line":0,"severity":"major","message":"m"}]}"#
            ),
            Err(GoldfishParseError::Invalid(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(r#"{"verdict":"APPROVE","summary":"   "}"#),
            Err(GoldfishParseError::Invalid(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":" ","severity":"major","message":"m"}]}"#
            ),
            Err(GoldfishParseError::Invalid(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":"a","severity":" ","message":"m"}]}"#
            ),
            Err(GoldfishParseError::Invalid(_))
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"REQUEST_CHANGES","summary":"x","findings":[{"file":"a","severity":"major","message":" "}]}"#
            ),
            Err(GoldfishParseError::Invalid(_))
        ));
    }

    #[test]
    fn tc_47_07_conflicting_verdicts_are_ambiguous() {
        let conflicting = r#"
            {"verdict":"APPROVE","summary":"first"}
            {"verdict":"REQUEST_CHANGES","summary":"second"}
        "#;
        assert_eq!(
            parse_goldfish_verdict(conflicting),
            Err(GoldfishParseError::Ambiguous)
        );

        let identical = r#"
            {"verdict":"APPROVE","summary":"first"}
            {"verdict":"APPROVE","summary":"second"}
        "#;
        let v = parse_goldfish_verdict(identical).unwrap();
        assert_eq!(v.verdict, GoldfishDecision::Approve);
        assert_eq!(v.summary, "second");

        // An earlier valid APPROVE must never mask an invalid/unknown last candidate.
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"APPROVE","summary":"example"}
                {"verdict":"HOLD","summary":"wait"}"#
            ),
            Err(GoldfishParseError::UnknownVerdict(v)) if v == "HOLD"
        ));
        assert!(matches!(
            parse_goldfish_verdict(
                r#"{"verdict":"APPROVE","summary":"example"}
                {"verdict":"REQUEST_CHANGES","summary":"   "}"#
            ),
            Err(GoldfishParseError::Invalid(_))
        ));
    }

    #[test]
    fn tc_47_08_canonical_json_freezes_schema() {
        let raw = r#"{
            "verdict": "REQUEST_CHANGES",
            "summary": "fix it",
            "extra_key": 123,
            "findings": [
                {"file": "a.rs", "line": 10, "severity": "major", "message": "bug", "extra": true}
            ]
        }"#;
        let parsed = parse_goldfish_verdict(raw).unwrap();
        let bytes = parsed.to_canonical_json();
        assert!(bytes.ends_with(b"\n"));
        let text = String::from_utf8(bytes).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(obj.len(), 3);
        assert_eq!(obj.get("verdict").unwrap(), "REQUEST_CHANGES");
        assert_eq!(obj.get("summary").unwrap(), "fix it");
        assert!(obj.contains_key("findings"));
        let finding = obj["findings"][0].as_object().unwrap();
        assert!(!finding.contains_key("suggestion"));
        assert!(!finding.contains_key("extra"));
        let reparsed = parse_goldfish_verdict(&text).unwrap();
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn tc_47_09_malformed_escape_sequences_never_panic_or_approve() {
        assert_eq!(GOLDFISH_MAX_PARSE_ATTEMPTS, 2);
        for byte in 0u8..=u8::MAX {
            let mut bytes = vec![0x1b, byte];
            bytes.extend_from_slice(b" garbage");
            let lossy = String::from_utf8_lossy(&bytes);
            let res = parse_goldfish_verdict(&lossy);
            assert!(!matches!(
                res,
                Ok(GoldfishVerdict {
                    verdict: GoldfishDecision::Approve,
                    ..
                })
            ));
        }
        assert!(parse_goldfish_verdict("\x1b").is_err());
        assert!(parse_goldfish_verdict("\x1b]0;unterminated").is_err());
        let invalid_utf8 = String::from_utf8_lossy(b"\xff\xfe\x1b[31mhello");
        assert!(parse_goldfish_verdict(&invalid_utf8).is_err());
    }
}
