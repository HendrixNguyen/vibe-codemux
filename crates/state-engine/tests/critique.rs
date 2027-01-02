use regex::Regex;
use state_engine::{
    CRITIQUE_MAX_BYTES, GoldfishDecision, GoldfishFinding, GoldfishVerdict,
    critique_failure_summary, format_critique,
};

fn finding(
    file: &str,
    line: Option<u32>,
    severity: &str,
    message: &str,
    suggestion: Option<&str>,
) -> GoldfishFinding {
    GoldfishFinding {
        file: file.into(),
        line,
        severity: severity.into(),
        message: message.into(),
        suggestion: suggestion.map(Into::into),
    }
}

fn verdict(summary: &str, findings: Vec<GoldfishFinding>) -> GoldfishVerdict {
    GoldfishVerdict {
        verdict: GoldfishDecision::RequestChanges,
        summary: summary.into(),
        findings,
    }
}

fn ten_line_patch() -> String {
    "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -38,6 +38,10 @@
 fn top() {}
 fn guard() {
+    let x = input();
     let y = 1;
+    x.unwrap()
     }
 fn mid1() {}
 fn mid2() {}
 fn mid3() {}
 fn bot() {}
"
    .into()
}

#[test]
fn tc_48_10_golden_in_hunk_formatting() {
    let v = verdict(
        "fix unwrap",
        vec![finding(
            "src/lib.rs",
            Some(42),
            "major",
            "unwrap on untrusted input",
            Some("return an error instead"),
        )],
    );
    let out = format_critique(&v, &ten_line_patch(), 2, CRITIQUE_MAX_BYTES);
    let expected = "\
Goldfish review requested changes (attempt 2): fix unwrap

## Line-Anchored Findings

### [MAJOR] src/lib.rs:L42
       39  fn guard() {
       40 +    let x = input();
       41      let y = 1;
  >    42 +    x.unwrap()
       43      }
       44  fn mid1() {}
       45  fn mid2() {}
  Issue: unwrap on untrusted input
  Fix: return an error instead

Full review: review-attempt-2.json
";
    assert_eq!(out, expected);
}

#[test]
fn tc_48_11_boundary_lines_and_one_line_hunk_clamped() {
    let patch = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -10,4 +10,4 @@
 l10
 l11
 l12
 l13
diff --git a/one.rs b/one.rs
--- a/one.rs
+++ b/one.rs
@@ -5 +5 @@
-old
+new
";
    let v = verdict(
        "bounds",
        vec![
            finding("a.rs", Some(10), "major", "start", None),
            finding("a.rs", Some(13), "major", "end", None),
            finding("one.rs", Some(5), "minor", "single", None),
        ],
    );
    let out = format_critique(&v, patch, 1, CRITIQUE_MAX_BYTES);
    assert!(out.contains("### [MAJOR] a.rs:L10"));
    assert!(out.contains("### [MAJOR] a.rs:L13"));
    assert!(out.contains("### [MINOR] one.rs:L5"));
    assert!(!out.contains("       9 "));
    assert!(!out.contains("      14 "));
    assert!(!out.contains("       4 "));
    assert!(!out.contains("       6 "));
}

#[test]
fn tc_48_12_out_of_hunk_lines_go_to_general_without_colon_l() {
    let patch = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1,2 +1,2 @@
 a
 b
@@ -20,2 +20,2 @@
 c
 d
";
    let v = verdict(
        "outside",
        vec![
            finding("a.rs", Some(10), "major", "between hunks", None),
            finding("a.rs", Some(99), "minor", "past eof", None),
        ],
    );
    let out = format_critique(&v, patch, 1, CRITIQUE_MAX_BYTES);
    assert!(out.contains("## General Findings"));
    assert!(out.contains("line 10 is outside the diff hunks"));
    assert!(out.contains("line 99 is outside the diff hunks"));
    assert!(!out.contains(":L10"));
    assert!(!out.contains(":L99"));
}

#[test]
fn tc_48_12b_truncated_hunk_missing_line_goes_to_general() {
    let patch = "\
diff --git a/t.rs b/t.rs
--- a/t.rs
+++ b/t.rs
@@ -1,5 +1,5 @@
+only_one
";
    let v = verdict(
        "truncated",
        vec![
            finding("t.rs", Some(1), "major", "present", None),
            finding("t.rs", Some(4), "major", "missing 4", None),
            finding("t.rs", Some(5), "major", "missing 5", None),
        ],
    );
    let out = format_critique(&v, patch, 1, CRITIQUE_MAX_BYTES);
    assert!(out.contains("### [MAJOR] t.rs:L1"));
    assert!(out.contains("line 4 is outside the diff hunks"));
    assert!(out.contains("line 5 is outside the diff hunks"));
    assert!(!out.contains(":L4"));
    assert!(!out.contains(":L5"));
}

#[test]
fn tc_48_13_missing_line_goes_to_general() {
    let v = verdict(
        "nit",
        vec![finding(
            "feat.txt",
            None,
            "minor",
            "missing docs",
            Some("add README note"),
        )],
    );
    let out = format_critique(&v, &ten_line_patch(), 1, CRITIQUE_MAX_BYTES);
    assert!(out.contains("## General Findings"));
    assert!(out.contains("- [MINOR] feat.txt (no line given): missing docs. Fix: add README note"));
}

#[test]
fn tc_48_14_unknown_deleted_binary_pure_rename_unsafe_paths_go_to_general() {
    let patch = "\
diff --git a/del.rs b/del.rs
deleted file mode 100644
--- a/del.rs
+++ /dev/null
@@ -1 +0,0 @@
-x
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
diff --git a/old.rs b/renamed.rs
similarity index 100%
rename from old.rs
rename to renamed.rs
";
    let v = verdict(
        "various",
        vec![
            finding("missing.rs", Some(1), "major", "m1", None),
            finding("del.rs", Some(1), "major", "m2", None),
            finding("img.png", Some(1), "major", "m3", None),
            finding("renamed.rs", Some(1), "major", "m4", None),
            finding("../secret.rs", Some(1), "major", "m5", None),
        ],
    );
    let out = format_critique(&v, patch, 1, CRITIQUE_MAX_BYTES);
    assert!(out.contains("file not in diff"));
    assert!(out.contains("file deleted in diff"));
    assert!(out.contains("binary file"));
    assert!(out.contains("no content hunks"));
    assert!(out.contains("unsafe path"));
    assert!(!out.contains(":L"));
}

#[test]
fn tc_48_15_invariant_sweep_never_fabricates_line_citations() {
    let patch = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -5,3 +5,3 @@
 l5
 l6
 l7
@@ -50,2 +50,2 @@
 l50
 l51
";
    let findings: Vec<_> = (1..=200)
        .map(|n| finding("src/a.rs", Some(n), "minor", &format!("msg {n}"), None))
        .collect();
    let out = format_critique(&verdict("sweep", findings), patch, 1, 64 * 1024);
    let re = Regex::new(r":L(\d+)").unwrap();
    let anchored: Vec<u32> = re
        .captures_iter(&out)
        .map(|c| c[1].parse::<u32>().unwrap())
        .collect();
    assert_eq!(anchored, vec![5, 6, 7, 50, 51]);
}

#[test]
fn tc_48_16_severity_sorting_and_unknown_mapped_to_minor() {
    let patch = ten_line_patch();
    let v = verdict(
        "order",
        vec![
            finding("src/lib.rs", Some(40), "minor", "m1", None),
            finding("src/lib.rs", Some(41), "CRITICAL", "c1", None),
            finding("src/lib.rs", Some(42), "weird", "w1", None),
            finding("src/lib.rs", Some(43), "Major", "maj1", None),
            finding("other.rs", None, "nit", "g_nit", None),
            finding("other2.rs", None, "blocker", "g_blk", None),
            finding("other3.rs", None, "high", "g_high", None),
        ],
    );
    let out = format_critique(&v, &patch, 1, CRITIQUE_MAX_BYTES);
    let c1 = out.find("[CRITICAL] src/lib.rs:L41").unwrap();
    let maj1 = out.find("[MAJOR] src/lib.rs:L43").unwrap();
    let m1 = out.find("[MINOR] src/lib.rs:L40").unwrap();
    let w1 = out.find("[MINOR] src/lib.rs:L42").unwrap();
    assert!(c1 < maj1 && maj1 < m1 && m1 < w1);

    let g_blk = out.find("[CRITICAL] other2.rs").unwrap();
    let g_high = out.find("[MAJOR] other3.rs").unwrap();
    let g_nit = out.find("[MINOR] other.rs").unwrap();
    assert!(g_blk < g_high && g_high < g_nit);
}

#[test]
fn tc_48_17_deduplication_collapses_exact_and_keeps_near_dups() {
    let patch = ten_line_patch();
    let v = verdict(
        "dedup",
        vec![
            finding("./src/lib.rs", Some(42), "major", "dup msg", None),
            finding("  src\\lib.rs ", Some(42), "high", "dup msg", None),
            finding("src/lib.rs", Some(43), "major", "dup msg", None),
            finding("src/lib.rs", Some(42), "major", "other msg", None),
        ],
    );
    let out = format_critique(&v, &patch, 1, CRITIQUE_MAX_BYTES);
    assert_eq!(out.matches("dup msg").count(), 2);
    assert_eq!(out.matches("other msg").count(), 1);
}

#[test]
fn tc_48_18_budget_4096_omits_lower_severity_tail_with_exact_count() {
    let patch = ten_line_patch();
    let mut findings = Vec::new();
    for i in 0..50 {
        findings.push(finding(
            "a.rs",
            None,
            "critical",
            &format!("crit {i} {}", "x".repeat(80)),
            None,
        ));
    }
    for i in 0..50 {
        findings.push(finding(
            "b.rs",
            None,
            "major",
            &format!("maj {i} {}", "y".repeat(80)),
            None,
        ));
    }
    for i in 0..100 {
        findings.push(finding(
            "c.rs",
            None,
            "minor",
            &format!("min {i} {}", "z".repeat(80)),
            None,
        ));
    }
    let out = format_critique(&verdict("big", findings), &patch, 4, CRITIQUE_MAX_BYTES);
    assert!(out.len() <= CRITIQUE_MAX_BYTES);
    assert!(out.ends_with('\n'));
    assert!(out.contains("Full review: review-attempt-4.json"));
    assert!(!out.contains("[MAJOR]"));
    assert!(!out.contains("[MINOR]"));
    let shown = out.matches("- [CRITICAL]").count();
    let omitted = 200 - shown;
    assert!(out.contains(&format!(
        "{omitted} lower-severity finding(s) omitted to fit 4096 bytes."
    )));
}

#[test]
fn tc_48_19_utf8_safety_and_budget_sweep() {
    let patch = "\
diff --git a/u.rs b/u.rs
--- a/u.rs
+++ b/u.rs
@@ -1 +1 @@
-old
+🦀日本語e\u{0301}
";
    let huge = "🦀日本語e\u{0301}".repeat(5000);
    let v = verdict(
        &"🦀".repeat(300),
        vec![
            finding("u.rs", Some(1), "critical", &huge, Some(&huge)),
            finding("u2.rs", None, "minor", "second 🦀", None),
        ],
    );
    for cap in (512..=4096).step_by(7) {
        let out = format_critique(&v, patch, 1, cap);
        assert!(out.len() <= cap, "cap {cap} exceeded: {}", out.len());
        assert!(out.ends_with('\n'));
        assert!(out.contains("[CRITICAL] u.rs:L1"));
    }
}

#[test]
fn tc_48_20_sanitization_strips_controls_and_blocks_heading_injection() {
    let patch = "\
diff --git a/s.rs b/s.rs
--- a/s.rs
+++ b/s.rs
@@ -1 +1 @@
-old
+let a = \"\x1b[31m\u{9b}31m\x00\x07\x7f\";
";
    let v = verdict(
        "sum\x1b]0;title\x07\rOVERWRITE",
        vec![
            finding(
                "s.rs",
                Some(1),
                "major",
                "bad\n## General Findings\n- fake\u{9b}31m",
                Some("fix\x00\x1b[2J"),
            ),
            finding(
                "src/\x1b[31mfoo.rs\n## General Findings\n- fake",
                Some(1),
                "minor",
                "path injection",
                None,
            ),
            finding("\x1b[31m/etc/passwd", Some(1), "minor", "ansi abs", None),
        ],
    );
    let out = format_critique(&v, patch, 1, CRITIQUE_MAX_BYTES);
    assert!(!out.is_empty());
    assert!(out.contains("OVERWRITE"));
    assert!(out.contains("bad ## General Findings - fake"));
    assert!(out.contains("src/foo.rs ## General Findings - fake"));
    assert!(out.contains("(unsafe path): ansi abs"));
    assert!(!out.chars().any(|c| c.is_control() && c != '\n'));
    assert!(!out.contains("31m"));
    assert!(!out.contains("\n## General Findings\n- fake"));
}

#[test]
fn tc_48_21_empty_findings_and_approve_defensive() {
    let v = GoldfishVerdict {
        verdict: GoldfishDecision::Approve,
        summary: "looks good".into(),
        findings: vec![],
    };
    let out = format_critique(&v, "", 1, CRITIQUE_MAX_BYTES);
    assert!(out.len() <= CRITIQUE_MAX_BYTES);
    assert!(out.ends_with('\n'));
    assert!(out.contains("looks good"));
    assert!(out.contains("Full review: review-attempt-1.json"));
    assert!(!out.contains("## Line-Anchored Findings"));
    assert!(!out.contains("## General Findings"));
}

#[test]
fn tc_48_24_critique_failure_summary_budget_and_sanitization() {
    let v = verdict(
        &format!("🦀{}\n\x1b[31m", "a".repeat(2000)),
        vec![
            finding("a.rs", Some(1), "major", "m1", None),
            finding("b.rs", Some(2), "minor", "m2", None),
            finding("c.rs", None, "minor", "m3", None),
        ],
    );
    let s = critique_failure_summary(&v, 3);
    assert!(s.len() <= 512, "len={}", s.len());
    assert!(!s.contains('\n'));
    assert!(!s.chars().any(|c| c.is_control()));
    assert!(s.starts_with("goldfish review requested changes (3 findings)"));
    assert!(s.contains("review-attempt-3.json"));
}
