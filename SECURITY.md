# Permissions and data handling

Open the terminal with `rydex tui --mode ask`. Press Shift+Tab to step through Read Only, Ask, Auto and Yolo, or type `/mode read-only`, `/mode ask`, `/mode auto`, or `/mode yolo`. A resumed session can restore its saved mode, including Yolo. An explicit mode takes priority. Changes apply to the next turn, and `/mode` by itself shows the current setting. The same four names work with `rydex exec --mode`.

The current mode appears at the right of the message field in its own color: blue for Read Only, green for Ask, amber for Auto and red for Yolo. The top and bottom edges of the field take the same color, and a bright sweep crosses the field when you change mode. In Yolo the sweep repeats while the assistant works. Set `RYDEX_REDUCED_MOTION=1` to turn the sweep off.

![The message field in Yolo mode, with red-to-pink edges and a bright sweep crossing it](assets/yolo.png)

| Mode | What happens |
| --- | --- |
| `read-only` | Rydex can inspect the workspace and plan. File mutations, process checks and delegated writes are blocked. Explore and review helpers can still start, and each one is read-only. |
| `ask` | The default for new sessions. Reads proceed. Changes and commands ask for approval unless a matching grant already applies. |
| `auto` | Low-risk actions proceed locally. For eligible elevated actions, an independent tool-less review must finish before dispatch. A denial stops the action. An inconclusive or unavailable review requires a human. |
| `yolo` | Skips review and approval. Shell commands and configured checks run with your account’s permissions. Explicit denials still apply. |

The review uses the selected model connection. It receives a compact classification of the operator’s request and the proposed action. Source text, command arguments, credentials and the conversation stay out of the reviewer request. Read `action_review` events in the session trace to see the reason and outcome. Sessions with an explicit spending cap ask for a human when an action would need another model call.

## What a command can access

| Action | Execution and output |
| --- | --- |
| `run_check` in Ask or Auto | macOS runs the configured command offline with read-only access to the checkout and private build storage. The model gets a result summary. Raw output stays local. On Linux the confined check is unavailable. |
| Agent `bash` tool | In writable sessions, an authorized command starts in the checkout with your account’s access, including on Linux. It can access files outside the checkout and the network. Rydex filters the environment and sends bounded output to the model. |
| `!command` or `!` in the terminal | You run the command directly, even in Read Only. It inherits your shell environment. Rydex keeps its output out of the conversation and saved session. |

A check that downloads dependencies or rewrites the checkout may fail under confinement. The macOS check sandbox applies only to the configured check. A Git worktree separates edits but provides no process isolation.

To allow file edits while disabling the agent shell, register the project with `rydex init .` and run the following commands before starting a new session.

```sh
rydex permissions add deny:bash
rydex permissions list
```

Use `rydex permissions remove deny:bash` to reverse that rule. In the terminal, use `/approvals clear session` or `/approvals clear project` to revoke remembered decisions.

## What leaves the machine

The selected provider receives prompts, attached images, and tool results such as source excerpts and shell output. Read Only still allows these requests. Check the endpoint with `rydex doctor` before sharing private code. Use an isolated environment for untrusted projects. Review MCP servers and skills before enabling them. A local MCP server can launch a program, and an HTTP server can receive tool arguments.

## Local state and keys

New installations use `$XDG_STATE_HOME/rydex`, normally `~/.local/state/rydex`. If only the older `rust-agent-harness` directory exists there, Rydex reuses it. Select a private directory outside your checkout with `--data-dir` or `RYDEX_DATA_DIR`. Saved sessions, traces, output snapshots and worktrees can contain private code or conversation text. Keep them out of public reports and repositories.

For a named connection, `--key-env` takes the **name** of an environment variable. To store a key in the vault instead, initialize it once. On macOS use `rydex secrets init` for Keychain. For a file-backed vault, use `rydex secrets init --key-file /absolute/private/path/rydex.key` with a new filename in an existing private directory. Keep the key file separate from the data directory and protect backups of both.

For an existing connection named `openai`, use `rydex connections set-secret openai --from-env OPENAI_API_KEY` to switch from the environment reference to a stored credential. Alternatively, pipe a secret manager’s output into `rydex connections set-secret openai --stdin`. Stored credentials are tied to the connection and its endpoint.
