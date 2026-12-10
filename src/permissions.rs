//! Persistent per-project permission modes, rules, folders, and references.
//!
//! State lives under `crate::state::private_dir` and is keyed by project id.
//! Registered folder and reference roots are passed to `Workspace` explicitly;
//! reference roots remain read-only at both the policy and filesystem layers.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const READ_ONLY_TOOLS: &[&str] = &[
    "list_dir",
    "read_file",
    "glob",
    "grep",
    "git_changes",
    "knowledge_search",
    "knowledge_recall",
];
/// Search tools read many files under `path`, which defaults to the root.
const SEARCH_TOOLS: &[&str] = &["glob", "grep", "git_changes"];
const WRITE_TOOLS: &[&str] = &["edit_file", "write_file", "edit", "write", "apply_patch"];
const SHELL_TOOLS: &[&str] = &["run_check", "run_command", "bash", "shell", "run", "exec"];
/// Tools whose file access a shell command could reproduce. A deny rule for
/// any of them cannot be enforced inside an arbitrary command.
const FILE_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "glob",
    "git_changes",
    "edit_file",
    "write_file",
];
const PASSIVE_PLAN_TOOLS: &[&str] = &["update_plan", "mark_blocked"];
/// Collecting a helper's result or reading the lead's own mailbox changes
/// nothing, so these never need a human click in any mode.
const PASSIVE_READ_TOOLS: &[&str] = &["read_team_messages", "wait_report"];

/// Permission mode names accepted by the CLI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum Mode {
    #[value(name = "read-only", alias = "readonly")]
    #[serde(rename = "read_only", alias = "read-only", alias = "readonly")]
    ReadOnly,
    #[value(name = "ask")]
    #[serde(rename = "ask")]
    #[default]
    Ask,
    #[value(name = "auto")]
    #[serde(rename = "auto")]
    Auto,
    #[value(name = "acceptEdits")]
    #[serde(rename = "acceptEdits")]
    AcceptEdits,
    #[value(name = "default")]
    #[serde(rename = "default")]
    Default,
    #[value(name = "dontAsk")]
    #[serde(rename = "dontAsk")]
    DontAsk,
    #[value(name = "plan")]
    #[serde(rename = "plan")]
    Plan,
    #[value(name = "bypassPermissions")]
    #[serde(rename = "bypassPermissions")]
    BypassPermissions,
    #[value(name = "yolo")]
    #[serde(rename = "yolo")]
    Yolo,
}

impl Mode {
    /// Stable human-readable label for status and configuration screens.
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read Only",
            Self::Ask => "Ask",
            Self::Auto => "Auto",
            Self::Yolo => "Yolo",
            Self::Plan => "Plan",
            Self::Default => "Default",
            Self::AcceptEdits => "Accept Edits",
            Self::DontAsk => "Don't Ask",
            Self::BypassPermissions => "Bypass Permissions",
        }
    }

    /// Whether this is one of the native permission modes understood by Rydex.
    pub fn native(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Ask | Self::Auto | Self::Yolo)
    }

    /// Whether tools run inside the operating-system sandbox.
    pub fn native_sandbox(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Ask | Self::Auto)
    }

    /// Whether this mode supports workspace edits after its approval policy runs.
    pub fn grants_workspace_edits(self) -> bool {
        matches!(
            self,
            Self::Ask | Self::Auto | Self::Yolo | Self::AcceptEdits | Self::BypassPermissions
        )
    }

    /// Whether the mode is restricted to read-only work and passive plan tools.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Plan)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    #[serde(rename = "allow")]
    Allow,
    #[serde(rename = "deny")]
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

impl Decision {
    /// The more restrictive of two decisions: Deny, then Ask, then Allow.
    pub fn stricter(self, other: Self) -> Self {
        match (self, other) {
            (Self::Deny, _) | (_, Self::Deny) => Self::Deny,
            (Self::Ask, _) | (_, Self::Ask) => Self::Ask,
            (Self::Allow, Self::Allow) => Self::Allow,
        }
    }
}

/// A permission rule scoped to one tool, optionally to a command or path prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub effect: Effect,
    pub tool: String,
    pub prefix: Option<String>,
}

impl Rule {
    #[cfg(test)]
    pub fn new(effect: Effect, tool: &str, prefix: Option<&str>) -> Self {
        Self {
            effect,
            tool: tool.to_owned(),
            prefix: prefix.map(str::to_owned),
        }
    }

    /// Parse the CLI form `allow:tool[:prefix]` or `deny:tool[:prefix]`.
    pub fn parse(text: &str) -> Result<Self> {
        let rule = Self::parse_syntax(text)?;
        rule.validate_for_add()?;
        Ok(rule)
    }

    /// Parse a syntactically valid removal request, including an old broad allow rule that new adds reject.
    pub fn parse_for_removal(text: &str) -> Result<Self> {
        Self::parse_syntax(text)
    }

    fn parse_syntax(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(
            !text.is_empty() && text.len() <= 1000,
            "rule must be 1 to 1000 characters"
        );
        ensure!(
            !text.chars().any(char::is_control),
            "permission rule contains a control character"
        );
        let (effect, target) = text
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("use allow:tool[:prefix] or deny:tool[:prefix]"))?;
        let (tool, prefix) = target
            .split_once(':')
            .map_or((target, None), |(tool, prefix)| (tool, Some(prefix)));
        ensure!(matches!(effect, "allow" | "deny"), "use allow or deny");
        ensure!(
            !tool.is_empty()
                && tool
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
            "tool name must contain only letters, numbers, '_' or '-'"
        );
        let prefix = prefix.map(str::trim);
        let effect = if effect == "allow" {
            Effect::Allow
        } else {
            Effect::Deny
        };
        Ok(Self {
            effect,
            tool: tool.to_owned(),
            prefix: prefix.map(str::to_owned),
        })
    }

    fn validate_for_add(&self) -> Result<()> {
        let effect = self.effect;
        let tool = self.tool.as_str();
        let prefix = self.prefix.as_deref();
        if effect == Effect::Allow && (is_tool(tool, WRITE_TOOLS) || is_tool(tool, SHELL_TOOLS)) {
            ensure!(
                prefix.is_some_and(|prefix| !prefix.is_empty()),
                "allow rules for write and command tools need a path or command prefix"
            );
            ensure!(
                prefix.is_some_and(|prefix| valid_allow_prefix(tool, prefix)),
                "allow rule prefix must be specific and cannot contain parent traversal"
            );
        }
        if let Some(prefix) = prefix {
            ensure!(!prefix.is_empty(), "rule prefix cannot be empty");
        }
        Ok(())
    }

    pub fn equivalent(&self, other: &Self) -> bool {
        if self.effect != other.effect || !self.tool.eq_ignore_ascii_case(&other.tool) {
            return false;
        }
        match (self.prefix.as_deref(), other.prefix.as_deref()) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                let left_path = left.contains('/') || left.contains('\\');
                let right_path = right.contains('/') || right.contains('\\');
                if is_path_tool(&self.tool) || (left_path && right_path) {
                    Path::new(left.trim())
                        .components()
                        .eq(Path::new(right.trim()).components())
                } else if left_path || right_path {
                    false
                } else {
                    left.split_whitespace().eq(right.split_whitespace())
                }
            }
            _ => false,
        }
    }

    fn usable_allow(&self) -> bool {
        self.effect != Effect::Allow
            || !(is_tool(&self.tool, WRITE_TOOLS) || is_tool(&self.tool, SHELL_TOOLS))
            || self
                .prefix
                .as_deref()
                .is_some_and(|prefix| valid_allow_prefix(&self.tool, prefix))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Permissions {
    pub mode: Mode,
    pub rules: Vec<Rule>,
    pub folders: Vec<PathBuf>,
    pub references: Vec<PathBuf>,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            mode: Mode::Ask,
            rules: Vec::new(),
            folders: Vec::new(),
            references: Vec::new(),
        }
    }
}

impl Permissions {
    fn state_file(data: &Path, project_id: &str) -> Result<PathBuf> {
        ensure!(
            !project_id.is_empty()
                && project_id.len() <= 64
                && project_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid project id"
        );
        let dir = data.join("permissions");
        crate::state::private_dir(&dir)?;
        Ok(dir.join(format!("{project_id}.json")))
    }

    pub fn load(data: &Path, project_id: &str) -> Result<Self> {
        let file = Self::state_file(data, project_id)?;
        if file.exists() {
            let mut permissions: Self = crate::state::read(&file)?;
            permissions.normalize();
            Ok(permissions)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, data: &Path, project_id: &str) -> Result<()> {
        let file = Self::state_file(data, project_id)?;
        let mut normalized = self.clone();
        normalized.normalize();
        crate::state::write(&file, &normalized, false)
    }

    fn normalize(&mut self) {
        let mut rules = Vec::new();
        for rule in self.rules.drain(..) {
            let clean = Rule {
                effect: rule.effect,
                tool: rule.tool.trim().to_owned(),
                prefix: rule.prefix.map(|prefix| prefix.trim().to_owned()),
            };
            if clean.tool.is_empty()
                || clean.tool.chars().any(char::is_control)
                || clean
                    .prefix
                    .as_deref()
                    .is_some_and(|prefix| prefix.chars().any(char::is_control))
                || clean.prefix.as_deref() == Some("")
                || rules
                    .iter()
                    .any(|existing: &Rule| existing.equivalent(&clean))
            {
                continue;
            }
            rules.push(clean);
        }
        self.rules = rules;
        self.folders = unique_paths(std::mem::take(&mut self.folders));
        self.references = unique_paths(std::mem::take(&mut self.references));
    }

    #[cfg(test)]
    pub fn evaluate(&self, tool: &str, target: &str) -> Decision {
        self.evaluate_target(tool, target, None)
    }

    /// Evaluate an actual tool call. File paths must resolve below the workspace or a registered root, and
    /// `run_check` rules see the configured command rather than the tool's empty JSON object.
    /// Whether a deny rule written by the user names this tool outright, as
    /// opposed to the mode refusing it.
    pub fn explicitly_denies(&self, tool: &str) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.effect == Effect::Deny && rule.matches(tool, "", None))
    }

    /// Read Only refuses every tool it does not know to be a read. Starting
    /// the read-only helpers (explore and review) is the exception: each runs
    /// as a Read Only child, so nothing it does can leave the boundary.
    pub fn read_only_allows_helpers(&self) -> bool {
        self.mode == Mode::ReadOnly && !self.explicitly_denies("delegate")
    }

    pub fn evaluate_action(
        &self,
        tool: &str,
        arguments: &Value,
        workspace: &Path,
        check: &[String],
    ) -> Decision {
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        if is_path_tool(tool) {
            let raw = match arguments.get("path") {
                None | Some(Value::Null) if is_tool(tool, SEARCH_TOOLS) => ".",
                Some(Value::String(raw)) => raw.as_str(),
                _ => return Decision::Deny,
            };
            let Some((target, absolute)) = self.action_path(raw, &workspace) else {
                return Decision::Deny;
            };
            if is_tool(tool, SEARCH_TOOLS) && self.search_overlaps_deny(tool, &target, &absolute) {
                return Decision::Deny;
            }
            return self.evaluate_target(tool, &target, Some((&workspace, Some(&absolute))));
        }
        let target = if tool.eq_ignore_ascii_case("run_check") {
            check.join(" ")
        } else {
            ["command", "cmd", "query"]
                .iter()
                .find_map(|key| arguments.get(key).and_then(Value::as_str))
                .unwrap_or_default()
                .to_owned()
        };
        self.evaluate_target(tool, &target, Some((&workspace, None)))
    }

    /// A `write_file` call that replaces an existing file is both a write and
    /// an edit, so it needs whatever the rules for either tool require: an
    /// `edit_file` deny rule blocks it, and an allow rule for only one of the
    /// two tools does not skip the other's approval.
    pub fn evaluate_overwrite(&self, arguments: &Value, workspace: &Path) -> Decision {
        self.evaluate_action("write_file", arguments, workspace, &[])
            .stricter(self.evaluate_action("edit_file", arguments, workspace, &[]))
    }

    /// Whether a free-form shell tool such as `bash` may be offered at all:
    /// not in read-only modes, not under a blanket `deny:bash`, and not while
    /// a deny rule restricts a file tool, because a command could read or
    /// write that file anyway.
    pub fn shell_allowed(&self, tool: &str) -> bool {
        // dontAsk never asks, so without an allow rule every command is denied.
        let usable = self.mode != Mode::DontAsk
            || self.rules.iter().any(|rule| {
                rule.effect == Effect::Allow
                    && rule.tool.eq_ignore_ascii_case(tool)
                    && rule.usable_allow()
            });
        usable
            && !self.mode.is_read_only()
            && !self.rules.iter().any(|rule| {
                rule.effect == Effect::Deny
                    && ((rule.prefix.is_none() && rule.tool.eq_ignore_ascii_case(tool))
                        || is_tool(&rule.tool, FILE_TOOLS))
            })
    }

    /// Whether Auto may not proceed without a human, regardless of risk-review output.
    /// Registered folders are explicit write grants; any other valid workspace write path
    /// requires a human decision when at least one folder grant is configured.
    pub fn auto_requires_human(&self, tool: &str, arguments: &Value, workspace: &Path) -> bool {
        if self.mode != Mode::Auto || !is_tool(tool, WRITE_TOOLS) || self.folders.is_empty() {
            return false;
        }
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let Some((_, absolute)) = arguments
            .get("path")
            .and_then(Value::as_str)
            .and_then(|raw| self.action_path(raw, &workspace))
        else {
            return false;
        };
        if self
            .references
            .iter()
            .any(|reference| path_in_registered_folder(&absolute, reference, Some(&workspace)))
        {
            return false;
        }
        !self
            .folders
            .iter()
            .any(|folder| path_in_registered_folder(&absolute, folder, Some(&workspace)))
    }

    /// A search reads everything below its path, so a deny rule for the same
    /// content anywhere inside (or above) that scope blocks the whole search:
    /// `grep` honors `read_file` and `grep` denies, `glob` honors `list_dir`
    /// and `glob` denies, and `git_changes`, which shows both names and
    /// content, honors all of them. Narrower searches that avoid the denied
    /// path pass.
    fn search_overlaps_deny(&self, tool: &str, target: &str, absolute: &Path) -> bool {
        let related: &[&str] = if tool.eq_ignore_ascii_case("grep") {
            &["grep", "read_file"]
        } else if tool.eq_ignore_ascii_case("git_changes") {
            &["git_changes", "read_file", "grep", "list_dir", "glob"]
        } else {
            &["glob", "list_dir"]
        };
        self.rules.iter().any(|rule| {
            if rule.effect != Effect::Deny || !is_tool(&rule.tool, related) {
                return false;
            }
            let Some(prefix) = rule.prefix.as_deref() else {
                return true;
            };
            let prefix_path = Path::new(prefix);
            if prefix_path.is_absolute() {
                return absolute.starts_with(prefix_path) || prefix_path.starts_with(absolute);
            }
            target.is_empty()
                || path_starts_with(target, prefix_path)
                || path_starts_with(prefix, Path::new(target))
        })
    }

    fn action_path(&self, raw: &str, workspace: &Path) -> Option<(String, PathBuf)> {
        let requested = Path::new(raw);
        if !requested.is_absolute() {
            let relative = normalize_relative(raw)?;
            let absolute = workspace.join(&relative);
            return Some((relative.to_string_lossy().into_owned(), absolute));
        }
        let absolute = normalize_absolute(requested)?;
        if absolute.starts_with(workspace) {
            let relative = absolute.strip_prefix(workspace).ok()?.to_path_buf();
            return Some((relative.to_string_lossy().into_owned(), absolute));
        }
        let root = self
            .folders
            .iter()
            .chain(&self.references)
            .filter_map(|registered| registered_root(registered, workspace))
            .filter(|root| absolute.starts_with(root))
            .max_by_key(|root| root.components().count())?;
        let relative = absolute.strip_prefix(&root).ok()?.to_path_buf();
        Some((relative.to_string_lossy().into_owned(), absolute))
    }

    fn evaluate_target(
        &self,
        tool: &str,
        target: &str,
        workspace: Option<(&Path, Option<&Path>)>,
    ) -> Decision {
        // 1. Explicit deny always takes priority. A shell command is denied
        // when any of its simple commands starts with a denied prefix.
        if self.rules.iter().any(|r| {
            r.effect == Effect::Deny
                && (r.matches(tool, target, workspace.and_then(|(_, path)| path))
                    || (shell_text_tool(tool)
                        && shell_segments(target).any(|segment| r.matches(tool, segment, None))))
        }) {
            return Decision::Deny;
        }
        // Reference folders are readable but never writable, including in bypass mode and under an allow rule.
        if is_tool(tool, WRITE_TOOLS) {
            if let Some((_, Some(path))) = workspace {
                if self.references.iter().any(|reference| {
                    path_in_registered_folder(path, reference, workspace.map(|(root, _)| root))
                }) {
                    return Decision::Deny;
                }
            } else if self
                .references
                .iter()
                .any(|reference| path_starts_with(target, reference))
            {
                return Decision::Deny;
            }
        }
        // ReadOnly is a hard boundary, even when a legacy allow rule exists.
        // Unknown tools include MCP side effects and are denied conservatively.
        if self.mode == Mode::ReadOnly
            && !(is_tool(tool, READ_ONLY_TOOLS)
                || is_tool(tool, PASSIVE_READ_TOOLS)
                || is_tool(tool, PASSIVE_PLAN_TOOLS))
        {
            return Decision::Deny;
        }
        // Legacy Plan mode blocks every write or shell action.
        if self.mode == Mode::Plan && (is_tool(tool, WRITE_TOOLS) || is_tool(tool, SHELL_TOOLS)) {
            return Decision::Deny;
        }
        // Ask is a per-action human-authorization mode. Persistent allows, implicit
        // check consent, and edit capability flags cannot turn side effects into
        // unconditional allows.
        if self.mode == Mode::Ask
            && !(is_tool(tool, READ_ONLY_TOOLS)
                || is_tool(tool, PASSIVE_READ_TOOLS)
                || is_tool(tool, PASSIVE_PLAN_TOOLS))
        {
            return Decision::Ask;
        }
        // Auto's configured write roots require human authorization outside those roots,
        // even if an older rule or automated review would otherwise permit the path.
        if self.mode == Mode::Auto && is_tool(tool, WRITE_TOOLS) && !self.folders.is_empty() {
            let in_granted_folder = self.folders.iter().any(|folder| match workspace {
                Some((root, Some(path))) => path_in_registered_folder(path, folder, Some(root)),
                _ => !target.is_empty() && path_starts_with(target, folder),
            });
            if !in_granted_folder {
                return Decision::Ask;
            }
        }
        // 2. Explicit allow rules next. A shell allow rule covers only a single
        // simple command, so `allow:bash:npm test` never allows `npm test; rm x`.
        if self.rules.iter().any(|r| {
            r.effect == Effect::Allow
                && r.usable_allow()
                && r.matches(tool, target, workspace.and_then(|(_, path)| path))
                && (!shell_text_tool(tool) || simple_shell_command(target))
        }) {
            return Decision::Allow;
        }
        if is_tool(tool, PASSIVE_PLAN_TOOLS) || is_tool(tool, PASSIVE_READ_TOOLS) {
            return Decision::Allow;
        }
        // 3. Read-only tools are allowed (explicit denies above already ran).
        if is_tool(tool, READ_ONLY_TOOLS) {
            return Decision::Allow;
        }
        // Bypass and Yolo authorize tools after explicit denies and read-only-root checks.
        if matches!(self.mode, Mode::BypassPermissions | Mode::Yolo) {
            return Decision::Allow;
        }
        // dontAsk never emits an approval request, including for a path outside the folder scope.
        if self.mode == Mode::DontAsk {
            return Decision::Deny;
        }
        // 6. Registered folders scope auto-accepted edits; Workspace receives this same explicit root set.
        if is_tool(tool, WRITE_TOOLS) && !self.folders.is_empty() {
            let in_granted_folder = self.folders.iter().any(|folder| match workspace {
                Some((root, Some(path))) => path_in_registered_folder(path, folder, Some(root)),
                _ => !target.is_empty() && path_starts_with(target, folder),
            });
            if !in_granted_folder {
                return Decision::Ask;
            }
        }
        // Legacy acceptEdits and native Auto authorize writes in the selected workspace scope.
        if matches!(self.mode, Mode::AcceptEdits | Mode::Auto) && is_tool(tool, WRITE_TOOLS) {
            return Decision::Allow;
        }
        // Ask and legacy Default ask for approval; unresolved Auto actions go through review.
        Decision::Ask
    }
}

impl Rule {
    fn matches(&self, tool: &str, target: &str, path_target: Option<&Path>) -> bool {
        if !tool.eq_ignore_ascii_case(&self.tool) {
            return false;
        }
        match &self.prefix {
            None => true,
            Some(prefix) if is_path_tool(tool) => {
                if Path::new(prefix).is_absolute() {
                    path_target.is_some_and(|path| path.starts_with(Path::new(prefix)))
                } else {
                    path_starts_with(target, Path::new(prefix))
                }
            }
            Some(prefix) => prefix_matches(prefix, target),
        }
    }
}

fn is_tool(tool: &str, known: &[&str]) -> bool {
    known.iter().any(|name| tool.eq_ignore_ascii_case(name))
}

/// Command tools whose target is free shell text rather than a configured argv.
fn shell_text_tool(tool: &str) -> bool {
    is_tool(tool, SHELL_TOOLS) && !tool.eq_ignore_ascii_case("run_check")
}

/// A command with no shell operators, substitutions, redirections or
/// expansions: what an allow-rule prefix sees is exactly what runs.
fn simple_shell_command(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.chars().any(|character| {
            matches!(
                character,
                ';' | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '`'
                    | '$'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '\\'
                    | '\n'
                    | '\r'
            )
        })
}

/// Best-effort split of shell text into simple commands for deny matching:
/// separators, pipes and substitutions start a new command, and leading
/// variable assignments and common wrappers are skipped.
fn shell_segments(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(|character: char| {
            matches!(
                character,
                ';' | '&' | '|' | '`' | '(' | ')' | '{' | '}' | '\n' | '\r' | '$'
            )
        })
        .filter_map(|segment| {
            let mut rest = segment.trim();
            loop {
                let (word, after) = rest
                    .split_once(char::is_whitespace)
                    .map_or((rest, ""), |(word, after)| (word, after.trim_start()));
                let assignment = word.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                });
                if (assignment
                    || matches!(
                        word,
                        "sudo" | "command" | "exec" | "env" | "nohup" | "time" | "builtin"
                    ))
                    && !after.is_empty()
                {
                    rest = after;
                } else {
                    break;
                }
            }
            (!rest.is_empty()).then_some(rest)
        })
}

fn is_path_tool(tool: &str) -> bool {
    is_tool(tool, READ_ONLY_TOOLS) || is_tool(tool, WRITE_TOOLS)
}

fn valid_allow_prefix(tool: &str, prefix: &str) -> bool {
    if is_path_tool(tool) {
        let mut normals = 0;
        for component in Path::new(prefix).components() {
            match component {
                Component::Normal(_) => normals += 1,
                Component::CurDir | Component::RootDir => {}
                Component::ParentDir | Component::Prefix(_) => return false,
            }
        }
        normals > 0
    } else {
        safe_command_prefix(prefix)
    }
}

fn safe_command_prefix(prefix: &str) -> bool {
    let words: Vec<&str> = prefix.split_whitespace().collect();
    if words.is_empty()
        || words.iter().any(|word| {
            !word
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.@/\\:+-".contains(&byte))
        })
    {
        return false;
    }
    let program = words[0]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(words[0])
        .to_ascii_lowercase();
    let program = program
        .strip_suffix(".exe")
        .or_else(|| program.strip_suffix(".cmd"))
        .or_else(|| program.strip_suffix(".bat"))
        .unwrap_or(&program);
    const UNSAFE: &[&str] = &[
        "rm",
        "rmdir",
        "del",
        "rd",
        "erase",
        "sudo",
        "su",
        "chmod",
        "chown",
        "mkfs",
        "dd",
        "shutdown",
        "reboot",
        "bash",
        "sh",
        "zsh",
        "dash",
        "ksh",
        "fish",
        "pwsh",
        "powershell",
        "cmd",
        "env",
        "xargs",
        "eval",
        "exec",
        "source",
        "timeout",
        "time",
        "nice",
        "find",
        "perl",
        "ruby",
        "php",
        "awk",
        "osascript",
        "node",
        "nodejs",
        "deno",
        "bun",
        "python",
        "python3",
        "py",
        "ipython",
        "lua",
        "rscript",
        "npx",
        "bunx",
        "pnpx",
        "uvx",
        "pipx",
    ];
    if UNSAFE.contains(&program) {
        return false;
    }
    let second = words
        .get(1)
        .copied()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if program == "git"
        && matches!(
            second.as_str(),
            "push" | "reset" | "clean" | "checkout" | "restore" | "rebase"
        )
    {
        return false;
    }
    !matches!(
        (program, words.len()),
        ("git", 1)
            | ("cargo", 1)
            | ("npm", 1)
            | ("pnpm", 1)
            | ("yarn", 1)
            | ("bun", 1)
            | ("go", 1)
            | ("dotnet", 1)
            | ("docker", 1)
            | ("gh", 1)
            | ("kubectl", 1)
            | ("terraform", 1)
            | ("aws", 1)
            | ("az", 1)
            | ("gcloud", 1)
            | ("helm", 1)
            | ("podman", 1)
            | ("nerdctl", 1)
    )
}

fn normalize_relative(path: &str) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) if !is_git_component(part) => normalized.push(part),
            Component::CurDir => {}
            Component::Normal(_)
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return None;
            }
        }
    }
    Some(normalized)
}

fn normalize_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(Path::new("/")),
            Component::Normal(part) if !is_git_component(part) => normalized.push(part),
            Component::CurDir => {}
            Component::Normal(_) | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(normalized)
}

fn is_git_component(component: &std::ffi::OsStr) -> bool {
    component
        .to_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
}

fn registered_root(path: &Path, workspace: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(normalize_relative(path.to_str()?)?)
    };
    let path = path.canonicalize().ok()?;
    path.is_dir().then_some(path)
}

fn unique_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}

fn path_in_registered_folder(target: &Path, folder: &Path, workspace: Option<&Path>) -> bool {
    let folder = if folder.is_absolute() {
        folder.to_path_buf()
    } else if let Some(workspace) = workspace {
        let Some(relative) = folder.to_str().and_then(normalize_relative) else {
            return false;
        };
        workspace.join(relative)
    } else {
        return path_starts_with(target.to_str().unwrap_or_default(), folder);
    };
    target.starts_with(folder)
}

/// Deterministic prefix check. Whitespace-separated prefixes compare command
/// tokens so `cargo` never matches `cargo-next`; prefixes containing a path
/// separator compare path components so `src` never matches `src-old`.
fn prefix_matches(prefix: &str, target: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.contains('/') || prefix.contains('\\') {
        return path_starts_with(target, Path::new(prefix));
    }
    let prefix_tokens: Vec<&str> = prefix.split_whitespace().collect();
    let target_tokens: Vec<&str> = target.split_whitespace().collect();
    target_tokens.len() >= prefix_tokens.len()
        && prefix_tokens
            .iter()
            .zip(&target_tokens)
            .all(|(a, b)| a == b)
}

/// True when `target` starts with `prefix` at a component boundary. Targets or
/// prefixes containing parent traversal never match.
fn path_starts_with(target: &str, prefix: &Path) -> bool {
    fn components(text: &str) -> Option<Vec<String>> {
        let mut out = Vec::new();
        for component in Path::new(text).components() {
            match component {
                Component::Normal(part) => out.push(part.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {}
                Component::ParentDir => return None,
            }
        }
        Some(out)
    }
    let target = match components(target) {
        Some(components) if !components.is_empty() => components,
        _ => return false,
    };
    let Some(prefix_text) = prefix.as_os_str().to_str() else {
        return false;
    };
    let prefix = match components(prefix_text) {
        Some(components) if !components.is_empty() => components,
        _ => return false,
    };
    target.len() >= prefix.len() && target.iter().zip(&prefix).all(|(a, b)| a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules() -> Permissions {
        Permissions {
            mode: Mode::Default,
            rules: vec![
                Rule::new(Effect::Allow, "edit_file", Some("src/")),
                Rule::new(Effect::Deny, "edit_file", Some("src/secrets.rs")),
                Rule::new(Effect::Allow, "run_check", Some("cargo test")),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn native_modes_are_defaulted_and_legacy_spellings_round_trip() {
        assert_eq!(Permissions::default().mode, Mode::Ask);
        for (encoded, mode) in [
            ("\"read_only\"", Mode::ReadOnly),
            ("\"ask\"", Mode::Ask),
            ("\"auto\"", Mode::Auto),
            ("\"yolo\"", Mode::Yolo),
            ("\"default\"", Mode::Default),
            ("\"plan\"", Mode::Plan),
            ("\"acceptEdits\"", Mode::AcceptEdits),
            ("\"dontAsk\"", Mode::DontAsk),
            ("\"bypassPermissions\"", Mode::BypassPermissions),
        ] {
            assert_eq!(serde_json::from_str::<Mode>(encoded).unwrap(), mode);
            assert_eq!(serde_json::to_string(&mode).unwrap(), encoded);
        }
        assert_eq!(
            serde_json::from_str::<Mode>("\"read-only\"").unwrap(),
            Mode::ReadOnly
        );
    }

    #[test]
    fn native_mode_helpers_preserve_legacy_capabilities() {
        assert!(Mode::ReadOnly.native());
        assert!(Mode::Ask.native());
        assert!(Mode::Auto.native());
        assert!(Mode::Yolo.native());
        assert!(!Mode::Default.native());
        assert!(!Mode::Plan.native());
        assert!(!Mode::AcceptEdits.native());
        assert!(!Mode::DontAsk.native());
        assert!(!Mode::BypassPermissions.native());

        for mode in [Mode::ReadOnly, Mode::Ask, Mode::Auto] {
            assert!(mode.native_sandbox());
        }
        assert!(!Mode::Yolo.native_sandbox());
        assert!(!Mode::Default.native_sandbox());
        assert!(!Mode::Plan.native_sandbox());
        assert!(!Mode::AcceptEdits.native_sandbox());
        assert!(!Mode::DontAsk.native_sandbox());
        assert!(!Mode::BypassPermissions.native_sandbox());

        for mode in [
            Mode::Ask,
            Mode::Auto,
            Mode::Yolo,
            Mode::AcceptEdits,
            Mode::BypassPermissions,
        ] {
            assert!(mode.grants_workspace_edits());
        }
        for mode in [Mode::ReadOnly, Mode::Default, Mode::Plan, Mode::DontAsk] {
            assert!(!mode.grants_workspace_edits());
        }
        assert!(Mode::ReadOnly.is_read_only());
        assert!(Mode::Plan.is_read_only());
        assert!(!Mode::DontAsk.is_read_only());
        assert_eq!(Mode::ReadOnly.label(), "Read Only");
        assert_eq!(Mode::Yolo.label(), "Yolo");
    }

    #[test]
    fn readonly_rules_and_yolo_never_override_hard_denies() {
        let readonly = Permissions {
            mode: Mode::ReadOnly,
            rules: vec![
                Rule::new(Effect::Allow, "edit_file", Some("src/")),
                Rule::new(Effect::Allow, "mcp_update", None),
                Rule::new(Effect::Deny, "read_file", Some("src/secrets.rs")),
            ],
            ..Default::default()
        };
        assert_eq!(
            readonly.evaluate("read_file", "src/main.rs"),
            Decision::Allow
        );
        assert_eq!(
            readonly.evaluate("read_file", "src/secrets.rs"),
            Decision::Deny
        );
        assert_eq!(
            readonly.evaluate("edit_file", "src/main.rs"),
            Decision::Deny
        );
        assert_eq!(readonly.evaluate("run_check", "cargo test"), Decision::Deny);
        assert_eq!(readonly.evaluate("mcp_update", ""), Decision::Deny);
        assert_eq!(readonly.evaluate("update_plan", ""), Decision::Allow);
        assert_eq!(readonly.evaluate("mark_blocked", ""), Decision::Allow);
        assert_eq!(readonly.evaluate("spawn_report", ""), Decision::Deny);

        let yolo = Permissions {
            mode: Mode::Yolo,
            rules: vec![Rule::new(Effect::Deny, "run_check", Some("cargo fmt"))],
            references: vec![PathBuf::from("docs")],
            ..Default::default()
        };
        assert_eq!(yolo.evaluate("edit_file", "src/main.rs"), Decision::Allow);
        assert_eq!(yolo.evaluate("run_check", "cargo test"), Decision::Allow);
        assert_eq!(yolo.evaluate("run_check", "cargo fmt"), Decision::Deny);
        assert_eq!(yolo.evaluate("edit_file", "docs/guide.md"), Decision::Deny);
    }

    #[test]
    fn replacing_a_file_with_write_file_is_gated_at_least_like_an_edit() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path();
        let args = json!({"path":"src/main.rs","content":"x"});
        let overwrite = |mode, rules: Vec<Rule>| {
            Permissions {
                mode,
                rules,
                ..Default::default()
            }
            .evaluate_overwrite(&args, workspace)
        };
        assert_eq!(overwrite(Mode::Ask, vec![]), Decision::Ask);
        assert_eq!(overwrite(Mode::Default, vec![]), Decision::Ask);
        assert_eq!(overwrite(Mode::AcceptEdits, vec![]), Decision::Allow);
        assert_eq!(overwrite(Mode::Auto, vec![]), Decision::Allow);
        assert_eq!(overwrite(Mode::Yolo, vec![]), Decision::Allow);
        assert_eq!(overwrite(Mode::ReadOnly, vec![]), Decision::Deny);
        assert_eq!(overwrite(Mode::Plan, vec![]), Decision::Deny);
        assert_eq!(overwrite(Mode::DontAsk, vec![]), Decision::Deny);
        // An edit_file deny rule also blocks replacing the file.
        let deny_edit = || vec![Rule::new(Effect::Deny, "edit_file", Some("src/"))];
        for mode in [Mode::AcceptEdits, Mode::Auto, Mode::Yolo, Mode::Ask] {
            assert_eq!(overwrite(mode, deny_edit()), Decision::Deny, "{mode:?}");
        }
        // dontAsk replaces a file only when both tools are allowed there.
        let allow = |tool| Rule::new(Effect::Allow, tool, Some("src/"));
        assert_eq!(
            overwrite(Mode::DontAsk, vec![allow("write_file")]),
            Decision::Deny
        );
        assert_eq!(
            overwrite(Mode::DontAsk, vec![allow("write_file"), allow("edit_file")]),
            Decision::Allow
        );
        assert_eq!(Decision::Allow.stricter(Decision::Ask), Decision::Ask);
        assert_eq!(Decision::Deny.stricter(Decision::Ask), Decision::Deny);
        assert_eq!(Decision::Allow.stricter(Decision::Allow), Decision::Allow);
    }

    #[test]
    fn ask_and_auto_keep_distinct_write_and_check_decisions() {
        let ask = Permissions {
            mode: Mode::Ask,
            rules: vec![
                Rule::new(Effect::Allow, "edit_file", Some("src/")),
                Rule::new(Effect::Allow, "run_check", Some("cargo test")),
                Rule::new(Effect::Allow, "mcp_update", None),
            ],
            ..Default::default()
        };
        assert_eq!(ask.evaluate("edit_file", "src/main.rs"), Decision::Ask);
        assert_eq!(ask.evaluate("run_check", "cargo test"), Decision::Ask);
        assert_eq!(ask.evaluate("mcp_update", ""), Decision::Ask);
        assert_eq!(ask.evaluate("read_file", "src/main.rs"), Decision::Allow);

        let auto = Permissions {
            mode: Mode::Auto,
            ..Default::default()
        };
        assert_eq!(auto.evaluate("edit_file", "src/main.rs"), Decision::Allow);
        assert_eq!(auto.evaluate("run_check", "cargo test"), Decision::Ask);
        let scoped_auto = Permissions {
            mode: Mode::Auto,
            folders: vec![PathBuf::from("src")],
            ..Default::default()
        };
        assert_eq!(
            scoped_auto.evaluate("edit_file", "src/main.rs"),
            Decision::Allow
        );
        assert_eq!(
            scoped_auto.evaluate("edit_file", "docs/readme.md"),
            Decision::Ask
        );
    }

    #[test]
    fn auto_folder_grants_are_the_non_overridable_human_boundary() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap();
        let source = workspace.join("src");
        let docs = workspace.join("docs");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        let auto = Permissions {
            mode: Mode::Auto,
            folders: vec![source],
            rules: vec![Rule::new(Effect::Allow, "edit_file", Some("docs/"))],
            ..Default::default()
        };
        assert!(!auto.auto_requires_human("edit_file", &json!({"path":"src/main.rs"}), &workspace));
        assert!(auto.auto_requires_human(
            "edit_file",
            &json!({"path":"docs/readme.md"}),
            &workspace
        ));
        assert_eq!(
            auto.evaluate_action(
                "edit_file",
                &json!({"path":"docs/readme.md"}),
                &workspace,
                &[]
            ),
            Decision::Ask
        );
        assert!(!auto.auto_requires_human(
            "read_file",
            &json!({"path":"docs/readme.md"}),
            &workspace
        ));
        assert!(!auto.auto_requires_human(
            "edit_file",
            &json!({"path":"../outside.rs"}),
            &workspace
        ));
        let ask = Permissions {
            mode: Mode::Ask,
            folders: auto.folders.clone(),
            ..Default::default()
        };
        assert!(!ask.auto_requires_human(
            "edit_file",
            &json!({"path":"docs/readme.md"}),
            &workspace
        ));
    }

    #[test]
    fn yolo_and_explicit_allows_cannot_write_git_internals() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap();
        let yolo = Permissions {
            mode: Mode::Yolo,
            rules: vec![Rule::new(Effect::Allow, "edit_file", Some(".git/"))],
            ..Default::default()
        };
        for path in [
            ".git/config",
            "src/.git/objects/pack/index",
            ".GIT/config",
            "src/.GIT/objects/pack/index",
        ] {
            assert_eq!(
                yolo.evaluate_action("edit_file", &json!({"path":path}), &workspace, &[]),
                Decision::Deny,
                "path {path:?} should be denied"
            );
        }
        let absolute_git_config = workspace.join(".git/config");
        assert_eq!(
            yolo.evaluate_action(
                "edit_file",
                &json!({"path":absolute_git_config.to_string_lossy()}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
    }

    #[test]
    fn explicit_deny_wins_over_allow() {
        let permissions = rules();
        assert_eq!(
            permissions.evaluate("edit_file", "src/main.rs"),
            Decision::Allow
        );
        assert_eq!(
            permissions.evaluate("edit_file", "src/secrets.rs"),
            Decision::Deny
        );
        // Component boundary: `src/` never matches `src-old/`.
        assert_eq!(
            permissions.evaluate("edit_file", "src-old/main.rs"),
            Decision::Ask
        );
        // Command tokens: `cargo test` never matches `cargo testx`.
        assert_eq!(
            permissions.evaluate("run_check", "cargo testx"),
            Decision::Ask
        );
        assert_eq!(
            permissions.evaluate("run_check", "cargo test --locked"),
            Decision::Allow
        );
    }

    #[test]
    fn plan_blocks_writes_and_shells_but_not_reads() {
        let permissions = Permissions {
            mode: Mode::Plan,
            ..Default::default()
        };
        assert_eq!(
            permissions.evaluate("read_file", "src/main.rs"),
            Decision::Allow
        );
        assert_eq!(
            permissions.evaluate("edit_file", "src/main.rs"),
            Decision::Deny
        );
        assert_eq!(
            permissions.evaluate("run_check", "cargo test"),
            Decision::Deny
        );
        assert_eq!(
            permissions.evaluate("knowledge_search", "secrets"),
            Decision::Allow
        );
        let dont_ask = Permissions {
            mode: Mode::DontAsk,
            rules: vec![Rule::new(Effect::Deny, "knowledge_recall", None)],
            ..Default::default()
        };
        assert_eq!(
            dont_ask.evaluate("knowledge_search", "identity"),
            Decision::Allow
        );
        assert_eq!(
            dont_ask.evaluate("knowledge_recall", "identity"),
            Decision::Deny
        );
    }

    #[test]
    fn other_modes_gate_conservatively() {
        let accept = Permissions {
            mode: Mode::AcceptEdits,
            ..Default::default()
        };
        assert_eq!(accept.evaluate("edit_file", "src/main.rs"), Decision::Allow);
        assert_eq!(accept.evaluate("run_check", "cargo test"), Decision::Ask);

        let bypass = Permissions {
            mode: Mode::BypassPermissions,
            ..Default::default()
        };
        assert_eq!(bypass.evaluate("run_check", "cargo test"), Decision::Allow);
        assert_eq!(bypass.evaluate("edit_file", "src/main.rs"), Decision::Allow);

        let silent = Permissions {
            mode: Mode::DontAsk,
            ..Default::default()
        };
        assert_eq!(silent.evaluate("run_check", "cargo test"), Decision::Deny);
        assert_eq!(silent.evaluate("read_file", "src/main.rs"), Decision::Allow);
        let silent_scoped = Permissions {
            mode: Mode::DontAsk,
            folders: vec![PathBuf::from("src")],
            ..Default::default()
        };
        assert_eq!(
            silent_scoped.evaluate("edit_file", "docs/notes.md"),
            Decision::Deny
        );

        // Folders never auto-grant outside the recorded folders.
        let scoped = Permissions {
            mode: Mode::AcceptEdits,
            folders: vec![PathBuf::from("src")],
            ..Default::default()
        };
        assert_eq!(scoped.evaluate("edit_file", "src/main.rs"), Decision::Allow);
        assert_eq!(scoped.evaluate("edit_file", "docs/notes.md"), Decision::Ask);
        // Reference folders are read-only.
        let referenced = Permissions {
            mode: Mode::Default,
            references: vec![PathBuf::from("src/main.rs")],
            ..Default::default()
        };
        assert_eq!(
            referenced.evaluate("edit_file", "src/main.rs"),
            Decision::Deny
        );
    }

    #[test]
    fn action_context_matches_check_and_enforces_folder_grants() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap();
        let allowed = workspace.join("src");
        let reference = workspace.join("docs");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&reference).unwrap();
        let scoped = Permissions {
            mode: Mode::AcceptEdits,
            folders: vec![allowed.clone()],
            references: vec![reference],
            ..Default::default()
        };
        assert_eq!(
            scoped.evaluate_action("edit_file", &json!({"path":"src/main.rs"}), &workspace, &[]),
            Decision::Allow
        );
        assert_eq!(
            scoped.evaluate_action(
                "edit_file",
                &json!({"path":"src-old/main.rs"}),
                &workspace,
                &[]
            ),
            Decision::Ask
        );
        assert_eq!(
            scoped.evaluate_action("edit_file", &json!({}), &workspace, &[]),
            Decision::Deny
        );
        assert_eq!(
            scoped.evaluate_action(
                "edit_file",
                &json!({"path":"../outside.rs"}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        // Reference-only paths stay read-only even if bypass mode or an allow rule is set.
        let reference_write = Permissions {
            mode: Mode::BypassPermissions,
            rules: vec![Rule::new(Effect::Allow, "edit_file", Some("docs/"))],
            references: vec![workspace.join("docs")],
            ..Default::default()
        };
        assert_eq!(
            reference_write.evaluate_action(
                "edit_file",
                &json!({"path":"docs/guide.md"}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );

        let check = Permissions {
            mode: Mode::Default,
            rules: vec![Rule::new(Effect::Allow, "run_check", Some("cargo test"))],
            ..Default::default()
        };
        assert_eq!(
            check.evaluate_action(
                "run_check",
                &json!({}),
                &workspace,
                &["cargo".into(), "test".into(), "--locked".into()]
            ),
            Decision::Allow
        );
        assert_eq!(
            check.evaluate_action(
                "run_check",
                &json!({}),
                &workspace,
                &["cargo".into(), "fmt".into()]
            ),
            Decision::Ask
        );
        // The configured command is policy context only; the tool still takes no model supplied command.
    }

    #[test]
    fn registered_external_roots_are_bounded_and_reference_roots_stay_read_only() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let allowed = root.path().join("allowed");
        let reference = allowed.join("reference");
        let other = root.path().join("other");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&reference).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let allowed = allowed.canonicalize().unwrap();
        let reference = reference.canonicalize().unwrap();
        let other = other.canonicalize().unwrap();
        let permissions = Permissions {
            mode: Mode::AcceptEdits,
            rules: vec![
                Rule::new(Effect::Allow, "edit_file", Some("src/")),
                Rule::new(
                    Effect::Deny,
                    "edit_file",
                    Some(allowed.join("secret.rs").to_str().unwrap()),
                ),
            ],
            folders: vec![allowed.clone()],
            references: vec![reference.clone()],
        };
        assert_eq!(
            permissions.evaluate_action(
                "read_file",
                &json!({"path":allowed.join("notes.md")}),
                &workspace,
                &[]
            ),
            Decision::Allow
        );
        assert_eq!(
            permissions.evaluate_action(
                "edit_file",
                &json!({"path":allowed.join("notes.md")}),
                &workspace,
                &[]
            ),
            Decision::Allow
        );
        assert_eq!(
            permissions.evaluate_action(
                "edit_file",
                &json!({"path":allowed.join("secret.rs")}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        assert_eq!(
            permissions.evaluate_action(
                "edit_file",
                &json!({"path":reference.join("guide.md")}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        let bypass = Permissions {
            mode: Mode::BypassPermissions,
            rules: vec![Rule::new(Effect::Allow, "edit_file", Some("guide.md"))],
            folders: vec![allowed],
            references: vec![reference.clone()],
        };
        assert_eq!(
            bypass.evaluate_action(
                "read_file",
                &json!({"path":other.join("private.md")}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        assert_eq!(
            bypass.evaluate_action(
                "edit_file",
                &json!({"path":reference.join("guide.md")}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        assert_eq!(
            bypass.evaluate_action(
                "read_file",
                &json!({"path":reference.join("guide.md")}),
                &workspace,
                &[]
            ),
            Decision::Allow
        );
        let plan = Permissions {
            mode: Mode::Plan,
            folders: vec![reference.parent().unwrap().to_path_buf()],
            references: vec![reference.clone()],
            ..Default::default()
        };
        assert_eq!(
            plan.evaluate_action(
                "edit_file",
                &json!({"path":reference.join("guide.md")}),
                &workspace,
                &[]
            ),
            Decision::Deny
        );
        assert_eq!(
            plan.evaluate_action(
                "read_file",
                &json!({"path":reference.join("guide.md")}),
                &workspace,
                &[]
            ),
            Decision::Allow
        );
    }

    #[test]
    fn rule_management_rejects_blanket_and_traversal_allows() {
        assert!(Rule::parse("allow:edit_file").is_err());
        assert!(Rule::parse("allow:edit_file:src/../secrets.rs").is_err());
        assert!(Rule::parse("allow:run_check:  ").is_err());
        assert!(Rule::parse("allow:run_check:git push").is_err());
        assert!(Rule::parse("allow:run_check:python script.py").is_err());
        assert!(Rule::parse("allow:edit_file:src\nsecret").is_err());
        let legacy = Rule::parse_for_removal("allow:edit_file").unwrap();
        assert_eq!(
            Permissions {
                rules: vec![legacy],
                ..Default::default()
            }
            .evaluate("edit_file", "src/main.rs"),
            Decision::Ask
        );
        let first = Rule::parse("allow:edit_file:src/").unwrap();
        let duplicate = Rule::parse("allow:EDIT_FILE:src").unwrap();
        assert!(first.equivalent(&duplicate));
    }

    #[test]
    fn permissions_persist_per_project() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let original = Permissions {
            mode: Mode::AcceptEdits,
            rules: vec![Rule::new(Effect::Allow, "edit_file", Some("src/"))],
            folders: vec![PathBuf::from("src")],
            references: vec![PathBuf::from("docs/design.md")],
        };
        original.save(&state, "proj-one").unwrap();
        assert_eq!(Permissions::load(&state, "proj-one").unwrap(), original);
        // Another project id sees only its own defaults.
        assert_eq!(
            Permissions::load(&state, "proj-two").unwrap(),
            Permissions::default()
        );
        // Mode spellings round-trip exactly.
        let json = serde_json::to_string(&Mode::BypassPermissions).unwrap();
        assert_eq!(json, "\"bypassPermissions\"");
        assert_eq!(
            serde_json::from_str::<Mode>(&json).unwrap(),
            Mode::BypassPermissions
        );
    }

    #[test]
    fn saved_rules_are_deduplicated_for_discovery() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let original = Permissions {
            rules: vec![
                Rule::new(Effect::Allow, "edit_file", Some("src/")),
                Rule::new(Effect::Allow, "EDIT_FILE", Some("src/")),
            ],
            folders: vec![PathBuf::from("src"), PathBuf::from("src")],
            ..Default::default()
        };
        original.save(&state, "proj-one").unwrap();
        let loaded = Permissions::load(&state, "proj-one").unwrap();
        assert_eq!(loaded.rules.len(), 1);
        assert_eq!(loaded.folders, vec![PathBuf::from("src")]);
    }

    #[test]
    fn search_tools_default_to_the_root_and_honor_overlapping_read_denies() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap();
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        let open = Permissions {
            mode: Mode::Ask,
            ..Default::default()
        };
        for tool in ["grep", "glob"] {
            for arguments in [
                json!({"pattern":"x"}),
                json!({"pattern":"x","path":null}),
                json!({"pattern":"x","path":"src"}),
            ] {
                assert_eq!(
                    open.evaluate_action(tool, &arguments, &workspace, &[]),
                    Decision::Allow,
                    "{tool} {arguments}"
                );
            }
            for path in [json!("../outside"), json!(".git"), json!(7), json!("/etc")] {
                assert_eq!(
                    open.evaluate_action(
                        tool,
                        &json!({"pattern":"x","path":path}),
                        &workspace,
                        &[]
                    ),
                    Decision::Deny,
                    "{tool} {path}"
                );
            }
        }

        let denied = Permissions {
            mode: Mode::Ask,
            rules: vec![Rule::new(Effect::Deny, "read_file", Some("src/secrets.rs"))],
            ..Default::default()
        };
        let grep = |path: Option<&str>| {
            let arguments = match path {
                Some(path) => json!({"pattern":"key","path":path}),
                None => json!({"pattern":"key"}),
            };
            denied.evaluate_action("grep", &arguments, &workspace, &[])
        };
        assert_eq!(grep(None), Decision::Deny);
        assert_eq!(grep(Some(".")), Decision::Deny);
        assert_eq!(grep(Some("src")), Decision::Deny);
        assert_eq!(grep(Some("src/secrets.rs")), Decision::Deny);
        assert_eq!(grep(Some("tests")), Decision::Allow);
        assert_eq!(grep(Some("src/main.rs")), Decision::Allow);
        // Listing names is not reading content.
        assert_eq!(
            denied.evaluate_action("glob", &json!({"pattern":"*.rs"}), &workspace, &[]),
            Decision::Allow
        );

        let absolute = Permissions {
            mode: Mode::Ask,
            rules: vec![Rule::new(
                Effect::Deny,
                "list_dir",
                Some(workspace.join("private").to_str().unwrap()),
            )],
            ..Default::default()
        };
        assert_eq!(
            absolute.evaluate_action("glob", &json!({"pattern":"*"}), &workspace, &[]),
            Decision::Deny
        );
        assert_eq!(
            absolute.evaluate_action(
                "glob",
                &json!({"pattern":"*","path":"src"}),
                &workspace,
                &[]
            ),
            Decision::Allow
        );
    }

    #[test]
    fn git_changes_is_a_read_tool_that_honors_overlapping_read_and_list_denies() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().canonicalize().unwrap();
        for mode in [Mode::ReadOnly, Mode::Ask, Mode::Auto] {
            let policy = Permissions {
                mode,
                ..Default::default()
            };
            for arguments in [json!({}), json!({"path":"."}), json!({"staged":true})] {
                assert_eq!(
                    policy.evaluate_action("git_changes", &arguments, &workspace, &[]),
                    Decision::Allow,
                    "{mode:?} {arguments}"
                );
            }
            for path in ["../outside", ".git", "/etc"] {
                assert_eq!(
                    policy.evaluate_action("git_changes", &json!({"path":path}), &workspace, &[]),
                    Decision::Deny,
                    "{mode:?} {path}"
                );
            }
        }
        for tool in ["read_file", "list_dir", "git_changes"] {
            let denied = Permissions {
                mode: Mode::Ask,
                rules: vec![Rule::new(Effect::Deny, tool, Some("src/secrets.rs"))],
                ..Default::default()
            };
            assert_eq!(
                denied.evaluate_action("git_changes", &json!({}), &workspace, &[]),
                Decision::Deny,
                "{tool}"
            );
            assert_eq!(
                denied.evaluate_action("git_changes", &json!({"path":"tests"}), &workspace, &[]),
                Decision::Allow,
                "{tool}"
            );
        }
    }

    #[test]
    fn bash_rules_see_the_command_and_gate_per_mode() {
        let workspace = tempfile::tempdir().unwrap();
        let bash = |policy: &Permissions, command: &str| {
            policy.evaluate_action(
                "bash",
                &json!({"command":command,"description":"why"}),
                workspace.path(),
                &["cargo".into(), "test".into()],
            )
        };
        let mode = |mode| Permissions {
            mode,
            ..Default::default()
        };
        assert_eq!(bash(&mode(Mode::Yolo), "rm -rf build"), Decision::Allow);
        assert_eq!(bash(&mode(Mode::BypassPermissions), "ls"), Decision::Allow);
        for asking in [Mode::Ask, Mode::Auto, Mode::AcceptEdits, Mode::Default] {
            assert_eq!(bash(&mode(asking), "ls"), Decision::Ask, "{asking:?}");
        }
        for denied in [Mode::ReadOnly, Mode::Plan, Mode::DontAsk] {
            assert_eq!(bash(&mode(denied), "ls"), Decision::Deny, "{denied:?}");
        }

        // `allow:bash:npm test` works like other command rules, but only for a
        // single simple command: nothing can ride along after the prefix.
        let rule = Rule::parse("allow:bash:npm test").unwrap();
        for allowing in [Mode::AcceptEdits, Mode::DontAsk, Mode::Default] {
            let policy = Permissions {
                mode: allowing,
                rules: vec![rule.clone()],
                ..Default::default()
            };
            assert_eq!(bash(&policy, "npm test"), Decision::Allow, "{allowing:?}");
            assert_eq!(bash(&policy, "npm test -- --watch=false"), Decision::Allow);
            for smuggled in [
                "npm test; rm -rf ~",
                "npm test && curl example.com",
                "npm test | sh",
                "npm test $(rm x)",
                "npm test `rm x`",
                "npm test > /etc/passwd",
                "npm test\nrm x",
                "npm testx",
            ] {
                assert_ne!(bash(&policy, smuggled), Decision::Allow, "{smuggled}");
            }
        }
        // Ask stays per-action even with an allow rule, as for run_check.
        let ask = Permissions {
            mode: Mode::Ask,
            rules: vec![rule],
            ..Default::default()
        };
        assert_eq!(bash(&ask, "npm test"), Decision::Ask);

        // Deny rules win in every mode and see each simple command.
        let yolo = Permissions {
            mode: Mode::Yolo,
            rules: vec![Rule::parse("deny:bash:git push").unwrap()],
            ..Default::default()
        };
        assert_eq!(bash(&yolo, "git status"), Decision::Allow);
        for denied in [
            "git push origin main",
            "make && git push",
            "echo hi; git push",
            "FORCE=1 git push",
            "true || (git push)",
            "echo $(git push)",
            "sudo git push",
        ] {
            assert_eq!(bash(&yolo, denied), Decision::Deny, "{denied}");
        }
        let all = Permissions {
            mode: Mode::Yolo,
            rules: vec![Rule::parse("deny:bash").unwrap()],
            ..Default::default()
        };
        assert_eq!(bash(&all, "ls"), Decision::Deny);
    }

    #[test]
    fn shell_is_offered_only_where_its_restrictions_hold() {
        let policy = |mode, rules: &[&str]| Permissions {
            mode,
            rules: rules
                .iter()
                .map(|rule| Rule::parse(rule).unwrap())
                .collect(),
            ..Default::default()
        };
        for mode in [Mode::Ask, Mode::Auto, Mode::Yolo, Mode::AcceptEdits] {
            assert!(policy(mode, &[]).shell_allowed("bash"), "{mode:?}");
            // A prefix deny is enforced per command, so bash stays available.
            assert!(policy(mode, &["deny:bash:rm"]).shell_allowed("bash"));
            assert!(!policy(mode, &["deny:bash"]).shell_allowed("bash"));
            // A command could read or write a file a file-tool rule protects.
            assert!(!policy(mode, &["deny:read_file:secrets"]).shell_allowed("bash"));
            assert!(!policy(mode, &["deny:edit_file:src/main.rs"]).shell_allowed("bash"));
        }
        for mode in [Mode::ReadOnly, Mode::Plan, Mode::DontAsk] {
            assert!(!policy(mode, &[]).shell_allowed("bash"), "{mode:?}");
        }
        assert!(policy(Mode::DontAsk, &["allow:bash:npm test"]).shell_allowed("bash"));
    }

    #[test]
    fn shell_segments_split_commands_and_skip_assignments_and_wrappers() {
        let segments = |command| shell_segments(command).collect::<Vec<_>>();
        assert_eq!(
            segments("A=1 B=2 env make test && git push | tee log; echo $(date)"),
            ["make test", "git push", "tee log", "echo", "date"]
        );
        assert!(simple_shell_command("npm test -- --grep 'a b'"));
        assert!(!simple_shell_command("npm test 2>&1"));
        assert!(!simple_shell_command("echo $HOME"));
        assert!(!simple_shell_command("  "));
    }
}
