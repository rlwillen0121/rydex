//! Small native skill registry: per-project and global
//! library skills, stored privately under `data/skills/<scope>/registry.json`.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::state;

/// Imported markdown is bounded so a large file cannot flood the registry.
const MAX_IMPORT_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 100 * 1024;
const MAX_SKILLS: usize = 100;
const MAX_FILES: usize = 50;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_TOTAL_FILE_BYTES: usize = 1024 * 1024;
const MAX_FOLDER_DEPTH: usize = 4;
const MAX_FOLDER_ENTRIES: usize = 5000;

/// A text resource stored with a skill. Paths are relative to the skill folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub roles: Vec<String>,
    pub enabled: bool,
    /// Extra files installed with the skill. Missing in older registries.
    #[serde(default)]
    pub files: Vec<SkillFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluationFinding {
    pub kind: String,
    pub severity: String,
    pub skill_ids: Vec<String>,
    pub title: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluationReport {
    pub evaluated_skills: usize,
    pub checks: Vec<String>,
    pub findings: Vec<EvaluationFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillAssistMatch {
    pub id: String,
    pub name: String,
    pub description: String,
    pub score: usize,
    pub roles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillAssistReport {
    pub goal: String,
    pub matches: Vec<SkillAssistMatch>,
    pub note: String,
}

pub struct SkillStore {
    path: PathBuf,
    skills: Vec<Skill>,
}

/// Normalize a name into a consistent slug: lowercase, non-alphanumeric runs
/// collapse to a single `-`, no leading or trailing `-`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    out
}

struct ParsedMarkdown {
    name: String,
    description: String,
    body: String,
    roles: Vec<String>,
    had_frontmatter: bool,
    had_name: bool,
    had_description: bool,
}

fn parse_markdown(
    raw: &str,
    fallback_name: &str,
    fallback_description: &str,
) -> Result<ParsedMarkdown> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut name = fallback_name.trim().to_string();
    let mut description = fallback_description.trim().to_string();
    let mut roles = Vec::new();
    let mut had_name = false;
    let mut had_description = false;
    let had_frontmatter = normalized.starts_with("---\n");
    let body = if let Some(rest) = normalized.strip_prefix("---\n") {
        let (frontmatter, body) = rest
            .split_once("\n---\n")
            .or_else(|| rest.strip_suffix("\n---").map(|front| (front, "")))
            .context("SKILL.md frontmatter is missing its closing ---")?;
        for line in frontmatter.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = yaml_scalar(value.trim());
            match key.as_str() {
                "name" if !value.is_empty() => {
                    name = value;
                    had_name = true;
                }
                "description" => {
                    description = value;
                    had_description = true;
                }
                "roles" => {
                    roles = value
                        .split(',')
                        .map(str::trim)
                        .filter(|role| !role.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                _ => {}
            }
        }
        body.trim_start_matches('\n').to_string()
    } else {
        normalized
    };
    ensure!(!name.trim().is_empty(), "skill name is empty");
    Ok(ParsedMarkdown {
        name,
        description,
        body,
        roles,
        had_frontmatter,
        had_name,
        had_description,
    })
}

fn yaml_scalar(value: &str) -> String {
    if let Ok(decoded) = serde_json::from_str::<String>(value) {
        return decoded;
    }
    if value.len() >= 2
        && ((value.starts_with('\'') && value.ends_with('\''))
            || (value.starts_with('"') && value.ends_with('"')))
    {
        return value[1..value.len() - 1].to_string();
    }
    value.to_string()
}

fn validate_portable_metadata(parsed: &ParsedMarkdown) -> Result<()> {
    ensure!(
        parsed.had_frontmatter && parsed.had_name,
        "SKILL.md needs a name in YAML frontmatter"
    );
    ensure!(
        parsed.had_description,
        "SKILL.md needs a description in YAML frontmatter"
    );
    ensure!(
        parsed.name.len() <= 64
            && !parsed.name.is_empty()
            && parsed
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !parsed.name.contains("anthropic")
            && !parsed.name.contains("claude"),
        "skill name must use lowercase letters, digits and hyphens without provider names"
    );
    ensure!(
        !parsed.description.trim().is_empty()
            && parsed.description.chars().count() <= 1024
            && !parsed.description.contains(['<', '>']),
        "skill description must be 1-1024 characters and cannot contain < or >"
    );
    Ok(())
}

fn compose_skill_markdown(name: &str, description: &str, body: &str) -> String {
    let quoted = serde_json::to_string(description).unwrap_or_else(|_| "\"\"".into());
    let normalized_body = body.replace("\r\n", "\n").replace('\r', "\n");
    format!(
        "---\nname: {name}\ndescription: {quoted}\n---\n\n{}{}",
        normalized_body,
        if normalized_body.ends_with('\n') {
            ""
        } else {
            "\n"
        }
    )
}

fn validate_skill_files(files: &[SkillFile]) -> Result<()> {
    ensure!(
        files.len() <= MAX_FILES,
        "a skill can contain at most {MAX_FILES} files"
    );
    let mut paths = HashSet::new();
    let mut total = 0usize;
    for file in files {
        let path = file.path.as_str();
        ensure!(
            !path.is_empty()
                && path.len() <= 200
                && !path.starts_with('/')
                && !path.contains('\\')
                && !path.contains('\0')
                && !path.starts_with('~')
                && !path.starts_with("//")
                && !path.as_bytes().get(1).is_some_and(|byte| *byte == b':'),
            "skill file path is not safe: {path:?}"
        );
        let parts: Vec<_> = path.split('/').collect();
        ensure!(
            parts
                .iter()
                .all(|part| !part.is_empty() && *part != "." && *part != ".."),
            "skill file path must not traverse: {path:?}"
        );
        ensure!(
            parts.len().saturating_sub(1) <= MAX_FOLDER_DEPTH,
            "skill file path is nested deeper than {MAX_FOLDER_DEPTH} folders"
        );
        for part in &parts {
            let lower = part.to_ascii_lowercase();
            ensure!(lower != ".git", "skill files cannot contain git internals");
            ensure!(
                !part.contains(':')
                    && !part.ends_with('.')
                    && !part.ends_with(' ')
                    && !part.chars().any(|c| "<>\"|?*".contains(c)),
                "skill file path is not portable: {path:?}"
            );
            let stem = lower.split('.').next().unwrap_or("");
            ensure!(
                !matches!(
                    stem,
                    "con"
                        | "prn"
                        | "aux"
                        | "nul"
                        | "com1"
                        | "com2"
                        | "com3"
                        | "com4"
                        | "com5"
                        | "com6"
                        | "com7"
                        | "com8"
                        | "com9"
                        | "lpt1"
                        | "lpt2"
                        | "lpt3"
                        | "lpt4"
                        | "lpt5"
                        | "lpt6"
                        | "lpt7"
                        | "lpt8"
                        | "lpt9"
                ),
                "skill file path uses a reserved name: {path:?}"
            );
        }
        ensure!(
            paths.insert(path.to_ascii_lowercase()),
            "duplicate skill file path: {path}"
        );
        ensure!(!file.text.contains('\0'), "skill file {path:?} is not text");
        let bytes = file.text.len();
        ensure!(
            bytes <= MAX_FILE_BYTES,
            "skill file {path:?} exceeds {} KiB",
            MAX_FILE_BYTES / 1024
        );
        total += bytes;
        ensure!(
            total <= MAX_TOTAL_FILE_BYTES,
            "skill files exceed {} MiB",
            MAX_TOTAL_FILE_BYTES / 1024 / 1024
        );
    }
    Ok(())
}

fn collect_skill_files(
    root: &Path,
    directory: &Path,
    depth: usize,
    visited: &mut usize,
    total: &mut usize,
    files: &mut Vec<SkillFile>,
) -> Result<()> {
    let mut entries = std::fs::read_dir(directory)
        .with_context(|| format!("read skill folder {}", directory.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        *visited += 1;
        ensure!(
            *visited <= MAX_FOLDER_ENTRIES,
            "skill folder has more than {MAX_FOLDER_ENTRIES} entries"
        );
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("stat skill path {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink(),
            "skill folders cannot contain symlinks: {}",
            path.display()
        );
        if meta.is_dir() {
            ensure!(
                depth < MAX_FOLDER_DEPTH,
                "skill folders cannot be nested deeper than {MAX_FOLDER_DEPTH} levels"
            );
            collect_skill_files(root, &path, depth + 1, visited, total, files)?;
            continue;
        }
        ensure!(
            meta.is_file(),
            "skill entries must be regular files: {}",
            path.display()
        );
        ensure!(
            files.len() < MAX_FILES,
            "a skill can contain at most {MAX_FILES} files"
        );
        ensure!(
            meta.len() <= MAX_FILE_BYTES as u64,
            "skill file {} exceeds {} KiB",
            path.display(),
            MAX_FILE_BYTES / 1024
        );
        let mut raw = Vec::new();
        std::fs::File::open(&path)
            .with_context(|| format!("open skill file {}", path.display()))?
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut raw)?;
        ensure!(
            raw.len() <= MAX_FILE_BYTES,
            "skill file {} exceeds {} KiB",
            path.display(),
            MAX_FILE_BYTES / 1024
        );
        *total += raw.len();
        ensure!(
            *total <= MAX_TOTAL_FILE_BYTES,
            "skill files exceed {} MiB",
            MAX_TOTAL_FILE_BYTES / 1024 / 1024
        );
        let text = String::from_utf8(raw)
            .with_context(|| format!("skill file {} is not UTF-8 text", path.display()))?;
        ensure!(
            !text.contains('\0'),
            "skill file {} is not text",
            path.display()
        );
        let rel = path
            .strip_prefix(root)
            .context("skill path escaped its folder")?;
        let rel = rel
            .to_str()
            .context("skill path is not valid UTF-8")?
            .replace(std::path::MAIN_SEPARATOR, "/");
        files.push(SkillFile { path: rel, text });
    }
    Ok(())
}

fn evaluate_skills(
    skills: &[Skill],
    project_root: &Path,
    role_slugs: &[String],
) -> EvaluationReport {
    let mut findings = Vec::new();
    for skill in skills {
        if let Some(reason) = vague_description_reason(&skill.description) {
            findings.push(EvaluationFinding {
                kind: "vagueDescription".into(), severity: "warning".into(),
                skill_ids: vec![skill.id.clone()], title: format!("{} has a vague description", skill.name),
                detail: format!("The description is too thin for an agent to know when to load the skill ({reason}). Say what it does and when to use it."), evidence: Vec::new(),
            });
        }
        if skill.enabled
            && !skill.roles.is_empty()
            && !skill.roles.iter().any(|role| role_slugs.contains(role))
        {
            findings.push(EvaluationFinding {
                kind: "neverGranted".into(),
                severity: "info".into(),
                skill_ids: vec![skill.id.clone()],
                title: format!("{} is not assigned to a current role", skill.name),
                detail:
                    "No role in this project can load the skill. Assign it to a role or remove it."
                        .into(),
                evidence: skill.roles.clone(),
            });
        }
        let missing = referenced_paths(&skill.body, &skill.files)
            .into_iter()
            .filter(|relative| !project_root.join(relative).exists())
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            findings.push(EvaluationFinding {
                kind: "stale".into(),
                severity: "warning".into(),
                skill_ids: vec![skill.id.clone()],
                title: format!(
                    "{} mentions {} missing {}",
                    skill.name,
                    missing.len(),
                    if missing.len() == 1 { "path" } else { "paths" }
                ),
                detail: "Skill instructions refer to paths that are not in the project any more."
                    .into(),
                evidence: missing,
            });
        }
    }
    let tokens: Vec<_> = skills
        .iter()
        .map(|skill| token_set(&skill.description))
        .collect();
    for left in 0..skills.len() {
        for right in left + 1..skills.len() {
            let similarity = jaccard(&tokens[left], &tokens[right]);
            if similarity >= 0.6 {
                findings.push(EvaluationFinding {
                    kind: "overlap".into(), severity: "info".into(),
                    skill_ids: vec![skills[left].id.clone(), skills[right].id.clone()],
                    title: format!("{} and {} overlap", skills[left].name, skills[right].name),
                    detail: "Their descriptions are very alike, so agents may load the wrong one. Merge them or sharpen the difference.".into(),
                    evidence: vec![format!("similarity={similarity:.2}")],
                });
            }
        }
    }
    EvaluationReport {
        evaluated_skills: skills.len(),
        checks: vec![
            "vagueDescription".into(),
            "neverGranted".into(),
            "stale".into(),
            "overlap".into(),
        ],
        findings,
    }
}

fn vague_description_reason(description: &str) -> Option<String> {
    const STOP: &str = "a an the and or but of to in on for with at by from as is are was were be been it its this that these those you your we our they them their i me my can could should would will may might do does did done not no if then than so such into onto over under up down out about any all also just only more most other some each every which who whom what where how why there here has have had having use used using when whenever";
    const GENERIC: &str = "helper helpers utility utilities stuff various misc miscellaneous things thing general common tasks task tool tools etc work help";
    let desc = description.trim();
    let words: Vec<_> = desc
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if desc.chars().count() < 40 {
        return Some(format!("only {} characters", desc.chars().count()));
    }
    if words.len() < 6 {
        return Some(format!("only {} words", words.len()));
    }
    let stop: HashSet<_> = STOP.split_whitespace().collect();
    let generic: HashSet<_> = GENERIC.split_whitespace().collect();
    let meaningful: HashSet<String> = desc
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1 && !stop.contains(word))
        .map(str::to_string)
        .collect();
    let generic_count = meaningful
        .iter()
        .filter(|word| generic.contains(word.as_str()))
        .count();
    if generic_count == meaningful.len() {
        return Some("only generic words".into());
    }
    let trigger = [
        "when", "whenever", "use", "used", "using", "if", "before", "after", "while", "during",
        "once",
    ];
    let description_words: HashSet<String> = desc
        .to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_string)
        .collect();
    if !meaningful.is_empty()
        && generic_count * 2 >= meaningful.len()
        && !trigger.iter().any(|word| description_words.contains(*word))
    {
        return Some("mostly generic words and no cue for when to use it".into());
    }
    None
}

fn token_set(text: &str) -> HashSet<String> {
    const STOP: &str = "a an the and or but of to in on for with at by from as is are was were be been it its this that these those you your we our they them their i me my can could should would will may might do does did done not no if then than so such into onto over under up down out about any all also just only more most other some each every which who whom what where how why there here has have had having use used using when whenever";
    let stop: HashSet<_> = STOP.split_whitespace().collect();
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1 && !stop.contains(word))
        .map(str::to_string)
        .collect()
}

fn jaccard(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let intersection = left.intersection(right).count();
    intersection as f64 / (left.len() + right.len() - intersection) as f64
}

fn referenced_paths(body: &str, files: &[SkillFile]) -> Vec<String> {
    let own: HashSet<_> = files
        .iter()
        .map(|file| file.path.to_ascii_lowercase())
        .collect();
    let mut paths = BTreeMap::new();
    for token in body.split_whitespace() {
        let candidate = token
            .trim_matches(|c: char| "`'\"()[]{}<>.,;:!?".contains(c))
            .trim_start_matches("./")
            .split(['#', '?'])
            .next()
            .unwrap_or("");
        if candidate.len() > 200
            || !candidate.contains('/')
            || candidate.contains("//")
            || candidate.contains("://")
            || candidate.starts_with('/')
            || candidate.starts_with('~')
            || candidate.contains('\\')
            || candidate.as_bytes().get(1) == Some(&b':')
            || candidate.chars().any(|c| "*?$|{}<>".contains(c))
        {
            continue;
        }
        let parts: Vec<_> = candidate.split('/').collect();
        if parts.len() < 2
            || parts
                .iter()
                .any(|part| part.is_empty() || *part == "." || *part == "..")
        {
            continue;
        }
        let domain = parts[0];
        if domain.contains('.')
            && domain
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            continue;
        }
        if !parts.last().is_some_and(|last| {
            last.rsplit_once('.').is_some_and(|(_, ext)| {
                !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        }) {
            continue;
        }
        if own.contains(&candidate.to_ascii_lowercase()) {
            continue;
        }
        paths.insert(candidate.to_string(), ());
        if paths.len() >= 50 {
            break;
        }
    }
    paths.into_keys().collect()
}

impl SkillStore {
    /// `project` selects a per-project registry; `None` opens the global one.
    pub fn open(data: &Path, project: Option<&str>) -> Result<Self> {
        let scope = match project {
            Some(project) => {
                let s = slug(project);
                ensure!(!s.is_empty(), "project name must contain letters or digits");
                s
            }
            None => "global".to_string(),
        };
        let dir = data.join("skills").join(scope);
        state::private_dir(&dir)?;
        let path = dir.join("registry.json");
        let skills = if path.exists() {
            state::read(&path)?
        } else {
            Vec::new()
        };
        Ok(Self { path, skills })
    }

    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    /// Selector: exact id, slug of id, or case-insensitive name.
    pub fn get(&self, selector: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| {
            s.id == selector
                || s.id == slug(selector)
                || s.name.eq_ignore_ascii_case(selector.trim())
        })
    }

    pub fn create(
        &mut self,
        name: &str,
        description: &str,
        body: &str,
        roles: Vec<String>,
    ) -> Result<Skill> {
        ensure!(!name.trim().is_empty(), "skill name is empty");
        ensure!(
            body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        ensure!(
            self.skills.len() < MAX_SKILLS,
            "a skill library can hold at most {MAX_SKILLS} skills"
        );
        let skill = Skill {
            id: String::new(),
            name: name.trim().to_string(),
            description: description.trim().to_string(),
            body: body.to_string(),
            roles,
            enabled: true,
            files: Vec::new(),
        };
        self.insert(skill)
    }

    pub fn update(&mut self, skill: Skill) -> Result<()> {
        ensure!(!skill.name.trim().is_empty(), "skill name is empty");
        ensure!(
            valid_skill_id(&skill.id, &skill.name),
            "id must match the skill name"
        );
        validate_skill_files(&skill.files)?;
        ensure!(
            skill.body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        let slot = self
            .skills
            .iter_mut()
            .find(|s| s.id == skill.id)
            .with_context(|| format!("unknown skill {}", skill.id))?;
        *slot = skill;
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> Result<Skill> {
        let index = self
            .skills
            .iter()
            .position(|s| s.id == id)
            .with_context(|| format!("unknown skill {id}"))?;
        let skill = self.skills.remove(index);
        self.save()?;
        Ok(skill)
    }

    /// Parse a markdown file with optional `---` frontmatter (`name`,
    /// `description`, `roles` as a comma-separated list). Content is stored
    /// as inert text; it is never executed.
    pub fn import_markdown(&mut self, path: &Path) -> Result<Skill> {
        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut raw = String::new();
        file.take(MAX_IMPORT_BYTES as u64 + 1)
            .read_to_string(&mut raw)
            .with_context(|| format!("read {}", path.display()))?;
        ensure!(
            raw.len() <= MAX_IMPORT_BYTES,
            "markdown import exceeds {MAX_IMPORT_BYTES} bytes"
        );
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
        let parsed = parse_markdown(&raw, stem, "")?;
        let mut skill = self.create(
            &parsed.name,
            &parsed.description,
            &parsed.body,
            parsed.roles,
        )?;
        skill.files = vec![SkillFile {
            path: "SKILL.md".into(),
            text: raw,
        }];
        self.update(skill.clone())?;
        Ok(skill)
    }

    /// Installs a skill folder as inert, bounded text. Symlinks and git internals
    /// are refused or skipped; no file is executed and paths never leave the folder.
    pub fn import_folder(&mut self, folder: &Path) -> Result<Skill> {
        let meta = std::fs::symlink_metadata(folder)
            .with_context(|| format!("stat {}", folder.display()))?;
        ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "skill path must be a real folder"
        );
        let mut files = Vec::new();
        let mut visited = 0usize;
        let mut total = 0usize;
        collect_skill_files(folder, folder, 0, &mut visited, &mut total, &mut files)?;
        validate_skill_files(&files)?;
        let skill_md = files
            .iter()
            .find(|file| file.path == "SKILL.md")
            .context("skill folder must contain SKILL.md at its root")?;
        let parsed = parse_markdown(
            &skill_md.text,
            folder
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("skill"),
            "",
        )?;
        ensure!(
            parsed.body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        let skill = Skill {
            id: String::new(),
            name: parsed.name,
            description: parsed.description,
            body: parsed.body,
            roles: parsed.roles,
            enabled: true,
            files,
        };
        self.insert(skill)
    }

    pub fn prepare_files(fallback_name: &str, files: Vec<SkillFile>) -> Result<Skill> {
        validate_skill_files(&files)?;
        let skill_md = files
            .iter()
            .find(|file| file.path == "SKILL.md")
            .context("kit skill must contain SKILL.md at its root")?;
        let parsed = parse_markdown(skill_md.text.as_str(), fallback_name, "")?;
        validate_portable_metadata(&parsed)?;
        ensure!(
            parsed.body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        let mut files = files;
        let skill_md = files
            .iter_mut()
            .find(|file| file.path == "SKILL.md")
            .unwrap();
        skill_md.text = compose_skill_markdown(&parsed.name, &parsed.description, &parsed.body);
        Ok(Skill {
            id: String::new(),
            name: parsed.name,
            description: parsed.description,
            body: parsed.body,
            roles: Vec::new(),
            enabled: true,
            files,
        })
    }

    /// Adds a validated imported skill and assigns a collision-free id.
    pub fn import_prepared(&mut self, skill: Skill) -> Result<Skill> {
        self.insert(skill)
    }

    /// Replaces this registry with a previously validated local snapshot.
    /// This is used by explicit kit apply/rollback; it keeps each operation
    /// atomic at the registry file boundary and preserves imported ids.
    pub fn replace_all(&mut self, replacement: Vec<Skill>) -> Result<()> {
        ensure!(
            replacement.len() <= MAX_SKILLS,
            "a skill library can hold at most {MAX_SKILLS} skills"
        );
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for skill in &replacement {
            ensure!(
                valid_skill_id(&skill.id, &skill.name),
                "id must match the skill name"
            );
            ensure!(
                ids.insert(skill.id.clone()),
                "duplicate skill id: {}",
                skill.id
            );
            ensure!(
                names.insert(skill.name.to_ascii_lowercase()),
                "duplicate skill name: {}",
                skill.name
            );
            ensure!(
                skill.body.len() <= MAX_BODY_BYTES,
                "skill instructions exceed {MAX_BODY_BYTES} bytes"
            );
            validate_skill_files(&skill.files)?;
        }
        let previous = std::mem::replace(&mut self.skills, replacement);
        if let Err(error) = self.save() {
            self.skills = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Copy another skill into this registry (project-local mirror of a
    /// global library skill), keeping the original id.
    pub fn link(&mut self, skill: &Skill) -> Result<Skill> {
        ensure!(
            !slug(&skill.name).is_empty() && !skill.id.is_empty(),
            "linked skill has an invalid name or id"
        );
        ensure!(
            self.get(&skill.id).is_none(),
            "skill {} is already linked",
            skill.id
        );
        ensure!(
            self.skills.len() < MAX_SKILLS,
            "a skill library can hold at most {MAX_SKILLS} skills"
        );
        validate_skill_files(&skill.files)?;
        ensure!(
            skill.body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        let copy = skill.clone();
        self.skills.push(copy.clone());
        self.save()?;
        Ok(copy)
    }

    pub fn instructions(&self, role: &str, byte_limit: usize) -> Result<String> {
        let mut instructions = String::new();
        let active: Vec<_> = self
            .skills
            .iter()
            .filter(|skill| {
                skill.enabled
                    && (skill.roles.is_empty() || skill.roles.iter().any(|name| name == role))
            })
            .collect();
        for skill in &active {
            let section = format!("\n\nSkill {}:\n{}", skill.name, skill.body);
            ensure!(
                instructions.len() + section.len() <= byte_limit,
                "active skill instructions exceed {byte_limit} bytes for role {role}"
            );
            instructions.push_str(&section);
        }
        let mut omitted = false;
        for skill in active {
            let mut resources: Vec<_> = skill
                .files
                .iter()
                .filter(|file| file.path != "SKILL.md")
                .collect();
            resources.sort_by(|a, b| a.path.cmp(&b.path));
            for file in resources {
                let section = format!("\n\nSkill resource {}:\n{}", file.path, file.text);
                if instructions.len() + section.len() <= byte_limit {
                    instructions.push_str(&section);
                } else {
                    omitted = true;
                    let marker = format!(
                        "\n\nAdditional skill resources were omitted because they exceed the {byte_limit}-byte instruction limit."
                    );
                    if instructions.len() + marker.len() <= byte_limit {
                        instructions.push_str(&marker);
                    }
                    break;
                }
            }
            if omitted {
                break;
            }
        }
        Ok(instructions)
    }

    /// Deterministic quality checks that need no model call or runtime SDK.
    pub fn evaluate(&self, project_root: &Path, role_slugs: &[String]) -> EvaluationReport {
        evaluate_skills(&self.skills, project_root, role_slugs)
    }

    /// Locally ranks enabled skills against a short task goal. This is a
    /// deterministic helper, with no provider call or automatic mutation.
    pub fn assist(&self, goal: &str, limit: usize) -> Result<SkillAssistReport> {
        ensure!(
            !goal.trim().is_empty() && goal.trim().len() <= 1000,
            "goal must be 1-1000 non-space characters"
        );
        ensure!((1..=10).contains(&limit), "match limit must be 1-10");
        let terms = assist_terms(goal);
        let mut matches = self
            .skills
            .iter()
            .filter(|skill| skill.enabled)
            .filter_map(|skill| {
                let name = assist_terms(&skill.name);
                let description = assist_terms(&skill.description);
                let body = assist_terms(&skill.body);
                let score = terms
                    .iter()
                    .map(|term| {
                        usize::from(name.contains(term)) * 4
                            + usize::from(description.contains(term)) * 2
                            + usize::from(body.contains(term))
                    })
                    .sum::<usize>();
                (score > 0).then(|| SkillAssistMatch {
                    id: skill.id.clone(),
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    score,
                    roles: skill.roles.clone(),
                })
            })
            .collect::<Vec<_>>();
        matches.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        matches.truncate(limit);
        let note = if matches.is_empty() {
            "No enabled skill matched those terms.".to_string()
        } else {
            "Review these matches, then link or assign a skill explicitly if it fits.".to_string()
        };
        Ok(SkillAssistReport {
            goal: goal.trim().to_string(),
            matches,
            note,
        })
    }

    /// Assign a unique id from the normalized name, then persist.
    fn insert(&mut self, mut skill: Skill) -> Result<Skill> {
        let base = slug(&skill.name);
        ensure!(
            !base.is_empty(),
            "skill name must contain letters or digits"
        );
        ensure!(
            self.skills.len() < MAX_SKILLS,
            "a skill library can hold at most {MAX_SKILLS} skills"
        );
        validate_skill_files(&skill.files)?;
        ensure!(
            skill.body.len() <= MAX_BODY_BYTES,
            "skill instructions exceed {MAX_BODY_BYTES} bytes"
        );
        let mut id = base.clone();
        for n in 2u32.. {
            if self.skills.iter().any(|s| s.id == id) {
                id = format!("{base}-{n}");
            } else {
                break;
            }
        }
        skill.id = id;
        self.skills.push(skill.clone());
        self.save()?;
        Ok(skill)
    }

    fn save(&self) -> Result<()> {
        state::write(&self.path, &self.skills, false)
    }
}

fn assist_terms(text: &str) -> HashSet<String> {
    const STOP: &str = "a an and are as at be by can for from how i in is it of on or the this to we when with work use using";
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|term| term.len() >= 2 && !STOP.split_whitespace().any(|stop| stop == *term))
        .map(str::to_string)
        .collect()
}

fn valid_skill_id(id: &str, name: &str) -> bool {
    let base = slug(name);
    if base.is_empty() {
        return false;
    }
    if id == base {
        return true;
    }
    id.strip_prefix(&format!("{base}-"))
        .and_then(|suffix| suffix.parse::<u32>().ok())
        .is_some_and(|number| number >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SkillStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        (dir, store)
    }

    #[test]
    fn slug_normalizes_consistently() {
        assert_eq!(slug("Rust  Style!"), "rust-style");
        assert_eq!(slug("  --API-- Docs--  "), "api-docs");
        assert_eq!(slug("!!!"), "");
    }

    #[test]
    fn crud_and_persistence_roundtrip() {
        let (dir, mut store) = store();
        let skill = store
            .create(
                "Release Notes",
                "Draft release notes",
                "body one",
                vec!["writer".into()],
            )
            .unwrap();
        assert_eq!(skill.id, "release-notes");
        assert_eq!(store.list().len(), 1);
        assert!(store.get("release-notes").is_some());
        assert!(store.get("RELEASE NOTES").is_some());
        store.create("release notes", "", "", vec![]).unwrap();
        assert_eq!(store.get("release-notes-2").unwrap().id, "release-notes-2");
        let mut updated = store.get("release-notes").unwrap().clone();
        updated.description = "updated".into();
        updated.enabled = false;
        store.update(updated).unwrap();
        assert!(!store.get("release-notes").unwrap().enabled);
        store.remove("release-notes").unwrap();
        assert!(store.get("release-notes-2").is_some());
        drop(store);
        let reopened = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        assert_eq!(reopened.list().len(), 1);
        // Project scope is isolated from the global library.
        let global = SkillStore::open(dir.path(), None).unwrap();
        assert!(global.list().is_empty());
    }

    #[test]
    fn create_rejects_invalid_names() {
        let (_dir, mut store) = store();
        assert!(store.create("  ", "d", "b", vec![]).is_err());
        assert!(store.create("!!!", "d", "b", vec![]).is_err());
    }

    #[test]
    fn import_markdown_parses_frontmatter_without_executing() {
        let (dir, mut store) = store();
        let md = dir.path().join("Triage Runbook.md");
        std::fs::write(
            &md,
            "---\nname: triage-runbook\ndescription: How to triage\nroles: oncall, sre\n---\nRun the checks.\n",
        )
        .unwrap();
        let skill = store.import_markdown(&md).unwrap();
        assert_eq!(skill.name, "triage-runbook");
        assert_eq!(skill.id, "triage-runbook");
        assert_eq!(skill.description, "How to triage");
        assert_eq!(skill.roles, vec!["oncall".to_string(), "sre".to_string()]);
        assert_eq!(skill.body, "Run the checks.\n");
        // Plain markdown without frontmatter falls back to the file stem.
        let plain = dir.path().join("plain.md");
        std::fs::write(&plain, "# Plain\nBody text\n").unwrap();
        let skill = store.import_markdown(&plain).unwrap();
        assert_eq!(skill.name, "plain");
        assert!(skill.roles.is_empty());
    }

    #[test]
    fn link_copies_skill_between_stores() {
        let (dir, _global) = store();
        let mut global = SkillStore::open(dir.path(), None).unwrap();
        let skill = global
            .create("Shared", "shared desc", "body", vec![])
            .unwrap();
        let mut project = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        let copy = project.link(&skill).unwrap();
        assert_eq!(copy.name, skill.name);
        assert_eq!(copy.id, skill.id);
        assert!(project.link(&skill).is_err());
    }

    #[test]
    fn active_skills_are_role_scoped_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SkillStore::open(dir.path(), None).unwrap();
        store.create("Shared", "", "common", Vec::new()).unwrap();
        store
            .create("Reviewer", "", "review this", vec!["reviewer".into()])
            .unwrap();
        assert!(
            !store
                .instructions("assistant", 100)
                .unwrap()
                .contains("review this")
        );
        assert!(
            store
                .instructions("reviewer", 100)
                .unwrap()
                .contains("review this")
        );
        assert!(store.instructions("assistant", 5).is_err());
    }

    #[test]
    fn old_skill_records_load_without_the_new_files_field() {
        let old = r#"{"id":"review","name":"Review","description":"Review code","body":"Check it","roles":[],"enabled":true}"#;
        let skill: Skill = serde_json::from_str(old).unwrap();
        assert!(skill.files.is_empty());
        assert_eq!(skill.name, "Review");
    }

    #[test]
    fn folder_install_keeps_bounded_resources_and_skips_git_internals() {
        let (dir, mut store) = store();
        let folder = dir.path().join("review-skill");
        std::fs::create_dir_all(folder.join("references")).unwrap();
        std::fs::create_dir_all(folder.join(".git")).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            "---\nname: review-checks\ndescription: Apply the focused review checks before proposing a code change.\n---\nRead references/rules.md before reviewing.\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("references/rules.md"),
            "Check correctness and scope.\n",
        )
        .unwrap();
        std::fs::write(folder.join(".git/config"), "must not be copied").unwrap();

        let skill = store.import_folder(&folder).unwrap();
        assert_eq!(skill.id, "review-checks");
        assert_eq!(
            skill.description,
            "Apply the focused review checks before proposing a code change."
        );
        assert_eq!(skill.files.len(), 2);
        assert!(
            skill
                .files
                .iter()
                .all(|file| !file.path.starts_with(".git/"))
        );
        let instructions = store.instructions("assistant", 2048).unwrap();
        assert!(instructions.contains("references/rules.md"));
        assert!(instructions.contains("Check correctness and scope."));
        assert!(!instructions.contains("must not be copied"));

        drop(store);
        let reopened = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        assert_eq!(reopened.get("review-checks").unwrap().files.len(), 2);
    }

    #[test]
    fn folder_install_refuses_symlinks_and_unsafe_kit_paths() {
        let (dir, mut store) = store();
        let folder = dir.path().join("unsafe-skill");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "# okay\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), folder.join("linked.md")).unwrap();
        assert!(
            store
                .import_folder(&folder)
                .unwrap_err()
                .to_string()
                .contains("symlinks")
        );
        assert!(
            SkillStore::prepare_files(
                "unsafe",
                vec![
                    SkillFile {
                        path: "SKILL.md".into(),
                        text: "# body".into()
                    },
                    SkillFile {
                        path: "../outside.txt".into(),
                        text: "x".into()
                    },
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn portable_skill_import_requires_frontmatter_and_canonicalizes_optional_keys() {
        let skill = SkillStore::prepare_files(
            "review-checks",
            vec![
                SkillFile {
                    path: "SKILL.md".into(),
                    text: "---\nname: review-checks\ndescription: Apply focused source review before approving changes.\nallowed-tools: Read, Grep\n---\n\nCheck the changed behavior.\n".into(),
                },
                SkillFile {
                    path: "references/checklist.md".into(),
                    text: "Inspect safety and persistence boundaries.\n".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(skill.name, "review-checks");
        assert!(skill.roles.is_empty());
        assert!(!skill.files[0].text.contains("allowed-tools"));
        assert!(
            skill.files[0]
                .text
                .contains("description: \"Apply focused source review")
        );
        assert!(
            SkillStore::prepare_files(
                "review-checks",
                vec![SkillFile {
                    path: "SKILL.md".into(),
                    text: "# Missing frontmatter".into()
                }]
            )
            .is_err()
        );
    }

    #[test]
    fn oversized_resources_do_not_discard_core_skill_instructions() {
        let (_dir, mut store) = store();
        let mut skill = store
            .create("Reference", "", "Core instructions", vec![])
            .unwrap();
        skill.files = vec![SkillFile {
            path: "references/large.md".into(),
            text: "detail ".repeat(1000),
        }];
        store.update(skill).unwrap();

        let instructions = store.instructions("assistant", 256).unwrap();
        assert!(instructions.contains("Core instructions"));
        assert!(instructions.contains("Additional skill resources were omitted"));
        assert!(!instructions.contains("detail detail detail"));
    }

    #[test]
    fn evaluation_reports_vague_unassigned_stale_and_overlapping_skills_deterministically() {
        let (dir, mut store) = store();
        let description = "A helper utility for general work and common task support";
        let first = store
            .create(
                "First",
                description,
                "Read `docs/missing.md`.",
                vec!["old-role".into()],
            )
            .unwrap();
        let second = store
            .create("Second", description, "Use the same process.", vec![])
            .unwrap();
        let first_report = store.evaluate(dir.path(), &["assistant".into()]);
        let second_report = store.evaluate(dir.path(), &["assistant".into()]);
        assert_eq!(first_report, second_report);
        assert_eq!(first_report.evaluated_skills, 2);
        let kinds = first_report
            .findings
            .iter()
            .map(|finding| finding.kind.as_str())
            .collect::<Vec<_>>();
        assert!(kinds.contains(&"vagueDescription"));
        assert!(kinds.contains(&"neverGranted"));
        assert!(kinds.contains(&"stale"));
        assert!(kinds.contains(&"overlap"));
        assert_eq!(
            first_report
                .findings
                .iter()
                .filter(|finding| finding.skill_ids == [first.id.clone(), second.id.clone()])
                .count(),
            1
        );
    }

    #[test]
    fn local_skill_assist_ranks_enabled_matches_without_mutating_the_registry() {
        let (_dir, mut store) = store();
        let first = store
            .create(
                "Release Notes",
                "Prepare release notes from completed changes.",
                "Summarize commits and draft changelog entries.",
                vec!["writer".into()],
            )
            .unwrap();
        let mut disabled = store
            .create(
                "Secret Review",
                "Review secret exposure in source changes.",
                "Check credentials and tokens.",
                vec![],
            )
            .unwrap();
        disabled.enabled = false;
        store.update(disabled).unwrap();

        let report = store.assist("draft release changelog", 5).unwrap();
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].id, first.id);
        assert!(report.matches[0].score > 0);
        assert_eq!(store.list().len(), 2);
        assert!(store.assist("", 5).is_err());
        assert!(store.assist("release", 0).is_err());
    }
}
