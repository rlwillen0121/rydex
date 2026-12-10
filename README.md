# <img src="assets/rydex.svg" width="36" height="36" alt=""> Rydex

Rydex is Ryanware’s terminal workspace for coding agents. Start a conversation in a checkout, follow the tools your agent uses, and review its changes in the terminal. The interactive terminal and headless CLI use the same Rust binary. Rydex talks directly to model providers over HTTP.

![Two neon-pink trails draw RYDEX and its letters fly into the corner badge](assets/startup.gif)

## Try Rydex

From the repository root, build and open the current checkout.

```sh
cargo run --locked --release -- tui
```

To use the command in other projects, install it from this checkout and open a session in the folder you want to work on.

```sh
cargo install --path . --locked
cd /path/to/your/project
rydex
```

Rydex fills the terminal pane and resizes with it. On a fresh launch, two pink trails draw the RYDEX wordmark. The letters break into dots and fly into the corner R. Type at any point to start your draft, or enter `/intro` in an idle terminal to replay it. Set `RYDEX_REDUCED_MOTION=1` for a static logo and activity indicator. If your shell sets `NO_COLOR`, launch with `env -u NO_COLOR rydex` to see the color theme. Press F1 to check the version of the running TUI.

Rydex uses local Qwen4 at `http://127.0.0.1:8296/v1` by default. If you use a different model server, follow the provider setup below. Register a folder with `rydex init .` for project settings and a saved team.

| In the terminal | Action |
| --- | --- |
| `/` | Browse commands |
| `Shift+Tab` | Switch permission mode: Read Only, Ask, Auto, Yolo |
| `F2` or `/model` | Choose a model for the next message |
| `F3` or `/effort` | Change reasoning effort for the next message |
| `F5` or `/swarm` | Turn swarm mode on or off |
| `Ctrl+T` | Inspect the agent team |
| `Ctrl+B` or `/sidebar` | Show or hide the team and task sidebar |
| `F4` | Focus the sidebar or return to the composer |
| `Ctrl+O` | Find and reopen a session |
| `Ctrl+L` | Inspect tool activity |
| `/diff` | Review file edits made in the session |
| `/intro` | Replay the opening |
| `F1` | Show keyboard help |
| `Esc` | Close a panel or stop active work |
| `/quit` | Exit Rydex |
| `!cargo test` | Execute a command yourself in the current checkout |
| `!` | Open your interactive shell and type `exit` to return |

At an idle prompt, type `!pwd` to check which folder the shell will use, or `!cargo test` to watch the tests yourself. Press Enter when the command finishes to return to the full-screen session. For several commands, enter `!` and type `exit` when you’re done. These commands use your shell, environment and account permissions. Rydex shows the exit status and keeps the command and its output out of the model conversation and saved session.

In the fullscreen terminal, type `/` to open commands above the message field. Type to filter or use ↑ and ↓ to highlight a command. Enter selects it. Tab fills in the name so you can add arguments. Ctrl+O opens saved sessions by their opening prompt, even after follow-ups. Type to filter, Ctrl+U clears the filter, and Enter opens the selected conversation. Rydex keeps a separate draft for each session while the terminal is open.

![Saved sessions listed by prompt title, with the status and attempt number on the right](assets/sessions.png)

PgUp holds your place in a streaming conversation. PgDn moves toward the newest messages, and Ctrl+End jumps straight to the live reply.

After Rydex edits a file, the transcript shows removed lines in blue with `-` and added lines in green with `+`. Open `/diff` to review the recorded patches, including after reopening the session.

![A Rydex conversation with file edits shown as blue removals and green additions, a failed check, and the assistant’s reply](assets/conversation.png)

In a Rust workspace with `Cargo.toml`, Rydex makes `cargo test` available through `run_check` unless a saved or explicit check command takes precedence. The assistant can use the check when you ask for verification or after editing code. Type `test` by itself to run the check before the response. Check execution follows the session’s permissions. The conversation groups file reads and directory listings. Ctrl+L opens the individual actions, and `/plan` shows every step of the current plan.

The footer shows the context used by the last model response and its generation speed in tokens per second. When the provider advertises a context window, wide terminals also show its capacity and the percentage used. A tilde marks a speed estimated from stream timing. A dash means the provider supplied too little information. Open `/usage` to see exact token counts and the timing source.

F2 opens the model picker over the message field, with the conversation still visible above it. Type to filter models, press Tab to move to the effort list, and press Enter to apply the choice to your next message.

While the assistant is working, type a message and press Enter to steer it. Rydex holds the message and delivers it after the current step. Press Enter again to interrupt the step and send it now, or Esc to take the message back into the draft.

In the composer, Alt+Enter, Shift+Enter or Ctrl+J inserts a new line. Multiline paste stays in the draft until you press Enter. When a tool needs approval, review its command or proposed edit and working directory. Choose **1. Allow once**, **2. Allow for this session**, **3. Always allow in this project**, or **4. Deny**, then press Enter. The arrow keys also move the selection. Ctrl+Y allows once and Ctrl+N denies immediately. If you were typing when the card opened, make a selection before pressing Enter. Esc stops the task.

A remembered choice applies to the same action, arguments, checkout, role and model route. Starting a new session clears the effect of a session approval. Project approvals survive restarts. Use `/approvals clear session` or `/approvals clear project` to revoke remembered choices.

### Session permissions

Open the terminal with `rydex tui --mode ask`. Press Shift+Tab to step through Read Only, Ask, Auto and Yolo, or type `/mode read-only`, `/mode ask`, `/mode auto`, or `/mode yolo`. The change applies to the next turn, and `/mode` by itself shows the current setting. The same four names work with `rydex exec --mode`.

The current mode appears at the right of the message field in its own color: blue for Read Only, green for Ask, amber for Auto and red for Yolo. The top and bottom edges of the field take the same color, and a bright sweep crosses the field when you change mode. In Yolo the sweep repeats while the assistant works. Set `RYDEX_REDUCED_MOTION=1` to turn the sweep off.

![The message field in Yolo mode, with red-to-pink edges and a bright sweep crossing it](assets/yolo.png)

| Mode | What happens |
| --- | --- |
| `read-only` | Rydex can inspect the workspace and plan. File mutations, process checks and delegated writes are blocked. Explore and review helpers can still start, and each one is read-only. |
| `ask` | The default for new sessions. Reads proceed. Changes and commands need a one-time human decision. |
| `auto` | Low-risk actions proceed locally. For eligible elevated actions, an independent tool-less review must finish before dispatch. A denial stops the action. An inconclusive or unavailable review requires a human. |
| `yolo` | Turns off automatic review, interactive approval and OS isolation for configured commands. Those commands run with your account’s permissions. |

The review uses the selected model connection. It receives a compact classification of the operator’s request and the proposed action. Source text, command arguments, credentials and the conversation stay out of the reviewer request. Read `action_review` events in the session trace to see the reason and outcome. Sessions with an explicit spending cap ask for a human when an action would need another model call.

On macOS, confined checks get a read-only checkout, private temporary build storage and an offline environment. The model receives the exit status. Command output stays out of the provider request and session trace. Checks that need to download dependencies or update the checkout can fail under these restrictions. On Linux, Ask and Auto support file tools and decline process checks because OS confinement is unavailable in this release. Connector discovery stays off in confined modes because discovery can launch another program. Model inference continues through the configured provider.

### Try an accent color

![Rydex accent samples: Neon Pink default, Glacier, Chartreuse, and Lagoon](assets/accents.svg)

Neon Pink is the default. Launch with `rydex --theme pink` or enter `/theme pink` in a session. Copper remains selectable with `--theme copper` or `/theme copper`. To save a preference, add `export RYDEX_THEME=lagoon` to your shell profile.

## Work headlessly

Give Rydex an editing task and a command to verify the result.

```sh
rydex exec --mode auto \
  --check '["python3","-m","unittest","-q"]' \
  'Fix the failing test and verify the change.'
rydex sessions list
rydex exec --continue 'Summarize the change.'
```

Use `--prompt-file -` to read the task from stdin. When `exec` receives both a positional task and piped input, it includes the pipe as delimited context. `--output-format json` emits the final attempt record, and `--output-format stream-json` emits live events. Use `tui --inline` for scrollback or `tui --ax-screen-reader` for a line-oriented interface.

Add `--portable-output` to `exec` or `resume --exec` to use portable JSON result and event envelopes. The native JSON output also records the execution outcome in `exec_outcome`.

Fresh installs store state under `$XDG_STATE_HOME/rydex` (normally `~/.local/state/rydex`). If only the previous default directory exists, Rydex opens it in place so saved sessions and credentials stay accessible. Use `--data-dir` or `RYDEX_DATA_DIR` to select a separate directory outside the checkout. The optional test command runs with the local user's access in the workspace. Named connections accept environment variable references. To store a credential, initialize `secrets init` and use `connections set-secret --stdin`. macOS uses Keychain by default. An owner-only key file is available through `secrets init --key-file`.

## Configure a provider

For a local OpenAI-compatible server, set `RYDEX_BASE_URL` and `RYDEX_MODEL` before starting Rydex. The default route also accepts `RYDEX_API_KEY` when the endpoint requires authentication. For named connections, `rydex connections presets` lists direct Chat Completions, Responses, and Anthropic Messages options.

```sh
rydex connections connect openai --preset openai \
  --model "$OPENAI_MODEL" --key-env OPENAI_API_KEY
rydex connections test openai
rydex projects set --connection openai
```

`connections login` and `connections status` use the installed official Codex or Claude Code CLI for subscription account management. Direct API requests use the credential configured for that connection. HTTP MCP servers can authorize independently through `mcp auth`. Stored credentials stay scoped to the selected registry and server URL.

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

## Work with a team

Sessions start with a single assistant that works solo by default. Delegation needs no setup: in any folder, registered or not, the lead can start built-in helpers when they clearly help, and each helper runs in a fresh context and reports only to the lead.

- `explore` reads and searches in place without editing, and returns findings with `path:line` citations.
- `review` takes an independent, read-only look at a change and returns findings with severity, or “No issues found.”
- `build` makes an independent change in its own Git worktree and runs the configured check. It is available only in a Git checkout with a commit, when the session can delegate edits.

Several helpers, including several of the same kind, can run in parallel up to the concurrency limit (3 by default). Helpers cannot delegate further or message each other. The lead waits for every helper and checks its cited evidence before finishing. A long report is truncated for the lead and the full answer stays in the helper's saved run.

### Swarm mode

Press F3 to open the effort list and press Tab to switch swarm mode on, then Enter to apply. F5 and `/swarm` toggle it directly. In swarm mode the lead will split a task into every independent piece and keep its helper slots full. Swarm mode raises the limits to 8 helpers at once and 48 per message, and starts with your next message. Type `/swarm 12` to cap one message at 12 helpers. A purple `Swarm` label appears beside the permission mode, and the edges of the message field turn blue-to-purple, with a bright sweep while the assistant works. Swarm mode uses far more tokens than a solo session. Press F5 again or type `/swarm off` to return to solo-first work. In Read Only mode the lead can start explore and review helpers only. It is unavailable with `--team single`. For headless runs, pass `--swarm` to `rydex exec`.

### Configured teams

A configured team overrides the built-in helpers. When the lead has direct reports, it can explain why delegation helps and give each report a distinct assignment, then wait for the reports and read pending team messages before finishing. Use `--team single` to keep the entire task with one assistant. Use `--team default` to explicitly enable delegation.

The sidebar opens for a multi-step plan or delegated work. At 110 columns and wider it sits to the right of the conversation. Narrow terminals show a compact view above the transcript. Ctrl+B toggles it. F4 focuses it, ↑ and ↓ move between assignments and plan steps, and Enter opens the selected details. Browsing the roster or opening the sidebar keeps the current staffing decision.

![The Rydex task sidebar to the right of a conversation, listing three helpers and a four-step plan](assets/team-sidebar.png)

Press Ctrl+T to browse the roster. Selecting a role shows its model, permissions, reporting manager, and most recent task or result.

![Rydex team panel showing the roster and selected role](assets/team.png)

To use your own roles instead, configure a team for a registered project:

```sh
rydex team role add Reviewer --reports-to assistant --read-only
rydex exec --team default 'Ask Reviewer to inspect the tests and summarize the result.'
```

Read-only reports share the checkout. A write-enabled role uses a managed Git worktree when the lead can edit files. Inspect branch readiness with `worktrees preflight` and the patch with `worktrees diff`. Pass `--snapshot` to `worktrees merge` to commit reviewed uncommitted changes before the fast-forward. `exec --allow-unmerged` lets a session finish with changes awaiting manual review. The estimated budget set with `--max-budget` is shared across the lead and its reports. Use `--team single` to run one agent.

`team chart` shows the reporting structure. `team activity` lists model assignments and branch reviews for an attempt.

`exec --tune` can trial new lead instructions after repeated file-edit failures. Run the same task again with tuning enabled to settle or roll back the trial. `--tune=hybrid` can request guidance from the session's configured model. Sessions with a spend cap use local analysis. Use `team tune history` to see previous trials.

## Status

[Workflow coverage](PARITY.md) tracks implemented behavior and remaining work. [The pilot benchmark](benchmarks/PILOT.md) describes the frozen patch fixture and [the spec](SPEC.md) describes the wider evaluation.
