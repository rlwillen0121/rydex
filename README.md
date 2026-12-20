# <img src="assets/rydex.svg" width="36" height="36" alt=""> Rydex

Rydex is a terminal workspace for coding agents by Ryanware. Ask a question in a checkout, follow the agent’s tool calls, and review its edits as a diff. The same Rust binary runs interactive sessions and headless jobs. It connects directly to a local model server or a provider API.

[Releases](https://github.com/rlwillen0121/rydex/releases) · [Terminal shortcuts](docs/terminal.md) · [CLI guide](docs/cli.md) · [Permissions](SECURITY.md) · [MITNC-1.0 license](LICENSE)

![Rydex startup animation with the pink wordmark becoming the corner badge](assets/startup.gif)

## Install from source

Use macOS or Linux with Git, a current stable Rust toolchain (2024 edition), and a native build toolchain. For model requests, you’ll need an endpoint with streaming and tool calling. Rydex doesn’t bundle model weights.

Install the tagged release directly with Cargo.

```sh
cargo install --git https://github.com/rlwillen0121/rydex.git --tag v0.3.1 --locked
rydex --version
```

To work on the latest source, clone the repository instead.

```sh
git clone https://github.com/rlwillen0121/rydex.git
cd rydex
cargo install --path . --locked
rydex --version
```

If your shell can’t find `rydex`, add Cargo’s binary directory (usually `~/.cargo/bin`) to your PATH. To run directly from the checkout, use `cargo run --locked --release -- tui --mode read-only`.

## Connect a model

Choose one of the following setups. You can start a session without registering a project.

### Local server

On a fresh install Rydex looks for `qwen4-35b-a3b` at `http://127.0.0.1:8296/v1`. For another OpenAI-compatible Chat Completions server, replace the example URL and model ID below. Use HTTPS for remote endpoints. Plain HTTP is accepted on loopback.

```sh
export RYDEX_BASE_URL=http://127.0.0.1:8000/v1
export RYDEX_MODEL=your-model-id
rydex doctor
```

`doctor` checks connectivity and whether the server lists the selected model. If the server requires authentication, supply `RYDEX_API_KEY` through your environment. Named connections take precedence over these defaults.

### Named connection

Run the following in your project with `OPENAI_MODEL` set to a model ID and `OPENAI_API_KEY` supplied by your environment. The connection stores the variable name. Skip `init` if you’ve registered this project already.

```sh
rydex init . --skip-setup
rydex connections connect openai --preset openai \
  --model "$OPENAI_MODEL" --key-env OPENAI_API_KEY
rydex connections test openai
rydex projects set --connection openai
```

`rydex connections presets` lists `openai` (Responses), `openai-chat` (Chat Completions), and `anthropic` (Messages). The `connections login` and `connections status` commands manage the installed Codex or Claude Code CLI. Direct model requests need a separate API credential. See [credential storage](SECURITY.md#local-state-and-keys) for vault setup.

## Try a first task

From the folder you want to inspect, run one of these commands.

```sh
# Open the terminal and enter a prompt
rydex tui --mode read-only

# Or run one task in your shell
rydex exec --mode read-only --team single 'Where does this project parse arguments? Cite the files.'
```

Read Only lets the agent inspect files and send relevant excerpts to your model provider. When you’re ready to edit, use `/mode ask` or start a fresh session with `rydex tui --mode ask`. Ask is the default for new installations. Review the command or patch before approving it.

**Shell access matters.** An approved agent shell command runs with your account’s permissions and can send output to the model. Only configured checks use the macOS check sandbox in Ask and Auto. Linux declines confined checks. See [permissions and data handling](SECURITY.md) for the four modes and how to disable the agent shell.

![A Rydex conversation showing removed and added lines, a failed check, and the reply](assets/conversation.png)

| In the terminal | Action |
| --- | --- |
| `/` or F1 | Browse commands or open keyboard help |
| Shift+Tab | Cycle Read Only, Ask, Auto, and Yolo |
| F2 / F3 | Choose the model or reasoning effort |
| Ctrl+L / `/diff` | Inspect tool activity or review recorded edits |
| Ctrl+O | Reopen a saved session |
| Enter during a task | Queue a follow-up. Press again to interrupt and send it now |
| Esc | Reclaim a queued message, close a panel, or stop work |
| `/quit` | Exit Rydex |

## Guides

- [Terminal guide](docs/terminal.md) covers navigation, approvals, local commands, themes, and steering.
- [Headless sessions](docs/cli.md) covers JSON output, exit codes, checks, and resuming a paused task.
- [Teams and worktrees](docs/teams.md) explains delegation, swarm limits, and reviewing a helper’s changes.
- [Workflow coverage](PARITY.md) lists implemented features, limitations, and benchmark results.

## Development

Run these checks from the repository root. The integration tests use local fixtures and mock model responses.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Run `python3 -m unittest benchmarks.test_quick_patch` to check the benchmark runner without a model. See the [evaluation protocol](SPEC.md) and [pilot results](benchmarks/PILOT.md) for the separate model benchmark.

## License

Starting with v0.3.1, Rydex is source-available under the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE). Copyright © 2026 Ryan Willen.

Section 2 excludes Anthropic and related parties. Independent users can choose their own tools for their own non-Anthropic purposes. See the [full terms](LICENSE) for usage and redistribution conditions.

The [v0.3.0 release](https://github.com/rlwillen0121/rydex/blob/v0.3.0/LICENSE) carries the standard MIT license.
