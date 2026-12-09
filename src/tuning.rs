use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agent::{Agent, Event, Options};
use crate::app::App;
use crate::cli::{Format, output};
use crate::model::Model;
use crate::projects::Project;
use crate::run_store::{RunRecord, RunStatus};
use crate::state;
use crate::team::{self, Team};
use crate::trace::Trace;

#[derive(Args)]
pub struct Tuning {
    #[command(subcommand)]
    action: Option<Action>,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=50))]
    sessions: u64,
    #[arg(long, global = true, default_value_t = 15, value_parser = clap::value_parser!(u64).range(0..=100))]
    min_waste: u64,
    #[arg(long, global = true, value_enum, default_value = "deterministic")]
    strategy: Strategy,
    #[arg(long)]
    apply: bool,
    #[arg(short, long, requires = "apply")]
    yes: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    #[default]
    Deterministic,
    Hybrid,
}

#[derive(Subcommand)]
enum Action {
    #[command(alias = "status")]
    History,
    /// Repeat the same task against fresh copies of one source snapshot.
    Loop {
        #[arg(
            long,
            conflicts_with = "prompt_file",
            required_unless_present = "prompt_file"
        )]
        prompt: Option<String>,
        #[arg(long, conflicts_with = "prompt", required_unless_present = "prompt")]
        prompt_file: Option<PathBuf>,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=10))]
        iterations: u64,
        /// Permit file edits inside each disposable trial copy.
        #[arg(long)]
        allow_edits: bool,
        /// JSON argv for the project's bounded run_check tool.
        #[arg(long)]
        check: Option<String>,
    },
    Rollback {
        trial: Option<u64>,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Sample {
    prompt: String,
    #[serde(rename = "session", alias = "run")]
    session: String,
    calls: u64,
    edit_errors: u64,
    edits: u64,
    completed: bool,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    tool_errors: u64,
    #[serde(default)]
    elapsed_ms: u64,
}

impl Sample {
    fn read(app: &App, run: &RunRecord) -> Result<Self> {
        let events = crate::trace::read(&app.runs.trace_path(&run.id)?)?;
        let elapsed_ms = events
            .last()
            .and_then(|event| event["elapsed_ms"].as_f64())
            .map(|value| value.round() as u64)
            .unwrap_or_else(|| run.updated_ms.saturating_sub(run.created_ms));
        Ok(Self::from_events(
            &run.prompt,
            run.id.clone(),
            run.status,
            &events,
            elapsed_ms,
        ))
    }

    fn from_events(
        prompt: &str,
        run_id: String,
        status: RunStatus,
        events: &[Value],
        elapsed_ms: u64,
    ) -> Self {
        let mut sample = Self {
            prompt: format!("{:x}", Sha256::digest(prompt.as_bytes())),
            session: run_id,
            calls: 0,
            edit_errors: 0,
            edits: 0,
            completed: status == RunStatus::Completed,
            prompt_tokens: 0,
            completion_tokens: 0,
            tool_errors: 0,
            elapsed_ms,
        };
        for event in events {
            let data = &event["data"];
            match event["event"].as_str() {
                Some("request_end") => {
                    sample.calls += 1;
                    sample.prompt_tokens += data["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
                    sample.completion_tokens +=
                        data["usage"]["completion_tokens"].as_u64().unwrap_or(0);
                }
                Some("tool_result") => {
                    let is_edit = matches!(data["name"].as_str(), Some("edit_file" | "write_file"));
                    let failed =
                        data["result"].get("error").is_some() || data["result"]["ok"] == false;
                    if is_edit {
                        sample.edits += 1;
                        sample.edit_errors += u64::from(failed);
                    }
                    sample.tool_errors += u64::from(failed);
                }
                _ => {}
            }
        }
        sample
    }
}

#[derive(Serialize)]
struct Plan {
    samples: Vec<Sample>,
    waste: u64,
    strategy: Strategy,
    suggestion: Option<String>,
    model_call: Option<ModelUsage>,
}

#[derive(Clone, Serialize)]
struct ModelUsage {
    model: String,
    input_tokens: u64,
    output_tokens: u64,
}

#[derive(Serialize)]
struct BenchmarkRun {
    iteration: u64,
    status: RunStatus,
    sample: Sample,
}

struct BenchmarkOptions {
    prompt: String,
    iterations: u64,
    allow_edits: bool,
    check: Vec<String>,
    strategy: Strategy,
    min_waste: u64,
}

#[derive(Serialize)]
struct BenchmarkSummary {
    requested: u64,
    completed: u64,
    failed_or_stopped: u64,
    calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    edits: u64,
    edit_errors: u64,
    edit_error_rate: f64,
    mean_elapsed_ms: f64,
}

#[derive(Serialize)]
struct BenchmarkReport {
    project: String,
    source_fingerprint: String,
    strategy: Strategy,
    source_files: u64,
    source_bytes: u64,
    excluded_paths: Vec<String>,
    excluded_path_count: u64,
    iterations: Vec<BenchmarkRun>,
    trial_tunings: Vec<LoopTuning>,
    summary: BenchmarkSummary,
    stopped_reason: Option<&'static str>,
    allow_edits: bool,
    check_configured: bool,
    mcp_enabled: bool,
    subagents_enabled: bool,
}

#[derive(Serialize)]
struct LoopTuning {
    after_iteration: u64,
    strategy: Strategy,
    instruction: String,
}

#[derive(Serialize, Deserialize)]
struct Generation {
    id: u64,
    created_ms: u64,
    original: Team,
    trial: Team,
    baseline: Vec<Sample>,
    #[serde(default)]
    strategy: Strategy,
    rolled_back: bool,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    observed_run_ids: Vec<String>,
    #[serde(default)]
    outcome: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct HybridAttemptLedger {
    #[serde(default)]
    results: BTreeMap<String, Value>,
}

enum HybridAttempt {
    Claimed,
    Existing(Value),
    Full,
}

const EDIT_GUIDANCE: &str = "When an exact edit fails, inspect the current text before trying again. Batch independent short replacements from the same file in one edit_file call.";
const HYBRID_ATTEMPT_LIMIT: usize = 4_096;
const AUTO_HYBRID_TIMEOUT: Duration = Duration::from_secs(15);

fn history_path(app: &App, project: &Project) -> Result<PathBuf> {
    let directory = app.data_dir.join("tuning");
    state::private_dir(&directory)?;
    Ok(directory.join(format!("{}.json", project.id)))
}

fn open_history_lock(app: &App, project: &Project) -> Result<File> {
    let directory = app.data_dir.join("tuning");
    state::private_dir(&directory)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join(format!("{}.lock", project.id)))?;
    lock.lock()?;
    Ok(lock)
}

fn read_history(path: &Path) -> Result<Vec<Generation>> {
    if path.is_file() {
        state::read(path)
    } else {
        Ok(Vec::new())
    }
}

fn same_history(left: &[Generation], right: &[Generation]) -> Result<bool> {
    Ok(serde_json::to_vec(left)? == serde_json::to_vec(right)?)
}

pub async fn run(app: &App, project: &Project, args: Tuning, format: Format) -> Result<()> {
    let path = history_path(app, project)?;
    let mut history = read_history(&path)?;
    match args.action {
        Some(Action::History) => return output(format, &history),
        Some(Action::Loop {
            prompt,
            prompt_file,
            iterations,
            allow_edits,
            check,
        }) => {
            ensure!(
                !args.apply && !args.yes,
                "team tune loop does not accept --apply or --yes"
            );
            ensure!(
                args.sessions == 10,
                "team tune loop uses --iterations; --sessions does not apply"
            );
            let prompt = read_loop_prompt(prompt.as_deref(), prompt_file.as_deref())?;
            let check = crate::app::parse_check(check.as_deref())?;
            let options = BenchmarkOptions {
                prompt,
                iterations,
                allow_edits,
                check,
                strategy: args.strategy,
                min_waste: args.min_waste,
            };
            return benchmark_loop(app, project, options, format).await;
        }
        Some(Action::Rollback { trial, yes }) => {
            ensure!(yes, "use --yes to roll back the tuning trial");
            let _history_lock = open_history_lock(app, project)?;
            history = read_history(&path)?;
            let generation = history
                .iter_mut()
                .rev()
                .find(|item| !item.rolled_back && trial.is_none_or(|id| id == item.id))
                .context("no active tuning trial")?;
            rollback(app, project, generation)?;
            state::write(&path, &history, false)?;
            return output(format, &history);
        }
        None => {}
    }
    let sessions = app.runs.list()?;
    let selected = sessions
        .iter()
        .filter(|run| {
            run.project == project.path
                && matches!(run.status, RunStatus::Completed | RunStatus::Failed)
        })
        .take(args.sessions as usize)
        .collect::<Vec<_>>();
    if args.apply
        && args.yes
        && history
            .iter()
            .any(|item| !item.rolled_back && !item.settled)
    {
        let _history_lock = open_history_lock(app, project)?;
        history = read_history(&path)?;
        let Some(active) = history
            .iter_mut()
            .rev()
            .find(|item| !item.rolled_back && !item.settled)
        else {
            return output(format, &history);
        };
        let mut regression = false;
        for run in selected
            .iter()
            .filter(|run| run.created_ms >= active.created_ms)
        {
            let trial = Sample::read(app, run)?;
            let paired = active
                .baseline
                .iter()
                .filter(|sample| sample.prompt == trial.prompt && sample.completed);
            for baseline in paired {
                regression |= !trial.completed
                    || (trial.calls > baseline.calls && trial.edit_errors > baseline.edit_errors);
            }
        }
        if regression {
            rollback(app, project, active)?;
            state::write(&path, &history, false)?;
        }
        return output(format, &history);
    }
    let samples = selected
        .into_iter()
        .map(|run| Sample::read(app, run))
        .collect::<Result<Vec<_>>>()?;
    let (waste, mut suggestion) = deterministic_suggestion(&samples, args.min_waste);
    if args.apply && suggestion.is_some() {
        ensure!(args.yes, "use --yes to apply the tuning trial");
    }
    let model_call = if args.strategy == Strategy::Hybrid && suggestion.is_some() {
        let (draft, usage) = hybrid_guidance(app, project, &samples).await?;
        suggestion = draft;
        Some(usage)
    } else {
        None
    };
    let plan = Plan {
        samples,
        waste,
        strategy: args.strategy,
        suggestion,
        model_call,
    };
    if let Some(instructions) = plan.suggestion.clone().filter(|_| args.apply) {
        ensure!(args.yes, "use --yes to apply the tuning trial");
        let _history_lock = open_history_lock(app, project)?;
        let latest_history = read_history(&path)?;
        ensure!(
            same_history(&history, &latest_history)?,
            "team tuning history changed during evaluation; review it and retry"
        );
        history = latest_history;
        let original = team::load(&app.data_dir, &project.id)?;
        let mut trial = original.clone();
        let lead = trial
            .roles
            .iter_mut()
            .find(|role| role.reports_to.is_none())
            .context("no team lead")?;
        if !lead.instructions.contains(instructions.as_str()) {
            if !lead.instructions.is_empty() {
                lead.instructions.push_str("\n\n");
            }
            lead.instructions.push_str(&instructions);
            let generation = Generation {
                id: history.last().map_or(1, |item| item.id + 1),
                created_ms: crate::run_store::now_ms(),
                original,
                trial,
                baseline: plan.samples.clone(),
                strategy: plan.strategy,
                rolled_back: false,
                settled: false,
                observed_run_ids: Vec::new(),
                outcome: None,
            };
            apply(app, project, &path, history, generation)?;
        }
    }
    output(format, &plan)
}

/// Apply tuning after an explicitly authorized, finished session.
/// A new trial only changes the lead's instructions; a later matching session either
/// keeps that trial or rolls it back if it regresses. The exact chart snapshot
/// is checked before rollback so unrelated edits are never overwritten.
pub async fn after_exec(
    app: &App,
    project: &Project,
    session: &RunRecord,
    strategy: Strategy,
) -> Result<Value> {
    ensure!(
        session.project == project.path,
        "session belongs to a different project"
    );
    ensure!(
        session.status != RunStatus::Running,
        "tuning requires a finished session"
    );
    ensure!(
        matches!(session.status, RunStatus::Completed | RunStatus::Failed),
        "tuning only uses completed or failed sessions"
    );

    let path = history_path(app, project)?;
    let mut history_guard = Some(open_history_lock(app, project)?);
    let mut history = read_history(&path)?;
    let history_snapshot = serde_json::to_vec(&history)?;

    if let Some(active_index) = history
        .iter()
        .rposition(|generation| !generation.rolled_back && !generation.settled)
    {
        let result = {
            let active = &mut history[active_index];
            if active.observed_run_ids.iter().any(|id| id == &session.id) {
                return Ok(
                    json!({"session_id": session.id, "trial_id": active.id, "changed": false, "reason": "session already observed"}),
                );
            }
            if session.created_ms < active.created_ms {
                return Ok(
                    json!({"session_id": session.id, "trial_id": active.id, "changed": false, "reason": "session predates the active trial"}),
                );
            }
            let sample = Sample::read(app, session)?;
            let baseline = active
                .baseline
                .iter()
                .find(|baseline| baseline.prompt == sample.prompt && baseline.completed)
                .cloned();
            if let Some(baseline) = baseline {
                let regressed = !sample.completed
                    || (sample.calls > baseline.calls && sample.edit_errors > baseline.edit_errors);
                active.observed_run_ids.push(session.id.clone());
                if regressed && team::load(&app.data_dir, &project.id)? == active.trial {
                    rollback(app, project, active)?;
                    active.outcome = Some("rolled back after a paired session regressed".into());
                } else {
                    active.settled = true;
                    active.outcome = Some(if regressed {
                        "kept because the team chart changed after the trial".into()
                    } else {
                        "kept after a paired session showed no regression".into()
                    });
                }
                json!({
                    "session_id": session.id,
                    "trial_id": active.id,
                    "changed": regressed && active.rolled_back,
                    "rolled_back": active.rolled_back,
                    "settled": active.settled,
                    "outcome": active.outcome,
                })
            } else {
                active.observed_run_ids.push(session.id.clone());
                json!({
                    "session_id": session.id,
                    "trial_id": active.id,
                        "changed": false,
                        "reason": "no completed baseline session has the same prompt",
                })
            }
        };
        state::write(&path, &history, false)?;
        return Ok(result);
    }

    let mut selected = app
        .runs
        .list()?
        .into_iter()
        .filter(|candidate| {
            candidate.project == project.path
                && matches!(candidate.status, RunStatus::Completed | RunStatus::Failed)
        })
        .take(10)
        .collect::<Vec<_>>();
    if !selected.iter().any(|candidate| candidate.id == session.id) {
        selected.push(session.clone());
        selected.sort_by_key(|run| std::cmp::Reverse(run.created_ms));
        selected.truncate(10);
    }
    let samples = selected
        .iter()
        .map(|candidate| Sample::read(app, candidate))
        .collect::<Result<Vec<_>>>()?;
    let (waste, deterministic) = deterministic_suggestion(&samples, 15);
    let Some(mut suggestion) = deterministic.clone() else {
        return Ok(json!({
            "session_id": session.id,
            "changed": false,
            "waste": waste,
            "reason": "no repeated edit-error pattern met the tuning threshold",
        }));
    };

    let mut model_call = None;
    let mut fallback_reason = None;
    let mut hybrid_claimed = false;
    if strategy == Strategy::Hybrid {
        if let Some(reason) = hybrid_skip_reason(app, session)? {
            fallback_reason = Some(reason);
        } else {
            match claim_hybrid_attempt(app, project, session)? {
                HybridAttempt::Existing(result) => return Ok(result),
                HybridAttempt::Full => {
                    fallback_reason = Some(
                        "hybrid request limit reached; deterministic guidance used without another request",
                    );
                }
                HybridAttempt::Claimed => {
                    hybrid_claimed = true;
                    drop(history_guard.take());
                    let result = tokio::time::timeout(
                        AUTO_HYBRID_TIMEOUT,
                        hybrid_guidance_for_run(app, session, &samples),
                    )
                    .await;
                    match result {
                        Ok(Ok((guidance, usage))) => {
                            suggestion = guidance.unwrap_or_default();
                            model_call = Some(usage);
                        }
                        Ok(Err(_)) | Err(_) => {
                            let result = json!({
                                "session_id": session.id,
                                "changed": false,
                                "skipped": true,
                                "reason": "hybrid guidance failed or timed out; no trial was installed and this session will not be retried",
                            });
                            finish_hybrid_attempt(app, project, session, result.clone())?;
                            return Ok(result);
                        }
                    }
                }
            }
        }
    }

    if suggestion.is_empty() {
        let result = json!({
            "session_id": session.id,
            "changed": false,
            "waste": waste,
            "strategy": strategy,
            "reason": "hybrid guidance returned no change",
            "model_call": model_call,
            "hybrid_skipped_reason": fallback_reason,
        });
        if hybrid_claimed {
            finish_hybrid_attempt(app, project, session, result.clone())?;
        }
        return Ok(result);
    }
    let instructions = suggestion;

    let _history_guard_after_request = if hybrid_claimed {
        Some(open_history_lock(app, project)?)
    } else {
        None
    };
    if hybrid_claimed {
        let latest_history = read_history(&path)?;
        if serde_json::to_vec(&latest_history)? != history_snapshot {
            let result = json!({
                "session_id": session.id,
                "changed": false,
                "skipped": true,
                "reason": "team tuning history changed while hybrid guidance was pending; no trial was installed",
            });
            finish_hybrid_attempt(app, project, session, result.clone())?;
            return Ok(result);
        }
        history = latest_history;
    }

    let original = team::load(&app.data_dir, &project.id)?;
    let mut trial = original.clone();
    let lead = trial
        .roles
        .iter_mut()
        .find(|role| role.reports_to.is_none())
        .context("no team lead")?;
    if lead.instructions.contains(&instructions) {
        let result = json!({
            "session_id": session.id,
            "changed": false,
            "waste": waste,
            "strategy": strategy,
            "reason": "tuning guidance is already installed",
            "model_call": model_call,
            "hybrid_skipped_reason": fallback_reason,
        });
        if hybrid_claimed {
            finish_hybrid_attempt(app, project, session, result.clone())?;
        }
        return Ok(result);
    }
    if !lead.instructions.is_empty() {
        lead.instructions.push_str("\n\n");
    }
    lead.instructions.push_str(&instructions);
    let generation = Generation {
        id: history.last().map_or(1, |item| item.id.saturating_add(1)),
        created_ms: crate::run_store::now_ms(),
        original,
        trial,
        baseline: samples,
        strategy,
        rolled_back: false,
        settled: false,
        observed_run_ids: vec![session.id.clone()],
        outcome: None,
    };
    let generation_id = generation.id;
    apply(app, project, &path, history, generation)?;
    let result = json!({
        "session_id": session.id,
        "trial_id": generation_id,
        "changed": true,
        "waste": waste,
        "strategy": strategy,
        "trial": "lead instructions only",
        "settlement": "next matching completed or failed session",
        "model_call": model_call,
        "hybrid_skipped_reason": fallback_reason,
    });
    if hybrid_claimed {
        finish_hybrid_attempt(app, project, session, result.clone())?;
    }
    Ok(result)
}

fn deterministic_suggestion(samples: &[Sample], min_waste: u64) -> (u64, Option<String>) {
    let edits = samples.iter().map(|sample| sample.edits).sum::<u64>();
    let failures = samples.iter().map(|sample| sample.edit_errors).sum::<u64>();
    let waste = (100 * failures).checked_div(edits).unwrap_or_default();
    let guidance = (failures >= 2 && waste >= min_waste).then(|| EDIT_GUIDANCE.to_owned());
    (waste, guidance)
}

fn hybrid_skip_reason(app: &App, run: &RunRecord) -> Result<Option<&'static str>> {
    if run.budget_owner.is_some() || app.runs.directory(&run.id)?.join("budget.json").is_file() {
        return Ok(Some(
            "session had a spend cap; deterministic guidance was used without an extra model request",
        ));
    }
    if run.error.as_deref().is_some_and(|error| {
        error
            .to_ascii_lowercase()
            .contains("completion token budget exhausted")
    }) {
        return Ok(Some(
            "session reached its completion token cap; deterministic guidance was used without an extra model request",
        ));
    }
    let events = crate::trace::read(&app.runs.trace_path(&run.id)?)?;
    let configured = events
        .iter()
        .find(|event| event["event"] == "run_start")
        .and_then(|event| event["data"]["completion_budget"].as_u64())
        .filter(|budget| *budget > 0);
    let used = events
        .iter()
        .filter(|event| event["event"] == "request_end")
        .map(|event| {
            event["data"]["usage"]["completion_tokens"]
                .as_u64()
                .or_else(|| event["data"]["usage"]["output_tokens"].as_u64())
                .unwrap_or_default()
        })
        .sum::<u64>();
    if configured.is_some_and(|budget| used >= budget) {
        return Ok(Some(
            "session reached its completion token cap; deterministic guidance was used without an extra model request",
        ));
    }
    Ok(None)
}

fn hybrid_ledger(app: &App, project: &Project) -> Result<(File, PathBuf, HybridAttemptLedger)> {
    let directory = app.data_dir.join("tuning").join("hybrid-attempts");
    state::private_dir(&directory)?;
    let path = directory.join(format!("{}.json", project.id));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let ledger = if path.exists() {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_file(),
            "hybrid request ledger is not a regular file"
        );
        ensure!(
            metadata.len() <= 4 * 1024 * 1024,
            "hybrid request ledger is too large"
        );
        state::read(&path)?
    } else {
        HybridAttemptLedger::default()
    };
    Ok((lock, path, ledger))
}

fn claim_hybrid_attempt(app: &App, project: &Project, run: &RunRecord) -> Result<HybridAttempt> {
    let (_lock, path, mut ledger) = hybrid_ledger(app, project)?;
    if let Some(result) = ledger.results.get(&run.id) {
        let result = if result["state"] == "reserved" {
            json!({
                "session_id": run.id,
                "changed": false,
                "skipped": true,
                "reason": "hybrid request was already reserved; no retry was made",
            })
        } else {
            result.clone()
        };
        return Ok(HybridAttempt::Existing(result));
    }
    if ledger.results.len() >= HYBRID_ATTEMPT_LIMIT {
        return Ok(HybridAttempt::Full);
    }
    ledger
        .results
        .insert(run.id.clone(), json!({"state":"reserved"}));
    state::write(&path, &ledger, !path.exists())?;
    Ok(HybridAttempt::Claimed)
}

fn finish_hybrid_attempt(
    app: &App,
    project: &Project,
    run: &RunRecord,
    result: Value,
) -> Result<()> {
    let (_lock, path, mut ledger) = hybrid_ledger(app, project)?;
    ensure!(
        ledger.results.contains_key(&run.id),
        "hybrid request was not reserved"
    );
    ledger.results.insert(run.id.clone(), result);
    state::write(&path, &ledger, false)
}

const MAX_LOOP_PROMPT: usize = 64 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_ENTRIES: u64 = 100_000;
const MAX_EXCLUDED_PATHS: usize = 100;
const SNAPSHOT_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    ".cache",
    "dist",
    "build",
    ".next",
];

async fn hybrid_guidance(
    app: &App,
    project: &Project,
    samples: &[Sample],
) -> Result<(Option<String>, ModelUsage)> {
    let mut options = app.options(project.path.clone());
    app.use_connection(&mut options, project.settings.connection.as_deref(), None)?;
    hybrid_guidance_with_options(app, &options, samples).await
}

async fn hybrid_guidance_for_run(
    app: &App,
    session: &RunRecord,
    samples: &[Sample],
) -> Result<(Option<String>, ModelUsage)> {
    let options = app.options_for_run(session)?;
    hybrid_guidance_with_options(app, &options, samples).await
}

async fn hybrid_guidance_with_options(
    app: &App,
    options: &Options,
    samples: &[Sample],
) -> Result<(Option<String>, ModelUsage)> {
    let key = options.key()?;
    let model = Model::with_protocol(
        &options.base_url,
        options.model.clone(),
        options.effort.clone(),
        key,
        options.protocol,
    )?;
    let edits = samples.iter().map(|sample| sample.edits).sum::<u64>();
    let edit_errors = samples.iter().map(|sample| sample.edit_errors).sum::<u64>();
    let evidence = json!({
        "sessions": samples.len(),
        "completed_sessions": samples.iter().filter(|sample| sample.completed).count(),
        "model_calls": samples.iter().map(|sample| sample.calls).sum::<u64>(),
        "prompt_tokens": samples.iter().map(|sample| sample.prompt_tokens).sum::<u64>(),
        "completion_tokens": samples.iter().map(|sample| sample.completion_tokens).sum::<u64>(),
        "tool_errors": samples.iter().map(|sample| sample.tool_errors).sum::<u64>(),
        "file_edits": edits,
        "edit_errors": edit_errors,
    });
    let messages = [
        json!({
            "role":"system",
            "content":"You improve coding-agent instructions from aggregate benchmark counts. Return exactly NO_CHANGE or one short, direct sentence about reducing repeated file-edit or tool failures. Use only the aggregate evidence. Do not suggest changes to roles, tools, permissions, approvals, providers, models, connections, MCP, secrets or security. Never suggest bypassing a guard."
        }),
        json!({"role":"user","content":format!("Aggregate evidence:\n{}", serde_json::to_string(&evidence)?)}),
    ];
    let temp = tempfile::tempdir_in(&app.data_dir)?;
    let mut trace = Trace::create(&temp.path().join("hybrid.jsonl"))?;
    let mut on_text = |_text: &str| {};
    let result = model
        .complete(
            &messages,
            &[],
            options.completion_budget.min(512),
            1,
            &mut trace,
            &mut on_text,
        )
        .await?;
    let raw = result.text.trim();
    let guidance = if raw.eq_ignore_ascii_case("NO_CHANGE") {
        None
    } else {
        let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        ensure!(
            !line.is_empty() && line.len() <= 512,
            "hybrid tuning returned guidance outside the 1 to 512 byte limit"
        );
        ensure!(
            !line.chars().any(char::is_control),
            "hybrid tuning returned control characters"
        );
        let lower = line.to_ascii_lowercase();
        for forbidden in [
            "permission",
            "credential",
            "secret",
            "provider",
            "connection",
            "model",
            "mcp",
            "approval",
            "access",
            "security",
        ] {
            ensure!(
                !lower.contains(forbidden),
                "hybrid tuning suggested guidance outside the instruction scope"
            );
        }
        Some(line)
    };
    let usage = ModelUsage {
        model: options.model.clone(),
        input_tokens: result.usage["prompt_tokens"]
            .as_u64()
            .or_else(|| result.usage["input_tokens"].as_u64())
            .unwrap_or(0),
        output_tokens: result.usage["completion_tokens"]
            .as_u64()
            .or_else(|| result.usage["output_tokens"].as_u64())
            .unwrap_or(0),
    };
    Ok((guidance, usage))
}

fn read_loop_prompt(prompt: Option<&str>, prompt_file: Option<&Path>) -> Result<String> {
    let value = match (prompt, prompt_file) {
        (Some(value), None) => value.to_owned(),
        (None, Some(path)) => fs::read_to_string(path)
            .with_context(|| format!("read loop prompt from {}", path.display()))?,
        _ => anyhow::bail!("provide exactly one of --prompt or --prompt-file"),
    };
    ensure!(
        !value.trim().is_empty() && value.len() <= MAX_LOOP_PROMPT,
        "provide a prompt of 1 to {MAX_LOOP_PROMPT} bytes"
    );
    ensure!(!value.contains('\0'), "prompt contains a NUL byte");
    Ok(value)
}

async fn benchmark_loop(
    app: &App,
    project: &Project,
    benchmark: BenchmarkOptions,
    format: Format,
) -> Result<()> {
    let source = project
        .path
        .canonicalize()
        .context("resolve project for benchmark")?;
    let root = tempfile::Builder::new()
        .prefix("rydex-benchmark-")
        .tempdir()
        .context("create benchmark sandbox")?;
    let baseline = root.path().join("baseline");
    fs::create_dir(&baseline)?;
    let mut snapshot = SnapshotState::default();
    copy_tree(&source, &baseline, &source, &mut snapshot)?;
    ensure!(snapshot.files > 0, "project snapshot contains no files");
    let source_fingerprint = format!("{:x}", snapshot.hash.finalize());
    let mut rows = Vec::new();
    let mut trial_tunings = Vec::new();
    let mut trial_team = team::load(&app.data_dir, &project.id)?;
    let mut cumulative_samples = Vec::new();
    let mut tuning_attempted = false;
    let mut stopped_reason = None;

    for iteration in 1..=benchmark.iterations {
        let trial_root = tempfile::Builder::new()
            .prefix("trial-")
            .tempdir_in(root.path())?;
        let workspace = trial_root.path().join("workspace");
        fs::create_dir(&workspace)?;
        let mut trial_snapshot = SnapshotState::default();
        copy_tree(&baseline, &workspace, &baseline, &mut trial_snapshot)?;
        let mut trial_project = project.clone();
        trial_project.path.clone_from(&workspace);

        let mut options = app.options(workspace);
        app.use_connection(&mut options, project.settings.connection.as_deref(), None)?;
        let team_plan = crate::workers::Plan::from_team(
            app.data_dir.clone(),
            &trial_project,
            &trial_team,
            None,
            0,
        )?;
        options
            .instructions
            .clone_from(&team_plan.lead_instructions);
        options.role_slug = Some(team_plan.lead_slug.clone());
        // Team workers create managed Git worktrees in persistent application state. Keep each
        // benchmark trial self-contained instead of leaving worktrees that point at deleted copies.
        app.use_permissions(&mut options, Some(&trial_project), None)?;
        options.allow_edits = benchmark.allow_edits;
        options.check = benchmark.check.clone();
        let agent = Agent::new(options)?;
        ensure!(
            !app.data_dir.starts_with(agent.workspace()),
            "data directory must be outside the benchmark workspace"
        );
        let trace_path = root.path().join(format!("trace-{iteration}.jsonl"));
        let started = std::time::Instant::now();
        let mut observer = |event| {
            if let Event::Approval { reply, .. } = event {
                let _ = reply.send(crate::decisions::ApprovalChoice::Deny);
            }
        };
        let result = tokio::select! {
            result = agent.run(&benchmark.prompt, Vec::new(), &trace_path, &mut observer) => Some(result),
            _ = tokio::signal::ctrl_c() => None,
        };
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let events = crate::trace::read(&trace_path)?;
        let status = match result {
            Some(Ok(_)) => RunStatus::Completed,
            Some(Err(_)) => RunStatus::Failed,
            None => RunStatus::Stopped,
        };
        let sample = Sample::from_events(
            &benchmark.prompt,
            format!("benchmark-{iteration}"),
            status,
            &events,
            elapsed_ms,
        );
        cumulative_samples.push(sample.clone());
        rows.push(BenchmarkRun {
            iteration,
            status,
            sample: sample.clone(),
        });
        if status == RunStatus::Stopped {
            stopped_reason = Some("interrupted");
            break;
        }
        if status == RunStatus::Failed {
            stopped_reason = Some("a session failed; later iterations were skipped");
            break;
        }
        if iteration < benchmark.iterations && !tuning_attempted {
            let edits = cumulative_samples
                .iter()
                .map(|sample| sample.edits)
                .sum::<u64>();
            let failures = cumulative_samples
                .iter()
                .map(|sample| sample.edit_errors)
                .sum::<u64>();
            let waste = (100 * failures).checked_div(edits).unwrap_or_default();
            if failures >= 2 && waste >= benchmark.min_waste {
                tuning_attempted = true;
                let instruction = if benchmark.strategy == Strategy::Hybrid {
                    hybrid_guidance(app, project, &cumulative_samples).await?.0
                } else {
                    Some(EDIT_GUIDANCE.to_owned())
                };
                if let Some(instruction) = instruction {
                    let lead = trial_team
                        .roles
                        .iter_mut()
                        .find(|role| role.reports_to.is_none())
                        .context("no team lead in benchmark trial")?;
                    if !lead.instructions.contains(&instruction) {
                        if !lead.instructions.is_empty() {
                            lead.instructions.push_str("\n\n");
                        }
                        lead.instructions.push_str(&instruction);
                        trial_tunings.push(LoopTuning {
                            after_iteration: iteration,
                            strategy: benchmark.strategy,
                            instruction,
                        });
                    }
                }
            }
        }
    }

    let completed = rows
        .iter()
        .filter(|row| row.status == RunStatus::Completed)
        .count() as u64;
    let calls = rows.iter().map(|row| row.sample.calls).sum();
    let prompt_tokens = rows.iter().map(|row| row.sample.prompt_tokens).sum();
    let completion_tokens = rows.iter().map(|row| row.sample.completion_tokens).sum();
    let edits = rows.iter().map(|row| row.sample.edits).sum::<u64>();
    let edit_errors = rows.iter().map(|row| row.sample.edit_errors).sum::<u64>();
    let elapsed_ms = rows.iter().map(|row| row.sample.elapsed_ms).sum::<u64>();
    let summary = BenchmarkSummary {
        requested: benchmark.iterations,
        completed,
        failed_or_stopped: rows.len() as u64 - completed,
        calls,
        prompt_tokens,
        completion_tokens,
        edits,
        edit_errors,
        edit_error_rate: edit_errors as f64 / edits.max(1) as f64,
        mean_elapsed_ms: elapsed_ms as f64 / rows.len().max(1) as f64,
    };
    let report = BenchmarkReport {
        project: project.name.clone(),
        source_fingerprint,
        strategy: benchmark.strategy,
        source_files: snapshot.files,
        source_bytes: snapshot.bytes,
        excluded_paths: snapshot.excluded_paths,
        excluded_path_count: snapshot.excluded_count,
        iterations: rows,
        trial_tunings,
        summary,
        stopped_reason,
        allow_edits: benchmark.allow_edits,
        check_configured: !benchmark.check.is_empty(),
        mcp_enabled: false,
        subagents_enabled: false,
    };
    output(format, &report)
}

#[derive(Default)]
struct SnapshotState {
    files: u64,
    bytes: u64,
    entries: u64,
    excluded_count: u64,
    excluded_paths: Vec<String>,
    hash: Sha256,
}

impl SnapshotState {
    fn exclude(&mut self, path: &Path) {
        self.excluded_count += 1;
        if self.excluded_paths.len() < MAX_EXCLUDED_PATHS {
            self.excluded_paths
                .push(path.to_string_lossy().into_owned());
        }
    }
}

fn copy_tree(
    source: &Path,
    destination: &Path,
    root: &Path,
    state: &mut SnapshotState,
) -> Result<()> {
    let mut entries = fs::read_dir(source)
        .with_context(|| format!("list snapshot source {}", source.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let relative = from.strip_prefix(root).unwrap_or(&from);
        let name = entry.file_name().to_string_lossy().into_owned();
        if SNAPSHOT_SKIP_DIRS.contains(&name.as_str()) || is_local_secret_file(&name) {
            state.exclude(relative);
            continue;
        }
        state.entries += 1;
        ensure!(
            state.entries <= MAX_SNAPSHOT_ENTRIES,
            "project snapshot exceeds {MAX_SNAPSHOT_ENTRIES} entries"
        );
        let metadata = fs::symlink_metadata(&from)?;
        if metadata.file_type().is_symlink() {
            state.exclude(relative);
            continue;
        }
        if metadata.is_dir() {
            fs::create_dir(&to)?;
            hash_path(&mut state.hash, relative, b'd');
            copy_tree(&from, &to, root, state)?;
            continue;
        }
        if !metadata.is_file() {
            state.exclude(relative);
            continue;
        }
        let size = metadata.len();
        state.bytes = state.bytes.saturating_add(size);
        ensure!(
            state.bytes <= MAX_SNAPSHOT_BYTES,
            "project snapshot exceeds {} MiB",
            MAX_SNAPSHOT_BYTES / (1024 * 1024)
        );
        fs::copy(&from, &to)
            .with_context(|| format!("copy snapshot file {}", relative.display()))?;
        state.files += 1;
        hash_path(&mut state.hash, relative, b'f');
        state.hash.update(size.to_le_bytes());
        let mut file = fs::File::open(&from)?;
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            state.hash.update(&buffer[..count]);
        }
    }
    Ok(())
}

fn hash_path(hash: &mut Sha256, path: &Path, kind: u8) {
    let path = path.to_string_lossy();
    hash.update([kind]);
    hash.update((path.len() as u64).to_le_bytes());
    hash.update(path.as_bytes());
}

fn is_local_secret_file(name: &str) -> bool {
    name == ".env"
        || name == ".npmrc"
        || name == ".pypirc"
        || name == ".netrc"
        || (name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".sample"))
}

fn apply(
    app: &App,
    project: &Project,
    path: &Path,
    mut history: Vec<Generation>,
    generation: Generation,
) -> Result<()> {
    ensure!(
        team::load(&app.data_dir, &project.id)? == generation.original,
        "team changed during evaluation"
    );
    team::save(&app.data_dir, &project.id, &generation.trial)?;
    history.push(generation);
    if let Err(error) = state::write(path, &history, false) {
        let generation = history.last_mut().expect("generation added");
        rollback(app, project, generation)?;
        return Err(error.context("save evaluation generation"));
    }
    Ok(())
}

fn rollback(app: &App, project: &Project, generation: &mut Generation) -> Result<()> {
    ensure!(
        team::load(&app.data_dir, &project.id)? == generation.trial,
        "team changed after the trial started"
    );
    team::save(&app.data_dir, &project.id, &generation.original)?;
    generation.rolled_back = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn benchmark_snapshot_is_repeatable_and_omits_local_state() {
        let source = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("src")).unwrap();
        fs::create_dir(source.path().join("target")).unwrap();
        fs::create_dir(source.path().join(".git")).unwrap();
        fs::write(source.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(source.path().join(".env"), "TOKEN=private\n").unwrap();
        fs::write(source.path().join(".env.example"), "TOKEN=\n").unwrap();
        fs::write(source.path().join("target/cache"), "build output").unwrap();
        fs::write(source.path().join(".git/config"), "repository metadata").unwrap();

        let first = tempfile::tempdir().unwrap();
        let first_root = first.path().join("baseline");
        fs::create_dir(&first_root).unwrap();
        let mut first_state = SnapshotState::default();
        copy_tree(source.path(), &first_root, source.path(), &mut first_state).unwrap();
        let first_fingerprint = format!("{:x}", first_state.hash.finalize());

        assert!(first_root.join("src/main.rs").is_file());
        assert!(first_root.join(".env.example").is_file());
        assert!(!first_root.join(".env").exists());
        assert!(!first_root.join("target").exists());
        assert!(!first_root.join(".git").exists());
        assert_eq!(first_state.files, 2);
        assert_eq!(first_state.excluded_count, 3);

        let second = tempfile::tempdir().unwrap();
        let second_root = second.path().join("baseline");
        fs::create_dir(&second_root).unwrap();
        let mut second_state = SnapshotState::default();
        copy_tree(&first_root, &second_root, &first_root, &mut second_state).unwrap();
        let second_fingerprint = format!("{:x}", second_state.hash.finalize());
        assert_eq!(first_fingerprint, second_fingerprint);
    }

    #[test]
    fn sample_reports_trace_usage_and_tool_failures_without_prompt_text() {
        let events = vec![
            json!({"event":"request_end","data":{"usage":{"prompt_tokens":12,"completion_tokens":7}}}),
            json!({"event":"tool_result","data":{"name":"edit_file","result":{"error":"old text not found"}}}),
            json!({"event":"tool_result","data":{"name":"read_file","result":{"ok":true}}}),
        ];
        let sample = Sample::from_events(
            "prompt with private details",
            "benchmark-1".to_owned(),
            RunStatus::Completed,
            &events,
            125,
        );
        assert_eq!(sample.calls, 1);
        assert_eq!(sample.prompt_tokens, 12);
        assert_eq!(sample.completion_tokens, 7);
        assert_eq!(sample.edits, 1);
        assert_eq!(sample.edit_errors, 1);
        assert_eq!(sample.tool_errors, 1);
        assert_eq!(sample.elapsed_ms, 125);
        assert!(
            !serde_json::to_string(&sample)
                .unwrap()
                .contains("prompt with private details")
        );
    }

    fn stored_run(
        app: &App,
        project: &Project,
        prompt: &str,
        status: RunStatus,
        calls: usize,
        edit_errors: usize,
    ) -> RunRecord {
        let pending = RunRecord::pending(
            &project.path,
            prompt,
            "local-test-model",
            "http://127.0.0.1/v1",
            "low",
        );
        let (mut run, owner) = app.runs.start(pending).unwrap();
        let mut trace = Trace::create(&app.runs.trace_path(&run.id).unwrap()).unwrap();
        for _ in 0..calls {
            trace
                .record(
                    "request_end",
                    json!({"usage":{"prompt_tokens":10,"completion_tokens":2}}),
                )
                .unwrap();
        }
        for _ in 0..edit_errors {
            trace
                .record(
                    "tool_result",
                    json!({"name":"edit_file","result":{"error":"edit mismatch"}}),
                )
                .unwrap();
        }
        drop(trace);
        drop(owner);
        run.status = status;
        run.updated_ms = crate::run_store::now_ms();
        app.runs.save(&run).unwrap();
        run
    }

    fn test_app() -> (tempfile::TempDir, tempfile::TempDir, App, Project) {
        let data = tempfile::tempdir().unwrap();
        let state_dir = data.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(state_dir)).unwrap();
        let project = app
            .projects
            .add(workspace.path(), Some("Tuning Test"))
            .unwrap();
        (data, workspace, app, project)
    }

    #[tokio::test]
    async fn automatic_tuning_installs_a_trial_then_rolls_back_a_paired_regression() {
        let (_data, _workspace, app, project) = test_app();
        for _ in 0..3 {
            stored_run(
                &app,
                &project,
                "repeat edit task",
                RunStatus::Completed,
                1,
                1,
            );
        }
        let baseline = app.runs.list().unwrap().into_iter().next().unwrap();
        let applied = after_exec(&app, &project, &baseline, Strategy::Deterministic)
            .await
            .unwrap();
        assert_eq!(applied["changed"], true);
        let chart = team::load(&app.data_dir, &project.id).unwrap();
        assert!(chart.roles[0].instructions.contains(EDIT_GUIDANCE));

        let regression = stored_run(
            &app,
            &project,
            "repeat edit task",
            RunStatus::Completed,
            2,
            2,
        );
        let settled = after_exec(&app, &project, &regression, Strategy::Deterministic)
            .await
            .unwrap();
        assert_eq!(settled["rolled_back"], true);
        assert!(
            !team::load(&app.data_dir, &project.id).unwrap().roles[0]
                .instructions
                .contains(EDIT_GUIDANCE)
        );
        let history: Vec<Generation> = state::read(&history_path(&app, &project).unwrap()).unwrap();
        assert!(history[0].rolled_back);
    }

    #[tokio::test]
    async fn automatic_tuning_preserves_chart_edits_made_after_trial_start() {
        let (_data, _workspace, app, project) = test_app();
        for _ in 0..3 {
            stored_run(
                &app,
                &project,
                "repeat edit task",
                RunStatus::Completed,
                1,
                1,
            );
        }
        let baseline = app.runs.list().unwrap().into_iter().next().unwrap();
        after_exec(&app, &project, &baseline, Strategy::Deterministic)
            .await
            .unwrap();
        let mut changed = team::load(&app.data_dir, &project.id).unwrap();
        changed.roles[0].instructions.push_str("\nHuman change.");
        team::save(&app.data_dir, &project.id, &changed).unwrap();

        let regression = stored_run(
            &app,
            &project,
            "repeat edit task",
            RunStatus::Completed,
            2,
            2,
        );
        let settled = after_exec(&app, &project, &regression, Strategy::Deterministic)
            .await
            .unwrap();
        assert_eq!(settled["rolled_back"], false);
        assert_eq!(team::load(&app.data_dir, &project.id).unwrap(), changed);
    }

    #[tokio::test]
    async fn hybrid_tuning_uses_deterministic_guidance_when_session_is_capped() {
        let (_data, _workspace, app, project) = test_app();
        for _ in 0..3 {
            stored_run(
                &app,
                &project,
                "repeat edit task",
                RunStatus::Completed,
                1,
                1,
            );
        }
        let session = stored_run(
            &app,
            &project,
            "repeat edit task",
            RunStatus::Completed,
            1,
            1,
        );
        fs::write(
            app.runs.directory(&session.id).unwrap().join("budget.json"),
            "{}",
        )
        .unwrap();

        let result = after_exec(&app, &project, &session, Strategy::Hybrid)
            .await
            .unwrap();
        assert_eq!(result["changed"], true);
        assert!(result["hybrid_skipped_reason"].as_str().is_some());
        assert!(result["model_call"].is_null());
        assert!(
            team::load(&app.data_dir, &project.id).unwrap().roles[0]
                .instructions
                .contains(EDIT_GUIDANCE)
        );

        let duplicate = after_exec(&app, &project, &session, Strategy::Hybrid)
            .await
            .unwrap();
        assert_eq!(duplicate["reason"], "session already observed");
    }

    #[tokio::test]
    async fn hybrid_tuning_calls_saved_route_once_for_repeated_callback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Instant;

        let (_data, _workspace, app, project) = test_app();
        for _ in 0..3 {
            stored_run(
                &app,
                &project,
                "repeat edit task",
                RunStatus::Completed,
                1,
                1,
            );
        }
        let mut session = stored_run(
            &app,
            &project,
            "repeat edit task",
            RunStatus::Completed,
            1,
            1,
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        session.endpoint = format!("http://{address}/v1");
        app.runs.save(&session).unwrap();
        let (sender, receiver) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let stream_body = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"model":"local-test-model","choices":[{"index":0,"delta":{"content":"NO_CHANGE"},"finish_reason":null}]}),
                json!({"model":"local-test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":1}}),
            );
            let mut requests = 0;
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut required = None;
            loop {
                let size = stream.read(&mut buffer).unwrap();
                if size == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..size]);
                if required.is_none()
                    && let Some(headers_end) =
                        request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let body_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or_default();
                    required = Some(headers_end + 4 + body_length);
                }
                if required.is_some_and(|required| request.len() >= required) {
                    break;
                }
            }
            requests += 1;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                stream_body.len(),
                stream_body
            );
            stream.write_all(response.as_bytes()).unwrap();
            drop(stream);

            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut extra, _)) => {
                        requests += 1;
                        let mut scratch = [0_u8; 4096];
                        let _ = extra.read(&mut scratch);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            }
            sender.send(requests).unwrap();
        });

        let first = after_exec(&app, &project, &session, Strategy::Hybrid)
            .await
            .unwrap();
        assert_eq!(first["reason"], "hybrid guidance returned no change");
        let second = after_exec(&app, &project, &session, Strategy::Hybrid)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(receiver.recv().unwrap(), 1);
        server.join().unwrap();
    }
}
