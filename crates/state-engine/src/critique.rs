use std::collections::HashSet;

use crate::goldfish::GoldfishVerdict;
use crate::text::strip_terminal_noise;
use crate::unified_diff::{DiffIndex, Hunk, PathLookup, normalize_path};

pub const CRITIQUE_MAX_BYTES: usize = 4096;
const FAILURE_SUMMARY_MAX_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SeverityRank {
    Critical = 0,
    Major = 1,
    Minor = 2,
}

impl SeverityRank {
    fn from_str(raw: &str) -> Self {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "critical" | "blocker" => Self::Critical,
            "major" | "high" | "error" => Self::Major,
            _ => Self::Minor,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::Major => "MAJOR",
            Self::Minor => "MINOR",
        }
    }
}

enum EntryKind {
    Anchored {
        line: u32,
        snippet: String,
    },
    General {
        reason: String,
    },
}

struct PreparedEntry {
    rank: SeverityRank,
    path: String,
    message: String,
    suggestion: Option<String>,
    kind: EntryKind,
}

impl PreparedEntry {
    fn is_anchored(&self) -> bool {
        matches!(self.kind, EntryKind::Anchored { .. })
    }

    fn render(&self) -> String {
        match &self.kind {
            EntryKind::Anchored { line, snippet } => {
                let mut s = format!(
                    "### [{}] {}:L{line}\n{snippet}  Issue: {}\n",
                    self.rank.label(),
                    self.path,
                    self.message
                );
                if let Some(fix) = &self.suggestion {
                    s.push_str(&format!("  Fix: {fix}\n"));
                }
                s
            }
            EntryKind::General { reason } => {
                let mut s = format!(
                    "- [{}] {} ({reason}): {}",
                    self.rank.label(),
                    self.path,
                    self.message
                );
                if let Some(fix) = &self.suggestion {
                    s.push_str(&format!(". Fix: {fix}"));
                }
                s.push('\n');
                s
            }
        }
    }
}

/// Multi-line, line-anchored fix instructions. Always valid UTF-8, ends with '\n',
/// contains no control chars other than '\n', and is at most `max_bytes` (max_bytes >= 512).
pub fn format_critique(
    verdict: &GoldfishVerdict,
    patch: &str,
    attempt: u8,
    max_bytes: usize,
) -> String {
    let diff = DiffIndex::parse(patch);
    let field_cap = if max_bytes < 2048 {
        (max_bytes / 8).clamp(48, 512)
    } else {
        512
    };
    let path_cap = field_cap.min(256);
    let snippet_cap = if max_bytes < 2048 { 80 } else { 160 };

    let summary = single_line(&verdict.summary, field_cap);
    let mut seen = HashSet::new();
    let mut entries = Vec::new();

    for f in &verdict.findings {
        let rank = SeverityRank::from_str(&f.severity);
        let msg = single_line(&f.message, field_cap);
        let sug = f
            .suggestion
            .as_deref()
            .map(|s| single_line(s, field_cap))
            .filter(|s| !s.is_empty());

        let norm_path = normalize_path(&f.file);
        let dedup_path = norm_path
            .as_deref()
            .map(|p| single_line(p, path_cap))
            .unwrap_or_else(|| single_line(&f.file, path_cap));
        let key = (dedup_path.clone(), f.line, rank, msg.clone(), sug.clone());
        if !seen.insert(key) {
            continue;
        }

        let display_path = dedup_path;

        let kind = match f.line {
            None => EntryKind::General {
                reason: "no line given".into(),
            },
            Some(line) => match diff.lookup(&f.file) {
                PathLookup::Lines(fd) => {
                    if let Some(hunk) = find_hunk(&fd.hunks, line) {
                        EntryKind::Anchored {
                            line,
                            snippet: format_snippet(hunk, line, snippet_cap),
                        }
                    } else {
                        EntryKind::General {
                            reason: format!("line {line} is outside the diff hunks"),
                        }
                    }
                }
                PathLookup::Deleted => EntryKind::General {
                    reason: "file deleted in diff".into(),
                },
                PathLookup::Binary => EntryKind::General {
                    reason: "binary file".into(),
                },
                PathLookup::NoHunks => EntryKind::General {
                    reason: "no content hunks".into(),
                },
                PathLookup::NotInDiff => EntryKind::General {
                    reason: "file not in diff".into(),
                },
                PathLookup::UnsafePath => EntryKind::General {
                    reason: "unsafe path".into(),
                },
            },
        };

        entries.push(PreparedEntry {
            rank,
            path: display_path,
            message: msg,
            suggestion: sug,
            kind,
        });
    }

    entries.sort_by_key(|e| e.rank);

    let total = entries.len();
    let mut best = render_critique(&summary, &entries[..0], total, attempt, max_bytes);
    for k in 1..=total {
        let candidate = render_critique(&summary, &entries[..k], total - k, attempt, max_bytes);
        if candidate.len() <= max_bytes {
            best = candidate;
        } else {
            break;
        }
    }

    if best.len() > max_bytes {
        let footer = format_footer(total, attempt, max_bytes);
        let prefix = format!("Goldfish review requested changes (attempt {attempt}): ");
        let avail = max_bytes.saturating_sub(prefix.len() + 1 + footer.len());
        let trimmed_summary = truncate_utf8(&summary, avail);
        best = format!("{prefix}{trimmed_summary}\n{footer}");
    }
    best
}

/// Single-line summary for `TicketLane::Failed { error }` after budget exhaustion. At most 512 bytes.
/// Prefix: "goldfish review requested changes (<N> findings)"; contains "review-attempt-<n>.json".
pub fn critique_failure_summary(verdict: &GoldfishVerdict, attempt: u8) -> String {
    let prefix = format!(
        "goldfish review requested changes ({} findings): ",
        verdict.findings.len()
    );
    let suffix = format!(" (review-attempt-{attempt}.json)");
    let summary = single_line(&verdict.summary, FAILURE_SUMMARY_MAX_BYTES);
    let avail = FAILURE_SUMMARY_MAX_BYTES.saturating_sub(prefix.len() + suffix.len());
    let truncated = truncate_utf8(&summary, avail);
    format!("{prefix}{truncated}{suffix}")
}

fn render_critique(
    summary: &str,
    shown: &[PreparedEntry],
    omitted: usize,
    attempt: u8,
    max_bytes: usize,
) -> String {
    let mut out = format!("Goldfish review requested changes (attempt {attempt}): {summary}\n");

    let anchored: Vec<&PreparedEntry> = shown.iter().filter(|e| e.is_anchored()).collect();
    if !anchored.is_empty() {
        out.push_str("\n## Line-Anchored Findings\n");
        for entry in anchored {
            out.push('\n');
            out.push_str(&entry.render());
        }
    }

    let general: Vec<&PreparedEntry> = shown.iter().filter(|e| !e.is_anchored()).collect();
    if !general.is_empty() {
        out.push_str("\n## General Findings\n\n");
        for entry in general {
            out.push_str(&entry.render());
        }
    }

    out.push_str(&format_footer(omitted, attempt, max_bytes));
    out
}

fn format_footer(omitted: usize, attempt: u8, max_bytes: usize) -> String {
    if omitted > 0 {
        format!(
            "\n{omitted} lower-severity finding(s) omitted to fit {max_bytes} bytes.\nFull review: review-attempt-{attempt}.json\n"
        )
    } else {
        format!("\nFull review: review-attempt-{attempt}.json\n")
    }
}

fn find_hunk(hunks: &[Hunk], line: u32) -> Option<&Hunk> {
    hunks.iter().find(|h| {
        h.new_len > 0
            && line >= h.new_start
            && u64::from(line) < u64::from(h.new_start) + u64::from(h.new_len)
    })
}

fn format_snippet(hunk: &Hunk, target: u32, line_cap: usize) -> String {
    let lo = target.saturating_sub(3);
    let hi = target.saturating_add(3);
    let mut out = String::new();
    for dl in &hunk.lines {
        if dl.new_line >= lo && dl.new_line <= hi {
            let marker = if dl.new_line == target { ">" } else { " " };
            let prefix = if dl.added { '+' } else { ' ' };
            let cleaned = strip_terminal_noise(&dl.text)
                .replace(['\r', '\n', '\t'], " ");
            let text = truncate_utf8(&cleaned, line_cap);
            out.push_str(&format!("{marker:>3}{:>6} {prefix}{text}\n", dl.new_line));
        }
    }
    out
}

fn single_line(raw: &str, max_bytes: usize) -> String {
    let cleaned = strip_terminal_noise(raw);
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8(&collapsed, max_bytes)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    const ELLIPSIS: &str = "…";
    if max_bytes < ELLIPSIS.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_owned();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&s[..end]);
    out.push_str(ELLIPSIS);
    out
}
