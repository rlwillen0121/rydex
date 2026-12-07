use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::agent::Options;
use crate::connections;
use crate::run_store::RunRecord;
use crate::team::{Role, Team};
use crate::worktrees;

#[derive(Clone)]
pub struct Plan {
    pub data_dir: PathBuf,
    pub roles: Vec<Role>,
    pub project_id: String,
    pub lead_instructions: String,
    pub lead_slug: String,
    pub root: PathBuf,
    pub depth: u8,
    pub max_concurrent: usize,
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
        let skills = crate::skills::SkillStore::open(&data_dir, Some(&project_id))?;
        let mut lead_instructions = String::new();
        if !lead.instructions.trim().is_empty() {
            lead_instructions = format!("\n\nRole {}:\n{}", lead.name, lead.instructions);
        }
        lead_instructions.push_str(&skills.instructions(&lead.slug, 16 * 1024)?);
        Ok(Self {
            data_dir,
            project_id,
            roles,
            lead_instructions,
            lead_slug: lead.slug.clone(),
            depth,
            max_concurrent: project.settings.max_concurrent.unwrap_or(3),
            root: project.path.clone(),
        })
    }
}

struct Report {
    branch: Option<String>,
    worktree: PathBuf,
    task: JoinHandle<Result<RunRecord>>,
}

pub struct Pool {
    plan: Plan,
    options: Options,
    reports: BTreeMap<String, Report>,
    prefix: String,
    next: usize,
    assigned: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    role: String,
    task: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    report: String,
}

impl Pool {
    pub fn new(plan: Plan, options: Options, run_id: &str) -> Self {
        let prefix = format!(
            "worker-{}-{}",
            std::process::id(),
            crate::run_store::now_ms()
        );
        Self {
            plan,
            options,
            reports: BTreeMap::new(),
            prefix: if run_id.starts_with("r-") {
                run_id.to_string()
            } else {
                prefix
            },
            next: 0,
            assigned: BTreeSet::new(),
        }
    }

    pub fn schemas(&self) -> Vec<Value> {
        let roles = self
            .plan
            .roles
            .iter()
            .map(|role| &role.slug)
            .collect::<Vec<_>>();
        if roles.is_empty() {
            return Vec::new();
        }
        vec![
            json!({"type":"function","function":{"name":"spawn_report",
                "description":"Start a bounded independent report when it saves work.",
                "parameters":{"type":"object","properties":{"role":{"type":"string","enum":roles},"task":{"type":"string"}},"required":["role","task"]}}}),
            json!({"type":"function","function":{"name":"wait_report",
                "description":"Wait for the result from spawn_report.",
                "parameters":{"type":"object","properties":{"report":{"type":"string"}},"required":["report"]}}}),
        ]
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
            "spawn_report" => self.spawn(serde_json::from_str(arguments)?),
            "wait_report" => self.wait(serde_json::from_str(arguments)?).await,
            _ => anyhow::bail!("unsupported report tool"),
        }
    }

    fn spawn(&mut self, args: Spawn) -> Result<Value> {
        ensure!(
            self.reports.len() < self.plan.max_concurrent,
            "configured concurrent report limit reached"
        );
        ensure!(
            self.next < self.plan.max_concurrent.max(12),
            "the run has used all report slots"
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
        let mut options = self.options.clone();
        if let Some(connection_id) = &role.connection {
            let registry = connections::load(&self.plan.data_dir.join("connections.json"))?;
            let connection = registry.get(Some(connection_id))?;
            options.base_url.clone_from(&connection.base_url);
            options.key_env.clone_from(&connection.key_env);
            options.connection_id = Some(connection.id.clone());
            options.model = connection.resolve(role.model.as_deref());
            options.effort.clone_from(&connection.effort);
        } else if let Some(model) = &role.model {
            options.model.clone_from(model);
        }
        if let Some(effort) = &role.effort {
            options.effort.clone_from(effort);
        }
        self.next += 1;
        let slug = format!("{}-{}", self.prefix, self.next);
        let writable = self.options.allow_edits && !role.read_only;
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
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command.env_remove("HARNESS_API_KEY");
        if let Some(key) = options.key()? {
            command.env("HARNESS_API_KEY", key);
        }
        if self.options.strict_delegation {
            command.arg("--strict-delegation");
        }
        if writable {
            command.arg("--allow-edits");
        } else {
            command.args(["--permission-mode", "plan"]);
        }
        let mut child = command.spawn().context("start isolated worker process")?;
        let mut stdin = child.stdin.take().context("worker stdin is missing")?;
        let task = tokio::spawn(async move {
            stdin.write_all(prompt.as_bytes()).await?;
            drop(stdin);
            let result = child.wait_with_output().await?;
            let record: RunRecord = serde_json::from_slice(&result.stdout)
                .context("worker did not produce a run record")?;
            Ok(record)
        });
        self.assigned.insert(role.slug.clone());
        self.reports.insert(
            slug.clone(),
            Report {
                branch: branch.clone(),
                worktree: options.workspace.clone(),
                task,
            },
        );
        Ok(
            json!({"report":slug,"role":role.slug,"model":options.model,"effort":options.effort,"branch":branch}),
        )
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
        let record = result??;
        Ok(json!({
            "report":args.report, "run":record.id, "status":record.status, "answer":record.answer,
            "error":record.error, "worktree":report.worktree, "branch":report.branch,
            "model":record.model, "effort":record.effort,
        }))
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for report in self.reports.values() {
            report.task.abort();
        }
    }
}
