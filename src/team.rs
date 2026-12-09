use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::projects::{StaffingGoal, StaffingMode};
use crate::state;

/// A single position in the team org chart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Role {
    pub slug: String,
    pub name: String,
    pub reports_to: Option<String>,
    pub instructions: String,
    pub connection: Option<String>,
    pub model: Option<String>,
    /// Optional model family used as the automatic staffing ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ModelTier>,
    pub effort: Option<String>,
    /// Automatic staffing mode and limits. A missing value inherits project defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staffing: Option<RoleStaffing>,
    pub read_only: bool,
}

impl Role {
    pub fn new(slug: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            slug: slug.into(),
            name: name.into(),
            reports_to: None,
            instructions: String::new(),
            connection: None,
            model: None,
            tier: None,
            effort: None,
            staffing: None,
            read_only: false,
        }
    }

    fn root(slug: &str, name: &str) -> Self {
        Self::new(slug, name)
    }
}

/// Canonical model families used for bounded automatic staffing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Fast,
    Everyday,
    Deep,
    Top,
}

impl ModelTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Everyday => "everyday",
            Self::Deep => "deep",
            Self::Top => "top",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Fast => 0,
            Self::Everyday => 1,
            Self::Deep => 2,
            Self::Top => 3,
        }
    }

    fn from_rank(rank: u8) -> Self {
        match rank {
            0 => Self::Fast,
            1 => Self::Everyday,
            2 => Self::Deep,
            _ => Self::Top,
        }
    }

    pub fn from_model(model: &str) -> Option<Self> {
        match model.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Self::Fast),
            "everyday" => Some(Self::Everyday),
            "deep" => Some(Self::Deep),
            "top" => Some(Self::Top),
            _ => None,
        }
    }
}

/// Per-role staffing controls. The role's tier and effort remain the ceilings unless
/// these explicit bounds narrow them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RoleStaffing {
    pub mode: StaffingMode,
    pub min_tier: Option<ModelTier>,
    pub max_effort: Option<String>,
}

impl Default for RoleStaffing {
    fn default() -> Self {
        Self {
            mode: StaffingMode::Auto,
            min_tier: None,
            max_effort: None,
        }
    }
}

/// The bounded model and effort selected for one report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StaffingDecision {
    pub tier: Option<ModelTier>,
    pub effort: String,
    pub source: String,
    pub note: String,
}

pub struct StaffingRequest<'a> {
    pub project_mode: StaffingMode,
    pub goal: StaffingGoal,
    pub task: &'a str,
    pub requested_tier: Option<ModelTier>,
    pub requested_effort: Option<&'a str>,
    pub available_tiers: &'a [ModelTier],
    pub fallback_effort: &'a str,
}

pub struct StaffingReceiptDraft<'a> {
    pub report: &'a str,
    pub role: &'a str,
    pub branch: Option<&'a str>,
    pub tier: Option<ModelTier>,
    pub model: &'a str,
    pub effort: &'a str,
    pub goal: StaffingGoal,
    pub source: &'a str,
    pub note: &'a str,
}

/// Durable assignment receipt stored beside a run's team mailbox.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StaffingReceipt {
    pub sequence: u64,
    pub report: String,
    pub role: String,
    pub branch: Option<String>,
    pub tier: Option<ModelTier>,
    pub model: String,
    pub effort: String,
    pub goal: StaffingGoal,
    pub source: String,
    pub note: String,
    pub created_ms: u64,
}

/// Operator-submitted review receipt. It records a decision and evidence pointer;
/// it never merges or changes the reviewed branch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewReceipt {
    pub sequence: u64,
    pub branch: String,
    pub verdict: ReviewVerdict,
    pub summary: String,
    pub target_head: String,
    pub branch_head: String,
    pub created_ms: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamReceipts {
    pub staffing: Vec<StaffingReceipt>,
    pub reviews: Vec<ReviewReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoleStaffingLimits {
    pub mode: StaffingMode,
    pub min_tier: Option<ModelTier>,
    pub max_tier: Option<ModelTier>,
    pub max_effort: Option<ReasoningEffort>,
}

/// Canonical effort levels used by automatic staffing. Explicit provider-specific
/// values remain strings and are retained when no canonical cap applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lower")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Medium => 1,
            Self::High => 2,
            Self::Xhigh => 3,
            Self::Max => 4,
        }
    }
}

/// Effective role bounds after applying project and role policy.
pub fn effective_staffing_limits(role: &Role, project_mode: StaffingMode) -> RoleStaffingLimits {
    let own = role.staffing.as_ref();
    let has_exact_model = role.model.as_deref().is_some_and(|model| {
        !model.trim().is_empty() && ModelTier::from_model(model).is_none() && model != "inherit"
    });
    let mode = if project_mode == StaffingMode::Fixed {
        StaffingMode::Fixed
    } else {
        own.map(|staffing| staffing.mode).unwrap_or_else(|| {
            if has_exact_model && role.tier.is_none() {
                StaffingMode::Fixed
            } else {
                StaffingMode::Auto
            }
        })
    };
    let max_tier = role
        .tier
        .or_else(|| role.model.as_deref().and_then(ModelTier::from_model));
    let min_tier = own
        .and_then(|staffing| staffing.min_tier)
        .filter(|minimum| max_tier.is_none_or(|maximum| minimum.rank() <= maximum.rank()));
    let max_effort = own
        .and_then(|staffing| staffing.max_effort.as_deref())
        .or(role.effort.as_deref())
        .and_then(ReasoningEffort::parse);
    RoleStaffingLimits {
        mode,
        min_tier,
        max_tier,
        max_effort,
    }
}

/// Picks a deterministic staffing tier and effort, then clamps them to the role's
/// configured limits. Only mapped connection tiers are considered automatic options.
pub fn choose_staffing(role: &Role, request: StaffingRequest<'_>) -> StaffingDecision {
    let StaffingRequest {
        project_mode,
        goal,
        task,
        requested_tier,
        requested_effort,
        available_tiers,
        fallback_effort,
    } = request;
    let limits = effective_staffing_limits(role, project_mode);
    if limits.mode == StaffingMode::Fixed {
        return StaffingDecision {
            tier: limits.max_tier,
            effort: role
                .effort
                .as_deref()
                .unwrap_or(fallback_effort)
                .to_string(),
            source: "role".into(),
            note: "fixed by project or role".into(),
        };
    }

    let min_rank = limits.min_tier.map_or(0, ModelTier::rank);
    let auto_max_rank = limits.max_tier.map_or(2, ModelTier::rank).min(2); // `top` is never automatic.
    let max_rank = requested_tier
        .map(|tier| limits.max_tier.map_or(tier.rank(), ModelTier::rank))
        .unwrap_or(auto_max_rank);
    if min_rank > max_rank {
        return StaffingDecision {
            tier: None,
            effort: requested_effort.unwrap_or(fallback_effort).to_string(),
            source: "role".into(),
            note: "role bounds leave no available automatic tier; kept the configured model".into(),
        };
    }
    let mut candidates = available_tiers
        .iter()
        .copied()
        .filter(|tier| (min_rank..=max_rank).contains(&tier.rank()))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|tier| tier.rank());
    candidates.dedup();

    let requested = requested_tier;
    let proposed = requested.unwrap_or(match goal {
        StaffingGoal::Speed => ModelTier::Deep,
        StaffingGoal::Cost => ModelTier::Fast,
        StaffingGoal::Balanced => classify_task(task),
    });
    let bounded = ModelTier::from_rank(proposed.rank().clamp(min_rank, max_rank));
    let selected = candidates
        .iter()
        .copied()
        .filter(|tier| tier.rank() <= bounded.rank())
        .max_by_key(|tier| tier.rank())
        .or_else(|| candidates.first().copied());
    let clamped = requested.is_some_and(|value| value != bounded);
    let unavailable = candidates.is_empty() || selected != Some(bounded);
    let tier = selected;

    let proposed_effort = requested_effort
        .and_then(ReasoningEffort::parse)
        .or(match tier {
            Some(ModelTier::Fast) => Some(ReasoningEffort::Low),
            Some(ModelTier::Everyday) | None => Some(ReasoningEffort::Medium),
            Some(ModelTier::Deep) | Some(ModelTier::Top) => Some(ReasoningEffort::High),
        });
    let effort = match (proposed_effort, limits.max_effort) {
        (Some(request), Some(maximum)) if request.rank() > maximum.rank() => {
            maximum.as_str().to_string()
        }
        (Some(request), _) => request.as_str().to_string(),
        (None, Some(maximum)) => maximum.as_str().to_string(),
        (None, None) => requested_effort.unwrap_or(fallback_effort).to_string(),
    };
    let effort_clamped = requested_effort
        .and_then(ReasoningEffort::parse)
        .zip(limits.max_effort)
        .is_some_and(|(request, maximum)| request.rank() > maximum.rank());
    let source = if requested.is_some() || requested_effort.is_some() {
        if clamped || unavailable || effort_clamped {
            "clamped"
        } else {
            "orchestrator"
        }
    } else {
        "role"
    };
    let note = if unavailable {
        "connection has no matching tier mapping; used the nearest mapped tier"
    } else if clamped || effort_clamped {
        "requested staffing was limited by the role"
    } else if requested.is_some() || requested_effort.is_some() {
        "requested by the orchestrator"
    } else {
        match goal {
            StaffingGoal::Balanced => "selected from the task shape within role limits",
            StaffingGoal::Speed => "selected for the speed goal within role limits",
            StaffingGoal::Cost => "selected for the cost goal within role limits",
        }
    };
    StaffingDecision {
        tier,
        effort,
        source: source.into(),
        note: note.into(),
    }
}

fn classify_task(task: &str) -> ModelTier {
    let text = task.to_ascii_lowercase();
    if [
        "security",
        "migration",
        "architecture",
        "cross-module",
        "ambiguous",
        "hard debugging",
    ]
    .iter()
    .any(|term| text.contains(term))
    {
        ModelTier::Deep
    } else if [
        "search",
        "summarize",
        "summary",
        "check",
        "format",
        "mechanical",
    ]
    .iter()
    .any(|term| text.contains(term))
    {
        ModelTier::Fast
    } else {
        ModelTier::Everyday
    }
}

/// The full org chart for one project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Team {
    pub roles: Vec<Role>,
}

/// A durable note between roles working on one run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Message {
    pub sequence: u64,
    pub from: String,
    pub to: String,
    pub text: String,
    pub created_ms: u64,
}

/// A bounded page of messages for one role. `cursor` is the last sequence
/// examined, so callers can continue without re-reading the same page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Inbox {
    pub cursor: u64,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxRecord {
    version: u32,
    messages: Vec<Message>,
    #[serde(default)]
    staffing: Vec<StaffingReceipt>,
    #[serde(default)]
    reviews: Vec<ReviewReceipt>,
}

/// Run-scoped mailbox stored outside the project checkout.
///
/// Writes take an advisory lock and atomically replace the record, preserving
/// messages sent concurrently by the root and worker processes.
pub struct Mailbox {
    path: PathBuf,
    lock_path: PathBuf,
}

const MESSAGE_MAX_BYTES: usize = 8_000;
const MAILBOX_MAX_MESSAGES: usize = 4_096;
const MAILBOX_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAILBOX_MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const INBOX_PAGE_SIZE: usize = 100;
const MAILBOX_MAX_RECEIPTS: usize = 2_048;

fn valid_mailbox_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl Mailbox {
    /// Opens the mailbox for a project run. IDs are validated before they are
    /// used as path components; the mailbox is stored under private state.
    pub fn open(data: &Path, project_id: &str, run_id: &str) -> Result<Self> {
        ensure!(
            valid_project_id(project_id),
            "project id must be 64 hex characters"
        );
        ensure!(valid_mailbox_id(run_id), "invalid team run id");
        let dir = data.join("mailboxes").join(project_id);
        state::private_dir(&dir)?;
        Ok(Self {
            path: dir.join(format!("{run_id}.json")),
            lock_path: dir.join(format!("{run_id}.lock")),
        })
    }

    fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&self.lock_path)
            .with_context(|| format!("open team mailbox lock {}", self.lock_path.display()))?;
        let metadata = fs::symlink_metadata(&self.lock_path)?;
        ensure!(
            metadata.is_file(),
            "team mailbox lock is not a regular file"
        );
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "team mailbox lock must be private"
        );
        file.lock().context("lock team mailbox")?;
        Ok(file)
    }

    fn read_record(&self) -> Result<MailboxRecord> {
        if !self.path.exists() {
            return Ok(MailboxRecord {
                version: 1,
                messages: Vec::new(),
                staffing: Vec::new(),
                reviews: Vec::new(),
            });
        }
        let metadata = fs::symlink_metadata(&self.path)?;
        ensure!(metadata.is_file(), "team mailbox is not a regular file");
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "team mailbox must be private"
        );
        ensure!(
            metadata.len() <= MAILBOX_MAX_FILE_BYTES,
            "team mailbox file is too large"
        );
        let record: MailboxRecord =
            serde_json::from_reader(BufReader::new(File::open(&self.path)?))
                .context("decode team mailbox")?;
        ensure!(record.version == 1, "unsupported team mailbox version");
        ensure!(
            record.messages.len() <= MAILBOX_MAX_MESSAGES,
            "team mailbox contains too many messages"
        );
        ensure!(
            record.staffing.len() <= MAILBOX_MAX_RECEIPTS
                && record.reviews.len() <= MAILBOX_MAX_RECEIPTS,
            "team mailbox contains too many receipts"
        );
        let mut text_bytes = 0usize;
        for message in &record.messages {
            ensure!(
                valid_slug(&message.from) && valid_slug(&message.to),
                "invalid team mailbox role"
            );
            ensure!(
                !message.text.trim().is_empty() && message.text.len() <= MESSAGE_MAX_BYTES,
                "invalid team mailbox message"
            );
            text_bytes = text_bytes.saturating_add(message.text.len());
            ensure!(text_bytes <= MAILBOX_MAX_BYTES, "team mailbox is too large");
        }
        for receipt in &record.staffing {
            ensure!(
                receipt.sequence > 0
                    && valid_slug(&receipt.report)
                    && valid_slug(&receipt.role)
                    && receipt.branch.as_deref().is_none_or(valid_slug)
                    && !receipt.model.trim().is_empty()
                    && receipt.model.len() <= 512
                    && !receipt.effort.trim().is_empty()
                    && receipt.effort.len() <= 64
                    && receipt.source.len() <= 64
                    && receipt.note.len() <= 512,
                "invalid staffing receipt"
            );
        }
        for receipt in &record.reviews {
            ensure!(
                receipt.sequence > 0
                    && valid_slug(&receipt.branch)
                    && !receipt.summary.trim().is_empty()
                    && receipt.summary.len() <= MESSAGE_MAX_BYTES
                    && valid_head(&receipt.target_head)
                    && valid_head(&receipt.branch_head),
                "invalid review receipt"
            );
        }
        let mut sequences = record
            .messages
            .iter()
            .map(|item| item.sequence)
            .chain(record.staffing.iter().map(|item| item.sequence))
            .chain(record.reviews.iter().map(|item| item.sequence))
            .collect::<Vec<_>>();
        sequences.sort_unstable();
        ensure!(
            sequences.iter().all(|sequence| *sequence > 0)
                && sequences.windows(2).all(|pair| pair[0] < pair[1]),
            "team mailbox receipt sequence is invalid"
        );
        Ok(record)
    }

    fn next_sequence(record: &MailboxRecord) -> Result<u64> {
        record
            .messages
            .iter()
            .map(|item| item.sequence)
            .chain(record.staffing.iter().map(|item| item.sequence))
            .chain(record.reviews.iter().map(|item| item.sequence))
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("team mailbox sequence is exhausted")
    }

    /// Appends one message durably. The same lock protects all worker
    /// processes sharing this project/run mailbox.
    pub fn send(&self, from: &str, to: &str, text: &str) -> Result<Message> {
        ensure!(valid_slug(from), "invalid sender role");
        ensure!(valid_slug(to), "invalid recipient role");
        ensure!(!text.trim().is_empty(), "message is empty");
        ensure!(
            text.len() <= MESSAGE_MAX_BYTES,
            "message exceeds 8000 bytes"
        );
        let _lock = self.lock()?;
        let mut record = self.read_record()?;
        let stored_bytes: usize = record
            .messages
            .iter()
            .map(|message| message.text.len())
            .sum();
        ensure!(
            record.messages.len() < MAILBOX_MAX_MESSAGES
                && stored_bytes.saturating_add(text.len()) <= MAILBOX_MAX_BYTES,
            "team mailbox is full"
        );
        let sequence = Self::next_sequence(&record)?;
        let message = Message {
            sequence,
            from: from.to_string(),
            to: to.to_string(),
            text: text.to_string(),
            created_ms: crate::run_store::now_ms(),
        };
        record.messages.push(message.clone());
        state::write(&self.path, &record, false)?;
        Ok(message)
    }

    /// Records the exact bounded assignment after a worker process starts.
    pub fn record_staffing(&self, draft: StaffingReceiptDraft<'_>) -> Result<StaffingReceipt> {
        let StaffingReceiptDraft {
            report,
            role,
            branch,
            tier,
            model,
            effort,
            goal,
            source,
            note,
        } = draft;
        ensure!(valid_slug(report), "invalid staffing report id");
        ensure!(valid_slug(role), "invalid staffing role");
        if let Some(branch) = branch {
            ensure!(valid_slug(branch), "invalid staffing branch selector");
        }
        ensure!(
            !model.trim().is_empty() && model.len() <= 512,
            "invalid staffing model"
        );
        ensure!(
            !effort.trim().is_empty() && effort.len() <= 64,
            "invalid staffing effort"
        );
        ensure!(
            source.len() <= 64 && note.len() <= 512,
            "staffing receipt is too long"
        );
        let _lock = self.lock()?;
        let mut record = self.read_record()?;
        ensure!(
            record.staffing.len() < MAILBOX_MAX_RECEIPTS,
            "staffing receipt limit reached"
        );
        let receipt = StaffingReceipt {
            sequence: Self::next_sequence(&record)?,
            report: report.to_string(),
            role: role.to_string(),
            branch: branch.map(str::to_string),
            tier,
            model: model.to_string(),
            effort: effort.to_string(),
            goal,
            source: source.to_string(),
            note: note.to_string(),
            created_ms: crate::run_store::now_ms(),
        };
        record.staffing.push(receipt.clone());
        state::write(&self.path, &record, false)?;
        Ok(receipt)
    }

    /// Records a user-reviewed branch verdict without changing the worktree or target.
    pub fn record_review(
        &self,
        branch: &str,
        verdict: ReviewVerdict,
        summary: &str,
        target_head: &str,
        branch_head: &str,
    ) -> Result<ReviewReceipt> {
        ensure!(valid_slug(branch), "invalid review branch selector");
        ensure!(!summary.trim().is_empty(), "review summary is empty");
        ensure!(
            summary.len() <= MESSAGE_MAX_BYTES,
            "review summary exceeds 8000 bytes"
        );
        ensure!(
            valid_head(target_head) && valid_head(branch_head),
            "invalid review HEAD"
        );
        let _lock = self.lock()?;
        let mut record = self.read_record()?;
        ensure!(
            record.reviews.len() < MAILBOX_MAX_RECEIPTS,
            "review receipt limit reached"
        );
        let receipt = ReviewReceipt {
            sequence: Self::next_sequence(&record)?,
            branch: branch.to_string(),
            verdict,
            summary: summary.to_string(),
            target_head: target_head.to_string(),
            branch_head: branch_head.to_string(),
            created_ms: crate::run_store::now_ms(),
        };
        record.reviews.push(receipt.clone());
        state::write(&self.path, &record, false)?;
        Ok(receipt)
    }

    /// Reads assignment and review receipts for this run.
    pub fn receipts(&self) -> Result<TeamReceipts> {
        let _lock = self.lock()?;
        let record = self.read_record()?;
        Ok(TeamReceipts {
            staffing: record.staffing,
            reviews: record.reviews,
        })
    }

    /// Returns the next page addressed to `role`. Messages remain durable;
    /// `after` lets a caller avoid showing a page it already saw.
    pub fn inbox(&self, role: &str, after: u64) -> Result<Inbox> {
        ensure!(valid_slug(role), "invalid recipient role");
        let _lock = self.lock()?;
        let record = self.read_record()?;
        let mut cursor = after;
        let mut messages = Vec::new();
        for message in record
            .messages
            .iter()
            .filter(|message| message.sequence > after)
        {
            cursor = message.sequence;
            if message.to == role {
                messages.push(message.clone());
                if messages.len() == INBOX_PAGE_SIZE {
                    break;
                }
            }
        }
        if messages.len() < INBOX_PAGE_SIZE {
            cursor = record
                .messages
                .last()
                .map_or(cursor, |message| message.sequence.max(cursor));
        }
        Ok(Inbox { cursor, messages })
    }
}

fn valid_head(head: &str) -> bool {
    (7..=64).contains(&head.len()) && head.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

fn valid_project_id(project_id: &str) -> bool {
    project_id.len() == 64 && project_id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_slug(slug: &str) -> Result<()> {
    ensure!(valid_slug(slug), "invalid slug: {slug:?}");
    Ok(())
}

fn team_path(data: &Path, project_id: &str) -> Result<std::path::PathBuf> {
    ensure!(
        valid_project_id(project_id),
        "project id must be 64 hex characters"
    );
    let dir = data.join("teams");
    state::private_dir(&dir)?;
    Ok(dir.join(format!("{project_id}.json")))
}

fn template_path(data: &Path, slug: &str) -> Result<std::path::PathBuf> {
    validate_slug(slug)?;
    let dir = data.join("templates");
    state::private_dir(&dir)?;
    Ok(dir.join(format!("{slug}.json")))
}

/// Loads the team for a project, or returns the default single-root team.
pub fn load(data: &Path, project_id: &str) -> Result<Team> {
    let path = team_path(data, project_id)?;
    let team: Team = if path.exists() {
        state::read(&path)?
    } else {
        Team {
            roles: vec![Role::root("assistant", "Assistant")],
        }
    };
    team.validate()?;
    Ok(team)
}

/// Validates and persists the team for a project.
pub fn save(data: &Path, project_id: &str, team: &Team) -> Result<()> {
    team.validate()?;
    let path = team_path(data, project_id)?;
    state::write(&path, team, false)?;
    Ok(())
}

/// Lists the slugs of saved team templates, sorted.
pub fn list_templates(data: &Path) -> Result<Vec<String>> {
    let dir = data.join("templates");
    let mut slugs = Vec::new();
    if dir.exists() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                slugs.push(stem.to_string());
            }
        }
    }
    slugs.sort();
    Ok(slugs)
}

/// Loads a team template previously saved under `slug`.
pub fn load_template(data: &Path, slug: &str) -> Result<Team> {
    let path = template_path(data, slug)?;
    let team: Team = state::read(&path)?;
    team.validate()?;
    Ok(team)
}

/// Validates and saves a team as a named template.
pub fn save_template(data: &Path, slug: &str, team: &Team) -> Result<()> {
    validate_slug(slug)?;
    team.validate()?;
    let path = template_path(data, slug)?;
    state::write(&path, team, false)?;
    Ok(())
}

/// Removes a saved template by slug.
pub fn remove_template(data: &Path, slug: &str) -> Result<()> {
    let path = template_path(data, slug)?;
    ensure!(path.exists(), "template {slug:?} not found");
    std::fs::remove_file(&path)?;
    Ok(())
}

impl Team {
    fn get(&self, slug: &str) -> Option<&Role> {
        self.roles.iter().find(|role| role.slug == slug)
    }

    /// Returns the role with the given slug.
    pub fn find(&self, role: &str) -> Result<&Role> {
        self.get(role)
            .ok_or_else(|| anyhow::anyhow!("role {role:?} not found"))
    }

    /// Checks whether one role may message another. Ancestor and descendant
    /// messages are always allowed; messages between unrelated roles require
    /// the run's explicit peer-message opt-in.
    pub fn authorize_message(&self, from: &str, to: &str, allow_peers: bool) -> Result<()> {
        ensure!(from != to, "a role cannot message itself");
        let sender = self.find(from)?;
        let recipient = self.find(to)?;
        let related = is_ancestor(self, &sender.slug, &recipient.slug)
            || is_ancestor(self, &recipient.slug, &sender.slug);
        ensure!(
            related || allow_peers,
            "messages between unrelated roles require --allow-peer-messages"
        );
        Ok(())
    }

    /// Inserts or replaces one role, preserving every other role.
    pub fn set(&mut self, role: Role) -> Result<()> {
        validate_slug(&role.slug)?;
        ensure!(!role.name.trim().is_empty(), "role name is empty");
        let mut roles: Vec<Role> = self
            .roles
            .iter()
            .filter(|r| r.slug != role.slug)
            .cloned()
            .collect();
        roles.push(role);
        let candidate = Team { roles };
        candidate.validate()?;
        self.roles = candidate.roles;
        Ok(())
    }

    /// Removes a role. Direct children are reparented to `reparent` when
    /// given; removal fails if children exist and no target is supplied.
    pub fn remove(&mut self, slug: &str, reparent: Option<&str>) -> Result<()> {
        ensure!(self.get(slug).is_some(), "role {slug:?} not found");
        let children: Vec<String> = self
            .roles
            .iter()
            .filter(|r| r.reports_to.as_deref() == Some(slug))
            .map(|r| r.slug.clone())
            .collect();
        match reparent {
            None => {
                ensure!(
                    children.is_empty(),
                    "role {slug:?} has children {children:?}; specify a reparent target"
                );
            }
            Some(target) => {
                ensure!(target != slug, "cannot reparent onto the removed role");
                ensure!(
                    self.get(target).is_some(),
                    "reparent target {target:?} not found"
                );
            }
        }
        self.roles.retain(|r| r.slug != slug);
        if let Some(target) = reparent {
            for child in &mut self.roles {
                if child.reports_to.as_deref() == Some(slug) {
                    child.reports_to = Some(target.to_string());
                }
            }
        }
        self.validate()?;
        Ok(())
    }

    /// Checks slug uniqueness, a single root, existing parents, and acyclicity.
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut roots = 0;
        for role in &self.roles {
            ensure!(
                seen.insert(role.slug.as_str()),
                "duplicate slug {:?}",
                role.slug
            );
            ensure!(valid_slug(&role.slug), "invalid slug {:?}", role.slug);
            ensure!(
                !crate::workers::helpers::is_reserved(&role.slug),
                "role slug {:?} uses the reserved {} prefix for built-in helpers",
                role.slug,
                crate::workers::helpers::PREFIX
            );
            ensure!(
                !role.name.trim().is_empty(),
                "role {:?} has an empty name",
                role.slug
            );
            if let Some(staffing) = &role.staffing {
                if let Some(max_effort) = &staffing.max_effort {
                    ensure!(
                        ReasoningEffort::parse(max_effort).is_some(),
                        "role {:?} has an unsupported maximum effort",
                        role.slug
                    );
                }
                if let (Some(minimum), Some(maximum)) = (staffing.min_tier, role.tier) {
                    ensure!(
                        minimum.rank() <= maximum.rank(),
                        "role {:?} minimum tier exceeds its configured tier",
                        role.slug
                    );
                }
            }
            if role.reports_to.is_none() {
                roots += 1;
            }
        }
        ensure!(roots == 1, "team must have exactly one root, found {roots}");
        for role in &self.roles {
            if let Some(parent) = &role.reports_to {
                ensure!(
                    self.get(parent).is_some(),
                    "role {:?} reports to unknown role {parent:?}",
                    role.slug
                );
            }
            let mut walker = role;
            let mut visited = HashSet::new();
            while let Some(parent) = &walker.reports_to {
                ensure!(
                    visited.insert(parent.as_str()),
                    "cycle detected at role {:?}",
                    role.slug
                );
                walker = self
                    .get(parent)
                    .with_context(|| format!("unknown parent {parent:?}"))?;
            }
        }
        Ok(())
    }
}

fn is_ancestor(team: &Team, ancestor: &str, descendant: &str) -> bool {
    let mut current = team.get(descendant);
    while let Some(role) = current {
        let Some(parent) = role.reports_to.as_deref() else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        current = team.get(parent);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart() -> Team {
        Team {
            roles: vec![
                Role::root("chief", "Chief"),
                child("eng", "Eng", "chief"),
                child("qa", "QA", "eng"),
            ],
        }
    }

    fn child(slug: &str, name: &str, parent: &str) -> Role {
        let mut role = Role::new(slug, name);
        role.reports_to = Some(parent.to_string());
        role
    }

    #[test]
    fn validate_accepts_single_root() {
        chart().validate().unwrap();
    }

    #[test]
    fn validate_rejects_missing_parent_and_bad_roots() {
        let mut team = chart();
        team.roles[1].reports_to = Some("ghost".into());
        assert!(team.validate().is_err());
        team.roles[1].reports_to = None;
        assert!(team.validate().is_err()); // two roots now
    }

    #[test]
    fn validate_rejects_cycles_and_duplicates() {
        let mut team = chart();
        team.roles[0].reports_to = Some("qa".into()); // chief -> qa -> eng -> chief
        assert!(team.validate().is_err());
        team = chart();
        team.roles.push(team.roles[0].clone());
        assert!(team.validate().is_err());
    }

    #[test]
    fn automatic_staffing_is_deterministic_and_clamped_by_role_limits() {
        let mut role = Role::new("eng", "Engineer");
        role.reports_to = Some("chief".into());
        role.tier = Some(ModelTier::Everyday);
        role.staffing = Some(RoleStaffing {
            mode: StaffingMode::Auto,
            min_tier: Some(ModelTier::Fast),
            max_effort: Some("medium".into()),
        });
        let available = [ModelTier::Fast, ModelTier::Everyday, ModelTier::Deep];
        let choice = choose_staffing(
            &role,
            StaffingRequest {
                project_mode: StaffingMode::Auto,
                goal: StaffingGoal::Speed,
                task: "security review across modules",
                requested_tier: Some(ModelTier::Deep),
                requested_effort: Some("high"),
                available_tiers: &available,
                fallback_effort: "low",
            },
        );
        assert_eq!(choice.tier, Some(ModelTier::Everyday));
        assert_eq!(choice.effort, "medium");
        assert_eq!(choice.source, "clamped");

        role.tier = Some(ModelTier::Deep);
        let speed = choose_staffing(
            &role,
            StaffingRequest {
                project_mode: StaffingMode::Auto,
                goal: StaffingGoal::Speed,
                task: "routine change",
                requested_tier: None,
                requested_effort: None,
                available_tiers: &available,
                fallback_effort: "low",
            },
        );
        let cost = choose_staffing(
            &role,
            StaffingRequest {
                project_mode: StaffingMode::Auto,
                goal: StaffingGoal::Cost,
                task: "security review",
                requested_tier: None,
                requested_effort: None,
                available_tiers: &available,
                fallback_effort: "medium",
            },
        );
        assert_eq!(speed.tier, Some(ModelTier::Deep));
        assert_eq!(cost.tier, Some(ModelTier::Fast));
    }

    #[test]
    fn exact_role_model_stays_fixed_until_automatic_staffing_is_opted_in() {
        let mut role = Role::new("eng", "Engineer");
        role.model = Some("provider/custom-model".into());
        role.effort = Some("custom-effort".into());
        let fixed = choose_staffing(
            &role,
            StaffingRequest {
                project_mode: StaffingMode::Auto,
                goal: StaffingGoal::Speed,
                task: "security review",
                requested_tier: Some(ModelTier::Deep),
                requested_effort: Some("high"),
                available_tiers: &[ModelTier::Fast, ModelTier::Deep],
                fallback_effort: "low",
            },
        );
        assert_eq!(fixed.tier, None);
        assert_eq!(fixed.effort, "custom-effort");
        assert_eq!(fixed.source, "role");
    }

    #[test]
    fn set_preserves_other_roles() {
        let mut team = chart();
        team.set(Role {
            name: "Eng Lead".into(),
            ..child("eng", "Eng", "chief")
        })
        .unwrap();
        assert_eq!(team.find("eng").unwrap().name, "Eng Lead");
        assert_eq!(team.find("qa").unwrap().reports_to.as_deref(), Some("eng"));
    }

    #[test]
    fn remove_reparents_children() {
        let mut team = chart();
        team.remove("eng", Some("chief")).unwrap();
        assert_eq!(
            team.find("qa").unwrap().reports_to.as_deref(),
            Some("chief")
        );
        team.validate().unwrap();
        let mut team = chart();
        assert!(team.remove("eng", None).is_err());
    }

    #[test]
    fn authorizes_ancestors_and_requires_opt_in_for_unrelated_roles() {
        let mut team = chart();
        team.set(child("ops", "Ops", "chief")).unwrap();
        team.authorize_message("chief", "qa", false).unwrap();
        team.authorize_message("qa", "chief", false).unwrap();
        assert!(team.authorize_message("eng", "ops", false).is_err());
        team.authorize_message("eng", "ops", true).unwrap();
        assert!(team.authorize_message("chief", "chief", true).is_err());
    }

    #[test]
    fn mailbox_is_durable_ordered_and_scoped_by_project_and_run() {
        let dir = tempfile::tempdir().unwrap();
        let project = "a".repeat(64);
        let other_project = "b".repeat(64);
        let mailbox = Mailbox::open(dir.path(), &project, "r-1234").unwrap();
        assert!(mailbox.inbox("eng", 0).unwrap().messages.is_empty());
        let first = mailbox.send("chief", "eng", "Plan the change").unwrap();
        let second = mailbox
            .send("eng", "chief", "I found the entry point")
            .unwrap();
        assert_eq!(first.sequence, 1);
        assert_eq!(second.sequence, 2);
        let inbox = mailbox.inbox("eng", 0).unwrap();
        assert_eq!(inbox.cursor, 2);
        assert_eq!(inbox.messages, vec![first]);
        assert!(
            mailbox
                .inbox("eng", inbox.cursor)
                .unwrap()
                .messages
                .is_empty()
        );

        let other_run = Mailbox::open(dir.path(), &project, "r-5678").unwrap();
        let other_project = Mailbox::open(dir.path(), &other_project, "r-1234").unwrap();
        assert!(other_run.inbox("eng", 0).unwrap().messages.is_empty());
        assert!(other_project.inbox("eng", 0).unwrap().messages.is_empty());

        drop(mailbox);
        let reopened = Mailbox::open(dir.path(), &project, "r-1234").unwrap();
        let inbox = reopened.inbox("chief", 0).unwrap();
        assert_eq!(inbox.messages, vec![second]);
    }

    #[test]
    fn mailbox_stores_ordered_staffing_and_review_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let project = "c".repeat(64);
        let mailbox = Mailbox::open(dir.path(), &project, "r-receipts").unwrap();
        let message = mailbox.send("chief", "eng", "Review the change").unwrap();
        let staffing = mailbox
            .record_staffing(StaffingReceiptDraft {
                report: "team-0123456789abcdef-0123456789abcdef-1",
                role: "eng",
                branch: Some("team-0123456789abcdef-0123456789abcdef-1"),
                tier: Some(ModelTier::Everyday),
                model: "model-everyday",
                effort: "medium",
                goal: StaffingGoal::Balanced,
                source: "orchestrator",
                note: "requested by the orchestrator",
            })
            .unwrap();
        let review = mailbox
            .record_review(
                "review-1",
                ReviewVerdict::Approved,
                "Tracked patch reviewed; no untracked files.",
                &"a".repeat(40),
                &"b".repeat(40),
            )
            .unwrap();
        assert_eq!(message.sequence, 1);
        assert_eq!(staffing.sequence, 2);
        assert_eq!(review.sequence, 3);
        let receipts = Mailbox::open(dir.path(), &project, "r-receipts")
            .unwrap()
            .receipts()
            .unwrap();
        assert_eq!(receipts.staffing, vec![staffing]);
        assert_eq!(receipts.reviews, vec![review]);
    }

    #[test]
    fn mailbox_rejects_unsafe_ids_and_unbounded_messages() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Mailbox::open(dir.path(), &"a".repeat(64), "../escape").is_err());
        let mailbox = Mailbox::open(dir.path(), &"a".repeat(64), "r-1234").unwrap();
        assert!(mailbox.send("chief", "eng", " ").is_err());
        assert!(
            mailbox
                .send("chief", "eng", &"x".repeat(MESSAGE_MAX_BYTES + 1))
                .is_err()
        );
    }

    #[test]
    fn concurrent_mailbox_senders_keep_every_message_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        let project = "a".repeat(64);
        let senders = (0..16)
            .map(|index| {
                let data = data.clone();
                let project = project.clone();
                std::thread::spawn(move || {
                    Mailbox::open(&data, &project, "r-concurrent")
                        .unwrap()
                        .send("chief", "eng", &format!("message {index}"))
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        for sender in senders {
            sender.join().unwrap();
        }
        let inbox = Mailbox::open(&data, &project, "r-concurrent")
            .unwrap()
            .inbox("eng", 0)
            .unwrap();
        assert_eq!(inbox.messages.len(), 16);
        assert_eq!(
            inbox
                .messages
                .iter()
                .map(|message| message.sequence)
                .collect::<Vec<_>>(),
            (1..=16).collect::<Vec<_>>()
        );
    }

    #[test]
    fn built_in_helper_slugs_are_reserved() {
        let mut team = Team::default();
        team.set(Role::root("lead", "Lead")).unwrap();
        let mut helper = Role::new("builtin-explore", "Explorer");
        helper.reports_to = Some("lead".into());
        let error = team.set(helper).unwrap_err().to_string();
        assert!(error.contains("reserved"), "{error}");
    }

    #[test]
    fn test_team_agent_team_round_trips_and_authorizes_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut team = Team::default();
        team.set(Role::root("lead", "Lead")).unwrap();
        let mut engineer = Role::new("engineer", "Engineer");
        engineer.reports_to = Some("lead".into());
        engineer.instructions = "Implement the change and report progress.".into();
        team.set(engineer).unwrap();
        let mut reviewer = Role::new("reviewer", "Reviewer");
        reviewer.reports_to = Some("lead".into());
        reviewer.read_only = true;
        team.set(reviewer).unwrap();
        team.validate().unwrap();

        save_template(dir.path(), "test-team", &team).unwrap();
        assert_eq!(load_template(dir.path(), "test-team").unwrap(), team);
        let project = "e".repeat(64);
        save(dir.path(), &project, &team).unwrap();
        assert_eq!(load(dir.path(), &project).unwrap(), team);

        team.authorize_message("engineer", "lead", false).unwrap();
        team.authorize_message("lead", "reviewer", false).unwrap();
        assert!(
            team.authorize_message("engineer", "reviewer", false)
                .is_err()
        );
        team.authorize_message("engineer", "reviewer", true)
            .unwrap();
    }

    #[test]
    fn save_load_roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let id = "f".repeat(64);
        let team = chart();
        save(dir.path(), &id, &team).unwrap();
        assert_eq!(load(dir.path(), &id).unwrap(), team);
        let other = "b".repeat(64);
        let default = load(dir.path(), &other).unwrap();
        assert_eq!(default.roles, vec![Role::root("assistant", "Assistant")]);
    }
}
