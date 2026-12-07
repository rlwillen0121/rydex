# Workflow coverage

Reference CLI `0.1.9-dev1` at `b98a4816758a`. The Rust implementation is in progress. The first column after each surface describes implemented paths. Compatibility includes behavior and output.

| Surface | Implemented | Remaining |
| --- | --- | --- |
| Terminal | Native transcript, composer, streaming, keyboard scrollback, role and plan sidebar, approvals, session open, model switch, worktree list, inline and screen-reader modes | Full role inspection, decision tray, peer messaging, editing shortcuts, run and worktree interaction |
| Headless run | Prompt, file or stdin, single or team execution, attachments, structured events, final answer file, permission modes, stall timeout, bounded plan continuation | USD budget, usage-reset waits, decision policies, piped context plus positional prompt, strict delegation, merge decisions |
| Run history | Run list and filters, transcript, logs, continuation from ended runs, alternate model for continuation, interrupted owner detection and tool-result recovery | Session chain identity, pause and remote control, stable reference numbers after history changes, provider-native resume |
| Projects | Register, select, show, list and remove local projects, quick mode | Setup interview, trust, distinct project kinds, per-project provider settings |
| Connections and models | OpenAI-compatible connections, environment-based credentials, live list/test, alias and tier mapping | Provider-specific transport and sign-in, presets, credential vault, catalog prices and remapping workflow |
| Team and worktrees | Chart, role and template management, Qwen report dispatch and delivery, worktree create/list/diff/merge/discard | Nested teams, peer messages, conflict handling, template plugins and full import compatibility |
| Org assistant | Show/import/export, model drafts and revisions, review/apply/undo/dismiss/restore for chart proposals, deterministic run summaries | Cross-agent import discovery, integration recommendations, evaluation, tuning trial history and rollback loop |
| Knowledge and notes | Item and relation registry, search, retirement, notes and plan | Full engagement graph, retrieved run context, reference schema compatibility |
| Permissions | Persistent modes and rules, interactive decisions, folder and reference records | Full folder grants, durable decision requests, per-action approvals and rule discovery |
| MCP and skills | Project and library registries, tool discovery and calls over stdio and Streamable HTTP, role-scoped skill loading, imports and links | MCP OAuth, connector presets, assisted install, skill evaluation and suggestions |
| Outputs and kit | Versioned artifact registration, preview, notes, portable configuration import/export | Assisted revision, automatic artifact tracking, broader kit compatibility |
| Usage and maintenance | Token and cache counts, CSV, model endpoint check, shell completions | Cost and per-role usage, full diagnostics and credential lifecycle |

## Performance

The held-out `flatten-empty-parent-v1` fixture ran through the normal Rust `exec` entry point and Pi 1.8.0. Both used the same local Qwen4 B-Line model on low effort, with isolated fixtures and alternating runners.

| Runner | Grader passes | Elapsed trials | Median elapsed |
| --- | --- | --- | --- |
| Rust, batched edits | 3/3 | 5.892 s, 3.536 s, 2.516 s | 3.536 s |
| Pi | 3/3 | 5.322 s, 3.849 s, 6.755 s | 5.322 s |

The Rust runner used five model calls per trial after adding batched edits. The preceding exact-match edit implementation used nine, including three rejected edit attempts. Timing runs through the final grader. One small fixture is insufficient to establish general quality or speed.

A separate 15-launch `--version` check measured median startup of 8.0 ms for Rust and 417.7 ms for Pi on the development Mac.
