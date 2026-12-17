#!/usr/bin/env python3
"""Shared helpers for AFM delivery team Codex CLI runners (Python stdlib only)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from datetime import datetime, timezone
from pathlib import Path

def _default_workspace_root() -> Path:
    env_root = os.environ.get("AFM_WORKSPACE_ROOT")
    if env_root:
        return Path(env_root).expanduser().resolve()
    here = Path(__file__).resolve().parent
    if (
        here.name == "scripts"
        and here.parent.parent.name == "skills"
        and here.parent.parent.parent.name == ".agents"
    ):
        return here.parent.parent.parent.parent
    return here.parent


WORKSPACE_ROOT: Path = _default_workspace_root()
DEFAULT_CODEX_BIN: str = str(Path.home() / ".local" / "bin" / "codex")
IGNORED_ARTIFACT_DIRS: frozenset[str] = frozenset({"target", "node_modules"})


class RunnerError(Exception):
    """Raised when runner preconditions or git/codex execution fail."""


def utc_stamp() -> str:
    """Return a compact UTC timestamp suitable for filenames."""
    return datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def utc_iso() -> str:
    """Return an ISO-8601 UTC timestamp string."""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def resolve_codex_bin(explicit: str | None, *, require_exists: bool = True) -> str:
    """Resolve the Codex CLI executable path."""
    candidate = explicit or shutil.which("codex") or DEFAULT_CODEX_BIN
    if require_exists:
        if not (os.path.isfile(candidate) and os.access(candidate, os.X_OK)):
            raise RunnerError(
                f"Codex CLI binary not found or not executable: {candidate}"
            )
    return candidate


def run_git(cwd: Path, args: list[str], *, binary: bool = False) -> str | bytes:
    """Execute a git command in `cwd` and return stdout, raising RunnerError on failure."""
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        text=not binary,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        err = (
            proc.stderr.decode("utf-8", errors="replace")
            if binary
            else proc.stderr
        ).strip()
        raise RunnerError(f"git {' '.join(args)} failed in {cwd}: {err}")
    return proc.stdout


def ensure_git_worktree(worktree: Path) -> dict[str, str]:
    """Validate `worktree` is a Git working tree (standalone or linked) and inspect HEAD."""
    if not worktree.is_dir():
        raise RunnerError(f"Worktree directory does not exist: {worktree}")
    inside = str(run_git(worktree, ["rev-parse", "--is-inside-work-tree"])).strip()
    if inside != "true":
        raise RunnerError(f"Path is not inside a Git worktree: {worktree}")
    head = str(run_git(worktree, ["rev-parse", "HEAD"])).strip()
    branch = str(run_git(worktree, ["rev-parse", "--abbrev-ref", "HEAD"])).strip()
    status_short = str(run_git(worktree, ["status", "--short"])).rstrip("\n")
    return {
        "head": head,
        "branch": branch,
        "status_short": status_short,
    }


def read_optional_file(path: Path) -> str | None:
    """Read UTF-8 text from `path` if it exists as a file, otherwise return None."""
    if not path.is_file():
        return None
    return path.read_text(encoding="utf-8", errors="replace")


def read_required_file(path: Path, label: str) -> str:
    """Read non-empty UTF-8 text from `path`, raising RunnerError if missing or blank."""
    if not path.is_file():
        raise RunnerError(f"Required {label} file not found: {path}")
    content = path.read_text(encoding="utf-8", errors="replace")
    if not content.strip():
        raise RunnerError(f"Required {label} file is empty: {path}")
    return content


def extract_session_id_from_jsonl(jsonl_text: str) -> str | None:
    """Extract the first non-empty Codex thread/session ID from JSONL output."""
    for raw_line in jsonl_text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        for key in ("thread_id", "session_id"):
            val = event.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
        for parent_key in ("thread", "session"):
            nested = event.get(parent_key)
            if isinstance(nested, dict):
                val = nested.get("id")
                if isinstance(val, str) and val.strip():
                    return val.strip()
    return None


def stream_codex_command(
    argv: list[str],
    cwd: Path,
    prompt: str,
    log_path: Path,
    timeout_sec: int = 1800,
) -> tuple[int, str | None]:
    """Run a Codex CLI command with stdin prompt, save stdout/stderr log, and extract session ID."""
    log_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        proc = subprocess.run(
            argv,
            cwd=str(cwd),
            input=prompt,
            text=True,
            capture_output=True,
            timeout=timeout_sec,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        out_part = exc.stdout or ""
        if isinstance(out_part, bytes):
            out_part = out_part.decode("utf-8", errors="replace")
        err_part = exc.stderr or ""
        if isinstance(err_part, bytes):
            err_part = err_part.decode("utf-8", errors="replace")
        log_body = out_part
        if err_part.strip():
            log_body += f"\n# --- STDERR ---\n{err_part}"
        log_path.write_text(log_body, encoding="utf-8")
        raise RunnerError(
            f"Codex command timed out after {timeout_sec}s (log: {log_path})"
        ) from exc

    log_body = proc.stdout or ""
    if proc.stderr and proc.stderr.strip():
        log_body += f"\n# --- STDERR ---\n{proc.stderr}"
    log_path.write_text(log_body, encoding="utf-8")
    return proc.returncode, extract_session_id_from_jsonl(proc.stdout or "")


def truncate_text(text: str, max_chars: int, label: str) -> str:
    """Truncate `text` to at most `max_chars` with an explicit notice."""
    if len(text) <= max_chars:
        return text
    kept = text[:max_chars]
    omitted = len(text) - max_chars
    return f"{kept}\n\n[... truncated {omitted} chars of {label} ...]\n"


def is_ignored_artifact_path(rel_path: str) -> bool:
    """Return True when `rel_path` sits inside a build/dependency artifact directory."""
    parts = [part for part in rel_path.replace("\\", "/").split("/") if part]
    return any(part in IGNORED_ARTIFACT_DIRS for part in parts)
