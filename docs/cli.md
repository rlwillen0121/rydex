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

Use `--prompt-file -` to read the task from stdin. When `exec` receives both a positional task and piped input, it includes the pipe as delimited context. `--output-format json` emits the final attempt record, and `--output-format stream-json` emits live events. Keep the combined prompt and piped context within 1 MiB.

Add `--portable-output` to `exec` or `resume --exec` to use portable JSON result and event envelopes. For native JSON, read `runId`, `outcome`, `exitCode`, and `answer`. With portable JSON, the reply is in `result`.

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

A session has a stable ID. Each continuation adds an attempt. Use the latest attempt when resuming. Replace `A1` below with the attempt shown by `rydex sessions list` for the current project.

```sh
rydex sessions list
rydex sessions show A1 --output-format json
rydex sessions attempts A1
```

- **Reopen in the terminal.** Run `rydex resume A1`. For a headless follow-up, run `rydex resume A1 --exec --prompt 'Summarize the change.'`.
- **Pause a live run.** In another terminal in the same project, run `rydex sessions pause A1`. Wait for the status to change to paused before using `rydex resume A1 --now`. Use `rydex sessions stop A1` to stop a live run.
- **Answer a pending question.** Inspect `run.decision` in the JSON above. For a question, run `rydex sessions decide A1 answer 'Use the test fixture'` and then `rydex resume A1 --now`.
- **Handle rate limits.** Use `--wait-for-reset` to retry within the deadline when the provider sends `Retry-After`. See `rydex exec --help` for unattended decision policies.

## Replay and usage

```sh
rydex sessions events A1 --format stream-json
rydex usage roles
rydex usage --range week show --overview
```

Replay omits prompts, tool arguments, and raw results. Each page ends with a result record. If `nextAfter` is less than `lastSeq`, pass the returned `nextAfter` value to `--after` for the next page. The cursor is exclusive and applies only to replay of that attempt. Each page holds up to 256 events. A trace read limit of 1 MiB or skipped rows can also set `truncated`, even when no more pages are available.

For registered projects, `rydex outputs list` shows tracked artifacts. Use `rydex outputs refresh` to capture new versions of tracked files that changed in the workspace.
