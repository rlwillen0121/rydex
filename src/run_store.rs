//! Durable on-disk registry of runs.
//!
//! Layout under `data_dir`:
//!
//! ```text
//! data_dir/
//!   runs/
//!     r-<time_ms>-<pid>-<nonce>/
//!       meta.json      (0600)  the RunRecord
//!       trace.jsonl    (created elsewhere by the Trace writer, 0600)
//! ```
//!
//! Design notes:
//! - Directory names are the run ids; ids are validated so they can never
//!   escape `runs/` (no `.`, `..`, separators, or non-alphanumeric chars
//!   beyond `-`).
//! - Metadata is written atomically: a per-writer unique temp file is
//!   created with `create_new` (0600), synced, then renamed over
//!   `meta.json`. Concurrent writers therefore never observe a partial
//!   record.
//! - Malformed records under a well-formed run directory are surfaced as
//!   errors from `list`/`load`; only clearly unrelated entries in `runs/`
//!   are ignored.

use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::state;

const META_FILE: &str = "meta.json";
const TRACE_FILE: &str = "trace.jsonl";
const RUN_DIR_PREFIX: &str = "r-";

/// Lifecycle of a run. Serialized in snake case.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Interrupted,
    Completed,
    Failed,
    Stopped,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Continuation {
    pub model: String,
    pub endpoint: String,
    pub effort: String,
    pub key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

/// One persisted run record. Serialized as JSON in `runs/<id>/meta.json`.
///
/// Note: `Copy` cannot be derived here because `String`/`PathBuf` are not
/// `Copy`; use `Clone`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RunRecord {
    pub id: String,
    pub project: PathBuf,
    pub prompt: String,
    pub model: String,
    pub endpoint: String,
    pub effort: String,
    #[serde(default)]
    pub key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<Continuation>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub status: RunStatus,
    pub answer: Option<String>,
    pub error: Option<String>,
}

pub struct RunStore {
    runs_dir: PathBuf,
    /// Per-process randomness mixed into generated ids so two clients (and
    /// even two threads) rarely collide on the same millisecond.
    nonce: u64,
    /// Per-store counter for id retries and temp-file uniqueness.
    counter: AtomicU64,
}

impl RunStore {
    /// Opens (creating if needed) the store rooted at `data_dir`.
    /// Both `data_dir` and `data_dir/runs` are forced to mode 0700.
    pub fn open(data_dir: &Path) -> Result<Self> {
        state::private_dir(data_dir)?;
        let runs_dir = data_dir.join("runs");
        state::private_dir(&runs_dir)?;
        Ok(Self {
            runs_dir,
            nonce: fresh_nonce(),
            counter: AtomicU64::new(0),
        })
    }

    /// Creates a new run directory and its initial `Running` metadata.
    pub fn create(
        &self,
        project: &Path,
        prompt: &str,
        model: &str,
        endpoint: &str,
        effort: &str,
    ) -> Result<(RunRecord, File)> {
        let now = now_ms();
        let pid = std::process::id() as u64;
        let staged = tempfile::Builder::new()
            .prefix(".run-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.runs_dir)?;
        let owner = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(staged.path().join("owner"))?;
        owner.try_lock()?;
        for _ in 0..64 {
            let nonce = self.nonce ^ self.counter.fetch_add(1, Ordering::Relaxed);
            let id = format!("{RUN_DIR_PREFIX}{now}-{pid}-{nonce:016x}");
            let record = RunRecord {
                id,
                project: project.to_path_buf(),
                prompt: prompt.into(),
                model: model.into(),
                endpoint: endpoint.into(),
                effort: effort.into(),
                key_env: None,
                connection_id: None,
                continuation: None,
                created_ms: now,
                updated_ms: now,
                status: RunStatus::Running,
                answer: None,
                error: None,
            };
            state::write(&staged.path().join(META_FILE), &record, false)?;
            let dir = self.runs_dir.join(&record.id);
            match fs::rename(staged.path(), &dir) {
                Ok(()) => return Ok((record, owner)),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::AlreadyExists
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("publish run {}", dir.display()));
                }
            }
        }
        anyhow::bail!("run id collision retries exhausted")
    }

    /// Loads the metadata for a single run.
    pub fn load(&self, id: &str) -> Result<RunRecord> {
        validate_id(id)?;
        let dir = self.runs_dir.join(id);
        ensure!(
            dir.is_dir(),
            "run directory {} does not exist",
            dir.display()
        );
        read_meta(&dir)
    }

    /// Lists all runs, newest first (by `created_ms`, then `id` descending
    /// as a deterministic tie-break).
    ///
    /// Entries in `runs/` that do not look like run directories are ignored.
    /// Entries that look like run directories but whose metadata is missing
    /// or malformed are surfaced as errors.
    pub fn list(&self) -> Result<Vec<RunRecord>> {
        let mut records = Vec::new();
        let entries = fs::read_dir(&self.runs_dir)
            .with_context(|| format!("read runs dir {}", self.runs_dir.display()))?;
        for entry in entries {
            let entry = entry.context("read runs dir entry")?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !is_run_dir_name(&name) {
                // Unrelated file/dir (editor droppings, stale tmp, etc.).
                continue;
            }
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                // A well-formed *name* that is not a directory is odd; skip
                // rather than fail the whole listing.
                continue;
            }
            let path = entry.path();
            let record = read_meta(&path)
                .with_context(|| format!("malformed run record in {}", path.display()))?;
            records.push(record);
        }
        records.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(records)
    }

    /// Atomically persists `run`'s metadata into its run directory.
    ///
    /// The record is serialized to a unique temp file (0600, `create_new`),
    /// synced, then renamed over `meta.json`, so readers never see a partial
    /// record. The id in the record is validated and must match the
    /// directory the store would address.
    pub fn save(&self, run: &RunRecord) -> Result<()> {
        validate_id(&run.id)?;
        let dir = self.runs_dir.join(&run.id);
        ensure!(
            dir.is_dir(),
            "run directory {} does not exist",
            dir.display()
        );
        state::write(&dir.join(META_FILE), run, false)
    }

    /// Path of the JSONL trace file for a run (the file itself is created by
    /// the trace writer).
    pub fn trace_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.runs_dir.join(id).join(TRACE_FILE))
    }

    /// The run's directory.
    pub fn directory(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.runs_dir.join(id))
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Per-process random u64, used to seed id generation.
fn fresh_nonce() -> u64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(now_ms() * 1_000_000);
    hasher.write_usize(std::process::id() as usize);
    hasher.write_usize(&hasher as *const _ as usize);
    hasher.finish()
}

fn is_run_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(RUN_DIR_PREFIX) else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Run ids must be safe to join into a path: only `[A-Za-z0-9-]+`, which
/// excludes `.`, `..`, separators and everything else.
fn validate_id(id: &str) -> Result<()> {
    ensure!(!id.is_empty(), "run id is empty");
    ensure!(id.len() <= 128, "run id too long: {}", id);
    ensure!(
        id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "run id contains unsafe characters: {id:?}"
    );
    ensure!(
        !id.chars().all(|c| c == '-'),
        "run id is not a real identifier: {id:?}"
    );
    Ok(())
}

fn read_meta(run_dir: &Path) -> Result<RunRecord> {
    ensure!(
        fs::symlink_metadata(run_dir)?.is_dir(),
        "expected a real run directory"
    );
    let mut record: RunRecord = state::read(&run_dir.join(META_FILE))?;
    ensure!(
        run_dir
            .file_name()
            .is_some_and(|name| name == record.id.as_str()),
        "run id disagrees with its directory"
    );
    if record.status == RunStatus::Running {
        match OpenOptions::new().write(true).open(run_dir.join("owner")) {
            Ok(owner) => match owner.try_lock() {
                Ok(()) => {
                    record = state::read(&run_dir.join(META_FILE))?;
                    if record.status == RunStatus::Running {
                        record.status = RunStatus::Interrupted;
                    }
                }
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error.into()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_store() -> (TempDir, RunStore) {
        let tmp = TempDir::new().unwrap();
        let store = RunStore::open(&tmp.path().join("data")).unwrap();
        (tmp, store)
    }

    fn sample_record(store: &RunStore) -> RunRecord {
        let (mut record, owner) = create_running(store);
        record.status = RunStatus::Completed;
        store.save(&record).unwrap();
        drop(owner);
        record
    }

    fn create_running(store: &RunStore) -> (RunRecord, File) {
        store
            .create(
                Path::new("/tmp/project"),
                "fix the bug",
                "test-model",
                "http://localhost:1234",
                "low",
            )
            .unwrap()
    }

    #[test]
    fn create_then_load_roundtrips() {
        let (_tmp, store) = sample_store();
        let (created, owner) = create_running(&store);

        assert_eq!(created.status, RunStatus::Running);
        assert!(created.answer.is_none());
        assert!(created.error.is_none());
        assert_eq!(created.created_ms, created.updated_ms);

        let loaded = store.load(&created.id).unwrap();
        assert_eq!(loaded, created);
        drop(owner);
        assert_eq!(
            store.load(&created.id).unwrap().status,
            RunStatus::Interrupted
        );
    }

    #[test]
    fn save_updates_visible_to_load_and_list() {
        let (_tmp, store) = sample_store();
        let mut run = sample_record(&store);
        run.status = RunStatus::Completed;
        run.answer = Some("done".into());
        run.updated_ms += 5;
        store.save(&run).unwrap();

        assert_eq!(store.load(&run.id).unwrap(), run);
        let listed = store.list().unwrap();
        assert_eq!(listed, vec![run]);
    }

    #[test]
    fn list_is_newest_first() {
        let (_tmp, store) = sample_store();
        let first = sample_record(&store);
        std::thread::sleep(std::time::Duration::from_millis(3));
        let second = sample_record(&store);
        std::thread::sleep(std::time::Duration::from_millis(3));
        let third = sample_record(&store);

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0], third);
        assert_eq!(listed[1], second);
        assert_eq!(listed[2], first);
    }

    #[test]
    fn ids_cannot_traverse() {
        let (_tmp, store) = sample_store();
        for bad in [
            "..",
            ".",
            "../outside",
            "a/b",
            "r-1-1-1/../../etc",
            "r-1_1",
            "",
            "\u{1F600}",
            "r-\u{0}",
        ] {
            assert!(store.load(bad).is_err(), "load accepted {bad:?}");
            assert!(
                store.trace_path(bad).is_err(),
                "trace_path accepted {bad:?}"
            );
            assert!(store.directory(bad).is_err(), "directory accepted {bad:?}");
        }

        // save must also refuse a record whose id would escape runs/.
        let (_tmp2, store2) = sample_store();
        let mut forged = sample_record(&store2);
        forged.id = "r-1-1-1/../../../../tmp/pwned".into();
        assert!(store2.save(&forged).is_err());
    }

    #[test]
    fn stores_are_isolated() {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        let store_a = RunStore::open(&a.path().join("data")).unwrap();
        let store_b = RunStore::open(&b.path().join("data")).unwrap();

        let run = sample_record(&store_a);
        assert_eq!(store_a.load(&run.id).unwrap(), run);
        assert!(store_b.load(&run.id).is_err());
        assert!(store_b.list().unwrap().is_empty());
        assert!(store_a.list().unwrap().into_iter().any(|r| r.id == run.id));
    }

    #[test]
    fn ignores_unrelated_entries_in_runs_dir() {
        let (_tmp, store) = sample_store();
        let run = sample_record(&store);

        fs::write(store.runs_dir.join("notes.txt"), b"hello").unwrap();
        fs::create_dir(store.runs_dir.join("junk-dir")).unwrap();
        fs::write(store.runs_dir.join("r-1-1-1.txt"), b"not a dir").unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed, vec![run]);
    }

    #[test]
    fn malformed_record_is_surfaced_not_lost() {
        let (_tmp, store) = sample_store();
        let good = sample_record(&store);

        // A run-shaped directory with broken metadata must fail loudly.
        let broken = store.runs_dir.join("r-111-222-3333333333333333");
        fs::create_dir(&broken).unwrap();
        fs::write(broken.join("meta.json"), b"{ not json").unwrap();

        assert!(store.load("r-111-222-3333333333333333").is_err());
        assert!(store.list().is_err());

        // ...after writing valid metadata into it, list() succeeds again and
        // both records are visible.
        let mut fixed = good.clone();
        fixed.id = "r-111-222-3333333333333333".into();
        store.save(&fixed).unwrap();

        let mut listed = store.list().unwrap();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&good));
        assert!(listed.contains(&fixed));
    }

    #[test]
    fn status_serializes_snake_case() {
        let json = serde_json::to_string(&RunStatus::Completed).unwrap();
        assert_eq!(json, "\"completed\"");
        let back: RunStatus = serde_json::from_str("\"stopped\"").unwrap();
        assert_eq!(back, RunStatus::Stopped);
    }

    #[cfg(unix)]
    #[test]
    fn permissions_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, store) = sample_store();
        let run = sample_record(&store);

        let dir_mode = fs::metadata(store.runs_dir.join(&run.id))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);

        let meta_mode = fs::metadata(store.runs_dir.join(&run.id).join(META_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(meta_mode & 0o777, 0o600);

        let runs_mode = fs::metadata(&store.runs_dir).unwrap().permissions().mode();
        assert_eq!(runs_mode & 0o777, 0o700);
    }
}
