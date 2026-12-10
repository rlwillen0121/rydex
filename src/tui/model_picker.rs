//! Model and reasoning-effort picker (F2 / F3, `/model`, `/effort`).
//!
//! CONTRACT (owned by the coordinator; keep these signatures stable):
//! - `ModelPicker::open` builds the picker from the active route.
//! - `set_catalog` is called whenever the connection's model catalog changes
//!   (loading -> ready/unavailable). It must keep the highlighted model stable.
//! - `key` / `paste` drive it; `PickerAction::Apply` carries the final
//!   (model, effort) pair. The caller applies it to the session route.
//! - `draw` / `preferred_height` render it inside the panel area.
//!
//! Layout (inside the panel frame):
//!
//! ```text
//! Search: gpt▏
//! 3 of 42 models match
//! Models                         Effort
//! › gpt-5        400k ctx · ● current   low
//!   gpt-5-mini         400k ctx       › medium ● current
//!   Use “gpt-5-codex-x”   custom id     high
//! Next message: gpt-5 · medium (unchanged)
//! ```

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};

use crate::model::{DiscoveredModel, Protocol};
use crate::team::ReasoningEffort;
use crate::tui_view::{
    MUTED, WARNING, accent, fit_label, panel_block, sanitize_terminal, selected_style,
};

const MAX_FILTER_CHARS: usize = 200;
const MAX_MODEL_ID_BYTES: usize = 200;
const MAX_EFFORT_BYTES: usize = 32;
const MAX_CATALOG: usize = 2_000;
const PAGE_STEP: usize = 8;
/// Search, catalog status, a spacer, column headers, a spacer, and the summary.
const FIXED_LINES: u16 = 6;
const MIN_BODY_ROWS: u16 = 3;
const MAX_BODY_ROWS: u16 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerFocus {
    Model,
    Effort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogState {
    Loading,
    Ready,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PickerAction {
    Stay,
    Close,
    Apply {
        model: String,
        effort: String,
        /// Swarm mode for the next message; `None` when it was not offered.
        swarm: Option<bool>,
    },
}

pub(crate) struct ModelPicker {
    current_model: String,
    current_effort: String,
    protocol: Protocol,
    focus: PickerFocus,
    /// Sanitized one-line connection label for the title and status line.
    connection: Option<String>,
    state: CatalogState,
    /// The current model first (always present), then the catalog in order.
    entries: Vec<Entry>,
    /// Number of entries that came from the provider catalog.
    listed: usize,
    rows: Vec<Row>,
    filter: String,
    /// Stable highlighted row, kept even when a filter temporarily hides it.
    selection: Selection,
    /// The effort the user asked for. The pending effort is the nearest level
    /// the highlighted model offers, so browsing models never loses the choice.
    desired_effort: String,
    /// Swarm mode as the session has it, and as this picker will leave it.
    /// `None` when the session cannot swarm.
    current_swarm: Option<bool>,
    swarm: Option<bool>,
}

struct Entry {
    id: String,
    lower: String,
    label: String,
    efforts: Option<Vec<String>>,
    context_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Entry(usize),
    /// "Use “<filter>”": the typed id, for models the catalog does not list.
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Selection {
    Model(String),
    Custom,
}

impl ModelPicker {
    /// `connection` is a short label for the active connection (or endpoint
    /// host) shown in the picker title so the user knows which catalog this is.
    pub(crate) fn open(
        current_model: &str,
        current_effort: &str,
        protocol: Protocol,
        connection: Option<String>,
        focus: PickerFocus,
    ) -> Self {
        let connection = connection
            .map(|label| one_line(&label))
            .filter(|label| !label.is_empty());
        let mut picker = Self {
            current_model: current_model.to_owned(),
            current_effort: current_effort.to_owned(),
            protocol,
            focus,
            connection,
            state: CatalogState::Loading,
            entries: Vec::new(),
            listed: 0,
            rows: Vec::new(),
            filter: String::new(),
            selection: Selection::Model(current_model.to_owned()),
            desired_effort: current_effort.to_owned(),
            current_swarm: None,
            swarm: None,
        };
        picker.set_catalog(&[], CatalogState::Loading);
        picker
    }

    /// Offer the swarm toggle under the effort levels (Tab while choosing
    /// effort), starting from the session's current setting.
    pub(crate) fn offer_swarm(&mut self, on: bool) {
        self.current_swarm = Some(on);
        self.swarm = Some(on);
    }

    pub(crate) fn set_catalog(&mut self, models: &[DiscoveredModel], state: CatalogState) {
        self.state = state;
        self.entries.clear();
        if !self.current_model.is_empty() {
            let listed = models.iter().find(|model| model.id == self.current_model);
            self.entries.push(Entry::new(
                &self.current_model,
                listed.and_then(|model| model.effort_levels.as_deref()),
                listed.and_then(|model| model.context_tokens),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        seen.insert(self.current_model.as_str());
        let mut listed = usize::from(models.iter().any(|m| m.id == self.current_model));
        for model in models {
            if self.entries.len() >= MAX_CATALOG {
                break;
            }
            if model.id.is_empty()
                || model.id.chars().any(char::is_control)
                || !seen.insert(model.id.as_str())
            {
                continue;
            }
            listed += 1;
            self.entries.push(Entry::new(
                &model.id,
                model.effort_levels.as_deref(),
                model.context_tokens,
            ));
        }
        self.listed = listed;
        self.rebuild_rows();
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> PickerAction {
        match key.code {
            KeyCode::Esc => {
                if self.filter.is_empty() {
                    PickerAction::Close
                } else {
                    self.filter.clear();
                    self.rebuild_rows();
                    PickerAction::Stay
                }
            }
            KeyCode::Enter => self.apply(),
            // While choosing effort, Tab switches swarm mode on or off.
            KeyCode::Tab if self.focus == PickerFocus::Effort && self.swarm.is_some() => {
                self.swarm = self.swarm.map(|on| !on);
                PickerAction::Stay
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    PickerFocus::Model => PickerFocus::Effort,
                    PickerFocus::Effort => PickerFocus::Model,
                };
                PickerAction::Stay
            }
            KeyCode::Left => {
                self.focus = PickerFocus::Model;
                PickerAction::Stay
            }
            KeyCode::Right => {
                self.focus = PickerFocus::Effort;
                PickerAction::Stay
            }
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-(PAGE_STEP as isize)),
            KeyCode::PageDown => self.step(PAGE_STEP as isize),
            KeyCode::Home => self.step(isize::MIN / 2),
            KeyCode::End => self.step(isize::MAX / 2),
            KeyCode::Backspace => {
                if self.filter.pop().is_some() {
                    self.focus = PickerFocus::Model;
                    self.rebuild_rows();
                }
                PickerAction::Stay
            }
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_rows();
                }
                PickerAction::Stay
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && !ch.is_control() =>
            {
                if self.filter.chars().count() < MAX_FILTER_CHARS {
                    self.filter.push(ch);
                    self.focus = PickerFocus::Model;
                    self.rebuild_rows();
                }
                PickerAction::Stay
            }
            _ => PickerAction::Stay,
        }
    }

    pub(crate) fn paste(&mut self, text: &str) {
        let remaining = MAX_FILTER_CHARS.saturating_sub(self.filter.chars().count());
        let before = self.filter.len();
        self.filter.extend(
            text.trim()
                .chars()
                .filter(|ch| !ch.is_control())
                .take(remaining),
        );
        if self.filter.len() != before {
            self.focus = PickerFocus::Model;
            self.rebuild_rows();
        }
    }

    /// Panel height including the frame (or title row). It depends on the
    /// catalog size, never on the filter, so typing does not make it jump.
    pub(crate) fn preferred_height(&self, area: Rect, plain: bool) -> u16 {
        if area.height == 0 {
            return 0;
        }
        let framed = !plain && area.width >= 30 && area.height >= 6;
        let chrome = if framed { 2 } else { 1 };
        (chrome + FIXED_LINES + self.body_rows()).min(area.height)
    }

    pub(crate) fn draw(&self, frame: &mut Frame<'_>, area: Rect, plain: bool) {
        if area.is_empty() {
            return;
        }
        let sep = separator(plain);
        let title = match &self.connection {
            Some(connection) => format!("Model{sep}{connection}"),
            None => "Model".to_owned(),
        };
        let panel = panel_block(&title, plain, area);
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        if inner.is_empty() {
            return;
        }

        // Priority when space is short: search, body, summary, status, headers, hints.
        let mut spare = inner.height.saturating_sub(3);
        let mut take = || {
            let show = spare > 0;
            spare = spare.saturating_sub(1);
            show
        };
        let show_status = take();
        let show_headers = take();
        let show_head_gap = take();
        let show_summary_gap = take();
        let height = |show: bool| Constraint::Length(u16::from(show));
        let [search, status, _, headers, body, _, summary] = Layout::vertical([
            Constraint::Length(1),
            height(show_status),
            height(show_head_gap),
            height(show_headers),
            Constraint::Min(1),
            height(show_summary_gap),
            Constraint::Length(1),
        ])
        .areas(inner);

        frame.render_widget(Paragraph::new(self.search_line(plain)), search);
        if show_status {
            let (text, color) = self.status_line(plain);
            frame.render_widget(
                Paragraph::new(fit_label(&text, usize::from(status.width), plain))
                    .style(foreground(color, plain)),
                status,
            );
        }

        let effort_width = (inner.width / 3).clamp(12, 24).min(inner.width / 2);
        let column = |area: Rect| {
            Layout::horizontal([
                Constraint::Min(1),
                Constraint::Length(2),
                Constraint::Length(effort_width),
            ])
            .areas::<3>(area)
        };
        if show_headers {
            let [models, _, efforts] = column(headers);
            let model_focus = self.focus == PickerFocus::Model;
            frame.render_widget(Paragraph::new(header("Models", model_focus, plain)), models);
            frame.render_widget(
                Paragraph::new(header("Effort", !model_focus, plain)),
                efforts,
            );
        }
        let [models, _, efforts] = column(body);
        self.draw_models(frame, models, plain);
        self.draw_efforts(frame, efforts, plain);

        frame.render_widget(
            Paragraph::new(fit_label(
                &self.summary(plain),
                usize::from(summary.width),
                plain,
            ))
            .style(strong(Color::Reset, plain)),
            summary,
        );
    }

    // ----- state -----

    fn rebuild_rows(&mut self) {
        let needle = self.filter.to_lowercase();
        self.rows = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.lower.contains(&needle))
            .map(|(index, _)| Row::Entry(index))
            .collect();
        let exact = self.entries.iter().any(|entry| entry.id == self.filter);
        if !self.filter.is_empty() && !exact && is_safe_model_id(&self.filter) {
            self.rows.push(Row::Custom);
        }
        // A typed id that now appears in the catalog keeps its highlight.
        if self.selection == Selection::Custom && exact {
            self.selection = Selection::Model(self.filter.clone());
        }
    }

    fn selected_row(&self) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }
        self.rows
            .iter()
            .position(|row| match (&self.selection, row) {
                (Selection::Custom, Row::Custom) => true,
                (Selection::Model(id), Row::Entry(index)) => self.entries[*index].id == *id,
                _ => false,
            })
            .or(Some(0))
    }

    /// The highlighted model row's id, if any row is visible.
    fn highlighted_model(&self) -> Option<&str> {
        self.selected_row().map(|index| match self.rows[index] {
            Row::Entry(entry) => self.entries[entry].id.as_str(),
            Row::Custom => self.filter.as_str(),
        })
    }

    /// The model Enter applies: the highlighted row, else the current model.
    fn pending_model(&self) -> &str {
        self.highlighted_model().unwrap_or(&self.current_model)
    }

    fn pending_entry(&self) -> Option<&Entry> {
        let id = self.pending_model();
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// Effort levels for the pending model: advertised ones, else the protocol
    /// defaults. The current effort is added when the model is the current one
    /// or advertises nothing, so a nonstandard value (e.g. "none") stays visible.
    fn offered_efforts(&self) -> Vec<String> {
        let entry = self.pending_entry();
        efforts_for(
            entry.and_then(|entry| entry.efforts.as_deref()),
            self.pending_model() == self.current_model,
            &self.current_effort,
            self.protocol,
        )
    }

    fn pending_effort(&self) -> String {
        nearest_effort(&self.desired_effort, &self.offered_efforts())
    }

    fn step(&mut self, delta: isize) -> PickerAction {
        match self.focus {
            PickerFocus::Model => {
                if let Some(current) = self.selected_row() {
                    let next = clamp_step(current, delta, self.rows.len());
                    self.selection = match self.rows[next] {
                        Row::Entry(index) => Selection::Model(self.entries[index].id.clone()),
                        Row::Custom => Selection::Custom,
                    };
                }
            }
            PickerFocus::Effort => {
                let offered = self.offered_efforts();
                if !offered.is_empty() {
                    let pending = self.pending_effort();
                    let current = offered.iter().position(|e| *e == pending).unwrap_or(0);
                    self.desired_effort =
                        offered[clamp_step(current, delta, offered.len())].clone();
                }
            }
        }
        PickerAction::Stay
    }

    fn apply(&self) -> PickerAction {
        let model = match (self.focus, self.highlighted_model()) {
            (_, Some(model)) => model,
            (PickerFocus::Effort, None) if !self.current_model.is_empty() => &self.current_model,
            _ => return PickerAction::Stay,
        };
        PickerAction::Apply {
            model: model.to_owned(),
            effort: self.pending_effort(),
            swarm: self.swarm,
        }
    }

    fn body_rows(&self) -> u16 {
        let models = if self.state == CatalogState::Loading {
            usize::from(MAX_BODY_ROWS)
        } else {
            self.entries.len() + 1 // room for a "Use …" row
        };
        let efforts = self
            .entries
            .iter()
            .map(|entry| {
                efforts_for(
                    entry.efforts.as_deref(),
                    entry.id == self.current_model,
                    &self.current_effort,
                    self.protocol,
                )
                .len()
            })
            .chain(std::iter::once(default_efforts(self.protocol).len() + 1))
            .max()
            .unwrap_or(0)
            // A spacer and the swarm toggle sit under the levels.
            + if self.swarm.is_some() { 2 } else { 0 };
        let rows = models.max(efforts).min(usize::from(MAX_BODY_ROWS)) as u16;
        rows.clamp(MIN_BODY_ROWS, MAX_BODY_ROWS)
    }

    // ----- rendering -----

    fn search_line(&self, plain: bool) -> Line<'static> {
        if self.filter.is_empty() {
            return Line::styled(
                "Search: type a model name or id".to_owned(),
                foreground(MUTED, plain),
            );
        }
        let mut spans = vec![
            Span::styled("Search: ", foreground(MUTED, plain)),
            Span::styled(one_line(&self.filter), foreground(Color::Reset, plain)),
        ];
        if !plain && self.focus == PickerFocus::Model {
            spans.push(Span::styled("▏", foreground(accent(), plain)));
        }
        Line::from(spans)
    }

    fn status_line(&self, plain: bool) -> (String, Color) {
        let dash = if plain { "-" } else { "—" };
        let from = self
            .connection
            .as_deref()
            .map(|connection| format!(" from {connection}"))
            .unwrap_or_default();
        match self.state {
            CatalogState::Loading => (
                format!("Loading models{from}{}", if plain { "..." } else { "…" }),
                MUTED,
            ),
            CatalogState::Unavailable => (
                format!("Model list unavailable {dash} type a model id"),
                WARNING,
            ),
            CatalogState::Ready if self.listed == 0 => (
                format!("No models listed{from} {dash} type a model id"),
                MUTED,
            ),
            CatalogState::Ready => {
                let pending = self.pending_effort();
                if pending != self.desired_effort {
                    let arrow = if plain { "->" } else { "→" };
                    return (
                        format!(
                            "{} {arrow} {} (not offered by this model)",
                            one_line(&self.desired_effort),
                            one_line(&pending)
                        ),
                        MUTED,
                    );
                }
                let total = count_label(self.listed, "model", "models");
                let text = if self.filter.is_empty() {
                    format!("{total}{from}")
                } else {
                    let matching = self
                        .rows
                        .iter()
                        .filter(|row| matches!(row, Row::Entry(_)))
                        .count();
                    format!("{matching} of {total} match")
                };
                (text, MUTED)
            }
        }
    }

    fn draw_models(&self, frame: &mut Frame<'_>, area: Rect, plain: bool) {
        if area.is_empty() {
            return;
        }
        let Some(selected) = self.selected_row() else {
            let message = if self.filter.is_empty() {
                "Type a model id.".to_owned()
            } else {
                "No match. Backspace edits; Ctrl+U clears.".to_owned()
            };
            frame.render_widget(
                Paragraph::new(fit_label(&message, usize::from(area.width), plain))
                    .style(foreground(MUTED, plain)),
                area,
            );
            return;
        };
        let capacity = usize::from(area.height.max(1));
        let start = selected.saturating_sub(capacity - 1);
        let end = (start + capacity).min(self.rows.len());
        let items = self.rows[start..end]
            .iter()
            .map(|row| self.model_item(*row, area.width, plain))
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_selected(Some(selected - start));
        frame.render_stateful_widget(
            focus_list(items, self.focus == PickerFocus::Model, plain),
            area,
            &mut state,
        );
    }

    fn model_item(&self, row: Row, width: u16, plain: bool) -> ListItem<'static> {
        let body = usize::from(width).saturating_sub(2);
        let (label, mut meta, label_style) = match row {
            Row::Entry(index) => {
                let entry = &self.entries[index];
                let mut meta = Vec::new();
                if let Some(tokens) = entry.context_tokens {
                    meta.push(format!("{} ctx", crate::tui_view::compact_tokens(tokens)));
                }
                if entry.id == self.current_model {
                    meta.push(current_marker(plain).to_owned());
                }
                (entry.label.clone(), meta, foreground(Color::Reset, plain))
            }
            Row::Custom => {
                let (open, close) = if plain { ("\"", "\"") } else { ("“", "”") };
                (
                    format!("Use {open}{}{close}", one_line(&self.filter)),
                    vec!["custom id".to_owned()],
                    foreground(Color::Reset, plain),
                )
            }
        };
        let sep = separator(plain);
        let mut meta_text = meta.join(sep);
        // Drop the context size, then all metadata, before squeezing the id.
        while !meta.is_empty() && Span::raw(meta_text.as_str()).width() + 12 > body {
            meta.remove(0);
            meta_text = meta.join(sep);
        }
        let meta_width = Span::raw(meta_text.as_str()).width();
        let label_width = body.saturating_sub(if meta_width > 0 { meta_width + 1 } else { 0 });
        let label = fit_label(&label, label_width, plain);
        let gap = body.saturating_sub(Span::raw(label.as_str()).width() + meta_width);
        ListItem::new(Line::from(vec![
            Span::styled(label, label_style),
            Span::raw(" ".repeat(gap)),
            Span::styled(meta_text, foreground(MUTED, plain)),
        ]))
    }

    fn draw_efforts(&self, frame: &mut Frame<'_>, area: Rect, plain: bool) {
        if area.is_empty() {
            return;
        }
        let offered = self.offered_efforts();
        if offered.is_empty() {
            return;
        }
        // The swarm toggle takes the last row when there is one to spare.
        let area = match self.swarm {
            Some(on) if area.height >= 3 => {
                let row = Rect {
                    y: area.bottom() - 1,
                    height: 1,
                    ..area
                };
                let (text, style) = match (on, plain) {
                    (true, true) => ("  [x] Swarm on", strong(Color::Reset, plain)),
                    (false, true) => ("  [ ] Swarm off", foreground(MUTED, plain)),
                    (true, false) => ("  ◆ Swarm on", strong(crate::tui_view::SWARM, plain)),
                    (false, false) => ("  ◇ Swarm off", foreground(MUTED, plain)),
                };
                frame.render_widget(
                    Paragraph::new(fit_label(text, usize::from(row.width), plain)).style(style),
                    row,
                );
                Rect {
                    height: area.height - 2,
                    ..area
                }
            }
            _ => area,
        };
        let pending = self.pending_effort();
        let selected = offered.iter().position(|e| *e == pending).unwrap_or(0);
        let capacity = usize::from(area.height.max(1));
        let start = selected.saturating_sub(capacity - 1);
        let end = (start + capacity).min(offered.len());
        let body = usize::from(area.width).saturating_sub(2);
        let items = offered[start..end]
            .iter()
            .map(|effort| {
                let text = one_line(effort);
                if *effort == self.current_effort {
                    let marker = format!(" {}", current_marker(plain));
                    let room = body.saturating_sub(Span::raw(marker.as_str()).width());
                    return ListItem::new(Line::from(vec![
                        Span::styled(
                            fit_label(&text, room, plain),
                            foreground(Color::Reset, plain),
                        ),
                        Span::styled(marker, foreground(MUTED, plain)),
                    ]));
                }
                ListItem::new(Line::styled(
                    fit_label(&text, body, plain),
                    foreground(Color::Reset, plain),
                ))
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_selected(Some(selected - start));
        frame.render_stateful_widget(
            focus_list(items, self.focus == PickerFocus::Effort, plain),
            area,
            &mut state,
        );
    }

    fn summary(&self, plain: bool) -> String {
        let model = self.pending_model();
        let effort = self.pending_effort();
        let unchanged = model == self.current_model
            && effort == self.current_effort
            && self.swarm == self.current_swarm;
        format!(
            "Next message: {}{}{}{}{}",
            one_line(model),
            separator(plain),
            one_line(&effort),
            if self.swarm == Some(true) {
                format!("{}swarm", separator(plain))
            } else {
                String::new()
            },
            if unchanged { " (unchanged)" } else { "" }
        )
    }

    /// Key hints for the shared footer, shown once instead of inside the panel.
    pub(crate) fn footer_hints(&self) -> &'static [(&'static str, &'static str)] {
        let clearing = !self.filter.is_empty();
        if self.focus == PickerFocus::Effort && self.swarm.is_some() {
            return if clearing {
                &[
                    ("↑/↓", "level"),
                    ("Tab", "swarm"),
                    ("←", "model"),
                    ("Enter", "apply"),
                    ("Esc", "clear"),
                ]
            } else {
                &[
                    ("↑/↓", "level"),
                    ("Tab", "swarm"),
                    ("←", "model"),
                    ("Enter", "apply"),
                    ("Esc", "cancel"),
                ]
            };
        }
        match (self.focus, clearing) {
            (PickerFocus::Model, false) => &[
                ("Type", "to search"),
                ("Tab", "effort"),
                ("Enter", "apply"),
                ("Esc", "cancel"),
            ],
            (PickerFocus::Model, true) => &[
                ("Type", "to search"),
                ("Tab", "effort"),
                ("Enter", "apply"),
                ("Esc", "clear"),
            ],
            (PickerFocus::Effort, false) => &[
                ("↑/↓", "level"),
                ("Tab", "model"),
                ("Enter", "apply"),
                ("Esc", "cancel"),
            ],
            (PickerFocus::Effort, true) => &[
                ("↑/↓", "level"),
                ("Tab", "model"),
                ("Enter", "apply"),
                ("Esc", "clear"),
            ],
        }
    }
}

impl Entry {
    fn new(id: &str, efforts: Option<&[String]>, context_tokens: Option<u64>) -> Self {
        let efforts = efforts.map(|levels| {
            let mut clean: Vec<String> = Vec::new();
            for level in levels {
                let level = level.trim();
                if is_safe_effort(level) && !clean.iter().any(|seen| seen == level) {
                    clean.push(level.to_owned());
                }
            }
            clean
        });
        Self {
            id: id.to_owned(),
            lower: id.to_lowercase(),
            label: one_line(id),
            efforts: efforts.filter(|levels| !levels.is_empty()),
            context_tokens: context_tokens.filter(|tokens| *tokens > 0),
        }
    }
}

fn efforts_for(
    advertised: Option<&[String]>,
    is_current_model: bool,
    current_effort: &str,
    protocol: Protocol,
) -> Vec<String> {
    let mut offered: Vec<String> = match advertised {
        Some(levels) => levels.to_vec(),
        None => default_efforts(protocol)
            .iter()
            .map(|level| (*level).to_owned())
            .collect(),
    };
    let include_current = is_current_model || advertised.is_none();
    if include_current && !current_effort.is_empty() && !offered.iter().any(|e| e == current_effort)
    {
        // Keep rank order for known levels; unknown ones (e.g. "none") go first.
        let position = effort_rank(current_effort)
            .map(|rank| {
                offered
                    .iter()
                    .position(|level| effort_rank(level).is_some_and(|other| other > rank))
                    .unwrap_or(offered.len())
            })
            .unwrap_or(0);
        offered.insert(position, current_effort.to_owned());
    }
    offered
}

/// Effort levels to offer when the provider does not advertise any.
pub(crate) fn default_efforts(protocol: Protocol) -> &'static [&'static str] {
    match protocol {
        Protocol::ChatCompletions => &["low", "medium", "high"],
        Protocol::OpenAiResponses => &["low", "medium", "high", "xhigh"],
        Protocol::AnthropicMessages => &["low", "medium", "high", "xhigh", "max"],
    }
}

/// Keep `current` when it is supported; otherwise choose the supported level
/// nearest to it by rank (low < medium < high < xhigh < max), else the first.
pub(crate) fn nearest_effort(current: &str, supported: &[String]) -> String {
    if supported.is_empty() || supported.iter().any(|level| level == current) {
        return current.to_owned();
    }
    if let Some(level) = supported
        .iter()
        .find(|level| level.trim().eq_ignore_ascii_case(current.trim()))
    {
        return level.clone();
    }
    let Some(target) = effort_rank(current) else {
        return supported[0].clone();
    };
    supported
        .iter()
        .filter_map(|level| effort_rank(level).map(|rank| (rank.abs_diff(target), rank, level)))
        .min_by_key(|(distance, rank, _)| (*distance, *rank))
        .map(|(_, _, level)| level.clone())
        .unwrap_or_else(|| supported[0].clone())
}

fn effort_rank(level: &str) -> Option<u8> {
    ReasoningEffort::parse(level).map(|effort| match effort {
        ReasoningEffort::Low => 0,
        ReasoningEffort::Medium => 1,
        ReasoningEffort::High => 2,
        ReasoningEffort::Xhigh => 3,
        ReasoningEffort::Max => 4,
    })
}

/// A model id the user may type for an unlisted model: an ASCII letter or
/// digit, then letters, digits, or `-_.:/+`, at most 200 bytes.
pub(crate) fn is_safe_model_id(id: &str) -> bool {
    let mut chars = id.chars();
    id.len() <= MAX_MODEL_ID_BYTES
        && chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || "-_.:/+".contains(ch))
}

fn is_safe_effort(level: &str) -> bool {
    level.len() <= MAX_EFFORT_BYTES
        && !level.is_empty()
        && level
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn clamp_step(current: usize, delta: isize, len: usize) -> usize {
    (current as isize)
        .saturating_add(delta)
        .clamp(0, len.saturating_sub(1) as isize) as usize
}

fn focus_list(items: Vec<ListItem<'static>>, focused: bool, plain: bool) -> List<'static> {
    let list = List::new(items);
    match (focused, plain) {
        (true, _) => list
            .highlight_symbol(if plain { "> " } else { "› " })
            .highlight_style(selected_style(plain)),
        (false, true) => list.highlight_symbol("* "),
        (false, false) => list
            .highlight_symbol("› ")
            .highlight_style(Style::new().fg(MUTED)),
    }
}

fn header(label: &str, focused: bool, plain: bool) -> Line<'static> {
    match (focused, plain) {
        (true, true) => Line::raw(format!("[{label}]")),
        (false, true) => Line::raw(format!(" {label}")),
        (true, false) => Line::styled(label.to_owned(), strong(Color::Reset, plain)),
        (false, false) => Line::styled(label.to_owned(), foreground(MUTED, plain)),
    }
}

fn current_marker(plain: bool) -> &'static str {
    if plain { "(current)" } else { "● current" }
}

fn separator(plain: bool) -> &'static str {
    if plain { " | " } else { " · " }
}

fn count_label(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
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

fn strong(color: Color, plain: bool) -> Style {
    foreground(color, plain).add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn model(id: &str, efforts: Option<&[&str]>, context: Option<u64>) -> DiscoveredModel {
        DiscoveredModel {
            id: id.to_owned(),
            effort_levels: efforts.map(|levels| levels.iter().map(|l| (*l).to_owned()).collect()),
            context_tokens: context,
        }
    }

    fn catalog() -> Vec<DiscoveredModel> {
        vec![
            model("gpt-5", Some(&["low", "medium", "high"]), Some(400_000)),
            model("GPT-5-Mini", Some(&["low", "medium"]), Some(131_072)),
            model("claude-opus", None, Some(200_000)),
            model("tiny", Some(&["minimal", "low"]), None),
        ]
    }

    fn picker(focus: PickerFocus) -> ModelPicker {
        let mut picker = ModelPicker::open(
            "gpt-5",
            "high",
            Protocol::OpenAiResponses,
            Some("openrouter".to_owned()),
            focus,
        );
        picker.set_catalog(&catalog(), CatalogState::Ready);
        picker
    }

    fn press(picker: &mut ModelPicker, code: KeyCode) -> PickerAction {
        picker.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(picker: &mut ModelPicker, text: &str) {
        for ch in text.chars() {
            assert_eq!(press(picker, KeyCode::Char(ch)), PickerAction::Stay);
        }
    }

    fn row_ids(picker: &ModelPicker) -> Vec<String> {
        picker
            .rows
            .iter()
            .map(|row| match row {
                Row::Entry(index) => picker.entries[*index].id.clone(),
                Row::Custom => format!("use:{}", picker.filter),
            })
            .collect()
    }

    fn strings(levels: &[&str]) -> Vec<String> {
        levels.iter().map(|level| (*level).to_owned()).collect()
    }

    fn apply(model: &str, effort: &str) -> PickerAction {
        PickerAction::Apply {
            model: model.to_owned(),
            effort: effort.to_owned(),
            swarm: None,
        }
    }

    #[test]
    fn tab_in_the_effort_column_toggles_swarm_when_it_is_offered() {
        let mut picker = picker(PickerFocus::Effort);
        // Not offered: Tab moves between the columns as before.
        press(&mut picker, KeyCode::Tab);
        assert_eq!(picker.focus, PickerFocus::Model);
        press(&mut picker, KeyCode::Tab);
        assert_eq!(picker.focus, PickerFocus::Effort);

        picker.offer_swarm(false);
        assert!(render(&picker, 100, 20, false).contains("◇ Swarm off"));
        assert!(picker.summary(false).ends_with("(unchanged)"));
        press(&mut picker, KeyCode::Tab);
        assert_eq!(picker.focus, PickerFocus::Effort);
        assert!(render(&picker, 100, 20, false).contains("◆ Swarm on"));
        assert!(render(&picker, 100, 20, true).contains("[x] Swarm on"));
        assert!(picker.summary(false).ends_with("swarm"));
        assert!(picker.footer_hints().contains(&("Tab", "swarm")));
        assert!(matches!(
            press(&mut picker, KeyCode::Enter),
            PickerAction::Apply {
                swarm: Some(true),
                ..
            }
        ));
        // Left and Shift+Tab still return to the models.
        press(&mut picker, KeyCode::BackTab);
        assert_eq!(picker.focus, PickerFocus::Model);
    }

    fn render(picker: &ModelPicker, width: u16, height: u16, plain: bool) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                let room = Rect {
                    height: picker.preferred_height(area, plain),
                    ..area
                };
                picker.draw(frame, room, plain);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn filter_is_case_insensitive_and_backspace_and_ctrl_u_edit_it() {
        let mut picker = picker(PickerFocus::Model);
        assert_eq!(
            row_ids(&picker),
            ["gpt-5", "GPT-5-Mini", "claude-opus", "tiny"]
        );

        type_text(&mut picker, "MINI");
        assert_eq!(row_ids(&picker), ["GPT-5-Mini", "use:MINI"]);
        assert_eq!(press(&mut picker, KeyCode::Backspace), PickerAction::Stay);
        assert_eq!(picker.filter, "MIN");
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(picker.key(ctrl_u), PickerAction::Stay);
        assert!(picker.filter.is_empty());
        assert_eq!(picker.rows.len(), 4);
        // Modified characters are not typed into the filter.
        picker.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(picker.filter.is_empty());
    }

    #[test]
    fn current_model_is_always_listed_marked_and_highlighted_first() {
        let mut picker = ModelPicker::open(
            "my-local",
            "medium",
            Protocol::ChatCompletions,
            None,
            PickerFocus::Model,
        );
        picker.set_catalog(&catalog(), CatalogState::Ready);
        assert_eq!(row_ids(&picker)[0], "my-local");
        assert_eq!(picker.highlighted_model(), Some("my-local"));
        assert_eq!(picker.listed, 4);
        let item = picker.model_item(picker.rows[0], 60, false);
        let text = format!("{:?}", item);
        assert!(text.contains("● current"), "{text}");

        // A listed current model is pinned first without duplication.
        let picker = picker_with_current("tiny");
        assert_eq!(
            row_ids(&picker),
            ["tiny", "gpt-5", "GPT-5-Mini", "claude-opus"]
        );
        assert_eq!(picker.listed, 4);
    }

    fn picker_with_current(current: &str) -> ModelPicker {
        let mut picker = ModelPicker::open(
            current,
            "low",
            Protocol::ChatCompletions,
            None,
            PickerFocus::Model,
        );
        picker.set_catalog(&catalog(), CatalogState::Ready);
        picker
    }

    #[test]
    fn typed_unlisted_safe_id_offers_a_use_row_and_unsafe_ids_do_not() {
        let mut picker = picker(PickerFocus::Model);
        type_text(&mut picker, "gpt-5");
        // Exact match: no custom row.
        assert_eq!(row_ids(&picker), ["gpt-5", "GPT-5-Mini"]);
        type_text(&mut picker, "-codex");
        assert_eq!(row_ids(&picker), ["use:gpt-5-codex"]);
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            apply("gpt-5-codex", "high")
        );

        for id in ["org/model:free+v1.2_x", "A", "9b"] {
            assert!(is_safe_model_id(id), "{id}");
        }
        let long = "a".repeat(201);
        for id in [
            "",
            "-model",
            "has space",
            "bad\u{1b}[31m",
            "módel",
            "x;rm",
            long.as_str(),
        ] {
            assert!(!is_safe_model_id(id), "{id:?}");
        }
        let mut picker = picker_with_current("tiny");
        type_text(&mut picker, "has space");
        assert!(picker.rows.is_empty());
        assert_eq!(press(&mut picker, KeyCode::Enter), PickerAction::Stay);
    }

    #[test]
    fn custom_row_highlight_follows_the_id_into_a_loaded_catalog() {
        let mut picker = ModelPicker::open(
            "gpt-5",
            "high",
            Protocol::OpenAiResponses,
            None,
            PickerFocus::Model,
        );
        type_text(&mut picker, "late-model");
        press(&mut picker, KeyCode::Down);
        assert_eq!(picker.selection, Selection::Custom);
        picker.set_catalog(
            &[
                model("late-model", None, None),
                model("late-model-2", None, None),
            ],
            CatalogState::Ready,
        );
        assert_eq!(row_ids(&picker), ["late-model", "late-model-2"]);
        assert_eq!(picker.highlighted_model(), Some("late-model"));
    }

    #[test]
    fn highlight_is_stable_when_the_catalog_arrives_or_changes() {
        let mut picker = ModelPicker::open(
            "gpt-5",
            "high",
            Protocol::OpenAiResponses,
            Some("openrouter".to_owned()),
            PickerFocus::Model,
        );
        assert_eq!(picker.state, CatalogState::Loading);
        assert_eq!(row_ids(&picker), ["gpt-5"]);
        picker.set_catalog(&catalog(), CatalogState::Ready);
        assert_eq!(picker.highlighted_model(), Some("gpt-5"));

        press(&mut picker, KeyCode::Down);
        press(&mut picker, KeyCode::Down);
        assert_eq!(picker.highlighted_model(), Some("claude-opus"));
        let mut reordered = catalog();
        reordered.reverse();
        reordered.insert(0, model("new-model", None, None));
        picker.set_catalog(&reordered, CatalogState::Ready);
        assert_eq!(picker.highlighted_model(), Some("claude-opus"));

        // Navigation keys clamp at both ends.
        assert_eq!(
            row_ids(&picker),
            ["gpt-5", "new-model", "tiny", "claude-opus", "GPT-5-Mini"]
        );
        press(&mut picker, KeyCode::End);
        assert_eq!(picker.highlighted_model(), Some("GPT-5-Mini"));
        press(&mut picker, KeyCode::Down);
        assert_eq!(picker.highlighted_model(), Some("GPT-5-Mini"));
        press(&mut picker, KeyCode::Home);
        assert_eq!(picker.highlighted_model(), Some("gpt-5"));
        press(&mut picker, KeyCode::Up);
        assert_eq!(picker.highlighted_model(), Some("gpt-5"));
        press(&mut picker, KeyCode::PageDown);
        assert_eq!(picker.highlighted_model(), Some("GPT-5-Mini"));
    }

    #[test]
    fn effort_list_uses_advertised_levels_else_protocol_defaults_plus_current() {
        let mut picker = picker(PickerFocus::Model);
        assert_eq!(
            picker.offered_efforts(),
            strings(&["low", "medium", "high"])
        );
        press(&mut picker, KeyCode::Down); // GPT-5-Mini
        assert_eq!(picker.offered_efforts(), strings(&["low", "medium"]));
        press(&mut picker, KeyCode::Down); // claude-opus: no levels advertised
        assert_eq!(
            picker.offered_efforts(),
            strings(&["low", "medium", "high", "xhigh"])
        );

        // A nonstandard current effort stays listed (first) and selected.
        let mut picker = ModelPicker::open(
            "local",
            "none",
            Protocol::ChatCompletions,
            None,
            PickerFocus::Effort,
        );
        picker.set_catalog(&[], CatalogState::Unavailable);
        assert_eq!(
            picker.offered_efforts(),
            strings(&["none", "low", "medium", "high"])
        );
        assert_eq!(picker.pending_effort(), "none");
        // A known current effort keeps rank order.
        let picker = ModelPicker::open(
            "local",
            "xhigh",
            Protocol::ChatCompletions,
            None,
            PickerFocus::Effort,
        );
        assert_eq!(
            picker.offered_efforts(),
            strings(&["low", "medium", "high", "xhigh"])
        );
    }

    #[test]
    fn browsing_models_falls_back_to_the_nearest_offered_effort_with_a_note() {
        let mut picker = picker(PickerFocus::Model);
        press(&mut picker, KeyCode::Down); // GPT-5-Mini offers low/medium
        assert_eq!(picker.pending_effort(), "medium");
        let (note, _) = picker.status_line(false);
        assert_eq!(note, "high → medium (not offered by this model)");
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            apply("GPT-5-Mini", "medium")
        );

        // The original request comes back on a model that offers it.
        press(&mut picker, KeyCode::Up);
        assert_eq!(picker.pending_effort(), "high");
        assert!(!picker.status_line(false).0.contains("not offered"));

        // Unknown advertised levels: fall back to the first one.
        press(&mut picker, KeyCode::End); // tiny offers minimal/low
        assert_eq!(picker.pending_effort(), "low");
    }

    #[test]
    fn nearest_effort_keeps_supported_and_picks_closest_rank_with_lower_ties() {
        let all = strings(&["low", "medium", "high"]);
        assert_eq!(nearest_effort("medium", &all), "medium");
        assert_eq!(nearest_effort("max", &all), "high");
        assert_eq!(
            nearest_effort("xhigh", &strings(&["low", "medium"])),
            "medium"
        );
        assert_eq!(nearest_effort("low", &strings(&["high", "max"])), "high");
        // Tie between medium and xhigh around high: the lower one wins.
        assert_eq!(
            nearest_effort("high", &strings(&["xhigh", "medium"])),
            "medium"
        );
        // Case-insensitive match keeps the provider's spelling.
        assert_eq!(nearest_effort("HIGH", &strings(&["low", "high"])), "high");
        // Unknown ranks: first supported.
        assert_eq!(nearest_effort("none", &all), "low");
        assert_eq!(
            nearest_effort("high", &strings(&["minimal", "auto"])),
            "minimal"
        );
        // Unknown supported entries are skipped when a ranked one exists.
        assert_eq!(
            nearest_effort("max", &strings(&["minimal", "medium"])),
            "medium"
        );
        // Nonstandard but supported stays.
        assert_eq!(nearest_effort("none", &strings(&["none", "low"])), "none");
        assert_eq!(nearest_effort("high", &[]), "high");
    }

    #[test]
    fn enter_in_model_focus_applies_highlighted_model_with_pending_effort() {
        let mut picker = picker(PickerFocus::Model);
        assert_eq!(press(&mut picker, KeyCode::Enter), apply("gpt-5", "high"));
        press(&mut picker, KeyCode::Down);
        press(&mut picker, KeyCode::Down);
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            apply("claude-opus", "high")
        );
    }

    #[test]
    fn enter_in_effort_focus_applies_pending_model_with_highlighted_effort() {
        let mut picker = picker(PickerFocus::Effort);
        assert_eq!(press(&mut picker, KeyCode::Up), PickerAction::Stay);
        assert_eq!(press(&mut picker, KeyCode::Enter), apply("gpt-5", "medium"));
        press(&mut picker, KeyCode::Home);
        assert_eq!(picker.pending_effort(), "low");
        press(&mut picker, KeyCode::End);
        assert_eq!(picker.pending_effort(), "high");

        // Tab to models, pick another, Tab back and pick its level.
        press(&mut picker, KeyCode::Tab);
        assert_eq!(picker.focus, PickerFocus::Model);
        press(&mut picker, KeyCode::Down);
        press(&mut picker, KeyCode::Down);
        press(&mut picker, KeyCode::BackTab);
        assert_eq!(picker.focus, PickerFocus::Effort);
        press(&mut picker, KeyCode::Down);
        assert_eq!(
            press(&mut picker, KeyCode::Enter),
            apply("claude-opus", "xhigh")
        );

        // No visible model row: effort focus still applies to the current model.
        type_text(&mut picker, "zz zz");
        assert!(picker.rows.is_empty());
        press(&mut picker, KeyCode::Right);
        // gpt-5 does not offer xhigh, so the nearest level applies.
        assert_eq!(press(&mut picker, KeyCode::Enter), apply("gpt-5", "high"));
        press(&mut picker, KeyCode::Left);
        assert_eq!(press(&mut picker, KeyCode::Enter), PickerAction::Stay);
    }

    #[test]
    fn typing_in_effort_focus_searches_models() {
        let mut picker = picker(PickerFocus::Effort);
        type_text(&mut picker, "claude");
        assert_eq!(picker.focus, PickerFocus::Model);
        assert_eq!(picker.highlighted_model(), Some("claude-opus"));
    }

    #[test]
    fn esc_clears_the_filter_first_then_closes() {
        let mut picker = picker(PickerFocus::Model);
        type_text(&mut picker, "claude");
        assert_eq!(press(&mut picker, KeyCode::Esc), PickerAction::Stay);
        assert!(picker.filter.is_empty());
        assert_eq!(picker.rows.len(), 4);
        assert_eq!(press(&mut picker, KeyCode::Esc), PickerAction::Close);
    }

    #[test]
    fn paste_strips_control_characters_and_caps_length() {
        let mut picker = picker(PickerFocus::Effort);
        picker.paste("  claude\n-op\tus\u{1b}  \n");
        assert_eq!(picker.filter, "claude-opus");
        assert_eq!(picker.focus, PickerFocus::Model);
        assert_eq!(row_ids(&picker), ["claude-opus"]);
        picker.paste(&"x".repeat(500));
        assert_eq!(picker.filter.chars().count(), MAX_FILTER_CHARS);
        type_text(&mut picker, "y");
        assert_eq!(picker.filter.chars().count(), MAX_FILTER_CHARS);
    }

    #[test]
    fn preferred_height_is_stable_while_filtering_and_fits_the_area() {
        let mut picker = picker(PickerFocus::Model);
        let viewport = Rect::new(0, 0, 100, 30);
        let preferred = picker.preferred_height(viewport, false);
        // Frame (2) + fixed lines (6) + max(5 entries incl. "Use" row, 5 efforts).
        assert_eq!(preferred, 13);
        for ch in "claude-x".chars() {
            press(&mut picker, KeyCode::Char(ch));
            assert_eq!(picker.preferred_height(viewport, false), preferred);
        }
        assert_eq!(picker.preferred_height(Rect::new(0, 0, 100, 4), false), 4);
        assert_eq!(picker.preferred_height(Rect::new(0, 0, 100, 0), false), 0);
        assert_eq!(picker.preferred_height(viewport, true), preferred - 1);

        // Loading reserves the full body so the catalog arriving does not jump.
        let big: Vec<_> = (0..40)
            .map(|i| model(&format!("m{i}"), None, None))
            .collect();
        let mut loading = ModelPicker::open(
            "m1",
            "low",
            Protocol::ChatCompletions,
            None,
            PickerFocus::Model,
        );
        let before = loading.preferred_height(viewport, false);
        loading.set_catalog(&big, CatalogState::Ready);
        assert_eq!(loading.preferred_height(viewport, false), before);
        assert_eq!(before, 2 + FIXED_LINES + MAX_BODY_ROWS);
    }

    #[test]
    fn context_labels_are_compact() {
        let label = crate::tui_view::compact_tokens;
        assert_eq!(label(131_072), "128k");
        assert_eq!(label(200_000), "200k");
        assert_eq!(label(1_048_576), "1M");
        assert_eq!(label(1_000_000), "1M");
        assert_eq!(label(1_500_000), "1.5M");
        assert_eq!(label(32_768), "32k");
        assert_eq!(label(8_000), "8k");
        assert_eq!(label(28_500), "28.5k");
        assert_eq!(label(128_000), "128k");
        assert_eq!(label(409_600), "400k");
        assert_eq!(label(999), "999");
    }

    #[test]
    fn renders_color_and_plain_panels_with_sanitized_provider_text() {
        let mut models = catalog();
        models.push(model(
            "evil\u{1b}[31mred",
            Some(&["low", "hi\u{7}gh"]),
            None,
        ));
        let mut picker = ModelPicker::open(
            "gpt-5",
            "high",
            Protocol::OpenAiResponses,
            Some("open\u{1b}router".to_owned()),
            PickerFocus::Model,
        );
        picker.set_catalog(&models, CatalogState::Ready);

        let color = render(&picker, 90, 20, false);
        assert!(color.contains("Model · openrouter"), "{color}");
        assert!(color.contains("● current"), "{color}");
        assert!(color.contains("400k ctx"), "{color}");
        assert!(color.contains("128k ctx"), "{color}");
        assert!(color.contains("Models"), "{color}");
        assert!(color.contains("Effort"), "{color}");
        assert!(color.contains("› gpt-5"), "{color}");
        assert!(
            color.contains("Next message: gpt-5 · high (unchanged)"),
            "{color}"
        );
        assert!(
            !color.contains("Tab effort"),
            "hints live in the footer: {color}"
        );
        let hints: Vec<_> = picker.footer_hints().iter().map(|(k, _)| *k).collect();
        assert_eq!(hints, ["Type", "Tab", "Enter", "Esc"]);
        // Ids with control characters are dropped; the label is sanitized.
        assert!(color.contains("4 models from openrouter"), "{color}");
        assert!(!color.contains("evil"), "{color}");
        assert!(!color.contains('\u{1b}') && !color.contains('\u{7}'));

        let plain = render(&picker, 90, 20, true);
        assert!(plain.contains("Model | openrouter"), "{plain}");
        assert!(plain.contains("(current)"), "{plain}");
        assert!(plain.contains("> gpt-5"), "{plain}");
        assert!(plain.contains("[Models]"), "{plain}");
        assert!(plain.contains("Next message: gpt-5 | high"), "{plain}");
        assert!(!plain.contains('●') && !plain.contains('·') && !plain.contains('…'));

        // Effort focus with a typed id and a narrow, short terminal still draws.
        press(&mut picker, KeyCode::Tab);
        press(&mut picker, KeyCode::Up);
        let effort = render(&picker, 90, 20, false);
        assert!(effort.contains("› medium"), "{effort}");
        assert_eq!(picker.footer_hints()[1], ("Tab", "model"));
        type_text(&mut picker, "my-model");
        let custom = render(&picker, 90, 20, false);
        assert!(custom.contains("Use “my-model”"), "{custom}");
        assert_eq!(picker.footer_hints()[3], ("Esc", "clear"));
        for (width, height) in [(20, 5), (12, 3), (40, 7), (1, 1)] {
            render(&picker, width, height, false);
            render(&picker, width, height, true);
        }
    }

    #[test]
    fn renders_loading_and_unavailable_states() {
        let picker = ModelPicker::open(
            "gpt-5",
            "high",
            Protocol::AnthropicMessages,
            Some("work".to_owned()),
            PickerFocus::Model,
        );
        let loading = render(&picker, 80, 20, false);
        assert!(loading.contains("Loading models from work…"), "{loading}");
        assert!(render(&picker, 80, 20, true).contains("Loading models from work..."));

        let mut picker = picker;
        picker.set_catalog(&[], CatalogState::Unavailable);
        let unavailable = render(&picker, 80, 20, false);
        assert!(
            unavailable.contains("Model list unavailable — type a model id"),
            "{unavailable}"
        );
        picker.set_catalog(&[], CatalogState::Ready);
        assert!(
            render(&picker, 80, 20, false).contains("No models listed from work — type a model id")
        );
    }
}
