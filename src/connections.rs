use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{Result, ensure};
use clap::ValueEnum;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::model::Protocol;
use crate::state;

pub mod auth;
pub mod catalog;

fn enabled_by_default() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub base_url: String,
    pub model: String,
    pub effort: String,
    #[serde(default)]
    pub protocol: Protocol,
    pub key_env: Option<String>,
    pub tiers: BTreeMap<String, String>,
    /// Disabled connections are retained for inspection and later re-enabling, but cannot be routed.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

/// First-party endpoint presets. They provide a provider URL and wire protocol; callers still
/// choose a model so the harness never silently pins an outdated model name.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ValueEnum)]
pub enum Preset {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[value(name = "openai")]
    #[serde(rename = "openai")]
    OpenAi,
    #[value(name = "openai-chat")]
    #[serde(rename = "openai-chat")]
    OpenAiChat,
}

impl Preset {
    pub fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenAiChat => "openai-chat",
        }
    }

    pub fn base_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::OpenAi | Self::OpenAiChat => "https://api.openai.com/v1",
        }
    }

    pub fn protocol(self) -> Protocol {
        match self {
            Self::Anthropic => Protocol::AnthropicMessages,
            Self::OpenAi => Protocol::OpenAiResponses,
            Self::OpenAiChat => Protocol::ChatCompletions,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Connections {
    pub default: Option<String>,
    pub entries: Vec<Connection>,
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 200
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "invalid connection id (expected 1-200 ASCII letters, numbers, dots, underscores, or hyphens): {id:?}"
    );
    Ok(())
}

fn validate_endpoint(base_url: &str) -> Result<()> {
    let url = Url::parse(base_url).map_err(|e| anyhow::anyhow!("invalid model endpoint: {e}"))?;
    ensure!(url.host_str().is_some(), "endpoint must have a host");
    let loopback = matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("[::1]")
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "endpoint must use https (or http on loopback)"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "endpoint must not carry credentials"
    );
    ensure!(url.query().is_none(), "endpoint must not carry a query");
    ensure!(
        url.fragment().is_none(),
        "endpoint must not carry a fragment"
    );
    Ok(())
}

fn validate_key_env(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "key_env must be an environment variable name, not a secret"
    );
    Ok(())
}

impl Connection {
    #[cfg(test)]
    pub fn new(
        id: &str,
        base_url: &str,
        model: &str,
        effort: &str,
        key_env: Option<&str>,
    ) -> Result<Self> {
        Self::with_protocol(id, base_url, model, effort, key_env, Protocol::default())
    }

    pub fn with_protocol(
        id: &str,
        base_url: &str,
        model: &str,
        effort: &str,
        key_env: Option<&str>,
        protocol: Protocol,
    ) -> Result<Self> {
        validate_id(id)?;
        validate_endpoint(base_url)?;
        ensure!(!model.trim().is_empty(), "model is required");
        ensure!(!effort.trim().is_empty(), "effort is required");
        if let Some(name) = key_env {
            validate_key_env(name)?;
        }
        Ok(Self {
            id: id.to_string(),
            base_url: base_url.to_string(),
            model: model.to_string(),
            effort: effort.to_string(),
            protocol,
            key_env: key_env.map(str::to_string),
            tiers: BTreeMap::new(),
            enabled: true,
        })
    }

    pub fn key(&self, data: &Path) -> Result<Option<String>> {
        match &self.key_env {
            Some(name) => {
                validate_key_env(name)?;
                Ok(Some(std::env::var(name).map_err(|_| {
                    anyhow::anyhow!("set credential variable {name}")
                })?))
            }
            None => crate::vault::Vault::new(data).connection_key(&self.id, &self.base_url),
        }
    }

    pub fn resolve(&self, model: Option<&str>) -> String {
        model
            .map(|name| {
                self.tiers
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.to_string())
            })
            .or_else(|| self.tiers.get("default").cloned())
            .unwrap_or_else(|| self.model.clone())
    }

    fn validate(&self) -> Result<()> {
        validate_id(&self.id)?;
        validate_endpoint(&self.base_url)?;
        ensure!(
            !self.model.trim().is_empty(),
            "connection {}: model is required",
            self.id
        );
        ensure!(
            !self.effort.trim().is_empty(),
            "connection {}: effort is required",
            self.id
        );
        if let Some(name) = &self.key_env {
            validate_key_env(name)?;
        }
        ensure!(
            self.tiers
                .iter()
                .all(|(tier, model)| valid_mapping_part(tier) && valid_mapping_part(model)),
            "connection {}: tier names and model IDs must be trimmed printable text no longer than 200 characters",
            self.id
        );
        Ok(())
    }
}

fn valid_mapping_part(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 200
        && !value.chars().any(char::is_control)
        && value == value.trim()
}

impl Connections {
    pub fn get(&self, id: Option<&str>) -> Result<&Connection> {
        let id = match id {
            Some(id) => id,
            None => self
                .default
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("no connection selected and no default is set"))?,
        };
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown connection: {id}"))
    }

    /// Resolve a connection for routing, refusing providers the user has turned off.
    pub fn get_enabled(&self, id: Option<&str>) -> Result<&Connection> {
        let connection = self.get(id)?;
        ensure!(
            connection.enabled,
            "connection {} is disabled; enable it before routing requests",
            connection.id
        );
        Ok(connection)
    }

    pub fn upsert(&mut self, entry: Connection) -> Result<()> {
        entry.validate()?;
        match self
            .entries
            .iter_mut()
            .find(|existing| existing.id == entry.id)
        {
            Some(slot) => *slot = entry,
            None => self.entries.push(entry),
        }
        if self.default.is_none() {
            self.default = self
                .entries
                .iter()
                .find(|entry| entry.enabled)
                .map(|entry| entry.id.clone());
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<Connection> {
        let pos = self
            .entries
            .iter()
            .position(|entry| entry.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown connection: {id}"))?;
        let entry = self.entries.remove(pos);
        if self.default.as_deref() == Some(id) {
            self.default = self
                .entries
                .iter()
                .find(|entry| entry.enabled)
                .map(|entry| entry.id.clone());
        }
        Ok(entry)
    }

    /// Enable or disable an existing connection without deleting its credentials or tier mappings.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<&Connection> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown connection: {id}"))?;
        entry.enabled = enabled;

        if !enabled && self.default.as_deref() == Some(id) {
            self.default = self
                .entries
                .iter()
                .find(|entry| entry.enabled)
                .map(|entry| entry.id.clone());
        } else if enabled && self.default.is_none() {
            self.default = Some(id.to_string());
        }
        self.get(Some(id))
    }

    fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for entry in &self.entries {
            entry.validate()?;
            ensure!(
                seen.insert(entry.id.as_str()),
                "duplicate connection id: {}",
                entry.id
            );
        }
        if let Some(id) = &self.default {
            ensure!(
                self.entries
                    .iter()
                    .any(|entry| &entry.id == id && entry.enabled),
                "default connection {id:?} is not defined or is disabled"
            );
        }
        Ok(())
    }
}

/// Reads `data/connections.json`, returning an empty registry when the file is absent.
pub fn load(data: &Path) -> Result<Connections> {
    if !data.exists() {
        state::private_dir(data.parent().unwrap_or(Path::new(".")))?;
        return Ok(Connections::default());
    }
    let connections: Connections = state::read(data)?;
    connections.validate()?;
    Ok(connections)
}

pub fn save(data: &Path, connections: &Connections) -> Result<()> {
    connections.validate()?;
    state::private_dir(data.parent().unwrap_or(Path::new(".")))?;
    state::write(data, connections, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str) -> Connection {
        Connection::new(id, "https://api.example.com/v1", "gpt-x", "low", None).unwrap()
    }

    #[test]
    fn endpoint_rules() {
        assert!(Connection::new("a", "http://localhost:8080", "m", "low", None).is_ok());
        assert!(Connection::new("a", "http://127.0.0.1", "m", "low", None).is_ok());
        assert!(Connection::new("a", "https://api.example.com", "m", "low", None).is_ok());
        assert!(Connection::new("a", "http://api.example.com", "m", "low", None).is_err());
        assert!(Connection::new("a", "ftp://api.example.com", "m", "low", None).is_err());
        assert!(Connection::new("a", "https://u:p@api.example.com", "m", "low", None).is_err());
        assert!(Connection::new("a", "https://api.example.com?x=1", "m", "low", None).is_err());
        assert!(Connection::new("a", "https://api.example.com#f", "m", "low", None).is_err());
        assert!(Connection::new("a b", "https://api.example.com", "m", "low", None).is_err());
        assert!(
            Connection::new("a", "https://api.example.com", "m", "low", Some("BAD NAME")).is_err()
        );
        assert!(
            Connection::new(
                "a",
                "https://api.example.com",
                "m",
                "low",
                Some("HARNESS_KEY")
            )
            .is_ok()
        );
    }

    #[test]
    fn registry_operations() {
        let mut connections = Connections::default();
        assert!(connections.get(None).is_err());
        assert!(connections.upsert(sample("beta")).is_ok());
        assert_eq!(connections.get(None).unwrap().id, "beta");
        assert!(connections.upsert(sample("alpha")).is_ok());
        assert_eq!(connections.get(Some("alpha")).unwrap().id, "alpha");
        assert!(connections.remove("beta").is_ok());
        assert!(connections.remove("beta").is_err());
        let mut entry = sample("gamma");
        entry.tiers.insert("default".into(), "gpt-turbo".into());
        assert_eq!(entry.resolve(None), "gpt-turbo");
        assert_eq!(entry.resolve(Some("pinned")), "pinned");
    }

    #[test]
    fn legacy_connections_default_to_chat_completions_and_presets_are_explicit() {
        let legacy: Connection = serde_json::from_str(
            r#"{"id":"legacy","base_url":"https://api.example.com/v1","model":"m","effort":"low","key_env":null,"tiers":{}}"#,
        )
        .unwrap();
        assert_eq!(legacy.protocol, Protocol::default());
        assert_eq!(Preset::Anthropic.base_url(), "https://api.anthropic.com/v1");
        assert_eq!(Preset::Anthropic.protocol(), Protocol::AnthropicMessages);
        assert_eq!(Preset::OpenAi.protocol(), Protocol::OpenAiResponses);
        assert_eq!(Preset::OpenAiChat.protocol(), Protocol::ChatCompletions);
    }

    #[test]
    fn disabled_connections_are_preserved_and_default_moves_to_an_enabled_entry() {
        let legacy: Connection = serde_json::from_str(
            r#"{"id":"legacy","base_url":"https://api.example.com/v1","model":"m","effort":"low","key_env":null,"tiers":{}}"#,
        )
        .unwrap();
        assert!(legacy.enabled);

        let mut registry = Connections::default();
        registry.upsert(sample("first")).unwrap();
        registry.upsert(sample("second")).unwrap();
        registry.set_enabled("first", false).unwrap();
        assert!(registry.get_enabled(Some("first")).is_err());
        assert_eq!(registry.get_enabled(None).unwrap().id, "second");
        assert_eq!(registry.default.as_deref(), Some("second"));
        assert!(!registry.get(Some("first")).unwrap().enabled);
        registry.set_enabled("second", false).unwrap();
        assert_eq!(registry.default, None);
        registry.set_enabled("first", true).unwrap();
        assert_eq!(registry.default.as_deref(), Some("first"));
    }

    #[test]
    fn store_round_trip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state/connections.json");
        let mut connections = Connections::default();
        connections.upsert(sample("beta")).unwrap();
        save(&data, &connections).unwrap();
        assert_eq!(load(&data).unwrap().get(None).unwrap().id, "beta");
        std::fs::write(&data, r#"{"default":"ghost","entries":[]}"#).unwrap();
        assert!(load(&data).is_err());
        let mut broken = connections.clone();
        broken.entries[0].base_url = "http://evil.example.com".into();
        assert!(save(&data, &broken).is_err());
    }
}
