use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use rustix::fs::{Mode as FsMode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::cli::{Format, output};
use crate::mcp::{self, Registry, Server};
use crate::outputs;
use crate::permissions::{Mode, Permissions, Rule};
use crate::projects::Project;
use crate::skills::{Skill, SkillFile, SkillStore};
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
    /// Authorize an HTTP MCP server through OAuth 2.1 and PKCE.
    Auth(McpAuth),
    /// Remove a stored MCP authorization record.
    Revoke {
        name: String,
        #[arg(short, long)]
        yes: bool,
        #[arg(long)]
        library: bool,
    },
    /// Browse and install curated MCP connectors.
    Connectors {
        #[command(subcommand)]
        command: McpConnectors,
        #[arg(long)]
        library: bool,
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
        #[arg(long = "role")]
        roles: Vec<String>,
        #[arg(long, conflicts_with = "roles")]
        all_roles: bool,
        #[arg(long)]
        disabled: bool,
    },
    Promote {
        name: String,
    },
    Copy {
        name: String,
        #[arg(long)]
        as_name: String,
        #[arg(long = "role")]
        roles: Vec<String>,
        #[arg(long, conflicts_with = "roles")]
        all_roles: bool,
    },
    /// Set or clear safe per-project overrides on a linked library server.
    Overrides {
        name: String,
        #[arg(long = "env", value_name = "NAME=ENV_VAR")]
        env: Vec<String>,
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        #[arg(long = "clear-env", value_name = "NAME")]
        clear_env: Vec<String>,
        #[arg(long = "clear-header", value_name = "NAME")]
        clear_headers: Vec<String>,
    },
    /// Ask the configured model for MCP setup guidance using local project and connector data.
    Assist(McpAssist),
    Library {
        #[command(subcommand)]
        command: McpLibrary,
    },
}

#[derive(Args)]
pub struct McpAuth {
    name: String,
    #[arg(long)]
    library: bool,
    #[arg(long)]
    client_id: Option<String>,
    #[arg(long, conflicts_with = "client_secret_stdin")]
    client_secret_from_env: Option<String>,
    #[arg(long, conflicts_with = "client_secret_from_env")]
    client_secret_stdin: bool,
    #[arg(long)]
    no_browser: bool,
    #[arg(long, conflicts_with = "no_browser")]
    browser: bool,
}

#[derive(Args)]
pub struct McpAssist {
    /// Guide the app-wide MCP library instead of the selected project's MCP servers.
    #[arg(long)]
    library: bool,
    /// Use the compact terminal view.
    #[arg(long)]
    inline: bool,
    /// A setup goal for the local MCP assistant.
    #[arg(value_name = "GOAL", num_args = 0..)]
    goal: Vec<String>,
}

#[derive(Subcommand)]
pub enum McpConnectors {
    List {
        #[arg(long)]
        filter: Option<String>,
    },
    Add {
        connector: String,
        #[arg(long)]
        variant: Option<String>,
        #[arg(long)]
        disabled: bool,
    },
    SetToken {
        name: String,
        #[arg(long, conflicts_with_all = ["stdin", "clear"])]
        from_env: Option<String>,
        #[arg(long, conflicts_with = "clear")]
        stdin: bool,
        #[arg(long)]
        clear: bool,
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
    /// Install a skill folder with its supporting text files.
    Install {
        folder: PathBuf,
    },
    /// Check skill descriptions, role assignments, references and overlap.
    Evaluate,
    /// Locally rank enabled skills against a task goal without calling a model.
    Assist {
        goal: String,
        #[arg(long)]
        library: bool,
        #[arg(long, default_value_t = 5)]
        limit: usize,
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
    /// Refresh tracked artifacts from current workspace files.
    Refresh {
        /// Run id to attach to newly changed snapshots (defaults to manual-refresh).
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
    /// Restore a captured version to the workspace after checking for unregistered edits.
    Restore {
        output: String,
        version: usize,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Kit {
    Export {
        file: PathBuf,
        #[arg(long)]
        force: bool,
        /// Kit envelope to write: native or the first-party portable format.
        #[arg(long, default_value = "native")]
        format: String,
        /// Export only these skill ids or names (repeatable).
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Export only these connector ids or names (repeatable).
        #[arg(long = "server")]
        servers: Vec<String>,
        /// Export only these template names (repeatable).
        #[arg(long = "template")]
        templates: Vec<String>,
    },
    Import {
        file: PathBuf,
        #[arg(long, default_value = "add")]
        action: String,
        /// Import only these skill names (repeatable).
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Import only these connector ids or names (repeatable).
        #[arg(long = "server")]
        servers: Vec<String>,
        /// Import only these template names (repeatable).
        #[arg(long = "template")]
        templates: Vec<String>,
        #[arg(short, long)]
        yes: bool,
    },
    /// Inspect a kit and obtain the digest required by `kit apply`.
    Preview { file: PathBuf },
    /// Apply supported portable items only if the previewed digest still matches.
    Apply {
        file: PathBuf,
        #[arg(long)]
        digest: String,
        #[arg(long, default_value = "add")]
        action: String,
        /// Import only these skill names (repeatable); omitted means all supported skills.
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Import only these connector ids or names (repeatable).
        #[arg(long = "server")]
        servers: Vec<String>,
        /// Import only these template names (repeatable).
        #[arg(long = "template")]
        templates: Vec<String>,
        #[arg(short, long)]
        yes: bool,
    },
    /// Restore the library snapshot created by an explicit kit apply.
    Rollback {
        snapshot: String,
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
    #[serde(default)]
    format: String,
    schema: u8,
    #[serde(default)]
    skills: Vec<Skill>,
    #[serde(default)]
    servers: Vec<Server>,
    #[serde(default)]
    templates: Vec<(String, Team)>,
}

const NATIVE_KIT_FORMAT: &str = "rydex.kit/2";
const LEGACY_NATIVE_KIT_FORMAT: &str = "rust-agent-harness.kit/2";
const PORTABLE_KIT_FORMAT: &str = "rydex.skill-kit/1";
const LEGACY_PORTABLE_KIT_FORMAT: &str = "rust-agent-harness.skill-kit/1";
const MAX_KIT_BYTES: u64 = 50 * 1024 * 1024;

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
            Self::Mcp { command } => match command {
                Mcp::Assist(args) => mcp_assist(app, project, args).await?,
                command => {
                    let library_scope = matches!(
                        &command,
                        Mcp::Auth(McpAuth { library: true, .. })
                            | Mcp::Revoke { library: true, .. }
                            | Mcp::Connectors { library: true, .. }
                            | Mcp::Connectors {
                                command: McpConnectors::List { .. },
                                ..
                            }
                    );
                    let scope = if library_scope {
                        None
                    } else {
                        Some(&required(project)?.id)
                    };
                    mcp_commands(app, scope.map(String::as_str), command, format).await?
                }
            },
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
            if !state.rules.iter().any(|saved| saved.equivalent(&entry)) {
                state.rules.push(entry.clone());
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &entry)?;
        }
        Policies::Remove { rule: text } => {
            let entry = Rule::parse_for_removal(&text)?;
            let count = state.rules.len();
            state.rules.retain(|saved| !saved.equivalent(&entry));
            ensure!(state.rules.len() < count, "rule not found");
            state.save(&app.data_dir, &project.id)?;
            output(format, &entry)?;
        }
        Policies::Folders { command } => {
            if change_folders(&mut state.folders, &state.references, command)? {
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &state.folders)?;
        }
        Policies::Reference { command } => {
            if change_folders(&mut state.references, &state.folders, command)? {
                state.save(&app.data_dir, &project.id)?;
            }
            output(format, &state.references)?;
        }
    }
    Ok(())
}

fn change_folders(folders: &mut Vec<PathBuf>, other: &[PathBuf], command: Folders) -> Result<bool> {
    match command {
        Folders::List => return Ok(false),
        Folders::Add { path } => {
            let path = path.canonicalize()?;
            ensure!(path.is_dir(), "path must be a directory");
            ensure!(
                !other.contains(&path),
                "a folder cannot be both allowed and reference-only; remove it from the other list first"
            );
            if !folders.contains(&path) {
                folders.push(path);
            }
        }
        Folders::Remove { path } => {
            let path = path.canonicalize().unwrap_or_else(|_| {
                if path.is_absolute() {
                    path
                } else {
                    std::env::current_dir()
                        .map(|cwd| cwd.join(&path))
                        .unwrap_or(path)
                }
            });
            let count = folders.len();
            folders.retain(|folder| folder != &path);
            ensure!(folders.len() < count, "folder is not registered");
        }
    }
    Ok(true)
}

fn rule(text: &str) -> Result<Rule> {
    Rule::parse(text)
}

fn read_secret_stdin(label: &str) -> Result<String> {
    let mut secret = String::new();
    std::io::stdin()
        .read_to_string(&mut secret)
        .with_context(|| format!("read {label} from stdin"))?;
    while secret.ends_with(['\n', '\r']) {
        secret.pop();
    }
    validate_cli_secret(&secret, label)?;
    Ok(secret)
}

fn validate_cli_secret(secret: &str, label: &str) -> Result<()> {
    ensure!(!secret.is_empty(), "{label} is empty");
    ensure!(secret.len() <= 4000, "{label} is too long");
    ensure!(
        !secret.chars().any(char::is_control),
        "{label} must be a single line"
    );
    Ok(())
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
            let tools = mcp::probe_scoped(
                registry.get(&name).context("unknown MCP server")?,
                &app.data_dir,
                project,
            )
            .await?;
            output(format, &json!({"server":name,"tools":tools}))?;
        }
        Mcp::Auth(args) => {
            let server = registry
                .get(&args.name)
                .context("unknown MCP server")?
                .clone();
            ensure!(
                server.url.is_some(),
                "OAuth authorization requires a remote HTTP MCP server"
            );
            ensure!(
                server.secret_headers.is_empty(),
                "this MCP entry is configured for a token header; use `mcp connectors set-token` instead"
            );
            let vault = crate::vault::Vault::new(&app.data_dir);
            ensure!(
                vault.status(false)?["initialized"].as_bool() == Some(true),
                "initialize the encrypted vault first with `secrets init`"
            );
            let client_secret =
                if let Some(name) = args.client_secret_from_env.as_deref() {
                    Some(std::env::var(name).with_context(|| {
                        format!("set client secret environment variable {name}")
                    })?)
                } else if args.client_secret_stdin {
                    Some(read_secret_stdin("OAuth client secret")?)
                } else {
                    None
                };
            if let Some(secret) = &client_secret {
                validate_cli_secret(secret, "OAuth client secret")?;
            }
            let previous =
                mcp::load_auth_record_exact(&app.data_dir, project, &server.id, &server)?;
            let record = mcp::oauth::authorize(
                &server,
                args.client_id.as_deref(),
                client_secret,
                previous,
                args.no_browser,
                args.browser,
            )
            .await?;
            mcp::save_auth_record(&app.data_dir, project, &server, &record)?;
            output(
                format,
                &json!({
                    "server": args.name,
                    "state": "authorized",
                    "expires_at": record.expires_at,
                    "scopes": record.scopes,
                }),
            )?;
        }
        Mcp::Revoke { name, yes, .. } => {
            ensure!(yes, "use --yes to revoke the stored authorization");
            let server = registry.get(&name).context("unknown MCP server")?;
            let exact = mcp::load_auth_record_exact(&app.data_dir, project, &server.id, server)?;
            ensure!(
                exact.is_some() || mcp::load_auth_record(&app.data_dir, project, server)?.is_none(),
                "authorization is shared with the library; use --library to revoke it there"
            );
            mcp::clear_auth_record(&app.data_dir, project, &server.id, server)?;
            output(format, &json!({"server":name,"state":"revoked"}))?;
        }
        Mcp::Connectors { command, .. } => match command {
            McpConnectors::List { filter } => output(format, &mcp::connectors(filter.as_deref()))?,
            McpConnectors::Add {
                connector,
                variant,
                disabled,
            } => {
                let mut server = mcp::connector_server(&connector, variant.as_deref())?;
                ensure!(
                    registry.get(&server.id).is_none(),
                    "connector is already configured; remove or rename the existing entry first"
                );
                server.enabled = !disabled;
                registry.upsert(server.clone())?;
                registry.save(&app.data_dir, project)?;
                output(format, &server)?;
            }
            McpConnectors::SetToken {
                name,
                from_env,
                stdin,
                clear,
            } => {
                let server = registry.get(&name).context("unknown MCP server")?;
                ensure!(
                    !server.secret_headers.is_empty(),
                    "this connector does not use a stored token header"
                );
                let token = if clear {
                    None
                } else if let Some(name) = from_env.as_deref() {
                    Some(
                        std::env::var(name)
                            .with_context(|| format!("set token environment variable {name}"))?,
                    )
                } else if stdin {
                    Some(read_secret_stdin("MCP token")?)
                } else {
                    anyhow::bail!("provide --from-env, --stdin, or --clear")
                };
                if let Some(token) = &token {
                    validate_cli_secret(token, "MCP token")?;
                }
                mcp::save_bearer_token(&app.data_dir, project, server, token)?;
                output(format, &json!({"server":name,"updated":true}))?;
            }
        },
        Mcp::Add(args) => {
            validate_mcp_roles(&app.data_dir, project, &args.roles)?;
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
            let server = registry.remove(&name).context("unknown MCP server")?;
            mcp::save_bearer_token(&app.data_dir, project, &server, None)?;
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
            if !all_roles {
                validate_mcp_roles(&app.data_dir, project, &roles)?;
            }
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
        Mcp::Link {
            name,
            roles,
            all_roles,
            disabled,
        } => {
            let library = Registry::load(&app.data_dir, None)?;
            let mut linked = library
                .get(&name)
                .context("unknown library MCP server")?
                .clone();
            ensure!(
                registry.get(&linked.id).is_none(),
                "a server with this id is already configured in the project"
            );
            if all_roles {
                linked.roles.clear();
            } else {
                validate_mcp_roles(&app.data_dir, project, &roles)?;
                linked.roles = roles;
            }
            linked.enabled = !disabled;
            linked.env_overrides.clear();
            linked.header_overrides.clear();
            linked.library_source = Some(name);
            registry.upsert(linked)?;
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Promote { name } => {
            let mut library = Registry::load(&app.data_dir, None)?;
            let mut server = registry.get(&name).context("unknown MCP server")?.clone();
            ensure!(
                server.library_source.is_none(),
                "server is already linked to the library"
            );
            server.library_source = None;
            library.upsert(server)?;
            library.save(&app.data_dir, None)?;
        }
        Mcp::Copy {
            name,
            as_name,
            roles,
            all_roles,
        } => {
            ensure!(
                registry.get(&as_name).is_none(),
                "destination already exists"
            );
            let mut server = registry.get(&name).context("unknown MCP server")?.clone();
            if let Some(source_id) = server.library_source.as_deref() {
                let library = Registry::load(&app.data_dir, None)?;
                let source = library
                    .get(source_id)
                    .context("linked library entry is missing")?;
                mcp::update_link_overrides(&mut server, source, &[], &[], &[], &[])?;
                server.env.extend(server.env_overrides.clone());
                server.headers.extend(server.header_overrides.clone());
            }
            server.id = as_name;
            server.library_source = None;
            server.env_overrides.clear();
            server.header_overrides.clear();
            if all_roles {
                server.roles.clear();
            } else if !roles.is_empty() {
                validate_mcp_roles(&app.data_dir, project, &roles)?;
                server.roles = roles;
            }
            registry.upsert(server)?;
            registry.save(&app.data_dir, project)?;
        }
        Mcp::Overrides {
            name,
            env,
            headers,
            clear_env,
            clear_headers,
        } => {
            ensure!(
                !env.is_empty()
                    || !headers.is_empty()
                    || !clear_env.is_empty()
                    || !clear_headers.is_empty(),
                "provide at least one override or clear option"
            );
            let mut server = registry.get(&name).context("unknown MCP server")?.clone();
            let source_id = server
                .library_source
                .as_deref()
                .context("configuration overrides are only available on a linked library server")?;
            let library = Registry::load(&app.data_dir, None)?;
            let source = library
                .get(source_id)
                .context("linked library entry is missing")?;
            let env = parse_mcp_pairs(env, "env override")?;
            let headers = parse_mcp_pairs(headers, "header override")?;
            mcp::update_link_overrides(
                &mut server,
                source,
                &env,
                &headers,
                &clear_env,
                &clear_headers,
            )?;
            registry.upsert(server)?;
            registry.save(&app.data_dir, project)?;
            output(format, &json!({"server":name,"updated":true}))?;
        }
        Mcp::Assist(_) => unreachable!("MCP assistant routing is handled before registry commands"),
        Mcp::Library { .. } => unreachable!("library routing is handled before project commands"),
    }
    Ok(())
}

async fn mcp_assist(app: &App, selected_project: Option<&Project>, args: McpAssist) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "mcp assist needs a terminal; use `mcp connectors list` and explicit setup commands otherwise"
    );
    let project = if args.library { None } else { selected_project };
    let workspace = match project {
        Some(project) => project.path.clone(),
        None => std::env::current_dir()?,
    };
    let library = Registry::load(&app.data_dir, None)?;
    let project_servers = project
        .map(|project| Registry::load(&app.data_dir, Some(&project.id)))
        .transpose()?
        .unwrap_or_default();
    let chart = project
        .map(|project| team::load(&app.data_dir, &project.id))
        .transpose()?;
    let context = mcp::assist::context(
        project,
        &project_servers.entries,
        &library.entries,
        chart.as_ref(),
        &mcp::connectors(None),
    );
    let goal = (!args.goal.is_empty()).then(|| args.goal.join(" "));
    let prompt = mcp::assist::starter(project, goal.as_deref());

    // Reopen the same local stores so the terminal assistant owns its App for the session.
    let terminal_app = App::open(Some(app.data_dir.clone()))?;
    let mut options = terminal_app.options(workspace);
    terminal_app.use_connection(
        &mut options,
        project.and_then(|project| project.settings.connection.as_deref()),
        None,
    )?;
    options.project_scope = project.map(|project| project.id.clone());
    options.instructions = context;
    options.allow_edits = false;
    options.mcp.clear();
    let inline = args.inline || terminal_app.settings.inline;
    crate::tui::open_with_prompt(terminal_app, options, None, Some(prompt), false, inline).await?;
    Ok(())
}

fn validate_mcp_roles(data_dir: &Path, project: Option<&str>, roles: &[String]) -> Result<()> {
    if roles.is_empty() {
        return Ok(());
    }
    let project = project.context("role-scoped MCP servers require a project")?;
    let chart = team::load(data_dir, project)?;
    let mut unique = HashSet::new();
    for role in roles {
        ensure!(unique.insert(role), "duplicate MCP role `{role}`");
        ensure!(
            chart.roles.iter().any(|candidate| candidate.slug == *role),
            "unknown project role `{role}`"
        );
    }
    Ok(())
}

fn parse_mcp_pairs(values: Vec<String>, label: &str) -> Result<Vec<(String, String)>> {
    let mut parsed = Vec::new();
    let mut names = HashSet::new();
    for pair in values {
        let (name, value) = pair
            .split_once('=')
            .with_context(|| format!("{label} must use NAME=VALUE"))?;
        let name = name.trim();
        ensure!(!name.is_empty(), "{label} name is empty");
        ensure!(names.insert(name.to_owned()), "duplicate {label} `{name}`");
        parsed.push((name.to_owned(), value.to_owned()));
    }
    Ok(parsed)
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
        Skills::Import { file } => {
            let skill = if file.is_dir() {
                store.import_folder(&file)?
            } else if file.file_name().is_some_and(|name| name == "SKILL.md") {
                store.import_folder(file.parent().context("SKILL.md needs a parent folder")?)?
            } else {
                store.import_markdown(&file)?
            };
            output(format, &skill)?;
        }
        Skills::Install { folder } => output(format, &store.import_folder(&folder)?)?,
        Skills::Evaluate => {
            let chart = team::load(&app.data_dir, &project.id)?;
            let roles = chart
                .roles
                .iter()
                .map(|role| role.slug.clone())
                .collect::<Vec<_>>();
            output(format, &store.evaluate(&project.path, &roles))?;
        }
        Skills::Assist {
            goal,
            library,
            limit,
        } => {
            if library {
                let library = SkillStore::open(&app.data_dir, None)?;
                output(format, &library.assist(&goal, limit)?)?;
            } else {
                output(format, &store.assist(&goal, limit)?)?;
            }
        }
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
            let skill = if folder.is_dir() {
                store.import_folder(&folder)?
            } else if folder.file_name().is_some_and(|name| name == "SKILL.md") {
                store.import_folder(folder.parent().context("SKILL.md needs a parent folder")?)?
            } else {
                store.import_markdown(&folder)?
            };
            output(format, &skill)?;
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
                app.options_for_run(run)?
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
        Outputs::Refresh { run } => {
            output(
                format,
                &store.refresh(&project.path, run.as_deref().unwrap_or("manual-refresh"))?,
            )?;
        }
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
        Outputs::Restore {
            output: selector,
            version,
            yes,
        } => {
            ensure!(
                yes,
                "use --yes to restore a captured version to the workspace"
            );
            output(
                format,
                &store.restore(&project.path, &selector, Some(version))?,
            )?;
        }
    }
    Ok(())
}

fn kit(app: &App, command: Kit, format: Format) -> Result<()> {
    let mut skills = SkillStore::open(&app.data_dir, None)?;
    let mut mcp = Registry::load(&app.data_dir, None)?;
    match command {
        Kit::Export {
            file,
            force,
            format: kit_format,
            skills: selected_skills,
            servers: selected_servers,
            templates: selected_templates,
        } => {
            let chosen_skills = select_skills(skills.list(), &selected_skills)?;
            let chosen_servers = select_servers(&mcp.entries, &selected_servers)?;
            let templates = load_templates(&app.data_dir)?;
            let chosen_templates = select_templates(&templates, &selected_templates)?;
            if kit_format == "portable" {
                let (document, notes) =
                    build_portable_kit(&chosen_skills, &chosen_servers, &chosen_templates)?;
                ensure!(
                    serde_json::to_vec(&document)?.len() as u64 <= MAX_KIT_BYTES,
                    "kit is larger than 50 MiB"
                );
                crate::state::write(&file, &document, !force)?;
                output(
                    format,
                    &json!({"exported":file,"format":PORTABLE_KIT_FORMAT,"skills":array_len(&document,"skills")?,"servers":array_len(&document,"mcpServers")?,"templates":array_len(&document,"templates")?,"notes":notes}),
                )?;
                return Ok(());
            }
            ensure!(
                kit_format == "native",
                "use --format native or --format portable"
            );
            ensure!(
                chosen_skills.len() <= 200
                    && chosen_servers.len() <= 200
                    && chosen_templates.len() <= 200
                    && chosen_skills.len() + chosen_servers.len() + chosen_templates.len() <= 500,
                "library has too many items for a kit"
            );
            ensure!(
                chosen_skills
                    .iter()
                    .all(|skill| !skill_contains_secret(&skill.body)
                        && skill.files.iter().all(|file| {
                            !private_kit_path(&file.path) && !skill_contains_secret(&file.text)
                        })),
                "a selected skill looks like it contains credentials; remove them before exporting"
            );
            ensure!(
                chosen_servers
                    .iter()
                    .all(|server| !server_contains_secret(server)),
                "a selected server looks like it contains credentials; move them to a secret slot before exporting"
            );
            let kit = Pack {
                format: NATIVE_KIT_FORMAT.into(),
                schema: 2,
                skills: chosen_skills,
                servers: chosen_servers,
                templates: chosen_templates,
            };
            ensure!(
                serde_json::to_vec(&kit)?.len() as u64 <= MAX_KIT_BYTES,
                "kit is larger than 50 MiB"
            );
            crate::state::write(&file, &kit, !force)?;
            output(
                format,
                &json!({"exported":file,"skills":kit.skills.len(),"servers":kit.servers.len(),"templates":kit.templates.len()}),
            )?;
        }
        Kit::Import {
            file,
            action,
            skills: selected_skills,
            servers: selected_servers,
            templates: selected_templates,
            yes,
        } => {
            ensure!(yes, "use --yes to import the kit");
            ensure!(
                matches!(action.as_str(), "add" | "replace" | "skip"),
                "use add, replace, or skip"
            );
            let document = read_kit_document(&file)?;
            if is_portable_kit_document(&document) {
                let current_templates = load_templates(&app.data_dir)?;
                let plan = plan_portable_library(
                    &document,
                    skills.list(),
                    &mcp.entries,
                    &current_templates,
                    &action,
                    PortableSelections {
                        skills: &selected_skills,
                        servers: &selected_servers,
                        templates: &selected_templates,
                    },
                )?;
                persist_portable_plan(&app.data_dir, &mut skills, &mut mcp, &plan)?;
                output(format, &plan.summary)?;
            } else {
                let kit: Pack = serde_json::from_value(document)?;
                ensure!(
                    (kit.schema == 1 && kit.format.is_empty())
                        || (kit.schema == 2 && is_native_kit_format(&kit.format)),
                    "unsupported kit version or format"
                );
                ensure!(
                    kit.skills.len() <= 200
                        && kit.servers.len() <= 200
                        && kit.templates.len() <= 200
                        && kit.skills.len() + kit.servers.len() + kit.templates.len() <= 500,
                    "kit has more than 200 items of one kind"
                );
                let skills_to_import = select_skills(&kit.skills, &selected_skills)?;
                let servers_to_import = select_servers(&kit.servers, &selected_servers)?;
                let templates_to_import = select_templates(&kit.templates, &selected_templates)?;
                let mut imported = 0;
                let mut skipped = 0;
                if action != "skip" {
                    for mut skill in skills_to_import.iter().cloned() {
                        let existing = skills
                            .get(&skill.id)
                            .or_else(|| skills.get(&skill.name))
                            .map(|old| old.id.clone());
                        match (existing, action.as_str()) {
                            (Some(_), "add") => skipped += 1,
                            (Some(id), "replace") => {
                                skill.id = id;
                                skills.update(skill)?;
                                imported += 1;
                            }
                            (None, _) => {
                                skills.import_prepared(skill)?;
                                imported += 1;
                            }
                            _ => unreachable!(),
                        }
                    }
                    for server in servers_to_import.iter().cloned() {
                        if mcp.get(&server.id).is_some() && action == "add" {
                            skipped += 1;
                        } else {
                            mcp.upsert(server)?;
                            imported += 1;
                        }
                    }
                    mcp.save(&app.data_dir, None)?;
                    for (name, chart) in &templates_to_import {
                        if team::list_templates(&app.data_dir)?.contains(name) && action == "add" {
                            skipped += 1;
                        } else {
                            team::save_template(&app.data_dir, name, chart)?;
                            imported += 1;
                        }
                    }
                } else {
                    skipped = skills_to_import.len()
                        + servers_to_import.len()
                        + templates_to_import.len();
                }
                output(
                    format,
                    &json!({"imported":imported,"skipped":skipped,"format":kit.format}),
                )?;
            }
        }
        Kit::Preview { file } => {
            let bytes = read_kit_bytes(&file)?;
            let document: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("decode kit {}", file.display()))?;
            output(format, &preview_kit(&bytes, &document)?)?;
        }
        Kit::Apply {
            file,
            digest,
            action,
            skills: selected_skills,
            servers: selected_servers,
            templates: selected_templates,
            yes,
        } => {
            ensure!(yes, "use --yes to apply the previewed kit");
            ensure!(
                matches!(action.as_str(), "add" | "replace" | "skip"),
                "use add, replace, or skip"
            );
            ensure!(valid_digest(&digest), "digest must be a SHA-256 hex value");
            let bytes = read_kit_bytes(&file)?;
            ensure!(
                digest_bytes(&bytes) == digest.to_ascii_lowercase(),
                "kit file changed since preview; run `kit preview` again"
            );
            let document: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("decode kit {}", file.display()))?;
            ensure!(
                is_portable_kit_document(&document),
                "kit apply accepts portable kits; use `kit import` for native kits"
            );
            let current_templates = load_templates(&app.data_dir)?;
            let plan = plan_portable_library(
                &document,
                skills.list(),
                &mcp.entries,
                &current_templates,
                &action,
                PortableSelections {
                    skills: &selected_skills,
                    servers: &selected_servers,
                    templates: &selected_templates,
                },
            )?;
            let changed = plan.skills != skills.list()
                || plan.servers.entries != mcp.entries
                || plan.templates != current_templates;
            let mut result = plan.summary.clone();
            if changed {
                let snapshot_id = new_snapshot_id(&digest);
                let snapshot_path = kit_snapshot_path(&app.data_dir, &snapshot_id)?;
                let snapshot = make_kit_snapshot(
                    &snapshot_id,
                    &digest.to_ascii_lowercase(),
                    skills.list(),
                    &mcp.entries,
                    &current_templates,
                    &plan,
                )?;
                ensure!(
                    serde_json::to_vec(&snapshot)?.len() as u64 <= MAX_KIT_BYTES,
                    "rollback snapshot is larger than 50 MiB"
                );
                crate::state::write(&snapshot_path, &snapshot, true)?;
                if let Err(error) =
                    persist_portable_plan(&app.data_dir, &mut skills, &mut mcp, &plan)
                {
                    let rollback =
                        restore_kit_snapshot_state(&app.data_dir, &mut skills, &mut mcp, &snapshot);
                    if let Err(rollback_error) = rollback {
                        return Err(error.context(format!(
                            "apply failed and automatic recovery also failed: {}",
                            rollback_error
                        )));
                    }
                    let _ = std::fs::remove_file(snapshot_path);
                    return Err(error);
                }
                result["snapshot"] = json!(snapshot_id);
            }
            output(format, &result)?;
        }
        Kit::Rollback { snapshot, yes } => {
            ensure!(yes, "use --yes to restore the kit snapshot");
            ensure!(
                valid_snapshot_id(&snapshot),
                "snapshot id must be 24 lowercase hex characters"
            );
            let path = kit_snapshot_path(&app.data_dir, &snapshot)?;
            let record: KitSnapshot = crate::state::read(&path)?;
            ensure!(
                record.id == snapshot,
                "kit snapshot id does not match its file"
            );
            if let Some(expected) = record.after_state_digest.as_deref() {
                let current_templates = load_templates(&app.data_dir)?;
                ensure!(
                    kit_subset_digest(
                        skills.list(),
                        &mcp.entries,
                        &current_templates,
                        record.skills_changed.unwrap_or(false),
                        &record.server_ids,
                        &record.template_names,
                    )? == expected,
                    "a library item changed since this kit apply; refusing to overwrite it"
                );
            } else {
                ensure!(
                    skills_digest(skills.list())? == record.after_digest,
                    "skill library changed since this kit apply; refusing to overwrite it"
                );
            }
            restore_kit_snapshot_state(&app.data_dir, &mut skills, &mut mcp, &record)?;
            std::fs::remove_file(path).context("remove restored kit snapshot")?;
            output(
                format,
                &json!({"rolledBack":snapshot,"kitDigest":record.kit_digest}),
            )?;
        }
    }
    Ok(())
}

fn read_kit_bytes(path: &Path) -> Result<Vec<u8>> {
    let metadata =
        std::fs::symlink_metadata(path).with_context(|| format!("stat kit {}", path.display()))?;
    ensure!(metadata.is_file(), "kit must be a regular file");
    ensure!(metadata.len() <= MAX_KIT_BYTES, "kit is larger than 50 MiB");
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        FsMode::empty(),
    )
    .with_context(|| format!("open kit {}", path.display()))?;
    let file = std::fs::File::from(fd);
    let opened = file.metadata()?;
    ensure!(opened.is_file(), "kit must be a regular file");
    ensure!(opened.len() <= MAX_KIT_BYTES, "kit is larger than 50 MiB");
    let mut bytes = Vec::new();
    file.take(MAX_KIT_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_KIT_BYTES,
        "kit is larger than 50 MiB"
    );
    Ok(bytes)
}

fn read_kit_document(path: &Path) -> Result<Value> {
    let bytes = read_kit_bytes(path)?;
    serde_json::from_slice(&bytes).with_context(|| format!("decode kit {}", path.display()))
}

fn digest_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn select_skills(skills: &[Skill], selected: &[String]) -> Result<Vec<Skill>> {
    if selected.is_empty() {
        return Ok(skills.to_vec());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for selector in selected {
        let skill = skills
            .iter()
            .find(|skill| skill.id == *selector)
            .or_else(|| {
                skills
                    .iter()
                    .find(|skill| skill.name.eq_ignore_ascii_case(selector))
            })
            .with_context(|| format!("unknown skill selector {selector:?}"))?;
        if seen.insert(skill.id.clone()) {
            out.push(skill.clone());
        }
    }
    Ok(out)
}

fn select_servers(servers: &[Server], selected: &[String]) -> Result<Vec<Server>> {
    if selected.is_empty() {
        return Ok(servers.to_vec());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for selector in selected {
        let server = servers
            .iter()
            .find(|server| server.id.eq_ignore_ascii_case(selector))
            .with_context(|| format!("unknown server selector {selector:?}"))?;
        if seen.insert(server.id.clone()) {
            out.push(server.clone());
        }
    }
    Ok(out)
}

fn select_templates(
    templates: &[(String, Team)],
    selected: &[String],
) -> Result<Vec<(String, Team)>> {
    if selected.is_empty() {
        return Ok(templates.to_vec());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for selector in selected {
        let (name, team) = templates
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(selector))
            .with_context(|| format!("unknown template selector {selector:?}"))?;
        if seen.insert(name.clone()) {
            out.push((name.clone(), team.clone()));
        }
    }
    Ok(out)
}

fn load_templates(data: &Path) -> Result<Vec<(String, Team)>> {
    team::list_templates(data)?
        .into_iter()
        .map(|name| Ok((name.clone(), team::load_template(data, &name)?)))
        .collect()
}

fn private_kit_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or("");
    lower.split(['/', '\\']).any(|part| part.starts_with('.'))
        || base.starts_with(".env")
        || base.ends_with(".env")
        || base.ends_with(".pem")
        || base.ends_with(".key")
}

/// Conservative, value-free checks for common committed credential forms.
/// The full text is never returned in diagnostics or kit summaries.
fn skill_contains_secret(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "-----begin private key-----",
        "-----begin rsa private key-----",
        "-----begin openssh private key-----",
        "authorization: bearer ",
        "authorization: basic ",
        "bearer eyj",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return true;
    }
    for token in
        text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | '('))
    {
        let lower = token.to_ascii_lowercase();
        if ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-"]
            .iter()
            .any(|prefix| lower.starts_with(prefix) && token.len() >= 24)
            || (lower.starts_with("akia") && token.len() == 20)
        {
            return true;
        }
        let dense = token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        if dense
            && token.len() >= 40
            && token.bytes().any(|byte| byte.is_ascii_alphabetic())
            && token.bytes().any(|byte| byte.is_ascii_digit())
        {
            return true;
        }
    }
    for line in lower.lines() {
        let Some((name, value)) = line.split_once(['=', ':']) else {
            continue;
        };
        let name = name.trim();
        let value = value.trim().trim_matches(['"', '\'']);
        let credential_name = [
            "token",
            "secret",
            "password",
            "api_key",
            "apikey",
            "credential",
        ]
        .iter()
        .any(|word| name.contains(word));
        if credential_name
            && value.len() >= 12
            && !value.contains(char::is_whitespace)
            && !value.starts_with("${")
            && !value.starts_with('<')
        {
            return true;
        }
    }
    false
}

fn server_contains_secret(server: &Server) -> bool {
    let sensitive_name = |name: &str| {
        let lower = name.to_ascii_lowercase();
        [
            "authorization",
            "cookie",
            "token",
            "secret",
            "password",
            "api-key",
            "api_key",
            "apikey",
            "credential",
        ]
        .iter()
        .any(|word| lower.contains(word))
    };
    let url_contains_secret = |url: &str| {
        let Some((_, rest)) = url.split_once("://") else {
            return skill_contains_secret(url);
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let sensitive_query = rest.split_once('?').is_some_and(|(_, query)| {
            query.split('&').any(|item| {
                let key = item.split('=').next().unwrap_or("");
                sensitive_name(key)
            })
        });
        authority.contains('@') || sensitive_query || skill_contains_secret(url)
    };
    let sensitive_arg = |arg: &str| {
        let flag = arg.trim_start_matches('-').split('=').next().unwrap_or("");
        sensitive_name(flag) || skill_contains_secret(arg)
    };
    server
        .headers
        .iter()
        .chain(server.header_overrides.iter())
        .any(|(name, value)| sensitive_name(name) || skill_contains_secret(value))
        || server.args.iter().any(|value| sensitive_arg(value))
        || server
            .command
            .as_ref()
            .is_some_and(|value| skill_contains_secret(value))
        || server
            .url
            .as_ref()
            .is_some_and(|value| url_contains_secret(value))
}

fn build_portable_kit(
    skills: &[Skill],
    servers: &[Server],
    templates: &[(String, Team)],
) -> Result<(Value, Vec<String>)> {
    ensure!(
        !skills.is_empty() || !servers.is_empty() || !templates.is_empty(),
        "choose at least one item to export"
    );
    ensure!(
        skills.len() <= 200
            && servers.len() <= 200
            && templates.len() <= 200
            && skills.len() + servers.len() + templates.len() <= 500,
        "library has too many items for a kit"
    );
    let mut exported = Vec::new();
    let mut exported_servers = Vec::new();
    let mut exported_templates = Vec::new();
    let mut notes = Vec::new();
    for skill in skills {
        let name = crate::skills::slug(&skill.name);
        ensure!(
            !name.is_empty(),
            "skill name cannot be exported to the portable format"
        );
        ensure!(
            !skill_contains_secret(&skill.body),
            "a selected skill looks like it contains credentials; remove them before exporting"
        );
        let mut files = vec![SkillFile {
            path: "SKILL.md".into(),
            text: compose_skill_markdown(&name, &skill.description, &skill.body)?,
        }];
        let mut omitted = 0usize;
        for file in &skill.files {
            if file.path.eq_ignore_ascii_case("SKILL.md") {
                continue;
            }
            if private_kit_path(&file.path) || skill_contains_secret(&file.text) {
                omitted += 1;
                continue;
            }
            files.push(file.clone());
        }
        if omitted > 0 {
            notes.push(format!(
                "Left out {omitted} private-looking or credential-like file{} from one skill.",
                if omitted == 1 { "" } else { "s" },
            ));
        }
        let prepared = SkillStore::prepare_files(&name, files)?;
        ensure!(
            !skill_contains_secret(&prepared.body),
            "a selected skill looks like it contains credentials; remove them before exporting"
        );
        exported.push(json!({
            "name": prepared.name,
            "description": prepared.description,
            "files": prepared.files.iter().map(|file| json!({"path":file.path,"text":file.text})).collect::<Vec<_>>()
        }));
    }
    for server in servers {
        if let Some(reason) = portable_server_refusal(server) {
            notes.push(format!("Left out one connector: {reason}"));
            continue;
        }
        exported_servers.push(serde_json::to_value(server)?);
    }
    for (name, chart) in templates {
        if !valid_template_name(name) {
            notes.push("Left out one template: its name cannot be stored here.".into());
            continue;
        }
        if team_contains_secret(chart)? {
            notes.push(
                "Left out one template: its role data looks like it contains credentials.".into(),
            );
            continue;
        }
        exported_templates.push(json!({"name":name,"team":chart}));
    }
    Ok((
        json!({
            "format": PORTABLE_KIT_FORMAT,
            "appVersion": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "skills": exported,
            "mcpServers": exported_servers,
            "connectorPresets": [],
            "templates": exported_templates
        }),
        notes,
    ))
}

fn portable_server_refusal(server: &Server) -> Option<&'static str> {
    if server.library_source.is_some()
        || !server.env_overrides.is_empty()
        || !server.header_overrides.is_empty()
    {
        return Some("linked server overrides are local configuration and are not included.");
    }
    if server_contains_secret(server) {
        return Some("its configuration looks like it contains credentials.");
    }
    let risky_name = |name: &str| {
        let name = name.to_ascii_lowercase();
        [
            "token",
            "secret",
            "password",
            "credential",
            "api_key",
            "api-key",
            "apikey",
        ]
        .iter()
        .any(|word| name.contains(word))
            || name == "path"
            || name == "node_options"
            || name.starts_with("ld_")
            || name.starts_with("dyld_")
            || name.ends_with("_proxy")
    };
    if server
        .env
        .iter()
        .any(|(name, source)| risky_name(name) || risky_name(source))
    {
        return Some("an environment mapping carries a secret or changes process behavior.");
    }
    None
}

fn team_contains_secret(chart: &Team) -> Result<bool> {
    fn contains(value: &Value) -> bool {
        match value {
            Value::String(text) => skill_contains_secret(text),
            Value::Array(values) => values.iter().any(contains),
            Value::Object(values) => values
                .iter()
                .any(|(key, value)| skill_contains_secret(key) || contains(value)),
            _ => false,
        }
    }
    Ok(contains(&serde_json::to_value(chart)?))
}

fn valid_template_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn compose_skill_markdown(name: &str, description: &str, body: &str) -> Result<String> {
    let description = serde_json::to_string(description)?;
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    Ok(format!(
        "---\nname: {name}\ndescription: {description}\n---\n\n{}{}",
        normalized,
        if normalized.ends_with('\n') { "" } else { "\n" }
    ))
}

fn preview_kit(bytes: &[u8], document: &Value) -> Result<Value> {
    let input_format = document.get("format").and_then(Value::as_str).unwrap_or("");
    let is_portable = is_portable_kit_document(document);
    let (skills, servers, presets, templates) = if is_portable {
        (
            array_len(document, "skills")?,
            array_len(document, "mcpServers")?,
            array_len(document, "connectorPresets")?,
            array_len(document, "templates")?,
        )
    } else {
        let kit: Pack = serde_json::from_value(document.clone())?;
        ensure!(
            (kit.schema == 1 && kit.format.is_empty())
                || (kit.schema == 2 && is_native_kit_format(&kit.format)),
            "unsupported kit version or format"
        );
        (kit.skills.len(), kit.servers.len(), 0, kit.templates.len())
    };
    ensure!(
        skills <= 200 && servers <= 200 && presets <= 200 && templates <= 200,
        "kit has more than 200 items of one kind"
    );
    ensure!(
        skills + servers + presets + templates <= 500,
        "kit has more than 500 items"
    );
    Ok(json!({
        "format": if is_portable {
            "portable"
        } else if input_format.is_empty() {
            "native"
        } else {
            input_format
        },
        "digest": digest_bytes(bytes),
        "bytes": bytes.len(),
        "skills": skills,
        "mcpServers": servers,
        "connectorPresets": presets,
        "templates": templates,
        "supported": if is_portable { json!(["skills", "mcpServers", "templates"]) } else { json!(["skills", "servers", "templates"]) },
        "unsupportedItems": if is_portable { json!({"connectorPresets":presets}) } else { json!({}) }
    }))
}

/// Accepts this runtime's format and a structurally verified older skill-only
/// envelope. The external producer label is never copied into output.
fn is_portable_kit_document(document: &Value) -> bool {
    let Some(object) = document.as_object() else {
        return false;
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "format"
                | "appVersion"
                | "platform"
                | "exportedAt"
                | "skills"
                | "mcpServers"
                | "connectorPresets"
                | "templates"
        )
    }) {
        return false;
    }
    let Some(format) = document.get("format").and_then(Value::as_str) else {
        return false;
    };
    let own_format = matches!(format, PORTABLE_KIT_FORMAT | LEGACY_PORTABLE_KIT_FORMAT);
    let versioned_legacy_format = format
        .rsplit_once(".kit/")
        .is_some_and(|(vendor, version)| {
            version == "1"
                && !vendor.is_empty()
                && vendor.len() <= 64
                && vendor
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        });
    if !own_format && !versioned_legacy_format {
        return false;
    }
    let groups_are_arrays = ["skills", "mcpServers", "connectorPresets", "templates"]
        .iter()
        .all(|field| document.get(field).is_none_or(Value::is_array));
    if !groups_are_arrays {
        return false;
    }
    if own_format {
        return true;
    }
    let Some(skills) = document.get("skills").and_then(Value::as_array) else {
        return false;
    };
    !skills.is_empty() && skills.iter().all(valid_legacy_skill_shape)
}

fn is_native_kit_format(format: &str) -> bool {
    matches!(format, NATIVE_KIT_FORMAT | LEGACY_NATIVE_KIT_FORMAT)
}

fn valid_legacy_skill_shape(item: &Value) -> bool {
    let Some(object) = item.as_object() else {
        return false;
    };
    object.len() == 3
        && object.contains_key("name")
        && object.contains_key("description")
        && object.get("name").is_some_and(Value::is_string)
        && object.get("description").is_some_and(Value::is_string)
        && object
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|files| {
                !files.is_empty()
                    && files.iter().all(|file| {
                        file.as_object().is_some_and(|object| {
                            object.len() == 2
                                && object.get("path").is_some_and(Value::is_string)
                                && object.get("text").is_some_and(Value::is_string)
                        })
                    })
            })
}

fn array_len(document: &Value, field: &str) -> Result<usize> {
    match document.get(field) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Array(values)) => Ok(values.len()),
        _ => anyhow::bail!("kit field {field} must be an array"),
    }
}

#[derive(Serialize, Deserialize)]
struct KitSnapshot {
    id: String,
    kit_digest: String,
    after_digest: String,
    previous_skills: Vec<Skill>,
    #[serde(default)]
    skills_changed: Option<bool>,
    #[serde(default)]
    after_state_digest: Option<String>,
    #[serde(default)]
    server_ids: Vec<String>,
    #[serde(default)]
    previous_servers: Vec<Server>,
    #[serde(default)]
    template_names: Vec<String>,
    #[serde(default)]
    previous_templates: Vec<(String, Team)>,
}

fn valid_snapshot_id(value: &str) -> bool {
    value.len() == 24
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn new_snapshot_id(digest: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    digest_bytes(format!("{digest}:{}:{stamp}", std::process::id()).as_bytes())[..24].to_string()
}

fn kit_snapshot_path(data: &Path, id: &str) -> Result<PathBuf> {
    ensure!(valid_snapshot_id(id), "invalid kit snapshot id");
    let dir = data.join("kits").join("rollback");
    crate::state::private_dir(&dir)?;
    Ok(dir.join(format!("{id}.json")))
}

fn skills_digest(skills: &[Skill]) -> Result<String> {
    Ok(digest_bytes(&serde_json::to_vec(skills)?))
}

fn kit_subset_digest(
    skills: &[Skill],
    servers: &[Server],
    templates: &[(String, Team)],
    skills_changed: bool,
    server_ids: &[String],
    template_names: &[String],
) -> Result<String> {
    let mut ids = server_ids.to_vec();
    ids.sort();
    let mut names = template_names.to_vec();
    names.sort();
    let selected_servers = ids
        .iter()
        .map(|id| (id, servers.iter().find(|server| server.id == *id)))
        .collect::<Vec<_>>();
    let selected_templates = names
        .iter()
        .map(|name| (name, templates.iter().find(|(key, _)| key == name)))
        .collect::<Vec<_>>();
    let value = json!({
        "skills": if skills_changed { Some(skills) } else { None },
        "servers": selected_servers,
        "templates": selected_templates
    });
    Ok(digest_bytes(&serde_json::to_vec(&value)?))
}

fn make_kit_snapshot(
    id: &str,
    kit_digest: &str,
    previous_skills: &[Skill],
    previous_servers: &[Server],
    previous_templates: &[(String, Team)],
    plan: &PortableLibraryPlan,
) -> Result<KitSnapshot> {
    let skills_changed = previous_skills != plan.skills;
    let mut server_ids = previous_servers
        .iter()
        .map(|server| server.id.clone())
        .chain(plan.servers.entries.iter().map(|server| server.id.clone()))
        .collect::<Vec<_>>();
    server_ids.sort();
    server_ids.dedup();
    server_ids.retain(|server_id| {
        previous_servers
            .iter()
            .find(|server| server.id == *server_id)
            != plan
                .servers
                .entries
                .iter()
                .find(|server| server.id == *server_id)
    });
    let mut template_names = previous_templates
        .iter()
        .map(|(name, _)| name.clone())
        .chain(plan.templates.iter().map(|(name, _)| name.clone()))
        .collect::<Vec<_>>();
    template_names.sort();
    template_names.dedup();
    template_names.retain(|name| {
        previous_templates.iter().find(|(key, _)| key == name)
            != plan.templates.iter().find(|(key, _)| key == name)
    });
    let previous_servers = previous_servers
        .iter()
        .filter(|server| server_ids.contains(&server.id))
        .cloned()
        .collect::<Vec<_>>();
    let previous_templates = previous_templates
        .iter()
        .filter(|(name, _)| template_names.contains(name))
        .cloned()
        .collect::<Vec<_>>();
    ensure!(
        previous_servers
            .iter()
            .all(|server| portable_server_refusal(server).is_none()),
        "cannot create a rollback snapshot for a changed server that looks like it contains credentials"
    );
    for (name, chart) in &previous_templates {
        ensure!(
            !team_contains_secret(chart)?,
            "cannot create a rollback snapshot for a template that looks like it contains credentials"
        );
        ensure!(
            valid_template_name(name),
            "invalid template name in rollback snapshot"
        );
    }
    let after_state_digest = kit_subset_digest(
        &plan.skills,
        &plan.servers.entries,
        &plan.templates,
        skills_changed,
        &server_ids,
        &template_names,
    )?;
    Ok(KitSnapshot {
        id: id.to_string(),
        kit_digest: kit_digest.to_string(),
        after_digest: skills_digest(&plan.skills)?,
        previous_skills: if skills_changed {
            previous_skills.to_vec()
        } else {
            Vec::new()
        },
        skills_changed: Some(skills_changed),
        after_state_digest: Some(after_state_digest),
        server_ids,
        previous_servers,
        template_names,
        previous_templates,
    })
}

fn persist_portable_plan(
    data: &Path,
    skills: &mut SkillStore,
    mcp: &mut Registry,
    plan: &PortableLibraryPlan,
) -> Result<()> {
    if mcp.entries != plan.servers.entries {
        let mut validated = Registry::default();
        for server in plan.servers.entries.iter().cloned() {
            validated.upsert(server)?;
        }
        validated.save(data, None)?;
        *mcp = validated;
    }

    if load_templates(data)? != plan.templates {
        let keep = plan
            .templates
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<HashSet<_>>();
        for name in team::list_templates(data)? {
            if !keep.contains(name.as_str()) {
                team::remove_template(data, &name)?;
            }
        }
        for (name, chart) in &plan.templates {
            team::save_template(data, name, chart)?;
        }
    }

    if skills.list() != plan.skills {
        skills.replace_all(plan.skills.clone())?;
    }
    Ok(())
}

fn restore_kit_snapshot_state(
    data: &Path,
    skills: &mut SkillStore,
    mcp: &mut Registry,
    snapshot: &KitSnapshot,
) -> Result<()> {
    if let Some(skills_changed) = snapshot.skills_changed {
        for id in &snapshot.server_ids {
            mcp.remove(id);
        }
        for server in snapshot.previous_servers.iter().cloned() {
            mcp.upsert(server)?;
        }
        if !snapshot.server_ids.is_empty() {
            mcp.save(data, None)?;
        }

        let current_names = team::list_templates(data)?;
        for name in &snapshot.template_names {
            if current_names.contains(name) {
                team::remove_template(data, name)?;
            }
        }
        for (name, chart) in &snapshot.previous_templates {
            team::save_template(data, name, chart)?;
        }
        if skills_changed {
            skills.replace_all(snapshot.previous_skills.clone())?;
        }
    } else {
        // Older snapshots only captured the skill library.
        skills.replace_all(snapshot.previous_skills.clone())?;
    }
    Ok(())
}

/// Imports supported skill text while reporting unsupported groups explicitly.
fn plan_portable_skill_subset(
    document: &Value,
    current: &[Skill],
    action: &str,
    selected: &[String],
) -> Result<(Vec<Skill>, Value)> {
    ensure!(
        is_portable_kit_document(document),
        "unsupported portable kit format or schema"
    );
    ensure!(
        matches!(action, "add" | "replace" | "skip"),
        "use add, replace, or skip"
    );
    let group = |name: &str| -> Result<&[Value]> {
        match document.get(name) {
            None | Some(Value::Null) => Ok(&[]),
            Some(Value::Array(items)) => Ok(items.as_slice()),
            _ => anyhow::bail!("portable kit field {name} must be an array"),
        }
    };
    let imported_skills = group("skills")?;
    let presets = group("connectorPresets")?;
    ensure!(
        imported_skills.len() <= 200 && presets.len() <= 200,
        "portable kit has too many skill or preset items"
    );
    let unsupported = json!({"connectorPresets":presets.len()});
    let selected_indexes = if selected.is_empty() {
        (0..imported_skills.len()).collect::<Vec<_>>()
    } else {
        let mut indexes = HashSet::new();
        for selector in selected {
            let matched = imported_skills.iter().enumerate().find(|(index, item)| {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                selector.eq_ignore_ascii_case(name)
                    || selector.eq_ignore_ascii_case(&format!("skill:{index}"))
            });
            let (index, _) =
                matched.with_context(|| format!("unknown skill selector in kit: {selector:?}"))?;
            indexes.insert(index);
        }
        let mut indexes = indexes.into_iter().collect::<Vec<_>>();
        indexes.sort_unstable();
        indexes
    };
    let mut planned = current.to_vec();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut refused = Vec::new();
    let mut seen_names = HashSet::new();
    if action == "skip" {
        skipped = selected_indexes.len();
    } else {
        for index in selected_indexes.iter().copied() {
            let item = &imported_skills[index];
            let fallback_name = item.get("name").and_then(Value::as_str).unwrap_or("skill");
            let parsed = (|| -> Result<Skill> {
                ensure!(
                    object_has_only_keys(item, &["name", "description", "files"]),
                    "skill item has fields the local skill store cannot preserve"
                );
                let files = item
                    .get("files")
                    .and_then(Value::as_array)
                    .context("skill has no text files")?;
                ensure!(
                    !files.is_empty() && files.len() <= 50,
                    "skill file count is outside 1-50"
                );
                let mut resources = Vec::with_capacity(files.len());
                for file in files {
                    ensure!(
                        object_has_only_keys(file, &["path", "text"]),
                        "skill file has fields the local store cannot preserve"
                    );
                    let path = file
                        .get("path")
                        .and_then(Value::as_str)
                        .context("skill file path is missing")?;
                    let text = file
                        .get("text")
                        .and_then(Value::as_str)
                        .context("skill file text is missing")?;
                    ensure!(
                        !private_kit_path(path),
                        "private-looking skill file paths cannot be imported"
                    );
                    ensure!(
                        !skill_contains_secret(text),
                        "skill file looks like it contains credentials"
                    );
                    resources.push(SkillFile {
                        path: path.to_string(),
                        text: text.to_string(),
                    });
                }
                let candidate = SkillStore::prepare_files(fallback_name, resources)?;
                let declared_description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .context("skill description is missing")?;
                ensure!(
                    candidate
                        .name
                        .eq_ignore_ascii_case(&crate::skills::slug(fallback_name)),
                    "skill name does not match its instruction file"
                );
                ensure!(
                    candidate.description == declared_description,
                    "skill description does not match its instruction file"
                );
                Ok(candidate)
            })();
            let candidate = match parsed {
                Ok(skill) => skill,
                Err(error) => {
                    refused.push(json!({"index":index,"reason":safe_reason(&error)}));
                    continue;
                }
            };
            if !seen_names.insert(candidate.name.to_ascii_lowercase()) {
                refused.push(json!({
                    "index": index,
                    "reason": "The kit has another skill with the same name."
                }));
                continue;
            }
            let existing = planned
                .iter()
                .position(|skill| skill.name.eq_ignore_ascii_case(&candidate.name));
            match (existing, action) {
                (Some(_), "add") => skipped += 1,
                (Some(index), "replace") => {
                    let mut replacement = candidate;
                    replacement.id = planned[index].id.clone();
                    replacement.enabled = planned[index].enabled;
                    replacement.roles = planned[index].roles.clone();
                    planned[index] = replacement;
                    imported += 1;
                }
                (None, _) => {
                    let base = crate::skills::slug(&candidate.name);
                    let mut id = base.clone();
                    for suffix in 2u32.. {
                        if planned.iter().any(|skill| skill.id == id) {
                            id = format!("{base}-{suffix}");
                        } else {
                            break;
                        }
                    }
                    let mut added = candidate;
                    added.id = id;
                    planned.push(added);
                    imported += 1;
                }
                _ => unreachable!("validated kit import action"),
            }
        }
    }
    Ok((
        planned,
        json!({
            "format": "portable",
            "supported": ["skills"],
            "selectedSkills": selected_indexes.len(),
            "imported": imported,
            "skipped": skipped,
            "refusedSkills": refused,
            "unsupportedItems": unsupported
        }),
    ))
}

struct PortableLibraryPlan {
    skills: Vec<Skill>,
    servers: Registry,
    templates: Vec<(String, Team)>,
    summary: Value,
}

struct PortableSelections<'a> {
    skills: &'a [String],
    servers: &'a [String],
    templates: &'a [String],
}

fn portable_group<'a>(document: &'a Value, field: &str) -> Result<&'a [Value]> {
    match document.get(field) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items.as_slice()),
        _ => anyhow::bail!("portable kit field {field} must be an array"),
    }
}

fn portable_indexes(items: &[Value], selected: &[String], group_name: &str) -> Result<Vec<usize>> {
    if selected.is_empty() {
        return Ok((0..items.len()).collect());
    }
    let mut indexes = HashSet::new();
    for selector in selected {
        let matched = items.iter().enumerate().find(|(index, item)| {
            item.get("id")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
                .is_some_and(|name| name.eq_ignore_ascii_case(selector))
                || selector.eq_ignore_ascii_case(&format!("{group_name}:{index}"))
        });
        let (index, _) =
            matched.with_context(|| format!("unknown {group_name} selector {selector:?}"))?;
        indexes.insert(index);
    }
    let mut indexes = indexes.into_iter().collect::<Vec<_>>();
    indexes.sort_unstable();
    Ok(indexes)
}

fn plan_portable_library(
    document: &Value,
    current_skills: &[Skill],
    current_servers: &[Server],
    current_templates: &[(String, Team)],
    action: &str,
    selected: PortableSelections<'_>,
) -> Result<PortableLibraryPlan> {
    ensure!(
        is_portable_kit_document(document),
        "unsupported portable kit format or schema"
    );
    ensure!(
        matches!(action, "add" | "replace" | "skip"),
        "use add, replace, or skip"
    );
    let skill_items = portable_group(document, "skills")?;
    let server_items = portable_group(document, "mcpServers")?;
    let preset_items = portable_group(document, "connectorPresets")?;
    let template_items = portable_group(document, "templates")?;
    ensure!(
        skill_items.len() <= 200
            && server_items.len() <= 200
            && preset_items.len() <= 200
            && template_items.len() <= 200
            && skill_items.len() + server_items.len() + preset_items.len() + template_items.len()
                <= 500,
        "portable kit contains too many items"
    );
    let (planned_skills, skill_summary) =
        plan_portable_skill_subset(document, current_skills, action, selected.skills)?;
    let selected_server_indexes = portable_indexes(server_items, selected.servers, "server")?;
    let selected_template_indexes =
        portable_indexes(template_items, selected.templates, "template")?;
    let mut registry = Registry {
        entries: current_servers.to_vec(),
    };
    let mut planned_templates = current_templates.to_vec();
    let mut imported = skill_summary["imported"].as_u64().unwrap_or(0) as usize;
    let mut skipped = skill_summary["skipped"].as_u64().unwrap_or(0) as usize;
    let mut refused_servers = Vec::new();
    let mut refused_templates = Vec::new();
    let mut seen_server_ids = HashSet::new();
    let mut seen_template_names = HashSet::new();
    if action == "skip" {
        skipped += selected_server_indexes.len() + selected_template_indexes.len();
    } else {
        for index in selected_server_indexes.iter().copied() {
            let item = &server_items[index];
            let parsed = parse_portable_server(item);
            let mut candidate = match parsed {
                Ok(server) => server,
                Err(error) => {
                    refused_servers.push(json!({"index":index,"reason":safe_reason(&error)}));
                    continue;
                }
            };
            if !seen_server_ids.insert(candidate.id.to_ascii_lowercase()) {
                refused_servers.push(json!({
                    "index":index,
                    "reason":"The kit has another server with the same id."
                }));
                continue;
            }
            let existing = registry
                .entries
                .iter()
                .find(|server| server.id.eq_ignore_ascii_case(&candidate.id))
                .map(|server| server.id.clone());
            match (existing, action) {
                (Some(_), "add") => skipped += 1,
                (Some(id), "replace") => {
                    candidate.id = id;
                    if let Err(error) = registry.upsert(candidate) {
                        refused_servers.push(json!({
                            "index":index,
                            "reason":safe_reason(&error)
                        }));
                    } else {
                        imported += 1;
                    }
                }
                (None, _) => {
                    if let Err(error) = registry.upsert(candidate) {
                        refused_servers.push(json!({
                            "index":index,
                            "reason":safe_reason(&error)
                        }));
                    } else {
                        imported += 1;
                    }
                }
                _ => unreachable!(),
            }
        }
        for index in selected_template_indexes.iter().copied() {
            let item = &template_items[index];
            let parsed = parse_portable_template(item);
            let (name, chart) = match parsed {
                Ok(template) => template,
                Err(error) => {
                    refused_templates.push(json!({"index":index,"reason":safe_reason(&error)}));
                    continue;
                }
            };
            if !seen_template_names.insert(name.to_ascii_lowercase()) {
                refused_templates.push(json!({
                    "index":index,
                    "reason":"The kit has another template with the same name."
                }));
                continue;
            }
            let existing = planned_templates
                .iter()
                .position(|(old, _)| old.eq_ignore_ascii_case(&name));
            match (existing, action) {
                (Some(_), "add") => skipped += 1,
                (Some(position), "replace") => {
                    planned_templates[position] = (name, chart);
                    imported += 1;
                }
                (None, _) => {
                    planned_templates.push((name, chart));
                    imported += 1;
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(PortableLibraryPlan {
        skills: planned_skills,
        servers: registry,
        templates: planned_templates,
        summary: json!({
            "format":"portable",
            "supported":["skills","mcpServers","templates"],
            "selectedSkills":skill_summary["selectedSkills"],
            "selectedServers":selected_server_indexes.len(),
            "selectedTemplates":selected_template_indexes.len(),
            "imported":imported,
            "skipped":skipped,
            "refusedSkills":skill_summary["refusedSkills"],
            "refusedServers":refused_servers,
            "refusedTemplates":refused_templates,
            "unsupportedItems":{"connectorPresets":preset_items.len()}
        }),
    })
}

fn safe_reason(_error: &anyhow::Error) -> String {
    "The item is invalid, unsafe, or has fields that cannot be preserved locally.".into()
}

fn object_has_only_keys(value: &Value, allowed: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object
            .keys()
            .all(|key| allowed.iter().any(|allowed| key == allowed))
    })
}

fn parse_portable_server(value: &Value) -> Result<Server> {
    const NATIVE_KEYS: &[&str] = &[
        "id",
        "command",
        "args",
        "url",
        "roles",
        "enabled",
        "headers",
        "secret_headers",
        "library_source",
        "env_overrides",
        "header_overrides",
        "env",
    ];
    const CONNECTOR_KEYS: &[&str] = &[
        "name",
        "transport",
        "command",
        "args",
        "url",
        "roles",
        "enabled",
        "env",
        "headers",
        "secretEnv",
        "secretHeaders",
        "description",
        "perProjectSecrets",
        "perProjectEnv",
    ];
    ensure!(value.is_object(), "server item is not an object");
    let server = if value.get("id").is_some() {
        ensure!(
            object_has_only_keys(value, NATIVE_KEYS),
            "server item has fields the local connector store cannot preserve"
        );
        let server: Server = serde_json::from_value(value.clone())
            .context("server fields do not match the local connector schema")?;
        ensure!(
            server.library_source.is_none()
                && server.env_overrides.is_empty()
                && server.header_overrides.is_empty(),
            "linked server effects cannot be imported from a portable kit"
        );
        server
    } else {
        ensure!(
            object_has_only_keys(value, CONNECTOR_KEYS),
            "connector item has fields the local connector store cannot preserve"
        );
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .context("connector name is missing")?;
        let transport = value
            .get("transport")
            .and_then(Value::as_str)
            .context("connector transport is missing")?;
        ensure!(
            matches!(transport, "stdio" | "http" | "sse"),
            "connector transport is unsupported"
        );
        ensure!(
            value
                .get("description")
                .is_none_or(|value| value.as_str() == Some("")),
            "connector description cannot be preserved by the local connector store"
        );
        ensure!(
            value
                .get("secretEnv")
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
            "secret environment slots cannot be represented by the local connector store"
        );
        ensure!(
            value
                .get("perProjectSecrets")
                .is_none_or(|value| value.as_bool() == Some(false))
                && value
                    .get("perProjectEnv")
                    .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
            "project-scoped connector settings cannot be represented by the local connector store"
        );
        let command = value
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let url = value.get("url").and_then(Value::as_str).map(str::to_owned);
        match transport {
            "stdio" => ensure!(
                command.is_some() && url.is_none(),
                "stdio connector must have only a command"
            ),
            _ => ensure!(
                url.is_some() && command.is_none(),
                "remote connector must have only an address"
            ),
        }
        let mut server = Server::new(name);
        server.command = command;
        server.args = value
            .get("args")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("connector arguments are invalid")?
            .unwrap_or_default();
        server.url = url;
        server.roles = value
            .get("roles")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("connector role scope is invalid")?
            .unwrap_or_default();
        server.enabled = value
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        server.env = value
            .get("env")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("connector environment mapping is invalid")?
            .unwrap_or_default();
        server.headers = value
            .get("headers")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("connector headers are invalid")?
            .unwrap_or_default();
        server.secret_headers = value
            .get("secretHeaders")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .context("connector secret header names are invalid")?
            .unwrap_or_default();
        server
    };
    ensure!(
        portable_server_refusal(&server).is_none(),
        "server contains local overrides, secret-like values, or process-changing environment mappings"
    );
    let mut validator = Registry::default();
    validator.upsert(server.clone())?;
    Ok(server)
}

fn validate_team_wire_shape(value: &Value) -> Result<()> {
    ensure!(
        object_has_only_keys(value, &["roles"]),
        "team template has fields the local team store cannot preserve"
    );
    let roles = value
        .get("roles")
        .and_then(Value::as_array)
        .context("team template roles are invalid")?;
    const ROLE_KEYS: &[&str] = &[
        "slug",
        "name",
        "reports_to",
        "instructions",
        "connection",
        "model",
        "tier",
        "effort",
        "staffing",
        "read_only",
    ];
    for role in roles {
        ensure!(
            object_has_only_keys(role, ROLE_KEYS),
            "template role has fields the local role store cannot preserve"
        );
        if let Some(staffing) = role.get("staffing") {
            ensure!(
                staffing.is_null()
                    || object_has_only_keys(staffing, &["mode", "min_tier", "max_effort"]),
                "template staffing settings contain unsupported fields"
            );
        }
    }
    Ok(())
}

fn parse_portable_template(value: &Value) -> Result<(String, Team)> {
    ensure!(
        object_has_only_keys(value, &["name", "team"]),
        "template item has fields the local team store cannot preserve"
    );
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .context("template name is missing")?
        .to_string();
    ensure!(
        valid_template_name(&name),
        "template name is not a valid local slug"
    );
    let team_value = value.get("team").context("template team is missing")?;
    validate_team_wire_shape(team_value)?;
    let chart: Team = serde_json::from_value(team_value.clone())
        .context("template roles do not match the local team schema")?;
    ensure!(
        !team_contains_secret(&chart)?,
        "template role data looks like it contains credentials"
    );
    // Reuse the authoritative store validator without touching the active data directory.
    let validation_dir =
        tempfile::tempdir().context("create temporary template validation directory")?;
    team::save_template(validation_dir.path(), &name, &chart)?;
    Ok((name, chart))
}

fn required(project: Option<&Project>) -> Result<&Project> {
    project.context("register the project with init first")
}

#[cfg(test)]
mod kit_tests {
    use super::*;

    fn foreign_portable_kit(body: &str) -> Value {
        json!({
            "format": "sample.kit/1",
            "exportedAt": "2026-01-01T00:00:00.000Z",
            "appVersion": "test",
            "platform": "test",
            "skills": [{
                "name": "review-checks",
                "description": "Apply focused source review before approving changes.",
                "files": [
                    {"path": "SKILL.md", "text": format!("---\nname: review-checks\ndescription: Apply focused source review before approving changes.\n---\n\n{body}\n")},
                    {"path": "references/checklist.md", "text": "Check correctness and safety.\n"}
                ]
            }],
            "mcpServers": [{"name":"not-supported-here"}],
            "connectorPresets": [],
            "templates": []
        })
    }

    #[test]
    fn legacy_native_kit_schema_remains_readable() {
        let legacy = json!({
            "schema": 1,
            "skills": [{
                "id":"review-checks", "name":"Review Checks", "description":"old", "body":"check", "roles":[], "enabled":true
            }],
            "servers": [],
            "templates": []
        });
        let kit: Pack = serde_json::from_value(legacy).unwrap();
        assert_eq!(kit.schema, 1);
        assert!(kit.format.is_empty());
        assert!(kit.skills[0].files.is_empty());

        let current = Pack {
            format: NATIVE_KIT_FORMAT.into(),
            schema: 2,
            skills: kit.skills,
            servers: Vec::new(),
            templates: Vec::new(),
        };
        let decoded: Pack = serde_json::from_value(serde_json::to_value(current).unwrap()).unwrap();
        assert_eq!(decoded.format, NATIVE_KIT_FORMAT);
        assert_eq!(decoded.schema, 2);

        let old_format = json!({
            "format": LEGACY_NATIVE_KIT_FORMAT,
            "schema": 2,
            "skills": [],
            "servers": [],
            "templates": []
        });
        let preview = preview_kit(&serde_json::to_vec(&old_format).unwrap(), &old_format).unwrap();
        assert_eq!(preview["format"], LEGACY_NATIVE_KIT_FORMAT);
    }

    #[test]
    fn portable_kit_imports_supported_skill_items_and_reports_other_groups() {
        let document = foreign_portable_kit("Read the checklist before reviewing changes.");
        let mut store = Vec::new();
        let first_plan = plan_portable_library(
            &document,
            &store,
            &[],
            &[],
            "add",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap();
        let first = first_plan.summary;
        assert_eq!(first["imported"], 1);
        assert_eq!(first["unsupportedItems"]["connectorPresets"], 0);
        assert_eq!(first["refusedServers"].as_array().unwrap().len(), 1);
        store = first_plan.skills;
        assert_eq!(store[0].files.len(), 2);

        let again = plan_portable_library(
            &document,
            &store,
            &[],
            &[],
            "add",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap()
        .summary;
        assert_eq!(again["imported"], 0);
        assert_eq!(again["skipped"], 1);
        assert_eq!(store.len(), 1);

        let replaced_plan = plan_portable_library(
            &foreign_portable_kit("Read the checklist and verify the final change."),
            &store,
            &[],
            &[],
            "replace",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap();
        let replaced = replaced_plan.summary;
        assert_eq!(replaced["imported"], 1);
        store = replaced_plan.skills;
        assert!(store[0].body.contains("verify the final change"));

        let invalid = json!({
            "format":"sample.kit/1",
            "skills":[{"name":"bad","description":"Review potentially unsafe paths carefully.","files":[{"path":"../escape","text":"x"}]}]
        });
        let refused = plan_portable_library(
            &invalid,
            &store,
            &[],
            &[],
            "add",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap()
        .summary;
        assert_eq!(refused["refusedSkills"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn previous_rydex_portable_format_remains_importable() {
        let mut old = foreign_portable_kit("Read the checklist before reviewing changes.");
        old["format"] = json!(LEGACY_PORTABLE_KIT_FORMAT);
        assert!(is_portable_kit_document(&old));
    }

    #[test]
    fn portable_skill_kit_roundtrips_supporting_text_and_omits_private_files() {
        let source = Skill {
            id: "review-checks".into(),
            name: "Review Checks".into(),
            description: "Apply focused source review before approving changes.".into(),
            body: "Read the checklist before reviewing changes.".into(),
            roles: vec!["reviewer".into()],
            enabled: false,
            files: vec![
                SkillFile {
                    path: "references/checklist.md".into(),
                    text: "Check correctness and safety.".into(),
                },
                SkillFile {
                    path: ".env".into(),
                    text: "SECRET=not-exported".into(),
                },
                SkillFile {
                    path: "config.env".into(),
                    text: "DATABASE_URL=${DATABASE_URL}".into(),
                },
                SkillFile {
                    path: "private/key.pem".into(),
                    text: "not exported".into(),
                },
            ],
        };
        let (document, notes) = build_portable_kit(&[source], &[], &[]).unwrap();
        let exported = document["skills"][0]["files"].as_array().unwrap();
        assert_eq!(document["format"], PORTABLE_KIT_FORMAT);
        assert_eq!(exported.len(), 2);
        assert!(notes.len() == 1);
        assert!(document["mcpServers"].as_array().unwrap().is_empty());

        let mut target = vec![Skill {
            id: "review-checks".into(),
            name: "review-checks".into(),
            description: "Local description stays valid.".into(),
            body: "Old body".into(),
            roles: vec!["reviewer".into()],
            enabled: false,
            files: Vec::new(),
        }];
        let (planned, summary) =
            plan_portable_skill_subset(&document, &target, "replace", &["review-checks".into()])
                .unwrap();
        assert_eq!(summary["imported"], 1);
        assert_eq!(planned[0].roles, vec!["reviewer"]);
        assert!(!planned[0].enabled);
        assert!(planned[0].body.contains("Read the checklist"));
        assert_eq!(planned[0].files.len(), 2);
        target.clear();
    }

    #[test]
    fn portable_kit_roundtrips_connector_scope_and_template_hierarchy() {
        let mut connector = Server::new("docs");
        connector.url = Some("https://example.com/mcp".into());
        connector.roles = vec!["reviewer".into()];
        connector.enabled = false;
        connector.secret_headers = vec!["Authorization".into()];

        let mut root = crate::team::Role::new("assistant", "Assistant");
        root.instructions = "Coordinate the team.".into();
        let mut reviewer = crate::team::Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("assistant".into());
        reviewer.instructions = "Review the proposed change.".into();
        let source_team = Team {
            roles: vec![root, reviewer],
        };

        let (document, notes) = build_portable_kit(
            &[],
            std::slice::from_ref(&connector),
            &[("engineering".into(), source_team.clone())],
        )
        .unwrap();
        assert!(notes.is_empty());
        assert_eq!(document["mcpServers"][0]["roles"], json!(["reviewer"]));
        assert_eq!(document["mcpServers"][0]["enabled"], false);
        assert_eq!(
            document["mcpServers"][0]["secret_headers"],
            json!(["Authorization"])
        );
        assert_eq!(
            document["templates"][0]["team"]["roles"][1]["reports_to"],
            "assistant"
        );
        let serialized = serde_json::to_string(&document).unwrap();
        assert!(!serialized.contains("access_token"));
        assert!(!serialized.contains("refresh_token"));

        let plan = plan_portable_library(
            &document,
            &[],
            &[],
            &[],
            "add",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap();
        assert_eq!(plan.summary["imported"], 2);
        assert_eq!(plan.servers.entries[0].roles, vec!["reviewer"]);
        assert!(!plan.servers.entries[0].enabled);
        assert_eq!(
            plan.servers.entries[0].secret_headers,
            vec!["Authorization"]
        );
        assert_eq!(plan.templates[0].1, source_team);

        let mut unsupported = document.clone();
        unsupported["templates"][0]["description"] =
            json!("Not representable in the local template store");
        let refused = plan_portable_library(
            &unsupported,
            &[],
            &[],
            &[],
            "add",
            PortableSelections {
                skills: &[],
                servers: &[],
                templates: &[],
            },
        )
        .unwrap();
        assert_eq!(
            refused.summary["refusedTemplates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let mut credentialed = Server::new("unsafe");
        credentialed.url = Some("https://example.com/mcp".into());
        credentialed
            .headers
            .insert("X-Api-Key".into(), "not-exported".into());
        let (safe_document, notes) =
            build_portable_kit(&[], &[connector, credentialed], &[]).unwrap();
        assert_eq!(safe_document["mcpServers"].as_array().unwrap().len(), 1);
        assert_eq!(notes.len(), 1);
        assert!(
            !serde_json::to_string(&safe_document)
                .unwrap()
                .contains("not-exported")
        );
    }

    #[test]
    fn kit_preview_returns_the_exact_file_digest_and_refuses_symlinks() {
        let bytes = serde_json::to_vec(&foreign_portable_kit("Read the checklist.")).unwrap();
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        let preview = preview_kit(&bytes, &document).unwrap();
        assert_eq!(preview["digest"], digest_bytes(&bytes));
        assert_eq!(preview["format"], "portable");
        assert_eq!(preview["skills"], 1);
        assert_eq!(preview["mcpServers"], 1);
        assert_eq!(preview["unsupportedItems"]["connectorPresets"], 0);

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&real, bytes).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_kit_bytes(&link).is_err());
    }

    #[tokio::test]
    async fn kit_apply_checks_preview_digest_and_rolls_back_only_its_own_snapshot() {
        let data = tempfile::tempdir().unwrap();
        let kit_dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let app = App::open(Some(data.path().to_path_buf())).unwrap();
        let mut library = SkillStore::open(&app.data_dir, None).unwrap();
        let mut original = library
            .create(
                "review-checks",
                "Keep local review workflow settings intact.",
                "Old instructions.",
                vec!["reviewer".into()],
            )
            .unwrap();
        original.enabled = false;
        library.update(original.clone()).unwrap();

        let bytes = serde_json::to_vec(&foreign_portable_kit(
            "New instructions from the portable kit.",
        ))
        .unwrap();
        let kit_file = kit_dir.path().join("portable.json");
        std::fs::write(&kit_file, &bytes).unwrap();
        let digest = digest_bytes(&bytes);

        let stale = Library::Kit {
            command: Kit::Apply {
                file: kit_file.clone(),
                digest: "0".repeat(64),
                action: "replace".into(),
                skills: Vec::new(),
                servers: Vec::new(),
                templates: Vec::new(),
                yes: true,
            },
        }
        .run(&app, None, Format::Json)
        .await;
        assert!(stale.is_err());
        assert_eq!(
            SkillStore::open(&app.data_dir, None)
                .unwrap()
                .get("review-checks")
                .unwrap()
                .body,
            "Old instructions."
        );

        Library::Kit {
            command: Kit::Apply {
                file: kit_file,
                digest,
                action: "replace".into(),
                skills: Vec::new(),
                servers: Vec::new(),
                templates: Vec::new(),
                yes: true,
            },
        }
        .run(&app, None, Format::Json)
        .await
        .unwrap();
        let changed = SkillStore::open(&app.data_dir, None).unwrap();
        assert!(
            changed
                .get("review-checks")
                .unwrap()
                .body
                .contains("New instructions")
        );
        assert!(!changed.get("review-checks").unwrap().enabled);

        let rollback_dir = app.data_dir.join("kits").join("rollback");
        let snapshot = std::fs::read_dir(&rollback_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .trim_end_matches(".json")
            .to_string();
        Library::Kit {
            command: Kit::Rollback {
                snapshot: snapshot.clone(),
                yes: true,
            },
        }
        .run(&app, None, Format::Json)
        .await
        .unwrap();
        let restored = SkillStore::open(&app.data_dir, None).unwrap();
        let after = restored.get("review-checks").unwrap();
        assert_eq!(after.body, "Old instructions.");
        assert_eq!(after.roles, original.roles);
        assert!(!after.enabled);
        assert!(!rollback_dir.join(format!("{snapshot}.json")).exists());
    }

    #[tokio::test]
    async fn portable_kit_apply_rolls_back_only_changed_connector_and_template_items() {
        let data = tempfile::tempdir().unwrap();
        let kit_dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let app = App::open(Some(data.path().to_path_buf())).unwrap();

        let mut old_connector = Server::new("docs");
        old_connector.command = Some("safe-command".into());
        old_connector.roles = vec!["writer".into()];
        let mut registry = Registry::load(&app.data_dir, None).unwrap();
        registry.upsert(old_connector.clone()).unwrap();
        registry.save(&app.data_dir, None).unwrap();

        let old_team = Team {
            roles: vec![crate::team::Role::new("assistant", "Assistant")],
        };
        team::save_template(&app.data_dir, "staff", &old_team).unwrap();

        let mut next_connector = Server::new("docs");
        next_connector.url = Some("https://example.com/mcp".into());
        next_connector.roles = vec!["reviewer".into()];
        let mut root = crate::team::Role::new("assistant", "Assistant");
        root.instructions = "Coordinate the team.".into();
        let mut child = crate::team::Role::new("reviewer", "Reviewer");
        child.reports_to = Some("assistant".into());
        let next_team = Team {
            roles: vec![root, child],
        };
        let (document, _) = build_portable_kit(
            &[],
            &[next_connector],
            &[("staff".into(), next_team.clone())],
        )
        .unwrap();
        let bytes = serde_json::to_vec(&document).unwrap();
        let kit_file = kit_dir.path().join("portable.json");
        std::fs::write(&kit_file, &bytes).unwrap();
        let digest = digest_bytes(&bytes);

        Library::Kit {
            command: Kit::Apply {
                file: kit_file,
                digest,
                action: "replace".into(),
                skills: Vec::new(),
                servers: vec!["docs".into()],
                templates: vec!["staff".into()],
                yes: true,
            },
        }
        .run(&app, None, Format::Json)
        .await
        .unwrap();
        let changed = Registry::load(&app.data_dir, None).unwrap();
        assert_eq!(changed.get("docs").unwrap().roles, vec!["reviewer"]);
        assert_eq!(
            team::load_template(&app.data_dir, "staff").unwrap(),
            next_team
        );

        let rollback_dir = app.data_dir.join("kits").join("rollback");
        let snapshot = std::fs::read_dir(&rollback_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .trim_end_matches(".json")
            .to_string();
        let mut registry = Registry::load(&app.data_dir, None).unwrap();
        let mut unrelated = Server::new("unrelated");
        unrelated.command = Some("other-command".into());
        registry.upsert(unrelated.clone()).unwrap();
        registry.save(&app.data_dir, None).unwrap();
        team::save_template(&app.data_dir, "later", &old_team).unwrap();

        Library::Kit {
            command: Kit::Rollback {
                snapshot: snapshot.clone(),
                yes: true,
            },
        }
        .run(&app, None, Format::Json)
        .await
        .unwrap();
        let restored = Registry::load(&app.data_dir, None).unwrap();
        assert_eq!(restored.get("docs"), Some(&old_connector));
        assert_eq!(restored.get("unrelated"), Some(&unrelated));
        assert_eq!(
            team::load_template(&app.data_dir, "staff").unwrap(),
            old_team
        );
        assert!(
            team::list_templates(&app.data_dir)
                .unwrap()
                .contains(&"later".into())
        );
        assert!(!rollback_dir.join(format!("{snapshot}.json")).exists());
    }

    #[tokio::test]
    async fn outputs_refresh_cli_updates_snapshots_and_keeps_missing_artifacts() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(workspace.path().join("report.md"), "draft").unwrap();
        std::fs::write(workspace.path().join("removed.md"), "old").unwrap();
        let app = App::open(Some(data.path().to_path_buf())).unwrap();
        let project = app
            .projects
            .add(workspace.path(), Some("refresh-cli-test"))
            .unwrap();
        let mut store = outputs::Store::open(&app.data_dir, &project.id).unwrap();
        store
            .register(&project.path, PathBuf::from("report.md").as_path(), "run-1")
            .unwrap();
        store
            .register(
                &project.path,
                PathBuf::from("removed.md").as_path(),
                "run-1",
            )
            .unwrap();
        std::fs::write(workspace.path().join("report.md"), "final").unwrap();
        std::fs::remove_file(workspace.path().join("removed.md")).unwrap();

        Library::Outputs {
            command: Some(Outputs::Refresh {
                run: Some("cli-refresh".into()),
            }),
        }
        .run(&app, Some(&project), Format::Json)
        .await
        .unwrap();

        let refreshed = outputs::Store::open(&app.data_dir, &project.id).unwrap();
        let report = refreshed.find("report.md").unwrap();
        assert_eq!(report.versions.len(), 2);
        assert_eq!(report.versions[1].run, "cli-refresh");
        assert_eq!(refreshed.find("removed.md").unwrap().versions.len(), 1);
    }

    #[tokio::test]
    async fn outputs_restore_requires_confirmation_and_records_the_rollback() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(workspace.path().join("report.md"), "draft").unwrap();
        let app = App::open(Some(data.path().to_path_buf())).unwrap();
        let project = app
            .projects
            .add(workspace.path(), Some("restore-cli-test"))
            .unwrap();
        let mut store = outputs::Store::open(&app.data_dir, &project.id).unwrap();
        store
            .register(&project.path, Path::new("report.md"), "run-1")
            .unwrap();
        std::fs::write(workspace.path().join("report.md"), "final").unwrap();
        store
            .register(&project.path, Path::new("report.md"), "run-2")
            .unwrap();

        let declined = Library::Outputs {
            command: Some(Outputs::Restore {
                output: "report.md".into(),
                version: 1,
                yes: false,
            }),
        }
        .run(&app, Some(&project), Format::Json)
        .await;
        assert!(declined.is_err());
        assert_eq!(
            std::fs::read(workspace.path().join("report.md")).unwrap(),
            b"final"
        );

        Library::Outputs {
            command: Some(Outputs::Restore {
                output: "report.md".into(),
                version: 1,
                yes: true,
            }),
        }
        .run(&app, Some(&project), Format::Json)
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(workspace.path().join("report.md")).unwrap(),
            b"draft"
        );
        let restored = outputs::Store::open(&app.data_dir, &project.id).unwrap();
        let versions = &restored.find("report.md").unwrap().versions;
        assert_eq!(versions.len(), 3);
        assert_eq!(versions[2].run, "rollback-v1");
    }
}
