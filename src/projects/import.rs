//! Import project roles from a portable native chart or agent definition files.
//!
//! Import is opt-in, bounded, and data-only. Folder-local hooks, MCP servers,
//! environment variables, shell commands, and permissions are never executed or
//! adopted. Provider-specific model names are deliberately omitted so an
//! imported definition cannot silently select a subscription-backed model.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags, open, openat};
use serde_json::Value;

use crate::team::{Role, Team};

const MAX_FILES: usize = 200;
const MAX_AGENTS: usize = 40;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_PROMPT_CHARS: usize = 20_000;

#[derive(Debug, Clone, PartialEq)]
pub struct ImportReport {
    pub team: Team,
    pub sources: Vec<String>,
    pub imported: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum Source {
    Claude,
    OpenCode,
    Copilot,
    Gemini,
    Codex,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::Copilot => "copilot",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    source: Source,
    file_name: String,
}

#[derive(Debug)]
struct ImportedRole {
    slug: String,
    name: String,
    instructions: String,
    reports_to: Option<String>,
    read_only: bool,
    native_chart: bool,
}

/// Scan supported agent definitions from `folder` and build a validated team.
/// The returned chart is not persisted; callers decide when to save it.
pub fn scan(folder: &Path) -> Result<ImportReport> {
    let root = folder
        .canonicalize()
        .with_context(|| format!("canonicalize project folder {}", folder.display()))?;
    ensure!(root.is_dir(), "{} is not a directory", root.display());

    let mut warnings = Vec::new();
    let mut imported = Vec::new();
    let mut sources = Vec::<String>::new();

    let mut has_native_chart = false;
    if let Some(text) = read_optional(&root, Path::new(".agents/org.json"))? {
        let roles = parse_native_chart(&text)?;
        if !roles.is_empty() {
            imported.extend(roles);
            sources.push("native chart".to_owned());
            has_native_chart = true;
        }
    }

    let mut candidates = Vec::new();
    for (directory, suffix, source) in [
        (".claude/agents", ".md", Source::Claude),
        (".opencode/agents", ".md", Source::OpenCode),
        (".opencode/agent", ".md", Source::OpenCode),
        (".codex/agents", ".toml", Source::Codex),
        (".github/agents", ".agent.md", Source::Copilot),
        (".gemini/agents", ".md", Source::Gemini),
    ] {
        candidates.extend(list_candidates(&root, directory, suffix, source)?);
    }
    candidates.sort_by(|a, b| a.path.cmp(&b.path));
    let max_candidate_files = MAX_FILES.saturating_sub(usize::from(has_native_chart));
    if candidates.len() > max_candidate_files {
        candidates.truncate(max_candidate_files);
        warnings.push(format!(
            "Only the first {MAX_FILES} agent files were scanned."
        ));
    }
    let remaining_roles = MAX_AGENTS.saturating_sub(imported.len());
    if candidates.len() > remaining_roles {
        candidates.truncate(remaining_roles);
        warnings.push(format!(
            "Only the first {MAX_AGENTS} agent roles were imported."
        ));
    }

    for candidate in candidates {
        let Some(text) = read_optional(&root, &candidate.path)? else {
            continue;
        };
        let parsed = match candidate.source {
            Source::Codex => parse_codex(&text, &candidate.file_name),
            _ => parse_markdown(&text, &candidate.file_name, candidate.source),
        };
        let Some(role) = parsed else {
            warnings.push(format!(
                "{}: no usable agent definition",
                candidate.path.display()
            ));
            continue;
        };
        if !sources
            .iter()
            .any(|source| source == candidate.source.name())
        {
            sources.push(candidate.source.name().to_owned());
        }
        imported.push(role);
        if imported.len() >= MAX_AGENTS {
            warnings.push(format!(
                "Only the first {MAX_AGENTS} agent definitions were imported."
            ));
            break;
        }
    }

    ensure!(
        !imported.is_empty(),
        "no supported agent definitions were found (supported: .agents/org.json, .claude/agents/*.md, .opencode/agents/*.md, .opencode/agent/*.md, .codex/agents/*.toml, .github/agents/*.agent.md, .gemini/agents/*.md)"
    );
    warnings.push(
        "Imported names and prompts only; provider model pins and folder hooks, MCP, environment, and permission settings are ignored."
            .to_owned(),
    );

    let imported_count = imported.len();
    let mut roles = Vec::with_capacity(imported_count + 1);
    if has_native_chart {
        let root_slug = imported
            .iter()
            .find(|role| role.reports_to.is_none())
            .map(|role| role.slug.clone())
            .context("imported native chart has no root role")?;
        let mut used = std::collections::HashSet::new();
        for imported in imported {
            let mut slug = imported.slug.clone();
            if imported.native_chart {
                ensure!(
                    used.insert(slug.clone()),
                    "duplicate role slug in native chart"
                );
            } else {
                slug = unique_slug(&slug, &mut used);
            }
            let mut role = Role::new(&slug, &imported.name);
            role.reports_to = imported
                .reports_to
                .or_else(|| (slug != root_slug).then(|| root_slug.clone()));
            role.instructions = imported.instructions;
            role.read_only = imported.read_only;
            roles.push(role);
        }
    } else {
        roles.push(Role::new("assistant", "Assistant"));
        let mut used = std::collections::HashSet::from(["assistant".to_owned()]);
        for mut imported in imported {
            imported.slug = unique_slug(&imported.slug, &mut used);
            let mut role = Role::new(&imported.slug, &imported.name);
            role.reports_to = Some("assistant".to_owned());
            role.instructions = imported.instructions;
            role.read_only = imported.read_only;
            roles.push(role);
        }
    }
    let team = Team { roles };
    team.validate().context("validate imported team")?;
    Ok(ImportReport {
        team,
        sources,
        imported: imported_count,
        warnings,
    })
}

fn list_candidates(
    root: &Path,
    directory: &str,
    suffix: &str,
    source: Source,
) -> Result<Vec<Candidate>> {
    let relative_dir = Path::new(directory);
    let Ok(dir) = open_relative(root, relative_dir, true) else {
        return Ok(Vec::new());
    };
    if !dir.metadata()?.is_dir() {
        return Ok(Vec::new());
    }

    // Enumeration only discovers names. Every candidate is opened again from
    // the canonical project root with NOFOLLOW on each path component.
    let entries = match fs::read_dir(root.join(relative_dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("list agent definitions"),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.context("read agent definition entry")?;
        let file_type = entry
            .file_type()
            .context("inspect agent definition entry")?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_lowercase().ends_with(suffix) {
            continue;
        }
        candidates.push(Candidate {
            path: relative_dir.join(entry.file_name()),
            source,
            file_name: name,
        });
    }
    candidates.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(candidates)
}

fn read_optional(root: &Path, relative: &Path) -> Result<Option<String>> {
    let file = match open_relative(root, relative, false) {
        Ok(file) => file,
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<rustix::io::Errno>()
                    .is_some_and(|errno| *errno == rustix::io::Errno::NOENT)
            }) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata().context("inspect agent definition")?;
    ensure!(
        metadata.is_file(),
        "agent definition must be a regular file"
    );
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("read agent definition")?;
    ensure!(
        bytes.len() <= MAX_FILE_BYTES,
        "agent definition exceeds 256 KiB"
    );
    Ok(Some(
        String::from_utf8(bytes).context("agent definition is not UTF-8")?,
    ))
}

fn open_relative(root: &Path, relative: &Path, directory: bool) -> Result<File> {
    ensure!(
        relative.is_relative(),
        "agent definition path must be relative"
    );
    let mut components = relative.components().peekable();
    let root_fd = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("open project folder")?;
    let mut parent = File::from(root_fd);
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            bail!("agent definition path contains an invalid component");
        };
        if components.peek().is_some() {
            parent = File::from(
                openat(
                    &parent,
                    part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .with_context(|| format!("open agent directory {}", part.to_string_lossy()))?,
            );
        } else {
            let flags = if directory {
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
            } else {
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC
            };
            return Ok(File::from(
                openat(&parent, part, flags, Mode::empty())
                    .with_context(|| format!("open agent definition {}", relative.display()))?,
            ));
        }
    }
    bail!("agent definition path must name a file or directory")
}

fn parse_native_chart(text: &str) -> Result<Vec<ImportedRole>> {
    let document: Value = serde_json::from_str(text).context("decode .agents/org.json")?;
    ensure!(
        matches!(
            document["format"].as_str(),
            Some("rydex.org/1" | "rust-agent-harness.org/1")
        ),
        ".agents/org.json has an unsupported chart format"
    );
    let roles = document["roles"]
        .as_array()
        .context(".agents/org.json has no roles array")?;
    ensure!(
        roles.len() <= MAX_AGENTS,
        "native chart contains too many roles"
    );
    let mut out = Vec::new();
    for (index, role) in roles.iter().enumerate() {
        let Some(name) = role["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let slug = role["slug"]
            .as_str()
            .filter(|slug| valid_slug(slug))
            .map(str::to_owned)
            .unwrap_or_else(|| slugify(name, index + 1));
        let mut pieces = Vec::new();
        if let Some(description) = role["description"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            pieces.push(format!("When to use: {}", description.trim()));
        }
        if let Some(prompt) = role["prompt"].as_str().filter(|s| !s.trim().is_empty()) {
            pieces.push(prompt.trim().to_owned());
        }
        if let Some(responsibilities) = role["responsibilities"].as_array() {
            let items = responsibilities
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>();
            if !items.is_empty() {
                pieces.push(format!("Responsibilities:\n{}", items.join("\n")));
            }
        }
        let read_only = tool_list_is_read_only(
            role["tools"]
                .as_array()
                .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .as_deref(),
        );
        out.push(ImportedRole {
            slug,
            name: name.chars().take(120).collect(),
            instructions: bounded_prompt(&pieces.join("\n\n")),
            reports_to: role["reportsTo"].as_str().map(str::to_owned),
            read_only,
            native_chart: true,
        });
    }
    ensure!(!out.is_empty(), ".agents/org.json has no importable roles");
    Ok(out)
}

fn parse_markdown(text: &str, file_name: &str, _source: Source) -> Option<ImportedRole> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (frontmatter, body) = split_frontmatter(text);
    let mut name = None;
    let mut description = None;
    let mut tools = Vec::new();
    let mut in_tools = false;
    for line in frontmatter.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix('-') {
            if in_tools {
                let item = clean_scalar(item);
                if !item.is_empty() {
                    tools.push(item);
                }
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            in_tools = false;
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = clean_scalar(value);
        in_tools = key == "tools";
        match key.as_str() {
            "name" if !value.is_empty() => name = Some(value),
            "description" if !value.is_empty() => description = Some(value),
            "tools" if !value.is_empty() => {
                tools.extend(
                    value
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .split(',')
                        .map(clean_scalar)
                        .filter(|s| !s.is_empty()),
                );
            }
            _ => {}
        }
    }
    let fallback = file_name
        .strip_suffix(".agent.md")
        .or_else(|| file_name.strip_suffix(".md"))
        .unwrap_or(file_name);
    let name = name.unwrap_or_else(|| fallback.to_owned());
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(description) = description.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("When to use: {}", description.trim()));
    }
    if !body.trim().is_empty() {
        parts.push(body.trim().to_owned());
    }
    let instructions = bounded_prompt(&parts.join("\n\n"));
    Some(ImportedRole {
        slug: slugify(name, 1),
        name: name.chars().take(120).collect(),
        instructions,
        reports_to: None,
        read_only: tool_list_is_read_only(Some(
            &tools.iter().map(String::as_str).collect::<Vec<_>>(),
        )),
        native_chart: false,
    })
}

fn split_frontmatter(text: &str) -> (&str, &str) {
    let text = text.trim_start_matches(['\n', '\r']);
    if text.lines().next().is_some_and(|line| line.trim() == "---") {
        let after_open = text.find('\n').map_or("", |index| &text[index + 1..]);
        if let Some(end) = after_open
            .split_inclusive('\n')
            .scan(0usize, |offset, line| {
                let start = *offset;
                *offset += line.len();
                Some((start, line))
            })
            .find(|(_, line)| line.trim() == "---")
            .map(|(start, line)| (start, line.len()))
        {
            let body_start = end.0 + end.1;
            return (&after_open[..end.0], &after_open[body_start..]);
        }
    }
    ("", text)
}

fn parse_codex(text: &str, file_name: &str) -> Option<ImportedRole> {
    let mut values = std::collections::BTreeMap::<String, String>::new();
    let mut active_multiline: Option<(String, &'static str, String)> = None;
    for line in text.lines() {
        if let Some((_, delimiter, _)) = active_multiline.as_ref() {
            if line.trim() == *delimiter {
                let (key, _, value) = active_multiline.take().expect("multiline value exists");
                values.insert(key, value);
            } else {
                let value = &mut active_multiline.as_mut().expect("multiline value exists").2;
                if !value.is_empty() {
                    value.push('\n');
                }
                value.push_str(line);
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        let Some((key, raw)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let raw = raw.trim();
        if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
            let delimiter = if raw.starts_with("\"\"\"") {
                "\"\"\""
            } else {
                "'''"
            };
            let rest = raw.strip_prefix(delimiter).unwrap_or("");
            if let Some(value) = rest.strip_suffix(delimiter) {
                values.insert(key, value.to_owned());
            } else {
                active_multiline = Some((key, delimiter, rest.to_owned()));
            }
        } else {
            values.insert(key, clean_toml_scalar(raw));
        }
    }
    if let Some((key, _, value)) = active_multiline {
        values.insert(key, value);
    }
    let fallback = file_name.strip_suffix(".toml").unwrap_or(file_name);
    let name = values
        .get("name")
        .filter(|s| !s.trim().is_empty())
        .map(String::as_str)
        .unwrap_or(fallback)
        .trim();
    if name.is_empty() {
        return None;
    }
    let description = values.get("description").filter(|s| !s.trim().is_empty());
    let prompt = values
        .get("developer_instructions")
        .or_else(|| values.get("instructions"))
        .map(String::as_str)
        .unwrap_or("");
    let mut parts = Vec::new();
    if let Some(description) = description {
        parts.push(format!("When to use: {}", description.trim()));
    }
    if !prompt.trim().is_empty() {
        parts.push(prompt.trim().to_owned());
    }
    let read_only = values
        .get("sandbox_mode")
        .is_some_and(|mode| mode.eq_ignore_ascii_case("read-only"));
    Some(ImportedRole {
        slug: slugify(name, 1),
        name: name.chars().take(120).collect(),
        instructions: bounded_prompt(&parts.join("\n\n")),
        reports_to: None,
        read_only,
        native_chart: false,
    })
}

fn clean_toml_scalar(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(value) = raw.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        value
            .replace("\\\"", "\"")
            .replace("\\n", "\n")
            .replace("\\\\", "\\")
    } else if let Some(value) = raw.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        value.to_owned()
    } else {
        String::new()
    }
}

fn clean_scalar(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches(',').trim();
    let raw = raw.split(" #").next().unwrap_or(raw).trim();
    raw.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(raw)
        .trim()
        .to_owned()
}

fn tool_list_is_read_only(tools: Option<&[&str]>) -> bool {
    let Some(tools) = tools.filter(|tools| !tools.is_empty()) else {
        return false;
    };
    tools.iter().all(|tool| {
        matches!(
            tool.trim()
                .trim_matches(['\'', '"'])
                .to_ascii_lowercase()
                .as_str(),
            "read"
                | "grep"
                | "glob"
                | "search"
                | "webfetch"
                | "websearch"
                | "list"
                | "ls"
                | "cat"
                | "head"
                | "tail"
        )
    })
}

fn bounded_prompt(prompt: &str) -> String {
    prompt.chars().take(MAX_PROMPT_CHARS).collect()
}

fn slugify(name: &str, index: usize) -> String {
    let mut slug = String::new();
    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    let slug = if slug.is_empty() {
        format!("agent-{index}")
    } else {
        slug
    };
    slug.chars()
        .take(64)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

fn unique_slug(base: &str, used: &mut std::collections::HashSet<String>) -> String {
    let base = if valid_slug(base) {
        base.to_owned()
    } else {
        slugify(base, used.len())
    };
    if used.insert(base.clone()) {
        return base;
    }
    for index in 2..=MAX_AGENTS + 1 {
        let suffix = format!("-{index}");
        let prefix_len = 64usize.saturating_sub(suffix.len());
        let prefix = base.chars().take(prefix_len).collect::<String>();
        let candidate = format!("{}{}", prefix.trim_end_matches('-'), suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("agent-{}", used.len())
}

fn valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn imports_common_markdown_agent_files_under_a_safe_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let agent_dir = temp.path().join(".claude/agents");
        fs::create_dir_all(&agent_dir)?;
        fs::write(
            agent_dir.join("reviewer.md"),
            "---\nname: Reviewer\ndescription: Check changes\ntools: [Read, Grep]\nmodel: sonnet\n---\nLook for correctness risks.\n",
        )?;
        let report = scan(temp.path())?;
        assert_eq!(report.imported, 1);
        assert!(report.sources.contains(&"claude".to_owned()));
        let reviewer = report.team.find("reviewer").unwrap();
        assert_eq!(reviewer.reports_to.as_deref(), Some("assistant"));
        assert!(reviewer.read_only);
        assert!(reviewer.instructions.contains("Check changes"));
        assert!(!reviewer.instructions.contains("sonnet"));
        Ok(())
    }

    #[test]
    fn imports_native_chart_hierarchy_and_ignores_provider_models() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join(".agents");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("org.json"),
            r#"{"format":"rust-agent-harness.org/1","roles":[{"slug":"lead","name":"Lead","description":"Lead work","prompt":"Plan safely.","tools":["Read"],"reportsTo":null,"model":"provider-model-a"},{"slug":"writer","name":"Writer","description":"Implement","prompt":"Change code.","tools":["Edit"],"reportsTo":"lead"}]}"#,
        )?;
        let report = scan(temp.path())?;
        assert_eq!(report.team.find("lead").unwrap().reports_to, None);
        assert_eq!(
            report.team.find("writer").unwrap().reports_to.as_deref(),
            Some("lead")
        );
        assert!(report.team.find("lead").unwrap().read_only);
        assert!(
            report
                .team
                .find("writer")
                .unwrap()
                .instructions
                .contains("Change code.")
        );
        assert!(
            !report
                .team
                .find("lead")
                .unwrap()
                .instructions
                .contains("provider-model-a")
        );
        Ok(())
    }

    #[test]
    fn imports_rydex_native_chart_format() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join(".agents");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("org.json"),
            r#"{"format":"rydex.org/1","roles":[{"slug":"lead","name":"Lead","description":"Lead work","prompt":"Plan safely.","tools":["Read"],"reportsTo":null,"model":"provider-model-a"}]}"#,
        )?;
        let report = scan(temp.path())?;
        assert_eq!(report.imported, 1);
        assert!(report.team.find("lead").unwrap().read_only);
        Ok(())
    }

    #[test]
    fn ignores_symlinked_agent_definitions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join(".claude/agents"))?;
        fs::write(
            outside.path().join("secret.md"),
            "---\nname: Secret\n---\nprivate",
        )?;
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            temp.path().join(".claude/agents/secret.md"),
        )?;
        assert!(scan(temp.path()).is_err());
        Ok(())
    }

    #[test]
    fn reads_codex_agent_frontmatter_and_read_only_mode() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let agent_dir = temp.path().join(".codex/agents");
        fs::create_dir_all(&agent_dir)?;
        fs::write(
            agent_dir.join("analyst.toml"),
            "name = \"Analyst\"\ndescription = \"Inspect behavior\"\nsandbox_mode = \"read-only\"\ndeveloper_instructions = \"\"\"\nTrace the code path.\n\"\"\"\nmodel = \"gpt-5-codex\"\n",
        )?;
        let report = scan(temp.path())?;
        let analyst = report.team.find("analyst").unwrap();
        assert!(analyst.read_only);
        assert_eq!(
            analyst.instructions,
            "When to use: Inspect behavior\n\nTrace the code path."
        );
        Ok(())
    }

    #[test]
    fn project_settings_defaults_preserve_old_records_and_round_trip_new_values() -> Result<()> {
        let old: super::super::ProjectSettings = serde_json::from_str("{}")?;
        assert_eq!(old.staffing_mode, super::super::StaffingMode::Auto);
        assert_eq!(old.review_policy, super::super::ReviewPolicy::Risk);
        let configured = super::super::ProjectSettings {
            staffing_mode: super::super::StaffingMode::Fixed,
            review_policy: super::super::ReviewPolicy::Always,
            ..old
        };
        let round_trip: super::super::ProjectSettings =
            serde_json::from_value(serde_json::to_value(configured)?)?;
        assert_eq!(round_trip.staffing_mode, super::super::StaffingMode::Fixed);
        assert_eq!(round_trip.review_policy, super::super::ReviewPolicy::Always);
        Ok(())
    }
}
