use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event as Input, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::agent::{Event, Options, PlanStep};
use crate::app::App;
use crate::decisions::{Card, Reply};
use crate::run_store::{Control, RunRecord, RunStatus};
use crate::tui_view::{Entry, PanelView, ScrollLimit, TeamView, View, draw, sanitize_terminal};

pub(crate) mod session_menu;
use session_menu::{MenuAction, SessionMenu};

struct CommandSpec {
    command: &'static str,
    usage: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        command: "/help",
        usage: "/help",
        description: "Open keyboard help (F1)",
        aliases: &[],
    },
    CommandSpec {
        command: "/sessions",
        usage: "/sessions",
        description: "Browse recent sessions in this workspace (Ctrl+O)",
        aliases: &[],
    },
    CommandSpec {
        command: "/activity",
        usage: "/activity",
        description: "Inspect recent tool and decision activity (Ctrl+L)",
        aliases: &[],
    },
    CommandSpec {
        command: "/session",
        usage: "/session <session-id|A<n>>",
        description: "Focus a session or attempt without continuing it",
        aliases: &[],
    },
    CommandSpec {
        command: "/resume",
        usage: "/resume [session-id]",
        description: "Continue the selected or latest ended session",
        aliases: &["/open"],
    },
    CommandSpec {
        command: "/stop",
        usage: "/stop [session-id]",
        description: "Stop an active session",
        aliases: &[],
    },
    CommandSpec {
        command: "/pause",
        usage: "/pause [session-id]",
        description: "Pause an active session",
        aliases: &[],
    },
    CommandSpec {
        command: "/decisions",
        usage: "/decisions [session-id]",
        description: "Show unresolved requests",
        aliases: &["/requests"],
    },
    CommandSpec {
        command: "/decide",
        usage: "/decide <session-id> <reply> [text]",
        description: "Answer, approve, decline, or hold a saved request",
        aliases: &[],
    },
    CommandSpec {
        command: "/new",
        usage: "/new",
        description: "Start a fresh conversation",
        aliases: &[],
    },
    CommandSpec {
        command: "/model",
        usage: "/model [id]",
        description: "Show or select the model",
        aliases: &[],
    },
    CommandSpec {
        command: "/team",
        usage: "/team [role]",
        description: "Browse team roles and activity (Ctrl+T)",
        aliases: &[],
    },
    CommandSpec {
        command: "/role",
        usage: "/role <name>",
        description: "Inspect a configured role",
        aliases: &["/agent"],
    },
    CommandSpec {
        command: "/plan",
        usage: "/plan",
        description: "Show the current plan",
        aliases: &[],
    },
    CommandSpec {
        command: "/worktrees",
        usage: "/worktrees [diff <name>]",
        description: "List worktrees or inspect a managed diff",
        aliases: &[],
    },
    CommandSpec {
        command: "/approvals",
        usage: "/approvals [session-id]",
        description: "Show tool approvals and saved requests",
        aliases: &[],
    },
    CommandSpec {
        command: "/logs",
        usage: "/logs [session-id]",
        description: "Show recent safe activity summaries",
        aliases: &[],
    },
    CommandSpec {
        command: "/usage",
        usage: "/usage [session-id]",
        description: "Show estimated cost for the latest attempt",
        aliases: &[],
    },
    CommandSpec {
        command: "/inbox",
        usage: "/inbox [session-id]",
        description: "Read role messages from a team session",
        aliases: &[],
    },
    CommandSpec {
        command: "/mcp",
        usage: "/mcp",
        description: "Inspect configured MCP servers",
        aliases: &[],
    },
    CommandSpec {
        command: "/skills",
        usage: "/skills",
        description: "Inspect configured skills",
        aliases: &[],
    },
    CommandSpec {
        command: "/mode",
        usage: "/mode",
        description: "Show the active permission mode",
        aliases: &[],
    },
    CommandSpec {
        command: "/effort",
        usage: "/effort",
        description: "Show the active model effort",
        aliases: &[],
    },
    CommandSpec {
        command: "/settings",
        usage: "/settings",
        description: "Show app settings",
        aliases: &[],
    },
    CommandSpec {
        command: "/save-project",
        usage: "/save-project [name]",
        description: "Save a completed quick chat as a project",
        aliases: &["/save"],
    },
    CommandSpec {
        command: "/quit",
        usage: "/quit",
        description: "Exit the TUI",
        aliases: &["/exit"],
    },
];

fn command_help() -> String {
    COMMANDS
        .iter()
        .map(|command| format!("{:<36} {}", command.usage, command.description))
        .collect::<Vec<_>>()
        .join("\n")
}

fn command_token(input: &str, cursor: usize) -> Option<(&str, usize)> {
    if input.contains('\n')
        || !input.starts_with('/')
        || cursor == 0
        || cursor > input.len()
        || !input.is_char_boundary(cursor)
    {
        return None;
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    (cursor == end).then(|| (&input[..end], end))
}

fn matching_commands(token: &str) -> Vec<&'static CommandSpec> {
    let token = token.to_ascii_lowercase();
    let mut matches = COMMANDS
        .iter()
        .filter(|command| {
            command.command.starts_with(&token)
                || command
                    .aliases
                    .iter()
                    .any(|alias| alias.starts_with(&token))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|command| {
        if command.command == token {
            0
        } else if command.aliases.iter().any(|alias| *alias == token) {
            1
        } else {
            2
        }
    });
    matches
}

fn command_entries(input: &str, cursor: usize) -> Vec<Entry<'static>> {
    let Some((token, _)) = command_token(input, cursor) else {
        return Vec::new();
    };
    matching_commands(token)
        .into_iter()
        .map(|command| Entry {
            label: command.command,
            text: command.description,
        })
        .collect()
}

fn complete_command(
    input: &mut String,
    cursor: &mut usize,
    selection: usize,
) -> Option<&'static str> {
    let (token, end) = command_token(input, *cursor)?;
    if *cursor != end {
        return None;
    }
    let token = token.to_owned();
    let tail_is_empty = end == input.len();
    let matches = matching_commands(&token);
    let selected = *matches.get(selection).or_else(|| matches.first())?;
    let exact_canonical = token.eq_ignore_ascii_case(selected.command);
    let exact_alias = selected
        .aliases
        .iter()
        .any(|alias| token.eq_ignore_ascii_case(alias));
    if token != selected.command {
        input.replace_range(..end, selected.command);
        *cursor = selected.command.len();
    }
    if tail_is_empty && (exact_canonical || exact_alias) {
        input.insert(*cursor, ' ');
        *cursor += 1;
    }
    Some(selected.command)
}

fn approval_reply(code: KeyCode, modifiers: KeyModifiers) -> Option<bool> {
    if !modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match code {
        KeyCode::Char('y' | 'Y') => Some(true),
        KeyCode::Char('n' | 'N') => Some(false),
        _ => None,
    }
}

enum Update {
    Part(Event),
    Done(Box<Result<RunRecord>>),
}

struct TeamMenu {
    roles: Vec<crate::team::Role>,
    reports: Vec<RunRecord>,
    lead: String,
    selected: usize,
    scroll: u16,
    delegated: bool,
}

#[derive(Clone, Copy)]
enum InfoPane {
    Keys,
    Plan,
    Activity,
}

enum Panel {
    Team(TeamMenu),
    Sessions(SessionMenu),
    Info { page: InfoPane, scroll: u16 },
}

impl Panel {
    fn scroll(scroll: &mut u16, down: bool) {
        *scroll = if down {
            scroll.saturating_add(4)
        } else {
            scroll.saturating_sub(4)
        };
    }
}

impl TeamMenu {
    fn open(app: &App, options: &Options, attempt: Option<&str>) -> Result<Self> {
        let lead = options
            .team
            .as_ref()
            .map(|plan| plan.lead_slug.as_str())
            .or(options.role_slug.as_deref())
            .unwrap_or("assistant");
        let mut roles = if let Some(plan) = &options.team {
            plan.roster.clone()
        } else {
            project_roles(app, options)?
        };
        if let Some(index) = roles.iter().position(|role| role.slug == lead) {
            let lead_role = roles.remove(index);
            roles.insert(0, lead_role);
        } else {
            let mut role = crate::team::Role::new(lead, "Assistant");
            role.read_only = !options.can_write();
            roles.insert(0, role);
        }
        let mut menu = Self {
            roles,
            reports: Vec::new(),
            lead: lead.to_owned(),
            selected: 0,
            scroll: 0,
            delegated: options
                .team
                .as_ref()
                .is_some_and(|plan| !plan.roles.is_empty()),
        };
        menu.refresh(app, attempt)?;
        Ok(menu)
    }

    fn refresh(&mut self, app: &App, attempt: Option<&str>) -> Result<()> {
        self.reports = if let Some(attempt) = attempt.filter(|_| self.roles.len() > 1) {
            app.runs
                .list()?
                .into_iter()
                .filter(|record| record.team_run_id.as_deref() == Some(attempt))
                .collect()
        } else {
            Vec::new()
        };
        Ok(())
    }

    fn report(&self, slug: &str) -> Option<&RunRecord> {
        self.reports
            .iter()
            .filter(|record| record.role.as_deref() == Some(slug))
            .max_by_key(|record| (record.status == RunStatus::Running, record.updated_ms))
    }

    fn select(&mut self, down: bool) {
        self.selected = if down {
            (self.selected + 1) % self.roles.len()
        } else {
            (self.selected + self.roles.len() - 1) % self.roles.len()
        };
        self.scroll = 0;
    }

    fn entries<'a>(&'a self, lead_status: &'a str) -> Vec<Entry<'a>> {
        self.roles
            .iter()
            .map(|role| Entry {
                label: &role.name,
                text: if role.slug == self.lead {
                    lead_status
                } else {
                    self.report(&role.slug)
                        .map_or("configured", |run| crate::cli::label(run.status))
                },
            })
            .collect()
    }

    fn details(&self, options: &Options, lead_status: &str) -> String {
        let role = &self.roles[self.selected];
        let report = self.report(&role.slug);
        let lead = role.slug == self.lead;
        let connection = if lead {
            options.connection_id.as_deref()
        } else {
            role.connection
                .as_deref()
                .or(options.connection_id.as_deref())
        };
        let (model, effort) = if let Some(report) = report {
            (report.model.as_str(), report.effort.as_str())
        } else if lead {
            (options.model.as_str(), options.effort.as_str())
        } else {
            let (model, effort) = if role.connection.is_some() {
                ("Connection default", "Connection default")
            } else {
                (options.model.as_str(), options.effort.as_str())
            };
            (
                role.model.as_deref().unwrap_or(model),
                role.effort.as_deref().unwrap_or(effort),
            )
        };
        let status = if lead {
            lead_status
        } else {
            report.map_or("configured", |record| crate::cli::label(record.status))
        };
        let mut details = format!(
            "{}\n\nStatus  {status}\nModel   {model}\nEffort  {effort}\nAccess  {}",
            if lead { "Session lead" } else { "Worker role" },
            if role.read_only {
                "Read-only"
            } else {
                "Edits subject to session permissions"
            }
        );
        if let Some(connection) = report
            .and_then(|run| run.connection_id.as_deref())
            .or(connection)
        {
            details.push_str(&format!("\nConnection  {connection}"));
        }
        if let Some(manager) = &role.reports_to {
            details.push_str(&format!("\nReports to  {manager}"));
        }
        if let Some(attempt) = report.and_then(|run| run.number) {
            details.push_str(&format!("\nAttempt  A{attempt}"));
        }
        if !role.instructions.trim().is_empty() {
            details.push_str("\n\nInstructions\n");
            details.push_str(role.instructions.trim());
        }
        details
    }
}

struct Display {
    rows: Vec<(String, String)>,
    plan: Vec<PlanStep>,
    composer: String,
    cursor: usize,
    status: String,
    attempt_started_ms: Option<u64>,
    active_run_id: Option<String>,
    active_session_id: Option<String>,
    active_run_number: Option<u64>,
    observing_run: bool,
    scroll_back: usize,
    current_answer: Option<usize>,
    prompt_history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    pending_approval: Option<String>,
    pending_decision: Option<(String, Card)>,
    history_unavailable: bool,
    command_selection: usize,
    panel: Option<Panel>,
    drafts: BTreeMap<Option<String>, (String, usize)>,
    launcher_scope: Option<std::path::PathBuf>,
}

fn byte_offset_at_column(text: &str, start: usize, end: usize, column: usize) -> usize {
    let mut offset = start;
    for (index, ch) in text[start..end].char_indices().take(column) {
        offset = start + index + ch.len_utf8();
    }
    offset
}

fn clean_paste(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|character| matches!(character, '\n' | '\t') || !character.is_control())
        .collect()
}

impl Display {
    fn new(previous: Option<&RunRecord>) -> Self {
        let mut display = Self {
            rows: Vec::new(),
            plan: Vec::new(),
            composer: String::new(),
            cursor: 0,
            status: previous
                .map_or("ready", |run| crate::cli::label(run.status))
                .into(),
            attempt_started_ms: previous
                .filter(|run| run.status == RunStatus::Running)
                .map(|run| run.created_ms),
            active_run_id: previous.map(|run| run.id.clone()),
            active_session_id: previous.map(session_key).map(str::to_owned),
            active_run_number: previous.and_then(|run| run.number),
            observing_run: previous.is_some_and(|run| run.status == RunStatus::Running),
            scroll_back: 0,
            current_answer: None,
            prompt_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            pending_approval: None,
            pending_decision: None,
            history_unavailable: false,
            command_selection: 0,
            panel: None,
            drafts: BTreeMap::new(),
            launcher_scope: None,
        };
        if let Some(run) = previous {
            display.push("you", run.prompt.clone());
            if let Some(answer) = &run.answer {
                display.push("assistant", answer.clone());
            }
            if let Some(error) = &run.error {
                display.push("error", error.clone());
            }
            if let Some(card) = &run.decision {
                display.pending_decision = Some((run.id.clone(), card.clone()));
                display.push(
                    "request",
                    format!("{} request: {}", card.kind.label(), decision_request(card)),
                );
            }
        }
        display
    }

    fn move_command_selection(&mut self, down: bool) -> bool {
        let Some((token, _)) = command_token(&self.composer, self.cursor) else {
            return false;
        };
        let count = matching_commands(token).len();
        if count == 0 {
            return false;
        }
        self.command_selection = if down {
            (self.command_selection + 1) % count
        } else {
            (self.command_selection + count - 1) % count
        };
        true
    }

    fn complete_selected_command(&mut self) {
        complete_command(&mut self.composer, &mut self.cursor, self.command_selection);
        self.command_selection = 0;
    }

    fn has_partial_command(&self) -> bool {
        command_token(&self.composer, self.cursor).is_some_and(|(token, end)| {
            end == self.cursor
                && matching_commands(token).first().is_some_and(|command| {
                    self.command_selection != 0
                        || (command.command != token && !command.aliases.contains(&token))
                })
        })
    }

    fn open_team(&mut self, app: &App, options: &Options) {
        match TeamMenu::open(app, options, self.active_run_id.as_deref()) {
            Ok(menu) => self.panel = Some(Panel::Team(menu)),
            Err(error) => self.push("team", format!("{error:#}")),
        }
    }

    fn open_sessions(&mut self, app: &App, options: &Options) {
        match SessionMenu::load(app, &options.workspace, self.active_session_id.as_deref()) {
            Ok(menu) => self.panel = Some(Panel::Sessions(menu)),
            Err(error) => self.push("sessions", format!("{error:#}")),
        }
    }

    fn team_menu(&self) -> Option<&TeamMenu> {
        match &self.panel {
            Some(Panel::Team(menu)) => Some(menu),
            _ => None,
        }
    }

    fn handle_panel_key(
        &mut self,
        key: KeyEvent,
        app: &App,
        options: &mut Options,
        history: &mut Vec<Value>,
    ) {
        let action = match &mut self.panel {
            Some(Panel::Sessions(menu)) => menu.key(key),
            Some(Panel::Team(menu)) => {
                match key.code {
                    KeyCode::Up => menu.select(false),
                    KeyCode::Down => menu.select(true),
                    KeyCode::PageUp => Panel::scroll(&mut menu.scroll, false),
                    KeyCode::PageDown => Panel::scroll(&mut menu.scroll, true),
                    _ => {}
                }
                MenuAction::Stay
            }
            Some(Panel::Info { scroll, .. }) => {
                match key.code {
                    KeyCode::Up => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down => *scroll = scroll.saturating_add(1),
                    KeyCode::PageUp => Panel::scroll(scroll, false),
                    KeyCode::PageDown => Panel::scroll(scroll, true),
                    KeyCode::Home => *scroll = 0,
                    _ => {}
                }
                MenuAction::Stay
            }
            None => MenuAction::Stay,
        };
        match action {
            MenuAction::Stay => {}
            MenuAction::Close => self.panel = None,
            MenuAction::Open(id) => {
                let result = app
                    .pick_run(Some(&id), Some(&options.workspace))
                    .and_then(|run| focus_record(app, options, history, self, run));
                if let Err(error) = result {
                    self.panel = None;
                    self.push("sessions", format!("{error:#}"));
                }
            }
        }
    }

    fn show_info(&mut self, page: InfoPane) {
        self.panel = Some(Panel::Info { page, scroll: 0 });
    }

    fn info(&self, page: InfoPane) -> (&'static str, String) {
        match page {
            InfoPane::Keys => (
                "Keyboard and commands",
                format!(
                    "Ctrl+O  Browse sessions\nCtrl+T  Inspect team\nCtrl+L  Show recent activity\nF1  Show keys\nAlt+Enter or Ctrl+J  Insert a line break\nPgUp / PgDn  Scroll transcript\nCtrl+End  Jump to the latest message\nCtrl+Y / Ctrl+N  Answer a live approval\n\n{}",
                    command_help(),
                ),
            ),
            InfoPane::Plan => (
                "Plan",
                if self.plan.is_empty() {
                    "Plan steps appear here when the assistant provides them.".into()
                } else {
                    self.plan
                        .iter()
                        .map(|step| format!("{:<10} {}", step.status.label(), step.task))
                        .collect::<Vec<_>>()
                        .join("\n")
                },
            ),
            InfoPane::Activity => {
                let mut lines = self
                    .rows
                    .iter()
                    .rev()
                    .filter(|(label, _)| {
                        matches!(
                            label.as_str(),
                            "tool" | "approval" | "decision" | "activity snapshot"
                        )
                    })
                    .take(14)
                    .map(|(label, text)| format!("{label}  {text}"))
                    .collect::<Vec<_>>();
                lines.reverse();
                if lines.is_empty() {
                    lines.push(
                        "Tool calls and decisions appear here as the session progresses.".into(),
                    );
                }
                (
                    "Recent activity",
                    format!("{}\n\n{}", self.status, lines.join("\n")),
                )
            }
        }
    }

    fn switch_to(&mut self, mut next: Self) {
        next.launcher_scope.clone_from(&self.launcher_scope);
        next.drafts = std::mem::take(&mut self.drafts);
        if !self.composer.is_empty() {
            next.drafts.insert(
                self.active_session_id.clone(),
                (std::mem::take(&mut self.composer), self.cursor),
            );
        }
        if let Some((draft, cursor)) = next.drafts.remove(&next.active_session_id) {
            next.cursor = cursor;
            next.composer = draft;
        }
        *self = next;
    }

    fn restore_transcript(&mut self, app: &App, current: &RunRecord) {
        let mut attempts = vec![current.clone()];
        let mut seen = std::collections::HashSet::from([current.id.clone()]);
        while attempts.len() < 200 {
            let Some(parent) = attempts.last().and_then(|run| run.resumed_from.as_ref()) else {
                break;
            };
            if !seen.insert(parent.clone()) {
                break;
            }
            let Some(run) = app.runs.load(parent).ok().filter(|run| {
                run.project == current.project && run.team_run_id == current.team_run_id
            }) else {
                break;
            };
            attempts.push(run);
        }
        self.rows
            .retain(|(label, _)| !matches!(label.as_str(), "you" | "assistant"));
        self.prompt_history.clear();
        let mut rows = Vec::new();
        for run in attempts.into_iter().rev() {
            self.remember_prompt(&run.prompt);
            rows.push(("you".to_owned(), run.prompt));
            if let Some(answer) = run.answer {
                rows.push(("assistant".to_owned(), answer));
            }
        }
        self.rows.splice(..0, rows);
    }

    fn push(&mut self, label: &str, text: impl Into<String>) {
        self.rows.push((label.to_owned(), text.into()));
    }

    fn replace(&mut self, label: &str, text: impl Into<String>) {
        if let Some((_, current)) = self.rows.iter_mut().find(|(name, _)| name == label) {
            *current = text.into();
        } else {
            self.push(label, text);
        }
    }

    fn insert(&mut self, text: &str) {
        self.composer.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn previous(&self) -> usize {
        self.composer[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.composer[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn remember_prompt(&mut self, prompt: &str) {
        if prompt.trim().is_empty() {
            return;
        }
        if self.prompt_history.last().is_none_or(|last| last != prompt) {
            self.prompt_history.push(prompt.to_owned());
            if self.prompt_history.len() > 100 {
                self.prompt_history.remove(0);
            }
        }
        self.history_index = None;
        self.history_draft.clear();
    }

    fn seed_prompt_history(&mut self, messages: &[Value]) {
        self.prompt_history.clear();
        for message in messages {
            if message["role"] == "user"
                && let Some(prompt) = message["content"].as_str()
            {
                self.remember_prompt(prompt);
            }
        }
        self.history_index = None;
        self.history_draft.clear();
    }

    fn history_up(&mut self) {
        if self.composer[..self.cursor].contains('\n') || self.prompt_history.is_empty() {
            return;
        }
        let next = self.history_index.unwrap_or(self.prompt_history.len());
        if next == 0 {
            return;
        }
        if self.history_index.is_none() {
            self.history_draft.clone_from(&self.composer);
        }
        let index = next - 1;
        self.history_index = Some(index);
        self.composer.clone_from(&self.prompt_history[index]);
        self.cursor = self.composer.len();
    }

    fn history_down(&mut self) {
        if self.composer[self.cursor..].contains('\n') {
            return;
        }
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.prompt_history.len() {
            let next = index + 1;
            self.history_index = Some(next);
            self.composer.clone_from(&self.prompt_history[next]);
        } else {
            self.history_index = None;
            self.composer.clone_from(&self.history_draft);
            self.history_draft.clear();
        }
        self.cursor = self.composer.len();
    }

    fn line_start(&self) -> usize {
        self.composer[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.composer[self.cursor..]
            .find('\n')
            .map_or(self.composer.len(), |index| self.cursor + index)
    }

    fn kill_to_line_start(&mut self) {
        let start = self.line_start();
        self.composer.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn kill_to_line_end(&mut self) {
        let end = self.line_end();
        self.composer.replace_range(self.cursor..end, "");
    }

    fn kill_previous_word(&mut self) {
        let start = self.line_start();
        let prefix = &self.composer[start..self.cursor];
        let mut boundary = self.cursor;
        for (index, ch) in prefix.char_indices().rev() {
            if !ch.is_whitespace() {
                boundary = start + index;
                break;
            }
            boundary = start + index;
        }
        while boundary > start {
            let Some((index, ch)) = self.composer[start..boundary].char_indices().next_back()
            else {
                break;
            };
            if ch.is_whitespace() {
                boundary = start + index;
            } else {
                break;
            }
        }
        self.composer.replace_range(boundary..self.cursor, "");
        self.cursor = boundary;
    }

    fn move_word_left(&mut self) {
        let mut boundary = self.cursor;
        while boundary > 0 {
            let Some((index, ch)) = self.composer[..boundary].char_indices().next_back() else {
                break;
            };
            if !ch.is_whitespace() {
                break;
            }
            boundary = index;
        }
        while boundary > 0 {
            let Some((index, ch)) = self.composer[..boundary].char_indices().next_back() else {
                break;
            };
            if ch.is_whitespace() {
                break;
            }
            boundary = index;
        }
        self.cursor = boundary;
    }

    fn move_word_right(&mut self) {
        let mut boundary = self.cursor;
        while boundary < self.composer.len() {
            let ch = self.composer[boundary..].chars().next().unwrap_or_default();
            if !ch.is_whitespace() {
                break;
            }
            boundary += ch.len_utf8();
        }
        while boundary < self.composer.len() {
            let ch = self.composer[boundary..].chars().next().unwrap_or_default();
            if ch.is_whitespace() {
                break;
            }
            boundary += ch.len_utf8();
        }
        self.cursor = boundary;
    }

    fn move_vertical_up(&mut self) -> bool {
        let line_start = self.line_start();
        if line_start == 0 {
            return false;
        }
        let column = self.composer[line_start..self.cursor].chars().count();
        let previous_end = line_start - 1;
        let previous_start = self.composer[..previous_end]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        self.cursor = byte_offset_at_column(&self.composer, previous_start, previous_end, column);
        true
    }

    fn move_vertical_down(&mut self) -> bool {
        let line_end = self.line_end();
        if line_end == self.composer.len() {
            return false;
        }
        let column = self.composer[self.line_start()..self.cursor]
            .chars()
            .count();
        let next_start = line_end + 1;
        let next_end = self.composer[next_start..]
            .find('\n')
            .map_or(self.composer.len(), |index| next_start + index);
        self.cursor = byte_offset_at_column(&self.composer, next_start, next_end, column);
        true
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Text(text) => {
                let index = if let Some(index) = self.current_answer {
                    index
                } else {
                    self.push("assistant", "");
                    let index = self.rows.len() - 1;
                    self.current_answer = Some(index);
                    index
                };
                self.rows[index].1.push_str(&text);
                self.status = "responding".into();
            }
            Event::Tool { name, running, ok } => {
                self.current_answer = None;
                self.status = if running {
                    format!("running {name}")
                } else {
                    "working".into()
                };
                if !running {
                    self.push(
                        "tool",
                        format!("{name} {}", if ok { "completed" } else { "failed" }),
                    );
                }
            }
            Event::Plan(steps) => self.plan = steps,
            Event::Started { .. } => {}
            Event::Approval { .. } => {}
        }
    }
}

struct AlternateScreen;

impl AlternateScreen {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
            return Err(error.into());
        }
        Ok(Self)
    }
}

impl Drop for AlternateScreen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

pub async fn open(
    app: App,
    options: Options,
    previous: Option<RunRecord>,
    plain: bool,
    inline: bool,
) -> Result<()> {
    open_with_prompt(app, options, previous, None, plain, inline).await
}

pub async fn open_with_prompt(
    app: App,
    mut options: Options,
    previous: Option<RunRecord>,
    initial_prompt: Option<String>,
    plain: bool,
    inline: bool,
) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "use exec for a non-interactive session"
    );
    if inline {
        return open_inline(app, options, previous, initial_prompt).await;
    }
    options.interactive = true;
    let mut history = previous
        .as_ref()
        .filter(|run| run.status != RunStatus::Running)
        .map(|run| app.history(run))
        .transpose()?
        .unwrap_or_default();
    let mut display = Display::new(previous.as_ref());
    if previous.is_none() {
        display.launcher_scope.clone_from(&options.write_scope);
    }
    refresh_saved_decision(&app, &mut display)?;
    if let Some(run) = &previous {
        display.restore_transcript(&app, run);
    }
    if let Some(prompt) = initial_prompt {
        display.composer = prompt;
        display.cursor = display.composer.len();
    }
    let _screen = AlternateScreen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.hide_cursor()?;
    let mut inputs = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(32));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = tokio::time::interval(Duration::from_millis(750));
    watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut animate = tokio::time::interval(Duration::from_millis(100));
    animate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut team_watch = tokio::time::interval(Duration::from_secs(1));
    team_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut spinner = 0usize;
    let (updates, mut events) = mpsc::unbounded_channel();
    let mut cancel = None;
    let mut approval: Option<oneshot::Sender<bool>> = None;
    let mut busy = false;
    let mut quit = false;
    let mut dirty = true;
    let app = Arc::new(app);
    while !quit || busy {
        let animating = !plain
            && (busy || display.observing_run)
            && display.pending_approval.is_none()
            && display.pending_decision.is_none();
        tokio::select! {
            _ = animate.tick(), if animating => {
                spinner = spinner.wrapping_add(1);
                dirty = true;
            }
            _ = team_watch.tick(), if display.team_menu().is_some() && (busy || display.observing_run) => {
                if let Some(Panel::Team(menu)) = &mut display.panel {
                    let _ = menu.refresh(&app, display.active_run_id.as_deref());
                    dirty = true;
                }
            }
            _ = tick.tick(), if dirty => {
                let transcript = display.rows.iter().map(|(label, text)| Entry { label, text }).collect::<Vec<_>>();
                let session_label = display.active_session_id.as_deref()
                    .map(|id| compact_field(id, 16))
                    .unwrap_or_default();
                let decision_summary = display.pending_decision.as_ref().map(|(run_id, card)| {
                    let location = if display.active_run_id.as_deref() == Some(run_id.as_str()) {
                        format!(
                            "session {} · attempt A{}",
                            display.active_session_id.as_deref().unwrap_or(run_id),
                            display.active_run_number.unwrap_or_default()
                        )
                    } else {
                        format!("attempt {}", compact_field(run_id, 28))
                    };
                    format!(
                        "{} for {} · {}",
                        card.kind.label(),
                        location,
                        decision_request(card)
                    )
                });
                let mut roster = vec![Entry { label: "Assistant", text: &display.status }];
                if let Some(team) = &options.team {
                    roster.push(Entry { label: "Lead", text: &team.lead_slug });
                    roster.extend(team.roles.iter().map(|role| Entry { label: &role.name, text: "Configured" }));
                }
                if let Some(approval) = display.pending_approval.as_deref() {
                    roster.push(Entry { label: "Approval", text: approval });
                }
                if let Some(summary) = decision_summary.as_deref() {
                    roster.push(Entry { label: "Request", text: summary });
                }
                if !display.plan.is_empty() {
                    roster.push(Entry { label: "Plan", text: "" });
                    roster.extend(display.plan.iter().map(|step| Entry { label: step.status.label(), text: &step.task }));
                }
                let commands = if approval.is_none() {
                    command_entries(&display.composer, display.cursor)
                } else {
                    Vec::new()
                };
                let team_entries = display.team_menu().map(|menu| menu.entries(&display.status));
                let team_details = display.team_menu().map(|menu| menu.details(&options, &display.status));
                let team = display.team_menu().zip(team_entries.as_deref()).zip(team_details.as_deref())
                    .map(|((menu, roles), details)| TeamView {
                        roles,
                        selected: menu.selected,
                        details,
                        scroll: menu.scroll,
                        delegated: menu.delegated,
                    });
                let info = match display.panel {
                    Some(Panel::Info { page, .. }) => Some(display.info(page)),
                    _ => None,
                };
                let panel = match &display.panel {
                    Some(Panel::Team(_)) => team.map(PanelView::Team),
                    Some(Panel::Sessions(menu)) => Some(PanelView::Sessions(menu)),
                    Some(Panel::Info { scroll, .. }) => info.as_ref().map(|(title, text)| PanelView::Info {
                        title, text, scroll: *scroll,
                    }),
                    None => None,
                };
                let mut limit = ScrollLimit::Hidden;
                let elapsed_seconds = display.attempt_started_ms.filter(|_| busy || display.observing_run)
                    .map(|started| crate::run_store::now_ms().saturating_sub(started) / 1000);
                terminal.draw(|frame| {
                    limit = draw(frame, &View {
                        workspace: &options.workspace, registered: options.project_scope.is_some(),
                        session: &session_label, attempt: display.active_run_number,
                        model: &options.model, effort: &options.effort,
                        status: &display.status, busy, observing: display.observing_run,
                        spinner: animating.then_some(spinner), elapsed_seconds,
                        prompt: &display.composer, cursor: display.cursor,
                        transcript: &transcript, roster: &roster, commands: &commands,
                        command_selection: display.command_selection, panel,
                        scroll: display.scroll_back.min(usize::from(u16::MAX)) as u16, plain,
                    });
                })?;
                match limit {
                    ScrollLimit::Transcript(max) => display.scroll_back = display.scroll_back.min(usize::from(max)),
                    ScrollLimit::Details(max) => match display.panel.as_mut() {
                        Some(Panel::Team(menu)) => menu.scroll = menu.scroll.min(max),
                        Some(Panel::Info { scroll, .. }) => *scroll = (*scroll).min(max),
                        _ => {}
                    },
                    ScrollLimit::Hidden => {}
                }
                dirty = false;
            }
            _ = watch.tick(), if display.observing_run && !busy => {
                let Some(id) = display.active_run_id.clone() else {
                    display.observing_run = false;
                    continue;
                };
                let run = app.runs.load(&id)?;
                display.status = if run.status == RunStatus::Running {
                    format!("observing session attempt A{}", run.number.unwrap_or_default())
                } else {
                    crate::cli::label(run.status).into()
                };
                display.replace("activity snapshot", activity_snapshot(&app, &run)?);
                if run.status != RunStatus::Running {
                    display.observing_run = false;
                    history = app.history(&run)?;
                    display.restore_transcript(&app, &run);
                    if let Some(error) = run.error.as_deref() {
                        display.push("error", error);
                    }
                    if let Some(card) = &run.decision {
                        display.pending_decision = Some((run.id.clone(), card.clone()));
                        display.push(
                            "request",
                            format!("{} request: {}", card.kind.label(), decision_request(card)),
                        );
                    }
                    refresh_saved_decision(&app, &mut display)?;
                    if let Some(Panel::Team(menu)) = &mut display.panel {
                        let _ = menu.refresh(&app, display.active_run_id.as_deref());
                    }
                }
                dirty = true;
            }
            input = inputs.next(), if !quit => {
                let Some(input) = input else {
                    quit = true;
                    stop(&mut cancel);
                    continue;
                };
                match input? {
                    Input::Resize(_, _) => dirty = true,
                    Input::Paste(text) if matches!(display.panel, Some(Panel::Sessions(_))) => {
                        if let Some(Panel::Sessions(menu)) = &mut display.panel {
                            menu.paste(&text);
                        }
                        dirty = true;
                    }
                    Input::Paste(text) if display.panel.is_none() => {
                        display.command_selection = 0;
                        display.insert(&clean_paste(&text));
                        dirty = true;
                    }
                    Input::Key(key) if key.kind == KeyEventKind::Press => {
                        dirty = true;
                        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter) {
                            display.command_selection = 0;
                        }
                        match key.code {
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) && display.panel.is_some() => {
                                display.panel = None;
                            }
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL)
                                && !display.composer.is_empty() => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.history_index = None;
                            }
                            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                quit = true;
                                stop(&mut cancel);
                            }
                            KeyCode::Esc if display.panel.is_some() => display.panel = None,
                            KeyCode::Esc if approval.is_some() => {
                                stop(&mut cancel);
                                display.status = "stopping".into();
                            }
                            KeyCode::Esc if !command_entries(&display.composer, display.cursor).is_empty() => {
                                display.composer.clear();
                                display.cursor = 0;
                            }
                            KeyCode::Esc if busy => { stop(&mut cancel); display.status = "stopping".into(); }
                            KeyCode::Esc => { display.composer.clear(); display.cursor = 0; }
                            KeyCode::Char(_) if approval.is_some()
                                && approval_reply(key.code, key.modifiers).is_some() =>
                            {
                                if let Some(reply) = approval.take() {
                                    let allow = approval_reply(key.code, key.modifiers)
                                        .expect("approval key was checked above");
                                    let _ = reply.send(allow);
                                    if let Some(detail) = display.pending_approval.take() {
                                        let decision = if allow { "Allowed once" } else { "Denied" };
                                        display.push("approval", format!("{decision}  {detail}"));
                                    }
                                }
                                display.status = "working".into();
                            }
                            KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() => {
                                if display.team_menu().is_some() {
                                    display.panel = None;
                                } else {
                                    display.open_team(&app, &options);
                                }
                            }
                            KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() && !busy => {
                                if matches!(display.panel, Some(Panel::Sessions(_))) {
                                    display.panel = None;
                                } else {
                                    display.open_sessions(&app, &options);
                                }
                            }
                            KeyCode::F(1) if approval.is_none() => display.show_info(InfoPane::Keys),
                            KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() =>
                                display.show_info(InfoPane::Activity),
                            _ if display.panel.is_some() => {
                                display.handle_panel_key(key, &app, &mut options, &mut history);
                            }
                            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.cursor = display.line_start();
                            }
                            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.cursor = display.line_end();
                            }
                            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.kill_to_line_start();
                            }
                            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.kill_to_line_end();
                            }
                            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.kill_previous_word();
                            }
                            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                display.insert("\n");
                            }
                            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => {
                                display.move_word_left();
                            }
                            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => {
                                display.move_word_right();
                            }
                            KeyCode::Tab => display.complete_selected_command(),
                            KeyCode::Char(ch) if key.modifiers.intersection(KeyModifiers::CONTROL | KeyModifiers::ALT).is_empty() =>
                                display.insert(ch.encode_utf8(&mut [0; 4])),
                            KeyCode::Backspace => {
                                let previous = display.previous();
                                display.composer.replace_range(previous..display.cursor, "");
                                display.cursor = previous;
                            }
                            KeyCode::Delete => {
                                let next = display.next();
                                display.composer.replace_range(display.cursor..next, "");
                            }
                            KeyCode::Left => display.cursor = display.previous(),
                            KeyCode::Right => display.cursor = display.next(),
                            KeyCode::Home => display.cursor = 0,
                            KeyCode::Up => {
                                if !display.move_command_selection(false) && !display.move_vertical_up() {
                                    display.history_up();
                                }
                            }
                            KeyCode::Down => {
                                if !display.move_command_selection(true) && !display.move_vertical_down() {
                                    display.history_down();
                                }
                            }
                            KeyCode::PageUp => display.scroll_back = display.scroll_back.saturating_add(5),
                            KeyCode::PageDown => display.scroll_back = display.scroll_back.saturating_sub(5),
                            KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => display.scroll_back = 0,
                            KeyCode::End => display.cursor = display.composer.len(),
                            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                                display.insert("\n"),
                            KeyCode::Enter if display.has_partial_command() => display.complete_selected_command(),
                            KeyCode::Enter if display.composer.trim() == "/team" && approval.is_none() => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.open_team(&app, &options);
                            }
                            KeyCode::Enter if display.composer.trim() == "/sessions" && approval.is_none() && !busy => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.open_sessions(&app, &options);
                            }
                            KeyCode::Enter if display.composer.trim() == "/help" && approval.is_none() => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.show_info(InfoPane::Keys);
                            }
                            KeyCode::Enter if display.composer.trim() == "/plan" && approval.is_none() => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.show_info(InfoPane::Plan);
                            }
                            KeyCode::Enter if display.composer.trim() == "/activity" && approval.is_none() => {
                                display.composer.clear();
                                display.cursor = 0;
                                display.show_info(InfoPane::Activity);
                            }
                            KeyCode::Enter if busy && busy_command(&display.composer) => {
                                let prompt = std::mem::take(&mut display.composer);
                                display.cursor = 0;
                                if let Err(error) =
                                    command(&app, &mut options, &prompt, &mut history, &mut display)
                                {
                                    display.push("command", format!("{error:#}"));
                                }
                            }
                            KeyCode::Enter if display.observing_run
                                && !display.composer.trim().is_empty() && !display.composer.starts_with('/') => {
                                display.replace("command", "This session is still active. Your draft is ready when it finishes.");
                            }
                            KeyCode::Enter if !busy && !display.composer.trim().is_empty() => {
                                if !display.composer.starts_with('/') {
                                    let decision = refresh_saved_decision(&app, &mut display);
                                    if let Err(error) = decision {
                                        display.replace("command", format!("Could not read the saved decision: {error:#}"));
                                        continue;
                                    }
                                    if display.pending_decision.as_ref().is_some_and(|(id, _)| options.resumed_from.as_ref() == Some(id)) {
                                        display.replace("command", "Resolve the saved decision with /decide. Your draft is preserved.");
                                        continue;
                                    }
                                    if display.history_unavailable {
                                        display.replace("command", "Reopen the session or use /new before sending. Your draft is preserved.");
                                        continue;
                                    }
                                }
                                display.scroll_back = 0;
                                let prompt = std::mem::take(&mut display.composer);
                                display.cursor = 0;
                                display.remember_prompt(&prompt);
                                if prompt.starts_with('/') {
                                    match command(&app, &mut options, &prompt, &mut history, &mut display) {
                                        Ok(exit) => quit = exit,
                                        Err(error) => display.push("command", format!("{error:#}")),
                                    }
                                    continue;
                                }
                                display.push("you", prompt.clone());
                                display.current_answer = None;
                                display.status = "working".into();
                                display.history_unavailable = false;
                                display.attempt_started_ms = Some(crate::run_store::now_ms());
                                busy = true;
                                let (request_stop, receive_stop) = oneshot::channel();
                                cancel = Some(request_stop);
                                let app = Arc::clone(&app);
                                let options = options.clone();
                                let history = history.clone();
                                let updates = updates.clone();
                                tokio::spawn(async move {
                                    let result = app.execute(options, prompt, history, async { let _ = receive_stop.await; }, &mut |event| {
                                        let _ = updates.send(Update::Part(event));
                                    }).await;
                                    let _ = updates.send(Update::Done(Box::new(result)));
                                });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Some(update) = events.recv(), if busy => {
                dirty = true;
                match update {
                    Update::Part(Event::Started { id, .. }) => {
                        if let Ok(run) = app.runs.load(&id) {
                            display.active_run_number = run.number;
                            display.active_session_id = Some(session_key(&run).to_owned());
                            display.attempt_started_ms = Some(run.created_ms);
                        }
                        options.resumed_from = Some(id.clone());
                        display.active_run_id = Some(id);
                        display.status = "working".into();
                    }
                    Update::Part(Event::Approval { tool, target, reply }) => {
                        display.panel = None;
                        display.pending_approval = Some(format!("{tool} {target}"));
                        display.status = "needs approval".into();
                        approval = Some(reply);
                    }
                    Update::Part(event) => display.apply(event),
                    Update::Done(result) => {
                        let history_available = if let Ok(run) = result.as_ref() {
                            match app.history(run) {
                                Ok(messages) => {
                                    history = messages;
                                    true
                                }
                                Err(error) => {
                                    history.clear();
                                    display.push("error", format!("Could not load session history: {error:#}"));
                                    false
                                }
                            }
                        } else {
                            true
                        };
                        match *result {
                            Ok(run) if run.status == RunStatus::Completed => {
                                options.resumed_from = Some(run.id.clone());
                                display.active_run_id = Some(run.id.clone());
                                display.active_session_id = Some(session_key(&run).to_owned());
                                display.active_run_number = run.number;
                                display.pending_decision = None;
                                display.status = "completed".into();
                                if display.current_answer.is_none() && let Some(answer) = run.answer {
                                    display.push("assistant", answer);
                                }
                            }
                            Ok(run) => {
                                options.resumed_from = Some(run.id.clone());
                                display.active_run_id = Some(run.id.clone());
                                display.active_session_id = Some(session_key(&run).to_owned());
                                display.active_run_number = run.number;
                                display.status = crate::cli::label(run.status).into();
                                if let Some(error) = &run.error { display.push("error", error.clone()); }
                                if let Some(card) = &run.decision {
                                    display.pending_decision = Some((run.id.clone(), card.clone()));
                                    display.push(
                                        "request",
                                        format!(
                                            "{} needs a decision: {} in session {} (attempt A{})\nUse /decide <session-id> answer|approve|decline|hold ...",
                                            card.kind.label(),
                                            decision_request(card),
                                            compact_field(session_key(&run), 28),
                                            run.number.unwrap_or_default()
                                        ),
                                    );
                                } else {
                                    display.pending_decision = None;
                                }
                            }
                            Err(error) => { display.status = "failed".into(); display.push("error", format!("{error:#}")); }
                        }
                        if !history_available {
                            options.resumed_from = None;
                            display.history_unavailable = true;
                            display.status = "history unavailable".into();
                        }
                        display.current_answer = None;
                        display.attempt_started_ms = None;
                        busy = false;
                        cancel = None;
                        approval = None;
                        display.pending_approval = None;
                        if let Some(Panel::Team(menu)) = &mut display.panel {
                            let _ = menu.refresh(&app, display.active_run_id.as_deref());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn stop(cancel: &mut Option<oneshot::Sender<()>>) {
    if let Some(sender) = cancel.take() {
        let _ = sender.send(());
    }
}

fn busy_command(input: &str) -> bool {
    matches!(
        input.split_whitespace().next(),
        Some(
            "/approvals"
                | "/decisions"
                | "/requests"
                | "/runs"
                | "/sessions"
                | "/stop"
                | "/pause"
                | "/decide"
        )
    )
}

fn command(
    app: &App,
    options: &mut Options,
    prompt: &str,
    history: &mut Vec<Value>,
    display: &mut Display,
) -> Result<bool> {
    let (name, argument) = prompt.trim().split_once(' ').unwrap_or((prompt.trim(), ""));
    let argument = argument.trim();
    match name {
        "/quit" | "/exit" => return Ok(true),
        "/new" => {
            history.clear();
            options.resumed_from = None;
            options.write_scope.clone_from(&display.launcher_scope);
            display.switch_to(Display::new(None));
        }
        "/help" => display.push("commands", command_help()),
        "/activity" => {
            let (label, details) = display.info(InfoPane::Activity);
            display.push(label, details);
        }
        "/model" => {
            if !argument.is_empty() {
                app.use_connection(options, None, Some(argument))?;
            }
            display.push("model", format!("{}  {}", options.model, options.effort));
        }
        "/open" | "/resume" => {
            ensure!(
                !argument.is_empty() || name == "/resume",
                "provide a session id or attempt A number"
            );
            let run = if argument.is_empty() {
                selected_run(app, options, "")?
            } else {
                if name == "/open" {
                    app.pick_run(Some(argument), Some(&options.workspace))?
                } else {
                    pick_session(app, argument, Some(&options.workspace))?
                }
            };
            ensure!(
                run.status != RunStatus::Running,
                "session is still active; use /sessions to choose an ended session or /stop <session-id>"
            );
            continue_from_run(app, options, history, display, &run)?;
        }
        "/session" => {
            ensure!(
                !argument.is_empty(),
                "provide a session id or attempt A number"
            );
            let run = pick_session(app, argument, Some(&options.workspace))?;
            focus_record(app, options, history, display, run)?;
        }
        "/run" | "/focus" => {
            ensure!(
                !argument.is_empty(),
                "provide a session id or attempt A number"
            );
            let run = app.pick_run(Some(argument), Some(&options.workspace))?;
            focus_record(app, options, history, display, run)?;
        }
        "/stop" | "/pause" => {
            let run = if argument.is_empty() {
                let id = display
                    .active_run_id
                    .as_deref()
                    .or(options.resumed_from.as_deref())
                    .context("no active session; provide a session id or attempt A number")?;
                app.runs.load(id)?
            } else {
                pick_session(app, argument, Some(&options.workspace))?
            };
            ensure!(run.status == RunStatus::Running, "session is not active");
            let control = if name == "/stop" {
                Control::Stop
            } else {
                Control::Pause
            };
            app.runs.request_control(&run.id, control)?;
            display.push(
                "session control",
                format!(
                    "{} requested for attempt A{} in session {}",
                    if control == Control::Stop {
                        "Stop"
                    } else {
                        "Pause"
                    },
                    run.number.unwrap_or_default(),
                    session_key(&run)
                ),
            );
        }
        "/decisions" | "/requests" => {
            let selected = unresolved_decisions(app, &options.workspace, argument)?;
            let lines = selected
                .iter()
                .map(|(run, card)| {
                    format!(
                        "session {} · attempt A{} · {}  {}\n{}",
                        session_key(run),
                        run.number.unwrap_or_default(),
                        crate::cli::label(run.status),
                        card.kind.label(),
                        decision_request(card)
                    )
                })
                .collect::<Vec<_>>();
            display.push(
                "decisions",
                if lines.is_empty() {
                    "No unresolved requests in this session".into()
                } else {
                    lines.join("\n\n")
                },
            );
        }
        "/decide" => {
            let mut parts = argument.splitn(2, char::is_whitespace);
            let selector = parts.next().unwrap_or_default();
            let tail = parts.next().unwrap_or_default().trim_start();
            let mut reply_parts = tail.splitn(2, char::is_whitespace);
            let action = reply_parts.next().unwrap_or_default();
            let answer = reply_parts.next().unwrap_or_default().trim_start();
            ensure!(
                !selector.is_empty() && !action.is_empty(),
                "usage: /decide <session-id> answer|approve|decline|hold [text]"
            );
            let reply = parse_decision_reply(action, answer)?;
            let run = pick_session(app, selector, Some(&options.workspace))?;
            let card = run
                .decision
                .as_ref()
                .context("session has no saved request")?;
            card.validate_reply(&reply)?;
            ensure!(
                app.runs.decision_reply(&run.id)?.is_none(),
                "this attempt already has a decision reply"
            );
            app.runs.resolve_decision(&run.id, reply.clone())?;
            if options.resumed_from.as_deref() == Some(&run.id) {
                *history = app.history(&run)?;
                display.pending_decision = None;
                display.status = "ready to continue".into();
            }
            display.push(
                "decision",
                format!(
                    "{} for attempt A{} in session {} recorded{}",
                    card.kind.label(),
                    run.number.unwrap_or_default(),
                    compact_field(session_key(&run), 28),
                    match reply {
                        Reply::Answer(_) => " (answer saved)",
                        Reply::Approve => " (approved)",
                        Reply::Decline => " (declined)",
                        Reply::Hold => " (held)",
                    }
                ),
            );
        }
        "/team" => {
            let mut summary = format!(
                "Lead  {}  model:{}  effort:{}",
                options
                    .team
                    .as_ref()
                    .map_or("assistant", |team| team.lead_slug.as_str()),
                options.model,
                options.effort
            );
            let roles = project_roles(app, options)?;
            if !argument.is_empty()
                && !roles.iter().any(|role| {
                    role.slug.eq_ignore_ascii_case(argument)
                        || role.name.eq_ignore_ascii_case(argument)
                })
            {
                anyhow::bail!("role {argument:?} is not in this project's team");
            }
            for role in &roles {
                if argument.is_empty()
                    || role.slug.eq_ignore_ascii_case(argument)
                    || role.name.eq_ignore_ascii_case(argument)
                {
                    summary.push_str(&format!(
                        "\n{} ({})  reports to {}  model:{}  effort:{}  {}",
                        role.name,
                        role.slug,
                        role.reports_to.as_deref().unwrap_or("root"),
                        role.model.as_deref().unwrap_or(&options.model),
                        role.effort.as_deref().unwrap_or(&options.effort),
                        if role.read_only {
                            "read-only"
                        } else {
                            "can edit"
                        }
                    ));
                    if !role.instructions.trim().is_empty() {
                        summary.push_str(&format!("\n  {}", role.instructions.trim()));
                    }
                }
            }
            display.push("team", summary);
        }
        "/role" | "/agent" => {
            ensure!(!argument.is_empty(), "provide a role name or slug");
            let roles = project_roles(app, options)?;
            let role = roles
                .iter()
                .find(|role| {
                    role.slug.eq_ignore_ascii_case(argument)
                        || role.name.eq_ignore_ascii_case(argument)
                })
                .with_context(|| format!("role {argument:?} is not in this project's team"))?;
            display.push(
                "role",
                format!(
                    "{} ({})\nreports to: {}\nmodel: {}\neffort: {}\naccess: {}\n{}",
                    role.name,
                    role.slug,
                    role.reports_to.as_deref().unwrap_or("root"),
                    role.model.as_deref().unwrap_or(&options.model),
                    role.effort.as_deref().unwrap_or(&options.effort),
                    if role.read_only {
                        "read-only"
                    } else {
                        "can edit"
                    },
                    role.instructions.trim()
                ),
            );
        }
        "/plan" => {
            let plan = display
                .plan
                .iter()
                .map(|step| format!("{}  {}", step.status.label(), step.task))
                .collect::<Vec<_>>();
            display.push(
                "plan",
                if plan.is_empty() {
                    "No plan yet".into()
                } else {
                    plan.join("\n")
                },
            );
        }
        "/worktrees" => {
            let text = if let Some(selector) = argument.strip_prefix("diff ") {
                ensure!(
                    !selector.trim().is_empty(),
                    "provide a managed worktree name"
                );
                crate::worktrees::diff(&options.workspace, selector.trim())?
            } else if argument.is_empty() {
                let worktrees = crate::worktrees::list(&options.workspace)?;
                if worktrees.is_empty() {
                    "No worktrees in this repository".to_owned()
                } else {
                    worktrees
                        .into_iter()
                        .map(|worktree| {
                            format!(
                                "{}  {}  {}  {}",
                                worktree.branch.as_deref().unwrap_or("detached"),
                                if worktree.managed {
                                    "managed"
                                } else {
                                    "external"
                                },
                                &worktree.head[..worktree.head.len().min(12)],
                                worktree.path.display()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            } else {
                anyhow::bail!("usage: /worktrees [diff <managed-name>]");
            };
            display.push("worktrees", text);
        }
        "/approvals" => {
            let saved = unresolved_decisions(app, &options.workspace, argument)?
                .into_iter()
                .map(|(run, card)| {
                    format!(
                        "Saved {} request in session {} (attempt A{}):\n{}\nUse /decide <session-id> answer|approve|decline|hold ...",
                        card.kind.label(),
                        session_key(&run),
                        run.number.unwrap_or_default(),
                        decision_request(&card)
                    )
                })
                .collect::<Vec<_>>();
            let saved_request = (!saved.is_empty()).then(|| saved.join("\n\n"));
            display.push(
                "approvals",
                match (display.pending_approval.as_deref(), saved_request) {
                    (Some(pending), Some(saved)) => format!(
                        "Waiting for tool approval: {pending}\nCtrl+Y allow once, Ctrl+N deny\n\n{saved}"
                    ),
                    (Some(pending), None) => {
                        format!("Waiting for tool approval: {pending}\nCtrl+Y allow once, Ctrl+N deny")
                    }
                    (None, Some(saved)) => saved,
                    (None, None) => "No tool approval or saved request is waiting".to_owned(),
                },
            );
        }
        "/logs" => {
            let run = selected_run(app, options, argument)?;
            let rows = crate::trace::read(&app.runs.trace_path(&run.id)?)?
                .into_iter()
                .filter(|row| row["event"] != "message")
                .collect::<Vec<_>>();
            let lines = rows
                .iter()
                .rev()
                .take(40)
                .rev()
                .map(|row| {
                    let elapsed = row["elapsed_ms"].as_f64().unwrap_or_default().round() as u64;
                    format!("{elapsed:>8}ms  {}", safe_log_summary(row))
                })
                .collect::<Vec<_>>();
            display.push(
                "logs",
                if lines.is_empty() {
                    format!("No activity events recorded for {}", run.id)
                } else {
                    lines.join("\n")
                },
            );
        }
        "/usage" => {
            let run = selected_run(app, options, argument)?;
            let rows = crate::trace::read(&app.runs.trace_path(&run.id)?)?;
            let cost_events = rows
                .iter()
                .filter(|row| row["event"] == "usage_cost")
                .collect::<Vec<_>>();
            let known_costs = cost_events
                .iter()
                .filter_map(|row| row["data"]["estimated_usd"].as_f64())
                .collect::<Vec<_>>();
            let details = if known_costs.is_empty() {
                "estimated cost unavailable (no priced usage records)".to_owned()
            } else {
                format!(
                    "{} model turns  estimated ${:.6} USD",
                    cost_events.len(),
                    known_costs.iter().sum::<f64>()
                )
            };
            let run_number = run
                .number
                .map(|number| format!("A{number}"))
                .unwrap_or_else(|| run.id.clone());
            display.push(
                "usage",
                format!(
                    "session {} · attempt {}  {}  {}  {}\n{}",
                    compact_field(session_key(&run), 28),
                    run_number,
                    crate::cli::label(run.status),
                    run.model,
                    run.effort,
                    details
                ),
            );
        }
        "/inbox" => {
            let run = selected_run(app, options, argument)?;
            let project_id = if let Some(team) = &options.team {
                team.project_id.clone()
            } else {
                registered_project(app, options)?
                    .map(|project| project.id)
                    .context("register this checkout before opening a team inbox")?
            };
            let run_id = run.team_run_id.as_deref().unwrap_or(&run.id);
            ensure!(
                valid_mailbox_id(run_id),
                "the selected session has an invalid team mailbox id"
            );
            let mailbox_path = app
                .data_dir
                .join("mailboxes")
                .join(&project_id)
                .join(format!("{run_id}.json"));
            let plan_lead = options.team.as_ref().map(|team| team.lead_slug.as_str());
            let role = if argument.trim().is_empty() {
                options
                    .role_slug
                    .as_deref()
                    .or(run.role.as_deref())
                    .or(plan_lead)
            } else {
                run.role
                    .as_deref()
                    .or(options.role_slug.as_deref())
                    .or(plan_lead)
            }
            .unwrap_or("assistant");
            let inbox = if mailbox_path.is_file() {
                crate::team::Mailbox::open(&app.data_dir, &project_id, run_id)?.inbox(role, 0)?
            } else {
                crate::team::Inbox {
                    cursor: 0,
                    messages: Vec::new(),
                }
            };
            let messages = inbox
                .messages
                .iter()
                .map(|message| {
                    format!(
                        "#{}  {} → {}  {}\n{}",
                        message.sequence,
                        message.from,
                        message.to,
                        message.created_ms,
                        message.text
                    )
                })
                .collect::<Vec<_>>();
            display.push(
                "inbox",
                if messages.is_empty() {
                    format!("No messages for {role} in session {run_id}")
                } else {
                    messages.join("\n\n")
                },
            );
        }
        "/mcp" => {
            let entries = saved_mcp_servers(app, options)?;
            let lines = entries
                .iter()
                .map(|server| {
                    let access = if server.roles.is_empty() {
                        "all roles".to_owned()
                    } else {
                        format!("roles: {}", server.roles.join(", "))
                    };
                    format!(
                        "{}  {}  {}  {}",
                        server.id,
                        if server.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        if server.url.is_some() {
                            "HTTP"
                        } else {
                            "stdio"
                        },
                        access
                    )
                })
                .collect::<Vec<_>>();
            display.push(
                "mcp",
                if lines.is_empty() {
                    "No MCP servers are configured".into()
                } else {
                    lines.join("\n")
                },
            );
        }
        "/skills" => {
            let skills = saved_skills(app, options)?;
            let lines = skills
                .iter()
                .map(|skill| {
                    format!(
                        "{}  {}  {}  {}",
                        skill.id,
                        skill.name,
                        if skill.enabled { "enabled" } else { "disabled" },
                        if skill.roles.is_empty() {
                            "all roles".to_owned()
                        } else {
                            format!("roles: {}", skill.roles.join(", "))
                        }
                    )
                })
                .collect::<Vec<_>>();
            display.push(
                "skills",
                if lines.is_empty() {
                    "No skills are configured".into()
                } else {
                    lines.join("\n")
                },
            );
        }
        "/mode" => {
            let permissions = options.permissions.as_ref();
            let mode = permissions.map_or("default", |permissions| match permissions.mode {
                crate::permissions::Mode::Auto => "auto",
                crate::permissions::Mode::AcceptEdits => "acceptEdits",
                crate::permissions::Mode::Default => "default",
                crate::permissions::Mode::DontAsk => "dontAsk",
                crate::permissions::Mode::Plan => "plan",
                crate::permissions::Mode::BypassPermissions => "bypassPermissions",
            });
            display.push(
                "mode",
                format!(
                    "{mode}  {} rules  {} folders  {} references",
                    permissions.map_or(0, |permissions| permissions.rules.len()),
                    permissions.map_or(0, |permissions| permissions.folders.len()),
                    permissions.map_or(0, |permissions| permissions.references.len())
                ),
            );
        }
        "/effort" => {
            display.push(
                "effort",
                format!(
                    "{}  model:{}  protocol:{:?}",
                    options.effort, options.model, options.protocol
                ),
            );
        }
        "/settings" => display.push("settings", serde_json::to_string_pretty(&app.settings)?),
        "/save-project" | "/save" => {
            let id = options
                .resumed_from
                .as_deref()
                .context("complete or focus a quick chat before saving it as a project")?;
            let run = app.runs.load(id)?;
            ensure!(
                run.status != RunStatus::Running,
                "end the chat first with Esc or /stop"
            );
            ensure!(
                run.team_run_id.is_none(),
                "save a top-level chat, not a worker attempt"
            );
            ensure!(
                registered_project(app, options)?.is_none(),
                "this folder is already registered as a project"
            );
            let project = app
                .projects
                .add(&run.project, (!argument.is_empty()).then_some(argument))?;
            app.use_permissions(options, Some(&project), None)?;
            app.use_team(options, Some(&project))?;
            app.use_project_tools(options, Some(&project))?;
            display.push(
                "project",
                format!("Saved this chat as project {}", project.name),
            );
        }
        "/sessions" | "/runs" => {
            let mut runs = app
                .runs
                .list()?
                .into_iter()
                .filter(|run| run.project == options.workspace)
                .collect::<Vec<_>>();
            runs.sort_by_key(|run| std::cmp::Reverse(run.number.unwrap_or_default()));
            let active = display
                .active_session_id
                .as_deref()
                .or(options.resumed_from.as_deref());
            let mut sessions = Vec::<RunRecord>::new();
            for run in &runs {
                if !sessions
                    .iter()
                    .any(|session| session_key(session) == session_key(run))
                {
                    sessions.push(run.clone());
                }
            }
            let total = sessions.len();
            let mut lines = Vec::new();
            for (index, session) in sessions.iter().take(10).enumerate() {
                let key = session_key(session);
                let current = active.is_some_and(|active| active == key);
                let attempts = runs
                    .iter()
                    .filter(|attempt| session_key(attempt) == key)
                    .count();
                let pending = !unresolved_decisions(app, &options.workspace, key)?.is_empty();
                lines.push(format!(
                    "{}session {}{}  latest attempt A{} · {} {} · {}  {}",
                    if current { "* " } else { "  " },
                    key,
                    if pending { " !" } else { "" },
                    session
                        .number
                        .unwrap_or_else(|| total.saturating_sub(index) as u64),
                    attempts,
                    if attempts == 1 { "attempt" } else { "attempts" },
                    crate::cli::label(session.status),
                    compact_field(session.prompt.lines().next().unwrap_or(""), 100)
                ));
            }
            display.push(
                "sessions",
                if lines.is_empty() {
                    "No sessions in this workspace".into()
                } else {
                    format!(
                        "* current session, ! unresolved request\n{}",
                        lines.join("\n")
                    )
                },
            );
        }
        _ => display.push("commands", command_help()),
    }
    Ok(false)
}

fn set_options_for_run(app: &App, options: &mut Options, run: &RunRecord) {
    let route = app.options_for_run(run);
    options.model = route.model;
    options.base_url = route.base_url;
    options.effort = route.effort;
    options.protocol = route.protocol;
    options.resumed_from = route.resumed_from;
    options.key_env = route.key_env;
    options.connection_id = route.connection_id;
    options.write_scope = route.write_scope;
    options.explicit_model = route.explicit_model;
    options.explicit_effort = route.explicit_effort;
}

fn continue_from_run(
    app: &App,
    options: &mut Options,
    history: &mut Vec<Value>,
    display: &mut Display,
    run: &RunRecord,
) -> Result<()> {
    ensure!(run.status != RunStatus::Running, "session is still active");
    focus_record(app, options, history, display, run.clone())?;
    display.status = format!(
        "ready to continue session · attempt A{}",
        run.number.unwrap_or_default()
    );
    Ok(())
}

fn focus_record(
    app: &App,
    options: &mut Options,
    history: &mut Vec<Value>,
    display: &mut Display,
    run: RunRecord,
) -> Result<()> {
    ensure!(
        display.launcher_scope.is_none() || run.write_scope == display.launcher_scope,
        "this editor is restricted to its original file"
    );
    let mut next = Display::new(Some(&run));
    refresh_saved_decision(app, &mut next)?;
    let messages;
    if run.status == RunStatus::Running {
        messages = Vec::new();
        next.observing_run = true;
        next.status = "observing".into();
        next.push("activity snapshot", activity_snapshot(app, &run)?);
    } else {
        messages = app.history(&run)?;
    }
    next.restore_transcript(app, &run);
    set_options_for_run(app, options, &run);
    display.switch_to(next);
    *history = messages;
    Ok(())
}

fn refresh_saved_decision(app: &App, display: &mut Display) -> Result<()> {
    let Some((run_id, card)) = display.pending_decision.clone() else {
        return Ok(());
    };
    let Some(reply) = app.runs.decision_reply(&run_id)? else {
        return Ok(());
    };
    display.pending_decision = None;
    let outcome = match reply {
        Reply::Answer(_) => "answered",
        Reply::Approve => "approved",
        Reply::Decline => "declined",
        Reply::Hold => "held",
    };
    display.replace(
        "request",
        format!("{} request already {outcome}", card.kind.label()),
    );
    Ok(())
}

fn project_roles(app: &App, options: &Options) -> Result<Vec<crate::team::Role>> {
    if let Some(project) = registered_project(app, options)? {
        return Ok(crate::team::load(&app.data_dir, &project.id)?.roles);
    }
    Ok(options
        .team
        .as_ref()
        .map(|plan| plan.roles.clone())
        .unwrap_or_default())
}

fn registered_project(app: &App, options: &Options) -> Result<Option<crate::projects::Project>> {
    Ok(app
        .projects
        .list()?
        .into_iter()
        .find(|project| project.path == options.workspace))
}

fn selected_run(app: &App, options: &Options, selector: &str) -> Result<RunRecord> {
    if selector.trim().is_empty() {
        let id = options
            .resumed_from
            .as_deref()
            .or(options.team_run_id.as_deref());
        return app.pick_run(id, Some(&options.workspace));
    }
    pick_session(app, selector.trim(), Some(&options.workspace))
}

fn session_key(run: &RunRecord) -> &str {
    run.session_id.as_deref().unwrap_or(&run.id)
}

fn pick_session(app: &App, selector: &str, project: Option<&std::path::Path>) -> Result<RunRecord> {
    let selector = selector.trim();
    if selector.is_empty() {
        return app.pick_run(None, project);
    }
    let mut matches = app
        .runs
        .list()?
        .into_iter()
        .filter(|run| project.is_none_or(|project| run.project == project))
        .filter(|run| session_key(run).starts_with(selector))
        .collect::<Vec<_>>();
    if !matches.is_empty() {
        let sessions = matches
            .iter()
            .map(session_key)
            .collect::<std::collections::HashSet<_>>();
        ensure!(sessions.len() == 1, "session id prefix is ambiguous");
        matches.sort_by_key(|run| std::cmp::Reverse(run.number.unwrap_or_default()));
        return Ok(matches.remove(0));
    }
    app.pick_run(Some(selector), project)
}

fn unresolved_decisions(
    app: &App,
    project: &std::path::Path,
    selector: &str,
) -> Result<Vec<(RunRecord, Card)>> {
    let selected = if selector.trim().is_empty() {
        None
    } else {
        Some(pick_session(app, selector.trim(), Some(project))?)
    };
    let selected_session = selected.as_ref().map(session_key);
    let selected_attempt = selected.as_ref().and_then(|run| {
        let value = selector.trim();
        (value.starts_with('A') || value.starts_with('R') || value == run.id)
            .then_some(run.id.as_str())
    });
    let mut pending = Vec::new();
    for run in app.runs.list()?.into_iter().filter(|run| {
        run.project.as_path() == project
            && selected_session.is_none_or(|key| key == session_key(run))
            && selected_attempt.is_none_or(|id| id == run.id)
    }) {
        let Some(card) = run.decision.clone() else {
            continue;
        };
        if app.runs.decision_reply(&run.id)?.is_none() {
            pending.push((run, card));
        }
    }
    Ok(pending)
}

fn decision_request(card: &Card) -> String {
    let text = card.request.as_str().map(str::to_owned).unwrap_or_else(|| {
        serde_json::to_string(&card.request)
            .unwrap_or_else(|_| "request details unavailable".into())
    });
    compact_field(&text, 400)
}

fn parse_decision_reply(action: &str, answer: &str) -> Result<Reply> {
    match action {
        "answer" => Ok(Reply::Answer(answer.to_owned())),
        "approve" => {
            ensure!(answer.is_empty(), "approve does not take text");
            Ok(Reply::Approve)
        }
        "decline" => {
            ensure!(answer.is_empty(), "decline does not take text");
            Ok(Reply::Decline)
        }
        "hold" => {
            ensure!(answer.is_empty(), "hold does not take text");
            Ok(Reply::Hold)
        }
        _ => anyhow::bail!("reply must be answer, approve, decline, or hold"),
    }
}

fn safe_log_summary(row: &Value) -> String {
    let event = row["event"].as_str().unwrap_or("event");
    let data = &row["data"];
    let detail = match event {
        "run_start" => {
            let model = compact_field(data["requested_model"].as_str().unwrap_or(""), 80);
            let protocol = data["protocol"].as_str().unwrap_or("");
            format!("model={model} protocol={protocol}")
        }
        "tool_intent" | "tool_result" => {
            let tool = compact_field(data["name"].as_str().unwrap_or("tool"), 80);
            format!(
                "tool={tool} turn={}",
                data["turn"].as_u64().unwrap_or_default()
            )
        }
        "permission" => format!(
            "tool={} allowed={}",
            compact_field(data["tool"].as_str().unwrap_or("tool"), 80),
            data["allowed"].as_bool().unwrap_or(false)
        ),
        "usage_cost" => match data["estimated_usd"].as_f64() {
            Some(cost) => format!(
                "turn={} estimated=${cost:.6}",
                data["turn"].as_u64().unwrap_or_default()
            ),
            None => format!(
                "turn={} estimate=unavailable",
                data["turn"].as_u64().unwrap_or_default()
            ),
        },
        "rate_limit_wait" => format!(
            "turn={} delay={}ms attempt={}",
            data["turn"].as_u64().unwrap_or_default(),
            data["delay_ms"].as_u64().unwrap_or_default(),
            data["attempt"].as_u64().unwrap_or_default()
        ),
        "run_end" => format!("state={}", data["state"].as_str().unwrap_or("unknown")),
        "decision" => format!(
            "kind={} outcome={}",
            compact_field(data["kind"].as_str().unwrap_or("request"), 60),
            compact_field(data["outcome"].as_str().unwrap_or("pending"), 40)
        ),
        _ => String::new(),
    };
    let label = match event {
        "run_start" => "session_start",
        "run_end" => "session_end",
        other => other,
    };
    if detail.is_empty() {
        compact_field(label, 80)
    } else {
        format!("{label}  {detail}")
    }
}

fn activity_snapshot(app: &App, run: &RunRecord) -> Result<String> {
    let rows = crate::trace::read(&app.runs.trace_path(&run.id)?)?
        .into_iter()
        .filter(|row| row["event"] != "message")
        .collect::<Vec<_>>();
    let start = rows.len().saturating_sub(20);
    let lines = rows[start..]
        .iter()
        .map(|row| {
            format!(
                "{:>8}ms  {}",
                row["elapsed_ms"].as_f64().unwrap_or_default().round() as u64,
                safe_log_summary(row)
            )
        })
        .collect::<Vec<_>>();
    Ok(if lines.is_empty() {
        "No activity events recorded yet".into()
    } else {
        lines.join("\n")
    })
}

fn compact_field(value: &str, max_chars: usize) -> String {
    let clean = sanitize_terminal(value).replace('\n', " ");
    let mut chars = clean.chars();
    let prefix = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn valid_mailbox_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn saved_mcp_servers(app: &App, options: &Options) -> Result<Vec<crate::mcp::Server>> {
    let scope = if let Some(team) = &options.team {
        Some(team.project_id.clone())
    } else {
        registered_project(app, options)?.map(|project| project.id)
    };
    let key = scope.as_deref().unwrap_or("library");
    let path = app.data_dir.join("mcp").join(format!("{key}.json"));
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let registry: crate::mcp::Registry = crate::state::read(&path)?;
    Ok(registry.entries)
}

fn saved_skills(app: &App, options: &Options) -> Result<Vec<crate::skills::Skill>> {
    let project = registered_project(app, options)?;
    let scope = project
        .map(|project| crate::skills::slug(&project.name))
        .unwrap_or_else(|| "global".to_owned());
    let path = app
        .data_dir
        .join("skills")
        .join(scope)
        .join("registry.json");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    crate::state::read(&path)
}

async fn open_inline(
    app: App,
    mut options: Options,
    previous: Option<RunRecord>,
    initial_prompt: Option<String>,
) -> Result<()> {
    let mut history = previous
        .as_ref()
        .filter(|run| run.status != RunStatus::Running)
        .map(|run| app.history(run))
        .transpose()?
        .unwrap_or_default();
    let mut display = Display::new(previous.as_ref());
    if previous.is_none() {
        display.launcher_scope.clone_from(&options.write_scope);
    }
    refresh_saved_decision(&app, &mut display)?;
    display.seed_prompt_history(&history);
    println!(
        "Toolrest  {}  {}",
        sanitize_terminal(&options.workspace.display().to_string()),
        sanitize_terminal(&options.model)
    );
    for (label, text) in &display.rows {
        println!("{}: {}", sanitize_terminal(label), sanitize_terminal(text));
    }
    if let Some((run_id, card)) = &display.pending_decision {
        let session = display.active_session_id.as_deref().unwrap_or(run_id);
        println!(
            "Request for {}: {} in session {} (attempt A{})",
            card.kind.label(),
            decision_request(card),
            compact_field(session, 28),
            display.active_run_number.unwrap_or_default()
        );
    }
    display.rows.clear();
    let mut initial_prompt = initial_prompt;
    loop {
        let input = if let Some(prompt) = initial_prompt.take() {
            prompt
        } else {
            print!("> ");
            io::stdout().flush()?;
            let mut prompt = String::new();
            if io::stdin().read_line(&mut prompt)? == 0 {
                break;
            }
            prompt
        };
        let prompt = input.trim_end();
        if prompt.starts_with('/') {
            match command(&app, &mut options, prompt, &mut history, &mut display) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => display.push("command", format!("{error:#}")),
            }
            for (label, text) in display.rows.drain(..) {
                println!(
                    "{}: {}",
                    sanitize_terminal(&label),
                    sanitize_terminal(&text)
                );
            }
        } else if !prompt.is_empty() {
            if display.observing_run {
                println!(
                    "This session is still active. Use /stop or /pause, or /new to start a separate conversation."
                );
                continue;
            }
            let record = app
                .execute(
                    options.clone(),
                    prompt.to_owned(),
                    history.clone(),
                    async {
                        let _ = tokio::signal::ctrl_c().await;
                    },
                    &mut |event| match event {
                        Event::Started { id, .. } => {
                            if let Ok(run) = app.runs.load(&id) {
                                display.active_run_number = run.number;
                                display.active_session_id = Some(session_key(&run).to_owned());
                            }
                            display.active_run_id = Some(id.clone());
                            options.resumed_from = Some(id);
                        }
                        Event::Text(text) => {
                            print!("{}", sanitize_terminal(&text));
                            let _ = io::stdout().flush();
                        }
                        Event::Tool {
                            name,
                            running: true,
                            ..
                        } => println!("\ntool {}", sanitize_terminal(&name)),
                        Event::Plan(steps) => {
                            for step in &steps {
                                println!(
                                    "{}  {}",
                                    step.status.label(),
                                    sanitize_terminal(&step.task)
                                );
                            }
                            display.plan = steps;
                        }
                        Event::Approval {
                            tool,
                            target,
                            reply,
                        } => {
                            print!(
                                "\nApproval requested: {} {} [y/N] ",
                                sanitize_terminal(&tool),
                                sanitize_terminal(&target)
                            );
                            let _ = io::stdout().flush();
                            let mut answer = String::new();
                            let allow = io::stdin()
                                .read_line(&mut answer)
                                .is_ok_and(|_| answer.trim().eq_ignore_ascii_case("y"));
                            let _ = reply.send(allow);
                        }
                        _ => {}
                    },
                )
                .await?;
            println!();
            options.resumed_from = Some(record.id.clone());
            display.active_run_id = Some(record.id.clone());
            display.active_session_id = Some(session_key(&record).to_owned());
            display.active_run_number = record.number;
            if record.status == RunStatus::Completed {
                history = app.history(&record)?;
                display.seed_prompt_history(&history);
                display.status = "completed".into();
            } else if let Some(error) = &record.error {
                display.status = crate::cli::label(record.status).into();
                eprintln!("{}", sanitize_terminal(error));
            }
            if let Some(card) = &record.decision {
                display.pending_decision = Some((record.id.clone(), card.clone()));
                println!(
                    "Request for {}: {} in session {} (attempt A{}). Use /decide <session-id> answer|approve|decline|hold ...",
                    card.kind.label(),
                    decision_request(card),
                    compact_field(session_key(&record), 28),
                    record.number.unwrap_or_default()
                );
            } else {
                display.pending_decision = None;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_picker_filters_prefixes_and_exposes_session_navigation() {
        let all = command_entries("/", 1);
        assert_eq!(all[0].label, "/help");

        let sessions = command_entries("/sess", 5);
        assert_eq!(sessions[0].label, "/sessions");
        assert_eq!(sessions[1].label, "/session");
        assert!(sessions[0].text.contains("Browse recent sessions"));
        assert!(sessions[1].text.contains("Focus a session"));

        let alias = command_entries("/req", 4);
        assert_eq!(alias[0].label, "/decisions");
        assert!(command_entries("/sessions ", 10).is_empty());
        assert!(command_entries("/run", 4).is_empty());
        assert!(command_entries("/runs", 5).is_empty());
        assert!(command_entries("inspect the repo", 16).is_empty());
        assert!(command_entries("/sess\nmore", 5).is_empty());
    }

    #[test]
    fn tab_completes_canonical_commands_without_dispatching_and_preserves_tail() {
        let mut input = "/se".to_owned();
        let mut cursor = input.len();
        complete_command(&mut input, &mut cursor, 0).unwrap();
        assert_eq!(input, "/sessions");
        assert_eq!(cursor, input.len());
        let suggestions = command_entries(&input, cursor);
        assert_eq!(suggestions[0].label, "/sessions");

        let mut input = "/se --recent".to_owned();
        let mut cursor = 3;
        complete_command(&mut input, &mut cursor, 0).unwrap();
        assert_eq!(input, "/sessions --recent");
        assert_eq!(cursor, "/sessions".len());

        let mut input = "/session".to_owned();
        let mut cursor = input.len();
        complete_command(&mut input, &mut cursor, 0).unwrap();
        assert_eq!(input, "/session ");
        assert_eq!(cursor, input.len());

        let mut hidden_alias = "/run".to_owned();
        let mut cursor = hidden_alias.len();
        assert_eq!(complete_command(&mut hidden_alias, &mut cursor, 0), None);
        assert_eq!(hidden_alias, "/run");
    }

    #[test]
    fn fullscreen_approval_requires_explicit_control_keys() {
        assert_eq!(approval_reply(KeyCode::Char('y'), KeyModifiers::NONE), None);
        assert_eq!(approval_reply(KeyCode::Char('n'), KeyModifiers::NONE), None);
        assert_eq!(
            approval_reply(KeyCode::Char('y'), KeyModifiers::CONTROL),
            Some(true)
        );
        assert_eq!(
            approval_reply(KeyCode::Char('n'), KeyModifiers::CONTROL),
            Some(false)
        );
    }

    #[test]
    fn palette_navigation_completes_the_selected_command_before_submission() {
        let mut display = Display::new(None);
        display.insert("/sess");
        assert!(display.move_command_selection(true));
        assert_eq!(display.command_selection, 1);
        assert!(display.has_partial_command());
        display.complete_selected_command();
        assert_eq!(display.composer, "/session");
        assert_eq!(display.command_selection, 0);
        assert!(!display.has_partial_command());
    }

    fn run_fixture(
        status: RunStatus,
        decision: Option<Card>,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        App,
        RunRecord,
        std::fs::File,
    ) {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        let (mut run, owner) = app
            .runs
            .start(RunRecord::pending(
                workspace.path(),
                "inspect this project",
                "test-model",
                "http://127.0.0.1:8296/v1",
                "low",
            ))
            .unwrap();
        run.status = status;
        run.decision = decision;
        app.runs.save(&run).unwrap();
        (data, workspace, app, run, owner)
    }

    #[test]
    fn log_summaries_never_echo_tool_arguments_or_results() {
        let row = serde_json::json!({
            "event":"tool_result",
            "data":{
                "name":"run_command",
                "turn":2,
                "arguments":"Bearer do-not-print-this",
                "result":{"credential":"also-secret"}
            }
        });
        let summary = safe_log_summary(&row);
        assert!(summary.contains("tool=run_command"));
        assert!(summary.contains("turn=2"));
        assert!(!summary.contains("do-not-print-this"));
        assert!(!summary.contains("also-secret"));
    }

    #[test]
    fn session_focus_restores_saved_write_scope_and_keeps_drafts_separate() {
        let (_data, workspace, app, mut run, _owner) = run_fixture(RunStatus::Completed, None);
        let mut options = app.options(workspace.path().to_owned());
        let mut display = Display::new(None);
        let mut history = Vec::new();
        display.insert("draft for a new conversation");
        run.write_scope = Some("notes.md".into());
        app.runs.save(&run).unwrap();
        focus_record(&app, &mut options, &mut history, &mut display, run.clone()).unwrap();
        assert_eq!(
            options.write_scope.as_deref(),
            Some(std::path::Path::new("notes.md"))
        );
        assert!(display.composer.is_empty());
        display.insert("draft for the saved session");

        command(&app, &mut options, "/new", &mut history, &mut display).unwrap();
        assert!(options.write_scope.is_none());
        assert_eq!(display.composer, "draft for a new conversation");
        focus_record(&app, &mut options, &mut history, &mut display, run).unwrap();
        assert_eq!(display.composer, "draft for the saved session");
    }

    #[test]
    fn paste_normalizes_line_endings_and_preserves_tabs() {
        assert_eq!(clean_paste("one\r\n\ttwo\rthree\0"), "one\n\ttwo\nthree");
    }

    #[test]
    fn mailbox_ids_cannot_escape_the_run_scope() {
        assert!(valid_mailbox_id("r-1234-abcd"));
        assert!(!valid_mailbox_id("../other"));
        assert!(!valid_mailbox_id("run\nother"));
        assert!(!valid_mailbox_id(""));
    }

    #[test]
    fn busy_shell_accepts_run_controls_and_request_resolution_only() {
        assert!(busy_command("/stop"));
        assert!(busy_command("/decisions"));
        assert!(busy_command("/decide A3 decline"));
        assert!(busy_command("/decide R3 decline"));
        assert!(!busy_command("/open R3"));
        assert!(!busy_command("/new"));
    }

    #[test]
    fn decision_reply_parser_requires_text_only_for_answers() {
        assert_eq!(
            parse_decision_reply("answer", "Use the existing interface").unwrap(),
            Reply::Answer("Use the existing interface".into())
        );
        assert_eq!(parse_decision_reply("approve", "").unwrap(), Reply::Approve);
        assert!(parse_decision_reply("approve", "extra").is_err());
        assert!(parse_decision_reply("unknown", "").is_err());
    }

    #[test]
    fn decision_request_display_strips_terminal_controls_and_bounds_long_text() {
        let card = Card {
            kind: crate::decisions::Kind::Question,
            request: serde_json::json!(format!("which option?\x1b[2J{}", "x".repeat(600))),
            tool_call_id: None,
        };
        let text = decision_request(&card);
        assert!(!text.contains('\x1b'));
        assert!(text.chars().count() <= 401);
    }

    #[test]
    fn session_switching_focuses_live_sessions_without_resuming_them() {
        let (_data, workspace, app, run, _owner) = run_fixture(RunStatus::Running, None);
        let mut options = app.options(workspace.path().to_path_buf());
        let mut history = Vec::new();
        let mut display = Display::new(None);

        command(
            &app,
            &mut options,
            &format!("/session {}", session_key(&run)),
            &mut history,
            &mut display,
        )
        .unwrap();

        assert!(display.observing_run);
        assert_eq!(display.active_run_id.as_deref(), Some(run.id.as_str()));
        assert_eq!(
            display.active_session_id.as_deref(),
            Some(session_key(&run))
        );
        assert_eq!(options.resumed_from.as_deref(), Some(run.id.as_str()));
        assert!(command(&app, &mut options, "/open R1", &mut history, &mut display).is_err());

        // Legacy command and attempt-reference aliases remain available.
        command(&app, &mut options, "/run R1", &mut history, &mut display).unwrap();
        assert_eq!(display.active_run_id.as_deref(), Some(run.id.as_str()));
    }

    #[test]
    fn sessions_group_continued_attempts_and_focus_the_latest_attempt() {
        let (_data, workspace, app, first, _owner) = run_fixture(RunStatus::Completed, None);
        let mut next = RunRecord::pending(
            workspace.path(),
            "continue this conversation",
            "test-model",
            "http://127.0.0.1:8296/v1",
            "low",
        );
        next.resumed_from = Some(first.id.clone());
        let (mut latest, owner) = app.runs.start(next).unwrap();
        latest.status = RunStatus::Completed;
        app.runs.save(&latest).unwrap();

        let selected = pick_session(&app, &first.id, Some(workspace.path())).unwrap();
        assert_eq!(selected.id, latest.id);

        let mut options = app.options(workspace.path().to_path_buf());
        let mut history = Vec::new();
        let mut display = Display::new(None);
        command(&app, &mut options, "/sessions", &mut history, &mut display).unwrap();
        let text = &display.rows.last().unwrap().1;
        assert!(text.contains(&format!(
            "session {}  latest attempt A2 · 2 attempts",
            first.id
        )));
        assert_eq!(text.matches(&format!("session {}", first.id)).count(), 1);
        command(
            &app,
            &mut options,
            &format!("/session {}", first.id),
            &mut history,
            &mut display,
        )
        .unwrap();
        assert_eq!(display.active_run_id.as_deref(), Some(latest.id.as_str()));
        drop(owner);
    }

    #[test]
    fn run_controls_and_saved_decisions_use_the_run_store() {
        let (_data, workspace, app, run, _owner) = run_fixture(RunStatus::Running, None);
        let mut options = app.options(workspace.path().to_path_buf());
        let mut history = Vec::new();
        let mut display = Display::new(Some(&run));

        command(&app, &mut options, "/stop", &mut history, &mut display).unwrap();
        let control: Control =
            crate::state::read(&app.runs.directory(&run.id).unwrap().join("control.json")).unwrap();
        assert_eq!(control, Control::Stop);

        let card = Card {
            kind: crate::decisions::Kind::Question,
            request: serde_json::json!("Should the old interface remain supported?"),
            tool_call_id: None,
        };
        let (_data, workspace, app, run, _owner) = run_fixture(RunStatus::Paused, Some(card));
        let mut options = app.options(workspace.path().to_path_buf());
        let mut history = Vec::new();
        let mut display = Display::new(Some(&run));

        command(&app, &mut options, "/decisions", &mut history, &mut display).unwrap();
        assert!(
            display
                .rows
                .last()
                .unwrap()
                .1
                .contains("Should the old interface")
        );
        command(
            &app,
            &mut options,
            "/decide A1 answer Keep it supported",
            &mut history,
            &mut display,
        )
        .unwrap();
        assert_eq!(
            app.runs.decision_reply(&run.id).unwrap(),
            Some(Reply::Answer("Keep it supported".into()))
        );
    }

    #[test]
    fn save_project_promotes_only_a_completed_quick_chat() {
        let (_data, workspace, app, run, _owner) = run_fixture(RunStatus::Completed, None);
        let mut options = app.options(workspace.path().to_path_buf());
        options.resumed_from = Some(run.id.clone());
        let mut history = Vec::new();
        let mut display = Display::new(Some(&run));

        command(
            &app,
            &mut options,
            "/save-project Harness demo",
            &mut history,
            &mut display,
        )
        .unwrap();

        let project = app.projects.find(None, workspace.path()).unwrap().unwrap();
        assert_eq!(project.name, "Harness demo");
        assert_eq!(options.project_scope.as_deref(), Some(project.id.as_str()));
    }
}
