# AFM-41 · Lead Agent Capability Matrix & System Prompt Injection

- **Ticket:** `AFM-41` (`42678aa5-3597-8118-b758-fd7a7bb9bf17`)
- **Scope:** `crates/daemon` only (`0` new Cargo crates, `0` protocol changes, `crates/ui-app/src/ipc.rs:218` untouched, 100% disjoint from `AFM-40` in `crates/fleet-ctl`).

## 1. Generated `.fleet/LEAD_CONTEXT.md` Contract

- **Module:** `crates/daemon/src/lead_context.rs`
- **Deterministic Ordering:** Built-in and overridden harness profiles are collected into a `BTreeMap<String, HarnessCapability>`, guaranteeing byte-for-byte identical Markdown output across repeated invocations.
- **Sanitization & Zero Secret Leakage:** Command binaries are reduced to sanitized basenames (splitting on both `/` and `\`), stripping control characters and escaping Markdown table delimiters (`|`). No personal host paths, API keys, tokens, or unrelated environment variables are emitted.
- **Capability Matrix & Rules:** Emits `Harness ID`, `Command`, `Status` (`installed` | `missing`), `Auth` (`ready` | `not-signed-in` | `not-installed` | `unknown`), `Headless` (`yes` | `no`), `Cost Tier` (`low` | `medium` | `high`), and `Strengths`, followed by explicit strength-first + cost-tier tie-breaker routing rules (`codex` vs `gemini-cli` vs `claude-code` vs `opencode` / `kilo-code`), `$FLEET_TICKET_ID` auto-parent guidance, all 8 `fleet-ctl` CLI commands, and all 7 `fleet-ctl mcp-stdio` tools.

## 2. Git-Cleanliness Architecture

- **`<commondir>/info/exclude` (`ensure_git_exclude`):** Resolves `repo.commondir()` (so linked Git worktrees use `<primary>/.git/info/exclude`), serializes updates with a process-wide mutex, preserves existing user comments/rules, CRLF/LF endings, and missing trailing newlines verbatim, and replaces atomically via `NamedTempFile::persist`. The shared exclude entry is never removed on `Drop`.
- **`LeadContextGuard`:** Installs `.fleet/LEAD_CONTEXT.md` **only after** `ensure_git_exclude` succeeds. Rejects symlinks, Windows reparse points, git-tracked `.fleet/LEAD_CONTEXT.md`, and unmanaged user-authored files lacking `MANAGED_HEADER`. On `Drop`, removes `.fleet/LEAD_CONTEXT.md` (if unchanged or still managed) and removes `.fleet/` only if `LeadContextGuard` created it and it is empty.
- **Verified Clean Across All 4 Subsystems:** `git status` (`git2` statuses excluding ignored), `diff_watcher::Registration::scan`, `worktree_cleanup::inspect_ticket_removal` / `remove_ticket` (clean delete without `--force`), and `ticket_merge::is_clean_workdir`.

## 3. Lead vs Child Lifecycle & Injection

- **Distinction:** `parent_id.is_none()` is Lead; `parent_id.is_some()` is Child, applied consistently on both initial launch (`TicketSession::provision_and_start_with_harnesses`) and resume (`TicketSession::resume_in_worktree`), reusing `project.info.harnesses` from `Dispatcher::admit` and `Dispatcher::resume_ticket`.
- **3-Layer Delivery:**
  1. `.fleet/LEAD_CONTEXT.md` materialized in Lead worktrees only.
  2. `FLEET_LEAD_CONTEXT_PATH=.fleet/LEAD_CONTEXT.md` and `FLEET_LEAD_SYSTEM_PROMPT` set on Lead sessions and explicitly `env_remove`d on Child sessions.
  3. `--append-system-prompt` appended for `claude-code` Lead sessions when `template_args` before `--` does not already specify a `--system-prompt*` or `--append-system-prompt*` flag.
- **Child Completion Notifications:** When a child ticket (`parent_id.is_some()`) finishes in `ReadyToMerge` or `Failed`, the daemon automatically pushes a structured `[fleet-notice]` summary into the live parent Lead Agent's PTY (buffering FIFO while the parent is in `NeedsYou`; see `afm-49-parent-lead-notification.md`).
- **Unmodified Invariants:** `CreateSessionParams`, `interactive_args`, `{prompt}`, `FLEET_CREATE_PROMPT`, and `spec.md` remain untouched.

## 4. Verification & AC-1 Evidence

- **Automated Offline CI (`TC-41-01` .. `TC-41-13`):** Deterministically verifies Markdown generation, zero host-path/secret leakage, `<commondir>/info/exclude` linked-worktree preservation, symlink/reparse/tracked/unmanaged refusals, `Drop` cleanup, Lead vs Child env/flag isolation on launch & resume, Git cleanliness across all 4 subsystems, and AC-1 offline + mock-worker Codex vs Gemini selection.
- **Manual Live LLM Smoke Test Recipe (optional, not run in CI):**
  1. Ensure `codex` and `agy` (`gemini-cli`) are installed on `PATH` and signed in.
  2. Start `fleet-daemon` on a sample repo and create a Lead ticket (`parent_id: None`).
  3. Confirm `.fleet/LEAD_CONTEXT.md` exists in the Lead worktree and `git status` is empty.
  4. Prompt the Lead Agent: *"Using `.fleet/LEAD_CONTEXT.md`, which harness should you spawn for (a) an isolated unit-test bugfix, and (b) a large-context frontend UI audit? Do not edit files; just state the exact `fleet-ctl spawn --harness ...` commands."*
  5. Expected output: `--harness codex` for (a) and `--harness gemini-cli` for (b).
