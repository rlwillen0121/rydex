//! Keyboard help and plan summaries for the terminal view.

use crate::agent::{PlanStep, StepStatus};
use ratatui::text::{Line, Span};

use super::{MUTED, TEXT, WARNING, accent, foreground, sanitize_terminal, strong};

/// Format the keyboard controls and commands registered by the TUI.
pub(super) fn help(width: u16, plain: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    append_section(
        &mut lines,
        "Panels",
        &[
            ("Ctrl+O", "Browse saved sessions"),
            ("Ctrl+T", "Open the agent team"),
            ("Ctrl+B", "Show or hide the task sidebar"),
            ("Shift+Tab", "Focus the sidebar or return to the composer"),
            ("Ctrl+L", "Inspect recent activity"),
            ("F1", "Open keyboard help"),
            ("F2", "Choose a model for the next message"),
            ("F3", "Change reasoning effort for the next message"),
            ("Esc", "Close the panel"),
        ],
        width,
        plain,
    );
    append_section(
        &mut lines,
        "Edit the draft",
        &[
            ("Enter", "Send a message or select a command"),
            ("!command", "Execute in your terminal"),
            ("!", "Open a shell in this checkout"),
            ("Tab", "Complete the selected command"),
            ("Alt+Enter / Shift+Enter / Ctrl+J", "Insert a line break"),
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
        width,
        plain,
    );
    append_section(
        &mut lines,
        "Transcript and panel navigation",
        &[
            ("Up / Down", "Browse commands, history, or panel items"),
            (
                "PgUp / PgDn",
                "Scroll the transcript or page through a panel",
            ),
            ("Ctrl+End", "Jump to the latest transcript message"),
        ],
        width,
        plain,
    );
    append_section(
        &mut lines,
        "Live approvals",
        &[
            ("Ctrl+Y", "Allow this tool call once"),
            ("1 / 2 / 3 / 4", "Choose once, session, project, or deny"),
            ("Ctrl+N", "Deny this tool call"),
            ("Esc", "Stop the active session"),
        ],
        width,
        plain,
    );

    let commands: Vec<_> = crate::tui::command_guide().collect();
    if !commands.is_empty() {
        append_section(&mut lines, "Commands", &commands, width, plain);
    }
    lines
}

/// Format completion progress and steps in their original order.
pub(super) fn plan(
    steps: &[PlanStep],
    status: &str,
    width: u16,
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
    let progress_tone = if done == total { accent() } else { MUTED };
    let mut lines = vec![Line::styled(
        format!("{done} of {total} complete"),
        strong(progress_tone, plain),
    )];

    let labels: Vec<_> = steps
        .iter()
        .map(|step| crate::tui::plan_step_label(step, status))
        .collect();
    let label_width = labels.iter().map(|label| label.len()).max().unwrap_or(0);
    let inline = usize::from(width) >= label_width + 4 + 18;
    for (step, label) in steps.iter().zip(labels) {
        let tone = match label {
            "done" | "working" => accent(),
            "unfinished" => WARNING,
            _ => MUTED,
        };
        let task = sanitize_terminal(&step.task).replace('\n', " ");
        if inline {
            let badge = format!("[{label}]");
            let badge_width = label_width + 2;
            lines.push(Line::from(vec![
                Span::styled(format!("{badge:<badge_width$}"), strong(tone, plain)),
                Span::raw("  "),
                Span::styled(task, foreground(TEXT, plain)),
            ]));
        } else {
            lines.push(Line::styled(format!("[{label}]"), strong(tone, plain)));
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(task, foreground(TEXT, plain)),
            ]));
        }
    }
    lines
}

fn append_section(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    entries: &[(&str, &str)],
    width: u16,
    plain: bool,
) {
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    lines.push(Line::styled(title.to_owned(), strong(accent(), plain)));
    let usage_width = entries
        .iter()
        .map(|(usage, _)| Line::from(*usage).width())
        .max()
        .unwrap_or(0);
    let wide = usize::from(width) >= usage_width + 3 + 20;

    for (usage, description) in entries {
        let usage = sanitize_terminal(usage);
        let description = sanitize_terminal(description).replace('\n', " ");
        if wide {
            lines.push(Line::from(vec![
                Span::styled(format!("{usage:<usage_width$}"), strong(accent(), plain)),
                Span::raw("   "),
                Span::styled(description, foreground(TEXT, plain)),
            ]));
        } else {
            lines.push(Line::styled(usage, strong(accent(), plain)));
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(description, foreground(TEXT, plain)),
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
        assert!(contents.contains("[unfinished]"));
        assert!(contents.contains("[pending]"));
    }
}
