use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

use super::{BORDER, MINT, MUTED, TEXT, foreground, sanitize_terminal, strong};

const MAX_HEIGHT: u16 = 6;

pub(super) struct Composer<'a> {
    pub prompt: &'a str,
    pub cursor: usize,
    pub plain: bool,
    pub registered: bool,
}

impl Composer<'_> {
    /// Return the preferred height, including the optional top rule.
    pub(super) fn height(&self, width: u16) -> u16 {
        let top = u16::from(!self.plain);
        let rows = Paragraph::new(self.lines())
            .wrap(Wrap { trim: false })
            .line_count(width.max(1))
            .clamp(1, usize::from(MAX_HEIGHT - top)) as u16;
        rows + top
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let top_rule = !self.plain && area.height >= 2;
        let block = if top_rule {
            Block::new()
                .borders(Borders::TOP)
                .border_style(foreground(BORDER, self.plain))
        } else {
            Block::new()
        };
        let inside = block.inner(area);
        if inside.width == 0 || inside.height == 0 {
            frame.render_widget(block, area);
            return;
        }

        let cursor_row = self.cursor_row(inside.width);
        let scroll = cursor_row
            .saturating_sub(usize::from(inside.height.saturating_sub(1)))
            .min(usize::from(u16::MAX)) as u16;

        frame.render_widget(
            Paragraph::new(self.lines())
                .block(block)
                .wrap(Wrap { trim: false })
                .style(foreground(TEXT, self.plain))
                .scroll((scroll, 0)),
            area,
        );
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

    fn lines(&self) -> Vec<Line<'static>> {
        let (before, after) = self.safe_parts();
        let caret = self.caret();
        let text = format!("{before}{caret}{after}");
        if before.is_empty() && after.is_empty() {
            let marker = self.marker();
            let hint = if self.registered {
                " Describe a task"
            } else {
                " Ask about this folder"
            };
            return vec![Line::from(vec![
                Span::styled(marker, strong(MINT, self.plain)),
                Span::styled(caret, strong(MINT, self.plain)),
                Span::styled(hint, foreground(MUTED, self.plain)),
            ])];
        }

        let caret_start = before.len();
        let caret_end = caret_start + caret.len();
        let mut lines = Vec::new();
        let mut start = 0;
        for (index, content) in text.split('\n').enumerate() {
            let end = start + content.len();
            let prefix = if index == 0 { self.marker() } else { "  " };
            let mut spans = vec![Span::styled(prefix, strong(MINT, self.plain))];
            if start <= caret_start && caret_end <= end {
                let local_start = caret_start - start;
                let local_end = caret_end - start;
                spans.push(Span::raw(content[..local_start].to_owned()));
                spans.push(Span::styled(caret, strong(MINT, self.plain)));
                spans.push(Span::raw(content[local_end..].to_owned()));
            } else {
                spans.push(Span::raw(content.to_owned()));
            }
            lines.push(Line::from(spans));
            start = end + 1;
        }
        lines
    }

    fn cursor_row(&self, width: u16) -> usize {
        let estimate = self.estimated_cursor_row(width);
        let probe_start = estimate.saturating_sub(3).min(usize::from(u16::MAX)) as u16;
        let probe_area = Rect::new(0, 0, width.max(1), 7);
        let mut probe = Buffer::empty(probe_area);
        Paragraph::new(self.lines())
            .wrap(Wrap { trim: false })
            .scroll((probe_start, 0))
            .render(probe_area, &mut probe);

        (0..probe_area.height)
            .find_map(|y| {
                (0..probe_area.width).find_map(|x| {
                    let cell = &probe[(x, y)];
                    (cell.symbol() == self.caret()
                        && cell.style().add_modifier.contains(Modifier::BOLD))
                    .then_some(usize::from(probe_start) + usize::from(y))
                })
            })
            .unwrap_or(estimate)
    }

    fn estimated_cursor_row(&self, width: u16) -> usize {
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
                let prefix = if index == 0 { self.marker() } else { "  " };
                row += wrapped_line_count(&format!("{prefix}{line}"), wrap_width);
            }
        }

        let prefix = if completed.is_some() {
            "  "
        } else {
            self.marker()
        };
        let through_caret = format!("{prefix}{current}{caret}");
        row + wrapped_line_count(&through_caret, wrap_width).saturating_sub(1)
    }

    fn marker(&self) -> &'static str {
        if self.plain { "> " } else { "› " }
    }

    fn caret(&self) -> &'static str {
        if self.plain { "_" } else { "▏" }
    }
}

fn wrapped_line_count(text: &str, width: u16) -> usize {
    Paragraph::new(Line::raw(text))
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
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
                cell.symbol() == "▏" && cell.style().add_modifier.contains(Modifier::BOLD)
            })
        })
    }

    #[test]
    fn height_counts_wrapped_lines_and_caps_the_top_rule() {
        let prompt = (0..20)
            .map(|_| "wide 界 text")
            .collect::<Vec<_>>()
            .join("\n");
        let composer = Composer {
            prompt: &prompt,
            cursor: prompt.len(),
            plain: false,
            registered: false,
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
            registered: false,
        };
        // The top rule occupies row zero; the scrolled caret stays in the
        // bottom visible content row even though the glyphs wrap at width 5.
        assert_eq!(rendered_caret_row(&composer, 5, 3), Some(2));
    }

    #[test]
    fn caret_at_newline_and_after_trailing_newline_stays_visible() {
        let prompt = "界界界界\nnext\n";
        let before_newline = Composer {
            prompt,
            cursor: "界界界界".len(),
            plain: false,
            registered: false,
        };
        assert_eq!(rendered_caret_row(&before_newline, 5, 3), Some(2));

        let after_newline = Composer {
            cursor: prompt.len(),
            ..before_newline
        };
        assert_eq!(rendered_caret_row(&after_newline, 5, 3), Some(2));
    }

    #[test]
    fn cursor_mid_word_tracks_ratatui_word_wraps() {
        let prompt = "abcde";
        let composer = Composer {
            prompt,
            cursor: 1,
            plain: false,
            registered: false,
        };

        // The whole word moves below the prompt marker at width 5. The
        // one-row viewport must scroll to the caret inside that moved word.
        assert_eq!(rendered_caret_row(&composer, 5, 2), Some(1));
    }

    #[test]
    fn cursor_near_start_scrolls_to_start_of_long_draft() {
        let prompt = "start\nsecond\nthird\nfourth\nfifth";
        let composer = Composer {
            prompt,
            cursor: 0,
            plain: false,
            registered: false,
        };
        assert_eq!(rendered_caret_row(&composer, 18, 3), Some(1));
    }
}
