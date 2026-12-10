//! Compact team and plan rail for active sessions.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph, Wrap};

use crate::agent::{PlanStep, StepStatus};

use super::{
    BORDER, MUTED, SidebarTask, SidebarTaskStatus, SidebarView, TEXT, WARNING, accent, foreground,
    sanitize_terminal, strong,
};

const WIDE_RAIL_MIN: u16 = 110;
const RAIL_MIN_WIDTH: u16 = 28;
const RAIL_MAX_WIDTH: u16 = 38;
const MAIN_MIN_WIDTH: u16 = 54;
const MAX_SUMMARY_WIDTH: usize = 220;

const DONE: Color = Color::Rgb(126, 218, 145);
const FOCUS_BG: Color = Color::Indexed(236);

/// Rows a stacked (narrow-screen) rail needs, including its rules.
pub(super) fn stacked_rows(sidebar: &SidebarView<'_>, plan: &[PlanStep], lead_role: &str) -> u16 {
    let lines = content_lines(sidebar, plan, lead_role, u16::MAX, true, true).len();
    (lines.min(5) as u16).saturating_add(2)
}

/// Return `(transcript area, rail area, stacked)` for the active body. A
/// stacked rail takes at most `stacked_rows` rows.
pub(super) fn split_body(area: Rect, stacked_rows: u16) -> (Rect, Option<Rect>, bool) {
    if area.width >= WIDE_RAIL_MIN {
        let proportional = (u32::from(area.width) * 34 / 100) as u16;
        let rail_width = proportional.clamp(RAIL_MIN_WIDTH, RAIL_MAX_WIDTH);
        let panes = Layout::horizontal([
            Constraint::Min(MAIN_MIN_WIDTH),
            Constraint::Length(1),
            Constraint::Length(rail_width),
        ])
        .split(area);
        (panes[0], Some(panes[2]), false)
    } else if area.height >= 2 {
        let rail_height = area.height.saturating_sub(1).min(stacked_rows).clamp(1, 7);
        let panes =
            Layout::vertical([Constraint::Length(rail_height), Constraint::Min(1)]).split(area);
        (panes[1], Some(panes[0]), true)
    } else {
        (area, None, true)
    }
}

pub(super) fn draw(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    sidebar: &SidebarView<'_>,
    plan: &[PlanStep],
    lead_role: &str,
    plain: bool,
    stacked: bool,
) -> u16 {
    if area.is_empty() {
        return 0;
    }

    let compact = stacked || area.height < 12;
    let border = if sidebar.focused { accent() } else { BORDER };
    let borders = if plain {
        Borders::NONE
    } else if stacked {
        Borders::TOP | Borders::BOTTOM
    } else {
        Borders::LEFT
    };
    let block = Block::default()
        .borders(borders)
        .border_style(foreground(border, plain))
        .padding(if stacked {
            Padding::horizontal(0)
        } else {
            Padding::horizontal(1)
        });
    let inner = block.inner(area);
    if inner.is_empty() {
        frame.render_widget(block, area);
        return 0;
    }

    let lines = content_lines(sidebar, plan, lead_role, inner.width, plain, compact);
    let width = inner.width.max(1);
    let focused_line = lines
        .iter()
        .position(|line| line.style.bg == Some(FOCUS_BG))
        .map(|index| {
            Paragraph::new(lines[..index].to_vec())
                .wrap(Wrap { trim: false })
                .line_count(width)
                .min(usize::from(u16::MAX)) as u16
        });
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let line_count = paragraph.line_count(width);
    let limit = super::scroll_limit(line_count, inner.height);
    let mut scroll = sidebar.scroll.min(limit);
    if let Some(focused_line) = focused_line {
        if focused_line < scroll {
            scroll = focused_line;
        } else if focused_line >= scroll.saturating_add(inner.height) {
            scroll = focused_line.saturating_add(1).saturating_sub(inner.height);
        }
        scroll = scroll.min(limit);
    }
    frame.render_widget(paragraph.scroll((scroll, 0)).block(block), area);
    limit
}

fn content_lines(
    sidebar: &SidebarView<'_>,
    plan: &[PlanStep],
    lead_role: &str,
    width: u16,
    plain: bool,
    compact: bool,
) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let task_count = sidebar.tasks.len();
    let finished = sidebar
        .tasks
        .iter()
        .filter(|task| task.status != SidebarTaskStatus::Active)
        .count();
    lines.push(agents_heading(sidebar, finished, width, plain));
    if task_count > 0 {
        lines.push(progress_bar(sidebar.tasks, width, plain));
    }
    // A short rail with helpers and no selection: one row per helper, live
    // ones first, then the plan's current step if there is a plan.
    if compact && task_count > 0 && !sidebar.focused {
        let dot = if plain { " - " } else { " · " };
        // Five rows in all: leave one for "+N more" or the plan step.
        let rows = if plan.is_empty() && task_count <= 3 {
            3
        } else {
            2
        };
        for task in sidebar.tasks.iter().take(rows) {
            let detail = if task.activity.is_empty() {
                task.outcome
            } else {
                task.activity
            };
            let subject = match (task.target.is_empty(), detail.is_empty()) {
                (false, false) => format!("{}{dot}{detail}", task.target),
                (false, true) => task.target.to_owned(),
                (true, false) => detail.to_owned(),
                (true, true) => task.title.to_owned(),
            };
            let row = SidebarTask {
                target: &bounded_summary(&subject, plain),
                depth: 0,
                ..*task
            };
            lines.push(task_heading(&row, width, plain, false));
        }
        if task_count > rows && plan.is_empty() {
            lines.push(Line::styled(
                format!("  +{} more (Ctrl+T shows all)", task_count - rows),
                foreground(MUTED, plain),
            ));
        }
        if let Some(step) = plan
            .iter()
            .find(|step| step.status == StepStatus::InProgress)
            .or_else(|| plan.iter().find(|step| step.status == StepStatus::Pending))
        {
            lines.extend(plan_step_lines(step, width, plain, true, false));
        }
        return lines;
    }

    // A stacked rail is short: a solo lead is already implied by "solo".
    let lead_implied = compact
        && task_count == 0
        && !sidebar.focused
        && sidebar.active_role.is_none_or(|role| role == lead_role);
    if !lead_implied {
        lines.push(lead_line(
            lead_role,
            width,
            plain,
            sidebar.focused
                && sidebar.focused_task.is_none()
                && sidebar.focused_plan_step.is_none(),
        ));
    }

    // The task rows below already show who is working.
    let listed = task_count > 0 && !compact;
    if let Some(role) = sidebar
        .active_role
        .filter(|role| *role != lead_role && !listed)
    {
        lines.push(active_role_line(
            role,
            width,
            plain,
            sidebar.focused
                && sidebar.focused_task.is_none()
                && sidebar.focused_plan_step.is_none(),
        ));
    }

    if compact {
        let done = plan
            .iter()
            .filter(|step| step.status == StepStatus::Done)
            .count();
        if let Some((index, task)) = focused_task(sidebar).or_else(|| {
            sidebar
                .tasks
                .iter()
                .enumerate()
                .find(|(_, task)| task.status == SidebarTaskStatus::Active)
                .or_else(|| sidebar.tasks.iter().enumerate().next())
        }) {
            lines.push(task_compact_line(
                task,
                &bounded_summary(task.title, plain),
                width,
                plain,
                sidebar.focused && sidebar.focused_task == Some(index),
            ));
        }
        lines.push(plan_count_line(done, plan.len(), plain));
        let current_index = plan
            .iter()
            .position(|step| step.status == StepStatus::InProgress)
            .or_else(|| {
                plan.iter()
                    .position(|step| step.status == StepStatus::Pending)
            });
        let selected_step = sidebar
            .focused_plan_step
            .and_then(|index| plan.get(index).map(|step| (index, step)))
            .or_else(|| current_index.and_then(|index| plan.get(index).map(|step| (index, step))));
        if let Some((index, step)) = selected_step {
            lines.extend(plan_step_lines(
                step,
                width,
                plain,
                true,
                sidebar.focused && sidebar.focused_plan_step == Some(index),
            ));
        }
        return lines;
    }

    if task_count > 0 {
        for (index, task) in sidebar.tasks.iter().enumerate() {
            let focused = sidebar.focused && sidebar.focused_task == Some(index);
            if index == 0 || focused {
                lines.push(Line::default());
            }
            lines.push(task_heading(task, width, plain, focused));
            let indent = "  ".repeat(task.depth.clamp(1, 4) + 1);
            if !focused {
                // One quiet row: what a live task is doing right now, or
                // what a finished one found; its goal until either exists.
                let goal = task
                    .title
                    .strip_prefix(&format!("[{}] ", task.target))
                    .unwrap_or(task.title);
                let (text, tone) = if !task.activity.is_empty() {
                    (task.activity, MUTED)
                } else if !task.outcome.is_empty() {
                    (task.outcome, outcome_color(task.status))
                } else {
                    (goal, MUTED)
                };
                let text = bounded_summary(text, plain);
                if !text.is_empty() {
                    let room = width.saturating_sub(Line::from(indent.as_str()).width());
                    lines.push(Line::from(vec![
                        Span::styled(indent.clone(), foreground(MUTED, plain)),
                        Span::styled(
                            super::fit_label(&text, room, plain),
                            foreground(tone, plain),
                        ),
                    ]));
                }
                continue;
            }
            // The selected task shows its whole brief.
            let title = full_text(task.brief);
            if !title.is_empty() {
                lines.extend(wrapped_lines(
                    &title,
                    width,
                    &indent,
                    &indent,
                    foreground(MUTED, plain),
                    foreground(TEXT, plain),
                ));
            }
            let outcome = bounded_summary(task.outcome, plain);
            if outcome.is_empty() {
                continue;
            }
            if focused {
                lines.extend(wrapped_lines(
                    &outcome,
                    width,
                    &indent,
                    &indent,
                    foreground(MUTED, plain),
                    foreground(outcome_color(task.status), plain),
                ));
            } else {
                let room = width.saturating_sub(Line::from(indent.as_str()).width());
                lines.push(Line::from(vec![
                    Span::styled(indent.clone(), foreground(MUTED, plain)),
                    Span::styled(
                        super::fit_label(&outcome, room, plain),
                        foreground(outcome_color(task.status), plain),
                    ),
                ]));
            }
        }
    }
    // An empty plan says nothing next to a list of agents.
    if plan.is_empty() && task_count > 0 {
        return lines;
    }
    lines.push(Line::default());

    let done = plan
        .iter()
        .filter(|step| step.status == StepStatus::Done)
        .count();
    lines.push(plan_count_line(done, plan.len(), plain));
    for (index, step) in plan.iter().enumerate() {
        lines.extend(plan_step_lines(
            step,
            width,
            plain,
            false,
            sidebar.focused && sidebar.focused_plan_step == Some(index),
        ));
    }
    lines
}

/// `Agents  2/6 done · 46s · ~40s left`, dropping the tail that does not fit.
fn agents_heading(
    sidebar: &SidebarView<'_>,
    finished: usize,
    width: usize,
    plain: bool,
) -> Line<'static> {
    let total = sidebar.tasks.len();
    let dot = if plain { " - " } else { " · " };
    let mut note = if total == 0 {
        "solo".to_owned()
    } else {
        format!("{finished}/{total} done")
    };
    if total > 0 {
        let extras = [
            sidebar.elapsed_seconds.map(super::duration_label),
            sidebar
                .eta_seconds
                .filter(|_| finished < total)
                .map(super::eta_label),
        ];
        for extra in extras.into_iter().flatten() {
            if "Agents  ".len() + note.chars().count() + dot.chars().count() + extra.chars().count()
                <= width
            {
                note.push_str(dot);
                note.push_str(&extra);
            }
        }
    }
    Line::from(vec![
        Span::styled("Agents", strong(TEXT, plain)),
        Span::styled(format!("  {note}"), foreground(MUTED, plain)),
    ])
}

/// One cell per share of the tasks: finished ones filled, failed ones in the
/// warning colour, live ones in the accent, the rest dim.
fn progress_bar(tasks: &[SidebarTask<'_>], width: usize, plain: bool) -> Line<'static> {
    let cells = width.clamp(1, 36);
    let total = tasks.len().max(1);
    let count = |wanted: fn(SidebarTaskStatus) -> bool| {
        tasks.iter().filter(|task| wanted(task.status)).count()
    };
    let done = count(|status| status == SidebarTaskStatus::Done);
    let live = count(|status| status == SidebarTaskStatus::Active);
    let failed = total
        .saturating_sub(done + live)
        .min(tasks.len() - done - live);
    let share = |part: usize| part * cells / total;
    let (done_cells, failed_cells) = (share(done), share(failed));
    let live_cells = cells - done_cells - failed_cells;
    if plain {
        return Line::styled(
            format!(
                "[{}{}{}]",
                "#".repeat(done_cells),
                "x".repeat(failed_cells),
                "-".repeat(live_cells)
            ),
            foreground(MUTED, plain),
        );
    }
    Line::from(vec![
        Span::styled("━".repeat(done_cells), foreground(DONE, plain)),
        Span::styled("━".repeat(failed_cells), foreground(WARNING, plain)),
        Span::styled("━".repeat(live_cells), foreground(BORDER, plain)),
    ])
}

fn focused_task<'view, 'data>(
    sidebar: &'view SidebarView<'data>,
) -> Option<(usize, &'view SidebarTask<'data>)> {
    sidebar
        .focused_task
        .and_then(|index| sidebar.tasks.get(index).map(|task| (index, task)))
}

fn lead_line(lead: &str, width: usize, plain: bool, focused: bool) -> Line<'static> {
    let marker = if focused {
        if plain { "> " } else { "› " }
    } else if plain {
        "- "
    } else {
        "◆ "
    };
    let role_width =
        width.saturating_sub(Line::from(marker).width() + Line::from(" · lead").width());
    let role = super::fit_label(
        &sanitize_terminal(lead).replace('\n', " "),
        role_width,
        plain,
    );
    let mut line = Line::from(vec![
        Span::styled(
            marker,
            if focused {
                strong(accent(), plain)
            } else {
                foreground(MUTED, plain)
            },
        ),
        Span::styled(role, strong(TEXT, plain)),
        Span::styled(if plain { " - " } else { " · " }, foreground(MUTED, plain)),
        Span::styled("lead", foreground(MUTED, plain)),
    ]);
    if focused && !plain {
        line.style = Style::default().bg(FOCUS_BG);
    }
    line
}

fn active_role_line(role: &str, width: usize, plain: bool, focused: bool) -> Line<'static> {
    let clean_role = super::fit_label(
        &sanitize_terminal(role).replace('\n', " "),
        width.saturating_sub(12),
        plain,
    );
    let mut line = Line::from(vec![
        Span::styled(
            if focused { "› " } else { "Now  " },
            if focused {
                strong(accent(), plain)
            } else {
                foreground(MUTED, plain)
            },
        ),
        Span::styled(clean_role, strong(TEXT, plain)),
    ]);
    if focused && !plain {
        line.style = Style::default().bg(FOCUS_BG);
    }
    line
}

fn task_heading(task: &SidebarTask<'_>, width: usize, plain: bool, focused: bool) -> Line<'static> {
    let indent_width = task.depth.clamp(1, 4).saturating_mul(2).min(width / 3);
    let indent = " ".repeat(indent_width);
    let marker = if focused {
        "› "
    } else {
        status_symbol(task.status, plain)
    };
    let marker_width = Line::from(marker).width();
    // Right edge: how long it has run, or how it ended when not cleanly.
    let clean = matches!(
        task.status,
        SidebarTaskStatus::Active | SidebarTaskStatus::Done
    );
    let status = match task.seconds {
        Some(seconds) if clean => super::duration_label(seconds),
        _ => task.status.label().to_owned(),
    };
    let status_width = Line::from(status.as_str()).width() + 2;
    let room = width
        .saturating_sub(indent_width + marker_width + status_width)
        .max(1);
    let role = super::fit_label(
        &sanitize_terminal(task.role).replace('\n', " "),
        room,
        plain,
    );
    // The scope path names the task far better than its role does.
    let target_room = room.saturating_sub(Line::from(role.as_str()).width() + 2);
    let target = if task.target.is_empty() || target_room < 6 {
        String::new()
    } else {
        super::fit_label(
            &sanitize_terminal(task.target).replace('\n', " "),
            target_room,
            plain,
        )
    };
    let used = Line::from(role.as_str()).width()
        + if target.is_empty() {
            0
        } else {
            Line::from(target.as_str()).width() + 2
        };
    let gap = room.saturating_sub(used) + 2;
    let tone = if focused {
        accent()
    } else {
        status_color(task.status)
    };
    let mut spans = vec![
        Span::styled(indent, foreground(MUTED, plain)),
        Span::styled(marker, strong(tone, plain)),
        Span::styled(role, strong(if focused { accent() } else { TEXT }, plain)),
    ];
    if !target.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(target, foreground(TEXT, plain)));
    }
    spans.push(Span::raw(" ".repeat(gap)));
    spans.push(Span::styled(
        status,
        foreground(status_word_color(task.status), plain),
    ));
    let mut line = Line::from(spans);
    if focused && !plain {
        line.style = Style::default().bg(FOCUS_BG);
    }
    line
}

fn task_compact_line(
    task: &SidebarTask<'_>,
    summary: &str,
    width: usize,
    plain: bool,
    focused: bool,
) -> Line<'static> {
    let marker = if focused {
        "› "
    } else {
        status_symbol(task.status, plain)
    };
    let status = task.status.label();
    let reserved = Line::from(marker).width() + Line::from(status).width() + 2;
    let summary_width = width.saturating_sub(reserved + 5);
    let summary = super::fit_label(summary, summary_width, plain);
    let role_width = width
        .saturating_sub(reserved + Line::from(summary.as_str()).width() + 5)
        .max(1);
    let role = super::fit_label(
        &sanitize_terminal(task.role).replace('\n', " "),
        role_width,
        plain,
    );
    let mut spans = vec![
        Span::styled(
            marker,
            strong(
                if focused {
                    accent()
                } else {
                    status_color(task.status)
                },
                plain,
            ),
        ),
        Span::styled(role, strong(if focused { accent() } else { TEXT }, plain)),
        Span::styled("  ", foreground(MUTED, plain)),
        Span::styled(status, foreground(status_word_color(task.status), plain)),
    ];
    if !summary.is_empty() {
        spans.push(Span::styled(
            if plain { " - " } else { " · " },
            foreground(MUTED, plain),
        ));
        spans.push(Span::styled(summary, foreground(MUTED, plain)));
    }
    let mut line = Line::from(spans);
    if focused && !plain {
        line.style = Style::default().bg(FOCUS_BG);
    }
    line
}

fn plan_count_line(done: usize, total: usize, plain: bool) -> Line<'static> {
    let mut spans = vec![
        Span::styled("Plan", strong(TEXT, plain)),
        Span::styled("  ", foreground(MUTED, plain)),
    ];
    if total == 0 {
        spans.push(Span::styled("no steps", foreground(MUTED, plain)));
    } else {
        spans.push(Span::styled(
            format!("{done}/{total} steps done"),
            foreground(MUTED, plain),
        ));
    }
    Line::from(spans)
}

fn plan_step_lines(
    step: &PlanStep,
    width: usize,
    plain: bool,
    compact: bool,
    focused: bool,
) -> Vec<Line<'static>> {
    let (marker, tone, text_style) = match step.status {
        StepStatus::Done => (
            if plain { "+ " } else { "✓ " },
            DONE,
            foreground(MUTED, plain),
        ),
        StepStatus::InProgress => (
            if plain { "* " } else { "◐ " },
            accent(),
            strong(TEXT, plain),
        ),
        StepStatus::Pending => (
            if plain { "o " } else { "○ " },
            MUTED,
            foreground(TEXT, plain),
        ),
    };
    let (marker, tone) = if focused {
        (if plain { "> " } else { "› " }, accent())
    } else {
        (marker, tone)
    };
    let summary = bounded_summary(&step.task, plain);
    let summary = if compact {
        super::fit_label(&summary, width.saturating_sub(2), plain)
    } else {
        summary
    };
    let mut rows = if compact {
        vec![Line::from(vec![
            Span::styled(marker, strong(tone, plain)),
            Span::styled(summary, text_style),
        ])]
    } else {
        wrapped_lines(
            &summary,
            width,
            marker,
            "  ",
            strong(tone, plain),
            text_style,
        )
    };
    if focused && !plain {
        for row in &mut rows {
            row.style = Style::default().bg(FOCUS_BG);
        }
    }
    rows
}

fn status_symbol(status: SidebarTaskStatus, plain: bool) -> &'static str {
    match status {
        SidebarTaskStatus::Active => {
            if plain {
                "* "
            } else {
                "● "
            }
        }
        SidebarTaskStatus::Done => {
            if plain {
                "+ "
            } else {
                "✓ "
            }
        }
        SidebarTaskStatus::Paused => {
            if plain {
                "~ "
            } else {
                "◷ "
            }
        }
        SidebarTaskStatus::Stopped => {
            if plain {
                "x "
            } else {
                "■ "
            }
        }
        SidebarTaskStatus::Interrupted => {
            if plain {
                "! "
            } else {
                "↯ "
            }
        }
        SidebarTaskStatus::Blocked => "! ",
        SidebarTaskStatus::Failed => {
            if plain {
                "x "
            } else {
                "× "
            }
        }
    }
}

/// The word beside a task's role is quiet unless something went wrong.
fn status_word_color(status: SidebarTaskStatus) -> Color {
    match status_color(status) {
        WARNING => WARNING,
        _ => MUTED,
    }
}

/// Outcome text is only loud when the task went wrong.
fn outcome_color(status: SidebarTaskStatus) -> Color {
    status_word_color(status)
}

fn status_color(status: SidebarTaskStatus) -> Color {
    match status {
        SidebarTaskStatus::Active => accent(),
        SidebarTaskStatus::Paused | SidebarTaskStatus::Stopped => MUTED,
        SidebarTaskStatus::Done => DONE,
        SidebarTaskStatus::Interrupted | SidebarTaskStatus::Blocked | SidebarTaskStatus::Failed => {
            WARNING
        }
    }
}

impl SidebarTaskStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Active => "working",
            Self::Done => "done",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Interrupted => "interrupted",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
        }
    }
}

fn full_text(text: &str) -> String {
    sanitize_terminal(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn bounded_summary(text: &str, plain: bool) -> String {
    let clean = sanitize_terminal(text);
    let one_line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    super::fit_label(&one_line, MAX_SUMMARY_WIDTH, plain)
}

fn wrapped_lines(
    text: &str,
    width: usize,
    first_prefix: &str,
    continuation_prefix: &str,
    prefix_style: Style,
    text_style: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut prefix = first_prefix.to_owned();
    let mut body = String::new();
    for word in text.split_whitespace() {
        let spacer = if body.is_empty() { "" } else { " " };
        let candidate = format!("{prefix}{body}{spacer}{word}");
        if Line::from(candidate.as_str()).width() <= width {
            body.push_str(spacer);
            body.push_str(word);
            continue;
        }
        if !body.is_empty() {
            rows.push(wrapped_line(&prefix, &body, prefix_style, text_style));
            prefix = continuation_prefix.to_owned();
            body.clear();
        }
        for character in word.chars() {
            let candidate = format!("{prefix}{body}{character}");
            if !body.is_empty() && Line::from(candidate.as_str()).width() > width {
                rows.push(wrapped_line(&prefix, &body, prefix_style, text_style));
                prefix = continuation_prefix.to_owned();
                body.clear();
            }
            body.push(character);
        }
    }
    if !body.is_empty() || rows.is_empty() {
        rows.push(wrapped_line(&prefix, &body, prefix_style, text_style));
    }
    rows
}

fn wrapped_line(prefix: &str, body: &str, prefix_style: Style, text_style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(prefix.to_owned(), prefix_style),
        Span::styled(body.to_owned(), text_style),
    ])
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    fn rendered(area: Rect, sidebar: &SidebarView<'_>, plan: &[PlanStep], stacked: bool) -> String {
        let backend = TestBackend::new(area.width, area.height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    frame.area(),
                    sidebar,
                    plan,
                    "Assistant",
                    false,
                    stacked,
                );
            })
            .expect("render sidebar");
        let buffer = terminal.backend().buffer();
        (0..area.height)
            .map(|y| {
                let mut row = String::new();
                for x in 0..area.width {
                    row.push_str(buffer[(x, y)].symbol());
                }
                row.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wide_layout_keeps_the_agents_rail_right_of_the_transcript() {
        let body = Rect::new(0, 0, 110, 18);
        let (transcript, rail, stacked) = split_body(body, 6);
        let rail = rail.expect("wide rail");
        assert!(!stacked);
        assert_eq!(rail.right(), body.right());
        assert!(rail.width >= RAIL_MIN_WIDTH && rail.width <= RAIL_MAX_WIDTH);
        assert_eq!(transcript.x, body.x);
        assert!(transcript.right() < rail.x, "a gutter separates the panes");

        let body = Rect::new(0, 0, 90, 18);
        let (transcript, rail, stacked) = split_body(body, 6);
        let rail = rail.expect("stacked pane");
        assert!(stacked);
        assert_eq!(rail.y, body.y);
        assert!(transcript.y >= rail.bottom());
    }

    #[test]
    fn empty_and_blocked_team_states_remain_explicit() {
        let empty = SidebarView {
            active_role: None,
            tasks: &[],
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        };
        let empty_text = rendered(Rect::new(0, 0, 36, 14), &empty, &[], false);
        assert!(empty_text.contains("Agents"));
        assert!(empty_text.contains("solo"));
        assert!(empty_text.contains("Assistant · lead"));
        assert!(!empty_text.contains("No delegated tasks"));
        assert!(empty_text.contains("no steps"));

        let tasks = [SidebarTask {
            role: "Reviewer",
            title: "Review the generated artifacts and report blockers",
            outcome: "",
            brief: "",
            status: SidebarTaskStatus::Blocked,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        }];
        let blocked = SidebarView {
            active_role: Some("Coordinator"),
            tasks: &tasks,
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        };
        let blocked_text = rendered(Rect::new(0, 0, 38, 16), &blocked, &[], false);
        assert!(blocked_text.contains("Reviewer"));
        assert!(blocked_text.contains("blocked"));
        assert!(blocked_text.contains("Review the generated"));
    }

    #[test]
    fn task_and_plan_summaries_wrap_with_aligned_continuations() {
        let tasks = [SidebarTask {
            role: "Builder",
            title: "Reproduce the issue",
            outcome: "",
            brief: "Reproduce the issue and implement the narrow UI correction while preserving unrelated terminal state",
            status: SidebarTaskStatus::Active,
            depth: 2,
            target: "",
            seconds: None,
            activity: "",
        }];
        let sidebar = SidebarView {
            active_role: Some("Lead"),
            tasks: &tasks,
            focused: true,
            focused_task: Some(0),
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        };
        let plan = [PlanStep {
            task: "Inspect the sidebar layout, then verify narrow and wide widths".into(),
            status: StepStatus::InProgress,
        }];
        let text = rendered(Rect::new(0, 0, 32, 20), &sidebar, &plan, false);
        assert!(text.contains("Reproduce the issue"));
        assert!(text.contains("preserving unrelated"));
        assert!(text.contains("verify narrow and wide"));
        let leading_spaces = |line: &str| line.len() - line.trim_start().len();
        let first_summary = text
            .lines()
            .find(|line| line.contains("Reproduce"))
            .expect("first summary row");
        let continued_summary = text
            .lines()
            .find(|line| line.contains("preserving"))
            .expect("continued summary row");
        assert_eq!(
            leading_spaces(first_summary),
            leading_spaces(continued_summary)
        );
    }

    #[test]
    fn helper_rows_show_distinct_titles_outcomes_and_the_selected_brief() {
        let tasks = [
            SidebarTask {
                role: "Explore",
                title: "Find every place permission modes are checked",
                outcome: "",
                brief: "Survey the workspace. Goal: find every place permission modes are checked and cite file:line.",
                status: SidebarTaskStatus::Active,
                depth: 1,
                target: "",
                seconds: None,
                activity: "",
            },
            SidebarTask {
                role: "Explore",
                title: "List all TUI keyboard shortcuts",
                outcome: "",
                brief: "Survey the workspace. Goal: list all TUI keyboard shortcuts.",
                status: SidebarTaskStatus::Active,
                depth: 1,
                target: "",
                seconds: None,
                activity: "",
            },
            SidebarTask {
                role: "Review",
                title: "[src/budget.rs] Review the settle change",
                outcome: "model turn ended with \"length\"",
                brief: "Review the settle change.",
                status: SidebarTaskStatus::Failed,
                depth: 1,
                target: "src/budget.rs",
                seconds: None,
                activity: "",
            },
        ];
        let mut sidebar = SidebarView {
            active_role: None,
            tasks: &tasks,
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        };
        let text = rendered(Rect::new(0, 0, 36, 18), &sidebar, &[], false);
        assert!(text.contains("Find every place"), "{text}");
        assert!(text.contains("List all TUI keyboard"), "{text}");
        // The scope names the task on its heading row, not in brackets.
        assert!(text.contains("Review  src/budget.rs"), "{text}");
        assert!(!text.contains("[src/budget.rs]"), "{text}");
        assert!(text.contains("Agents  1/3 done"), "{text}");
        assert!(text.contains("model turn ended"), "{text}");
        assert!(!text.contains("Survey the workspace"), "{text}");

        sidebar.focused = true;
        sidebar.focused_task = Some(1);
        let text = rendered(Rect::new(0, 0, 36, 18), &sidebar, &[], false);
        assert!(text.contains("Survey the workspace. Goal:"), "{text}");
        assert!(text.contains("list all TUI keyboard"), "{text}");
    }

    fn cells(
        area: Rect,
        sidebar: &SidebarView<'_>,
        plan: &[PlanStep],
        plain: bool,
    ) -> Terminal<TestBackend> {
        let mut terminal =
            Terminal::new(TestBackend::new(area.width, area.height)).expect("backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    frame.area(),
                    sidebar,
                    plan,
                    "Assistant",
                    plain,
                    false,
                );
            })
            .expect("render sidebar");
        terminal
    }

    fn find_fg(terminal: &Terminal<TestBackend>, needle: &str) -> Option<Color> {
        let buffer = terminal.backend().buffer();
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if let Some(at) = row.find(needle) {
                let x = row[..at].chars().count() as u16;
                return buffer[(x, y)].fg.into();
            }
        }
        None
    }

    fn view<'a>(tasks: &'a [SidebarTask<'a>]) -> SidebarView<'a> {
        SidebarView {
            active_role: None,
            tasks,
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        }
    }

    #[test]
    fn failed_outcomes_warn_and_the_lead_uses_a_quiet_diamond() {
        let tasks = [SidebarTask {
            role: "Review",
            title: "Check the footer",
            outcome: "The provider returned 429 twice",
            brief: "",
            status: SidebarTaskStatus::Failed,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        }];
        let sidebar = view(&tasks);
        let terminal = cells(Rect::new(0, 0, 40, 16), &sidebar, &[], false);
        assert_eq!(find_fg(&terminal, "The provider"), Some(WARNING));
        assert_eq!(find_fg(&terminal, "failed"), Some(WARNING));
        assert_eq!(find_fg(&terminal, "◆"), Some(MUTED));
        let text = rendered(Rect::new(0, 0, 40, 16), &sidebar, &[], false);
        assert!(text.contains("◆ Assistant · lead"), "{text}");
        // One blank row of air before the task.
        let lines: Vec<_> = text.lines().collect();
        let lead = lines.iter().position(|l| l.contains("lead")).unwrap();
        assert!(
            lines[lead + 1].trim_matches(['│', ' ']).is_empty(),
            "{text}"
        );
    }

    #[test]
    fn plan_steps_use_quiet_done_text_and_a_half_filled_current_marker() {
        let plan = [
            PlanStep {
                task: "Map the footer".into(),
                status: StepStatus::Done,
            },
            PlanStep {
                task: "Split key hints".into(),
                status: StepStatus::InProgress,
            },
            PlanStep {
                task: "Add width tests".into(),
                status: StepStatus::Pending,
            },
        ];
        let sidebar = view(&[]);
        let terminal = cells(Rect::new(0, 0, 36, 14), &sidebar, &plan, false);
        assert_eq!(find_fg(&terminal, "Map the footer"), Some(MUTED));
        assert_eq!(find_fg(&terminal, "✓"), Some(DONE));
        assert_eq!(find_fg(&terminal, "◐"), Some(accent()));
        assert_eq!(find_fg(&terminal, "Add width"), Some(TEXT));
        assert_eq!(find_fg(&terminal, "1/3 steps done"), Some(MUTED));
    }

    #[test]
    fn plain_rail_is_ascii_and_the_empty_plan_is_one_row() {
        let tasks = [SidebarTask {
            role: "Explore",
            title: "Find things",
            outcome: "done fine",
            brief: "",
            status: SidebarTaskStatus::Done,
            depth: 1,
            target: "",
            seconds: None,
            activity: "",
        }];
        let plan = [
            PlanStep {
                task: "a".into(),
                status: StepStatus::Done,
            },
            PlanStep {
                task: "b".into(),
                status: StepStatus::InProgress,
            },
            PlanStep {
                task: "c".into(),
                status: StepStatus::Pending,
            },
        ];
        let sidebar = view(&tasks);
        for stacked in [false, true] {
            let text = rendered_plain(Rect::new(0, 0, 40, 18), &sidebar, &plan, stacked);
            assert!(text.is_ascii(), "{text}");
        }
        let empty = rendered(Rect::new(0, 0, 36, 14), &view(&[]), &[], false);
        assert!(!empty.contains("No plan steps"), "{empty}");
        assert!(empty.contains("no steps"), "{empty}");
    }

    fn rendered_plain(
        area: Rect,
        sidebar: &SidebarView<'_>,
        plan: &[PlanStep],
        stacked: bool,
    ) -> String {
        let mut terminal =
            Terminal::new(TestBackend::new(area.width, area.height)).expect("backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    frame.area(),
                    sidebar,
                    plan,
                    "Assistant",
                    true,
                    stacked,
                );
            })
            .expect("render");
        let buffer = terminal.backend().buffer();
        (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol().to_owned())
            .collect()
    }
}
