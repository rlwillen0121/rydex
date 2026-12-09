//! Native MCP server registry and a real local stdio probe.
//!
//! Safety invariants:
//!
//! * No secrets at rest: [`Server::env`] maps a child environment variable
//!   name to the *name* of an environment variable in the operator's own
//!   environment that holds the value. Only names are ever serialized.
//! * The stdio probe spawns the explicitly configured command directly. It
//!   never routes through a shell, clears the child environment (only `PATH`
//!   plus operator-mapped variables are passed), discards stderr, bounds the
//!   amount of stdout read per line, and enforces an 8 second total deadline.
//! * Registry URLs are restricted to `https://` and loopback `http://`.
//!
//! Note on `crate::state`: the shared state module is not present in this
//! tree yet. The helpers it is specified to provide ([`state::private_dir`],
//! [`state::read`], [`state::write`]) are implemented here with the specified
//! signatures so this file compiles standalone; the module can be lifted to
//! `src/state.rs` unchanged once the crate grows it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// MCP protocol revision negotiated by the probe.
pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// Total wall-clock budget for one stdio probe, deadline included.
const PROBE_DEADLINE: Duration = Duration::from_secs(8);

/// Largest single JSON-RPC line the probe will read from a server.
const MAX_RESPONSE_LINE: usize = 1 << 20; // 1 MiB

// ---------------------------------------------------------------------------
// Shared state helpers (crate::state surface; see module note above)
// ---------------------------------------------------------------------------

use crate::state;

pub mod assist;
pub mod oauth;

// Registry
// ---------------------------------------------------------------------------

/// One configured MCP server.
///
/// `env` values are names of environment variables in the operator's own
/// environment that supply the secret; values are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: String,
    /// Program to spawn for a local stdio server. Never run through a shell.
    pub command: Option<String>,
    pub args: Vec<String>,
    /// Remote endpoint: `https://...` or loopback `http://...`.
    pub url: Option<String>,
    pub roles: Vec<String>,
    pub enabled: bool,
    /// Non-secret HTTP headers. Sensitive headers belong in the encrypted vault.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Names of HTTP headers whose values are stored in the encrypted vault.
    #[serde(default)]
    pub secret_headers: Vec<String>,
    /// Library entry id for an explicit project link. Missing means project-owned credentials only.
    #[serde(default)]
    pub library_source: Option<String>,
    /// Non-secret stdio environment overrides for a project link. Values are names of operator
    /// environment variables, never secret values.
    #[serde(default)]
    pub env_overrides: BTreeMap<String, String>,
    /// Non-sensitive HTTP headers that a project link may override.
    #[serde(default)]
    pub header_overrides: BTreeMap<String, String>,
    /// child variable name -> operator environment variable name.
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectorInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub variant: &'static str,
    pub url: &'static str,
    pub authentication: &'static str,
    pub read_only: bool,
    pub description: &'static str,
    pub docs_url: &'static str,
    pub aliases: &'static str,
}

const CONNECTOR_CATALOG: &[ConnectorInfo] = &[
    ConnectorInfo {
        id: "github",
        name: "GitHub",
        variant: "readonly",
        url: "https://api.githubcopilot.com/mcp/",
        authentication: "token",
        read_only: true,
        description: "Read repositories, issues, pull requests, and code on GitHub.",
        docs_url: "https://github.com/github/github-mcp-server/blob/main/docs/remote-server.md",
        aliases: "git, code, repositories, pull requests, issues",
    },
    ConnectorInfo {
        id: "github",
        name: "GitHub",
        variant: "full",
        url: "https://api.githubcopilot.com/mcp/",
        authentication: "token",
        read_only: false,
        description: "Read and write GitHub data allowed by the token.",
        docs_url: "https://github.com/github/github-mcp-server/blob/main/docs/remote-server.md",
        aliases: "git, code, repositories, pull requests, issues",
    },
    ConnectorInfo {
        id: "linear",
        name: "Linear",
        variant: "readonly",
        url: "https://mcp.linear.app/mcp/readonly",
        authentication: "oauth",
        read_only: true,
        description: "Find and read Linear issues, projects, and comments.",
        docs_url: "https://linear.app/docs/mcp",
        aliases: "issues, tickets, bugs, project management",
    },
    ConnectorInfo {
        id: "linear",
        name: "Linear",
        variant: "full",
        url: "https://mcp.linear.app/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Read and write Linear issues and projects.",
        docs_url: "https://linear.app/docs/mcp",
        aliases: "issues, tickets, bugs, project management",
    },
    ConnectorInfo {
        id: "notion",
        name: "Notion",
        variant: "full",
        url: "https://mcp.notion.com/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Search and read Notion pages and databases.",
        docs_url: "https://developers.notion.com/docs/mcp",
        aliases: "wiki, notes, pages, knowledge base",
    },
    ConnectorInfo {
        id: "microsoft-learn",
        name: "Microsoft Learn",
        variant: "public",
        url: "https://learn.microsoft.com/api/mcp",
        authentication: "none",
        read_only: true,
        description: "Search public Microsoft and Azure documentation.",
        docs_url: "https://learn.microsoft.com/en-us/training/support/mcp",
        aliases: "microsoft docs, azure docs, documentation",
    },
    ConnectorInfo {
        id: "aws-knowledge",
        name: "AWS Knowledge",
        variant: "public",
        url: "https://knowledge-mcp.global.api.aws",
        authentication: "none",
        read_only: true,
        description: "Search public AWS documentation and guidance.",
        docs_url: "https://awslabs.github.io/mcp/servers/aws-knowledge-mcp-server",
        aliases: "aws docs, amazon docs, cloud docs",
    },
    ConnectorInfo {
        id: "deepwiki",
        name: "DeepWiki",
        variant: "public",
        url: "https://mcp.deepwiki.com/mcp",
        authentication: "none",
        read_only: true,
        description: "Ask questions about public GitHub repositories and generated documentation.",
        docs_url: "https://docs.devin.ai/work-with-devin/deepwiki-mcp",
        aliases: "repository docs, code questions, wiki",
    },
    ConnectorInfo {
        id: "context7",
        name: "Context7",
        variant: "free",
        url: "https://mcp.context7.com/mcp",
        authentication: "none",
        read_only: true,
        description: "Fetch current documentation and examples for libraries and frameworks.",
        docs_url: "https://context7.com/docs/resources/all-clients",
        aliases: "library docs, package docs, frameworks",
    },
    ConnectorInfo {
        id: "context7",
        name: "Context7",
        variant: "key",
        url: "https://mcp.context7.com/mcp",
        authentication: "token",
        read_only: true,
        description: "Fetch current documentation with your Context7 API key.",
        docs_url: "https://context7.com/docs/resources/all-clients",
        aliases: "library docs, package docs, frameworks",
    },
    ConnectorInfo {
        id: "exa",
        name: "Exa",
        variant: "free",
        url: "https://mcp.exa.ai/mcp",
        authentication: "none",
        read_only: true,
        description: "Search the web and read pages for research.",
        docs_url: "https://docs.exa.ai/reference/exa-mcp",
        aliases: "web search, research, crawl",
    },
    ConnectorInfo {
        id: "exa",
        name: "Exa",
        variant: "key",
        url: "https://mcp.exa.ai/mcp",
        authentication: "token",
        read_only: true,
        description: "Search the web and read pages using your Exa plan.",
        docs_url: "https://docs.exa.ai/reference/exa-mcp",
        aliases: "web search, research, crawl",
    },
    ConnectorInfo {
        id: "sentry",
        name: "Sentry",
        variant: "full",
        url: "https://mcp.sentry.dev/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Look up Sentry issues, events, and releases.",
        docs_url: "https://docs.sentry.io/product/sentry-mcp/",
        aliases: "errors, crashes, observability",
    },
    ConnectorInfo {
        id: "stripe",
        name: "Stripe",
        variant: "oauth",
        url: "https://mcp.stripe.com",
        authentication: "oauth",
        read_only: false,
        description: "Look up Stripe customers, payments, and subscriptions.",
        docs_url: "https://docs.stripe.com/mcp",
        aliases: "payments, billing, invoices",
    },
    ConnectorInfo {
        id: "stripe",
        name: "Stripe",
        variant: "key",
        url: "https://mcp.stripe.com",
        authentication: "token",
        read_only: false,
        description: "Access Stripe through a restricted agent API key.",
        docs_url: "https://docs.stripe.com/mcp",
        aliases: "payments, billing, invoices",
    },
    ConnectorInfo {
        id: "figma",
        name: "Figma",
        variant: "full",
        url: "https://mcp.figma.com/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Read Figma files, frames, and design tokens.",
        docs_url: "https://help.figma.com/hc/en-us/articles/32132100833559",
        aliases: "design, mockups, prototypes, ui",
    },
    ConnectorInfo {
        id: "supabase",
        name: "Supabase",
        variant: "readonly",
        url: "https://mcp.supabase.com/mcp?read_only=true",
        authentication: "oauth",
        read_only: true,
        description: "Inspect Supabase projects, tables, logs, and docs with read-only SQL.",
        docs_url: "https://supabase.com/docs/guides/getting-started/mcp",
        aliases: "database, postgres, sql, backend",
    },
    ConnectorInfo {
        id: "supabase",
        name: "Supabase",
        variant: "full",
        url: "https://mcp.supabase.com/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Manage Supabase projects, tables, logs, and docs.",
        docs_url: "https://supabase.com/docs/guides/getting-started/mcp",
        aliases: "database, postgres, sql, backend",
    },
    ConnectorInfo {
        id: "cloudflare",
        name: "Cloudflare",
        variant: "oauth",
        url: "https://mcp.cloudflare.com/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Work with Cloudflare Workers, DNS, storage, and docs.",
        docs_url: "https://developers.cloudflare.com/agents/model-context-protocol/mcp-servers-for-cloudflare/",
        aliases: "workers, dns, cdn, edge",
    },
    ConnectorInfo {
        id: "cloudflare",
        name: "Cloudflare",
        variant: "token",
        url: "https://mcp.cloudflare.com/mcp",
        authentication: "token",
        read_only: false,
        description: "Access Cloudflare using a scoped API token.",
        docs_url: "https://developers.cloudflare.com/agents/model-context-protocol/mcp-servers-for-cloudflare/",
        aliases: "workers, dns, cdn, edge",
    },
    ConnectorInfo {
        id: "datadog",
        name: "Datadog",
        variant: "us1",
        url: "https://mcp.datadoghq.com/v1/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Search Datadog logs, metrics, traces, monitors, and incidents.",
        docs_url: "https://docs.datadoghq.com/mcp_server/setup",
        aliases: "logs, metrics, traces, observability",
    },
    ConnectorInfo {
        id: "datadog",
        name: "Datadog",
        variant: "eu1",
        url: "https://mcp.datadoghq.eu/v1/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Search Datadog EU1 logs, metrics, traces, monitors, and incidents.",
        docs_url: "https://docs.datadoghq.com/mcp_server/setup",
        aliases: "logs, metrics, traces, observability",
    },
    ConnectorInfo {
        id: "vercel",
        name: "Vercel",
        variant: "full",
        url: "https://mcp.vercel.com",
        authentication: "oauth",
        read_only: false,
        description: "Look up Vercel projects, deployments, and build logs.",
        docs_url: "https://vercel.com/docs/agent-resources/vercel-mcp",
        aliases: "deployments, hosting, frontend",
    },
    ConnectorInfo {
        id: "granola",
        name: "Granola",
        variant: "full",
        url: "https://mcp.granola.ai/mcp",
        authentication: "oauth",
        read_only: true,
        description: "Search and read your Granola meeting notes and transcripts.",
        docs_url: "https://docs.granola.ai/help-center/sharing/integrations/mcp",
        aliases: "meeting notes, transcripts, meetings",
    },
    ConnectorInfo {
        id: "neon",
        name: "Neon",
        variant: "readonly",
        url: "https://mcp.neon.tech/mcp?readonly=true",
        authentication: "oauth",
        read_only: true,
        description: "Inspect Neon Postgres projects, branches, and databases.",
        docs_url: "https://neon.com/docs/ai/neon-mcp-server",
        aliases: "postgres, database, sql",
    },
    ConnectorInfo {
        id: "neon",
        name: "Neon",
        variant: "full",
        url: "https://mcp.neon.tech/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Manage Neon Postgres projects, branches, and databases.",
        docs_url: "https://neon.com/docs/ai/neon-mcp-server",
        aliases: "postgres, database, sql",
    },
    ConnectorInfo {
        id: "zapier",
        name: "Zapier",
        variant: "token",
        url: "https://mcp.zapier.com/api/v1/connect",
        authentication: "token",
        read_only: false,
        description: "Run the actions enabled in your Zapier MCP connection.",
        docs_url: "https://docs.zapier.com/mcp/overview",
        aliases: "workflows, integrations, automation",
    },
    ConnectorInfo {
        id: "gitlab",
        name: "GitLab",
        variant: "full",
        url: "https://gitlab.com/api/v4/mcp",
        authentication: "oauth",
        read_only: false,
        description: "Read GitLab issues, merge requests, pipelines, and code.",
        docs_url: "https://docs.gitlab.com/user/gitlab_duo/model_context_protocol/mcp_server",
        aliases: "git, repositories, merge requests, ci",
    },
];

pub fn connectors(filter: Option<&str>) -> Vec<ConnectorInfo> {
    let filter = filter.map(str::to_ascii_lowercase);
    CONNECTOR_CATALOG
        .iter()
        .filter(|item| {
            filter.as_ref().is_none_or(|filter| {
                item.id.contains(filter.as_str())
                    || item.name.to_ascii_lowercase().contains(filter.as_str())
                    || item.variant.contains(filter.as_str())
                    || item
                        .description
                        .to_ascii_lowercase()
                        .contains(filter.as_str())
                    || item.aliases.to_ascii_lowercase().contains(filter.as_str())
            })
        })
        .cloned()
        .collect()
}

pub fn connector_server(id: &str, variant: Option<&str>) -> Result<Server> {
    let connector = CONNECTOR_CATALOG
        .iter()
        .find(|item| item.id == id && variant.is_none_or(|variant| item.variant == variant))
        .with_context(|| format!("unknown connector or variant: {id}"))?;
    let first_variant = CONNECTOR_CATALOG
        .iter()
        .find(|item| item.id == id)
        .map(|item| item.variant)
        .unwrap_or(connector.variant);
    let server_id = if first_variant == connector.variant {
        id.to_owned()
    } else {
        format!("{id}-{}", connector.variant)
    };
    let mut server = Server::new(server_id);
    server.url = Some(connector.url.to_owned());
    if connector.read_only && matches!(id, "github") {
        server
            .headers
            .insert("X-MCP-Readonly".into(), "true".into());
    }
    if connector.authentication == "token" {
        let header = match id {
            "context7" | "exa" => "x-api-key",
            _ => "Authorization",
        };
        server.secret_headers.push(header.into());
    }
    Ok(server)
}

impl Server {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            command: None,
            args: Vec::new(),
            url: None,
            roles: Vec::new(),
            enabled: true,
            headers: BTreeMap::new(),
            secret_headers: Vec::new(),
            library_source: None,
            env_overrides: BTreeMap::new(),
            header_overrides: BTreeMap::new(),
            env: BTreeMap::new(),
        }
    }

    /// Whether this server is available to a role. An empty list grants every role.
    pub fn allows_role(&self, role: &str) -> bool {
        self.roles.is_empty() || self.roles.iter().any(|allowed| allowed == role)
    }

    /// Check that the entry is coherent and safe to store.
    fn validate(&self) -> Result<()> {
        ensure!(!self.id.trim().is_empty(), "server id is empty");
        ensure!(
            self.id
                .bytes()
                .all(|b| !b.is_ascii_control() && b != b'/' && b != b'\\'),
            "server id contains unsafe characters"
        );
        ensure!(
            self.command.is_some() || self.url.is_some(),
            "server `{}` needs a command or a url",
            self.id
        );
        if let Some(command) = &self.command {
            ensure!(!command.trim().is_empty(), "command is empty");
            ensure!(
                !command.chars().any(|c| c.is_ascii_control()),
                "command contains control characters"
            );
        }
        for arg in &self.args {
            ensure!(
                !arg.chars().any(|c| c.is_ascii_control()),
                "argument contains control characters"
            );
        }
        let mut roles = std::collections::HashSet::new();
        for role in &self.roles {
            ensure!(
                valid_role_slug(role) && roles.insert(role),
                "server role assignments must be unique valid role slugs"
            );
        }
        if let Some(url) = &self.url {
            validate_url(url).with_context(|| format!("server `{}` url", self.id))?;
        }
        for (name, source) in &self.env {
            ensure!(
                is_env_name(name),
                "env key `{name}` is not a valid environment variable name"
            );
            ensure!(
                is_env_name(source),
                "env mapping for `{name}` must reference a variable *name*"
            );
        }
        for (name, source) in &self.env_overrides {
            ensure!(
                is_env_name(name),
                "env override key `{name}` is not a valid environment variable name"
            );
            ensure!(
                is_env_name(source),
                "env override for `{name}` must reference a variable *name*"
            );
        }
        ensure!(
            self.library_source.is_some()
                || self.env_overrides.is_empty() && self.header_overrides.is_empty(),
            "configuration overrides are only valid on a linked library server"
        );
        for (name, value) in &self.headers {
            validate_header_name(name)?;
            ensure!(
                !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
                ),
                "sensitive HTTP header `{name}` must be stored in the vault"
            );
            ensure!(
                value.is_ascii() && !value.chars().any(char::is_control),
                "HTTP header `{name}` contains invalid characters"
            );
        }
        for (name, value) in &self.header_overrides {
            validate_header_name(name)?;
            ensure!(
                !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
                ),
                "sensitive HTTP header `{name}` cannot be overridden"
            );
            ensure!(
                value.is_ascii() && !value.chars().any(char::is_control),
                "HTTP header override `{name}` contains invalid characters"
            );
        }
        for name in &self.secret_headers {
            validate_header_name(name)?;
        }
        if let Some(source) = &self.library_source {
            ensure!(
                !source.trim().is_empty()
                    && source
                        .bytes()
                        .all(|b| !b.is_ascii_control() && b != b'/' && b != b'\\'),
                "linked library id contains unsafe characters"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub entries: Vec<Server>,
}

/// OAuth and connector tokens are serialized only inside the encrypted Vault value.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AuthRecord {
    pub(crate) kind: String,
    pub(crate) url: String,
    pub(crate) access_token: String,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    #[serde(default)]
    pub(crate) client_id: Option<String>,
    #[serde(default)]
    pub(crate) client_source: Option<String>,
    #[serde(default)]
    pub(crate) client_secret: Option<String>,
    #[serde(default)]
    pub(crate) token_endpoint: Option<String>,
    #[serde(default)]
    pub(crate) authorization_server: Option<String>,
    #[serde(default)]
    pub(crate) resource: Option<String>,
    #[serde(default)]
    pub(crate) redirect_uri: Option<String>,
    #[serde(default)]
    pub(crate) expires_at: Option<u64>,
    #[serde(default)]
    pub(crate) scopes: Vec<String>,
}

pub(crate) fn auth_key(scope: Option<&str>, server_id: &str) -> String {
    format!(
        "mcp:{}:{}:authorization",
        scope.unwrap_or("library"),
        server_id
    )
}

pub(crate) fn save_auth_record(
    data_dir: &Path,
    scope: Option<&str>,
    server: &Server,
    record: &AuthRecord,
) -> Result<()> {
    let lock = try_auth_lock(data_dir, &auth_key(scope, &server.id))?;
    save_auth_record_unlocked(data_dir, scope, &server.id, server, record)?;
    drop(lock);
    Ok(())
}

pub(crate) fn save_auth_record_unlocked(
    data_dir: &Path,
    scope: Option<&str>,
    server_id: &str,
    server: &Server,
    record: &AuthRecord,
) -> Result<()> {
    let endpoint = server
        .url
        .clone()
        .context("OAuth requires an HTTP MCP server")?;
    let encoded = serde_json::to_string(record).context("encode MCP authorization state")?;
    crate::vault::Vault::new(data_dir).set_connection(
        &auth_key(scope, server_id),
        endpoint,
        Some(encoded),
    )
}

pub(crate) fn save_bearer_token(
    data_dir: &Path,
    scope: Option<&str>,
    server: &Server,
    token: Option<String>,
) -> Result<()> {
    let endpoint = server
        .url
        .clone()
        .context("tokens require a remote HTTP server")?;
    let key = auth_key(scope, &server.id);
    let lock = try_auth_lock(data_dir, &key)?;
    let vault = crate::vault::Vault::new(data_dir);
    if let Some(token) = token {
        let token = token.trim();
        ensure!(!token.is_empty(), "token is empty");
        ensure!(token.len() <= 4000, "token is too long");
        ensure!(token.is_ascii(), "token must contain only ASCII characters");
        ensure!(
            !token.chars().any(char::is_control),
            "token must be a single line"
        );
        let token = token
            .split_once(' ')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, value)| value.trim())
            .unwrap_or(token);
        ensure!(!token.is_empty(), "token is empty");
        ensure!(
            token.bytes().all(|byte| byte.is_ascii_graphic()),
            "token contains invalid header characters"
        );
        let record = AuthRecord {
            kind: "token".into(),
            url: endpoint.clone(),
            access_token: token.to_owned(),
            refresh_token: None,
            client_id: None,
            client_source: None,
            client_secret: None,
            token_endpoint: None,
            authorization_server: None,
            resource: None,
            redirect_uri: None,
            expires_at: None,
            scopes: Vec::new(),
        };
        let encoded = serde_json::to_string(&record).context("encode MCP token")?;
        let result = vault.set_connection(&key, endpoint, Some(encoded));
        drop(lock);
        result
    } else {
        let result = vault.set_connection(&key, endpoint, None);
        drop(lock);
        result
    }
}

pub(crate) fn clear_auth_record(
    data_dir: &Path,
    scope: Option<&str>,
    server_id: &str,
    server: &Server,
) -> Result<()> {
    let endpoint = server
        .url
        .as_deref()
        .context("MCP authorization requires a remote HTTP server")?;
    let key = auth_key(scope, server_id);
    let lock = try_auth_lock(data_dir, &key)?;
    let result = crate::vault::Vault::new(data_dir).set_connection(&key, endpoint.to_owned(), None);
    drop(lock);
    result
}

fn auth_lock_path(data_dir: &Path, key: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let directory = data_dir.join("mcp-auth-locks");
    state::private_dir(&directory)?;
    let digest = Sha256::digest(key.as_bytes());
    Ok(directory.join(format!("{digest:x}.lock")))
}

fn try_auth_lock(data_dir: &Path, key: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(auth_lock_path(data_dir, key)?)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("MCP authorization is being updated; retry shortly")
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(crate) async fn auth_lock(data_dir: &Path, key: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = auth_lock_path(data_dir, key)?;
    loop {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(40)).await
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

pub(crate) fn load_auth_record(
    data_dir: &Path,
    scope: Option<&str>,
    server: &Server,
) -> Result<Option<(Option<String>, String, AuthRecord)>> {
    let mut candidates = Vec::new();
    if let Some(scope) = scope {
        candidates.push((Some(scope), server.id.as_str()));
        if let Some(library_id) = server.library_source.as_deref() {
            candidates.push((None, library_id));
        }
    } else {
        candidates.push((None, server.id.as_str()));
    }
    for (candidate, server_id) in candidates {
        if let Some(record) = load_auth_record_exact(data_dir, candidate, server_id, server)? {
            return Ok(Some((
                candidate.map(str::to_owned),
                server_id.to_owned(),
                record,
            )));
        }
    }
    Ok(None)
}

pub(crate) fn load_auth_record_exact(
    data_dir: &Path,
    scope: Option<&str>,
    server_id: &str,
    server: &Server,
) -> Result<Option<AuthRecord>> {
    let Some(endpoint) = server.url.as_deref() else {
        return Ok(None);
    };
    let value =
        crate::vault::Vault::new(data_dir).connection_key(&auth_key(scope, server_id), endpoint)?;
    let Some(value) = value else {
        return Ok(None);
    };
    let record: AuthRecord =
        serde_json::from_str(&value).context("MCP authorization record in vault is invalid")?;
    ensure!(
        record.url == endpoint,
        "MCP authorization belongs to a different URL"
    );
    Ok(Some(record))
}

async fn load_bearer(
    server: &Server,
    data_dir: &Path,
    scope: Option<&str>,
) -> Result<Option<String>> {
    let Some((stored_scope, stored_server_id, mut record)) =
        load_auth_record(data_dir, scope, server)?
    else {
        return Ok(None);
    };
    if record.kind == "oauth" {
        oauth::refresh_if_needed(
            data_dir,
            stored_scope.as_deref(),
            &stored_server_id,
            server,
            &mut record,
        )
        .await?;
    }
    if record.kind == "token" || record.kind == "oauth" {
        ensure!(!record.access_token.is_empty(), "MCP credential is empty");
        ensure!(
            record
                .access_token
                .bytes()
                .all(|byte| byte.is_ascii_graphic()),
            "MCP credential contains invalid header characters"
        );
        Ok(Some(record.access_token))
    } else {
        bail!("unsupported MCP authorization record")
    }
}

fn registry_path(data: &Path, project: Option<&str>) -> Result<PathBuf> {
    let dir = data.join("mcp");
    state::private_dir(&dir)?;
    let key = if let Some(project) = project {
        ensure!(
            project.len() == 64 && project.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid project id"
        );
        project
    } else {
        "library"
    };
    Ok(dir.join(format!("{key}.json")))
}

impl Registry {
    /// Load the registry, tolerating a missing file (empty registry).
    pub fn load(data: &Path, project: Option<&str>) -> Result<Registry> {
        let path = registry_path(data, project)?;
        let mut registry = match state::read::<Registry>(&path) {
            Ok(registry) => Ok(registry),
            Err(error) if is_not_found(&error) => Ok(Registry::default()),
            Err(error) => Err(error),
        }?;
        if project.is_some()
            && registry
                .entries
                .iter()
                .any(|entry| entry.library_source.is_some())
        {
            let library = Registry::load(data, None)?;
            for link in &mut registry.entries {
                let Some(source_id) = link.library_source.as_deref() else {
                    continue;
                };
                let Some(source) = library.get(source_id) else {
                    // Missing library entries stay visible to management commands but never run.
                    link.enabled = false;
                    continue;
                };
                validate_link_overrides(link, source)?;
                let mut resolved = source.clone();
                resolved.id.clone_from(&link.id);
                resolved.enabled = link.enabled;
                resolved.roles.clone_from(&link.roles);
                resolved.library_source = Some(source_id.to_owned());
                resolved.env_overrides.clone_from(&link.env_overrides);
                resolved.header_overrides.clone_from(&link.header_overrides);
                *link = resolved;
            }
        }
        Ok(registry)
    }

    /// Persist the registry, creating it if needed.
    pub fn save(&self, data: &Path, project: Option<&str>) -> Result<()> {
        for entry in &self.entries {
            entry.validate()?;
        }
        state::write(&registry_path(data, project)?, self, false)
    }

    pub fn get(&self, id: &str) -> Option<&Server> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Server> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    /// Insert or replace the entry with the same id. Validates first.
    pub fn upsert(&mut self, server: Server) -> Result<()> {
        server.validate()?;
        match self.entries.iter().position(|entry| entry.id == server.id) {
            Some(index) => self.entries[index] = server,
            None => self.entries.push(server),
        }
        Ok(())
    }

    /// Remove the entry with the given id, returning it if it existed.
    pub fn remove(&mut self, id: &str) -> Option<Server> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        Some(self.entries.remove(index))
    }
}

/// Ensure a project's non-secret overrides can only adjust existing, non-secret library settings.
fn validate_link_overrides(link: &Server, source: &Server) -> Result<()> {
    ensure!(
        link.env_overrides
            .keys()
            .all(|name| source.env.contains_key(name) && safe_env_override_name(name)),
        "linked server `{}` has an env override outside the library configuration",
        link.id
    );
    ensure!(
        link.header_overrides.keys().all(|name| {
            source
                .headers
                .keys()
                .any(|allowed| allowed.eq_ignore_ascii_case(name))
                && safe_header_override_name(name)
                && !name.eq_ignore_ascii_case("X-MCP-Readonly")
                && !source
                    .secret_headers
                    .iter()
                    .any(|secret| secret.eq_ignore_ascii_case(name))
        }),
        "linked server `{}` has a header override outside the non-secret library configuration",
        link.id
    );
    Ok(())
}

/// Apply allowlisted, non-secret configuration overrides to a project link.
pub fn update_link_overrides(
    link: &mut Server,
    source: &Server,
    env: &[(String, String)],
    headers: &[(String, String)],
    clear_env: &[String],
    clear_headers: &[String],
) -> Result<()> {
    ensure!(
        link.library_source.as_deref() == Some(source.id.as_str()),
        "server is not linked to this library entry"
    );
    let mut next = link.clone();
    for name in clear_env {
        ensure!(
            source.env.contains_key(name) && safe_env_override_name(name),
            "env override `{name}` is not a non-secret configuration entry of this library server"
        );
        next.env_overrides.remove(name);
    }
    for name in clear_headers {
        ensure!(
            source
                .headers
                .keys()
                .any(|configured| configured.eq_ignore_ascii_case(name))
                && safe_header_override_name(name)
                && !name.eq_ignore_ascii_case("X-MCP-Readonly")
                && !source
                    .secret_headers
                    .iter()
                    .any(|secret| secret.eq_ignore_ascii_case(name)),
            "header override `{name}` is not a non-secret configuration entry of this library server"
        );
        next.header_overrides
            .retain(|saved, _| !saved.eq_ignore_ascii_case(name));
    }
    for (name, source_name) in env {
        ensure!(
            source.env.contains_key(name) && safe_env_override_name(name),
            "env override `{name}` is not a non-secret configuration entry of this library server"
        );
        ensure!(
            is_env_name(source_name),
            "env override for `{name}` must reference an environment variable name"
        );
        next.env_overrides.insert(name.clone(), source_name.clone());
    }
    let mut seen_headers = std::collections::HashSet::new();
    for (name, value) in headers {
        ensure!(
            seen_headers.insert(name.to_ascii_lowercase()),
            "duplicate header override `{name}`"
        );
        let configured_name = source
            .headers
            .keys()
            .find(|configured| configured.eq_ignore_ascii_case(name))
            .context(
                "header override is not a non-secret configuration entry of this library server",
            )?;
        ensure!(
            safe_header_override_name(name) && !name.eq_ignore_ascii_case("X-MCP-Readonly"),
            "sensitive or read-only connector guard headers cannot be overridden"
        );
        ensure!(
            !source
                .secret_headers
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(name)),
            "sensitive HTTP headers cannot be overridden"
        );
        ensure!(
            value.is_ascii() && !value.chars().any(char::is_control),
            "HTTP header override contains invalid characters"
        );
        next.header_overrides
            .insert(configured_name.clone(), value.clone());
    }
    validate_link_overrides(&next, source)?;
    next.validate()?;
    *link = next;
    Ok(())
}

fn is_not_found(error: &anyhow::Error) -> bool {
    let mut source: Option<&dyn std::error::Error> = Some(error.as_ref());
    while let Some(current) = source {
        if current
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return true;
        }
        source = current.source();
    }
    false
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn safe_env_override_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ![
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "API_KEY",
        "APIKEY",
        "AUTH",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "NODE_OPTIONS",
        "BASH_ENV",
        "DYLD_",
        "LD_PRELOAD",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

fn safe_header_override_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ![
        "authorization",
        "proxy-authorization",
        "cookie",
        "session",
        "token",
        "secret",
        "password",
        "api-key",
        "api_key",
        "apikey",
        "credential",
    ]
    .iter()
    .any(|marker| name.contains(marker))
}

fn valid_role_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_header_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'.'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'|'
                            | b'~'
                    )
            }),
        "invalid HTTP header name"
    );
    Ok(())
}

/// Allow `https` anywhere and plain `http` only on loopback hosts.
fn validate_url(url: &str) -> Result<()> {
    let url = reqwest::Url::parse(url).context("invalid MCP URL")?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    let safe_catalog_query = matches!(url.query(), Some("read_only=true" | "readonly=true"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "MCP URL needs HTTPS or loopback HTTP"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && (url.query().is_none() || safe_catalog_query)
            && url.fragment().is_none(),
        "MCP URL must not contain credentials, an unsupported query, or a fragment"
    );
    Ok(())
}

// stdio probe
// ---------------------------------------------------------------------------

/// Probe a configured server using credentials from the encrypted vault. `scope` is a project id,
/// or `None` for the shared MCP library. A project may inherit a linked library entry's credential.
pub async fn probe_scoped(
    server: &Server,
    data_dir: &Path,
    scope: Option<&str>,
) -> Result<Vec<String>> {
    let bearer = load_bearer(server, data_dir, scope).await?;
    let mut session = Session::open_with_bearer(server, None, bearer).await?;
    Ok(session
        .tools()
        .await?
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect())
}

enum Transport {
    Stdio {
        _child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    },
    Http(Endpoint),
}

struct Endpoint {
    client: reqwest::Client,
    url: String,
    session: Option<reqwest::header::HeaderValue>,
    version: Option<String>,
    headers: BTreeMap<String, String>,
    bearer: Option<String>,
}

struct Session {
    transport: Transport,
    next_id: i64,
}

impl Session {
    async fn open_with_bearer(
        server: &Server,
        workspace: Option<&Path>,
        bearer: Option<String>,
    ) -> Result<Self> {
        server.validate()?;
        let transport = if let Some(url) = &server.url {
            let mut headers = effective_headers(server);
            let bearer = apply_token_header(server, &mut headers, bearer);
            Transport::Http(Endpoint {
                client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
                url: url.clone(),
                session: None,
                version: None,
                headers,
                bearer,
            })
        } else {
            let mut command = build_command(server)?;
            if let Some(workspace) = workspace {
                command.current_dir(workspace);
            }
            let mut child = command
                .spawn()
                .with_context(|| format!("start MCP server {}", server.id))?;
            let stdin = child.stdin.take().context("MCP stdin unavailable")?;
            let stdout = BufReader::new(child.stdout.take().context("MCP stdout unavailable")?);
            Transport::Stdio {
                _child: child,
                stdin,
                stdout,
            }
        };
        let mut session = Self {
            transport,
            next_id: 1,
        };
        let init = session
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "rydex", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        let version = init["protocolVersion"]
            .as_str()
            .context("MCP handshake omitted protocolVersion")?;
        ensure!(
            matches!(
                version,
                "2024-11-05" | "2025-03-26" | "2025-06-18" | PROTOCOL_VERSION
            ),
            "unsupported MCP protocol version"
        );
        if let Transport::Http(endpoint) = &mut session.transport {
            endpoint.version = Some(version.to_owned());
        }
        session
            .exchange(
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                None,
            )
            .await?;
        Ok(session)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.exchange(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            Some(id),
        )
        .await
    }

    async fn exchange(&mut self, message: Value, id: Option<i64>) -> Result<Value> {
        tokio::time::timeout(PROBE_DEADLINE, async {
            match &mut self.transport {
                Transport::Stdio { stdin, stdout, .. } => {
                    send(stdin, &message).await?;
                    match id {
                        Some(id) => next_response(stdout, id).await,
                        None => Ok(Value::Null),
                    }
                }
                Transport::Http(endpoint) => endpoint.exchange(message, id).await,
            }
        })
        .await
        .context("MCP request exceeded its deadline")?
    }

    async fn tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..8 {
            let result = self.request("tools/list", params).await?;
            tools.extend(
                result["tools"]
                    .as_array()
                    .context("MCP tools/list omitted tools")?
                    .iter()
                    .cloned(),
            );
            match result["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor":cursor}),
                None => return Ok(tools),
            }
        }
        bail!("MCP tool list exceeded eight pages")
    }
}

impl Endpoint {
    async fn exchange(&mut self, message: Value, id: Option<i64>) -> Result<Value> {
        let mut request = self
            .client
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .json(&message);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        if let Some(token) = &self.bearer {
            request = request.bearer_auth(token);
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(version) = &self.version {
            request = request.header("MCP-Protocol-Version", version);
        }
        let mut response = request.send().await?.error_for_status()?;
        if let Some(session) = response.headers().get("Mcp-Session-Id") {
            self.session = Some(session.clone());
        }
        let Some(id) = id else {
            return Ok(Value::Null);
        };
        let stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let mut buffer = Vec::new();
        let mut event = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                buffer.len() + event.len() + chunk.len() <= MAX_RESPONSE_LINE,
                "MCP response too large"
            );
            buffer.extend_from_slice(&chunk);
            if stream {
                let mut consumed = 0;
                for line in buffer.split_inclusive(|&byte| byte == b'\n') {
                    if !line.ends_with(b"\n") {
                        break;
                    }
                    consumed += line.len();
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    if line.is_empty() && !event.is_empty() {
                        let message: Value = serde_json::from_slice(&event)?;
                        if message["id"].as_i64() == Some(id) {
                            return result(message, id);
                        }
                        event.clear();
                    } else if let Some(data) = line.strip_prefix(b"data:") {
                        event.extend_from_slice(data);
                        event.push(b'\n');
                    }
                }
                buffer.drain(..consumed);
            }
        }
        ensure!(!stream, "MCP event stream closed before the response");
        result(serde_json::from_slice(&buffer)?, id)
    }
}

pub struct Tools {
    sessions: Vec<Session>,
    names: BTreeMap<String, (usize, String)>,
    pub schemas: Vec<Value>,
}

impl Tools {
    pub async fn open(
        servers: &[Server],
        workspace: &Path,
        data_dir: Option<&Path>,
        scope: Option<&str>,
    ) -> Result<Self> {
        let mut set = Self {
            sessions: Vec::new(),
            names: BTreeMap::new(),
            schemas: Vec::new(),
        };
        for server in servers {
            let bearer = match data_dir {
                Some(data_dir) => load_bearer(server, data_dir, scope).await?,
                None => None,
            };
            let mut session = Session::open_with_bearer(server, Some(workspace), bearer).await?;
            for tool in session.tools().await? {
                let name = tool["name"].as_str().context("MCP tool name missing")?;
                let function = format!("mcp_{}_{}", server.id, name);
                let function: String = function
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                ensure!(
                    function.len() <= 64
                        && set
                            .names
                            .insert(function.clone(), (set.sessions.len(), name.into()))
                            .is_none(),
                    "MCP tool names must be unique and at most 64 characters"
                );
                ensure!(set.names.len() <= 64, "too many MCP tools in this run");
                set.schemas.push(json!({"type":"function","function":{
                    "name":function,"description":tool["description"].as_str().unwrap_or("Configured MCP tool"),
                    "parameters":tool["inputSchema"]
                }}));
            }
            set.sessions.push(session);
        }
        Ok(set)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains_key(name)
    }

    pub async fn call(&mut self, name: &str, arguments: &str) -> Result<Value> {
        let (index, tool) = self.names.get(name).context("unknown MCP tool")?;
        let arguments: Value = serde_json::from_str(arguments)?;
        ensure!(
            arguments.is_object(),
            "MCP tool arguments must be an object"
        );
        self.sessions[*index]
            .request("tools/call", json!({"name":tool,"arguments":arguments}))
            .await
    }
}

/// Build a shell-free command with a cleared environment.
fn build_command(server: &Server) -> Result<Command> {
    let program = server
        .command
        .as_deref()
        .context("no stdio command configured")?;
    ensure!(!program.trim().is_empty(), "command is empty");
    ensure!(
        !program.chars().any(|c| c.is_ascii_control()),
        "command contains control characters"
    );
    let mut command = Command::new(program);
    command
        .args(&server.args)
        .env_clear()
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // stderr is discarded: the server may print anything, we never
        // capture or grow buffers around it.
        .stderr(std::process::Stdio::null());

    // Only PATH survives from the parent environment; secrets reach the
    // child solely through operator-mapped variable names.
    if let Ok(path) = std::env::var("PATH") {
        command.env("PATH", path);
    }
    let mut environment = server.env.clone();
    environment.extend(server.env_overrides.clone());
    for (name, source) in &environment {
        // `source` is a name in the operator environment, never a secret.
        if let Ok(value) = std::env::var(source) {
            command.env(name, value);
        }
    }
    Ok(command)
}

fn effective_headers(server: &Server) -> BTreeMap<String, String> {
    let mut headers = server.headers.clone();
    for (name, value) in &server.header_overrides {
        let key = headers
            .keys()
            .find(|configured| configured.eq_ignore_ascii_case(name))
            .cloned()
            .unwrap_or_else(|| name.clone());
        headers.insert(key, value.clone());
    }
    headers
}

fn apply_token_header(
    server: &Server,
    headers: &mut BTreeMap<String, String>,
    token: Option<String>,
) -> Option<String> {
    let token = token?;
    if let Some(header) = server
        .secret_headers
        .iter()
        .find(|header| !header.eq_ignore_ascii_case("authorization"))
    {
        headers.insert(header.clone(), token);
        None
    } else {
        Some(token)
    }
}

async fn send(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    let mut line = serde_json::to_string(message).context("encode JSON-RPC message")?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .context("write to server stdin")?;
    stdin.flush().await.context("flush server stdin")?;
    Ok(())
}

/// Read bounded lines until a JSON-RPC response for `id` arrives, skipping
/// notifications and non-JSON log noise.
async fn next_response(reader: &mut BufReader<ChildStdout>, id: i64) -> Result<Value> {
    loop {
        let message = read_message(reader).await?;
        if message.get("id").and_then(Value::as_i64) == Some(id) {
            return result(message, id);
        }
    }
}

fn result(message: Value, id: i64) -> Result<Value> {
    ensure!(
        message["id"].as_i64() == Some(id),
        "unexpected MCP response id"
    );
    if let Some(error) = message.get("error") {
        bail!("MCP request {id} failed with code {}", error["code"]);
    }
    message
        .get("result")
        .cloned()
        .context("MCP response omitted result")
}

/// Read one newline-delimited line, hard-capped at [`MAX_RESPONSE_LINE`]
/// bytes. Returns an empty vector only at end of stream.
async fn read_line(reader: &mut BufReader<ChildStdout>) -> Result<Vec<u8>> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        ensure!(
            line.len() <= MAX_RESPONSE_LINE,
            "server sent a line exceeding the {MAX_RESPONSE_LINE}-byte cap"
        );
        let available = reader.fill_buf().await.context("read from server stdout")?;
        if available.is_empty() {
            return Ok(line); // end of stream
        }
        let consume = match available.iter().position(|&b| b == b'\n') {
            Some(position) => position + 1,
            None => available.len(),
        };
        ensure!(
            line.len() + consume <= MAX_RESPONSE_LINE,
            "MCP response too large"
        );
        let complete = available[consume - 1] == b'\n';
        line.extend_from_slice(&available[..consume]);
        reader.consume(consume);
        if complete {
            return Ok(line);
        }
    }
}

/// Read protocol frames until one parsable JSON message arrives. Non-JSON
/// lines are treated as log noise and skipped; servers may write
/// diagnostics to stdout between protocol frames.
async fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Value> {
    loop {
        let bytes = read_line(reader).await?;
        ensure!(!bytes.is_empty(), "server closed stdout before responding");
        let text = String::from_utf8_lossy(&bytes);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(message) => return Ok(message),
            Err(_) if text.ends_with('\n') => continue,
            Err(_) => bail!("server closed stdout mid-frame with unparsable data"),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str) -> Server {
        let mut server = Server::new(id);
        server.command = Some("mcp-server".to_string());
        server
            .env
            .insert("API_TOKEN".to_string(), "OPERATOR_TOKEN_VAR".to_string());
        server
    }

    #[test]
    fn registry_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::default();
        registry.upsert(sample("alpha")).unwrap();
        registry.upsert(sample("beta")).unwrap();
        registry.save(dir.path(), Some(&"a".repeat(64))).unwrap();

        let loaded = Registry::load(dir.path(), Some(&"a".repeat(64))).unwrap();
        assert_eq!(loaded, registry);
        assert_eq!(
            loaded.get("alpha").unwrap().command.as_deref(),
            Some("mcp-server")
        );
    }

    #[test]
    fn missing_file_loads_empty_registry() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = Registry::load(dir.path(), None).unwrap();
        assert!(loaded.entries.is_empty());
    }

    #[test]
    fn upsert_replaces_by_id_and_remove_deletes() {
        let mut registry = Registry::default();
        registry.upsert(sample("a")).unwrap();
        let mut replacement = sample("a");
        replacement.enabled = false;
        registry.upsert(replacement.clone()).unwrap();
        assert_eq!(registry.entries.len(), 1);
        assert!(!registry.get("a").unwrap().enabled);
        assert_eq!(registry.remove("a"), Some(replacement));
        assert_eq!(registry.remove("a"), None);
    }

    #[test]
    fn env_requires_names_not_values() {
        let mut server = sample("a");
        server
            .env
            .insert("API_TOKEN".to_string(), "sk-live-secret".to_string());
        let mut registry = Registry::default();
        let error = registry.upsert(server).unwrap_err().to_string();
        assert!(error.contains("variable *name*"), "{error}");
    }

    #[test]
    fn url_policy() {
        validate_url("https://mcp.example.com/sse").unwrap();
        validate_url("http://localhost:8080/mcp").unwrap();
        validate_url("http://127.0.0.1/mcp").unwrap();
        validate_url("http://[::1]:7000/mcp").unwrap();
        assert!(validate_url("http://evil.example.com").is_err());
        assert!(validate_url("ftp://mcp.example.com").is_err());
        validate_url("https://mcp.supabase.com/mcp?read_only=true").unwrap();
        assert!(validate_url("https://mcp.example.com/mcp?token=secret").is_err());
    }

    #[test]
    fn local_connector_catalog_builds_token_and_read_only_variants() {
        let catalog = connectors(None);
        assert!(catalog.len() >= 20);
        for entry in &catalog {
            connector_server(entry.id, Some(entry.variant))
                .unwrap()
                .validate()
                .unwrap();
        }
        assert!(
            connectors(Some("web search"))
                .iter()
                .any(|entry| entry.id == "exa")
        );
        let exa = connector_server("exa", Some("key")).unwrap();
        assert_eq!(exa.secret_headers, vec!["x-api-key".to_owned()]);
        exa.validate().unwrap();
        let mut headers = effective_headers(&exa);
        assert!(apply_token_header(&exa, &mut headers, Some("fixture-token".into())).is_none());
        assert_eq!(headers["x-api-key"], "fixture-token");
        let supabase = connector_server("supabase", Some("readonly")).unwrap();
        assert!(supabase.url.as_deref().unwrap().contains("read_only=true"));
        supabase.validate().unwrap();
    }

    #[test]
    fn project_links_resolve_current_library_config_and_keep_safe_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let project = "b".repeat(64);
        let mut library = Registry::default();
        let mut source = Server::new("docs");
        source.url = Some("https://docs.example/v1/mcp".into());
        source.env.insert("BASE_URL".into(), "BASE_URL".into());
        source.headers.insert("X-Region".into(), "west".into());
        library.upsert(source.clone()).unwrap();
        library.save(dir.path(), None).unwrap();

        let mut linked = source.clone();
        linked.library_source = Some("docs".into());
        linked.roles = vec!["engineer".into()];
        linked.enabled = false;
        linked
            .env_overrides
            .insert("BASE_URL".into(), "PROJECT_BASE".into());
        linked
            .header_overrides
            .insert("X-Region".into(), "east".into());
        let mut project_registry = Registry::default();
        project_registry.upsert(linked).unwrap();
        project_registry.save(dir.path(), Some(&project)).unwrap();

        let mut updated_source = source;
        updated_source.url = Some("https://docs.example/v2/mcp".into());
        updated_source
            .headers
            .insert("X-Region".into(), "central".into());
        library.upsert(updated_source).unwrap();
        library.save(dir.path(), None).unwrap();

        let resolved = Registry::load(dir.path(), Some(&project)).unwrap();
        let server = resolved.get("docs").unwrap();
        assert_eq!(server.url.as_deref(), Some("https://docs.example/v2/mcp"));
        assert_eq!(server.roles, vec!["engineer".to_owned()]);
        assert!(!server.enabled);
        assert_eq!(server.headers["X-Region"], "central");
        assert_eq!(server.header_overrides["X-Region"], "east");
        assert_eq!(server.env_overrides["BASE_URL"], "PROJECT_BASE");
        assert_eq!(effective_headers(server)["X-Region"], "east");
    }

    #[test]
    fn link_overrides_only_change_allowlisted_non_secret_fields() {
        let mut source = Server::new("vendor");
        source.url = Some("https://vendor.example/mcp".into());
        source.env.insert("REGION".into(), "VENDOR_REGION".into());
        source.env.insert("API_TOKEN".into(), "VENDOR_TOKEN".into());
        source.headers.insert("X-Region".into(), "us".into());
        source
            .headers
            .insert("X-Api-Key".into(), "stored-in-vault".into());
        source.secret_headers.push("X-Api-Key".into());
        let mut link = source.clone();
        link.library_source = Some("vendor".into());

        update_link_overrides(
            &mut link,
            &source,
            &[("REGION".into(), "PROJECT_REGION".into())],
            &[("x-region".into(), "eu".into())],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(link.env_overrides["REGION"], "PROJECT_REGION");
        assert_eq!(link.header_overrides["X-Region"], "eu");
        assert!(
            update_link_overrides(
                &mut link,
                &source,
                &[],
                &[("X-Api-Key".into(), "never-store-this".into())],
                &[],
                &[],
            )
            .is_err()
        );
        assert!(
            update_link_overrides(
                &mut link,
                &source,
                &[("API_TOKEN".into(), "PROJECT_TOKEN".into())],
                &[],
                &[],
                &[],
            )
            .is_err()
        );
        assert!(
            update_link_overrides(
                &mut link,
                &source,
                &[("UNRELATED".into(), "ANY_ENV".into())],
                &[],
                &[],
                &[],
            )
            .is_err()
        );
    }

    #[test]
    fn command_without_program_is_rejected() {
        let mut registry = Registry::default();
        let server = Server::new("empty");
        assert!(registry.upsert(server).is_err());
    }

    #[tokio::test]
    async fn scoped_probe_sends_vault_bearer_without_persisting_it_in_registry() {
        use std::io::{BufRead, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use std::thread;

        let data = tempfile::tempdir().unwrap();
        let key = data.path().join("vault.key");
        crate::vault::Vault::new(data.path())
            .init(Some(key), false)
            .unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let mut server = Server::new("github");
        server.url = Some(url.clone());
        server.secret_headers.push("Authorization".into());
        let project = "a".repeat(64);
        let token = "mcp-test-token-do-not-print";
        save_bearer_token(data.path(), Some(&project), &server, Some(token.into())).unwrap();

        let seen = Arc::new(Mutex::new(0));
        let server_seen = Arc::clone(&seen);
        let thread = thread::spawn(move || {
            for _ in 0..3 {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            assert_eq!(value.trim(), format!("Bearer {token}"));
                            *server_seen.lock().unwrap() += 1;
                        }
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; content_length];
                reader.read_exact(&mut body).unwrap();
                let message: Value = serde_json::from_slice(&body).unwrap();
                let response = if message["method"] == "initialize" {
                    json!({"jsonrpc":"2.0","id":message["id"],"result":{
                        "protocolVersion":PROTOCOL_VERSION,
                        "capabilities":{},
                        "serverInfo":{"name":"fixture","version":"1"}
                    }})
                } else if message["method"] == "tools/list" {
                    json!({"jsonrpc":"2.0","id":message["id"],"result":{"tools":[]}})
                } else {
                    Value::Null
                };
                let mut stream = stream;
                if message["id"].is_null() {
                    stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    let bytes = serde_json::to_vec(&response).unwrap();
                    stream.write_all(format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        bytes.len()
                    ).as_bytes()).unwrap();
                    stream.write_all(&bytes).unwrap();
                }
            }
        });

        let mut registry = Registry::default();
        registry.upsert(server.clone()).unwrap();
        registry.save(data.path(), Some(&project)).unwrap();
        let tools = probe_scoped(&server, data.path(), Some(&project))
            .await
            .unwrap();
        thread.join().unwrap();
        assert!(tools.is_empty());
        assert_eq!(*seen.lock().unwrap(), 3);
        let registry_text =
            std::fs::read_to_string(data.path().join("mcp").join(format!("{project}.json")))
                .unwrap();
        let sealed_text = std::fs::read_to_string(data.path().join("vault.sealed.json")).unwrap();
        assert!(!registry_text.contains(token));
        assert!(!sealed_text.contains(token));
    }
}
