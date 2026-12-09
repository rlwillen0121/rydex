use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde_json::json;

use crate::app::App;
use crate::cli::{Format, output, stdout_text};
use crate::connections::{self, Connection, Preset};
use crate::knowledge::Store;
use crate::model::{Model, Protocol};
use crate::projects::Project;
use crate::projects::StaffingMode;
use crate::team::{self, ModelTier, Role, Team};
use crate::worktrees;

fn ambient_api_key_name() -> Option<&'static str> {
    if std::env::var_os("RYDEX_API_KEY").is_some() {
        Some("RYDEX_API_KEY")
    } else if std::env::var_os("HARNESS_API_KEY").is_some() {
        Some("HARNESS_API_KEY")
    } else {
        None
    }
}

#[derive(Subcommand)]
pub enum Admin {
    /// Manage isolated Git worktrees.
    Worktrees {
        #[command(subcommand)]
        command: Worktrees,
    },
    /// Inspect and configure model connections.
    Connections {
        #[command(subcommand)]
        command: Connections,
    },
    /// List or resolve provider models.
    Models {
        #[command(subcommand)]
        command: Models,
    },
    /// Manage roles, team charts, templates, and tuning.
    Team {
        #[command(subcommand)]
        command: Teams,
    },
    #[command(hide = true)]
    Org {
        #[command(subcommand)]
        command: Chart,
    },
    /// Record and relate project knowledge.
    Knowledge {
        #[command(subcommand)]
        command: Knowledge,
    },
    /// Maintain project notes and a plan.
    Notes {
        #[command(subcommand)]
        command: Notes,
    },
}

#[derive(Subcommand)]
pub enum Worktrees {
    List,
    /// Inspect changed worker branches and fast-forward readiness for an attempt.
    Preflight {
        #[arg(value_name = "ATTEMPT_ID")]
        run_id: String,
    },
    /// Read a managed branch diff and optionally record a review verdict.
    Review {
        branch: String,
        #[arg(long = "attempt-id", alias = "run-id", requires_all = ["verdict", "summary"])]
        run_id: Option<String>,
        #[arg(long, value_enum, requires_all = ["run_id", "summary"])]
        verdict: Option<team::ReviewVerdict>,
        #[arg(long, requires_all = ["run_id", "verdict"])]
        summary: Option<String>,
    },
    Create {
        branch: String,
    },
    Diff {
        branch: String,
    },
    Merge {
        branch: String,
        #[arg(long)]
        snapshot: bool,
    },
    Discard {
        branch: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Args)]
pub struct Connect {
    id: Option<String>,
    /// Fill the endpoint and wire protocol from a first-party provider preset.
    #[arg(long, value_enum)]
    preset: Option<Preset>,
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    effort: Option<String>,
    #[arg(long, value_enum)]
    protocol: Option<Protocol>,
    #[arg(long)]
    key_env: Option<String>,
}

#[derive(Subcommand)]
pub enum Connections {
    /// Show first-party endpoint and protocol presets.
    Presets,
    List,
    Show {
        id: Option<String>,
    },
    Test {
        id: Option<String>,
    },
    /// Inspect authentication owned by the installed provider CLI.
    Status {
        #[arg(value_enum)]
        client: connections::auth::Client,
    },
    /// Sign in through the installed provider CLI. This does not configure direct API requests.
    Login {
        #[arg(value_enum)]
        client: connections::auth::Client,
        #[arg(long)]
        device_code: bool,
    },
    /// Sign out through the installed provider CLI.
    Logout {
        #[arg(value_enum)]
        client: connections::auth::Client,
        #[arg(short, long)]
        yes: bool,
    },
    Connect(Connect),
    Update(Connect),
    SetDefault {
        id: String,
    },
    /// Make a configured connection available for sessions.
    Enable {
        id: String,
    },
    /// Keep a connection configured while excluding it from new sessions.
    Disable {
        id: String,
    },
    SetSecret {
        id: String,
        #[arg(long, conflicts_with_all = ["stdin", "clear"])]
        from_env: Option<String>,
        #[arg(long, conflicts_with = "clear")]
        stdin: bool,
        #[arg(long)]
        clear: bool,
    },
    Tier {
        id: String,
        mappings: Vec<String>,
        #[arg(long)]
        reset: Option<String>,
        /// Permit mapping model IDs that the provider does not currently advertise.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Remove {
        id: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Models {
    Prices {
        model: Option<String>,
        #[arg(long)]
        connection: Option<String>,
        /// Explain why no documented provider price metadata can be refreshed for this connection.
        #[arg(long, conflicts_with_all = ["input", "cached", "output"])]
        refresh: bool,
        /// Input token rate in USD per million tokens.
        #[arg(long, requires_all = ["model","output"])]
        input: Option<f64>,
        /// Cached input token rate in USD per million tokens (defaults to --input).
        #[arg(long, requires = "input")]
        cached: Option<f64>,
        /// Output token rate in USD per million tokens.
        #[arg(long, requires = "input")]
        output: Option<f64>,
    },
    List {
        #[arg(long)]
        connection: Option<String>,
    },
    Resolve {
        model: String,
        #[arg(long)]
        connection: Option<String>,
    },
    Refresh {
        #[arg(long)]
        connection: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum Teams {
    Roles,
    /// Read model assignments and branch reviews for an attempt.
    #[command(alias = "receipts")]
    Activity {
        #[arg(value_name = "ATTEMPT")]
        run_id: String,
    },
    /// Read a role's saved messages for an attempt.
    Inbox {
        #[arg(value_name = "ATTEMPT")]
        run_id: String,
        role: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    Role {
        #[command(subcommand)]
        command: Roles,
    },
    Templates {
        #[command(subcommand)]
        command: Templates,
    },
    /// View, import, export, or propose changes to the team chart.
    Chart {
        #[command(subcommand)]
        command: Chart,
    },
    /// Tune lead instructions from session history and compare trials.
    Tune(crate::tuning::Tuning),
    Files,
}

#[derive(Args, Default)]
pub struct RoleFlags {
    #[arg(long)]
    slug: Option<String>,
    #[arg(long)]
    reports_to: Option<String>,
    #[arg(long)]
    instructions: Option<String>,
    #[arg(long)]
    connection: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    effort: Option<String>,
    /// Set a model family ceiling for automatic staffing.
    #[arg(long, value_enum)]
    tier: Option<ModelTier>,
    /// Select automatic or fixed staffing for this role.
    #[arg(long, value_enum)]
    staffing: Option<StaffingMode>,
    /// Keep automatic picks at or above this model family.
    #[arg(long, value_enum)]
    min_tier: Option<ModelTier>,
    /// Maximum reasoning effort automatic staffing may use.
    #[arg(long, value_enum)]
    max_effort: Option<team::ReasoningEffort>,
    /// Keep a role's explicitly selected model even if it is absent from the provider catalog.
    #[arg(long)]
    force_model: bool,
    #[arg(long)]
    read_only: bool,
    #[arg(long, conflicts_with = "read_only")]
    writable: bool,
}

#[derive(Subcommand)]
pub enum Roles {
    Show {
        role: String,
    },
    Add {
        name: String,
        #[command(flatten)]
        flags: RoleFlags,
    },
    Set {
        role: String,
        #[command(flatten)]
        flags: RoleFlags,
    },
    Move {
        role: String,
        #[arg(long)]
        reports_to: String,
    },
    Rm {
        role: String,
        #[arg(long)]
        reparent_to: Option<String>,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Templates {
    List,
    Save {
        #[arg(long)]
        name: String,
    },
    Apply {
        name: String,
        #[arg(long)]
        mode: Option<String>,
        #[arg(short, long)]
        yes: bool,
    },
    Remove {
        name: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Chart {
    #[command(flatten)]
    Workflow(crate::org::Workflow),
    Show,
    Export,
    Import {
        file: PathBuf,
        #[arg(long, default_value = "merge")]
        mode: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Knowledge {
    List {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        retired: bool,
        #[arg(long, value_enum)]
        origin: Option<crate::knowledge::Origin>,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        retired: bool,
    },
    Show {
        item: String,
    },
    Upsert {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long = "alias")]
        aliases: Vec<String>,
        #[arg(long = "fact")]
        facts: Vec<String>,
        #[arg(long)]
        if_updated_at: Option<u64>,
    },
    Link {
        from: String,
        relation: String,
        to: String,
        #[arg(long, default_value = "")]
        note: String,
    },
    Unlink {
        #[arg(required = true, num_args = 1..=3)]
        reference: Vec<String>,
    },
    Retire {
        #[arg(required = true, num_args = 1..=3)]
        reference: Vec<String>,
    },
    Restore {
        #[arg(required = true, num_args = 1..=3)]
        reference: Vec<String>,
    },
    Remove {
        #[arg(required = true, num_args = 1..=3)]
        reference: Vec<String>,
        #[arg(short, long)]
        yes: bool,
    },
    Clear {
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Notes {
    List {
        #[arg(long)]
        retired: bool,
    },
    Show {
        note: String,
    },
    Add {
        title_arg: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Edit {
        note: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, conflicts_with = "restore")]
        retire: bool,
        #[arg(long)]
        restore: bool,
        #[arg(long)]
        expected_updated_at: Option<u64>,
    },
    Remove {
        note: String,
        #[arg(short, long)]
        yes: bool,
    },
    Plan {
        action: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, conflicts_with = "file")]
        text: Option<String>,
        #[arg(long)]
        expected_updated_at: Option<u64>,
    },
}

impl Admin {
    pub async fn run(
        self,
        app: &App,
        project: Option<&Project>,
        root: &Path,
        format: Format,
    ) -> Result<()> {
        match self {
            Self::Worktrees { command } => match command {
                Worktrees::List => output(format, &worktrees::list(root)?)?,
                Worktrees::Preflight { run_id } => {
                    let rows = worktrees::preflight_run(root, &run_id)?;
                    if format == Format::Text {
                        if rows.is_empty() {
                            println!(
                                "No changed worker branches found for attempt {}.",
                                stdout_text(&run_id)
                            );
                        }
                        for row in rows {
                            println!(
                                "{} ({})",
                                stdout_text(&row.branch),
                                stdout_text(&row.path.display().to_string())
                            );
                            if row.can_fast_forward {
                                println!(
                                    "  Fast-forward is possible: {} commit(s) ahead of target HEAD.",
                                    row.ahead_commits
                                );
                            } else {
                                println!(
                                    "  Cannot fast-forward: target HEAD is {} commit(s) ahead of this branch.",
                                    row.behind_commits
                                );
                            }
                            if row.has_uncommitted_changes {
                                println!("  Source worktree has uncommitted or untracked files.");
                            }
                        }
                    } else {
                        output(format, &rows)?;
                    }
                }
                Worktrees::Review {
                    branch,
                    run_id,
                    verdict,
                    summary,
                } => {
                    let bundle = worktrees::review(root, &branch)?;
                    let receipt = match (run_id, verdict, summary) {
                        (None, None, None) => None,
                        (Some(run_id), Some(verdict), Some(summary)) => {
                            let project = require_project(project)?;
                            ensure!(
                                bundle
                                    .selector
                                    .starts_with(&worktrees::run_scope_prefix(&run_id)),
                                "branch is not scoped to attempt {run_id:?}"
                            );
                            Some(
                                team::Mailbox::open(&app.data_dir, &project.id, &run_id)?
                                    .record_review(
                                        &bundle.selector,
                                        verdict,
                                        &summary,
                                        &bundle.target_head,
                                        &bundle.branch_head,
                                    )?,
                            )
                        }
                        _ => anyhow::bail!(
                            "recording a review needs --attempt-id, --verdict, and --summary together"
                        ),
                    };
                    if format == Format::Text {
                        print_worktree_review(&bundle, receipt.as_ref());
                    } else {
                        output(format, &json!({"review":bundle,"receipt":receipt}))?;
                    }
                }
                Worktrees::Create { branch } => output(
                    format,
                    &worktrees::create(root, &app.data_dir, &branch, "HEAD")?,
                )?,
                Worktrees::Diff { branch } => {
                    let diff = worktrees::diff(root, &branch)?;
                    if format == Format::Text {
                        println!("{}", stdout_text(&diff));
                    } else {
                        output(format, &json!({"diff":diff}))?;
                    }
                }
                Worktrees::Merge { branch, snapshot } => {
                    output(format, &worktrees::merge(root, &branch, snapshot)?)?
                }
                Worktrees::Discard { branch, yes } => {
                    confirmed(yes)?;
                    worktrees::discard(root, &branch)?;
                    output(
                        format,
                        &json!({"removed_worktree":branch,"branch_retained":true}),
                    )?;
                }
            },
            Self::Connections { command } => connection_command(app, command, format).await?,
            Self::Models { command } => {
                let registry = connections::load(&app.data_dir.join("connections.json"))?;
                let selection = match &command {
                    Models::List { connection }
                    | Models::Refresh { connection }
                    | Models::Resolve { connection, .. }
                    | Models::Prices { connection, .. } => connection.as_deref(),
                };
                let connection = if selection.is_some()
                    || registry.default.is_some()
                    || !registry.entries.is_empty()
                {
                    registry.get(selection)?.clone()
                } else {
                    let options = app.options(root.to_path_buf());
                    let key_env = options.key_env.as_deref().or(ambient_api_key_name());
                    Connection::with_protocol(
                        "default",
                        &options.base_url,
                        &options.model,
                        &options.effort,
                        key_env,
                        options.protocol,
                    )?
                };
                match command {
                    Models::Prices {
                        model,
                        refresh,
                        input,
                        cached,
                        output: completion,
                        ..
                    } => {
                        let model = model.as_deref().map(|name| connection.resolve(Some(name)));
                        if let Some(input) = input {
                            let model = model.clone().context("choose a model")?;
                            crate::prices::set(
                                &app.data_dir,
                                crate::prices::Entry {
                                    endpoint: connection.base_url.clone(),
                                    model,
                                    rate: crate::prices::Rate {
                                        input_per_million: input,
                                        cached_per_million: cached.unwrap_or(input),
                                        output_per_million: completion
                                            .context("provide --output")?,
                                    },
                                    source: crate::prices::Source::LocalOverride,
                                    updated_at_ms: 0,
                                },
                            )?;
                        }
                        let prices = crate::prices::load(&app.data_dir)?
                            .into_iter()
                            .filter(|entry| {
                                model.as_ref().is_none_or(|name| {
                                    name == &entry.model
                                        && entry.endpoint.trim_end_matches('/')
                                            == connection.base_url.trim_end_matches('/')
                                })
                            })
                            .collect::<Vec<_>>();
                        if refresh {
                            output(
                                format,
                                &json!({
                                    "connection": connection.id,
                                    "model": model,
                                    "diagnostic": crate::prices::refresh_diagnostic(
                                        &connection.base_url,
                                        connection.protocol,
                                    ),
                                    "prices": prices,
                                }),
                            )?;
                        } else {
                            output(format, &prices)?;
                        }
                    }
                    Models::List { .. } => {
                        let cached = connections::catalog::get(&app.data_dir, &connection)?;
                        let refresh_needed =
                            cached.as_ref().is_none_or(connections::catalog::is_stale);
                        let snapshot = if !connection.enabled || !refresh_needed {
                            cached
                        } else {
                            let result = match route(&app.data_dir, &connection) {
                                Ok(model) => model.available().await,
                                Err(error) => Err(error),
                            };
                            match result {
                                Ok(models) => Some(connections::catalog::store(
                                    &app.data_dir,
                                    &connection,
                                    models,
                                )?),
                                Err(error) => {
                                    let _ = connections::catalog::record_error(
                                        &app.data_dir,
                                        &connection,
                                        &error.to_string(),
                                    );
                                    if cached.is_some() {
                                        connections::catalog::get(&app.data_dir, &connection)?
                                    } else {
                                        return Err(error);
                                    }
                                }
                            }
                        };
                        if let Some(snapshot) = snapshot {
                            output(format, &snapshot)?;
                        } else {
                            output(
                                format,
                                &json!({
                                    "connection": connection.id,
                                    "models": [],
                                    "fetched_at_ms": null,
                                    "last_error": null,
                                    "diagnostic": "No cached catalog. Enable the connection and run `models refresh` to discover models.",
                                }),
                            )?;
                        }
                    }
                    Models::Refresh { .. } => {
                        ensure!(
                            connection.enabled,
                            "connection {} is disabled; enable it before refreshing its catalog",
                            connection.id
                        );
                        let result = match route(&app.data_dir, &connection) {
                            Ok(model) => model.available().await,
                            Err(error) => Err(error),
                        };
                        let models = match result {
                            Ok(models) => models,
                            Err(error) => {
                                let _ = connections::catalog::record_error(
                                    &app.data_dir,
                                    &connection,
                                    &error.to_string(),
                                );
                                return Err(error);
                            }
                        };
                        output(
                            format,
                            &connections::catalog::store(&app.data_dir, &connection, models)?,
                        )?;
                    }
                    Models::Resolve { model, .. } => output(
                        format,
                        &json!({"model":connection.resolve(Some(&model)),"connection":connection.id}),
                    )?,
                }
            }
            Self::Team { command } => {
                teams(app, require_project(project)?, root, command, format).await?
            }
            Self::Org { command } => {
                let project = require_project(project)?;
                let chart = team::load(&app.data_dir, &project.id)?;
                team_chart(app, project, chart, command, format).await?;
            }
            Self::Knowledge { command } => {
                knowledge(app, require_project(project)?, command, format)?
            }
            Self::Notes { command } => notes(app, require_project(project)?, command, format)?,
        }
        Ok(())
    }
}

async fn connection_command(app: &App, command: Connections, format: Format) -> Result<()> {
    let path = app.data_dir.join("connections.json");
    let mut registry = connections::load(&path)?;
    match command {
        Connections::Presets => {
            let presets = [Preset::Anthropic, Preset::OpenAi, Preset::OpenAiChat]
                .into_iter()
                .map(|preset| {
                    json!({
                        "preset":preset,
                        "default_id":preset.id(),
                        "base_url":preset.base_url(),
                        "protocol":preset.protocol(),
                        "model_required":true,
                    })
                })
                .collect::<Vec<_>>();
            output(format, &presets)?;
        }
        Connections::List => output(format, &registry)?,
        Connections::Show { id } => output(format, registry.get(id.as_deref())?)?,
        Connections::Test { id } => {
            let connection = registry.get(id.as_deref())?;
            ensure!(
                connection.enabled,
                "connection {} is disabled; enable it before testing",
                connection.id
            );
            let result = match route(&app.data_dir, connection) {
                Ok(model) => model.available().await,
                Err(error) => Err(error),
            };
            let models = match result {
                Ok(models) => models,
                Err(error) => {
                    let _ = connections::catalog::record_error(
                        &app.data_dir,
                        connection,
                        &error.to_string(),
                    );
                    return Err(error);
                }
            };
            connections::catalog::store(&app.data_dir, connection, models.clone())?;
            let advertised = models.iter().any(|model| model == &connection.model);
            output(
                format,
                &json!({"connection":connection.id,"advertised":advertised,"models":models}),
            )?;
            ensure!(advertised, "configured model is not advertised");
        }
        Connections::Status { client } => {
            output(format, &connections::auth::status(client)?)?;
        }
        Connections::Login {
            client,
            device_code,
        } => {
            connections::auth::login(client, device_code)?;
            output(format, &connections::auth::status(client)?)?;
        }
        Connections::Logout { client, yes } => {
            connections::auth::logout(client, yes)?;
            output(format, &connections::auth::status(client)?)?;
        }
        Connections::Connect(args) | Connections::Update(args) => {
            let connection = configure_connection(&registry, args)?;
            let id = connection.id.clone();
            registry.upsert(connection)?;
            connections::save(&path, &registry)?;
            output(format, registry.get(Some(&id))?)?;
        }
        Connections::SetDefault { id } => {
            ensure!(
                registry.get(Some(&id))?.enabled,
                "connection {id} is disabled; enable it before making it the default"
            );
            registry.default = Some(id);
            connections::save(&path, &registry)?;
            output(format, &registry.default)?;
        }
        Connections::Enable { id } => {
            let connection = registry.set_enabled(&id, true)?.clone();
            connections::save(&path, &registry)?;
            output(
                format,
                &json!({
                    "connection": connection.id,
                    "enabled": connection.enabled,
                    "default": registry.default,
                    "credentials_preserved": true,
                    "tier_mappings_preserved": true,
                }),
            )?;
        }
        Connections::Disable { id } => {
            let connection = registry.set_enabled(&id, false)?.clone();
            connections::save(&path, &registry)?;
            output(
                format,
                &json!({
                    "connection": connection.id,
                    "enabled": connection.enabled,
                    "default": registry.default,
                    "credentials_preserved": true,
                    "tier_mappings_preserved": true,
                }),
            )?;
        }
        Connections::SetSecret {
            id,
            from_env,
            stdin,
            clear,
        } => {
            let mut connection = registry.get(Some(&id))?.clone();
            let secret = if let Some(name) = from_env {
                Some(std::env::var(name).context("credential variable is unavailable")?)
            } else if stdin {
                let mut value = String::new();
                std::io::stdin().take(32770).read_to_string(&mut value)?;
                Some(value.trim_end_matches(['\r', '\n']).to_owned())
            } else {
                ensure!(clear, "use --from-env, --stdin, or --clear");
                None
            };
            let vault = crate::vault::Vault::new(&app.data_dir);
            vault.set_connection(&id, connection.base_url.clone(), secret)?;
            connection.key_env = None;
            registry.upsert(connection)?;
            connections::save(&path, &registry)?;
            output(format, &json!({"id":id,"stored":!clear}))?;
        }
        Connections::Tier {
            id,
            mappings,
            reset,
            force,
            dry_run,
        } => {
            let mut connection = registry.get(Some(&id))?.clone();
            let parsed = parse_tier_mappings(&mappings)?;
            if let Some(tier) = &reset {
                validate_mapping_part(tier, "tier")?;
                ensure!(
                    !parsed.iter().any(|(mapping_tier, _)| mapping_tier == tier),
                    "tier {tier:?} cannot be reset and remapped in the same command"
                );
            }
            let changing = reset.is_some() || !parsed.is_empty();
            if changing {
                ensure!(
                    connection.enabled,
                    "connection {id} is disabled; enable it before changing tier mappings"
                );
            }
            if !parsed.is_empty() && !force {
                let result = match route(&app.data_dir, &connection) {
                    Ok(model) => model.available().await,
                    Err(error) => Err(error),
                };
                let available = match result {
                    Ok(models) => models,
                    Err(error) => {
                        let _ = connections::catalog::record_error(
                            &app.data_dir,
                            &connection,
                            &error.to_string(),
                        );
                        return Err(error);
                    }
                };
                connections::catalog::store(&app.data_dir, &connection, available.clone())?;
                for (_, model) in &parsed {
                    ensure!(
                        available.iter().any(|advertised| advertised == model),
                        "model {model:?} is not advertised by connection {id}; use --force to map an unlisted model. Available models ({} total, first 12 shown): {}",
                        available.len(),
                        available
                            .iter()
                            .take(12)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
            if let Some(tier) = &reset {
                connection.tiers.remove(tier);
            }
            for (tier, model) in parsed {
                connection.tiers.insert(tier, model);
            }
            if !dry_run && changing {
                registry.upsert(connection.clone())?;
                connections::save(&path, &registry)?;
            }
            output(
                format,
                &json!({
                    "connection": connection.id,
                    "enabled": connection.enabled,
                    "dry_run": dry_run,
                    "saved": !dry_run && changing,
                    "tiers": connection.tiers,
                    "validation": if force && !mappings.is_empty() { "forced" } else if !mappings.is_empty() { "provider_advertised" } else { "not_needed" },
                }),
            )?;
        }
        Connections::Remove { id, yes } => {
            confirmed(yes)?;
            let connection = registry.remove(&id)?;
            connections::save(&path, &registry)?;
            output(format, &connection.id)?;
        }
    }
    Ok(())
}

fn configure_connection(registry: &connections::Connections, args: Connect) -> Result<Connection> {
    let id = args
        .id
        .as_deref()
        .or_else(|| args.preset.map(Preset::id))
        .context("provide a connection id or --preset")?;
    let previous = registry.get(Some(id)).ok();
    let base_url = args
        .base_url
        .as_deref()
        .or_else(|| args.preset.map(Preset::base_url))
        .or_else(|| previous.map(|connection| connection.base_url.as_str()))
        .context("provide --base-url or --preset")?;
    let model = args
        .model
        .as_deref()
        .or_else(|| previous.map(|connection| connection.model.as_str()))
        .context("provide --model; presets intentionally do not pin a model")?;
    let effort = args
        .effort
        .as_deref()
        .or_else(|| previous.map(|connection| connection.effort.as_str()))
        .unwrap_or("low");
    let key_env = args
        .key_env
        .as_deref()
        .or_else(|| previous.and_then(|connection| connection.key_env.as_deref()));
    let protocol = args
        .protocol
        .or_else(|| args.preset.map(Preset::protocol))
        .or_else(|| previous.map(|connection| connection.protocol))
        .unwrap_or_default();
    let mut connection = Connection::with_protocol(id, base_url, model, effort, key_env, protocol)?;
    if let Some(previous) = previous {
        connection.tiers.clone_from(&previous.tiers);
        connection.enabled = previous.enabled;
    }
    Ok(connection)
}

fn validate_mapping_part(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 200
            && value == value.trim()
            && !value.chars().any(char::is_control),
        "{label} must be trimmed printable text no longer than 200 characters"
    );
    Ok(())
}

fn parse_tier_mappings(mappings: &[String]) -> Result<Vec<(String, String)>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut parsed = Vec::with_capacity(mappings.len());
    for mapping in mappings {
        let (tier, model) = mapping.split_once('=').context("use tier=model")?;
        validate_mapping_part(tier, "tier")?;
        validate_mapping_part(model, "model ID")?;
        ensure!(
            seen.insert(tier),
            "tier {tier:?} is mapped more than once in this command"
        );
        parsed.push((tier.to_string(), model.to_string()));
    }
    Ok(parsed)
}

fn route(data: &Path, connection: &Connection) -> Result<Model> {
    Model::with_protocol(
        &connection.base_url,
        connection.model.clone(),
        connection.effort.clone(),
        connection.key(data)?,
        connection.protocol,
    )
}

async fn team_chart(
    app: &App,
    project: &Project,
    chart: Team,
    command: Chart,
    format: Format,
) -> Result<()> {
    match command {
        Chart::Show | Chart::Export => output(format, &chart),
        Chart::Workflow(action) => crate::org::run(app, project, action, format).await,
        Chart::Import { file, mode, yes } => {
            confirmed(yes)?;
            let proposed: Team = serde_json::from_reader(std::fs::File::open(file)?)?;
            proposed.validate()?;
            let chart = merge_charts(chart, proposed, &mode)?;
            team::save(&app.data_dir, &project.id, &chart)?;
            output(format, &chart)
        }
    }
}

async fn teams(
    app: &App,
    project: &Project,
    root: &Path,
    command: Teams,
    format: Format,
) -> Result<()> {
    let data = &app.data_dir;
    let mut chart = team::load(data, &project.id)?;
    match command {
        Teams::Chart { command } => team_chart(app, project, chart, command, format).await?,
        Teams::Tune(args) => crate::tuning::run(app, project, args, format).await?,
        Teams::Roles => output(format, &chart.roles)?,
        Teams::Activity { run_id } => {
            let attempt = app.pick_run(Some(&run_id), Some(&project.path))?;
            let receipts = team::Mailbox::open(data, &project.id, &attempt.id)?.receipts()?;
            if format == Format::Text {
                if receipts.staffing.is_empty() && receipts.reviews.is_empty() {
                    println!("No team activity for attempt {}.", stdout_text(&run_id));
                }
                for receipt in &receipts.staffing {
                    println!(
                        "[{}] {} assigned to {}: {} / {} ({}) - {}",
                        receipt.sequence,
                        stdout_text(&receipt.role),
                        stdout_text(&receipt.report),
                        stdout_text(
                            &receipt
                                .tier
                                .map_or("unmapped".to_string(), |tier| tier.as_str().to_string()),
                        ),
                        stdout_text(&receipt.effort),
                        stdout_text(&receipt.source),
                        stdout_text(&receipt.note)
                    );
                }
                for receipt in &receipts.reviews {
                    println!(
                        "[{}] {}: {:?} at {}: {}",
                        receipt.sequence,
                        stdout_text(&receipt.branch),
                        receipt.verdict,
                        stdout_text(&receipt.branch_head),
                        stdout_text(&receipt.summary)
                    );
                }
            } else {
                output(format, &receipts)?;
            }
        }
        Teams::Inbox {
            run_id,
            role,
            after,
        } => {
            chart.find(&role)?;
            let inbox = team::Mailbox::open(data, &project.id, &run_id)?.inbox(&role, after)?;
            if format == Format::Text {
                if inbox.messages.is_empty() {
                    println!(
                        "No messages for {} after sequence {}.",
                        stdout_text(&role),
                        after
                    );
                }
                for message in &inbox.messages {
                    println!(
                        "[{}] {} -> {} (#{})\n{}",
                        message.created_ms,
                        stdout_text(&message.from),
                        stdout_text(&message.to),
                        message.sequence,
                        stdout_text(&message.text)
                    );
                }
                println!("Next cursor: {}", inbox.cursor);
            } else {
                output(format, &inbox)?;
            }
        }
        Teams::Files => output(
            format,
            &json!({"project":project.path,"team":data.join("teams").join(format!("{}.json",project.id))}),
        )?,
        Teams::Role { command } => match command {
            Roles::Show { role } => output(format, chart.find(&role)?)?,
            Roles::Add { name, flags } => {
                let slug = flags.slug.clone().unwrap_or_else(|| {
                    name.to_ascii_lowercase()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join("-")
                });
                ensure!(chart.find(&slug).is_err(), "role already exists");
                let role = Role::new(slug, name);
                let check_route =
                    flags.connection.is_some() || flags.model.is_some() || flags.tier.is_some();
                let force_model = flags.force_model;
                ensure!(
                    !force_model || check_route,
                    "--force-model requires --connection or --model"
                );
                let role = apply_role_flags(role, flags);
                if check_route {
                    validate_role_route(app, root, &role, force_model).await?;
                }
                chart.set(role.clone())?;
                team::save(data, &project.id, &chart)?;
                output(format, &role)?;
            }
            Roles::Set { role, flags } => {
                ensure!(flags.slug.is_none(), "role slug cannot be changed by set");
                let check_route =
                    flags.connection.is_some() || flags.model.is_some() || flags.tier.is_some();
                let force_model = flags.force_model;
                ensure!(
                    !force_model || check_route,
                    "--force-model requires --connection or --model"
                );
                let role = apply_role_flags(chart.find(&role)?.clone(), flags);
                if check_route {
                    validate_role_route(app, root, &role, force_model).await?;
                }
                chart.set(role.clone())?;
                team::save(data, &project.id, &chart)?;
                output(format, &role)?;
            }
            Roles::Move { role, reports_to } => {
                let mut role = chart.find(&role)?.clone();
                role.reports_to = Some(reports_to);
                chart.set(role.clone())?;
                team::save(data, &project.id, &chart)?;
                output(format, &role)?;
            }
            Roles::Rm {
                role,
                reparent_to,
                yes,
            } => {
                confirmed(yes)?;
                chart.remove(&role, reparent_to.as_deref())?;
                team::save(data, &project.id, &chart)?;
                output(format, &chart)?;
            }
        },
        Teams::Templates { command } => match command {
            Templates::List => output(format, &team::list_templates(data)?)?,
            Templates::Save { name } => {
                team::save_template(data, &name, &chart)?;
                output(format, &name)?;
            }
            Templates::Apply { name, mode, yes } => {
                confirmed(yes)?;
                chart = merge_charts(
                    chart,
                    team::load_template(data, &name)?,
                    mode.as_deref().unwrap_or("replace"),
                )?;
                team::save(data, &project.id, &chart)?;
                output(format, &chart)?;
            }
            Templates::Remove { name, yes } => {
                confirmed(yes)?;
                team::remove_template(data, &name)?;
                output(format, &name)?;
            }
        },
    }
    Ok(())
}

async fn validate_role_route(app: &App, root: &Path, role: &Role, force_model: bool) -> Result<()> {
    let registry = connections::load(&app.data_dir.join("connections.json"))?;
    let connection = if role.connection.is_some() || registry.default.is_some() {
        registry.get(role.connection.as_deref())?.clone()
    } else {
        let options = app.options(root.to_path_buf());
        let key_env = options.key_env.as_deref().or(ambient_api_key_name());
        Connection::with_protocol(
            "default",
            &options.base_url,
            &options.model,
            &options.effort,
            key_env,
            options.protocol,
        )?
    };
    if let Some(model) = role.model.as_deref() {
        let resolved = connection.resolve(Some(model));
        if !force_model {
            let models = route(&app.data_dir, &connection)?.available().await?;
            ensure!(
                models.iter().any(|id| id == &resolved),
                "role model {resolved:?} is not advertised by connection {}; use --force-model to keep an unlisted model",
                connection.id
            );
        }
    }
    if let Some(tier) = role.tier {
        ensure!(
            connection.tiers.contains_key(tier.as_str()),
            "role tier {} has no model mapping on connection {}; configure it with connections tier",
            tier.as_str(),
            connection.id
        );
    }
    Ok(())
}

pub(crate) fn merge_charts(mut original: Team, incoming: Team, mode: &str) -> Result<Team> {
    ensure!(matches!(mode, "replace" | "merge"), "use replace or merge");
    if mode == "replace" {
        return Ok(incoming);
    }
    original.roles.retain(|role| {
        !incoming
            .roles
            .iter()
            .any(|replacement| role.slug == replacement.slug)
    });
    original.roles.extend(incoming.roles);
    original.validate()?;
    Ok(original)
}

fn print_worktree_review(review: &worktrees::BranchReview, receipt: Option<&team::ReviewReceipt>) {
    println!(
        "{} ({})",
        stdout_text(&review.branch),
        stdout_text(&review.path.display().to_string())
    );
    println!("Target HEAD: {}", stdout_text(&review.target_head));
    println!("Branch HEAD: {}", stdout_text(&review.branch_head));
    println!(
        "Commits: {} ahead, {} behind; fast-forward: {}",
        review.ahead_commits,
        review.behind_commits,
        if review.can_fast_forward { "yes" } else { "no" }
    );
    println!(
        "Working tree changes: {}",
        if review.has_uncommitted_changes {
            "yes"
        } else {
            "no"
        }
    );
    if review.needs_review {
        println!(
            "Review flags: {}",
            stdout_text(&review.risk_reasons.join("; "))
        );
    } else {
        println!("Review flags: none detected by the local path and diff-size checks");
    }
    println!("{}", stdout_text(&review.patch));
    if !review.untracked_files.is_empty() {
        println!("Untracked files (inspect directly in the isolated worktree):");
        for path in &review.untracked_files {
            println!("  {}", stdout_text(path));
        }
    }
    if let Some(receipt) = receipt {
        println!(
            "Recorded review #{}: {:?} at {}",
            receipt.sequence,
            receipt.verdict,
            stdout_text(&receipt.branch_head)
        );
    }
}

fn apply_role_flags(mut role: Role, flags: RoleFlags) -> Role {
    let _force_model = flags.force_model;
    if flags.reports_to.is_some() {
        role.reports_to = flags.reports_to;
    }
    if let Some(instructions) = flags.instructions {
        role.instructions = instructions;
    }
    if flags.connection.is_some() {
        role.connection = flags.connection;
    }
    if flags.model.is_some() {
        role.model = flags.model;
    }
    if flags.effort.is_some() {
        role.effort = flags.effort;
    }
    if let Some(tier) = flags.tier {
        role.tier = Some(tier);
    }
    if flags.staffing.is_some() || flags.min_tier.is_some() || flags.max_effort.is_some() {
        let mut staffing = role.staffing.clone().unwrap_or_default();
        if let Some(mode) = flags.staffing {
            staffing.mode = mode;
        }
        if let Some(min_tier) = flags.min_tier {
            staffing.min_tier = Some(min_tier);
        }
        if let Some(max_effort) = flags.max_effort {
            staffing.max_effort = Some(max_effort.as_str().to_string());
        }
        role.staffing = Some(staffing);
    }
    if flags.read_only {
        role.read_only = true;
    } else if flags.writable {
        role.read_only = false;
    }
    role
}

fn knowledge(app: &App, project: &Project, command: Knowledge, format: Format) -> Result<()> {
    let mut store = Store::open(&app.data_dir, &project.id)?;
    ensure!(
        project.settings.kind == crate::projects::Kind::Engagement,
        "knowledge is available for engagement projects"
    );
    match command {
        Knowledge::List {
            kind,
            retired,
            origin,
        } => {
            let kind = kind
                .map(|kind| crate::knowledge::normalize_knowledge_key(&kind))
                .transpose()?;
            output(
                format,
                &store
                    .data
                    .items
                    .iter()
                    .filter(|item| {
                        (retired || !item.retired)
                            && kind.as_ref().is_none_or(|kind| kind == &item.kind)
                            && origin.is_none_or(|origin| origin == item.source.by)
                    })
                    .collect::<Vec<_>>(),
            )?;
        }
        Knowledge::Search {
            query,
            limit,
            kind,
            retired,
        } => {
            ensure!(
                (1..=crate::knowledge::KNOWLEDGE_SEARCH_LIMIT).contains(&limit),
                "limit must be from 1 to {}",
                crate::knowledge::KNOWLEDGE_SEARCH_LIMIT
            );
            let kind = kind
                .map(|kind| crate::knowledge::normalize_knowledge_key(&kind))
                .transpose()?;
            let hits = store.search_filtered(&query, kind.as_deref(), retired, limit);
            let hits = hits.into_iter().map(|node| {
                let edge_count = store.data.edges.iter().filter(|edge| !edge.retired && (edge.from == node.id || edge.to == node.id)).count();
                json!({"node":node,"nameHit": query.split_whitespace().any(|term| node.name.to_lowercase().contains(&term.to_lowercase()) || node.aliases.iter().any(|alias| alias.to_lowercase().contains(&term.to_lowercase()))),"edgeCount":edge_count})
            }).collect::<Vec<_>>();
            output(format, &json!({"query":query,"hits":hits}))?;
        }
        Knowledge::Show { item } => {
            let node = store.lookup(&item)?;
            let edges = store
                .data
                .edges
                .iter()
                .filter(|edge| edge.from == node.id || edge.to == node.id)
                .collect::<Vec<_>>();
            output(format, &json!({"node":node,"edges":edges}))?;
        }
        Knowledge::Upsert {
            kind,
            name,
            summary,
            aliases,
            facts,
            if_updated_at,
        } => {
            if let Some(epoch) = if_updated_at {
                ensure!(
                    store.lookup(&name)?.updated_ms == epoch,
                    "item changed since it was read; read it again"
                );
            }
            let id = store.upsert_node(&kind, &name, summary.as_deref(), aliases, facts)?;
            store.save()?;
            output(
                format,
                &json!({"id":id,"node":store.lookup_id(&id).map(|index| &store.data.items[index])?}),
            )?;
        }
        Knowledge::Link {
            from,
            relation,
            to,
            note,
        } => {
            let from = store.lookup(&from)?.id.clone();
            let to = store.lookup(&to)?.id.clone();
            let id = store.link(&from, &to, &relation, &note)?;
            store.save()?;
            output(format, &id)?;
        }
        Knowledge::Unlink { reference } => {
            let edge = find_knowledge_edge(&store, &reference)?.clone();
            store.unlink(&edge.id)?;
            store.save()?;
        }
        Knowledge::Retire { reference } => {
            set_knowledge_retired(&mut store, &reference, true)?;
            store.save()?;
        }
        Knowledge::Restore { reference } => {
            set_knowledge_retired(&mut store, &reference, false)?;
            store.save()?;
        }
        Knowledge::Remove { reference, yes } => {
            confirmed(yes)?;
            if reference.len() == 3 || reference.first().is_some_and(|r| r.starts_with("ke_")) {
                let edge = find_knowledge_edge(&store, &reference)?.clone();
                store.unlink(&edge.id)?;
            } else {
                ensure!(
                    !reference.first().is_some_and(|r| r.starts_with("kf_")),
                    "remove takes a node or relation; retire a fact instead"
                );
                let id = store
                    .lookup(
                        reference
                            .first()
                            .context("name the item or relation to remove")?,
                    )?
                    .id
                    .clone();
                store.remove_item(&id)?;
            }
            store.save()?;
        }
        Knowledge::Clear { yes } => {
            confirmed(yes)?;
            store.data.items.clear();
            store.data.edges.clear();
            store.save()?;
        }
    }
    Ok(())
}

fn notes(app: &App, project: &Project, command: Notes, format: Format) -> Result<()> {
    let mut store = Store::open(&app.data_dir, &project.id)?;
    ensure!(
        project.settings.kind == crate::projects::Kind::Engagement,
        "notes are available for engagement projects"
    );
    match command {
        Notes::List { retired } => {
            let mut notes = store
                .data
                .notes
                .iter()
                .filter(|note| retired || !note.retired)
                .collect::<Vec<_>>();
            notes.sort_by_key(|note| note.created_at);
            let rows = notes.iter().map(|note| json!({"id":note.id,"title":note.title,"excerpt":note.excerpt,"createdAt":note.created_at,"updatedAt":note.updated_ms,"chars":note.chars,"source":note.source,"recordedBy":note.recorded_by,"updatedBy":note.updated_by,"retired":note.retired})).collect::<Vec<_>>();
            output(format, &rows)?;
        }
        Notes::Show { note } => {
            let note = store.note(&note)?;
            output(format, &json!({"note":note}))?;
        }
        Notes::Add {
            title_arg,
            title,
            text,
            file,
        } => {
            ensure!(
                title.is_none() || title_arg.is_none(),
                "give the note title once, either positionally or with --title"
            );
            let title = title
                .or(title_arg)
                .context("notes add needs --title <title>")?;
            let text = note_text(file, text)?.context("notes add needs --text or --file")?;
            let id = store.save_note(None, &title, &text, None, None)?;
            store.save()?;
            output(format, &json!({"id":id,"note":store.note(&id)?}))?;
        }
        Notes::Edit {
            note,
            title,
            text,
            file,
            retire,
            restore,
            expected_updated_at,
        } => {
            ensure!(!(retire && restore), "use either --retire or --restore");
            let body = note_text(file, text)?;
            ensure!(
                title.is_some() || body.is_some() || retire || restore,
                "nothing to change; set --title, --text, --file, --retire, or --restore"
            );
            let existing = store.note(&note)?.clone();
            let expected = expected_updated_at.unwrap_or(existing.updated_ms);
            ensure!(
                existing.updated_ms == expected,
                "note changed since it was read; read it again"
            );
            let id = store.save_note(
                Some(&existing.id),
                title.as_deref().unwrap_or(&existing.title),
                body.as_deref().unwrap_or(&existing.text),
                if retire {
                    Some(true)
                } else if restore {
                    Some(false)
                } else {
                    None
                },
                Some(expected),
            )?;
            store.save()?;
            output(format, &json!({"id":id,"note":store.note(&id)?}))?;
        }
        Notes::Remove { note, yes } => {
            confirmed(yes)?;
            let id = store.note(&note)?.id.clone();
            store.remove_note(&id)?;
            store.save()?;
            output(format, &json!({"removed":id}))?;
        }
        Notes::Plan {
            action,
            file,
            text,
            expected_updated_at,
        } => {
            let action = action.as_deref().unwrap_or("show");
            ensure!(
                matches!(action, "show" | "set"),
                "use notes plan [show|set]"
            );
            if action == "set" || file.is_some() || text.is_some() {
                let body =
                    note_text(file, text)?.context("notes plan set needs --text or --file")?;
                if let Some(expected) = expected_updated_at {
                    ensure!(
                        store.data.plan_updated_at == Some(expected),
                        "plan changed since it was read; read it again"
                    );
                }
                store.set_plan_text(&body, expected_updated_at)?;
                store.save()?;
            }
            output(
                format,
                &json!({"text":store.data.plan.join("\n"),"updatedAt":store.data.plan_updated_at}),
            )?;
        }
    }
    Ok(())
}

fn note_text(file: Option<PathBuf>, text: Option<String>) -> Result<Option<String>> {
    ensure!(
        file.is_none() || text.is_none(),
        "give either --text or --file, not both"
    );
    let Some(file) = file else {
        return Ok(text);
    };
    let max_bytes = crate::knowledge::NOTE_MAX_CHARS * 4;
    let value = if file.as_os_str() == std::ffi::OsStr::new("-") {
        ensure!(
            !std::io::IsTerminal::is_terminal(&std::io::stdin()),
            "--file - reads stdin, but stdin is a terminal; pipe the note text in"
        );
        let mut value = String::new();
        std::io::stdin()
            .take((max_bytes + 1) as u64)
            .read_to_string(&mut value)?;
        ensure!(
            value.len() <= max_bytes,
            "note input is larger than {} characters",
            crate::knowledge::NOTE_MAX_CHARS
        );
        value
    } else {
        let metadata = std::fs::metadata(&file)
            .with_context(|| format!("read note file {}", file.display()))?;
        ensure!(metadata.is_file(), "{} is not a file", file.display());
        ensure!(
            metadata.len() <= max_bytes as u64,
            "note file is larger than {} characters",
            crate::knowledge::NOTE_MAX_CHARS
        );
        std::fs::read_to_string(file)?
    };
    ensure!(
        value.chars().count() <= crate::knowledge::NOTE_MAX_CHARS,
        "note input is larger than {} characters",
        crate::knowledge::NOTE_MAX_CHARS
    );
    Ok(Some(value))
}

fn find_knowledge_edge<'a>(
    store: &'a Store,
    refs: &[String],
) -> Result<&'a crate::knowledge::Edge> {
    match refs {
        [edge_id] => store
            .data
            .edges
            .iter()
            .find(|edge| edge.id == *edge_id)
            .context("relation not found"),
        [from, relation, to] => store.edge_by_triple(from, relation, to),
        _ => anyhow::bail!("give a relation id or <from> <relation> <to>"),
    }
}

fn set_knowledge_retired(store: &mut Store, refs: &[String], retired: bool) -> Result<()> {
    if refs.len() == 3
        || refs
            .first()
            .is_some_and(|reference| reference.starts_with("ke_"))
    {
        let edge = find_knowledge_edge(store, refs)?.clone();
        let changed = store
            .data
            .edges
            .iter_mut()
            .find(|candidate| candidate.id == edge.id)
            .context("relation not found")?;
        changed.retired = retired;
        return Ok(());
    }
    let reference = refs
        .first()
        .context("name the item, fact, or relation to update")?;
    if reference.starts_with("kf_") {
        for item in &mut store.data.items {
            if let Some(fact) = item.facts.iter_mut().find(|fact| fact.id == *reference) {
                fact.retired = retired;
                item.updated_ms = crate::knowledge::current_time_ms();
                item.updated_by = Some(crate::knowledge::Source {
                    by: crate::knowledge::Origin::User,
                    at: item.updated_ms,
                    ..crate::knowledge::Source::default()
                });
                return Ok(());
            }
        }
        anyhow::bail!("fact not found")
    }
    let id = store.lookup(reference)?.id.clone();
    if retired {
        store.retire_item(&id)
    } else {
        store.restore_item(&id)
    }
}

fn require_project(project: Option<&Project>) -> Result<&Project> {
    project.context("register the project with init first")
}

fn confirmed(yes: bool) -> Result<()> {
    ensure!(yes, "use --yes to confirm this change");
    Ok(())
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    fn args(id: Option<&str>, preset: Option<Preset>, model: Option<&str>) -> Connect {
        Connect {
            id: id.map(str::to_owned),
            preset,
            base_url: None,
            model: model.map(str::to_owned),
            effort: None,
            protocol: None,
            key_env: None,
        }
    }

    #[test]
    fn preset_connection_uses_provider_protocol_and_requires_explicit_model() {
        let registry = connections::Connections::default();
        let connection = configure_connection(
            &registry,
            args(None, Some(Preset::Anthropic), Some("claude-model")),
        )
        .unwrap();
        assert_eq!(connection.id, "anthropic");
        assert_eq!(connection.base_url, "https://api.anthropic.com/v1");
        assert_eq!(connection.protocol, Protocol::AnthropicMessages);
        assert!(configure_connection(&registry, args(None, Some(Preset::OpenAi), None)).is_err());
    }

    #[test]
    fn partial_update_preserves_protocol_tiers_and_key_reference() {
        let mut registry = connections::Connections::default();
        let mut existing = Connection::with_protocol(
            "custom",
            "https://api.example.com/v1",
            "model-a",
            "medium",
            Some("MODEL_API_KEY"),
            Protocol::OpenAiResponses,
        )
        .unwrap();
        existing.tiers.insert("fast".into(), "model-fast".into());
        existing.enabled = false;
        registry.upsert(existing).unwrap();

        let updated = configure_connection(&registry, args(Some("custom"), None, None)).unwrap();
        assert_eq!(updated.protocol, Protocol::OpenAiResponses);
        assert_eq!(updated.effort, "medium");
        assert_eq!(updated.key_env.as_deref(), Some("MODEL_API_KEY"));
        assert_eq!(
            updated.tiers.get("fast").map(String::as_str),
            Some("model-fast")
        );
        assert!(!updated.enabled);
    }

    #[test]
    fn tier_mapping_parser_rejects_ambiguous_or_untrimmed_input() {
        assert_eq!(
            parse_tier_mappings(&["fast=model-a".into()]).unwrap(),
            [("fast".into(), "model-a".into())]
        );
        assert!(parse_tier_mappings(&["fast=model-a".into(), "fast=model-b".into()]).is_err());
        assert!(parse_tier_mappings(&[" fast=model-a".into()]).is_err());
        assert!(parse_tier_mappings(&["deep=".into()]).is_err());
    }
}
