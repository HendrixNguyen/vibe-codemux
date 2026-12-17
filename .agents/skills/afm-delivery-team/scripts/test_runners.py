#!/usr/bin/env python3
"""Offline unit tests for AFM delivery team Codex runners."""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))


FAKE_CODEX_SCRIPT = """#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

stdin_data = sys.stdin.read()
capture_path = os.environ.get("FAKE_CODEX_CAPTURE")
if capture_path:
    Path(capture_path).write_text(
        json.dumps(
            {
                "argv": sys.argv[1:],
                "cwd": os.getcwd(),
                "stdin": stdin_data,
            },
            ensure_ascii=False,
            indent=2,
        ),
        encoding="utf-8",
    )

args = sys.argv[1:]
if "-o" in args:
    out_idx = args.index("-o") + 1
    if out_idx < len(args):
        out_file = Path(args[out_idx])
        out_file.parent.mkdir(parents=True, exist_ok=True)
        report_text = os.environ.get("FAKE_CODEX_REPORT", "Mock Codex completed.")
        out_file.write_text(report_text, encoding="utf-8")

mutate_new = os.environ.get("FAKE_CODEX_MUTATE_NEW")
if mutate_new:
    p = Path(mutate_new)
    if not p.is_absolute():
        p = Path.cwd() / p
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text("unwanted mutation\\n", encoding="utf-8")

mutate_append = os.environ.get("FAKE_CODEX_MUTATE_APPEND")
if mutate_append:
    p = Path(mutate_append)
    if not p.is_absolute():
        p = Path.cwd() / p
    with p.open("a", encoding="utf-8") as fh:
        fh.write("appended mutation\\n")

touch_target = os.environ.get("FAKE_CODEX_TOUCH_TARGET")
if touch_target:
    p = Path(touch_target)
    if not p.is_absolute():
        p = Path.cwd() / p
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text("compiled artifact\\n", encoding="utf-8")

if os.environ.get("FAKE_CODEX_OMIT_THREAD_ID") != "1":
    tid = os.environ.get("FAKE_CODEX_THREAD_ID", "01900000-0000-7000-8000-000000000001")
    print(json.dumps({"type": "thread.started", "thread_id": tid}))
print(json.dumps({"type": "turn.completed", "status": "ok"}))
sys.exit(int(os.environ.get("FAKE_CODEX_EXIT", "0")))
"""


def _git(cwd: Path, args: list[str]) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
    return proc.stdout


class LinkedWorktreeFixture:
    """Disposable workspace with a real linked Git worktree and fake codex CLI."""

    def __init__(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="afm-runner-test-"))
        self.main_repo = self.root / "vibe-codemux"
        self.worktree = self.root / "vibe-codemux-afm-26"
        self.workspace = self.root / "workspace"
        self.handoff_dir = self.workspace / "docs" / "handoffs" / "AFM-26"
        self.capture_file = self.root / "capture.json"
        self.fake_codex = self.root / "fake_codex.py"

        self.main_repo.mkdir(parents=True, exist_ok=True)
        self.workspace.mkdir(parents=True, exist_ok=True)
        self.handoff_dir.mkdir(parents=True, exist_ok=True)

        _git(self.main_repo, ["init"])
        _git(self.main_repo, ["config", "user.email", "tester@example.com"])
        _git(self.main_repo, ["config", "user.name", "AFM Tester"])
        (self.main_repo / "README.md").write_text("initial\n", encoding="utf-8")
        (self.main_repo / "src_lib.rs").write_text("pub fn ok() -> bool { true }\n", encoding="utf-8")
        _git(self.main_repo, ["add", "."])
        _git(self.main_repo, ["commit", "-m", "chore: initial commit"])
        _git(self.main_repo, ["branch", "-M", "main"])
        _git(
            self.main_repo,
            ["worktree", "add", "-b", "afm-26/desktop-bootstrap", str(self.worktree), "main"],
        )

        self.fake_codex.write_text(FAKE_CODEX_SCRIPT, encoding="utf-8")
        self.fake_codex.chmod(self.fake_codex.stat().st_mode | stat.S_IXUSR)

    def write_handoff(self, name: str, content: str) -> Path:
        p = self.handoff_dir / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content, encoding="utf-8")
        return p

    def cleanup(self) -> None:
        shutil.rmtree(self.root, ignore_errors=True)


class CodexCommonTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fix = LinkedWorktreeFixture()

    def tearDown(self) -> None:
        self.fix.cleanup()

    def test_ensure_git_worktree_accepts_linked_worktree(self) -> None:
        import codex_common

        self.assertTrue((self.fix.worktree / ".git").is_file())
        info = codex_common.ensure_git_worktree(self.fix.worktree)
        self.assertEqual(len(info["head"]), 40)
        self.assertEqual(info["branch"], "afm-26/desktop-bootstrap")
        self.assertEqual(info["status_short"], "")

        with self.assertRaises(codex_common.RunnerError):
            codex_common.ensure_git_worktree(self.fix.workspace)

    def test_extract_session_id_from_jsonl_handles_variants_and_noise(self) -> None:
        import codex_common

        sample1 = "\n".join(
            [
                "not-json-noise",
                json.dumps({"type": "log", "msg": "hi"}),
                json.dumps({"type": "thread.started", "thread_id": "tid-123"}),
            ]
        )
        self.assertEqual(codex_common.extract_session_id_from_jsonl(sample1), "tid-123")

        sample2 = json.dumps({"type": "session", "session": {"id": "sess-456"}})
        self.assertEqual(codex_common.extract_session_id_from_jsonl(sample2), "sess-456")

        self.assertIsNone(codex_common.extract_session_id_from_jsonl("bad line\n{}"))

    def test_is_ignored_artifact_path(self) -> None:
        import codex_common

        self.assertTrue(codex_common.is_ignored_artifact_path("target/debug/app"))
        self.assertTrue(codex_common.is_ignored_artifact_path("crates/ui-app/node_modules/pkg/index.js"))
        self.assertFalse(codex_common.is_ignored_artifact_path("crates/ui-app/src/main.rs"))


class CodexCoderRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fix = LinkedWorktreeFixture()
        self.fix.write_handoff("01-brief.md", "# Brief AFM-26\nImplement desktop tokens.\n")
        self.fix.write_handoff("02-research.md", "# Research\nReuse existing crate config.\n")
        self.fix.write_handoff("03-plan-and-tests.md", "# Plan & Tests\n- TC-26-01: Window opens.\n")
        self._old_env = os.environ.copy()
        os.environ["FAKE_CODEX_CAPTURE"] = str(self.fix.capture_file)
        os.environ["FAKE_CODEX_REPORT"] = "# Coder Report\nAll tasks implemented.\n"
        os.environ["FAKE_CODEX_THREAD_ID"] = "sess-afm26-round1"

    def tearDown(self) -> None:
        os.environ.clear()
        os.environ.update(self._old_env)
        self.fix.cleanup()

    def test_coder_fresh_code_run_linked_worktree(self) -> None:
        import run_codex_coder

        rc = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--mode",
                "code",
                "--worktree",
                str(self.fix.worktree),
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--codex-bin",
                str(self.fix.fake_codex),
            ]
        )
        self.assertEqual(rc, 0)
        cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        argv = cap["argv"]
        self.assertEqual(argv[:2], ["exec", "-m"])
        self.assertIn("gpt-6.2-sol", argv)
        self.assertIn("-C", argv)
        self.assertEqual(argv[argv.index("-C") + 1], str(self.fix.worktree))
        self.assertNotIn("-s", argv)
        self.assertIn("--approve-for-me", argv)
        self.assertIn("--json", argv)
        self.assertIn("-o", argv)
        self.assertEqual(argv[-1], "-")
        self.assertIn("Implement desktop tokens.", cap["stdin"])
        self.assertIn("TC-26-01", cap["stdin"])

        session_meta = json.loads((self.fix.handoff_dir / "04-codex-session.json").read_text(encoding="utf-8"))
        self.assertEqual(session_meta["session_id"], "sess-afm26-round1")
        self.assertEqual(session_meta["round"], 1)
        self.assertEqual(len(session_meta["head_before"]), 40)
        self.assertEqual(session_meta["head_before"], session_meta["head_after"])
        self.assertTrue((self.fix.handoff_dir / "04-codex-report.md").is_file())

    def test_coder_resume_reads_saved_session_and_feedback(self) -> None:
        import run_codex_coder

        # Round 1
        self.assertEqual(
            run_codex_coder.main(
                [
                    "--ticket",
                    "AFM-26",
                    "--worktree",
                    str(self.fix.worktree),
                    "--workspace",
                    str(self.fix.workspace),
                    "--handoff-dir",
                    str(self.fix.handoff_dir),
                    "--codex-bin",
                    str(self.fix.fake_codex),
                ]
            ),
            0,
        )
        self.fix.write_handoff("05-qa-report.md", "VERDICT: FAIL\nFix duplicate helper in badges.rs.\n")
        os.environ["FAKE_CODEX_REPORT"] = "# Coder Report Round 2\nFixed badges.rs.\n"

        # Round 2 resume
        rc = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--worktree",
                str(self.fix.worktree),
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--resume",
                "--codex-bin",
                str(self.fix.fake_codex),
            ]
        )
        self.assertEqual(rc, 0)
        cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        argv = cap["argv"]
        self.assertEqual(argv[:2], ["exec", "resume"])
        self.assertNotIn("-C", argv)
        self.assertNotIn("-s", argv)
        self.assertNotIn("--approve-for-me", argv)
        self.assertIn('sandbox_mode="workspace-write"', argv)
        self.assertEqual(argv[-2:], ["sess-afm26-round1", "-"])
        self.assertEqual(Path(cap["cwd"]).resolve(), self.fix.worktree.resolve())
        self.assertIn("Fix duplicate helper in badges.rs.", cap["stdin"])

        session_meta = json.loads((self.fix.handoff_dir / "04-codex-session.json").read_text(encoding="utf-8"))
        self.assertEqual(session_meta["round"], 2)
        self.assertEqual(session_meta["session_id"], "sess-afm26-round1")

    def test_coder_resume_missing_session_fails_fast(self) -> None:
        import run_codex_coder

        self.fix.write_handoff("05-qa-report.md", "VERDICT: FAIL\nFix bug.\n")
        rc = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--worktree",
                str(self.fix.worktree),
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--resume",
                "--codex-bin",
                str(self.fix.fake_codex),
            ]
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(self.fix.capture_file.exists())

    def test_coder_docs_mode_validates_targets_and_uses_skip_git_repo_check(self) -> None:
        import run_codex_coder

        # Missing --docs-targets fails
        rc_empty = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--mode",
                "docs",
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--codex-bin",
                str(self.fix.fake_codex),
            ]
        )
        self.assertNotEqual(rc_empty, 0)

        # Escaping workspace or targeting vibe-codemux* fails
        for bad_target in ("../outside.md", "vibe-codemux/README.md", "vibe-codemux-afm-26/docs/a.md"):
            rc_bad = run_codex_coder.main(
                [
                    "--ticket",
                    "AFM-26",
                    "--mode",
                    "docs",
                    "--workspace",
                    str(self.fix.workspace),
                    "--handoff-dir",
                    str(self.fix.handoff_dir),
                    "--docs-targets",
                    bad_target,
                    "--codex-bin",
                    str(self.fix.fake_codex),
                ]
            )
            self.assertNotEqual(rc_bad, 0, f"Expected failure for {bad_target}")
        self.assertFalse(self.fix.capture_file.exists())

        # Valid docs target succeeds with --skip-git-repo-check
        rc_ok = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--mode",
                "docs",
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--docs-targets",
                "docs/qa/sprint-05-test-cases.md",
                "--codex-bin",
                str(self.fix.fake_codex),
            ]
        )
        self.assertEqual(rc_ok, 0)
        cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        self.assertIn("--skip-git-repo-check", cap["argv"])
        self.assertEqual(Path(cap["cwd"]).resolve(), self.fix.workspace.resolve())
        self.assertIn("docs/qa/sprint-05-test-cases.md", cap["stdin"])


class CodexQARunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.fix = LinkedWorktreeFixture()
        self.fix.write_handoff("01-brief.md", "# Brief AFM-26\nVerify desktop window.\n")
        self.fix.write_handoff("03-plan-and-tests.md", "# Tests\n- TC-26-01: Build succeeds.\n")
        self.fix.write_handoff("04-codex-report.md", "# Coder Report\nDone.\n")
        self._old_env = os.environ.copy()
        os.environ["FAKE_CODEX_CAPTURE"] = str(self.fix.capture_file)
        os.environ["FAKE_CODEX_REPORT"] = "VERDICT: PASS\n\n## TC Matrix\n- TC-26-01: Pass\n"

    def tearDown(self) -> None:
        os.environ.clear()
        os.environ.update(self._old_env)
        self.fix.cleanup()

    def _qa_base_args(self) -> list[str]:
        return [
            "--ticket",
            "AFM-26",
            "--worktree",
            str(self.fix.worktree),
            "--workspace",
            str(self.fix.workspace),
            "--handoff-dir",
            str(self.fix.handoff_dir),
            "--codex-bin",
            str(self.fix.fake_codex),
        ]

    def test_qa_default_readonly_pass_and_pending_ci(self) -> None:
        import run_codex_qa

        rc = run_codex_qa.main(
            self._qa_base_args()
            + [
                "--check-cmd",
                "python3 -c 'import sys, pathlib; assert pathlib.Path(\"{worktree}\").exists() and pathlib.Path(\"{workspace}\").exists()'",
            ]
        )
        self.assertEqual(rc, 0)
        cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        argv = cap["argv"]
        self.assertIn("--ephemeral", argv)
        self.assertIn("gpt-6.3-astra", argv)
        self.assertIn("-s", argv)
        self.assertEqual(argv[argv.index("-s") + 1], "read-only")

        report = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertIn("VERDICT: PASS", report)
        self.assertIn("Mutation Check:** `CLEAN`", report)
        self.assertIn("TC-26-01", cap["stdin"])

        os.environ["FAKE_CODEX_REPORT"] = "VERDICT: PASS_LOCAL_PENDING_CI\n\n## Pending\n- Windows CI\n"
        rc_pending = run_codex_qa.main(self._qa_base_args())
        self.assertEqual(rc_pending, 0)
        report2 = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertIn("VERDICT: PASS_LOCAL_PENDING_CI", report2)

    def test_qa_deterministic_check_failure_overrides_pass(self) -> None:
        import run_codex_qa

        os.environ["FAKE_CODEX_REPORT"] = "VERDICT: PASS\nLooks good to me.\n"
        rc = run_codex_qa.main(
            self._qa_base_args()
            + ["--check-cmd", "python3 -c 'import sys; sys.exit(1)'"]
        )
        self.assertEqual(rc, 1)
        report = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertTrue(report.startswith("VERDICT: FAIL"))
        self.assertIn("DETERMINISTIC_CHECK_FAILED", report)

    def test_qa_missing_or_blocked_verdict_returns_exit_2(self) -> None:
        import run_codex_qa

        os.environ["FAKE_CODEX_REPORT"] = "Everything looks ambiguous without a verdict line.\n"
        rc_missing = run_codex_qa.main(self._qa_base_args())
        self.assertEqual(rc_missing, 2)
        report_missing = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertTrue(report_missing.startswith("VERDICT: BLOCKED"))
        self.assertIn("MISSING_OR_INVALID_VERDICT", report_missing)

        os.environ["FAKE_CODEX_REPORT"] = "VERDICT: BLOCKED\nMissing hardware display.\n"
        rc_blocked = run_codex_qa.main(self._qa_base_args())
        self.assertEqual(rc_blocked, 2)

    def test_qa_mutation_guard_catches_new_untracked_and_modified_dirty_file(self) -> None:
        import run_codex_qa

        # Case A: new untracked file created during QA
        os.environ["FAKE_CODEX_MUTATE_NEW"] = "rogue_qa_edit.txt"
        rc_new = run_codex_qa.main(self._qa_base_args() + ["--allow-exec"])
        self.assertEqual(rc_new, 3)
        cap_exec = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        self.assertIn("--approve-for-me", cap_exec["argv"])
        self.assertNotIn("-s", cap_exec["argv"])
        report_new = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertIn("QA_MUTATION_VIOLATION", report_new)

        # Clean untracked file, then create an already-dirty tracked file BEFORE QA
        (self.fix.worktree / "rogue_qa_edit.txt").unlink()
        os.environ.pop("FAKE_CODEX_MUTATE_NEW", None)
        tracked_file = self.fix.worktree / "src_lib.rs"
        with tracked_file.open("a", encoding="utf-8") as fh:
            fh.write("// pre-existing coder edit\n")

        # Case B: QA appends another line to the ALREADY dirty tracked file
        os.environ["FAKE_CODEX_MUTATE_APPEND"] = "src_lib.rs"
        rc_dirty = run_codex_qa.main(self._qa_base_args() + ["--allow-exec"])
        self.assertEqual(rc_dirty, 3)
        report_dirty = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertIn("QA_MUTATION_VIOLATION", report_dirty)

    def test_qa_ignores_target_directory_writes(self) -> None:
        import run_codex_qa

        os.environ["FAKE_CODEX_TOUCH_TARGET"] = "target/debug/build_output.bin"
        rc = run_codex_qa.main(self._qa_base_args() + ["--allow-exec"])
        self.assertEqual(rc, 0)
        report = (self.fix.handoff_dir / "05-qa-report.md").read_text(encoding="utf-8")
        self.assertIn("Mutation Check:** `CLEAN`", report)

    def test_phase_note_is_injected_into_coder_and_qa_prompts(self) -> None:
        import run_codex_coder
        import run_codex_qa

        coder_note = "PHASE A ONLY: core-protocol and daemon."
        rc_coder = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--mode",
                "code",
                "--worktree",
                str(self.fix.worktree),
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--codex-bin",
                str(self.fix.fake_codex),
                "--phase-note",
                coder_note,
            ]
        )
        self.assertEqual(rc_coder, 0)
        coder_cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        self.assertIn("### Phase Scope Constraint\n" + coder_note, coder_cap["stdin"])

        fb = self.fix.write_handoff("05-qa-report.md", "VERDICT: FAIL\nFix X\n")
        rc_resume = run_codex_coder.main(
            [
                "--ticket",
                "AFM-26",
                "--mode",
                "code",
                "--worktree",
                str(self.fix.worktree),
                "--workspace",
                str(self.fix.workspace),
                "--handoff-dir",
                str(self.fix.handoff_dir),
                "--codex-bin",
                str(self.fix.fake_codex),
                "--resume",
                "--feedback-file",
                str(fb),
                "--phase-note",
                coder_note,
            ]
        )
        self.assertEqual(rc_resume, 0)
        resume_cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        self.assertIn("### Phase Scope Constraint\n" + coder_note, resume_cap["stdin"])

        qa_note = "AUDIT PHASE A ONLY (TC-28-01..03)."
        os.environ["FAKE_CODEX_REPORT"] = "VERDICT: PASS_LOCAL_PENDING_CI\n\n## Pending\n- Phase B\n"
        rc_qa = run_codex_qa.main(self._qa_base_args() + ["--phase-note", qa_note])
        self.assertEqual(rc_qa, 0)
        qa_cap = json.loads(self.fix.capture_file.read_text(encoding="utf-8"))
        self.assertIn("### Phase Scope Constraint\n" + qa_note, qa_cap["stdin"])


if __name__ == "__main__":
    unittest.main()
