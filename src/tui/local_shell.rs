use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::{Child, Command};

/// A shell request parsed from a top-level human submission in the TUI.
/// Callers must not pass prompts, model output, tool arguments, or approval data here.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Invocation {
    Command(String),
    Interactive,
}

/// Parse the explicit `!` escape. This function does not run commands; the TUI calls it only for
/// a directly submitted human composer line, before that line can enter conversation history.
pub(super) fn parse(input: &str) -> Option<Invocation> {
    let command = input.strip_prefix('!')?;
    let command = command.trim_start();
    if command.is_empty() {
        Some(Invocation::Interactive)
    } else {
        Some(Invocation::Command(command.to_owned()))
    }
}

/// Run a command or interactive subshell in the active workspace, attached to the user's
/// terminal. No output is captured or returned to the agent or trace.
pub(super) async fn run(invocation: Invocation, workspace: &Path) -> Result<ExitStatus> {
    let interactive = matches!(invocation, Invocation::Interactive);
    let mut shell = Command::new(shell_program());
    match invocation {
        Invocation::Command(command_text) => {
            add_command_args(&mut shell, &command_text);
        }
        Invocation::Interactive => {
            add_interactive_args(&mut shell);
        }
    }
    let child = shell
        .current_dir(workspace)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("start the user's shell")?;
    wait_for_child(child, interactive).await
}

#[cfg(unix)]
fn add_command_args(command: &mut Command, command_text: &str) {
    command.arg("-c").arg(command_text);
}

#[cfg(windows)]
fn add_command_args(command: &mut Command, command_text: &str) {
    command.arg("/C").arg(command_text);
}

#[cfg(unix)]
fn add_interactive_args(command: &mut Command) {
    command.arg("-i");
}

#[cfg(windows)]
fn add_interactive_args(_command: &mut Command) {
    // The configured Windows command processor starts an interactive prompt without arguments.
}

fn shell_program() -> OsString {
    env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| {
            #[cfg(windows)]
            {
                env::var_os("COMSPEC").unwrap_or_else(|| OsString::from("cmd.exe"))
            }
            #[cfg(not(windows))]
            {
                OsString::from("/bin/sh")
            }
        })
}

async fn wait_for_child(mut child: Child, interactive: bool) -> Result<ExitStatus> {
    loop {
        tokio::select! {
            status = child.wait() => return status.context("wait for the user's shell"),
            signal = tokio::signal::ctrl_c() => {
                signal.context("listen for Ctrl+C while the user's shell is running")?;
                if !interactive {
                    // The terminal sends Ctrl+C to the foreground process group, which includes
                    // this TUI and the one-shot shell command. Tokio keeps the TUI alive while the
                    // child handles the same signal. Reap promptly if it exits; stop the direct
                    // shell if it ignores Ctrl+C.
                    match tokio::time::timeout(Duration::from_millis(900), child.wait()).await {
                        Ok(status) => return status.context("wait for the user's shell after Ctrl+C"),
                        Err(_) => {
                            child.kill().await.context("stop the user's shell after Ctrl+C")?;
                            return child.wait().await.context("reap the user's shell after Ctrl+C");
                        }
                    }
                }
            }
        }
    }
}

/// Keep a one-off command's output visible until the user returns to the TUI.
pub(super) fn wait_for_return() -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "\nPress Enter to return to Rydex")?;
    stdout.flush()?;
    drop(stdout);

    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .context("wait for Enter to return to Rydex")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_requires_the_explicit_leading_escape() {
        assert_eq!(parse("!"), Some(Invocation::Interactive));
        assert_eq!(parse("!   "), Some(Invocation::Interactive));
        assert_eq!(
            parse("!cargo test"),
            Some(Invocation::Command("cargo test".into()))
        );
        assert_eq!(
            parse("! cargo test"),
            Some(Invocation::Command("cargo test".into()))
        );
        assert_eq!(parse("please run !cargo test"), None);
        assert_eq!(parse(""), None);
    }

    #[tokio::test]
    async fn one_off_command_runs_in_the_selected_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("shell-cwd.txt");
        let command = format!("pwd > '{}'", marker.display());
        let expected = workspace.path().canonicalize().unwrap();

        let status = run(Invocation::Command(command), workspace.path())
            .await
            .unwrap();

        assert!(status.success());
        let actual = std::fs::read_to_string(marker).unwrap();
        assert_eq!(actual.trim(), expected.to_string_lossy());
    }
}
