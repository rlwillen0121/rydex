use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;

/// Authentication owned by an installed first-party client. These commands never return
/// account tokens to this process and do not configure this harness's direct HTTP route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ValueEnum)]
pub enum Client {
    #[value(name = "openai")]
    #[serde(rename = "openai")]
    OpenAi,
    #[value(name = "anthropic")]
    #[serde(rename = "anthropic")]
    Anthropic,
}

impl Client {
    fn executable(self) -> &'static str {
        match self {
            Self::OpenAi => "codex",
            Self::Anthropic => "claude",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "Codex CLI",
            Self::Anthropic => "Claude Code CLI",
        }
    }
}

#[derive(Serialize)]
struct Status {
    client: Client,
    native_client: &'static str,
    native_auth: &'static str,
    auth_method: Option<&'static str>,
    model_generation: &'static str,
}

/// Query a first-party client's token-free auth status. The raw output stays in memory and is
/// parsed into a small allowlisted result; neither emails, paths, nor credentials are returned.
pub fn status(client: Client) -> Result<Value> {
    let output = status_output(Path::new(client.executable()), client)?;
    Ok(serde_json::to_value(output)?)
}

fn status_output(binary: &Path, client: Client) -> Result<Status> {
    let args: &[&str] = match client {
        Client::OpenAi => &["login", "status"],
        Client::Anthropic => &["auth", "status", "--json"],
    };
    let output = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not start {}", client.label()))?;
    Ok(parse_status(client, &output))
}

fn parse_status(client: Client, output: &Output) -> Status {
    let parsed = match client {
        Client::OpenAi => {
            parse_codex_status(&output.stdout).or_else(|| parse_codex_status(&output.stderr))
        }
        Client::Anthropic => {
            parse_claude_status(&output.stdout).or_else(|| parse_claude_status(&output.stderr))
        }
    };
    let parsed =
        parsed.filter(|(native_auth, _)| output.status.success() || *native_auth == "signed_out");
    let (native_auth, auth_method) = parsed.unwrap_or(("unknown", None));
    Status {
        client,
        native_client: client.executable(),
        native_auth,
        auth_method,
        model_generation: "direct_api_key_or_connection_secret_required",
    }
}

fn parse_codex_status(raw: &[u8]) -> Option<(&'static str, Option<&'static str>)> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.contains("Logged in using ChatGPT") {
        Some(("signed_in", Some("chatgpt")))
    } else if text.contains("Logged in using an API key") || text.contains("API key configured") {
        Some(("signed_in", Some("api_key")))
    } else if text.contains("Not logged in") {
        Some(("signed_out", None))
    } else {
        None
    }
}

fn parse_claude_status(raw: &[u8]) -> Option<(&'static str, Option<&'static str>)> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    let logged_in = value.get("loggedIn")?.as_bool()?;
    let method = match value.get("authMethod").and_then(Value::as_str) {
        Some("claude.ai") => Some("claude.ai"),
        Some("oauth_token") => Some("oauth_token"),
        Some("api_key") => Some("api_key"),
        Some(_) => Some("other"),
        None => None,
    };
    Some((if logged_in { "signed_in" } else { "signed_out" }, method))
}

/// Start the official client's own login UI. The subprocess inherits the terminal so that the
/// official client handles browser/device-code interaction and credential storage itself.
pub fn login(client: Client, device_code: bool) -> Result<()> {
    login_with_binary(Path::new(client.executable()), client, device_code)
}

fn login_with_binary(binary: &Path, client: Client, device_code: bool) -> Result<()> {
    ensure!(
        !device_code || client == Client::OpenAi,
        "--device-code is supported by the Codex login flow only"
    );
    let mut command = Command::new(binary);
    match client {
        Client::OpenAi if device_code => {
            command.args(["login", "--device-auth"]);
        }
        Client::OpenAi => {
            command.arg("login");
        }
        Client::Anthropic => {
            command.args(["auth", "login"]);
        }
    }
    let status = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("could not start {}", client.label()))?;
    ensure!(
        status.success(),
        "{} login did not complete successfully",
        client.label()
    );
    Ok(())
}

/// Sign out through the official client. Callers gate this with an explicit confirmation flag.
pub fn logout(client: Client, confirmed: bool) -> Result<()> {
    ensure!(confirmed, "use --yes to sign out of the native account");
    logout_with_binary(Path::new(client.executable()), client)
}

fn logout_with_binary(binary: &Path, client: Client) -> Result<()> {
    let mut command = Command::new(binary);
    match client {
        Client::OpenAi => {
            command.arg("logout");
        }
        Client::Anthropic => {
            command.args(["auth", "logout"]);
        }
    }
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("could not start {}", client.label()))?;
    ensure!(status.success(), "{} sign-out failed", client.label());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;

    fn fixture(script: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native-client-fixture");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path)
    }

    #[test]
    fn status_returns_only_allowlisted_metadata() {
        let (_dir, binary) =
            fixture("printf '%s\\n' 'Logged in using ChatGPT (test@example.com)' >&2");
        let status = status_output(&binary, Client::OpenAi).unwrap();
        let value = serde_json::to_value(status).unwrap();
        assert_eq!(value["native_auth"], "signed_in");
        assert_eq!(value["auth_method"], "chatgpt");
        assert_eq!(
            value["model_generation"],
            "direct_api_key_or_connection_secret_required"
        );
        assert!(value.to_string().find("test@example.com").is_none());
    }

    #[test]
    fn codex_api_key_status_is_redacted_to_a_category() {
        let output = Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: Vec::new(),
            stderr: b"API key configured - sk-test-very-secret".to_vec(),
        };
        let value = serde_json::to_value(parse_status(Client::OpenAi, &output)).unwrap();
        assert_eq!(value["native_auth"], "signed_in");
        assert_eq!(value["auth_method"], "api_key");
        assert!(!value.to_string().contains("sk-test"));
    }

    #[test]
    fn failed_native_status_command_is_not_reported_as_signed_in() {
        let codex = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"Logged in using ChatGPT".to_vec(),
            stderr: Vec::new(),
        };
        let codex_status = parse_status(Client::OpenAi, &codex);
        assert_eq!(codex_status.native_auth, "unknown");
        assert_eq!(codex_status.auth_method, None);

        let claude = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: br#"{"loggedIn":true,"authMethod":"claude.ai"}"#.to_vec(),
            stderr: Vec::new(),
        };
        let claude_status = parse_status(Client::Anthropic, &claude);
        assert_eq!(claude_status.native_auth, "unknown");
        assert_eq!(claude_status.auth_method, None);
    }

    #[test]
    fn explicit_signed_out_status_is_preserved_when_cli_uses_exit_one() {
        let codex = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"Not logged in".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(
            parse_status(Client::OpenAi, &codex).native_auth,
            "signed_out"
        );

        let claude = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: br#"{"loggedIn":false,"authMethod":"none"}"#.to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(
            parse_status(Client::Anthropic, &claude).native_auth,
            "signed_out"
        );
    }

    #[test]
    fn login_and_logout_use_native_commands_without_credential_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let args_file = dir.path().join("arguments.txt");
        let (_fixture_dir, binary) = fixture(&format!(
            "printf '%s\\n' \"$*\" >> '{}'",
            args_file.display()
        ));
        login_with_binary(&binary, Client::OpenAi, true).unwrap();
        logout_with_binary(&binary, Client::OpenAi).unwrap();
        let args = std::fs::read_to_string(args_file).unwrap();
        assert_eq!(args, "login --device-auth\nlogout\n");
        assert!(logout(Client::OpenAi, false).is_err());
    }

    #[test]
    fn claude_status_ignores_untrusted_fields_and_classifies_auth_method() {
        let raw = br#"{"loggedIn":true,"authMethod":"oauth_token","account":"private@example.com","token":"secret"}"#;
        assert_eq!(
            parse_claude_status(raw),
            Some(("signed_in", Some("oauth_token")))
        );
    }
}
