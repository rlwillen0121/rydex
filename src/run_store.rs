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
//!       model-selection.json (0600) a session's future model/effort override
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

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state;

const META_FILE: &str = "meta.json";
const PERMISSION_MODE_FILE: &str = "permission-mode.json";
const DECISION_APPROVAL_CLAIM_FILE: &str = "decision-approval-claimed.json";
const CHECK_FILE: &str = "check.json";
const MODEL_SELECTION_FILE: &str = "model-selection.json";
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
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Completed,
    CompletedUnplanned,
    UnmergedConflicts,
    Blocked,
    IncompletePlan,
    DelegationIncomplete,
    NeedsDecision,
    BudgetExceeded,
    RateLimited,
    AuthError,
    Failed,
    Stalled,
    Interrupted,
}

impl Outcome {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Completed | Self::CompletedUnplanned => 0,
            Self::UnmergedConflicts
            | Self::Blocked
            | Self::IncompletePlan
            | Self::DelegationIncomplete
            | Self::NeedsDecision
            | Self::BudgetExceeded => 3,
            Self::RateLimited => 4,
            Self::AuthError => 5,
            Self::Failed | Self::Stalled => 1,
            Self::Interrupted => 130,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Outcome {}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Stop,
    Pause,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Continuation {
    pub model: String,
    pub endpoint: String,
    pub effort: String,
    #[serde(default)]
    pub protocol: crate::model::Protocol,
    pub key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

/// The effective per-attempt mode is kept separate from the public run summary.
/// Older runs have no sidecar and fall back to their project's current policy.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PermissionModeState {
    pub mode: crate::permissions::Mode,
    #[serde(default)]
    pub explicit: bool,
}

/// A session-level model choice for future attempts. Historical `RunRecord`
/// values remain unchanged when this override is updated.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionModelSelection {
    pub model: String,
    pub effort: String,
    /// When the choice was saved. It only applies to the next attempt if it is
    /// newer than the session's newest attempt, so a later attempt started with
    /// another route (for example a command-line `--model` continue) wins.
    #[serde(default)]
    pub updated_ms: u64,
}

impl SessionModelSelection {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_selection_part(&self.model, 200),
            "model must be trimmed printable text no longer than 200 characters"
        );
        ensure!(
            valid_selection_part(&self.effort, 64),
            "effort must be trimmed printable text no longer than 64 characters"
        );
        Ok(())
    }
}

fn valid_selection_part(value: &str, max_len: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max_len
        && !value.chars().any(char::is_control)
        && value == value.trim()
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
    pub protocol: crate::model::Protocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_run_id: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<crate::decisions::Card>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scope: Option<PathBuf>,
    #[serde(
        default,
        rename = "exec_outcome",
        skip_serializing_if = "Option::is_none"
    )]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_owner: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_peer_messages: bool,
}

impl RunRecord {
    pub fn pending(
        project: &Path,
        prompt: &str,
        model: &str,
        endpoint: &str,
        effort: &str,
    ) -> Self {
        Self {
            id: String::new(),
            project: project.to_path_buf(),
            prompt: prompt.into(),
            model: model.into(),
            endpoint: endpoint.into(),
            effort: effort.into(),
            protocol: Default::default(),
            number: None,
            resumed_from: None,
            session_id: None,
            role: None,
            team_run_id: None,
            key_env: None,
            connection_id: None,
            continuation: None,
            created_ms: 0,
            updated_ms: 0,
            status: RunStatus::Running,
            answer: None,
            error: None,
            retry_at_ms: None,
            exit_code: None,
            decision: None,
            write_scope: None,
            outcome: None,
            project_id: None,
            budget_owner: None,
            accept_peer_messages: false,
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct RunIndex {
    last: u64,
    legacy: BTreeMap<String, u64>,
}

pub struct RunStore {
    runs_dir: PathBuf,
    indexes_dir: PathBuf,
    /// Parent links are immutable after publication. Avoid decoding unrelated records on every live refresh.
    report_parents: std::sync::Mutex<BTreeMap<String, Option<String>>>,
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
        let indexes_dir = data_dir.join("run-indexes");
        state::private_dir(&indexes_dir)?;
        Ok(Self {
            runs_dir,
            indexes_dir,
            report_parents: Default::default(),
            nonce: fresh_nonce(),
            counter: AtomicU64::new(0),
        })
    }

    /// Creates a new run directory and its initial `Running` metadata.
    #[cfg(test)]
    fn create(
        &self,
        project: &Path,
        prompt: &str,
        model: &str,
        endpoint: &str,
        effort: &str,
    ) -> Result<(RunRecord, File)> {
        self.start(RunRecord::pending(project, prompt, model, endpoint, effort))
    }

    pub fn start(&self, mut record: RunRecord) -> Result<(RunRecord, File)> {
        let index_path = self.index_path(&record.project);
        let _index_lock = self.lock_index(&index_path)?;
        let mut index = self.read_index(&index_path, &record.project)?;
        if let Some(parent) = &record.resumed_from {
            validate_id(parent)?;
            let previous = read_meta(&self.runs_dir.join(parent))?;
            ensure!(
                previous.project == record.project,
                "session belongs to a different project"
            );
            ensure!(
                previous.status != RunStatus::Running,
                "session is still active"
            );
            let session = previous.session_id.as_deref().unwrap_or(&previous.id);
            ensure!(
                !self.read_records()?.iter().any(|run| {
                    run.project == record.project && run.resumed_from.as_ref() == Some(parent)
                }),
                "attempt has a continuation. Select the newest attempt in the session"
            );
            record.session_id = Some(session.to_owned());
        }
        index.last = index
            .last
            .checked_add(1)
            .context("attempt number exhausted")?;
        record.number = Some(index.last);
        // Reserve the number before publishing the directory. A crash can leave a gap,
        // but no later run can reuse a number that another process already observed.
        state::write(&index_path, &index, false)?;
        let now = now_ms();
        record.created_ms = now;
        record.updated_ms = now;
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
            record.id = format!("{RUN_DIR_PREFIX}{now}-{pid}-{nonce:016x}");
            if record.resumed_from.is_none() {
                record.session_id = Some(record.id.clone());
            }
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
                    return Err(err).with_context(|| format!("publish attempt {}", dir.display()));
                }
            }
        }
        anyhow::bail!("could not allocate a unique attempt ID")
    }

    /// Loads the metadata for a single run.
    pub fn load(&self, id: &str) -> Result<RunRecord> {
        validate_id(id)?;
        let dir = self.runs_dir.join(id);
        ensure!(
            dir.is_dir(),
            "attempt directory {} does not exist",
            dir.display()
        );
        let mut record = read_meta(&dir)?;
        if record.number.is_none() {
            let index = self.index_for(&record.project)?;
            record.number = index.legacy.get(id).copied();
        }
        Ok(record)
    }

    /// Return the canonical session ID for an attempt, including legacy runs
    /// whose `session_id` field was not stored.
    pub fn session_id_for_attempt(&self, id: &str) -> Result<String> {
        let record = self.load(id)?;
        Ok(record.session_id.unwrap_or(record.id))
    }

    /// Save a future model/effort choice in the first attempt's private session
    /// directory. The session anchor is validated before it is used as a path.
    pub fn save_session_model_selection(
        &self,
        session_id: &str,
        selection: &SessionModelSelection,
    ) -> Result<()> {
        validate_id(session_id)?;
        selection.validate()?;
        let record = self.load(session_id)?;
        ensure!(
            record.session_id.as_deref().unwrap_or(&record.id) == session_id,
            "attempt is not the session anchor"
        );
        let selection = SessionModelSelection {
            updated_ms: now_ms(),
            ..selection.clone()
        };
        state::write(
            &self.directory(session_id)?.join(MODEL_SELECTION_FILE),
            &selection,
            false,
        )
    }

    /// The session's saved model/effort choice if it was made after the
    /// session's newest attempt started, i.e. it should drive the next attempt.
    pub fn pending_session_model_selection(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionModelSelection>> {
        let Some(selection) = self.load_session_model_selection(session_id)? else {
            return Ok(None);
        };
        let newest = self
            .read_records()?
            .iter()
            .filter(|run| run.session_id.as_deref().unwrap_or(&run.id) == session_id)
            .map(|run| run.created_ms)
            .max()
            .unwrap_or_default();
        Ok((selection.updated_ms > newest).then_some(selection))
    }

    /// Load a session's future model/effort choice, if one has been selected.
    pub fn load_session_model_selection(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionModelSelection>> {
        validate_id(session_id)?;
        let record = self.load(session_id)?;
        ensure!(
            record.session_id.as_deref().unwrap_or(&record.id) == session_id,
            "attempt is not the session anchor"
        );
        let file = self.directory(session_id)?.join(MODEL_SELECTION_FILE);
        match fs::symlink_metadata(&file) {
            Ok(_) => {
                let selection: SessionModelSelection = state::read(&file)?;
                selection.validate()?;
                Ok(Some(selection))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Lists all runs, newest first (by `created_ms`, then `id` descending
    /// as a deterministic tie-break).
    ///
    /// Entries in `runs/` that do not look like run directories are ignored.
    /// Entries that look like run directories but whose metadata is missing
    /// or malformed are surfaced as errors.
    pub fn list(&self) -> Result<Vec<RunRecord>> {
        let mut records = self.read_records()?;
        let mut indexes = BTreeMap::new();
        for record in &mut records {
            if record.number.is_none() {
                let index = match indexes.entry(record.project.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.index_for(&record.project)?)
                    }
                };
                record.number = index.legacy.get(&record.id).copied();
            }
        }
        Ok(records)
    }

    /// Discover new child attempts and refresh the records already attached to this parent.
    pub fn reports_for(&self, parent: &str) -> Result<Vec<RunRecord>> {
        validate_id(parent)?;
        let mut parents = self
            .report_parents
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut reports = Vec::new();
        for entry in fs::read_dir(&self.runs_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str() else { continue };
            if !is_run_dir_name(id)
                || parents
                    .get(id)
                    .is_some_and(|p| p.as_deref() != Some(parent))
            {
                continue;
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let mut record = read_meta(&entry.path())?;
            parents
                .entry(id.to_owned())
                .or_insert_with(|| record.team_run_id.clone());
            if record.team_run_id.as_deref() == Some(parent) {
                if record.number.is_none() {
                    record.number = self.index_for(&record.project)?.legacy.get(id).copied();
                }
                reports.push(record);
            }
        }
        Ok(reports)
    }

    fn read_records(&self) -> Result<Vec<RunRecord>> {
        let mut records = Vec::new();
        let entries = fs::read_dir(&self.runs_dir)
            .with_context(|| format!("read attempt records in {}", self.runs_dir.display()))?;
        for entry in entries {
            let entry = entry.context("read attempt directory entry")?;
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
                .with_context(|| format!("malformed attempt record in {}", path.display()))?;
            records.push(record);
        }
        records.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(records)
    }

    fn index_path(&self, project: &Path) -> PathBuf {
        let hash = Sha256::digest(project.as_os_str().as_encoded_bytes());
        self.indexes_dir.join(format!("{hash:x}.json"))
    }

    fn lock_index(&self, path: &Path) -> Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_extension("lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn index_for(&self, project: &Path) -> Result<RunIndex> {
        let path = self.index_path(project);
        if path.is_file() {
            return state::read(&path);
        }
        let _lock = self.lock_index(&path)?;
        let index = self.read_index(&path, project)?;
        state::write(&path, &index, false)?;
        Ok(index)
    }

    fn read_index(&self, path: &Path, project: &Path) -> Result<RunIndex> {
        if path.is_file() {
            return state::read(path);
        }
        let records = self.read_records()?;
        let mut index = RunIndex::default();
        for record in records.iter().rev().filter(|run| run.project == project) {
            if let Some(number) = record.number {
                index.last = index.last.max(number);
            } else {
                index.last += 1;
                index.legacy.insert(record.id.clone(), index.last);
            }
        }
        Ok(index)
    }

    pub fn request_control(&self, id: &str, action: Control) -> Result<()> {
        ensure!(
            self.load(id)?.status == RunStatus::Running,
            "session is not active"
        );
        let path = self.directory(id)?.join("control.json");
        match state::write(&path, &action, true) {
            Ok(()) => Ok(()),
            Err(_) if path.is_file() => {
                ensure!(
                    state::read::<Control>(&path)? == action,
                    "session already has a different control request"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub fn decision_reply(&self, id: &str) -> Result<Option<crate::decisions::Reply>> {
        let path = self.directory(id)?.join("decision-reply.json");
        match state::read(&path) {
            Ok(reply) => Ok(Some(reply)),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn resolve_decision(&self, id: &str, reply: crate::decisions::Reply) -> Result<()> {
        let run = self.load(id)?;
        ensure!(run.status == RunStatus::Paused, "session is not paused");
        run.decision
            .as_ref()
            .context("session has no saved decision")?
            .validate_reply(&reply)?;
        let path = self.directory(id)?.join("decision-reply.json");
        match state::write(&path, &reply, true) {
            Ok(()) => Ok(()),
            Err(_) if path.is_file() => {
                ensure!(
                    self.decision_reply(id)? == Some(reply),
                    "session already has a different decision reply"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Consume a saved one-time approval receipt. The create-only private
    /// marker makes repeated and concurrent resumes fail closed.
    pub fn claim_approved_decision(&self, id: &str) -> Result<()> {
        let run = self.load(id)?;
        ensure!(run.status == RunStatus::Paused, "session is not paused");
        let card = run
            .decision
            .as_ref()
            .context("session has no saved decision")?;
        ensure!(
            self.decision_reply(id)? == Some(crate::decisions::Reply::Approve)
                && card.approved_call().is_some(),
            "session has no approved one-time action"
        );
        let path = self.directory(id)?.join(DECISION_APPROVAL_CLAIM_FILE);
        match state::write(&path, &serde_json::json!({ "claimed": true }), true) {
            Ok(()) => Ok(()),
            Err(_error) if fs::symlink_metadata(&path).is_ok() => {
                anyhow::bail!("this one-time approval was already used")
            }
            Err(error) => Err(error),
        }
    }

    pub async fn await_control(&self, id: &str) -> Result<Control> {
        let path = self.directory(id)?.join("control.json");
        loop {
            if path.is_file() {
                return state::read(&path);
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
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
            "attempt directory {} does not exist",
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

    /// Save the effective permission mode selected for this attempt.
    pub fn save_permission_mode(&self, id: &str, mode: PermissionModeState) -> Result<()> {
        let dir = self.directory(id)?;
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "attempt directory {} does not exist",
            dir.display()
        );
        state::write(&dir.join(PERMISSION_MODE_FILE), &mode, true)
    }

    /// Load an attempt's effective mode, or `None` for legacy attempts.
    pub fn load_permission_mode(&self, id: &str) -> Result<Option<PermissionModeState>> {
        let dir = self.directory(id)?;
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "attempt directory {} does not exist",
            dir.display()
        );
        let file = dir.join(PERMISSION_MODE_FILE);
        match fs::symlink_metadata(&file) {
            Ok(_) => Ok(Some(state::read(&file)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Store the fixed argv used for this attempt outside the public run record.
    /// Command arguments can contain local values that should not appear in run JSON output.
    pub fn save_check(&self, id: &str, argv: &[String], explicit: bool) -> Result<()> {
        ensure!(!argv.is_empty(), "check requires a program");
        let file = self.directory(id)?.join(CHECK_FILE);
        state::write(
            &file,
            &SavedCheck {
                argv: argv.to_vec(),
                explicit,
            },
            true,
        )
    }

    /// Return the saved argv and whether it was explicitly configured. Legacy attempts have no sidecar.
    pub fn load_check(&self, id: &str) -> Result<(Vec<String>, bool)> {
        let file = self.directory(id)?.join(CHECK_FILE);
        match fs::symlink_metadata(&file) {
            Ok(_) => {
                let saved: SavedCheck = state::read(&file)?;
                ensure!(!saved.argv.is_empty(), "saved check has no program");
                Ok((saved.argv, saved.explicit))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false)),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SavedCheck {
    argv: Vec<String>,
    explicit: bool,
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
    ensure!(!id.is_empty(), "attempt ID is empty");
    ensure!(id.len() <= 128, "attempt ID too long: {}", id);
    ensure!(
        id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "attempt ID contains unsafe characters: {id:?}"
    );
    ensure!(!id.chars().all(|c| c == '-'), "invalid attempt ID: {id:?}");
    Ok(())
}

fn read_meta(run_dir: &Path) -> Result<RunRecord> {
    ensure!(
        fs::symlink_metadata(run_dir)?.is_dir(),
        "expected an attempt directory"
    );
    let mut record: RunRecord = state::read(&run_dir.join(META_FILE))?;
    ensure!(
        run_dir
            .file_name()
            .is_some_and(|name| name == record.id.as_str()),
        "attempt ID disagrees with its directory"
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                record.status = RunStatus::Interrupted;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_numbers_survive_history_changes_and_continuations_are_linear() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("state")).unwrap();
        let project = Path::new("/test/legacy");
        let first = RunRecord::pending(project, "first", "m", "http://localhost", "low");
        let (mut first, owner) = store.start(first).unwrap();
        first.number = None;
        first.session_id = None;
        first.status = RunStatus::Completed;
        store.save(&first).unwrap();
        drop(owner);
        fs::remove_file(store.index_path(project)).unwrap();
        assert_eq!(store.load(&first.id).unwrap().number, Some(1));

        let mut second = RunRecord::pending(project, "second", "m", "http://localhost", "low");
        second.resumed_from = Some(first.id.clone());
        let (second, owner) = store.start(second.clone()).unwrap();
        assert_eq!(second.number, Some(2));
        assert_eq!(second.session_id.as_deref(), Some(first.id.as_str()));
        let mut fork = RunRecord::pending(project, "fork", "m", "http://localhost", "low");
        fork.resumed_from = Some(first.id.clone());
        assert!(store.start(fork).is_err());
        drop(owner);

        fs::remove_dir_all(store.directory(&first.id).unwrap()).unwrap();
        assert_eq!(store.load(&second.id).unwrap().number, Some(2));
        let (third, _) = store
            .create(project, "third", "m", "http://localhost", "low")
            .unwrap();
        assert_eq!(third.number, Some(3));
    }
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
    fn saved_check_argv_is_private_and_legacy_attempts_have_no_check() {
        let (_tmp, store) = sample_store();
        let (run, owner) = create_running(&store);
        let argv = vec!["cargo".into(), "test".into(), "--locked".into()];
        store.save_check(&run.id, &argv, true).unwrap();
        let check_path = store.directory(&run.id).unwrap().join(CHECK_FILE);
        assert_eq!(
            fs::metadata(&check_path).unwrap().permissions().mode() & 0o077,
            0
        );
        assert_eq!(store.load_check(&run.id).unwrap(), (argv, true));
        store.save(&run).unwrap();
        assert!(
            !serde_json::to_string(&store.load(&run.id).unwrap())
                .unwrap()
                .contains("--locked")
        );
        drop(owner);

        let (legacy, _owner) = store
            .start(RunRecord::pending(
                Path::new("/tmp/legacy-project"),
                "continue the work",
                "test-model",
                "http://localhost:1234",
                "low",
            ))
            .unwrap();
        assert_eq!(store.load_check(&legacy.id).unwrap(), (Vec::new(), false));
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

    #[test]
    fn permission_mode_sidecar_round_trips_and_legacy_attempts_have_none() {
        let (_tmp, store) = sample_store();
        let project = Path::new("/tmp/project");
        let (run, _owner) = store
            .start(RunRecord::pending(
                project,
                "run",
                "m",
                "http://localhost",
                "low",
            ))
            .unwrap();
        assert_eq!(store.load_permission_mode(&run.id).unwrap(), None);

        let mode = PermissionModeState {
            mode: crate::permissions::Mode::ReadOnly,
            explicit: true,
        };
        store.save_permission_mode(&run.id, mode).unwrap();
        assert_eq!(store.load_permission_mode(&run.id).unwrap(), Some(mode));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let file = store.directory(&run.id).unwrap().join(PERMISSION_MODE_FILE);
            fs::remove_file(&file).unwrap();
            symlink("missing-sidecar", &file).unwrap();
            assert!(store.load_permission_mode(&run.id).is_err());
        }
    }

    #[test]
    fn approved_decision_receipt_can_be_claimed_only_once_concurrently() {
        let (tmp, store) = sample_store();
        let run = RunRecord::pending(
            Path::new("/tmp/project"),
            "write one file",
            "m",
            "http://localhost",
            "low",
        );
        let (mut run, owner) = store.start(run).unwrap();
        run.status = RunStatus::Paused;
        run.decision = Some(crate::decisions::Card {
            kind: crate::decisions::Kind::Permission,
            request: serde_json::json!({
                "tool":"write_file",
                "arguments":{"path":"new.txt","content":"approved"}
            }),
            tool_call_id: Some("call-1".into()),
        });
        store.save(&run).unwrap();
        store
            .resolve_decision(&run.id, crate::decisions::Reply::Approve)
            .unwrap();
        drop(owner);

        let data_dir = tmp.path().join("data");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let claim = |barrier: std::sync::Arc<std::sync::Barrier>| {
            let data_dir = data_dir.clone();
            let id = run.id.clone();
            std::thread::spawn(move || {
                let store = RunStore::open(&data_dir).unwrap();
                barrier.wait();
                store.claim_approved_decision(&id).is_ok()
            })
        };
        let a = claim(barrier.clone());
        let b = claim(barrier);
        let successes = [a.join().unwrap(), b.join().unwrap()]
            .into_iter()
            .filter(|claimed| *claimed)
            .count();
        assert_eq!(successes, 1);
        assert!(store.claim_approved_decision(&run.id).is_err());
    }

    fn wait_a_millisecond() {
        let start = now_ms();
        while now_ms() <= start {
            std::thread::yield_now();
        }
    }

    #[test]
    fn session_model_selection_round_trips_on_the_anchor_only() {
        let (_tmp, store) = sample_store();
        let first = sample_record(&store);
        assert_eq!(store.load_session_model_selection(&first.id).unwrap(), None);
        let before = now_ms();
        let choice = SessionModelSelection {
            model: "deep-model".into(),
            effort: "high".into(),
            updated_ms: 0,
        };
        store
            .save_session_model_selection(&first.id, &choice)
            .unwrap();
        let loaded = store
            .load_session_model_selection(&first.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            (loaded.model.as_str(), loaded.effort.as_str()),
            ("deep-model", "high")
        );
        assert!(loaded.updated_ms >= before);

        let mut second = RunRecord::pending(
            Path::new("/tmp/project"),
            "next",
            "test-model",
            "http://localhost:1234",
            "low",
        );
        second.resumed_from = Some(first.id.clone());
        let (second, _owner) = store.start(second).unwrap();
        assert!(
            store
                .save_session_model_selection(&second.id, &choice)
                .is_err()
        );
        assert!(store.load_session_model_selection(&second.id).is_err());

        // Files written before `updated_ms` existed still load.
        fs::write(
            store
                .directory(&first.id)
                .unwrap()
                .join(MODEL_SELECTION_FILE),
            r#"{"model":"old","effort":"low"}"#,
        )
        .unwrap();
        let legacy = store
            .load_session_model_selection(&first.id)
            .unwrap()
            .unwrap();
        assert_eq!(legacy.updated_ms, 0);
    }

    #[test]
    fn pending_selection_only_applies_when_newer_than_the_newest_attempt() {
        let (_tmp, store) = sample_store();
        let first = sample_record(&store);
        let choice = SessionModelSelection {
            model: "chosen".into(),
            effort: "max".into(),
            updated_ms: 0,
        };
        wait_a_millisecond();
        store
            .save_session_model_selection(&first.id, &choice)
            .unwrap();
        let pending = store.pending_session_model_selection(&first.id).unwrap();
        assert_eq!(pending.map(|s| s.model).as_deref(), Some("chosen"));

        wait_a_millisecond();
        let mut second = RunRecord::pending(
            Path::new("/tmp/project"),
            "next",
            "cli-model",
            "http://localhost:1234",
            "low",
        );
        second.resumed_from = Some(first.id.clone());
        let (_second, _owner) = store.start(second).unwrap();
        assert_eq!(
            store.pending_session_model_selection(&first.id).unwrap(),
            None
        );

        fs::write(
            store
                .directory(&first.id)
                .unwrap()
                .join(MODEL_SELECTION_FILE),
            "{not json",
        )
        .unwrap();
        assert!(store.pending_session_model_selection(&first.id).is_err());
    }
}
