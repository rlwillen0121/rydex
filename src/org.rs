use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::App;
use crate::cli::{Format, output};
use crate::model::Model;
use crate::projects::Project;
use crate::run_store::RunStatus;
use crate::state;
use crate::team::{self, Team};
use crate::trace::Trace;

#[derive(Subcommand)]
pub enum Workflow {
    /// Draft a chart using the project's model, or load a previously drafted chart.
    Draft {
        #[arg(conflicts_with = "from", required_unless_present = "from")]
        instruction: Option<String>,
        #[arg(long)]
        from: Option<PathBuf>,
        #[arg(long, default_value = "replace")]
        mode: String,
        #[arg(long)]
        apply: bool,
        #[arg(short, long, requires = "apply")]
        yes: bool,
    },
    /// Propose a change to the existing chart.
    Revise {
        instruction: String,
    },
    /// Show saved proposals and their status.
    Review,
    /// Apply a reviewed proposal.
    Apply {
        proposal: u64,
        #[arg(short, long)]
        yes: bool,
    },
    /// Restore the chart from before a proposal was applied.
    Undo {
        proposal: u64,
        #[arg(short, long)]
        yes: bool,
    },
    Dismiss {
        proposal: u64,
    },
    Restore {
        proposal: u64,
    },
    /// Summarize the actual tool use and timing of a saved run.
    Retro {
        run: String,
        #[arg(long)]
        unattended: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Applied,
    Dismissed,
    Undone,
}

#[derive(Serialize, Deserialize)]
struct Proposal {
    id: u64,
    status: Status,
    before: Team,
    chart: Team,
}

pub async fn run(app: &App, project: &Project, action: Workflow, format: Format) -> Result<()> {
    let dir = app.data_dir.join("org");
    state::private_dir(&dir)?;
    let path = dir.join(format!("{}.json", project.id));
    let mut proposals: Vec<Proposal> = if path.exists() {
        state::read(&path)?
    } else {
        Vec::new()
    };
    let current = team::load(&app.data_dir, &project.id)?;
    match action {
        Workflow::Review => return output(format, &proposals),
        Workflow::Retro { run, unattended } => {
            let run = app.pick_run(Some(&run), Some(&project.path))?;
            ensure!(
                run.status != RunStatus::Running,
                "retrospectives require an ended run"
            );
            let events = crate::trace::read(&app.runs.trace_path(&run.id)?)?;
            let mut tools = std::collections::BTreeMap::<String, usize>::new();
            let mut errors = 0;
            let mut model_calls = 0;
            let mut completion_tokens = 0;
            for event in &events {
                let data = &event["data"];
                match event["event"].as_str() {
                    Some("request_end") => {
                        model_calls += 1;
                        completion_tokens +=
                            data["usage"]["completion_tokens"].as_u64().unwrap_or(0);
                    }
                    Some("tool_result") => {
                        *tools
                            .entry(data["name"].as_str().unwrap_or("unknown").into())
                            .or_default() += 1;
                        errors += usize::from(
                            data["result"].get("error").is_some() || data["result"]["ok"] == false,
                        );
                    }
                    _ => {}
                }
            }
            return output(
                format,
                &json!({
                    "run":run.id,"status":run.status,"tools":tools,"tool_errors":errors,
                    "model_calls":model_calls,"completion_tokens":completion_tokens,"unattended":unattended,
                    "elapsed_ms":events.last().map(|event| event["elapsed_ms"].clone()),
                }),
            );
        }
        Workflow::Draft {
            instruction,
            from,
            mode,
            apply,
            yes,
        } => {
            if apply {
                ensure!(yes, "use --yes to apply the proposed chart");
            }
            let mut chart = match from {
                Some(path) => {
                    let data: Value = state::read(&path)?;
                    serde_json::from_value(data.get("chart").cloned().unwrap_or(data))?
                }
                None => {
                    draft(
                        app,
                        project,
                        &current,
                        &instruction.context("missing instruction")?,
                    )
                    .await?
                }
            };
            if mode == "merge" {
                chart = crate::admin::merge_charts(current.clone(), chart, &mode)?;
            } else {
                ensure!(
                    mode == "replace" || mode == "revise",
                    "use replace, revise, or merge"
                );
            }
            chart.validate()?;
            let proposal = push(&mut proposals, current, chart);
            if apply {
                apply_chart(app, project, proposal)?;
            }
        }
        Workflow::Revise { instruction } => {
            let chart = draft(app, project, &current, &instruction).await?;
            push(&mut proposals, current, chart);
        }
        Workflow::Apply { proposal, yes } => {
            ensure!(yes, "use --yes to apply the proposed chart");
            let proposal = find(&mut proposals, proposal)?;
            ensure!(
                current == proposal.before,
                "chart changed since this proposal was drafted"
            );
            apply_chart(app, project, proposal)?;
        }
        Workflow::Undo { proposal, yes } => {
            ensure!(yes, "use --yes to restore the previous chart");
            let proposal = find(&mut proposals, proposal)?;
            ensure!(
                proposal.status == Status::Applied && current == proposal.chart,
                "the applied chart has since changed"
            );
            team::save(&app.data_dir, &project.id, &proposal.before)?;
            proposal.status = Status::Undone;
        }
        Workflow::Dismiss { proposal } => {
            let proposal = find(&mut proposals, proposal)?;
            ensure!(
                proposal.status == Status::Pending,
                "proposal is not pending"
            );
            proposal.status = Status::Dismissed;
        }
        Workflow::Restore { proposal } => {
            let proposal = find(&mut proposals, proposal)?;
            ensure!(
                proposal.status == Status::Dismissed,
                "proposal is not dismissed"
            );
            proposal.status = Status::Pending;
        }
    }
    state::write(&path, &proposals, false)?;
    output(format, &proposals)
}

fn push(proposals: &mut Vec<Proposal>, before: Team, chart: Team) -> &mut Proposal {
    let id = proposals.last().map_or(1, |proposal| proposal.id + 1);
    proposals.push(Proposal {
        id,
        status: Status::Pending,
        before,
        chart,
    });
    proposals.last_mut().expect("proposal added")
}

fn find(proposals: &mut [Proposal], id: u64) -> Result<&mut Proposal> {
    proposals
        .iter_mut()
        .find(|proposal| proposal.id == id)
        .context("unknown proposal")
}

fn apply_chart(app: &App, project: &Project, proposal: &mut Proposal) -> Result<()> {
    ensure!(
        proposal.status == Status::Pending,
        "proposal is not pending"
    );
    team::save(&app.data_dir, &project.id, &proposal.chart)?;
    proposal.status = Status::Applied;
    Ok(())
}

async fn draft(app: &App, project: &Project, current: &Team, instruction: &str) -> Result<Team> {
    ensure!(
        !instruction.trim().is_empty() && instruction.len() <= 16 * 1024,
        "provide an instruction of 1 to 16384 bytes"
    );
    let mut options = app.options(project.path.clone());
    app.use_connection(&mut options, None, None)?;
    let key = match &options.key_env {
        Some(name) => {
            Some(std::env::var(name).with_context(|| format!("set credential variable {name}"))?)
        }
        None => std::env::var("HARNESS_API_KEY").ok(),
    };
    let model = Model::new(&options.base_url, options.model, options.effort, key)?;
    let system = "Design a small team of coding roles. Return one JSON object with a roles array. Keep one root role and use each parent's slug for reports_to. Each role needs slug, name, instructions, reports_to, connection, model, effort and read_only. Preserve existing routes unless asked. Prefer role-specific instructions and read-only reviewers.";
    let messages = [
        json!({"role":"system","content":system}),
        json!({"role":"user","content":format!("Instruction:\n{instruction}\nCurrent chart:\n{}", serde_json::to_string(current)?)}),
    ];
    let temp = tempfile::tempdir_in(&app.data_dir)?;
    let mut trace = Trace::create(&temp.path().join("draft.jsonl"))?;
    let result = model
        .complete(
            &messages,
            &[],
            options.completion_budget.min(4096),
            1,
            &mut trace,
            &mut |_| {},
        )
        .await?;
    let raw = result.text.trim();
    let raw = raw
        .strip_prefix("```json")
        .and_then(|text| text.strip_suffix("```"))
        .unwrap_or(raw);
    let chart: Team =
        serde_json::from_str(raw).context("model did not return a valid org chart")?;
    chart.validate()?;
    Ok(chart)
}
