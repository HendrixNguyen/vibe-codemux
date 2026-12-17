# Handoff Templates (`docs/handoffs/<TICKET-ID>/`)

Use these templates for every ticket processed by `afm-delivery-team`. Keep each stage focused and cite exact file paths, line numbers, commit SHAs, and test outputs.

---

## 1. `01-brief.md` (Authored by PM/BA from Notion + `AGENTS.md`)

```markdown
# <TICKET-ID> · <Ticket Title>

- **Notion URL:** <https://app.notion.com/p/...>
- **Priority / SP / Sprint:** <P0|P1|P2> · <N> SP · <Sprint>
- **Status on Notion:** <To Do | In Progress | In Review>
- **Target Worktree:** `<workspace-root>/vibe-codemux-<slug>`
- **Existing Branch:** `<branch-name>` (DO NOT create a new branch without user approval)
- **Owning Crates:** `<crates>`

## Acceptance Criteria (from Notion)

- [ ] AC-1: <verbatim or exact AC from Notion>
- [ ] AC-2: <verbatim or exact AC from Notion>

## Sprint Commitment Gate & Prerequisites

- **Merge Dependencies / Critical Path:** <e.g., merge AFM-26 before AFM-27>
- **Shared Contracts to Freeze First:** <types, signals, IPC fields, or "None">
- **Platform Requirements:** <Linux / Windows native / CI requirements>
- **Open Decisions:** <resolved calls or items requiring feasibility check>

## Scope Guardrails

- Touch ONLY code/tests/in-repo docs required for `<TICKET-ID>`.
- Follow `vibe-codemux/AGENTS.md`. Do NOT run `git commit`, `git push`, create branches, or touch Notion.
```

---

## 2. `02-research.md` (Authored by `researcher` — Gemini 4 Hydrogen)

```markdown
# <TICKET-ID> · Technical Research

- **Worktree Audited:** `<worktree-path>` (`HEAD`: `<sha>`, dirty files: `<count>`)
- **Pre-existing Local Changes Summary:** <none, or exact files & what is already implemented>

## Codebase & Spec Findings

- `<file:line-range>` — <what exists today and how it interacts with this ticket>
- Spec references (`docs/sprint-05-plan.md`, `docs/...`) — <relevant constraints>

## Existing Helpers & Patterns to Reuse (DRY Check)

- **Reuse:** `<crate::module::symbol>` (`<file:lines>`) instead of writing new helper logic.
- **Shared Types / Contracts:** `<exact struct/enum/signal names>`

## Linux & Windows Platform Risks

- <e.g., GTK/WebKitGTK pkg-config, Windows ConPTY / named pipe / path separator differences>

## Integration Contract & Open Gaps

- <Interfaces exposed to or consumed from neighboring tickets>
- <Any missing prerequisite or ambiguity found>
```

---

## 3. `03-plan-and-tests.md` (Authored by `planner-<ticket>` — Claude Opus 5.5 / Gemini 4 Neon)

```markdown
# <TICKET-ID> · Implementation Plan & Test Matrix

- **Planner Model:** `<claude-opus-5-5-high | gemini-4-neon-high>`
- **Target Worktree:** `<worktree-path>` (branch: `<branch>`)

## Design & DRY Notes

- <Architecture choices, exact helper reuse from `02-research.md`, and anti-duplication guardrails>
- **Files Owned (create/modify):**
  - `<path/to/file.rs>` — <single-purpose responsibility>

## Ordered Implementation Steps

1. <Step 1 — exact file, symbol/signature, behavior, unit test>
2. <Step 2 — exact file, symbol/signature, behavior, unit test>
...

## Numbered Test Case Matrix (Mapped 1-1 to Notion ACs)

| TC ID | Notion AC | Type | Steps & Expected Result | Verification Command / Target |
|---|---|---|---|---|
| `TC-<ID>-01` | AC-1 | Unit / Integration / E2E | <concrete action + expected observable assertion> | `<command or script>` |
| `TC-<ID>-02` | AC-2 | Cross-platform / Edge | <concrete action + expected observable assertion> | `<command or script / CI>` |

## Exact Verification Commands

- **Coder local checks:** `cargo test --workspace --locked --offline --lib --bins --tests`
- **QA runner flags:** `--rust-checks` + any `--check-cmd "..."` (or `--allow-exec` if repro scripts needed)
- **Pending CI / Platform checks:** <e.g., GitHub Actions Ubuntu + Windows, manual desktop launch>
```

---

## 4. `04-codex-report.md` (Written by Codex Coder via `run_codex_coder.py -o`)

```markdown
## Changed Files

- `<file>` — <concise summary of change>

## Docs Updated

- `<doc-file>` — <summary or "None">

## Verification Commands & Results

- `<command>` -> `<PASS/FAIL + counts (e.g., X passed, 0 failed, Y ignored)>`

## Working Tree Status

- `<summary of git status --short (remember: Coder does NOT commit)>`

## Remaining Risks

- <Platform/CI items not locally verified, or "None">
```

---

## 5. `05-qa-report.md` (Pre-headed by `run_codex_qa.py`, Narrative by Codex QA)

Note: `run_codex_qa.py` automatically prepends the authoritative `VERDICT:`, metadata header, mutation check status, and Deterministic Checks table above the Codex QA narrative.

```markdown
VERDICT: <PASS | PASS_LOCAL_PENDING_CI | FAIL | BLOCKED>

## Test Case Matrix

| TC ID | Status | Evidence (Command / File:Line / Output) |
|---|---|---|
| `TC-<ID>-01` | PASS / FAIL / PENDING_CI | <exact proof> |

## Code Quality & DRY Audit

- **Duplication (DRY):** <PASS or exact duplicated blocks with file:lines>
- **Cleanliness & Structure:** <PASS or overly long/nested functions/dead code>
- **Ticket Scope & Cross-Platform Safety:** <PASS or scope creep / Linux-Windows issues>

## Defects (for Coder --resume)

- None (or numbered defects with file, line, expected vs actual, and exact fix target)

## Pending Platform / CI Evidence

- <e.g., GitHub Actions Windows + Linux CI after push; manual native GUI launch>
```
