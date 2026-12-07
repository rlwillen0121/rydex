# Rust Agent Harness

A native Rust coding runner for one task in a local workspace. It streams an OpenAI-compatible model response, executes typed tools, and writes a private trace.

## Run

```sh
cargo build --release --locked

target/release/rust-agent-harness \
  --workspace /path/to/disposable-checkout \
  --base-url http://127.0.0.1:8296/v1 \
  --model qwen4-35b-a3b \
  --allow-edits \
  --check '["python3","-m","unittest","-q"]' \
  --trace /tmp/harness-task.jsonl \
  'Inspect the failing test, fix the bug, and run the check.'
```

The trace path must be new and outside the workspace. Omit `--allow-edits` for read-only tools. The optional check runs the exact argument vector with access to the local user's files. Use it on repositories you trust. For authenticated endpoints supply `HARNESS_API_KEY` through the environment.

## Benchmark

`benchmarks/quick_patch.py` gives any CLI the same small coding task in a fresh directory. It reports elapsed time through grading and saves the edited source, log, and input hashes.

The [first comparison](benchmarks/PILOT.md) used stock Pi and this runner on the direct Qwen4 route. [The spec](SPEC.md) describes the broader performance evaluation.
