use std::time::{Duration, Instant};
use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use crate::agent::PlanStep;
use crate::app::App;
use crate::run_store::{Outcome, RunRecord, RunStatus};
use crate::team::Role;
use crate::tui_view::{SidebarTask, SidebarTaskStatus, SidebarView};
use crate::workers::helpers::HelperKind;
use serde_json::Value;

const TITLE_CHARS: usize = 96;
const OUTCOME_CHARS: usize = 112;
const BRIEF_CHARS: usize = 2_000;
const SCOPE_CHARS: usize = 48;
const ROLE_CHARS: usize = 32;
const REFRESH_INTERVAL: Duration = Duration::from_millis(750);
/// Finished helpers remembered for time estimates.
const DURATION_SAMPLES: usize = 64;
/// Separator the `delegate` tool uses to append a helper's scope paths to its brief.
const SCOPE_MARKER: &str = "\n\nScope (workspace paths to focus on): ";

struct Task {
    id: String,
    role_slug: String,
    role: String,
    title: String,
    outcome: String,
    brief: String,
    status: SidebarTaskStatus,
    depth: usize,
    updated_ms: u64,
    created_ms: u64,
    /// Scope paths, shown as the task's target.
    target: String,
    /// What a live task is doing, read from the tail of its trace.
    activity: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Preference {
    #[default]
    Auto,
    Shown,
    Hidden,
}

#[derive(Default)]
pub(super) struct SidebarState {
    visible: bool,
    preference: Preference,
    focused: bool,
    focused_task: Option<usize>,
    focused_plan_step: Option<usize>,
    scroll: u16,
    tasks: Vec<Task>,
    active_role: Option<String>,
    refreshed_attempt: Option<String>,
    refreshed_at: Option<Instant>,
    /// How long finished helpers took this session, by role, newest last.
    /// Estimates for live work come from here.
    durations: Vec<(String, String, u64)>,
}

impl SidebarState {
    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    pub(super) fn focused(&self) -> bool {
        self.focused
    }

    pub(super) fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub(super) fn has_active_tasks(&self) -> bool {
        self.tasks
            .iter()
            .any(|task| task.status == SidebarTaskStatus::Active)
    }

    pub(super) fn toggle(&mut self) {
        if self.visible {
            self.visible = false;
            self.preference = Preference::Hidden;
            self.focused = false;
            self.focused_task = None;
            self.focused_plan_step = None;
        } else {
            self.visible = true;
            self.preference = Preference::Shown;
            self.focused = false;
            self.focused_task = None;
            self.focused_plan_step = None;
        }
    }

    pub(super) fn auto_open_for_plan(&mut self, plan: &[PlanStep]) {
        if plan.len() >= 2 {
            self.auto_open();
        }
    }

    pub(super) fn auto_open_for_delegation(&mut self) {
        self.auto_open();
    }

    fn auto_open(&mut self) {
        if self.preference != Preference::Hidden {
            self.visible = true;
        }
    }

    pub(super) fn clear_attempt(&mut self) {
        if self.preference == Preference::Auto {
            self.visible = false;
            self.focused = false;
        }
        self.tasks.clear();
        self.active_role = None;
        self.focused_task = None;
        self.focused_plan_step = None;
        self.scroll = 0;
        self.refreshed_attempt = None;
        self.refreshed_at = None;
    }

    pub(super) fn inherit_preference(&mut self, previous: &Self) {
        let auto_opened_here = self.preference == Preference::Auto && self.visible;
        self.preference = previous.preference;
        self.visible = match previous.preference {
            Preference::Auto => auto_opened_here,
            Preference::Shown => true,
            Preference::Hidden => false,
        };
        self.focused = false;
        self.focused_task = None;
        self.focused_plan_step = None;
        self.scroll = 0;
    }

    pub(super) fn refresh_due(&self, attempt: &str, now: Instant) -> bool {
        self.refreshed_attempt.as_deref() != Some(attempt)
            || self
                .refreshed_at
                .is_none_or(|refreshed| now.duration_since(refreshed) >= REFRESH_INTERVAL)
    }

    pub(super) fn invalidate_refresh(&mut self) {
        self.refreshed_at = None;
    }

    /// Rebuild the task list from the attempt's delegated runs.
    ///
    /// `lead_finished` marks the lead attempt as over: work it left running or
    /// paused can no longer continue, so it reads as interrupted or stopped
    /// instead of active.
    pub(super) fn refresh_from_runs(
        &mut self,
        runs: &[RunRecord],
        attempt: &str,
        roles: &[Role],
        lead_slug: Option<&str>,
        lead_finished: bool,
    ) -> bool {
        let selected_identity = self.focused_task.and_then(|index| {
            self.tasks
                .get(index)
                .map(|task| (task.id.clone(), task.role_slug.clone()))
        });
        let mut matching = runs
            .iter()
            .filter(|run| run.team_run_id.as_deref() == Some(attempt))
            .collect::<Vec<_>>();
        matching.sort_by(|left, right| {
            let left_active = task_status(left, lead_finished) == SidebarTaskStatus::Active;
            let right_active = task_status(right, lead_finished) == SidebarTaskStatus::Active;
            right_active
                .cmp(&left_active)
                .then_with(|| right.updated_ms.cmp(&left.updated_ms))
                .then_with(|| right.created_ms.cmp(&left.created_ms))
        });
        let briefs = matching
            .iter()
            .map(|run| split_brief(&run.prompt).0)
            .collect::<Vec<_>>();

        let next = matching
            .iter()
            .enumerate()
            .map(|(index, run)| {
                let role_slug = run.role.as_deref().unwrap_or("worker");
                let role = roles
                    .iter()
                    .find(|role| role.slug == role_slug)
                    .map(|role| role.name.as_str())
                    .or_else(|| HelperKind::from_slug(role_slug).map(HelperKind::name))
                    .unwrap_or(role_slug);
                let (brief, scope) = split_brief(&run.prompt);
                let siblings = briefs
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, brief)| *brief)
                    .collect::<Vec<_>>();
                let status = task_status(run, lead_finished);
                Task {
                    id: run.id.clone(),
                    role_slug: role_slug.to_owned(),
                    role: super::compact_field(role, ROLE_CHARS),
                    title: task_title(brief, &scope, &siblings),
                    outcome: super::compact_field(&task_outcome(run, status), OUTCOME_CHARS),
                    brief: bounded_brief(brief),
                    status,
                    depth: task_depth(role_slug, roles, lead_slug),
                    updated_ms: run.updated_ms,
                    created_ms: run.created_ms,
                    target: super::compact_field(&scope.join(", "), SCOPE_CHARS),
                    activity: self
                        .tasks
                        .iter()
                        .find(|task| task.id == run.id)
                        .map(|task| task.activity.clone())
                        .unwrap_or_default(),
                }
            })
            .collect::<Vec<_>>();
        let active_role = next
            .iter()
            .find(|task| task.status == SidebarTaskStatus::Active)
            .map(|task| task.role.clone());
        let changed = !same_tasks(&self.tasks, &next) || self.active_role != active_role;
        for task in next
            .iter()
            .filter(|task| task.status == SidebarTaskStatus::Done)
        {
            if !self.durations.iter().any(|(id, _, _)| *id == task.id) {
                self.durations.push((
                    task.id.clone(),
                    task.role_slug.clone(),
                    task.updated_ms.saturating_sub(task.created_ms) / 1000,
                ));
            }
        }
        let overflow = self.durations.len().saturating_sub(DURATION_SAMPLES);
        self.durations.drain(..overflow);
        self.tasks = next;
        self.active_role = active_role;
        self.refreshed_attempt = Some(attempt.to_owned());
        self.refreshed_at = Some(Instant::now());
        if !self.tasks.is_empty() {
            self.auto_open();
        }
        if self.focused && self.focused_plan_step.is_none() {
            self.focused_task = selected_identity
                .as_ref()
                .and_then(|(id, _)| self.tasks.iter().position(|task| task.id == *id))
                .or_else(|| {
                    selected_identity.as_ref().and_then(|(_, role_slug)| {
                        self.tasks
                            .iter()
                            .position(|task| task.role_slug == *role_slug)
                    })
                })
                .or_else(|| {
                    (!self.tasks.is_empty()).then(|| {
                        self.focused_task
                            .unwrap_or_default()
                            .min(self.tasks.len() - 1)
                    })
                });
        } else if !self.focused {
            self.focused_task = None;
        }
        changed
    }

    pub(super) fn toggle_focus(&mut self, plan_len: usize) {
        if !self.visible {
            return;
        }
        self.focused = !self.focused;
        self.focused_task = if self.focused && !self.tasks.is_empty() {
            Some(0)
        } else {
            None
        };
        self.focused_plan_step = if self.focused && self.tasks.is_empty() && plan_len > 0 {
            Some(0)
        } else {
            None
        };
        self.scroll = 0;
    }

    pub(super) fn leave_focus(&mut self) {
        self.focused = false;
        self.focused_task = None;
        self.focused_plan_step = None;
    }

    pub(super) fn move_focus(&mut self, down: bool, plan_len: usize) -> bool {
        if !self.focused {
            return false;
        }
        let task_count = self.tasks.len();
        let total = task_count + plan_len;
        if total == 0 {
            return true;
        }
        let current = self
            .focused_task
            .or_else(|| self.focused_plan_step.map(|index| task_count + index))
            .unwrap_or(0);
        let selected = if down {
            current.saturating_add(1).min(total - 1)
        } else {
            current.saturating_sub(1)
        };
        if selected < task_count {
            self.focused_task = Some(selected);
            self.focused_plan_step = None;
        } else {
            self.focused_task = None;
            self.focused_plan_step = Some(selected - task_count);
        }
        true
    }

    pub(super) fn focused_plan_step(&self) -> Option<usize> {
        self.focused_plan_step
    }

    pub(super) fn page(&mut self, down: bool, plan_len: usize) {
        for _ in 0..4 {
            self.move_focus(down, plan_len);
        }
        self.scroll = if down {
            self.scroll.saturating_add(4)
        } else {
            self.scroll.saturating_sub(4)
        };
    }

    pub(super) fn set_scroll(&mut self, max: u16) {
        self.scroll = self.scroll.min(max);
    }

    #[cfg(test)]
    pub(super) fn selected_role(&self) -> Option<&str> {
        self.focused_task
            .and_then(|index| self.tasks.get(index))
            .map(|task| task.role.as_str())
    }

    pub(super) fn focused_task_slug(&self) -> Option<&str> {
        self.focused_task
            .and_then(|index| self.tasks.get(index))
            .map(|task| task.role_slug.as_str())
    }

    /// Read what each live task is doing from the tail of its trace.
    pub(super) fn refresh_activity(&mut self, app: &App) -> bool {
        let mut changed = false;
        for task in &mut self.tasks {
            let activity = if task.status == SidebarTaskStatus::Active {
                app.runs
                    .trace_path(&task.id)
                    .ok()
                    .and_then(|path| latest_activity(&path))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            changed |= activity != task.activity;
            task.activity = activity;
        }
        changed
    }

    fn task_seconds(task: &Task, now_ms: u64) -> u64 {
        let end = if task.status == SidebarTaskStatus::Active {
            now_ms
        } else {
            task.updated_ms
        };
        end.saturating_sub(task.created_ms) / 1000
    }

    /// Seconds since the first delegated task of this attempt started; while
    /// work is live it runs to now, afterwards to the last update.
    fn elapsed_seconds(&self, now_ms: u64) -> Option<u64> {
        let start = self.tasks.iter().map(|task| task.created_ms).min()?;
        let end = if self.has_active_tasks() {
            now_ms
        } else {
            self.tasks.iter().map(|task| task.updated_ms).max()?
        };
        Some(end.saturating_sub(start) / 1000)
    }

    /// Seconds until the live tasks should finish: each is expected to take
    /// as long as finished helpers of its role did (any role as a fallback),
    /// and they run in parallel, so the slowest one decides. `None` when no
    /// helper has finished yet this session or nothing is running.
    fn eta_seconds(&self, now_ms: u64) -> Option<u64> {
        let typical = |role: &str| {
            let mut samples = self
                .durations
                .iter()
                .filter(|(_, slug, _)| slug == role)
                .map(|(_, _, seconds)| *seconds)
                .collect::<Vec<_>>();
            if samples.is_empty() {
                samples = self.durations.iter().map(|(_, _, s)| *s).collect();
            }
            samples.sort_unstable();
            // The upper quartile: a helper still running is more often one
            // of the slow ones than a typical one.
            samples
                .get(samples.len().saturating_sub(1) * 3 / 4)
                .copied()
        };
        self.tasks
            .iter()
            .filter(|task| task.status == SidebarTaskStatus::Active)
            .map(|task| {
                typical(&task.role_slug)
                    .map(|expected| expected.saturating_sub(Self::task_seconds(task, now_ms)))
            })
            .collect::<Option<Vec<_>>>()
            .and_then(|remaining| remaining.into_iter().max())
    }

    pub(super) fn tasks_for_view(&self) -> Vec<SidebarTask<'_>> {
        let now_ms = crate::run_store::now_ms();
        self.tasks
            .iter()
            .map(|task| SidebarTask {
                target: &task.target,
                seconds: Some(Self::task_seconds(task, now_ms)),
                activity: &task.activity,
                role: &task.role,
                title: &task.title,
                outcome: &task.outcome,
                brief: &task.brief,
                status: task.status,
                depth: task.depth,
            })
            .collect()
    }

    /// Live delegated work grouped by role, in first-seen order, for the header.
    pub(super) fn active_counts(&self) -> Vec<(&str, usize)> {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for task in self
            .tasks
            .iter()
            .filter(|task| task.status == SidebarTaskStatus::Active)
        {
            match counts.iter_mut().find(|(role, _)| *role == task.role) {
                Some((_, count)) => *count += 1,
                None => counts.push((&task.role, 1)),
            }
        }
        counts
    }

    pub(super) fn view<'a>(&'a self, tasks: &'a [SidebarTask<'a>]) -> SidebarView<'a> {
        SidebarView {
            active_role: self.active_role.as_deref(),
            tasks,
            scroll: self.scroll,
            focused: self.focused,
            focused_task: self.focused_task,
            focused_plan_step: self.focused_plan_step,
            elapsed_seconds: self.elapsed_seconds(crate::run_store::now_ms()),
            eta_seconds: self.eta_seconds(crate::run_store::now_ms()),
        }
    }

    /// `2/6 done · ~40s left` for the status line while the lead waits.
    pub(super) fn progress_note(&self) -> Option<String> {
        if self.tasks.is_empty() {
            return None;
        }
        let done = self
            .tasks
            .iter()
            .filter(|task| task.status != SidebarTaskStatus::Active)
            .count();
        let mut note = format!("{done}/{}", self.tasks.len());
        if let Some(eta) = self.eta_seconds(crate::run_store::now_ms()) {
            note.push_str(&format!(" · {}", crate::tui_view::eta_label(eta)));
        }
        Some(note)
    }
}

/// The most recent tool a helper started, as a short phrase.
fn latest_activity(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 16 * 1024;
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    tail.lines().rev().find_map(|line| {
        if !line.contains("\"tool_intent\"") {
            return None;
        }
        let row = serde_json::from_str::<Value>(line).ok()?;
        if row["event"] != "tool_intent" {
            return None;
        }
        let name = row["data"]["name"].as_str()?;
        let arguments = row["data"]["arguments"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or(Value::Null);
        let subject = ["path", "pattern", "command", "query"]
            .iter()
            .find_map(|key| arguments[key].as_str())
            .unwrap_or_default();
        let verb = match name {
            "read_file" => "reading",
            "list_dir" => "listing",
            "grep" => "searching",
            "glob" => "finding",
            "edit_file" | "write_file" => "editing",
            "run_check" => "running the check",
            "bash" => "running",
            "git_changes" => "reviewing changes",
            other => other,
        };
        Some(super::compact_field(
            format!("{verb} {subject}").trim(),
            OUTCOME_CHARS,
        ))
    })
}

fn task_status(run: &RunRecord, lead_finished: bool) -> SidebarTaskStatus {
    match run.status {
        RunStatus::Running if lead_finished => SidebarTaskStatus::Interrupted,
        RunStatus::Paused if lead_finished => SidebarTaskStatus::Stopped,
        RunStatus::Running => SidebarTaskStatus::Active,
        RunStatus::Completed => SidebarTaskStatus::Done,
        RunStatus::Failed if run.outcome == Some(Outcome::Blocked) => SidebarTaskStatus::Blocked,
        RunStatus::Failed => SidebarTaskStatus::Failed,
        RunStatus::Paused => SidebarTaskStatus::Paused,
        RunStatus::Stopped => SidebarTaskStatus::Stopped,
        RunStatus::Interrupted => SidebarTaskStatus::Interrupted,
    }
}

/// Split a delegated prompt into its brief and the scope paths appended by `delegate`.
fn split_brief(prompt: &str) -> (&str, Vec<&str>) {
    match prompt.rfind(SCOPE_MARKER) {
        Some(index) => (
            prompt[..index].trim(),
            prompt[index + SCOPE_MARKER.len()..]
                .split(", ")
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .collect(),
        ),
        None => (prompt.trim(), Vec::new()),
    }
}

/// A short, distinguishing title: scope paths first, then the brief's goal.
///
/// Helpers started together often share boilerplate ("Survey the Rust
/// codebase at the workspace root…"), so leading clauses and sentences that a
/// sibling brief repeats are skipped before the first remaining sentence is
/// used.
fn task_title(brief: &str, scope: &[&str], siblings: &[&str]) -> String {
    let goal = goal_sentence(brief, siblings);
    let goal = super::compact_field(&goal, TITLE_CHARS);
    if scope.is_empty() {
        return goal;
    }
    let scope = super::compact_field(&scope.join(", "), SCOPE_CHARS);
    if goal.is_empty() {
        scope
    } else {
        format!("[{scope}] {goal}")
    }
}

fn goal_sentence(brief: &str, siblings: &[&str]) -> String {
    let words = brief.split_whitespace().collect::<Vec<_>>();
    if words.is_empty() {
        return String::new();
    }
    let siblings = siblings
        .iter()
        .map(|brief| brief.split_whitespace().collect::<Vec<_>>())
        .collect::<Vec<_>>();

    // Drop a leading clause every word of which a sibling repeats.
    let shared = siblings
        .iter()
        .map(|other| common_prefix(&words, other))
        .max()
        .unwrap_or_default();
    let mut start = (1..=shared)
        .rev()
        .find(|&end| ends_clause(words[end - 1]))
        .filter(|&end| end < words.len())
        .unwrap_or(0);

    // Then skip whole sentences that closely repeat a sibling's sentence.
    for _ in 0..4 {
        let end = sentence_end(&words, start);
        if end >= words.len() {
            break;
        }
        let length = end - start;
        let repeated = siblings.iter().any(|other| {
            sentence_starts(other).any(|from| {
                let shared = common_prefix(&words[start..end], &other[from..]);
                shared >= 3 && shared * 5 >= length * 3
            })
        });
        if !repeated {
            break;
        }
        start = end;
    }

    // A shared lead-in without punctuation that ends in a connector
    // ("Survey this codebase and …") is dropped too, if a real goal follows.
    if start == 0
        && shared >= 3
        && shared + 3 <= words.len()
        && matches!(
            words[shared - 1].to_ascii_lowercase().as_str(),
            "and" | "to" | "then" | "that" | "so"
        )
    {
        start = shared;
    }

    // "Goal: find …" reads better as "Find …".
    if start + 1 < words.len() && is_label(words[start]) {
        start += 1;
    }
    let end = sentence_end(&words, start);
    let mut title = words[start..end].join(" ");
    while title.ends_with(['.', ':', ';', ',']) {
        title.pop();
    }
    let mut characters = title.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => String::new(),
    }
}

fn common_prefix(left: &[&str], right: &[&str]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
        .count()
}

fn ends_clause(word: &str) -> bool {
    ends_sentence(word) || word.ends_with([',', ':', ';'])
}

fn ends_sentence(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', ')', ']', '`']);
    if !trimmed.ends_with(['.', '!', '?']) {
        return false;
    }
    let stem = trimmed
        .trim_start_matches(['(', '[', '"', '\''])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    !matches!(
        stem.as_str(),
        "e.g" | "i.e" | "etc" | "vs" | "cf" | "approx"
    )
}

/// One past the last word of the sentence that starts at `start`.
fn sentence_end(words: &[&str], start: usize) -> usize {
    words[start..]
        .iter()
        .position(|word| ends_sentence(word))
        .map_or(words.len(), |offset| start + offset + 1)
}

fn sentence_starts<'a>(words: &'a [&'a str]) -> impl Iterator<Item = usize> + 'a {
    std::iter::once(0).chain(
        words
            .iter()
            .enumerate()
            .filter(|(index, word)| ends_sentence(word) && index + 1 < words.len())
            .map(|(index, _)| index + 1),
    )
}

fn is_label(word: &str) -> bool {
    word.strip_suffix(':').is_some_and(|label| {
        (2..=12).contains(&label.len()) && label.chars().all(|ch| ch.is_ascii_alphabetic())
    })
}

/// The result, problem, or stop reason shown under the title.
fn task_outcome(run: &RunRecord, status: SidebarTaskStatus) -> String {
    let error = run.error.as_deref().filter(|text| !text.trim().is_empty());
    let answer = run.answer.as_deref().filter(|text| !text.trim().is_empty());
    let text = match run.status {
        RunStatus::Running if status != SidebarTaskStatus::Active => {
            Some("The lead attempt ended before this finished")
        }
        RunStatus::Running => None,
        RunStatus::Completed => answer,
        RunStatus::Failed | RunStatus::Paused | RunStatus::Stopped | RunStatus::Interrupted => {
            error.or(answer)
        }
    };
    let text = text.unwrap_or_default();
    // Markdown emphasis and list markers are noise in a one-line preview.
    text.split_whitespace()
        .filter(|word| !matches!(*word, "-" | "*" | "•"))
        .map(|word| word.trim_matches('*'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn bounded_brief(brief: &str) -> String {
    let mut chars = brief.chars();
    let prefix = chars.by_ref().take(BRIEF_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn task_depth(role_slug: &str, roles: &[Role], lead_slug: Option<&str>) -> usize {
    let Some(lead_slug) = lead_slug else {
        return 0;
    };
    let mut parent = roles
        .iter()
        .find(|role| role.slug == role_slug)
        .and_then(|role| role.reports_to.as_deref());
    let mut seen = std::collections::HashSet::new();
    let mut depth = 0;
    while let Some(slug) = parent {
        if slug == lead_slug {
            return depth + 1;
        }
        if !seen.insert(slug) {
            break;
        }
        depth += 1;
        parent = roles
            .iter()
            .find(|role| role.slug == slug)
            .and_then(|role| role.reports_to.as_deref());
    }
    depth
}

fn same_tasks(left: &[Task], right: &[Task]) -> bool {
    left.iter().zip(right).all(|(left, right)| {
        left.id == right.id
            && left.role == right.role
            && left.title == right.title
            && left.outcome == right.outcome
            && left.status == right.status
            && left.depth == right.depth
            && left.updated_ms == right.updated_ms
            && left.target == right.target
    }) && left.len() == right.len()
}

pub(super) fn restored_plan(app: &App, current: &RunRecord) -> Option<Vec<PlanStep>> {
    let path = app.runs.trace_path(&current.id).ok()?;
    latest_accepted_plan(&path)
}

fn latest_accepted_plan(path: &Path) -> Option<Vec<PlanStep>> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut latest = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if !line
            .windows(b"tool_result".len())
            .any(|window| window == b"tool_result")
            || !line
                .windows(b"update_plan".len())
                .any(|window| window == b"update_plan")
        {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(plan) = accepted_plan(&row) {
            latest = Some(plan);
        }
    }
    latest
}

pub(super) fn accepted_plan(row: &Value) -> Option<Vec<PlanStep>> {
    if row["event"] != "tool_result" || row["data"]["name"] != "update_plan" {
        return None;
    }
    steps_from_value(&row["data"]["result"])
}

fn steps_from_value(value: &Value) -> Option<Vec<PlanStep>> {
    if let Some(encoded) = value.as_str() {
        return serde_json::from_str::<Value>(encoded)
            .ok()
            .and_then(|value| steps_from_value(&value));
    }
    let steps = value.get("steps")?.clone();
    serde_json::from_value(steps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use crate::agent::StepStatus;
    use serde_json::json;

    #[test]
    fn estimates_come_from_how_long_finished_helpers_took() {
        let now = crate::run_store::now_ms();
        let helper = |id: &str, status: RunStatus, started_ago: u64, ran: u64| {
            let mut record = run("builtin-explore", status, 0);
            record.id = id.to_owned();
            record.created_ms = now - started_ago * 1000;
            record.updated_ms = record.created_ms + ran * 1000;
            record
        };
        let mut sidebar = SidebarState::default();
        // Nothing has finished yet: no estimate to give.
        let mut runs = vec![
            helper("a", RunStatus::Running, 10, 0),
            helper("b", RunStatus::Running, 10, 0),
        ];
        sidebar.refresh_from_runs(&runs, "root-run", &[], None, false);
        assert_eq!(sidebar.eta_seconds(now), None);
        assert_eq!(sidebar.progress_note().as_deref(), Some("0/2"));

        // One finished in 30s; the other, 10s in, should need about 20 more.
        runs[0] = helper("a", RunStatus::Completed, 30, 30);
        sidebar.refresh_from_runs(&runs, "root-run", &[], None, false);
        assert_eq!(sidebar.eta_seconds(now), Some(20));
        assert_eq!(sidebar.progress_note().as_deref(), Some("1/2 · ~20s left"));
        let tasks = sidebar.tasks_for_view();
        let view = sidebar.view(&tasks);
        assert_eq!(view.eta_seconds, Some(20));
        assert!(view.elapsed_seconds.is_some_and(|seconds| seconds >= 30));

        // Past the estimate it says so instead of counting below zero.
        assert_eq!(sidebar.eta_seconds(now + 60_000), Some(0));
        assert_eq!(crate::tui_view::eta_label(0), "finishing");
        assert_eq!(crate::tui_view::duration_label(125), "2m 05s");

        // The next attempt keeps what it learned.
        sidebar.clear_attempt();
        let next = vec![helper("c", RunStatus::Running, 5, 0)];
        sidebar.refresh_from_runs(&next, "root-run", &[], None, false);
        assert_eq!(sidebar.eta_seconds(now), Some(25));
    }

    #[test]
    fn a_helpers_latest_tool_call_becomes_its_activity() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("trace.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"data":{"arguments":"{\"path\": \"src/a.rs\"}","name":"read_file"},"event":"tool_intent"}"#,
                "\n",
                r#"{"data":{"name":"read_file"},"event":"tool_result"}"#,
                "\n",
                r#"{"data":{"arguments":"{\"pattern\": \"fn main\"}","name":"grep"},"event":"tool_intent"}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(latest_activity(&path).as_deref(), Some("searching fn main"));
        assert_eq!(latest_activity(&folder.path().join("missing")), None);
    }

    fn run(role: &str, status: RunStatus, updated_ms: u64) -> RunRecord {
        let mut run = RunRecord::pending(
            Path::new("/tmp/project"),
            "assigned task",
            "model",
            "route",
            "medium",
        );
        run.id = format!("child-{role}-{updated_ms}");
        run.role = Some(role.to_owned());
        run.team_run_id = Some("root-run".to_owned());
        run.status = status;
        run.updated_ms = updated_ms;
        run
    }

    #[test]
    fn explicit_close_suppresses_automatic_open_until_toggled_again() {
        let plan = vec![
            PlanStep {
                task: "first".into(),
                status: StepStatus::Pending,
            },
            PlanStep {
                task: "second".into(),
                status: StepStatus::Pending,
            },
        ];
        let mut sidebar = SidebarState::default();
        sidebar.auto_open_for_plan(&plan);
        assert!(sidebar.visible());

        sidebar.toggle();
        assert!(!sidebar.visible());
        sidebar.auto_open_for_plan(&plan);
        sidebar.auto_open_for_delegation();
        assert!(!sidebar.visible());

        sidebar.toggle();
        assert!(sidebar.visible());
    }

    #[test]
    fn snapshots_put_live_tasks_first_bound_summaries_and_keep_role_depth() {
        let lead = Role::new("lead", "Lead");
        let mut reviewer = Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("lead".into());
        let mut specialist = Role::new("specialist", "Specialist");
        specialist.reports_to = Some("reviewer".into());
        let roles = [lead, reviewer, specialist];
        let runs = [
            run("reviewer", RunStatus::Completed, 20),
            run("specialist", RunStatus::Running, 10),
        ];
        let mut sidebar = SidebarState::default();
        sidebar.refresh_from_runs(&runs, "root-run", &roles, Some("lead"), false);

        let tasks = sidebar.tasks_for_view();
        assert_eq!(tasks[0].role, "Specialist");
        assert_eq!(tasks[0].status, SidebarTaskStatus::Active);
        assert_eq!(tasks[0].depth, 2);
        assert_eq!(tasks[1].role, "Reviewer");
        assert_eq!(tasks[1].status, SidebarTaskStatus::Done);
        assert!(
            tasks
                .iter()
                .all(|task| task.title.chars().count() <= TITLE_CHARS + 1)
        );
    }

    #[test]
    fn focused_task_tracks_its_role_when_live_status_changes_order() {
        let roles = [
            Role::new("reviewer", "Reviewer"),
            Role::new("builder", "Builder"),
        ];
        let mut sidebar = SidebarState::default();
        let first = [
            run("reviewer", RunStatus::Running, 10),
            run("builder", RunStatus::Completed, 20),
        ];
        sidebar.refresh_from_runs(&first, "root-run", &roles, None, false);
        sidebar.toggle_focus(0);
        sidebar.move_focus(true, 0);
        assert_eq!(sidebar.selected_role(), Some("Builder"));

        let reordered = [
            run("reviewer", RunStatus::Completed, 30),
            run("builder", RunStatus::Running, 40),
        ];
        sidebar.refresh_from_runs(&reordered, "root-run", &roles, None, false);
        assert_eq!(sidebar.selected_role(), Some("Builder"));
    }

    fn helper(id: &str, kind: &str, prompt: &str, status: RunStatus) -> RunRecord {
        let mut run = run(kind, status, 10);
        run.id = id.to_owned();
        run.prompt = prompt.to_owned();
        run
    }

    #[test]
    fn helper_titles_skip_shared_boilerplate_and_lead_with_scope() {
        let runs = [
            helper(
                "a",
                "builtin-explore",
                "Survey the Rust codebase at the workspace root (src/ directory, plus tests/ if relevant). Goal: find EVERY place where 'permissions modes' are checked.",
                RunStatus::Running,
            ),
            helper(
                "b",
                "builtin-explore",
                "Survey the Rust codebase at the workspace root (src/ directory). Goal: list ALL TUI keyboard shortcuts / keybindings. Look in src/tui.rs.",
                RunStatus::Running,
            ),
            helper(
                "c",
                "builtin-explore",
                "Survey the Rust codebase at the workspace root (src/ directory, plus tests/ if relevant). Goal: find EVERY place where 'model effort' (e.g. reasoning effort) is validated.",
                RunStatus::Running,
            ),
            helper(
                "d",
                "builtin-build",
                "In src/prices.rs, add a doc comment above `pub fn load`. Read the body first.\n\nScope (workspace paths to focus on): src/prices.rs",
                RunStatus::Running,
            ),
        ];
        let mut sidebar = SidebarState::default();
        sidebar.refresh_from_runs(&runs, "root-run", &[], Some("assistant"), false);
        let tasks = sidebar.tasks_for_view();
        let titles = tasks.iter().map(|task| task.title).collect::<Vec<_>>();
        assert!(
            titles.contains(&"Find EVERY place where 'permissions modes' are checked"),
            "{titles:?}"
        );
        assert!(
            titles.contains(&"List ALL TUI keyboard shortcuts / keybindings"),
            "{titles:?}"
        );
        assert!(
            titles.contains(
                &"Find EVERY place where 'model effort' (e.g. reasoning effort) is validated"
            ),
            "{titles:?}"
        );
        assert!(
            titles.contains(
                &"[src/prices.rs] In src/prices.rs, add a doc comment above `pub fn load`"
            ),
            "{titles:?}"
        );
        assert!(tasks.iter().any(|task| task.role == "Explore"));
        assert!(tasks.iter().any(|task| task.role == "Build"));
        let build = tasks.iter().find(|task| task.role == "Build").unwrap();
        assert_eq!(
            build.brief,
            "In src/prices.rs, add a doc comment above `pub fn load`. Read the body first."
        );
        assert_eq!(sidebar.active_counts(), vec![("Explore", 3), ("Build", 1)]);
    }

    #[test]
    fn unpunctuated_shared_lead_ins_are_dropped_from_titles() {
        let first = "Survey this codebase and list all TUI keyboard shortcuts / keybindings.";
        let second = "Survey this codebase and find every place where model effort is validated.";
        assert_eq!(
            task_title(first, &[], &[second]),
            "List all TUI keyboard shortcuts / keybindings"
        );
        assert_eq!(
            task_title(second, &[], &[first]),
            "Find every place where model effort is validated"
        );
        // A lone brief keeps its full opening.
        assert_eq!(
            task_title(first, &[], &[]),
            "Survey this codebase and list all TUI keyboard shortcuts / keybindings"
        );
    }

    #[test]
    fn shared_leading_clauses_are_dropped_from_titles() {
        let siblings = ["In the Rust workspace at the root, list ALL TUI keyboard shortcuts."];
        assert_eq!(
            goal_sentence(
                "In the Rust workspace at the root, find every place the model 'effort' value is validated. Report file:line.",
                &siblings
            ),
            "Find every place the model 'effort' value is validated"
        );
        assert_eq!(
            goal_sentence("Map the parser entry points.", &[]),
            "Map the parser entry points"
        );
        assert_eq!(goal_sentence("   ", &[]), "");
    }

    #[test]
    fn work_left_behind_by_a_finished_lead_is_not_active() {
        let mut paused = run("builtin-build", RunStatus::Paused, 20);
        paused.error = Some("run needs a question decision".into());
        let runs = [run("builtin-explore", RunStatus::Running, 10), paused];
        let mut sidebar = SidebarState::default();
        sidebar.refresh_from_runs(&runs, "root-run", &[], None, false);
        assert!(sidebar.has_active_tasks());

        sidebar.refresh_from_runs(&runs, "root-run", &[], None, true);
        assert!(!sidebar.has_active_tasks());
        assert!(sidebar.active_counts().is_empty());
        let tasks = sidebar.tasks_for_view();
        let explore = tasks.iter().find(|task| task.role == "Explore").unwrap();
        assert_eq!(explore.status, SidebarTaskStatus::Interrupted);
        assert!(explore.outcome.contains("lead attempt ended"));
        let build = tasks.iter().find(|task| task.role == "Build").unwrap();
        assert_eq!(build.status, SidebarTaskStatus::Stopped);
        assert_eq!(build.outcome, "run needs a question decision");
    }

    #[test]
    fn restored_plan_uses_latest_accepted_tool_result_only() {
        let rows = [
            json!({"event":"tool_result","data":{"name":"update_plan","result":{"steps":[{"task":"accepted","status":"pending"}]}}}),
            json!({"event":"tool_intent","data":{"name":"update_plan","arguments":"{\"steps\":[{\"task\":\"rejected\",\"status\":\"in_progress\"}]}"}}),
            json!({"event":"tool_result","data":{"name":"read_file","result":{"steps":[{"task":"not a plan","status":"done"}]}}}),
            json!({"event":"tool_result","data":{"name":"update_plan","result":"{\"steps\":[{\"task\":\"latest accepted\",\"status\":\"in_progress\"}]}"}}),
        ];
        let plan = rows
            .iter()
            .rev()
            .find_map(accepted_plan)
            .expect("plan restored from trace");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].task, "latest accepted");
        assert_eq!(plan[0].status, StepStatus::InProgress);

        let rejected_only = json!({"event":"tool_intent","data":{"name":"update_plan","arguments":"{\"steps\":[{\"task\":\"rejected\",\"status\":\"pending\"}]}"}});
        assert!(accepted_plan(&rejected_only).is_none());
    }
}
