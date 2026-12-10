use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::agent::Options;
use crate::connections;
use crate::projects::{ReviewPolicy, StaffingMode};
use crate::run_store::RunRecord;
use crate::team::{ModelTier, Role, Team};
use crate::worktrees;

pub mod helpers;
use helpers::HelperKind;

/// Session report slots: the most workers one lead may start in a session.
const SESSION_SLOTS: usize = 12;
/// Swarm mode: helpers that may run at once, and starts allowed per message.
const SWARM_CONCURRENT: usize = 8;
pub(crate) const SWARM_SLOTS: usize = 48;

#[derive(Clone)]
pub struct Plan {
    pub data_dir: PathBuf,
    pub roles: Vec<Role>,
    /// Full roster used to authorize team messages. `roles` remains only the
    /// direct reports this lead may spawn.
    pub roster: Vec<Role>,
    pub project_id: String,
    pub lead_instructions: String,
    pub lead_slug: String,
    pub root: PathBuf,
    pub depth: u8,
    pub max_concurrent: usize,
    pub staffing_mode: StaffingMode,
    /// The lead has no configured direct reports, so `roles` holds the
    /// built-in helper kinds and the lead delegates with `delegate`.
    pub helpers: bool,
    /// Whether `project_id` names a registered project record. An
    /// unregistered folder uses a virtual, non-persisted context.
    pub registered: bool,
}

/// Grace period after a helper's own deadline before its lead stops waiting
/// and stops the process.
const WAIT_GRACE: Duration = Duration::from_secs(60);

/// How long stopped workers get to record their own final status before
/// they are killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

impl Plan {
    pub fn from_team(
        data_dir: PathBuf,
        project: &crate::projects::Project,
        team: &Team,
        role: Option<&str>,
        depth: u8,
    ) -> Result<Self> {
        let project_id = project.id.clone();
        let lead = match role {
            Some(role) => team.find(role)?,
            None => team
                .roles
                .iter()
                .find(|role| role.reports_to.is_none())
                .context("team has no lead")?,
        };
        let roles = team
            .roles
            .iter()
            .filter(|role| {
                depth < project.settings.max_depth.unwrap_or(3)
                    && role.reports_to.as_deref() == Some(&lead.slug)
            })
            .cloned()
            .collect();
        let roster = team.roles.clone();
        let skills = crate::skills::SkillStore::open(&data_dir, Some(&project_id))?;
        let mut lead_instructions = String::new();
        if !lead.instructions.trim().is_empty() {
            lead_instructions = format!("\n\nRole {}:\n{}", lead.name, lead.instructions);
        }
        lead_instructions.push_str(&skills.instructions(&lead.slug, 16 * 1024)?);
        lead_instructions.push_str(match project.settings.review_policy {
            ReviewPolicy::Always => "\n\nReview policy: have every change reviewed before finishing, alongside the next step.",
            ReviewPolicy::Never => "\n\nReview policy: do not ask for review unless a required report or explicit rule demands it; verify and finish.",
            ReviewPolicy::Risk => "\n\nReview policy: request review when the brief or role instructions demand it, the change touches security-sensitive code, the diff is large, or verification failed once; otherwise verify and finish.",
        });
        Ok(Self {
            data_dir,
            project_id,
            roles,
            roster,
            lead_instructions,
            lead_slug: lead.slug.clone(),
            depth,
            max_concurrent: project.settings.max_concurrent.unwrap_or(3),
            staffing_mode: project.settings.staffing_mode,
            root: project.path.clone(),
            helpers: false,
            registered: true,
        })
    }

    /// A lead plan for a folder that was never registered: the default
    /// single assistant, default settings, and nothing written to disk.
    pub fn unregistered(data_dir: PathBuf, project: &crate::projects::Project, depth: u8) -> Self {
        let lead = Role::new("assistant", "Assistant");
        Self {
            data_dir,
            project_id: project.id.clone(),
            roles: Vec::new(),
            roster: vec![lead.clone()],
            lead_instructions: String::new(),
            lead_slug: lead.slug,
            depth,
            max_concurrent: project.settings.max_concurrent.unwrap_or(3),
            staffing_mode: project.settings.staffing_mode,
            root: project.path.clone(),
            helpers: false,
            registered: false,
        }
    }

    /// Offers the built-in helper kinds when the lead has no direct reports.
    /// Helpers report to this lead only and cannot delegate further.
    ///
    /// `build` helpers are offered only when `build` is set (the
    /// `builtin_build_helpers` setting): there is no merge-back flow yet, so a
    /// lead cannot apply a build helper's branch from the session.
    pub fn with_builtin_helpers(mut self, max_depth: u8, build: bool) -> Self {
        if !self.roles.is_empty() || self.depth >= max_depth {
            return self;
        }
        let helpers = HelperKind::ALL
            .into_iter()
            .filter(|kind| build || *kind != HelperKind::Build)
            .map(|kind| kind.role(&self.lead_slug))
            .collect::<Vec<_>>();
        self.roster.extend(helpers.iter().cloned());
        self.roles = helpers;
        self.helpers = true;
        self
    }

    /// The plan of a built-in helper worker process. It has no reports, no
    /// mailbox tools, and its instructions replace role instructions.
    pub fn helper(
        data_dir: PathBuf,
        project: &crate::projects::Project,
        registered: bool,
        kind: HelperKind,
        depth: u8,
    ) -> Self {
        let mut role = kind.role("");
        role.reports_to = None;
        Self {
            data_dir,
            project_id: project.id.clone(),
            roles: Vec::new(),
            roster: vec![role],
            lead_instructions: kind.instructions().to_owned(),
            lead_slug: kind.slug().to_owned(),
            depth,
            max_concurrent: 0,
            staffing_mode: project.settings.staffing_mode,
            root: project.path.clone(),
            helpers: false,
            registered,
        }
    }

    /// Whether this plan belongs to a built-in helper worker.
    pub fn is_helper(&self) -> bool {
        HelperKind::from_slug(&self.lead_slug).is_some()
    }
}

struct Report {
    role: String,
    kind: Option<HelperKind>,
    branch: Option<String>,
    worktree: PathBuf,
    /// Process id of the worker, used to ask it to stop cleanly.
    pid: Option<u32>,
    /// How long `wait_report` waits before it stops the worker.
    wait_limit: Duration,
    task: JoinHandle<Result<RunRecord>>,
}

/// A changed worker branch that still needs an explicit merge or review.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WorkerBranch {
    pub report: Option<String>,
    pub run_id: Option<String>,
    pub role: Option<String>,
    pub branch: String,
    pub worktree: PathBuf,
    /// Whether the worker process has stopped, regardless of its run status.
    pub finished: bool,
}

pub struct Pool {
    plan: Plan,
    options: Options,
    reports: BTreeMap<String, Report>,
    prefix: String,
    next: usize,
    assigned: BTreeSet<String>,
    mailbox_run_id: String,
    read_cursor: u64,
    scope_prefix: String,
    local_prefix: String,
    completed: BTreeMap<String, WorkerBranch>,
    activated: bool,
    activation_allowed: bool,
    explicit_delegation: bool,
    /// Built-in helper kinds this lead may start now (`build` needs a git
    /// HEAD and a lead whose edits can be delegated to a headless worker).
    helper_kinds: Vec<HelperKind>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    role: String,
    task: String,
    #[serde(default)]
    tier: Option<ModelTier>,
    #[serde(default)]
    effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Activation {
    reason: String,
    assignments: Vec<Assignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    role: String,
    task: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegation {
    reason: String,
    tasks: Vec<HelperTask>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperTask {
    kind: HelperKind,
    brief: String,
    #[serde(default)]
    scope: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    report: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendTeamMessage {
    to: String,
    text: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ReadTeamMessages {
    after: Option<u64>,
}

impl Pool {
    pub fn new(plan: Plan, options: Options, run_id: &str, prompt: &str) -> Self {
        let activated = options.delegation_mode == crate::agent::DelegationMode::Team;
        let explicit_delegation = explicitly_requests_delegation(prompt, &plan.roles);
        let activation_allowed = !forbids_delegation(prompt, explicit_delegation);
        let mailbox_run_id = options
            .team_run_id
            .clone()
            .unwrap_or_else(|| run_id.to_string());
        let run_hash = short_hash(run_id);
        let scope_prefix = worktrees::run_scope_prefix(&mailbox_run_id);
        let mut helper_kinds = Vec::new();
        if plan.helpers {
            helper_kinds.extend([HelperKind::Explore, HelperKind::Review]);
            let mut headless = options.clone();
            headless.interactive = false;
            headless.approval = None;
            let build_enabled = plan
                .roles
                .iter()
                .any(|role| role.slug == HelperKind::Build.slug());
            if build_enabled && headless.can_write() && has_git_head(&options.workspace) {
                helper_kinds.push(HelperKind::Build);
            }
        }
        Self {
            mailbox_run_id,
            plan,
            options,
            reports: BTreeMap::new(),
            prefix: format!("{scope_prefix}{run_hash}"),
            next: 0,
            assigned: BTreeSet::new(),
            read_cursor: 0,
            scope_prefix: scope_prefix.clone(),
            local_prefix: format!("{scope_prefix}{run_hash}-"),
            completed: BTreeMap::new(),
            activated,
            activation_allowed,
            explicit_delegation,
            helper_kinds,
        }
    }

    /// Reports only worker branches with actual unmerged commits, dirty
    /// files, or untracked files. The scope prefix includes nested workers.
    pub fn unmerged(&self) -> Result<Vec<WorkerBranch>> {
        if !self.activated
            || !self.can_spawn_writer()
            || self.plan.roles.iter().all(|role| role.read_only)
        {
            return Ok(Vec::new());
        }
        let prefix = if self.options.team_run_id.is_some() {
            &self.local_prefix
        } else {
            &self.scope_prefix
        };
        let changed = worktrees::changed_with_prefix(&self.plan.root, prefix)?;
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let records = crate::run_store::RunStore::open(&self.plan.data_dir)?.list()?;
        let mut out = Vec::with_capacity(changed.len());
        for worktree in changed {
            let branch = worktree
                .branch
                .clone()
                .context("managed worktree lost its branch")?;
            if let Some(completed) = self.completed.get(&branch) {
                out.push(completed.clone());
                continue;
            }
            if let Some((report_id, report)) = self
                .reports
                .iter()
                .find(|(_, report)| report.branch.as_deref() == Some(branch.as_str()))
            {
                out.push(WorkerBranch {
                    report: Some(report_id.clone()),
                    run_id: None,
                    role: Some(report.role.clone()),
                    branch,
                    worktree: report.worktree.clone(),
                    finished: report.task.is_finished(),
                });
                continue;
            }

            let run_hash = branch
                .rsplit('/')
                .next()
                .and_then(|slug| slug.strip_prefix(&self.scope_prefix))
                .and_then(|rest| rest.split('-').next());
            let run = run_hash.and_then(|hash| {
                records.iter().find(|record| {
                    record.team_run_id.as_deref() == Some(self.mailbox_run_id.as_str())
                        && short_hash(&record.id) == hash
                })
            });
            out.push(WorkerBranch {
                report: None,
                run_id: run.map(|record| record.id.clone()),
                role: run.and_then(|record| record.role.clone()),
                branch,
                worktree: worktree.path,
                finished: run
                    .is_some_and(|record| record.status != crate::run_store::RunStatus::Running),
            });
        }
        Ok(out)
    }

    /// Whether this lead runs its built-in helpers in swarm mode.
    fn swarming(&self) -> bool {
        self.options.swarm && self.plan.helpers
    }

    /// Helpers that may run at the same time.
    fn concurrency(&self) -> usize {
        if self.swarming() {
            self.plan.max_concurrent.max(SWARM_CONCURRENT)
        } else {
            self.plan.max_concurrent
        }
    }

    /// Helper starts this session allows in total.
    fn slot_limit(&self) -> usize {
        if self.swarming() {
            self.options
                .swarm_cap
                .unwrap_or(SWARM_SLOTS)
                .clamp(1, SWARM_SLOTS)
        } else {
            self.plan.max_concurrent.max(SESSION_SLOTS)
        }
    }

    fn can_spawn_writer(&self) -> bool {
        let mut options = self.options.clone();
        options.interactive = false;
        options.can_write()
    }

    pub fn schemas(&self) -> Vec<Value> {
        if self.options.delegation_mode == crate::agent::DelegationMode::Single
            || self.plan.is_helper()
        {
            return Vec::new();
        }
        if self.plan.helpers {
            return self.helper_schemas();
        }
        if self.options.delegation_mode == crate::agent::DelegationMode::SoloFirst
            && !self.activated
        {
            let mut schemas = Vec::new();
            let min = if self.explicit_delegation { 1 } else { 2 };
            let max = self.plan.max_concurrent.min(self.plan.roles.len());
            if self.activation_allowed && min <= max {
                let roles = self
                    .plan
                    .roles
                    .iter()
                    .map(|role| role.slug.as_str())
                    .collect::<Vec<_>>();
                schemas.push(json!({"type":"function","function":{"name":"activate_team",
                    "description":"Only for distinct, independently useful assignments or when the user explicitly asks for delegation. Explain the concrete benefit and assign bounded tasks to direct reports. Simple tasks and requests to test the team stay solo.",
                    "parameters":{"type":"object","properties":{"reason":{"type":"string"},"assignments":{"type":"array","items":{"type":"object","properties":{"role":{"type":"string","enum":roles},"task":{"type":"string","maxLength":16384}},"required":["role","task"],"additionalProperties":false},"minItems":min,"maxItems":max}},"required":["reason","assignments"],"additionalProperties":false}}}));
            }
            if self.options.team_run_id.is_some() {
                self.add_message_schemas(&mut schemas);
            }
            return schemas;
        }
        let roles = self
            .plan
            .roles
            .iter()
            .map(|role| &role.slug)
            .collect::<Vec<_>>();
        let mut schemas = Vec::new();
        if !roles.is_empty() && self.options.delegation_mode == crate::agent::DelegationMode::Team {
            schemas.extend([
                json!({"type":"function","function":{"name":"spawn_report",
                "description":"Start a bounded independent report when it saves work.",
                "parameters":{"type":"object","properties":{"role":{"type":"string","enum":roles},"task":{"type":"string"},"tier":{"type":"string","enum":["fast","everyday","deep","top"]},"effort":{"type":"string","enum":["low","medium","high","xhigh","max"]}},"required":["role","task"]}}}),
                json!({"type":"function","function":{"name":"wait_report",
                "description":"Wait for the result from spawn_report.",
                "parameters":{"type":"object","properties":{"report":{"type":"string"}},"required":["report"]}}}),
            ]);
        }
        if !roles.is_empty()
            && self.options.delegation_mode == crate::agent::DelegationMode::SoloFirst
            && self.activated
        {
            schemas.push(json!({"type":"function","function":{"name":"wait_report",
                "description":"Wait for the result from an assigned report.",
                "parameters":{"type":"object","properties":{"report":{"type":"string"}},"required":["report"],"additionalProperties":false}}}));
        }
        self.add_message_schemas(&mut schemas);
        schemas
    }

    /// Built-in helpers: one structured `delegate` call plus `wait_report`.
    /// The schemas stay fixed for the session so the tool prefix stays cacheable;
    /// concurrency and slot limits are enforced when `delegate` runs.
    fn helper_schemas(&self) -> Vec<Value> {
        // Do not offer a tool the session's permission policy would refuse.
        let denied = self.options.permissions.as_ref().is_some_and(|policy| {
            policy.evaluate_action("delegate", &json!({}), &self.options.workspace, &[])
                == crate::permissions::Decision::Deny
                && !policy.read_only_allows_helpers()
        });
        if !self.activation_allowed || self.helper_kinds.is_empty() || denied {
            return Vec::new();
        }
        let kinds = self
            .helper_kinds
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>();
        let max = self.concurrency().clamp(1, SESSION_SLOTS);
        let mut description = String::from(if self.swarming() {
            concat!(
                "Start built-in helpers, each in a fresh, disposable context. Swarm mode is on: split the ",
                "task into every independent piece and start a helper for each, as many as the open slots ",
                "allow, then start the next wave as reports return. A helper sees only ",
            )
        } else {
            concat!(
                "Start built-in helpers, each in a fresh, disposable context. Prefer doing the work yourself; ",
                "use this only for independent pieces that can run in parallel, a broad search whose raw output ",
                "would crowd your context, or an independent review of a non-trivial change. A helper sees only ",
            )
        });
        description.push_str(concat!(
            "its brief and reports only to you. Kinds: explore = read-only search and reading, returns findings ",
            "with path:line citations; review = read-only second look at a change, returns path:line findings ",
            "with severity or \"No issues found.\""
        ));
        if self.helper_kinds.contains(&HelperKind::Build) {
            description.push_str(
                "; build = makes an independent change in its own git worktree, runs the configured check and reports changed files",
            );
        }
        description.push_str(concat!(
            ". Several tasks of the same kind may run in parallel. Start each brief with a first line ",
            "naming that helper's specific goal, not a preamble shared with the other briefs. Waiting ",
            "for helpers does not use your own time limit. Collect every result with wait_report."
        ));
        vec![
            json!({"type":"function","function":{"name":"delegate",
                "description":description,
                "parameters":{"type":"object","properties":{
                    "reason":{"type":"string","maxLength":2000,"description":"Why delegating beats doing this yourself."},
                    "tasks":{"type":"array","minItems":1,"maxItems":max,"items":{"type":"object","properties":{
                        "kind":{"type":"string","enum":kinds},
                        "brief":{"type":"string","maxLength":16384,"description":"Complete, self-contained instructions. The first line is this helper's distinctive goal (the session's task list shows only that line), not a shared preamble; then relevant paths, constraints, and what to return. The helper sees nothing else."},
                        "scope":{"type":"array","maxItems":32,"items":{"type":"string","maxLength":1024},"description":"Existing workspace paths to focus on."}
                    },"required":["kind","brief"],"additionalProperties":false}}
                },"required":["reason","tasks"],"additionalProperties":false}}}),
            json!({"type":"function","function":{"name":"wait_report",
                "description":"Wait for a helper started with delegate and return its report. Verify its claims before relying on them.",
                "parameters":{"type":"object","properties":{"report":{"type":"string"}},"required":["report"],"additionalProperties":false}}}),
        ]
    }

    fn add_message_schemas(&self, schemas: &mut Vec<Value>) {
        let team = crate::team::Team {
            roles: self.plan.roster.clone(),
        };
        let recipients: Vec<&str> = self
            .plan
            .roster
            .iter()
            .filter(|role| {
                team.authorize_message(
                    &self.plan.lead_slug,
                    &role.slug,
                    self.options.allow_peer_messages,
                )
                .is_ok()
            })
            .map(|role| role.slug.as_str())
            .collect();
        if !recipients.is_empty() {
            schemas.push(json!({"type":"function","function":{"name":"send_team_message",
                "description":"Send a note to a related team role. Messaging an unrelated role requires peer messaging.",
                "parameters":{"type":"object","properties":{"to":{"type":"string","enum":recipients},"text":{"type":"string","maxLength":8000}},"required":["to","text"]}}}));
        }
        if self.options.team_run_id.is_some() || !recipients.is_empty() {
            schemas.push(read_team_messages_schema());
        }
    }

    pub fn pending(&self) -> Vec<&str> {
        self.reports.keys().map(String::as_str).collect()
    }

    pub fn unassigned(&self) -> Vec<&str> {
        if self.plan.helpers {
            // Helpers are on demand: strict delegation never requires each kind.
            return Vec::new();
        }
        self.plan
            .roles
            .iter()
            .filter(|role| !self.assigned.contains(&role.slug))
            .map(|role| role.slug.as_str())
            .collect()
    }

    pub async fn execute(&mut self, tool: &str, arguments: &str) -> Result<Value> {
        match tool {
            "activate_team" => self.activate(serde_json::from_str(arguments)?),
            "delegate" => self.delegate(serde_json::from_str(arguments)?),
            "spawn_report" => self.spawn(serde_json::from_str(arguments)?),
            "wait_report" => self.wait(serde_json::from_str(arguments)?).await,
            "send_team_message" => self.send_team_message(serde_json::from_str(arguments)?),
            "read_team_messages" => self.read_team_messages(serde_json::from_str(arguments)?),
            _ => anyhow::bail!("unsupported team tool"),
        }
    }

    fn activate(&mut self, activation: Activation) -> Result<Value> {
        ensure!(
            self.options.delegation_mode == crate::agent::DelegationMode::SoloFirst,
            "team activation is only available in solo-first mode"
        );
        ensure!(self.activation_allowed, "the request forbids delegation");
        ensure!(!self.activated, "the team is already active");
        ensure!(
            !activation.reason.trim().is_empty() && activation.reason.len() <= 2_000,
            "explain the concrete benefit of delegation"
        );
        let assignment_limit = self.plan.max_concurrent.min(self.plan.roles.len());
        ensure!(
            !activation.assignments.is_empty() && activation.assignments.len() <= assignment_limit,
            "assign between one and {assignment_limit} direct reports"
        );
        ensure!(
            self.explicit_delegation || activation.assignments.len() >= 2,
            "solo-first activation requires multiple independent assignments"
        );

        let mut roles = BTreeSet::new();
        let mut tasks = BTreeSet::new();
        for assignment in &activation.assignments {
            ensure!(
                self.plan
                    .roles
                    .iter()
                    .any(|role| role.slug == assignment.role),
                "{} is not a direct report",
                assignment.role
            );
            ensure!(
                roles.insert(assignment.role.clone()),
                "assign each direct report once"
            );
            let task = assignment.task.trim();
            ensure!(
                !task.is_empty() && task.len() <= 16 * 1024,
                "provide a bounded task for {}",
                assignment.role
            );
            ensure!(
                tasks.insert(task.to_lowercase()),
                "assign distinct tasks to each direct report"
            );
        }

        // The structured assignments are the entire authorization envelope:
        // start exactly these tasks and do not expose an open-ended spawn tool.
        self.activated = true;
        let mut started = Vec::with_capacity(activation.assignments.len());
        let mut failures = Vec::new();
        for assignment in activation.assignments {
            match self.spawn_inner(
                Spawn {
                    role: assignment.role,
                    task: assignment.task,
                    tier: None,
                    effort: None,
                },
                true,
            ) {
                Ok(report) => started.push(report),
                Err(error) => failures.push(format!("{error:#}")),
            }
        }
        if started.is_empty() {
            self.activated = false;
            bail!(
                "could not start any assigned report: {}",
                failures.join("; ")
            );
        }
        Ok(json!({
            "activated": true,
            "reason": activation.reason,
            "started": started,
            "failures": failures,
        }))
    }

    fn delegate(&mut self, delegation: Delegation) -> Result<Value> {
        ensure!(
            self.plan.helpers && !self.helper_kinds.is_empty(),
            "built-in helpers are not available in this session"
        );
        ensure!(
            matches!(
                self.options.delegation_mode,
                crate::agent::DelegationMode::SoloFirst | crate::agent::DelegationMode::Team
            ),
            "delegation is disabled for this session"
        );
        ensure!(self.activation_allowed, "the request forbids delegation");
        ensure!(
            !delegation.reason.trim().is_empty() && delegation.reason.len() <= 2_000,
            "explain why delegating beats doing this yourself"
        );
        let running = self.reports.len();
        let open = self.concurrency().saturating_sub(running);
        let slot_limit = self.slot_limit();
        let slots = slot_limit.saturating_sub(self.next);
        ensure!(!delegation.tasks.is_empty(), "give at least one task");
        ensure!(
            slots > 0,
            "this session has used all {slot_limit} helper slots; continue solo"
        );
        ensure!(
            open > 0,
            "{running} helpers are already running; collect one with wait_report first"
        );
        ensure!(
            delegation.tasks.len() <= open.min(slots),
            "at most {} more helpers may start now ({running} running, limit {}, {slots} session slots left)",
            open.min(slots),
            self.concurrency()
        );
        let mut briefs = BTreeSet::new();
        let mut prompts = Vec::with_capacity(delegation.tasks.len());
        for task in &delegation.tasks {
            ensure!(
                self.helper_kinds.contains(&task.kind),
                "{} helpers are not available here (available: {})",
                task.kind.as_str(),
                self.helper_kinds
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let brief = task.brief.trim();
            ensure!(
                !brief.is_empty() && brief.len() <= 16 * 1024,
                "give each {} helper a complete, bounded brief",
                task.kind.as_str()
            );
            ensure!(
                briefs.insert(brief.to_lowercase()),
                "give each helper a distinct brief"
            );
            ensure!(task.scope.len() <= 32, "list at most 32 scope paths");
            let scope = task
                .scope
                .iter()
                .map(|path| scope_path(&self.options.workspace, path))
                .collect::<Result<Vec<_>>>()?;
            let mut prompt = brief.to_owned();
            if !scope.is_empty() {
                prompt.push_str("\n\nScope (workspace paths to focus on): ");
                prompt.push_str(&scope.join(", "));
            }
            prompts.push((task.kind, brief.to_owned(), prompt));
        }

        let mut started = Vec::with_capacity(prompts.len());
        let mut failures = Vec::new();
        for (kind, brief, prompt) in prompts {
            match self.spawn_inner(
                Spawn {
                    role: kind.slug().to_owned(),
                    task: prompt,
                    tier: None,
                    effort: None,
                },
                true,
            ) {
                Ok(mut report) => {
                    report["kind"] = json!(kind);
                    report["brief"] = json!(compact(&brief, 160));
                    started.push(report);
                }
                Err(error) => failures.push(format!("{}: {error:#}", kind.as_str())),
            }
        }
        if started.is_empty() {
            bail!("could not start any helper: {}", failures.join("; "));
        }
        self.activated = true;
        Ok(json!({
            "started": started,
            "failures": failures,
            "next": "Collect each report with wait_report before finishing, then check its cited paths.",
        }))
    }

    fn mailbox(&self) -> Result<crate::team::Mailbox> {
        crate::team::Mailbox::open(
            &self.plan.data_dir,
            &self.plan.project_id,
            &self.mailbox_run_id,
        )
    }

    fn send_team_message(&self, args: SendTeamMessage) -> Result<Value> {
        ensure!(args.text.len() <= 8_000, "message exceeds 8000 bytes");
        let team = crate::team::Team {
            roles: self.plan.roster.clone(),
        };
        team.authorize_message(
            &self.plan.lead_slug,
            &args.to,
            self.options.allow_peer_messages,
        )?;
        let message = self
            .mailbox()?
            .send(&self.plan.lead_slug, &args.to, &args.text)?;
        Ok(
            json!({"sent":true,"sequence":message.sequence,"from":message.from,"to":message.to,"created_ms":message.created_ms}),
        )
    }

    pub fn next_unread(&self) -> Result<Option<u64>> {
        // A solo turn has no participating peer, and built-in helpers never
        // message. Keep their completion path free of mailbox I/O.
        if (self.assigned.is_empty() || self.plan.helpers) && self.options.team_run_id.is_none() {
            return Ok(None);
        }
        Ok(self
            .mailbox()?
            .inbox(&self.plan.lead_slug, self.read_cursor)?
            .messages
            .first()
            .map(|message| message.sequence))
    }

    fn read_team_messages(&mut self, args: ReadTeamMessages) -> Result<Value> {
        let after = args.after.unwrap_or(self.read_cursor);
        let inbox = self.mailbox()?.inbox(&self.plan.lead_slug, after)?;
        // A lookup starting beyond the unread page cannot acknowledge the skipped notes.
        if after <= self.read_cursor {
            self.read_cursor = self.read_cursor.max(inbox.cursor);
        }
        Ok(serde_json::to_value(inbox)?)
    }

    fn spawn(&mut self, args: Spawn) -> Result<Value> {
        ensure!(!self.plan.helpers, "start built-in helpers with delegate");
        self.spawn_inner(args, false)
    }

    fn spawn_inner(&mut self, args: Spawn, accepted_assignment: bool) -> Result<Value> {
        ensure!(
            (self.options.delegation_mode == crate::agent::DelegationMode::Team
                && !self.plan.helpers)
                || (accepted_assignment
                    && self.options.delegation_mode == crate::agent::DelegationMode::SoloFirst
                    && self.activated)
                || (accepted_assignment && self.plan.helpers),
            "solo-first assignments must be started by activate_team"
        );
        ensure!(
            self.reports.len() < self.concurrency(),
            "configured concurrent report limit reached"
        );
        ensure!(
            self.next < self.slot_limit(),
            "the session has used all report slots"
        );
        ensure!(
            !args.task.trim().is_empty() && args.task.len() <= 16 * 1024,
            "provide a bounded task"
        );
        let role = self
            .plan
            .roles
            .iter()
            .find(|role| role.slug == args.role)
            .context("role is not a direct report")?;
        // Configured roles take one assignment each. Built-in helpers are
        // keyed by report id, so several instances of a kind may run at once.
        let kind = HelperKind::from_slug(&role.slug).filter(|_| self.plan.helpers);
        ensure!(
            kind.is_some() || !self.assigned.contains(&role.slug),
            "{} has already been assigned",
            role.slug
        );
        let role_slug = role.slug.clone();
        let mut options = self.options.clone();
        // Child processes are headless; only their inherited noninteractive
        // permission mode and rules can authorize workspace writes.
        options.interactive = false;
        options.approval = None;
        let registry = connections::load(&self.plan.data_dir.join("connections.json"))?;
        let connection = if let Some(connection_id) = &role.connection {
            let connection = registry.get(Some(connection_id))?;
            ensure!(
                connection.enabled,
                "role connection {} is disabled",
                connection.id
            );
            Some(connection.clone())
        } else if let Some(connection_id) = &options.connection_id {
            let connection = registry.get(Some(connection_id))?;
            ensure!(
                connection.enabled,
                "selected connection {} is disabled",
                connection.id
            );
            Some(connection.clone())
        } else {
            None
        };
        if let Some(connection_id) = &role.connection {
            let connection = registry.get(Some(connection_id))?;
            options.base_url.clone_from(&connection.base_url);
            options.protocol = connection.protocol;
            options.key_env.clone_from(&connection.key_env);
            options.connection_id = Some(connection.id.clone());
            let role_model = role
                .model
                .as_deref()
                .or_else(|| role.tier.map(ModelTier::as_str));
            options.model = match role_model.and_then(ModelTier::from_model) {
                Some(tier) if !connection.tiers.contains_key(tier.as_str()) => {
                    connection.model.clone()
                }
                _ => connection.resolve(role_model),
            };
            options.effort.clone_from(&connection.effort);
        } else if let Some(model) = &role.model
            && model != "inherit"
            && ModelTier::from_model(model).is_none()
        {
            options.model.clone_from(model);
        }
        if let Some(effort) = &role.effort {
            options.effort.clone_from(effort);
        }
        let mapped_tiers = connection
            .as_ref()
            .map(|connection| {
                connection
                    .tiers
                    .keys()
                    .filter_map(|tier| ModelTier::from_model(tier))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let role_limits = crate::team::effective_staffing_limits(role, self.plan.staffing_mode);
        let model_auto = !self.options.explicit_model
            && role_limits.mode == StaffingMode::Auto
            && role
                .model
                .as_deref()
                .is_none_or(|model| model == "inherit" || ModelTier::from_model(model).is_some());
        let model_is_run_pinned = self.options.explicit_model
            && role.connection.is_none()
            && role.model.is_none()
            && role.tier.is_none()
            && args.tier.is_none();
        let requested_effort = args.effort.as_deref().or_else(|| {
            (self.options.explicit_effort && role.effort.is_none())
                .then_some(self.options.effort.as_str())
        });
        let decision = crate::team::choose_staffing(
            role,
            crate::team::StaffingRequest {
                project_mode: self.plan.staffing_mode,
                goal: self.options.staffing_goal,
                task: &args.task,
                requested_tier: args.tier,
                requested_effort,
                available_tiers: if model_is_run_pinned {
                    &[]
                } else {
                    &mapped_tiers
                },
                fallback_effort: &options.effort,
            },
        );
        if model_auto
            && role_limits.mode == StaffingMode::Auto
            && let (Some(tier), Some(connection)) = (decision.tier, connection.as_ref())
            && let Some(model) = connection.tiers.get(tier.as_str())
        {
            options.model.clone_from(model);
        }
        options.effort.clone_from(&decision.effort);
        let model_auto = model_auto && !model_is_run_pinned;
        let effort_auto = !self.options.explicit_effort
            && role_limits.mode == StaffingMode::Auto
            && role.effort.is_none();
        self.next += 1;
        let slug = format!("{}-{}", self.prefix, self.next);
        let writable = options.can_write() && !role.read_only;
        let parent_mode = self
            .options
            .permissions
            .as_ref()
            .map(|permissions| permissions.mode)
            .unwrap_or(crate::permissions::Mode::Ask);
        // A child never inherits YOLO's broader operator authority. A
        // read-only role or a non-writable assignment stays read-only even if
        // the project policy would otherwise allow edits.
        let child_mode = if !writable || role.read_only {
            crate::permissions::Mode::ReadOnly
        } else if parent_mode == crate::permissions::Mode::Yolo {
            crate::permissions::Mode::Auto
        } else {
            parent_mode
        };
        let branch = if writable {
            let base = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.options.workspace)
                .args(["rev-parse", "HEAD"])
                .output()?;
            ensure!(
                base.status.success(),
                "could not resolve worker checkout head"
            );
            let base = String::from_utf8(base.stdout)?;
            let tree = worktrees::create(&self.plan.root, &self.plan.data_dir, &slug, base.trim())?;
            options.workspace = tree.path;
            tree.branch
        } else {
            None
        };
        let prompt = args.task;
        // A built-in helper's limits fit its job and do not depend on the
        // lead's per-message budget; configured reports keep the lead's
        // settings within fixed caps.
        let (seconds, completion_budget) = match kind {
            Some(kind) => {
                let limits = kind.limits();
                (limits.seconds, limits.completion_budget)
            }
            None => (
                options.seconds.min(120),
                options.completion_budget.min(8192),
            ),
        };
        let mut command = Command::new(std::env::current_exe()?);
        command
            .current_dir(&options.workspace)
            .arg("--data-dir")
            .arg(&self.plan.data_dir);
        // An unregistered folder has no project record to select. The worker
        // derives the same virtual context from its lead's session record.
        if self.plan.registered {
            command.arg("--project").arg(&self.plan.project_id);
        }
        command
            .args(["--output-format", "json", "exec", "--worker-role"])
            .arg(&role.slug)
            .arg("--worker-depth")
            .arg((self.plan.depth + 1).to_string())
            .args(["--prompt-file", "-"])
            .arg("--base-url")
            .arg(&options.base_url)
            .arg("--model")
            .arg(&options.model)
            .arg("--effort")
            .arg(&options.effort)
            .arg("--seconds")
            .arg(seconds.to_string())
            .arg("--completion-budget")
            .arg(completion_budget.to_string())
            .arg("--worker-run-id")
            .arg(&self.mailbox_run_id)
            .arg("--protocol")
            .arg(
                clap::ValueEnum::to_possible_value(&options.protocol)
                    .context("unknown transport")?
                    .get_name(),
            )
            .arg("--goal")
            .arg(
                clap::ValueEnum::to_possible_value(&options.staffing_goal)
                    .context("unknown staffing goal")?
                    .get_name(),
            )
            .arg("--mode")
            .arg(
                clap::ValueEnum::to_possible_value(&child_mode)
                    .context("unknown permission mode")?
                    .get_name(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(connection_id) = &options.connection_id {
            command.arg("--worker-connection").arg(connection_id);
        }
        if model_auto {
            command.arg("--worker-auto-model");
        }
        if effort_auto {
            command.arg("--worker-auto-effort");
        }
        command
            .env_remove("RYDEX_API_KEY")
            .env_remove("HARNESS_API_KEY");
        if let Some(key) = options.key()? {
            command.env("RYDEX_API_KEY", key);
        }
        if self.options.strict_delegation && kind.is_none() {
            command.arg("--strict-delegation");
        }
        if let Some(policy) = &self.options.decision_policy {
            command.args(policy.worker_args());
        }
        if options.wait_for_reset {
            command.arg("--wait-for-reset");
        }
        // Built-in helpers report only to their lead.
        if options.allow_peer_messages && kind.is_none() {
            command.arg("--allow-peer-messages");
        }
        if writable {
            if options.allow_edits && !child_mode.native() {
                command.arg("--allow-edits");
            }
            if !self.options.check.is_empty() && self.options.check_is_explicit {
                command
                    .arg("--check")
                    .arg(serde_json::to_string(&self.options.check)?);
            }
        }
        let mut child = command.spawn().context("start isolated worker process")?;
        let pid = child.id();
        let receipt = match self
            .mailbox()?
            .record_staffing(crate::team::StaffingReceiptDraft {
                report: &slug,
                role: &role_slug,
                branch: branch
                    .as_deref()
                    .and_then(|branch| branch.rsplit('/').next()),
                tier: decision.tier,
                model: &options.model,
                effort: &options.effort,
                goal: self.options.staffing_goal,
                source: &decision.source,
                note: &decision.note,
            }) {
            Ok(receipt) => receipt,
            Err(error) => {
                let _ = child.start_kill();
                return Err(error);
            }
        };
        let mut stdin = child.stdin.take().context("worker stdin is missing")?;
        let task = tokio::spawn(async move {
            stdin.write_all(prompt.as_bytes()).await?;
            drop(stdin);
            let result = child.wait_with_output().await?;
            let record: RunRecord = serde_json::from_slice(&result.stdout)
                .context("worker did not produce an attempt record")?;
            Ok(record)
        });
        self.assigned.insert(role.slug.clone());
        self.reports.insert(
            slug.clone(),
            Report {
                role: role_slug.clone(),
                kind,
                branch: branch.clone(),
                worktree: options.workspace.clone(),
                pid,
                wait_limit: Duration::from_secs(seconds) + WAIT_GRACE,
                task,
            },
        );
        Ok(json!({
            "report":slug,
            "role":role_slug,
            "model":options.model,
            "tier":decision.tier,
            "effort":options.effort,
            "staffing":receipt,
            "branch":branch
        }))
    }

    async fn wait(&mut self, args: Wait) -> Result<Value> {
        let report = self
            .reports
            .get_mut(&args.report)
            .context("unknown outstanding report")?;
        // A worker enforces its own deadline. This backstop only covers a
        // worker that hangs past it; stopping it ends the wait.
        let limit = report.wait_limit;
        let result = match tokio::time::timeout(limit, &mut report.task).await {
            Ok(result) => result,
            Err(_) => {
                report.task.abort();
                Ok(Err(anyhow::anyhow!(
                    "the worker did not finish within {}s and was stopped",
                    limit.as_secs()
                )))
            }
        };
        let report = self
            .reports
            .remove(&args.report)
            .context("report disappeared")?;
        let record = match result {
            Ok(Ok(record)) => record,
            Ok(Err(error)) => {
                self.finish_branch(&args.report, &report, None);
                settle_reports(
                    &self.plan.data_dir,
                    &self.mailbox_run_id,
                    Duration::from_secs(2),
                )
                .await;
                return Err(error);
            }
            Err(error) => {
                self.finish_branch(&args.report, &report, None);
                settle_reports(
                    &self.plan.data_dir,
                    &self.mailbox_run_id,
                    Duration::from_secs(2),
                )
                .await;
                return Err(error.into());
            }
        };
        let kept_branch = self.finish_branch(&args.report, &report, Some(&record.id));
        let full = record.answer.as_deref().unwrap_or_default();
        let (answer, truncated) = helpers::cap_answer(full, helpers::ANSWER_LIMIT);
        let answer = if record.answer.is_some() {
            answer
        } else {
            // Never hand the lead a silent null: say why there is no report.
            format!(
                "No report: the worker ended with status {} before writing its findings{}. Do this part yourself or delegate a narrower brief.",
                crate::cli::label(record.status),
                record
                    .error
                    .as_deref()
                    .map(|error| format!(" ({})", compact(error, 300)))
                    .unwrap_or_default()
            )
        };
        let mut result = json!({
            "report":args.report, "run":record.id, "status":record.status,
            "answer":answer,
            "error":record.error,
            "model":record.model, "effort":record.effort,
        });
        if report.branch.is_some() {
            result["worktree"] = json!(report.worktree);
            result["branch"] = json!(report.branch);
        }
        let mut notes = Vec::new();
        if record.answer.is_some() && record.status != crate::run_store::RunStatus::Completed {
            notes.push(
                "partial report: the worker stopped at a limit before finishing - fill the gaps yourself"
                    .to_owned(),
            );
        }
        if report.branch.is_some() && !kept_branch {
            notes.push("the worker changed nothing; its worktree was removed".into());
        }
        if let Some(total) = truncated {
            result["answer_truncated"] = json!(true);
            notes.push(format!(
                "answer truncated to {} of {total} characters; the full answer is saved in run {}",
                helpers::ANSWER_LIMIT,
                record.id
            ));
        }
        if let Some(kind) = report.kind {
            result["kind"] = json!(kind);
            if kind.cites() && record.answer.is_some() {
                let citations = helpers::citations(full);
                result["citations"] = json!(citations);
                if citations == 0 {
                    notes.push("no file citations - verify before relying on this report".into());
                }
            }
        }
        if !notes.is_empty() {
            result["note"] = json!(notes.join("; "));
        }
        Ok(result)
    }

    /// Records a finished worker's branch for the merge gate, or removes its
    /// worktree when a built-in helper left it unchanged. Returns whether a
    /// branch remains.
    fn finish_branch(&mut self, report_id: &str, report: &Report, run_id: Option<&str>) -> bool {
        let Some(branch) = report.branch.clone() else {
            return false;
        };
        if report.kind.is_some()
            && let Some(selector) = branch.rsplit('/').next()
            && worktrees::remove_if_unchanged(&self.plan.root, selector).unwrap_or(false)
        {
            return false;
        }
        self.completed.insert(
            branch.clone(),
            WorkerBranch {
                report: Some(report_id.to_owned()),
                run_id: run_id.map(str::to_owned),
                role: Some(report.role.clone()),
                branch,
                worktree: report.worktree.clone(),
                finished: true,
            },
        );
        true
    }
}

/// Persists a terminal status for workers of `parent` that died without
/// recording one (for example after their lead was stopped). A worker that is
/// still running gets up to `grace` to finish recording its own status.
pub async fn settle_reports(data_dir: &std::path::Path, parent: &str, grace: Duration) {
    let Ok(store) = crate::run_store::RunStore::open(data_dir) else {
        return;
    };
    let until = tokio::time::Instant::now() + grace;
    loop {
        let Ok(reports) = store.reports_for(parent) else {
            return;
        };
        let alive = reports
            .iter()
            .any(|record| record.status == crate::run_store::RunStatus::Running);
        if alive && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        for mut record in reports {
            // The store reports a dead owner's `running` record as interrupted
            // without rewriting it; make that terminal state durable.
            if record.status == crate::run_store::RunStatus::Interrupted && record.outcome.is_none()
            {
                record.outcome = Some(crate::run_store::Outcome::Interrupted);
                record.error.get_or_insert_with(|| {
                    "the worker stopped before recording a result (its lead session ended or stopped it)"
                        .into()
                });
                record.updated_ms = crate::run_store::now_ms();
                let _ = store.save(&record);
            }
        }
        return;
    }
}

fn has_git_head(workspace: &std::path::Path) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Normalizes a helper scope path to an existing path inside the workspace.
fn scope_path(workspace: &std::path::Path, raw: &str) -> Result<String> {
    use std::path::{Component, Path};
    let raw = raw.trim();
    ensure!(
        !raw.is_empty() && raw.len() <= 1024 && !raw.chars().any(char::is_control),
        "give scope paths as workspace paths"
    );
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let path = Path::new(raw);
    let relative = if path.is_absolute() {
        path.strip_prefix(&workspace)
            .with_context(|| format!("scope path {raw} is outside the workspace"))?
            .to_path_buf()
    } else {
        path.to_path_buf()
    };
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "scope path {raw} must stay inside the workspace"
    );
    let resolved = workspace.join(&relative);
    ensure!(
        resolved.exists(),
        "scope path {raw} does not exist in the workspace"
    );
    let shown = relative.to_string_lossy().into_owned();
    Ok(if shown.is_empty() { ".".into() } else { shown })
}

fn compact(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = line.chars();
    let kept = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

fn short_hash(value: &str) -> String {
    format!("{:x}", sha2::Sha256::digest(value.as_bytes()))[..16].to_string()
}

fn read_team_messages_schema() -> Value {
    json!({"type":"function","function":{"name":"read_team_messages",
        "description":"Read durable messages addressed to your role in this session. Messages are not injected automatically.",
        "parameters":{"type":"object","properties":{"after":{"type":"integer","minimum":0}}}}})
}

fn forbids_delegation(prompt: &str, explicit_delegation: bool) -> bool {
    let prompt = prompt.to_lowercase().replace('’', "'");
    [
        "no agents",
        "no subagents",
        "without a team",
        "without helpers",
        "without subagents",
        "don't use a team",
        "don't use the team",
        "do not use a team",
        "do not use the team",
        "work alone",
        "without agents",
        "don't use agents",
        "do not use agents",
        "don't use an agent",
        "do not use an agent",
        "don't use subagents",
        "do not use subagents",
        "dont use agents",
        "no workers",
        "without workers",
        "don't delegate",
        "do not delegate",
        "dont delegate",
        "stay solo",
        "solo only",
    ]
    .iter()
    .any(|phrase| prompt.contains(phrase))
        || (prompt.contains("test")
            && (prompt.contains("agent team")
                || prompt.contains("team behavior")
                || prompt.contains("team behaviour"))
            && !explicit_delegation)
}

fn explicitly_requests_delegation(prompt: &str, roles: &[Role]) -> bool {
    let prompt = prompt.to_lowercase().replace('’', "'");
    [
        "delegate ",
        "delegating ",
        "use agents",
        "use an agent",
        "use a team",
        "use a subagent",
        "use subagents",
        "use the agent team",
        "have agents",
        "use workers",
        "use the team",
        "ask the reviewer",
        "ask reviewer",
        "have the reviewer",
        "assign the reviewer",
        "ask an agent",
        "ask a worker",
        "have an agent",
        "have a worker",
        "parallelize ",
        "parallelise ",
        "split this among",
        "split the work among",
    ]
    .iter()
    .any(|phrase| prompt.contains(phrase))
        || roles.iter().any(|role| {
            let name = role.name.to_lowercase();
            let slug = role.slug.replace(['-', '_'], " ").to_lowercase();
            [
                format!("ask {name}"),
                format!("ask the {name}"),
                format!("ask {slug}"),
                format!("ask the {slug}"),
                format!("have {name}"),
                format!("have the {name}"),
                format!("have {slug}"),
                format!("have the {slug}"),
                format!("assign {name}"),
                format!("assign the {name}"),
                format!("assign {slug}"),
                format!("assign the {slug}"),
                format!("delegate to {name}"),
                format!("delegate to {slug}"),
                format!("use {name}"),
                format!("use the {name}"),
                format!("use {slug}"),
                format!("use the {slug}"),
            ]
            .iter()
            .any(|phrase| prompt.contains(phrase))
        })
}

impl Drop for Pool {
    /// A lead that ends or is stopped with workers still running asks them to
    /// stop (they record a `stopped` status), kills any that linger, persists
    /// a terminal status for the rest, and removes unchanged helper worktrees.
    fn drop(&mut self) {
        let reports = std::mem::take(&mut self.reports);
        if reports.is_empty() {
            return;
        }
        for report in reports.values() {
            if !report.task.is_finished()
                && let Some(pid) = report
                    .pid
                    .and_then(|pid| i32::try_from(pid).ok())
                    .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Without a runtime the handles' kill-on-drop is the only cleanup.
            for report in reports.values() {
                report.task.abort();
            }
            return;
        };
        let data_dir = self.plan.data_dir.clone();
        let parent = self.mailbox_run_id.clone();
        let root = self.plan.root.clone();
        runtime.spawn(async move {
            let deadline = tokio::time::Instant::now() + STOP_GRACE;
            let mut branches = Vec::new();
            for (_, report) in reports {
                let mut task = report.task;
                if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                    // Dropping the worker's handle kills the process.
                    task.abort();
                    let _ = task.await;
                }
                if report.kind.is_some()
                    && let Some(branch) = report.branch
                {
                    branches.push(branch);
                }
            }
            settle_reports(&data_dir, &parent, Duration::from_secs(1)).await;
            for branch in branches {
                if let Some(selector) = branch.rsplit('/').next() {
                    let _ = worktrees::remove_if_unchanged(&root, selector);
                }
            }
        });
    }
}

#[cfg(test)]
mod inbox_checks {
    use super::*;

    #[test]
    fn finishing_a_team_task_requires_delivery_of_the_entire_unread_page() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(repo.path(), None).unwrap();
        let mut lead = Role::new("lead", "Lead");
        lead.reports_to = None;
        let chart = Team { roles: vec![lead] };
        let plan = Plan::from_team(app.data_dir.clone(), &project, &chart, None, 0).unwrap();
        let mut pool = Pool::new(
            plan,
            app.options(project.path.clone()),
            "root-session",
            "Review the change",
        );
        let inbox = pool.mailbox().unwrap();
        inbox.send("review", "lead", "The check failed.").unwrap();
        assert_eq!(pool.next_unread().unwrap(), None);
        pool.assigned.insert("review".into());
        let unread = pool.next_unread().unwrap().unwrap();
        pool.read_team_messages(ReadTeamMessages {
            after: Some(unread),
        })
        .unwrap();
        assert_eq!(pool.next_unread().unwrap(), Some(unread));
        let delivered = pool
            .read_team_messages(ReadTeamMessages::default())
            .unwrap();
        assert_eq!(delivered["messages"][0]["text"], "The check failed.");
        assert_eq!(pool.next_unread().unwrap(), None);
    }
}

#[cfg(test)]
mod solo_first_tests {
    use super::*;

    fn pool(
        prompt: &str,
        mode: crate::agent::DelegationMode,
    ) -> (tempfile::TempDir, tempfile::TempDir, Pool) {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(repo.path(), None).unwrap();
        let mut lead = Role::new("assistant", "Assistant");
        lead.reports_to = None;
        let mut reviewer = Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("assistant".into());
        let mut writer = Role::new("writer", "Writer");
        writer.reports_to = Some("assistant".into());
        let plan = Plan::from_team(
            data.path().into(),
            &project,
            &Team {
                roles: vec![lead, reviewer, writer],
            },
            None,
            0,
        )
        .unwrap();
        let mut options = app.options(project.path);
        options.delegation_mode = mode;
        let pool = Pool::new(plan, options, "solo-first-root", prompt);
        (data, repo, pool)
    }

    #[test]
    fn solo_first_exposes_only_the_structured_activation_gate() {
        let (_data, _repo, pool) = pool(
            "Review the new API and test coverage as independent findings.",
            crate::agent::DelegationMode::SoloFirst,
        );
        let names = pool
            .schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, ["activate_team"]);
    }

    #[test]
    fn simple_team_tests_and_no_agent_requests_do_not_offer_activation() {
        for prompt in ["test the agent team", "no agents, please"] {
            let (_data, _repo, pool) = pool(prompt, crate::agent::DelegationMode::SoloFirst);
            assert!(
                pool.schemas().is_empty(),
                "unexpected delegation tool for {prompt:?}"
            );
        }
    }

    #[test]
    fn forced_team_keeps_the_legacy_direct_spawn_tools_and_single_hides_them() {
        let (_data, _repo, forced) =
            pool("Summarize the change.", crate::agent::DelegationMode::Team);
        let names = forced
            .schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert!(names.contains(&"spawn_report".into()));

        let (_data, _repo, single) = pool(
            "Summarize the change.",
            crate::agent::DelegationMode::Single,
        );
        assert!(single.schemas().is_empty());
    }

    #[test]
    fn report_with_no_direct_reports_keeps_its_mailbox_reader() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(repo.path(), None).unwrap();
        let mut lead = Role::new("assistant", "Assistant");
        lead.reports_to = None;
        let mut reviewer = Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("assistant".into());
        let plan = Plan::from_team(
            data.path().into(),
            &project,
            &Team {
                roles: vec![lead, reviewer],
            },
            Some("reviewer"),
            1,
        )
        .unwrap();
        assert!(plan.roles.is_empty());
        let mut options = app.options(project.path);
        options.team_run_id = Some("active-root".into());
        let pool = Pool::new(plan, options, "review-worker", "review the assigned file");
        let names = pool
            .schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, ["send_team_message", "read_team_messages"]);
    }

    #[tokio::test]
    async fn solo_first_rejects_open_spawn_and_single_assignment_activation() {
        let (_data, _repo, mut pool) = pool(
            "Update the parser.",
            crate::agent::DelegationMode::SoloFirst,
        );
        assert!(
            pool.execute(
                "spawn_report",
                r#"{"role":"writer","task":"write a helper"}"#
            )
            .await
            .is_err()
        );
        let activation = Activation {
            reason: "The lead should keep control of this simple change.".into(),
            assignments: vec![Assignment {
                role: "writer".into(),
                task: "Update one parser branch.".into(),
            }],
        };
        assert!(pool.activate(activation).is_err());
        assert!(pool.assigned.is_empty());
        assert!(pool.pending().is_empty());
    }
}

#[cfg(test)]
mod builtin_helper_tests {
    use super::*;
    use crate::agent::DelegationMode;

    fn names(pool: &Pool) -> Vec<String> {
        pool.schemas()
            .into_iter()
            .map(|schema| schema["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn kinds(pool: &Pool) -> Vec<String> {
        let schemas = pool.schemas();
        let delegate = schemas
            .iter()
            .find(|schema| schema["function"]["name"] == "delegate")
            .expect("delegate tool");
        delegate["function"]["parameters"]["properties"]["tasks"]["items"]["properties"]["kind"]
            ["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kind| kind.as_str().unwrap().to_owned())
            .collect()
    }

    fn git(root: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn lead(
        app: &crate::app::App,
        workspace: &std::path::Path,
        project: Option<&crate::projects::Project>,
        mode: DelegationMode,
    ) -> Options {
        let mut options = app.options(workspace.to_path_buf());
        options.delegation_mode = mode;
        app.use_role(&mut options, project, None, 0).unwrap();
        options
    }

    #[test]
    fn unregistered_folder_offers_built_in_helpers_without_writing_a_project() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let plan = options.team.clone().expect("virtual plan");
        assert!(plan.helpers && !plan.registered);
        assert_eq!(
            plan.project_id,
            crate::projects::unregistered(folder.path()).unwrap().id
        );
        assert!(app.projects.list().unwrap().is_empty());
        assert_eq!(options.role_slug.as_deref(), Some("assistant"));
        assert!(!options.active_role_is_read_only());

        let pool = Pool::new(plan, options, "root-session", "Find every caller of parse.");
        assert_eq!(names(&pool), ["delegate", "wait_report"]);
        // Not a git checkout: no worktree, so no build helper.
        assert_eq!(kinds(&pool), ["explore", "review"]);
    }

    #[test]
    fn registered_project_without_a_team_offers_the_same_helpers() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(repo.path(), None).unwrap();
        let options = lead(&app, repo.path(), Some(&project), DelegationMode::SoloFirst);
        let plan = options.team.clone().unwrap();
        assert!(plan.helpers && plan.registered);
        let pool = Pool::new(plan, options, "root-session", "Investigate the parser.");
        assert_eq!(names(&pool), ["delegate", "wait_report"]);
    }

    #[test]
    fn build_helper_is_off_by_default_and_needs_a_git_head_and_delegable_edits() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let mut app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        git(repo.path(), &["init", "--quiet"]);
        git(repo.path(), &["config", "user.name", "Fixture"]);
        git(
            repo.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        git(repo.path(), &["add", "a.txt"]);
        git(repo.path(), &["commit", "-qm", "base"]);

        // Without the setting, even a writable lead in a checkout gets no build helper.
        let mut options = lead(&app, repo.path(), None, DelegationMode::SoloFirst);
        options.allow_edits = true;
        let plan = options.team.clone().unwrap();
        assert!(
            plan.roles
                .iter()
                .all(|role| role.slug != HelperKind::Build.slug())
        );
        let gated = Pool::new(plan, options, "root", "task");
        assert_eq!(kinds(&gated), ["explore", "review"]);
        let schemas = gated.schemas();
        assert!(
            !schemas[0]["function"]["description"]
                .as_str()
                .unwrap()
                .contains("build =")
        );

        app.settings.builtin_build_helpers = true;
        let repo = tempfile::tempdir().unwrap();
        let mut options = lead(&app, repo.path(), None, DelegationMode::SoloFirst);
        options.allow_edits = true;
        let plan = options.team.clone().unwrap();
        let without_head = Pool::new(plan.clone(), options.clone(), "root", "task");
        assert_eq!(kinds(&without_head), ["explore", "review"]);

        git(repo.path(), &["init", "--quiet"]);
        git(repo.path(), &["config", "user.name", "Fixture"]);
        git(
            repo.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        git(repo.path(), &["add", "a.txt"]);
        git(repo.path(), &["commit", "-qm", "base"]);
        let with_head = Pool::new(plan.clone(), options.clone(), "root", "task");
        assert_eq!(kinds(&with_head), ["explore", "review", "build"]);

        // A lead whose edits cannot be delegated to a headless worker gets no build helper.
        options.allow_edits = false;
        let read_only = Pool::new(plan, options, "root", "task");
        assert_eq!(kinds(&read_only), ["explore", "review"]);
    }

    #[test]
    fn read_only_sessions_may_start_read_only_helpers_unless_a_rule_denies_it() {
        use crate::permissions::{Effect, Mode, Rule};
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let mut options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        app.set_permission_mode(&mut options, Mode::ReadOnly);
        let offered = |options: &Options| {
            let pool = Pool::new(
                options.team.clone().unwrap(),
                options.clone(),
                "root",
                "Map the parser.",
            );
            let schemas = pool.schemas();
            schemas.first().map(|schema| {
                schema["function"]["parameters"]["properties"]["tasks"]["items"]["properties"]
                    ["kind"]["enum"]
                    .clone()
            })
        };
        // Only the helpers that are themselves read-only.
        assert_eq!(offered(&options), Some(json!(["explore", "review"])));

        // The user's own deny rule still wins.
        let policy = options.permissions.as_mut().unwrap();
        assert!(policy.read_only_allows_helpers());
        policy.rules.push(Rule::new(Effect::Deny, "delegate", None));
        assert!(!policy.read_only_allows_helpers());
        assert_eq!(offered(&options), None);

        // No other mode gets the exception.
        let mut asking = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        app.set_permission_mode(&mut asking, Mode::Ask);
        assert!(
            !asking
                .permissions
                .as_ref()
                .unwrap()
                .read_only_allows_helpers()
        );
    }

    #[test]
    fn configured_reports_keep_configured_roles_and_single_offers_nothing() {
        let data = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(repo.path(), None).unwrap();
        let mut lead_role = Role::new("assistant", "Assistant");
        lead_role.reports_to = None;
        let mut reviewer = Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("assistant".into());
        let mut writer = Role::new("writer", "Writer");
        writer.reports_to = Some("assistant".into());
        crate::team::save(
            &app.data_dir,
            &project.id,
            &Team {
                roles: vec![lead_role, reviewer, writer],
            },
        )
        .unwrap();
        let options = lead(&app, repo.path(), Some(&project), DelegationMode::SoloFirst);
        let plan = options.team.clone().unwrap();
        assert!(!plan.helpers);
        assert!(
            plan.roles
                .iter()
                .all(|role| !helpers::is_reserved(&role.slug))
        );
        let pool = Pool::new(
            plan,
            options,
            "root",
            "Review the API and the tests as independent findings.",
        );
        assert_eq!(names(&pool), ["activate_team"]);

        let folder = tempfile::tempdir().unwrap();
        let single = lead(&app, folder.path(), None, DelegationMode::Single);
        let pool = Pool::new(single.team.clone().unwrap(), single, "root", "task");
        assert!(pool.schemas().is_empty());
    }

    #[test]
    fn a_read_only_lead_is_not_offered_a_refused_delegate_tool() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let mut options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        // Read Only alone still offers the read-only helpers; a deny rule
        // for delegation is what makes the tool one the session would refuse.
        options.permissions = Some(crate::permissions::Permissions {
            mode: crate::permissions::Mode::ReadOnly,
            rules: vec![crate::permissions::Rule::new(
                crate::permissions::Effect::Deny,
                "delegate",
                None,
            )],
            ..Default::default()
        });
        let pool = Pool::new(
            options.team.clone().unwrap(),
            options,
            "root",
            "Map the code.",
        );
        assert!(pool.schemas().is_empty());
    }

    #[test]
    fn a_no_agents_request_offers_no_helpers() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let pool = Pool::new(
            options.team.clone().unwrap(),
            options,
            "root",
            "Fix the typo, no agents please.",
        );
        assert!(pool.schemas().is_empty());
    }

    #[test]
    fn helper_worker_resolves_without_a_project_and_cannot_delegate() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let root = crate::run_store::RunRecord::pending(
            &folder.path().canonicalize().unwrap(),
            "lead task",
            "fixture",
            "http://127.0.0.1:9/v1",
            "medium",
        );
        let (root, _owner) = app.runs.start(root).unwrap();

        let mut options = app.options(folder.path().to_path_buf());
        options.team_run_id = Some(root.id.clone());
        options.allow_peer_messages = true;
        app.use_role(&mut options, None, Some("builtin-explore"), 1)
            .unwrap();
        let plan = options.team.clone().unwrap();
        assert!(plan.is_helper() && !plan.helpers && !plan.registered);
        assert!(plan.roles.is_empty(), "helpers cannot nest");
        assert_eq!(plan.root, folder.path().canonicalize().unwrap());
        assert_eq!(options.role_slug.as_deref(), Some("builtin-explore"));
        assert!(options.instructions.contains("Helper role: explore"));
        assert!(options.active_role_is_read_only());
        assert!(!options.allow_peer_messages, "helpers never message peers");
        let pool = Pool::new(plan, options, "helper-run", "Find the parser.");
        assert!(pool.schemas().is_empty());

        // A configured worker (not top-level) never receives built-in helpers either.
        let mut worker = app.options(folder.path().to_path_buf());
        worker.team_run_id = Some(root.id.clone());
        app.use_role(&mut worker, None, None, 1).unwrap();
        assert!(!worker.team.unwrap().helpers);

        // A helper must run in its lead's workspace or a managed worktree.
        let elsewhere = tempfile::tempdir().unwrap();
        let mut stray = app.options(elsewhere.path().to_path_buf());
        stray.team_run_id = Some(root.id);
        assert!(
            app.use_role(&mut stray, None, Some("builtin-review"), 1)
                .is_err()
        );
    }

    #[tokio::test]
    async fn parallel_explore_helpers_share_a_kind_and_respect_limits() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("src")).unwrap();
        std::fs::create_dir(folder.path().join("tests")).unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let mut pool = Pool::new(
            options.team.clone().unwrap(),
            options,
            "root-session",
            "Map the parser and its tests.",
        );

        for rejected in [
            r#"{"reason":"parallel","tasks":[{"kind":"build","brief":"change it"}]}"#,
            r#"{"reason":"parallel","tasks":[{"kind":"explore","brief":"look","scope":["missing"]}]}"#,
            r#"{"reason":"parallel","tasks":[{"kind":"explore","brief":"look","scope":["../outside"]}]}"#,
            r#"{"reason":" ","tasks":[{"kind":"explore","brief":"look"}]}"#,
            r#"{"reason":"parallel","tasks":[{"kind":"explore","brief":"same"},{"kind":"explore","brief":"Same"}]}"#,
            r#"{"reason":"parallel","tasks":[]}"#,
        ] {
            assert!(
                pool.execute("delegate", rejected).await.is_err(),
                "accepted {rejected}"
            );
        }
        assert!(pool.pending().is_empty());

        let started = pool
            .execute(
                "delegate",
                r#"{"reason":"Two independent areas","tasks":[
                    {"kind":"explore","brief":"Map the parser entry points.","scope":["src"]},
                    {"kind":"explore","brief":"List the parser tests.","scope":["tests"]}]}"#,
            )
            .await
            .unwrap();
        let started = started["started"].as_array().unwrap();
        assert_eq!(started.len(), 2);
        assert!(started.iter().all(|report| report["kind"] == "explore"));
        assert!(
            started
                .iter()
                .all(|report| report["role"] == "builtin-explore")
        );
        assert_ne!(started[0]["report"], started[1]["report"]);
        assert_eq!(pool.pending().len(), 2);
        assert!(pool.unassigned().is_empty());
        assert_eq!(pool.next_unread().unwrap(), None);

        // max_concurrent defaults to 3: one more may start, two may not.
        let over = pool
            .execute(
                "delegate",
                r#"{"reason":"more","tasks":[
                    {"kind":"explore","brief":"Area three."},
                    {"kind":"review","brief":"Review area four."}]}"#,
            )
            .await;
        assert!(over.unwrap_err().to_string().contains("at most 1 more"));
    }

    #[test]
    fn swarm_mode_raises_helper_limits_for_the_lead_only() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let limits = |swarm: bool| {
            let mut options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
            options.swarm = swarm;
            let pool = Pool::new(
                options.team.clone().unwrap(),
                options,
                "root-session",
                "Rework the parser.",
            );
            let schemas = pool.schemas();
            let delegate = &schemas[0]["function"];
            (
                pool.concurrency(),
                pool.slot_limit(),
                delegate["parameters"]["properties"]["tasks"]["maxItems"].clone(),
                delegate["description"].as_str().unwrap().to_owned(),
            )
        };
        let (concurrent, slots, max, description) = limits(false);
        assert_eq!((concurrent, slots, max), (3, SESSION_SLOTS, json!(3)));
        assert!(description.contains("Prefer doing the work yourself"));
        let (concurrent, slots, max, description) = limits(true);
        assert_eq!(
            (concurrent, slots, max),
            (SWARM_CONCURRENT, SWARM_SLOTS, json!(SWARM_CONCURRENT))
        );
        assert!(description.contains("Swarm mode is on"));

        // The user's cap bounds how many helpers one message may start.
        let mut options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        options.swarm = true;
        options.swarm_cap = Some(5);
        let pool = Pool::new(
            options.team.clone().unwrap(),
            options,
            "root-session",
            "Rework the parser.",
        );
        assert_eq!(pool.slot_limit(), 5);
    }

    fn finished_report(pool: &mut Pool, id: &str, kind: Option<HelperKind>, answer: String) {
        let mut record = crate::run_store::RunRecord::pending(
            std::path::Path::new("/tmp"),
            "brief",
            "fixture",
            "http://127.0.0.1:9/v1",
            "low",
        );
        record.id = format!("run-{id}");
        record.status = crate::run_store::RunStatus::Completed;
        record.answer = Some(answer);
        pool.reports.insert(
            id.to_owned(),
            Report {
                role: kind.map_or("writer", HelperKind::slug).to_owned(),
                kind,
                branch: None,
                worktree: PathBuf::from("/tmp"),
                pid: None,
                wait_limit: Duration::from_secs(5),
                task: tokio::spawn(async move { Ok(record) }),
            },
        );
    }

    #[tokio::test]
    async fn wait_report_caps_answers_and_flags_uncited_findings() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let mut pool = Pool::new(options.team.clone().unwrap(), options, "root", "task");

        finished_report(
            &mut pool,
            "long",
            Some(HelperKind::Explore),
            format!("src/lib.rs:3 parses input\n{}", "x".repeat(20_000)),
        );
        let long = pool
            .execute("wait_report", r#"{"report":"long"}"#)
            .await
            .unwrap();
        assert_eq!(
            long["answer"].as_str().unwrap().chars().count(),
            helpers::ANSWER_LIMIT
        );
        assert_eq!(long["answer_truncated"], true);
        assert_eq!(long["citations"], 1);
        assert!(long["note"].as_str().unwrap().contains("run-long"));
        assert_eq!(long["kind"], "explore");

        finished_report(
            &mut pool,
            "vague",
            Some(HelperKind::Review),
            "Looks fine to me.".into(),
        );
        let vague = pool
            .execute("wait_report", r#"{"report":"vague"}"#)
            .await
            .unwrap();
        assert_eq!(vague["citations"], 0);
        assert!(
            vague["note"]
                .as_str()
                .unwrap()
                .contains("no file citations")
        );
        assert!(vague.get("answer_truncated").is_none());

        finished_report(
            &mut pool,
            "built",
            Some(HelperKind::Build),
            "Changed a.rs".into(),
        );
        let built = pool
            .execute("wait_report", r#"{"report":"built"}"#)
            .await
            .unwrap();
        assert!(built.get("citations").is_none() && built.get("note").is_none());
        assert!(
            built.get("worktree").is_none(),
            "no worktree without a branch"
        );
        assert!(pool.pending().is_empty());
    }

    #[tokio::test]
    async fn wait_report_never_returns_a_silent_null_and_flags_partial_reports() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let mut pool = Pool::new(options.team.clone().unwrap(), options, "root", "task");

        let mut failed = crate::run_store::RunRecord::pending(
            std::path::Path::new("/tmp"),
            "brief",
            "fixture",
            "http://127.0.0.1:9/v1",
            "low",
        );
        failed.id = "run-failed".into();
        failed.status = crate::run_store::RunStatus::Failed;
        failed.error = Some("model turn ended with \"length\"".into());
        pool.reports.insert(
            "failed".into(),
            Report {
                role: HelperKind::Explore.slug().into(),
                kind: Some(HelperKind::Explore),
                branch: None,
                worktree: PathBuf::from("/tmp"),
                pid: None,
                wait_limit: Duration::from_secs(5),
                task: tokio::spawn(async move { Ok(failed) }),
            },
        );
        let failed = pool
            .execute("wait_report", r#"{"report":"failed"}"#)
            .await
            .unwrap();
        let answer = failed["answer"].as_str().expect("a written answer");
        assert!(answer.starts_with("No report: the worker ended with status failed"));
        assert!(answer.contains("length"));
        assert!(failed.get("citations").is_none());

        let mut record = crate::run_store::RunRecord::pending(
            std::path::Path::new("/tmp"),
            "brief",
            "fixture",
            "http://127.0.0.1:9/v1",
            "low",
        );
        record.id = "run-partial".into();
        record.status = crate::run_store::RunStatus::Paused;
        record.answer =
            Some("Partial report (stopped at the turn limit):\nsrc/a.rs:1 parses".into());
        pool.reports.insert(
            "partial".into(),
            Report {
                role: HelperKind::Explore.slug().into(),
                kind: Some(HelperKind::Explore),
                branch: None,
                worktree: PathBuf::from("/tmp"),
                pid: None,
                wait_limit: Duration::from_secs(5),
                task: tokio::spawn(async move { Ok(record) }),
            },
        );
        let partial = pool
            .execute("wait_report", r#"{"report":"partial"}"#)
            .await
            .unwrap();
        assert_eq!(partial["citations"], 1);
        assert!(partial["note"].as_str().unwrap().contains("partial report"));
    }

    #[tokio::test]
    async fn a_hung_worker_is_stopped_when_its_wait_limit_passes() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let options = lead(&app, folder.path(), None, DelegationMode::SoloFirst);
        let mut pool = Pool::new(options.team.clone().unwrap(), options, "root", "task");
        pool.reports.insert(
            "hung".into(),
            Report {
                role: HelperKind::Review.slug().into(),
                kind: Some(HelperKind::Review),
                branch: None,
                worktree: PathBuf::from("/tmp"),
                pid: None,
                wait_limit: Duration::from_millis(50),
                task: tokio::spawn(async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    anyhow::bail!("unreachable")
                }),
            },
        );
        let error = pool
            .execute("wait_report", r#"{"report":"hung"}"#)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("was stopped"), "{error}");
        assert!(pool.pending().is_empty());
    }

    #[tokio::test]
    async fn settling_reports_makes_a_dead_workers_record_terminal() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let app = crate::app::App::open(Some(data.path().join("state"))).unwrap();
        let mut worker = crate::run_store::RunRecord::pending(
            folder.path(),
            "brief",
            "fixture",
            "http://127.0.0.1:9/v1",
            "low",
        );
        worker.team_run_id = Some("r-lead".into());
        let (worker, owner) = app.runs.start(worker).unwrap();
        // While the worker owns its record, settling leaves it alone.
        settle_reports(&app.data_dir, "r-lead", Duration::ZERO).await;
        assert_eq!(
            app.runs.load(&worker.id).unwrap().status,
            crate::run_store::RunStatus::Running
        );
        drop(owner);
        // Another test forking a child at this moment briefly keeps a copy of
        // the owner lock alive, so give the release a moment to be visible.
        settle_reports(&app.data_dir, "r-lead", Duration::from_secs(5)).await;
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(app.runs.directory(&worker.id).unwrap().join("meta.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["status"], "interrupted");
        assert_eq!(raw["exec_outcome"], "interrupted");
        assert!(
            raw["error"]
                .as_str()
                .unwrap()
                .contains("stopped before recording")
        );
    }
}
