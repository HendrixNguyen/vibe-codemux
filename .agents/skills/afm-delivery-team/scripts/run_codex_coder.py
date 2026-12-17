#!/usr/bin/env python3
"""Run Codex CLI (gpt-6.2-sol) for ticket code implementation or workspace docs."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from codex_common import (  # noqa: E402
    RunnerError,
    WORKSPACE_ROOT,
    ensure_git_worktree,
    read_optional_file,
    read_required_file,
    resolve_codex_bin,
    stream_codex_command,
    truncate_text,
    utc_iso,
    utc_stamp,
)

DEFAULT_CODER_MODEL = "gpt-6.2-sol"
DEFAULT_CODER_EFFORT = "high"
DEFAULT_TIMEOUT_SEC = 1800
MAX_HANDOFF_CHARS = 64000


def validate_docs_targets(workspace: Path, raw_targets: list[str]) -> list[str]:
    """Validate and normalize --docs-targets to stay inside workspace and outside vibe-codemux*."""
    if not raw_targets:
        raise RunnerError("At least one --docs-targets path is required when --mode is 'docs'.")
    ws_resolved = workspace.resolve()
    normalized: list[str] = []
    for raw in raw_targets:
        cleaned = raw.strip()
        if not cleaned:
            raise RunnerError("Empty --docs-targets path is not allowed.")
        path_obj = Path(cleaned)
        candidate = path_obj.resolve() if path_obj.is_absolute() else (ws_resolved / path_obj).resolve()
        try:
            rel = candidate.relative_to(ws_resolved)
        except ValueError as exc:
            raise RunnerError(f"Docs target escapes workspace root: {raw}") from exc
        if not rel.parts:
            raise RunnerError(f"Docs target must reference a file or subdir inside workspace: {raw}")
        if rel.parts[0].startswith("vibe-codemux"):
            raise RunnerError(
                f"Docs target cannot modify product repository ({rel.parts[0]}): {raw}"
            )
        normalized.append(rel.as_posix())
    return normalized


def build_coder_argv(
    codex_bin: str,
    mode: str,
    model: str,
    effort: str,
    worktree: Path | None,
    workspace: Path,
    report_path: Path,
    resume_session_id: str | None,
) -> tuple[list[str], Path]:
    """Build exact Codex CLI argv and working directory for fresh or resumed Coder runs."""
    cwd = worktree if mode == "code" else workspace
    if cwd is None:
        raise RunnerError("Target working directory could not be resolved.")

    common_model = ["-m", model, "-c", f'model_reasoning_effort="{effort}"']
    docs_flags = ["--skip-git-repo-check"] if mode == "docs" else []

    if resume_session_id:
        argv = [
            codex_bin,
            "exec",
            "resume",
            *common_model,
            "-c",
            'sandbox_mode="workspace-write"',
            *docs_flags,
            "--json",
            "-o",
            str(report_path),
            resume_session_id,
            "-",
        ]
    else:
        argv = [
            codex_bin,
            "exec",
            *common_model,
            "-C",
            str(cwd),
            "--approve-for-me",
            *docs_flags,
            "--json",
            "-o",
            str(report_path),
            "-",
        ]
    return argv, cwd


def _load_existing_session(session_path: Path) -> dict[str, object] | None:
    raw = read_optional_file(session_path)
    if not raw:
        return None
    try:
        parsed = json.loads(raw)
        return parsed if isinstance(parsed, dict) else None
    except ValueError:
        return None


def _resolve_resume_context(
    resume_flag: str | None,
    session_path: Path,
) -> tuple[str | None, int]:
    """Return `(session_id, round_number)` for fresh or `--resume` runs."""
    existing = _load_existing_session(session_path)
    if resume_flag is None:
        return None, 1

    if resume_flag == "__AUTO__":
        if not existing:
            raise RunnerError(f"Cannot --resume: session metadata not found at {session_path}")
        sid = existing.get("session_id")
        if not isinstance(sid, str) or not sid.strip():
            raise RunnerError(f"Cannot --resume: valid 'session_id' missing in {session_path}")
        resolved_sid = sid.strip()
    else:
        if not resume_flag.strip():
            raise RunnerError("Explicit --resume session ID cannot be empty.")
        resolved_sid = resume_flag.strip()

    prev_round = existing.get("round") if existing else 1
    next_round = (prev_round + 1) if isinstance(prev_round, int) and prev_round >= 1 else 2
    return resolved_sid, next_round


def build_coder_prompt(
    ticket: str,
    mode: str,
    handoff_dir: Path,
    resume_round: int | None,
    feedback_file: Path | None,
    docs_targets: list[str],
    phase_note: str | None = None,
) -> str:
    """Assemble the stdin prompt for Codex Coder (`code` or `docs`, fresh or resumed)."""
    report_format = (
        "Write your final response using these exact Markdown headings:\n"
        "## Changed Files\n## Docs Updated\n## Verification Commands & Results\n"
        "## Working Tree Status\n## Remaining Risks\n"
        "Return this report in your final message ONLY — do NOT create a 04-codex-report.md "
        "file inside the repository worktree (the runner writes -o to docs/handoffs/<TICKET>/04-codex-report.md automatically).\n"
    )
    cleaned_phase = (phase_note or "").strip()

    if resume_round is not None:
        fb_path = feedback_file or (handoff_dir / "05-qa-report.md")
        feedback_text = truncate_text(
            read_required_file(fb_path, "QA/review feedback"),
            MAX_HANDOFF_CHARS,
            fb_path.name,
        )
        scope_note = (
            f"Only modify these workspace-relative paths: {', '.join(docs_targets)}."
            if mode == "docs"
            else "Stay strictly inside this worktree and ticket scope."
        )
        parts = [
            f"You are resuming work on ticket {ticket} (Round {resume_round}, mode={mode}).\n"
            f"Address every FAIL, code-quality, and DRY issue in the feedback below.\n"
            f"Guardrails: {scope_note} Keep code clean, concise, and free of duplication (DRY). "
            f"Do NOT run git commit, git push, create branches, or call Notion APIs.",
        ]
        if cleaned_phase:
            parts.append(f"### Phase Scope Constraint\n{cleaned_phase}")
        parts.extend([f"### Feedback ({fb_path.name})\n{feedback_text}", report_format])
        return "\n\n".join(parts)

    brief = truncate_text(
        read_required_file(handoff_dir / "01-brief.md", "brief"),
        MAX_HANDOFF_CHARS,
        "01-brief.md",
    )
    research = read_optional_file(handoff_dir / "02-research.md")

    if mode == "docs":
        plan_opt = read_optional_file(handoff_dir / "03-plan-and-tests.md")
        qa_opt = read_optional_file(handoff_dir / "05-qa-report.md")
        sections = [
            f"You are the Docs Actor for ticket {ticket} (mode=docs, workspace root).",
            f"Allowed target files ONLY: {', '.join(docs_targets)}",
            "Guardrails: Edit ONLY the allowed target files above. NEVER touch vibe-codemux/ "
            "or vibe-codemux-afm-*, never commit/push, and never access Notion tokens.",
        ]
        if cleaned_phase:
            sections.append(f"### Phase Scope Constraint\n{cleaned_phase}")
        sections.append(f"### 01-brief.md\n{brief}")
        if research:
            sections.append(f"### 02-research.md\n{truncate_text(research, MAX_HANDOFF_CHARS, '02-research.md')}")
        if plan_opt:
            sections.append(f"### 03-plan-and-tests.md\n{truncate_text(plan_opt, MAX_HANDOFF_CHARS, '03-plan-and-tests.md')}")
        if qa_opt:
            sections.append(f"### 05-qa-report.md\n{truncate_text(qa_opt, MAX_HANDOFF_CHARS, '05-qa-report.md')}")
        sections.append(report_format)
        return "\n\n".join(sections)

    plan = truncate_text(
        read_required_file(handoff_dir / "03-plan-and-tests.md", "plan and tests"),
        MAX_HANDOFF_CHARS,
        "03-plan-and-tests.md",
    )
    sections = [
        f"You are the Coder & Repo Docs implementer for ticket {ticket} (mode=code).",
        "Follow AGENTS.md and the implementation plan strictly:\n"
        "- Write clean, concise, well-factored, DRY code with zero duplicated logic.\n"
        "- Implement only what belongs to this ticket inside this worktree.\n"
        "- Update in-repo docs/tests required by the plan, then run relevant local checks.\n"
        "- Do NOT run git commit, git push, create branches/worktrees, or touch Notion.",
    ]
    if cleaned_phase:
        sections.append(f"### Phase Scope Constraint\n{cleaned_phase}")
    sections.append(f"### 01-brief.md\n{brief}")
    if research:
        sections.append(f"### 02-research.md\n{truncate_text(research, MAX_HANDOFF_CHARS, '02-research.md')}")
    sections.append(f"### 03-plan-and-tests.md\n{plan}")
    sections.append(report_format)
    return "\n\n".join(sections)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Invoke Codex CLI Coder/Docs runner for an AFM ticket.")
    parser.add_argument("--ticket", required=True, help="Ticket ID, e.g. AFM-26")
    parser.add_argument("--mode", choices=("code", "docs"), default="code")
    parser.add_argument("--worktree", help="Path to target Git worktree (required for --mode code)")
    parser.add_argument("--workspace", default=str(WORKSPACE_ROOT), help="Workspace root directory")
    parser.add_argument("--handoff-dir", help="Handoff directory (default: <workspace>/docs/handoffs/<ticket>)")
    parser.add_argument("--model", default=DEFAULT_CODER_MODEL)
    parser.add_argument("--effort", default=DEFAULT_CODER_EFFORT)
    parser.add_argument(
        "--resume",
        nargs="?",
        const="__AUTO__",
        default=None,
        help="Resume an existing Codex session (reads 04-codex-session.json when no ID passed)",
    )
    parser.add_argument("--feedback-file", help="Feedback file path for --resume (default: 05-qa-report.md)")
    parser.add_argument("--docs-targets", action="append", default=[], help="Allowed workspace-relative doc paths for --mode docs")
    parser.add_argument("--phase-note", help="Optional phase scope constraint injected into prompt")
    parser.add_argument("--codex-bin", help="Explicit path to codex CLI binary")
    parser.add_argument("--timeout-sec", type=int, default=DEFAULT_TIMEOUT_SEC)
    parser.add_argument("--dry-run", action="store_true", help="Validate inputs and print planned argv without running Codex")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    try:
        args = parse_args(argv)
        workspace = Path(args.workspace).resolve()
        handoff_dir = (
            Path(args.handoff_dir).resolve()
            if args.handoff_dir
            else (workspace / "docs" / "handoffs" / args.ticket).resolve()
        )
        report_path = handoff_dir / "04-codex-report.md"
        session_path = handoff_dir / "04-codex-session.json"
        feedback_path = Path(args.feedback_file).resolve() if args.feedback_file else None

        worktree: Path | None = None
        head_before: str | None = None
        if args.mode == "code":
            if not args.worktree:
                raise RunnerError("--worktree is required when --mode is 'code'.")
            worktree = Path(args.worktree).resolve()
            wt_before = ensure_git_worktree(worktree)
            head_before = wt_before["head"]
            docs_targets: list[str] = []
        else:
            docs_targets = validate_docs_targets(workspace, args.docs_targets)

        resume_sid, round_num = _resolve_resume_context(args.resume, session_path)
        codex_bin = resolve_codex_bin(args.codex_bin, require_exists=not args.dry_run)
        cmd_argv, cmd_cwd = build_coder_argv(
            codex_bin=codex_bin,
            mode=args.mode,
            model=args.model,
            effort=args.effort,
            worktree=worktree,
            workspace=workspace,
            report_path=report_path,
            resume_session_id=resume_sid,
        )
        prompt = build_coder_prompt(
            ticket=args.ticket,
            mode=args.mode,
            handoff_dir=handoff_dir,
            resume_round=round_num if resume_sid else None,
            feedback_file=feedback_path,
            docs_targets=docs_targets,
            phase_note=args.phase_note,
        )

        if args.dry_run:
            print(
                json.dumps(
                    {
                        "dry_run": True,
                        "ticket": args.ticket,
                        "mode": args.mode,
                        "round": round_num,
                        "argv": cmd_argv,
                        "cwd": str(cmd_cwd),
                        "prompt_chars": len(prompt),
                        "report_path": str(report_path),
                        "session_path": str(session_path),
                    },
                    ensure_ascii=False,
                    indent=2,
                )
            )
            return 0

        handoff_dir.mkdir(parents=True, exist_ok=True)
        log_path = handoff_dir / "logs" / f"coder-round-{round_num}-{utc_stamp()}.jsonl"
        exit_code, extracted_sid = stream_codex_command(
            cmd_argv, cmd_cwd, prompt, log_path, timeout_sec=args.timeout_sec
        )
        final_sid = extracted_sid or resume_sid

        head_after: str | None = None
        dirty_count = 0
        if args.mode == "code" and worktree is not None:
            wt_after = ensure_git_worktree(worktree)
            head_after = wt_after["head"]
            dirty_count = len([line for line in wt_after["status_short"].splitlines() if line.strip()])

        session_meta = {
            "ticket": args.ticket,
            "mode": args.mode,
            "round": round_num,
            "session_id": final_sid,
            "model": args.model,
            "effort": args.effort,
            "worktree": str(worktree) if worktree else None,
            "docs_targets": docs_targets,
            "head_before": head_before,
            "head_after": head_after,
            "dirty_files_after": dirty_count,
            "exit_code": exit_code,
            "report_path": str(report_path),
            "log_path": str(log_path),
            "timestamp_utc": utc_iso(),
        }
        session_path.write_text(
            json.dumps(session_meta, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        print(
            json.dumps(
                {
                    "ticket": args.ticket,
                    "mode": args.mode,
                    "round": round_num,
                    "session_id": final_sid,
                    "exit_code": exit_code,
                    "dirty_files_after": dirty_count,
                    "report_path": str(report_path),
                    "session_path": str(session_path),
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        return exit_code
    except RunnerError as exc:
        print(f"run_codex_coder error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
