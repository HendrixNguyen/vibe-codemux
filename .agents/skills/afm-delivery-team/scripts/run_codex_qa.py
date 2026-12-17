#!/usr/bin/env python3
"""Run deterministic checks and independent ephemeral Codex QA on a ticket worktree."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from codex_common import (  # noqa: E402
    RunnerError,
    WORKSPACE_ROOT,
    ensure_git_worktree,
    is_ignored_artifact_path,
    read_optional_file,
    read_required_file,
    resolve_codex_bin,
    run_git,
    stream_codex_command,
    truncate_text,
    utc_iso,
    utc_stamp,
)

DEFAULT_QA_MODEL = "gpt-6.3-astra"
DEFAULT_QA_EFFORT = "high"
DEFAULT_BASE_REF = "origin/main"
DEFAULT_TIMEOUT_SEC = 1800
MAX_HANDOFF_CHARS = 64000
MAX_DIFF_CHARS = 32000

EXIT_PASS = 0
EXIT_FAIL = 1
EXIT_BLOCKED = 2
EXIT_MUTATION_VIOLATION = 3

_VERDICT_RE = re.compile(
    r"^VERDICT:\s*[`*_]*\s*(PASS_LOCAL_PENDING_CI|PASS|FAIL|BLOCKED)\b",
    re.IGNORECASE,
)


def _hash_untracked_entry(path: Path) -> str:
    if path.is_symlink():
        return hashlib.sha256(f"symlink:{os.readlink(path)}".encode("utf-8")).hexdigest()
    if path.is_file():
        return hashlib.sha256(path.read_bytes()).hexdigest()
    if path.is_dir():
        return "<dir>"
    return "<missing>"


def snapshot_worktree_fingerprint(worktree: Path) -> dict[str, object]:
    """Capture an integrity fingerprint of tracked and untracked non-artifact files."""
    head = str(run_git(worktree, ["rev-parse", "HEAD"])).strip()
    raw_status = run_git(worktree, ["status", "--porcelain=v1", "-uall", "-z"], binary=True)
    assert isinstance(raw_status, bytes)

    tokens = raw_status.split(b"\x00")
    porcelain: list[str] = []
    untracked_hashes: dict[str, str] = {}
    idx = 0
    while idx < len(tokens):
        token = tokens[idx]
        if not token:
            idx += 1
            continue
        entry = token.decode("utf-8", errors="surrogateescape")
        xy = entry[:2]
        rel_path = entry[3:]
        if xy and xy[0] in ("R", "C") and idx + 1 < len(tokens):
            orig_path = tokens[idx + 1].decode("utf-8", errors="surrogateescape")
            idx += 2
            if is_ignored_artifact_path(rel_path) and is_ignored_artifact_path(orig_path):
                continue
            porcelain.append(f"{xy} {orig_path} -> {rel_path}")
        else:
            idx += 1
            if is_ignored_artifact_path(rel_path):
                continue
            porcelain.append(f"{xy} {rel_path}")
            if xy == "??":
                untracked_hashes[rel_path] = _hash_untracked_entry(worktree / rel_path)

    diff_bytes = run_git(
        worktree,
        ["diff", "HEAD", "--", ".", ":(exclude)target", ":(exclude)node_modules"],
        binary=True,
    )
    assert isinstance(diff_bytes, bytes)
    diff_sha256 = hashlib.sha256(diff_bytes).hexdigest()

    return {
        "head": head,
        "porcelain": porcelain,
        "diff_sha256": diff_sha256,
        "untracked_hashes": dict(sorted(untracked_hashes.items())),
    }


def _execute_check(
    name: str,
    cmd: list[str] | str,
    cwd: Path,
    *,
    shell: bool,
) -> tuple[dict[str, object], str]:
    start = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            shell=shell,
            text=True,
            capture_output=True,
            check=False,
        )
        elapsed = round(time.monotonic() - start, 2)
        status = "PASS" if proc.returncode == 0 else "FAIL"
        record: dict[str, object] = {
            "name": name,
            "status": status,
            "exit_code": proc.returncode,
            "duration_sec": elapsed,
            "note": "",
        }
        output = f"=== {name} (status={status}, exit={proc.returncode}, {elapsed}s) ===\n"
        if proc.stdout:
            output += proc.stdout + ("\n" if not proc.stdout.endswith("\n") else "")
        if proc.stderr:
            output += "--- stderr ---\n" + proc.stderr + ("\n" if not proc.stderr.endswith("\n") else "")
        return record, output
    except OSError as exc:
        elapsed = round(time.monotonic() - start, 2)
        record = {
            "name": name,
            "status": "FAIL",
            "exit_code": 127,
            "duration_sec": elapsed,
            "note": str(exc),
        }
        return record, f"=== {name} (status=FAIL, error={exc}) ===\n"


def _has_cargo_subcommand(subcmd: str, cwd: Path) -> bool:
    if shutil.which("cargo") is None:
        return False
    proc = subprocess.run(
        ["cargo", subcmd, "--version"],
        cwd=str(cwd),
        text=True,
        capture_output=True,
        check=False,
    )
    return proc.returncode == 0


def run_deterministic_checks(
    worktree: Path,
    workspace: Path,
    rust_checks: bool,
    check_cmds: list[str],
    check_cwd: str,
    log_path: Path,
) -> list[dict[str, object]]:
    """Run Rust and custom verification checks, logging output and never aborting early."""
    checks: list[dict[str, object]] = []
    log_sections: list[str] = []

    if rust_checks:
        optional_tools = [
            ("cargo fmt", "fmt", ["cargo", "fmt", "--all", "--check"]),
            (
                "cargo clippy",
                "clippy",
                ["cargo", "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"],
            ),
        ]
        for label, subcmd, full_cmd in optional_tools:
            if not _has_cargo_subcommand(subcmd, worktree):
                checks.append(
                    {
                        "name": label,
                        "status": "SKIPPED_TOOL_MISSING",
                        "exit_code": None,
                        "duration_sec": 0.0,
                        "note": "VERIFY_IN_CI",
                    }
                )
                log_sections.append(f"=== {label} (SKIPPED_TOOL_MISSING: VERIFY_IN_CI) ===\n")
            else:
                rec, out = _execute_check(label, full_cmd, worktree, shell=False)
                checks.append(rec)
                log_sections.append(out)

        for label, cmd in (
            ("cargo build", ["cargo", "build", "--workspace", "--locked", "--offline"]),
            (
                "cargo test",
                ["cargo", "test", "--workspace", "--locked", "--offline", "--lib", "--bins", "--tests"],
            ),
        ):
            rec, out = _execute_check(label, cmd, worktree, shell=False)
            checks.append(rec)
            log_sections.append(out)

    target_cwd = worktree if check_cwd == "worktree" else workspace
    for raw_cmd in check_cmds:
        expanded = raw_cmd.replace("{worktree}", str(worktree)).replace("{workspace}", str(workspace))
        rec, out = _execute_check(expanded, expanded, target_cwd, shell=True)
        checks.append(rec)
        log_sections.append(out)

    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.write_text("\n".join(log_sections), encoding="utf-8")
    return checks


def build_qa_argv(
    codex_bin: str,
    model: str,
    effort: str,
    worktree: Path,
    report_path: Path,
    allow_exec: bool,
) -> list[str]:
    """Build exact argv for ephemeral independent Codex QA invocation."""
    sandbox_flags = ["--approve-for-me"] if allow_exec else ["-s", "read-only"]
    return [
        codex_bin,
        "exec",
        "--ephemeral",
        "-m",
        model,
        "-c",
        f'model_reasoning_effort="{effort}"',
        "-C",
        str(worktree),
        *sandbox_flags,
        "--json",
        "-o",
        str(report_path),
        "-",
    ]


def parse_verdict(report_text: str) -> str | None:
    """Extract verdict token from the first 15 non-empty lines of Codex QA output."""
    non_empty = [line.strip() for line in report_text.splitlines() if line.strip()][:15]
    for line in non_empty:
        cleaned = line.lstrip("#*>- \t`")
        match = _VERDICT_RE.match(cleaned)
        if match:
            return match.group(1).upper()
    return None


def compute_final_verdict(
    parsed_verdict: str | None,
    checks: list[dict[str, object]],
    mutated: bool,
    codex_exit_code: int,
) -> tuple[str, int, str | None]:
    """Compute authoritative `(final_verdict, exit_code, override_reason)` tuple."""
    if mutated:
        return "FAIL", EXIT_MUTATION_VIOLATION, "QA_MUTATION_VIOLATION: worktree files changed during QA"
    if any(item.get("status") == "FAIL" for item in checks):
        return "FAIL", EXIT_FAIL, "DETERMINISTIC_CHECK_FAILED"
    if codex_exit_code != 0 and parsed_verdict is None:
        return "BLOCKED", EXIT_BLOCKED, f"CODEX_QA_EXIT_{codex_exit_code}"
    if parsed_verdict in ("PASS", "PASS_LOCAL_PENDING_CI"):
        return parsed_verdict, EXIT_PASS, None
    if parsed_verdict == "FAIL":
        return "FAIL", EXIT_FAIL, None
    if parsed_verdict == "BLOCKED":
        return "BLOCKED", EXIT_BLOCKED, None
    return "BLOCKED", EXIT_BLOCKED, "MISSING_OR_INVALID_VERDICT"


def _format_checks_markdown(checks: list[dict[str, object]]) -> str:
    if not checks:
        return "_No automated check commands were configured for this run._"
    lines = [
        "| Check | Status | Exit | Duration (s) | Note |",
        "|---|---|---:|---:|---|",
    ]
    for item in checks:
        exit_str = "-" if item["exit_code"] is None else str(item["exit_code"])
        note = str(item.get("note") or "")
        lines.append(
            f"| `{item['name']}` | **{item['status']}** | {exit_str} | {item['duration_sec']} | {note} |"
        )
    return "\n".join(lines)


def _collect_git_diff_context(worktree: Path, base_ref: str) -> str:
    parts: list[str] = []
    has_base = (
        subprocess.run(
            ["git", "rev-parse", "--verify", "--quiet", base_ref],
            cwd=str(worktree),
            capture_output=True,
            check=False,
        ).returncode
        == 0
    )
    if has_base:
        try:
            stat_txt = str(run_git(worktree, ["diff", "--stat", f"{base_ref}...HEAD"])).strip()
            raw_diff = run_git(worktree, ["diff", f"{base_ref}...HEAD"], binary=True)
            assert isinstance(raw_diff, bytes)
            diff_txt = raw_diff.decode("utf-8", errors="replace")
            parts.append(
                f"#### Committed Diff vs `{base_ref}` (`{base_ref}...HEAD`)\n"
                f"```text\n{stat_txt or '(no committed diff)'}\n```\n"
                f"{truncate_text(diff_txt, MAX_DIFF_CHARS, f'diff {base_ref}...HEAD')}"
            )
        except RunnerError as exc:
            parts.append(f"#### Committed Diff vs `{base_ref}`\n_Unavailable: {exc}_")
    else:
        parts.append(f"#### Committed Diff vs `{base_ref}`\n_`{base_ref}` ref not present in repository; falling back to `HEAD` uncommitted diff._")

    uncommitted_stat = str(run_git(worktree, ["diff", "--stat", "HEAD"])).strip()
    uncommitted_raw = run_git(worktree, ["diff", "HEAD"], binary=True)
    assert isinstance(uncommitted_raw, bytes)
    uncommitted_diff = uncommitted_raw.decode("utf-8", errors="replace")
    status_short = str(run_git(worktree, ["status", "--short"])).strip()
    parts.append(
        "#### Uncommitted Worktree State (`HEAD`)\n"
        f"```text\n{status_short or '(clean)'}\n```\n"
        f"```text\n{uncommitted_stat or '(no uncommitted tracked diff)'}\n```\n"
        f"{truncate_text(uncommitted_diff, MAX_DIFF_CHARS, 'uncommitted diff')}"
    )
    return "\n\n".join(parts)


def build_qa_prompt(
    ticket: str,
    worktree: Path,
    handoff_dir: Path,
    base_ref: str,
    checks: list[dict[str, object]],
    allow_exec: bool,
    phase_note: str | None = None,
) -> str:
    """Assemble stdin prompt for independent Codex QA & code-quality audit."""
    brief = truncate_text(
        read_required_file(handoff_dir / "01-brief.md", "brief"),
        MAX_HANDOFF_CHARS,
        "01-brief.md",
    )
    plan_tests = truncate_text(
        read_required_file(handoff_dir / "03-plan-and-tests.md", "plan and tests"),
        MAX_HANDOFF_CHARS,
        "03-plan-and-tests.md",
    )
    coder_report = read_optional_file(handoff_dir / "04-codex-report.md") or "_(no 04-codex-report.md found)_"
    coder_report = truncate_text(coder_report, MAX_HANDOFF_CHARS, "04-codex-report.md")
    checks_md = _format_checks_markdown(checks)
    diff_context = _collect_git_diff_context(worktree, base_ref)

    exec_rule = (
        "You are running with --allow-exec, but you MUST NOT create, modify, or delete ANY file inside this worktree "
        "(use /tmp for any disposable repro script)."
        if allow_exec
        else "You are running in read-only mode; do NOT attempt to edit files in this worktree."
    )

    sections = [
        f"You are Independent QA & Code Quality Gate for ticket {ticket}.",
        f"Rules:\n"
        f"- {exec_rule}\n"
        f"- Start your response with EXACTLY one line:\n"
        f"  VERDICT: PASS | PASS_LOCAL_PENDING_CI | FAIL | BLOCKED\n"
        f"  (Use PASS_LOCAL_PENDING_CI when local Linux checks pass but Windows CI / manual GUI still pending.)\n"
        f"- Audit EVERY numbered test case (`TC-...`) in 03-plan-and-tests.md against observed evidence.\n"
        f"- Audit Code Quality & DRY: reject duplicated logic, overly long/nested functions, dead code, "
        f"scope creep outside {ticket}, or Linux/Windows assumptions lacking cross-platform handling.\n"
        f"- List concrete defects with file paths and line numbers whenever FAIL.",
    ]
    cleaned_phase = (phase_note or "").strip()
    if cleaned_phase:
        sections.append(f"### Phase Scope Constraint\n{cleaned_phase}")
    sections.extend(
        [
            f"### Deterministic Pre-Check Results\n{checks_md}",
            f"### 01-brief.md\n{brief}",
            f"### 03-plan-and-tests.md\n{plan_tests}",
            f"### 04-codex-report.md\n{coder_report}",
            f"### Git Diff & Worktree Context\n{diff_context}",
            "Output sections required after the `VERDICT:` line:\n"
            "## Test Case Matrix\n## Code Quality & DRY Audit\n## Defects (for Coder --resume)\n## Pending Platform / CI Evidence",
        ]
    )
    return "\n\n".join(sections)


def _format_final_qa_report(
    *,
    ticket: str,
    final_verdict: str,
    exit_code: int,
    override_reason: str | None,
    mutated: bool,
    worktree: Path,
    head_sha: str,
    base_ref: str,
    model: str,
    effort: str,
    allow_exec: bool,
    checks: list[dict[str, object]],
    checks_log: Path,
    codex_log: Path,
    narrative: str,
) -> str:
    mode_label = "allow-exec" if allow_exec else "read-only"
    mutation_label = f"VIOLATION ({override_reason})" if mutated else "CLEAN"
    banner = (
        f"VERDICT: {final_verdict}\n"
        + (f"# QA_MUTATION_VIOLATION: {override_reason}\n" if mutated else "")
    )
    metadata = "\n".join(
        [
            banner.rstrip("\n"),
            "",
            "<!-- QA_METADATA_HEADER -->",
            f"- **Ticket:** {ticket}",
            f"- **Final Verdict:** `{final_verdict}` (exit `{exit_code}`)",
            f"- **Override Reason:** {override_reason or 'None'}",
            f"- **Worktree:** `{worktree}`",
            f"- **HEAD SHA:** `{head_sha}`",
            f"- **Base Ref:** `{base_ref}`",
            f"- **OS:** `{platform.platform()}`",
            f"- **Model / Effort:** `{model}` (`{effort}`)",
            f"- **Mode:** `{mode_label}` (`--ephemeral`)",
            f"- **Timestamp (UTC):** `{utc_iso()}`",
            f"- **Mutation Check:** `{mutation_label}`",
            f"- **Checks Log:** `{checks_log}`",
            f"- **Codex Log:** `{codex_log}`",
            "",
            "### Deterministic Checks",
            _format_checks_markdown(checks),
            "",
            "---",
            "",
            "## Codex QA Narrative",
            "",
            narrative.strip() or "_(Codex QA produced no narrative output)_",
            "",
        ]
    )
    return metadata


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Run independent Codex QA & quality gate for an AFM ticket.")
    parser.add_argument("--ticket", required=True, help="Ticket ID, e.g. AFM-26")
    parser.add_argument("--worktree", required=True, help="Path to target Git worktree")
    parser.add_argument("--workspace", default=str(WORKSPACE_ROOT), help="Workspace root directory")
    parser.add_argument("--handoff-dir", help="Handoff directory (default: <workspace>/docs/handoffs/<ticket>)")
    parser.add_argument("--base-ref", default=DEFAULT_BASE_REF, help="Base Git ref for diff review")
    parser.add_argument("--model", default=DEFAULT_QA_MODEL)
    parser.add_argument("--effort", default=DEFAULT_QA_EFFORT)
    parser.add_argument("--rust-checks", action="store_true", help="Run workspace Rust fmt/clippy/build/test checks")
    parser.add_argument("--check-cmd", action="append", default=[], help="Custom deterministic check command (supports {worktree} and {workspace})")
    parser.add_argument("--check-cwd", choices=("worktree", "workspace"), default="worktree")
    parser.add_argument("--allow-exec", action="store_true", help="Allow Codex QA to execute repro scripts (enforces worktree mutation guard)")
    parser.add_argument("--phase-note", help="Optional phase scope constraint injected into QA prompt")
    parser.add_argument("--codex-bin", help="Explicit path to codex CLI binary")
    parser.add_argument("--timeout-sec", type=int, default=DEFAULT_TIMEOUT_SEC)
    parser.add_argument("--dry-run", action="store_true", help="Validate inputs and print planned argv without running checks/Codex")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    try:
        args = parse_args(argv)
        workspace = Path(args.workspace).resolve()
        worktree = Path(args.worktree).resolve()
        handoff_dir = (
            Path(args.handoff_dir).resolve()
            if args.handoff_dir
            else (workspace / "docs" / "handoffs" / args.ticket).resolve()
        )
        wt_info = ensure_git_worktree(worktree)
        report_path = handoff_dir / "05-qa-report.md"
        codex_bin = resolve_codex_bin(args.codex_bin, require_exists=not args.dry_run)
        cmd_argv = build_qa_argv(
            codex_bin=codex_bin,
            model=args.model,
            effort=args.effort,
            worktree=worktree,
            report_path=report_path,
            allow_exec=args.allow_exec,
        )

        if args.dry_run:
            prompt = build_qa_prompt(
                ticket=args.ticket,
                worktree=worktree,
                handoff_dir=handoff_dir,
                base_ref=args.base_ref,
                checks=[],
                allow_exec=args.allow_exec,
                phase_note=args.phase_note,
            )
            print(
                json.dumps(
                    {
                        "dry_run": True,
                        "ticket": args.ticket,
                        "worktree": str(worktree),
                        "head": wt_info["head"],
                        "argv": cmd_argv,
                        "cwd": str(worktree),
                        "prompt_chars": len(prompt),
                        "report_path": str(report_path),
                    },
                    ensure_ascii=False,
                    indent=2,
                )
            )
            return 0

        handoff_dir.mkdir(parents=True, exist_ok=True)
        stamp = utc_stamp()
        checks_log = handoff_dir / "logs" / f"qa-checks-{stamp}.log"
        codex_log = handoff_dir / "logs" / f"qa-codex-{stamp}.jsonl"

        fp_before = snapshot_worktree_fingerprint(worktree)
        checks = run_deterministic_checks(
            worktree=worktree,
            workspace=workspace,
            rust_checks=args.rust_checks,
            check_cmds=args.check_cmd,
            check_cwd=args.check_cwd,
            log_path=checks_log,
        )
        prompt = build_qa_prompt(
            ticket=args.ticket,
            worktree=worktree,
            handoff_dir=handoff_dir,
            base_ref=args.base_ref,
            checks=checks,
            allow_exec=args.allow_exec,
            phase_note=args.phase_note,
        )
        codex_exit, _ = stream_codex_command(
            cmd_argv, worktree, prompt, codex_log, timeout_sec=args.timeout_sec
        )
        fp_after = snapshot_worktree_fingerprint(worktree)
        mutated = fp_before != fp_after

        raw_narrative = read_optional_file(report_path) or ""
        parsed = parse_verdict(raw_narrative)
        final_verdict, exit_code, override_reason = compute_final_verdict(
            parsed_verdict=parsed,
            checks=checks,
            mutated=mutated,
            codex_exit_code=codex_exit,
        )

        final_report = _format_final_qa_report(
            ticket=args.ticket,
            final_verdict=final_verdict,
            exit_code=exit_code,
            override_reason=override_reason,
            mutated=mutated,
            worktree=worktree,
            head_sha=wt_info["head"],
            base_ref=args.base_ref,
            model=args.model,
            effort=args.effort,
            allow_exec=args.allow_exec,
            checks=checks,
            checks_log=checks_log,
            codex_log=codex_log,
            narrative=raw_narrative,
        )
        report_path.write_text(final_report, encoding="utf-8")

        print(
            json.dumps(
                {
                    "ticket": args.ticket,
                    "final_verdict": final_verdict,
                    "exit_code": exit_code,
                    "override_reason": override_reason,
                    "mutated": mutated,
                    "head_sha": wt_info["head"],
                    "checks_summary": [
                        {"name": c["name"], "status": c["status"]} for c in checks
                    ],
                    "report_path": str(report_path),
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        return exit_code
    except RunnerError as exc:
        print(f"run_codex_qa error: {exc}", file=sys.stderr)
        return EXIT_BLOCKED


if __name__ == "__main__":
    sys.exit(main())
