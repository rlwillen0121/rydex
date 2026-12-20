# Headless sessions

With a [provider configured](../README.md#connect-a-model), try a read-only task. Use `--team single` to keep it with one agent and `--seconds` to set a deadline.

```sh
rydex exec --mode read-only --team single --seconds 90 --output-format json \
  'Find the entry point and explain how arguments are parsed.'
```

For edits, supply the check as a JSON array of arguments. The following example uses a Python project on macOS. Auto can approve changes without prompting. Review [how commands run](../SECURITY.md) before using it.

```sh
rydex exec --mode auto \
  --check '["python3","-m","unittest","-q"]' \
  'Fix the failing test and verify the change.'
rydex sessions list
rydex exec --continue 'Summarize the change.'
```

Use `--prompt-file -` to read the task from stdin. When `exec` receives both a positional task and piped input, it includes the pipe as delimited context. `--output-format json` emits the final attempt record, and `--output-format stream-json` emits live events. Use `tui --inline` for scrollback or `tui --ax-screen-reader` for a line-oriented interface.

Add `--portable-output` to `exec` or `resume --exec` to use portable JSON result and event envelopes. The native JSON output also records the execution outcome in `exec_outcome`.

## Handling results

Read the exit status before using the answer in a script. For example, an agent may stop for a decision even if it has already returned text. Inspect `rydex sessions list` and `rydex sessions show A1` for details, replacing `A1` with the attempt in your project.

| Exit | Meaning |
| ---: | --- |
| 0 | Completed, including completion without a plan |
| 1 | Failed, stalled, or encountered a general error |
| 2 | CLI argument error |
| 3 | Blocked, needs a decision, exceeded the budget, or left an incomplete plan, delegation, or merge |
| 4 | Provider rate limit |
| 5 | Authentication error |
| 6 | Workspace busy |
| 130 | Interrupted |

## Resume or inspect a session

```sh
rydex sessions list
rydex sessions pause A1
rydex resume A1 --now
rydex sessions attempts A1
rydex usage roles
```

Attempt numbers are scoped to a project. Continuations keep the session ID and save each attempt separately. `sessions stop` and `sessions pause` address a live Rydex process. Use `--wait-for-reset` to retry a provider rate limit with a `Retry-After` value within the deadline. For unattended sessions, `exec --help` lists policies for handling decisions.

If a session pauses for a question, `sessions show A1` includes its saved decision in JSON. Answer with `sessions decide A1 answer 'Use the test fixture'`, then continue with `resume A1 --now`. Use `usage --range week show --overview` to inspect recorded spend for a time window.

`sessions events A1 --format stream-json` replays saved lifecycle metadata. Use the returned `nextAfter` value with `--after` to read the next page. Replay has its own sequence numbers and omits prompts, tool arguments, and tool results.

During a registered project session, the lead can register an artifact it produced and associate the version with the current attempt. `outputs refresh` snapshots changed workspace files already tracked by the registry. Use `outputs list` and `outputs show` to inspect their versions.
