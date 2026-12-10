//! A compact, explicit surface for a pending tool approval.

use crate::agent::ApprovalPrompt;
use crate::decisions::ApprovalChoice;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Padding, Paragraph, Wrap};

use super::transcript::{DIFF_BLUE, DIFF_GREEN};
use super::{SURFACE, SURFACE_HINT, SURFACE_TEXT, accent, sanitize_terminal, workspace_label};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutMode {
    Vertical,
    CompactPairs,
    DetailAndPairs,
    TooSmall,
}

#[derive(Clone, Copy, Debug)]
struct CardLayout {
    height: u16,
    mode: LayoutMode,
    title_rows: u16,
    detail_rows: u16,
    detail_total: u16,
    scope_rows: u16,
    footer_rows: u16,
    compact_rows: u16,
    show_scope: bool,
    show_footer: bool,
    scroll_hint: bool,
    /// Blank rows after the title and before the location, when they fit.
    spaced: bool,
    /// One blank shaded row above the title and one below the footer.
    padded: bool,
    /// A blank row between the last choice and the footer.
    footer_gap: bool,
}

/// Height needed for the visible action and every available choice. Longer
/// actions use the remaining rows for a scrollable detail when possible.
pub(super) fn height(
    prompt: &ApprovalPrompt,
    choice: Option<ApprovalChoice>,
    width: u16,
    max_height: u16,
    plain: bool,
) -> u16 {
    card_layout(prompt, choice, width, max_height, plain).height
}

pub(super) fn can_confirm(
    prompt: &ApprovalPrompt,
    choice: Option<ApprovalChoice>,
    width: u16,
    height: u16,
    plain: bool,
    notice_height: u16,
) -> bool {
    // A draft intentionally starts with no selected choice. Keep the review
    // surface navigable in that state, using the one-shot option as a
    // conservative representative for layout. A selected but unavailable
    // choice is never actionable.
    let geometry_choice = match choice {
        Some(choice) if prompt.offers(choice) => choice,
        Some(_) => return false,
        None if prompt.offers(ApprovalChoice::Once) => ApprovalChoice::Once,
        None => return false,
    };
    let layout = card_layout(
        prompt,
        Some(geometry_choice),
        width,
        height.saturating_sub(notice_height),
        plain,
    );
    layout.mode == LayoutMode::Vertical
        && layout.show_scope
        && layout.show_footer
        && layout.detail_rows > 0
        && (layout.detail_total <= layout.detail_rows || (layout.scroll_hint && layout.show_footer))
}

pub(super) fn draw(
    frame: &mut ratatui::Frame<'_>,
    prompt: &ApprovalPrompt,
    choice: Option<ApprovalChoice>,
    scroll: u16,
    area: Rect,
    plain: bool,
) {
    if area.is_empty() {
        return;
    }
    let base = if plain {
        Style::new()
    } else {
        Style::new().bg(SURFACE)
    };
    // A roomy card gets a blank shaded row above and below, like the composer.
    let outer = card_layout(prompt, choice, area.width, area.height, plain);
    let pad = u16::from(outer.padded);
    let block = Block::default()
        .style(base)
        .padding(Padding::new(1, 1, pad, pad));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return;
    }

    let layout = outer;
    let mut y = inner.y;
    match layout.mode {
        LayoutMode::Vertical => {
            render_wrapped(
                frame,
                Text::from(title_line(prompt, plain)),
                Rect::new(inner.x, y, inner.width, layout.title_rows),
                base,
            );
            y = y.saturating_add(layout.title_rows + u16::from(layout.spaced));

            let detail_area = Rect::new(inner.x, y, inner.width, layout.detail_rows);
            let max_scroll = layout.detail_total.saturating_sub(layout.detail_rows);
            frame.render_widget(
                Paragraph::new(detail_text(prompt, plain))
                    .style(if plain {
                        Style::new()
                    } else {
                        base.fg(SURFACE_TEXT)
                    })
                    .wrap(Wrap { trim: false })
                    .scroll((scroll.min(max_scroll), 0)),
                detail_area,
            );
            y = y.saturating_add(layout.detail_rows + u16::from(layout.spaced));

            if layout.show_scope {
                render_wrapped(
                    frame,
                    Text::from(scope_line(prompt, choice, inner.width, plain)),
                    Rect::new(inner.x, y, inner.width, layout.scope_rows),
                    base,
                );
                y = y.saturating_add(layout.scope_rows);
            }

            for option in available_options(prompt) {
                let line = choice_line(choice, option, inner.width, plain);
                render_wrapped(
                    frame,
                    Text::from(line),
                    Rect::new(inner.x, y, inner.width, 1),
                    base,
                );
                y = y.saturating_add(1);
            }
            y = y.saturating_add(u16::from(layout.footer_gap));

            if layout.show_footer {
                render_wrapped(
                    frame,
                    Text::from(footer_line(
                        layout.scroll_hint,
                        inner.width,
                        plain,
                        layout.detail_total.saturating_sub(
                            scroll.min(max_scroll).saturating_add(layout.detail_rows),
                        ),
                    )),
                    Rect::new(inner.x, y, inner.width, layout.footer_rows),
                    base,
                );
            }
        }
        LayoutMode::CompactPairs => {
            render_wrapped(
                frame,
                Text::from(title_line(prompt, plain)),
                Rect::new(inner.x, y, inner.width, 1),
                base,
            );
            y = y.saturating_add(1);
            render_detail_row(
                frame,
                prompt,
                scroll,
                Rect::new(inner.x, y, inner.width, 1),
                layout.detail_total,
                plain,
                base,
            );
            y = y.saturating_add(1);
            let options = available_options(prompt);
            for row in 0..layout.compact_rows {
                render_wrapped(
                    frame,
                    Text::from(compact_choice_pair(choice, row, &options, plain)),
                    Rect::new(inner.x, y, inner.width, 1),
                    base,
                );
                y = y.saturating_add(1);
            }
        }
        LayoutMode::DetailAndPairs => {
            render_detail_row(
                frame,
                prompt,
                scroll,
                Rect::new(inner.x, y, inner.width, 1),
                layout.detail_total,
                plain,
                base,
            );
            y = y.saturating_add(1);
            let options = available_options(prompt);
            for row in 0..layout.compact_rows {
                render_wrapped(
                    frame,
                    Text::from(compact_choice_pair(choice, row, &options, plain)),
                    Rect::new(inner.x, y, inner.width, 1),
                    base,
                );
                y = y.saturating_add(1);
            }
        }
        LayoutMode::TooSmall => {
            // A one-row terminal cannot show both the action and choices. Keep
            // the action title visible; callers can still resize to decide.
            render_wrapped(
                frame,
                Text::from(title_line(prompt, plain)),
                Rect::new(inner.x, y, inner.width, 1),
                base,
            );
        }
    }
}

fn render_detail_row(
    frame: &mut ratatui::Frame<'_>,
    prompt: &ApprovalPrompt,
    scroll: u16,
    area: Rect,
    detail_total: u16,
    plain: bool,
    base: Style,
) {
    frame.render_widget(
        Paragraph::new(detail_text(prompt, plain))
            .style(if plain {
                Style::new()
            } else {
                base.fg(SURFACE_TEXT)
            })
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(detail_total.saturating_sub(1)), 0)),
        area,
    );
}

fn render_wrapped(frame: &mut ratatui::Frame<'_>, text: Text<'static>, area: Rect, style: Style) {
    if !area.is_empty() {
        frame.render_widget(
            Paragraph::new(text).style(style).wrap(Wrap { trim: false }),
            area,
        );
    }
}

fn card_layout(
    prompt: &ApprovalPrompt,
    choice: Option<ApprovalChoice>,
    width: u16,
    max_height: u16,
    plain: bool,
) -> CardLayout {
    if max_height == 0 {
        return empty_layout();
    }
    let inner_width = width.saturating_sub(2).max(1);
    let title_rows = wrapped_rows(Text::from(title_line(prompt, plain)), inner_width);
    let detail_total = wrapped_rows(detail_text(prompt, plain), inner_width).max(1);
    let options = available_options(prompt);
    let menu_rows = options.len().min(usize::from(u16::MAX)) as u16;
    let compact_rows = (menu_rows.saturating_add(1)) / 2;
    let scope_total = wrapped_rows(
        Text::from(scope_line(prompt, choice, inner_width, plain)),
        inner_width,
    );
    let vertical_min = title_rows.saturating_add(1).saturating_add(menu_rows);

    if max_height >= vertical_min {
        let show_scope = max_height >= vertical_min.saturating_add(scope_total);
        let scope_rows = if show_scope { scope_total } else { 0 };
        let base_rows = title_rows
            .saturating_add(scope_rows)
            .saturating_add(menu_rows);
        let no_scroll_footer = footer_line(false, inner_width, plain, 0);
        let no_scroll_footer_rows = wrapped_rows(Text::from(no_scroll_footer), inner_width).max(1);
        let room_without_footer = max_height.saturating_sub(base_rows);
        let likely_scroll =
            detail_total > room_without_footer.saturating_sub(no_scroll_footer_rows);
        let footer = footer_line(likely_scroll, inner_width, plain, 0);
        let candidate_footer_rows = wrapped_rows(Text::from(footer), inner_width).max(1);
        let show_footer = room_without_footer >= 1u16.saturating_add(candidate_footer_rows);
        let footer_rows = if show_footer {
            candidate_footer_rows
        } else {
            0
        };
        let detail_capacity = room_without_footer.saturating_sub(footer_rows).max(1);
        let detail_rows = detail_total.min(detail_capacity).max(1);
        let scroll_hint = detail_total > detail_rows;
        let height = title_rows
            .saturating_add(detail_rows)
            .saturating_add(scope_rows)
            .saturating_add(menu_rows)
            .saturating_add(footer_rows);
        // Bonus rows never change the mode, scope, footer or detail rows
        // chosen above. Padding is dropped first, then the footer gap, then
        // the rows around the detail.
        let bonus_ok = !scroll_hint && show_scope && show_footer;
        let mut spare = max_height.saturating_sub(height);
        let spaced = bonus_ok && spare >= 2;
        if spaced {
            spare -= 2;
        }
        let footer_gap = spaced && !plain && spare >= 1;
        if footer_gap {
            spare -= 1;
        }
        let padded = bonus_ok && !plain && spare >= 2;
        let height = height
            .saturating_add(if spaced { 2 } else { 0 })
            .saturating_add(u16::from(footer_gap))
            .saturating_add(if padded { 2 } else { 0 });
        return CardLayout {
            height: height.min(max_height),
            mode: LayoutMode::Vertical,
            title_rows,
            detail_rows,
            detail_total,
            scope_rows,
            footer_rows,
            compact_rows,
            show_scope,
            show_footer,
            scroll_hint,
            spaced,
            padded,
            footer_gap,
        };
    }

    if max_height >= 2u16.saturating_add(compact_rows) {
        CardLayout {
            height: 2u16.saturating_add(compact_rows),
            mode: LayoutMode::CompactPairs,
            title_rows: 1,
            detail_rows: 1,
            detail_total,
            scope_rows: 0,
            footer_rows: 0,
            compact_rows,
            show_scope: false,
            show_footer: false,
            scroll_hint: false,
            spaced: false,
            padded: false,
            footer_gap: false,
        }
    } else if max_height >= 1u16.saturating_add(compact_rows) {
        CardLayout {
            height: 1u16.saturating_add(compact_rows),
            mode: LayoutMode::DetailAndPairs,
            title_rows: 0,
            detail_rows: 1,
            detail_total,
            scope_rows: 0,
            footer_rows: 0,
            compact_rows,
            show_scope: false,
            show_footer: false,
            scroll_hint: false,
            spaced: false,
            padded: false,
            footer_gap: false,
        }
    } else {
        let _ = choice;
        CardLayout {
            height: 1,
            mode: LayoutMode::TooSmall,
            title_rows: 1,
            detail_rows: 0,
            detail_total,
            scope_rows: 0,
            footer_rows: 0,
            compact_rows,
            show_scope: false,
            show_footer: false,
            scroll_hint: false,
            spaced: false,
            padded: false,
            footer_gap: false,
        }
    }
}

fn empty_layout() -> CardLayout {
    CardLayout {
        height: 0,
        mode: LayoutMode::TooSmall,
        title_rows: 0,
        detail_rows: 0,
        detail_total: 0,
        scope_rows: 0,
        footer_rows: 0,
        compact_rows: 0,
        show_scope: false,
        show_footer: false,
        scroll_hint: false,
        spaced: false,
        padded: false,
        footer_gap: false,
    }
}

fn wrapped_rows(text: Text<'static>, width: u16) -> u16 {
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .max(1)
        .min(usize::from(u16::MAX)) as u16
}

fn title_line(prompt: &ApprovalPrompt, plain: bool) -> Line<'static> {
    let title = sanitize_terminal(prompt.title);
    if plain {
        return Line::from(vec![
            Span::styled("> ", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled(title, Style::new().add_modifier(Modifier::BOLD)),
        ]);
    }
    Line::styled(
        title,
        Style::new().fg(SURFACE_TEXT).add_modifier(Modifier::BOLD),
    )
}

fn detail_text(prompt: &ApprovalPrompt, plain: bool) -> Text<'static> {
    let clean = sanitize_terminal(&prompt.detail);
    let rows = clean.split('\n').collect::<Vec<_>>();
    if plain {
        return Text::from(
            rows.iter()
                .map(|line| Line::from((*line).to_owned()))
                .collect::<Vec<_>>(),
        );
    }
    let label_width = rows
        .iter()
        .filter_map(|line| split_label(line))
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for (index, line) in rows.iter().enumerate() {
        lines.push(detail_line(line, label_width));
        // Give a diff room to breathe under its target.
        if line.starts_with("Target: ")
            && matches!(
                rows.get(index + 1).copied(),
                Some("Proposed change:" | "Proposed content:")
            )
        {
            lines.push(Line::default());
        }
    }
    Text::from(lines)
}

/// Labels the approval prompts put in front of a single-line value.
const DETAIL_LABELS: [&str; 6] = [
    "Target",
    "Purpose",
    "Time limit",
    "Reason",
    "Directory",
    "Helpers",
];

fn split_label(line: &str) -> Option<(&'static str, &str)> {
    DETAIL_LABELS.iter().find_map(|label| {
        line.strip_prefix(label)
            .and_then(|rest| rest.strip_prefix(": "))
            .map(|value| (*label, value))
    })
}

/// Colour a proposed change the way the transcript colours patches, and keep
/// the target path prominent so the decision reads at a glance. Labelled
/// values share one aligned column. The value text is never altered.
fn detail_line(line: &str, label_width: usize) -> Line<'static> {
    let quiet = Style::new().fg(SURFACE_HINT);
    if let Some((label, value)) = split_label(line) {
        let value_style = if label == "Target" {
            Style::new().fg(SURFACE_TEXT).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(SURFACE_TEXT)
        };
        let padding = label_width.saturating_sub(label.chars().count()) + 2;
        return Line::from(vec![
            Span::styled(format!("{label}{}", " ".repeat(padding)), quiet),
            Span::styled(value.to_owned(), value_style),
        ]);
    }
    let trimmed = line.trim_start();
    if matches!(line, "Proposed change:" | "Proposed content:")
        || (trimmed.starts_with("Edit ") && trimmed.ends_with(':') && trimmed.contains(" of "))
    {
        return Line::styled(line.to_owned(), quiet);
    }
    let style = if line.starts_with("  + ") {
        Style::new().fg(DIFF_GREEN)
    } else if line.starts_with("  - ") {
        Style::new().fg(DIFF_BLUE)
    } else if line.starts_with("    ") {
        quiet
    } else {
        Style::new().fg(SURFACE_TEXT)
    };
    Line::styled(line.to_owned(), style)
}

fn scope_line(
    prompt: &ApprovalPrompt,
    choice: Option<ApprovalChoice>,
    width: u16,
    plain: bool,
) -> Line<'static> {
    let hint = match choice {
        Some(ApprovalChoice::Session) if prompt.offers(ApprovalChoice::Session) => {
            Some("Remembers this exact action in this session")
        }
        Some(ApprovalChoice::Project) if prompt.offers(ApprovalChoice::Project) => {
            Some("Remembers this exact action in this checkout")
        }
        _ => None,
    }
    .filter(|hint| usize::from(width) >= 8 + hint.chars().count() + 12);
    let hint_width = hint.map_or(0, |hint| hint.chars().count() + 3) as u16;
    let label_width = width.saturating_sub(5).saturating_sub(hint_width);
    let location = super::fit_label(
        &workspace_label(&prompt.workspace, label_width, plain),
        usize::from(label_width),
        plain,
    );
    let style = if plain {
        Style::new()
    } else {
        Style::new().fg(SURFACE_HINT)
    };
    let mut spans = vec![Span::styled("In ", style), Span::styled(location, style)];
    if let Some(hint) = hint {
        spans.push(Span::styled(if plain { " - " } else { " · " }, style));
        spans.push(Span::styled(hint, style));
    }
    Line::from(spans)
}

fn choice_line(
    choice: Option<ApprovalChoice>,
    option: ApprovalChoice,
    width: u16,
    plain: bool,
) -> Line<'static> {
    let selected = choice == Some(option);
    let number = option_number(option);
    let label = if width < 38 {
        compact_option_label(option)
    } else {
        option.label()
    };
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let (marker_text, marker_style, number_style, label_style) = if plain {
        let style = if selected { bold } else { Style::new() };
        (if selected { "> " } else { "  " }, style, style, style)
    } else if selected {
        let style = bold.fg(accent());
        ("› ", style, style, style)
    } else {
        (
            "  ",
            Style::new(),
            Style::new().fg(SURFACE_HINT),
            Style::new().fg(SURFACE_TEXT),
        )
    };
    Line::from(vec![
        Span::styled(marker_text, marker_style),
        Span::styled(format!("{number}. "), number_style),
        Span::styled(label.to_owned(), label_style),
    ])
}

fn available_options(prompt: &ApprovalPrompt) -> Vec<ApprovalChoice> {
    ApprovalChoice::ALL
        .into_iter()
        .filter(|choice| prompt.offers(*choice))
        .collect()
}

fn compact_choice_pair(
    choice: Option<ApprovalChoice>,
    row: u16,
    options: &[ApprovalChoice],
    plain: bool,
) -> Line<'static> {
    let start = usize::from(row).saturating_mul(2);
    let marker = if plain { ">" } else { "›" };
    let mut spans = Vec::with_capacity(6);
    if let Some(&first) = options.get(start) {
        compact_option(&mut spans, marker, choice == Some(first), first, plain);
    }
    if let Some(&second) = options.get(start.saturating_add(1)) {
        spans.push(Span::raw("  "));
        compact_option(&mut spans, marker, choice == Some(second), second, plain);
    }
    Line::from(spans)
}

fn compact_option(
    spans: &mut Vec<Span<'static>>,
    marker: &str,
    selected: bool,
    option: ApprovalChoice,
    plain: bool,
) {
    let marker_style = if selected && !plain {
        Style::new().fg(accent()).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let label_style = if selected && !plain {
        Style::new().fg(accent()).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else if plain {
        Style::new()
    } else {
        Style::new().fg(SURFACE_TEXT)
    };
    spans.push(Span::styled(
        if selected {
            marker.to_owned()
        } else {
            " ".into()
        },
        marker_style,
    ));
    spans.push(Span::styled(
        format!(
            "{}. {}",
            option_number(option),
            compact_option_label(option)
        ),
        label_style,
    ));
}

/// The gap left by an omitted grant is intentional: `4. Deny` keeps its
/// number so the key mapping stays stable across prompts.
fn option_number(option: ApprovalChoice) -> u8 {
    match option {
        ApprovalChoice::Once => 1,
        ApprovalChoice::Session => 2,
        ApprovalChoice::Project => 3,
        ApprovalChoice::Deny => 4,
    }
}

fn compact_option_label(option: ApprovalChoice) -> &'static str {
    match option {
        ApprovalChoice::Once => "Once",
        ApprovalChoice::Session => "Session",
        ApprovalChoice::Project => "Project",
        ApprovalChoice::Deny => "Deny",
    }
}

fn footer_line(scroll_hint: bool, width: u16, plain: bool, remaining: u16) -> Line<'static> {
    let mut hints: Vec<(&str, &str)> = Vec::with_capacity(4);
    if scroll_hint {
        hints.push(if !plain && width < 52 {
            ("PgUp/Dn", "scroll")
        } else {
            ("PgUp/PgDn", "scroll")
        });
    }
    hints.push((if plain { "Up/Down" } else { "↑/↓" }, "select"));
    hints.push((
        "Enter",
        if scroll_hint && !plain && width < 52 {
            ""
        } else {
            "confirm"
        },
    ));
    hints.push(("Esc", "stop"));

    let (key_style, label_style) = if plain {
        (Style::new(), Style::new())
    } else {
        (Style::new().fg(SURFACE_TEXT), Style::new().fg(SURFACE_HINT))
    };
    let mut spans = Vec::with_capacity(hints.len() * 3 + 2);
    let mut used = 0usize;
    for (index, (key, label)) in hints.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(if plain { " | " } else { " · " }, label_style));
            used += 3;
        }
        spans.push(Span::styled((*key).to_owned(), key_style));
        used += key.chars().count();
        if !label.is_empty() {
            spans.push(Span::styled(format!(" {label}"), label_style));
            used += 1 + label.chars().count();
        }
    }
    if scroll_hint && !plain && width >= 52 && remaining > 0 {
        let tail = format!("{remaining} more lines");
        let tail_width = tail.chars().count();
        if used + 2 + tail_width <= usize::from(width) {
            let gap = usize::from(width) - used - tail_width;
            spans.push(Span::styled(" ".repeat(gap), label_style));
            spans.push(Span::styled(tail, label_style));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn prompt(detail: &str) -> ApprovalPrompt {
        ApprovalPrompt {
            title: "Allow this command?",
            detail: detail.to_owned(),
            workspace: PathBuf::from("/workspace/rydex"),
            session_grant_available: true,
            project_grant_available: true,
        }
    }

    fn buffer_text(backend: &TestBackend) -> String {
        let buffer = backend.buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn wraps_command_and_shows_vertical_choices_and_directory() {
        let prompt =
            prompt("cargo test --package rydex --features 'integration checks' --workspace");
        let choice = Some(ApprovalChoice::Once);
        let height = height(&prompt, choice, 42, 12, false);
        let backend = TestBackend::new(42, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| draw(frame, &prompt, choice, 0, frame.area(), false))
            .expect("render approval");
        let text = buffer_text(terminal.backend());
        assert!(text.contains("Allow this command?"), "{text}");
        assert!(text.contains("cargo test --package"), "{text}");
        assert!(text.contains("integration checks"), "{text}");
        assert!(text.contains("--workspace"), "{text}");
        assert!(text.contains("/workspace/rydex"), "{text}");
        assert!(text.contains("1. Allow once"), "{text}");
        assert!(text.contains("2. Allow for this session"), "{text}");
        assert!(text.contains("3. Always allow in this project"), "{text}");
        assert!(text.contains("4. Deny"), "{text}");
        assert!(text.contains("↑/↓ select"), "{text}");
        assert!(text.contains("Enter confirm"), "{text}");
        assert!(text.contains("Esc stop"), "{text}");
        assert!(
            text.find("1. Allow once") < text.find("2. Allow for this session")
                && text.find("2. Allow for this session")
                    < text.find("3. Always allow in this project")
                && text.find("3. Always allow in this project") < text.find("4. Deny"),
            "{text}"
        );
    }

    #[test]
    fn selected_choice_uses_the_accent_marker_and_bold_text() {
        let prompt = prompt("cargo test");
        let backend = TestBackend::new(80, 6);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &prompt,
                    Some(ApprovalChoice::Once),
                    0,
                    frame.area(),
                    false,
                )
            })
            .expect("render selected approval");
        let buffer = terminal.backend().buffer();
        let (x, y) = (0..80)
            .flat_map(|x| (0..6).map(move |y| (x, y)))
            .find(|(x, y)| buffer[(*x, *y)].symbol() == "1")
            .expect("visible selected option");
        assert_eq!(buffer[(x, y)].fg, accent());
        assert_eq!(buffer[(x, y)].bg, SURFACE, "no filled selection bar");
        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(x - 2, y)].fg, accent());
        assert!(buffer_text(terminal.backend()).contains("› 1. Allow once"));
    }

    #[test]
    fn plain_card_uses_ascii_selection_and_readable_choices() {
        let prompt = prompt("cargo test --workspace");
        let backend = TestBackend::new(44, 8);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &prompt,
                    Some(ApprovalChoice::Deny),
                    0,
                    frame.area(),
                    true,
                )
            })
            .expect("render plain approval");
        let text = buffer_text(terminal.backend());
        assert!(text.contains("> Allow this command?"), "{text}");
        assert!(text.contains("cargo test --workspace"), "{text}");
        assert!(text.contains("1. Allow once"), "{text}");
        assert!(text.contains("2. Allow for this session"), "{text}");
        assert!(text.contains("3. Always allow in this project"), "{text}");
        assert!(text.contains("> 4. Deny"), "{text}");
        assert!(!text.contains('›'));
    }

    #[test]
    fn proposed_multiline_edits_keep_their_line_layout() {
        let prompt = prompt("Target: src/main.rs\nProposed change:\n+fn main() {}\n- old main");
        let choice = Some(ApprovalChoice::Once);
        let height = height(&prompt, choice, 60, 12, false);
        let backend = TestBackend::new(60, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| draw(frame, &prompt, choice, 0, frame.area(), false))
            .expect("render multiline approval");
        let text = buffer_text(terminal.backend());
        let target = text.find("Target  src/main.rs").expect("target line");
        let change = text.find("Proposed change:").expect("change heading");
        let added = text.find("+fn main() {}").expect("added line");
        let removed = text.find("- old main").expect("removed line");
        assert!(
            target < change && change < added && added < removed,
            "{text}"
        );
    }

    #[test]
    fn session_and_checkout_scopes_are_truthful_and_selection_specific() {
        let prompt = prompt("cargo test --workspace");
        for (choice, hint) in [
            (
                ApprovalChoice::Session,
                "Remembers this exact action in this session",
            ),
            (
                ApprovalChoice::Project,
                "Remembers this exact action in this checkout",
            ),
        ] {
            let height = height(&prompt, Some(choice), 80, 10, false);
            let backend = TestBackend::new(80, height);
            let mut terminal = Terminal::new(backend).expect("test backend");
            terminal
                .draw(|frame| draw(frame, &prompt, Some(choice), 0, frame.area(), false))
                .expect("render scoped approval");
            let text = buffer_text(terminal.backend());
            assert!(text.contains("/workspace/rydex"), "{text}");
            assert!(text.contains(hint), "{text}");
        }
    }

    #[test]
    fn narrow_and_short_cards_preserve_action_and_four_choices() {
        let prompt = prompt("cargo test --workspace");
        let choice = Some(ApprovalChoice::Project);
        let height = height(&prompt, choice, 26, 4, false);
        assert_eq!(height, 4);
        let backend = TestBackend::new(26, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| draw(frame, &prompt, choice, 0, frame.area(), false))
            .expect("render compact approval");
        let text = buffer_text(terminal.backend());
        assert!(text.contains("Allow this command?"), "{text}");
        assert!(text.contains("cargo test --workspace"), "{text}");
        assert!(text.contains("1. Once"), "{text}");
        assert!(text.contains("2. Session"), "{text}");
        assert!(text.contains("3. Project"), "{text}");
        assert!(text.contains("4. Deny"), "{text}");
        assert!(text.contains("›3. Project"), "{text}");
    }

    #[test]
    fn unavailable_persistent_choices_are_omitted_without_renumbering_deny() {
        let mut prompt = prompt("read_file src/main.rs");
        prompt.session_grant_available = false;
        prompt.project_grant_available = false;
        let height = height(&prompt, Some(ApprovalChoice::Once), 80, 10, false);
        let backend = TestBackend::new(80, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &prompt,
                    Some(ApprovalChoice::Once),
                    0,
                    frame.area(),
                    false,
                )
            })
            .expect("render single-use approval");
        let text = buffer_text(terminal.backend());
        assert!(text.contains("1. Allow once"), "{text}");
        assert!(text.contains("4. Deny"), "{text}");
        assert!(!text.contains("2. Allow for this session"), "{text}");
        assert!(!text.contains("3. Always allow in this project"), "{text}");
    }

    #[test]
    fn long_details_keep_scrolling_and_choices_visible() {
        let many_args = (0..40)
            .map(|index| format!("--feature-name-{index:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let prompt = prompt(&format!("cargo test --target x86_64 {many_args} final_arg"));
        let choice = Some(ApprovalChoice::Once);
        let height = height(&prompt, choice, 48, 10, false);
        assert!(height <= 10);
        let backend = TestBackend::new(48, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| draw(frame, &prompt, choice, 0, frame.area(), false))
            .expect("render first page");
        let top = buffer_text(terminal.backend());
        assert!(top.contains("Allow this command?"), "{top}");
        assert!(top.contains("1. Allow once"), "{top}");
        assert!(top.contains("4. Deny"), "{top}");
        assert!(top.contains("PgUp/Dn scroll"), "{top}");

        terminal
            .draw(|frame| draw(frame, &prompt, choice, u16::MAX, frame.area(), false))
            .expect("render last page");
        let bottom = buffer_text(terminal.backend());
        assert!(bottom.contains("final_arg"), "{bottom}");
        assert!(bottom.contains("1. Allow once"), "{bottom}");
        assert!(bottom.contains("4. Deny"), "{bottom}");
    }

    #[test]
    fn confirmation_requires_room_for_the_review_surface() {
        let prompt = ApprovalPrompt {
            title: "Allow this directory to be listed?",
            detail: "find \"/workspace/project\" -maxdepth 2 -type f -print".into(),
            workspace: PathBuf::from("/workspace/project"),
            session_grant_available: true,
            project_grant_available: true,
        };
        for plain in [false, true] {
            // With a draft in progress, no option is selected yet. The card
            // still needs to admit navigation and reveal the complete action,
            // current directory, all choices, and the keyboard help.
            assert!(!can_confirm(&prompt, None, 24, 7, plain, 0));
            assert!(can_confirm(&prompt, None, 24, 13, plain, 1));

            let card_height = height(&prompt, None, 24, 12, plain);
            let backend = TestBackend::new(24, card_height);
            let mut terminal = Terminal::new(backend).expect("test backend");
            terminal
                .draw(|frame| draw(frame, &prompt, None, 0, frame.area(), plain))
                .expect("render narrow review surface");
            let text = buffer_text(terminal.backend());
            assert!(text.contains("Allow this directory"), "{text}");
            assert!(text.contains("to be listed?"), "{text}");
            assert!(text.contains("find"), "{text}");
            assert!(text.contains("\"/workspace/project\""), "{text}");
            assert!(text.contains("/workspace/"), "{text}");
            assert!(text.contains("1. Once"), "{text}");
            assert!(text.contains("2. Session"), "{text}");
            assert!(text.contains("3. Project"), "{text}");
            assert!(text.contains("4. Deny"), "{text}");
            assert!(
                text.contains(if plain {
                    "PgUp/PgDn scroll"
                } else {
                    "PgUp/Dn scroll"
                }),
                "{text}"
            );
        }
    }

    fn render(
        prompt: &ApprovalPrompt,
        choice: Option<ApprovalChoice>,
        width: u16,
        max: u16,
        scroll: u16,
        plain: bool,
    ) -> (Terminal<TestBackend>, u16) {
        let rows = height(prompt, choice, width, max, plain);
        let mut terminal = Terminal::new(TestBackend::new(width, rows)).expect("test backend");
        terminal
            .draw(|frame| draw(frame, prompt, choice, scroll, frame.area(), plain))
            .expect("render approval");
        (terminal, rows)
    }

    #[test]
    fn a_roomy_card_has_blank_shaded_rows_above_and_below() {
        let prompt = prompt("cargo test");
        let choice = Some(ApprovalChoice::Once);
        let (terminal, rows) = render(&prompt, choice, 60, 30, 0, false);
        let layout = card_layout(&prompt, choice, 60, 30, false);
        assert!(layout.padded && layout.footer_gap);
        assert_eq!(rows, layout.height);
        let buffer = terminal.backend().buffer();
        for y in [0, rows - 1] {
            assert!(
                (0..60).all(|x| buffer[(x, y)].bg == SURFACE && buffer[(x, y)].symbol() == " ")
            );
        }
        let text = buffer_text(terminal.backend());
        let title = text.lines().position(|l| l.contains("Allow this command?"));
        assert_eq!(title, Some(1), "{text}");
        assert!(!text.contains("› Allow this command?"), "{text}");
    }

    #[test]
    fn padding_is_dropped_first_and_never_at_the_minimum_height() {
        let prompt = prompt("cargo test");
        let choice = Some(ApprovalChoice::Once);
        let minimal = card_layout(&prompt, choice, 60, 9, false);
        assert!(!minimal.padded && !minimal.footer_gap && !minimal.spaced);
        let (terminal, rows) = render(&prompt, choice, 60, 9, 0, false);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(terminal.backend());
        assert!(text.lines().next().unwrap().contains("Allow this command?"));
        assert_eq!(buffer[(0, rows - 1)].bg, SURFACE);
        assert!(text.lines().last().unwrap().contains("Esc"), "{text}");
        let mid = card_layout(&prompt, choice, 60, 10, false);
        assert!(mid.spaced && !mid.padded && !mid.footer_gap);
        let more = card_layout(&prompt, choice, 60, 12, false);
        assert!(more.spaced && more.footer_gap && !more.padded);
        assert!(card_layout(&prompt, choice, 60, 13, false).padded);
    }

    #[test]
    fn spare_rows_never_change_whether_the_card_can_confirm() {
        let prompt = prompt("cargo test --workspace");
        for plain in [false, true] {
            for width in [24, 40, 80] {
                for rows in 4..40 {
                    let roomy = can_confirm(&prompt, None, width, rows, plain, 0);
                    let base = card_layout(&prompt, Some(ApprovalChoice::Once), width, rows, plain);
                    let expected = base.mode == LayoutMode::Vertical
                        && base.show_scope
                        && base.show_footer
                        && base.detail_rows > 0
                        && (base.detail_total <= base.detail_rows || base.scroll_hint);
                    assert_eq!(roomy, expected, "{width}x{rows} plain={plain}");
                }
                // Once confirmation is possible, extra rows keep it possible.
                let first = (4..60).find(|rows| can_confirm(&prompt, None, width, *rows, plain, 0));
                if let Some(first) = first {
                    assert!((first..80).all(|r| can_confirm(&prompt, None, width, r, plain, 0)));
                }
            }
        }
    }

    #[test]
    fn every_choice_and_the_exact_command_survive_every_width() {
        let command = "cargo test --workspace";
        let prompt = prompt(command);
        for width in [20, 38, 62, 132] {
            let (terminal, _) = render(&prompt, Some(ApprovalChoice::Once), width, 24, 0, false);
            let text = buffer_text(terminal.backend()).replace('\n', "");
            let squashed: String = text.split_whitespace().collect();
            for needle in ["cargo", "test", "--workspace", "1.", "2.", "3.", "4.Deny"] {
                assert!(squashed.contains(needle), "{width}: {needle}\n{text}");
            }
            let joined: String = command.split_whitespace().collect();
            assert!(squashed.contains(&joined), "{width}: command\n{text}");
        }
    }

    #[test]
    fn shell_labels_share_one_aligned_column_with_the_command_verbatim() {
        let prompt =
            prompt("$ cargo test 2>&1 | tail\nPurpose: Run the view tests\nTime limit: 120 s");
        let (terminal, _) = render(&prompt, Some(ApprovalChoice::Once), 80, 30, 0, false);
        let text = buffer_text(terminal.backend());
        assert!(text.contains("$ cargo test 2>&1 | tail"), "{text}");
        let col = |needle: &str| {
            text.lines()
                .find(|line| line.contains(needle))
                .and_then(|line| line.find(needle))
                .expect(needle)
        };
        assert_eq!(col("Run the view tests"), col("120 s"), "{text}");
        assert_eq!(col("Purpose  "), col("Time limit"), "{text}");
        let plain = render(&prompt, Some(ApprovalChoice::Once), 80, 30, 0, true).0;
        assert!(buffer_text(plain.backend()).contains("Purpose: Run the view tests"));
    }

    #[test]
    fn a_long_diff_shows_how_many_lines_remain() {
        let body = (0..40)
            .map(|index| format!("  + line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = prompt(&format!("Target: src/a.rs\nProposed change:\n{body}"));
        let (terminal, _) = render(&prompt, Some(ApprovalChoice::Once), 80, 14, 0, false);
        let text = buffer_text(terminal.backend());
        assert!(text.contains("more lines"), "{text}");
        assert!(text.contains("PgUp/PgDn scroll"), "{text}");
        let (narrow, _) = render(&prompt, Some(ApprovalChoice::Once), 40, 14, 0, false);
        assert!(!buffer_text(narrow.backend()).contains("more lines"));
        let (plain, _) = render(&prompt, Some(ApprovalChoice::Once), 80, 14, 0, true);
        assert!(!buffer_text(plain.backend()).contains("more lines"));
    }
}
