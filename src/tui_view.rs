//! Render the terminal workspace from an immutable view of the session.

mod composer;
mod transcript;

use std::path::Path;

use crate::tui::session_menu::SessionMenu;
use composer::Composer;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph, Wrap};

pub struct Entry<'a> {
    pub label: &'a str,
    pub text: &'a str,
}

pub struct TeamView<'a> {
    pub roles: &'a [Entry<'a>],
    pub selected: usize,
    pub details: &'a str,
    pub scroll: u16,
    pub delegated: bool,
}

pub enum PanelView<'a> {
    Team(TeamView<'a>),
    Sessions(&'a SessionMenu),
    Info {
        title: &'a str,
        text: &'a str,
        scroll: u16,
    },
}

pub enum ScrollLimit {
    Hidden,
    Transcript(u16),
    Details(u16),
}

pub struct View<'a> {
    pub workspace: &'a Path,
    pub registered: bool,
    pub session: &'a str,
    pub attempt: Option<u64>,
    pub model: &'a str,
    pub effort: &'a str,
    pub status: &'a str,
    pub busy: bool,
    pub observing: bool,
    pub spinner: Option<usize>,
    pub elapsed_seconds: Option<u64>,
    pub prompt: &'a str,
    pub cursor: usize,
    pub transcript: &'a [Entry<'a>],
    pub roster: &'a [Entry<'a>],
    pub commands: &'a [Entry<'a>],
    pub command_selection: usize,
    pub panel: Option<PanelView<'a>>,
    /// Wrapped transcript lines to scroll back from the bottom.
    pub scroll: u16,
    pub plain: bool,
}

/// Strip terminal control characters from text while preserving line breaks.
pub fn sanitize_terminal(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => clean.push('\n'),
            '\t' => clean.push_str("    "),
            ch if ch.is_control() => {}
            ch => clean.push(ch),
        }
    }
    clean
}

const TEXT: Color = Color::Reset;
const MUTED: Color = Color::DarkGray;
const BORDER: Color = Color::DarkGray;
const MINT: Color = Color::Green;
const GOLD: Color = Color::Yellow;
const SPINNER: [char; 8] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧'];

pub fn draw(frame: &mut Frame<'_>, view: &View<'_>) -> ScrollLimit {
    let area = frame.area();
    if area.width < 2 || area.height < 2 {
        return ScrollLimit::Hidden;
    }
    let area = area.inner(Margin {
        horizontal: if area.width >= 48 { 2 } else { 0 },
        vertical: 0,
    });
    let notice = view
        .roster
        .iter()
        .find(|item| item.label == "Approval")
        .or_else(|| view.roster.iter().find(|item| item.label == "Request"));
    let notice_height = u16::from(notice.is_some());

    if let Some(panel) = &view.panel {
        let rows = Layout::vertical([
            Constraint::Length(if area.height >= 8 { 2 } else { 1 }),
            Constraint::Min(1),
            Constraint::Length(notice_height),
            Constraint::Length(1),
        ])
        .split(area);
        draw_header(frame, view, rows[0]);
        let limit = match panel {
            PanelView::Team(team) => {
                ScrollLimit::Details(draw_team(frame, view.plain, team, rows[1]))
            }
            PanelView::Sessions(menu) => {
                menu.draw(frame, rows[1], view.plain);
                ScrollLimit::Hidden
            }
            PanelView::Info {
                title,
                text,
                scroll,
            } => ScrollLimit::Details(draw_info(frame, view.plain, title, text, *scroll, rows[1])),
        };
        if let Some(item) = notice {
            draw_notice(frame, view.plain, item, rows[2]);
        }
        draw_footer(frame, view, rows[3], notice.map(|item| item.label));
        return limit;
    }

    let composer = Composer {
        prompt: view.prompt,
        cursor: view.cursor,
        plain: view.plain,
        registered: view.registered,
    };
    if area.height < 5 {
        draw_header(frame, view, Rect { height: 1, ..area });
        if let Some(item) = notice {
            draw_notice(
                frame,
                view.plain,
                item,
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
            draw_footer(frame, view, tail(area, 1), Some(item.label));
        } else {
            composer.draw(frame, tail(area, 1));
        }
        return ScrollLimit::Hidden;
    }
    let header = if area.height >= 10 { 2 } else { 1 };
    let available = area.height.saturating_sub(header + notice_height + 2);
    let composer_height = composer.height(area.width).min(available.max(1));
    let palette = available
        .saturating_sub(composer_height)
        .min((view.commands.len().min(6) + usize::from(!view.commands.is_empty())) as u16);
    let rows = Layout::vertical([
        Constraint::Length(header),
        Constraint::Min(1),
        Constraint::Length(notice_height),
        Constraint::Length(palette),
        Constraint::Length(composer_height),
        Constraint::Length(1),
    ])
    .split(area);

    draw_header(frame, view, rows[0]);
    let limit = draw_conversation(frame, view, rows[1]);
    if let Some(item) = notice {
        draw_notice(frame, view.plain, item, rows[2]);
    }
    draw_commands(frame, view, rows[3]);
    composer.draw(frame, rows[4]);
    draw_footer(frame, view, rows[5], notice.map(|item| item.label));
    ScrollLimit::Transcript(limit)
}

fn draw_info(
    frame: &mut Frame<'_>,
    plain: bool,
    title: &str,
    text: &str,
    scroll: u16,
    area: Rect,
) -> u16 {
    if area.is_empty() {
        return 0;
    }
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
    frame.render_widget(
        Paragraph::new(Line::styled(title.to_owned(), strong(MINT, plain))),
        rows[0],
    );
    let text = Paragraph::new(sanitize_terminal(text)).wrap(Wrap { trim: false });
    let limit = paragraph_limit(&text, rows[1]);
    frame.render_widget(text.scroll((scroll.min(limit), 0)), rows[1]);
    limit
}

fn paragraph_limit(text: &Paragraph<'_>, area: Rect) -> u16 {
    text.line_count(area.width.max(1))
        .saturating_sub(usize::from(area.height))
        .min(usize::from(u16::MAX)) as u16
}

fn draw_notice(frame: &mut Frame<'_>, plain: bool, item: &Entry<'_>, area: Rect) {
    let line = Line::from(vec![
        Span::styled(format!(" {}  ", item.label), strong(GOLD, plain)),
        Span::styled(oneline(item.text), foreground(TEXT, plain)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn tail(area: Rect, height: u16) -> Rect {
    Rect::new(
        area.x,
        area.bottom().saturating_sub(height),
        area.width,
        height,
    )
}

fn oneline(text: &str) -> String {
    sanitize_terminal(text).replace('\n', " ")
}

fn draw_header(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    let plain = view.plain;
    let title = "Toolrest";
    let status = oneline(view.status);
    let mut caption = view.spinner.filter(|_| !plain).map_or_else(
        || status.clone(),
        |frame| format!("{} {status}", SPINNER[frame % SPINNER.len()]),
    );
    if let Some(seconds) = view.elapsed_seconds.filter(|_| area.width >= 56) {
        caption.push_str(&format!(" · {seconds}s"));
    }
    let status_width =
        (Line::from(caption.as_str()).width() + 2).min(usize::from(area.width / 2)) as u16;
    let top = Rect { height: 1, ..area };
    let left = Rect {
        width: area.width.saturating_sub(status_width),
        ..top
    };
    let right = Rect::new(left.right(), area.y, status_width, 1);
    let mut heading = vec![Span::styled(title, strong(MINT, plain))];
    let project = view
        .workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let has_session = !view.transcript.is_empty() || view.attempt.is_some();
    if area.width >= 64 && has_session {
        heading.push(Span::styled("  /  ", foreground(MUTED, plain)));
        heading.push(Span::styled(oneline(project), strong(TEXT, plain)));
    }
    frame.render_widget(Paragraph::new(Line::from(heading)), left);
    let tone = match status.as_str() {
        s if s.starts_with("fail")
            || s.starts_with("error")
            || s.starts_with("stopp")
            || s == "paused" =>
        {
            GOLD
        }
        "needs approval" => GOLD,
        "ready" | "completed" => MINT,
        _ => TEXT,
    };
    frame.render_widget(
        Paragraph::new(Line::styled(caption, strong(tone, plain))).right_aligned(),
        right,
    );
    if area.height < 2 {
        return;
    }
    let mut context = Vec::new();
    if area.width < 64 && has_session {
        context.push(Span::styled(oneline(project), strong(TEXT, plain)));
    }
    if let Some(attempt) = view.attempt {
        append_context(&mut context, format!("A{attempt}"), plain);
    }
    if !view.session.is_empty() && area.width >= 96 {
        append_context(&mut context, oneline(view.session), plain);
    }
    let model = oneline(view.model);
    let effort = oneline(view.effort);
    if area.width < 64 {
        append_context(&mut context, effort, plain);
        append_context(&mut context, model, plain);
    } else {
        append_context(&mut context, model, plain);
        append_context(&mut context, effort, plain);
    }
    let row = Rect::new(area.x, area.y + 1, area.width, 1);
    frame.render_widget(Paragraph::new(Line::from(context)), row);
}

fn draw_team(frame: &mut Frame<'_>, plain: bool, team: &TeamView<'_>, area: Rect) -> u16 {
    if area.height < 2 {
        frame.render_widget(Paragraph::new("Team"), area);
        return 0;
    }
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(area);
    let heading = Line::from(vec![
        Span::styled("Team", strong(MINT, plain)),
        Span::styled(
            if team.delegated {
                "  ·  Delegation enabled"
            } else {
                "  ·  Single assistant"
            },
            foreground(MUTED, plain),
        ),
    ]);
    frame.render_widget(Paragraph::new(heading), rows[0]);
    let wide = area.width >= 74;
    let panes = if wide {
        Layout::horizontal([Constraint::Length(29), Constraint::Min(1)]).split(rows[1])
    } else {
        let roster_height = (team.roles.len().min(4) as u16).min(rows[1].height.saturating_sub(1));
        Layout::vertical([Constraint::Length(roster_height), Constraint::Min(1)]).split(rows[1])
    };
    if panes[0].height > 0 {
        let visible = usize::from(panes[0].height);
        let start = team.selected.saturating_sub(visible.saturating_sub(1));
        let roles = team
            .roles
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(index, role)| {
                let active = index == team.selected;
                let marker = if active {
                    if plain { "> " } else { "› " }
                } else {
                    "  "
                };
                Line::from(vec![
                    Span::styled(
                        format!("{marker}{}", oneline(role.label)),
                        strong(if active { MINT } else { TEXT }, plain),
                    ),
                    Span::styled(
                        format!("  {}", oneline(role.text)),
                        foreground(MUTED, plain),
                    ),
                ])
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(roles), panes[0]);
    }
    let details = Block::new().padding(Padding::horizontal(u16::from(wide)));
    let details = if wide && !plain {
        details
            .borders(Borders::LEFT)
            .border_style(foreground(BORDER, plain))
    } else {
        details
    };
    let room = details.inner(panes[1]);
    let text = Paragraph::new(sanitize_terminal(team.details)).wrap(Wrap { trim: true });
    let limit = paragraph_limit(&text, room);
    frame.render_widget(
        text.scroll((team.scroll.min(limit), 0)).block(details),
        panes[1],
    );
    limit
}

fn append_context(context: &mut Vec<Span<'static>>, text: String, plain: bool) {
    if !text.is_empty() {
        if !context.is_empty() {
            context.push(Span::styled("  ·  ", foreground(MUTED, plain)));
        }
        context.push(Span::styled(text, foreground(MUTED, plain)));
    }
}

fn draw_conversation(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) -> u16 {
    let plain = view.plain;
    let details = view
        .roster
        .iter()
        .any(|item| !matches!(item.label, "Assistant" | "Approval" | "Request"));
    let columns = if area.width >= 92 && details && !view.transcript.is_empty() {
        Layout::horizontal([Constraint::Min(54), Constraint::Length(29)]).split(area)
    } else {
        Layout::horizontal([Constraint::Min(0)]).split(area)
    };
    let main = columns[0].inner(Margin {
        horizontal: u16::from(columns[0].width >= 42),
        vertical: 0,
    });
    let limit = if view.transcript.is_empty() {
        let path = oneline(&view.workspace.display().to_string());
        let intro = vec![
            Line::default(),
            Line::styled("Workspace", strong(TEXT, plain)),
            Line::styled(path, foreground(MUTED, plain)),
            Line::default(),
            Line::styled(
                if view.registered {
                    "Project session"
                } else {
                    "Quick session in this folder"
                },
                strong(TEXT, plain),
            ),
            Line::from(vec![
                Span::styled("/sessions", strong(MINT, plain)),
                Span::styled(" recent work     ", foreground(MUTED, plain)),
                Span::styled("/team", strong(MINT, plain)),
                Span::styled(" team roles     ", foreground(MUTED, plain)),
                Span::styled("/help", strong(MINT, plain)),
                Span::styled(" commands", foreground(MUTED, plain)),
            ]),
        ];
        frame.render_widget(Paragraph::new(intro).wrap(Wrap { trim: true }), main);
        0
    } else {
        let transcript =
            Paragraph::new(transcript::lines(view.transcript, plain)).wrap(Wrap { trim: false });
        let limit = paragraph_limit(&transcript, main);
        let scroll = limit.saturating_sub(view.scroll);
        frame.render_widget(transcript.scroll((scroll, 0)), main);
        limit
    };

    if columns.len() > 1 {
        let block = Block::new().padding(Padding::horizontal(2));
        let block = if plain {
            block
        } else {
            block
                .borders(Borders::LEFT)
                .border_style(foreground(BORDER, plain))
        };
        let mut lines = vec![
            Line::styled("Session details", strong(MINT, plain)),
            Line::default(),
        ];
        for item in view
            .roster
            .iter()
            .filter(|item| !matches!(item.label, "Assistant" | "Approval" | "Request"))
        {
            if item.text.is_empty() {
                lines.push(Line::styled(oneline(item.label), strong(TEXT, plain)));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(oneline(item.label), strong(TEXT, plain)),
                    Span::styled(
                        format!("  {}", oneline(item.text)),
                        foreground(MUTED, plain),
                    ),
                ]));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
            columns[1],
        );
    }
    limit
}

fn draw_commands(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    if area.is_empty() || view.commands.is_empty() {
        return;
    }
    let plain = view.plain;
    let title_rows = usize::from(area.height >= 3);
    let count = usize::from(area.height) - title_rows;
    let selected = view.command_selection.min(view.commands.len() - 1);
    let start = selected.saturating_sub(count - 1);
    let visible = &view.commands[start..view.commands.len().min(start + count)];
    let name_width = visible
        .iter()
        .map(|item| item.label.len())
        .max()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if title_rows != 0 {
        lines.push(Line::styled("Commands", strong(TEXT, plain)));
    }
    lines.extend(visible.iter().enumerate().map(|(offset, item)| {
        let active = start + offset == selected;
        let marker = if active { "› " } else { "  " };
        Line::from(vec![
            Span::styled(
                format!("{marker}{:name_width$}  ", oneline(item.label)),
                strong(if active { MINT } else { TEXT }, plain),
            ),
            Span::styled(oneline(item.text), foreground(MUTED, plain)),
        ])
    }));
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_footer(frame: &mut Frame<'_>, view: &View<'_>, area: Rect, notice: Option<&str>) {
    if area.is_empty() {
        return;
    }
    let hints: &[(&str, &str)] = if notice == Some("Approval") {
        &[
            ("Ctrl+Y", "allow once"),
            ("Ctrl+N", "deny"),
            ("Esc", "stop"),
        ]
    } else if let Some(panel) = &view.panel {
        match panel {
            PanelView::Team(_) => &[("Esc", "back"), ("↑/↓", "roles"), ("PgUp/Dn", "details")],
            PanelView::Sessions(_) => &[("↑/↓", "select"), ("Enter", "open"), ("Esc", "back")],
            PanelView::Info { .. } => &[("Esc", "back"), ("↑/↓", "scroll"), ("PgUp/Dn", "page")],
        }
    } else if notice == Some("Request") && view.commands.is_empty() {
        &[("/decide", "answer request"), ("/decisions", "details")]
    } else if !view.commands.is_empty() {
        &[("↑/↓", "browse"), ("Tab", "complete"), ("Esc", "close")]
    } else if view.busy {
        &[
            ("Esc", "stop"),
            ("Ctrl+T", "team"),
            ("Ctrl+L", "activity"),
            ("F1", "keys"),
        ]
    } else if view.observing {
        &[
            ("/stop", "stop session"),
            ("Ctrl+O", "sessions"),
            ("PgUp/Dn", "scroll"),
            ("F1", "keys"),
        ]
    } else {
        &[
            ("Enter", "send"),
            ("/", "commands"),
            ("Ctrl+O", "sessions"),
            ("Ctrl+T", "team"),
            ("F1", "keys"),
        ]
    };
    let mut spans = Vec::new();
    let mut width = 0;
    for (key, description) in hints {
        let required =
            Line::from(*key).width() + description.len() + 1 + if width == 0 { 0 } else { 5 };
        if width + required > usize::from(area.width) {
            break;
        }
        if width != 0 {
            spans.push(Span::styled("  ·  ", foreground(MUTED, view.plain)));
        }
        spans.push(Span::styled(*key, strong(MINT, view.plain)));
        spans.push(Span::styled(
            format!(" {description}"),
            foreground(MUTED, view.plain),
        ));
        width += required;
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn foreground(color: Color, plain: bool) -> Style {
    if plain {
        Style::new()
    } else {
        Style::new().fg(color)
    }
}

fn strong(color: Color, plain: bool) -> Style {
    foreground(color, plain).add_modifier(Modifier::BOLD)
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
            workspace: Path::new("/projects/rust-agent-harness"),
            registered: false,
            session: "session-7",
            attempt: Some(7),
            model: "qwen4",
            effort: "low",
            status: "running",
            busy: false,
            observing: false,
            spinner: None,
            elapsed_seconds: None,
            prompt: "fix the failing test",
            cursor: "fix the failing test".len(),
            commands: &[],
            command_selection: 0,
            panel: None,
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
        terminal
            .draw(|frame| {
                draw(frame, view);
            })
            .expect("draw");
        buffer_text(terminal.backend())
    }

    #[test]
    fn wide_screen_shows_branding_roster_and_footer() {
        let view = sample(false);
        let text = render(100, 24, &view);
        assert!(text.contains("Toolrest"));
        assert!(text.contains("session-7"));
        assert!(text.contains("A7"));
        assert!(text.contains("Session details"));
        assert!(text.contains("Enter"));
        assert!(text.contains("Ctrl+O sessions"));
        assert!(text.contains("fix the failing test"));
    }

    #[test]
    fn narrow_screen_drops_roster_and_survives() {
        let view = sample(false);
        let text = render(50, 12, &view);
        assert!(text.contains("Toolrest"));
        assert!(!text.contains("Session details"));
    }

    #[test]
    fn plain_mode_renders_without_panic() {
        let view = sample(true);
        let text = render(80, 20, &view);
        assert!(text.contains("Toolrest"));
    }

    #[test]
    fn untrusted_text_cannot_emit_terminal_controls() {
        assert_eq!(
            sanitize_terminal("one\x1b[2J\x07\t two\r\nthree\0"),
            "one[2J     two\nthree"
        );
        let mut view = sample(false);
        let entries = [Entry {
            label: "user\x1b[?1049h",
            text: "answer\x1b[2J\r\nnext\x07",
        }];
        view.transcript = &entries;
        let text = render(100, 12, &view);
        assert!(!text.contains('\x1b'));
        assert!(text.contains("answer[2J"));
        assert!(text.contains("next"));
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

    #[test]
    fn approval_and_shortcuts_stay_visible_without_the_sidebar() {
        let mut view = sample(false);
        let approval = [Entry {
            label: "Approval",
            text: "Write notes.txt",
        }];
        view.roster = &approval;
        let text = render(42, 9, &view);
        assert!(text.contains("Write notes.txt"));
        assert!(text.contains("Ctrl+Y allow once"));
        assert!(text.contains("Ctrl+N deny"));
    }

    #[test]
    fn team_panel_keeps_selected_role_visible_on_a_narrow_terminal() {
        let mut view = sample(false);
        let roles = [
            Entry {
                label: "Lead",
                text: "working",
            },
            Entry {
                label: "Builder",
                text: "configured",
            },
            Entry {
                label: "Reviewer",
                text: "completed",
            },
        ];
        view.panel = Some(PanelView::Team(TeamView {
            roles: &roles,
            selected: 2,
            details: "Status  completed\nAccess  Read-only",
            scroll: 0,
            delegated: true,
        }));
        let text = render(44, 12, &view);
        assert!(text.contains("› Reviewer"));
        assert!(text.contains("Access  Read-only"));
        assert!(text.contains("Esc back"));
        assert!(!text.contains("fix the failing test"));
    }

    #[test]
    fn activity_spinner_has_distinct_frames_and_respects_plain_mode() {
        let mut view = sample(false);
        view.spinner = Some(0);
        assert!(render(80, 20, &view).contains("⠋ running"));
        view.spinner = Some(1);
        assert!(render(80, 20, &view).contains("⠙ running"));
        view.plain = true;
        assert!(!render(80, 20, &view).contains('⠙'));
    }

    #[test]
    fn slash_suggestions_and_long_drafts_keep_the_composer_visible() {
        let mut view = sample(false);
        let commands = [Entry {
            label: "/sessions",
            text: "Open recent work",
        }];
        view.prompt = "/sess";
        view.cursor = view.prompt.len();
        view.commands = &commands;
        let text = render(44, 10, &view);
        assert!(text.contains("/sessions"));
        assert!(text.contains("Tab complete"));
        assert!(text.contains("/sess▏"));

        view.commands = &[];
        let draft = (0..10)
            .map(|i| format!("draft-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.prompt = &draft;
        view.cursor = draft.len();
        assert!(render(44, 10, &view).contains("draft-9▏"));
        view.cursor = 0;
        assert!(render(44, 10, &view).contains("▏draft-0"));
    }
}
