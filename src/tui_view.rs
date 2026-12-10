//! Render the terminal workspace from an immutable view of the session.

mod activity;
mod approval;
mod composer;
mod guide;
mod ignition;
#[cfg(test)]
mod qa_tests;
#[cfg(test)]
mod scenes;
mod sidebar;
mod status_strip;
mod transcript;

use std::path::Path;

use crate::agent::{PlanStep, StepStatus};
use crate::tui::session_menu::SessionMenu;
use composer::Composer;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};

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
    /// The lead has built-in helpers instead of configured reports.
    pub helpers: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarTaskStatus {
    Active,
    Done,
    Paused,
    Stopped,
    Interrupted,
    Blocked,
    Failed,
}

#[derive(Clone, Copy)]
pub struct SidebarTask<'a> {
    pub role: &'a str,
    /// A short distinguishing title: scope paths, then the brief's goal.
    pub title: &'a str,
    /// The result, problem, or stop reason once the task is no longer live.
    pub outcome: &'a str,
    /// The complete brief, shown while the task is selected.
    pub brief: &'a str,
    pub status: SidebarTaskStatus,
    pub depth: usize,
    /// The workspace paths the task is scoped to, if any.
    pub target: &'a str,
    /// Seconds the task has run, or ran before it ended.
    pub seconds: Option<u64>,
    /// What a live task is doing right now, e.g. `reading src/agent.rs`.
    pub activity: &'a str,
}

/// `~40s left`, or `finishing` once the estimate has run out.
pub(crate) fn eta_label(seconds: u64) -> String {
    if seconds == 0 {
        "finishing".to_owned()
    } else {
        format!("~{} left", duration_label(seconds))
    }
}

/// `46s`, `1m 05s`, `1h 02m`.
pub(crate) fn duration_label(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

pub struct SidebarView<'a> {
    pub active_role: Option<&'a str>,
    pub tasks: &'a [SidebarTask<'a>],
    pub focused: bool,
    pub focused_task: Option<usize>,
    pub focused_plan_step: Option<usize>,
    pub scroll: u16,
    /// Seconds since the first delegated task started.
    pub elapsed_seconds: Option<u64>,
    /// Estimated seconds until the live tasks finish, from how long finished
    /// ones took. `None` until there is something to base it on.
    pub eta_seconds: Option<u64>,
}

pub enum InfoContent<'a> {
    Help,
    Plan,
    Changes,
    Activity(&'a str),
}

pub enum PanelView<'a> {
    Team(TeamView<'a>),
    Sessions(&'a SessionMenu),
    Model(&'a crate::tui::model_picker::ModelPicker),
    Info {
        content: InfoContent<'a>,
        scroll: u16,
    },
}

pub enum ScrollLimit {
    Hidden,
    Transcript(u16),
    TranscriptAndSidebar(u16, u16),
    Details(u16),
}

pub struct View<'a> {
    pub workspace: &'a Path,
    pub registered: bool,
    pub session: &'a str,
    pub attempt: Option<u64>,
    pub model: &'a str,
    pub metrics: Option<&'a crate::model::TurnMetrics>,
    pub context_window: Option<u64>,
    pub effort: &'a str,
    /// The model and effort chosen for the next message while the current
    /// reply still runs on `model`/`effort`.
    pub next_route: Option<&'a str>,
    pub permission_mode: crate::permissions::Mode,
    pub status: &'a str,
    pub busy: bool,
    pub observing: bool,
    pub spinner: Option<usize>,
    pub elapsed_seconds: Option<u64>,
    /// Tokens generated so far in the running reply, shown beside the timer.
    pub output_tokens: Option<u64>,
    pub prompt: &'a str,
    pub cursor: usize,
    pub transcript: &'a [Entry<'a>],
    pub approval: Option<&'a crate::agent::ApprovalPrompt>,
    pub approval_choice: Option<crate::decisions::ApprovalChoice>,
    pub approval_scroll: u16,
    pub notice: Option<&'a Entry<'a>>,
    pub configured_roles: &'a [crate::team::Role],
    /// The lead works solo and may start built-in helpers on demand.
    pub helpers: bool,
    /// Delegated work still running, as `(role or helper kind, count)`.
    pub delegates: &'a [(&'a str, usize)],
    pub plan: &'a [PlanStep],
    pub sidebar: Option<SidebarView<'a>>,
    pub commands: &'a [Entry<'a>],
    pub command_selection: usize,
    pub command_palette_open: bool,
    pub panel: Option<PanelView<'a>>,
    /// Absolute wrapped-line offset to keep at the top, or `None` to follow the end.
    pub scroll: Option<u16>,
    pub plain: bool,
    pub startup_frame: Option<u8>,
    /// Frame of the sweep that plays across the composer when the session
    /// enters Yolo mode; `None` once it has settled.
    pub mode_flare: Option<usize>,
    /// Swarm mode is on: the lead fans work out to many parallel helpers.
    pub swarm: bool,
    /// The user's cap on helpers per message, shown beside the swarm label.
    pub swarm_cap: Option<usize>,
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
pub(crate) const MUTED: Color = Color::Indexed(246);
pub(crate) const BORDER: Color = Color::Indexed(240);
/// One shared shaded surface: composer, sent user message and approval card.
pub(crate) const SURFACE: Color = Color::Rgb(64, 68, 77);
pub(crate) const SURFACE_TEXT: Color = Color::Rgb(232, 235, 241);
pub(crate) const SURFACE_HINT: Color = Color::Rgb(176, 181, 190);

/// Soft tone for inline code in assistant text: a blend of the brand colour
/// and a neutral grey, so code is distinct without shouting.
pub(crate) fn code_tone() -> Color {
    let (r, g, b) = match accent() {
        Color::Rgb(r, g, b) => (r, g, b),
        _ => (255, 79, 184),
    };
    let mix = |a: u8, n: u8| ((u16::from(a) * 20 + u16::from(n) * 80) / 100) as u8;
    Color::Rgb(mix(r, 200), mix(g, 204), mix(b, 212))
}
pub(crate) fn accent() -> Color {
    use crate::theme::Theme;
    match Theme::current() {
        Theme::Pink => Color::Rgb(255, 79, 184),
        Theme::Copper => Color::Rgb(239, 152, 111),
        Theme::Glacier => Color::Rgb(130, 201, 255),
        Theme::Chartreuse => Color::Rgb(194, 230, 107),
        Theme::Lagoon => Color::Rgb(69, 215, 185),
        Theme::Lite => Color::Rgb(214, 223, 240),
    }
}
pub(crate) const WARNING: Color = Color::Rgb(255, 118, 108);

/// Each permission mode has its own colour so the current one reads at a
/// glance: cool for the cautious modes, warm as autonomy rises.
pub(crate) fn mode_color(mode: crate::permissions::Mode) -> Color {
    use crate::permissions::Mode;
    match mode {
        Mode::ReadOnly | Mode::Plan => Color::Rgb(112, 180, 255),
        Mode::Ask | Mode::Default => Color::Rgb(126, 218, 145),
        Mode::Auto | Mode::AcceptEdits | Mode::DontAsk => Color::Rgb(240, 190, 90),
        Mode::Yolo | Mode::BypassPermissions => WARNING,
    }
}

/// The permission mode, right-aligned on the composer's first text row
/// (Shift+Tab changes it). A draft that reaches that far keeps the space.
fn draw_mode_badge(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    let label = if view.plain {
        format!("[{}]", view.permission_mode.label())
    } else {
        view.permission_mode.label().to_owned()
    };
    // Swarm mode announces itself beside the permission mode.
    let cap = view
        .swarm_cap
        .map_or(String::new(), |cap| format!(" {cap}"));
    let swarm = match (view.swarm, view.plain) {
        (false, _) => String::new(),
        (true, true) => format!("[Swarm{cap}] "),
        (true, false) => format!("Swarm{cap}  "),
    };
    let swarm_width = swarm.len() as u16;
    let width = Line::from(label.as_str()).width() as u16 + swarm_width;
    let padded = !view.plain && area.height >= 3;
    let inset = u16::from(!view.plain && area.width >= 10);
    // Leave the draft at least half the bar and two clear columns.
    if area.is_empty() || area.width < width.saturating_mul(2) + 12 {
        return;
    }
    let y = area.y + u16::from(padded);
    let x = area.right() - inset - width;
    let buffer = frame.buffer_mut();
    let clear =
        (x.saturating_sub(2)..area.right()).all(|column| buffer[(column, y)].symbol() == " ");
    if !clear {
        return;
    }
    buffer.set_string(x, y, &swarm, strong(SWARM, view.plain));
    buffer.set_string(
        x + swarm_width,
        y,
        label,
        strong(mode_color(view.permission_mode), view.plain),
    );
}

/// Swarm mode's own colour, apart from every permission mode.
pub(crate) const SWARM: Color = Color::Rgb(178, 148, 255);

/// Frames the Yolo sweep takes to cross the composer once.
pub(crate) const MODE_FLARE_FRAMES: usize = 34;

/// The composer wears the session's mode on its top and bottom edges.
///
/// Every permission mode tints the edges with its own gradient and sweeps a
/// bright crest from the mode badge across the bar when it is entered. Yolo
/// skips every approval, so it burns brighter and keeps sweeping while work
/// runs. Swarm gets its own blue-to-purple edges and sweeps the same way.
fn draw_bar_effects(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    let elevated = matches!(
        view.permission_mode,
        crate::permissions::Mode::Yolo | crate::permissions::Mode::BypassPermissions
    );
    if view.plain || area.height < 3 || area.width < 12 {
        return;
    }
    let tick = view.mode_flare.or(view.spinner);
    let span = usize::from(area.width - 1).max(1);
    // The crest travels right to left, starting under the badge. It leaves
    // the bar at the left edge; `None` once it has passed.
    let sweep = if elevated || view.swarm {
        tick
    } else {
        view.mode_flare
    };
    let crest = sweep.and_then(|tick| {
        let step = tick % MODE_FLARE_FRAMES;
        (span + 8).checked_sub(step * (span + 16) / MODE_FLARE_FRAMES)
    });
    let (strength, stops) = mode_gradient(view.permission_mode);
    let buffer = frame.buffer_mut();
    for offset in 0..area.width {
        let column = usize::from(offset);
        let position = column * 1000 / span;
        let base = if view.swarm && !elevated {
            mix((96, 208, 255), (178, 148, 255), position * 255 / 1000)
        } else {
            gradient(stops, position)
        };
        let glow = crest.map_or(0, |crest| 9usize.saturating_sub(column.abs_diff(crest)));
        // Resting edges sit close to the bar; the crest burns toward white.
        let resting = if glow > 0 {
            mix(base, (255, 244, 214), glow * 28)
        } else {
            mix((64, 68, 77), base, if view.swarm { 195 } else { strength })
        };
        let x = area.x + offset;
        let style = Style::new().fg(Color::Rgb(resting.0, resting.1, resting.2));
        buffer[(x, area.y)].set_symbol("▔").set_style(style);
        buffer[(x, area.bottom() - 1)]
            .set_symbol("▁")
            .set_style(style);
    }
}

type Rgb = (u8, u8, u8);

/// How strongly a mode's edges show at rest (out of 255) and the three
/// colours they run through, left to right. Calm modes stay quiet; the modes
/// that act without asking get louder.
fn mode_gradient(mode: crate::permissions::Mode) -> (usize, [Rgb; 3]) {
    use crate::permissions::Mode;
    match mode {
        Mode::ReadOnly | Mode::Plan => (105, [(88, 150, 255), (112, 180, 255), (110, 226, 240)]),
        Mode::Ask | Mode::Default => (105, [(96, 214, 178), (126, 218, 145), (186, 226, 120)]),
        Mode::Auto | Mode::AcceptEdits | Mode::DontAsk => {
            (150, [(255, 214, 102), (240, 190, 90), (255, 150, 84)])
        }
        Mode::Yolo | Mode::BypassPermissions => {
            (195, [(255, 92, 92), (255, 166, 64), (255, 84, 176)])
        }
    }
}

/// A three-stop gradient across the bar, `position` in thousandths.
fn gradient(stops: [Rgb; 3], position: usize) -> Rgb {
    let (from, to, part) = if position < 500 {
        (stops[0], stops[1], position * 2)
    } else {
        (stops[1], stops[2], (position - 500) * 2)
    };
    mix(from, to, part * 255 / 1000)
}

/// Blend `from` toward `to` by `amount` out of 255.
fn mix(from: (u8, u8, u8), to: (u8, u8, u8), amount: usize) -> (u8, u8, u8) {
    let amount = amount.min(255);
    let channel =
        |a: u8, b: u8| ((usize::from(a) * (255 - amount) + usize::from(b) * amount) / 255) as u8;
    (
        channel(from.0, to.0),
        channel(from.1, to.1),
        channel(from.2, to.2),
    )
}
const PANEL_MIN_HEIGHT: u16 = 10;

pub(crate) use status_strip::compact_tokens;

/// Whether the transcript holds conversation, not only model/effort notes.
fn has_conversation(transcript: &[Entry<'_>]) -> bool {
    transcript.iter().any(|entry| entry.label != "model")
}

pub(crate) fn approval_can_confirm(
    prompt: &crate::agent::ApprovalPrompt,
    choice: Option<crate::decisions::ApprovalChoice>,
    width: u16,
    height: u16,
    plain: bool,
    notice_height: u16,
) -> bool {
    approval::can_confirm(prompt, choice, width, height, plain, notice_height)
}

pub(crate) const WORKSPACE_SHORTCUTS: [(&str, &str, &str); 5] = [
    ("Permission mode", "Shift+Tab", "/mode"),
    ("Model, effort", "F2", "/model"),
    ("Saved sessions", "Ctrl+O", "/sessions"),
    ("Task sidebar", "Ctrl+B", "/sidebar"),
    ("Keyboard help", "F1", "/help"),
];

pub fn draw(frame: &mut Frame<'_>, view: &View<'_>) -> ScrollLimit {
    let area = frame.area();
    if area.width < 2 || area.height < 2 {
        return ScrollLimit::Hidden;
    }
    let notice = view.notice;
    let notice_height = u16::from(notice.is_some());
    let approval_height = view.approval.map_or(0, |prompt| {
        let max_height = area.height.saturating_sub(notice_height);
        approval::height(
            prompt,
            view.approval_choice,
            area.width,
            max_height,
            view.plain,
        )
    });
    let footer_height = u16::from(view.approval.is_none());

    // The model picker pops up over the composer; every other panel takes
    // the screen.
    let picker = match (&view.panel, view.approval) {
        (Some(PanelView::Model(picker)), None) if area.height >= 12 => Some(*picker),
        _ => None,
    };
    if view.approval.is_none()
        && picker.is_none()
        && let Some(panel) = &view.panel
    {
        return draw_overlay(frame, view, area, panel, notice);
    }

    let active = view.busy || view.observing;
    let composer = Composer {
        prompt: view.prompt,
        cursor: view.cursor,
        plain: view.plain,
        hint: if active {
            "Draft a follow-up"
        } else if matches!(view.status, "failed" | "interrupted" | "stopped") {
            "Send a follow-up or type / for commands"
        } else if has_conversation(view.transcript) {
            "Continue the conversation"
        } else if view.registered {
            "Describe a task"
        } else {
            "Ask about this folder"
        },
    };
    if area.height < 5 && view.approval.is_none() {
        draw_header(frame, view, Rect { height: 1, ..area }, true);
        if let Some(item) = notice {
            draw_notice(
                frame,
                view.plain,
                item,
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
            draw_footer(frame, view, tail(area, 1), Some(item.label), 0);
        } else {
            composer.draw(frame, tail(area, 1));
        }
        return ScrollLimit::Hidden;
    }
    let welcome = view.approval.is_none()
        && area.width >= 42
        && area.height >= 14
        && view.transcript.is_empty()
        && view.attempt.is_none()
        && view.status == "ready"
        && !active
        && !view.command_palette_open
        && notice.is_none();
    // An approval card keeps the one-row header when there is room, so the
    // body (transcript and task rail) never moves up into the header row.
    let approval_header = u16::from(
        view.approval.is_some() && area.height.saturating_sub(notice_height + approval_height) >= 3,
    );
    let header = if view.approval.is_some() {
        approval_header
    } else if welcome {
        0
    } else if !view.plain {
        1
    } else if area.height >= 14 {
        3 + u16::from(!view.configured_roles.is_empty())
    } else if area.height >= 8 {
        2
    } else {
        1
    };
    let show_activity = active && notice.is_none() && view.approval.is_none() && area.height >= 8;
    // Roomy terminals keep one blank row between the activity line and the
    // composer, and between the transcript and the plan summary.
    let roomy = area.height >= 16;
    let activity_height = u16::from(show_activity) * (1 + u16::from(roomy && !view.plain));
    let plan_visible = !view.plan.is_empty()
        && view.sidebar.is_none()
        && area.height >= 11
        && notice.is_none()
        && view.approval.is_none();
    // A spacer above the summary, and below it too unless the activity row
    // (which brings its own spacer) follows.
    let plan_height = u16::from(plan_visible)
        * (1 + u16::from(roomy) + u16::from(roomy && !show_activity && !view.plain));
    let fixed =
        header + notice_height + activity_height + plan_height + approval_height + footer_height;
    let body_min = u16::from(
        view.approval.is_none() && (!view.transcript.is_empty() || !view.command_palette_open),
    );
    let available = area.height.saturating_sub(fixed + body_min);
    let reserved_match = u16::from(view.command_palette_open && available >= 2);
    let composer_height = if view.approval.is_some() {
        0
    } else {
        composer
            .height(area.width)
            .min(available.saturating_sub(reserved_match).max(1))
    };
    let palette = available
        .saturating_sub(composer_height)
        .min(if view.command_palette_open {
            1 + view.commands.len().min(6) as u16
        } else {
            0
        });
    let opening = view.startup_frame.filter(|&tick| {
        view.approval.is_none()
            && !view.plain
            && tick < ignition::LANDING
            && !active
            && notice.is_none()
            && area.width >= 36
            && area.height >= 13
    });
    let rows = Layout::vertical([
        Constraint::Length(header),
        Constraint::Min(body_min),
        Constraint::Length(notice_height),
        Constraint::Length(plan_height),
        Constraint::Length(palette),
        Constraint::Length(activity_height),
        Constraint::Length(approval_height),
        Constraint::Length(composer_height),
        Constraint::Length(footer_height),
    ])
    .split(area);

    if let Some(tick) = opening {
        let stage = Rect::new(area.x, area.y, area.width, rows[6].y - area.y);
        let badge = welcome.then(|| Rect::new(area.x + 1, area.y + 1, 12, 6));
        ignition::draw(frame, stage, tick, badge);
        composer.draw(frame, rows[7]);
        draw_mode_badge(frame, view, rows[7]);
        draw_bar_effects(frame, view, rows[7]);
        draw_footer(frame, view, rows[8], None, 0);
        return ScrollLimit::Hidden;
    }
    if !welcome && header > 0 {
        draw_header(frame, view, rows[0], !show_activity);
    }
    let lead_role = view
        .configured_roles
        .first()
        .map_or("Assistant", |role| role.name.as_str());
    let (transcript_area, sidebar_area, sidebar_stacked) = if let Some(rail) = &view.sidebar {
        sidebar::split_body(rows[1], sidebar::stacked_rows(rail, view.plan, lead_role))
    } else {
        (rows[1], None, false)
    };
    // Keep one quiet row between the conversation and an approval card so
    // the last message never touches the decision surface.
    let transcript_area = if view.approval.is_some() && !view.plain && transcript_area.height > 6 {
        Rect {
            height: transcript_area.height - 1,
            ..transcript_area
        }
    } else {
        transcript_area
    };
    let transcript_limit = if !view.transcript.is_empty() {
        transcript::draw_history(
            frame,
            transcript_area,
            view.transcript,
            view.plain,
            view.scroll,
        )
    } else {
        if !view.command_palette_open && view.approval.is_none() {
            draw_workspace(frame, view, transcript_area, welcome);
        }
        0
    };
    let sidebar_limit =
        if let (Some(area), Some(sidebar_view)) = (sidebar_area, view.sidebar.as_ref()) {
            frame.render_widget(Clear, area);
            Some(sidebar::draw(
                frame,
                area,
                sidebar_view,
                view.plan,
                lead_role,
                view.plain,
                sidebar_stacked,
            ))
        } else {
            None
        };
    if let Some(item) = notice {
        draw_notice(frame, view.plain, item, rows[2]);
    }
    if plan_height > 0 {
        let row = Rect {
            y: rows[3].y + u16::from(roomy),
            height: 1,
            ..rows[3]
        };
        draw_plan_summary(frame, view, row);
    }
    draw_commands(frame, view, rows[4]);
    if show_activity {
        let row = Rect {
            height: 1,
            ..rows[5]
        };
        frame.render_widget(Paragraph::new(status_line(view, row.width)), row);
    }
    if let Some(approval) = view.approval {
        frame.render_widget(Clear, rows[6]);
        approval::draw(
            frame,
            approval,
            view.approval_choice,
            view.approval_scroll,
            rows[6],
            view.plain,
        );
    }
    if view.approval.is_none() {
        composer.draw(frame, rows[7]);
        draw_mode_badge(frame, view, rows[7]);
        draw_bar_effects(frame, view, rows[7]);
    }
    let lines_below = view
        .scroll
        .map_or(0, |top| transcript_limit.saturating_sub(top));
    draw_footer(
        frame,
        view,
        rows[8],
        notice.map(|item| item.label),
        lines_below,
    );
    if let Some(picker) = picker {
        // Anchored to the bottom, where the composer is, and no wider than
        // its two columns read comfortably.
        let bottom = rows[7].bottom();
        let room = Rect {
            y: area.y + 1,
            width: area.width.min(92),
            height: bottom.saturating_sub(area.y + 1),
            ..area
        };
        let height = picker.preferred_height(room, view.plain);
        let popup = Rect {
            y: bottom - height,
            height,
            ..room
        };
        // Clear the whole band so nothing shows beside the box.
        frame.render_widget(
            Clear,
            Rect {
                width: area.width,
                ..popup
            },
        );
        picker.draw(frame, popup, view.plain);
        return ScrollLimit::Hidden;
    }
    match sidebar_limit {
        Some(sidebar_limit) => ScrollLimit::TranscriptAndSidebar(transcript_limit, sidebar_limit),
        None => ScrollLimit::Transcript(transcript_limit),
    }
}

fn draw_overlay(
    frame: &mut Frame<'_>,
    view: &View<'_>,
    area: Rect,
    panel: &PanelView<'_>,
    notice: Option<&Entry<'_>>,
) -> ScrollLimit {
    let max_height = area.height;
    // The footer already carries model and session identity, so overlays keep
    // just the title row, with one quiet spacer row when there is room.
    let header = if area.height >= 20 { 2 } else { 1 };
    let fixed = header + u16::from(notice.is_some()) + 1;
    let available = Rect {
        height: max_height.saturating_sub(fixed),
        ..area
    };
    let draw_chrome = |frame: &mut Frame<'_>, preferred: u16| {
        let height = fixed
            .saturating_add(preferred)
            .clamp(PANEL_MIN_HEIGHT.min(max_height), max_height);
        let rows = Layout::vertical([
            Constraint::Length(header),
            Constraint::Min(1),
            Constraint::Length(u16::from(notice.is_some())),
            Constraint::Length(1),
        ])
        .split(Rect { height, ..area });
        draw_header(
            frame,
            view,
            Rect {
                height: 1,
                ..rows[0]
            },
            true,
        );
        if let Some(item) = notice {
            draw_notice(frame, view.plain, item, rows[2]);
        }
        draw_footer(frame, view, rows[3], notice.map(|item| item.label), 0);
        frame.render_widget(Clear, rows[1]);
        rows[1]
    };

    match panel {
        PanelView::Team(team) => {
            let room = draw_chrome(frame, team_panel_height(view.plain, team, available.width));
            ScrollLimit::Details(draw_team(frame, view.plain, team, room))
        }
        PanelView::Sessions(menu) => {
            let room = draw_chrome(frame, menu.preferred_height(available, view.plain));
            menu.draw(frame, room, view.plain);
            ScrollLimit::Hidden
        }
        PanelView::Model(picker) => {
            let room = draw_chrome(frame, picker.preferred_height(available, view.plain));
            picker.draw(frame, room, view.plain);
            ScrollLimit::Hidden
        }
        PanelView::Info { content, scroll } => {
            let title = match content {
                InfoContent::Help => format!(
                    "Keyboard and commands · {} {}",
                    crate::brand::NAME,
                    env!("CARGO_PKG_VERSION")
                ),
                InfoContent::Plan => "Plan".to_owned(),
                InfoContent::Changes => "Session changes".to_owned(),
                InfoContent::Activity(_) => "Recent activity".to_owned(),
            };
            let panel = panel_block(&title, view.plain, available);
            let inner = panel.inner(available);
            let text = match content {
                InfoContent::Help => Paragraph::new(guide::help(inner.width, view.plain)),
                InfoContent::Plan => {
                    Paragraph::new(guide::plan(view.plan, view.status, inner.width, view.plain))
                }
                InfoContent::Activity(text) => Paragraph::new(sanitize_terminal(text)),
                InfoContent::Changes => {
                    Paragraph::new(transcript::session_changes(view.transcript, view.plain))
                }
            }
            .wrap(Wrap { trim: false });
            let count = text.line_count(inner.width.max(1));
            let chrome = available.height.saturating_sub(inner.height);
            let room = draw_chrome(
                frame,
                chrome.saturating_add(count.min(usize::from(u16::MAX)) as u16),
            );
            let limit = scroll_limit(count, panel.inner(room).height);
            let scroll = (*scroll).min(limit);
            // Say so when the panel is clipped instead of just cutting off.
            let panel = if scroll < limit {
                let more = if view.plain {
                    " ... more "
                } else {
                    " ↓ more "
                };
                panel
                    .title_bottom(Line::styled(more, foreground(MUTED, view.plain)).right_aligned())
            } else {
                panel
            };
            frame.render_widget(text.scroll((scroll, 0)).block(panel), room);
            ScrollLimit::Details(limit)
        }
    }
}

pub(crate) fn panel_block(title: &str, plain: bool, area: Rect) -> Block<'static> {
    let mut block = Block::new().title(Line::styled(format!(" {title} "), strong(TEXT, plain)));
    if area.width >= 30 && area.height >= 6 && !plain {
        block = block
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(foreground(BORDER, plain))
            .padding(Padding::horizontal(1));
    }
    block
}

pub(crate) fn selected_style(plain: bool) -> Style {
    if plain {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
            .bg(Color::Indexed(236))
            .fg(Color::Indexed(231))
            .add_modifier(Modifier::BOLD)
    }
}

fn paragraph_limit(text: &Paragraph<'_>, area: Rect) -> u16 {
    scroll_limit(text.line_count(area.width.max(1)), area.height)
}

fn scroll_limit(wrapped_lines: usize, visible_rows: u16) -> u16 {
    wrapped_lines
        .saturating_sub(usize::from(visible_rows))
        .min(usize::from(u16::MAX)) as u16
}

fn draw_notice(frame: &mut Frame<'_>, plain: bool, item: &Entry<'_>, area: Rect) {
    let line = Line::from(vec![
        Span::styled(format!("  {}  ", item.label), strong(WARNING, plain)),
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

pub(crate) fn fit_label(text: &str, width: usize, plain: bool) -> String {
    let span = Span::raw(text);
    if span.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let marker = match (plain, width) {
        (true, 1 | 2) => ".",
        (true, _) => "...",
        (false, _) => "…",
    };
    let mut remaining = width - Span::raw(marker).width();
    let mut label = String::new();
    for grapheme in span.styled_graphemes(Style::default()) {
        let cells = Span::raw(grapheme.symbol).width();
        if cells > remaining {
            break;
        }
        label.push_str(grapheme.symbol);
        remaining -= cells;
    }
    label.push_str(marker);
    label
}

fn status_line(view: &View<'_>, width: u16) -> Line<'static> {
    activity::status_line(view, width)
}

fn draw_header(frame: &mut Frame<'_>, view: &View<'_>, area: Rect, show_status: bool) {
    let plain = view.plain;
    let project = view
        .workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let mut heading = Vec::with_capacity(6);
    if !plain {
        append_badge(&mut heading);
        heading.push(Span::raw("  "));
    }
    heading.push(Span::styled(crate::brand::NAME, strong(TEXT, plain)));
    // State belongs near the brand so terminal window controls cannot cover it.
    if area.width >= 24 {
        let gap = if area.width < 60 { "  " } else { "   " };
        let used = heading.iter().map(Span::width).sum::<usize>();
        let room = usize::from(area.width).saturating_sub(used + gap.len());
        let status_natural = if show_status {
            status_line(view, u16::MAX).width() + gap.len()
        } else {
            0
        };
        let delegates = delegate_spans(view, room.saturating_sub(status_natural));
        let delegates_width = delegates.iter().map(Span::width).sum::<usize>();
        if show_status {
            let status_width = room.saturating_sub(if delegates_width == 0 {
                0
            } else {
                delegates_width + gap.len()
            });
            heading.push(Span::raw(gap));
            heading.extend(status_line(view, status_width.min(usize::from(u16::MAX)) as u16).spans);
        }
        if delegates_width > 0 {
            heading.push(Span::raw(gap));
            heading.extend(delegates);
        }
    }
    if area.width >= 38 {
        let separator = if area.width < 60 { "  /  " } else { "   /   " };
        let used = heading.iter().map(Span::width).sum::<usize>();
        let room = usize::from(area.width).saturating_sub(used + separator.len());
        if room > 0 {
            heading.push(Span::styled(separator, foreground(BORDER, plain)));
            heading.push(Span::styled(
                fit_label(&oneline(project), room, plain),
                strong(TEXT, plain),
            ));
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(heading)),
        Rect { height: 1, ..area },
    );
    if area.height < 2 {
        return;
    }
    frame.render_widget(
        Paragraph::new(context_line(view)),
        Rect::new(area.x, area.y + 1, area.width, 1),
    );
    if area.height >= 3 && !view.configured_roles.is_empty() {
        frame.render_widget(
            Paragraph::new(team_summary(view, area.width)),
            Rect::new(area.x, area.y + 2, area.width, 1),
        );
    }
}

/// A compact live count of delegated work, e.g. `● 3 helpers  Explore ×2 · Review`.
///
/// Nothing is shown while no delegated work runs; the longest form that fits
/// `room` is used, dropping the per-role breakdown before the count.
fn delegate_spans(view: &View<'_>, room: usize) -> Vec<Span<'static>> {
    let total = view.delegates.iter().map(|(_, count)| count).sum::<usize>();
    if total == 0 {
        return Vec::new();
    }
    let plain = view.plain;
    let marker = if plain { "* " } else { "● " };
    let noun = if view.helpers { "helper" } else { "agent" };
    let count = format!("{total} {noun}{}", if total == 1 { "" } else { "s" });
    let times = if plain { "x" } else { "×" };
    let roles = view
        .delegates
        .iter()
        .map(|(role, count)| {
            let role = oneline(role);
            if *count > 1 {
                format!("{role} {times}{count}")
            } else {
                role
            }
        })
        .collect::<Vec<_>>()
        .join(if plain { ", " } else { " · " });
    let short = Span::raw(marker).width() + Span::raw(count.as_str()).width();
    if short > room {
        return Vec::new();
    }
    let mut spans = vec![
        Span::styled(marker, strong(accent(), plain)),
        Span::styled(count, foreground(accent(), plain)),
    ];
    if short + 2 + Span::raw(roles.as_str()).width() <= room {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(roles, foreground(MUTED, plain)));
    }
    spans
}

fn team_summary(view: &View<'_>, width: u16) -> Line<'static> {
    let roles = view.configured_roles;
    if view.helpers {
        let active = roles
            .iter()
            .filter(|role| crate::workers::helpers::is_reserved(&role.slug))
            .map(|role| oneline(&role.name))
            .collect::<Vec<_>>();
        let label = if active.is_empty() {
            "Solo · helpers on demand".to_owned()
        } else {
            format!("Solo + helpers  {}", active.join(", "))
        };
        let label = if view.plain {
            label.replace('·', "-")
        } else {
            label
        };
        return Line::styled(
            fit_label(&label, usize::from(width), view.plain),
            foreground(MUTED, view.plain),
        );
    }
    if roles.len() <= 1 {
        let label = roles
            .first()
            .filter(|role| role.name != "Assistant")
            .map(|role| format!("Single assistant  {}", oneline(&role.name)))
            .unwrap_or_else(|| "Single assistant".to_owned());
        return Line::styled(
            fit_label(&label, usize::from(width), view.plain),
            foreground(MUTED, view.plain),
        );
    }
    let label = format!("Team of {}", roles.len());
    let mut detail = String::new();
    let mut used = label.len();
    let mut shown = 0;
    for role in roles {
        let name = oneline(&role.name);
        let separator = if shown == 0 { "  " } else { ", " };
        let hidden = roles.len() - shown - 1;
        let suffix_width = if hidden == 0 {
            0
        } else {
            2 + hidden.to_string().len()
        };
        let extra = separator.len() + Span::raw(&name).width();
        if used + extra + suffix_width > usize::from(width) {
            break;
        }
        detail.push_str(separator);
        detail.push_str(&name);
        used += extra;
        shown += 1;
    }
    if shown != 0 && shown < roles.len() {
        detail.push_str(&format!(" +{}", roles.len() - shown));
    }
    let spans = vec![
        Span::styled(label, strong(TEXT, view.plain)),
        Span::styled(detail, foreground(MUTED, view.plain)),
    ];
    Line::from(spans)
}

fn context_line(view: &View<'_>) -> Line<'static> {
    let plain = view.plain;
    let mut context = Vec::new();
    if let Some(attempt) = view.attempt {
        append_context(&mut context, format!("A{attempt}"), plain);
    } else if !view.session.is_empty() {
        append_context(&mut context, oneline(view.session), plain);
    }
    append_context(&mut context, oneline(view.model), plain);
    if !view.effort.is_empty() {
        append_context(
            &mut context,
            format!("{} effort", oneline(view.effort)),
            plain,
        );
    }
    Line::from(context)
}

fn draw_team(frame: &mut Frame<'_>, plain: bool, team: &TeamView<'_>, area: Rect) -> u16 {
    if area.height < 2 {
        frame.render_widget(Paragraph::new("Team"), area);
        return 0;
    }
    let panel = panel_block(
        if team.delegated {
            "Agent team  ·  Delegation enabled"
        } else if team.helpers {
            "Agent team  ·  Solo, helpers on demand"
        } else {
            "Agent team  ·  Single assistant"
        },
        plain,
        area,
    );
    let body = panel.inner(area);
    frame.render_widget(panel, area);
    let wide = body.width >= 74;
    let panes = if wide {
        Layout::horizontal([Constraint::Length(29), Constraint::Min(1)]).split(body)
    } else {
        let roster_height = (team.roles.len().min(4) as u16).min(body.height.saturating_sub(1));
        // One quiet row keeps the roster from reading as part of the details.
        let spacer = u16::from(roster_height > 0 && body.height > roster_height + 2);
        Layout::vertical([
            Constraint::Length(roster_height),
            Constraint::Length(spacer),
            Constraint::Min(1),
        ])
        .split(body)
    };
    let detail_pane = panes[panes.len() - 1];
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
                let line = Line::from(vec![
                    Span::styled(
                        format!("{marker}{}", oneline(role.label)),
                        strong(if active { accent() } else { TEXT }, plain),
                    ),
                    Span::styled(
                        format!("  {}", oneline(role.text)),
                        foreground(MUTED, plain),
                    ),
                ]);
                if active {
                    line.style(selected_style(plain))
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(roles), panes[0]);
    }
    let details = team_details_block(wide, plain);
    let room = details.inner(detail_pane);
    let text = Paragraph::new(sanitize_terminal(team.details)).wrap(Wrap { trim: true });
    let limit = paragraph_limit(&text, room);
    frame.render_widget(
        text.scroll((team.scroll.min(limit), 0)).block(details),
        detail_pane,
    );
    limit
}

fn team_panel_height(plain: bool, team: &TeamView<'_>, width: u16) -> u16 {
    let area = Rect::new(0, 0, width, 6);
    let panel = panel_block("Agent team", plain, area);
    let body = panel.inner(area);
    let wide = body.width >= 74;
    let details_area = if wide {
        Layout::horizontal([Constraint::Length(29), Constraint::Min(1)]).split(body)[1]
    } else {
        body
    };
    let details_block = team_details_block(wide, plain);
    let room = details_block.inner(details_area);
    let details = Paragraph::new(sanitize_terminal(team.details)).wrap(Wrap { trim: true });
    let detail_rows = details
        .line_count(room.width.max(1))
        .min(usize::from(u16::MAX)) as u16;
    let role_rows = if wide {
        team.roles.len().min(usize::from(u16::MAX)) as u16
    } else {
        team.roles.len().min(4) as u16
    };
    let body_rows = if wide {
        detail_rows.max(role_rows).max(1)
    } else {
        role_rows
            .saturating_add(u16::from(role_rows > 0))
            .saturating_add(detail_rows.max(1))
    };
    body_rows.saturating_add(area.height.saturating_sub(body.height))
}

fn team_details_block(wide: bool, plain: bool) -> Block<'static> {
    let details = Block::new().padding(Padding::horizontal(u16::from(wide)));
    if wide && !plain {
        details
            .borders(Borders::LEFT)
            .border_style(foreground(BORDER, plain))
    } else {
        details
    }
}

fn append_context(context: &mut Vec<Span<'static>>, text: String, plain: bool) {
    if !text.is_empty() {
        if !context.is_empty() {
            context.push(Span::styled(
                if plain { "  |  " } else { "  ·  " },
                foreground(MUTED, plain),
            ));
        }
        context.push(Span::styled(text, foreground(MUTED, plain)));
    }
}

fn draw_workspace(frame: &mut Frame<'_>, view: &View<'_>, area: Rect, welcome: bool) {
    if area.is_empty() {
        return;
    }
    let plain = view.plain;
    let wide = area.width >= 76;
    let content = if welcome && area.height >= (if wide { 7 } else { 10 }) {
        area.inner(Margin {
            horizontal: 1,
            vertical: 1,
        })
    } else {
        area
    };
    let panes = if wide {
        Layout::horizontal([Constraint::Min(0), Constraint::Length(25)]).split(content)
    } else {
        let info_height = if welcome && content.height >= 10 {
            6
        } else if content.height >= 7 {
            3
        } else {
            2
        };
        let info_height = info_height.min(
            content
                .height
                .saturating_sub(WORKSPACE_SHORTCUTS.len() as u16)
                .max(2),
        );
        Layout::vertical([Constraint::Length(info_height), Constraint::Min(0)]).split(content)
    };
    let title = match (view.attempt.is_some(), view.registered) {
        (false, true) => "New project session",
        (false, false) => "New session",
        (true, true) => "Project session",
        (true, false) => "Session",
    };
    let workspace = if wide {
        view.workspace
    } else {
        view.workspace.file_name().map_or(view.workspace, Path::new)
    };
    let mut info_area = panes[0];
    let badge = (welcome && !plain && info_area.height >= 6)
        .then(|| Rect::new(info_area.x, info_area.y, 12, 6));
    if let Some(badge) = badge {
        let ink: Vec<_> = crate::brand::LOGO
            .iter()
            .map(|row| Line::styled(*row, foreground(accent(), false)))
            .collect();
        frame.render_widget(Paragraph::new(ink), badge);
        info_area.x += 14;
        info_area.width = info_area.width.saturating_sub(14);
    }
    let mut info = Vec::with_capacity(4);
    if welcome {
        if info_area.height >= 5 {
            info.push(Line::default());
        }
        let mut heading = Vec::with_capacity(2);
        heading.push(Span::styled(crate::brand::NAME, strong(TEXT, plain)));
        heading.push(Span::styled(
            format!("   {title}"),
            foreground(MUTED, plain),
        ));
        info.push(Line::from(heading));
    } else {
        info.push(Line::styled(title, strong(TEXT, plain)));
    }
    info.push(Line::styled(
        workspace_label(workspace, info_area.width, plain),
        foreground(TEXT, plain),
    ));
    if welcome {
        info.push(context_line(view));
        info.push(team_summary(view, info_area.width));
    }
    frame.render_widget(Paragraph::new(info), info_area);

    let shortcuts = WORKSPACE_SHORTCUTS.map(|(label, key, _)| {
        Line::from(vec![
            Span::styled(format!("{key:10}"), strong(TEXT, plain)),
            Span::styled(label, foreground(TEXT, plain)),
        ])
    });
    frame.render_widget(Paragraph::new(shortcuts.to_vec()), panes[1]);
}

fn workspace_label(path: &Path, width: u16, plain: bool) -> String {
    let abbreviated = std::env::home_dir()
        .and_then(|home| path.strip_prefix(home).ok())
        .map(|relative| Path::new("~").join(relative));
    let path = abbreviated.as_deref().unwrap_or(path);
    let full = oneline(&path.to_string_lossy());
    let width = usize::from(width);
    if Line::from(full.as_str()).width() <= width {
        return full;
    }
    let prefix = if plain { ".../" } else { "…/" };
    let mut parts = path.components();
    while parts.next().is_some() && !parts.as_path().as_os_str().is_empty() {
        let label = format!("{prefix}{}", oneline(&parts.as_path().to_string_lossy()));
        if Line::from(label.as_str()).width() <= width {
            return label;
        }
    }
    path.file_name()
        .map_or(full, |name| oneline(&name.to_string_lossy()))
}

fn draw_plan_summary(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    let plain = view.plain;
    let total = view.plan.len();
    let done = view
        .plan
        .iter()
        .filter(|step| step.status == StepStatus::Done)
        .count();
    let active = view.busy || view.observing;
    let paused = view.status == "paused";
    let title = if done == total {
        "Plan complete"
    } else if active {
        "Plan"
    } else if paused {
        "Paused plan"
    } else {
        "Unfinished plan"
    };
    let unfinished = done != total && !active && !paused;
    let mut spans = Vec::new();
    if unfinished {
        spans.push(Span::styled("! ", strong(WARNING, plain)));
    }
    spans.push(Span::styled(title, strong(TEXT, plain)));
    spans.push(Span::styled(
        format!("  {done}/{total}"),
        foreground(MUTED, plain),
    ));
    if let Some(step) = view
        .plan
        .iter()
        .find(|step| step.status == StepStatus::InProgress)
        .or_else(|| {
            view.plan
                .iter()
                .find(|step| step.status == StepStatus::Pending)
        })
    {
        spans.push(Span::styled(
            if plain { "  -  " } else { "  ·  " },
            foreground(BORDER, plain),
        ));
        spans.push(Span::styled(oneline(&step.task), foreground(TEXT, plain)));
    }
    let panes = Layout::horizontal([Constraint::Min(0), Constraint::Length(6)]).split(area);
    frame.render_widget(Paragraph::new(Line::from(spans)), panes[0]);
    frame.render_widget(
        Paragraph::new(Line::styled("/plan", foreground(MUTED, plain))).right_aligned(),
        panes[1],
    );
}

fn draw_commands(frame: &mut Frame<'_>, view: &View<'_>, area: Rect) {
    if area.is_empty() || !view.command_palette_open {
        return;
    }
    let plain = view.plain;
    if view.commands.is_empty() {
        frame.render_widget(
            Paragraph::new("No matching commands").style(foreground(MUTED, plain)),
            area,
        );
        return;
    }
    let title_rows = usize::from(area.height >= 3);
    let count = usize::from(area.height) - title_rows;
    let selected = view.command_selection.min(view.commands.len() - 1);
    let start = selected.saturating_sub(count - 1);
    let visible = &view.commands[start..view.commands.len().min(start + count)];
    let name_width = view
        .commands
        .iter()
        .map(|item| item.label.len())
        .max()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if title_rows != 0 {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("Commands", strong(TEXT, plain)),
            Span::styled(
                format!(
                    "   {}/{}{}",
                    selected + 1,
                    view.commands.len(),
                    if view.prompt == "/" && visible.len() < view.commands.len() && area.width >= 36
                    {
                        "  ·  type to filter"
                    } else {
                        ""
                    }
                ),
                foreground(MUTED, plain),
            ),
        ]));
    }
    lines.extend(visible.iter().enumerate().map(|(offset, item)| {
        let active = start + offset == selected;
        let marker = match (active, plain) {
            (false, _) => "  ",
            (true, false) => "› ",
            (true, true) => "> ",
        };
        let line = Line::from(vec![
            Span::styled(
                format!("{marker}{:name_width$}  ", oneline(item.label)),
                strong(TEXT, plain),
            ),
            Span::styled(oneline(item.text), foreground(MUTED, plain)),
        ]);
        if active {
            line.style(selected_style(plain))
        } else {
            line
        }
    }));
    if !plain {
        let y = area.y + (title_rows + selected - start) as u16;
        frame
            .buffer_mut()
            .set_style(Rect::new(area.x, y, area.width, 1), selected_style(false));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_footer(
    frame: &mut Frame<'_>,
    view: &View<'_>,
    area: Rect,
    notice: Option<&str>,
    lines_below: u16,
) {
    if area.is_empty() {
        return;
    }
    let usage = if view.panel.is_none()
        && view.approval.is_none()
        && notice.is_none()
        && !view.command_palette_open
        && !view.busy
        && !view.observing
        && lines_below == 0
    {
        crate::tui::draft_command_usage(view.prompt)
    } else {
        None
    };
    let hints: &[(&str, &str)] = if view.approval.is_some() {
        &[]
    } else if let Some(panel) = &view.panel {
        match panel {
            PanelView::Team(_) => &[("Esc", "back"), ("↑/↓", "roles"), ("PgUp/Dn", "details")],
            PanelView::Model(picker) => picker.footer_hints(),
            PanelView::Sessions(_) => &[("↑/↓", "select"), ("Enter", "open"), ("Esc", "back")],
            PanelView::Info { .. } => &[("Esc", "back"), ("↑/↓", "scroll"), ("PgUp/Dn", "page")],
        }
    } else if notice == Some("Request") && !view.command_palette_open {
        &[("/decide", "answer request"), ("/decisions", "details")]
    } else if view.command_palette_open && view.commands.is_empty() {
        &[("Esc", "close"), ("Backspace", "edit")]
    } else if view.command_palette_open {
        &[
            ("Enter", "select"),
            ("Tab", "complete"),
            ("Esc", "close"),
            ("↑/↓", "browse"),
        ]
    } else if view.sidebar.as_ref().is_some_and(|rail| rail.focused) {
        &[
            ("↑/↓", "select"),
            ("Enter", "details"),
            ("Esc", "composer"),
            ("PgUp/Dn", "scroll"),
        ]
    } else if view.prompt.starts_with('!') && !view.busy && !view.observing {
        &[("Enter", "open local shell"), ("Ctrl+U", "clear")]
    } else if lines_below > 0 && view.busy {
        if area.width < 90 {
            &[("Esc", "stop"), ("Ctrl+End", "latest")]
        } else {
            &[("Esc", "stop"), ("Ctrl+End", "latest"), ("PgDn", "down")]
        }
    } else if lines_below > 0 {
        &[("Ctrl+End", "latest"), ("PgDn", "down")]
    } else if view.busy {
        &[("Esc", "stop"), ("F1", "keys")]
    } else if view.observing {
        &[("/stop", "stop session"), ("F1", "keys")]
    } else if matches!(view.status, "failed" | "interrupted" | "stopped") {
        &[
            ("Enter", "send follow-up"),
            ("Ctrl+L", "activity"),
            ("F1", "keys"),
        ]
    } else if !has_conversation(view.transcript) && view.attempt.is_none() {
        &[
            ("Enter", "send"),
            ("/", "commands"),
            ("F2", "model"),
            ("F3", "effort"),
            ("Alt+Enter", "new line"),
        ]
    } else {
        &[
            ("Enter", "send"),
            ("/", "commands"),
            ("Ctrl+O", "sessions"),
            ("F1", "keys"),
        ]
    };

    // Quiet footer: two hints while working, four when idle.
    let hints = if view.panel.is_none()
        && view.approval.is_none()
        && notice.is_none()
        && !view.command_palette_open
    {
        let cap = if view.busy || view.observing { 2 } else { 4 };
        &hints[..hints.len().min(cap)]
    } else {
        hints
    };

    let area = if view.panel.is_none()
        && notice.is_none()
        && !view.command_palette_open
        && usage.is_none()
        && lines_below == 0
    {
        status_strip::draw_metrics(frame, area, view)
    } else {
        area
    };
    let gap = if area.width < 64 {
        "  "
    } else if view.plain {
        "  |  "
    } else {
        "  ·  "
    };
    // Narrow rows reserve room for one hint so the model name stays whole.
    let needed_hints = if usage.is_some() {
        0
    } else if notice == Some("Approval") {
        2.min(hints.len())
    } else if area.width < 64 {
        1.min(hints.len())
    } else {
        usize::from(!hints.is_empty())
    };
    let hint_width = hints
        .iter()
        .take(needed_hints)
        .map(|(key, label)| Line::from(*key).width() + label.len() + 1)
        .sum::<usize>()
        + gap.chars().count() * needed_hints.saturating_sub(1);
    let usage_width = usage
        .as_ref()
        .map_or(0, |text| Line::from(format!("Usage  {text}")).width());
    let reserve = if usage_width > 0 {
        usage_width + gap.chars().count()
    } else {
        hint_width
            + if needed_hints > 0 {
                gap.chars().count()
            } else {
                0
            }
    };
    let controls_have_focus = view.panel.is_some()
        || view.approval.is_some()
        || notice.is_some()
        || view.command_palette_open
        || view.sidebar.as_ref().is_some_and(|rail| rail.focused);
    let identity = if controls_have_focus {
        Line::default()
    } else {
        status_strip::identity(
            view,
            usize::from(area.width).saturating_sub(reserve),
            view.plain,
        )
    };
    let mut spans = identity.spans;
    let mut width = spans.iter().map(Span::width).sum::<usize>();
    if width > 0 && usage.is_some() {
        spans.push(Span::styled(gap, foreground(MUTED, view.plain)));
        width += gap.chars().count();
    }

    if let Some(usage) = usage {
        let room = usize::from(area.width).saturating_sub(width);
        if room >= "Usage  ".len() {
            spans.push(Span::styled("Usage  ", strong(accent(), view.plain)));
            let usage = fit_label(usage, room - "Usage  ".len(), view.plain);
            spans.push(Span::styled(usage, foreground(TEXT, view.plain)));
        }
    } else {
        for (key, description) in hints.iter() {
            let required = Line::from(*key).width()
                + description.len()
                + 1
                + if width == 0 { 0 } else { gap.chars().count() };
            if width + required > usize::from(area.width) {
                break;
            }
            if width != 0 {
                spans.push(Span::styled(gap, foreground(MUTED, view.plain)));
            }
            spans.push(Span::styled(*key, foreground(TEXT, view.plain)));
            spans.push(Span::styled(
                format!(" {description}"),
                foreground(MUTED, view.plain),
            ));
            width += required;
        }
        if lines_below > 0 && notice.is_none() && !view.command_palette_open && area.width >= 42 {
            let position = format!(
                "{lines_below} {} below",
                if lines_below == 1 { "line" } else { "lines" }
            );
            let required = Line::from(position.as_str()).width()
                + if width == 0 { 0 } else { gap.chars().count() };
            if width + required <= usize::from(area.width) {
                if width != 0 {
                    spans.push(Span::styled(gap, foreground(MUTED, view.plain)));
                }
                spans.push(Span::styled(position, foreground(MUTED, view.plain)));
            }
        }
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

fn append_badge(spans: &mut Vec<Span<'static>>) {
    spans.push(Span::styled(
        format!(" {} ", crate::brand::MARK),
        Style::new()
            .fg(Color::Rgb(23, 28, 33))
            .bg(accent())
            .add_modifier(Modifier::BOLD),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    pub(super) fn sample<'a>(plain: bool) -> View<'a> {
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
        View {
            metrics: None,
            context_window: None,
            workspace: Path::new("/projects/orchard"),
            registered: false,
            session: "session-7",
            attempt: Some(7),
            model: "qwen4",
            effort: "low",
            next_route: None,
            permission_mode: crate::permissions::Mode::Ask,
            status: "running",
            busy: false,
            observing: false,
            spinner: None,
            elapsed_seconds: None,
            output_tokens: None,
            prompt: "fix the failing test",
            cursor: "fix the failing test".len(),
            commands: &[],
            command_selection: 0,
            command_palette_open: false,
            panel: None,
            transcript: &TRANSCRIPT,
            approval: None,
            approval_choice: None,
            approval_scroll: 0,
            notice: None,
            configured_roles: &[],
            helpers: false,
            delegates: &[],
            plan: &[],
            sidebar: None,
            scroll: None,
            plain,
            startup_frame: None,
            mode_flare: None,
            swarm: false,
            swarm_cap: None,
        }
    }

    #[test]
    fn footer_shows_last_context_and_rate_using_available_width() {
        let numbers = crate::model::TurnMetrics {
            input_tokens: Some(3_000),
            output_tokens: Some(200),
            context_tokens: Some(3_200),
            generation_tokens_per_second: Some(42.25),
            generation_speed_approximate: true,
            ..Default::default()
        };
        let mut view = sample(false);
        view.metrics = Some(&numbers);
        view.context_window = Some(128_000);
        let wide = render(130, 25, &view);
        let footer = wide.lines().last().unwrap();
        assert!(footer.contains("ctx 3.2k/128k 3%"), "{footer}");
        assert!(footer.contains("~42.2 tok/s"), "{footer}");
        let narrow = render(60, 15, &view);
        let footer = narrow.lines().last().unwrap();
        // Speed is the first measurement dropped on a narrow row.
        assert!(footer.contains("ctx 3.2k"), "{footer}");
        assert!(!footer.contains("tok/s"), "{footer}");
        assert!(!footer.contains("128k"));
        let medium = render(96, 15, &view);
        assert!(medium.lines().last().unwrap().contains("tok/s"));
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
        let terminal = render_terminal(width, height, view);
        buffer_text(terminal.backend())
    }

    pub(super) fn render_terminal(
        width: u16,
        height: u16,
        view: &View<'_>,
    ) -> Terminal<TestBackend> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(frame, view);
            })
            .expect("draw");
        terminal
    }

    fn locate(backend: &TestBackend, needle: &str) -> Option<(u16, u16)> {
        let buffer = backend.buffer();
        let needle = needle
            .chars()
            .map(|symbol| symbol.to_string())
            .collect::<Vec<_>>();
        if needle.is_empty() || needle.len() > usize::from(buffer.area.width) {
            return None;
        }
        for y in 0..buffer.area.height {
            for x in 0..=buffer.area.width - needle.len() as u16 {
                let matches = needle.iter().enumerate().all(|(offset, symbol)| {
                    buffer[(x + offset as u16, y)].symbol() == symbol.as_str()
                });
                if matches {
                    return Some((x, y));
                }
            }
        }
        None
    }

    #[test]
    fn wide_screen_shows_workspace_model_and_footer() {
        let view = sample(false);
        let text = render(100, 24, &view);
        assert!(text.contains(crate::brand::NAME));
        assert!(text.contains("orchard"));
        assert!(text.contains("A7"));
        assert!(text.lines().last().unwrap().contains("low"));
        assert!(text.contains("Enter"));
        assert!(text.contains("qwen4"));
        assert!(text.contains("fix the failing test"));
    }

    #[test]
    fn user_turn_background_extends_through_wrapped_rows_and_stops_before_the_reply() {
        let entries = [
            Entry {
                label: "you",
                text: "Inspect the rendered results for this request and report the outcome.",
            },
            Entry {
                label: "assistant",
                text: "Ready.",
            },
        ];
        let mut view = sample(false);
        view.transcript = &entries;
        let terminal = render_terminal(42, 16, &view);
        let buf = terminal.backend().buffer();
        let (_, y) = locate(terminal.backend(), "Inspect").unwrap();
        assert_eq!(buf[(41, y)].bg, transcript::USER_BAND);
        assert_eq!(buf[(41, y + 1)].bg, transcript::USER_BAND);
        let (_, reply_y) = locate(terminal.backend(), "Ready.").unwrap();
        assert_ne!(buf[(41, reply_y)].bg, transcript::USER_BAND);
    }

    fn user_view<'a>(entries: &'a [Entry<'a>]) -> View<'a> {
        let mut view = sample(false);
        view.transcript = entries;
        view.approval = None;
        view
    }

    #[test]
    fn user_band_is_padded_like_the_composer() {
        let entries = [
            Entry {
                label: "you",
                text: "just testing the harness",
            },
            Entry {
                label: "assistant",
                text: "Got it.",
            },
        ];
        let view = user_view(&entries);
        let terminal = render_terminal(60, 20, &view);
        let buf = terminal.backend().buffer();
        let (x, y) = locate(terminal.backend(), "just testing").unwrap();
        assert_eq!(x, 3);
        assert_eq!(buf[(1, y)].symbol(), "›");
        for dy in [y - 1, y, y + 1] {
            for col in 0..60 {
                assert_eq!(buf[(col, dy)].bg, SURFACE, "{col},{dy}");
            }
        }
        assert_ne!(buf[(0, y + 2)].bg, SURFACE);
        let composer_marker = (0..20)
            .rev()
            .find_map(|row| (0..60).find(|&col| row > y + 2 && buf[(col, row)].symbol() == "›"))
            .expect("composer marker");
        assert_eq!(composer_marker, 1);
    }

    #[test]
    fn the_mode_badge_sits_at_the_right_of_the_composer_in_its_own_colour() {
        use crate::permissions::Mode;
        let colours = [Mode::ReadOnly, Mode::Ask, Mode::Auto, Mode::Yolo].map(mode_color);
        for (index, colour) in colours.iter().enumerate() {
            assert!(!colours[..index].contains(colour));
        }
        let mut view = sample(false);
        view.prompt = "";
        view.cursor = 0;
        view.permission_mode = Mode::Auto;
        let terminal = render_terminal(100, 24, &view);
        let (x, y) = locate(terminal.backend(), "Auto").expect("mode badge");
        assert_eq!(x, 100 - 1 - 4, "right-aligned inside the bar");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(x, y)].fg, mode_color(Mode::Auto));
        assert_eq!(buffer[(x, y)].bg, SURFACE);
        // A draft that reaches the badge keeps the space.
        let long = "word ".repeat(40);
        view.prompt = &long;
        view.cursor = long.len();
        let terminal = render_terminal(100, 24, &view);
        assert!(locate(terminal.backend(), "Auto").is_none());
    }

    #[test]
    fn yolo_mode_lights_the_composer_edges_and_sweeps_a_crest() {
        use crate::permissions::Mode;
        let mut view = sample(false);
        view.prompt = "";
        view.cursor = 0;
        let edge_rows = |view: &View<'_>| {
            let terminal = render_terminal(100, 24, view);
            let buffer = terminal.backend().buffer().clone();
            let rows = (0..24)
                .filter(|&y| buffer[(50, y)].symbol() == "▔" || buffer[(50, y)].symbol() == "▁")
                .collect::<Vec<_>>();
            (buffer, rows)
        };
        // Every mode tints the edges with its own colours.
        let (asking, rows) = edge_rows(&view);
        assert_eq!(rows.len(), 2);
        let top = rows[0];
        let mut seen = vec![asking[(50, top)].fg];
        for mode in [Mode::Plan, Mode::Auto, Mode::Yolo] {
            view.permission_mode = mode;
            let colour = edge_rows(&view).0[(50, top)].fg;
            assert!(!seen.contains(&colour), "{mode:?}");
            seen.push(colour);
        }
        // Only Yolo keeps sweeping while work runs; the rest sweep on entry.
        view.permission_mode = Mode::Auto;
        let resting = edge_rows(&view).0;
        view.spinner = Some(MODE_FLARE_FRAMES / 2);
        let working = edge_rows(&view).0;
        assert!((0..100).all(|x| working[(x, top)].fg == resting[(x, top)].fg));
        view.spinner = None;
        view.mode_flare = Some(MODE_FLARE_FRAMES / 2);
        let entering = edge_rows(&view).0;
        assert!((0..100).any(|x| entering[(x, top)].fg != resting[(x, top)].fg));
        view.mode_flare = None;

        view.permission_mode = Mode::Yolo;
        let (resting, rows) = edge_rows(&view);
        assert_eq!(rows.len(), 2, "top and bottom edge of the bar");
        assert_eq!(resting[(50, rows[0])].bg, SURFACE);

        // Mid-sweep, some column burns brighter than it rests.
        view.mode_flare = Some(MODE_FLARE_FRAMES / 2);
        let (flaring, _) = edge_rows(&view);
        assert!((0..100).any(|x| flaring[(x, rows[0])].fg != resting[(x, rows[0])].fg));

        // Plain mode and short bars never draw the effect.
        view.plain = true;
        assert!(edge_rows(&view).1.is_empty());
        for frame in 0..MODE_FLARE_FRAMES * 2 {
            view.plain = false;
            view.mode_flare = Some(frame);
            let _ = render_terminal(40, 12, &view);
            let _ = render_terminal(12, 5, &view);
        }
    }

    #[test]
    fn swarm_mode_labels_the_composer_and_tints_its_edges() {
        let mut view = sample(false);
        view.prompt = "";
        view.cursor = 0;
        view.swarm = true;
        let terminal = render_terminal(100, 24, &view);
        let (x, y) = locate(terminal.backend(), "Swarm").expect("swarm label");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(x, y)].fg, SWARM);
        assert_eq!(buffer[(50, y - 1)].symbol(), "▔");
        assert_eq!(buffer[(50, y + 1)].symbol(), "▁");
        // Swarm keeps sweeping while work runs, like Yolo.
        let resting = buffer.clone();
        view.spinner = Some(MODE_FLARE_FRAMES / 2);
        let terminal = render_terminal(100, 24, &view);
        let working = terminal.backend().buffer();
        assert!((0..100).any(|x| working[(x, y - 1)].fg != resting[(x, y - 1)].fg));
        view.plain = true;
        let terminal = render_terminal(100, 24, &view);
        assert!(locate(terminal.backend(), "[Swarm]").is_some());
    }

    #[test]
    fn user_band_stays_compact_on_tiny_terminals() {
        let entries = [Entry {
            label: "you",
            text: "hi there",
        }];
        let view = user_view(&entries);
        let _ = render_terminal(8, 20, &view);
        let terminal = render_terminal(40, 8, &view);
        let buf = terminal.backend().buffer();
        let (_, y) = locate(terminal.backend(), "hi there").unwrap();
        assert_ne!(buf[(5, y.saturating_sub(1))].bg, SURFACE);
    }

    #[test]
    fn long_user_prompt_keeps_band_and_right_padding() {
        let entries = [Entry {
            label: "you",
            text: "Inspect the rendered results for this request and report the outcome clearly.",
        }];
        let view = user_view(&entries);
        let terminal = render_terminal(30, 20, &view);
        let buf = terminal.backend().buffer();
        let (_, y) = locate(terminal.backend(), "Inspect").unwrap();
        for dy in y..y + 3 {
            assert_eq!(buf[(29, dy)].bg, SURFACE);
            assert_eq!(buf[(29, dy)].symbol(), " ");
        }
    }

    #[test]
    fn narrow_screen_drops_roster_and_survives() {
        let view = sample(false);
        let text = render(50, 12, &view);
        assert!(text.contains(crate::brand::NAME));
        assert!(!text.contains("Session details"));
    }

    #[test]
    fn wide_workspace_anchors_to_the_terminal_edges() {
        let width = 150;
        let height = 48;
        let active = sample(false);
        let mut welcome = sample(false);
        welcome.transcript = &[];
        welcome.attempt = None;
        welcome.status = "ready";
        welcome.prompt = "";
        welcome.cursor = 0;

        for view in [&welcome, &active] {
            let terminal = render_terminal(width, height, view);
            let buffer = terminal.backend().buffer();
            let left = buffer[(0, height - 4)].bg;
            assert_ne!(left, Color::Reset);
            assert_eq!(left, buffer[(width - 1, height - 4)].bg);
            assert!(
                buffer_text(terminal.backend())
                    .lines()
                    .last()
                    .unwrap()
                    .contains("qwen4")
            );
        }
        let welcome_screen = render(width, height, &welcome);
        assert!(
            welcome_screen
                .lines()
                .take(3)
                .any(|row| row.contains("New session"))
        );
    }

    #[test]
    fn fresh_workspace_surfaces_the_session_controls_before_the_first_prompt() {
        let mut view = sample(false);
        view.transcript = &[];
        view.prompt = "";
        view.cursor = 0;
        view.attempt = None;
        view.status = "ready";

        let wide = render(100, 24, &view);
        assert!(wide.contains(crate::brand::LOGO[2]));
        assert_eq!(wide.matches(crate::brand::NAME).count(), 1);
        assert!(wide.contains("qwen4  ·  low effort"));
        assert!(!wide.contains('╭'));
        assert!(wide.contains("/projects/orchard"));
        let compact = render(42, 12, &view);
        assert!(compact.contains("orchard"));
        view.plain = true;
        let plain = render(80, 18, &view);
        assert!(!plain.contains('╭'));
        assert!(!plain.contains('█'));

        for screen in [wide, compact, plain] {
            assert!(screen.contains("New session"));
            assert!(screen.contains("Ask about this folder"));
            for (label, key, _) in WORKSPACE_SHORTCUTS {
                assert!(
                    screen.contains(&format!("{key:10}{label}")),
                    "missing {label} in {screen}"
                );
            }
        }
    }

    #[test]
    fn rich_header_uses_the_accent_r_badge_and_plain_header_uses_wordmark_only() {
        let view = sample(false);
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("test backend");
        terminal
            .draw(|frame| {
                draw(frame, &view);
            })
            .expect("draw rich header");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].bg, accent());
        assert_eq!(buffer[(1, 0)].symbol(), "R");
        assert_eq!(buffer[(1, 0)].bg, accent());

        let mut plain = view;
        plain.plain = true;
        let text = render(100, 24, &plain);
        let header = text
            .lines()
            .find(|line| line.contains(crate::brand::NAME))
            .expect("header with wordmark");
        assert!(header.contains("Rydex"));
        assert!(!header.contains(" R  Rydex"));
        assert!(!text.contains('█'));
    }

    #[test]
    fn help_panel_identifies_the_running_package_version() {
        let mut view = sample(false);
        view.panel = Some(PanelView::Info {
            content: InfoContent::Help,
            scroll: 0,
        });
        let text = render(100, 24, &view);
        assert!(text.contains(&format!(
            "Keyboard and commands · {} {}",
            crate::brand::NAME,
            env!("CARGO_PKG_VERSION")
        )));
    }

    #[test]
    fn status_line_fits_its_slot_including_spinner_and_elapsed_time() {
        let mut view = sample(false);
        view.status = "needs approval while waiting for the next response";
        view.elapsed_seconds = Some(123);
        view.spinner = Some(3);
        assert!(status_line(&view, 40).width() <= 40);

        view.plain = true;
        let line = status_line(&view, 40);
        assert!(line.width() <= 40);
        let text = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.starts_with("! "));
    }

    #[test]
    fn opening_writes_across_the_workspace_then_docks_in_the_real_badge() {
        let mut view = sample(false);
        view.transcript = &[];
        view.attempt = None;
        view.status = "ready";
        view.prompt = "";
        view.cursor = 0;
        let settled = render(100, 24, &view);
        let composer_rows: Vec<_> = settled.lines().rev().take(4).collect();
        let mut frames = Vec::new();
        for tick in [0, 29, 47, 69] {
            view.startup_frame = Some(tick);
            let scene = render(100, 24, &view);
            assert!(scene.chars().any(|c| ('⠁'..='⣿').contains(&c)));
            assert_eq!(
                scene.lines().rev().take(4).collect::<Vec<_>>(),
                composer_rows
            );
            assert!(!frames.contains(&scene));
            frames.push(scene);
        }
        view.startup_frame = Some(ignition::LANDING);
        assert_eq!(render(100, 24, &view), settled);
        view.plain = true;
        view.startup_frame = None;
        let plain = render(66, 18, &view);
        view.startup_frame = Some(29);
        assert_eq!(render(66, 18, &view), plain);
    }

    #[test]
    fn long_workspace_paths_keep_the_directory_being_edited_visible() {
        let path = Path::new("/Users/sample/projects/open-source/orchard");
        assert_eq!(workspace_label(path, 22, false), "…/open-source/orchard");
        assert_eq!(workspace_label(path, 13, true), ".../orchard");
        if let Some(home) = std::env::home_dir() {
            assert_eq!(workspace_label(&home.join("code"), 20, false), "~/code");
        }
    }

    #[test]
    fn plain_mode_renders_without_panic() {
        let view = sample(true);
        let text = render(80, 20, &view);
        assert!(text.contains(crate::brand::NAME));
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
    fn transcript_scroll_can_follow_or_pin_an_absolute_top() {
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
        view.scroll = Some(0);
        assert!(render(100, 12, &view).contains("answer-line-00"));
    }

    #[test]
    fn pinned_transcript_top_stays_put_when_new_lines_are_appended() {
        let mut view = sample(false);
        let initial = (0..40)
            .map(|index| format!("answer-line-{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let initial_entries = [Entry {
            label: "assistant",
            text: &initial,
        }];
        view.transcript = &initial_entries;
        view.scroll = Some(5);
        let before = render(100, 12, &view);
        assert!(before.contains("answer-line-05"));
        assert!(!before.contains("answer-line-00"));

        let appended_lines = (40..55)
            .map(|index| format!("answer-line-{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let appended = format!("{initial}\n{appended_lines}");
        let appended_entries = [Entry {
            label: "assistant",
            text: &appended,
        }];
        view.transcript = &appended_entries;
        let after = render(100, 12, &view);
        assert!(after.contains("answer-line-05"));
        assert!(!after.contains("answer-line-00"));
        assert!(!after.contains("answer-line-40"));
    }

    #[test]
    fn approval_replaces_composer_and_shows_the_selected_menu_without_sidebar() {
        let mut view = sample(false);
        let approval = crate::agent::ApprovalPrompt {
            title: "Allow this command?",
            detail: "cargo test --workspace".into(),
            workspace: PathBuf::from("/workspace/rydex"),
            session_grant_available: true,
            project_grant_available: true,
        };
        view.approval = Some(&approval);
        view.approval_choice = Some(crate::decisions::ApprovalChoice::Once);
        let text = render(64, 12, &view);
        assert!(text.contains("Allow this command?"), "{text}");
        assert!(text.contains("cargo test --workspace"), "{text}");
        assert!(text.contains("/workspace/rydex"), "{text}");
        assert!(text.contains("› 1. Allow once"), "{text}");
        assert!(text.contains("  2. Allow for this session"), "{text}");
        assert!(text.contains("  3. Always allow in this project"), "{text}");
        assert!(text.contains("  4. Deny"), "{text}");
        assert!(text.contains("↑/↓ select"), "{text}");
        assert!(text.contains("Enter confirm"), "{text}");
        assert!(text.contains("Esc stop"), "{text}");
        assert!(
            !text.contains("Draft a follow-up"),
            "approval replaces the composer: {text}"
        );
        assert!(
            !text.contains("fix the failing test"),
            "pending draft is hidden, not duplicated: {text}"
        );
        assert!(
            !text.contains("Ctrl+Y") && !text.contains("Ctrl+N"),
            "the choice menu replaces extra shortcut labels: {text}"
        );
        assert!(
            !text.contains("Approval  "),
            "no generic approval notice: {text}"
        );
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
            helpers: false,
        }));
        let text = render(44, 12, &view);
        assert!(text.contains("› Reviewer"));
        assert!(text.contains("Access  Read-only"));
        assert!(text.contains("Esc back"));
        assert!(!text.contains("fix the failing test"));
    }

    #[test]
    fn single_member_team_panel_sizes_to_details_and_keeps_the_header_anchor() {
        let mut view = sample(false);
        let roles = [Entry {
            label: "Lead",
            text: "ready",
        }];
        view.panel = Some(PanelView::Team(TeamView {
            roles: &roles,
            selected: 0,
            details: "Session lead\n\nStatus  ready\nModel   qwen4\nEffort  low\nAccess  Read-only",
            scroll: 0,
            delegated: false,
            helpers: false,
        }));

        let rendered = render(90, 20, &view);
        let lines: Vec<_> = rendered.lines().collect();
        let header = lines
            .iter()
            .position(|line| line.contains(crate::brand::NAME))
            .expect("workspace header");
        let top = lines
            .iter()
            .position(|line| line.contains('╭'))
            .expect("team frame top");
        let bottom = lines
            .iter()
            .rposition(|line| line.contains('╰'))
            .expect("team frame bottom");

        assert_eq!(top, header + 2);
        assert_eq!(bottom - top + 1, 8);
        assert!(lines.iter().any(|line| line.contains("Access  Read-only")));
        assert!(lines.iter().any(|line| line.contains("Esc back")));
    }

    #[test]
    fn activity_spinner_has_distinct_frames_and_respects_plain_mode() {
        let mut view = sample(false);
        view.busy = true;
        view.status = "working";
        view.spinner = Some(0);
        assert!(render(80, 20, &view).contains("⠙ Working"));
        view.spinner = Some(2);
        assert!(render(80, 20, &view).contains("⢰ Working"));
        view.plain = true;
        assert!(!render(80, 20, &view).contains('⢰'));
    }

    #[test]
    fn live_session_shows_elapsed_activity_by_the_composer_and_plan_progress() {
        let mut view = sample(false);
        view.busy = true;
        view.status = "working";
        view.spinner = Some(2);
        view.elapsed_seconds = Some(4);
        view.prompt = "";
        view.cursor = 0;
        let plan = [
            PlanStep {
                task: "Inspect the repo".into(),
                status: StepStatus::Done,
            },
            PlanStep {
                task: "Run the test suite".into(),
                status: StepStatus::InProgress,
            },
            PlanStep {
                task: "Report results".into(),
                status: StepStatus::Pending,
            },
        ];
        view.plan = &plan;
        let wide = render(120, 24, &view);
        assert!(wide.contains("Plan  1/3  ·  Run the test suite"));
        assert!(wide.contains("/plan"));

        let compact = render(42, 12, &view);
        assert!(!compact.contains("Session details"));
        for screen in [wide, compact] {
            let lines: Vec<_> = screen.lines().collect();
            let composer = lines
                .iter()
                .position(|line| line.contains("Draft a follow-up"))
                .expect("composer hint");
            assert!(
                lines[..composer]
                    .iter()
                    .rev()
                    .take(3)
                    .any(|line| line.contains("⢰ Working · 4s"))
            );
            assert!(
                lines[composer + 1..]
                    .iter()
                    .take(3)
                    .any(|line| line.contains("Esc stop"))
            );
            assert!(!lines[0].contains("Working"));
        }
    }

    #[test]
    fn paused_plan_summary_is_explicit() {
        let mut view = sample(false);
        let plan = [
            PlanStep {
                task: "Check the prerequisite".into(),
                status: StepStatus::Done,
            },
            PlanStep {
                task: "Wait for approval".into(),
                status: StepStatus::InProgress,
            },
        ];
        view.status = "paused";
        view.plan = &plan;

        let screen = render(100, 24, &view);
        assert!(screen.contains("Paused plan"));
        assert!(screen.contains("1/2"));
        assert!(!screen.contains("Unfinished plan"));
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
        view.command_palette_open = true;
        let text = render(44, 10, &view);
        assert!(text.contains("/sessions"));
        assert!(text.contains("Tab complete"));
        assert!(text.rfind("/sess").unwrap() > text.find("/sessions").unwrap());

        view.commands = &[];
        view.command_palette_open = false;
        let draft = (0..10)
            .map(|i| format!("draft-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.prompt = &draft;
        view.cursor = draft.len();
        assert!(render(44, 10, &view).contains("draft-9"));
        view.cursor = 0;
        assert!(render(44, 10, &view).contains("draft-0"));
    }

    #[test]
    fn single_line_composer_stays_docked_as_the_session_changes() {
        let mut view = sample(false);
        view.transcript = &[];
        view.attempt = None;
        view.status = "ready";
        view.prompt = "";
        view.cursor = 0;
        let cursor_row = |v: &View<'_>| {
            let terminal = render_terminal(96, 26, v);
            let buffer = terminal.backend().buffer();
            (0..26)
                .find(|&y| (0..96).any(|x| buffer[(x, y)].bg == Color::Rgb(255, 255, 255)))
                .unwrap()
        };
        let initial_row = cursor_row(&view);
        let commands = [Entry {
            label: "/help",
            text: "Show keys",
        }];
        view.command_palette_open = true;
        view.prompt = "/";
        view.cursor = 1;
        view.commands = &commands;
        assert_eq!(cursor_row(&view), initial_row);
        view.commands = &[];
        assert_eq!(cursor_row(&view), initial_row);
        view.command_palette_open = false;
        view.busy = true;
        view.transcript = &[Entry {
            label: "You",
            text: "test",
        }];
        assert_eq!(cursor_row(&view), initial_row);
        assert!(initial_row >= 21);
    }

    #[test]
    fn busy_footer_is_quiet_and_never_overflows() {
        let mut view = sample(false);
        view.busy = true;
        view.status = "working";
        view.spinner = Some(1);
        let wide = render(132, 24, &view);
        let footer = wide.lines().last().unwrap();
        assert!(footer.contains("Esc") && footer.contains("F1"), "{footer}");
        assert!(
            !footer.contains("Ctrl+T") && !footer.contains("Ctrl+L"),
            "{footer}"
        );
        for width in [20u16, 40, 64, 96, 132] {
            for busy in [true, false] {
                view.busy = busy;
                let out = render(width, 20, &view);
                for line in out.lines() {
                    assert!(
                        Line::from(line).width() <= usize::from(width),
                        "{width}: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn activity_row_is_separated_from_the_composer_only_when_roomy() {
        let mut view = sample(false);
        view.busy = true;
        view.status = "working";
        view.spinner = Some(1);
        view.prompt = "";
        view.cursor = 0;
        // The row under the status is plain background when roomy, and the
        // composer's shaded padding when short.
        let below_is_shaded = |height: u16| {
            let terminal = render_terminal(100, height, &view);
            let (_, y) = locate(terminal.backend(), "Working").unwrap();
            terminal.backend().buffer()[(10, y + 1)].bg == SURFACE
        };
        assert!(!below_is_shaded(20));
        assert!(below_is_shaded(12));
    }

    #[test]
    fn metrics_rate_is_muted() {
        let mut view = sample(false);
        view.busy = false;
        let terminal = render_terminal(132, 24, &view);
        let (x, y) = locate(terminal.backend(), "tok/s").unwrap();
        assert_eq!(terminal.backend().buffer()[(x, y)].fg, MUTED);
        let (x, y) = locate(terminal.backend(), "ctx ").unwrap();
        assert_eq!(terminal.backend().buffer()[(x + 4, y)].fg, TEXT);
    }

    #[test]
    fn team_summary_shows_only_configured_roles_that_fit() {
        let mut view = sample(false);
        let roles = [
            crate::team::Role::new("lead", "Lead"),
            crate::team::Role::new("review", "Reviewer"),
            crate::team::Role::new("implement", "Implementer"),
        ];
        view.configured_roles = &roles;
        assert!(
            !render(96, 26, &view)
                .lines()
                .last()
                .unwrap()
                .contains("Team")
        );
        assert_eq!(
            team_summary(&view, 64).to_string(),
            "Team of 3  Lead, Reviewer, Implementer"
        );
        assert_eq!(team_summary(&view, 20).to_string(), "Team of 3  Lead +2");
        view.configured_roles = &[];
        assert!(!render(96, 26, &view).contains("Team of"));
    }

    #[test]
    fn built_in_helpers_read_as_solo_with_helpers_on_demand() {
        let mut view = sample(false);
        view.helpers = true;
        let lead = [crate::team::Role::new("assistant", "Assistant")];
        view.configured_roles = &lead;
        assert_eq!(
            team_summary(&view, 64).to_string(),
            "Solo · helpers on demand"
        );
        let active = [
            crate::team::Role::new("assistant", "Assistant"),
            crate::team::Role::new("builtin-explore", "Explore"),
        ];
        view.configured_roles = &active;
        assert_eq!(
            team_summary(&view, 64).to_string(),
            "Solo + helpers  Explore"
        );
        assert!(
            !team_summary(&view, 64)
                .to_string()
                .contains("Single assistant")
        );
    }

    fn helper_tasks() -> [SidebarTask<'static>; 3] {
        [
            SidebarTask {
                role: "Explore",
                title: "Find every place permission modes are checked",
                outcome: "",
                brief: "Find every place permission modes are checked.",
                status: SidebarTaskStatus::Active,
                depth: 1,
                target: "",
                seconds: None,
                activity: "",
            },
            SidebarTask {
                role: "Explore",
                title: "List all TUI keyboard shortcuts",
                outcome: "",
                brief: "List all TUI keyboard shortcuts.",
                status: SidebarTaskStatus::Active,
                depth: 1,
                target: "",
                seconds: None,
                activity: "",
            },
            SidebarTask {
                role: "Review",
                title: "[src/budget.rs] Review the settle change",
                outcome: "",
                brief: "Review the settle change.",
                status: SidebarTaskStatus::Active,
                depth: 1,
                target: "",
                seconds: None,
                activity: "",
            },
        ]
    }

    #[test]
    fn running_helpers_show_a_compact_live_count_in_the_header_and_not_a_team() {
        let tasks = helper_tasks();
        let delegates = [("Explore", 2), ("Review", 1)];
        let roles = [
            crate::team::Role::new("assistant", "Assistant"),
            crate::team::Role::new("builtin-explore", "Explore"),
            crate::team::Role::new("builtin-review", "Review"),
        ];
        let mut view = sample(false);
        view.helpers = true;
        view.configured_roles = &roles;
        view.status = "working";
        view.busy = true;
        view.elapsed_seconds = Some(12);
        view.delegates = &delegates;
        view.sidebar = Some(SidebarView {
            active_role: None,
            tasks: &tasks,
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        });
        let text = render(120, 20, &view);
        let header = text.lines().next().unwrap();
        assert!(
            header.contains("● 3 helpers  Explore ×2 · Review"),
            "{header}"
        );
        assert!(header.contains("orchard"), "{header}");
        let footer = text.lines().last().unwrap();
        assert!(!footer.contains("Team"), "{footer}");
        println!("--- header and task rail with helpers running ---\n{text}");

        // A narrow header keeps the count and drops the breakdown.
        view.busy = false;
        let narrow = render(60, 16, &view);
        let header = narrow.lines().next().unwrap();
        assert!(header.contains("● 3 helpers"), "{header}");
        assert!(!header.contains("Explore ×2"), "{header}");

        // Nothing extra while no helper runs.
        view.busy = true;
        view.delegates = &[];
        view.sidebar = None;
        let idle = render(120, 20, &view);
        assert!(!idle.lines().next().unwrap().contains("helper"), "{idle}");

        // A configured team still reads as a team.
        let team = [
            crate::team::Role::new("lead", "Lead"),
            crate::team::Role::new("builder", "Builder"),
            crate::team::Role::new("builtin-explore", "Explore"),
        ];
        view.helpers = false;
        view.configured_roles = &team;
        view.busy = false;
        view.status = "completed";
        let footer = render(140, 20, &view);
        assert!(!footer.lines().last().unwrap().contains("Team"), "{footer}");
    }

    #[test]
    fn approval_card_keeps_the_header_row_and_leaves_no_stale_cells() {
        let tasks = helper_tasks();
        let approval = crate::agent::ApprovalPrompt {
            title: "Allow this tool call?",
            detail: "Tool: wait_report".into(),
            workspace: PathBuf::from("/projects/orchard"),
            session_grant_available: false,
            project_grant_available: false,
        };
        let mut view = sample(false);
        view.status = "needs approval · wait_report";
        view.sidebar = Some(SidebarView {
            active_role: None,
            tasks: &tasks,
            focused: false,
            focused_task: None,
            focused_plan_step: None,
            scroll: 0,
            elapsed_seconds: None,
            eta_seconds: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("test backend");
        terminal
            .draw(|frame| {
                draw(frame, &view);
            })
            .expect("draw before approval");
        view.approval = Some(&approval);
        view.approval_choice = Some(crate::decisions::ApprovalChoice::Once);
        terminal
            .draw(|frame| {
                draw(frame, &view);
            })
            .expect("draw with approval");
        let incremental = buffer_text(terminal.backend());
        assert_eq!(
            incremental,
            render(120, 30, &view),
            "redraw left stale cells"
        );
        let header = incremental.lines().next().unwrap();
        assert!(header.contains(crate::brand::NAME), "{header}");
        assert!(!header.contains("Agents"), "{header}");
        assert!(incremental.lines().nth(1).unwrap().contains("Agents  "));
        assert!(incremental.contains("Allow this tool call?"));
    }

    #[test]
    fn model_notes_alone_do_not_read_as_a_conversation() {
        let notes = [Entry {
            label: "model",
            text: "Model set to qwen4 · low",
        }];
        let mut view = sample(false);
        view.transcript = &notes;
        view.attempt = None;
        view.status = "ready";
        view.prompt = "";
        view.cursor = 0;
        let text = render(100, 20, &view);
        assert!(!text.contains("Continue the conversation"), "{text}");
        assert!(text.contains("Ask about this folder"), "{text}");
    }

    #[test]
    fn footer_context_uses_the_same_units_as_the_model_picker() {
        let numbers = crate::model::TurnMetrics {
            context_tokens: Some(120),
            ..Default::default()
        };
        let mut view = sample(false);
        view.metrics = Some(&numbers);
        view.context_window = Some(32_768);
        let footer = render(130, 25, &view);
        let footer = footer.lines().last().unwrap();
        assert!(footer.contains("ctx 120/32k"), "{footer}");
    }

    #[test]
    fn an_unknown_slash_query_keeps_focus_and_offers_a_way_back() {
        let mut view = sample(false);
        view.transcript = &[];
        view.attempt = None;
        view.status = "ready";
        view.prompt = "/nowhere";
        view.cursor = view.prompt.len();
        view.command_palette_open = true;
        for (width, height) in [(90, 24), (42, 12)] {
            let screen = render(width, height, &view);
            assert!(screen.contains("/nowhere"));
            assert!(screen.contains("No matching commands"));
            assert!(screen.contains("Esc close"));
            assert!(!screen.contains("Saved sessions"));
        }
    }

    #[test]
    fn short_info_panels_fit_and_long_panels_still_scroll() {
        let mut view = sample(false);
        view.panel = Some(PanelView::Info {
            content: InfoContent::Activity("Only one event"),
            scroll: 0,
        });
        let short = render(96, 30, &view);
        assert!(
            short
                .lines()
                .position(|row| row.contains("Esc back"))
                .unwrap()
                < 14
        );
        let details = (0..50)
            .map(|n| format!("event {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.panel = Some(PanelView::Info {
            content: InfoContent::Activity(&details),
            scroll: u16::MAX,
        });
        let bottom = render(42, 12, &view);
        assert!(bottom.contains("event 49"));
        assert!(!bottom.contains("event 0"));
        let tall = render(150, 48, &view);
        assert!(tall.contains("event 10"));
        assert!(tall.lines().last().unwrap().contains("Esc back"));
    }

    /// Render `terminal`'s buffer as ANSI text so a screen recorder can show it.
    pub(super) fn buffer_ansi(backend: &TestBackend) -> String {
        use ratatui::style::Modifier;
        fn sgr(color: Color, foreground: bool) -> String {
            let base = if foreground { 38 } else { 48 };
            match color {
                Color::Reset => format!("{}", base + 1),
                Color::Indexed(n) => format!("{base};5;{n}"),
                Color::Rgb(r, g, b) => format!("{base};2;{r};{g};{b}"),
                Color::Black => format!("{base};5;0"),
                Color::Red => format!("{base};5;1"),
                Color::Green => format!("{base};5;2"),
                Color::Yellow => format!("{base};5;3"),
                Color::Blue => format!("{base};5;4"),
                Color::Magenta => format!("{base};5;5"),
                Color::Cyan => format!("{base};5;6"),
                Color::Gray => format!("{base};5;7"),
                Color::DarkGray => format!("{base};5;8"),
                Color::LightRed => format!("{base};5;9"),
                Color::LightGreen => format!("{base};5;10"),
                Color::LightYellow => format!("{base};5;11"),
                Color::LightBlue => format!("{base};5;12"),
                Color::LightMagenta => format!("{base};5;13"),
                Color::LightCyan => format!("{base};5;14"),
                Color::White => format!("{base};5;15"),
            }
        }
        let buffer = backend.buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            let mut skip = 0;
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let mut codes = vec!["0".to_owned(), sgr(cell.fg, true), sgr(cell.bg, false)];
                for (modifier, code) in [
                    (Modifier::BOLD, "1"),
                    (Modifier::DIM, "2"),
                    (Modifier::ITALIC, "3"),
                    (Modifier::UNDERLINED, "4"),
                    (Modifier::REVERSED, "7"),
                ] {
                    if cell.modifier.contains(modifier) {
                        codes.push(code.to_owned());
                    }
                }
                out.push_str(&format!("\x1b[{}m{}", codes.join(";"), cell.symbol()));
                skip = ratatui::text::Line::from(cell.symbol())
                    .width()
                    .saturating_sub(1);
            }
            out.push_str("\x1b[0m");
            if y + 1 < buffer.area.height {
                out.push('\n');
            }
        }
        out
    }
}
