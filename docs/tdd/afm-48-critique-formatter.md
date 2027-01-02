# AFM-48 · TDD Evidence Log (`afm-48/critique-formatter`, Phase A)

- **Base Commit:** `ea04089` (`feat(daemon,state-engine,core-protocol,fleet-ctl): zero-context ...`)
- **Scope:** Phase A (`crates/state-engine` + `docs/tdd/afm-48-critique-formatter.md`). Phase B (`crates/daemon` loopback wiring) waits for `AFM-46` merge and rebase.

## Critique Layout

```text
Goldfish review requested changes (attempt 2): <summary>

## Line-Anchored Findings

### [MAJOR] src/lib.rs:L42
       39  fn guard() {
       40 +    let x = input();
       41      let y = 1;
  >    42 +    x.unwrap()
       43      }
  Issue: unwrap on untrusted input
  Fix: return an error instead

## General Findings

- [MINOR] README.md (no line given): typo in heading. Fix: spell "receive"

3 lower-severity finding(s) omitted to fit 4096 bytes.
Full review: review-attempt-2.json
```

## Red -> Green -> Refactor Summary

1. **Red (`TC-48-01..24`):**
   - Added `crates/state-engine/src/unified_diff.rs` (`tc_48_01..09`), `crates/state-engine/tests/critique.rs` (`tc_48_10..21`, `tc_48_24`), `tc_48_22` in `crates/state-engine/src/goldfish.rs`, and `tc_48_23` in `crates/state-engine/tests/ticket_lifecycle.rs` against stub implementations.
   - Confirmed all 24 new tests compiled and failed on assertions.
2. **Green:**
   - Extended `strip_terminal_noise` in `crates/state-engine/src/goldfish.rs` to strip C1 CSI (`\u{9b}`) and C1 string introducers (`\u{90}`, `\u{98}`, `\u{9d}`, `\u{9e}`, `\u{9f}`), and made it `pub(crate)`.
   - Implemented pure-Rust unified-diff hunk parser (`DiffIndex::parse`, `DiffIndex::lookup`, `normalize_path`) in `crates/state-engine/src/unified_diff.rs`.
   - Implemented `format_critique`, `critique_failure_summary`, and `CRITIQUE_MAX_BYTES` (`4096`) in `crates/state-engine/src/critique.rs` with severity ranking, deduplication, ±3-line hunk context clamping, UTF-8-safe truncation, and omitted-count footer.
   - Added `Event::ReviewStarted { verifier }` to `crates/state-engine/src/ticket_lifecycle.rs` to relabel `TicketLane::InReview` without incrementing `attempt`.
3. **Refactor:**
   - Extracted `skip_csi_sequence` and `skip_string_sequence` in `crates/state-engine/src/goldfish.rs` to eliminate duplicated escape-sequence loops.

## Test Matrix (Phase A)

| TC | Location | Coverage |
| --- | --- | --- |
| `tc_48_01`..`tc_48_09` | `crates/state-engine/src/unified_diff.rs` | Multi-hunk modified files, omitted counts, `/dev/null` added/deleted, pure-deletion hunks, renames, binary/`GIT binary patch`, `\ No newline` + CRLF, quoted/octal paths + normalization + unsafe paths, malformed/truncated/lookalike lines |
| `tc_48_10`..`tc_48_21` | `crates/state-engine/tests/critique.rs` | Golden layout, hunk boundary clamping, out-of-hunk/missing-line/deleted/binary/rename/unsafe fallback to `General Findings`, `:L<n>` invariant sweep, severity sorting, deduplication, 4096-byte budget + omitted footer, UTF-8 boundary sweep, ANSI/C1/control-char/heading-injection sanitization, empty findings |
| `tc_48_22` | `crates/state-engine/src/goldfish.rs` | C1 CSI/OSC/DCS stripping |
| `tc_48_23` | `crates/state-engine/tests/ticket_lifecycle.rs` | `Event::ReviewStarted` relabeling without attempt increment |
| `tc_48_24` | `crates/state-engine/tests/critique.rs` | `critique_failure_summary` 512-byte cap and sanitization |
