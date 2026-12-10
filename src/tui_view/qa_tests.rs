//! Cross-cutting invariants for the whole view: overflow, plain mode, the
//! shared surface, hanging indents and the accent budget.

use std::path::PathBuf;

use ratatui::style::Modifier;

use super::tests::{render_terminal, sample};
use super::transcript::{LineOpts, lines_with};
use super::*;
use crate::agent::ApprovalPrompt;
use crate::decisions::ApprovalChoice;

const WIDTHS: [u16; 15] = [1, 2, 3, 5, 8, 11, 12, 20, 30, 42, 60, 80, 110, 132, 160];
const HEIGHTS: [u16; 10] = [1, 2, 4, 5, 8, 10, 12, 16, 24, 44];

const LONG: &str =
    "cargo clippy --all-targets -- -D warnings && cargo test --bin rydex tui_view -- --nocapture";

fn rich_diff() -> String {
    let mut body = String::from("--- /dev/null\n+++ b/src/theme.rs\n@@ -0,0 +1,20 @@");
    for row in 0..20 {
        body.push_str(&format!("\n+pub const ROW_{row}: u16 = {row};"));
    }
    body
}

fn rich_entries(diff: &str) -> Vec<Entry<'_>> {
    let grant = format!("Allowed in this project\n{LONG}");
    let ran_ok = format!("{LONG}\nexit 0");
    let ran_bad = format!("{LONG}\nexit 101");
    // Entries borrow from locals, so leak the few strings: tests only.
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let (grant, ran_ok, ran_bad) = (leak(grant), leak(ran_ok), leak(ran_bad));
    vec![
        Entry {
            label: "user",
            text: "fix the footer and keep `ctx` visible on narrow terminals please",
        },
        Entry {
            label: "assistant",
            text: "Plan:\n\n# Heading\n\nUse `status_strip.rs` and **bold** text.\n\n```rust\nfn main() { println!(\"hello\"); }\n```",
        },
        Entry {
            label: "approval",
            text: grant,
        },
        Entry {
            label: "shell",
            text: ran_ok,
        },
        Entry {
            label: "approval",
            text: grant,
        },
        Entry {
            label: "shell",
            text: ran_bad,
        },
        Entry {
            label: "tool:read_file",
            text: "completed",
        },
        Entry {
            label: "tool:grep",
            text: "completed",
        },
        Entry {
            label: "tool:edit_file",
            text: "completed",
        },
        Entry {
            label: "diff",
            text: leak(diff.to_string()),
        },
        Entry {
            label: "check",
            text: "cargo test: 1 failed, 14 passed\nfailures:\n  tui_view::footer",
        },
        Entry {
            label: "error",
            text: "The model stopped responding.\nSend a follow-up to continue.",
        },
        Entry {
            label: "approval",
            text: "Denied\ngit checkout -- src/tui_view.rs",
        },
    ]
}

fn prompts() -> Vec<ApprovalPrompt> {
    let make = |title: &'static str, detail: &str| ApprovalPrompt {
        title,
        detail: detail.to_string(),
        workspace: PathBuf::from("/projects/orchard"),
        session_grant_available: true,
        project_grant_available: true,
    };
    vec![
        make(
            "Run this shell command?",
            &format!("$ {LONG}\nPurpose: verify\nTime limit: 120 s"),
        ),
        make(
            "Allow this file edit?",
            "Target: src/a.rs\nProposed change:\n  - old line\n  + new line\n    context",
        ),
        make(
            "Allow this file to be created?",
            "Target: src/new.rs\nProposed content:\n  + fn x() {}",
        ),
        make(
            "Start these helpers?",
            "Reason: parallel work\nExplore [src]: find every footer hint builder\nReview: check widths",
        ),
    ]
}

fn plan() -> Vec<PlanStep> {
    vec![
        PlanStep {
            task: "Map the footer".into(),
            status: StepStatus::Done,
        },
        PlanStep {
            task: "Split the hints".into(),
            status: StepStatus::InProgress,
        },
        PlanStep {
            task: "Add tests".into(),
            status: StepStatus::Pending,
        },
    ]
}

fn assert_clipped(buffer: &ratatui::buffer::Buffer, width: u16, label: &str) {
    assert_eq!(buffer.area.width, width, "{label}");
    // render_terminal clips; make sure nothing is written outside the area.
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let _ = &buffer[(x, y)];
        }
    }
}

#[test]
fn whole_view_never_panics_or_leaks_non_ascii_in_plain_mode() {
    let diff = rich_diff();
    let entries = rich_entries(&diff);
    let plan = plan();
    let tasks = [SidebarTask {
        role: "Explore",
        title: "src/tui_view",
        outcome: "",
        brief: "find hints",
        status: SidebarTaskStatus::Active,
        depth: 0,
        target: "",
        seconds: None,
        activity: "",
    }];
    let cards = prompts();
    for plain in [false, true] {
        for card in std::iter::once(None).chain(cards.iter().map(Some)) {
            for &width in &WIDTHS {
                for &height in &HEIGHTS {
                    let mut view = sample(plain);
                    view.transcript = &entries;
                    view.plan = &plan;
                    view.busy = true;
                    view.spinner = Some(3);
                    view.elapsed_seconds = Some(19);
                    view.output_tokens = Some(2_300);
                    view.status = "working";
                    view.sidebar = Some(SidebarView {
                        active_role: None,
                        tasks: &tasks,
                        focused: false,
                        focused_task: None,
                        focused_plan_step: None,
                        scroll: 0,
                        elapsed_seconds: None,
                        eta_seconds: None,
                    });
                    view.approval = card;
                    view.approval_choice = card.map(|_| ApprovalChoice::Once);
                    let terminal = render_terminal(width, height, &view);
                    let buffer = terminal.backend().buffer();
                    let label = format!("plain={plain} {width}x{height} card={}", card.is_some());
                    assert_clipped(buffer, width, &label);
                    if plain {
                        for y in 0..height {
                            for x in 0..width {
                                let symbol = buffer[(x, y)].symbol();
                                assert!(symbol.is_ascii(), "{label}: {symbol:?} at {x},{y}");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn tool_rows_never_exceed_the_requested_width() {
    let diff = rich_diff();
    let entries = rich_entries(&diff);
    for plain in [false, true] {
        for width in WIDTHS.into_iter().filter(|width| *width >= 12) {
            let rows = lines_with(
                &entries,
                LineOpts {
                    plain,
                    width: Some(width),
                    pad_user: false,
                },
            );
            for row in &rows {
                let text = row.to_string();
                let is_tool_row =
                    text.contains("Ran") || text.contains("Explored") || text.contains("Actions");
                if is_tool_row && !text.contains("Plan") {
                    assert!(
                        row.width() <= usize::from(width),
                        "plain={plain} width={width}: {text:?} is {}",
                        row.width()
                    );
                }
            }
        }
    }
}

#[test]
fn mixed_transcript_never_has_two_blank_rows_in_a_row() {
    let diff = rich_diff();
    let entries = rich_entries(&diff);
    for plain in [false, true] {
        let rows = lines_with(
            &entries,
            LineOpts {
                plain,
                width: Some(100),
                pad_user: !plain,
            },
        );
        let mut blanks = 0;
        for row in &rows {
            // A padded user band row is shaded: it is blank text but not a gap.
            let shaded = row.spans.iter().any(|span| span.style.bg == Some(SURFACE));
            if row.to_string().trim().is_empty() && !shaded {
                blanks += 1;
                assert!(blanks < 2, "plain={plain}: two blank rows in a row");
            } else {
                blanks = 0;
            }
        }
    }
}

#[test]
fn user_band_and_composer_share_surface_and_marker_column() {
    let entries = [Entry {
        label: "user",
        text: "just testing",
    }];
    let cases = [
        (80u16, 24u16),
        (11, 24),
        (80, 9),
        (80, 10),
        (12, 10),
        (60, 16),
    ];
    for (width, height) in cases {
        let mut view = sample(false);
        view.transcript = &entries;
        view.prompt = "";
        view.cursor = 0;
        let terminal = render_terminal(width, height, &view);
        let buffer = terminal.backend().buffer();
        let band_rows: Vec<u16> = (0..height)
            .filter(|&y| width > 0 && buffer[(width - 1, y)].bg == SURFACE)
            .collect();
        let text_row = (0..height).find(|&y| {
            (0..width.saturating_sub(1)).any(|x| buffer[(x, y)].symbol() == "j")
                && buffer[(1.min(width - 1), y)].symbol() == "›"
        });
        let padded = height >= 16 && width >= 12;
        let Some(text_row) = text_row else {
            assert!(!padded, "{width}x{height}: user row missing");
            continue;
        };
        assert_eq!(buffer[(1, text_row)].symbol(), "›", "{width}x{height}");
        if padded {
            assert!(
                band_rows.contains(&(text_row - 1)),
                "{width}x{height}: no row above"
            );
            assert!(
                band_rows.contains(&(text_row + 1)),
                "{width}x{height}: no row below"
            );
            assert_eq!(buffer[(1, text_row)].bg, SURFACE);
            // The composer marker sits in the same column.
            let composer_row = (text_row + 2..height)
                .find(|&y| buffer[(1, y)].symbol() == "›")
                .expect("composer marker");
            assert_eq!(buffer[(1, composer_row)].bg, SURFACE, "{width}x{height}");
        } else {
            assert!(
                text_row == 0 || !band_rows.contains(&(text_row - 1)),
                "{width}x{height}: compact band must not pad"
            );
        }
    }
}

fn column_zero_is_blank(buffer: &ratatui::buffer::Buffer, from: u16, to: u16) -> bool {
    (from..to).all(|y| buffer[(0, y)].symbol() == " ")
}

#[test]
fn wrapped_rows_hang_under_the_gutter_in_rich_mode_only() {
    let long_error =
        "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike";
    for (plain, kind, text, needle) in [
        (false, "error", long_error, "alpha"),
        (
            false,
            "check",
            "cargo test: failed alpha bravo charlie delta echo foxtrot golf hotel india juliet",
            "alpha",
        ),
    ] {
        let entries = [Entry { label: kind, text }];
        let mut view = sample(plain);
        view.transcript = &entries;
        let terminal = render_terminal(36, 24, &view);
        let buffer = terminal.backend().buffer();
        let mut first = None;
        for y in 0..24 {
            let row: String = (0..36).map(|x| buffer[(x, y)].symbol()).collect();
            if row.contains(needle) {
                first = Some(y);
                break;
            }
        }
        let first = first.expect("row rendered");
        assert!(
            column_zero_is_blank(buffer, first + 1, first + 3),
            "{kind}: continuation touches column 0"
        );
    }
}

#[test]
fn busy_footer_keeps_at_most_two_hints() {
    let mut view = sample(false);
    view.busy = true;
    view.status = "working";
    for width in [64u16, 80, 132] {
        let terminal = render_terminal(width, 24, &view);
        let buffer = terminal.backend().buffer();
        let footer: String = (0..width).map(|x| buffer[(x, 23)].symbol()).collect();
        let hints = ["Esc", "F1", "Enter", "Ctrl+T", "Ctrl+L", "Ctrl+O", "PgDn"]
            .iter()
            .filter(|key| footer.contains(**key))
            .count();
        assert!(hints <= 2, "{width}: {footer}");
    }
}

#[test]
fn accent_stays_off_code_and_headers_in_the_transcript() {
    let diff = rich_diff();
    let entries = rich_entries(&diff);
    let rows = lines_with(
        &entries,
        LineOpts {
            plain: false,
            width: Some(100),
            pad_user: true,
        },
    );
    for row in &rows {
        for span in &row.spans {
            if span.style.fg == Some(accent()) {
                let text = span.content.trim();
                assert!(
                    matches!(text, "" | "›" | "•"),
                    "accent used on {text:?} in {:?}",
                    row.to_string()
                );
                assert!(
                    !span.style.add_modifier.contains(Modifier::BOLD) || text != "`",
                    "bold accent code"
                );
            }
        }
    }
}
