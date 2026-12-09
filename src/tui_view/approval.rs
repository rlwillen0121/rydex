//! A compact, explicit surface for a pending tool approval.

use crate::agent::ApprovalPrompt;
use crate::decisions::ApprovalChoice;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Padding, Paragraph, Wrap};

use super::{sanitize_terminal, workspace_label};

const BG: Color = Color::Rgb(51, 54, 62);
const FG: Color = Color::Rgb(232, 235, 241);
const QUIET: Color = Color::Rgb(177, 182, 192);
const PINK: Color = Color::Rgb(255, 79, 184);
const INK: Color = Color::Rgb(28, 24, 31);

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
        Style::new().bg(BG)
    };
    let block = Block::default()
        .style(base)
        .padding(Padding::new(1, 1, 0, 0));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return;
    }

    let layout = card_layout(prompt, choice, area.width, inner.height, plain);
    let mut y = inner.y;
    match layout.mode {
        LayoutMode::Vertical => {
            render_wrapped(
                frame,
                Text::from(title_line(prompt, plain)),
                Rect::new(inner.x, y, inner.width, layout.title_rows),
                base,
            );
            y = y.saturating_add(layout.title_rows);

            let detail_area = Rect::new(inner.x, y, inner.width, layout.detail_rows);
            let max_scroll = layout.detail_total.saturating_sub(layout.detail_rows);
            frame.render_widget(
                Paragraph::new(detail_text(prompt))
                    .style(if plain { Style::new() } else { base.fg(FG) })
                    .wrap(Wrap { trim: false })
                    .scroll((scroll.min(max_scroll), 0)),
                detail_area,
            );
            y = y.saturating_add(layout.detail_rows);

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

            if layout.show_footer {
                render_wrapped(
                    frame,
                    Text::from(footer_line(layout.scroll_hint, inner.width, plain)),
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
        Paragraph::new(detail_text(prompt))
            .style(if plain { Style::new() } else { base.fg(FG) })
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
    let detail_total = wrapped_rows(detail_text(prompt), inner_width).max(1);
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
        let no_scroll_footer = footer_line(false, inner_width, plain);
        let no_scroll_footer_rows = wrapped_rows(Text::from(no_scroll_footer), inner_width).max(1);
        let room_without_footer = max_height.saturating_sub(base_rows);
        let likely_scroll =
            detail_total > room_without_footer.saturating_sub(no_scroll_footer_rows);
        let footer = footer_line(likely_scroll, inner_width, plain);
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
        return CardLayout {
            height: title_rows
                .saturating_add(detail_rows)
                .saturating_add(scope_rows)
                .saturating_add(menu_rows)
                .saturating_add(footer_rows)
                .min(max_height),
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
    let marker = if plain { ">" } else { "›" };
    let accent = if plain {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(PINK).add_modifier(Modifier::BOLD)
    };
    Line::from(vec![
        Span::styled(format!("{marker} "), accent),
        Span::styled(sanitize_terminal(prompt.title), accent),
    ])
}

fn detail_text(prompt: &ApprovalPrompt) -> Text<'static> {
    let clean = sanitize_terminal(&prompt.detail);
    Text::from(
        clean
            .split('\n')
            .map(|line| Line::from(line.to_owned()))
            .collect::<Vec<_>>(),
    )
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
        Style::new().fg(QUIET)
    };
    let mut spans = vec![Span::styled("  In ", style), Span::styled(location, style)];
    if let Some(hint) = hint {
        spans.push(Span::styled(" · ", style));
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
    let marker = if plain { ">" } else { "›" };
    let number = option_number(option);
    let label = if width < 38 {
        compact_option_label(option)
    } else {
        option.label()
    };
    let marker_style = if selected && !plain {
        Style::new().fg(PINK).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else if plain {
        Style::new()
    } else {
        Style::new().fg(QUIET)
    };
    let option_style = if selected && !plain {
        Style::new().fg(INK).bg(PINK).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else if plain {
        Style::new()
    } else {
        Style::new().fg(FG)
    };
    Line::from(vec![
        Span::styled(
            if selected {
                format!("{marker} ")
            } else {
                "  ".into()
            },
            marker_style,
        ),
        Span::styled(format!("{number}. {label}"), option_style),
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
        Style::new().fg(PINK).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let label_style = if selected && !plain {
        Style::new().fg(INK).bg(PINK).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else if plain {
        Style::new()
    } else {
        Style::new().fg(FG)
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

fn footer_line(scroll_hint: bool, width: u16, plain: bool) -> Line<'static> {
    let text = if plain {
        if scroll_hint {
            "PgUp/PgDn scroll · Up/Down select · Enter confirm · Esc stop"
        } else {
            "Up/Down select · Enter confirm · Esc stop"
        }
    } else if scroll_hint && width < 52 {
        "PgUp/Dn scroll · ↑/↓ select · Enter · Esc stop"
    } else if scroll_hint {
        "PgUp/PgDn scroll · ↑/↓ select · Enter confirm · Esc stop"
    } else {
        "↑/↓ select · Enter confirm · Esc stop"
    };
    let style = if plain {
        Style::new()
    } else {
        Style::new().fg(QUIET)
    };
    Line::from(Span::styled(text, style))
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
    fn selected_choice_uses_the_pink_decision_accent() {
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
        assert_eq!(buffer[(x, y)].fg, INK);
        assert_eq!(buffer[(x, y)].bg, PINK);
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
        let target = text.find("Target: src/main.rs").expect("target line");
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
}
