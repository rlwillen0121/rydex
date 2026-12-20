# Terminal guide

Open `rydex` in a checkout. Start with `rydex tui --mode read-only` to explore, or use `rydex tui --mode ask` to review changes as they come in. See [setup](../README.md) and [permissions](../SECURITY.md).

Rydex fills the terminal pane and resizes with it. Use `rydex tui --inline` for scrollback or `rydex tui --ax-screen-reader` for a line-oriented interface. On a fresh launch, two pink trails draw the RYDEX wordmark. The letters break into dots and fly into the corner R. Type at any point to start your draft, or enter `/intro` in an idle terminal to replay it. Set `RYDEX_REDUCED_MOTION=1` for a static logo and activity indicator. If your shell sets `NO_COLOR`, launch with `env -u NO_COLOR rydex` to see the color theme. Press F1 to check the version of the running TUI.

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
| `Esc` | Close a panel, reclaim a queued message, or stop work |
| `/quit` | Exit Rydex |
| `!cargo test` | Execute a command yourself in the current checkout |
| `!` | Open your interactive shell and type `exit` to return |

## Your local shell

At an idle prompt, type `!pwd` to check which folder the shell will use, or `!cargo test` to watch the tests yourself. Press Enter when the command finishes to return to the full-screen session. For several commands, enter `!` and type `exit` when you’re done. These commands use your shell, environment and account permissions. Rydex shows the exit status and keeps the command and its output out of the model conversation and saved session.

## Navigation and file changes

In the fullscreen terminal, type `/` to open commands above the message field. Type to filter or use ↑ and ↓ to highlight a command. Enter selects it. Tab fills in the name so you can add arguments. Ctrl+O opens saved sessions by their opening prompt, even after follow-ups. Type to filter, Ctrl+U clears the filter, and Enter opens the selected conversation. Rydex keeps a separate draft for each session while the terminal is open.

![Saved sessions listed by prompt title, with the status and attempt number on the right](../assets/sessions.png)

PgUp holds your place in a streaming conversation. PgDn moves toward the newest messages, and Ctrl+End jumps straight to the live reply.

After Rydex edits a file, the transcript shows removed lines in blue with `-` and added lines in green with `+`. Open `/diff` to review the recorded patches, including after reopening the session.

![A Rydex conversation with file edits shown as blue removals and green additions, a failed check, and the assistant’s reply](../assets/conversation.png)

In a writable Rust workspace with `Cargo.toml`, Rydex makes `cargo test` available through `run_check` unless a saved or explicit check command takes precedence. The assistant can use the check when you ask for verification or after editing code. Type `test` by itself to run the check before the response. Check execution follows the session’s permissions. The conversation groups file reads and directory listings. Ctrl+L opens the individual actions, and `/plan` shows every step of the current plan.

## Model and usage

The footer shows the context used by the last model response and its generation speed in tokens per second. When the provider advertises a context window, wide terminals also show its capacity and the percentage used. A tilde marks a speed estimated from stream timing. A dash means the provider supplied too little information. Open `/usage` to see exact token counts and the timing source.

F2 opens the model picker over the message field, with the conversation still visible above it. Type to filter models, press Tab to move to the effort list, and press Enter to apply the choice to your next message.

## Steering and approvals

While the assistant is working, type a message and press Enter to steer it. Rydex holds the message and delivers it after the current step. Press Enter again to interrupt the step and send it now, or Esc to take the message back into the draft.

In the composer, Alt+Enter, Shift+Enter or Ctrl+J inserts a new line. Multiline paste stays in the draft until you press Enter. When a tool needs approval, review its command or proposed edit and working directory. Choose **1. Allow once**, **2. Allow for this session**, **3. Always allow in this project**, or **4. Deny**, then press Enter. Some actions only offer Allow once and Deny. The arrow keys move between available choices. Ctrl+Y allows once and Ctrl+N denies immediately. If you were typing when the card opened, make a selection before pressing Enter. Esc stops the task.

A remembered choice applies to the same action, arguments, checkout, role and model route. Starting a new session clears the effect of a session approval. Project approvals survive restarts. Use `/approvals clear session` or `/approvals clear project` to revoke remembered choices.

## Accent colors

![Rydex accent samples: Neon Pink default, Glacier, Chartreuse, and Lagoon](../assets/accents.svg)

Neon Pink is the default. Launch with `rydex --theme pink` or enter `/theme pink` in a session. Copper remains selectable with `--theme copper` or `/theme copper`. To save a preference, add `export RYDEX_THEME=lagoon` to your shell profile.
