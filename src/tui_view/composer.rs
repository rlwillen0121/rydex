use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Padding, Paragraph, Widget, Wrap};

use super::{
    MUTED, SURFACE, SURFACE_HINT, SURFACE_TEXT, TEXT, accent, foreground, sanitize_terminal, strong,
};

const MAX_HEIGHT: u16 = 6;
const CURSOR_BACKGROUND: Color = Color::Rgb(255, 255, 255);

pub(super) struct Composer<'a> {
    pub prompt: &'a str,
    pub cursor: usize,
    pub plain: bool,
    pub hint: &'static str,
}

impl Composer<'_> {
    /// Return the preferred height, including the strip's vertical padding.
    pub(super) fn height(&self, width: u16) -> u16 {
        let vertical_padding = u16::from(!self.plain) * 2;
        let gutter = self.gutter(self.content_width(width));
        let content_width = self.content_width(width) - gutter;
        let lines = self.body_lines(gutter).0;
        let logical_rows = lines.len();
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let rows = if paragraph.line_width() <= usize::from(content_width) {
            logical_rows
        } else {
            paragraph.line_count(content_width)
        }
        .clamp(1, usize::from(MAX_HEIGHT.saturating_sub(vertical_padding)))
            as u16;
        rows + vertical_padding
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        // At normal heights, leave one row of air above and below the input.
        // Short terminals drop that padding to keep the draft visible.
        let vertical_padding = if !self.plain && area.height >= 3 {
            1
        } else {
            0
        };
        let block = Block::new()
            .style(self.background_style())
            .padding(Padding::new(
                self.horizontal_padding(area.width),
                self.horizontal_padding(area.width),
                vertical_padding,
                vertical_padding,
            ));
        let inside = block.inner(area);
        frame.render_widget(block, area);
        if inside.width == 0 || inside.height == 0 {
            return;
        }

        // The marker sits in a two-column gutter so wrapped rows hang under
        // the text, exactly like the sent message in the transcript.
        let gutter = self.gutter(inside.width);
        let text_width = inside.width - gutter;
        let (body, prefixes) = self.body_lines(gutter);
        let mut starts = Vec::with_capacity(body.len());
        let mut row = 0usize;
        for line in &body {
            starts.push(row);
            row += wrapped_line_count_of(line, text_width);
        }
        let paragraph = Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .style(self.text_style());
        let cursor_row = self.cursor_row(&paragraph, text_width, gutter > 0);
        let scroll = cursor_row
            .saturating_sub(usize::from(inside.height.saturating_sub(1)))
            .min(usize::from(u16::MAX)) as u16;

        let text_area = Rect::new(inside.x + gutter, inside.y, text_width, inside.height);
        frame.render_widget(paragraph.scroll((scroll, 0)), text_area);
        for (start, prefix) in starts.into_iter().zip(prefixes) {
            let Some(y) = start.checked_sub(usize::from(scroll)) else {
                continue;
            };
            if y < usize::from(inside.height) {
                let area = Rect::new(inside.x, inside.y + y as u16, gutter, 1);
                frame.render_widget(Paragraph::new(Line::from(prefix)), area);
            }
        }
    }

    /// Width of the marker column; narrow strips keep it inline instead.
    fn gutter(&self, content_width: u16) -> u16 {
        if content_width > 4 { 2 } else { 0 }
    }

    /// The draft lines with their leading marker span split off when a
    /// gutter is in use.
    fn body_lines(&self, gutter: u16) -> (Vec<Line<'_>>, Vec<Span<'_>>) {
        let mut lines = self.lines();
        let mut prefixes = Vec::new();
        if gutter > 0 {
            for line in &mut lines {
                prefixes.push(line.spans.remove(0));
            }
        }
        (lines, prefixes)
    }

    fn safe_parts(&self) -> (String, String) {
        let cursor = self
            .prompt
            .floor_char_boundary(self.cursor.min(self.prompt.len()));
        (
            sanitize_terminal(&self.prompt[..cursor]),
            sanitize_terminal(&self.prompt[cursor..]),
        )
    }

    fn lines(&self) -> Vec<Line<'_>> {
        if self
            .prompt
            .chars()
            .all(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
        {
            let mut spans = vec![Span::styled(
                self.marker(),
                foreground(accent(), self.plain),
            )];
            // Rich mode lays the cursor over the hint's first character so the
            // hint starts in the same column as typed text (and a sent message).
            let first = self.hint.chars().next().filter(|_| !self.plain);
            if let Some(first) = first {
                spans.push(Span::styled(first.to_string(), self.caret_style()));
                spans.push(Span::styled(
                    self.hint[first.len_utf8()..].to_owned(),
                    self.hint_style(),
                ));
            } else {
                spans.push(Span::styled(self.caret(), self.caret_style()));
                if self.plain {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(self.hint, self.hint_style()));
            }
            return vec![Line::from(spans)];
        }

        let (before, after) = self.safe_parts();
        let caret_line = before.matches('\n').count();
        let mut lines = Vec::with_capacity(caret_line + after.matches('\n').count() + 1);
        let mut after_lines = after.split('\n');
        for (index, before_line) in before.split('\n').enumerate() {
            let prefix = if index == 0 { self.marker() } else { "  " };
            let mut spans = vec![Span::styled(prefix, foreground(accent(), self.plain))];

            if index == caret_line {
                let after_line = after_lines.next().unwrap_or_default();
                let mut current_line = String::with_capacity(before_line.len() + after_line.len());
                current_line.push_str(before_line);
                current_line.push_str(after_line);
                if let Some((start, end)) = cluster_bounds_at(&current_line, before_line.len())
                    && display_width(&current_line[start..end]) != 0
                {
                    spans.push(Span::raw(current_line[..start].to_owned()));
                    spans.push(Span::styled(
                        current_line[start..end].to_owned(),
                        self.caret_style(),
                    ));
                    spans.push(Span::raw(current_line[end..].to_owned()));
                } else {
                    spans.push(Span::raw(before_line.to_owned()));
                    spans.push(Span::styled(self.caret(), self.caret_style()));
                    spans.push(Span::raw(after_line.to_owned()));
                }
                lines.push(Line::from(spans));

                for after_line in after_lines {
                    lines.push(Line::from(vec![
                        Span::styled("  ", foreground(accent(), self.plain)),
                        Span::raw(after_line.to_owned()),
                    ]));
                }
                break;
            }
            spans.push(Span::raw(before_line.to_owned()));
            lines.push(Line::from(spans));
        }
        lines
    }

    fn cursor_row(&self, paragraph: &Paragraph<'_>, width: u16, gutter: bool) -> usize {
        if self.prompt.is_empty() {
            return 0;
        }

        // A fitted paragraph has no soft-wrap ambiguity. Its logical line is
        // the caret row, so avoid allocating and scanning a rendered probe.
        if paragraph.line_width() <= usize::from(width) {
            let cursor = self
                .prompt
                .floor_char_boundary(self.cursor.min(self.prompt.len()));
            return self.prompt[..cursor]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count();
        }

        let estimate = self.estimated_cursor_row(width, gutter);
        let probe_start = estimate.saturating_sub(3).min(usize::from(u16::MAX)) as u16;
        let probe_area = Rect::new(0, 0, width.max(1), 7);
        let mut probe = Buffer::empty(probe_area);
        paragraph
            .clone()
            .scroll((probe_start, 0))
            .render(probe_area, &mut probe);

        (0..probe_area.height)
            .find_map(|y| {
                (0..probe_area.width).find_map(|x| {
                    let cell = &probe[(x, y)];
                    cell.style()
                        .add_modifier
                        .contains(Modifier::BOLD)
                        .then_some(usize::from(probe_start) + usize::from(y))
                })
            })
            .unwrap_or(estimate)
    }

    fn estimated_cursor_row(&self, width: u16, gutter: bool) -> usize {
        let (before, _) = self.safe_parts();
        let caret = self.caret();
        let wrap_width = width.max(1);

        let (completed, current) = before
            .rsplit_once('\n')
            .map_or((None, before.as_str()), |(completed, current)| {
                (Some(completed), current)
            });

        let mut row = 0;
        if let Some(completed) = completed {
            for (index, line) in completed.split('\n').enumerate() {
                let prefix = if gutter {
                    ""
                } else if index == 0 {
                    self.marker()
                } else {
                    "  "
                };
                row += wrapped_line_count(&format!("{prefix}{line}"), wrap_width);
            }
        }

        let prefix = if gutter {
            ""
        } else if completed.is_some() {
            "  "
        } else {
            self.marker()
        };
        let after = self.safe_parts().1;
        let after_line = after.split('\n').next().unwrap_or_default();
        let mut current_line = String::with_capacity(current.len() + after_line.len());
        current_line.push_str(current);
        current_line.push_str(after_line);
        let mut through_caret = format!("{prefix}{current}");
        if let Some((start, end)) = cluster_bounds_at(&current_line, current.len())
            && display_width(&current_line[start..end]) != 0
        {
            through_caret.push_str(&current_line[start..end]);
        } else {
            through_caret.push_str(caret);
        }
        row + wrapped_line_count(&through_caret, wrap_width).saturating_sub(1)
    }

    fn marker(&self) -> &'static str {
        if self.plain { "> " } else { "› " }
    }

    fn caret(&self) -> &'static str {
        if self.plain { "_" } else { "█" }
    }

    fn background_style(&self) -> Style {
        if self.plain {
            Style::new()
        } else {
            Style::new().bg(SURFACE)
        }
    }

    fn text_style(&self) -> Style {
        if self.plain {
            foreground(TEXT, true)
        } else {
            Style::new().fg(SURFACE_TEXT)
        }
    }

    fn caret_style(&self) -> Style {
        if self.plain {
            strong(accent(), true)
        } else {
            Style::new()
                .fg(SURFACE)
                .bg(CURSOR_BACKGROUND)
                .add_modifier(Modifier::BOLD)
        }
    }

    fn hint_style(&self) -> Style {
        if self.plain {
            foreground(MUTED, true)
        } else {
            Style::new().fg(SURFACE_HINT)
        }
    }

    fn horizontal_padding(&self, width: u16) -> u16 {
        u16::from(!self.plain && width >= 10)
    }

    fn content_width(&self, width: u16) -> u16 {
        width
            .saturating_sub(2 * self.horizontal_padding(width))
            .max(1)
    }
}

fn wrapped_line_count(text: &str, width: u16) -> usize {
    Paragraph::new(Line::raw(text))
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
}

fn wrapped_line_count_of(line: &Line<'_>, width: u16) -> usize {
    Paragraph::new(line.clone())
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .max(1)
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Locate the exact grapheme that the terminal's paragraph renderer will draw.
fn cluster_bounds_at(text: &str, cursor: usize) -> Option<(usize, usize)> {
    if cursor >= text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let span = Span::raw(text);
    let mut start = 0;
    for grapheme in span.styled_graphemes(Style::default()) {
        let end = start + grapheme.symbol.len();
        if cursor < end {
            return Some((start, end));
        }
        start = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn rendered_caret_row(composer: &Composer<'_>, width: u16, height: u16) -> Option<u16> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                let area = frame.area();
                composer.draw(frame, area);
            })
            .expect("draw composer");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height).find(|&y| {
            (0..buffer.area.width).any(|x| {
                let cell = &buffer[(x, y)];
                cell.bg == CURSOR_BACKGROUND && cell.style().add_modifier.contains(Modifier::BOLD)
            })
        })
    }

    #[test]
    fn height_counts_wrapped_lines_and_caps_the_strip() {
        let prompt = (0..20)
            .map(|_| "wide 界 text")
            .collect::<Vec<_>>()
            .join("\n");
        let composer = Composer {
            prompt: &prompt,
            cursor: prompt.len(),
            plain: false,
            hint: "",
        };
        assert_eq!(composer.height(12), MAX_HEIGHT);

        let plain = Composer {
            plain: true,
            ..composer
        };
        assert_eq!(plain.height(12), MAX_HEIGHT);
    }

    #[test]
    fn narrow_wrapping_with_wide_glyphs_keeps_end_caret_visible() {
        let prompt = "界界界界界界";
        let composer = Composer {
            prompt,
            cursor: prompt.len(),
            plain: false,
            hint: "",
        };
        // The padded strip keeps its caret in the content row even though the
        // glyphs wrap at width 5.
        assert_eq!(rendered_caret_row(&composer, 5, 3), Some(1));
    }

    #[test]
    fn caret_at_newline_and_after_trailing_newline_stays_visible() {
        let prompt = "界界界界\nnext\n";
        let before_newline = Composer {
            prompt,
            cursor: "界界界界".len(),
            plain: false,
            hint: "",
        };
        assert_eq!(rendered_caret_row(&before_newline, 5, 3), Some(1));

        let after_newline = Composer {
            cursor: prompt.len(),
            ..before_newline
        };
        assert_eq!(rendered_caret_row(&after_newline, 5, 3), Some(1));
    }

    #[test]
    fn cursor_mid_word_tracks_ratatui_word_wraps() {
        let prompt = "abcde";
        let composer = Composer {
            prompt,
            cursor: 1,
            plain: false,
            hint: "",
        };

        // The marker has its own two-column gutter, so the word starts on the
        // first row and wraps in the three remaining columns; the caret
        // inside it is on that first row.
        assert_eq!(rendered_caret_row(&composer, 5, 2), Some(0));
        // A word longer than the row pushes the caret onto the second row.
        let late = Composer {
            cursor: 4,
            ..composer
        };
        assert_eq!(rendered_caret_row(&late, 5, 2), Some(1));
    }

    #[test]
    fn wrapped_draft_rows_hang_under_the_text_not_the_marker() {
        let prompt = "alpha beta gamma delta epsilon";
        let composer = Composer {
            prompt,
            cursor: 0,
            plain: false,
            hint: "",
        };
        let backend = TestBackend::new(16, 5);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| composer.draw(frame, frame.area()))
            .expect("draw composer");
        let buffer = terminal.backend().buffer();
        let row = |y: u16| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row(1).starts_with(" › "), "{:?}", row(1));
        let second = row(2);
        assert!(second.starts_with("   "), "{second:?}");
        assert!(!second.trim().is_empty());
    }

    #[test]
    fn cursor_near_start_scrolls_to_start_of_long_draft() {
        let prompt = "start\nsecond\nthird\nfourth\nfifth";
        let composer = Composer {
            prompt,
            cursor: 0,
            plain: false,
            hint: "",
        };
        assert_eq!(rendered_caret_row(&composer, 18, 3), Some(1));
    }

    #[test]
    fn roomy_composer_uses_a_padded_square_strip_with_readable_hint() {
        let composer = Composer {
            prompt: "",
            cursor: 0,
            plain: false,
            hint: "Ask about this folder",
        };
        let width = 32;
        let height = composer.height(width);
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| composer.draw(frame, frame.area()))
            .expect("draw composer");

        let buffer = terminal.backend().buffer();
        assert_eq!(height, 3);
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert_eq!(buffer[(width - 1, 0)].symbol(), " ");
        assert_eq!(buffer[(0, 1)].symbol(), " ");
        assert_eq!(buffer[(0, 1)].bg, SURFACE);
        assert_eq!(buffer[(width - 1, 1)].bg, SURFACE);
        assert_eq!(buffer[(1, 1)].symbol(), "›");
        assert_eq!(buffer[(3, 1)].symbol(), "A");
        assert_eq!(buffer[(3, 1)].fg, SURFACE);
        assert_eq!(buffer[(3, 1)].bg, CURSOR_BACKGROUND);
        assert_eq!(buffer[(4, 1)].symbol(), "s");
        assert_eq!(buffer[(4, 1)].fg, SURFACE_HINT);
        let row: String = (0..width).map(|x| buffer[(x, 1)].symbol()).collect();
        assert!(row.contains("› Ask about this folder"));
    }

    #[test]
    fn typed_text_has_explicit_contrast_and_plain_mode_has_no_color() {
        let colored = Composer {
            prompt: "typed",
            cursor: 2,
            plain: false,
            hint: "Ask about this folder",
        };
        let backend = TestBackend::new(24, 3);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| colored.draw(frame, frame.area()))
            .expect("draw colored composer");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 1)].symbol(), "›");
        assert_eq!(buffer[(3, 1)].symbol(), "t");
        assert_eq!(buffer[(3, 1)].fg, SURFACE_TEXT);
        assert_eq!(buffer[(3, 1)].bg, SURFACE);
        assert_eq!(buffer[(5, 1)].symbol(), "p");
        assert_eq!(buffer[(5, 1)].fg, SURFACE);
        assert_eq!(buffer[(5, 1)].bg, CURSOR_BACKGROUND);
        assert_eq!(buffer[(6, 1)].symbol(), "e");

        let plain = Composer {
            plain: true,
            ..colored
        };
        let backend = TestBackend::new(24, 1);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| plain.draw(frame, frame.area()))
            .expect("draw plain composer");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), ">");
        assert_eq!(buffer[(2, 0)].symbol(), "t");
        assert_eq!(buffer[(2, 0)].fg, Color::Reset);
        assert_eq!(buffer[(2, 0)].bg, Color::Reset);
    }

    #[test]
    fn sanitized_empty_draft_keeps_the_placeholder_hint() {
        let composer = Composer {
            prompt: "\u{1b}",
            cursor: 1,
            plain: false,
            hint: "Ask about this folder",
        };

        let row = composer.lines().remove(0);
        let rendered: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(rendered, "› Ask about this folder");
    }

    #[test]
    fn fitted_multiline_wide_text_keeps_its_logical_caret_row() {
        let prompt = "界\nnext";
        let composer = Composer {
            prompt,
            cursor: prompt.len(),
            plain: false,
            hint: "Ask about this folder",
        };

        let width = 24;
        let height = composer.height(width);
        assert_eq!(rendered_caret_row(&composer, width, height), Some(2));
    }

    #[test]
    fn active_cursor_tracks_combining_and_zwj_clusters_without_inserting_a_glyph() {
        let combining = "e\u{301}x";
        assert_eq!(cluster_bounds_at(combining, 0), Some((0, "e\u{301}".len())));
        assert_eq!(cluster_bounds_at(combining, 1), Some((0, "e\u{301}".len())));

        let emoji = "👩\u{200d}💻x";
        let cluster_end = "👩\u{200d}💻".len();
        assert_eq!(cluster_bounds_at(emoji, 0), Some((0, cluster_end)));
        assert_eq!(cluster_bounds_at(emoji, "👩".len()), Some((0, cluster_end)));
        assert_eq!(
            cluster_bounds_at(emoji, cluster_end),
            Some((cluster_end, emoji.len()))
        );
        assert_eq!(cluster_bounds_at(emoji, emoji.len()), None);
    }

    #[test]
    fn short_and_plain_modes_keep_the_caret_visible() {
        let framed = Composer {
            prompt: "draft",
            cursor: "draft".len(),
            plain: false,
            hint: "Ask about this folder",
        };
        let short_backend = TestBackend::new(32, 2);
        let mut short_terminal = Terminal::new(short_backend).expect("test backend");
        short_terminal
            .draw(|frame| framed.draw(frame, frame.area()))
            .expect("draw short composer");
        let short = short_terminal.backend().buffer();
        assert_eq!(short[(0, 0)].symbol(), " ");
        assert_eq!(short[(1, 0)].symbol(), "›");
        assert_eq!(rendered_caret_row(&framed, 32, 2), Some(0));

        let plain = Composer {
            plain: true,
            ..framed
        };
        let plain_backend = TestBackend::new(12, 1);
        let mut plain_terminal = Terminal::new(plain_backend).expect("test backend");
        plain_terminal
            .draw(|frame| plain.draw(frame, frame.area()))
            .expect("draw plain composer");
        let buffer = plain_terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), ">");
        assert_eq!(rendered_caret_row(&plain, 12, 1), None);
        assert!(buffer.content.iter().any(|cell| cell.symbol() == "_"));
    }

    #[test]
    fn framed_wide_draft_keeps_the_caret_in_the_visible_content() {
        let prompt = "界界界界界界";
        let composer = Composer {
            prompt,
            cursor: prompt.len(),
            plain: false,
            hint: "Ask about this folder",
        };

        assert!(composer.height(24) >= 3);
        let height = composer.height(24);
        let caret_row = rendered_caret_row(&composer, 24, height).expect("visible caret");
        assert!(caret_row >= 1 && caret_row < height - 1);
    }

    #[test]
    fn compact_composer_keeps_usable_width_without_a_border() {
        let composer = Composer {
            prompt: "draft",
            cursor: 5,
            plain: false,
            hint: "Ask about this folder",
        };
        let width = 16;
        let height = composer.height(width);
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| composer.draw(frame, frame.area()))
            .expect("draw compact composer");

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), " ");
        assert_eq!(buffer[(0, 1)].bg, SURFACE);
        assert!(rendered_caret_row(&composer, width, height).is_some());
    }
}
