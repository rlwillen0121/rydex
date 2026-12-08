use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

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
    /// Find portable skills in this project's .agents/skills and .codex/skills folders.
    Discover {
        #[arg(long)]
        query: Option<String>,
    },
    /// Match discovered local skills to this project's roles using keyword overlap.
    Recommend {
        #[arg(long)]
        role: Option<String>,
    },
    /// Review, install, or undo recommended skills.
    #[command(name = "skills", alias = "capabilities")]
    Capabilities {
        #[command(subcommand)]
        command: CapabilityCommand,
    },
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
    /// Summarize tool use and timing for a saved attempt.
    #[command(name = "recap", alias = "retro")]
    Retro {
        #[arg(value_name = "ATTEMPT")]
        run: String,
        #[arg(long)]
        unattended: bool,
    },
}

#[derive(Subcommand)]
pub enum CapabilityCommand {
    Review,
    Apply {
        recommendation: String,
        /// Restrict the imported skill to these roles (slug, name, or id).
        #[arg(long = "role")]
        roles: Vec<String>,
        #[arg(short, long)]
        yes: bool,
    },
    Undo {
        installation: String,
        #[arg(short, long)]
        yes: bool,
    },
    Dismiss {
        id: String,
        #[arg(long)]
        candidate: bool,
    },
    Restore {
        candidate: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
struct Candidate {
    id: String,
    source: String,
    name: String,
    content_hash: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Recommendation {
    id: String,
    candidate_id: String,
    roles: Vec<String>,
    reason: String,
    status: Status,
}

#[derive(Clone, Serialize, Deserialize)]
struct Installation {
    id: String,
    recommendation_id: String,
    candidate_id: String,
    skill_id: String,
    previous: Option<crate::skills::Skill>,
    applied: crate::skills::Skill,
    undone: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct CapabilityState {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    recommendations: Vec<Recommendation>,
    #[serde(default)]
    installations: Vec<Installation>,
    #[serde(default)]
    dismissed_candidates: BTreeSet<String>,
    #[serde(default)]
    next_installation: u64,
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
        Workflow::Discover { query } => {
            let mut capabilities = load_capabilities(app, project)?;
            let candidates = scan_candidates(&project.path)?;
            let query = query.as_deref().map(normalize_words).unwrap_or_default();
            let candidates = candidates
                .into_iter()
                .filter(|candidate| query.is_empty() || matches_query(candidate, &query))
                .collect::<Vec<_>>();
            capabilities.candidates.clone_from(&candidates);
            capabilities.recommendations.retain(|recommendation| {
                candidates
                    .iter()
                    .any(|candidate| candidate.id == recommendation.candidate_id)
            });
            save_capabilities(app, project, &capabilities)?;
            output(
                format,
                &json!({
                    "scope": [".agents/skills", ".codex/skills"],
                    "candidates": candidates,
                    "count": candidates.len(),
                }),
            )?;
        }
        Workflow::Recommend { role } => {
            let mut capabilities = load_capabilities(app, project)?;
            if capabilities.candidates.is_empty() {
                capabilities.candidates = scan_candidates(&project.path)?;
            }
            let role_filter = role
                .as_deref()
                .map(|value| resolve_role(&current, value))
                .transpose()?;
            let recommendations = make_recommendations(
                &capabilities.candidates,
                &current,
                role_filter.as_deref(),
                &capabilities.dismissed_candidates,
            );
            capabilities.recommendations = recommendations.clone();
            save_capabilities(app, project, &capabilities)?;
            output(
                format,
                &json!({
                    "mode": "deterministic_local",
                    "recommendations": recommendations,
                    "count": recommendations.len(),
                }),
            )?;
        }
        Workflow::Capabilities { command } => {
            capabilities(app, project, &current, command, format)?;
            return Ok(());
        }
        Workflow::Review => return output(format, &proposals),
        Workflow::Retro { run, unattended } => {
            let run = app.pick_run(Some(&run), Some(&project.path))?;
            ensure!(
                run.status != RunStatus::Running,
                "recap requires a finished or paused attempt"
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

const CAPABILITY_DIR: &str = "org/capabilities";
const MAX_SKILL_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_CANDIDATES: usize = 200;
const SKILL_ROOTS: &[&str] = &[".agents/skills", ".codex/skills"];

fn capabilities_path(app: &App, project: &Project) -> PathBuf {
    app.data_dir
        .join(CAPABILITY_DIR)
        .join(format!("{}.json", project.id))
}

fn load_capabilities(app: &App, project: &Project) -> Result<CapabilityState> {
    let path = capabilities_path(app, project);
    if !path.exists() {
        return Ok(CapabilityState::default());
    }
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(metadata.is_file(), "capability state is not a regular file");
    ensure!(
        metadata.len() <= 16 * 1024 * 1024,
        "capability state is too large"
    );
    state::read(&path)
}

fn save_capabilities(app: &App, project: &Project, capabilities: &CapabilityState) -> Result<()> {
    let dir = app.data_dir.join(CAPABILITY_DIR);
    state::private_dir(&dir)?;
    state::write(
        &dir.join(format!("{}.json", project.id)),
        capabilities,
        false,
    )
}

fn scan_candidates(project_root: &Path) -> Result<Vec<Candidate>> {
    let root = project_root
        .canonicalize()
        .context("resolve project before scanning local skills")?;
    let mut candidates = Vec::new();
    for source_root in SKILL_ROOTS {
        let Some(folder) = safe_project_directory(&root, source_root)? else {
            continue;
        };
        let mut entries = fs::read_dir(&folder)?
            .filter_map(|entry| entry.ok())
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if candidates.len() >= MAX_CANDIDATES {
                break;
            }
            let file_name = entry.file_name();
            let Some(name_part) = file_name.to_str() else {
                continue;
            };
            if !valid_path_component(name_part) {
                continue;
            }
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                continue;
            }
            let relative = format!("{source_root}/{name_part}");
            let Some(skill_dir) = safe_project_directory(&root, &relative)? else {
                continue;
            };
            let Some(raw) =
                read_regular_bounded(&skill_dir.join("SKILL.md"), MAX_SKILL_PREVIEW_BYTES)?
            else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&raw) else {
                continue;
            };
            if contains_credential_like_value(text) {
                continue;
            }
            let display_name = preview_name(text, name_part);
            if display_name.is_empty() {
                continue;
            }
            let content_hash = format!("{:x}", Sha256::digest(&raw));
            let id_hash = Sha256::digest(format!("{relative}\n{content_hash}").as_bytes());
            candidates.push(Candidate {
                id: format!("cap_{}", &format!("{id_hash:x}")[..16]),
                source: relative,
                name: display_name,
                content_hash,
            });
        }
    }
    candidates.sort_by(|left, right| (&left.source, &left.id).cmp(&(&right.source, &right.id)));
    Ok(candidates)
}

fn safe_project_directory(project_root: &Path, relative: &str) -> Result<Option<PathBuf>> {
    let relative_path = Path::new(relative);
    ensure!(
        !relative_path.is_absolute()
            && relative_path
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "local skill source path is not relative"
    );
    let mut path = project_root.to_path_buf();
    for component in relative_path.components() {
        path.push(component.as_os_str());
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Ok(None);
        }
    }
    let canonical = path.canonicalize()?;
    ensure!(
        canonical.starts_with(project_root),
        "skill source leaves the project folder"
    );
    Ok(Some(canonical))
}

fn valid_path_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 128
        && !value.chars().any(char::is_control)
        && !value.contains('/')
        && !value.contains('\\')
}

fn read_regular_bounded(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    let before = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !before.is_file() || before.file_type().is_symlink() || before.len() > max_bytes as u64 {
        return Ok(None);
    }
    let file = fs::File::open(path)?;
    let opened = file.metadata()?;
    let after = fs::symlink_metadata(path)?;
    ensure!(
        opened.is_file()
            && !after.file_type().is_symlink()
            && opened.dev() == before.dev()
            && opened.ino() == before.ino()
            && after.dev() == opened.dev()
            && after.ino() == opened.ino(),
        "skill source changed while it was being read"
    );
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= max_bytes,
        "skill source exceeds {max_bytes} bytes"
    );
    Ok(Some(bytes))
}

fn preview_name(markdown: &str, fallback: &str) -> String {
    let mut name = fallback.to_owned();
    if let Some(frontmatter) = markdown.strip_prefix("---\n")
        && let Some((frontmatter, _)) = frontmatter.split_once("\n---")
    {
        for line in frontmatter.lines() {
            if let Some((key, value)) = line.split_once(':')
                && key.trim().eq_ignore_ascii_case("name")
            {
                let value = value.trim().trim_matches(['\'', '"']).trim();
                if !value.is_empty() {
                    name = value.to_owned();
                    break;
                }
            }
        }
    }
    name.chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn contains_credential_like_value(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "-----begin private key-----",
        "-----begin rsa private key-----",
        "-----begin openssh private key-----",
        "ghp_",
        "gho_",
        "xoxb-",
        "xapp-",
        "sk-live-",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return true;
    }
    for line in lower.lines() {
        let names_secret = [
            "api_key",
            "apikey",
            "access_token",
            "refresh_token",
            "client_secret",
            "password",
            "credential",
        ]
        .iter()
        .any(|name| line.contains(name));
        let Some((_, value)) = line.split_once(['=', ':']) else {
            if line.contains("bearer ") && line.split_whitespace().any(|part| part.len() >= 24) {
                return true;
            }
            continue;
        };
        let value = value.trim().trim_matches(['\'', '"', '`', ';', ',']);
        if names_secret
            && value.len() >= 12
            && !value.starts_with(['<', '$', '{'])
            && !["your_", "example", "placeholder", "changeme", "replace_me"]
                .iter()
                .any(|placeholder| value.starts_with(placeholder))
        {
            return true;
        }
        if line.contains("bearer ") && value.len() >= 24 {
            return true;
        }
    }
    false
}

fn normalize_words(text: &str) -> BTreeSet<String> {
    text.split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| part.len() >= 3)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn matches_query(candidate: &Candidate, query: &BTreeSet<String>) -> bool {
    let words = normalize_words(&format!("{} {}", candidate.name, candidate.source));
    !words.is_disjoint(query)
}

fn resolve_role(chart: &Team, selector: &str) -> Result<String> {
    let role = chart
        .roles
        .iter()
        .find(|role| role.slug == selector || role.name.eq_ignore_ascii_case(selector.trim()))
        .with_context(|| format!("unknown role {selector:?}"))?;
    Ok(role.slug.clone())
}

fn make_recommendations(
    candidates: &[Candidate],
    chart: &Team,
    role_filter: Option<&str>,
    dismissed: &BTreeSet<String>,
) -> Vec<Recommendation> {
    let roles = chart
        .roles
        .iter()
        .filter(|role| role_filter.is_none_or(|filter| role.slug == filter))
        .collect::<Vec<_>>();
    candidates
        .iter()
        .filter(|candidate| !dismissed.contains(&candidate.id))
        .filter_map(|candidate| {
            let candidate_words =
                normalize_words(&format!("{} {}", candidate.name, candidate.source));
            let best_score = roles
                .iter()
                .map(|role| {
                    let role_words = normalize_words(&format!(
                        "{} {} {}",
                        role.slug, role.name, role.instructions
                    ));
                    candidate_words.intersection(&role_words).count()
                })
                .max()
                .unwrap_or_default();
            let selected = if best_score == 0 {
                roles
                    .iter()
                    .find(|role| role.reports_to.is_none())
                    .copied()
                    .or_else(|| roles.first().copied())
            } else {
                roles.iter().copied().find(|role| {
                    let role_words = normalize_words(&format!(
                        "{} {} {}",
                        role.slug, role.name, role.instructions
                    ));
                    candidate_words.intersection(&role_words).count() == best_score
                })
            }?;
            let roles = vec![selected.slug.clone()];
            let seed = format!("{}:{}", candidate.id, roles.join(","));
            let digest = Sha256::digest(seed.as_bytes());
            Some(Recommendation {
                id: format!("rec_{}", &format!("{digest:x}")[..16]),
                candidate_id: candidate.id.clone(),
                roles,
                reason: if best_score == 0 {
                    "No role keywords matched; assigned to the project lead for review.".into()
                } else {
                    format!("Matched {best_score} local skill keywords to the role.")
                },
                status: Status::Pending,
            })
        })
        .collect()
}

fn capabilities(
    app: &App,
    project: &Project,
    chart: &Team,
    command: CapabilityCommand,
    format: Format,
) -> Result<()> {
    let mut capabilities = load_capabilities(app, project)?;
    match command {
        CapabilityCommand::Review => {
            let installations = capabilities
                .installations
                .iter()
                .map(|installation| {
                    json!({
                        "id": installation.id,
                        "recommendation": installation.recommendation_id,
                        "candidate": installation.candidate_id,
                        "skill": installation.skill_id,
                        "undone": installation.undone,
                    })
                })
                .collect::<Vec<_>>();
            output(
                format,
                &json!({
                    "candidates": capabilities.candidates,
                    "recommendations": capabilities.recommendations,
                    "installations": installations,
                    "dismissed_candidates": capabilities.dismissed_candidates,
                }),
            )?;
        }
        CapabilityCommand::Apply {
            recommendation,
            roles,
            yes,
        } => {
            ensure!(yes, "use --yes to install this local skill");
            let index = capabilities
                .recommendations
                .iter()
                .position(|item| item.id == recommendation)
                .context("unknown recommendation. Run team chart recommend again")?;
            ensure!(
                capabilities.recommendations[index].status == Status::Pending,
                "recommendation is not pending"
            );
            let rec = capabilities.recommendations[index].clone();
            let candidate = capabilities
                .candidates
                .iter()
                .find(|candidate| candidate.id == rec.candidate_id)
                .context("candidate is absent from the latest scan. Run team chart discover")?
                .clone();
            let selected = if roles.is_empty() {
                rec.roles.clone()
            } else {
                roles
                    .iter()
                    .map(|role| resolve_role(chart, role))
                    .collect::<Result<Vec<_>>>()?
            };
            ensure!(
                !selected.is_empty(),
                "select at least one role for this skill"
            );
            let selected = selected
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            capabilities.next_installation =
                capabilities.next_installation.saturating_add(1).max(1);
            let installation_id = format!("install_{}", capabilities.next_installation);
            let installation =
                install_candidate(app, project, &candidate, &rec, selected, installation_id)?;
            capabilities.recommendations[index].status = Status::Applied;
            capabilities.installations.push(installation.clone());
            if let Err(error) = save_capabilities(app, project, &capabilities) {
                rollback_install(app, project, &installation)?;
                return Err(error);
            }
            output(
                format,
                &json!({
                    "installed": installation.skill_id,
                    "candidate": installation.candidate_id,
                    "roles": installation.applied.roles,
                    "undo_id": installation.id,
                    "executed_code": false,
                }),
            )?;
        }
        CapabilityCommand::Undo { installation, yes } => {
            ensure!(yes, "use --yes to undo this skill install");
            let (recommendation_id, record) = {
                let record = capabilities
                    .installations
                    .iter_mut()
                    .find(|item| item.id == installation)
                    .context("unknown installation")?;
                ensure!(!record.undone, "installation is already undone");
                undo_install(app, project, record)?;
                (record.recommendation_id.clone(), record.clone())
            };
            for recommendation in &mut capabilities.recommendations {
                if recommendation.id == recommendation_id {
                    recommendation.status = Status::Undone;
                }
            }
            if let Err(error) = save_capabilities(app, project, &capabilities) {
                restore_install(app, project, &record)?;
                return Err(error);
            }
            output(format, &json!({"undone": installation}))?;
        }
        CapabilityCommand::Dismiss { id, candidate } => {
            if candidate {
                ensure!(
                    capabilities.candidates.iter().any(|item| item.id == id),
                    "unknown candidate"
                );
                capabilities.dismissed_candidates.insert(id.clone());
                for recommendation in &mut capabilities.recommendations {
                    if recommendation.candidate_id == id && recommendation.status == Status::Pending
                    {
                        recommendation.status = Status::Dismissed;
                    }
                }
            } else {
                let recommendation = capabilities
                    .recommendations
                    .iter_mut()
                    .find(|item| item.id == id)
                    .context("unknown recommendation")?;
                ensure!(
                    recommendation.status == Status::Pending,
                    "recommendation is not pending"
                );
                recommendation.status = Status::Dismissed;
            }
            save_capabilities(app, project, &capabilities)?;
            output(format, &json!({"dismissed": id}))?;
        }
        CapabilityCommand::Restore { candidate } => {
            ensure!(
                capabilities.dismissed_candidates.remove(&candidate)
                    || capabilities
                        .recommendations
                        .iter()
                        .any(|item| item.candidate_id == candidate
                            && item.status == Status::Dismissed),
                "candidate is not dismissed"
            );
            for recommendation in &mut capabilities.recommendations {
                if recommendation.candidate_id == candidate
                    && recommendation.status == Status::Dismissed
                {
                    recommendation.status = Status::Pending;
                }
            }
            save_capabilities(app, project, &capabilities)?;
            output(format, &json!({"restored": candidate}))?;
        }
    }
    Ok(())
}

fn install_candidate(
    app: &App,
    project: &Project,
    candidate: &Candidate,
    recommendation: &Recommendation,
    roles: Vec<String>,
    installation_id: String,
) -> Result<Installation> {
    let project_root = project.path.canonicalize()?;
    let source_dir = candidate_directory(&project_root, &candidate.source)?;
    let raw = read_regular_bounded(&source_dir.join("SKILL.md"), MAX_SKILL_PREVIEW_BYTES)?
        .context("skill source is missing or too large")?;
    ensure!(
        format!("{:x}", Sha256::digest(&raw)) == candidate.content_hash,
        "skill source changed since discovery. Run team chart discover again"
    );
    let text = std::str::from_utf8(&raw).context("skill instructions are not UTF-8")?;
    ensure!(
        !contains_credential_like_value(text),
        "skill source contains a credential-like value; remove it before import"
    );
    let staging = tempfile::tempdir()?;
    let staged_file = staging.path().join("SKILL.md");
    fs::write(&staged_file, raw)?;
    let mut staged_store = crate::skills::SkillStore::open(staging.path(), Some("staged"))?;
    let imported = staged_store.import_markdown(&staged_file)?;
    let mut skill = imported;
    skill.roles = roles;

    let mut store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id))?;
    let previous = store
        .get(&skill.id)
        .cloned()
        .or_else(|| store.get(&skill.name).cloned());
    if let Some(existing) = &previous {
        skill.id.clone_from(&existing.id);
        skill.enabled = existing.enabled;
        store.update(skill.clone())?;
    } else {
        skill = store.import_prepared(skill)?;
    }
    Ok(Installation {
        id: installation_id,
        recommendation_id: recommendation.id.clone(),
        candidate_id: candidate.id.clone(),
        skill_id: skill.id.clone(),
        previous,
        applied: skill,
        undone: false,
    })
}

fn candidate_directory(project_root: &Path, source: &str) -> Result<PathBuf> {
    ensure!(
        SKILL_ROOTS.iter().any(|root| source
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'))),
        "candidate source is outside the local skill roots"
    );
    safe_project_directory(project_root, source)?.context("skill source folder is missing")
}

fn undo_install(app: &App, project: &Project, installation: &mut Installation) -> Result<()> {
    let mut store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id))?;
    let current = store
        .get(&installation.skill_id)
        .cloned()
        .context("installed skill is missing")?;
    ensure!(
        current == installation.applied,
        "skill changed after installation; refusing to overwrite it"
    );
    if let Some(previous) = &installation.previous {
        store.update(previous.clone())?;
    } else {
        store.remove(&installation.skill_id)?;
    }
    installation.undone = true;
    Ok(())
}

fn rollback_install(app: &App, project: &Project, installation: &Installation) -> Result<()> {
    let mut store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id))?;
    let current = store
        .get(&installation.skill_id)
        .cloned()
        .context("installed skill is missing during rollback")?;
    ensure!(
        current == installation.applied,
        "skill changed during install rollback"
    );
    if let Some(previous) = &installation.previous {
        store.update(previous.clone())?;
    } else {
        store.remove(&installation.skill_id)?;
    }
    Ok(())
}

fn restore_install(app: &App, project: &Project, installation: &Installation) -> Result<()> {
    let mut store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id))?;
    let current = store.get(&installation.skill_id).cloned();
    if let Some(previous) = &installation.previous {
        ensure!(
            current.as_ref() == Some(previous),
            "skill changed during undo rollback"
        );
        store.update(installation.applied.clone())?;
    } else {
        ensure!(current.is_none(), "skill changed during undo rollback");
        store.import_prepared(installation.applied.clone())?;
    }
    Ok(())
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
    app.use_connection(&mut options, project.settings.connection.as_deref(), None)?;
    let key = options.key()?;
    let model = Model::with_protocol(
        &options.base_url,
        options.model,
        options.effort,
        key,
        options.protocol,
    )?;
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
        serde_json::from_str(raw).context("model did not return a valid team chart")?;
    chart.validate()?;
    Ok(chart)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::{Role, Team};
    use std::os::unix::fs::PermissionsExt;

    fn sample_skill(root: &Path, folder: &str, name: &str) {
        let dir = root.join(".agents/skills").join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Local review guidance\n---\n\nInspect code changes carefully.\n"),
        )
        .unwrap();
    }

    fn test_app() -> (tempfile::TempDir, tempfile::TempDir, App, Project) {
        let data = tempfile::tempdir().unwrap();
        let state_dir = data.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let project_root = tempfile::tempdir().unwrap();
        let app = App::open(Some(state_dir)).unwrap();
        let project = app
            .projects
            .add(project_root.path(), Some("Org Test"))
            .unwrap();
        (data, project_root, app, project)
    }

    fn test_chart() -> Team {
        let mut lead = Role::new("assistant", "Assistant");
        lead.reports_to = None;
        let mut reviewer = Role::new("code-reviewer", "Code Reviewer");
        reviewer.reports_to = Some("assistant".into());
        Team {
            roles: vec![lead, reviewer],
        }
    }

    #[test]
    fn discovery_is_sorted_bounded_to_local_skill_roots_and_deterministic() {
        let root = tempfile::tempdir().unwrap();
        sample_skill(root.path(), "z-review", "Code Review");
        sample_skill(root.path(), "a-review", "Review Notes");
        let first = scan_candidates(root.path()).unwrap();
        let second = scan_candidates(root.path()).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].source, ".agents/skills/a-review");
        assert_eq!(
            first.iter().map(|row| &row.id).collect::<Vec<_>>(),
            second.iter().map(|row| &row.id).collect::<Vec<_>>()
        );
        assert!(first.iter().all(|row| row.content_hash.len() == 64));
    }

    #[test]
    fn discovery_skips_symlinked_skill_folders() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        sample_skill(outside.path(), "external", "External Review");
        let skills = root.path().join(".agents/skills");
        fs::create_dir_all(&skills).unwrap();
        symlink(
            outside.path().join(".agents/skills/external"),
            skills.join("external"),
        )
        .unwrap();
        assert!(scan_candidates(root.path()).unwrap().is_empty());
    }

    #[test]
    fn discovery_skips_skill_text_that_contains_credential_like_values() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".codex/skills/local-secret");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: Local Helper\n---\nOPENAI_API_KEY=sk-test_fixture\n",
        )
        .unwrap();
        assert!(scan_candidates(root.path()).unwrap().is_empty());
    }

    #[test]
    fn recommendations_use_local_keyword_overlap_and_choose_one_role() {
        let chart = test_chart();
        let candidate = Candidate {
            id: "cap_123".into(),
            source: ".agents/skills/code-review".into(),
            name: "Code Review".into(),
            content_hash: "a".repeat(64),
        };
        let recs = make_recommendations(&[candidate], &chart, None, &BTreeSet::new());
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].roles, ["code-reviewer"]);
        assert_eq!(recs[0].status, Status::Pending);
        assert!(recs[0].reason.contains("Matched"));
    }

    #[test]
    fn install_and_undo_use_the_existing_skill_store_without_running_code() {
        let (_data, project_root, app, project) = test_app();
        sample_skill(project_root.path(), "code-review", "Code Review");
        let candidate = scan_candidates(project_root.path()).unwrap().remove(0);
        let recommendation = Recommendation {
            id: "rec_1".into(),
            candidate_id: candidate.id.clone(),
            roles: vec!["code-reviewer".into()],
            reason: "local keyword match".into(),
            status: Status::Pending,
        };
        let installation = install_candidate(
            &app,
            &project,
            &candidate,
            &recommendation,
            vec!["code-reviewer".into()],
            "install_1".into(),
        )
        .unwrap();
        assert_eq!(installation.applied.roles, ["code-reviewer"]);
        assert!(!installation.applied.body.is_empty());

        let store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id)).unwrap();
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0], installation.applied);

        let mut record = installation;
        undo_install(&app, &project, &mut record).unwrap();
        assert!(record.undone);
        let store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id)).unwrap();
        assert!(store.list().is_empty());
    }

    #[test]
    fn install_rejects_changed_source_and_undo_preserves_later_edits() {
        let (_data, project_root, app, project) = test_app();
        sample_skill(project_root.path(), "code-review", "Code Review");
        let candidate = scan_candidates(project_root.path()).unwrap().remove(0);
        let recommendation = Recommendation {
            id: "rec_1".into(),
            candidate_id: candidate.id.clone(),
            roles: vec!["code-reviewer".into()],
            reason: "local keyword match".into(),
            status: Status::Pending,
        };
        fs::write(
            project_root
                .path()
                .join(".agents/skills/code-review/SKILL.md"),
            "---\nname: Code Review\n---\nChanged after discovery.\n",
        )
        .unwrap();
        assert!(
            install_candidate(
                &app,
                &project,
                &candidate,
                &recommendation,
                vec!["code-reviewer".into()],
                "install_1".into(),
            )
            .is_err()
        );

        sample_skill(project_root.path(), "code-review", "Code Review");
        let candidate = scan_candidates(project_root.path()).unwrap().remove(0);
        let mut installation = install_candidate(
            &app,
            &project,
            &candidate,
            &recommendation,
            vec!["code-reviewer".into()],
            "install_2".into(),
        )
        .unwrap();
        let mut store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id)).unwrap();
        let mut changed = store.get(&installation.skill_id).unwrap().clone();
        changed.body.push_str("\nUser edit.");
        store.update(changed.clone()).unwrap();
        assert!(undo_install(&app, &project, &mut installation).is_err());
        let store = crate::skills::SkillStore::open(&app.data_dir, Some(&project.id)).unwrap();
        assert_eq!(store.get(&installation.skill_id).unwrap(), &changed);
    }
}
