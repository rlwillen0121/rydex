use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use serde::Serialize;
use serde_json::{Value, json};

use crate::admin::Admin;
use crate::agent::{Event, Options};
use crate::app::{App, parse_check};
use crate::run_store::{RunRecord, RunStatus};
use crate::tui;

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub(crate) enum Format {
    Text,
    Json,
    StreamJson,
}

#[derive(Copy, Clone, Default, ValueEnum)]
enum TeamChoice {
    #[default]
    Default,
    Single,
}

#[derive(Parser)]
#[command(version, about = "A lightweight Rust coding workspace")]
struct Cli {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    project: Option<String>,
    #[arg(long, global = true, value_enum, default_value = "text")]
    output_format: Format,
    #[arg(long, global = true)]
    no_color: bool,
    #[arg(short = 'p', long)]
    print: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Admin(Admin),
    #[command(flatten)]
    Library(crate::library::Library),
    /// Execute a task headlessly.
    Exec(Exec),
    /// Open the terminal workspace.
    Tui(Tui),
    /// Continue a completed run, preserving its provider and conversation.
    Resume(Resume),
    /// Register a project.
    Init {
        folder: Option<PathBuf>,
        #[command(flatten)]
        config: ProjectArgs,
    },
    /// Show the selected project and recent runs.
    Status {
        #[arg(long)]
        all_projects: bool,
    },
    /// List or inspect recorded runs.
    Runs {
        #[command(subcommand)]
        action: Runs,
    },
    /// Manage locally registered projects.
    Projects {
        #[command(subcommand)]
        action: Projects,
    },
    /// Inspect and update harness settings.
    Settings {
        #[command(subcommand)]
        action: Option<Settings>,
    },
    /// Inspect model request and token usage.
    Usage {
        #[command(subcommand)]
        action: Option<Usage>,
    },
    /// Generate a shell completion script.
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Check local state and the configured model endpoint.
    Doctor,
}

#[derive(Args, Default)]
pub struct Exec {
    #[arg(long)]
    strict_delegation: bool,
    #[arg(long, hide = true, requires = "worker_depth")]
    worker_role: Option<String>,
    #[arg(long, hide = true, requires = "worker_role", value_parser = clap::value_parser!(u8).range(1..=5))]
    worker_depth: Option<u8>,
    #[arg(long, value_enum, default_value = "default")]
    team: TeamChoice,
    #[arg(long, conflicts_with = "prompt")]
    prompt_file: Option<PathBuf>,
    #[arg(long = "image")]
    images: Vec<PathBuf>,
    #[arg(long, conflicts_with_all = ["create_project", "continue_latest"])]
    quick: bool,
    #[arg(long)]
    create_project: bool,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
    stall_timeout: Option<u64>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    effort: Option<String>,
    #[arg(long, conflicts_with = "connection")]
    base_url: Option<String>,
    #[arg(long)]
    connection: Option<String>,
    #[arg(long)]
    pub(crate) allow_edits: bool,
    #[arg(long, value_enum)]
    permission_mode: Option<crate::permissions::Mode>,
    #[arg(long)]
    check: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3600))]
    seconds: Option<u64>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=131072))]
    completion_budget: Option<u32>,
    #[arg(short = 'c', long = "continue")]
    continue_latest: bool,
    #[arg(long, conflicts_with = "max_auto_continues")]
    no_auto_continue: bool,
    #[arg(long, value_parser = clap::value_parser!(u64).range(0..=10))]
    max_auto_continues: Option<u64>,
    #[arg(long, alias = "max-cost")]
    max_budget: Option<f64>,
    #[arg(long, requires = "max_budget")]
    allow_unpriced_budget: bool,
    #[arg(short, long)]
    quiet: bool,
    #[arg(long)]
    output_last_message: Option<PathBuf>,
    prompt: Option<String>,
}

#[derive(Args, Default)]
struct Tui {
    #[arg(long, value_enum, default_value = "default")]
    team: TeamChoice,
    run: Option<String>,
    #[arg(long)]
    inline: bool,
    #[arg(long)]
    ax_screen_reader: bool,
    #[arg(long)]
    allow_edits: bool,
    #[arg(long, value_enum)]
    permission_mode: Option<crate::permissions::Mode>,
    #[arg(long)]
    check: Option<String>,
}

#[derive(Args)]
struct Resume {
    run: Option<String>,
    #[arg(long)]
    exec: bool,
    #[arg(long)]
    latest: bool,
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    #[arg(long)]
    allow_edits: bool,
    #[arg(long, value_enum)]
    permission_mode: Option<crate::permissions::Mode>,
    #[arg(long)]
    check: Option<String>,
}

#[derive(Subcommand)]
enum Runs {
    List {
        #[arg(long)]
        all_projects: bool,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        status: Option<String>,
    },
    Show {
        run: String,
        #[arg(long)]
        transcript: bool,
        #[arg(long)]
        tail: Option<usize>,
        #[arg(long)]
        logs: bool,
    },
    Model {
        run: String,
        model: Option<String>,
        #[arg(long)]
        connection: Option<String>,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum Projects {
    List,
    Show {
        selector: Option<String>,
    },
    Check {
        selector: Option<String>,
    },
    Create {
        #[arg(long, default_value = ".")]
        folder: PathBuf,
        #[command(flatten)]
        config: ProjectArgs,
    },
    Set {
        selector: Option<String>,
        #[command(flatten)]
        config: ProjectArgs,
    },
    Remove {
        selector: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Args, Default)]
struct ProjectArgs {
    #[arg(long)]
    name: Option<String>,
    #[arg(long, value_enum)]
    kind: Option<crate::projects::Kind>,
    #[arg(long)]
    client: Option<String>,
    #[arg(long)]
    brief: Option<String>,
    #[arg(long)]
    connection: Option<String>,
    #[arg(long, value_parser = clap::value_parser!(u64).range(0..=10))]
    max_auto_continues: Option<u64>,
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=5))]
    max_depth: Option<u8>,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=32))]
    max_concurrent: Option<u64>,
}

fn configure_project(
    app: &App,
    mut project: crate::projects::Project,
    args: ProjectArgs,
) -> Result<crate::projects::Project> {
    let settings = &mut project.settings;
    if let Some(kind) = args.kind {
        settings.kind = kind;
    }
    if let Some(client) = args.client {
        settings.client = (!client.is_empty()).then_some(client);
    }
    if let Some(brief) = args.brief {
        settings.brief = (!brief.is_empty()).then_some(brief);
    }
    if let Some(connection) = args.connection {
        settings.connection = if connection == "none" {
            None
        } else {
            let registry = crate::connections::load(&app.data_dir.join("connections.json"))?;
            registry.get(Some(&connection))?;
            Some(connection)
        };
    }
    if let Some(max) = args.max_auto_continues {
        settings.max_auto_continues = Some(max as usize);
    }
    if let Some(max) = args.max_depth {
        settings.max_depth = Some(max);
    }
    if let Some(max) = args.max_concurrent {
        settings.max_concurrent = Some(max as usize);
    }
    app.projects.save(project, args.name)
}

#[derive(Subcommand)]
enum Settings {
    List,
    Get { key: String },
    Set { key: String, value: String },
}

#[derive(Subcommand)]
enum Usage {
    Show,
    Run { run: String },
    Csv,
}

#[derive(Default, Serialize)]
struct UsageTotals {
    runs: usize,
    calls: u64,
    prompt_tokens: u64,
    cached_prompt_tokens: u64,
    completion_tokens: u64,
    priced_calls: usize,
    estimated_usd: f64,
}

pub async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Command::Completions { shell }) = cli.command {
        generate(
            shell,
            &mut Cli::command(),
            "rust-agent-harness",
            &mut io::stdout(),
        );
        return Ok(());
    }
    let mut app = App::open(cli.data_dir)?;
    let project = app.project(cli.project.as_deref())?;
    let workspace = project
        .as_ref()
        .map(|p| p.path.clone())
        .unwrap_or(std::env::current_dir()?);
    let project_filter = project.as_ref().map(|p| p.path.as_path());
    let format = cli.output_format;
    let default = if let Some(prompt) = cli.print {
        Command::Exec(Exec {
            prompt: Some(prompt),
            ..Default::default()
        })
    } else {
        Command::Tui(Tui::default())
    };
    match cli.command.unwrap_or(default) {
        Command::Exec(args) => {
            let project = if args.quick {
                None
            } else if args.create_project && project.is_none() {
                Some(app.projects.add(&workspace, None)?)
            } else {
                project
            };
            let workspace = if args.quick || args.worker_role.is_some() {
                std::env::current_dir()?
            } else {
                workspace
            };
            let previous = if args.continue_latest {
                Some(app.pick_run(None, Some(&workspace))?)
            } else {
                None
            };
            let mut options = previous
                .as_ref()
                .map(|run| app.options_for_run(run))
                .unwrap_or_else(|| app.options(workspace));
            options.allow_edits = args.allow_edits;
            options.images = attach_images(&args.images)?;
            options.max_budget = args.max_budget;
            options.strict_delegation = args.strict_delegation;
            options.allow_unpriced_budget = args.allow_unpriced_budget;
            if let Some(seconds) = args.stall_timeout {
                options.stall_timeout = seconds;
            }
            options.check = parse_check(args.check.as_deref())?;
            app.use_permissions(&mut options, project.as_ref(), args.permission_mode)?;
            if let Some(base_url) = &args.base_url {
                if options.base_url != *base_url {
                    options.key_env = None;
                    options.connection_id = None;
                }
                options.base_url.clone_from(base_url);
                if let Some(model) = &args.model {
                    options.model.clone_from(model);
                }
            } else if previous.is_none() || args.connection.is_some() {
                app.use_connection(
                    &mut options,
                    args.connection.as_deref().or_else(|| {
                        project
                            .as_ref()
                            .and_then(|p| p.settings.connection.as_deref())
                    }),
                    args.model.as_deref(),
                )?;
            } else if let Some(model) = &args.model {
                options.model.clone_from(model);
            }
            if let Some(maximum) = project.as_ref().and_then(|p| p.settings.max_auto_continues) {
                options.auto_continues = maximum;
            }
            if args.no_auto_continue {
                options.auto_continues = 0;
            } else if let Some(maximum) = args.max_auto_continues {
                options.auto_continues = maximum as usize;
            }
            if let Some(effort) = &args.effort {
                options.effort.clone_from(effort);
            }
            if let Some(seconds) = args.seconds {
                options.seconds = seconds;
            }
            if let Some(budget) = args.completion_budget {
                options.completion_budget = budget;
            }
            if matches!(args.team, TeamChoice::Default) {
                app.use_role(
                    &mut options,
                    project.as_ref(),
                    args.worker_role.as_deref(),
                    args.worker_depth.unwrap_or_default(),
                )?;
            }
            app.use_mcp(&mut options, project.as_ref())?;
            let prompt = read_prompt(args.prompt.as_deref(), args.prompt_file.as_deref())?;
            headless(
                &app,
                options,
                prompt,
                previous
                    .as_ref()
                    .map(|run| app.history(run))
                    .transpose()?
                    .unwrap_or_default(),
                format,
                args.quiet,
                args.output_last_message.as_deref(),
            )
            .await?;
        }
        Command::Tui(args) => {
            let saved = args
                .run
                .as_deref()
                .map(|id| app.pick_run(Some(id), project_filter))
                .transpose()?;
            let mut options = saved
                .as_ref()
                .map(|run| app.options_for_run(run))
                .unwrap_or_else(|| app.options(workspace));
            if saved.is_none() {
                app.use_connection(
                    &mut options,
                    project
                        .as_ref()
                        .and_then(|p| p.settings.connection.as_deref()),
                    None,
                )?;
            }
            options.allow_edits = args.allow_edits;
            options.check = parse_check(args.check.as_deref())?;
            app.use_permissions(&mut options, project.as_ref(), args.permission_mode)?;
            if matches!(args.team, TeamChoice::Default) {
                app.use_team(&mut options, project.as_ref())?;
            }
            app.use_mcp(&mut options, project.as_ref())?;
            let inline = args.inline || args.ax_screen_reader || app.settings.inline;
            tui::open(
                app,
                options,
                saved,
                cli.no_color || args.ax_screen_reader,
                inline,
            )
            .await?;
        }
        Command::Resume(args) => {
            let saved = app.pick_run(args.run.as_deref(), project_filter)?;
            let mut options = app.options_for_run(&saved);
            options.allow_edits = args.allow_edits;
            options.check = parse_check(args.check.as_deref())?;
            app.use_permissions(&mut options, project.as_ref(), args.permission_mode)?;
            app.use_team(&mut options, project.as_ref())?;
            app.use_mcp(&mut options, project.as_ref())?;
            if args.exec || args.prompt.is_some() || args.prompt_file.is_some() {
                let prompt = read_prompt(args.prompt.as_deref(), args.prompt_file.as_deref())?;
                let history = app.history(&saved)?;
                headless(&app, options, prompt, history, format, false, None).await?;
            } else {
                let inline = app.settings.inline;
                tui::open(app, options, Some(saved), cli.no_color, inline).await?;
            }
        }
        Command::Status { all_projects } => {
            let runs = filtered_runs(&app, project_filter, all_projects)?;
            if format == Format::Text {
                println!("{}", app.data_dir.display());
                if let Some(project) = project {
                    println!("{}", project.name);
                }
                print_runs(&runs.into_iter().take(10).collect::<Vec<_>>());
            } else {
                output(
                    format,
                    &json!({"data_dir":app.data_dir,"project":project,"runs":runs}),
                )?;
            }
        }
        Command::Runs { action } => match action {
            Runs::List {
                all_projects,
                limit,
                status,
            } => {
                let mut runs = filtered_runs(&app, project_filter, all_projects)?;
                if let Some(status) = status {
                    runs.retain(|run| label(run.status) == status);
                }
                runs.truncate(limit);
                if format == Format::Text {
                    print_runs(&runs);
                } else {
                    output(format, &runs)?;
                }
            }
            Runs::Show {
                run,
                transcript,
                tail,
                logs,
            } => {
                let run = app.pick_run(Some(&run), project_filter)?;
                let show = transcript || tail.is_some() || logs;
                let events = if show {
                    trace_rows(&app, &run)?
                } else {
                    Vec::new()
                };
                let rows = events
                    .into_iter()
                    .filter(|row| {
                        if logs {
                            row["event"] != "message"
                        } else {
                            row["event"] == "message"
                        }
                    })
                    .collect::<Vec<_>>();
                let rows = &rows[rows.len().saturating_sub(tail.unwrap_or(rows.len()))..];
                if format == Format::Text {
                    print_runs(std::slice::from_ref(&run));
                    if show {
                        for event in rows {
                            if logs {
                                println!("{event}");
                            } else if let Some(content) = event["data"]["content"].as_str() {
                                println!(
                                    "{}: {content}",
                                    event["data"]["role"].as_str().unwrap_or("message")
                                );
                            }
                        }
                    } else if let Some(answer) = run.answer {
                        println!("{answer}");
                    }
                } else {
                    output(format, &json!({"run":run,"events":rows}))?;
                }
            }
            Runs::Model {
                run,
                model,
                connection,
                yes,
            } => {
                let mut run = app.pick_run(Some(&run), project_filter)?;
                let mut options = app.options_for_run(&run);
                if model.is_some() || connection.is_some() {
                    ensure!(
                        run.status != RunStatus::Running,
                        "use resume after this run ends"
                    );
                    ensure!(yes, "use --yes to change the continuation model");
                    if connection.is_some() {
                        app.use_connection(&mut options, connection.as_deref(), model.as_deref())?;
                    } else if let Some(model) = model {
                        options.model = model;
                    }
                    let _ = crate::model::Model::new(
                        &options.base_url,
                        options.model.clone(),
                        options.effort.clone(),
                        None,
                    )?;
                    run.continuation = Some(crate::run_store::Continuation {
                        model: options.model.clone(),
                        endpoint: options.base_url.clone(),
                        effort: options.effort.clone(),
                        key_env: options.key_env,
                        connection_id: options.connection_id,
                    });
                    app.runs.save(&run)?;
                }
                output(
                    format,
                    &json!({"model":options.model,"endpoint":options.base_url,"effort":options.effort,"original_model":run.model}),
                )?;
            }
        },
        Command::Init { folder, config } => {
            let project = app
                .projects
                .add(&folder.unwrap_or(workspace), config.name.as_deref())?;
            output(format, &configure_project(&app, project, config)?)?;
        }
        Command::Projects { action } => match action {
            Projects::List => {
                let projects = app.projects.list()?;
                if format == Format::Text {
                    for project in projects {
                        println!("{}  {}", project.name, project.path.display());
                    }
                } else {
                    output(format, &projects)?;
                }
            }
            Projects::Create { folder, config } => {
                let project = app.projects.add(&folder, config.name.as_deref())?;
                output(format, &configure_project(&app, project, config)?)?;
            }
            Projects::Set { selector, config } => {
                let project = app
                    .project(selector.as_deref().or(cli.project.as_deref()))?
                    .context("no registered project")?;
                output(format, &configure_project(&app, project, config)?)?;
            }
            Projects::Show { selector } | Projects::Check { selector } => {
                let project = app
                    .project(selector.as_deref().or(cli.project.as_deref()))?
                    .context("no registered project")?;
                output(format, &project)?;
            }
            Projects::Remove { selector, yes } => {
                ensure!(yes, "use --yes to remove a project registration");
                let project = app
                    .project(Some(&selector))?
                    .context("no registered project")?;
                output(format, &app.projects.remove(&project.id)?)?;
            }
        },
        Command::Settings { action } => match action.unwrap_or(Settings::List) {
            Settings::List => output(format, &app.settings)?,
            Settings::Get { key } => {
                let values = serde_json::to_value(&app.settings)?;
                output(format, values.get(&key).context("unknown setting")?)?;
            }
            Settings::Set { key, value } => {
                app.set(&key, &value)?;
                let values = serde_json::to_value(&app.settings)?;
                output(format, &values[&key])?;
            }
        },
        Command::Usage { action } => {
            let runs = if let Some(Usage::Run { run }) = &action {
                vec![app.pick_run(Some(run), project_filter)?]
            } else {
                filtered_runs(&app, project_filter, false)?
            };
            let mut totals = UsageTotals {
                runs: runs.len(),
                ..Default::default()
            };
            for run in &runs {
                for row in trace_rows(&app, run)? {
                    if row["event"] == "usage_cost"
                        && let Some(cost) = row["data"]["estimated_usd"].as_f64()
                    {
                        totals.priced_calls += 1;
                        totals.estimated_usd += cost;
                    }
                    if row["event"] != "request_end" {
                        continue;
                    }
                    let data = &row["data"]["usage"];
                    totals.calls += 1;
                    totals.prompt_tokens += data["prompt_tokens"].as_u64().unwrap_or(0);
                    totals.cached_prompt_tokens += data["prompt_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                    totals.completion_tokens += data["completion_tokens"].as_u64().unwrap_or(0);
                }
            }
            if matches!(action, Some(Usage::Csv)) {
                println!(
                    "runs,calls,prompt_tokens,cached_prompt_tokens,completion_tokens,priced_calls,estimated_usd\n{},{},{},{},{},{},{}",
                    totals.runs,
                    totals.calls,
                    totals.prompt_tokens,
                    totals.cached_prompt_tokens,
                    totals.completion_tokens,
                    totals.priced_calls,
                    totals.estimated_usd
                );
            } else {
                output(format, &totals)?;
            }
        }
        Command::Doctor => {
            let options = app.options(workspace);
            let route = crate::model::Model::new(
                &options.base_url,
                options.model.clone(),
                options.effort,
                std::env::var("HARNESS_API_KEY").ok(),
            )?;
            let ids = route.available().await?;
            let available = ids.iter().any(|id| id == &options.model);
            output(
                format,
                &json!({"data_dir":app.data_dir,"model":options.model,"endpoint":options.base_url,"available":available}),
            )?;
            ensure!(
                available,
                "configured model isn't advertised by the endpoint"
            );
        }
        Command::Admin(command) => {
            command
                .run(&app, project.as_ref(), &workspace, format)
                .await?
        }
        Command::Library(command) => command.run(&app, project.as_ref(), format).await?,
        Command::Completions { .. } => unreachable!("completions are generated before state opens"),
    }
    Ok(())
}

async fn headless(
    app: &App,
    options: Options,
    prompt: String,
    history: Vec<Value>,
    format: Format,
    quiet: bool,
    output_last: Option<&Path>,
) -> Result<()> {
    let record = app
        .execute(
            options,
            prompt,
            history,
            async {
                let _ = tokio::signal::ctrl_c().await;
            },
            &mut |event| match event {
                Event::Text(text) if format == Format::StreamJson => {
                    println!("{}", json!({"type":"text_delta","text":text}))
                }
                Event::Plan(steps) if format == Format::StreamJson => {
                    println!("{}", json!({"type":"plan","steps":steps}));
                }
                Event::Tool { name, running, ok } if format == Format::StreamJson => println!(
                    "{}",
                    json!({"type":"tool","name":name,"running":running,"ok":ok})
                ),
                Event::Tool {
                    name,
                    running: false,
                    ..
                } if format == Format::Text && !quiet => eprintln!("tool {name}"),
                _ => {}
            },
        )
        .await?;
    if let Some(path) = output_last {
        let answer = record
            .answer
            .as_deref()
            .context("run has no final answer")?;
        writeln!(File::create_new(path)?, "{answer}")?;
    }
    match format {
        Format::Text => {
            if let Some(answer) = &record.answer {
                println!("{answer}");
            }
        }
        Format::Json => output(format, &record)?,
        Format::StreamJson => output(format, &json!({"type":"run","record":record}))?,
    }
    ensure!(
        record.status == RunStatus::Completed,
        "{}",
        record.error.as_deref().unwrap_or("run stopped")
    );
    Ok(())
}

fn attach_images(paths: &[PathBuf]) -> Result<Vec<Value>> {
    const LIMIT: usize = 5 * 1024 * 1024;
    ensure!(paths.len() <= 10, "at most ten images can be attached");
    paths.iter().map(|path| {
        let mut bytes = Vec::new();
        let file = File::open(path).with_context(|| format!("open image {}", path.display()))?;
        ensure!(file.metadata()?.is_file(), "attachment must be a regular file");
        file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= LIMIT, "image exceeds 5 MiB");
        let mime = match bytes.as_slice() {
            [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "image/png",
            [0xff, 0xd8, 0xff, ..] => "image/jpeg",
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
            [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
            _ => bail!("image must be PNG, JPEG, GIF, or WebP"),
        };
        Ok(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{}", STANDARD.encode(bytes))}}))
    }).collect()
}

fn read_prompt(prompt: Option<&str>, file: Option<&Path>) -> Result<String> {
    if let Some(path) = file
        && path != Path::new("-")
    {
        return Ok(std::fs::read_to_string(path)?);
    }
    if let Some(prompt) = prompt.filter(|value| *value != "-") {
        return Ok(prompt.to_owned());
    }
    if io::stdin().is_terminal() {
        bail!("provide a prompt or pipe it to stdin");
    }
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn filtered_runs(app: &App, project: Option<&Path>, all: bool) -> Result<Vec<RunRecord>> {
    Ok(app
        .runs
        .list()?
        .into_iter()
        .filter(|run| all || project.is_none_or(|p| p == run.project))
        .collect())
}

fn trace_rows(app: &App, run: &RunRecord) -> Result<Vec<Value>> {
    crate::trace::read(&app.runs.trace_path(&run.id)?)
}

pub(crate) fn label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Stopped => "stopped",
    }
}

fn print_runs(runs: &[RunRecord]) {
    println!("RUN  STATUS  MODEL  PROMPT");
    for run in runs {
        println!(
            "{}  {}  {}  {}",
            run.id,
            label(run.status),
            run.model,
            run.prompt.lines().next().unwrap_or("")
        );
    }
}

pub(crate) fn output<T: Serialize + ?Sized>(format: Format, value: &T) -> Result<()> {
    let text = match format {
        Format::Text => serde_json::to_string_pretty(value)?,
        Format::Json | Format::StreamJson => serde_json::to_string(value)?,
    };
    println!("{text}");
    Ok(())
}
