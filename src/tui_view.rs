//! Compact terminal rendering for the harness (ratatui 0.30).
//!
//! The module is intentionally stateless: the caller owns all runtime
//! state (transcript buffer, prompt input, cursor) and hands a fully
//! resolved [`View`] to [`draw`] each frame.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{buffer::Buffer, layout::Position};

/// One authored line of transcript or roster output.
pub struct Entry<'a> {
    pub label: &'a str,
    pub text: &'a str,
}

/// A fully resolved snapshot for one frame.
pub struct View<'a> {
    pub project: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub status: &'a str,
    /// Current prompt text; the caller owns the typing cursor and renders it
    /// only through this field.
    pub prompt: &'a str,
    pub transcript: &'a [Entry<'a>],
    pub roster: &'a [Entry<'a>],
    /// Wrapped transcript lines to scroll back from the bottom.
    pub scroll: u16,
    /// Monochrome mode: no colors, no borders.
    pub plain: bool,
}

// Dark-neutral canvas with violet branding, quiet green/amber status.
const BG: ratatui::style::Color = ratatui::style::Color::Rgb(24, 24, 27);
const FG: ratatui::style::Color = ratatui::style::Color::Rgb(205, 205, 210);
const DIM: ratatui::style::Color = ratatui::style::Color::Rgb(120, 120, 128);
const VIOLET: ratatui::style::Color = ratatui::style::Color::Rgb(167, 119, 221);
const GREEN: ratatui::style::Color = ratatui::style::Color::Rgb(107, 160, 107);
const AMBER: ratatui::style::Color = ratatui::style::Color::Rgb(214, 157, 74);

pub fn draw(frame: &mut Frame<'_>, view: &View<'_>) {
    let area = frame.area();
    if area.width < 2 || area.height < 2 {
        return;
    }
    paint_canvas(frame.buffer_mut(), area, view.plain);

    // Height budget: 1 title row, 1 footer row, up to 3 rows for the prompt.
    let prompt_h = 3u16.min(area.height.saturating_sub(2));
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(prompt_h),
        Constraint::Length(1),
    ])
    .split(area);

    draw_header(frame, view, rows[0]);
    draw_transcript(frame, view, rows[1]);
    draw_prompt(frame, view, rows[2]);
    draw_footer(frame, view, rows[3]);
}

fn paint_canvas(buf: &mut Buffer, area: Rect, plain: bool) {
    let style = if plain {
        Style::new()
    } else {
        Style::new().bg(BG)
    };
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[Position::new(x, y)].set_style(style);
        }
    }
}

fn draw_header(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    let plain = view.plain;
    let title = Line::from(vec![
        Span::styled(" Rust Agent Harness ", title_style(plain)),
        Span::styled(format!("{}  ", view.project), meta_style(plain)),
    ]);
    let right = Line::from(vec![
        Span::styled(
            format!("model:{}  effort:{}  ", view.model, view.effort),
            meta_style(plain),
        ),
        Span::styled(
            format!("{} ", view.status),
            status_style(view.status, plain),
        ),
    ]);
    let left_width = title.width() as u16;
    let right_width = right.width() as u16;
    if left_width.saturating_add(right_width) < area.width {
        frame.render_widget(title, alignment(area, left_width));
        frame.render_widget(right, right_aligned(area, right_width));
    } else if left_width <= area.width {
        // Narrow terminal: title wins, drop the meta tail.
        frame.render_widget(title, alignment(area, left_width));
    } else {
        frame.render_widget(Paragraph::new(title), area);
    }
}

fn alignment(area: Rect, width: u16) -> Rect {
    Rect::new(area.x, area.y, width.min(area.width), 1)
}

fn right_aligned(area: Rect, width: u16) -> Rect {
    let width = width.min(area.width);
    Rect::new(area.right() - width, area.y, width, 1)
}

fn draw_transcript(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    if area.is_empty() {
        return;
    }
    let plain = view.plain;
    // Team roster appears to the right only on wide terminals.
    let show_roster = area.width >= 90 && !view.roster.is_empty();
    let columns = if show_roster {
        Layout::horizontal([Constraint::Min(50), Constraint::Length(34)])
    } else {
        Layout::horizontal([Constraint::Min(0)])
    };
    let columns = columns.split(area);

    let mut lines: Vec<Line<'_>> = Vec::new();
    for entry in view.transcript {
        let mut body = entry.text.split('\n');
        lines.push(entry_line(
            &Entry {
                label: entry.label,
                text: body.next().unwrap_or_default(),
            },
            plain,
        ));
        lines.extend(body.map(|line| Line::from(Span::styled(line, transcript_style(plain)))));
        lines.push(Line::default());
    }
    let transcript = Paragraph::new(lines).wrap(Wrap { trim: true });
    let bottom = transcript
        .line_count(columns[0].width)
        .saturating_sub(usize::from(columns[0].height));
    let scroll = bottom.saturating_sub(usize::from(view.scroll));
    frame.render_widget(
        transcript.scroll((scroll.min(usize::from(u16::MAX)) as u16, 0)),
        columns[0],
    );

    if show_roster {
        let mut roster_lines: Vec<Line<'_>> = Vec::new();
        for entry in view.roster {
            roster_lines.push(Line::from(vec![Span::styled(
                format!(" {} ", entry.label),
                if plain {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(FG).add_modifier(Modifier::BOLD)
                },
            )]));
            if !entry.text.is_empty() {
                roster_lines.push(Line::from(Span::styled(
                    format!(" {}", entry.text),
                    meta_style(plain),
                )));
            }
            roster_lines.push(Line::from(""));
        }
        let block = if plain {
            Block::new()
        } else {
            Block::new()
                .borders(Borders::LEFT | Borders::TOP | Borders::BOTTOM)
                .border_style(Style::new().fg(DIM))
                .title_top(Line::from(Span::styled(" team ", meta_style(plain))))
        };
        let roster = Paragraph::new(roster_lines)
            .block(block)
            .wrap(Wrap { trim: true });
        frame.render_widget(roster, columns[1]);
    }
}

fn draw_prompt(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    if area.is_empty() {
        return;
    }
    let plain = view.plain;
    let block = if plain {
        Block::new()
    } else {
        Block::bordered()
            .border_style(Style::new().fg(VIOLET))
            .title_bottom(Line::from(" prompt ").alignment(Alignment::Left))
    };
    let prompt = Paragraph::new(view.prompt)
        .block(block)
        .wrap(Wrap { trim: false })
        .style(if plain {
            Style::new()
        } else {
            Style::new().fg(FG)
        });
    frame.render_widget(prompt, area);
}

fn draw_footer(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    if area.is_empty() {
        return;
    }
    let plain = view.plain;
    let key = if plain {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(VIOLET).add_modifier(Modifier::BOLD)
    };
    let sep = if plain {
        Style::new()
    } else {
        Style::new().fg(DIM)
    };
    let line = Line::from(vec![
        Span::styled(" Enter", key),
        Span::styled(" send", sep),
        Span::styled("  ·  ", sep),
        Span::styled(" Esc", key),
        Span::styled(" stop", sep),
        Span::styled("  ·  ", sep),
        Span::styled(" Ctrl+C", key),
        Span::styled(" quit", sep),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn transcript_style(plain: bool) -> Style {
    if plain {
        Style::new()
    } else {
        Style::new().fg(FG)
    }
}

fn entry_line<'a>(entry: &Entry<'a>, plain: bool) -> Line<'a> {
    Line::from(vec![
        Span::styled(
            format!(" {} ", entry.label),
            author_style(entry.label, plain),
        ),
        Span::styled(entry.text, transcript_style(plain)),
    ])
}

fn author_style(label: &str, plain: bool) -> Style {
    if plain {
        return Style::new().add_modifier(Modifier::BOLD);
    }
    let name = label.trim().to_ascii_lowercase();
    if matches!(name.as_str(), "user" | "you" | "human") {
        Style::new().fg(GREEN).add_modifier(Modifier::BOLD)
    } else if name.starts_with("tool") || name.starts_with("error") {
        Style::new().fg(AMBER)
    } else {
        Style::new().fg(VIOLET).add_modifier(Modifier::BOLD)
    }
}

fn title_style(plain: bool) -> Style {
    if plain {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(VIOLET).add_modifier(Modifier::BOLD)
    }
}

fn meta_style(plain: bool) -> Style {
    if plain {
        Style::new()
    } else {
        Style::new().fg(DIM)
    }
}

fn status_style(status: &str, plain: bool) -> Style {
    if plain {
        return Style::new();
    }
    let name = status.trim().to_ascii_lowercase();
    if name.starts_with("error") || name.starts_with("fail") || name.starts_with("stop") {
        Style::new().fg(AMBER)
    } else if name.is_empty() || name.starts_with("idle") {
        Style::new().fg(DIM)
    } else {
        Style::new().fg(GREEN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample<'a>(plain: bool) -> View<'a> {
        const TRANSCRIPT: [Entry<'static>; 3] = [
            Entry {
                label: "user",
                text: "inspect the repo",
            },
            Entry {
                label: "agent",
                text: "reading src/ now",
            },
            Entry {
                label: "tool:read",
                text: "ok",
            },
        ];
        const ROSTER: [Entry<'static>; 2] = [
            Entry {
                label: "lead",
                text: "planning",
            },
            Entry {
                label: "worker",
                text: "editing",
            },
        ];
        View {
            project: "rust-agent-harness",
            model: "qwen4",
            effort: "low",
            status: "running",
            prompt: "fix the failing test",
            transcript: &TRANSCRIPT,
            roster: if plain { &[] } else { &ROSTER },
            scroll: 0,
            plain,
        }
    }

    fn buffer_text(backend: &TestBackend) -> String {
        let buffer = backend.buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn render(width: u16, height: u16, view: &View<'_>) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal.draw(|frame| draw(frame, view)).expect("draw");
        buffer_text(terminal.backend())
    }

    #[test]
    fn wide_screen_shows_branding_roster_and_footer() {
        let view = sample(false);
        let text = render(100, 24, &view);
        assert!(text.contains("Rust Agent Harness"));
        assert!(text.contains(" team "));
        assert!(text.contains("Enter"));
        assert!(text.contains("Ctrl+C"));
        assert!(text.contains("fix the failing test"));
    }

    #[test]
    fn narrow_screen_drops_roster_and_survives() {
        let view = sample(false);
        let text = render(50, 12, &view);
        assert!(text.contains("Rust Agent Harness"));
        assert!(!text.contains(" team "));
    }

    #[test]
    fn plain_mode_renders_without_panic() {
        let view = sample(true);
        let text = render(80, 20, &view);
        assert!(text.contains("Rust Agent Harness"));
    }

    #[test]
    fn degenerate_sizes_do_not_panic() {
        let view = sample(false);
        render(1, 1, &view);
        render(3, 2, &view);
        render(120, 3, &view);
    }

    #[test]
    fn transcript_follows_the_end_of_multiline_answers() {
        let mut view = sample(false);
        let text = (0..30)
            .map(|index| format!("answer-line-{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let entries = [Entry {
            label: "assistant",
            text: &text,
        }];
        view.transcript = &entries;
        assert!(render(100, 12, &view).contains("answer-line-29"));
        view.scroll = 30;
        assert!(render(100, 12, &view).contains("answer-line-00"));
    }
}
