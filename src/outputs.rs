//! Per-project artifact registry.
//!
//! Serialized history lives under `data/outputs/<project-id>` inside an
//! owner-only (0700) directory; artifact copies are owner-only (0600)
//! immutable version blobs. Registering snapshots bytes into the store; the
//! workspace is only ever read, never rewritten, and no file outside an
//! explicit registration is ever opened.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Shared private-state I/O: owner-only directory, atomically replaced JSON files.
use crate::state;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub max_artifact_bytes: usize,
    pub preview_limit: usize,
    pub max_note_bytes: usize,
    pub max_run_length: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_artifact_bytes: 1024 * 1024,
            preview_limit: 64 * 1024,
            max_note_bytes: 8 * 1024,
            max_run_length: 128,
        }
    }
}

/// One registered workspace file and its immutable revision history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub relative_path: String,
    pub versions: Vec<Version>,
}

/// An immutable snapshot of the registered file bytes at one revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    pub number: usize,
    pub run: String,
    pub bytes: usize,
    pub sha256: String,
    pub notes: Vec<String>,
}

impl Record {
    fn version(&self, wanted: Option<usize>) -> Result<&Version> {
        match wanted {
            None => self.versions.last().context("artifact has no versions"),
            Some(number) => self
                .versions
                .iter()
                .find(|version| version.number == number)
                .with_context(|| format!("no version {number}")),
        }
    }

    fn version_mut(&mut self, wanted: Option<usize>) -> Result<&mut Version> {
        match wanted {
            None => self.versions.last_mut().context("artifact has no versions"),
            Some(number) => self
                .versions
                .iter_mut()
                .find(|version| version.number == number)
                .with_context(|| format!("no version {number}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Registry {
    records: Vec<Record>,
}

/// The artifact registry for one project.
pub struct Store {
    dir: PathBuf,
    history_path: PathBuf,
    config: Config,
    registry: Registry,
}

impl Store {
    /// Opens the registry at `<data>/data/outputs/<project-id>` (owner-only).
    pub fn open(data: &Path, project_id: &str) -> Result<Self> {
        ensure!(
            !project_id.is_empty()
                && project_id.len() <= 64
                && project_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "project id must be 1-64 ASCII letters, digits, '-' or '_'"
        );
        let dir = data.join("outputs").join(project_id);
        state::private_dir(&dir)?;
        let history_path = dir.join("history.json");
        let registry = if history_path.exists() {
            state::read(&history_path)?
        } else {
            Registry::default()
        };
        Ok(Self {
            dir,
            history_path,
            config: Config::default(),
            registry,
        })
    }

    /// Registered artifacts sorted by name, then workspace-relative path.
    pub fn list(&self) -> Vec<Record> {
        let mut records = self.registry.records.clone();
        records.sort_by(|a, b| (&a.name, &a.relative_path).cmp(&(&b.name, &b.relative_path)));
        records
    }

    /// Resolves a selector: exact id, then exact relative path, then a
    /// case-insensitive file name; ambiguous or unknown selectors fail.
    fn index(&self, selector: &str) -> Result<usize> {
        if let Some(index) = self
            .registry
            .records
            .iter()
            .position(|record| record.id == selector)
        {
            return Ok(index);
        }
        let matches: Vec<usize> = self
            .registry
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record.relative_path == selector || record.name.eq_ignore_ascii_case(selector)
            })
            .map(|(index, _)| index)
            .collect();
        match matches.len() {
            1 => Ok(matches[0]),
            0 => bail!("no artifact matches {selector:?}"),
            _ => bail!(
                "artifact selector {selector:?} is ambiguous: {}",
                matches
                    .iter()
                    .map(|&index| format!(
                        "{} ({})",
                        self.registry.records[index].relative_path,
                        &self.registry.records[index].id[..8]
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    pub fn find(&self, selector: &str) -> Result<&Record> {
        Ok(&self.registry.records[self.index(selector)?])
    }

    pub fn fingerprint(&self, workspace: &Path, relative: &Path) -> Result<String> {
        let source = self.resolve_source(workspace, relative)?;
        let bytes = read_bounded(&source, self.config.max_artifact_bytes)?;
        ensure!(
            bytes.len() <= self.config.max_artifact_bytes,
            "artifact exceeds the configured size limit"
        );
        Ok(hex(Sha256::digest(bytes)))
    }

    /// Snapshot `relative` from `workspace` as a new artifact revision.
    ///
    /// The workspace file is only read, never modified. Paths must be relative
    /// to the canonical workspace, free of traversal, and free of symlinked
    /// components at every level. A registration whose bytes and run match the
    /// latest revision is deduplicated without appending a version.
    pub fn register(&mut self, workspace: &Path, relative: &Path, run: &str) -> Result<Record> {
        ensure!(
            !run.trim().is_empty() && run.trim().len() <= self.config.max_run_length,
            "run must be 1-{} non-space characters",
            self.config.max_run_length
        );
        let workspace = workspace.canonicalize().context("resolve workspace")?;
        let relative_text = relative
            .to_str()
            .map(str::to_owned)
            .context("artifact path must be valid UTF-8")?;
        let source = self.resolve_source(&workspace, relative)?;
        let bytes = read_bounded(&source, self.config.max_artifact_bytes)
            .with_context(|| format!("read {}", relative_text))?;
        let sha256 = hex(Sha256::digest(&bytes));
        let name = relative
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .context("artifact path must name a file")?;
        let id = hex({
            let mut hash = Sha256::new();
            hash.update(b"artifact");
            hash.update([0]);
            hash.update(relative_text.as_bytes());
            hash.finalize()
        });
        let index = match self.registry.records.iter().position(|r| r.id == id) {
            Some(index) => index,
            None => {
                self.registry.records.push(Record {
                    id: id.clone(),
                    name,
                    relative_path: relative_text.clone(),
                    versions: Vec::new(),
                });
                self.registry.records.len() - 1
            }
        };
        if self.registry.records[index]
            .versions
            .last()
            .is_some_and(|last| last.sha256 == sha256 && last.run == run.trim())
        {
            return Ok(self.registry.records[index].clone());
        }
        let number = self.registry.records[index]
            .versions
            .last()
            .map(|last| last.number + 1)
            .unwrap_or(1);
        let blob = self.blob_path(&id, number);
        write_private_immutable(&blob, &bytes)?;
        self.registry.records[index].versions.push(Version {
            number,
            run: run.trim().to_owned(),
            bytes: bytes.len(),
            sha256,
            notes: Vec::new(),
        });
        self.save()?;
        Ok(self.registry.records[index].clone())
    }

    /// Attaches a note to one version (the latest when `version` is None).
    /// Returns the version number the note was recorded against.
    pub fn note(&mut self, selector: &str, text: &str, version: Option<usize>) -> Result<usize> {
        ensure!(
            !text.trim().is_empty() && text.trim().len() <= self.config.max_note_bytes,
            "note must be 1-{} non-space characters",
            self.config.max_note_bytes
        );
        let index = self.index(selector)?;
        let number = {
            let target = self.registry.records[index].version_mut(version)?;
            target.notes.push(text.trim().to_owned());
            target.number
        };
        self.save()?;
        Ok(number)
    }

    /// Returns stored text for a version when its bytes are UTF-8 (bounded by
    /// the preview limit), otherwise metadata marking the artifact binary.
    pub fn preview(&self, selector: &str, version: Option<usize>) -> Result<Value> {
        let index = self.index(selector)?;
        let record = &self.registry.records[index];
        let target = record.version(version)?;
        let blob = self.blob_path(&record.id, target.number);
        let mut bytes = read_bounded(&blob, self.config.preview_limit)
            .with_context(|| format!("read stored artifact {}", record.relative_path))?;
        let mut out = json!({
            "id": record.id,
            "name": record.name,
            "relative_path": record.relative_path,
            "version": target.number,
            "run": target.run,
            "bytes": target.bytes,
            "sha256": target.sha256,
            "notes": target.notes,
        });
        let truncated = bytes.len() > self.config.preview_limit;
        if truncated {
            bytes.truncate(self.config.preview_limit);
            if let Err(error) = std::str::from_utf8(&bytes)
                && error.error_len().is_none()
            {
                bytes.truncate(error.valid_up_to());
            }
        }
        match String::from_utf8(bytes) {
            Ok(mut text) => {
                if truncated {
                    text.push_str("\n[preview truncated]");
                }
                out["text"] = json!(text);
            }
            Err(_) => out["binary"] = json!(true),
        }
        Ok(out)
    }

    fn save(&self) -> Result<()> {
        state::write(&self.history_path, &self.registry, false)
    }

    fn blob_path(&self, id: &str, number: usize) -> PathBuf {
        self.dir
            .join("blobs")
            .join(id)
            .join(format!("v{number:06}"))
    }

    /// Verifies the requested workspace file is a regular, non-symlinked,
    /// size-bounded file strictly inside the canonical workspace.
    fn resolve_source(&self, workspace: &Path, relative: &Path) -> Result<PathBuf> {
        ensure!(
            !relative.as_os_str().is_empty(),
            "a workspace-relative artifact path is required"
        );
        ensure!(relative.is_relative(), "artifact path must not be absolute");
        let mut path = workspace.to_path_buf();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                bail!("artifact path must not contain traversal or root components");
            };
            path.push(part);
            let meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("open {}", part.to_string_lossy()))?;
            ensure!(
                !meta.file_type().is_symlink(),
                "symlinked paths cannot be registered: {}",
                part.to_string_lossy()
            );
        }
        let meta = std::fs::symlink_metadata(&path).context("stat artifact")?;
        ensure!(meta.is_file(), "artifact must be a regular file");
        ensure!(
            meta.len() <= self.config.max_artifact_bytes as u64,
            "artifact exceeds {} bytes",
            self.config.max_artifact_bytes
        );
        ensure!(
            path.starts_with(workspace),
            "artifact is outside the workspace"
        );
        Ok(path)
    }
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reads a file read-only, rejecting anything larger than `limit`.
fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    ensure!(
        meta.len() <= limit as u64,
        "{} exceeds {} bytes",
        path.display(),
        limit
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "{} exceeds {} bytes",
        path.display(),
        limit
    );
    Ok(bytes)
}

/// Creates a new owner-only file; existing paths are never rewritten.
fn write_private_immutable(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("stored artifact already exists: {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(root: &Path) -> PathBuf {
        let dir = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn changed_file_creates_a_new_version_and_identical_content_deduplicates() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("notes.txt"), "first").unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();

        let record = store
            .register(&ws, Path::new("notes.txt"), "run-1")
            .unwrap();
        assert_eq!(record.versions.len(), 1);
        assert_eq!(record.name, "notes.txt");
        assert_eq!(record.relative_path, "notes.txt");
        let first_digest = record.versions[0].sha256.clone();
        assert_eq!(first_digest, hex(Sha256::digest(b"first")));

        // Same content and run: deduplicated, no new version appended.
        let again = store
            .register(&ws, Path::new("notes.txt"), "run-1")
            .unwrap();
        assert_eq!(again.versions.len(), 1);

        // Changed bytes: a new immutable version is appended.
        std::fs::write(ws.join("notes.txt"), "second").unwrap();
        let updated = store
            .register(&ws, Path::new("notes.txt"), "run-2")
            .unwrap();
        assert_eq!(updated.versions.len(), 2);
        assert_eq!(updated.versions[0].sha256, first_digest);
        assert_ne!(updated.versions[1].sha256, first_digest);
        assert_eq!(updated.versions[1].number, 2);

        // The workspace itself is never rewritten.
        assert_eq!(std::fs::read(ws.join("notes.txt")).unwrap(), b"second");

        // History persists across reopen and blob copies stay owner-only.
        let reopened = Store::open(root.path(), "proj1").unwrap();
        assert_eq!(reopened.list()[0].versions.len(), 2);
        let blob = reopened.blob_path(&updated.id, 1);
        assert_eq!(std::fs::read(&blob).unwrap(), b"first");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&blob).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn notes_are_isolated_to_the_version_they_were_attached_to() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("report.md"), "draft v1").unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();
        store
            .register(&ws, Path::new("report.md"), "run-1")
            .unwrap();

        // A note on the latest (v1) revision, then a new revision with its own note.
        assert_eq!(store.note("report.md", "v1 looks good", None).unwrap(), 1);
        std::fs::write(ws.join("report.md"), "final v2").unwrap();
        store
            .register(&ws, Path::new("report.md"), "run-2")
            .unwrap();
        store.note("report.md", "v2 note", None).unwrap();
        // A stale note added later still lands only on version 1.
        store.note("report.md", "late v1 note", Some(1)).unwrap();

        let latest = store.preview("report.md", None).unwrap();
        assert_eq!(latest["version"], json!(2));
        assert_eq!(latest["text"], json!("final v2"));
        assert_eq!(latest["notes"], json!(["v2 note"]));
        let preview = serde_json::to_string(&latest).unwrap();
        assert!(!preview.contains("v1"), "stale note leaked into v2 preview");

        let older = store.preview("report.md", Some(1)).unwrap();
        assert_eq!(older["text"], json!("draft v1"));
        assert_eq!(older["notes"], json!(["v1 looks good", "late v1 note"]));

        // Note the latest version explicitly by number, and reject unknown ones.
        assert_eq!(store.note("report.md", "second", Some(2)).unwrap(), 2);
        assert!(store.note("report.md", "nope", Some(3)).is_err());
    }

    #[test]
    fn rejects_absolute_traversal_symlink_and_unsafe_selector_paths() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("ok.txt"), "data").unwrap();
        std::fs::write(root.path().join("outside.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(root.path().join("outside.txt"), ws.join("link.txt")).unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();

        assert!(
            store
                .register(&ws, Path::new("/etc/passwd"), "run-1")
                .is_err()
        );
        assert!(
            store
                .register(&ws, Path::new("../outside.txt"), "run-1")
                .is_err()
        );
        assert!(store.register(&ws, Path::new("link.txt"), "run-1").is_err());
        assert!(
            store
                .register(&ws, Path::new("missing.txt"), "run-1")
                .is_err()
        );
        assert!(store.register(&ws, Path::new("."), "run-1").is_err());
        assert!(store.register(&ws, Path::new("ok.txt"), "").is_err());
        assert!(store.list().is_empty());

        store.register(&ws, Path::new("ok.txt"), "run-1").unwrap();
        // Only registered artifacts are selectable; no arbitrary export.
        assert!(store.preview("../outside.txt", None).is_err());
        assert!(store.note("../outside.txt", "x", None).is_err());
        assert_eq!(store.find("ok.txt").unwrap().name, "ok.txt");
        assert!(store.find("nope").is_err());
    }
}
