//! Compact activity status treatment for the workspace header and footer.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::status_strip::compact_tokens;
use super::{MUTED, View, WARNING, accent, fit_label, foreground, oneline, strong};

// Three adjacent dots travel around the perimeter of one braille cell.
const SPINNER: [char; 8] = ['⠙', '⠸', '⢰', '⣠', '⣄', '⡆', '⠇', '⠋'];

pub(super) fn status_line(view: &View<'_>, width: u16) -> Line<'static> {
    let plain = view.plain;
    let mut status = oneline(view.status);
    let warning = ["fail", "error", "needs approval"]
        .iter()
        .any(|prefix| status.starts_with(prefix));
    let tone = if warning {
        WARNING
    } else if matches!(
        status.as_str(),
        "ready" | "completed" | "paused" | "interrupted"
    ) || status.starts_with("stopp")
    {
        // A settled state is information, not activity: no brand colour.
        MUTED
    } else {
        Color::Reset
    };
    if let Some(first) = status.get_mut(..1) {
        first.make_ascii_uppercase();
    }

    // A one-cell spinner remains useful in narrow slots; omit only the empty
    // width case, and shorten its trailing gap to fit the available room.
    let spinner = view.spinner.filter(|_| !plain && width > 0);
    let spinner_prefix = spinner.map(|index| {
        let glyph = SPINNER[index % SPINNER.len()];
        let gap = usize::from(width >= 2);
        format!("{glyph}{}", " ".repeat(gap))
    });
    let elapsed = view.elapsed_seconds.filter(|_| width >= 40);
    // Tokens generated so far ride beside the timer and are the first thing
    // dropped when the slot is narrow.
    let tokens = view
        .output_tokens
        .filter(|_| elapsed.is_some() && width >= 60)
        .map(|count| {
            let arrow = if plain { "" } else { "↓ " };
            format!(
                " {} {arrow}{} tokens",
                if plain { "-" } else { "·" },
                compact_tokens(count)
            )
        });
    let marker = if plain && warning {
        match width {
            0 => "",
            1 => "!",
            _ => "! ",
        }
    } else {
        ""
    };
    let fixed_width = spinner_prefix
        .as_ref()
        .map_or(0, |prefix| Span::raw(prefix).width())
        + marker.len()
        + elapsed.map_or(0, |seconds| 4 + seconds.to_string().len())
        + tokens.as_ref().map_or(0, |text| Span::raw(text).width());
    // "Running `cargo test`": the verb carries the emphasis and the command
    // follows as plain text, shortened first when the slot is narrow.
    let room = usize::from(width).saturating_sub(fixed_width);
    let mut detail = None;
    if let Some((verb, rest)) = status.split_once(" `")
        && let Some(command) = rest.strip_suffix('`')
    {
        let verb_width = Span::raw(verb).width();
        let command = fit_label(command, room.saturating_sub(verb_width + 2), plain);
        if room >= verb_width + 6 && !command.is_empty() {
            detail = Some(format!("  {command}"));
        }
        status = verb.to_owned();
    }
    status = fit_label(&status, room, plain);

    let mut line = Vec::new();
    if let (Some(index), Some(prefix)) = (spinner, spinner_prefix) {
        line.push(Span::styled(prefix, strong(accent(), plain)));
        // Warnings and approval requests keep their established warning tone;
        // active work alone gets the moving sheen.
        line.extend(status_spans(
            status,
            (!warning).then_some(index),
            tone,
            plain,
        ));
    } else {
        if !marker.is_empty() {
            line.push(Span::styled(marker, strong(tone, plain)));
        }
        line.push(Span::styled(status, strong(tone, plain)));
    }
    if let Some(detail) = detail {
        line.push(Span::styled(detail, foreground(Color::Reset, plain)));
    }
    if let Some(seconds) = elapsed {
        line.push(Span::styled(
            format!(" {} {seconds}s", if plain { "-" } else { "·" }),
            foreground(MUTED, plain),
        ));
    }
    if let Some(text) = tokens {
        line.push(Span::styled(text, foreground(MUTED, plain)));
    }
    Line::from(line)
}

fn status_spans(
    status: String,
    sweep: Option<usize>,
    tone: Color,
    plain: bool,
) -> Vec<Span<'static>> {
    let base = strong(tone, plain);
    let Some(sweep) = sweep.filter(|_| !plain) else {
        return vec![Span::styled(status, base)];
    };

    let graphemes: Vec<String> = Span::raw(status.as_str())
        .styled_graphemes(Style::default())
        .map(|grapheme| grapheme.symbol.to_owned())
        .collect();
    if graphemes.is_empty() {
        return Vec::new();
    }

    // Position the highlight in half-grapheme steps so adjacent letters share the crest.
    let center = sweep_center(sweep, graphemes.len() * 2 - 1);
    graphemes
        .into_iter()
        .enumerate()
        .map(|(index, grapheme)| {
            let distance = (index * 2).abs_diff(center);
            let style = match distance {
                0 => base.fg(accent()),
                1..=5 => base.fg(mix_accent(255 - 44 * distance as u16)),
                _ => base,
            };
            Span::styled(grapheme, style)
        })
        .collect()
}

fn sweep_center(phase: usize, grapheme_count: usize) -> usize {
    let last = grapheme_count.saturating_sub(1);
    if last == 0 {
        return 0;
    }
    let period = last * 2;
    let position = phase % period;
    if position <= last {
        position
    } else {
        period - position
    }
}

/// Mix a selected RGB accent toward a calm neutral for the soft edge of the
/// moving highlight. The center still uses the exact selected accent.
fn mix_accent(accent_weight: u16) -> Color {
    let Color::Rgb(red, green, blue) = accent() else {
        return accent();
    };
    let mix = |channel: u8| {
        let numerator = u16::from(channel) * accent_weight + 168 * (255 - accent_weight);
        (numerator / 255) as u8
    };
    Color::Rgb(mix(red), mix(green), mix(blue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::widgets::Paragraph;
    use std::path::Path;

    fn sample<'a>(plain: bool) -> View<'a> {
        View {
            metrics: None,
            context_window: None,
            sidebar: None,
            workspace: Path::new("/tmp/rydex"),
            registered: false,
            session: "session-1",
            attempt: None,
            model: "model",
            effort: "low",
            next_route: None,
            permission_mode: crate::permissions::Mode::Ask,
            status: "working",
            busy: true,
            observing: false,
            spinner: None,
            elapsed_seconds: None,
            output_tokens: None,
            prompt: "",
            cursor: 0,
            transcript: &[],
            approval: None,
            approval_choice: None,
            approval_scroll: 0,
            notice: None,
            configured_roles: &[],
            helpers: false,
            delegates: &[],
            plan: &[],
            commands: &[],
            command_selection: 0,
            command_palette_open: false,
            panel: None,
            scroll: None,
            plain,
            startup_frame: None,
            mode_flare: None,
            swarm: false,
            swarm_cap: None,
        }
    }

    fn rendered_cells(line: Line<'static>, width: u16) -> Vec<(String, Color, Modifier)> {
        let backend = TestBackend::new(width, 1);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new(line), frame.area()))
            .expect("render status");
        let buffer = terminal.backend().buffer();
        (0..width)
            .map(|x| {
                let cell = &buffer[(x, 0)];
                (cell.symbol().to_owned(), cell.fg, cell.modifier)
            })
            .collect()
    }

    #[test]
    fn every_spinner_tick_moves_one_terminal_cell_glyph_including_wraparound() {
        for (current, next) in SPINNER.iter().zip(SPINNER.iter().cycle().skip(1)) {
            assert_ne!(current, next);
            assert_eq!(Span::raw(current.to_string()).width(), 1);
        }
    }

    #[test]
    fn orbital_frames_and_status_sheen_use_the_selected_accent() {
        let previous = crate::theme::Theme::current();
        crate::theme::Theme::Pink.select();
        let mut view = sample(false);
        view.spinner = Some(0);

        let first = rendered_cells(status_line(&view, 24), 24);
        view.spinner = Some(2);
        let second = rendered_cells(status_line(&view, 24), 24);
        assert_eq!(first[0].0, "⠙");
        assert_eq!(second[0].0, "⢰");
        assert_eq!(first[0].1, accent());
        assert_eq!(first[2].1, accent(), "the sweep starts on the first letter");
        assert_ne!(first[2..9], second[2..9], "the highlight should travel");

        crate::theme::Theme::Glacier.select();
        view.spinner = Some(0);
        let glacier = rendered_cells(status_line(&view, 24), 24);
        assert_eq!(glacier[0].1, accent());
        assert_eq!(glacier[2].1, accent());
        previous.select();
    }

    #[test]
    fn warning_status_keeps_warning_color_without_a_text_sweep() {
        let mut view = sample(false);
        view.status = "needs approval";
        view.spinner = Some(0);
        let cells = rendered_cells(status_line(&view, 24), 24);
        assert_eq!(
            cells[0].1,
            accent(),
            "the activity glyph follows the accent"
        );
        assert_eq!(cells[3].1, WARNING, "approval text keeps its warning tone");
        assert_eq!(cells[4].1, WARNING);
    }

    #[test]
    fn plain_and_reduced_motion_statuses_are_static_and_uncolored() {
        let mut view = sample(true);
        view.spinner = Some(4);
        let plain = status_line(&view, 24);
        let plain_text = plain
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(plain_text, "Working");
        assert!(plain.spans.iter().all(|span| span.style.fg.is_none()));
        assert!(
            rendered_cells(plain, 24)
                .iter()
                .all(|cell| cell.1 == Color::Reset)
        );

        view.plain = false;
        view.spinner = None;
        let reduced = status_line(&view, 24);
        let reduced_text = reduced
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(reduced_text, "Working");
        assert_eq!(reduced.spans.len(), 1, "no spinner or animated spans");
        assert_eq!(reduced.spans[0].style.fg, Some(Color::Reset));
    }

    #[test]
    fn status_line_stays_within_narrow_slots_and_keeps_elapsed_time() {
        let mut view = sample(false);
        view.status = "needs approval while waiting for the next response";
        view.spinner = Some(3);
        view.elapsed_seconds = Some(123);
        for plain in [false, true] {
            view.plain = plain;
            for width in 0..=48 {
                let line = status_line(&view, width);
                assert!(
                    line.width() <= usize::from(width),
                    "width {width}: {line:?}"
                );
            }
        }

        view.plain = false;
        let line = status_line(&view, 48);
        let text = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.ends_with(" · 123s"));
    }

    #[test]
    fn running_reply_shows_generated_tokens_beside_the_timer() {
        let mut view = sample(false);
        view.spinner = Some(1);
        view.elapsed_seconds = Some(17);
        view.output_tokens = Some(1234);
        let text = |line: Line<'static>| {
            line.spans
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        assert!(text(status_line(&view, 80)).ends_with(" · 17s · ↓ 1.2k tokens"));
        // Narrow slots keep the timer and drop the token count first.
        assert!(text(status_line(&view, 48)).ends_with(" · 17s"));
        for width in 0..=80 {
            assert!(status_line(&view, width).width() <= usize::from(width));
        }
        view.plain = true;
        assert!(text(status_line(&view, 80)).ends_with(" - 17s - 1.2k tokens"));
    }

    #[test]
    fn a_running_command_emphasizes_the_verb_and_drops_the_backticks() {
        let mut view = sample(false);
        view.status = "running `cargo test --workspace`";
        view.spinner = Some(0);
        let line = status_line(&view, 80);
        let text = line
            .spans
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>();
        assert!(text.contains("Running  cargo test --workspace"), "{text}");
        assert!(!text.contains('`'), "{text}");
        let command = line.spans.last().expect("command span");
        assert!(
            !command
                .style
                .add_modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        for width in 0..=80 {
            assert!(status_line(&view, width).width() <= usize::from(width));
        }
    }
}
