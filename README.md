# Rust Agent Harness

A native terminal workspace and headless runner for coding agents. One binary handles streaming, tools, run history and project configuration. The default route is the local Qwen4 endpoint at `http://127.0.0.1:8296/v1`.

## Run it

```sh
cargo build --release --locked
harness="$PWD/target/release/rust-agent-harness"

cd /path/to/checkout
"$harness" init . --name my-project
"$harness" tui
```

Run the same engine headlessly, with editing and a specific test command:

```sh
"$harness" exec --allow-edits \
  --check '["python3","-m","unittest","-q"]' \
  'Fix the failing test and verify the change.'
"$harness" runs list
"$harness" exec --continue 'Summarize the change.'
```

Use `--prompt-file -` for stdin, `--output-format json` for a final run record, or `--output-format stream-json` for live events. Use `tui --inline` for scrollback or `tui --ax-screen-reader` for a line-oriented interface. In the fullscreen terminal, type `/help` to list commands.

Project state defaults to `~/.local/state/rust-agent-harness`. Use `--data-dir` or `HARNESS_DATA_DIR` for a separate state directory outside the checkout. The optional test command runs with the local user's access in the workspace. Named connections accept environment variable references. To store a credential, initialize `secrets init` and use `connections set-secret --stdin`. macOS uses Keychain by default. An owner-only key file is available through `secrets init --key-file`.

## Work with a team

```sh
"$harness" team role add Reviewer --reports-to assistant --read-only
"$harness" exec --team default 'Ask Reviewer to inspect the tests and summarize the result.'
```

Read-only reports share the checkout. A write-enabled role uses a managed Git worktree when the parent run permits edits. Inspect its branch with `worktrees diff` and integrate it with `worktrees merge`. Pass `--snapshot` to commit reviewed uncommitted changes in that managed worktree before the fast-forward. Use `--team single` to run one agent.

## Status

[Workflow coverage](PARITY.md) tracks implemented behavior and remaining work. [The pilot benchmark](benchmarks/PILOT.md) describes the frozen patch fixture and [the spec](SPEC.md) describes the wider evaluation.
