use std::collections::BTreeMap;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

use crate::app::App;
use crate::run_store::{RunRecord, RunStatus};
use crate::tui_view::sanitize_terminal;

const MAX_SESSIONS: usize = 500;
const MAX_FILTER_CHARS: usize = 160;
const PAGE_STEP: usize = 8;

pub(crate) struct SessionMenu {
    sessions: Vec<Session>,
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
    prompt: String,
}

pub(super) enum MenuAction {
    Stay,
    Close,
    Open(String),
}

impl SessionMenu {
    pub(super) fn load(app: &App, workspace: &Path, focused: Option<&str>) -> anyhow::Result<Self> {
        let mut grouped = BTreeMap::<String, RunRecord>::new();
        let mut focused_key = None;
        for run in app.runs.list()? {
            if run.project.as_path() != workspace || run.team_run_id.is_some() {
                continue;
            }
            let key = session_key(&run).to_owned();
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
            .map(|(key, run)| Session {
                key,
                latest_attempt_id: run.id,
                latest_number: run.number,
                latest_created_ms: run.created_ms,
                latest_updated_ms: run.updated_ms,
                status: run.status,
                prompt: run.prompt,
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

        Ok(Self {
            sessions,
            filter: String::new(),
            selected_session,
        })
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> MenuAction {
        match key.code {
            KeyCode::Esc => MenuAction::Close,
            KeyCode::Enter => self
                .selected_index()
                .and_then(|index| self.visible_sessions().get(index).copied())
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
                self.filter.pop();
                MenuAction::Stay
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.filter.clear();
                MenuAction::Stay
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && self.filter.chars().count() < MAX_FILTER_CHARS =>
            {
                self.filter.push(ch);
                MenuAction::Stay
            }
            _ => MenuAction::Stay,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        let remaining = MAX_FILTER_CHARS.saturating_sub(self.filter.chars().count());
        self.filter.extend(
            text.trim()
                .chars()
                .filter(|ch| !ch.is_control())
                .take(remaining),
        );
    }

    pub(crate) fn draw(&self, frame: &mut Frame<'_>, area: Rect, plain: bool) {
        if area.is_empty() {
            return;
        }

        let panel = Block::default()
            .title(" Saved sessions ")
            .borders(Borders::ALL)
            .border_style(foreground(Color::DarkGray, plain));
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        if inner.is_empty() {
            return;
        }

        if inner.height == 1 {
            frame.render_widget(
                Paragraph::new(self.empty_or_count_message())
                    .style(foreground(Color::Reset, plain)),
                inner,
            );
            return;
        }

        let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        let count = self.visible_sessions().len();
        let filter_text = if self.filter.is_empty() {
            format!("Filter sessions  ·  {count} shown")
        } else {
            format!(
                "Filter: {}  ·  {count} shown",
                sanitize_terminal(&self.filter)
            )
        };
        frame.render_widget(
            Paragraph::new(filter_text).style(foreground(Color::DarkGray, plain)),
            rows[0],
        );

        if count == 0 {
            let message = if self.sessions.is_empty() {
                "No saved sessions in this workspace yet."
            } else {
                "No sessions match this filter. Clear it with Backspace."
            };
            frame.render_widget(
                Paragraph::new(message).style(foreground(Color::DarkGray, plain)),
                rows[1],
            );
            return;
        }

        let visible = self.visible_sessions();
        let selected = self.selected_index().unwrap_or(0).min(visible.len() - 1);
        let compact = rows[1].width < 76;
        let items = visible
            .iter()
            .map(|index| self.session_item(&self.sessions[*index], compact, plain))
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_selected(Some(selected));
        let list = List::new(items)
            .highlight_symbol(if plain { "> " } else { "› " })
            .highlight_style(if plain {
                Style::default()
            } else {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            });
        frame.render_stateful_widget(list, rows[1], &mut state);
    }

    fn session_item(&self, session: &Session, compact: bool, plain: bool) -> ListItem<'static> {
        let attempt = session
            .latest_number
            .map(|number| format!("A{number}"))
            .unwrap_or_else(|| short_id(&session.latest_attempt_id));
        let status = status_label(session.status);
        let key = short_id(&session.key);
        let prompt = one_line(&session.prompt);

        if compact {
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(attempt, foreground(Color::Cyan, plain)),
                    Span::raw("  "),
                    Span::styled(status, foreground(status_color(session.status), plain)),
                    Span::styled(format!("  {key}"), foreground(Color::DarkGray, plain)),
                ]),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        if prompt.is_empty() {
                            "(empty prompt)".to_owned()
                        } else {
                            prompt
                        },
                        foreground(Color::Reset, plain),
                    ),
                ]),
            ])
        } else {
            let prompt = if prompt.is_empty() {
                "(empty prompt)".to_owned()
            } else {
                prompt
            };
            ListItem::new(Line::from(vec![
                Span::styled(attempt, foreground(Color::Cyan, plain)),
                Span::raw("  "),
                Span::styled(status, foreground(status_color(session.status), plain)),
                Span::styled(format!("  {key}  "), foreground(Color::DarkGray, plain)),
                Span::styled(prompt, foreground(Color::Reset, plain)),
            ]))
        }
    }

    fn empty_or_count_message(&self) -> String {
        let count = self.visible_sessions().len();
        if count == 0 {
            "No matching saved sessions".to_owned()
        } else {
            format!("{count} saved sessions  ·  type to filter")
        }
    }

    fn visible_sessions(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.sessions.len()).collect();
        }
        let needle = self.filter.to_lowercase();
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(index, session)| {
                let searchable = format!(
                    "{} {} {} {} {}",
                    session.key,
                    session.latest_attempt_id,
                    session
                        .latest_number
                        .map_or_else(String::new, |n| format!("A{n}")),
                    status_label(session.status),
                    session.prompt
                )
                .to_lowercase();
                searchable.contains(&needle).then_some(index)
            })
            .collect()
    }

    fn selected_index(&self) -> Option<usize> {
        let visible = self.visible_sessions();
        if visible.is_empty() {
            return None;
        }
        self.selected_session
            .as_ref()
            .and_then(|key| {
                visible
                    .iter()
                    .position(|index| self.sessions[*index].key == *key)
            })
            .or(Some(0))
    }

    fn move_selection(&mut self, delta: isize) {
        let visible = self.visible_sessions();
        if visible.is_empty() {
            return;
        }
        let current = self.selected_index().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, visible.len().saturating_sub(1) as isize) as usize;
        self.selected_session = Some(self.sessions[visible[next]].key.clone());
    }
}

fn session_key(run: &RunRecord) -> &str {
    run.session_id.as_deref().unwrap_or(&run.id)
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
        RunStatus::Completed => Color::Green,
        RunStatus::Failed | RunStatus::Stopped | RunStatus::Paused => Color::Yellow,
        RunStatus::Running | RunStatus::Interrupted => Color::Reset,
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
        assert_eq!(menu.sessions[0].prompt, "latest continuation prompt");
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
        assert!(
            matches!(press(&mut menu, KeyCode::Enter), MenuAction::Open(id) if id == latest.id)
        );
        assert!(matches!(press(&mut menu, KeyCode::Esc), MenuAction::Close));
    }
}
