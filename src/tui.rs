use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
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

use crate::agent::{ApprovalPrompt, Event, Options, PlanStep};
use crate::app::App;
use crate::decisions::{ApprovalChoice, Card, Reply};
use crate::run_store::{Control, Outcome, RunRecord, RunStatus};
use crate::theme::Theme;
use crate::tui_view::{
    Entry, InfoContent, PanelView, ScrollLimit, TeamView, View, WORKSPACE_SHORTCUTS, draw,
    sanitize_terminal,
};

mod catalog;
mod local_shell;
mod metrics;
pub(crate) mod model_picker;
pub(crate) mod session_menu;
mod sidebar;
use session_menu::{MenuAction, SessionMenu};
use sidebar::SidebarState;

struct CommandSpec {
    command: &'static str,
    usage: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
}

/// Reasoning levels accepted by `/effort` even when a model does not list them.
const KNOWN_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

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
        description: "Search models for the next message (F2)",
        aliases: &[],
    },
    CommandSpec {
        command: "/team",
        usage: "/team [role]",
        description: "Browse team roles and recent worker activity (Ctrl+T)",
        aliases: &[],
    },
    CommandSpec {
        command: "/swarm",
        usage: "/swarm [on|off|<max helpers>]",
        description: "Fan work out to as many parallel helpers as the task can use (F5)",
        aliases: &[],
    },
    CommandSpec {
        command: "/sidebar",
        usage: "/sidebar",
        description: "Toggle the task sidebar (Ctrl+B; F4 to focus)",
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
        command: "/diff",
        usage: "/diff",
        description: "Review file edits made in this session",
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
        usage: "/approvals [session-id | clear session | clear project]",
        description: "Inspect approvals or clear remembered choices",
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
        usage: "/mode [read-only|ask|auto|yolo]",
        description: "Inspect or change session permissions",
        aliases: &[],
    },
    CommandSpec {
        command: "/effort",
        usage: "/effort [level]",
        description: "Choose reasoning effort for the next message (F3)",
        aliases: &[],
    },
    CommandSpec {
        command: "/intro",
        usage: "/intro",
        description: "Replay the Rydex opening",
        aliases: &[],
    },
    CommandSpec {
        command: "/theme",
        usage: "/theme [name]",
        description: "List accent colors or preview one",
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

pub(crate) fn command_guide() -> impl Iterator<Item = (&'static str, &'static str)> {
    COMMANDS
        .iter()
        .map(|command| (command.usage, command.description))
}

pub(crate) fn draft_command_usage(input: &str) -> Option<&'static str> {
    if !input.starts_with('/') {
        return None;
    }
    let (token, _) = input.split_once(char::is_whitespace)?;
    if token.eq_ignore_ascii_case("/open") {
        return Some("/open <session-id|A<n>>");
    }
    COMMANDS.iter().find_map(|spec| {
        let matches = spec.command.eq_ignore_ascii_case(token)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(token));
        (matches && spec.usage != spec.command).then_some(spec.usage)
    })
}

fn command_help() -> String {
    command_guide()
        .map(|(usage, description)| format!("{usage:<36} {description}"))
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

fn legacy_session_command(token: &str) -> bool {
    matches!(token, "/run" | "/runs" | "/focus")
}

fn command_palette_open(input: &str, cursor: usize, approval_pending: bool) -> bool {
    !approval_pending
        && command_token(input, cursor).is_some_and(|(token, _)| !legacy_session_command(token))
}

fn command_accepts_arguments(command: &CommandSpec) -> bool {
    command
        .usage
        .split_whitespace()
        .any(|argument| argument.starts_with('[') || argument.starts_with('<'))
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
    if tail_is_empty && (exact_canonical || exact_alias || command_accepts_arguments(selected)) {
        input.insert(*cursor, ' ');
        *cursor += 1;
    }
    Some(selected.command)
}

fn approval_reply(
    code: KeyCode,
    modifiers: KeyModifiers,
    choice: Option<ApprovalChoice>,
) -> Option<ApprovalChoice> {
    if code == KeyCode::Enter && modifiers.is_empty() {
        return choice;
    }
    if modifiers != KeyModifiers::CONTROL {
        return None;
    }
    match code {
        KeyCode::Char('y' | 'Y') => Some(ApprovalChoice::Once),
        KeyCode::Char('n' | 'N') => Some(ApprovalChoice::Deny),
        _ => None,
    }
}

fn select_approval(
    code: KeyCode,
    current: Option<ApprovalChoice>,
    offers: impl Fn(ApprovalChoice) -> bool,
) -> Option<ApprovalChoice> {
    let all = ApprovalChoice::ALL;
    if let KeyCode::Char(digit @ '1'..='4') = code {
        let selected = all[digit as usize - '1' as usize];
        return if offers(selected) {
            Some(selected)
        } else {
            current
        };
    }
    let available: Vec<_> = all.into_iter().filter(|v| offers(*v)).collect();
    if available.is_empty() {
        return None;
    }
    let position = available.iter().position(|v| Some(*v) == current);
    let n = available.len();
    let position = match code {
        KeyCode::Down => position.map_or(0, |i| (i + 1) % n),
        KeyCode::Up => position.map_or(n - 1, |i| (i + n - 1) % n),
        _ => return current,
    };
    Some(available[position])
}

enum Update {
    Part(Event),
    Done(Box<Result<RunRecord>>),
}

struct TeamMenu {
    roles: Vec<crate::team::Role>,
    reports: Vec<RunRecord>,
    lead: String,
    enabled: bool,
    selected: usize,
    scroll: u16,
    delegated: bool,
}

#[derive(Clone, Copy)]
enum InfoPane {
    Keys,
    Plan,
    Activity,
    Changes,
}

enum Panel {
    Team(TeamMenu),
    Sessions(SessionMenu),
    Model(model_picker::ModelPicker),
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
            enabled: options.delegation_mode == crate::agent::DelegationMode::Team,
            selected: 0,
            scroll: 0,
            delegated: false,
        };
        menu.refresh(app, attempt)?;
        Ok(menu)
    }

    fn refresh(&mut self, app: &App, attempt: Option<&str>) -> Result<()> {
        let runs = match attempt.filter(|_| self.roles.len() > 1) {
            Some(parent) => app.runs.reports_for(parent)?,
            None => Vec::new(),
        };
        self.refresh_from_runs(&runs, attempt);
        Ok(())
    }

    fn refresh_from_runs(&mut self, runs: &[RunRecord], attempt: Option<&str>) {
        self.reports = if let Some(attempt) = attempt.filter(|_| self.roles.len() > 1) {
            runs.iter()
                .filter(|record| record.team_run_id.as_deref() == Some(attempt))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.delegated = self.enabled || !self.reports.is_empty();
    }

    /// Whether the lead has configured direct reports, not only built-in helpers.
    fn has_configured_reports(&self) -> bool {
        self.roles
            .iter()
            .any(|role| role.slug != self.lead && !crate::workers::helpers::is_reserved(&role.slug))
    }

    fn report(&self, slug: &str) -> Option<&RunRecord> {
        self.reports
            .iter()
            .filter(|record| record.role.as_deref() == Some(slug))
            .max_by_key(|record| (record.status == RunStatus::Running, record.updated_ms))
    }

    fn latest_report(&self) -> Option<(&crate::team::Role, &RunRecord)> {
        self.roles
            .iter()
            .filter_map(|role| self.report(&role.slug).map(|report| (role, report)))
            .max_by_key(|(_, report)| report.updated_ms)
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
                    self.report(&role.slug).map_or(
                        if crate::workers::helpers::is_reserved(&role.slug) {
                            "on demand"
                        } else {
                            "configured"
                        },
                        |run| crate::cli::label(run.status),
                    )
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
        let helper = crate::workers::helpers::is_reserved(&role.slug);
        let status = if lead {
            lead_status
        } else {
            report.map_or(if helper { "on demand" } else { "configured" }, |record| {
                crate::cli::label(record.status)
            })
        };
        let mut details = format!(
            "{} - {}\nRole    {} ({})\n\nStatus  {status}\nModel   {model}\nEffort  {effort}\nAccess  {}",
            crate::brand::NAME,
            if lead && self.has_configured_reports() {
                "team lead"
            } else if lead {
                "assistant"
            } else if helper {
                "built-in helper"
            } else {
                "team role"
            },
            role.name,
            role.slug,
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
            let manager = self
                .roles
                .iter()
                .find(|candidate| candidate.slug == *manager)
                .map_or(manager.as_str(), |candidate| candidate.name.as_str());
            details.push_str(&format!("\nReports to  {manager}"));
        }
        if let Some(attempt) = report.and_then(|run| run.number) {
            details.push_str(&format!("\nAttempt  A{attempt}"));
        }
        if !role.instructions.trim().is_empty() {
            details.push_str("\n\nInstructions\n");
            details.push_str(role.instructions.trim());
        }
        details.push_str("\n\nRecent activity\n");
        let activity = if lead {
            self.latest_report()
        } else {
            report.map(|report| (role, report))
        };
        if let Some((activity_role, report)) = activity {
            if lead {
                details.push_str(&format!("{} - ", activity_role.name));
            }
            details.push_str(crate::cli::label(report.status));
            details.push_str(&format!(" - {}\n", age_label(report.updated_ms)));
            if !report.prompt.trim().is_empty() {
                details.push_str("Task  ");
                details.push_str(&activity_summary(&report.prompt, 120));
                details.push('\n');
            }
            if let Some(error) = report
                .error
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                details.push_str("Issue  ");
                details.push_str(&activity_summary(error, 120));
            } else if let Some(answer) = report
                .answer
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                details.push_str("Result  ");
                details.push_str(&activity_summary(answer, 120));
            } else if report.decision.is_some() {
                details.push_str("Waiting for a decision.");
            }
        } else if lead {
            details.push_str("No worker activity in this session yet.");
        } else {
            details.push_str("No recent activity for this role.");
        }
        details
    }
}

fn age_label(updated_ms: u64) -> String {
    let seconds = crate::run_store::now_ms().saturating_sub(updated_ms) / 1_000;
    match seconds {
        0..=4 => "just now".into(),
        5..=59 => "less than a minute ago".into(),
        60..=3_599 => format!("{}m ago", seconds / 60),
        3_600..=86_399 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

fn activity_summary(text: &str, max_chars: usize) -> String {
    let mut summary = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let separator = usize::from(!summary.is_empty());
        let word_len = word.chars().count();
        if used + separator + word_len <= max_chars {
            if separator != 0 {
                summary.push(' ');
                used += 1;
            }
            summary.push_str(word);
            used += word_len;
            continue;
        }

        if used + separator < max_chars {
            if separator != 0 {
                summary.push(' ');
                used += 1;
            }
            let remaining = max_chars.saturating_sub(used + 1);
            summary.extend(word.chars().take(remaining));
        }
        if max_chars > 0 {
            if summary.chars().count() >= max_chars {
                summary.pop();
            }
            summary.push('…');
        }
        break;
    }
    summary
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayMode {
    Color,
    Plain,
    Inline,
}

struct Display {
    rows: Vec<(String, String)>,
    activity_details: Vec<String>,
    pending_blocked_tool_failures: usize,
    active_team_roles: std::collections::BTreeSet<String>,
    team_monitor: bool,
    sidebar: SidebarState,
    plan: Vec<PlanStep>,
    composer: String,
    cursor: usize,
    status: String,
    attempt_started_ms: Option<u64>,
    active_run_id: Option<String>,
    active_session_id: Option<String>,
    active_run_number: Option<u64>,
    observing_run: bool,
    transcript_scroll_limit: usize,
    transcript_scroll_top: Option<usize>,
    current_answer: Option<usize>,
    prompt_history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    pending_approval: Option<ApprovalPrompt>,
    approval_choice: Option<ApprovalChoice>,
    approval_scroll: u16,
    pending_decision: Option<(String, Card)>,
    history_unavailable: bool,
    command_selection: usize,
    panel: Option<Panel>,
    catalog: catalog::Catalog,
    drafts: BTreeMap<Option<String>, (String, usize)>,
    launcher_scope: Option<std::path::PathBuf>,
    mode: DisplayMode,
    metrics: Option<crate::model::TurnMetrics>,
    /// Output tokens reported for finished model turns of the current reply.
    reply_tokens: u64,
    /// Characters streamed since the last reported turn, for a live estimate.
    streamed_chars: u64,
    running_route: Option<(String, String)>,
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
            activity_details: Vec::new(),
            pending_blocked_tool_failures: 0,
            active_team_roles: std::collections::BTreeSet::new(),
            team_monitor: false,
            sidebar: SidebarState::default(),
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
            transcript_scroll_limit: 0,
            transcript_scroll_top: None,
            current_answer: None,
            prompt_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            pending_approval: None,
            approval_choice: None,
            approval_scroll: 0,
            pending_decision: None,
            history_unavailable: false,
            command_selection: 0,
            panel: None,
            catalog: catalog::Catalog::default(),
            drafts: BTreeMap::new(),
            launcher_scope: None,
            mode: DisplayMode::Color,
            metrics: None,
            reply_tokens: 0,
            streamed_chars: 0,
            running_route: previous
                .filter(|r| r.status == RunStatus::Running)
                .map(|r| (r.model.clone(), r.effort.clone())),
        };
        if let Some(run) = previous {
            display.push("you", run.prompt.clone());
            if let Some(answer) = &run.answer {
                display.push("assistant", answer.clone());
            }
            if let Some(error) = &run.error {
                if run.outcome == Some(Outcome::Blocked) {
                    display.push("blocked", blocked_notice(error));
                    display.add_blocked_detail(error);
                } else {
                    display.push("error", error.clone());
                }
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

    /// Resolve the highlighted token before the ordinary Enter handler dispatches
    /// it. Return false while the user still needs to edit the draft.
    fn prepare_submission(&mut self) -> bool {
        if !self.composer.starts_with('/') {
            return true;
        }
        let end = self
            .composer
            .find(char::is_whitespace)
            .unwrap_or(self.composer.len());
        let token = &self.composer[..end];
        let arg_count = self.composer[end..].split_whitespace().count();
        let choosing = command_token(&self.composer, self.cursor).is_some();
        let (name, required, confirm_prefix) = if legacy_session_command(token) {
            (token.to_owned(), usize::from(token != "/runs"), false)
        } else {
            let matches = matching_commands(token);
            let choice = if choosing {
                matches.get(self.command_selection)
            } else {
                matches.iter().find(|spec| {
                    spec.command.eq_ignore_ascii_case(token)
                        || spec
                            .aliases
                            .iter()
                            .any(|alias| alias.eq_ignore_ascii_case(token))
                })
            };
            let Some(spec) = choice else { return false };
            let exact_alias = spec
                .aliases
                .iter()
                .find(|alias| alias.eq_ignore_ascii_case(token));
            let name = exact_alias.copied().unwrap_or(spec.command);
            let required = if name == "/open" {
                1
            } else {
                spec.usage
                    .split_whitespace()
                    .filter(|arg| arg.starts_with('<'))
                    .count()
            };
            let confirm_prefix =
                !name.eq_ignore_ascii_case(token) && matches!(name, "/quit" | "/stop" | "/pause");
            (name.to_owned(), required, confirm_prefix)
        };
        if token != name {
            self.composer.replace_range(..end, &name);
            self.cursor = name.len();
        }
        self.command_selection = 0;
        if arg_count < required && self.composer.len() == name.len() {
            self.composer.push(' ');
            self.cursor = self.composer.len();
        }
        arg_count >= required && !confirm_prefix
    }

    fn route_queued(&self, options: &Options) -> bool {
        self.running_route
            .as_ref()
            .is_some_and(|(model, effort)| model != &options.model || effort != &options.effort)
    }

    fn open_model_picker(
        &mut self,
        app: &App,
        options: &Options,
        focus: model_picker::PickerFocus,
    ) {
        let _ = app;
        let connection = options.connection_id.clone().or_else(|| {
            reqwest::Url::parse(&options.base_url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
        });
        self.catalog.select(options, true);
        let mut picker = model_picker::ModelPicker::open(
            &options.model,
            &options.effort,
            options.protocol,
            connection,
            focus,
        );
        picker.set_catalog(&self.catalog.models, self.catalog.state());
        if options.delegation_mode != crate::agent::DelegationMode::Single
            && options.team_run_id.is_none()
        {
            picker.offer_swarm(options.swarm);
        }
        self.panel = Some(Panel::Model(picker));
    }

    fn refresh_picker(&mut self) {
        if let Some(Panel::Model(picker)) = &mut self.panel {
            picker.set_catalog(&self.catalog.models, self.catalog.state());
        }
    }

    /// Apply a model/effort choice to the next message and say exactly when it
    /// takes effect. The draft in the composer is never touched.
    fn apply_route(
        &mut self,
        app: &App,
        options: &mut Options,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let before = (options.model.clone(), options.effort.clone());
        // A typed level must be one this model offers or a known level; a
        // typo such as `hihg` must not be saved and sent to the provider.
        let target_model = model.map_or(options.model.as_str(), str::trim);
        let offered = self.offered_efforts(options, target_model);
        let mut caveat = None;
        if let Some(level) = effort.map(|e| e.trim().to_ascii_lowercase()) {
            if !offered.contains(&level) {
                ensure!(
                    KNOWN_EFFORTS.contains(&level.as_str()),
                    "Unknown effort “{}”. Choose one of: {}.",
                    sanitize_terminal(&level),
                    offered.join(", ")
                );
                caveat = Some(format!(
                    "{level} is not listed for {target_model}; the provider may reject it."
                ));
            }
        } else if model.is_some() && !offered.contains(&options.effort) {
            caveat = Some(format!(
                "{} effort is not listed for {target_model} (offers {}). Use F3 to change it.",
                options.effort,
                offered.join(", ")
            ));
        }
        let selection = app.select_route(options, model, effort)?;
        let after = (selection.model.clone(), selection.effort.clone());
        if before.0 != options.model && self.running_route.is_none() {
            // Metrics belong to the model that produced them; a running reply
            // keeps reporting its own until it finishes.
            self.metrics = None;
        }
        let route = format!("{} · {} effort", selection.model, selection.effort);
        let mut text = match &self.running_route {
            _ if before == after => format!("Already using {route}."),
            Some(running) if *running == after => {
                format!("Back to {route}; nothing changes after the current reply.")
            }
            Some((model, effort)) => {
                format!("Next message: {route}. The current reply finishes on {model} · {effort}.")
            }
            None => format!("Next message: {route}."),
        };
        if before != after && selection.saved_to_session.is_some() {
            text.push_str(" Saved for this session.");
        }
        if let Some(caveat) = caveat {
            text.push(' ');
            text.push_str(&caveat);
        }
        self.note_route(text);
        Ok(())
    }

    /// Effort levels the catalog advertises for `model`, else the protocol's
    /// defaults. The active effort is always offered for the active model.
    fn offered_efforts(&self, options: &Options, model: &str) -> Vec<String> {
        let mut offered = self
            .catalog
            .entry(options, model)
            .and_then(|entry| entry.effort_levels.clone())
            .unwrap_or_else(|| {
                model_picker::default_efforts(options.protocol)
                    .iter()
                    .map(|level| (*level).to_owned())
                    .collect()
            });
        if model == options.model && !offered.contains(&options.effort) {
            offered.push(options.effort.clone());
        }
        offered
    }

    /// Show a route confirmation at the end of the conversation, replacing an
    /// immediately preceding one so repeated changes don't pile up.
    fn note_route(&mut self, text: String) {
        match self.rows.last_mut() {
            Some((label, current)) if label == "model" => *current = text,
            _ => self.push("model", text),
        }
    }

    fn open_team(&mut self, app: &App, options: &Options) {
        match TeamMenu::open(app, options, self.active_run_id.as_deref()) {
            Ok(menu) => self.panel = Some(Panel::Team(menu)),
            Err(error) => self.push("team", format!("{error:#}")),
        }
    }

    fn open_selected_sidebar_role(&mut self, app: &App, options: &Options) {
        let selected = self.sidebar.focused_task_slug().map(str::to_owned);
        self.sidebar.leave_focus();
        self.open_team(app, options);
        if let (Some(selected), Some(Panel::Team(menu))) = (selected, &mut self.panel)
            && let Some(index) = menu.roles.iter().position(|role| role.slug == selected)
        {
            menu.selected = index;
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
        if let Some(Panel::Model(picker)) = &mut self.panel {
            match picker.key(key) {
                model_picker::PickerAction::Stay => {}
                model_picker::PickerAction::Close => self.panel = None,
                model_picker::PickerAction::Apply {
                    model,
                    effort,
                    swarm,
                } => {
                    self.panel = None;
                    if let Some(on) = swarm.filter(|on| *on != options.swarm) {
                        let note = set_swarm(options, on);
                        self.rows.retain(|(label, _)| label != "swarm");
                        self.push("swarm", note);
                    }
                    if let Err(error) = self.apply_route(app, options, Some(&model), Some(&effort))
                    {
                        self.push("model", format!("{error:#}"));
                    }
                }
            }
            return;
        }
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
            Some(Panel::Model(_)) | None => MenuAction::Stay,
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
        self.panel = Some(Panel::Info {
            page,
            scroll: if matches!(page, InfoPane::Activity) {
                u16::MAX
            } else {
                0
            },
        });
    }

    fn activity(&self) -> String {
        let mut lines = self
            .rows
            .iter()
            .filter(|(label, _)| {
                matches!(
                    label.as_str(),
                    "tool" | "approval" | "decision" | "activity snapshot"
                )
            })
            .map(|(label, text)| format!("{label}  {text}"))
            .collect::<Vec<_>>();
        lines.extend(self.activity_details.iter().cloned());
        if lines.is_empty() {
            lines.push("Tool calls and decisions appear here as the session progresses.".into());
        }
        lines.join("\n")
    }

    fn add_blocked_detail(&mut self, error: &str) {
        if !error.trim().is_empty() {
            self.activity_details
                .push(format!("Full blocked reason\n{error}"));
        }
    }

    fn settle_blocked_tool_failures(&mut self, blocked: bool) {
        let pending = std::mem::take(&mut self.pending_blocked_tool_failures);
        if !blocked {
            for _ in 0..pending {
                self.push("tool", "mark_blocked failed");
            }
        }
    }

    fn switch_to(&mut self, mut next: Self) {
        next.launcher_scope.clone_from(&self.launcher_scope);
        next.mode = self.mode;
        next.sidebar.inherit_preference(&self.sidebar);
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

    fn restore_transcript(&mut self, app: &App, current: &RunRecord, options: &Options) {
        self.metrics = app.runs.trace_path(&current.id).ok().and_then(|path| {
            crate::trace::latest_metrics(&path, current.protocol)
                .ok()
                .flatten()
        });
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
        self.plan = sidebar::restored_plan(app, current).unwrap_or_default();
        self.sidebar.auto_open_for_plan(&self.plan);
        self.rows.retain(|(label, text)| match label.as_str() {
            "you" | "assistant" | "diff" => false,
            "error" => !attempts.iter().any(|run| {
                run.error
                    .as_deref()
                    .is_some_and(|error| is_attempt_error_row(text, error))
            }),
            "blocked" => !attempts.iter().any(|run| {
                run.outcome == Some(Outcome::Blocked)
                    && run
                        .error
                        .as_deref()
                        .is_some_and(|error| text.as_str() == blocked_notice(error))
            }),
            _ => true,
        });
        self.activity_details.clear();
        self.prompt_history.clear();
        let mut rows = Vec::new();
        for run in attempts.into_iter().rev() {
            self.remember_prompt(&run.prompt);
            rows.push(("you".to_owned(), run.prompt));
            if let Ok(patches) = app
                .runs
                .trace_path(&run.id)
                .and_then(|path| crate::trace::file_patches(&path))
            {
                rows.extend(patches.into_iter().map(|patch| ("diff".to_owned(), patch)));
            }
            if let Some(answer) = run.answer {
                rows.push(("assistant".to_owned(), answer));
            }
            if let Some(error) = run.error {
                if run.outcome == Some(Outcome::Blocked) {
                    rows.push(("blocked".to_owned(), blocked_notice(&error)));
                    self.add_blocked_detail(&error);
                } else {
                    let current_failed_attempt =
                        run.id == current.id && run.status == RunStatus::Failed;
                    rows.push((
                        "error".to_owned(),
                        failure_message(
                            &error,
                            options,
                            current_failed_attempt,
                            self.mode != DisplayMode::Inline,
                        ),
                    ));
                }
            }
        }
        self.rows.splice(..0, rows);
    }

    /// Tokens generated so far in the current reply: reported counts for
    /// finished turns plus a rough estimate for the turn still streaming.
    fn reply_output_tokens(&self) -> Option<u64> {
        let total = self
            .reply_tokens
            .saturating_add(self.streamed_chars.div_ceil(4));
        (total > 0).then_some(total)
    }

    fn attempt_started(&mut self) {
        self.plan.clear();
        self.reply_tokens = 0;
        self.streamed_chars = 0;
        self.pending_blocked_tool_failures = 0;
        self.active_team_roles.clear();
        self.team_monitor = false;
        self.sidebar.clear_attempt();
        self.current_answer = None;
        self.status = "working".into();
        for (label, text) in &mut self.rows {
            if label == "error"
                && let Some(index) = text.find("\n\nSend a follow-up to continue.")
            {
                text.truncate(index);
            }
        }
    }

    fn refresh_active_team_roles(&mut self, app: &App, options: &Options) -> Result<bool> {
        let Some(attempt) = self.active_run_id.as_deref() else {
            let changed = !self.active_team_roles.is_empty() || self.sidebar.has_tasks();
            self.active_team_roles.clear();
            self.sidebar.clear_attempt();
            return Ok(changed);
        };
        if !self.sidebar.refresh_due(attempt, Instant::now()) {
            return Ok(false);
        }

        let reports = app.runs.reports_for(attempt)?;
        let roles = reports
            .iter()
            .filter_map(|run| run.role.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let roles_changed = roles != self.active_team_roles;
        self.active_team_roles = roles;

        let role_definitions = if let Some(team) = &options.team {
            team.roster.as_slice().to_vec()
        } else if !reports.is_empty() {
            project_roles(app, options)?
        } else {
            Vec::new()
        };
        let lead_slug = options
            .team
            .as_ref()
            .map(|team| team.lead_slug.as_str())
            .or(options.role_slug.as_deref());
        // Delegated work cannot continue once the lead attempt has ended.
        let lead_finished = !reports.is_empty()
            && app
                .runs
                .load(attempt)
                .is_ok_and(|lead| !matches!(lead.status, RunStatus::Running | RunStatus::Paused));
        let tasks_changed = self.sidebar.refresh_from_runs(
            &reports,
            attempt,
            &role_definitions,
            lead_slug,
            lead_finished,
        );
        if let Some(Panel::Team(menu)) = &mut self.panel {
            menu.refresh_from_runs(&reports, Some(attempt));
        }
        let tasks_changed = self.sidebar.refresh_activity(app) || tasks_changed;
        Ok(roles_changed || tasks_changed)
    }

    fn toggle_sidebar(&mut self, app: &App, options: &Options) -> Result<()> {
        self.sidebar.toggle();
        if self.sidebar.visible() {
            self.refresh_active_team_roles(app, options)?;
        }
        Ok(())
    }

    fn push(&mut self, label: &str, text: impl Into<String>) {
        self.rows.push((label.to_owned(), text.into()));
    }

    fn transcript_scroll(&self) -> Option<u16> {
        self.transcript_scroll_top
            .map(|top| top.min(usize::from(u16::MAX)) as u16)
    }

    fn remember_transcript_scroll_limit(&mut self, limit: u16) {
        self.transcript_scroll_limit = usize::from(limit);
    }

    fn page_transcript(&mut self, down: bool) {
        let limit = self.transcript_scroll_limit;
        let current = self.transcript_scroll_top.unwrap_or(limit).min(limit);
        let next = if down {
            current.saturating_add(5).min(limit)
        } else {
            current.saturating_sub(5)
        };
        self.transcript_scroll_top = (next < limit).then_some(next);
    }

    fn follow_transcript(&mut self) {
        self.transcript_scroll_top = None;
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

    /// Hand an unsent message back to the composer, ahead of any newer draft.
    fn restore_draft(&mut self, text: &str) {
        if self.composer.trim().is_empty() {
            self.composer = text.to_owned();
        } else {
            self.composer = format!("{text}\n{}", self.composer);
        }
        self.cursor = self.composer.len();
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
            Event::Steered(note) => {
                // The queued message has reached the agent: it is now a turn.
                if let Some(index) = self.rows.iter().position(|(label, _)| label == "queued") {
                    self.rows.remove(index);
                }
                self.current_answer = None;
                self.push("you", note);
            }
            Event::Metrics(metrics) => {
                let estimate = self.streamed_chars.div_ceil(4);
                self.reply_tokens = self
                    .reply_tokens
                    .saturating_add(metrics.output_tokens.unwrap_or(estimate));
                self.streamed_chars = 0;
                self.metrics = Some(metrics);
            }
            Event::Text(text) => {
                self.streamed_chars = self
                    .streamed_chars
                    .saturating_add(text.chars().count() as u64);
                let index = if let Some(index) = self.current_answer {
                    index
                } else {
                    self.push("assistant", "");
                    let index = self.rows.len() - 1;
                    self.current_answer = Some(index);
                    index
                };
                self.rows[index].1.push_str(&text);
                if !text.trim().is_empty() {
                    self.status = "responding".into();
                }
            }
            Event::Tool { name, running, ok } => {
                self.current_answer = None;
                if !running
                    && ok
                    && matches!(name.as_str(), "activate_team" | "delegate" | "spawn_report")
                {
                    self.team_monitor = true;
                }
                if !running && ok && matches!(name.as_str(), "delegate" | "spawn_report") {
                    self.sidebar.auto_open_for_delegation();
                }
                self.status = if running {
                    match name.as_str() {
                        "read_file" => "reading file".into(),
                        "list_dir" => "listing files".into(),
                        "grep" => "searching code".into(),
                        "glob" => "finding files".into(),
                        "git_changes" => "reviewing changes".into(),
                        "delegate" => "starting helpers".into(),
                        "wait_report" => "waiting for helpers".into(),
                        "edit_file" => "editing file".into(),
                        "write_file" => "writing file".into(),
                        "run_check" => "checking project".into(),
                        "bash" => "running command".into(),
                        "update_plan" => "updating plan".into(),
                        _ => format!("using {name}"),
                    }
                } else {
                    "working".into()
                };
                if !running {
                    if name == "mark_blocked" && !ok {
                        self.pending_blocked_tool_failures += 1;
                    } else if name == "bash" && ok {
                        // The `Event::Shell` that follows records the command.
                    } else {
                        self.push(
                            "tool",
                            format!("{name} {}", if ok { "completed" } else { "failed" }),
                        );
                    }
                }
            }
            Event::Shell {
                command,
                running,
                exit_code,
                timed_out,
            } => {
                self.current_answer = None;
                // One line of terminal-safe text, however the model wrote it.
                let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
                if running {
                    self.status = format!("running `{}`", compact_field(&command, 60));
                } else {
                    self.status = "working".into();
                    let outcome = crate::agent::shell_outcome(exit_code, timed_out);
                    self.push(
                        "shell",
                        format!("{}\n{outcome}", compact_field(&command, 160)),
                    );
                }
            }
            Event::Review(message) => {
                self.current_answer = None;
                self.status = message.to_lowercase();
                self.push("Review", message);
            }
            Event::CheckResult {
                diagnostic,
                started,
                exit_code,
                operator_output,
            } => {
                self.current_answer = None;
                self.status = if diagnostic == crate::tools::CheckDiagnostic::CheckPassed {
                    "check passed"
                } else if started {
                    "check failed"
                } else {
                    "check did not start"
                }
                .into();
                let mut detail = crate::agent::check_summary(diagnostic, started, exit_code);
                if let Some(output) = operator_output.filter(|output| !output.is_empty()) {
                    const DISPLAY_LIMIT: usize = 8 * 1024;
                    let mut clean = sanitize_terminal(&output)
                        .chars()
                        .filter(|character| {
                            !matches!(
                                *character,
                                '\u{061c}'
                                    | '\u{200e}'
                                    | '\u{200f}'
                                    | '\u{202a}'
                                    | '\u{202b}'
                                    | '\u{202c}'
                                    | '\u{202d}'
                                    | '\u{202e}'
                                    | '\u{2066}'
                                    | '\u{2067}'
                                    | '\u{2068}'
                                    | '\u{2069}'
                            )
                        })
                        .collect::<String>();
                    let truncated = clean.len() > DISPLAY_LIMIT;
                    if truncated {
                        let mut end = DISPLAY_LIMIT;
                        while !clean.is_char_boundary(end) {
                            end -= 1;
                        }
                        clean.truncate(end);
                    }
                    detail.push_str("\n\nOutput:\n");
                    detail.push_str(&clean);
                    if truncated {
                        detail.push_str("\n[output truncated]");
                    }
                }
                self.push("check", detail);
            }
            Event::FilePatch(patch) => self.push("diff", patch),
            Event::Plan(steps) => {
                self.sidebar.auto_open_for_plan(&steps);
                self.plan = steps;
            }
            Event::Started { .. } => {}
            Event::Approval { .. } => {}
        }
    }
}

fn failure_message(
    error: &str,
    options: &Options,
    show_recovery: bool,
    supports_activity_shortcut: bool,
) -> String {
    if !show_recovery || !error.contains("agent reached the turn limit") {
        return error.to_owned();
    }

    let mut message = if error.trim() == "agent reached the turn limit" {
        "Attempt stopped: turn limit reached.".to_owned()
    } else {
        error.to_owned()
    };
    message.push_str("\n\nSend a follow-up to continue.");
    if supports_activity_shortcut {
        message.push_str("\nPress Ctrl+L for recent activity.");
    }
    if options.check.is_empty() {
        let cargo_check = ["cargo".to_owned(), "test".to_owned()];
        let check_denied = options.permissions.as_ref().is_some_and(|permissions| {
            permissions.evaluate_action(
                "run_check",
                &serde_json::json!({}),
                &options.workspace,
                &cargo_check,
            ) == crate::permissions::Decision::Deny
        });
        if options.active_role_is_read_only() {
            message.push_str("\nThe active role is read-only and cannot run checks.");
        } else if options.team_run_id.is_some() {
            message.push_str("\nDelegated sessions cannot enable checks automatically.");
        } else if check_denied {
            message.push_str("\nCurrent permissions block check commands.");
        } else if !options.workspace.join("Cargo.toml").is_file() {
            message.push_str(
                "\nTo configure a check command, launch with --check '[\"command\",\"arg\"]'.",
            );
        }
    }
    message
}

fn blocked_notice(error: &str) -> String {
    format!(
        "{}\nOpen /activity for details. Use /resume when ready.",
        concise_blocked_reason(error)
    )
}

fn concise_blocked_reason(error: &str) -> String {
    let reason = error.strip_suffix(": Blocked").unwrap_or(error);
    let first_line = reason
        .lines()
        .map(|line| {
            let cleaned = line
                .trim()
                .trim_start_matches(|character: char| {
                    matches!(character, '#' | '-' | '*' | '`' | ' ' | '>')
                })
                .trim_matches(|character: char| matches!(character, '*' | '_' | '`'))
                .trim();
            cleaned.strip_prefix("Blocked: ").unwrap_or(cleaned)
        })
        .find(|line| {
            !line.is_empty()
                && !line.starts_with("```")
                && !line.eq_ignore_ascii_case("blocked")
                && !line.eq_ignore_ascii_case("blocked.")
        })
        .unwrap_or("an unmet prerequisite");
    let sentence = first_line
        .split_once(". ")
        .map_or(first_line, |(first, _)| first);
    let summary = compact_field(sentence.trim_end_matches(['.', ';', ':']), 140);
    if summary.is_empty() {
        "an unmet prerequisite".into()
    } else {
        summary
    }
}

fn options_for_prompt(options: &Options, prompt: &str) -> Options {
    let mut attempt = options.clone();
    let inferred_cargo_check = options.check.is_empty()
        || (!options.check_is_explicit && options.check == ["cargo", "test"]);
    if inferred_cargo_check
        && options.can_run_foreground_check()
        && prompt.trim().eq_ignore_ascii_case("test")
        && options.workspace.join("Cargo.toml").is_file()
    {
        if attempt.check.is_empty() {
            attempt.check = vec!["cargo".to_owned(), "test".to_owned()];
        }
        attempt.check_approved_for_attempt = true;
        if !attempt.instructions.is_empty() {
            attempt.instructions.push_str("\n\n");
        }
        attempt.instructions.push_str(
            "The standalone test request's check result is recorded before your response. Report its actual ok and exit_code fields; never infer success from a plan.",
        );
    }
    attempt
}

fn is_attempt_error_row(text: &str, error: &str) -> bool {
    if text == error {
        return true;
    }
    let prefix = if error.trim() == "agent reached the turn limit" {
        "Attempt stopped: turn limit reached."
    } else {
        error
    };
    text.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.starts_with("\n\nSend a follow-up to continue."))
}

pub(crate) fn plan_step_label(step: &PlanStep, attempt_status: &str) -> &'static str {
    if step.status != crate::agent::StepStatus::InProgress {
        return step.status.label();
    }
    match attempt_status {
        "paused" => "paused",
        "failed" | "stopped" | "interrupted" => "unfinished",
        _ => step.status.label(),
    }
}

struct AlternateScreen {
    active: bool,
}

fn startup_frame(elapsed: Duration) -> Option<u8> {
    let frame = elapsed.as_millis() / u128::from(crate::brand::STARTUP_FRAME_MS);
    (frame < u128::from(crate::brand::STARTUP_FRAMES)).then_some(frame as u8)
}

impl AlternateScreen {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
            return Err(error.into());
        }
        Ok(Self { active: true })
    }

    fn leave(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        disable_raw_mode()?;
        execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        )?;
        self.active = false;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
            return Err(error.into());
        }
        self.active = true;
        Ok(())
    }

    fn suspend(&mut self) -> Result<TerminalSuspension<'_>> {
        self.leave()?;
        Ok(TerminalSuspension {
            screen: self,
            resumed: false,
        })
    }
}

impl Drop for AlternateScreen {
    fn drop(&mut self) {
        let _ = self.leave();
    }
}

struct TerminalSuspension<'a> {
    screen: &'a mut AlternateScreen,
    resumed: bool,
}

impl TerminalSuspension<'_> {
    fn resume(mut self) -> Result<()> {
        self.screen.resume()?;
        self.resumed = true;
        Ok(())
    }
}

impl Drop for TerminalSuspension<'_> {
    fn drop(&mut self) {
        if !self.resumed {
            let _ = self.screen.resume();
        }
    }
}

async fn open_local_shell(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    screen: &mut AlternateScreen,
    invocation: local_shell::Invocation,
    workspace: &std::path::Path,
) -> Result<std::process::ExitStatus> {
    let wait_for_return = matches!(&invocation, local_shell::Invocation::Command(_));
    let suspension = screen.suspend()?;
    let shell_result = local_shell::run(invocation, workspace).await;
    let pause_result = if wait_for_return && shell_result.is_ok() {
        local_shell::wait_for_return()
    } else {
        Ok(())
    };
    suspension.resume()?;
    terminal.hide_cursor()?;
    // The shell could have resized the pane. Reset the fullscreen buffers
    // without requesting a cursor-position reply from the user's terminal.
    terminal.resize(terminal.size()?.into())?;
    pause_result?;
    shell_result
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
    if plain {
        display.mode = DisplayMode::Plain;
    }
    if previous.is_none() {
        display.launcher_scope.clone_from(&options.write_scope);
    }
    refresh_saved_decision(&app, &mut display)?;
    if let Some(run) = &previous {
        display.restore_transcript(&app, run, &options);
    }
    let _ = display.refresh_active_team_roles(&app, &options);
    if let Some(prompt) = initial_prompt {
        display.composer = prompt;
        display.cursor = display.composer.len();
    }
    let mut screen = AlternateScreen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.hide_cursor()?;
    let mut inputs = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(32));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = tokio::time::interval(Duration::from_millis(750));
    watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let reduced_motion = std::env::var("RYDEX_REDUCED_MOTION")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    const ACTIVITY_FRAME_MS: u64 = 64;
    let activity_clock = Instant::now();
    let mut animate = tokio::time::interval(if reduced_motion || plain {
        Duration::from_secs(1)
    } else {
        Duration::from_millis(ACTIVITY_FRAME_MS)
    });
    animate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut team_watch = tokio::time::interval(Duration::from_secs(1));
    team_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (updates, mut events) = mpsc::unbounded_channel();
    let mut cancel = None;
    let mut approval: Option<oneshot::Sender<ApprovalChoice>> = None;
    let mut approval_visible = false;
    let mut busy = false;
    let mut quit = false;
    let mut dirty = true;
    let app = Arc::new(app);
    let mut startup_started =
        (!plain && !reduced_motion && previous.is_none() && display.composer.is_empty())
            .then(Instant::now);
    let mut last_startup_frame = None;
    // The sweep that plays across the composer on entering Yolo mode.
    let mut last_mode = options.permissions.as_ref().map(|p| p.mode);
    let mut last_swarm = options.swarm;
    let mut flare_started: Option<Instant> = None;
    // Messages sent while a turn runs. The agent takes them between steps; a
    // second Enter interrupts the turn and sends them at once instead.
    let steering = crate::agent::Steering::default();
    let mut force_steer: Option<String> = None;
    macro_rules! start_turn {
        ($prompt:expr) => {{
            let prompt: String = $prompt;
            display.push("you", prompt.clone());
            display.current_answer = None;
            display.status = "working".into();
            display.history_unavailable = false;
            display.attempt_started_ms = Some(crate::run_store::now_ms());
            display.running_route = Some((options.model.clone(), options.effort.clone()));
            busy = true;
            let (request_stop, receive_stop) = oneshot::channel();
            cancel = Some(request_stop);
            let app = Arc::clone(&app);
            let mut options = options_for_prompt(&options, &prompt);
            options.steering = Some(Arc::clone(&steering));
            let history = history.clone();
            let updates = updates.clone();
            tokio::spawn(async move {
                let result = app
                    .execute(
                        options,
                        prompt,
                        history,
                        async {
                            let _ = receive_stop.await;
                        },
                        &mut |event| {
                            let _ = updates.send(Update::Part(event));
                        },
                    )
                    .await;
                let _ = updates.send(Update::Done(Box::new(result)));
            });
        }};
    }
    while !quit || busy {
        let show_activity = (busy || display.observing_run)
            && display.pending_approval.is_none()
            && display.pending_decision.is_none();
        tokio::select! {
            _ = display.catalog.receive(), if display.catalog.pending() => { display.refresh_picker(); dirty = true; }

            _ = team_watch.tick(), if display.team_monitor || display.sidebar.has_active_tasks() || display.team_menu().is_some() => {
                dirty |= display.refresh_active_team_roles(&app, &options).unwrap_or(false);
                if display.team_menu().is_some() {
                    dirty = true;
                }
                if !busy && !display.observing_run && display.team_menu().is_none() && !display.sidebar.has_active_tasks() {
                    display.team_monitor = false;
                }
            }
            _ = async {
                if dirty || startup_started.is_some() || flare_started.is_some() {
                    tick.tick().await
                } else {
                    animate.tick().await
                }
            }, if dirty || startup_started.is_some() || show_activity || flare_started.is_some() => {
                let mode = options.permissions.as_ref().map(|p| p.mode);
                if mode != last_mode || options.swarm != last_swarm {
                    // Every mode announces itself with one sweep across the bar.
                    let entered = mode != last_mode || (options.swarm && !last_swarm);
                    last_mode = mode;
                    last_swarm = options.swarm;
                    flare_started = (entered && !plain && !reduced_motion).then(Instant::now);
                }
                let mode_flare = flare_started.map(|start| (start.elapsed().as_millis() / 32) as usize);
                if mode_flare.is_some_and(|frame| frame >= crate::tui_view::MODE_FLARE_FRAMES) {
                    flare_started = None;
                    dirty = true;
                }
                let mode_flare = mode_flare.filter(|_| flare_started.is_some());
                let startup_frame = startup_started.and_then(|start| startup_frame(start.elapsed()));
                if startup_frame.is_none() {
                    startup_started = None;
                }
                if !dirty && !show_activity && startup_frame == last_startup_frame && mode_flare.is_none() {
                    continue;
                }
                last_startup_frame = startup_frame;
                if display.metrics.as_ref().is_some_and(|m| m.context_tokens.is_some()) {
                    display.catalog.select(&options, false);
                }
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
                let notice = decision_summary.as_deref().map(|text| Entry { label: "Request", text });
                let palette_open = command_palette_open(
                    &display.composer,
                    display.cursor,
                    approval.is_some(),
                );
                let commands = if palette_open {
                    command_entries(&display.composer, display.cursor)
                } else {
                    Vec::new()
                };
                let helpers_on_demand = options.delegation_mode != crate::agent::DelegationMode::Single
                    && options.team.as_ref().is_some_and(|plan| plan.helpers);
                let team_entries = display.team_menu().map(|menu| menu.entries(&display.status));
                let team_details = display.team_menu().map(|menu| menu.details(&options, &display.status));
                let team = display.team_menu().zip(team_entries.as_deref()).zip(team_details.as_deref())
                    .map(|((menu, roles), details)| TeamView {
                        roles,
                        selected: menu.selected,
                        details,
                        scroll: menu.scroll,
                        delegated: menu.delegated,
                        helpers: helpers_on_demand,
                    });
                let configured_roles = options.team.as_ref().map_or_else(Vec::new, |plan| {
                    plan.roster
                        .iter()
                        .filter(|role| {
                            role.slug == plan.lead_slug
                                || display.active_team_roles.contains(&role.slug)
                        })
                        .cloned()
                        .collect()
                });
                let sidebar_tasks = display.sidebar.tasks_for_view();
                let delegates = display.sidebar.active_counts();
                let sidebar = display.sidebar.visible()
                    .then(|| display.sidebar.view(&sidebar_tasks));
                let activity;
                let panel = match &display.panel {
                    Some(Panel::Team(_)) => team.map(PanelView::Team),
                    Some(Panel::Sessions(menu)) => Some(PanelView::Sessions(menu)),
                    Some(Panel::Model(menu)) => Some(PanelView::Model(menu)),
                    Some(Panel::Info { page, scroll }) => {
                        let content = match page {
                            InfoPane::Keys => InfoContent::Help,
                            InfoPane::Plan => InfoContent::Plan,
                            InfoPane::Changes => InfoContent::Changes,
                            InfoPane::Activity => {
                                activity = display.activity();
                                InfoContent::Activity(&activity)
                            }
                        };
                        Some(PanelView::Info { content, scroll: *scroll })
                    }
                    None => None,
                };
                let mut limit = ScrollLimit::Hidden;
                let elapsed_seconds = display.attempt_started_ms.filter(|_| busy || display.observing_run)
                    .map(|started| crate::run_store::now_ms().saturating_sub(started) / 1000);
                let output_tokens = elapsed_seconds.and(display.reply_output_tokens());
                let spinner = (show_activity && !plain && !reduced_motion).then(|| {
                    (activity_clock.elapsed().as_millis() / u128::from(ACTIVITY_FRAME_MS)) as usize
                });
                let queued = (busy || display.observing_run) && display.route_queued(&options);
                let next_route = queued.then(|| {
                    format!("{}{}{}", options.model, if plain { " | " } else { " · " }, options.effort)
                });
                let (shown_model, shown_effort) = match (&display.running_route, queued) {
                    (Some((model, effort)), true) => (model.as_str(), effort.as_str()),
                    _ => (options.model.as_str(), options.effort.as_str()),
                };
                terminal.draw(|frame| {
                    let waiting = display.status == "waiting for helpers";
                    let helper_status = display
                        .sidebar
                        .progress_note()
                        .filter(|_| waiting)
                        .map(|note| format!("waiting for helpers {note}"));
                    limit = draw(frame, &View {
                        workspace: &options.workspace, registered: options.project_scope.is_some(),
                        session: &session_label, attempt: display.active_run_number,
                        model: shown_model, effort: shown_effort, next_route: next_route.as_deref(), permission_mode: options.permissions.as_ref().map_or(crate::permissions::Mode::Ask, |p| p.mode),
                        status: helper_status.as_deref().unwrap_or(&display.status), busy, observing: display.observing_run,
                        spinner, startup_frame, mode_flare, swarm: options.swarm, swarm_cap: options.swarm_cap.filter(|_| options.swarm), elapsed_seconds, output_tokens,
                        prompt: &display.composer, cursor: display.cursor,
                        transcript: &transcript, approval: display.pending_approval.as_ref(), approval_choice: display.approval_choice, approval_scroll: display.approval_scroll, notice: notice.as_ref(), plan: &display.plan, commands: &commands,
                        sidebar,
                        metrics: display.metrics.as_ref(), context_window: display.catalog.entry(&options, shown_model).and_then(|m| m.context_tokens),
                        configured_roles: &configured_roles, helpers: helpers_on_demand, delegates: &delegates,
                        command_palette_open: palette_open,
                        command_selection: display.command_selection, panel,
                        scroll: display.transcript_scroll(), plain,
                    });
                })?;
                let size = terminal.size()?;
                approval_visible = display.pending_approval.as_ref().is_some_and(|prompt| {
                    crate::tui_view::approval_can_confirm(
                        prompt,
                        display.approval_choice,
                        size.width,
                        size.height,
                        plain,
                        u16::from(notice.is_some()),
                    )
                });
                match limit {
                    ScrollLimit::Transcript(max) => display.remember_transcript_scroll_limit(max),
                    ScrollLimit::TranscriptAndSidebar(history, sidebar) => {
                        display.remember_transcript_scroll_limit(history);
                        display.sidebar.set_scroll(sidebar);
                    }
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
                observe_activity(&app, &run, &mut display)?;
                if display.team_monitor {
                    let _ = display.refresh_active_team_roles(&app, &options);
                }
                if run.status != RunStatus::Running {
                    display.observing_run = false;
                    history = app.history(&run)?;
                    display.restore_transcript(&app, &run, &options);
                    if let Some(card) = &run.decision {
                        display.pending_decision = Some((run.id.clone(), card.clone()));
                        display.push(
                            "request",
                            format!("{} request: {}", card.kind.label(), decision_request(card)),
                        );
                    }
                    refresh_saved_decision(&app, &mut display)?;
                    display.sidebar.invalidate_refresh();
                    let _ = display.refresh_active_team_roles(&app, &options);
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
                    Input::Paste(text) if matches!(display.panel, Some(Panel::Model(_))) => {
                        if let Some(Panel::Model(menu)) = &mut display.panel { menu.paste(&text); }
                        dirty = true;
                    }
                    Input::Paste(text) if matches!(display.panel, Some(Panel::Sessions(_))) => {
                        if let Some(Panel::Sessions(menu)) = &mut display.panel {
                            menu.paste(&text);
                        }
                        dirty = true;
                    }
                    Input::Paste(text) if display.panel.is_none() && approval.is_none() => {
                        startup_started = None;
                        display.command_selection = 0;
                        display.sidebar.leave_focus();
                        display.insert(&clean_paste(&text));
                        dirty = true;
                    }
                    Input::Key(key) if key.kind == KeyEventKind::Press => {
                        startup_started = None;
                        dirty = true;
                        if !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter) {
                            display.command_selection = 0;
                        }
                        if approval.is_some() {
                            match key.code {
                                KeyCode::Esc => {
                                    stop(&mut cancel);
                                    display.status = "stopping".into();
                                    // A canceled request must never accept a subsequent confirm key.
                                    approval.take();
                                    display.pending_approval = None;
                                }
                                KeyCode::Char('c' | 'd') if key.modifiers == KeyModifiers::CONTROL => {
                                    quit = true;
                                    stop(&mut cancel);
                                    approval.take();
                                    display.pending_approval = None;
                                }
                                _ if !approval_visible
                                    && approval_reply(key.code, key.modifiers, display.approval_choice) != Some(ApprovalChoice::Deny) => {}
                                KeyCode::PageDown => display.approval_scroll = display.approval_scroll.saturating_add(1),
                                KeyCode::PageUp => display.approval_scroll = display.approval_scroll.saturating_sub(1),
                                KeyCode::Up | KeyCode::Down | KeyCode::Char('1'..='4') if key.modifiers.is_empty() => {
                                    display.approval_choice = select_approval(key.code, display.approval_choice, |v| display.pending_approval.as_ref().is_some_and(|p| p.offers(v)));
                                }
                                _ => {
                                    if let Some(allow) = approval_reply(key.code, key.modifiers, display.approval_choice)
                                        && let Some(reply) = approval.take()
                                    {
                                        let _ = reply.send(allow);
                                        if let Some(prompt) = display.pending_approval.take() {
                                            let decision = match allow { ApprovalChoice::Once => "Allowed once", ApprovalChoice::Session => "Allowed for this session", ApprovalChoice::Project => "Allowed in this project", ApprovalChoice::Deny => "Denied" };
                                            display.push("approval", format!("{decision}\n{}", approval_subject(&prompt.detail)));
                                        }
                                        display.status = "working".into();
                                    }
                                }
                            }
                            continue;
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
                            KeyCode::Esc if matches!(display.panel, Some(Panel::Model(_))) =>
                                display.handle_panel_key(key, &app, &mut options, &mut history),
                            KeyCode::Esc if display.panel.is_some() => display.panel = None,
                            KeyCode::Esc if display.sidebar.focused() => display.sidebar.leave_focus(),
                            KeyCode::Esc if command_palette_open(&display.composer, display.cursor, false) => {
                                display.composer.clear();
                                display.cursor = 0;
                            }
                            // A queued steering message comes back as a draft
                            // before Esc stops the run.
                            KeyCode::Esc if busy && force_steer.is_none()
                                && display.rows.iter().any(|(label, _)| label == "queued") => {
                                let pending = std::mem::take(&mut *steering.lock().unwrap_or_else(|lock| lock.into_inner()));
                                display.rows.retain(|(label, _)| label != "queued");
                                if !pending.is_empty() {
                                    let mut draft = pending.join("\n\n");
                                    if !display.composer.is_empty() {
                                        draft.push('\n');
                                        draft.push_str(&display.composer);
                                    }
                                    display.cursor = draft.len();
                                    display.composer = draft;
                                }
                            }
                            KeyCode::Esc if busy => { stop(&mut cancel); display.status = "stopping".into(); }
                            KeyCode::Esc => { display.composer.clear(); display.cursor = 0; }
                            KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() => {
                                if display.team_menu().is_some() {
                                    display.panel = None;
                                } else if display.sidebar.focused() && display.sidebar.focused_task_slug().is_some() {
                                    display.open_selected_sidebar_role(&app, &options);
                                } else {
                                    display.open_team(&app, &options);
                                }
                            }
                            KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() => {
                                display.toggle_sidebar(&app, &options)?;
                            }
                            KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() && !busy => {
                                if matches!(display.panel, Some(Panel::Sessions(_))) {
                                    display.panel = None;
                                } else {
                                    display.open_sessions(&app, &options);
                                }
                            }
                            KeyCode::F(2) | KeyCode::F(3) if approval.is_none() => {
                                let focus = if key.code == KeyCode::F(2) { model_picker::PickerFocus::Model } else { model_picker::PickerFocus::Effort };
                                display.open_model_picker(&app, &options, focus);
                            }
                            KeyCode::F(1) if approval.is_none() => display.show_info(InfoPane::Keys),
                            KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL && approval.is_none() =>
                                display.show_info(InfoPane::Activity),
                            // Shift+Tab steps through the permission modes.
                            KeyCode::BackTab if approval.is_none() && display.panel.is_none() => {
                                // The row below the composer shows the mode; a
                                // change during a turn applies to the next one.
                                if !display.observing_run && options.team_run_id.is_none() {
                                    let current = options.permissions.as_ref().map_or(crate::permissions::Mode::Ask, |p| p.mode);
                                    if let Err(error) = set_mode(&app, &mut options, next_mode(current)) {
                                        display.replace("command", format!("{error:#}"));
                                    }
                                }
                            }
                            // F5 toggles swarm mode; the composer shows it.
                            KeyCode::F(5) if approval.is_none() && display.panel.is_none() => {
                                let on = !options.swarm;
                                let note = set_swarm(&mut options, on);
                                display.rows.retain(|(label, _)| label != "swarm");
                                display.push("swarm", note);
                            }
                            KeyCode::F(4) if approval.is_none() && display.panel.is_none() => {
                                if !display.sidebar.visible() {
                                    display.toggle_sidebar(&app, &options)?;
                                }
                                display.sidebar.toggle_focus(display.plan.len());
                            }
                            KeyCode::Tab if display.sidebar.focused() && display.panel.is_none() => display.sidebar.leave_focus(),
                            KeyCode::Up if display.sidebar.focused() && display.panel.is_none() => {
                                display.sidebar.move_focus(false, display.plan.len());
                            }
                            KeyCode::Down if display.sidebar.focused() && display.panel.is_none() => {
                                display.sidebar.move_focus(true, display.plan.len());
                            }
                            KeyCode::PageUp if display.sidebar.focused() && display.panel.is_none() => display.sidebar.page(false, display.plan.len()),
                            KeyCode::PageDown if display.sidebar.focused() && display.panel.is_none() => display.sidebar.page(true, display.plan.len()),
                            KeyCode::Char('p') if display.sidebar.focused() && display.panel.is_none() => {
                                let selected = display.sidebar.focused_plan_step();
                                display.sidebar.leave_focus();
                                display.show_info(InfoPane::Plan);
                                if let (Some(selected), Some(Panel::Info { scroll, .. })) = (selected, &mut display.panel) {
                                    *scroll = selected.min(usize::from(u16::MAX)) as u16;
                                }
                            }
                            KeyCode::Enter if display.sidebar.focused() && display.panel.is_none() => {
                                if display.sidebar.focused_plan_step().is_none() {
                                    display.open_selected_sidebar_role(&app, &options);
                                } else {
                                    let selected = display.sidebar.focused_plan_step();
                                    display.sidebar.leave_focus();
                                    display.show_info(InfoPane::Plan);
                                    if let (Some(selected), Some(Panel::Info { scroll, .. })) = (selected, &mut display.panel) {
                                        *scroll = selected.min(usize::from(u16::MAX)) as u16;
                                    }
                                }
                            }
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
                            KeyCode::Char(ch) if key.modifiers.intersection(KeyModifiers::CONTROL | KeyModifiers::ALT).is_empty() => {
                                display.sidebar.leave_focus();
                                display.insert(ch.encode_utf8(&mut [0; 4]));
                            }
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
                            KeyCode::PageUp => display.page_transcript(false),
                            KeyCode::PageDown => display.page_transcript(true),
                            KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => display.follow_transcript(),
                            KeyCode::End => display.cursor = display.composer.len(),
                            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                                display.insert("\n"),
                            KeyCode::Enter if display.composer.starts_with('!') => {
                                if busy || display.observing_run {
                                    display.replace("terminal", "Finish or stop the active task before opening a local shell.");
                                    continue;
                                }
                                let input = std::mem::take(&mut display.composer);
                                display.cursor = 0;
                                if let Some(invocation) = local_shell::parse(&input) {
                                    drop(inputs);
                                    let result = open_local_shell(&mut terminal, &mut screen, invocation, &options.workspace).await;
                                    inputs = EventStream::new();
                                    let summary = match result {
                                        Ok(status) => format!("Local shell · {status}"),
                                        Err(error) => format!("Local shell could not complete: {error:#}"),
                                    };
                                    display.push("terminal", summary);
                                }
                                dirty = true;
                            }
                            KeyCode::Enter if approval.is_none() && !display.prepare_submission() => {}
                            KeyCode::Enter if display.composer.trim() == "/intro" && !plain
                                && !reduced_motion && !busy && approval.is_none() && !display.observing_run
                                && display.pending_decision.is_none() => {
                                display.composer.clear();
                                display.cursor = 0;
                                last_startup_frame = None;
                                startup_started = Some(Instant::now());
                            }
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
                            // Steering. First Enter queues the message for the
                            // agent to read after its current step.
                            KeyCode::Enter if busy && approval.is_none() && force_steer.is_none()
                                && !display.composer.trim().is_empty() && !display.composer.starts_with('/') => {
                                let note = std::mem::take(&mut display.composer);
                                display.cursor = 0;
                                display.remember_prompt(&note);
                                steering.lock().unwrap_or_else(|lock| lock.into_inner()).push(note.clone());
                                display.follow_transcript();
                                display.push("queued", format!("{note}\nsends after the current step · Enter sends now · Esc takes it back"));
                            }
                            // Enter again, with nothing new typed: interrupt
                            // the turn and send the queued message at once.
                            KeyCode::Enter if busy && approval.is_none() && force_steer.is_none()
                                && display.composer.is_empty()
                                && display.rows.iter().any(|(label, _)| label == "queued") => {
                                let pending = std::mem::take(&mut *steering.lock().unwrap_or_else(|lock| lock.into_inner()));
                                // Empty means the agent took it a moment ago.
                                if !pending.is_empty() {
                                    force_steer = Some(pending.join("\n\n"));
                                    stop(&mut cancel);
                                    display.status = "interrupting".into();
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
                                display.follow_transcript();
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
                                start_turn!(prompt);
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
                        display.attempt_started();
                    }
                    Update::Part(Event::Approval { prompt, reply }) => {
                        display.panel = None;
                        approval_visible = false;
                        display.pending_approval = Some(prompt);
                        display.approval_choice = display.composer.is_empty().then_some(ApprovalChoice::Once);
                        display.approval_scroll = 0;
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
                                let blocked = run.outcome == Some(Outcome::Blocked);
                                display.settle_blocked_tool_failures(blocked);
                                options.resumed_from = Some(run.id.clone());
                                display.active_run_id = Some(run.id.clone());
                                display.active_session_id = Some(session_key(&run).to_owned());
                                display.active_run_number = run.number;
                                display.status = crate::cli::label(run.status).into();
                                // A forced steer interrupted this turn on
                                // purpose: the next turn says so, not an error.
                                if let Some(error) = run.error.as_ref().filter(|_| force_steer.is_none()) {
                                    if blocked {
                                        display.push("blocked", blocked_notice(error));
                                        display.add_blocked_detail(error);
                                    } else {
                                        display.push(
                                            "error",
                                            failure_message(
                                                error,
                                                &options,
                                                run.status == RunStatus::Failed,
                                                display.mode != DisplayMode::Inline,
                                            ),
                                        );
                                    }
                                }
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
                            Err(error) => {
                                display.settle_blocked_tool_failures(false);
                                display.status = "failed".into();
                                display.push(
                                    "error",
                                    failure_message(
                                        &format!("{error:#}"),
                                        &options,
                                        true,
                                        display.mode != DisplayMode::Inline,
                                    ),
                                );
                            }
                        }
                        if !history_available {
                            options.resumed_from = None;
                            options.approval_session_id = None;
                            display.history_unavailable = true;
                            display.status = "history unavailable".into();
                        }
                        display.current_answer = None;
                        display.attempt_started_ms = None;
                        display.running_route = None;
                        busy = false;
                        cancel = None;
                        approval = None;
                        display.pending_approval = None;
                        display.sidebar.invalidate_refresh();
                        dirty |= display.refresh_active_team_roles(&app, &options).unwrap_or(false);

                        // A queued message the agent never took: send it now
                        // when the user forced it or the turn simply finished;
                        // after a stop or failure, hand it back as a draft.
                        let forced = force_steer.take();
                        let unread = std::mem::take(&mut *steering.lock().unwrap_or_else(|lock| lock.into_inner())).join("\n\n");
                        display.rows.retain(|(label, _)| label != "queued");
                        let can_send = !quit
                            && !display.history_unavailable
                            && display.pending_decision.is_none();
                        let send_now = can_send
                            && if forced.is_some() {
                                display.status != "failed"
                            } else {
                                display.status == "completed"
                            };
                        let next = forced.or_else(|| (!unread.is_empty()).then_some(unread));
                        if let Some(prompt) = next {
                            if send_now {
                                display.follow_transcript();
                                start_turn!(prompt);
                            } else {
                                display.restore_draft(&prompt);
                            }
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

/// The next permission mode in the Shift+Tab cycle, least to most autonomous.
fn next_mode(mode: crate::permissions::Mode) -> crate::permissions::Mode {
    use crate::permissions::Mode;
    match mode {
        Mode::ReadOnly => Mode::Ask,
        Mode::Ask => Mode::Auto,
        Mode::Auto => Mode::Yolo,
        _ => Mode::ReadOnly,
    }
}

/// Turn swarm mode on or off for the next turn and say what that means.
fn set_swarm(options: &mut Options, on: bool) -> String {
    if on && options.delegation_mode == crate::agent::DelegationMode::Single {
        return "Swarm needs helpers, and this session runs with delegation off.".to_owned();
    }
    if on && options.team_run_id.is_some() {
        return "Swarm is set by the lead session, not by a helper.".to_owned();
    }
    options.swarm = on;
    if on {
        let cap = options.swarm_cap.unwrap_or(crate::workers::SWARM_SLOTS);
        format!(
            "On. From the next message the lead splits the task and runs up to 8 helpers at once, {cap} per message at most (/swarm <n> changes that). This uses far more tokens. Turn it off with F3 then Tab, F5 or /swarm off."
        )
    } else {
        "Off. The lead works solo first and delegates only when it clearly helps.".to_owned()
    }
}

/// Switch the session's permission mode for the next turn.
fn set_mode(app: &App, options: &mut Options, mode: crate::permissions::Mode) -> Result<()> {
    app.set_permission_mode(options, mode);
    options.approval = None;
    options.check_approved_for_attempt = false;
    let project = registered_project(app, options)?;
    app.use_project_tools(options, project.as_ref())
}

fn busy_command(input: &str) -> bool {
    matches!(
        input.split_whitespace().next(),
        Some(
            "/theme"
                | "/swarm"
                | "/model"
                | "/effort"
                | "/sidebar"
                | "/diff"
                | "/approvals"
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
    let (name, argument) = prompt
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((prompt.trim(), ""));
    let argument = argument.trim();
    match name {
        "/quit" | "/exit" => return Ok(true),
        "/swarm" => {
            let on = match argument {
                "" => !options.swarm,
                "on" => true,
                "off" => false,
                // A number turns swarm on with that many helpers per message.
                count => match count.parse::<usize>() {
                    Ok(cap) if (1..=crate::workers::SWARM_SLOTS).contains(&cap) => {
                        options.swarm_cap = Some(cap);
                        true
                    }
                    _ => anyhow::bail!(
                        "use /swarm, /swarm on, /swarm off, or /swarm <1-{}> to cap helpers per message",
                        crate::workers::SWARM_SLOTS
                    ),
                },
            };
            if argument == "on" || argument.is_empty() {
                options.swarm_cap = None;
            }
            display.rows.retain(|(label, _)| label != "swarm");
            display.push("swarm", set_swarm(options, on));
        }
        "/sidebar" => {
            if display.mode == DisplayMode::Inline {
                display.push(
                    "sidebar",
                    "The task sidebar is available in the fullscreen TUI.",
                );
            } else {
                display.toggle_sidebar(app, options)?;
            }
        }
        "/intro" => display.replace(
            "Rydex",
            "The opening plays in an idle fullscreen terminal with color and motion enabled.",
        ),
        "/new" => {
            history.clear();
            options.resumed_from = None;
            options.approval_session_id = None;
            options.permission_mode_explicit = false;
            options.approval = None;
            options.check_approved_for_attempt = false;
            let project = registered_project(app, options)?;
            app.use_permissions(options, project.as_ref(), None)?;
            app.use_project_tools(options, project.as_ref())?;
            options.write_scope.clone_from(&display.launcher_scope);
            display.switch_to(Display::new(None));
        }
        "/help" => display.push("commands", command_help()),
        "/activity" => {
            display.push(
                "Recent activity",
                format!("{}\n\n{}", display.status, display.activity()),
            );
        }
        "/theme" => {
            if !argument.is_empty() {
                let theme = Theme::from_str(argument, true).map_err(|_| {
                    anyhow::anyhow!("Unknown theme. Type /theme to list the colors.")
                })?;
                theme.select();
            }
            // Keep the welcome mark visible while auditioning colors.
            if argument.is_empty() || display.mode != DisplayMode::Color || !display.rows.is_empty()
            {
                let names = Theme::value_variants()
                    .iter()
                    .map(|theme| theme.name())
                    .collect::<Vec<_>>();
                let hint = match display.mode {
                    DisplayMode::Color => {
                        format!("Choose with /theme <name>: {}.", names.join(", "))
                    }
                    DisplayMode::Plain | DisplayMode::Inline => format!(
                        "Available: {}. Preview in a color-enabled fullscreen terminal.",
                        names.join(", ")
                    ),
                };
                display.replace(
                    "Theme",
                    format!("Selected {}. {hint}", Theme::current().name()),
                );
            }
        }
        "/model" | "/effort" if argument.is_empty() && display.mode == DisplayMode::Inline => {
            let levels = model_picker::default_efforts(options.protocol).join(", ");
            display.push(
                "model",
                format!(
                    "{} · {} effort on {}\n\nChange the next message with /model <id> or /effort <level> ({levels}).",
                    options.model,
                    options.effort,
                    options.connection_id.as_deref().unwrap_or(&options.base_url),
                ),
            );
        }
        "/model" => {
            if argument.is_empty() {
                display.open_model_picker(app, options, model_picker::PickerFocus::Model);
            } else {
                display.apply_route(app, options, Some(argument), None)?;
            }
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
                .map(|step| format!("{}  {}", plan_step_label(step, &display.status), step.task))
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
        "/diff" => {
            if display.mode == DisplayMode::Inline {
                let mut patches = Vec::new();
                if let Some(id) = &display.active_run_id {
                    let run = app.runs.load(id)?;
                    let mut snapshot = Display::new(None);
                    snapshot.restore_transcript(app, &run, options);
                    patches.extend(
                        snapshot
                            .rows
                            .into_iter()
                            .filter_map(|(label, text)| (label == "diff").then_some(text)),
                    );
                }
                let body = if patches.is_empty() {
                    "No file edits recorded in this session.".into()
                } else {
                    patches.join("\n\n")
                };
                display.push("Session changes", body);
            } else {
                display.show_info(InfoPane::Changes);
            }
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
            display.push(
                if argument.is_empty() {
                    "worktrees"
                } else {
                    "worktree diff"
                },
                text,
            );
        }
        "/approvals" if argument.starts_with("clear ") => {
            use crate::decisions::grants::{GrantStore, Scope};
            let scope = match argument.trim_start_matches("clear ").trim() {
                "session" => Scope::Session(
                    display
                        .active_session_id
                        .as_deref()
                        .context("No active session")?,
                ),
                "project" => Scope::Project,
                _ => anyhow::bail!("Use /approvals clear session or /approvals clear project"),
            };
            let removed =
                GrantStore::open(&app.data_dir)?.clear(scope, &options.grant_context())?;
            let noun = if removed == 1 {
                "approval"
            } else {
                "approvals"
            };
            display.push("approvals", format!("Cleared {removed} remembered {noun}."));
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
                match (display.pending_approval.as_ref().map(|p| &p.detail), saved_request) {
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
            let mut details = if known_costs.is_empty() {
                "estimated cost unavailable (no priced usage records)".to_owned()
            } else {
                format!(
                    "{} model turns  estimated ${:.6} USD",
                    cost_events.len(),
                    known_costs.iter().sum::<f64>()
                )
            };
            if let Some(latest) = rows
                .iter()
                .rev()
                .find_map(|row| crate::trace::turn_metrics(row, run.protocol))
            {
                details.push('\n');
                details.push_str(&metrics::details(&latest));
            }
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
            use crate::permissions::Mode;
            if !argument.is_empty() {
                ensure!(
                    !display.observing_run && options.team_run_id.is_none(),
                    "change modes in an idle lead session"
                );
                let selected = match argument {
                    "read-only" => Mode::ReadOnly,
                    "ask" => Mode::Ask,
                    "auto" => Mode::Auto,
                    "yolo" => Mode::Yolo,
                    _ => anyhow::bail!("choose read-only, ask, auto, or yolo"),
                };
                set_mode(app, options, selected)?;
            }
            let mode = options.permissions.as_ref().map_or(Mode::Ask, |p| p.mode);
            display.replace("Permissions", format!(
                "Active  {}\n\nread-only   Inspect files and plan\nask         Confirm actions before they change files or execute code\nauto        Review risky actions before execution\nyolo        Skip approval and process isolation\n\n/mode <name> or Shift+Tab changes the next turn.",
                mode.label()
            ));
        }
        "/effort" => {
            if argument.is_empty() {
                display.open_model_picker(app, options, model_picker::PickerFocus::Effort);
            } else {
                display.apply_route(app, options, None, Some(argument))?;
            }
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

fn set_options_for_run(app: &App, options: &mut Options, run: &RunRecord) -> Result<()> {
    let route = if options.check_override {
        app.options_for_run_with_check_override(run)?
    } else {
        app.options_for_run(run)?
    };
    let different_session = options
        .resumed_from
        .as_deref()
        .map(|id| app.runs.load(id))
        .transpose()?
        .is_none_or(|previous| session_key(&previous) != session_key(run));
    let leaves_full_access = different_session
        && options.permissions.as_ref().is_some_and(|p| {
            matches!(
                p.mode,
                crate::permissions::Mode::Yolo | crate::permissions::Mode::BypassPermissions
            )
        });
    if !options.permission_mode_explicit || leaves_full_access {
        options.permissions = route.permissions.clone();
        options.permission_mode_explicit = route.permission_mode_explicit;
    }
    options.model = route.model;
    options.base_url = route.base_url;
    options.effort = route.effort;
    options.protocol = route.protocol;
    options.resumed_from = route.resumed_from;
    options.approval_session_id = route.approval_session_id;
    options.key_env = route.key_env;
    options.connection_id = route.connection_id;
    options.write_scope = route.write_scope;
    options.role_slug.clone_from(&route.role_slug);
    options.team_run_id.clone_from(&route.team_run_id);
    if !options.check_override {
        options.check = route.check;
        options.check_is_explicit = route.check_is_explicit;
        options.check_approved_for_attempt = false;
    }
    options.explicit_model = route.explicit_model;
    options.explicit_effort = route.explicit_effort;
    let project = app.projects.find(None, &run.project)?;
    app.use_permissions(options, project.as_ref(), None)?;
    let role = options.role_slug.clone();
    app.use_role(options, project.as_ref(), role.as_deref(), 0)?;
    app.use_project_tools(options, project.as_ref())?;
    Ok(())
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
    next.mode = display.mode;
    refresh_saved_decision(app, &mut next)?;
    let messages;
    if run.status == RunStatus::Running {
        messages = Vec::new();
        next.observing_run = true;
        next.status = "observing".into();
        observe_activity(app, &run, &mut next)?;
    } else {
        messages = app.history(&run)?;
    }
    next.restore_transcript(app, &run, options);
    set_options_for_run(app, options, &run)?;
    let _ = next.refresh_active_team_roles(app, options);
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

fn observe_activity(app: &App, run: &RunRecord, display: &mut Display) -> Result<()> {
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
    display.metrics = rows
        .iter()
        .rev()
        .find_map(|row| crate::trace::turn_metrics(row, run.protocol));
    if let Some(plan) = rows.iter().rev().find_map(sidebar::accepted_plan) {
        display.sidebar.auto_open_for_plan(&plan);
        display.plan = plan;
    }
    if !display.team_monitor {
        display.team_monitor = rows.iter().any(|row| {
            row["event"] == "tool_result"
                && matches!(
                    row["data"]["name"].as_str(),
                    Some("activate_team" | "delegate" | "spawn_report")
                )
                && row["data"]["result"].is_object()
                && crate::agent::tool_succeeded(&row["data"]["result"])
        });
    }
    display.replace(
        "activity snapshot",
        if lines.is_empty() {
            "No activity events recorded yet".into()
        } else {
            lines.join("\n")
        },
    );
    Ok(())
}

/// The one line a resolved approval leaves in the transcript: the target or
/// command, never the whole proposed change (the diff row that follows shows it).
fn approval_subject(detail: &str) -> String {
    let first = detail
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let first = first
        .strip_prefix("Target: ")
        .or_else(|| first.strip_prefix("$ "))
        .unwrap_or(first);
    compact_field(first, 120)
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
    let scope = if let Some(team) = options.team.as_ref().filter(|team| team.registered) {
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
    display.mode = DisplayMode::Inline;
    if previous.is_none() {
        display.launcher_scope.clone_from(&options.write_scope);
    }
    refresh_saved_decision(&app, &mut display)?;
    display.seed_prompt_history(&history);
    if let Some(run) = &previous {
        display.restore_transcript(&app, run, &options);
    }
    println!(
        "{}  {}  ({})",
        crate::brand::NAME,
        sanitize_terminal(&options.model),
        sanitize_terminal(&options.effort),
    );
    println!(
        "Workspace  {}",
        sanitize_terminal(&options.workspace.display().to_string()),
    );
    if previous.is_none() && initial_prompt.is_none() {
        println!();
        for (label, _, command) in WORKSPACE_SHORTCUTS {
            println!("  {command:10} {label}");
        }
        println!();
    }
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
        let entered_here = initial_prompt.is_none();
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
        if let Some(invocation) = local_shell::parse(prompt) {
            if !entered_here || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                println!("Enter a local shell command at an interactive Rydex prompt.");
            } else if display.observing_run {
                println!("Finish or stop the active task before opening a local shell.");
            } else {
                match local_shell::run(invocation, &options.workspace).await {
                    Ok(status) => println!("Local shell · {status}"),
                    Err(error) => eprintln!(
                        "Local shell could not complete: {}",
                        crate::cli::stderr_text(&format!("{error:#}"))
                    ),
                }
            }
        } else if prompt.starts_with('/') {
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
                            display.attempt_started();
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
                        Event::Metrics(metrics) => display.metrics = Some(metrics),
                        Event::Review(message) => println!("\n{message}"),
                        event @ (Event::CheckResult { .. }
                        | Event::Shell { running: false, .. }) => {
                            display.apply(event);
                            if let Some((label, text)) = display.rows.pop() {
                                println!(
                                    "\n{}: {}",
                                    sanitize_terminal(&label),
                                    sanitize_terminal(&text)
                                );
                            }
                        }
                        Event::FilePatch(patch) => println!("\n{}", sanitize_terminal(&patch)),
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
                        Event::Approval { prompt, reply } => {
                            println!(
                                "\n{}\n  {}\n  In {}",
                                prompt.title,
                                prompt.detail,
                                prompt.directory()
                            );
                            for (index, choice) in ApprovalChoice::ALL.iter().enumerate() {
                                if prompt.offers(*choice) {
                                    println!("{}. {}", index + 1, choice.label());
                                }
                            }
                            print!("Choose an option: ");
                            let _ = io::stdout().flush();
                            let mut answer = String::new();
                            let _ = io::stdin().read_line(&mut answer);
                            let allow = match answer.trim() {
                                "1" | "y" | "Y" => ApprovalChoice::Once,
                                "2" if prompt.offers(ApprovalChoice::Session) => {
                                    ApprovalChoice::Session
                                }
                                "3" if prompt.offers(ApprovalChoice::Project) => {
                                    ApprovalChoice::Project
                                }
                                _ => ApprovalChoice::Deny,
                            };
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
            if let Some(metrics) = display.metrics.take() {
                let mut fields = Vec::new();
                if let Some(tokens) = metrics.context_tokens {
                    fields.push(format!("ctx {tokens}"));
                }
                if let Some(rate) = metrics.generation_tokens_per_second {
                    let prefix = if metrics.generation_speed_approximate {
                        "~"
                    } else {
                        ""
                    };
                    fields.push(format!("{prefix}{rate:.1} tok/s"));
                }
                if !fields.is_empty() {
                    println!("{}", fields.join("  "));
                }
            }
            if record.status == RunStatus::Completed {
                history = app.history(&record)?;
                display.seed_prompt_history(&history);
                display.status = "completed".into();
            } else if let Some(error) = &record.error {
                display.status = crate::cli::label(record.status).into();
                let message = if record.outcome == Some(Outcome::Blocked) {
                    display.add_blocked_detail(error);
                    blocked_notice(error)
                } else {
                    failure_message(
                        error,
                        &options,
                        record.status == RunStatus::Failed,
                        display.mode != DisplayMode::Inline,
                    )
                };
                eprintln!("{}", sanitize_terminal(&message));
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
    fn startup_sequence_finishes_once_even_when_frames_were_skipped() {
        assert_eq!(startup_frame(Duration::ZERO), Some(0));
        assert_eq!(startup_frame(Duration::from_millis(360)), Some(10));
        assert_eq!(startup_frame(Duration::from_millis(3095)), Some(85));
        assert_eq!(startup_frame(Duration::from_millis(3096)), None);
        assert_eq!(startup_frame(Duration::from_secs(3600)), None);
    }

    #[test]
    fn review_restores_only_confirmed_file_patches_once() {
        let (_data, workspace, app, run, _owner) = run_fixture(RunStatus::Completed, None);
        let patch = "--- a/pace\n+++ b/pace\n@@ -1 +1 @@\n-old\n+new";
        let mut trace =
            crate::trace::Trace::create(&app.runs.trace_path(&run.id).unwrap()).unwrap();
        trace
            .record("tool_intent", serde_json::json!({"path":"file_patch"}))
            .unwrap();
        trace
            .record("file_patch", serde_json::json!(patch))
            .unwrap();
        drop(trace);
        let mut options = app.options(workspace.path().into());
        let mut display = Display::new(Some(&run));
        display.apply(Event::FilePatch(patch.into()));
        display.restore_transcript(&app, &run, &options);
        let changes: Vec<_> = display
            .rows
            .iter()
            .filter(|(label, _)| label == "diff")
            .collect();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].1, patch);
        command(&app, &mut options, "/diff", &mut Vec::new(), &mut display).unwrap();
        assert!(matches!(
            display.panel,
            Some(Panel::Info {
                page: InfoPane::Changes,
                ..
            })
        ));
    }

    #[test]
    fn theme_can_change_on_the_welcome_screen_without_starting_a_conversation() {
        let previous = Theme::current();
        assert_eq!(Theme::default(), Theme::Pink);
        let (_data, workspace, app, _run, _owner) = run_fixture(RunStatus::Completed, None);
        let mut options = app.options(workspace.path().to_owned());
        let mut history = Vec::new();
        let mut display = Display::new(None);
        for (name, expected) in [
            ("glacier", Theme::Glacier),
            ("chartreuse", Theme::Chartreuse),
            ("lagoon", Theme::Lagoon),
            ("pink", Theme::Pink),
        ] {
            let prompt = format!("/theme {name}");
            command(&app, &mut options, &prompt, &mut history, &mut display).unwrap();
            assert_eq!(Theme::current(), expected);
            assert!(display.rows.is_empty());
        }
        assert!(
            command(
                &app,
                &mut options,
                "/theme unknown",
                &mut history,
                &mut display
            )
            .is_err()
        );
        assert_eq!(Theme::current(), Theme::Pink);
        display.mode = DisplayMode::Plain;
        command(
            &app,
            &mut options,
            "/theme copper",
            &mut history,
            &mut display,
        )
        .unwrap();
        assert!(display.rows[0].1.contains("Selected copper"));
        assert!(history.is_empty());
        previous.select();
    }

    #[test]
    fn turn_limit_recovery_guidance_uses_only_available_controls_and_check_setup() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        let mut options = app.options(workspace.path().to_owned());

        let general = failure_message("agent reached the turn limit", &options, true, true);
        assert!(
            general.starts_with(
                "Attempt stopped: turn limit reached.\n\nSend a follow-up to continue."
            )
        );
        assert!(general.contains("Press Ctrl+L for recent activity."));
        assert!(general.contains("--check '[\"command\",\"arg\"]'"));
        assert!(!general.contains("passed"));

        let inline = failure_message("agent reached the turn limit", &options, true, false);
        assert!(!inline.contains("Ctrl+L"));

        let mut delegated = options.clone();
        delegated.team_run_id = Some("attempt-1".into());
        assert!(
            failure_message("agent reached the turn limit", &delegated, true, true)
                .contains("Delegated sessions cannot enable checks automatically.")
        );

        std::fs::write(workspace.path().join("Cargo.toml"), "[package]\n").unwrap();
        let rust = failure_message("agent reached the turn limit", &options, true, true);
        assert!(!rust.contains("--check"));
        assert!(!rust.contains("passed"));

        options.check = vec!["cargo".into(), "test".into()];
        let configured = failure_message("agent reached the turn limit", &options, true, true);
        assert!(!configured.contains("To enable Rust tests"));
    }

    #[test]
    fn blocked_attempt_has_one_concise_notice_and_keeps_its_full_activity_detail() {
        let (_data, workspace, app, mut run, _owner) = run_fixture(RunStatus::Paused, None);
        let reason = "# Missing approval\n\nThe deployment cannot continue until the operator grants access. Run `rydex tui --inline --check '[\"cargo\",\"test\"]'` after approval. Full diagnostic context follows here.";
        run.outcome = Some(crate::run_store::Outcome::Blocked);
        run.error = Some(format!("{reason}: Blocked"));
        run.answer = Some(reason.to_owned());
        let options = app.options(workspace.path().to_owned());
        let mut display = Display::new(Some(&run));
        display.apply(Event::Tool {
            name: "mark_blocked".into(),
            running: false,
            ok: false,
        });
        display.settle_blocked_tool_failures(true);
        display.restore_transcript(&app, &run, &options);
        display.status = "paused".into();

        let notices = display
            .rows
            .iter()
            .filter(|(label, _)| label == "blocked")
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1, "rows: {:?}", display.rows);
        assert!(notices[0].1.starts_with("Missing approval\n"));
        assert!(!notices[0].1.contains("rydex tui --inline --check"));
        assert!(
            !display
                .rows
                .iter()
                .any(|(label, text)| { label == "tool" && text == "mark_blocked failed" })
        );
        assert!(
            display
                .activity()
                .contains("Full diagnostic context follows here")
        );
        display.restore_transcript(&app, &run, &options);
        assert_eq!(
            display
                .rows
                .iter()
                .filter(|(label, _)| label == "blocked")
                .count(),
            1
        );
        assert_eq!(display.activity().matches("Full blocked reason").count(), 1);
        assert_eq!(display.status, "paused");

        let in_progress = PlanStep {
            task: "Wait for approval".into(),
            status: crate::agent::StepStatus::InProgress,
        };
        assert_eq!(plan_step_label(&in_progress, "paused"), "paused");
        assert_eq!(plan_step_label(&in_progress, "failed"), "unfinished");

        let mut genuine_tool_error = Display::new(None);
        genuine_tool_error.apply(Event::Tool {
            name: "mark_blocked".into(),
            running: false,
            ok: false,
        });
        genuine_tool_error.settle_blocked_tool_failures(false);
        assert!(
            genuine_tool_error
                .rows
                .iter()
                .any(|(label, text)| { label == "tool" && text == "mark_blocked failed" })
        );

        let mut failed = run;
        failed.status = RunStatus::Failed;
        failed.outcome = Some(Outcome::Failed);
        let actionable_error =
            "Permission denied while opening src/private.rs\nCaused by workspace policy.";
        failed.error = Some(actionable_error.into());
        let failed_display = Display::new(Some(&failed));
        assert!(
            failed_display
                .rows
                .iter()
                .any(|(label, text)| { label == "error" && text == actionable_error })
        );
    }

    #[test]
    fn bare_test_configures_only_the_allowed_foreground_attempt() {
        let (_data, workspace, app, _run, _owner) = run_fixture(RunStatus::Completed, None);
        std::fs::write(workspace.path().join("Cargo.toml"), "[package]\n").unwrap();
        let mut options = app.options(workspace.path().to_owned());
        options.interactive = true;

        let attempt = options_for_prompt(&options, " test ");
        assert_eq!(attempt.check, ["cargo", "test"]);
        assert!(attempt.check_approved_for_attempt);
        assert!(!attempt.check_is_explicit);
        assert!(
            attempt
                .instructions
                .contains("recorded before your response")
        );
        assert!(options.check.is_empty());
        assert!(options.instructions.is_empty());
        assert!(!options_for_prompt(&options, "continue").check_approved_for_attempt);

        assert!(
            options_for_prompt(&options, "test the feature")
                .check
                .is_empty()
        );

        let mut manual = options.clone();
        manual.check = vec!["cargo".into(), "fmt".into()];
        manual.check_is_explicit = true;
        assert_eq!(options_for_prompt(&manual, "test").check, manual.check);
        assert!(!options_for_prompt(&manual, "test").check_approved_for_attempt);

        let mut plan_mode = options.clone();
        let mut permissions = crate::permissions::Permissions::default();
        permissions.mode = crate::permissions::Mode::Plan;
        plan_mode.permissions = Some(permissions);
        assert!(options_for_prompt(&plan_mode, "test").check.is_empty());

        let mut read_only = options.clone();
        let mut role = crate::team::Role::new("auditor", "Auditor");
        role.read_only = true;
        read_only.role_slug = Some("auditor".into());
        read_only.team = Some(crate::workers::Plan {
            data_dir: app.data_dir.clone(),
            roles: Vec::new(),
            roster: vec![role],
            project_id: "test-project".into(),
            lead_instructions: String::new(),
            lead_slug: "auditor".into(),
            root: workspace.path().to_path_buf(),
            depth: 0,
            max_concurrent: 1,
            staffing_mode: Default::default(),
            helpers: false,
            registered: true,
        });
        assert!(options_for_prompt(&read_only, "test").check.is_empty());
    }

    #[test]
    fn failed_attempt_history_restores_each_error_once_with_current_recovery() {
        let (_data, workspace, app, mut previous, _owner) = run_fixture(RunStatus::Failed, None);
        previous.answer = Some("partial response before failure".into());
        previous.error = Some("earlier distinct failure".into());
        app.runs.save(&previous).unwrap();

        let mut next = RunRecord::pending(
            workspace.path(),
            "continue after the earlier failure",
            "test-model",
            "http://127.0.0.1:8296/v1",
            "low",
        );
        next.resumed_from = Some(previous.id.clone());
        let (mut latest, _owner) = app.runs.start(next).unwrap();
        latest.status = RunStatus::Failed;
        latest.answer = Some("another partial response".into());
        latest.error = Some("agent reached the turn limit".into());
        app.runs.save(&latest).unwrap();
        std::fs::write(workspace.path().join("Cargo.toml"), "[package]\n").unwrap();

        let options = app.options(workspace.path().to_owned());
        let mut display = Display::new(Some(&latest));
        display.restore_transcript(&app, &latest, &options);
        display.restore_transcript(&app, &latest, &options);

        let failures = display
            .rows
            .iter()
            .filter(|(label, _)| label == "error")
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0], "earlier distinct failure");
        assert!(failures[1].starts_with("Attempt stopped: turn limit reached."));
        assert!(!failures[1].contains("--check"));
        assert_eq!(
            display
                .rows
                .iter()
                .map(|(label, _)| label.as_str())
                .take(6)
                .collect::<Vec<_>>(),
            ["you", "assistant", "error", "you", "assistant", "error"]
        );

        display.push("error", "Could not load session history: test failure");
        display.restore_transcript(&app, &latest, &options);
        assert!(display.rows.iter().any(|(label, text)| {
            label == "error" && text == "Could not load session history: test failure"
        }));
        assert_eq!(
            display
                .rows
                .iter()
                .filter(|(label, _)| label == "error")
                .count(),
            3
        );
        display.attempt_started();
        assert!(display.rows.iter().any(|(label, text)| {
            label == "error" && text == "Attempt stopped: turn limit reached."
        }));
        assert!(!display.rows.iter().any(|(label, text)| {
            label == "error" && text.contains("Send a follow-up to continue.")
        }));

        let mut stopped = latest.clone();
        stopped.status = RunStatus::Stopped;
        let mut stopped_display = Display::new(Some(&stopped));
        stopped_display.restore_transcript(&app, &stopped, &options);
        let stopped_error = stopped_display
            .rows
            .iter()
            .rfind(|(label, _)| label == "error")
            .map(|(_, text)| text.as_str())
            .unwrap();
        assert_eq!(stopped_error, "agent reached the turn limit");
    }

    #[test]
    fn activity_panel_keeps_all_rows_in_order_and_opens_at_the_latest() {
        let mut display = Display::new(None);
        for index in 0..20 {
            display.push("tool", format!("call {index}"));
        }
        display.push("decision", "approved request");
        display.push("assistant", "not activity");

        let activity = display.activity();
        assert!(activity.contains("tool  call 0"));
        assert!(activity.contains("tool  call 19"));
        assert!(activity.contains("decision  approved request"));
        assert!(activity.find("tool  call 0").unwrap() < activity.find("tool  call 19").unwrap());
        assert!(
            activity.find("tool  call 19").unwrap()
                < activity.find("decision  approved request").unwrap()
        );
        assert!(!activity.contains("not activity"));

        display.show_info(InfoPane::Activity);
        assert!(matches!(
            display.panel,
            Some(Panel::Info {
                scroll: u16::MAX,
                ..
            })
        ));
    }

    #[test]
    fn team_details_focus_the_role_and_show_the_latest_worker_activity() {
        let (_data, workspace, app, _run, _owner) = run_fixture(RunStatus::Completed, None);
        let options = app.options(workspace.path().to_owned());
        let lead = crate::team::Role::new("assistant", "Assistant");
        let mut reviewer = crate::team::Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("assistant".into());
        reviewer.instructions = "Inspect the test coverage".into();

        let mut report = RunRecord::pending(
            workspace.path(),
            "Inspect the error handling tests and report gaps",
            "test-model",
            "http://127.0.0.1:8296/v1",
            "medium",
        );
        report.role = Some("reviewer".into());
        report.team_run_id = Some("attempt-1".into());
        report.updated_ms = crate::run_store::now_ms();
        report.status = RunStatus::Completed;
        report.answer = Some("Found one missing timeout case.".into());

        let mut menu = TeamMenu {
            roles: vec![lead, reviewer],
            reports: vec![report],
            lead: "assistant".into(),
            enabled: false,
            selected: 0,
            scroll: 0,
            delegated: true,
        };
        let lead_details = menu.details(&options, "working");
        assert!(lead_details.contains(&format!("{} - team lead", crate::brand::NAME)));
        assert!(lead_details.contains("Role    Assistant (assistant)"));
        assert!(
            lead_details.contains("Recent activity\nReviewer - completed - just now"),
            "{lead_details}"
        );
        assert!(lead_details.contains("Task  Inspect the error handling tests and report gaps"));
        assert!(lead_details.contains("Result  Found one missing timeout case."));

        menu.selected = 1;
        let reviewer_details = menu.details(&options, "working");
        assert!(reviewer_details.contains(&format!("{} - team role", crate::brand::NAME)));
        assert!(reviewer_details.contains("Role    Reviewer (reviewer)"));
        assert!(reviewer_details.contains("Reports to  Assistant"));
        assert!(reviewer_details.contains("Instructions\nInspect the test coverage"));
    }

    #[test]
    fn a_solo_lead_with_built_in_helpers_is_not_called_a_team_lead() {
        let (_data, workspace, app, _run, _owner) = run_fixture(RunStatus::Completed, None);
        let options = app.options(workspace.path().to_owned());
        let menu = TeamMenu {
            roles: vec![
                crate::team::Role::new("assistant", "Assistant"),
                crate::workers::helpers::HelperKind::Explore.role("assistant"),
            ],
            reports: Vec::new(),
            lead: "assistant".into(),
            enabled: false,
            selected: 0,
            scroll: 0,
            delegated: false,
        };
        let details = menu.details(&options, "ready");
        assert!(
            details.starts_with(&format!("{} - assistant\n", crate::brand::NAME)),
            "{details}"
        );
        assert!(!details.contains("team lead"), "{details}");
    }

    #[test]
    fn team_activity_summaries_collapse_lines_and_fit_the_given_width() {
        assert_eq!(
            activity_summary("Inspect\n\tall tests", 20),
            "Inspect all tests"
        );
        assert_eq!(activity_summary("abcdefghij extra", 10), "abcdefghi…");
        assert_eq!(activity_summary("anything", 0), "");
    }

    #[test]
    fn transcript_pages_pin_the_top_until_page_down_reaches_latest() {
        let mut display = Display::new(None);
        display.remember_transcript_scroll_limit(30);

        display.page_transcript(false);
        assert_eq!(display.transcript_scroll_top, Some(25));
        display.remember_transcript_scroll_limit(40); // New output extends the transcript.
        assert_eq!(display.transcript_scroll(), Some(25));

        display.page_transcript(false);
        assert_eq!(display.transcript_scroll_top, Some(20));
        display.page_transcript(true);
        assert_eq!(display.transcript_scroll_top, Some(25));
        display.page_transcript(true);
        display.page_transcript(true);
        display.page_transcript(true);
        assert_eq!(display.transcript_scroll_top, None);

        display.page_transcript(false);
        assert_eq!(display.transcript_scroll_top, Some(35));
        display.follow_transcript();
        assert_eq!(display.transcript_scroll(), None);
    }

    #[test]
    fn plan_marks_in_progress_work_unfinished_after_failure_and_clears_on_start() {
        let (_data, workspace, app, _run, _owner) = run_fixture(RunStatus::Completed, None);
        let mut options = app.options(workspace.path().to_owned());
        let mut history = Vec::new();
        let mut display = Display::new(None);
        display.status = "failed".into();
        display.plan = vec![
            PlanStep {
                task: "finish implementation".into(),
                status: crate::agent::StepStatus::InProgress,
            },
            PlanStep {
                task: "run checks".into(),
                status: crate::agent::StepStatus::Pending,
            },
        ];

        command(&app, &mut options, "/plan", &mut history, &mut display).unwrap();
        assert!(
            display
                .rows
                .last()
                .unwrap()
                .1
                .contains("unfinished  finish implementation")
        );
        assert!(
            display
                .rows
                .last()
                .unwrap()
                .1
                .contains("pending  run checks")
        );

        display.attempt_started();
        assert!(display.plan.is_empty());
        assert!(
            display
                .rows
                .last()
                .unwrap()
                .1
                .contains("unfinished  finish implementation")
        );
    }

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
    fn fullscreen_approval_requires_an_explicit_decision() {
        for initial in [None, Some(ApprovalChoice::Once), Some(ApprovalChoice::Deny)] {
            for (number, allow) in ('1'..='4').zip(ApprovalChoice::ALL) {
                assert_eq!(
                    approval_reply(KeyCode::Char(number), KeyModifiers::NONE, initial),
                    None
                );
                let selection = select_approval(KeyCode::Char(number), initial, |_| true);
                assert_eq!(
                    approval_reply(KeyCode::Enter, KeyModifiers::NONE, selection),
                    Some(allow)
                );
            }
        }
        assert_eq!(
            approval_reply(KeyCode::Enter, KeyModifiers::NONE, None),
            None
        );
        for choice in ApprovalChoice::ALL.map(Some) {
            assert_eq!(
                approval_reply(KeyCode::Enter, KeyModifiers::NONE, choice),
                choice
            );
            assert_eq!(
                approval_reply(KeyCode::Enter, KeyModifiers::SHIFT, choice),
                None
            );
        }
        assert_eq!(
            approval_reply(KeyCode::Char('y'), KeyModifiers::NONE, None),
            None
        );
        assert_eq!(
            approval_reply(KeyCode::Char('n'), KeyModifiers::NONE, None),
            None
        );
        assert_eq!(
            approval_reply(KeyCode::Char('y'), KeyModifiers::CONTROL, None),
            Some(ApprovalChoice::Once)
        );
        assert_eq!(
            approval_reply(KeyCode::Char('n'), KeyModifiers::CONTROL, None),
            Some(ApprovalChoice::Deny)
        );
    }

    #[test]
    fn palette_selects_without_losing_arguments_or_executing_incomplete_commands() {
        for (input, choice, ready, result) in [
            ("/sess", 0, true, "/sessions"),
            ("/sess", 1, false, "/session "),
            ("/tea", 0, true, "/team"),
            ("/role ", 0, false, "/role "),
            ("/decide A1", 0, false, "/decide A1"),
            ("/nowhere", 0, false, "/nowhere"),
            ("/q", 0, false, "/quit"),
            ("/quit", 0, true, "/quit"),
            ("/exit", 0, true, "/exit"),
            ("/open", 0, false, "/open "),
            ("/open A7", 0, true, "/open A7"),
            ("/run", 0, false, "/run "),
            ("/runs", 0, true, "/runs"),
        ] {
            let mut display = Display::new(None);
            display.insert(input);
            display.command_selection = choice;
            assert_eq!(display.prepare_submission(), ready, "{input}");
            assert_eq!(display.composer, result, "{input}");
        }
        let mut display = Display::new(None);
        display.insert("/tea reviewer");
        display.cursor = 4;
        assert!(display.prepare_submission());
        assert_eq!(display.composer, "/team reviewer");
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

    #[test]
    fn shell_events_label_the_activity_and_record_one_ran_row() {
        let mut display = Display::new(None);
        display.apply(Event::Tool {
            name: "bash".into(),
            running: true,
            ok: true,
        });
        assert_eq!(display.status, "running command");
        display.apply(Event::Shell {
            command: "npm   test\n  -- --ci".into(),
            running: true,
            exit_code: None,
            timed_out: false,
        });
        assert_eq!(display.status, "running `npm test -- --ci`");
        display.apply(Event::Tool {
            name: "bash".into(),
            running: false,
            ok: true,
        });
        display.apply(Event::Shell {
            command: "npm   test\n  -- --ci".into(),
            running: false,
            exit_code: Some(1),
            timed_out: false,
        });
        display.apply(Event::Shell {
            command: "sleep 999".into(),
            running: false,
            exit_code: None,
            timed_out: true,
        });
        let rows = display
            .rows
            .iter()
            .filter(|(label, _)| label == "shell" || label == "tool")
            .map(|(label, text)| (label.as_str(), text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("shell", "npm test -- --ci\nexit 1"),
                ("shell", "sleep 999\ntimed out")
            ]
        );
        // A call refused before it ran still shows as a failed tool.
        display.apply(Event::Tool {
            name: "bash".into(),
            running: false,
            ok: false,
        });
        assert!(
            display
                .rows
                .iter()
                .any(|(label, text)| label == "tool" && text == "bash failed")
        );
    }

    #[test]
    fn a_delivered_steering_message_replaces_its_queued_row_with_a_turn() {
        let mut display = Display::new(None);
        display.push("you", "first");
        display.push("queued", "look at height\nSends after the current step");
        display.apply(Event::Steered("look at height".into()));
        let rows = display
            .rows
            .iter()
            .map(|(label, text)| (label.as_str(), text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(rows, [("you", "first"), ("you", "look at height")]);
    }

    #[test]
    fn an_unsent_steering_message_returns_to_the_draft_ahead_of_newer_text() {
        let mut display = Display::new(None);
        display.restore_draft("look at height");
        assert_eq!(display.composer, "look at height");
        assert_eq!(display.cursor, display.composer.len());
        display.composer = "and width".into();
        display.restore_draft("look at height");
        assert_eq!(display.composer, "look at height\nand width");
    }

    #[test]
    fn shift_tab_cycles_modes_from_least_to_most_autonomous_and_wraps() {
        use crate::permissions::Mode;
        let mut mode = Mode::ReadOnly;
        let mut seen = vec![mode];
        for _ in 0..4 {
            mode = next_mode(mode);
            seen.push(mode);
        }
        assert_eq!(
            seen,
            [
                Mode::ReadOnly,
                Mode::Ask,
                Mode::Auto,
                Mode::Yolo,
                Mode::ReadOnly
            ]
        );
        // A mode outside the cycle re-enters it at the safest step.
        assert_eq!(next_mode(Mode::AcceptEdits), Mode::ReadOnly);
    }
}
