use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::state;

const CONTEXT: &[u8] = b"rust-agent-harness/vault/v1";

#[derive(Serialize, Deserialize)]
struct Entry {
    endpoint: String,
    value: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Entries {
    active: BTreeMap<String, Entry>,
    removed: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Config {
    key_file: Option<PathBuf>,
}

pub struct Vault<'a> {
    data: &'a Path,
}

impl<'a> Vault<'a> {
    pub fn new(data: &'a Path) -> Self {
        Self { data }
    }

    pub fn init(&self, key_file: Option<PathBuf>, import: bool) -> Result<Value> {
        let _lock = self.lock()?;
        ensure!(
            !self.data.join("vault.json").exists(),
            "vault already initialized"
        );
        ensure!(
            !import || key_file.is_some(),
            "--import requires --key-file"
        );
        let key_file = if let Some(path) = key_file {
            let path = std::path::absolute(path)?;
            if import {
                read_key(&path)?;
            } else {
                let key = random::<32>()?;
                let mut file = OpenOptions::new()
                    .write(true)
                    .mode(0o600)
                    .create_new(true)
                    .open(&path)?;
                file.write_all(&key)?;
                file.sync_all()?;
            }
            Some(path.canonicalize()?)
        } else {
            initialize_keychain(&self.service())?;
            None
        };
        state::write(&self.data.join("vault.json"), &Config { key_file }, true)?;
        self.status(true)
    }

    pub fn status(&self, probe: bool) -> Result<Value> {
        let Some(config) = self.config()? else {
            return Ok(json!({"initialized": false}));
        };
        let source = if config.key_file.is_some() {
            "file"
        } else {
            "keychain"
        };
        if !probe {
            return Ok(json!({"initialized": true,"source":source}));
        }
        let (_, entries) = self.open(&config)?;
        Ok(json!({"initialized":true,"source":source,
            "active": entries.active.keys().collect::<Vec<_>>(),
            "removed": entries.removed.keys().collect::<Vec<_>>(),
        }))
    }

    pub fn connection_key(&self, id: &str, endpoint: &str) -> Result<Option<String>> {
        let Some(config) = self.config()? else {
            return Ok(None);
        };
        let (_, mut entries) = self.open(&config)?;
        Ok(entries
            .active
            .remove(id)
            .filter(|entry| entry.endpoint == endpoint)
            .map(|entry| entry.value))
    }

    pub fn set_connection(&self, id: &str, endpoint: String, value: Option<String>) -> Result<()> {
        if value.is_none() && self.config()?.is_none() {
            return Ok(());
        }
        self.mutate(|entries| {
            if let Some(value) = value {
                ensure!(
                    !value.is_empty()
                        && value.len() <= 32768
                        && !value.chars().any(char::is_control),
                    "provide a nonempty API credential on one line"
                );
                entries.active.insert(id.into(), Entry { endpoint, value });
            } else if let Some(entry) = entries.active.remove(id) {
                entries.removed.insert(id.into(), entry);
            }
            Ok(())
        })
    }

    pub fn reset(&self) -> Result<()> {
        self.mutate(|entries| {
            entries.removed.append(&mut entries.active);
            Ok(())
        })
    }

    pub fn undelete(&self, id: &str) -> Result<()> {
        self.mutate(|entries| {
            ensure!(
                !entries.active.contains_key(id),
                "credential already active"
            );
            let entry = entries
                .removed
                .remove(id)
                .context("no removed credential by that name")?;
            entries.active.insert(id.to_owned(), entry);
            Ok(())
        })
    }

    pub fn purge_removed(&self, ids: &[String]) -> Result<()> {
        self.mutate(|entries| {
            if ids.is_empty() {
                entries.removed.clear();
            } else {
                for id in ids {
                    ensure!(
                        entries.removed.remove(id).is_some(),
                        "unknown removed credential"
                    );
                }
            }
            Ok(())
        })
    }

    fn service(&self) -> String {
        let hash = Sha256::digest(self.data.as_os_str().as_encoded_bytes());
        format!("rust-agent-harness.vault.{hash:x}")
    }

    fn config(&self) -> Result<Option<Config>> {
        let path = self.data.join("vault.json");
        if path.is_file() {
            Ok(Some(state::read(&path)?))
        } else {
            Ok(None)
        }
    }

    fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.data.join("vault.lock"))?;
        file.try_lock().context("vault is being updated")?;
        Ok(file)
    }

    fn open(&self, config: &Config) -> Result<(LessSafeKey, Entries)> {
        let key_bytes = match &config.key_file {
            Some(path) => read_key(path)?,
            None => keychain_key(&self.service())?,
        };
        let key = LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &key_bytes)
                .map_err(|_| anyhow::anyhow!("invalid vault key"))?,
        );
        let path = self.data.join("vault.sealed.json");
        if !path.is_file() {
            return Ok((key, Entries::default()));
        }
        let (nonce, encoded): ([u8; 12], String) = state::read(&path)?;
        let mut sealed = STANDARD.decode(encoded)?;
        let plaintext = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(CONTEXT),
                &mut sealed,
            )
            .map_err(|_| anyhow::anyhow!("could not authenticate the vault"))?;
        let result =
            serde_json::from_slice(plaintext).map_err(|_| anyhow::anyhow!("invalid vault data"));
        sealed.fill(0);
        Ok((key, result?))
    }

    fn mutate(&self, edit: impl FnOnce(&mut Entries) -> Result<()>) -> Result<()> {
        let _lock = self.lock()?;
        let config = self
            .config()?
            .context("initialize the vault with secrets init")?;
        let (key, mut entries) = self.open(&config)?;
        edit(&mut entries)?;
        let nonce = random::<12>()?;
        let mut bytes = serde_json::to_vec(&entries)?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(CONTEXT),
            &mut bytes,
        )
        .map_err(|_| anyhow::anyhow!("could not seal the vault"))?;
        state::write(
            &self.data.join("vault.sealed.json"),
            &(nonce, STANDARD.encode(bytes)),
            false,
        )
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("system random source unavailable"))?;
    Ok(bytes)
}

fn read_key(path: &Path) -> Result<[u8; 32]> {
    use rustix::fs::{Mode, OFlags, open};

    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o077 == 0,
        "vault key must be a private regular file"
    );
    let mut bytes = Vec::new();
    file.take(33).read_to_end(&mut bytes)?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("vault key must be 32 bytes"))
}

#[cfg(target_os = "macos")]
fn initialize_keychain(service: &str) -> Result<()> {
    use security_framework::passwords::{PasswordOptions, generic_password, set_generic_password};
    match generic_password(PasswordOptions::new_generic_password(service, "vault")) {
        Ok(existing) => ensure!(existing.len() == 32, "invalid existing Keychain vault key"),
        Err(error) if error.code() == -25300 => {
            set_generic_password(service, "vault", &random::<32>()?)
                .context("store vault key in macOS Keychain")?
        }
        Err(error) => return Err(error).context("check macOS Keychain"),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn keychain_key(service: &str) -> Result<[u8; 32]> {
    use security_framework::passwords::{PasswordOptions, generic_password};
    generic_password(PasswordOptions::new_generic_password(service, "vault"))
        .context("read vault key from macOS Keychain")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid Keychain vault key"))
}

#[cfg(not(target_os = "macos"))]
fn initialize_keychain(_service: &str) -> Result<()> {
    anyhow::bail!("initialize a file-backed vault with --key-file on this platform")
}

#[cfg(not(target_os = "macos"))]
fn keychain_key(_service: &str) -> Result<[u8; 32]> {
    anyhow::bail!("macOS Keychain is not available on this platform")
}
