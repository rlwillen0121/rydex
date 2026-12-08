use anyhow::{Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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

impl Card {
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
                    "one-time approval needs a saved edit preimage or a create-only write"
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
            "write_file" => None,
            _ => return None,
        };
        Some(Approval {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            preimage_sha256,
        })
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone)]
pub struct Approval {
    pub tool: String,
    pub arguments: Value,
    pub preimage_sha256: Option<String>,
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
}
