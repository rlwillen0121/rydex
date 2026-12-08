use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::connections::Connection;
use crate::model::Protocol;
use crate::state;

const VERSION: u32 = 1;
const MAX_MODELS: usize = 20_000;
const MAX_MODEL_ID_BYTES: usize = 200;
const MAX_DIAGNOSTIC_CHARS: usize = 240;
pub const STALE_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub connection: String,
    pub endpoint: String,
    pub protocol: Protocol,
    pub models: Vec<String>,
    /// Milliseconds since the Unix epoch; zero means no successful refresh.
    pub fetched_at_ms: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    #[serde(default)]
    connections: Vec<Snapshot>,
}

impl Default for CacheFile {
    fn default() -> Self {
        Self {
            version: VERSION,
            connections: Vec::new(),
        }
    }
}

fn path(data: &Path) -> std::path::PathBuf {
    data.join("model-catalog.json")
}

fn load_file(data: &Path) -> Result<CacheFile> {
    let path = path(data);
    if !path.exists() {
        return Ok(CacheFile::default());
    }
    let cache: CacheFile = state::read(&path)?;
    ensure!(
        cache.version == VERSION,
        "unsupported model catalog cache version"
    );
    let mut ids = HashSet::new();
    for snapshot in &cache.connections {
        ensure!(
            ids.insert(snapshot.connection.as_str()),
            "duplicate connection catalog: {}",
            snapshot.connection
        );
        ensure!(
            snapshot.connection.len() <= MAX_MODEL_ID_BYTES
                && !snapshot.connection.is_empty()
                && !snapshot.connection.chars().any(char::is_control),
            "invalid connection id in model catalog"
        );
        ensure!(
            snapshot.models.len() <= MAX_MODELS,
            "model catalog is too large"
        );
        ensure!(
            snapshot.models.iter().all(|model| valid_model_id(model)),
            "invalid model id in cached catalog"
        );
        if let Some(error) = &snapshot.last_error {
            ensure!(
                error.chars().count() <= MAX_DIAGNOSTIC_CHARS
                    && !error.chars().any(char::is_control),
                "invalid refresh diagnostic in model catalog"
            );
        }
    }
    Ok(cache)
}

fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MAX_MODEL_ID_BYTES
        && model == model.trim()
        && !model.chars().any(char::is_control)
}

fn clean_models(models: Vec<String>) -> Result<Vec<String>> {
    ensure!(
        models.len() <= MAX_MODELS,
        "provider returned too many models"
    );
    let mut seen = HashSet::new();
    let models = models
        .into_iter()
        .filter(|model| valid_model_id(model) && seen.insert(model.clone()))
        .collect::<Vec<_>>();
    ensure!(!models.is_empty(), "provider returned no usable model IDs");
    Ok(models)
}

fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub fn is_stale(snapshot: &Snapshot) -> bool {
    let now = timestamp_ms();
    snapshot.fetched_at_ms == 0
        || snapshot.fetched_at_ms > now
        || now.saturating_sub(snapshot.fetched_at_ms) >= STALE_AFTER_MS
}

fn same_target(snapshot: &Snapshot, connection: &Connection) -> bool {
    snapshot.connection == connection.id
        && snapshot.endpoint.trim_end_matches('/') == connection.base_url.trim_end_matches('/')
        && snapshot.protocol == connection.protocol
}

fn save_file(data: &Path, cache: &CacheFile) -> Result<()> {
    state::private_dir(data)?;
    state::write(&path(data), cache, false)?;
    Ok(())
}

/// Return a cached catalog only when the connection still targets the same endpoint and protocol.
pub fn get(data: &Path, connection: &Connection) -> Result<Option<Snapshot>> {
    Ok(load_file(data)?
        .connections
        .into_iter()
        .find(|snapshot| same_target(snapshot, connection)))
}

/// Store a successful provider discovery, replacing the previous catalog for this connection.
pub fn store(data: &Path, connection: &Connection, models: Vec<String>) -> Result<Snapshot> {
    let models = clean_models(models)?;
    let snapshot = Snapshot {
        connection: connection.id.clone(),
        endpoint: connection.base_url.clone(),
        protocol: connection.protocol,
        models,
        fetched_at_ms: timestamp_ms(),
        last_error: None,
    };
    let mut cache = load_file(data)?;
    cache
        .connections
        .retain(|existing| existing.connection != connection.id);
    cache.connections.push(snapshot.clone());
    save_file(data, &cache)?;
    Ok(snapshot)
}

/// Record a sanitized failure while retaining the last successful catalog for the same endpoint.
pub fn record_error(data: &Path, connection: &Connection, error: &str) -> Result<()> {
    let mut cache = load_file(data)?;
    let clean = error
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_DIAGNOSTIC_CHARS)
        .collect::<String>();
    if let Some(snapshot) = cache
        .connections
        .iter_mut()
        .find(|snapshot| snapshot.connection == connection.id)
    {
        if same_target(snapshot, connection) {
            snapshot.last_error = Some(clean);
        } else {
            *snapshot = Snapshot {
                connection: connection.id.clone(),
                endpoint: connection.base_url.clone(),
                protocol: connection.protocol,
                models: Vec::new(),
                fetched_at_ms: 0,
                last_error: Some(clean),
            };
        }
    } else {
        cache.connections.push(Snapshot {
            connection: connection.id.clone(),
            endpoint: connection.base_url.clone(),
            protocol: connection.protocol,
            models: Vec::new(),
            fetched_at_ms: 0,
            last_error: Some(clean),
        });
    }
    save_file(data, &cache).context("save model catalog refresh diagnostic")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::Connection;

    fn connection() -> Connection {
        Connection::with_protocol(
            "test",
            "https://api.example.com/v1",
            "model-a",
            "low",
            None,
            Protocol::ChatCompletions,
        )
        .unwrap()
    }

    #[test]
    fn refresh_replaces_catalog_and_keeps_last_good_data_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let conn = connection();
        let first = store(&data, &conn, vec!["model-a".into(), "model-a".into()]).unwrap();
        assert_eq!(first.models, ["model-a"]);
        record_error(&data, &conn, "provider unavailable\nretry later").unwrap();
        let kept = get(&data, &conn).unwrap().unwrap();
        assert_eq!(kept.models, ["model-a"]);
        assert_eq!(
            kept.last_error.as_deref(),
            Some("provider unavailableretry later")
        );

        let second = store(&data, &conn, vec!["model-b".into()]).unwrap();
        assert_eq!(second.models, ["model-b"]);
        assert_eq!(second.last_error, None);
    }

    #[test]
    fn cache_is_bound_to_endpoint_and_protocol_and_rejects_empty_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let conn = connection();
        store(&data, &conn, vec!["model-a".into()]).unwrap();
        let mut changed = conn.clone();
        changed.base_url = "https://other.example.com/v1".into();
        assert!(get(&data, &changed).unwrap().is_none());
        assert!(store(&data, &conn, Vec::new()).is_err());
        assert!(store(&data, &conn, vec!["  ".into()]).is_err());
    }
}
