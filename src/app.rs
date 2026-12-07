use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{Agent, Event, Options};
use crate::projects::{Project, ProjectStore};
use crate::run_store::{RunRecord, RunStatus, RunStore, now_ms};
use crate::state;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub base_url: String,
    pub model: String,
    pub effort: String,
    pub max_turns: u64,
    pub seconds: u64,
    pub completion_budget: u32,
    pub inline: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8296/v1".into(),
            model: "qwen4-35b-a3b".into(),
            effort: "low".into(),
            max_turns: 12,
            seconds: 120,
            completion_budget: 8192,
            inline: false,
        }
    }
}

pub struct App {
    pub data_dir: PathBuf,
    pub settings: Settings,
    pub projects: ProjectStore,
    pub runs: RunStore,
}

impl App {
    pub fn open(data_dir: Option<PathBuf>) -> Result<Self> {
        let path =
            match data_dir.or_else(|| std::env::var_os("HARNESS_DATA_DIR").map(PathBuf::from)) {
                Some(path) => path,
                None => {
                    let base = std::env::var_os("XDG_STATE_HOME")
                        .map(PathBuf::from)
                        .or_else(|| {
                            std::env::var_os("HOME")
                                .map(|home| PathBuf::from(home).join(".local/state"))
                        })
                        .context("set --data-dir or HOME")?;
                    base.join("rust-agent-harness")
                }
            };
        let runs = RunStore::open(&path)?;
        let data_dir = path.canonicalize()?;
        let projects = ProjectStore::open(&data_dir)?;
        let config = data_dir.join("settings.json");
        let settings = if config.exists() {
            state::read(&config)?
        } else {
            Settings::default()
        };
        Ok(Self {
            data_dir,
            settings,
            projects,
            runs,
        })
    }

    pub fn set(&mut self, name: &str, input: &str) -> Result<()> {
        let mut config = serde_json::to_value(&self.settings)?;
        let stored = config
            .get_mut(name)
            .with_context(|| format!("unknown setting {name}"))?;
        *stored = if stored.is_string() {
            Value::String(input.into())
        } else {
            serde_json::from_str(input)?
        };
        let settings: Settings = serde_json::from_value(config)?;
        ensure!(
            settings.max_turns > 0 && settings.max_turns <= 100,
            "max_turns must be between 1 and 100"
        );
        ensure!(
            settings.seconds > 0 && settings.seconds <= 3600,
            "seconds must be between 1 and 3600"
        );
        ensure!(
            settings.completion_budget > 0 && settings.completion_budget <= 131072,
            "invalid completion budget"
        );
        state::write(&self.data_dir.join("settings.json"), &settings, false)?;
        self.settings = settings;
        Ok(())
    }

    pub fn project(&self, selector: Option<&str>) -> Result<Option<Project>> {
        let project = self.projects.find(selector, &std::env::current_dir()?)?;
        ensure!(
            selector.is_none() || project.is_some(),
            "project was not registered"
        );
        Ok(project)
    }

    pub fn options(&self, workspace: PathBuf) -> Options {
        Options {
            workspace,
            base_url: std::env::var("HARNESS_BASE_URL")
                .unwrap_or_else(|_| self.settings.base_url.clone()),
            model: std::env::var("HARNESS_MODEL").unwrap_or_else(|_| self.settings.model.clone()),
            effort: self.settings.effort.clone(),
            key_env: None,
            connection_id: None,
            data_dir: Some(self.data_dir.clone()),
            team: None,
            role_slug: None,
            strict_delegation: false,
            instructions: String::new(),
            permissions: None,
            mcp: Vec::new(),
            interactive: false,
            images: Vec::new(),
            stall_timeout: 60,
            max_budget: None,
            allow_unpriced_budget: false,
            auto_continues: 3,
            allow_edits: false,
            write_scope: None,
            check: Vec::new(),
            max_turns: self.settings.max_turns,
            seconds: self.settings.seconds,
            completion_budget: self.settings.completion_budget,
        }
    }

    pub fn history(&self, run: &RunRecord) -> Result<Vec<Value>> {
        ensure!(run.status != RunStatus::Running, "run is still active");
        let directory = self.runs.directory(&run.id)?;
        let complete = directory.join("messages.json");
        if complete.is_file() {
            return state::read(&complete);
        }
        let inherited = directory.join("inherited.json");
        let mut messages: Vec<Value> = if inherited.is_file() {
            state::read(&inherited)?
        } else {
            Vec::new()
        };
        let mut pending = std::collections::BTreeSet::new();
        for row in crate::trace::read(&self.runs.trace_path(&run.id)?)? {
            let data = &row["data"];
            match row["event"].as_str() {
                Some("message") => {
                    if data["role"] == "assistant"
                        && let Some(calls) = data["tool_calls"].as_array()
                    {
                        pending.extend(
                            calls
                                .iter()
                                .filter_map(|call| call["id"].as_str().map(str::to_owned)),
                        );
                    }
                    messages.push(data.clone());
                }
                Some("tool_result") => {
                    if let Some(id) = data["id"].as_str()
                        && pending.remove(id)
                    {
                        messages.push(serde_json::json!({"role":"tool","tool_call_id":id,"content":data["result"].to_string()}));
                    }
                }
                _ => {}
            }
        }
        for id in pending {
            messages.push(serde_json::json!({
                "role":"tool","tool_call_id":id,
                "content":"Run interrupted before the tool result was recorded. Check current state before deciding what to do next."
            }));
        }
        Ok(messages)
    }

    pub fn options_for_run(&self, run: &RunRecord) -> Options {
        let mut options = self.options(run.project.clone());
        options.base_url = run.endpoint.clone();
        options.model = run.model.clone();
        options.effort = run.effort.clone();
        options.key_env.clone_from(&run.key_env);
        options.connection_id.clone_from(&run.connection_id);
        if let Some(route) = &run.continuation {
            options.base_url.clone_from(&route.endpoint);
            options.model.clone_from(&route.model);
            options.effort.clone_from(&route.effort);
            options.key_env.clone_from(&route.key_env);
            options.connection_id.clone_from(&route.connection_id);
        }
        options
    }

    pub fn use_connection(
        &self,
        options: &mut Options,
        id: Option<&str>,
        model: Option<&str>,
    ) -> Result<()> {
        let registry = crate::connections::load(&self.data_dir.join("connections.json"))?;
        if id.is_some() || registry.default.is_some() {
            let connection = registry.get(id)?;
            options.base_url.clone_from(&connection.base_url);
            options.model = connection.resolve(model);
            options.effort.clone_from(&connection.effort);
            options.key_env.clone_from(&connection.key_env);
            options.connection_id = Some(connection.id.clone());
        } else if let Some(model) = model {
            options.model = model.to_owned();
        }
        Ok(())
    }

    pub fn use_team(&self, options: &mut Options, project: Option<&Project>) -> Result<()> {
        self.use_role(options, project, None, 0)
    }

    pub fn use_role(
        &self,
        options: &mut Options,
        project: Option<&Project>,
        role: Option<&str>,
        depth: u8,
    ) -> Result<()> {
        if let Some(project) = project {
            let team = crate::team::load(&self.data_dir, &project.id)?;
            let plan = crate::workers::Plan::from_team(
                self.data_dir.clone(),
                project,
                &team,
                role,
                depth,
            )?;
            options.instructions = plan.lead_instructions.clone();
            options.role_slug = Some(plan.lead_slug.clone());
            if !plan.roles.is_empty() {
                options.team = Some(plan);
            }
        }
        Ok(())
    }

    pub fn use_permissions(
        &self,
        options: &mut Options,
        project: Option<&Project>,
        mode: Option<crate::permissions::Mode>,
    ) -> Result<()> {
        let mut permissions = if let Some(project) = project {
            crate::permissions::Permissions::load(&self.data_dir, &project.id)?
        } else {
            crate::permissions::Permissions::default()
        };
        if let Some(mode) = mode {
            permissions.mode = mode;
        }
        options.permissions = Some(permissions);
        Ok(())
    }

    pub fn use_mcp(&self, options: &mut Options, project: Option<&Project>) -> Result<()> {
        if let Some(project) = project
            && options
                .permissions
                .as_ref()
                .is_none_or(|policy| policy.mode != crate::permissions::Mode::Plan)
        {
            let role = options.role_slug.as_deref().unwrap_or("assistant");
            options.mcp = crate::mcp::Registry::load(&self.data_dir, Some(&project.id))?
                .entries
                .into_iter()
                .filter(|server| {
                    server.enabled
                        && (server.roles.is_empty() || server.roles.iter().any(|name| name == role))
                })
                .collect();
        }
        Ok(())
    }

    pub fn pick_run(&self, id: Option<&str>, project: Option<&Path>) -> Result<RunRecord> {
        if let Some(id) = id
            && id.starts_with("r-")
            && id.len() >= 24
            && let Ok(run) = self.runs.load(id)
        {
            ensure!(
                project.is_none_or(|path| path == run.project),
                "run belongs to a different project"
            );
            return Ok(run);
        }
        let mut runs = self.runs.list()?;
        runs.retain(|run| project.is_none_or(|path| path == run.project));
        let Some(id) = id else {
            return runs
                .into_iter()
                .find(|run| run.status != RunStatus::Running)
                .context("no ended run for this project");
        };
        ensure!(!id.is_empty(), "run reference is empty");
        if let Some(number) = id
            .strip_prefix('R')
            .and_then(|number| number.parse::<usize>().ok())
        {
            ensure!(number > 0, "run numbers start at R1");
            return runs
                .into_iter()
                .rev()
                .nth(number - 1)
                .context("unknown run number");
        }
        let mut matches = runs.into_iter().filter(|run| run.id.starts_with(id));
        let run = matches.next().context("unknown run")?;
        ensure!(matches.next().is_none(), "run reference is ambiguous");
        Ok(run)
    }

    pub async fn execute(
        &self,
        options: Options,
        prompt: String,
        history: Vec<Value>,
        stop: impl Future<Output = ()>,
        observer: &mut (dyn FnMut(Event) + Send),
    ) -> Result<RunRecord> {
        ensure!(!prompt.trim().is_empty(), "prompt is empty");
        let agent = Agent::new(options.clone())?;
        ensure!(
            !self.data_dir.starts_with(agent.workspace()),
            "data directory must be outside the workspace"
        );
        let (mut record, _owner) = self.runs.create(
            agent.workspace(),
            &prompt,
            &options.model,
            &options.base_url,
            &options.effort,
        )?;
        if options.key_env.is_some() || options.connection_id.is_some() {
            record.key_env.clone_from(&options.key_env);
            record.connection_id.clone_from(&options.connection_id);
            self.runs.save(&record)?;
        }
        let trace = self.runs.trace_path(&record.id)?;
        if !history.is_empty() {
            state::write(
                &self.runs.directory(&record.id)?.join("inherited.json"),
                &history,
                true,
            )?;
        }
        let result = tokio::select! {
            response = agent.run(&prompt, history, &trace, observer) => Some(response),
            () = stop => None,
        };
        record.updated_ms = now_ms();
        match result {
            Some(Ok(response)) => {
                match state::write(
                    &self.runs.directory(&record.id)?.join("messages.json"),
                    &response.messages,
                    true,
                ) {
                    Ok(()) => {
                        record.status = RunStatus::Completed;
                        record.answer = Some(response.answer);
                    }
                    Err(error) => {
                        record.status = RunStatus::Failed;
                        record.error = Some(format!("save session: {error:#}"));
                    }
                }
            }
            Some(Err(error)) => {
                record.status = RunStatus::Failed;
                record.error = Some(format!("{error:#}"));
            }
            None => record.status = RunStatus::Stopped,
        }
        self.runs.save(&record)?;
        Ok(record)
    }
}

pub fn parse_check(check: Option<&str>) -> Result<Vec<String>> {
    let Some(raw) = check else {
        return Ok(Vec::new());
    };
    let argv: Vec<String> =
        serde_json::from_str(raw).context("check must be a JSON argument vector")?;
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        bail!("check requires a program");
    }
    Ok(argv)
}
