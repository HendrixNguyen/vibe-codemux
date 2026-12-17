---
name: afm-delivery-team
description: >-
  Orchestrates the multi-agent VibeCode-Mux delivery team (PM/BA & Final Code
  Reviewer, Gemini 4 Hydrogen researcher, Claude Opus 5.5 / Gemini 4 Neon
  planner-tester, Codex CLI Coder, and independent Codex CLI QA) using
  persistent handoffs and Notion sync. Use when taking over or running sprint
  tickets across vibe-codemux worktrees.
---

# AFM Multi-Agent Delivery Team

Coordinate multi-model delivery for `vibe-codemux` while conserving Opus quota, enforcing clean/DRY code, keeping QA strictly independent, and presenting user-perspective acceptance reports instead of raw code diffs.

Canonical handoff file formats live in [handoff-templates.md](./references/handoff-templates.md).

## 1. Role Matrix & Model Policy

| Role | Engine / Model | Execution Mode | Owns | Hard Boundaries |
|---|---|---|---|---|
| **PM, BA & Final Code Reviewer** | Coordinator (`Orchestrator Neon`) | Main Antigravity session | Notion sync, Sprint Commitment Gate, `01-brief.md`, Swarm & Codex orchestration, **Final Code Review (clean/DRY)**, `git commit`/`push`/`gh pr create` | Never writes product code. **Ask user before:** creating any new branch/worktree, changing scope, or merging PR / closing Notion `Done`. |
| **Researcher** | `gemini-4-hydrogen-high` | Swarm `researcher` (`workspace:"inherit"`, singleton) | Inspect codebase/specs/worktrees, identify reusable helpers (DRY) & Linux/Windows risks; write `02-research.md` | Read-only on product repo; writes only `docs/handoffs/<ID>/02-research.md`. |
| **Planner & Test Designer** | `claude-opus-5-5-high` (fallback: `gemini-4-neon-high`) | Swarm `planner-<ticket>` (`workspace:"inherit"`, max 1–2 concurrent, `kill` after `03-plan-and-tests.md`) | Author `03-plan-and-tests.md`: DRY plan, owned files, `TC-<ID>-01..N` mapped 1-1 to Notion ACs | No product code, no repetitive test-log runs. Hot-swap on quota limit; launch directly on `gemini-4-neon-high` if Opus is at 0%. |
| **Coder & Docs Actor** | Codex CLI `gpt-6.2-sol` (`high`) | `team-scripts/run_codex_coder.py` (`BypassSandbox: true`, background) | Implement code + tests + in-repo docs (`--mode code`) or workspace docs (`--mode docs`), fix QA/review defects via `--resume` | `--approve-for-me` (automatically enforces `workspace-write` sandbox in `codex-cli 0.174.0`; do not combine with `-s`). Never runs `git commit`, branch creation, push, merge, or Notion API. |
| **Independent QA & Quality Gate** | Codex CLI `gpt-6.3-astra` (`high`, or `gpt-6.2-astra` for 1–2 SP) | `team-scripts/run_codex_qa.py` (`BypassSandbox: true`, background) | Run deterministic checks + `--ephemeral` QA audit of test cases & clean/DRY code; write `05-qa-report.md` | Never edits worktree files (`-s read-only` default; `--allow-exec` enforces SHA-256 mutation guard). |
| **Stall Monitor** | Coordinator default | Swarm `monitor` (`swarm_monitor` skill) | Ping `@coordinator` if the swarm stalls | No task work; do not reply to it on the board. |

## 2. Ticket Handoff Lifecycle

1. **Brief (`01-brief.md`):** PM/BA reads the Notion ticket via `notion-api-skills`, verifies Sprint Commitment Gate prerequisites (`vibe-codemux/AGENTS.md`), and writes `docs/handoffs/<TICKET>/01-brief.md`. Set Notion ticket to `In Progress` once work begins.
2. **Research (`02-research.md`):** PM/BA dispatches `@researcher` on the Swarm board with the ticket ID, worktree path, and brief path.
3. **Plan & Test Matrix (`03-plan-and-tests.md`):** PM/BA checks `swarm{action:"models"}` for Opus quota, spawns `planner-<ticket>`, waits for `03-plan-and-tests.md`, reviews completeness, then runs `swarm{action:"kill", name:"planner-<ticket>"}` so stale ticket history never bloats future Opus turns.
4. **Implement (`04-codex-report.md`):** PM/BA runs `run_codex_coder.py` asynchronously (`BypassSandbox: true`, `WaitMsBeforeAsync: 500`).
5. **Independent QA (`05-qa-report.md`):** PM/BA runs `run_codex_qa.py` asynchronously (`BypassSandbox: true`, `WaitMsBeforeAsync: 500`):
   - Exit `0` (`PASS` / `PASS_LOCAL_PENDING_CI`) → proceed to Step 6.
   - Exit `1` (`FAIL`) → run `run_codex_coder.py --resume` reading `05-qa-report.md`, then re-run `run_codex_qa.py`.
   - Exit `2` (`BLOCKED`) or `3` (`QA_MUTATION_VIOLATION`) → inspect logs in `docs/handoffs/<TICKET>/logs/`; revert any accidental QA mutation before resuming.
6. **PM/BA Final Code Review Gate (Mandatory Before Commit):**
   Inspect `git -C <worktree> diff` and verify ALL 5 checks:
   - **Clean & Concise:** small single-purpose functions, shallow nesting, early returns, clear docstrings/why-comments.
   - **Zero Duplication (DRY):** repeated logic extracted into shared helpers or parameterized loops; existing crate helpers reused.
   - **Exact Scope:** no unrelated file edits, no cross-ticket changes, no leftover debug/temp files.
   - **Cross-Platform Safety:** Windows (ConPTY / named pipes / path separators) vs Linux assumptions addressed or explicitly flagged for CI.
   - **Tests & Docs:** unit/integration tests and in-repo docs updated; if workspace-root `docs/qa/` needs updates, run `run_codex_coder.py --mode docs --docs-targets ...`.
   If anything fails this review, write concrete feedback to `docs/handoffs/<TICKET>/05b-pm-review.md` and run `run_codex_coder.py --resume --feedback-file ...`, then re-run QA on the updated code.
7. **Commit, Push, PR & CI (Autonomous on Existing Branch):**
   - `git -C <worktree> add ...` and `git -C <worktree> commit -m "..."`
   - Run verification checks against that exact committed SHA; if SHA changes later, re-verify affected criteria.
   - `git -C <worktree> push -u origin <branch>` and `gh pr create` linking the Notion ticket, local check results, and any pending Windows/GUI items.
   - Update Notion ticket status to `In Review` with PR link, SHA, and evidence comment.
8. **User Acceptance & Merge Gate (STOP & Ask User):**
   - Wait for required GitHub Actions Linux + Windows CI checks.
   - Present a **user-perspective acceptance summary** (never ask the user to read raw source code):
     1. What the feature does and **how to try/use it** as an operator/user.
     2. **Observed behavior & test/CI results** (local Linux + Windows/Linux CI links + any pending manual check).
     3. **Questions or trade-offs** needing user sign-off.
   - Only after explicit user approval: run `gh pr merge`, verify post-merge CI on `main`, and update Notion status to `Done` (only when 100% of agreed ACs + post-merge CI pass).

## 3. Swarm Launch & Brief Templates

Antigravity does **not** mount MCP servers, workspace rules, or `SessionStart` snapshots into Swarm workers. Always include repo rules and `agy-fast` CLI instructions inside every brief.

```text
1. swarm{action:"title", title:"AFM Delivery · <Sprint/Scope>"}
2. swarm{action:"models"}   # check claude-opus-5-5-high quota before adding planners
3. swarm{action:"add", name:"monitor",
         brief:"You are this swarm's stall monitor. Load the swarm_monitor skill and follow it. Post only to break a stall."}
4. swarm{action:"add", name:"researcher", model:"gemini-4-hydrogen-high", workspace:"inherit",
         brief:"You are the Researcher (read-only on product code). Follow <workspace-root>/vibe-codemux/AGENTS.md. Use parallel ranged read_file (<=200 lines) or fast CLI: node \"<agy-fast-plugin>/dist/mcp-server.mjs\" --cli search --path <worktree> --text \"...\". Wait for @coordinator ticket assignments. Write findings ONLY to docs/handoffs/<TICKET>/02-research.md using <workspace-root>/.agents/skills/afm-delivery-team/references/handoff-templates.md, focusing on existing helpers to reuse (DRY), platform risks, and current diff state, then post #<seq> summary to @coordinator."}
```

Per-ticket planner spawn (max 1–2 concurrent):

```text
swarm{action:"add", name:"planner-afm-26", model:"claude-opus-5-5-high", workspace:"inherit",
      brief:"You are Planner & Test Designer for AFM-26. Read docs/handoffs/AFM-26/01-brief.md, docs/handoffs/AFM-26/02-research.md, and .agents/skills/afm-delivery-team/references/handoff-templates.md. Follow vibe-codemux/AGENTS.md Sprint Commitment Gate. Write ONLY docs/handoffs/AFM-26/03-plan-and-tests.md with: (1) DRY architecture & exact owned files, (2) ordered steps, (3) numbered test matrix TC-26-01..N mapped 1-1 to Notion ACs, (4) exact verification commands. Do NOT edit product code or run repetitive build logs. Use parallel ranged read_file (<=200 lines) or fast CLI: node \"<agy-fast-plugin>/dist/mcp-server.mjs\" --cli search/outline. Post completion summary to @coordinator."}
```

**Opus → Neon Hot-Swap Rule:** If a `planner-<ticket>` fails on quota or receives a `[quota]` warning, run:
`swarm{action:"model", name:"planner-<ticket>", model:"gemini-4-neon-high"}`
(preserving full conversation history) and inform the user why the switch occurred. Never `kill` and re-`add` on quota exhaustion.

## 4. Codex CLI Runner Commands

Runners live in `.agents/skills/afm-delivery-team/scripts/` (or `<workspace-root>/team-scripts/` when orchestrating sibling worktrees) and support `--workspace <workspace-root>` or `AFM_WORKSPACE_ROOT`. Run real Codex invocations with `BypassSandbox: true` and `WaitMsBeforeAsync: 500` so parallel worktrees run concurrently in the background:

```sh
# 1. Coder (fresh round in worktree)
python3 .agents/skills/afm-delivery-team/scripts/run_codex_coder.py \
  --ticket AFM-26 --mode code \
  --worktree "<workspace-root>/vibe-codemux-afm-26"

# 2. Independent QA (read-only ephemeral audit + Rust checks)
python3 .agents/skills/afm-delivery-team/scripts/run_codex_qa.py \
  --ticket AFM-26 \
  --worktree "<workspace-root>/vibe-codemux-afm-26" \
  --rust-checks

# Optional lighter QA model for small 1-2 SP tickets: add --model gpt-6.2-astra
# Optional custom QA script: add --check-cwd workspace --check-cmd "python3 {workspace}/docs/qa/script.py {worktree}/target/debug/bin"

# 3. Coder --resume (fixes QA or PM review defects)
python3 .agents/skills/afm-delivery-team/scripts/run_codex_coder.py \
  --ticket AFM-26 --mode code --resume \
  --worktree "<workspace-root>/vibe-codemux-afm-26" \
  --feedback-file "docs/handoffs/AFM-26/05-qa-report.md"

# 4. Workspace docs update (outside vibe-codemux repo, e.g. docs/qa/)
python3 .agents/skills/afm-delivery-team/scripts/run_codex_coder.py \
  --ticket AFM-26 --mode docs \
  --docs-targets "docs/qa/sprint-05-test-cases.md"
```

## 5. Notion Sync Rules

- Use `notion-api-skills/notion-api/scripts/notion.py` with `BypassSandbox: true`.
- Load `~/.config/notion/env` silently in the subshell (`set -a && . ~/.config/notion/env && set +a`). **NEVER** print, log, or embed `NOTION_TOKEN`.
- Consult `notion-api-skills/notion-api-databases/SKILL.md` and `notion-api-skills/notion-api-pages/SKILL.md` before patching row properties or appending comments.

## 6. Example Sprint Takeover Procedure (e.g., Sprint 05)

When taking over `AFM-26`–`AFM-31`:
1. **Preserve all existing local edits** in `vibe-codemux-afm-26`..`30`; do NOT create any branch or worktree for `AFM-31` without explicit user approval.
2. Dispatch `researcher` to audit the existing local diffs in `vibe-codemux-afm-26`..`30` against `docs/sprint-05-plan.md` and Notion ACs, recording each worktree's findings into `docs/handoffs/AFM-<ID>/02-research.md`.
3. Run `planner-<id>` along the P0 dependency chain first (`AFM-26` → `AFM-27` → `AFM-29` → `AFM-30`, then `AFM-28` and `AFM-31` feasibility spike) to produce `03-plan-and-tests.md`.
4. Execute Codex Coder / QA + PM Final Code Review per ticket, respecting PR merge order (`AFM-26` before `AFM-27`; `AFM-28` & `AFM-29` after `AFM-27`; `AFM-30` after `AFM-29`).
