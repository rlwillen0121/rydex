use anyhow::{Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub mod grants;

use crate::trace::Trace;

#[derive(Clone, Copy, Default, ValueEnum)]
enum Refusal {
    #[default]
    Deny,
    Fail,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum Question {
    #[default]
    Fail,
    Conservative,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum Proposal {
    #[default]
    Decline,
    Fail,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum Merge {
    #[default]
    Hold,
    Fail,
}

#[derive(Args, Clone, Default)]
pub struct Policy {
    #[arg(long, value_enum)]
    on_permission: Option<Refusal>,
    #[arg(long, value_enum)]
    on_rules: Option<Refusal>,
    #[arg(long, value_enum)]
    on_mcp_install: Option<Refusal>,
    #[arg(long, value_enum)]
    on_question: Option<Question>,
    #[arg(long, value_enum)]
    on_proposal: Option<Proposal>,
    #[arg(long, value_enum)]
    on_merge: Option<Merge>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(0..=10_000))]
    max_auto_denials: Option<u32>,
    #[arg(long)]
    allow_unmerged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Question,
    Permission,
    Rules,
    McpInstall,
    Proposal,
    Merge,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Permission => "permission",
            Self::Rules => "permission rule",
            Self::McpInstall => "connector installation",
            Self::Proposal => "proposal",
            Self::Merge => "merge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub kind: Kind,
    pub request: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "answer", rename_all = "lowercase")]
pub enum Reply {
    Answer(String),
    Approve,
    Decline,
    Hold,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalChoice {
    Once,
    Session,
    Project,
    Deny,
}

impl ApprovalChoice {
    pub const ALL: [Self; 4] = [Self::Once, Self::Session, Self::Project, Self::Deny];

    pub fn label(self) -> &'static str {
        match self {
            Self::Once => "Allow once",
            Self::Session => "Allow for this session",
            Self::Project => "Always allow in this project",
            Self::Deny => "Deny",
        }
    }
}

impl Card {
    /// Build a narrowly replayable native permission receipt. Command argv is
    /// fingerprinted instead of copied into the card so it cannot leak through
    /// run metadata or decision output.
    pub fn for_tool(
        tool: &str,
        arguments: &Value,
        target: &str,
        workspace: &Path,
        check_argv: &[String],
        preimage_sha256: Option<&str>,
    ) -> Option<Self> {
        let workspace = canonical_workspace(workspace)?;
        let workspace_text = workspace.to_str()?;
        let mut request = json!({
            "tool": tool,
            "arguments": arguments,
            "workspace": workspace_text,
        });
        match tool {
            "run_check" => {
                if arguments != &json!({}) || preimage_sha256.is_some() {
                    return None;
                }
                request["target"] = json!("configured check");
                request["check_argv_sha256"] = json!(argv_sha256(check_argv)?);
            }
            "edit_file" => {
                if arguments["path"].as_str().is_none()
                    || !preimage_sha256.is_some_and(valid_sha256)
                {
                    return None;
                }
                request["target"] = json!(target);
                request["preimage_sha256"] = json!(preimage_sha256?);
            }
            "write_file" => {
                // A replacement binds the file it replaces; a create has none.
                if arguments["path"].as_str().is_none()
                    || arguments["content"].as_str().is_none()
                    || preimage_sha256.is_some_and(|digest| !valid_sha256(digest))
                {
                    return None;
                }
                request["target"] = json!(target);
                if let Some(digest) = preimage_sha256 {
                    request["preimage_sha256"] = json!(digest);
                }
            }
            "read_file" => {
                if !bounded_read_arguments(arguments) || preimage_sha256.is_some() {
                    return None;
                }
                request["target"] = json!(target);
            }
            "bash" => {
                if !shell_arguments(arguments) || preimage_sha256.is_some() {
                    return None;
                }
                request["target"] = arguments["command"].clone();
            }
            _ => return None,
        }
        Some(Self {
            kind: Kind::Permission,
            request,
            tool_call_id: None,
        })
    }

    pub fn validate_reply(&self, reply: &Reply) -> Result<()> {
        match reply {
            Reply::Answer(answer) => ensure!(
                self.kind == Kind::Question
                    && !answer.trim().is_empty()
                    && answer.len() <= 16 * 1024,
                "provide a question answer of 1 to 16384 bytes"
            ),
            Reply::Approve => {
                if self.kind == Kind::Permission
                    && self.request["tool"] == "edit_file"
                    && self.approved_call().is_none()
                {
                    anyhow::bail!(
                        "saved edit request has no preimage; decline it and resume the session to request a fresh attempt"
                    );
                }
                ensure!(
                    self.approved_call().is_some(),
                    "one-time approval needs a bounded read, edit, file write, exact check, or shell command receipt"
                );
            }
            Reply::Hold => ensure!(self.kind == Kind::Merge, "hold applies to merge reviews"),
            Reply::Decline => {}
        }
        Ok(())
    }

    pub fn approved_call(&self) -> Option<Approval> {
        let tool = self.request["tool"].as_str()?;
        let arguments = self.request.get("arguments")?;
        if self.kind != Kind::Permission {
            return None;
        }
        let preimage_sha256 = match tool {
            "edit_file" => {
                let digest = self.request["preimage_sha256"].as_str()?;
                if !valid_sha256(digest) {
                    return None;
                }
                Some(digest.to_owned())
            }
            "write_file" => match self.request.get("preimage_sha256") {
                None => None,
                Some(digest) => {
                    let digest = digest.as_str().filter(|digest| valid_sha256(digest))?;
                    Some(digest.to_owned())
                }
            },
            "read_file" => {
                if !bounded_read_arguments(arguments)
                    || self.request.get("preimage_sha256").is_some()
                {
                    return None;
                }
                None
            }
            "bash" => {
                if !shell_arguments(arguments) || self.request.get("preimage_sha256").is_some() {
                    return None;
                }
                None
            }
            "run_check" => {
                if arguments != &json!({}) || self.request.get("preimage_sha256").is_some() {
                    return None;
                }
                let workspace = self.request["workspace"].as_str()?;
                let workspace_path = Path::new(workspace);
                if !workspace_path.is_absolute() || !is_canonical_workspace(workspace_path) {
                    return None;
                }
                let digest = self.request["check_argv_sha256"].as_str()?;
                if !valid_sha256(digest) {
                    return None;
                }
                return Some(Approval {
                    tool: tool.to_owned(),
                    arguments: arguments.clone(),
                    preimage_sha256: None,
                    workspace: Some(PathBuf::from(workspace)),
                    check_argv_sha256: Some(digest.to_owned()),
                });
            }
            _ => return None,
        };
        let workspace = self
            .request
            .get("workspace")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        if workspace
            .as_deref()
            .is_some_and(|path| !is_canonical_workspace(path))
            || self.request.get("check_argv_sha256").is_some()
            || (matches!(tool, "read_file" | "bash") && workspace.is_none())
        {
            return None;
        }
        Some(Approval {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            preimage_sha256,
            workspace,
            check_argv_sha256: None,
        })
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn bounded_read_arguments(arguments: &Value) -> bool {
    arguments.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|path| {
                    !path.is_empty()
                        && path.len() <= 4096
                        && !path.chars().any(char::is_control)
                        && !path.contains('\0')
                })
    })
}

/// A `bash` call with a bounded command string and only its known fields.
fn shell_arguments(arguments: &Value) -> bool {
    arguments.as_object().is_some_and(|object| {
        object
            .keys()
            .all(|key| matches!(key.as_str(), "command" | "timeout_seconds" | "description"))
            && object
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| {
                    !command.trim().is_empty()
                        && command.len() <= 64 * 1024
                        && !command.contains('\0')
                })
    })
}

#[derive(Clone)]
pub struct Approval {
    pub tool: String,
    pub arguments: Value,
    pub preimage_sha256: Option<String>,
    workspace: Option<PathBuf>,
    check_argv_sha256: Option<String>,
}

impl Approval {
    /// Confirm that a saved one-time receipt still names this exact action.
    /// Native read and check receipts bind the canonical working directory;
    /// checks also bind a fingerprint of the full argv. Legacy file receipts
    /// continue to rely on exact arguments plus the write-time preimage check.
    pub fn matches(
        &self,
        tool: &str,
        arguments: &Value,
        workspace: &Path,
        check_argv: &[String],
    ) -> bool {
        if self.tool != tool || self.arguments != *arguments {
            return false;
        }
        match (&self.workspace, &self.check_argv_sha256) {
            (Some(approved_workspace), Some(approved_argv)) if tool == "run_check" => {
                canonical_workspace(workspace).as_ref() == Some(approved_workspace)
                    && argv_sha256(check_argv).as_ref() == Some(approved_argv)
            }
            (None, None) if !matches!(tool, "run_check" | "read_file" | "bash") => true,
            (Some(approved_workspace), None) if tool != "run_check" => {
                canonical_workspace(workspace).as_ref() == Some(approved_workspace)
            }
            _ => false,
        }
    }
}

fn canonical_workspace(workspace: &Path) -> Option<PathBuf> {
    let workspace = workspace.canonicalize().ok()?;
    workspace.is_dir().then_some(workspace)
}

fn is_canonical_workspace(workspace: &Path) -> bool {
    canonical_workspace(workspace).as_deref() == Some(workspace)
}

fn argv_sha256(argv: &[String]) -> Option<String> {
    if argv.is_empty()
        || argv.len() > 128
        || argv
            .iter()
            .any(|arg| arg.len() > 16 * 1024 || arg.contains('\0'))
        || argv.iter().map(String::len).sum::<usize>() > 64 * 1024
    {
        return None;
    }
    let encoded = serde_json::to_vec(argv).ok()?;
    Some(format!("{:x}", Sha256::digest(encoded)))
}

#[derive(Debug)]
pub struct NeedsDecision(pub Card);

impl std::fmt::Display for NeedsDecision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "run needs a {} decision", self.0.kind.label())
    }
}

impl std::error::Error for NeedsDecision {}

pub struct Decisions<'a> {
    policy: &'a Policy,
    denials: u32,
}

impl Policy {
    pub fn run(&self) -> Decisions<'_> {
        Decisions {
            policy: self,
            denials: 0,
        }
    }

    pub fn worker_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        push_choice(&mut args, "--on-permission", self.on_permission);
        push_choice(&mut args, "--on-rules", self.on_rules);
        push_choice(&mut args, "--on-mcp-install", self.on_mcp_install);
        push_choice(&mut args, "--on-question", self.on_question);
        push_choice(&mut args, "--on-proposal", self.on_proposal);
        push_choice(&mut args, "--on-merge", self.on_merge);
        if let Some(maximum) = self.max_auto_denials {
            args.extend(["--max-auto-denials".into(), maximum.to_string()]);
        }
        if self.allow_unmerged {
            args.push("--allow-unmerged".into());
        }
        args
    }
}

fn push_choice<T: ValueEnum>(args: &mut Vec<String>, flag: &str, choice: Option<T>) {
    if let Some(value) = choice.and_then(|choice| choice.to_possible_value()) {
        args.extend([flag.to_owned(), value.get_name().to_owned()]);
    }
}

impl Decisions<'_> {
    pub fn tools() -> impl Iterator<Item = Value> {
        [
            ("ask_user", "Ask for a user decision when safe progress depends on it."),
            ("request_permission_rule", "Request a persistent permission rule for human review."),
            ("request_mcp_install", "Request authorization to install a connector."),
            ("propose_change", "Submit a proposed change that requires human approval."),
        ].into_iter().map(|(name, description)| json!({
            "type":"function","function":{
                "name":name,"description":description,"parameters":{
                "type":"object", "properties":{"request":{"type":"string"}}, "required":["request"]
            }}
        }))
    }

    pub fn handles(name: &str) -> bool {
        matches!(
            name,
            "ask_user" | "request_permission_rule" | "request_mcp_install" | "propose_change"
        )
    }

    pub fn execute(&mut self, name: &str, encoded: &str, trace: &mut Trace) -> Result<Value> {
        let input: Value = serde_json::from_str(encoded)?;
        let request = input["request"].as_str().unwrap_or_default();
        ensure!(
            !request.trim().is_empty() && request.len() <= 16 * 1024,
            "provide a bounded request"
        );
        match name {
            "ask_user" => {
                let fail = matches!(self.policy.on_question.unwrap_or_default(), Question::Fail);
                self.resolve(
                    Kind::Question,
                    json!(request),
                    fail,
                    false,
                    "conservative",
                    trace,
                )?;
                Ok(
                    json!({"selected":[],"message":"No user decision is available. Use a reversible approach that needs no approval, or stop and report the decision needed."}),
                )
            }
            "request_permission_rule" => {
                let fail = matches!(self.policy.on_rules.unwrap_or_default(), Refusal::Fail);
                self.resolve(Kind::Rules, json!(request), fail, true, "deny", trace)?;
                Ok(json!({"approved":false}))
            }
            "request_mcp_install" => {
                let fail = matches!(
                    self.policy.on_mcp_install.unwrap_or_default(),
                    Refusal::Fail
                );
                self.resolve(Kind::McpInstall, json!(request), fail, true, "deny", trace)?;
                Ok(json!({"approved":false}))
            }
            "propose_change" => {
                let fail = matches!(self.policy.on_proposal.unwrap_or_default(), Proposal::Fail);
                self.resolve(Kind::Proposal, json!(request), fail, true, "decline", trace)?;
                Ok(json!({"approved":false}))
            }
            _ => unreachable!("only exposed decision tools are routed here"),
        }
    }

    pub fn permission(
        &mut self,
        name: &str,
        target: &str,
        arguments: &Value,
        preimage_sha256: Option<&str>,
        trace: &mut Trace,
    ) -> Result<()> {
        let fail = matches!(self.policy.on_permission.unwrap_or_default(), Refusal::Fail);
        let mut request = json!({"tool":name,"target":target,"arguments":arguments});
        if let Some(preimage_sha256) = preimage_sha256 {
            request["preimage_sha256"] = json!(preimage_sha256);
        }
        self.resolve(Kind::Permission, request, fail, true, "deny", trace)
    }

    pub fn merges(&mut self, pending: Value, trace: &mut Trace) -> Result<bool> {
        let fail = matches!(self.policy.on_merge.unwrap_or_default(), Merge::Fail);
        self.resolve(Kind::Merge, pending, fail, false, "hold", trace)?;
        Ok(self.policy.allow_unmerged)
    }

    fn resolve(
        &mut self,
        kind: Kind,
        request: Value,
        fail: bool,
        refusal: bool,
        resolution: &'static str,
        trace: &mut Trace,
    ) -> Result<()> {
        if refusal && !fail {
            self.denials += 1;
        }
        let fail = fail || (refusal && self.denials >= self.policy.max_auto_denials.unwrap_or(5));
        let outcome = if fail { "needs_decision" } else { resolution };
        trace.record(
            "decision",
            json!({"kind":kind.label(),"request":request,"outcome":outcome}),
        )?;
        if fail {
            return Err(NeedsDecision(Card {
                kind,
                request,
                tool_call_id: None,
            })
            .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_edit_approval_requires_a_fingerprint_but_create_only_write_does_not() {
        let arguments = json!({"path":"src/main.rs","old":"value = 1","new":"value = 2"});
        let old_edit = Card {
            kind: Kind::Permission,
            request: json!({"tool":"edit_file","arguments":arguments.clone()}),
            tool_call_id: Some("old-call".into()),
        };
        assert!(old_edit.approved_call().is_none());
        assert!(old_edit.validate_reply(&Reply::Approve).is_err());

        let digest = "a".repeat(64);
        let edit = Card {
            request: json!({
                "tool":"edit_file",
                "arguments":arguments,
                "preimage_sha256":digest.clone()
            }),
            ..old_edit
        };
        assert_eq!(
            edit.approved_call()
                .and_then(|approval| approval.preimage_sha256),
            Some(digest)
        );

        let write = Card {
            kind: Kind::Permission,
            request: json!({
                "tool":"write_file",
                "arguments":{"path":"src/new.rs","content":"new"}
            }),
            tool_call_id: None,
        };
        assert!(
            write
                .approved_call()
                .is_some_and(|approval| approval.preimage_sha256.is_none())
        );
    }

    #[test]
    fn native_check_receipt_binds_arguments_cwd_and_exact_argv_without_persisting_argv() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().canonicalize().unwrap();
        let argv = vec!["cargo".into(), "test".into(), "--workspace".into()];
        let card = Card::for_tool(
            "run_check",
            &json!({}),
            "cargo test --workspace",
            &workspace,
            &argv,
            None,
        )
        .unwrap();
        assert_eq!(card.request["target"], "configured check");
        assert!(card.request.get("check_argv").is_none());
        assert!(
            !serde_json::to_string(&card)
                .unwrap()
                .contains("--workspace")
        );
        assert!(card.validate_reply(&Reply::Approve).is_ok());

        let saved = serde_json::to_string(&card).unwrap();
        let card: Card = serde_json::from_str(&saved).unwrap();
        let approval = card.approved_call().unwrap();
        assert!(approval.matches("run_check", &json!({}), &workspace, &argv));
        assert!(!approval.matches(
            "run_check",
            &json!({"command":"cargo test"}),
            &workspace,
            &argv
        ));
        assert!(!approval.matches(
            "run_check",
            &json!({}),
            &workspace,
            &["cargo".into(), "test".into()]
        ));
        let other_workspace = tempfile::tempdir().unwrap();
        assert!(!approval.matches("run_check", &json!({}), other_workspace.path(), &argv));
    }

    #[test]
    fn native_receipt_constructor_rejects_unbounded_or_unreplayable_actions() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().canonicalize().unwrap();
        assert!(
            Card::for_tool(
                "run_check",
                &json!({"extra":true}),
                "check",
                &workspace,
                &["cargo".into(), "test".into()],
                None,
            )
            .is_none()
        );
        assert!(Card::for_tool("run_check", &json!({}), "check", &workspace, &[], None,).is_none());
        assert!(
            Card::for_tool(
                "mcp_update",
                &json!({"id":"x"}),
                "external action",
                &workspace,
                &[],
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn native_file_receipts_keep_legacy_preimage_and_create_only_checks() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().canonicalize().unwrap();
        let args = json!({"path":"src/main.rs","edits":[{"old":"a","new":"b"}]});
        let digest = "b".repeat(64);
        let card = Card::for_tool(
            "edit_file",
            &args,
            "src/main.rs",
            &workspace,
            &[],
            Some(&digest),
        )
        .unwrap();
        let approval = card.approved_call().unwrap();
        assert_eq!(approval.preimage_sha256.as_deref(), Some(digest.as_str()));
        assert!(approval.matches("edit_file", &args, &workspace, &[]));
        assert!(!approval.matches(
            "edit_file",
            &json!({"path":"src/other.rs","edits":[{"old":"a","new":"b"}]}),
            &workspace,
            &[]
        ));
        assert!(
            Card::for_tool("edit_file", &args, "src/main.rs", &workspace, &[], None,).is_none()
        );

        let write_args = json!({"path":"src/new.rs","content":"new"});
        let write = Card::for_tool(
            "write_file",
            &write_args,
            "src/new.rs",
            &workspace,
            &[],
            None,
        )
        .unwrap();
        assert!(
            write
                .approved_call()
                .is_some_and(|approval| approval.preimage_sha256.is_none())
        );

        // A write that replaces a file binds the file's fingerprint.
        let replace = Card::for_tool(
            "write_file",
            &write_args,
            "src/new.rs",
            &workspace,
            &[],
            Some(&digest),
        )
        .unwrap();
        assert_eq!(replace.request["preimage_sha256"], digest);
        assert_eq!(
            replace.approved_call().unwrap().preimage_sha256.as_deref(),
            Some(digest.as_str())
        );
        assert!(
            Card::for_tool(
                "write_file",
                &write_args,
                "src/new.rs",
                &workspace,
                &[],
                Some("not-a-digest"),
            )
            .is_none()
        );
        let mut forged = replace;
        forged.request["preimage_sha256"] = json!("not-a-digest");
        assert!(forged.approved_call().is_none());
        assert!(forged.validate_reply(&Reply::Approve).is_err());
    }

    #[test]
    fn native_read_receipt_binds_exact_path_arguments_and_workspace_without_contents() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().canonicalize().unwrap();
        let arguments = json!({"path":".env"});
        let card = Card::for_tool("read_file", &arguments, ".env", &workspace, &[], None).unwrap();
        assert_eq!(card.request["workspace"], workspace.to_str().unwrap());
        assert_eq!(card.request["arguments"], arguments);
        assert!(
            !serde_json::to_string(&card)
                .unwrap()
                .contains("credential-value")
        );
        assert!(card.validate_reply(&Reply::Approve).is_ok());

        let saved = serde_json::to_string(&card).unwrap();
        let card: Card = serde_json::from_str(&saved).unwrap();
        let receipt = card.approved_call().unwrap();
        assert!(receipt.matches("read_file", &arguments, &workspace, &[]));
        let mut uncanonical_workspace = card.clone();
        uncanonical_workspace.request["workspace"] = json!(
            workspace
                .join("..")
                .join(workspace.file_name().unwrap())
                .to_string_lossy()
        );
        assert!(uncanonical_workspace.approved_call().is_none());
        assert!(!receipt.matches("read_file", &json!({"path":".env.local"}), &workspace, &[]));
        assert!(!receipt.matches(
            "read_file",
            &json!({"path":".env","encoding":"utf-8"}),
            &workspace,
            &[]
        ));
        let other_workspace = tempfile::tempdir().unwrap();
        assert!(!receipt.matches("read_file", &arguments, other_workspace.path(), &[]));
    }

    #[test]
    fn read_receipt_rejects_legacy_unbound_and_oversized_requests() {
        let legacy = Card {
            kind: Kind::Permission,
            request: json!({"tool":"read_file","arguments":{"path":".env"}}),
            tool_call_id: Some("legacy-call".into()),
        };
        assert!(legacy.approved_call().is_none());
        assert!(legacy.validate_reply(&Reply::Approve).is_err());

        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path().canonicalize().unwrap();
        assert!(
            Card::for_tool(
                "read_file",
                &json!({"path":".env","extra":true}),
                ".env",
                &workspace,
                &[],
                None,
            )
            .is_none()
        );
        assert!(
            Card::for_tool(
                "read_file",
                &json!({"path":"x".repeat(4097)}),
                "large path",
                &workspace,
                &[],
                None,
            )
            .is_none()
        );
    }
}
