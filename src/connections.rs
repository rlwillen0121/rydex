use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::state;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub base_url: String,
    pub model: String,
    pub effort: String,
    pub key_env: Option<String>,
    pub tiers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Connections {
    pub default: Option<String>,
    pub entries: Vec<Connection>,
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "invalid connection id: {id:?}"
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
    pub fn new(
        id: &str,
        base_url: &str,
        model: &str,
        effort: &str,
        key_env: Option<&str>,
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
            key_env: key_env.map(str::to_string),
            tiers: BTreeMap::new(),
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
                .all(|(tier, model)| !tier.trim().is_empty() && !model.trim().is_empty()),
            "connection {}: tier entries must be non-empty",
            self.id
        );
        Ok(())
    }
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
            self.default = self.entries.first().map(|entry| entry.id.clone());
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
            self.default = self.entries.first().map(|entry| entry.id.clone());
        }
        Ok(entry)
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
                self.entries.iter().any(|entry| &entry.id == id),
                "default connection {id:?} is not defined"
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
