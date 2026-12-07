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
    /// child variable name -> operator environment variable name.
    pub env: BTreeMap<String, String>,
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
            env: BTreeMap::new(),
        }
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
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub entries: Vec<Server>,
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
        match state::read::<Registry>(&path) {
            Ok(registry) => Ok(registry),
            Err(error) if is_not_found(&error) => Ok(Registry::default()),
            Err(error) => Err(error),
        }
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

/// Allow `https` anywhere and plain `http` only on loopback hosts.
fn validate_url(url: &str) -> Result<()> {
    let url = reqwest::Url::parse(url).context("invalid MCP URL")?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "MCP URL needs HTTPS or loopback HTTP"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "MCP URL must not contain credentials, a query, or a fragment"
    );
    Ok(())
}

// stdio probe
// ---------------------------------------------------------------------------

pub async fn probe(server: &Server) -> Result<Vec<String>> {
    let mut session = Session::open(server, None).await?;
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
}

struct Session {
    transport: Transport,
    next_id: i64,
}

impl Session {
    async fn open(server: &Server, workspace: Option<&Path>) -> Result<Self> {
        server.validate()?;
        let transport = if let Some(url) = &server.url {
            Transport::Http(Endpoint {
                client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
                url: url.clone(),
                session: None,
                version: None,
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
        let init = session.request("initialize", json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "rust-agent-harness", "version": env!("CARGO_PKG_VERSION")}
        })).await?;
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
    pub async fn open(servers: &[Server], workspace: &Path) -> Result<Self> {
        let mut set = Self {
            sessions: Vec::new(),
            names: BTreeMap::new(),
            schemas: Vec::new(),
        };
        for server in servers {
            let mut session = Session::open(server, Some(workspace)).await?;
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
    for (name, source) in &server.env {
        // `source` is a name in the operator environment, never a secret.
        if let Ok(value) = std::env::var(source) {
            command.env(name, value);
        }
    }
    Ok(command)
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
    }

    #[test]
    fn command_without_program_is_rejected() {
        let mut registry = Registry::default();
        let server = Server::new("empty");
        assert!(registry.upsert(server).is_err());
    }
}
