use std::collections::BTreeMap;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};

use crate::app::App;
use crate::run_store::{RunRecord, RunStatus};
use crate::tui_view::{MUTED, WARNING, panel_block, sanitize_terminal, selected_style};

const MAX_SESSIONS: usize = 500;
const MAX_FILTER_CHARS: usize = 160;
const PAGE_STEP: usize = 8;

pub(crate) struct SessionMenu {
    sessions: Vec<Session>,
    matches: Vec<usize>,
    filter: String,
    /// Stable session key, kept even when a filter temporarily hides it.
    selected_session: Option<String>,
}

#[derive(Clone, Debug)]
struct Session {
    key: String,
    latest_attempt_id: String,
    latest_number: Option<u64>,
    latest_created_ms: u64,
    latest_updated_ms: u64,
    status: RunStatus,
    title: String,
    searchable: String,
}

pub(super) enum MenuAction {
    Stay,
    Close,
    Open(String),
}

impl SessionMenu {
    pub(super) fn load(app: &App, workspace: &Path, focused: Option<&str>) -> anyhow::Result<Self> {
        let mut grouped = BTreeMap::<String, RunRecord>::new();
        let mut opening_titles = BTreeMap::new();
        let mut focused_key = None;
        for run in app.runs.list()? {
            if run.project.as_path() != workspace || run.team_run_id.is_some() {
                continue;
            }
            let key = session_key(&run).to_owned();
            if key == run.id {
                let title = prompt_title(&run.prompt);
                if !title.is_empty() {
                    opening_titles.insert(key.clone(), title);
                }
            }
            if focused.is_some_and(|focused| focused == run.id.as_str() || focused == key.as_str())
            {
                focused_key = Some(key.clone());
            }
            match grouped.entry(key) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(run);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    if newer_attempt(&run, entry.get()) {
                        entry.insert(run);
                    }
                }
            }
        }

        let mut sessions = grouped
            .into_iter()
            .map(|(key, run)| {
                let title = opening_titles
                    .remove(&key)
                    .unwrap_or_else(|| prompt_title(&run.prompt));
                let searchable = format!(
                    "{title} {} {} {} {} {}",
                    key,
                    run.id,
                    run.number
                        .map_or_else(String::new, |number| format!("A{number}")),
                    status_label(run.status),
                    run.prompt
                )
                .to_lowercase();
                Session {
                    key,
                    latest_attempt_id: run.id,
                    latest_number: run.number,
                    latest_created_ms: run.created_ms,
                    latest_updated_ms: run.updated_ms,
                    status: run.status,
                    title,
                    searchable,
                }
            })
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| {
            compare_newest(left, right)
                .then_with(|| right.latest_updated_ms.cmp(&left.latest_updated_ms))
                .then_with(|| right.latest_attempt_id.cmp(&left.latest_attempt_id))
        });
        sessions.truncate(MAX_SESSIONS);

        let selected_session = focused_key
            .filter(|key| sessions.iter().any(|session| &session.key == key))
            .or_else(|| {
                focused.and_then(|focused| {
                    sessions
                        .iter()
                        .find(|session| session.latest_attempt_id == focused)
                        .map(|session| session.key.clone())
                })
            });

        let matches = (0..sessions.len()).collect();
        Ok(Self {
            sessions,
            matches,
            filter: String::new(),
            selected_session,
        })
    }

    /// A menu over fixed rows, newest first, for rendering snapshot scenes.
    #[cfg(test)]
    pub(crate) fn fixture(rows: &[(&str, RunStatus, u64)], filter: &str) -> Self {
        let sessions = rows
            .iter()
            .enumerate()
            .map(|(index, (title, status, number))| Session {
                key: format!("session-{index}"),
                latest_attempt_id: format!("attempt-{index}"),
                latest_number: Some(*number),
                latest_created_ms: 0,
                latest_updated_ms: 0,
                status: *status,
                title: (*title).to_owned(),
                searchable: title.to_lowercase(),
            })
            .collect::<Vec<_>>();
        let mut menu = Self {
            selected_session: sessions.get(1).map(|session| session.key.clone()),
            sessions,
            matches: Vec::new(),
            filter: filter.to_owned(),
        };
        menu.rebuild_matches();
        menu
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> MenuAction {
        match key.code {
            KeyCode::Esc => MenuAction::Close,
            KeyCode::Enter => self
                .selected_index()
                .and_then(|index| self.matches.get(index).copied())
                .map(|index| MenuAction::Open(self.sessions[index].latest_attempt_id.clone()))
                .unwrap_or(MenuAction::Stay),
            KeyCode::Up => {
                self.move_selection(-1);
                MenuAction::Stay
            }
            KeyCode::Down => {
                self.move_selection(1);
                MenuAction::Stay
            }
            KeyCode::PageUp => {
                self.move_selection(-(PAGE_STEP as isize));
                MenuAction::Stay
            }
            KeyCode::PageDown => {
                self.move_selection(PAGE_STEP as isize);
                MenuAction::Stay
            }
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.rebuild_matches();
                }
                MenuAction::Stay
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_matches();
                }
                MenuAction::Stay
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && self.filter.chars().count() < MAX_FILTER_CHARS =>
            {
                self.filter.push(ch);
                self.rebuild_matches();
                MenuAction::Stay
            }
            _ => MenuAction::Stay,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        let remaining = MAX_FILTER_CHARS.saturating_sub(self.filter.chars().count());
        let before = self.filter.len();
        self.filter.extend(
            text.trim()
                .chars()
                .filter(|ch| !ch.is_control())
                .take(remaining),
        );
        if self.filter.len() != before {
            self.rebuild_matches();
        }
    }

    /// Return the overlay content height, including this panel's title and frame.
    /// The target depends on the workspace's total session count, not the active
    /// filter, so typing never makes the overlay jump.
    pub(crate) fn preferred_height(&self, area: Rect, plain: bool) -> u16 {
        if area.height == 0 {
            return 0;
        }
        let framed = uses_frame(area, plain);
        let result_width = area.width.saturating_sub(if framed { 4 } else { 0 });
        let compact = result_width < 76;
        let visible_rows = self.sessions.len().max(1) as u16 * if compact { 2 } else { 1 };
        let unframed = 2 + visible_rows; // title, filter, and results
        let framed_height = 3 + visible_rows; // filter, results, and top/bottom borders
        if framed {
            framed_height.min(area.height)
        } else {
            unframed.min(area.height)
        }
    }

    pub(crate) fn draw(&self, frame: &mut Frame<'_>, area: Rect, plain: bool) {
        if area.is_empty() {
            return;
        }

        let panel = panel_block("Saved sessions", plain, area);
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        if inner.is_empty() {
            return;
        }

        let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        let filter_area = rows[0];
        let results_area = rows[1];
        let count = self.matches.len();
        frame.render_widget(
            Paragraph::new(self.filter_line(plain)).style(foreground(MUTED, plain)),
            filter_area,
        );

        if count == 0 {
            let message = if self.sessions.is_empty() {
                "No saved sessions yet. Start a conversation.".to_owned()
            } else {
                format!(
                    "No match for {:?}. Backspace edits; Ctrl+U clears.",
                    sanitize_terminal(&self.filter)
                )
            };
            frame.render_widget(
                Paragraph::new(message)
                    .style(foreground(MUTED, plain))
                    .wrap(Wrap { trim: true }),
                results_area,
            );
            return;
        }

        if results_area.is_empty() {
            return;
        }
        let selected = self.selected_index().unwrap_or(0).min(count - 1);
        let compact = results_area.width < 76;
        let row_height = if compact { 2 } else { 1 };
        let capacity = usize::from((results_area.height / row_height).max(1));
        let start = selected.saturating_sub(capacity - 1);
        let end = (start + capacity).min(count);
        let items = self.matches[start..end]
            .iter()
            .map(|index| {
                self.session_item(&self.sessions[*index], compact, plain, results_area.width)
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_selected(Some(selected - start));
        let list = List::new(items)
            .highlight_symbol(if plain { "> " } else { "› " })
            .highlight_style(selected_style(plain));
        frame.render_stateful_widget(list, results_area, &mut state);
    }

    fn filter_line(&self, plain: bool) -> String {
        let separator = if plain { " | " } else { " · " };
        if self.filter.is_empty() {
            format!(
                "Search prompts or IDs{separator}{}",
                count_label(self.sessions.len(), "session", "sessions")
            )
        } else {
            format!(
                "Filter: {}{separator}{}{separator}Backspace edits, Ctrl+U clears",
                sanitize_terminal(&self.filter),
                count_label(self.matches.len(), "match", "matches")
            )
        }
    }

    fn session_item(
        &self,
        session: &Session,
        compact: bool,
        plain: bool,
        width: u16,
    ) -> ListItem<'static> {
        let attempt = session
            .latest_number
            .map(|number| format!("A{number}"))
            .unwrap_or_else(|| short_id(&session.latest_attempt_id));
        let status = status_label(session.status);
        let title = if session.title.is_empty() {
            "(empty prompt)"
        } else {
            &session.title
        };

        if compact {
            ListItem::new(vec![
                Line::from(Span::styled(
                    crate::tui_view::fit_label(title, usize::from(width).saturating_sub(2), plain),
                    foreground(Color::Reset, plain),
                )),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(status, foreground(status_color(session.status), plain)),
                    Span::raw(if plain { " | " } else { " · " }),
                    Span::styled(attempt, foreground(MUTED, plain)),
                ]),
            ])
        } else {
            // A fixed-width status column keeps the ids and states scannable.
            let lead = if plain { " | " } else { "  " };
            let status_cell = format!("{status:<11} ");
            let attempt = format!("{attempt:>4}");
            let metadata_width = Span::raw(lead).width()
                + Span::raw(status_cell.as_str()).width()
                + Span::raw(attempt.as_str()).width();
            let body_width = usize::from(width).saturating_sub(2);
            let title_width = body_width.saturating_sub(metadata_width);
            let title = crate::tui_view::fit_label(title, title_width, plain);
            let gap = body_width.saturating_sub(Span::raw(title.as_str()).width() + metadata_width);
            ListItem::new(Line::from(vec![
                Span::styled(title, foreground(Color::Reset, plain)),
                Span::raw(" ".repeat(gap)),
                Span::raw(lead),
                Span::styled(status_cell, foreground(status_color(session.status), plain)),
                Span::styled(attempt, foreground(MUTED, plain)),
            ]))
        }
    }

    fn selected_index(&self) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        self.selected_session
            .as_ref()
            .and_then(|key| {
                self.matches
                    .iter()
                    .position(|index| self.sessions[*index].key == *key)
            })
            .or(Some(0))
    }

    fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        let current = self.selected_index().unwrap_or(0) as isize;
        let next =
            (current + delta).clamp(0, self.matches.len().saturating_sub(1) as isize) as usize;
        self.selected_session = Some(self.sessions[self.matches[next]].key.clone());
    }

    fn rebuild_matches(&mut self) {
        let needle = self.filter.to_lowercase();
        self.matches = if needle.is_empty() {
            (0..self.sessions.len()).collect()
        } else {
            self.sessions
                .iter()
                .enumerate()
                .filter_map(|(index, session)| {
                    session.searchable.contains(&needle).then_some(index)
                })
                .collect()
        };
    }
}

fn session_key(run: &RunRecord) -> &str {
    run.session_id.as_deref().unwrap_or(&run.id)
}

fn uses_frame(area: Rect, plain: bool) -> bool {
    !plain && area.width >= 30 && area.height >= 6
}

fn prompt_title(prompt: &str) -> String {
    sanitize_terminal(prompt)
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(one_line)
        .unwrap_or_default()
}

fn count_label(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn newer_attempt(candidate: &RunRecord, current: &RunRecord) -> bool {
    match (candidate.number, current.number) {
        (Some(candidate), Some(current)) if candidate != current => candidate > current,
        _ => {
            (candidate.created_ms, candidate.updated_ms, &candidate.id)
                > (current.created_ms, current.updated_ms, &current.id)
        }
    }
}

fn compare_newest(left: &Session, right: &Session) -> std::cmp::Ordering {
    match (left.latest_number, right.latest_number) {
        (Some(left), Some(right)) if left != right => right.cmp(&left),
        _ => right.latest_created_ms.cmp(&left.latest_created_ms),
    }
}

fn status_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Stopped => "stopped",
        RunStatus::Paused => "paused",
    }
}

fn status_color(status: RunStatus) -> Color {
    match status {
        RunStatus::Completed | RunStatus::Stopped | RunStatus::Paused | RunStatus::Interrupted => {
            MUTED
        }
        RunStatus::Failed => WARNING,
        RunStatus::Running => Color::Reset,
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(18).collect()
}

fn one_line(text: &str) -> String {
    sanitize_terminal(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn foreground(color: Color, plain: bool) -> Style {
    if plain {
        Style::default()
    } else {
        Style::default().fg(color)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_store::Outcome;
    use ratatui::buffer::Buffer;
    use ratatui::widgets::StatefulWidget;
    use std::path::PathBuf;

    fn app() -> (tempfile::TempDir, App, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let workspace = root.path().join("workspace");
        let other_workspace = root.path().join("other-workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&other_workspace).unwrap();
        let app = App::open(Some(state)).unwrap();
        (root, app, workspace, other_workspace)
    }

    fn add_attempt(
        app: &App,
        project: &Path,
        prompt: &str,
        resumed_from: Option<&str>,
        worker: bool,
    ) -> RunRecord {
        let mut pending = RunRecord::pending(project, prompt, "test-model", "local", "low");
        pending.resumed_from = resumed_from.map(str::to_owned);
        if worker {
            pending.role = Some("worker".to_owned());
            pending.team_run_id = Some("team-session".to_owned());
        } else {
            pending.role = Some("assistant".to_owned());
        }
        let (mut run, owner) = app.runs.start(pending).unwrap();
        run.status = RunStatus::Completed;
        run.outcome = Some(Outcome::Completed);
        app.runs.save(&run).unwrap();
        drop(owner);
        run
    }

    fn press(menu: &mut SessionMenu, code: KeyCode) -> MenuAction {
        menu.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render_item(item: ListItem<'static>, width: u16) -> String {
        let area = Rect::new(0, 0, width, item.height() as u16);
        let mut buffer = Buffer::empty(area);
        let mut state = ListState::default().with_selected(Some(0));
        StatefulWidget::render(
            List::new(vec![item]).highlight_symbol("> "),
            area,
            &mut buffer,
            &mut state,
        );
        (0..area.height)
            .map(|y| {
                (0..area.width).fold(String::new(), |mut line, x| {
                    line.push_str(buffer[(x, y)].symbol());
                    line
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn groups_attempts_and_scopes_sessions_to_top_level_workspace_rows() {
        let (_root, app, workspace, other_workspace) = app();
        let first = add_attempt(&app, &workspace, "first prompt", None, false);
        let other_session = add_attempt(&app, &workspace, "second session", None, false);
        let latest = add_attempt(
            &app,
            &workspace,
            "latest continuation prompt",
            Some(&first.id),
            false,
        );
        add_attempt(&app, &workspace, "worker prompt", None, true);
        add_attempt(&app, &other_workspace, "other project prompt", None, false);

        let menu = SessionMenu::load(&app, &workspace, Some(&first.id)).unwrap();

        assert_eq!(menu.sessions.len(), 2);
        assert_eq!(menu.sessions[0].key, session_key(&latest));
        assert_eq!(menu.sessions[0].latest_attempt_id, latest.id);
        assert_eq!(menu.sessions[0].title, "first prompt");
        assert!(menu.sessions[0].searchable.contains("first prompt"));
        assert!(
            menu.sessions[0]
                .searchable
                .contains("latest continuation prompt")
        );
        assert_eq!(menu.sessions[1].latest_attempt_id, other_session.id);
        assert_eq!(menu.selected_session.as_deref(), Some(session_key(&latest)));
    }

    #[test]
    fn navigation_filter_and_enter_return_the_latest_saved_attempt() {
        let (_root, app, workspace, _other_workspace) = app();
        let first = add_attempt(&app, &workspace, "needle first", None, false);
        let middle = add_attempt(&app, &workspace, "middle prompt", None, false);
        let latest = add_attempt(&app, &workspace, "needle latest", Some(&first.id), false);
        let mut menu = SessionMenu::load(&app, &workspace, Some(&first.id)).unwrap();

        assert!(matches!(press(&mut menu, KeyCode::Down), MenuAction::Stay));
        assert_eq!(menu.selected_session.as_deref(), Some(session_key(&middle)));
        assert!(matches!(
            press(&mut menu, KeyCode::PageDown),
            MenuAction::Stay
        ));
        assert_eq!(menu.selected_session.as_deref(), Some(session_key(&middle)));
        for ch in "needle latest".chars() {
            assert!(matches!(
                press(&mut menu, KeyCode::Char(ch)),
                MenuAction::Stay
            ));
        }
        assert!(matches!(
            press(&mut menu, KeyCode::Backspace),
            MenuAction::Stay
        ));
        assert_eq!(menu.matches.len(), 1);
        assert!(menu.filter_line(false).contains("1 match"));
        assert!(
            matches!(press(&mut menu, KeyCode::Enter), MenuAction::Open(id) if id == latest.id)
        );
        assert!(matches!(
            menu.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            MenuAction::Stay
        ));
        assert!(menu.filter.is_empty());
        assert_eq!(menu.matches.len(), 2);
        assert!(menu.filter_line(false).contains("2 sessions"));
        assert!(matches!(press(&mut menu, KeyCode::Esc), MenuAction::Close));
    }

    #[test]
    fn prompt_title_precedes_metadata_at_narrow_and_wide_widths() {
        let (_root, app, workspace, _other_workspace) = app();
        let run = add_attempt(
            &app,
            &workspace,
            "High signal session title\nMore prompt detail",
            None,
            false,
        );
        let other = add_attempt(&app, &workspace, "Short title", None, false);
        let menu = SessionMenu::load(&app, &workspace, None).unwrap();
        let session = menu
            .sessions
            .iter()
            .find(|session| session.latest_attempt_id == run.id)
            .unwrap();
        let other_session = menu
            .sessions
            .iter()
            .find(|session| session.latest_attempt_id == other.id)
            .unwrap();

        assert_eq!(session.title, "High signal session title");
        for width in [40, 76, 80] {
            let outer = Rect::new(0, 0, width, 12);
            let inner = panel_block("Saved sessions", false, outer).inner(outer);
            let compact = inner.width < 76;
            let item = menu.session_item(session, compact, false, inner.width);
            let rendered = render_item(item.clone(), inner.width);

            assert_eq!(item.height(), if compact { 2 } else { 1 });
            assert!(
                rendered.find("High signal session title").unwrap()
                    < rendered.find("completed").unwrap(),
                "prompt title should appear before status at width {width}: {rendered}"
            );
            assert!(rendered.contains("A1"));

            if width == 80 {
                let other_item = menu.session_item(other_session, compact, false, inner.width);
                let other_rendered = render_item(other_item, inner.width);
                assert_eq!(
                    rendered.lines().next().unwrap().find("completed"),
                    other_rendered.lines().next().unwrap().find("completed"),
                    "wide metadata should align on the right at width {width}"
                );
            }
        }
    }

    #[test]
    fn title_clipping_keeps_graphemes_whole_and_fits_the_row() {
        let clipped =
            crate::tui_view::fit_label("Open 👩‍💻 workspace and a long session summary", 14, false);

        assert!(clipped.ends_with('…'));
        assert!(clipped.contains("👩‍💻"));
        assert!(Span::raw(clipped.as_str()).width() <= 14);
    }

    #[test]
    fn preferred_height_is_stable_while_filtering_and_capped_to_viewport() {
        let (_root, app, workspace, _other_workspace) = app();
        add_attempt(&app, &workspace, "find this session", None, false);
        for index in 0..12 {
            add_attempt(&app, &workspace, &format!("Session {index}"), None, false);
        }
        let mut menu = SessionMenu::load(&app, &workspace, None).unwrap();
        let viewport = Rect::new(0, 0, 100, 20);
        let preferred = menu.preferred_height(viewport, false);
        assert_eq!(preferred, 16); // Filter, 13 results, and both borders.

        for ch in "find".chars() {
            menu.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            assert_eq!(menu.preferred_height(viewport, false), preferred);
        }
        assert_eq!(menu.preferred_height(Rect::new(0, 0, 100, 3), false), 3);
    }
}
