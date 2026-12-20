# Evaluating Rydex on coding tasks

The [pilot](benchmarks/PILOT.md) compared Rydex with stock Pi on one Python repair. The unit of comparison is an attempt from a fresh fixture through external grading. For product behavior and platform limits, see [workflow coverage](PARITY.md).

## Run the patch fixture

The [runner](benchmarks/quick_patch.py) creates a temporary workspace, writes the starting Python module and visible test, then appends a fixed prompt to the supplied command. Use an executable on PATH or an absolute path. Choose a new output directory for each attempt.

Run this example in an isolated macOS environment with Python 3, an installed Rydex binary and a [configured provider](README.md#connect-a-model). The grader executes the resulting Python code with the local account’s permissions. The temporary workspace and Python’s isolated mode do not sandbox that code.

```sh
python3 benchmarks/quick_patch.py --name rydex --output ../rydex-trial-01 --seconds 120 -- \
  rydex exec --quick --team single --mode auto --seconds 110 \
  --check '["python3","-m","unittest","-q"]' --output-format stream-json
```

Inspect `result.json` for the fixture, prompt and grader hashes, exit codes, timing and verdict. The runner counts a pass when the source changed, the visible test stayed intact, the grader succeeded and total time stayed within the deadline.

For a failed trial, check `timed_out` for the agent deadline and `grader_timed_out` for the separate five-second grader limit. A missing or unreadable candidate or visible test also fails the trial. The output directory contains `stdout.jsonl`, `stderr.log`, `grader.log` and a copy of `flatten.py` when available. Keep these artifacts private if they contain provider output or project data.

## Measure time to a passing patch

Freeze the starting tree, prompt, permissions, deadline, and trusted grader before testing. Time from launch through the grader. Compare runners using the same model, endpoint, effort, and budgets. Label unmatched product defaults as a separate comparison. Counterbalance run order and label observed cache state.

Report verified solves at fixed deadlines and total wall time, tokens, and spend per solve, including failed attempts. Report local GPU time with explicit assumptions for any estimated cost. Break out measured client request time, tool time, and grading time. Use server telemetry to attribute client request time to inference, queueing, or transport.

The first paired run is a smoke test. Claims about speed or quality require repeated runs on a frozen suite with short edits, navigation-heavy tasks, and harder repairs.
