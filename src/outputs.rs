//! Per-project versioned artifact registry.
//!
//! Serialized history lives under `data/outputs/<project-id>` inside an
//! owner-only (0700) directory; artifact copies are owner-only (0600)
//! immutable version blobs. Registering snapshots bytes into the store; the
//! workspace is only ever read, never rewritten, and no file outside an
//! explicit registration is ever opened.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, FlockOperation, Mode, OFlags};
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

/// Result of comparing every tracked artifact with its current workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshReport {
    pub scanned: usize,
    pub refreshed: usize,
    pub unchanged: usize,
    pub missing: usize,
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
        Ok(hex(Sha256::digest(
            self.read_workspace_file(workspace, relative)?,
        )))
    }

    /// Snapshot `relative` from `workspace` as a new artifact revision.
    ///
    /// The workspace file is only read, never modified. Paths must be relative
    /// to the canonical workspace, free of traversal, and free of symlinked
    /// components at every level. A registration whose bytes and run match the
    /// latest revision has the same bytes, it is deduplicated without appending
    /// a version, even if this registration came from a different run.
    pub fn register(&mut self, workspace: &Path, relative: &Path, run: &str) -> Result<Record> {
        let workspace = workspace.canonicalize().context("resolve workspace")?;
        validate_run(run, self.config.max_run_length)?;
        let _lock = self.lock()?;
        self.reload()?;
        let bytes = self.read_workspace_file(&workspace, relative)?;
        self.register_bytes_locked(relative, run.trim(), bytes)
    }

    /// Re-snapshots only paths already in the registry. Missing workspace files
    /// remain in history and are counted; unchanged bytes do not create versions.
    pub fn refresh(&mut self, workspace: &Path, run: &str) -> Result<RefreshReport> {
        let workspace = workspace.canonicalize().context("resolve workspace")?;
        validate_run(run, self.config.max_run_length)?;
        let _lock = self.lock()?;
        self.reload()?;
        let paths = self
            .registry
            .records
            .iter()
            .map(|record| PathBuf::from(&record.relative_path))
            .collect::<Vec<_>>();
        let mut report = RefreshReport {
            scanned: paths.len(),
            refreshed: 0,
            unchanged: 0,
            missing: 0,
        };
        for relative in paths {
            let bytes = match self.read_workspace_file(&workspace, &relative) {
                Ok(bytes) => bytes,
                Err(error) if is_not_found(&error) => {
                    report.missing += 1;
                    continue;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("refresh {}", relative.display()));
                }
            };
            let sha256 = hex(Sha256::digest(&bytes));
            let selector = relative
                .to_str()
                .context("artifact path must be valid UTF-8")?;
            let record = self.find(selector)?;
            if record
                .versions
                .last()
                .is_some_and(|version| version.sha256 == sha256)
            {
                report.unchanged += 1;
            } else {
                self.register_bytes_locked(&relative, run.trim(), bytes)?;
                report.refreshed += 1;
            }
        }
        Ok(report)
    }

    /// Restores a registered version to its workspace path and records that
    /// restore as a new immutable version. The workspace file must still
    /// match the latest recorded snapshot, so unrelated edits are never
    /// overwritten accidentally.
    pub fn restore(
        &mut self,
        workspace: &Path,
        selector: &str,
        version: Option<usize>,
    ) -> Result<Record> {
        let workspace = workspace.canonicalize().context("resolve workspace")?;
        let _lock = self.lock()?;
        self.reload()?;
        let index = self.index(selector)?;
        let record = self.registry.records[index].clone();
        let target = record.version(version)?.clone();
        ensure!(
            target.bytes <= self.config.max_artifact_bytes,
            "version exceeds the {} byte artifact limit",
            self.config.max_artifact_bytes
        );

        let current = match self.read_workspace_file(&workspace, Path::new(&record.relative_path)) {
            Ok(bytes) => {
                let latest = record.version(None)?;
                ensure!(
                    hex(Sha256::digest(&bytes)) == latest.sha256,
                    "workspace file changed since its latest registered version; register it first"
                );
                Some(bytes)
            }
            Err(error) if is_not_found(&error) => None,
            Err(error) => return Err(error),
        };

        let source = self.blob_path(&record.id, target.number);
        let bytes = read_bounded(&source, self.config.max_artifact_bytes)
            .with_context(|| format!("read stored artifact {}", record.relative_path))?;
        ensure!(
            bytes.len() == target.bytes && hex(Sha256::digest(&bytes)) == target.sha256,
            "stored artifact version failed its digest check"
        );

        write_workspace_file(&workspace, Path::new(&record.relative_path), &bytes)?;
        match self.register_bytes_locked(
            Path::new(&record.relative_path),
            &format!("rollback-v{}", target.number),
            bytes,
        ) {
            Ok(record) => Ok(record),
            Err(error) => {
                if let Some(current) = current {
                    let _ = write_workspace_file(
                        &workspace,
                        Path::new(&record.relative_path),
                        &current,
                    );
                }
                Err(error)
            }
        }
    }

    fn register_bytes_locked(
        &mut self,
        relative: &Path,
        run: &str,
        bytes: Vec<u8>,
    ) -> Result<Record> {
        let relative_text = relative
            .to_str()
            .map(str::to_owned)
            .context("artifact path must be valid UTF-8")?;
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
        let index = self.registry.records.iter().position(|r| r.id == id);
        if let Some(index) = index
            && self.registry.records[index]
                .versions
                .last()
                .is_some_and(|last| last.sha256 == sha256)
        {
            return Ok(self.registry.records[index].clone());
        }
        let number = index
            .and_then(|index| self.registry.records[index].versions.last())
            .map(|last| last.number + 1)
            .unwrap_or(1);
        let blob = self.blob_path(&id, number);
        write_private_immutable(&blob, &bytes)?;
        let rollback = self.registry.clone();
        let version = Version {
            number,
            run: run.to_owned(),
            bytes: bytes.len(),
            sha256,
            notes: Vec::new(),
        };
        let index = match index {
            Some(index) => {
                self.registry.records[index].versions.push(version);
                index
            }
            None => {
                self.registry.records.push(Record {
                    id,
                    name,
                    relative_path: relative_text,
                    versions: vec![version],
                });
                self.registry.records.len() - 1
            }
        };
        if let Err(error) = self.save() {
            self.registry = rollback;
            let _ = std::fs::remove_file(&blob);
            return Err(error);
        }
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
        let _lock = self.lock()?;
        self.reload()?;
        let index = self.index(selector)?;
        let rollback = self.registry.clone();
        let number = {
            let target = self.registry.records[index].version_mut(version)?;
            target.notes.push(text.trim().to_owned());
            target.number
        };
        if let Err(error) = self.save() {
            self.registry = rollback;
            return Err(error);
        }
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

    fn reload(&mut self) -> Result<()> {
        self.registry = if self.history_path.exists() {
            state::read(&self.history_path)?
        } else {
            Registry::default()
        };
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        let path = self.dir.join("history.lock");
        let file = File::from(fs::open(
            &path,
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        fs::flock(&file, FlockOperation::LockExclusive).context("lock artifact history")?;
        Ok(file)
    }

    fn blob_path(&self, id: &str, number: usize) -> PathBuf {
        self.dir
            .join("blobs")
            .join(id)
            .join(format!("v{number:06}"))
    }

    /// Opens a tracked file below the workspace using descriptor-relative,
    /// no-follow traversal so replacing a checked path with a symlink cannot
    /// redirect artifact registration outside the workspace.
    fn read_workspace_file(&self, workspace: &Path, relative: &Path) -> Result<Vec<u8>> {
        ensure!(
            !relative.as_os_str().is_empty(),
            "a workspace-relative artifact path is required"
        );
        ensure!(relative.is_relative(), "artifact path must not be absolute");
        let mut components = relative.components().peekable();
        let root = workspace.canonicalize().context("resolve workspace")?;
        let mut directory = File::from(fs::open(
            &root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        while let Some(component) = components.next() {
            let Component::Normal(part) = component else {
                bail!("artifact path must not contain traversal or root components");
            };
            let final_component = components.peek().is_none();
            if final_component {
                let file = File::from(
                    fs::openat(
                        &directory,
                        part,
                        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .with_context(|| format!("open {}", part.to_string_lossy()))?,
                );
                ensure!(
                    file.metadata()?.nlink() == 1,
                    "artifact has multiple hard links"
                );
                return read_bounded_file(
                    file,
                    &relative.display().to_string(),
                    self.config.max_artifact_bytes,
                );
            }
            directory = File::from(
                fs::openat(
                    &directory,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .with_context(|| format!("open directory {}", part.to_string_lossy()))?,
            );
        }
        bail!("artifact path must name a file")
    }
}

fn validate_run(run: &str, limit: usize) -> Result<()> {
    ensure!(
        !run.trim().is_empty() && run.trim().len() <= limit,
        "run must be 1-{limit} non-space characters"
    );
    Ok(())
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            || cause
                .downcast_ref::<rustix::io::Errno>()
                .is_some_and(|errno| *errno == rustix::io::Errno::NOENT)
    })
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
    read_bounded_file(file, &path.display().to_string(), limit)
}

fn read_bounded_file(file: File, label: &str, limit: usize) -> Result<Vec<u8>> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "{label} is not a regular file");
    ensure!(meta.len() <= limit as u64, "{label} exceeds {limit} bytes");
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "{label} exceeds {limit} bytes");
    Ok(bytes)
}

/// Atomically writes a previously registered artifact through a no-follow
/// directory walk. Existing file permissions are retained; a recreated file
/// is owner-readable and writable by default.
fn write_workspace_file(workspace: &Path, relative: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(
        !relative.as_os_str().is_empty() && relative.is_relative(),
        "artifact path must be workspace-relative"
    );
    let mut components = relative.components().peekable();
    let root = workspace.canonicalize().context("resolve workspace")?;
    let mut directory = File::from(fs::open(
        &root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            bail!("artifact path must not contain traversal or root components");
        };
        if components.peek().is_some() {
            directory = File::from(fs::openat(
                &directory,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            continue;
        }

        let mode = match fs::openat(
            &directory,
            part,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let existing = File::from(fd);
                let metadata = existing.metadata()?;
                ensure!(
                    metadata.is_file(),
                    "artifact destination is not a regular file"
                );
                // `mode_t` is 16 bits on macOS and 32 on Linux.
                #[allow(clippy::unnecessary_cast)]
                let bits = (metadata.permissions().mode() & 0o777) as rustix::fs::RawMode;
                Mode::from_raw_mode(bits)
            }
            Err(rustix::io::Errno::NOENT) => Mode::RUSR | Mode::WUSR,
            Err(error) => return Err(error.into()),
        };
        let nonce = format!(
            ".restore-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let result = (|| -> Result<()> {
            let mut temp = File::from(fs::openat(
                &directory,
                &nonce,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode,
            )?);
            temp.write_all(bytes)?;
            temp.sync_all()?;
            fs::renameat(&directory, &nonce, &directory, part)?;
            fs::fsync(&directory)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&directory, &nonce, fs::AtFlags::empty());
        }
        return result;
    }
    bail!("artifact path must name a file")
}

/// Creates a new owner-only file; existing paths are never rewritten.
fn write_private_immutable(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("stored artifact needs a directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .map_err(|error| error.error)
        .with_context(|| format!("stored artifact already exists: {}", path.display()))?;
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
    fn artifact_requires_a_file_unique_to_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        let original = root.path().join("other.txt");
        std::fs::write(&original, "fixture").unwrap();
        std::fs::hard_link(original, ws.join("alias.txt")).unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();
        let error = store
            .register(&ws, Path::new("alias.txt"), "run-1")
            .unwrap_err();
        assert!(error.to_string().contains("multiple hard links"));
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
    fn refresh_tracks_changed_files_deduplicates_unchanged_and_counts_missing() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("changed.md"), "before").unwrap();
        std::fs::write(ws.join("steady.md"), "steady").unwrap();
        std::fs::write(ws.join("deleted.md"), "will disappear").unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();
        for file in ["changed.md", "steady.md", "deleted.md"] {
            store.register(&ws, Path::new(file), "run-1").unwrap();
        }

        std::fs::write(ws.join("changed.md"), "after").unwrap();
        std::fs::remove_file(ws.join("deleted.md")).unwrap();
        let report = store.refresh(&ws, "manual-refresh").unwrap();
        assert_eq!(report.scanned, 3);
        assert_eq!(report.refreshed, 1);
        assert_eq!(report.unchanged, 1);
        assert_eq!(report.missing, 1);
        assert_eq!(store.find("changed.md").unwrap().versions.len(), 2);
        assert_eq!(store.find("steady.md").unwrap().versions.len(), 1);
        assert_eq!(store.find("deleted.md").unwrap().versions.len(), 1);

        let again = store.refresh(&ws, "manual-refresh").unwrap();
        assert_eq!(again.refreshed, 0);
        assert_eq!(again.unchanged, 2);
        assert_eq!(again.missing, 1);
        assert_eq!(store.find("changed.md").unwrap().versions.len(), 2);
    }

    #[test]
    fn restore_appends_a_rollback_version_and_refuses_unregistered_edits() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("report.md"), "first").unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();
        store
            .register(&ws, Path::new("report.md"), "run-1")
            .unwrap();
        std::fs::write(ws.join("report.md"), "second").unwrap();
        store
            .register(&ws, Path::new("report.md"), "run-2")
            .unwrap();

        std::fs::write(ws.join("report.md"), "untracked edit").unwrap();
        assert!(store.restore(&ws, "report.md", Some(1)).is_err());
        assert_eq!(
            std::fs::read(ws.join("report.md")).unwrap(),
            b"untracked edit"
        );

        std::fs::write(ws.join("report.md"), "second").unwrap();
        let restored = store.restore(&ws, "report.md", Some(1)).unwrap();
        assert_eq!(std::fs::read(ws.join("report.md")).unwrap(), b"first");
        assert_eq!(restored.versions.len(), 3);
        assert_eq!(restored.versions[2].run, "rollback-v1");
        assert_eq!(restored.versions[2].sha256, restored.versions[0].sha256);
    }

    #[test]
    fn restore_recreates_a_missing_tracked_file() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("report.md"), "saved").unwrap();
        let mut store = Store::open(root.path(), "proj1").unwrap();
        store
            .register(&ws, Path::new("report.md"), "run-1")
            .unwrap();
        std::fs::remove_file(ws.join("report.md")).unwrap();

        let restored = store.restore(&ws, "report.md", None).unwrap();
        assert_eq!(std::fs::read(ws.join("report.md")).unwrap(), b"saved");
        assert_eq!(restored.versions.len(), 1);
    }

    #[test]
    fn concurrent_registers_and_notes_serialize_against_fresh_history() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path());
        std::fs::write(ws.join("report.md"), "version one").unwrap();
        let mut initial = Store::open(root.path(), "proj1").unwrap();
        initial
            .register(&ws, Path::new("report.md"), "run-1")
            .unwrap();
        std::fs::write(ws.join("report.md"), "version two").unwrap();

        let mut writers = Vec::new();
        for index in 0..6 {
            let data = root.path().to_path_buf();
            let workspace = ws.clone();
            writers.push(std::thread::spawn(move || {
                let mut store = Store::open(&data, "proj1").unwrap();
                store
                    .register(
                        &workspace,
                        Path::new("report.md"),
                        &format!("parallel-{index}"),
                    )
                    .unwrap();
            }));
        }
        for writer in writers {
            writer.join().unwrap();
        }

        let mut annotators = Vec::new();
        for index in 0..6 {
            let data = root.path().to_path_buf();
            annotators.push(std::thread::spawn(move || {
                let mut store = Store::open(&data, "proj1").unwrap();
                store
                    .note("report.md", &format!("review {index}"), Some(2))
                    .unwrap();
            }));
        }
        for annotator in annotators {
            annotator.join().unwrap();
        }

        let reopened = Store::open(root.path(), "proj1").unwrap();
        let record = reopened.find("report.md").unwrap();
        assert_eq!(record.versions.len(), 2);
        assert_eq!(record.versions[1].notes.len(), 6);
        assert_eq!(
            std::fs::metadata(reopened.dir.join("history.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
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
