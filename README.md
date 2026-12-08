# Toolrest

A native terminal workspace and headless runner for coding agents. One binary handles streaming, tools, session history, and project configuration. The default route is the local Qwen4 endpoint at `http://127.0.0.1:8296/v1`.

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
"$harness" sessions list
"$harness" exec --continue 'Summarize the change.'
```

Use `--prompt-file -` to read the task from stdin. When `exec` receives both a positional task and piped input, it includes the pipe as delimited context. `--output-format json` emits the final attempt record, and `--output-format stream-json` emits live events. Use `tui --inline` for scrollback or `tui --ax-screen-reader` for a line-oriented interface.

In the fullscreen terminal, type `/` to see commands, use ↑ and ↓ to browse, and press Tab to complete the highlighted command. Ctrl+O opens saved sessions in the current workspace. Type to filter, then press Enter to open the selected conversation. Toolrest keeps a separate draft for each session while the terminal is open.

Use `/team` or Ctrl+T to inspect roles and recent worker activity, Ctrl+L for recent tool activity, and F1 for keyboard help. Esc closes a panel. In the composer, Alt+Enter or Ctrl+J inserts a new line. Multiline paste stays in the draft until you press Enter. While work is active, Esc stops it. When approval is pending, Ctrl+Y allows it once and Ctrl+N denies it.

Add `--portable-output` to `exec` or `resume --exec` to use portable JSON result and event envelopes. The native JSON output also records the execution outcome in `exec_outcome`.

Project state defaults to `~/.local/state/rust-agent-harness`. Use `--data-dir` or `HARNESS_DATA_DIR` for a separate state directory outside the checkout. The optional test command runs with the local user's access in the workspace. Named connections accept environment variable references. To store a credential, initialize `secrets init` and use `connections set-secret --stdin`. macOS uses Keychain by default. An owner-only key file is available through `secrets init --key-file`.

## Configure a provider

The harness sends HTTP requests directly for OpenAI-compatible Chat Completions, OpenAI Responses, and Anthropic Messages. `connections presets` lists the first-party defaults.

```sh
"$harness" connections connect openai --preset openai \
  --model "$OPENAI_MODEL" --key-env OPENAI_API_KEY
"$harness" connections test openai
"$harness" projects set --connection openai
```

`connections login` and `connections status` use the installed official Codex or Claude Code CLI for subscription account management. Direct API requests use the credential configured for the harness connection. HTTP MCP servers can authorize independently through `mcp auth`; stored credentials stay scoped to the selected registry and server URL.

## Resume or inspect a session

```sh
"$harness" sessions list
"$harness" sessions pause A1
"$harness" resume A1 --now
"$harness" sessions attempts A1
"$harness" usage roles
```

Attempt numbers are scoped to a project. Continuations keep the session ID and save each attempt separately. `sessions stop` and `sessions pause` address a live local harness process. Use `--wait-for-reset` to retry a provider rate limit with a `Retry-After` value within the deadline. For unattended sessions, `exec --help` lists policies for handling decisions.

If a session pauses for a question, `sessions show A1` includes its saved decision in JSON. Answer with `sessions decide A1 answer 'Use the test fixture'`, then continue with `resume A1 --now`. Use `usage --range week show --overview` to inspect recorded spend for a time window.

`sessions events A1 --format stream-json` replays saved lifecycle metadata. Use the returned `nextAfter` value with `--after` to read the next page. Replay has its own sequence numbers and omits prompts, tool arguments, and tool results.

During a registered project session, the lead can register an artifact it produced and associate the version with the current attempt. `outputs refresh` snapshots changed workspace files already tracked by the registry. Use `outputs list` and `outputs show` to inspect their versions.

## Work with a team

```sh
"$harness" team role add Reviewer --reports-to assistant --read-only
"$harness" exec --team default 'Ask Reviewer to inspect the tests and summarize the result.'
```

Read-only reports share the checkout. A write-enabled role uses a managed Git worktree when the lead can edit files. Inspect branch readiness with `worktrees preflight` and the patch with `worktrees diff`. Pass `--snapshot` to `worktrees merge` to commit reviewed uncommitted changes before the fast-forward. `exec --allow-unmerged` lets a session finish with changes awaiting manual review. The estimated budget set with `--max-budget` is shared across the lead and its reports. Use `--team single` to run one agent.

`team chart` shows the reporting structure. `team activity` lists model assignments and branch reviews for an attempt.

`exec --tune` can trial new lead instructions after repeated file-edit failures. Run the same task again with tuning enabled to settle or roll back the trial. `--tune=hybrid` can request guidance from the session's configured model. Sessions with a spend cap use local analysis. Use `team tune history` to see previous trials.

## Status

[Workflow coverage](PARITY.md) tracks implemented behavior and remaining work. [The pilot benchmark](benchmarks/PILOT.md) describes the frozen patch fixture and [the spec](SPEC.md) describes the wider evaluation.
