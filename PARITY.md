# Rydex workflow coverage

Rydex shares one engine between the [terminal](docs/terminal.md) and [headless runner](docs/cli.md). Both store session history and tool decisions in the local data directory. See [permissions and data handling](SECURITY.md) before enabling commands or [delegating work](docs/teams.md).

| Surface | Implemented | Remaining |
| --- | --- | --- |
| Terminal | Native transcript, editable history, live agent and task sidebar, mid-turn steering, a model and effort picker, keyboard permission-mode switching, keyboard plan and role inspection, start with a prompt, session switching, pause and stop, live tool approvals, saved decisions, project save, session edit diffs, a local shell via `!`, inline and screen-reader modes | Live background command output, diffs for external edits, desktop event subscriptions and concurrent decision panels |
| Headless sessions | Piped context, images, typed completion and failure outcomes, portable results and live events, bounded plan continuation, deadline-aware retry, explicit merge holds, strict delegation, and a shared session budget | Replay of transient text and richer live event metadata |
| Session history | Stable project attempt numbers, continuations, local control, interrupted tool recovery, saved replies, replay of lifecycle metadata, and scoped peer messaging | Session archive import and scheduling controls for paused sessions |
| Projects | Registration, templates, local agent definition import, setup, saved quick sessions, trust inspection, staffing, review, report limits, and budget | Desktop trust approval and automatic storage retention |
| Connections and models | Direct Chat Completions, Responses and Messages, route-bound continuation, cached first-party model discovery, connection enablement, tier mappings, vault or environment credentials and explicit local price overrides | Automatic price catalog for direct providers that do not expose pricing through their APIs |
| Team and worktrees | Solo-first delegation, swarm mode with raised helper limits, built-in explore and review helpers in any folder (build helpers opt-in via `builtin_build_helpers`), charts, nested reports, bounded staffing, scoped inboxes, branch reviews, isolated writer worktrees, and preflight | Automatic branch review and broader plugin interoperability |
| Team chart and tuning | Chart proposals, local skill discovery and recommendations, explicit install and undo, attempt recaps, local and hybrid tuning, and independent benchmark trials | Broader integration recommendations |
| Knowledge and notes | Engagement graph, bounded read-only search and recall with evidence IDs, note revisions, retirement and plan | Agent-authored graph changes and graph migration |
| Permissions | Read Only, Ask, Auto and Yolo, persistent rules, scoped folders, approvals for one action, a session or a project, local risk classification, model review for eligible actions, and macOS confinement for configured checks | Linux check confinement, isolation for agent shell commands and connectors, and saved approvals for additional tools |
| MCP and skills | Stdio and Streamable HTTP, native PKCE OAuth, vault-backed tokens, live library links and scoped overrides, local connector assistance and role-scoped skills | Live interoperability with more OAuth providers and richer installation assistance |
| Outputs and kit | Registration, version capture and restore, notes and revision, native project bundles, and portable skills, connectors, and team templates with digest-bound apply and rollback | Broader external bundle interoperability |
| Usage and maintenance | Per-response context use and generation speed, trace-derived spend, calendar ranges, per-role and model views, overview and safe CSV export, endpoint check, shell completions and vault recovery | Full host diagnostics and cost refresh from provider feeds |

## Historical benchmark after batched edits

This series used the same fixture as the [initial pilot](benchmarks/PILOT.md). The two tables report separate runs. Neither measures the current checkout.

The held-out `flatten-empty-parent-v1` fixture ran through the normal Rust `exec` entry point and Pi 1.8.0. Both used the same local Qwen4 B-Line model on low effort, with isolated fixtures and alternating runners.

| Runner | Grader passes | Elapsed trials | Median elapsed |
| --- | --- | --- | --- |
| Rust, batched edits | 3/3 | 4.875 s, 2.818 s, 2.169 s | 2.818 s |
| Pi | 3/3 | 2.964 s, 4.098 s, 5.669 s | 4.098 s |

The Rust runner used five model calls per trial after adding batched edits. Median uncached input was 2,172 tokens for Rust and 3,458 for Pi. Median completion was 503 and 680 tokens respectively. The preceding exact-match edit implementation used nine, including three rejected edit attempts. Timing runs through the final grader. One small fixture is insufficient to establish general quality or speed.

A separate 15-launch `--version` check measured median startup of 8.0 ms for Rust and 417.7 ms for Pi on the development Mac.
