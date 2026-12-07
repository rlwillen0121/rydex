use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde_json::json;

use crate::app::App;
use crate::cli::{Format, output};
use crate::connections::{self, Connection};
use crate::knowledge::Store;
use crate::model::Model;
use crate::projects::Project;
use crate::team::{self, Role, Team};
use crate::worktrees;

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
    /// Configure the project's roles and team templates.
    Team {
        #[command(subcommand)]
        command: Teams,
    },
    /// Inspect, export, or import the project org chart.
    Org {
        #[command(subcommand)]
        command: Org,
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
    id: String,
    #[arg(long)]
    base_url: String,
    #[arg(long)]
    model: String,
    #[arg(long, default_value = "low")]
    effort: String,
    #[arg(long)]
    key_env: Option<String>,
}

#[derive(Subcommand)]
pub enum Connections {
    List,
    Show {
        id: Option<String>,
    },
    Test {
        id: Option<String>,
    },
    Connect(Connect),
    Update(Connect),
    SetDefault {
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
        #[arg(long, requires_all = ["model","output"])]
        input: Option<f64>,
        #[arg(long, requires = "input")]
        cached: Option<f64>,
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
    Role {
        #[command(subcommand)]
        command: Roles,
    },
    Templates {
        #[command(subcommand)]
        command: Templates,
    },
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
    #[arg(long)]
    read_only: bool,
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
pub enum Org {
    #[command(flatten)]
    Workflow(crate::org::Workflow),
    Tune(crate::tuning::Tune),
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
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    Show {
        item: String,
    },
    Upsert {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        summary: String,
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
        edge: String,
    },
    Retire {
        item: String,
    },
    Restore {
        item: String,
    },
    Remove {
        item: String,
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
    List,
    Show {
        note: String,
    },
    Add {
        title: String,
        #[arg(long)]
        text: String,
    },
    Edit {
        note: String,
        #[arg(long)]
        text: String,
    },
    Remove {
        note: String,
        #[arg(short, long)]
        yes: bool,
    },
    Plan {
        #[arg(long)]
        file: Option<PathBuf>,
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
                Worktrees::Create { branch } => output(
                    format,
                    &worktrees::create(root, &app.data_dir, &branch, "HEAD")?,
                )?,
                Worktrees::Diff { branch } => {
                    let diff = worktrees::diff(root, &branch)?;
                    if format == Format::Text {
                        println!("{diff}");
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
                let connection = if selection.is_some() || registry.default.is_some() {
                    registry.get(selection)?.clone()
                } else {
                    let options = app.options(root.to_path_buf());
                    Connection::new(
                        "default",
                        &options.base_url,
                        &options.model,
                        &options.effort,
                        None,
                    )?
                };
                match command {
                    Models::Prices {
                        model,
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
                                },
                            )?;
                        }
                        let prices = crate::prices::load(&app.data_dir)?
                            .into_iter()
                            .filter(|entry| {
                                model.as_ref().is_none_or(|name| {
                                    name == &entry.model && entry.endpoint == connection.base_url
                                })
                            })
                            .collect::<Vec<_>>();
                        output(format, &prices)?;
                    }
                    Models::List { .. } | Models::Refresh { .. } => {
                        output(
                            format,
                            &route(&app.data_dir, &connection)?.available().await?,
                        )?;
                    }
                    Models::Resolve { model, .. } => output(
                        format,
                        &json!({"model":connection.resolve(Some(&model)),"connection":connection.id}),
                    )?,
                }
            }
            Self::Team { command } => teams(app, require_project(project)?, command, format)?,
            Self::Org { command } => {
                let project = require_project(project)?;
                let mut chart = team::load(&app.data_dir, &project.id)?;
                match command {
                    Org::Show | Org::Export => output(format, &chart)?,
                    Org::Tune(args) => crate::tuning::run(app, project, args, format)?,
                    Org::Workflow(action) => crate::org::run(app, project, action, format).await?,
                    Org::Import { file, mode, yes } => {
                        confirmed(yes)?;
                        let proposed: Team = serde_json::from_reader(std::fs::File::open(file)?)?;
                        proposed.validate()?;
                        chart = merge_charts(chart, proposed, &mode)?;
                        team::save(&app.data_dir, &project.id, &chart)?;
                        output(format, &chart)?;
                    }
                }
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
        Connections::List => output(format, &registry)?,
        Connections::Show { id } => output(format, registry.get(id.as_deref())?)?,
        Connections::Test { id } => {
            let connection = registry.get(id.as_deref())?;
            let models = route(&app.data_dir, connection)?.available().await?;
            let advertised = models.iter().any(|model| model == &connection.model);
            output(
                format,
                &json!({"connection":connection.id,"advertised":advertised,"models":models}),
            )?;
            ensure!(advertised, "configured model is not advertised");
        }
        Connections::Connect(args) | Connections::Update(args) => {
            let mut connection = Connection::new(
                &args.id,
                &args.base_url,
                &args.model,
                &args.effort,
                args.key_env.as_deref(),
            )?;
            if let Ok(previous) = registry.get(Some(&args.id)) {
                connection.tiers.clone_from(&previous.tiers);
            }
            registry.upsert(connection)?;
            connections::save(&path, &registry)?;
            output(format, registry.get(Some(&args.id))?)?;
        }
        Connections::SetDefault { id } => {
            registry.get(Some(&id))?;
            registry.default = Some(id);
            connections::save(&path, &registry)?;
            output(format, &registry.default)?;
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
            dry_run,
        } => {
            let mut connection = registry.get(Some(&id))?.clone();
            if let Some(tier) = &reset {
                connection.tiers.remove(tier);
            }
            for mapping in &mappings {
                let (tier, model) = mapping.split_once('=').context("use tier=model")?;
                connection.tiers.insert(tier.into(), model.into());
            }
            registry.upsert(connection.clone())?;
            if !dry_run && (reset.is_some() || !mappings.is_empty()) {
                connections::save(&path, &registry)?;
            }
            output(format, &connection.tiers)?;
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

fn route(data: &Path, connection: &Connection) -> Result<Model> {
    Model::new(
        &connection.base_url,
        connection.model.clone(),
        connection.effort.clone(),
        connection.key(data)?,
    )
}

fn teams(app: &App, project: &Project, command: Teams, format: Format) -> Result<()> {
    let data = &app.data_dir;
    let mut chart = team::load(data, &project.id)?;
    match command {
        Teams::Roles => output(format, &chart.roles)?,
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
                let role = Role {
                    slug,
                    name,
                    reports_to: None,
                    instructions: String::new(),
                    connection: None,
                    model: None,
                    effort: None,
                    read_only: false,
                };
                let role = apply_role_flags(role, flags);
                chart.set(role.clone())?;
                team::save(data, &project.id, &chart)?;
                output(format, &role)?;
            }
            Roles::Set { role, flags } => {
                ensure!(flags.slug.is_none(), "role slug cannot be changed by set");
                let role = apply_role_flags(chart.find(&role)?.clone(), flags);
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

fn apply_role_flags(mut role: Role, flags: RoleFlags) -> Role {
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
    if flags.read_only {
        role.read_only = true;
    }
    role
}

fn knowledge(app: &App, project: &Project, command: Knowledge, format: Format) -> Result<()> {
    let mut store = Store::open(&app.data_dir, &project.id)?;
    match command {
        Knowledge::List { kind, retired } => output(
            format,
            &store
                .data
                .items
                .iter()
                .filter(|item| {
                    (retired || !item.retired)
                        && kind.as_ref().is_none_or(|kind| kind == &item.kind)
                })
                .collect::<Vec<_>>(),
        )?,
        Knowledge::Search { query, limit } => output(
            format,
            &store
                .search(&query)
                .into_iter()
                .take(limit)
                .collect::<Vec<_>>(),
        )?,
        Knowledge::Show { item } => output(format, store.lookup(&item)?)?,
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
                    "knowledge entry changed"
                );
            }
            let id = store.upsert_item(&kind, &name, &summary, aliases, facts)?;
            store.save()?;
            output(format, &id)?;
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
        Knowledge::Unlink { edge } => {
            store.unlink(&edge)?;
            store.save()?;
        }
        Knowledge::Retire { item } => {
            let id = store.lookup(&item)?.id.clone();
            store.retire_item(&id)?;
            store.save()?;
        }
        Knowledge::Restore { item } => {
            let index = store.lookup_id(&item)?;
            store.data.items[index].retired = false;
            store.save()?;
        }
        Knowledge::Remove { item, yes } => {
            confirmed(yes)?;
            let id = store.lookup(&item)?.id.clone();
            store.remove_item(&id)?;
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
    let find = |store: &Store, note: &str| -> Result<crate::knowledge::Note> {
        store
            .data
            .notes
            .iter()
            .find(|item| item.id == note || item.title == note)
            .cloned()
            .context("note not found")
    };
    match command {
        Notes::List => output(format, &store.data.notes)?,
        Notes::Show { note } => output(format, &find(&store, &note)?)?,
        Notes::Add { title, text } => {
            let id = store.upsert_note("", &title, &text)?;
            store.save()?;
            output(format, &id)?;
        }
        Notes::Edit { note, text } => {
            let note = find(&store, &note)?;
            store.upsert_note(&note.id, &note.title, &text)?;
            store.save()?;
        }
        Notes::Remove { note, yes } => {
            confirmed(yes)?;
            let id = find(&store, &note)?.id;
            store.remove_note(&id)?;
            store.save()?;
        }
        Notes::Plan { file } => {
            if let Some(file) = file {
                let lines = std::fs::read_to_string(file)?;
                store.set_plan(lines.lines().map(str::to_owned).collect());
                store.save()?;
            }
            output(format, &store.data.plan)?;
        }
    }
    Ok(())
}

fn require_project(project: Option<&Project>) -> Result<&Project> {
    project.context("register the project with init first")
}

fn confirmed(yes: bool) -> Result<()> {
    ensure!(yes, "use --yes to confirm this change");
    Ok(())
}
