use std::path::Path;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::cli::{Format, output};
use crate::projects::Project;
use crate::run_store::{RunRecord, RunStatus};
use crate::state;
use crate::team::{self, Team};

#[derive(Args)]
pub struct Tune {
    #[command(subcommand)]
    action: Option<Action>,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=50))]
    runs: u64,
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(0..=100))]
    min_waste: u64,
    #[arg(long)]
    apply: bool,
    #[arg(short, long, requires = "apply")]
    yes: bool,
}

#[derive(Subcommand)]
enum Action {
    #[command(alias = "status")]
    History,
    Rollback {
        generation: Option<u64>,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Sample {
    prompt: String,
    run: String,
    calls: u64,
    edit_errors: u64,
    edits: u64,
    completed: bool,
}

impl Sample {
    fn read(app: &App, run: &RunRecord) -> Result<Self> {
        let mut sample = Self {
            prompt: format!("{:x}", Sha256::digest(run.prompt.as_bytes())),
            run: run.id.clone(),
            calls: 0,
            edit_errors: 0,
            edits: 0,
            completed: run.status == RunStatus::Completed,
        };
        for event in crate::trace::read(&app.runs.trace_path(&run.id)?)? {
            let data = &event["data"];
            match event["event"].as_str() {
                Some("request_end") => sample.calls += 1,
                Some("tool_result") if data["name"] == "edit_file" => {
                    sample.edits += 1;
                    if data["result"].get("error").is_some() {
                        sample.edit_errors += 1;
                    }
                }
                _ => {}
            }
        }
        Ok(sample)
    }
}

#[derive(Serialize)]
struct Plan {
    samples: Vec<Sample>,
    waste: u64,
    suggestion: Option<&'static str>,
}

#[derive(Serialize, Deserialize)]
struct Generation {
    id: u64,
    created_ms: u64,
    original: Team,
    trial: Team,
    baseline: Vec<Sample>,
    rolled_back: bool,
}

const EDIT_GUIDANCE: &str = "When an exact edit fails, inspect the current text before trying again. Batch independent short replacements from the same file in one edit_file call.";

pub fn run(app: &App, project: &Project, args: Tune, format: Format) -> Result<()> {
    let directory = app.data_dir.join("tuning");
    state::private_dir(&directory)?;
    let path = directory.join(format!("{}.json", project.id));
    let mut history: Vec<Generation> = if path.is_file() {
        state::read(&path)?
    } else {
        Vec::new()
    };
    match args.action {
        Some(Action::History) => return output(format, &history),
        Some(Action::Rollback { generation, yes }) => {
            ensure!(yes, "use --yes to roll back the generation");
            let generation = history
                .iter_mut()
                .rev()
                .find(|item| !item.rolled_back && generation.is_none_or(|id| id == item.id))
                .context("no active generation")?;
            rollback(app, project, generation)?;
            state::write(&path, &history, false)?;
            return output(format, &history);
        }
        None => {}
    }
    let runs = app.runs.list()?;
    let selected = runs
        .iter()
        .filter(|run| {
            run.project == project.path
                && matches!(run.status, RunStatus::Completed | RunStatus::Failed)
        })
        .take(args.runs as usize)
        .collect::<Vec<_>>();
    if args.apply
        && args.yes
        && let Some(active) = history.last_mut().filter(|item| !item.rolled_back)
    {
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
    let edits = samples.iter().map(|sample| sample.edits).sum::<u64>();
    let failures = samples.iter().map(|sample| sample.edit_errors).sum::<u64>();
    let waste = (100 * failures).checked_div(edits).unwrap_or_default();
    let suggestion = (failures >= 2 && waste >= args.min_waste).then_some(EDIT_GUIDANCE);
    let plan = Plan {
        samples,
        waste,
        suggestion,
    };
    if let Some(instructions) = suggestion.filter(|_| args.apply) {
        ensure!(args.yes, "use --yes to apply the tuning trial");
        let original = team::load(&app.data_dir, &project.id)?;
        let mut trial = original.clone();
        let lead = trial
            .roles
            .iter_mut()
            .find(|role| role.reports_to.is_none())
            .context("no team lead")?;
        if !lead.instructions.contains(instructions) {
            if !lead.instructions.is_empty() {
                lead.instructions.push_str("\n\n");
            }
            lead.instructions.push_str(instructions);
            let generation = Generation {
                id: history.last().map_or(1, |item| item.id + 1),
                created_ms: crate::run_store::now_ms(),
                original,
                trial,
                baseline: plan.samples.clone(),
                rolled_back: false,
            };
            apply(app, project, &path, history, generation)?;
        }
    }
    output(format, &plan)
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
