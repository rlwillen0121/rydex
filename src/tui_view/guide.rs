//! Keyboard help and plan summaries for the terminal view.

use crate::agent::{PlanStep, StepStatus};
use ratatui::text::{Line, Span};

use super::{MUTED, TEXT, accent, foreground, sanitize_terminal, strong};

/// Widest usage text that shares the aligned key column of the help panel.
const MAX_KEY_COLUMN: usize = 26;

/// Format the keyboard controls and commands registered by the TUI.
pub(super) fn help(width: u16, plain: bool) -> Vec<Line<'static>> {
    let mut sections: Vec<(&str, Vec<(&str, &str)>)> = vec![(
        "Panels",
        vec![
            ("Ctrl+O", "Browse saved sessions"),
            ("Ctrl+T", "Open the agent team"),
            ("Ctrl+B", "Show or hide the task sidebar"),
            ("F4", "Focus the sidebar or return to the composer"),
            ("Ctrl+L", "Inspect recent activity"),
            ("F1", "Open keyboard help"),
            ("Esc", "Close the panel"),
        ],
    )];
    sections.push((
        "Modes for the next message",
        vec![
            (
                "Shift+Tab",
                "Switch permission mode: Read Only, Ask, Auto, Yolo",
            ),
            ("F2", "Choose a model"),
            ("F3", "Change reasoning effort; Tab there toggles swarm"),
            ("F5", "Swarm mode: fan work out to many parallel helpers"),
        ],
    ));
    sections.push((
        "While the assistant works",
        vec![
            (
                "Enter",
                "Queue a message to steer it after the current step",
            ),
            ("Enter again", "Interrupt the step and send the message now"),
            ("Esc", "Take a queued message back, or stop the work"),
        ],
    ));
    sections.push((
        "Edit the draft",
        vec![
            ("Enter", "Send a message or select a command"),
            ("!command", "Execute in your terminal"),
            ("!", "Open a shell in this checkout"),
            ("Tab", "Complete the selected command"),
            ("Alt/Shift+Enter, Ctrl+J", "Insert a line break"),
            ("Left / Right", "Move the cursor"),
            ("Home / End", "Move to the start or end of the draft"),
            ("Ctrl+A / Ctrl+E", "Move to the start or end of the line"),
            ("Ctrl+U / Ctrl+K", "Delete to the start or end of the line"),
            ("Ctrl+W", "Delete the previous word"),
            ("Alt+B / Alt+F", "Move by one word"),
            ("Backspace / Delete", "Delete before or after the cursor"),
            ("Ctrl+C", "Clear the draft, or quit if it is empty"),
            ("Ctrl+D", "Quit"),
        ],
    ));
    sections.push((
        "Transcript and panel navigation",
        vec![
            ("Up / Down", "Browse commands, history, or panel items"),
            (
                "PgUp / PgDn",
                "Scroll the transcript or page through a panel",
            ),
            ("Ctrl+End", "Jump to the latest transcript message"),
        ],
    ));
    sections.push((
        "Live approvals",
        vec![
            ("Ctrl+Y", "Allow this tool call once"),
            ("1 / 2 / 3 / 4", "Choose once, session, project, or deny"),
            ("Ctrl+N", "Deny this tool call"),
            ("Esc", "Stop the active session"),
        ],
    ));

    let commands: Vec<_> = crate::tui::command_guide().collect();
    if !commands.is_empty() {
        sections.push(("Commands", commands));
    }
    // One key column for every section keeps descriptions aligned; keys too
    // long for it stack above their description instead.
    let key_width = sections
        .iter()
        .flat_map(|(_, entries)| entries.iter())
        .map(|(usage, _)| Line::from(*usage).width())
        .filter(|width| *width <= MAX_KEY_COLUMN)
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (title, entries) in &sections {
        append_section(&mut lines, title, entries, key_width, width, plain);
    }
    lines
}

/// Format completion progress and steps in their original order.
pub(super) fn plan(
    steps: &[PlanStep],
    status: &str,
    _width: u16,
    plain: bool,
) -> Vec<Line<'static>> {
    if steps.is_empty() {
        return vec![Line::styled("No plan steps yet.", foreground(MUTED, plain))];
    }

    let total = steps.len();
    let done = steps
        .iter()
        .filter(|step| step.status == StepStatus::Done)
        .count();
    let progress_tone = if done == total { accent() } else { TEXT };
    let mut lines = vec![Line::styled(
        format!("{done} of {total} complete"),
        strong(progress_tone, plain),
    )];

    // The same glyphs as the task rail; unfinished and paused work says so.
    for step in steps {
        let label = crate::tui::plan_step_label(step, status);
        let (glyph, tone) = match (label, plain) {
            ("done", false) => ("✓ ", super::transcript::DIFF_GREEN),
            ("done", true) => ("+ ", TEXT),
            ("working", false) => ("◐ ", accent()),
            ("working", true) => ("* ", TEXT),
            ("unfinished" | "paused", false) => ("◐ ", MUTED),
            ("unfinished" | "paused", true) => ("* ", TEXT),
            (_, false) => ("○ ", MUTED),
            (_, true) => ("o ", TEXT),
        };
        let task = sanitize_terminal(&step.task).replace('\n', " ");
        let task_tone = if label == "done" { MUTED } else { TEXT };
        let mut spans = vec![
            Span::styled(glyph, foreground(tone, plain)),
            Span::styled(task, foreground(task_tone, plain)),
        ];
        if matches!(label, "unfinished" | "paused") {
            spans.push(Span::styled(
                format!(" ({label})"),
                foreground(MUTED, plain),
            ));
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn append_section(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    entries: &[(&str, &str)],
    key_width: usize,
    width: u16,
    plain: bool,
) {
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    lines.push(Line::styled(title.to_owned(), strong(TEXT, plain)));
    let wide = usize::from(width) >= key_width + 3 + 20;

    for (usage, description) in entries {
        let usage = sanitize_terminal(usage);
        let description = sanitize_terminal(description).replace('\n', " ");
        if wide && Line::from(usage.as_str()).width() <= key_width {
            lines.push(Line::from(vec![
                Span::styled(format!("{usage:<key_width$}"), strong(TEXT, plain)),
                Span::raw("   "),
                Span::styled(description, foreground(MUTED, plain)),
            ]));
        } else {
            lines.push(Line::styled(usage, strong(TEXT, plain)));
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(description, foreground(MUTED, plain)),
            ]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect()
    }

    #[test]
    fn narrow_help_separates_usage_from_its_description() {
        let lines = text(&help(30, true));
        let command = lines
            .iter()
            .position(|line| line == "/session <session-id|A<n>>")
            .unwrap();
        assert!(lines[command + 1].starts_with("  Focus a session"));
        assert!(lines.iter().any(|line| line.contains("Ctrl+Y")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Allow this tool call once"))
        );
    }

    #[test]
    fn wide_help_aligns_command_columns_and_plain_mode_has_no_color() {
        let lines = help(100, true);
        let text = text(&lines);
        let help = text.iter().find(|line| line.starts_with("/help")).unwrap();
        let session = text
            .iter()
            .find(|line| line.starts_with("/session "))
            .unwrap();
        assert_eq!(
            help.find("Open keyboard help"),
            session.find("Focus a session")
        );
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg.is_none())
        );
    }

    #[test]
    fn plan_preserves_order_and_marks_interrupted_work_unfinished() {
        let steps = [
            PlanStep {
                task: "first".into(),
                status: StepStatus::Done,
            },
            PlanStep {
                task: "current task".into(),
                status: StepStatus::InProgress,
            },
            PlanStep {
                task: "last".into(),
                status: StepStatus::Pending,
            },
        ];
        let lines = text(&plan(&steps, "stopped", 80, true));
        assert!(lines[0].contains("1 of 3 complete"));
        let contents = lines.join("\n");
        assert!(contents.find("first").unwrap() < contents.find("current task").unwrap());
        assert!(contents.find("current task").unwrap() < contents.find("last").unwrap());
        assert!(contents.contains("current task (unfinished)"));
        assert!(contents.contains("o last"));
        assert!(contents.contains("+ first"));
    }

    #[test]
    fn help_titles_are_not_accent_and_plan_progress_is_accent_only_when_done() {
        let lines = help(80, false);
        assert_eq!(lines[0].style.fg, Some(TEXT));
        let step = |status| PlanStep {
            task: "t".into(),
            status,
        };
        let partial = plan(
            &[step(StepStatus::Done), step(StepStatus::Pending)],
            "",
            80,
            false,
        );
        assert_eq!(partial[0].style.fg, Some(TEXT));
        let all = plan(&[step(StepStatus::Done)], "", 80, false);
        assert_eq!(all[0].style.fg, Some(accent()));
    }

    #[test]
    fn help_descriptions_share_one_column_across_sections() {
        let lines = text(&help(120, true));
        let columns: Vec<_> = ["Ctrl+O", "Enter  ", "Up / Down", "Ctrl+Y"]
            .iter()
            .map(|key| {
                let row = lines.iter().find(|line| line.starts_with(key)).unwrap();
                row.find("   ")
                    .map(|at| at + row[at..].find(|c| c != ' ').unwrap())
            })
            .collect();
        assert!(
            columns.windows(2).all(|pair| pair[0] == pair[1]),
            "{columns:?}"
        );
    }

    #[test]
    fn plain_help_and_plan_carry_no_colour() {
        let step = PlanStep {
            task: "t".into(),
            status: StepStatus::Done,
        };
        for lines in [help(80, true), plan(&[step], "", 80, true)] {
            for line in &lines {
                assert_eq!(line.style.fg, None);
                assert!(line.spans.iter().all(|span| span.style.fg.is_none()));
            }
        }
    }

    #[test]
    fn help_key_labels_are_text_not_accent() {
        let lines = help(120, false);
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| span.style.fg != Some(accent()))
        );
    }
}
