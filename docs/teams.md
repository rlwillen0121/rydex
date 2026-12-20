# Teams and worktrees

By default, one assistant starts the task and decides when to delegate. Use `--team single` with `tui` or `exec` to keep the whole task with one assistant.

## Built-in helpers

When the lead has no direct reports, it can start helpers in any folder. Each helper gets a fresh context and reports to the lead.

- `explore` reads and searches in place without editing, and returns findings with `path:line` citations.
- `review` takes an independent, read-only look at a change and returns findings with severity, or “No issues found.”
- `build` makes an independent change in its own Git worktree and runs the configured check. This helper is **off by default**. It needs a Git checkout with a commit and a session that permits edits. Enable it with `rydex settings set builtin_build_helpers true`. Review the worktree separately before merging. To disable it again, set the value to `false`.

Several helpers, including several of the same kind, can run in parallel up to the concurrency limit (3 by default). Helpers cannot delegate further or message each other. The lead waits for every helper and checks its cited evidence before finishing. A long report is truncated for the lead and the full answer stays in the helper's saved run.

## Swarm mode

Press F3 to open the effort list and press Tab to switch swarm mode on, then Enter to apply. F5 and `/swarm` toggle it directly. Starting with your next message, the lead is prompted to split independent work across helpers. The default swarm limits are 8 concurrent helpers and 48 starts per message. Type `/swarm 12` to cap starts at 12 per message. A purple `Swarm` label appears beside the permission mode, and the edges of the message field turn blue-to-purple, with a bright sweep while the assistant works. Swarm mode uses far more tokens than a solo session. Press F5 again or type `/swarm off` to return to solo-first work. In Read Only mode the lead can start explore and review helpers only. Swarm is unavailable with `--team single`. For headless runs, pass `--swarm` to `rydex exec`.

## Configured teams

When the lead has direct reports, Rydex uses those roles in place of the built-in helpers. Use `--team default` to enable delegation from the start.

The sidebar opens for a multi-step plan or delegated work. At 110 columns and wider it sits to the right of the conversation. Narrow terminals show a compact view above the transcript. Ctrl+B toggles it. F4 focuses it, ↑ and ↓ move between assignments and plan steps, and Enter opens the selected details. Browsing the roster or opening the sidebar keeps the current staffing decision.

![The Rydex task sidebar to the right of a conversation, listing three helpers and a four-step plan](../assets/team-sidebar.png)

Press Ctrl+T to browse the roster. Selecting a role shows its model, permissions, reporting manager, and most recent task or result.

![Rydex team panel showing the roster and selected role](../assets/team.png)

To use your own roles instead, configure a team for a registered project. Run `rydex init .` first if needed.

```sh
rydex team role add Reviewer --reports-to assistant --read-only
rydex team chart show
rydex exec --team default 'Ask Reviewer to inspect the tests and summarize the result.'
```

Use `rydex team activity A1` to see model assignments and branch reviews. Replace `A1` with the attempt from `rydex sessions list`. The estimated budget set with `--max-budget` is shared across the lead and its reports.

## Review a worker branch

Read-only reports share the checkout. A role with write access uses a managed Git worktree when the lead can edit files. Pass `--allow-unmerged` to `exec` to leave changes for manual review.

1. Find the full attempt ID in the `run.id` field of `rydex sessions show A1 --output-format json`.
2. Run `rydex worktrees preflight ATTEMPT_ID` with that ID. Check which branches can fast-forward into your checkout.
3. Substitute the branch from the report in `rydex worktrees diff BRANCH`. Review the patch and check the worker’s test results.
4. With a clean target checkout, run `rydex worktrees merge BRANCH` to fast-forward. If the worker left uncommitted files, `--snapshot` commits all changes in that worktree before merging. Inspect those files first.

## Tune the lead’s instructions

`exec --tune` can trial new lead instructions after repeated file-edit failures. Run the same task again with tuning enabled to settle or roll back the trial. `--tune=hybrid` can request guidance from the session's configured model. Sessions with a spend cap use local analysis. Use `team tune history` to see previous trials.
