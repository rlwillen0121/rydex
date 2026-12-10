use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{Agent, Event, Options};
use crate::projects::{Project, ProjectStore};
use crate::run_store::{Control, Outcome, RunRecord, RunStatus, RunStore, now_ms};
use crate::state;

/// The route a session will use for its next message after `App::select_route`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteSelection {
    pub model: String,
    pub effort: String,
    /// The session anchor the choice was saved to, so reopening keeps it.
    /// `None` before the session's first message (nothing to save to yet).
    pub saved_to_session: Option<String>,
}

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
    /// Offer the built-in `build` helper (an isolated worktree change). Off by
    /// default until a session can review and merge a helper's branch.
    pub builtin_build_helpers: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8296/v1".into(),
            model: "qwen4-35b-a3b".into(),
            effort: "low".into(),
            // A coding task routinely needs dozens of tool turns. The stall
            // timeout (no progress) still stops hung sessions quickly.
            max_turns: 100,
            seconds: 900,
            completion_budget: 65536,
            inline: false,
            builtin_build_helpers: false,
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
        let path = match data_dir
            .or_else(|| std::env::var_os("RYDEX_DATA_DIR").map(PathBuf::from))
            .or_else(|| std::env::var_os("HARNESS_DATA_DIR").map(PathBuf::from))
        {
            Some(path) => path,
            None => {
                let base = std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .map(|home| PathBuf::from(home).join(".local/state"))
                    })
                    .context("set --data-dir or HOME")?;
                default_data_dir(&base)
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
            steering: None,
            swarm: false,
            swarm_cap: None,
            workspace,
            base_url: env_preferred("RYDEX_BASE_URL", "HARNESS_BASE_URL")
                .unwrap_or_else(|| self.settings.base_url.clone()),
            model: env_preferred("RYDEX_MODEL", "HARNESS_MODEL")
                .unwrap_or_else(|| self.settings.model.clone()),
            effort: self.settings.effort.clone(),
            explicit_model: std::env::var_os("RYDEX_MODEL").is_some()
                || std::env::var_os("HARNESS_MODEL").is_some(),
            explicit_effort: false,
            protocol: Default::default(),
            key_env: None,
            connection_id: None,
            data_dir: Some(self.data_dir.clone()),
            team: None,
            delegation_mode: Default::default(),
            role_slug: None,
            team_run_id: None,
            allow_peer_messages: false,
            resumed_from: None,
            strict_delegation: false,
            staffing_goal: Default::default(),
            instructions: String::new(),
            permissions: None,
            permission_mode_explicit: false,
            approval_session_id: None,
            decision_policy: None,
            approval: None,
            mcp: Vec::new(),
            project_scope: None,
            knowledge_tools: false,
            interactive: false,
            images: Vec::new(),
            stall_timeout: 60,
            wait_for_reset: false,
            max_budget: None,
            budget_owner: None,
            allow_unpriced_budget: false,
            auto_continues: 3,
            allow_edits: false,
            write_scope: None,
            check: Vec::new(),
            check_is_explicit: false,
            check_override: false,
            check_approved_for_attempt: false,
            max_turns: self.settings.max_turns,
            seconds: self.settings.seconds,
            completion_budget: self.settings.completion_budget,
        }
    }

    pub fn history(&self, run: &RunRecord) -> Result<Vec<Value>> {
        ensure!(run.status != RunStatus::Running, "session is still active");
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
                        messages.push(serde_json::json!({"role":"tool","tool_call_id":id,"content":crate::agent::tool_text::render(&data["result"])}));
                    }
                }
                _ => {}
            }
        }
        for id in pending {
            messages.push(serde_json::json!({
                "role":"tool","tool_call_id":id,
                "content":"The previous attempt ended before the tool result was recorded. Check current state before deciding what to do next."
            }));
        }
        Ok(messages)
    }

    pub fn options_for_run(&self, run: &RunRecord) -> Result<Options> {
        self.options_for_run_inner(run, true)
    }

    /// Build options for a saved session when a command-line `--check` will replace its saved argv.
    pub fn options_for_run_with_check_override(&self, run: &RunRecord) -> Result<Options> {
        self.options_for_run_inner(run, false)
    }

    fn options_for_run_inner(&self, run: &RunRecord, restore_check: bool) -> Result<Options> {
        let mut options = self.options(run.project.clone());
        options.base_url = run.endpoint.clone();
        options.model = run.model.clone();
        options.effort = run.effort.clone();
        options.explicit_model = true;
        options.explicit_effort = true;
        options.protocol = run.protocol;
        options.project_scope.clone_from(&run.project_id);
        options.role_slug.clone_from(&run.role);
        options.team_run_id.clone_from(&run.team_run_id);
        options.resumed_from = Some(run.id.clone());
        options.approval_session_id = Some(run.session_id.as_deref().unwrap_or(&run.id).to_owned());
        options.write_scope.clone_from(&run.write_scope);
        if restore_check {
            let (check, explicit) = self.runs.load_check(&run.id)?;
            options.check = check;
            options.check_is_explicit = explicit;
        }
        options.key_env.clone_from(&run.key_env);
        options.connection_id.clone_from(&run.connection_id);
        if let Some(route) = &run.continuation {
            options.base_url.clone_from(&route.endpoint);
            options.model.clone_from(&route.model);
            options.effort.clone_from(&route.effort);
            options.protocol = route.protocol;
            options.key_env.clone_from(&route.key_env);
            options.connection_id.clone_from(&route.connection_id);
        }
        // A choice made with /model or /effort after the newest attempt started
        // drives the next one. A missing or unreadable choice must never stop
        // the session from opening, so errors fall back to the attempt's route.
        if let Ok(Some(selection)) = self
            .runs
            .pending_session_model_selection(run.session_id.as_deref().unwrap_or(&run.id))
        {
            options.model = selection.model;
            options.effort = selection.effort;
        }
        Ok(options)
    }

    pub fn use_connection(
        &self,
        options: &mut Options,
        id: Option<&str>,
        model: Option<&str>,
    ) -> Result<()> {
        let registry = crate::connections::load(&self.data_dir.join("connections.json"))?;
        if id.is_some() || !registry.entries.is_empty() {
            let connection = registry.get_enabled(id)?;
            options.base_url.clone_from(&connection.base_url);
            options.model = connection.resolve(model);
            options.effort.clone_from(&connection.effort);
            options.protocol = connection.protocol;
            options.key_env.clone_from(&connection.key_env);
            options.connection_id = Some(connection.id.clone());
        } else if let Some(model) = model {
            options.model = model.to_owned();
        }
        Ok(())
    }

    /// Change the model and/or effort used by the next message of this session
    /// without leaving the active connection (endpoint, protocol, key and
    /// connection id stay as they are). See `RouteSelection`.
    pub fn select_route(
        &self,
        options: &mut Options,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<RouteSelection> {
        let model = model
            .map(|name| {
                Ok::<_, anyhow::Error>(self.resolve_session_model(options, valid_model(name)?))
            })
            .transpose()?;
        let effort = effort.map(valid_effort).transpose()?;
        if model.is_none() && effort.is_none() {
            return Ok(RouteSelection {
                model: options.model.clone(),
                effort: options.effort.clone(),
                saved_to_session: None,
            });
        }
        let selection = crate::run_store::SessionModelSelection {
            model: model.unwrap_or_else(|| options.model.clone()),
            effort: effort.unwrap_or_else(|| options.effort.clone()),
            updated_ms: 0,
        };
        // Save first so the session and the open options never disagree: the
        // options only change once the choice is durable (or there is no
        // session yet, before the first message).
        let saved_to_session = match options.resumed_from.as_deref() {
            Some(attempt) => {
                let session = self.runs.session_id_for_attempt(attempt)?;
                self.runs
                    .save_session_model_selection(&session, &selection)
                    .context("could not save the model choice for this session")?;
                Some(session)
            }
            None => None,
        };
        options.model.clone_from(&selection.model);
        options.effort.clone_from(&selection.effort);
        Ok(RouteSelection {
            model: selection.model,
            effort: selection.effort,
            saved_to_session,
        })
    }

    /// Map a tier name (such as `deep`) through the session's own connection.
    /// Unknown names, and sessions whose connection is gone or unreadable,
    /// keep the literal model ID; the request reports any routing problem.
    fn resolve_session_model(&self, options: &Options, model: &str) -> String {
        options
            .connection_id
            .as_deref()
            .and_then(|id| {
                let registry =
                    crate::connections::load(&self.data_dir.join("connections.json")).ok()?;
                registry
                    .get(Some(id))
                    .ok()
                    .map(|connection| connection.resolve(Some(model)))
            })
            .unwrap_or_else(|| model.to_owned())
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
        if let Some(kind) = role.and_then(crate::workers::helpers::HelperKind::from_slug) {
            return self.use_helper(options, project, kind, depth);
        }
        let mut plan = if let Some(project) = project {
            let team = crate::team::load(&self.data_dir, &project.id)?;
            crate::workers::Plan::from_team(self.data_dir.clone(), project, &team, role, depth)?
        } else {
            // An unregistered folder gets a virtual, non-persisted context so
            // delegation needs no setup. A saved session whose configured role
            // no longer resolves keeps the previous, plan-less behaviour.
            if role.is_some_and(|role| role != "assistant") {
                return Ok(());
            }
            let Ok(project) = crate::projects::unregistered(&options.workspace) else {
                return Ok(());
            };
            crate::workers::Plan::unregistered(self.data_dir.clone(), &project, depth)
        };
        // Only a top-level lead without configured reports gets built-in
        // helpers: one coordinator, no nested delegation.
        if options.team_run_id.is_none() {
            let max_depth = project
                .and_then(|project| project.settings.max_depth)
                .unwrap_or(3);
            plan = plan.with_builtin_helpers(max_depth, self.settings.builtin_build_helpers);
        }
        options.instructions = plan.lead_instructions.clone();
        options.role_slug = Some(plan.lead_slug.clone());
        // Retain the active role even when it has no direct reports. The
        // role still controls permissions and saved-session identity.
        options.team = Some(plan);
        Ok(())
    }

    /// Resolves a built-in helper worker. It needs no project record: an
    /// unregistered lead's virtual context is derived from the lead's session.
    fn use_helper(
        &self,
        options: &mut Options,
        project: Option<&Project>,
        kind: crate::workers::helpers::HelperKind,
        depth: u8,
    ) -> Result<()> {
        let lead_run = options
            .team_run_id
            .as_deref()
            .context("built-in helpers run only as workers of a session")?;
        let lead = self.runs.load(lead_run)?;
        let (project, registered) = match project {
            Some(project) => (project.clone(), true),
            None => (crate::projects::unregistered(&lead.project)?, false),
        };
        let workspace = options
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| options.workspace.clone());
        ensure!(
            workspace.starts_with(&project.path)
                || workspace.starts_with(crate::worktrees::root(&self.data_dir)),
            "a built-in helper must run in its lead's workspace or a managed worktree"
        );
        let plan =
            crate::workers::Plan::helper(self.data_dir.clone(), &project, registered, kind, depth);
        // The lead passes the helper's time and token limits; its turn limit
        // follows the helper kind rather than the interactive default.
        options.max_turns = kind.limits().max_turns;
        options.instructions = plan.lead_instructions.clone();
        options.role_slug = Some(plan.lead_slug.clone());
        options.allow_peer_messages = false;
        options.team = Some(plan);
        Ok(())
    }

    pub fn use_permissions(
        &self,
        options: &mut Options,
        project: Option<&Project>,
        mode: Option<crate::permissions::Mode>,
    ) -> Result<()> {
        let selected_mode = options
            .permission_mode_explicit
            .then(|| {
                options
                    .permissions
                    .as_ref()
                    .map(|permissions| permissions.mode)
            })
            .flatten();
        let mut permissions = if let Some(project) = project {
            crate::permissions::Permissions::load(&self.data_dir, &project.id)?
        } else {
            crate::permissions::Permissions::default()
        };
        if let Some(mode) = mode {
            permissions.mode = mode;
            options.permission_mode_explicit = true;
        } else if let Some(mode) = selected_mode {
            // A current explicit choice (for example `/mode read-only`) takes
            // precedence over a saved session or the project's current policy.
            permissions.mode = mode;
        } else if let Some(parent) = options.resumed_from.as_deref()
            && let Some(saved) = self.runs.load_permission_mode(parent)?
        {
            permissions.mode = saved.mode;
            options.permission_mode_explicit = saved.explicit;
        } else {
            permissions.mode = safe_project_mode(permissions.mode);
        }
        options.permissions = Some(permissions);
        Ok(())
    }

    /// Change the active mode without discarding project rules or roots.
    pub fn set_permission_mode(&self, options: &mut Options, mode: crate::permissions::Mode) {
        options
            .permissions
            .get_or_insert_with(crate::permissions::Permissions::default)
            .mode = mode;
        options.permission_mode_explicit = true;
    }

    /// Apply a saved attempt's mode unless a current explicit operator choice
    /// must remain in force. Returns whether a saved mode was applied.
    pub fn apply_run_permission_mode(&self, options: &mut Options, run_id: &str) -> Result<bool> {
        if options.permission_mode_explicit && options.permissions.is_some() {
            return Ok(false);
        }
        let Some(saved) = self.runs.load_permission_mode(run_id)? else {
            return Ok(false);
        };
        options
            .permissions
            .get_or_insert_with(crate::permissions::Permissions::default)
            .mode = saved.mode;
        options.permission_mode_explicit = saved.explicit;
        Ok(true)
    }

    pub fn use_project_tools(
        &self,
        options: &mut Options,
        project: Option<&Project>,
    ) -> Result<()> {
        options.mcp.clear();
        options.project_scope = project.map(|project| project.id.clone());
        options.knowledge_tools =
            project.is_some_and(|p| p.settings.kind == crate::projects::Kind::Engagement);
        if let Some(project) = project
            && options
                .permissions
                .as_ref()
                .is_some_and(|policy| !policy.mode.native_sandbox())
        {
            // Native confined modes intentionally leave MCP connectors
            // unavailable: current stdio discovery can execute unsandboxed.
            let role = options.role_slug.as_deref().unwrap_or("assistant");
            options.mcp = crate::mcp::Registry::load(&self.data_dir, Some(&project.id))?
                .entries
                .into_iter()
                .filter(|server| server.enabled && server.allows_role(role))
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
                "session belongs to a different project"
            );
            return Ok(run);
        }
        let mut runs = self.runs.list()?;
        runs.retain(|run| project.is_none_or(|path| path == run.project));
        let Some(id) = id else {
            if project.is_some() {
                runs.sort_by_key(|run| std::cmp::Reverse(run.number));
            }
            let superseded: std::collections::HashSet<String> = runs
                .iter()
                .filter_map(|run| run.resumed_from.clone())
                .collect();
            return runs
                .into_iter()
                .find(|run| {
                    run.status != RunStatus::Running
                        && run.team_run_id.is_none()
                        && !superseded.contains(&run.id)
                })
                .context("no finished session or paused attempt for this project");
        };
        ensure!(!id.is_empty(), "session reference is empty");
        if let Some(number) = id
            .strip_prefix(['A', 'R'])
            .and_then(|number| number.parse::<u64>().ok())
        {
            ensure!(number > 0, "attempt numbers start at A1");
            let mut matches = runs.into_iter().filter(|run| run.number == Some(number));
            let found = matches.next().context("unknown attempt number")?;
            ensure!(
                matches.next().is_none(),
                "attempt number is ambiguous. Select a project or use the full attempt ID"
            );
            return Ok(found);
        }
        let mut matches = runs.into_iter().filter(|run| run.id.starts_with(id));
        let run = matches.next().context("unknown session")?;
        ensure!(matches.next().is_none(), "session reference is ambiguous");
        Ok(run)
    }

    pub async fn execute(
        &self,
        mut options: Options,
        prompt: String,
        mut history: Vec<Value>,
        stop: impl Future<Output = ()>,
        observer: &mut (dyn FnMut(Event) + Send),
    ) -> Result<RunRecord> {
        ensure!(!prompt.trim().is_empty(), "prompt is empty");
        let mut saved_project_id = None;
        let mut pending_approval: Option<(String, crate::decisions::Approval)> = None;
        if let Some(parent) = &options.resumed_from {
            let previous = self.runs.load(parent)?;
            saved_project_id.clone_from(&previous.project_id);
            let owner = previous.budget_owner.as_deref().unwrap_or(parent);
            if previous.budget_owner.is_some()
                || self.runs.directory(owner)?.join("budget.json").is_file()
            {
                options.budget_owner = Some(owner.to_owned());
            }
            if let Some(card) = previous.decision {
                let reply = self.runs.decision_reply(parent)?.context(
                    "session needs a decision before it can continue; use sessions decide",
                )?;
                if reply == crate::decisions::Reply::Approve
                    && let Some(approval) = card.approved_call()
                {
                    ensure!(
                        previous.project == options.workspace
                            && previous.endpoint == options.base_url
                            && previous.protocol == options.protocol
                            && previous.model == options.model
                            && previous.connection_id == options.connection_id,
                        "resume a one-time approval in its original session with the same workspace and model route"
                    );
                    pending_approval = Some((parent.clone(), approval));
                }
                apply_decision(&mut history, card, reply);
            }
        }
        // A TUI resume can arrive from `options_for_run` without passing through the CLI
        // settings loader. Rehydrate its policy before creating a saved-approval attempt.
        if options.resumed_from.is_some() && options.permissions.is_none() {
            let project_id = options
                .project_scope
                .as_deref()
                .or(saved_project_id.as_deref());
            let permissions = match project_id {
                Some(project_id) => {
                    crate::permissions::Permissions::load(&self.data_dir, project_id)?
                }
                None => crate::permissions::Permissions::default(),
            };
            options.permissions = Some(permissions);
        }
        if !options.permission_mode_explicit
            && let Some(parent) = options.resumed_from.clone()
        {
            self.apply_run_permission_mode(&mut options, &parent)?;
        }
        if options.permissions.is_none() {
            options.permissions = Some(crate::permissions::Permissions::default());
        }
        if !options.permission_mode_explicit
            && let Some(policy) = options.permissions.as_mut()
        {
            policy.mode = safe_project_mode(policy.mode);
        }
        if options.check.is_empty()
            && let Some(parent) = &options.resumed_from
        {
            let (check, explicit) = self.runs.load_check(parent)?;
            options.check = check;
            options.check_is_explicit = explicit;
        }
        options.configure_default_check();
        if let Some((parent, approval)) = pending_approval {
            ensure!(
                approval.matches(
                    &approval.tool,
                    &approval.arguments,
                    &options.workspace,
                    &options.check,
                ),
                "the saved approval no longer matches this workspace or configured check"
            );
            // Route, workspace, and exact configured-check receipt are now
            // validated. Claim atomically before dispatch can begin.
            self.runs.claim_approved_decision(&parent)?;
            options.approval = Some(approval);
        }
        let mut agent = Agent::new(options.clone())?;
        ensure!(
            !self.data_dir.starts_with(agent.workspace()),
            "data directory must be outside the workspace"
        );
        let managed_checkout = agent
            .workspace()
            .starts_with(crate::worktrees::root(&self.data_dir));
        ensure!(
            !agent.workspace().starts_with(&self.data_dir)
                || (managed_checkout && options.team_run_id.is_some()),
            "start sessions from a project checkout outside the Rydex state directory"
        );
        if let Some(id) = &options.team_run_id {
            let plan = options.team.as_ref().context("worker has no team")?;
            let root = self.runs.load(id)?;
            ensure!(
                root.status == RunStatus::Running
                    && root.project == plan.root
                    && root.team_run_id.is_none(),
                "worker parent is not an active session in this project"
            );
            let role = plan
                .roster
                .iter()
                .find(|role| role.slug == plan.lead_slug)
                .context("worker role is missing")?;
            ensure!(
                !role.read_only || (!options.can_write() && options.check.is_empty()),
                "read-only workers cannot write or execute a check command"
            );
            ensure!(
                !options.can_write() || managed_checkout,
                "writing workers require a managed worktree"
            );
        }
        let mut record = RunRecord::pending(
            agent.workspace(),
            &prompt,
            &options.model,
            &options.base_url,
            &options.effort,
        );
        record.protocol = options.protocol;
        record.key_env.clone_from(&options.key_env);
        record.connection_id.clone_from(&options.connection_id);
        record.resumed_from.clone_from(&options.resumed_from);
        record.role.clone_from(&options.role_slug);
        record.team_run_id.clone_from(&options.team_run_id);
        record.write_scope.clone_from(&options.write_scope);
        record.project_id.clone_from(&options.project_scope);
        record.budget_owner.clone_from(&options.budget_owner);
        record.accept_peer_messages = options.allow_peer_messages
            && options.team_run_id.is_none()
            && options.project_scope.is_some();
        let (mut record, _owner) = self.runs.start(record)?;
        agent.set_approval_session_id(
            record
                .session_id
                .as_deref()
                .unwrap_or(&record.id)
                .to_owned(),
        );
        let effective_mode = options
            .permissions
            .as_ref()
            .expect("effective permissions were initialized")
            .mode;
        self.runs.save_permission_mode(
            &record.id,
            crate::run_store::PermissionModeState {
                mode: effective_mode,
                explicit: options.permission_mode_explicit,
            },
        )?;
        if !options.check.is_empty() {
            self.runs
                .save_check(&record.id, &options.check, options.check_is_explicit)?;
        }
        let trace = self.runs.trace_path(&record.id)?;
        if !history.is_empty() {
            state::write(
                &self.runs.directory(&record.id)?.join("inherited.json"),
                &history,
                true,
            )?;
        }
        observer(Event::Started {
            id: record.id.clone(),
            session_id: record
                .session_id
                .clone()
                .unwrap_or_else(|| record.id.clone()),
        });
        enum End {
            Answer(crate::agent::Response),
            Control(Control),
        }
        let result = tokio::select! {
            biased;
            () = stop => Ok(End::Control(Control::Stop)),
            control = self.runs.await_control(&record.id) => control.map(End::Control),
            response = agent.run(&prompt, history, &trace, observer) => response.map(End::Answer),
        };
        // A lead that ended early (stopped, paused or failed) may have left
        // workers running. Its pool asked them to stop; wait briefly so each
        // worker record ends in a terminal status before this one does.
        if options.team_run_id.is_none()
            && options
                .team
                .as_ref()
                .is_some_and(|plan| !plan.roles.is_empty())
            && !matches!(result, Ok(End::Answer(_)))
        {
            crate::workers::settle_reports(
                &self.data_dir,
                &record.id,
                std::time::Duration::from_secs(8),
            )
            .await;
        }
        record.updated_ms = now_ms();
        match result {
            Ok(End::Answer(response)) => {
                match state::write(
                    &self.runs.directory(&record.id)?.join("messages.json"),
                    &response.messages,
                    true,
                ) {
                    Ok(()) => {
                        let code = response.outcome.exit_code();
                        record.outcome = Some(response.outcome);
                        record.status = if code == 0 {
                            RunStatus::Completed
                        } else {
                            RunStatus::Paused
                        };
                        record.exit_code = (code != 0).then_some(code);
                        record.answer = Some(response.answer);
                    }
                    Err(error) => {
                        record.status = RunStatus::Failed;
                        record.outcome = Some(Outcome::Failed);
                        record.error = Some(format!("save session: {error:#}"));
                    }
                }
            }
            Ok(End::Control(Control::Stop)) => {
                record.status = RunStatus::Stopped;
                record.outcome = Some(Outcome::Interrupted);
            }
            Ok(End::Control(Control::Pause)) => {
                record.status = RunStatus::Paused;
                record.outcome = Some(Outcome::Blocked);
                record.exit_code = Some(3);
            }
            Err(error) => {
                let mut outcome = error
                    .downcast_ref::<Outcome>()
                    .copied()
                    .unwrap_or(Outcome::Failed);
                if let Some(decision) = error.downcast_ref::<crate::decisions::NeedsDecision>() {
                    outcome = Outcome::NeedsDecision;
                    record.decision = Some(decision.0.clone());
                }
                if let Some(http) = error.downcast_ref::<crate::model::HttpError>() {
                    match http.status.as_u16() {
                        401 | 403 => outcome = Outcome::AuthError,
                        429 => {
                            outcome = Outcome::RateLimited;
                            if let Some(delay) = http.retry_after {
                                record.retry_at_ms = Some(record.updated_ms.saturating_add(
                                    u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                                ));
                            }
                        }
                        _ => {}
                    }
                } else if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
                {
                    outcome = Outcome::Stalled;
                }
                record.outcome = Some(outcome);
                record.exit_code = Some(outcome.exit_code());
                record.status = if outcome.exit_code() == 3 || record.retry_at_ms.is_some() {
                    RunStatus::Paused
                } else {
                    RunStatus::Failed
                };
                record.error = Some(failure_text(&error));
            }
        }
        self.runs.save(&record)?;
        Ok(record)
    }
}

/// The saved, user-facing text of a failed attempt. A time-limit failure's
/// `Stalled` root only classifies it (see `record.outcome`); its message
/// already says what happened, so the variant name is left out.
fn failure_text(error: &anyhow::Error) -> String {
    let chain = error.chain().map(ToString::to_string).collect::<Vec<_>>();
    if chain.len() > 1 && error.root_cause().downcast_ref::<Outcome>() == Some(&Outcome::Stalled) {
        chain[..chain.len() - 1].join(": ")
    } else {
        format!("{error:#}")
    }
}

fn valid_model(input: &str) -> Result<&str> {
    let model = input.trim();
    ensure!(!model.is_empty(), "model name is empty");
    ensure!(
        !model.chars().any(char::is_control),
        "model name must not contain control characters"
    );
    ensure!(
        model.len() <= 200,
        "model name is too long (at most 200 bytes)"
    );
    ensure!(
        !model.chars().any(char::is_whitespace),
        "model name must be a single id without spaces"
    );
    Ok(model)
}

fn valid_effort(input: &str) -> Result<String> {
    let effort = input.trim();
    ensure!(!effort.is_empty(), "effort is empty");
    ensure!(effort.len() <= 64, "effort is too long (at most 64 bytes)");
    let mut chars = effort.chars();
    ensure!(
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "effort must be a single word such as low, medium, high, xhigh or max"
    );
    Ok(effort.to_ascii_lowercase())
}

pub(crate) fn env_preferred(primary: &str, legacy: &str) -> Option<String> {
    std::env::var(primary)
        .ok()
        .or_else(|| std::env::var(legacy).ok())
}

/// Old project files are readable, but their full-access defaults must not be
/// silently promoted into a fresh native session.
fn safe_project_mode(mode: crate::permissions::Mode) -> crate::permissions::Mode {
    use crate::permissions::Mode;
    match mode {
        Mode::Yolo | Mode::BypassPermissions | Mode::Default | Mode::AcceptEdits => Mode::Ask,
        Mode::Plan | Mode::DontAsk => Mode::ReadOnly,
        mode => mode,
    }
}

fn default_data_dir(base: &Path) -> PathBuf {
    let rydex = base.join("rydex");
    let legacy = base.join("rust-agent-harness");
    if !rydex.exists() && std::fs::symlink_metadata(&legacy).is_ok_and(|metadata| metadata.is_dir())
    {
        legacy
    } else {
        rydex
    }
}

fn apply_decision(
    history: &mut Vec<Value>,
    card: crate::decisions::Card,
    reply: crate::decisions::Reply,
) {
    use crate::decisions::Reply;
    let answer = match reply {
        Reply::Answer(answer) => json!({"message":answer}),
        Reply::Approve
            if card.kind == crate::decisions::Kind::Permission
                && card.request["tool"] == "edit_file"
                && card.approved_call().is_none() =>
        {
            json!({"approved":false,"message":"This saved edit approval has no preimage fingerprint and cannot authorize another attempt. Re-read the file and request fresh permission before editing."})
        }
        Reply::Approve => {
            json!({"approved":true,"message":"The user approved one attempt at this exact call. Reissue it only if it remains necessary."})
        }
        Reply::Decline => json!({"approved":false,"message":"The user declined the request."}),
        Reply::Hold => {
            json!({"approved":false,"message":"The user chose to hold the worker changes for review."})
        }
    };
    if let Some(result) = card.tool_call_id.as_deref().and_then(|id| {
        history.iter_mut().rev().find(|message| {
            message["role"] == "tool" && message["tool_call_id"].as_str() == Some(id)
        })
    }) {
        result["content"] = json!(answer.to_string());
    } else {
        history.push(json!({"role":"user","content":answer["message"]}));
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

#[cfg(test)]
mod brand_tests {
    use super::*;

    #[test]
    fn saved_check_overrides_the_rust_default_and_legacy_rust_sessions_recover() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("Cargo.toml"), "[package]\n").unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();

        let pending = RunRecord::pending(
            workspace.path(),
            "implement and verify the change",
            "test-model",
            "http://localhost:1234",
            "low",
        );
        let (mut saved, owner) = app.runs.start(pending).unwrap();
        app.runs
            .save_check(&saved.id, &["cargo".into(), "check".into()], true)
            .unwrap();
        saved.status = RunStatus::Completed;
        app.runs.save(&saved).unwrap();
        drop(owner);

        let resumed = app.options_for_run(&saved).unwrap();
        assert_eq!(resumed.check, ["cargo", "check"]);
        assert!(resumed.check_is_explicit);

        let legacy_pending = RunRecord::pending(
            workspace.path(),
            "continue the old Rust session",
            "test-model",
            "http://localhost:1234",
            "low",
        );
        let (mut legacy, _legacy_owner) = app.runs.start(legacy_pending).unwrap();
        legacy.status = RunStatus::Completed;
        let mut options = app.options_for_run(&legacy).unwrap();
        assert!(options.check.is_empty());
        options.configure_default_check();
        assert_eq!(options.check, ["cargo", "test"]);
        assert!(!options.check_is_explicit);
    }

    #[test]
    fn saved_worker_route_role_and_parent_survive_resume_options() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        let mut pending = RunRecord::pending(
            workspace.path(),
            "inspect the implementation",
            "worker-model",
            "https://provider.example/v1",
            "medium",
        );
        pending.role = Some("reviewer".into());
        pending.team_run_id = Some("root-session".into());
        pending.connection_id = Some("review-provider".into());
        pending.key_env = Some("REVIEW_PROVIDER_KEY".into());
        let (saved, owner) = app.runs.start(pending).unwrap();
        drop(owner);

        let resumed = app.options_for_run(&saved).unwrap();
        assert_eq!(resumed.model, "worker-model");
        assert_eq!(resumed.base_url, "https://provider.example/v1");
        assert_eq!(resumed.effort, "medium");
        assert_eq!(resumed.connection_id.as_deref(), Some("review-provider"));
        assert_eq!(resumed.key_env.as_deref(), Some("REVIEW_PROVIDER_KEY"));
        assert_eq!(resumed.role_slug.as_deref(), Some("reviewer"));
        assert_eq!(resumed.team_run_id.as_deref(), Some("root-session"));
    }

    #[test]
    fn permission_modes_are_restored_without_importing_yolo_or_losing_rules() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        let project = app.projects.add(workspace.path(), None).unwrap();
        let mut configured = crate::permissions::Permissions::default();
        configured.rules.push(crate::permissions::Rule::new(
            crate::permissions::Effect::Deny,
            "edit_file",
            Some("private"),
        ));
        configured.folders.push(workspace.path().join("src"));
        configured.references.push(workspace.path().join("docs"));
        for (persisted_mode, expected_mode) in [
            (
                crate::permissions::Mode::Yolo,
                crate::permissions::Mode::Ask,
            ),
            (
                crate::permissions::Mode::BypassPermissions,
                crate::permissions::Mode::Ask,
            ),
            (
                crate::permissions::Mode::AcceptEdits,
                crate::permissions::Mode::Ask,
            ),
            (
                crate::permissions::Mode::Default,
                crate::permissions::Mode::Ask,
            ),
            (
                crate::permissions::Mode::Plan,
                crate::permissions::Mode::ReadOnly,
            ),
            (
                crate::permissions::Mode::DontAsk,
                crate::permissions::Mode::ReadOnly,
            ),
        ] {
            configured.mode = persisted_mode;
            configured.save(&app.data_dir, &project.id).unwrap();
            let mut fresh = app.options(workspace.path().to_owned());
            app.use_permissions(&mut fresh, Some(&project), None)
                .unwrap();
            let fresh_policy = fresh.permissions.as_ref().unwrap();
            assert_eq!(fresh_policy.mode, expected_mode);
            assert_eq!(fresh_policy.rules, configured.rules);
            assert_eq!(fresh_policy.folders, configured.folders);
            assert_eq!(fresh_policy.references, configured.references);
        }
        let mut explicit_legacy = app.options(workspace.path().to_owned());
        app.use_permissions(
            &mut explicit_legacy,
            Some(&project),
            Some(crate::permissions::Mode::BypassPermissions),
        )
        .unwrap();
        assert_eq!(
            explicit_legacy.permissions.as_ref().unwrap().mode,
            crate::permissions::Mode::BypassPermissions
        );
        assert!(explicit_legacy.permission_mode_explicit);

        let pending = RunRecord::pending(
            workspace.path(),
            "continue the work",
            "test-model",
            "http://localhost:1234",
            "low",
        );
        let (saved, _owner) = app.runs.start(pending).unwrap();
        app.runs
            .save_permission_mode(
                &saved.id,
                crate::run_store::PermissionModeState {
                    mode: crate::permissions::Mode::Yolo,
                    explicit: true,
                },
            )
            .unwrap();

        let mut resumed = app.options(workspace.path().to_owned());
        resumed.resumed_from = Some(saved.id.clone());
        app.use_permissions(&mut resumed, Some(&project), None)
            .unwrap();
        assert_eq!(
            resumed.permissions.as_ref().unwrap().mode,
            crate::permissions::Mode::Yolo
        );
        assert!(resumed.permission_mode_explicit);

        let mut operator_read_only = app.options(workspace.path().to_owned());
        app.use_permissions(&mut operator_read_only, Some(&project), None)
            .unwrap();
        app.set_permission_mode(&mut operator_read_only, crate::permissions::Mode::ReadOnly);
        operator_read_only.resumed_from = Some(saved.id.clone());
        assert!(
            !app.apply_run_permission_mode(&mut operator_read_only, &saved.id)
                .unwrap()
        );
        app.use_permissions(&mut operator_read_only, Some(&project), None)
            .unwrap();
        assert_eq!(
            operator_read_only.permissions.as_ref().unwrap().mode,
            crate::permissions::Mode::ReadOnly
        );
    }

    #[test]
    fn a_time_limit_failure_reads_as_a_sentence_and_stays_stalled() {
        let error = anyhow::Error::new(Outcome::Stalled)
            .context("Stopped: reached the 120 s time limit for this attempt");
        assert_eq!(
            failure_text(&error),
            "Stopped: reached the 120 s time limit for this attempt"
        );
        assert_eq!(error.downcast_ref::<Outcome>(), Some(&Outcome::Stalled));
        let other = anyhow::Error::new(Outcome::DelegationIncomplete).context("left reports");
        assert_eq!(failure_text(&other), "left reports: DelegationIncomplete");
    }

    #[test]
    fn default_state_uses_rydex_for_new_installations_and_reuses_existing_legacy_state() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(default_data_dir(base.path()), base.path().join("rydex"));

        let legacy = base.path().join("rust-agent-harness");
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(default_data_dir(base.path()), legacy);

        std::fs::create_dir(base.path().join("rydex")).unwrap();
        assert_eq!(default_data_dir(base.path()), base.path().join("rydex"));
    }

    fn wait_a_millisecond() {
        let start = now_ms();
        while now_ms() <= start {
            std::thread::yield_now();
        }
    }

    /// Two connections where the default is not the one the session uses.
    fn app_with_two_connections(data: &Path) -> App {
        let app = App::open(Some(data.join("state"))).unwrap();
        let mut primary = crate::connections::Connection::new(
            "primary",
            "https://primary.example/v1",
            "primary-model",
            "low",
            None,
        )
        .unwrap();
        primary.tiers.insert("deep".into(), "primary-deep".into());
        let mut secondary = crate::connections::Connection::new(
            "secondary",
            "https://secondary.example/v1",
            "secondary-model",
            "medium",
            Some("SECONDARY_KEY"),
        )
        .unwrap();
        secondary
            .tiers
            .insert("deep".into(), "secondary-deep".into());
        let registry = crate::connections::Connections {
            default: Some("primary".into()),
            entries: vec![primary, secondary],
        };
        crate::connections::save(&app.data_dir.join("connections.json"), &registry).unwrap();
        app
    }

    fn on_secondary(options: &mut Options) {
        options.base_url = "https://secondary.example/v1".into();
        options.model = "secondary-model".into();
        options.effort = "medium".into();
        options.protocol = crate::model::Protocol::default();
        options.key_env = Some("SECONDARY_KEY".into());
        options.connection_id = Some("secondary".into());
    }

    fn route_fields(
        options: &Options,
    ) -> (
        String,
        crate::model::Protocol,
        Option<String>,
        Option<String>,
        bool,
        bool,
    ) {
        (
            options.base_url.clone(),
            options.protocol,
            options.key_env.clone(),
            options.connection_id.clone(),
            options.explicit_model,
            options.explicit_effort,
        )
    }

    #[test]
    fn select_route_changes_only_model_and_effort_on_the_active_connection() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = app_with_two_connections(data.path());
        let mut options = app.options(workspace.path().to_owned());
        on_secondary(&mut options);
        let route = route_fields(&options);

        let chosen = app
            .select_route(&mut options, Some(" deep "), None)
            .unwrap();
        assert_eq!(
            chosen,
            RouteSelection {
                model: "secondary-deep".into(),
                effort: "medium".into(),
                saved_to_session: None,
            }
        );
        assert_eq!(options.model, "secondary-deep");
        assert_eq!(route_fields(&options), route);

        let chosen = app.select_route(&mut options, None, Some("HIGH")).unwrap();
        assert_eq!(
            (chosen.model.as_str(), chosen.effort.as_str()),
            ("secondary-deep", "high")
        );
        assert_eq!(
            (options.model.as_str(), options.effort.as_str()),
            ("secondary-deep", "high")
        );

        app.select_route(&mut options, Some("vendor/literal-model:v2"), None)
            .unwrap();
        assert_eq!(options.model, "vendor/literal-model:v2");
        assert_eq!(route_fields(&options), route);

        // A connection that is no longer registered keeps the literal name.
        options.connection_id = Some("gone".into());
        app.select_route(&mut options, Some("deep"), None).unwrap();
        assert_eq!(options.model, "deep");
        assert_eq!(options.base_url, "https://secondary.example/v1");
    }

    #[test]
    fn select_route_rejects_bad_input_without_changing_options() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = app_with_two_connections(data.path());
        let mut options = app.options(workspace.path().to_owned());
        on_secondary(&mut options);
        let long_model = "m".repeat(201);
        let long_effort = "e".repeat(65);
        for (model, effort) in [
            (Some("   "), None),
            (Some("bad\u{7}model"), None),
            (Some(long_model.as_str()), None),
            (None, Some("")),
            (None, Some("very high")),
            (None, Some("-high")),
            (None, Some("hi\u{1b}gh")),
            (None, Some(long_effort.as_str())),
            (Some("deep"), Some("very high")),
        ] {
            let before = (
                options.model.clone(),
                options.effort.clone(),
                route_fields(&options),
            );
            assert!(app.select_route(&mut options, model, effort).is_err());
            assert_eq!(
                (
                    options.model.clone(),
                    options.effort.clone(),
                    route_fields(&options)
                ),
                before
            );
        }
        let error = app
            .select_route(&mut options, None, Some("very high"))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "effort must be a single word such as low, medium, high, xhigh or max"
        );
        assert!(
            app.select_route(&mut options, None, Some("x-high_2.1"))
                .is_ok()
        );
        assert_eq!(options.effort, "x-high_2.1");

        // A session that cannot be saved to leaves the options alone.
        options.resumed_from = Some("run-0-0-missing".into());
        assert!(app.select_route(&mut options, Some("other"), None).is_err());
        assert_eq!(options.model, "secondary-model");
    }

    #[test]
    fn session_route_choice_survives_reopen_until_a_newer_attempt_starts() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = app_with_two_connections(data.path());
        let mut pending = RunRecord::pending(
            workspace.path(),
            "first message",
            "secondary-model",
            "https://secondary.example/v1",
            "medium",
        );
        pending.connection_id = Some("secondary".into());
        pending.key_env = Some("SECONDARY_KEY".into());
        let (mut first, owner) = app.runs.start(pending).unwrap();
        first.status = RunStatus::Completed;
        app.runs.save(&first).unwrap();
        drop(owner);

        let mut options = app.options_for_run(&first).unwrap();
        let route = route_fields(&options);
        wait_a_millisecond();
        let chosen = app
            .select_route(&mut options, Some("deep"), Some("max"))
            .unwrap();
        assert_eq!(chosen.saved_to_session.as_deref(), Some(first.id.as_str()));
        assert_eq!(route_fields(&options), route);

        let reopened = app.options_for_run(&first).unwrap();
        assert_eq!(reopened.model, "secondary-deep");
        assert_eq!(reopened.effort, "max");
        assert_eq!(route_fields(&reopened), route);

        // An attempt started after the choice (e.g. `continue --model`) wins.
        wait_a_millisecond();
        let mut next = RunRecord::pending(
            workspace.path(),
            "second message",
            "cli-model",
            "https://secondary.example/v1",
            "low",
        );
        next.resumed_from = Some(first.id.clone());
        let (mut second, owner) = app.runs.start(next).unwrap();
        second.status = RunStatus::Completed;
        app.runs.save(&second).unwrap();
        drop(owner);
        let reopened = app.options_for_run(&second).unwrap();
        assert_eq!(
            (reopened.model.as_str(), reopened.effort.as_str()),
            ("cli-model", "low")
        );

        // A later choice made from the newest attempt is saved to the anchor.
        let mut options = app.options_for_run(&second).unwrap();
        wait_a_millisecond();
        let chosen = app.select_route(&mut options, None, Some("high")).unwrap();
        assert_eq!(chosen.saved_to_session.as_deref(), Some(first.id.as_str()));
        let reopened = app.options_for_run(&second).unwrap();
        assert_eq!(
            (reopened.model.as_str(), reopened.effort.as_str()),
            ("cli-model", "high")
        );

        // A corrupt choice never stops the session from opening.
        std::fs::write(
            app.runs
                .directory(&first.id)
                .unwrap()
                .join("model-selection.json"),
            "{not json",
        )
        .unwrap();
        let reopened = app.options_for_run(&second).unwrap();
        assert_eq!(
            (reopened.model.as_str(), reopened.effort.as_str()),
            ("cli-model", "low")
        );
    }

    #[test]
    fn legacy_sessions_without_a_session_id_keep_route_choices() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        let pending = RunRecord::pending(
            workspace.path(),
            "old session",
            "old-model",
            "http://localhost:1234",
            "low",
        );
        let (mut legacy, owner) = app.runs.start(pending).unwrap();
        legacy.session_id = None;
        legacy.status = RunStatus::Completed;
        app.runs.save(&legacy).unwrap();
        drop(owner);

        let mut options = app.options_for_run(&legacy).unwrap();
        assert_eq!(options.model, "old-model");
        wait_a_millisecond();
        let chosen = app
            .select_route(&mut options, Some("new-model"), Some("medium"))
            .unwrap();
        assert_eq!(chosen.saved_to_session.as_deref(), Some(legacy.id.as_str()));
        let reopened = app.options_for_run(&legacy).unwrap();
        assert_eq!(
            (reopened.model.as_str(), reopened.effort.as_str()),
            ("new-model", "medium")
        );
        assert_eq!(reopened.base_url, "http://localhost:1234");
    }
}
