import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from benchmarks import quick_patch


class QuickPatchFailureTests(unittest.TestCase):
    def run_trial(self, output, agent_run, grader_run=None):
        argv = [
            "quick_patch.py",
            "--name",
            "regression",
            "--output",
            str(output),
            "--seconds",
            "10",
            "--",
            "fake-agent",
        ]
        if grader_run is None:
            grader_run = lambda command, **kwargs: subprocess.CompletedProcess(command, 0)
        calls = [agent_run, grader_run]
        with patch.object(sys, "argv", argv), patch.object(
            quick_patch.subprocess,
            "run",
            side_effect=lambda *args, **kwargs: calls.pop(0)(*args, **kwargs),
        ), contextlib.redirect_stdout(io.StringIO()):
            return quick_patch.run()

    def test_missing_candidate_writes_failed_result_and_diagnostic(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "trial"

            def remove_candidate(command, *, cwd, **kwargs):
                (Path(cwd) / "inventory" / "flatten.py").unlink()
                return subprocess.CompletedProcess(command, 0)

            self.assertEqual(self.run_trial(output, remove_candidate), 1)
            report = json.loads((output / "result.json").read_text())
            self.assertFalse(report["passed"])
            self.assertTrue(report["candidate_missing"])
            self.assertFalse(report["grader_timed_out"])
            self.assertIn("candidate source file is missing", (output / "grader.log").read_text())
            self.assertFalse((output / "flatten.py").exists())

    def test_grader_timeout_writes_failed_result_and_diagnostic(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "trial"

            def write_candidate(command, *, cwd, **kwargs):
                candidate = Path(cwd) / "inventory" / "flatten.py"
                candidate.write_text(quick_patch.START + "\n# candidate change\n")
                return subprocess.CompletedProcess(command, 0)

            def timeout_grader(command, **kwargs):
                raise subprocess.TimeoutExpired(command, timeout=5)

            self.assertEqual(self.run_trial(output, write_candidate, timeout_grader), 1)
            report = json.loads((output / "result.json").read_text())
            self.assertFalse(report["passed"])
            self.assertFalse(report["candidate_missing"])
            self.assertTrue(report["grader_timed_out"])
            self.assertIsNone(report["grader_exit"])
            self.assertIn("grader timed out after 5 seconds", (output / "grader.log").read_text())
            self.assertTrue((output / "flatten.py").exists())

    def test_invalid_candidate_bytes_are_retained_as_failed_trial(self):
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "trial"

            def write_invalid_candidate(command, *, cwd, **kwargs):
                (Path(cwd) / "inventory" / "flatten.py").write_bytes(b"\xff")
                return subprocess.CompletedProcess(command, 0)

            self.assertEqual(self.run_trial(output, write_invalid_candidate), 1)
            report = json.loads((output / "result.json").read_text())
            self.assertFalse(report["passed"])
            self.assertFalse(report["candidate_missing"])
            self.assertIn("UnicodeDecodeError", report["candidate_error"])
            self.assertEqual((output / "flatten.py").read_bytes(), b"\xff")
            self.assertIn("UnicodeDecodeError", (output / "grader.log").read_text())

    def test_missing_or_invalid_visible_check_is_a_failed_trial(self):
        with tempfile.TemporaryDirectory() as temp:
            for case, write_check in (
                ("missing", lambda path: path.unlink()),
                ("invalid", lambda path: path.write_bytes(b"\xff")),
            ):
                with self.subTest(case=case):
                    output = Path(temp) / case

                    def alter_check(command, *, cwd, **kwargs):
                        write_check(Path(cwd) / "test_flatten.py")
                        return subprocess.CompletedProcess(command, 0)

                    self.assertEqual(self.run_trial(output, alter_check), 1)
                    report = json.loads((output / "result.json").read_text())
                    self.assertFalse(report["passed"])
                    self.assertIsNotNone(report["scope_error"])


if __name__ == "__main__":
    unittest.main()
