"""Run one frozen coding task and grade the patch outside the agent process."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import time


PROMPT = (
    "There is an edge-case bug in this repository's flatten_mapping implementation. "
    "Inspect the source, then fix it so an empty parent key is preserved as an empty "
    "path component. For example, {'': {'leaf': 4}} must produce {'.leaf': 4}. "
    "Preserve escaping rules, non-dict leaves, empty dictionaries, and input identity. "
    "Change only inventory/flatten.py and run the available verification command. "
    "Keep the final reply brief."
)

START = r'''def flatten_mapping(mapping):
    """Flatten dictionaries and escape periods and backslashes in path components."""
    output = {}

    def flatten(node, prefix=""):
        for key, value in node.items():
            encoded = key.replace("\\", "\\\\").replace(".", "\\.")
            path = prefix + "." + encoded if prefix else encoded
            if isinstance(value, dict) and value:
                flatten(value, path)
            else:
                output[path] = value

    flatten(mapping)
    return output
'''

VISIBLE_CHECK = '''import unittest

from inventory.flatten import flatten_mapping


class TestFlatten(unittest.TestCase):
    def test_regular_path(self):
        self.assertEqual(flatten_mapping({"team": {"role": 3}}), {"team.role": 3})

    def test_empty_parent(self):
        self.assertEqual(flatten_mapping({"": {"leaf": 4}}), {".leaf": 4})
'''

GRADER = r'''import sys
from pathlib import Path

scope = {}
exec(compile(Path(sys.argv[1]).read_text(), "inventory/flatten.py", "exec"), scope)
flatten = scope["flatten_mapping"]
value = {"": {"leaf": 4}, "leaf": 5, "q.r": {"x\\y": []}, "empty": {}}
assert flatten(value) == {".leaf": 4, "leaf": 5, "q\\.r.x\\\\y": [], "empty": {}}
assert flatten({"": {"": {"z": 1}}}) == {"..z": 1}
assert flatten({"items": []})["items"] is not None
assert value == {"": {"leaf": 4}, "leaf": 5, "q.r": {"x\\y": []}, "empty": {}}
assert flatten({}) == {}
'''


def digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--name", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--seconds", type=float, default=120)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command[:1] != ["--"] or len(args.command) < 2:
        parser.error("provide an agent command after --")

    artifact = args.output.resolve()
    artifact.mkdir(mode=0o700, parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory(prefix="harness-quick-patch-") as tmp:
        root = Path(tmp)
        source = root / "inventory" / "flatten.py"
        source.parent.mkdir()
        source.write_text(START)
        visible_check = root / "test_flatten.py"
        visible_check.write_text(VISIBLE_CHECK)

        started = time.monotonic()
        timed_out = False
        with (artifact / "stdout.jsonl").open("w") as out, (artifact / "stderr.log").open("w") as err:
            try:
                result = subprocess.run(
                    [*args.command[1:], PROMPT],
                    cwd=root,
                    stdout=out,
                    stderr=err,
                    timeout=args.seconds,
                    check=False,
                )
                exit_code = result.returncode
            except subprocess.TimeoutExpired:
                exit_code = None
                timed_out = True
        agent_seconds = time.monotonic() - started

        with (artifact / "grader.log").open("w") as log:
            graded = subprocess.run(
                ["python3", "-I", "-c", GRADER, str(source)],
                cwd=artifact,
                stdout=log,
                stderr=log,
                timeout=5,
                check=False,
            )
        seconds = time.monotonic() - started
        changed = source.read_text() != START
        scope_ok = visible_check.read_text() == VISIBLE_CHECK
        (artifact / "flatten.py").write_text(source.read_text())
        report = {
            "name": args.name,
            "task": "flatten-empty-parent-v1",
            "source_sha256": digest(START),
            "prompt_sha256": digest(PROMPT),
            "grader_sha256": digest(GRADER),
            "agent_exit": exit_code,
            "agent_seconds": round(agent_seconds, 3),
            "elapsed_seconds": round(seconds, 3),
            "passed": changed and scope_ok and graded.returncode == 0 and seconds <= args.seconds,
            "timed_out": timed_out,
        }
        (artifact / "result.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report))
        return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(run())
