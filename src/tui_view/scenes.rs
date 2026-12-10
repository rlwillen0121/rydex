//! Dev tool: write an ANSI frame of every TUI surface for visual review.
//!
//! `RYDEX_SNAPSHOT_DIR=dir cargo test --bin rydex snapshot_scenes -- --ignored`
//! writes one `<name>@<cols>x<rows>.ans` file per scene. Nothing here asserts
//! on rendering: the frames are for a person (or a screen recorder) to look at.

use std::path::{Path, PathBuf};

use super::tests::{buffer_ansi, render_terminal, sample};
use super::*;
use crate::agent::ApprovalPrompt;
use crate::decisions::ApprovalChoice;
use crate::model::Protocol;
use crate::run_store::RunStatus;
use crate::tui::model_picker::{CatalogState, ModelPicker, PickerFocus};

const WORKSPACE: &str = "/Users/me/orca/projects/rust-agent-harness";
const MODEL: &str = "qwen4-35b-a3b";

const GIT_STATUS: &str = "git status --short && git log --oneline -5 && git diff --stat HEAD~1 -- src/tui_view.rs src/tui_view/transcript.rs";
const GREP_PIPE: &str = "grep -n \"fn draw\\|fn status_line\\|fn draw_footer\" src/tui_view.rs src/tui_view/*.rs | head -40";

const MARKDOWN_REPLY: &str = "\
# Footer plan

The footer is doing three jobs at once. I'd split it so each row has **one** purpose and the \
*secondary* details stay dim. The work lives in `src/tui_view/status_strip.rs` and `draw_footer` \
in `src/tui_view.rs`.

## What changes

- Move the model and effort (`qwen4-35b-a3b · low`) to the left edge
- Keep only the two most useful key hints, such as `Esc stop` and `F1 keys`
- Right-align the context meter so it never collides with the hints on a narrow terminal, \
even when the workspace path is long

### Order of work

1. Measure every segment with `Line::width` before placing it
2. Drop segments from the right until the row fits
3. Add a test at 60, 96 and 132 columns

> Narrow terminals must never overflow: the existing width tests stay as they are.

```rust
fn footer_segments(view: &View<'_>, width: u16) -> Vec<Span<'static>> {
    let mut segments = vec![model_segment(view), workspace_segment(view, width)];
    segments.retain(|segment| !segment.content.is_empty());
    segments
}
```

The change to the hint list is small:

```diff
--- a/src/tui_view.rs
+++ b/src/tui_view.rs
@@ -1198,7 +1198,6 @@
     let hints: &[(&str, &str)] = &[
         (\"Esc\", \"stop\"),
         (\"F1\", \"keys\"),
-        (\"Ctrl+T\", \"team\"),
-        (\"Ctrl+L\", \"activity\"),
+        (\"Ctrl+L\", \"log\"),
     ];
```

Say the word and I'll make the edit, then run `cargo test --bin rydex tui_view`.";

const EDIT_DIFF: &str = "\
--- a/src/tui_view/status_strip.rs
+++ b/src/tui_view/status_strip.rs
@@ -41,6 +41,6 @@ pub(super) fn metrics(view: &View<'_>, width: u16) -> Line<'static> {
     let mut parts = Vec::new();
     if let Some(context) = context_label(view, width) {
-        parts.push(format!(\"ctx {context}\"));
+        parts.push(context);
     }
-    if let Some(rate) = rate_label(view) {
+    if let Some(rate) = rate_label(view).filter(|_| width >= 96) {
         parts.push(format!(\"~{rate} tok/s\"));";

const EDIT_APPROVAL: &str = "\
Target: src/tui_view/status_strip.rs
Proposed change:
  Edit 1 of 2:
        let mut parts = Vec::new();
        if let Some(context) = context_label(view, width) {
  -         parts.push(format!(\"ctx {context}\"));
  +         parts.push(context);
        }
  Edit 2 of 2:
  -     if let Some(rate) = rate_label(view) {
  -         parts.push(format!(\"~{rate} tok/s\"));
  +     if let Some(rate) = rate_label(view).filter(|_| width >= 96) {
  +         parts.push(format!(\"{rate} tok/s\"));
        }";

fn entry<'a>(label: &'a str, text: &'a str) -> Entry<'a> {
    Entry { label, text }
}

fn prompt(title: &'static str, detail: impl Into<String>) -> ApprovalPrompt {
    ApprovalPrompt {
        title,
        detail: detail.into(),
        workspace: PathBuf::from(WORKSPACE),
        session_grant_available: true,
        project_grant_available: true,
    }
}

fn rail<'a>(tasks: &'a [SidebarTask<'a>], focused_task: Option<usize>) -> Option<SidebarView<'a>> {
    Some(SidebarView {
        active_role: None,
        tasks,
        focused: focused_task.is_some(),
        focused_task,
        focused_plan_step: None,
        scroll: 0,
        elapsed_seconds: None,
        eta_seconds: None,
    })
}

fn info<'a>(content: InfoContent<'a>) -> Option<PanelView<'a>> {
    Some(PanelView::Info { content, scroll: 0 })
}

#[test]
#[ignore]
fn snapshot_scenes() {
    let Some(dir) = std::env::var_os("RYDEX_SNAPSHOT_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("snapshot dir");
    let shoot = |name: &str, width: u16, height: u16, view: &View<'_>| {
        let terminal = render_terminal(width, height, view);
        std::fs::write(
            dir.join(format!("{name}@{width}x{height}.ans")),
            buffer_ansi(terminal.backend()),
        )
        .expect("write snapshot");
    };

    let metrics = crate::model::TurnMetrics {
        input_tokens: Some(8_700),
        output_tokens: Some(412),
        context_tokens: Some(9_112),
        generation_tokens_per_second: Some(270.1),
        generation_speed_approximate: true,
        ..Default::default()
    };
    // An idle session with no conversation yet; scenes override what they show.
    let base = || View {
        workspace: Path::new(WORKSPACE),
        session: "session-31",
        attempt: Some(31),
        model: MODEL,
        metrics: Some(&metrics),
        context_window: Some(400_000),
        status: "ready",
        prompt: "",
        cursor: 0,
        transcript: &[],
        helpers: true,
        ..sample(false)
    };

    // The user's screenshot: a short prompt, clumped tool rows, inline code.
    let git_grant = format!("Allowed in this project\n{GIT_STATUS}");
    let git_ran = format!("{GIT_STATUS}\nexit 0");
    let grep_grant = format!("Allowed in this project\n{GREP_PIPE}");
    let grep_ran = format!("{GREP_PIPE}\nexit 0");
    let chat = [
        entry("user", "just testing the harness"),
        entry(
            "assistant",
            "I'll take a quick look around the workspace to confirm the harness is wired up.",
        ),
        entry("approval", &git_grant),
        entry("shell", &git_ran),
        entry("tool:list_dir", "completed"),
        entry("approval", &grep_grant),
        entry("shell", &grep_ran),
        entry(
            "shell",
            "wc -l src/tui_view.rs src/tui_view/*.rs src/tui.rs | sort -n | tail -5\nexit 0",
        ),
        entry("tool:read_file", "completed"),
        entry("tool:read_file", "completed"),
        entry("tool:grep", "completed"),
        entry("tool:grep", "completed"),
        entry("tool:grep", "completed"),
        entry("tool:grep", "completed"),
        entry(
            "assistant",
            "The harness is healthy. The agent loop lives in `src/`, the run lifecycle is covered \
             by `tests/`, and `Cargo.toml` pins ratatui 0.30.\n\nTwo things stood out:\n\n\
             - `src/tui_view.rs` is the largest view file at about 2,500 lines\n\
             - 18 files have uncommitted changes, mostly under `src/agent/`\n\n\
             Nothing is failing. Tell me what you'd like to exercise next.",
        ),
    ];

    // Markdown: a long multi-line prompt, then every block the renderer knows.
    let markdown = [
        entry("user", "tidy the footer"),
        entry(
            "user",
            "The footer is too crowded on my 132 column terminal: the model, effort, workspace \
             path, attempt, four key hints and the context meter all share one row and I can't \
             find anything.\n\nCan you propose a calmer layout before changing code?\n\
             Keep the context meter, I look at it constantly.",
        ),
        entry("assistant", MARKDOWN_REPLY),
    ];

    // Tool rows: failures, a denial, an edit diff, a long patch, notes.
    let long_diff = {
        let mut body = String::from(
            "+//! Colours shared by every view module.\n+\n+use ratatui::style::Color;\n+",
        );
        for (name, index) in [
            ("MUTED", 246),
            ("BORDER", 240),
            ("USER_BAND", 236),
            ("CODE", 252),
            ("RULE", 238),
        ] {
            body.push_str(&format!(
                "\n+/// Indexed colour {index}.\n+pub(crate) const {name}: Color = Color::Indexed({index});\n+"
            ));
        }
        body.push_str(
            "\n+pub(crate) fn tone(plain: bool, color: Color) -> Color {\n\
             +    if plain { Color::Reset } else { color }\n+}",
        );
        format!(
            "--- /dev/null\n+++ b/src/tui_view/theme.rs\n@@ -0,0 +1,{} @@\n{body}",
            body.lines().count()
        )
    };
    let tools = [
        entry("user", "apply the footer change and add the theme module"),
        entry("tool:read_file", "completed"),
        entry("tool:grep", "completed"),
        entry("tool", "read_file failed"),
        entry("approval", "Allowed once\nsrc/tui_view/status_strip.rs"),
        entry("tool:edit_file", "completed"),
        entry("diff", EDIT_DIFF),
        entry(
            "approval",
            "Allowed for this session\nsrc/tui_view/theme.rs",
        ),
        entry("tool:write_file", "completed"),
        entry("diff", &long_diff),
        entry(
            "approval",
            "Allowed in this project\ncargo clippy --all-targets -- -D warnings",
        ),
        entry(
            "shell",
            "cargo clippy --all-targets -- -D warnings\nexit 101",
        ),
        entry(
            "approval",
            "Denied\ngit checkout -- src/tui_view/status_strip.rs",
        ),
        entry(
            "check",
            "cargo test --bin rydex footer: 1 failed, 14 passed",
        ),
        entry(
            "error",
            "The model stopped responding after 120 s.\nSend a follow-up to continue from the last completed step.",
        ),
        entry(
            "model",
            "Next message: gpt-5 · medium (was qwen4-35b-a3b · low)",
        ),
        entry(
            "assistant",
            "Clippy flagged an unused `String::new()` in `status_strip.rs`. I left the file as it \
             is because the revert was denied.",
        ),
    ];

    // One calm tool group: success silent, a repeated grant noted once, a
    // failing clippy, a denial and a long patch preview.
    let clippy = "cargo clippy --all-targets -- -D warnings";
    let clippy_grant = format!("Allowed in this project\n{clippy}");
    let clippy_ran = format!("{clippy}\nexit 101");
    let tool_group = [
        entry("user", "run the checks and fix what clippy finds"),
        entry("approval", &git_grant),
        entry("shell", &git_ran),
        entry("tool:list_dir", "completed"),
        entry("approval", &grep_grant),
        entry("shell", &grep_ran),
        entry("tool:read_file", "completed"),
        entry("tool:read_file", "completed"),
        entry("tool:grep", "completed"),
        entry("approval", &clippy_grant),
        entry("shell", &clippy_ran),
        entry(
            "approval",
            "Denied\ngit checkout -- src/tui_view/status_strip.rs",
        ),
        entry("tool:write_file", "completed"),
        entry("diff", &long_diff),
        entry(
            "assistant",
            "Clippy flagged an unused `String::new()`. I left the revert alone because it was denied.",
        ),
    ];

    let plan = [
        PlanStep {
            task: "Map the footer segments and their widths".into(),
            status: StepStatus::Done,
        },
        PlanStep {
            task: "Split key hints from the context meter in status_strip.rs".into(),
            status: StepStatus::InProgress,
        },
        PlanStep {
            task: "Add width tests at 60, 96 and 132 columns".into(),
            status: StepStatus::Pending,
        },
        PlanStep {
            task: "Run clippy and the full test suite".into(),
            status: StepStatus::Pending,
        },
    ];
    let helpers = [
        SidebarTask {
            role: "Explore",
            title: "[src/tui_view] Find every place the footer hints are built",
            outcome: "",
            brief: "List each function that adds a key hint to the footer, with its width guard.",
            status: SidebarTaskStatus::Active,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        },
        SidebarTask {
            role: "Explore",
            title: "List the terminal widths the tests cover",
            outcome: "Tests render at 42, 60, 64, 90, 120, 130 and 150 columns",
            brief: "Collect every width passed to render() in the view tests.",
            status: SidebarTaskStatus::Done,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        },
        SidebarTask {
            role: "Review",
            title: "[src/tui_view/status_strip.rs] Review the metrics change",
            outcome: "The provider returned 429 twice",
            brief: "Review the metrics change for overflow at 60 columns.",
            status: SidebarTaskStatus::Failed,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        },
    ];
    let delegates = [("Explore", 1)];

    // Welcome, startup and idle.
    let mut view = base();
    view.attempt = None;
    shoot("welcome-unregistered", 132, 40, &view);
    view.registered = true;
    shoot("welcome-registered", 132, 40, &view);
    view.startup_frame = Some(ignition::LANDING / 2);
    shoot("startup", 132, 40, &view);

    // The conversation stream.
    let mut view = base();
    view.transcript = &chat;
    shoot("chat-idle", 132, 44, &view);
    // Each mode's edges at rest.
    view.permission_mode = crate::permissions::Mode::Plan;
    shoot("mode-plan", 132, 24, &view);
    view.permission_mode = crate::permissions::Mode::Ask;
    view.mode_flare = Some(12);
    shoot("mode-ask-entering", 132, 24, &view);
    view.mode_flare = None;
    view.permission_mode = crate::permissions::Mode::Auto;
    shoot("mode-auto", 132, 24, &view);
    // Yolo mode: the resting ember edges, then the entry sweep mid-flight.
    view.permission_mode = crate::permissions::Mode::Yolo;
    shoot("yolo-resting", 132, 24, &view);
    view.mode_flare = Some(8);
    shoot("yolo-flare-a", 132, 24, &view);
    view.mode_flare = Some(20);
    shoot("yolo-flare-b", 132, 24, &view);
    view.mode_flare = None;
    view.permission_mode = crate::permissions::Mode::Ask;
    // Swarm mode: cool edges and the sweep; then swarm and Yolo together.
    view.swarm = true;
    shoot("swarm-resting", 132, 24, &view);
    view.mode_flare = Some(5);
    shoot("swarm-sparks", 132, 24, &view);
    view.permission_mode = crate::permissions::Mode::Yolo;
    shoot("swarm-yolo", 132, 24, &view);
    view.mode_flare = None;
    view.swarm = false;
    view.permission_mode = crate::permissions::Mode::Ask;
    shoot("chat-small", 80, 24, &view);
    shoot("chat-tiny", 60, 16, &view);
    view.plain = true;
    shoot("chat-plain", 132, 44, &view);
    shoot("chat-plain-small", 80, 24, &view);
    let mut view = base();
    view.transcript = &markdown;
    shoot("chat-markdown", 132, 62, &view);
    shoot("chat-markdown-narrow", 80, 40, &view);
    view.transcript = &tool_group;
    shoot("tool-group-wide", 132, 44, &view);
    shoot("tool-group-narrow", 80, 24, &view);
    view.transcript = &tools[7..];
    shoot("tool-failure", 132, 30, &view);
    view.transcript = &tools;
    shoot("chat-tools", 132, 50, &view);
    view.scroll = Some(0);
    shoot("chat-tools-scrolled", 132, 30, &view);

    // Working, stopped and notice states.
    let mut view = base();
    view.transcript = &chat[..8];
    view.plan = &plan;
    view.busy = true;
    view.spinner = Some(3);
    view.elapsed_seconds = Some(47);
    view.status = "running `export PATH=\"$HOME/.cargo/bin:$PATH\"; cargo check 2>&1 | tail -5`";
    shoot("working-running", 132, 34, &view);
    let mut steered = chat[..8]
        .iter()
        .map(|item| entry(item.label, item.text))
        .collect::<Vec<_>>();
    steered.push(entry(
        "queued",
        "also check the narrow layout\nsends after the current step · Enter sends now · Esc takes it back",
    ));
    view.transcript = &steered;
    view.swarm = true;
    view.swarm_cap = Some(12);
    shoot("working-queued", 132, 34, &view);
    view.swarm = false;
    view.swarm_cap = None;
    view.transcript = &chat;
    view.status = "responding";
    view.elapsed_seconds = Some(19);
    view.output_tokens = Some(2_300);
    view.prompt = "also check the narrow layout";
    view.cursor = view.prompt.len();
    shoot("working-responding", 132, 44, &view);
    view.next_route = Some("gpt-5 · medium");
    shoot("working-small", 80, 24, &view);
    for status in ["paused", "failed", "interrupted"] {
        let mut view = base();
        view.transcript = &tools;
        view.plan = &plan;
        view.status = status;
        shoot(&format!("status-{status}"), 132, 26, &view);
    }
    let notice = entry(
        "Request",
        "Reviewer asks: may I run the full test suite? Answer with /decide yes or /decide no.",
    );
    let mut view = base();
    view.transcript = &chat;
    view.notice = Some(&notice);
    shoot("notice", 132, 30, &view);

    // Composer drafts and the command palette.
    let multiline =
        "Three follow-ups:\n1. keep the context meter\n2. drop the Ctrl+T hint\n3. run the tests";
    let long = "Please rework the footer so the model and effort sit on the left, the context \
                meter stays on the right, and every other hint is dropped when the terminal is \
                narrower than 96 columns; then add a test for each width and show me the diff \
                before you run anything that writes outside the workspace. "
        .repeat(3);
    for (name, draft) in [
        ("composer-line", "fix the failing footer test"),
        ("composer-multiline", multiline),
        ("composer-long", long.as_str()),
    ] {
        let mut view = base();
        view.transcript = &chat;
        view.prompt = draft;
        view.cursor = draft.len();
        shoot(name, 110, 30, &view);
    }
    let commands = [
        entry(
            "/sessions",
            "Browse recent sessions in this workspace (Ctrl+O)",
        ),
        entry(
            "/session",
            "Focus a session or attempt without continuing it",
        ),
        entry("/stop", "Stop an active session"),
        entry("/sidebar", "Toggle the task sidebar (Ctrl+B; F4 to focus)"),
        entry("/skills", "Inspect configured skills"),
        entry("/settings", "Show app settings"),
        entry("/save-project", "Save a completed quick chat as a project"),
    ];
    let mut view = base();
    view.transcript = &chat;
    view.prompt = "/s";
    view.cursor = 2;
    view.commands = &commands;
    view.command_selection = 3;
    view.command_palette_open = true;
    shoot("palette", 132, 34, &view);

    // Panels and overlays.
    let activity = "tool  list_dir completed\ntool  read_file completed\n\
                    approval  Allowed in this project\ngit status --short\n\
                    tool  grep completed\ndecision  approved request: run the full test suite\n\
                    tool  read_file failed\n\
                    Blocked: the model stopped responding after 120 s.";
    let mut view = base();
    view.transcript = &tools;
    view.plan = &plan;
    view.panel = info(InfoContent::Help);
    shoot("panel-help", 132, 44, &view);
    shoot("panel-help-small", 80, 24, &view);
    view.panel = info(InfoContent::Plan);
    shoot("panel-plan", 132, 30, &view);
    view.panel = info(InfoContent::Changes);
    shoot("panel-changes", 132, 44, &view);
    view.panel = info(InfoContent::Activity(activity));
    shoot("panel-activity", 132, 30, &view);

    let sessions = [
        ("just testing the harness", RunStatus::Running, 31),
        (
            "tidy the footer so the context meter is readable on a 132 column terminal",
            RunStatus::Completed,
            30,
        ),
        ("add a model and effort picker", RunStatus::Completed, 27),
        (
            "why does the approval card flicker when the sidebar is open?",
            RunStatus::Failed,
            22,
        ),
        ("seamless helper delegation", RunStatus::Paused, 19),
        (
            "review the shell tool confinement",
            RunStatus::Interrupted,
            12,
        ),
        ("scaffold the search tools", RunStatus::Stopped, 8),
    ];
    let menu = SessionMenu::fixture(&sessions, "");
    view.panel = Some(PanelView::Sessions(&menu));
    shoot("panel-sessions", 132, 30, &view);
    shoot("panel-sessions-narrow", 64, 24, &view);
    let filtered = SessionMenu::fixture(&sessions, "footer");
    view.panel = Some(PanelView::Sessions(&filtered));
    shoot("panel-sessions-filter", 132, 30, &view);

    let catalog = [
        (MODEL, Some(vec!["low", "medium", "high"]), Some(400_000)),
        (
            "gpt-5",
            Some(vec!["minimal", "low", "medium", "high"]),
            Some(400_000),
        ),
        ("gpt-5-mini", Some(vec!["low", "medium"]), Some(131_072)),
        ("claude-opus-4", None, Some(200_000)),
        ("deepseek-r2-coder-32b-instruct", None, Some(64_000)),
        ("tiny-local", Some(vec!["minimal", "low"]), None),
    ]
    .map(
        |(id, efforts, context_tokens)| crate::model::DiscoveredModel {
            id: id.to_owned(),
            effort_levels: efforts.map(|levels| levels.into_iter().map(str::to_owned).collect()),
            context_tokens,
        },
    );
    let pickers = [PickerFocus::Model, PickerFocus::Effort].map(|focus| {
        let mut picker = ModelPicker::open(
            MODEL,
            "low",
            Protocol::OpenAiResponses,
            Some("openrouter".to_owned()),
            focus,
        );
        picker.set_catalog(&catalog, CatalogState::Ready);
        picker
    });
    view.panel = Some(PanelView::Model(&pickers[0]));
    shoot("panel-model", 132, 30, &view);
    view.panel = Some(PanelView::Model(&pickers[1]));
    shoot("panel-model-effort", 132, 30, &view);
    let mut swarming = ModelPicker::open(
        MODEL,
        "low",
        Protocol::OpenAiResponses,
        Some("openrouter".to_owned()),
        PickerFocus::Effort,
    );
    swarming.set_catalog(&catalog, CatalogState::Ready);
    swarming.offer_swarm(false);
    swarming.key(crossterm::event::KeyEvent::from(
        crossterm::event::KeyCode::Tab,
    ));
    view.panel = Some(PanelView::Model(&swarming));
    shoot("panel-model-swarm", 132, 30, &view);
    let loading = ModelPicker::open(
        MODEL,
        "low",
        Protocol::OpenAiResponses,
        None,
        PickerFocus::Model,
    );
    view.panel = Some(PanelView::Model(&loading));
    shoot("panel-model-loading", 96, 24, &view);

    let roles = [
        entry("Assistant", "working"),
        entry("Explore", "running"),
        entry("Review", "on demand"),
    ];
    let details = format!(
        "{} - built-in helper\nRole    Explore (builtin-explore)\n\nStatus  running\n\
         Model   {MODEL}\nEffort  low\nAccess  Read-only\n\nLatest\n\
         Find every place the footer hints are built\n  read_file src/tui_view.rs\n  grep \"hints\" src/tui_view",
        crate::brand::NAME
    );
    view.panel = Some(PanelView::Team(TeamView {
        roles: &roles,
        selected: 1,
        details: &details,
        scroll: 0,
        delegated: true,
        helpers: true,
    }));
    shoot("panel-team", 132, 30, &view);
    shoot("panel-team-narrow", 64, 24, &view);

    // Approval cards.
    let shell = prompt(
        "Run this shell command?",
        "$ cargo test --bin rydex tui_view 2>&1 | tail -20\n\
         Purpose: Run the view tests after the footer change\nTime limit: 120 s",
    );
    let create = prompt(
        "Allow this file to be created?",
        "Target: src/tui_view/theme.rs\nProposed content:\n\
         \x20 + //! Colours shared by every view module.\n\x20 + \n\
         \x20 + use ratatui::style::Color;\n\x20 + \n\
         \x20 + pub(crate) const MUTED: Color = Color::Indexed(246);\n\
         \x20 + pub(crate) const BORDER: Color = Color::Indexed(240);",
    );
    let mut delegate = prompt(
        "Start these helpers?",
        "Reason: The footer is built in three modules; mapping them in parallel is faster.\n\
         Explore [src/tui_view]: Find every place the footer hints are built and list their width guards.\n\
         Explore: List the terminal widths the view tests cover.\n\
         Review [src/tui_view/status_strip.rs]: Review the metrics change for overflow at 60 columns.",
    );
    delegate.project_grant_available = false;
    let scrolling = prompt(
        "Allow this file to be replaced?",
        format!(
            "Target: src/tui_view/guide.rs\nProposed change:\n{}",
            (1..=60)
                .map(|row| match row % 5 {
                    0 => format!("  - const HINT_{row}: &str = \"old hint {row}\";"),
                    1 => format!("  + const HINT_{row}: &str = \"calmer hint {row}\";"),
                    _ => format!("    // context line {row} stays as it is"),
                })
                .collect::<Vec<_>>()
                .join("\n")
        ),
    );
    let edit = prompt("Allow this file edit?", EDIT_APPROVAL);
    let mut view = base();
    view.transcript = &chat[..8];
    view.plan = &plan;
    view.busy = true;
    view.elapsed_seconds = Some(23);
    for (name, card, choice, status, height) in [
        (
            "approval-shell",
            &shell,
            ApprovalChoice::Once,
            "needs approval · bash",
            34,
        ),
        (
            "approval-edit",
            &edit,
            ApprovalChoice::Session,
            "needs approval · edit_file",
            40,
        ),
        (
            "approval-create",
            &create,
            ApprovalChoice::Project,
            "needs approval · write_file",
            36,
        ),
        (
            "approval-delegate",
            &delegate,
            ApprovalChoice::Deny,
            "needs approval · delegate",
            34,
        ),
        (
            "approval-long",
            &scrolling,
            ApprovalChoice::Once,
            "needs approval · write_file",
            34,
        ),
    ] {
        view.approval = Some(card);
        view.approval_choice = Some(choice);
        view.status = status;
        shoot(name, 132, height, &view);
    }
    view.approval_scroll = 12;
    shoot("approval-long-scrolled", 132, 34, &view);
    view.approval_scroll = 0;
    view.approval = Some(&edit);
    view.status = "needs approval · edit_file";
    shoot("approval-small", 80, 24, &view);
    view.sidebar = rail(&helpers, None);
    shoot("approval-sidebar-wide", 150, 44, &view);
    shoot("approval-sidebar-narrow", 96, 40, &view);

    // The task rail.
    let mut view = base();
    view.transcript = &chat;
    view.plan = &plan;
    view.busy = true;
    view.spinner = Some(5);
    view.elapsed_seconds = Some(64);
    view.output_tokens = Some(5_400);
    view.status = "working";
    view.sidebar = rail(&[], None);
    shoot("sidebar-solo-wide", 150, 44, &view);
    shoot("sidebar-solo-narrow", 96, 40, &view);
    view.delegates = &delegates;
    view.sidebar = rail(&helpers, None);
    shoot("sidebar-helpers-wide", 150, 44, &view);
    shoot("sidebar-helpers-narrow", 96, 40, &view);
    view.sidebar = rail(&helpers, Some(0));
    shoot("sidebar-focused-wide", 150, 44, &view);
    shoot("sidebar-focused-narrow", 96, 40, &view);
    view.plain = true;
    shoot("sidebar-plain", 150, 44, &view);

    // A swarm: six helpers, some finished, with elapsed time and an estimate.
    let swarm = [
        SidebarTask {
            role: "Explore",
            title: "[src/workers.rs] Audit the Rust file src/workers.rs in the workspace root",
            outcome: "",
            brief: "Audit src/workers.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Active,
            depth: 1,
            target: "src/workers.rs",
            seconds: Some(46),
            activity: "reading src/workers.rs",
        },
        SidebarTask {
            role: "Explore",
            title: "[src/budget.rs] Audit the Rust file src/budget.rs in the workspace root",
            outcome: "Tracks spend against a shared cap; riskiest: reserve and tighten",
            brief: "Audit src/budget.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Done,
            depth: 1,
            target: "src/budget.rs",
            seconds: Some(31),
            activity: "",
        },
        SidebarTask {
            role: "Explore",
            title: "[src/permissions.rs] Audit the Rust file src/permissions.rs in the workspace root",
            outcome: "",
            brief: "Audit src/permissions.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Active,
            depth: 1,
            target: "src/permissions.rs",
            seconds: Some(46),
            activity: "searching fn evaluate_",
        },
        SidebarTask {
            role: "Explore",
            title: "[src/run_store.rs] Audit the Rust file src/run_store.rs in the workspace root",
            outcome: "Owns attempt records and owner locks; riskiest: start and read_meta",
            brief: "Audit src/run_store.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Done,
            depth: 1,
            target: "src/run_store.rs",
            seconds: Some(38),
            activity: "",
        },
        SidebarTask {
            role: "Explore",
            title: "[src/agent.rs] Audit the Rust file src/agent.rs in the workspace root",
            outcome: "",
            brief: "Audit src/agent.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Active,
            depth: 1,
            target: "src/agent.rs",
            seconds: Some(46),
            activity: "reading src/agent.rs",
        },
        SidebarTask {
            role: "Explore",
            title: "[src/tools.rs] Audit the Rust file src/tools.rs in the workspace root",
            outcome: "The provider returned 429 twice",
            brief: "Audit src/tools.rs: say what it does and name its two riskiest functions.",
            status: SidebarTaskStatus::Failed,
            depth: 1,
            target: "src/tools.rs",
            seconds: Some(12),
            activity: "",
        },
    ];
    let swarm_rail = SidebarView {
        active_role: Some("Explore"),
        tasks: &swarm,
        focused: false,
        focused_task: None,
        focused_plan_step: None,
        scroll: 0,
        elapsed_seconds: Some(46),
        eta_seconds: Some(20),
    };
    let mut view = base();
    view.transcript = &chat[..3];
    view.busy = true;
    view.spinner = Some(5);
    view.elapsed_seconds = Some(46);
    view.output_tokens = Some(2_400);
    view.status = "waiting for helpers 3/6 · ~20s left";
    view.swarm = true;
    view.delegates = &[("Explore", 3)];
    view.sidebar = Some(swarm_rail);
    shoot("swarm-rail-wide", 150, 36, &view);
    shoot("swarm-rail-narrow", 96, 30, &view);
}
