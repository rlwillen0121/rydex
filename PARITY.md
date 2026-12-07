# Workflow coverage

Reference CLI `0.1.9-dev1` at `b98a4816758a`. The Rust implementation is in progress. The first column after each surface describes implemented paths. Compatibility includes behavior and output.

| Surface | Implemented | Remaining |
| --- | --- | --- |
| Terminal | Native transcript, composer, streaming, keyboard scrollback, role and plan sidebar, approvals, session open, model switch, worktree list, inline and screen-reader modes | Full role inspection, decision tray, peer messaging, editing shortcuts, run and worktree interaction |
| Headless run | Prompt, file or stdin, single or team execution, attachments, structured events, final answer file, permission modes, stall timeout, bounded plan continuation, strict delegation, estimated USD budget for single-agent runs | Usage-reset waits, decision policies, piped context plus positional prompt, budgeted worker chains, merge decisions |
| Run history | Run list and filters, transcript, logs, continuation from ended runs, alternate model for continuation, interrupted owner detection and tool-result recovery | Session chain identity, pause and remote control, stable reference numbers after history changes, provider-native resume |
| Projects | Register, select, show, list and remove local projects, quick mode, project kinds and provider settings, report limits | Setup interview, trust, saved ephemeral chats, complete project settings |
| Connections and models | OpenAI-compatible connections, environment-based and encrypted stored credentials, live list/test, alias and tier mapping, configurable rates | Provider-specific transport and sign-in, presets, catalog price refresh and remapping workflow |
| Team and worktrees | Chart, role and template management, nested Qwen report dispatch and delivery, worktree create/list/diff/merge/discard | Peer messages, conflict handling, template plugins and full import compatibility |
| Org assistant | Show/import/export, model drafts and revisions, review/apply/undo/dismiss/restore for chart proposals, deterministic run summaries and edit retry trials with history and rollback | Cross-agent import discovery, integration recommendations, hybrid tuning, benchmark loop |
| Knowledge and notes | Item and relation registry, search, retirement, notes and plan | Full engagement graph, retrieved run context, reference schema compatibility |
| Permissions | Persistent modes and rules, interactive decisions, folder and reference records | Full folder grants, durable decision requests, per-action approvals and rule discovery |
| MCP and skills | Project and library registries, tool discovery and calls over stdio and Streamable HTTP, role-scoped skill loading, imports and links | MCP OAuth, connector presets, assisted install, skill evaluation and suggestions |
| Outputs and kit | Versioned artifact registration, preview, scoped model-assisted revision, notes, portable configuration import/export | Automatic artifact tracking, broader kit compatibility |
| Usage and maintenance | Token and cache counts, estimated spend, CSV, model endpoint check, shell completions, vault recovery | Per-role usage, full diagnostics and provider-specific credential lifecycle |

## Performance

The held-out `flatten-empty-parent-v1` fixture ran through the normal Rust `exec` entry point and Pi 1.8.0. Both used the same local Qwen4 B-Line model on low effort, with isolated fixtures and alternating runners.

| Runner | Grader passes | Elapsed trials | Median elapsed |
| --- | --- | --- | --- |
| Rust, batched edits | 3/3 | 4.875 s, 2.818 s, 2.169 s | 2.818 s |
| Pi | 3/3 | 2.964 s, 4.098 s, 5.669 s | 4.098 s |

The Rust runner used five model calls per trial after adding batched edits. Median uncached input was 2,172 tokens for Rust and 3,458 for Pi. Median completion was 503 and 680 tokens respectively. The preceding exact-match edit implementation used nine, including three rejected edit attempts. Timing runs through the final grader. One small fixture is insufficient to establish general quality or speed.

A separate 15-launch `--version` check measured median startup of 8.0 ms for Rust and 417.7 ms for Pi on the development Mac.

