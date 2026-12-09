use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;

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
}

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
        })
    }
}

struct Report {
    role: String,
    branch: Option<String>,
    worktree: PathBuf,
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

    fn can_spawn_writer(&self) -> bool {
        let mut options = self.options.clone();
        options.interactive = false;
        options.can_write()
    }

    pub fn schemas(&self) -> Vec<Value> {
        if self.options.delegation_mode == crate::agent::DelegationMode::Single {
            return Vec::new();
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
        // A solo turn has no participating peer. Keep its completion path free of mailbox I/O.
        if self.assigned.is_empty() && self.options.team_run_id.is_none() {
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
        self.spawn_inner(args, false)
    }

    fn spawn_inner(&mut self, args: Spawn, accepted_assignment: bool) -> Result<Value> {
        ensure!(
            self.options.delegation_mode == crate::agent::DelegationMode::Team
                || (accepted_assignment
                    && self.options.delegation_mode == crate::agent::DelegationMode::SoloFirst
                    && self.activated),
            "solo-first assignments must be started by activate_team"
        );
        ensure!(
            self.reports.len() < self.plan.max_concurrent,
            "configured concurrent report limit reached"
        );
        ensure!(
            self.next < self.plan.max_concurrent.max(12),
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
        ensure!(
            !self.assigned.contains(&role.slug),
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
        let mut command = Command::new(std::env::current_exe()?);
        command
            .current_dir(&options.workspace)
            .arg("--data-dir")
            .arg(&self.plan.data_dir)
            .arg("--project")
            .arg(&self.plan.project_id)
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
            .arg(options.seconds.min(120).to_string())
            .arg("--completion-budget")
            .arg(options.completion_budget.min(8192).to_string())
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
        if self.options.strict_delegation {
            command.arg("--strict-delegation");
        }
        if let Some(policy) = &self.options.decision_policy {
            command.args(policy.worker_args());
        }
        if options.wait_for_reset {
            command.arg("--wait-for-reset");
        }
        if options.allow_peer_messages {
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
                branch: branch.clone(),
                worktree: options.workspace.clone(),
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
        let result = (&mut report.task).await;
        let report = self
            .reports
            .remove(&args.report)
            .context("report disappeared")?;
        let record = match result {
            Ok(Ok(record)) => record,
            Ok(Err(error)) => {
                if let Some(branch) = report.branch.clone() {
                    self.completed.insert(
                        branch.clone(),
                        WorkerBranch {
                            report: Some(args.report.clone()),
                            run_id: None,
                            role: Some(report.role.clone()),
                            branch: branch.clone(),
                            worktree: report.worktree.clone(),
                            finished: true,
                        },
                    );
                }
                return Err(error);
            }
            Err(error) => {
                if let Some(branch) = report.branch.clone() {
                    self.completed.insert(
                        branch.clone(),
                        WorkerBranch {
                            report: Some(args.report.clone()),
                            run_id: None,
                            role: Some(report.role.clone()),
                            branch,
                            worktree: report.worktree.clone(),
                            finished: true,
                        },
                    );
                }
                return Err(error.into());
            }
        };
        if let Some(branch) = report.branch.clone() {
            self.completed.insert(
                branch.clone(),
                WorkerBranch {
                    report: Some(args.report.clone()),
                    run_id: Some(record.id.clone()),
                    role: Some(report.role.clone()),
                    branch,
                    worktree: report.worktree.clone(),
                    finished: true,
                },
            );
        }
        Ok(json!({
            "report":args.report, "run":record.id, "status":record.status, "answer":record.answer,
            "error":record.error, "worktree":report.worktree, "branch":report.branch,
            "model":record.model, "effort":record.effort,
        }))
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
    fn drop(&mut self) {
        for report in self.reports.values() {
            report.task.abort();
        }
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
