//! Persistent per-project permission modes, rules, folders, and references.
//!
//! State lives under `crate::state::private_dir` and is keyed by project id.
//! The module never touches the project workspace: `folders` and `references`
//! are recorded as metadata and used only for conservative gating decisions,
//! and nothing is auto-granted from them.

use std::path::{Component, Path, PathBuf};

use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

const READ_ONLY_TOOLS: &[&str] = &["list_dir", "read_file", "glob", "grep"];
const WRITE_TOOLS: &[&str] = &["edit_file", "write_file", "edit", "write", "apply_patch"];
const SHELL_TOOLS: &[&str] = &["run_check", "run_command", "bash", "shell", "run", "exec"];

/// Permission mode with stable spellings preserved on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum Mode {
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

/// A permission rule scoped to one tool, optionally to a command or path prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub effect: Effect,
    pub tool: String,
    pub prefix: Option<String>,
}

impl Rule {
    pub fn new(effect: Effect, tool: &str, prefix: Option<&str>) -> Self {
        Self {
            effect,
            tool: tool.to_owned(),
            prefix: prefix.map(str::to_owned),
        }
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
            mode: Mode::Default,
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
            crate::state::read(&file)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, data: &Path, project_id: &str) -> Result<()> {
        let file = Self::state_file(data, project_id)?;
        crate::state::write(&file, self, false)
    }

    pub fn evaluate(&self, tool: &str, target: &str) -> Decision {
        // 1. Explicit deny always takes priority.
        if self
            .rules
            .iter()
            .any(|r| r.effect == Effect::Deny && r.matches(tool, target))
        {
            return Decision::Deny;
        }
        // 4. Plan mode blocks every write or shell action.
        if self.mode == Mode::Plan && (is_tool(tool, WRITE_TOOLS) || is_tool(tool, SHELL_TOOLS)) {
            return Decision::Deny;
        }
        // 2. Explicit allow rules next.
        if self
            .rules
            .iter()
            .any(|r| r.effect == Effect::Allow && r.matches(tool, target))
        {
            return Decision::Allow;
        }
        // 3. Read-only tools are allowed (explicit denies above already ran).
        if is_tool(tool, READ_ONLY_TOOLS) {
            return Decision::Allow;
        }
        // 5. Bypass mode explicitly authorizes tools.
        if self.mode == Mode::BypassPermissions {
            return Decision::Allow;
        }
        // 6. Folders gate write tools by path component; never auto-grant
        //    anything outside the recorded folders.
        if is_tool(tool, WRITE_TOOLS)
            && !target.is_empty()
            && !self.folders.is_empty()
            && !self
                .folders
                .iter()
                .any(|folder| path_starts_with(target, folder))
        {
            return Decision::Ask;
        }
        // 7. acceptEdits authorizes edit/write tools.
        if self.mode == Mode::AcceptEdits && is_tool(tool, WRITE_TOOLS) {
            return Decision::Allow;
        }
        // 8. dontAsk denies whenever no rule matched above.
        if self.mode == Mode::DontAsk {
            return Decision::Deny;
        }
        // 9. default and auto ask.
        Decision::Ask
    }
}

impl Rule {
    fn matches(&self, tool: &str, target: &str) -> bool {
        if !tool.eq_ignore_ascii_case(&self.tool) {
            return false;
        }
        match &self.prefix {
            None => true,
            Some(prefix) => prefix_matches(prefix, target),
        }
    }
}

fn is_tool(tool: &str, known: &[&str]) -> bool {
    known.iter().any(|name| tool.eq_ignore_ascii_case(name))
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

        // Folders never auto-grant outside the recorded folders.
        let scoped = Permissions {
            mode: Mode::AcceptEdits,
            folders: vec![PathBuf::from("src")],
            ..Default::default()
        };
        assert_eq!(scoped.evaluate("edit_file", "src/main.rs"), Decision::Allow);
        assert_eq!(scoped.evaluate("edit_file", "docs/notes.md"), Decision::Ask);
        // References are metadata only and never grant.
        let referenced = Permissions {
            mode: Mode::Default,
            references: vec![PathBuf::from("src/main.rs")],
            ..Default::default()
        };
        assert_eq!(
            referenced.evaluate("edit_file", "src/main.rs"),
            Decision::Ask
        );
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
}
