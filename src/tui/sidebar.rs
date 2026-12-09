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
use serde_json::Value;

const SUMMARY_CHARS: usize = 112;
const ROLE_CHARS: usize = 32;
const REFRESH_INTERVAL: Duration = Duration::from_millis(750);

struct Task {
    role_slug: String,
    role: String,
    summary: String,
    status: SidebarTaskStatus,
    depth: usize,
    updated_ms: u64,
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

    pub(super) fn refresh_from_runs(
        &mut self,
        runs: &[RunRecord],
        attempt: &str,
        roles: &[Role],
        lead_slug: Option<&str>,
    ) -> bool {
        let selected_identity = self.focused_task.and_then(|index| {
            self.tasks
                .get(index)
                .map(|task| (task.role_slug.clone(), task.summary.clone()))
        });
        let mut matching = runs
            .iter()
            .filter(|run| run.team_run_id.as_deref() == Some(attempt))
            .collect::<Vec<_>>();
        matching.sort_by(|left, right| {
            let left_active = left.status == RunStatus::Running;
            let right_active = right.status == RunStatus::Running;
            right_active
                .cmp(&left_active)
                .then_with(|| right.updated_ms.cmp(&left.updated_ms))
                .then_with(|| right.created_ms.cmp(&left.created_ms))
        });

        let next = matching
            .into_iter()
            .map(|run| {
                let role_slug = run.role.as_deref().unwrap_or("worker");
                let configured_role = roles.iter().find(|role| role.slug == role_slug);
                let role = configured_role.map_or(role_slug, |role| role.name.as_str());
                let summary = match run.status {
                    RunStatus::Running => Some(run.prompt.as_str()),
                    RunStatus::Completed => run.answer.as_deref().or(Some(run.prompt.as_str())),
                    RunStatus::Failed
                    | RunStatus::Paused
                    | RunStatus::Stopped
                    | RunStatus::Interrupted => run
                        .error
                        .as_deref()
                        .or(run.answer.as_deref())
                        .or(Some(run.prompt.as_str())),
                }
                .unwrap_or_default();

                Task {
                    role_slug: role_slug.to_owned(),
                    role: super::compact_field(role, ROLE_CHARS),
                    summary: super::compact_field(summary, SUMMARY_CHARS),
                    status: task_status(run),
                    depth: task_depth(role_slug, roles, lead_slug),
                    updated_ms: run.updated_ms,
                }
            })
            .collect::<Vec<_>>();
        let active_role = next
            .iter()
            .find(|task| task.status == SidebarTaskStatus::Active)
            .map(|task| task.role.clone());
        let changed = !same_tasks(&self.tasks, &next) || self.active_role != active_role;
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
                .and_then(|(role_slug, summary)| {
                    self.tasks
                        .iter()
                        .position(|task| task.role_slug == *role_slug && task.summary == *summary)
                })
                .or_else(|| {
                    selected_identity.as_ref().and_then(|(role_slug, _)| {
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

    pub(super) fn tasks_for_view(&self) -> Vec<SidebarTask<'_>> {
        self.tasks
            .iter()
            .map(|task| SidebarTask {
                role: &task.role,
                summary: &task.summary,
                status: task.status,
                depth: task.depth,
            })
            .collect()
    }

    pub(super) fn view<'a>(&'a self, tasks: &'a [SidebarTask<'a>]) -> SidebarView<'a> {
        SidebarView {
            active_role: self.active_role.as_deref(),
            tasks,
            scroll: self.scroll,
            focused: self.focused,
            focused_task: self.focused_task,
            focused_plan_step: self.focused_plan_step,
        }
    }
}

fn task_status(run: &RunRecord) -> SidebarTaskStatus {
    match run.status {
        RunStatus::Running => SidebarTaskStatus::Active,
        RunStatus::Completed => SidebarTaskStatus::Done,
        RunStatus::Failed if run.outcome == Some(Outcome::Blocked) => SidebarTaskStatus::Blocked,
        RunStatus::Failed => SidebarTaskStatus::Failed,
        RunStatus::Paused => SidebarTaskStatus::Paused,
        RunStatus::Stopped => SidebarTaskStatus::Stopped,
        RunStatus::Interrupted => SidebarTaskStatus::Interrupted,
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
        left.role_slug == right.role_slug
            && left.role == right.role
            && left.summary == right.summary
            && left.status == right.status
            && left.depth == right.depth
            && left.updated_ms == right.updated_ms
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
        sidebar.refresh_from_runs(&runs, "root-run", &roles, Some("lead"));

        let tasks = sidebar.tasks_for_view();
        assert_eq!(tasks[0].role, "Specialist");
        assert_eq!(tasks[0].status, SidebarTaskStatus::Active);
        assert_eq!(tasks[0].depth, 2);
        assert_eq!(tasks[1].role, "Reviewer");
        assert_eq!(tasks[1].status, SidebarTaskStatus::Done);
        assert!(
            tasks
                .iter()
                .all(|task| task.summary.chars().count() <= SUMMARY_CHARS)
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
        sidebar.refresh_from_runs(&first, "root-run", &roles, None);
        sidebar.toggle_focus(0);
        sidebar.move_focus(true, 0);
        assert_eq!(sidebar.selected_role(), Some("Builder"));

        let reordered = [
            run("reviewer", RunStatus::Completed, 30),
            run("builder", RunStatus::Running, 40),
        ];
        sidebar.refresh_from_runs(&reordered, "root-run", &roles, None);
        assert_eq!(sidebar.selected_role(), Some("Builder"));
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
