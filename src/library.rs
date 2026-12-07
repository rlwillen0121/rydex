use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::app::App;
use crate::cli::{Format, output};
use crate::mcp::{self, Registry, Server};
use crate::outputs;
use crate::permissions::{Effect, Mode, Permissions, Rule};
use crate::projects::Project;
use crate::skills::{Skill, SkillStore};
use crate::team::{self, Team};

#[derive(Subcommand)]
pub enum Library {
    /// Inspect persistent permission settings.
    Permissions {
        #[command(subcommand)]
        command: Policies,
    },
    /// Configure and test MCP servers.
    Mcp {
        #[command(subcommand)]
        command: Mcp,
    },
    /// Manage project and library skills.
    Skills {
        #[command(subcommand)]
        command: Skills,
    },
    /// Inspect and annotate versioned workspace outputs.
    Outputs {
        #[command(subcommand)]
        command: Option<Outputs>,
    },
    /// Export or import a portable library kit.
    Kit {
        #[command(subcommand)]
        command: Kit,
    },
    /// Inspect credential references.
    Secrets {
        #[command(subcommand)]
        command: Secrets,
    },
}

#[derive(Subcommand)]
pub enum Policies {
    List,
    Mode {
        #[arg(value_enum)]
        mode: Option<Mode>,
    },
    Add {
        rule: String,
    },
    Remove {
        rule: String,
    },
    Folders {
        #[command(subcommand)]
        command: Folders,
    },
    Reference {
        #[command(subcommand)]
        command: Folders,
    },
}

#[derive(Subcommand)]
pub enum Folders {
    List,
    Add { path: PathBuf },
    Remove { path: PathBuf },
}

#[derive(Subcommand)]
pub enum Mcp {
    List,
    Show {
        name: String,
    },
    Add(McpAdd),
    Update {
        name: String,
        #[arg(long = "role")]
        roles: Vec<String>,
        #[arg(long)]
        all_roles: bool,
    },
    Remove {
        name: String,
        #[arg(short, long)]
        yes: bool,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Test {
        name: String,
    },
    SetSecret {
        name: String,
        key: String,
        #[arg(long)]
        from_env: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    Link {
        name: String,
    },
    Promote {
        name: String,
    },
    Copy {
        name: String,
        #[arg(long)]
        as_name: String,
    },
    Library {
        #[command(subcommand)]
        command: McpLibrary,
    },
}

#[derive(Subcommand)]
pub enum McpLibrary {
    List,
    Show {
        name: String,
    },
    Add(McpAdd),
    Remove {
        name: String,
        #[arg(short, long)]
        yes: bool,
    },
    Test {
        name: String,
    },
}

#[derive(Args)]
pub struct McpAdd {
    name: String,
    #[arg(long, conflicts_with = "url")]
    command: Option<String>,
    #[arg(long)]
    url: Option<String>,
    #[arg(long = "arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long = "role")]
    roles: Vec<String>,
}

#[derive(Subcommand)]
pub enum Skills {
    List,
    Show {
        skill: String,
    },
    Create(SkillArgs),
    Update {
        skill: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, conflicts_with = "text")]
        file: Option<PathBuf>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
        #[arg(long = "role")]
        roles: Vec<String>,
    },
    Remove {
        skill: String,
        #[arg(short, long)]
        yes: bool,
    },
    Import {
        file: PathBuf,
    },
    Link {
        skill: String,
    },
    Promote {
        skill: String,
    },
    Library {
        #[command(subcommand)]
        command: SkillLibrary,
    },
}

#[derive(Args)]
pub struct SkillArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    description: String,
    #[arg(long, conflicts_with = "text")]
    file: Option<PathBuf>,
    #[arg(long)]
    text: Option<String>,
    #[arg(long = "role")]
    roles: Vec<String>,
}

#[derive(Subcommand)]
pub enum SkillLibrary {
    List,
    Show {
        skill: String,
    },
    Add {
        folder: PathBuf,
    },
    Create(SkillArgs),
    Remove {
        skill: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Outputs {
    Revise {
        output: String,
        instruction: String,
        #[arg(long, conflicts_with = "new")]
        run: Option<String>,
        #[arg(long)]
        new: bool,
    },
    List {
        #[arg(long)]
        run: Option<String>,
    },
    Show {
        output: String,
        #[arg(long)]
        version: Option<usize>,
    },
    Register {
        file: PathBuf,
        #[arg(long)]
        run: String,
    },
    Note {
        output: String,
        text: String,
        #[arg(long)]
        version: Option<usize>,
    },
}

#[derive(Subcommand)]
pub enum Kit {
    Export {
        file: PathBuf,
        #[arg(long)]
        force: bool,
    },
    Import {
        file: PathBuf,
        #[arg(long, default_value = "add")]
        action: String,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Secrets {
    Init {
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long, requires = "key_file")]
        import: bool,
    },
    Reset {
        #[arg(short, long)]
        yes: bool,
    },
    Undelete {
        key: String,
    },
    KeepRemoved {
        keys: Vec<String>,
        #[arg(short, long)]
        yes: bool,
    },
    Status {
        #[arg(long)]
        probe: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct Pack {
    schema: u8,
    skills: Vec<Skill>,
    servers: Vec<Server>,
    templates: Vec<(String, Team)>,
}

impl Library {
    pub async fn run(self, app: &App, project: Option<&Project>, format: Format) -> Result<()> {
        match self {
            Self::Permissions { command } => policies(app, required(project)?, command, format)?,
            Self::Skills {
                command: Skills::Library { command },
            } => skill_library(app, command, format)?,
            Self::Skills { command } => skills(app, required(project)?, command, format)?,
            Self::Mcp {
                command: Mcp::Library { command },
            } => {
                let command = match command {
                    McpLibrary::List => Mcp::List,
                    McpLibrary::Show { name } => Mcp::Show { name },
                    McpLibrary::Add(args) => Mcp::Add(args),
                    McpLibrary::Remove { name, yes } => Mcp::Remove { name, yes },
                    McpLibrary::Test { name } => Mcp::Test { name },
                };
                mcp_commands(app, None, command, format).await?;
            }
            Self::Mcp { command } => {
                mcp_commands(app, Some(&required(project)?.id), command, format).await?
            }
            Self::Outputs { command } => {
                outputs_command(
                    app,
                    required(project)?,
                    command.unwrap_or(Outputs::List { run: None }),
                    format,
                )
                .await?
            }
            Self::Kit { command } => kit(app, command, format)?,
            Self::Secrets { command } => {
                let vault = crate::vault::Vault::new(&app.data_dir);
                match command {
                    Secrets::Status { probe } => output(format, &vault.status(probe)?)?,
                    Secrets::Init { key_file, import } => {
                        output(format, &vault.init(key_file, import)?)?
                    }
                    Secrets::Reset { yes } => {
                        ensure!(
                            yes,
                            "use --yes to move active credentials to the removed vault"
                        );
                        vault.reset()?;
                        output(format, &vault.status(true)?)?;
                    }
                    Secrets::Undelete { key } => {
                        vault.undelete(&key)?;
                        output(format, &vault.status(true)?)?;
                    }
                    Secrets::KeepRemoved { keys, yes } => {
                        ensure!(yes, "use --yes to discard removed credentials");
                        vault.purge_removed(&keys)?;
                        output(format, &vault.status(true)?)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn policies(app: &App, project: &Project, command: Policies, format: Format) -> Result<()> {
    let mut state = Permissions::load(&app.data_dir, &project.id)?;
    match command {
        Policies::List => output(format, &state)?,
        Policies::Mode { mode } => {
            if let Some(mode) = mode {
                state.mode = mode;
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &state.mode)?;
        }
        Policies::Add { rule: text } => {
            let entry = rule(&text)?;
            if !state.rules.contains(&entry) {
                state.rules.push(entry.clone());
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &entry)?;
        }
        Policies::Remove { rule: text } => {
            let entry = rule(&text)?;
            let count = state.rules.len();
            state.rules.retain(|rule| rule != &entry);
            ensure!(state.rules.len() < count, "rule not found");
            state.save(&app.data_dir, &project.id)?;
            output(format, &entry)?;
        }
        Policies::Folders { command } => {
            if change_folders(&mut state.folders, command)? {
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &state.folders)?;
        }
        Policies::Reference { command } => {
            if change_folders(&mut state.references, command)? {
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &state.references)?;
        }
    }
    Ok(())
}

fn change_folders(folders: &mut Vec<PathBuf>, command: Folders) -> Result<bool> {
    match command {
        Folders::List => return Ok(false),
        Folders::Add { path } => {
            let path = path.canonicalize()?;
            ensure!(path.is_dir(), "path must be a directory");
            if !folders.contains(&path) {
                folders.push(path);
            }
        }
        Folders::Remove { path } => {
            let path = path.canonicalize().unwrap_or(path);
            let count = folders.len();
            folders.retain(|folder| folder != &path);
            ensure!(folders.len() < count, "folder is not registered");
        }
    }
    Ok(true)
}

fn rule(text: &str) -> Result<Rule> {
    let (effect, target) = text
        .split_once(':')
        .context("use allow:tool[:prefix] or deny:tool[:prefix]")?;
    let (tool, prefix) = target
        .split_once(':')
        .map_or((target, None), |(tool, prefix)| (tool, Some(prefix)));
    let effect = match effect {
        "allow" => Effect::Allow,
        "deny" => Effect::Deny,
        _ => anyhow::bail!("use allow or deny"),
    };
    ensure!(!tool.is_empty(), "tool name is required");
    Ok(Rule::new(effect, tool, prefix))
}

async fn mcp_commands(
    app: &App,
    project: Option<&str>,
    command: Mcp,
    format: Format,
) -> Result<()> {
    let mut registry = Registry::load(&app.data_dir, project)?;
    match command {
        Mcp::List => output(format, &registry.entries)?,
        Mcp::Show { name } => output(format, registry.get(&name).context("unknown MCP server")?)?,
        Mcp::Test { name } => {
            let tools = mcp::probe(registry.get(&name).context("unknown MCP server")?).await?;
            output(format, &json!({"server":name,"tools":tools}))?;
        }
        Mcp::Add(args) => {
            let mut server = Server::new(args.name);
            server.command = args.command;
            server.url = args.url;
            server.args = args.args;
            server.roles = args.roles;
            registry.upsert(server.clone())?;
            registry.save(&app.data_dir, project)?;
            output(format, &server)?;
        }
        Mcp::Remove { name, yes } => {
            ensure!(yes, "use --yes to remove the server");
            registry.remove(&name).context("unknown MCP server")?;
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Enable { name } => {
            registry
                .get_mut(&name)
                .context("unknown MCP server")?
                .enabled = true;
            registry.save(&app.data_dir, project)?;
            output(format, &json!({"server":name,"updated":true}))?;
        }
        Mcp::Disable { name } => {
            registry
                .get_mut(&name)
                .context("unknown MCP server")?
                .enabled = false;
            registry.save(&app.data_dir, project)?;
            output(format, &json!({"server":name,"updated":true}))?;
        }
        Mcp::Update {
            name,
            roles,
            all_roles,
        } => {
            registry.get_mut(&name).context("unknown MCP server")?.roles =
                if all_roles { Vec::new() } else { roles };
            registry.save(&app.data_dir, project)?;
            output(format, &json!({"server":name,"updated":true}))?;
        }
        Mcp::SetSecret {
            name,
            key,
            from_env,
            clear,
        } => {
            let server = registry.get_mut(&name).context("unknown MCP server")?;
            if clear {
                server.env.remove(&key);
            } else {
                server
                    .env
                    .insert(key, from_env.context("provide --from-env or --clear")?);
            }
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Link { name } => {
            let library = Registry::load(&app.data_dir, None)?;
            registry.upsert(
                library
                    .get(&name)
                    .context("unknown library MCP server")?
                    .clone(),
            )?;
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Promote { name } => {
            let mut library = Registry::load(&app.data_dir, None)?;
            library.upsert(registry.get(&name).context("unknown MCP server")?.clone())?;
            library.save(&app.data_dir, None)?;
        }
        Mcp::Copy { name, as_name } => {
            ensure!(
                registry.get(&as_name).is_none(),
                "destination already exists"
            );
            let mut server = registry.get(&name).context("unknown MCP server")?.clone();
            server.id = as_name;
            registry.upsert(server)?;
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Library { .. } => unreachable!("library routing is handled before project commands"),
    }
    Ok(())
}

fn skills(app: &App, project: &Project, command: Skills, format: Format) -> Result<()> {
    let mut store = SkillStore::open(&app.data_dir, Some(&project.id))?;
    match command {
        Skills::List => output(format, store.list())?,
        Skills::Show { skill } => output(format, store.get(&skill).context("unknown skill")?)?,
        Skills::Create(args) => output(format, &create_skill(&mut store, args)?)?,
        Skills::Update {
            skill,
            description,
            file,
            text,
            enable,
            disable,
            roles,
        } => {
            let mut skill = store.get(&skill).context("unknown skill")?.clone();
            if let Some(description) = description {
                skill.description = description;
            }
            if let Some(body) = body(file, text)? {
                skill.body = body;
            }
            if enable || disable {
                skill.enabled = enable;
            }
            if !roles.is_empty() {
                skill.roles = roles;
            }
            store.update(skill.clone())?;
            output(format, &skill)?;
        }
        Skills::Remove { skill, yes } => {
            ensure!(yes, "use --yes to remove the skill");
            let id = store.get(&skill).context("unknown skill")?.id.clone();
            output(format, &store.remove(&id)?)?;
        }
        Skills::Import { file } => output(format, &store.import_markdown(&file)?)?,
        Skills::Link { skill } => {
            let library = SkillStore::open(&app.data_dir, None)?;
            output(
                format,
                &store.link(library.get(&skill).context("unknown library skill")?)?,
            )?;
        }
        Skills::Promote { skill } => {
            let mut library = SkillStore::open(&app.data_dir, None)?;
            output(
                format,
                &library.link(store.get(&skill).context("unknown skill")?)?,
            )?;
        }
        Skills::Library { .. } => {
            unreachable!("library routing is handled before project commands")
        }
    }
    Ok(())
}

fn skill_library(app: &App, command: SkillLibrary, format: Format) -> Result<()> {
    let mut store = SkillStore::open(&app.data_dir, None)?;
    match command {
        SkillLibrary::List => output(format, store.list())?,
        SkillLibrary::Show { skill } => {
            output(format, store.get(&skill).context("unknown skill")?)?
        }
        SkillLibrary::Add { folder } => {
            let path = if folder.is_dir() {
                folder.join("SKILL.md")
            } else {
                folder
            };
            output(format, &store.import_markdown(&path)?)?;
        }
        SkillLibrary::Create(args) => output(format, &create_skill(&mut store, args)?)?,
        SkillLibrary::Remove { skill, yes } => {
            ensure!(yes, "use --yes to remove the skill");
            let id = store.get(&skill).context("unknown skill")?.id.clone();
            output(format, &store.remove(&id)?)?;
        }
    }
    Ok(())
}

fn create_skill(store: &mut SkillStore, args: SkillArgs) -> Result<Skill> {
    let body = body(args.file, args.text)?.context("supply --file or --text")?;
    ensure!(body.len() <= 64 * 1024, "skill is larger than 64 KiB");
    store.create(&args.name, &args.description, &body, args.roles)
}

fn body(file: Option<PathBuf>, text: Option<String>) -> Result<Option<String>> {
    Ok(match file {
        Some(path) => Some(std::fs::read_to_string(path)?),
        None => text,
    })
}

async fn outputs_command(
    app: &App,
    project: &Project,
    command: Outputs,
    format: Format,
) -> Result<()> {
    let mut store = outputs::Store::open(&app.data_dir, &project.id)?;
    match command {
        Outputs::Revise {
            output: selector,
            instruction,
            run,
            new,
        } => {
            ensure!(
                !instruction.trim().is_empty(),
                "provide a revision instruction"
            );
            let initial = store.find(&selector)?.clone();
            let prior = initial
                .versions
                .last()
                .context("artifact has no current version")?;
            let path = PathBuf::from(&initial.relative_path);
            ensure!(
                store.fingerprint(&project.path, &path)? == prior.sha256,
                "the workspace file changed since registration"
            );
            let previous = if let Some(id) = &run {
                Some(app.pick_run(Some(id), Some(&project.path))?)
            } else if !new {
                app.pick_run(Some(&prior.run), Some(&project.path)).ok()
            } else {
                None
            };
            let mut options = if let Some(run) = &previous {
                app.options_for_run(run)
            } else {
                let mut options = app.options(project.path.clone());
                app.use_connection(&mut options, project.settings.connection.as_deref(), None)?;
                options
            };
            options.allow_edits = true;
            options.write_scope = Some(path.clone());
            app.use_permissions(&mut options, Some(project), None)?;
            let history = previous
                .as_ref()
                .map(|run| app.history(run))
                .transpose()?
                .unwrap_or_default();
            let prompt = format!(
                "Revise the existing file {} according to this request. Read the file and apply the change there. Request: {instruction}",
                path.display()
            );
            let run = app
                .execute(
                    options,
                    prompt,
                    history,
                    async {
                        let _ = tokio::signal::ctrl_c().await;
                    },
                    &mut |_| {},
                )
                .await?;
            ensure!(
                run.status == crate::run_store::RunStatus::Completed,
                "revision run {} ended with {}",
                run.id,
                run.error.as_deref().unwrap_or("no final answer")
            );
            store = outputs::Store::open(&app.data_dir, &project.id)?;
            ensure!(
                store.fingerprint(&project.path, &path)? != prior.sha256,
                "revision run {} left the file unchanged",
                run.id
            );
            output(format, &store.register(&project.path, &path, &run.id)?)?;
        }
        Outputs::List { run } => output(
            format,
            &store
                .list()
                .into_iter()
                .filter(|entry| {
                    run.as_ref()
                        .is_none_or(|run| entry.versions.iter().any(|version| &version.run == run))
                })
                .collect::<Vec<_>>(),
        )?,
        Outputs::Show {
            output: selector,
            version,
        } => {
            store.find(&selector)?;
            output(format, &store.preview(&selector, version)?)?;
        }
        Outputs::Register { file, run } => {
            output(format, &store.register(&project.path, &file, &run)?)?
        }
        Outputs::Note {
            output: selector,
            text,
            version,
        } => output(format, &store.note(&selector, &text, version)?)?,
    }
    Ok(())
}

fn kit(app: &App, command: Kit, format: Format) -> Result<()> {
    let mut skills = SkillStore::open(&app.data_dir, None)?;
    let mut mcp = Registry::load(&app.data_dir, None)?;
    match command {
        Kit::Export { file, force } => {
            let templates = team::list_templates(&app.data_dir)?
                .into_iter()
                .map(|name| Ok((name.clone(), team::load_template(&app.data_dir, &name)?)))
                .collect::<Result<Vec<_>>>()?;
            let kit = Pack {
                schema: 1,
                skills: skills.list().to_vec(),
                servers: mcp.entries,
                templates,
            };
            crate::state::write(&file, &kit, !force)?;
            output(
                format,
                &json!({"exported":file,"skills":kit.skills.len(),"servers":kit.servers.len(),"templates":kit.templates.len()}),
            )?;
        }
        Kit::Import { file, action, yes } => {
            ensure!(yes, "use --yes to import the kit");
            ensure!(
                matches!(action.as_str(), "add" | "replace" | "skip"),
                "use add, replace, or skip"
            );
            let kit: Pack = crate::state::read(&file)?;
            ensure!(kit.schema == 1, "unsupported kit version");
            let replace = action == "replace";
            let mut imported = 0;
            for skill in kit.skills {
                if skills.get(&skill.id).is_some() {
                    if !replace {
                        continue;
                    }
                    skills.update(skill)?;
                } else {
                    skills.link(&skill)?;
                }
                imported += 1;
            }
            for server in kit.servers {
                if !replace && mcp.get(&server.id).is_some() {
                    continue;
                }
                mcp.upsert(server)?;
                imported += 1;
            }
            mcp.save(&app.data_dir, None)?;
            for (name, chart) in kit.templates {
                if !replace && team::list_templates(&app.data_dir)?.contains(&name) {
                    continue;
                }
                team::save_template(&app.data_dir, &name, &chart)?;
                imported += 1;
            }
            output(format, &json!({"imported":imported}))?;
        }
    }
    Ok(())
}

fn required(project: Option<&Project>) -> Result<&Project> {
    project.context("register the project with init first")
}
