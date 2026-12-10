//! The model-facing `bash` tool: one non-interactive shell command per call.
//!
//! Each call starts a fresh `bash -c` (or `sh -c`) in the workspace root with
//! stdin closed, in a process group of its own. Nothing persists between
//! calls. A command that outlives its time limit is killed with every process
//! it started. A non-zero exit status is an ordinary result, not an error.

use std::ffi::{OsStr, OsString};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rustix::process::Pid;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::Instant;

use super::ProcessGroup;

pub(super) const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
pub(super) const MAX_TIMEOUT_SECONDS: u64 = 600;
/// Characters of combined output returned to the model; the start and the
/// end are kept because commands usually print their verdict last.
const OUTPUT_LIMIT: usize = 30_000;
const MAX_COMMAND_BYTES: usize = 64 * 1024;
/// After the shell exits, a background process still holding its output
/// pipes gets this long before it is stopped and the result returned.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// Set for every command so tools neither prompt, page nor colour output.
const NON_INTERACTIVE: &[(&str, &str)] = &[
    ("CI", "1"),
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ShellArgs {
    pub command: String,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    pub description: Option<String>,
}

impl ShellArgs {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(!self.command.trim().is_empty(), "command is empty");
        ensure!(
            self.command.len() <= MAX_COMMAND_BYTES,
            "command exceeds 64 KiB"
        );
        ensure!(
            !self.command.contains('\0'),
            "command contains a NUL character"
        );
        ensure!(
            self.timeout_seconds != Some(0),
            "timeout_seconds must be at least 1"
        );
        Ok(())
    }

    /// Requested limit, defaulted and capped at the maximum.
    fn timeout(&self) -> Duration {
        Duration::from_secs(
            self.timeout_seconds
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
                .clamp(1, MAX_TIMEOUT_SECONDS),
        )
    }
}

/// Run one command. `hidden_env` names extra variables (such as a configured
/// provider key) that must not reach the command.
pub(super) async fn run(
    workspace: &Path,
    args: &ShellArgs,
    hidden_env: &[String],
) -> Result<Value> {
    run_with_limit(workspace, args, hidden_env, args.timeout(), OUTPUT_LIMIT).await
}

async fn run_with_limit(
    workspace: &Path,
    args: &ShellArgs,
    hidden_env: &[String],
    time_limit: Duration,
    output_limit: usize,
) -> Result<Value> {
    args.validate()?;
    let mut command = Command::new(shell_program(std::env::var_os("PATH")));
    command
        .arg("-c")
        .arg(&args.command)
        .current_dir(workspace)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| inherited_variable(name, hidden_env)))
        .envs(NON_INTERACTIVE.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = command.spawn().context("start bash")?;
    // Dropping this (an interrupted run included) kills the whole group.
    let mut group = ProcessGroup(child.id().and_then(|id| Pid::from_raw(id as i32)));
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut capture = Capture::new(output_limit);
    let mut stdout_buffer = [0u8; 8192];
    let mut stderr_buffer = [0u8; 8192];
    let deadline = Instant::now() + time_limit;
    let mut status = None;
    let mut drain_deadline: Option<Instant> = None;
    let mut timed_out = false;
    while status.is_none() || stdout.is_some() || stderr.is_some() {
        tokio::select! {
            read = read_some(&mut stdout, &mut stdout_buffer) => match read {
                Ok(0) | Err(_) => stdout = None,
                Ok(count) => capture.push(&stdout_buffer[..count]),
            },
            read = read_some(&mut stderr, &mut stderr_buffer) => match read {
                Ok(0) | Err(_) => stderr = None,
                Ok(count) => capture.push(&stderr_buffer[..count]),
            },
            exit = child.wait(), if status.is_none() => {
                status = Some(exit.context("wait for bash")?);
                drain_deadline = Some(Instant::now() + DRAIN_GRACE);
            }
            () = tokio::time::sleep_until(deadline), if status.is_none() => {
                timed_out = true;
                break;
            }
            () = tokio::time::sleep_until(drain_deadline.unwrap_or(deadline)),
                if drain_deadline.is_some() => break,
        }
    }
    let background_stopped = status.is_some() && (stdout.is_some() || stderr.is_some());
    if timed_out {
        // The shell is not reaped yet, so its pid still names this tree.
        group.kill_tree();
        status = child.wait().await.ok();
    } else if !background_stopped {
        // Every writer closed its output; leave the reaped group id alone.
        group.0 = None;
    }
    // Otherwise a background job still holds the pipes and keeps the group
    // alive; dropping `group` kills it.
    drop(group);
    let mut output = capture.finish();
    if timed_out {
        output.push_str(&format!(
            "\n[timed out after {} s; the command and its child processes were killed]",
            time_limit.as_secs()
        ));
    } else if background_stopped {
        output.push_str("\n[background processes still writing output were stopped]");
    }
    let mut result = json!({
        "exit_code": if timed_out { None } else { status.and_then(|status| status.code()) },
        "timed_out": timed_out,
        "output": output,
    });
    if !timed_out && let Some(signal) = status.and_then(|status| status.signal()) {
        result["signal"] = json!(signal);
    }
    Ok(result)
}

async fn read_some(
    stream: &mut Option<impl AsyncRead + Unpin>,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    match stream {
        Some(stream) => stream.read(buffer).await,
        None => std::future::pending().await,
    }
}

/// `bash` from PATH, else the system shell.
fn shell_program(path: Option<OsString>) -> PathBuf {
    path.iter()
        .flat_map(std::env::split_paths)
        .chain([PathBuf::from("/bin"), PathBuf::from("/usr/bin")])
        .map(|directory| directory.join("bash"))
        .find(|candidate| candidate.is_absolute() && candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// Whether an operator environment variable is passed to commands. Names
/// that look like credentials are withheld, as are the ones set explicitly.
fn inherited_variable(name: &OsStr, hidden: &[String]) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let upper = name.to_ascii_uppercase();
    !(hidden
        .iter()
        .any(|hidden| hidden.eq_ignore_ascii_case(name))
        || NON_INTERACTIVE
            .iter()
            .any(|(fixed, _)| fixed.eq_ignore_ascii_case(name))
        || secret_name(&upper))
}

fn secret_name(upper: &str) -> bool {
    const WORDS: &[&str] = &[
        "KEY",
        "KEYS",
        "TOKEN",
        "TOKENS",
        "SECRET",
        "SECRETS",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "CREDENTIAL",
        "CREDENTIALS",
        "APIKEY",
        "COOKIE",
        "PAT",
    ];
    const FRAGMENTS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "APIKEY",
        "API_KEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
    ];
    upper
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|word| WORDS.contains(&word))
        || FRAGMENTS.iter().any(|fragment| upper.contains(fragment))
}

/// Combined output in arrival order, keeping the first and last halves of
/// the limit and counting what was cut from the middle.
struct Capture {
    half: usize,
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    omitted: u64,
}

impl Capture {
    fn new(limit: usize) -> Self {
        Self {
            half: limit / 2,
            head: Vec::new(),
            tail: std::collections::VecDeque::new(),
            omitted: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let take = bytes.len().min(self.half.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&bytes[..take]);
        self.tail.extend(&bytes[take..]);
        let excess = self.tail.len().saturating_sub(self.half);
        self.omitted += excess as u64;
        self.tail.drain(..excess);
    }

    fn finish(self) -> String {
        let Self {
            mut head,
            mut tail,
            omitted,
            ..
        } = self;
        if omitted == 0 {
            head.extend(tail);
            return String::from_utf8_lossy(&head).into_owned();
        }
        // Cut at character boundaries so neither side starts or ends with a
        // broken character.
        let mut cut = 0;
        while head.last().is_some_and(|byte| byte & 0xC0 == 0x80) {
            head.pop();
            cut += 1;
        }
        if head.last().is_some_and(|byte| *byte >= 0xC0) {
            head.pop();
            cut += 1;
        }
        while tail.front().is_some_and(|byte| byte & 0xC0 == 0x80) {
            tail.pop_front();
            cut += 1;
        }
        let mut text = String::from_utf8_lossy(&head).into_owned();
        text.push_str(&format!(
            "\n\n[... {} bytes of output omitted ...]\n\n",
            omitted + cut
        ));
        text.push_str(&String::from_utf8_lossy(tail.make_contiguous()));
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &str) -> ShellArgs {
        ShellArgs {
            command: command.to_owned(),
            timeout_seconds: None,
            description: None,
        }
    }

    async fn run_in(root: &Path, command: &str) -> Value {
        run(root, &args(command), &[]).await.unwrap()
    }

    #[tokio::test]
    async fn reports_exit_codes_and_combined_output_in_the_workspace_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("marker.txt"), "here").unwrap();
        let ok = run_in(root.path(), "cat marker.txt; echo; echo oops >&2").await;
        assert_eq!(ok["exit_code"], 0);
        assert_eq!(ok["timed_out"], false);
        let output = ok["output"].as_str().unwrap();
        assert!(
            output.contains("here") && output.contains("oops"),
            "{output}"
        );

        let failed = run_in(root.path(), "echo before; exit 3").await;
        assert_eq!(failed["exit_code"], 3);
        assert_eq!(failed["timed_out"], false);
        assert!(failed["output"].as_str().unwrap().contains("before"));
        assert!(failed.get("error").is_none());
    }

    #[tokio::test]
    async fn commands_are_non_interactive_and_do_not_inherit_secrets() {
        let root = tempfile::tempdir().unwrap();
        let result = run_in(
            root.path(),
            "read -r line; echo \"stdin=[$line] CI=$CI TERM=$TERM PAGER=$PAGER GIT_PAGER=$GIT_PAGER NO_COLOR=$NO_COLOR\"",
        )
        .await;
        assert_eq!(
            result["output"].as_str().unwrap().trim(),
            "stdin=[] CI=1 TERM=dumb PAGER=cat GIT_PAGER=cat NO_COLOR=1"
        );
        for secret in [
            "RYDEX_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "PGPASSWORD",
            "NPM_AUTH_TOKEN",
        ] {
            assert!(!inherited_variable(OsStr::new(secret), &[]), "{secret}");
        }
        for ordinary in [
            "PATH",
            "HOME",
            "SSH_AUTH_SOCK",
            "LANG",
            "CARGO_HOME",
            "MONKEY",
        ] {
            assert!(inherited_variable(OsStr::new(ordinary), &[]), "{ordinary}");
        }
        assert!(!inherited_variable(
            OsStr::new("LOCAL_MODEL"),
            &["LOCAL_MODEL".to_owned()]
        ));
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_process_tree() {
        let root = tempfile::tempdir().unwrap();
        let marker = format!("{}.{}", 700 + std::process::id() % 200, std::process::id());
        let script = format!(
            "echo started; (sleep {marker} &); sleep {marker} & bash -c 'sleep {marker}' ; wait"
        );
        let started = std::time::Instant::now();
        let result = run_with_limit(
            root.path(),
            &args(&script),
            &[],
            Duration::from_millis(700),
            OUTPUT_LIMIT,
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(result["timed_out"], true);
        assert!(result["exit_code"].is_null());
        let output = result["output"].as_str().unwrap();
        assert!(output.starts_with("started"), "{output}");
        assert!(output.contains("timed out after"), "{output}");
        let survivors = std::process::Command::new("/usr/bin/pgrep")
            .args(["-f", &format!("sleep {marker}")])
            .output()
            .unwrap();
        assert!(
            survivors.stdout.is_empty(),
            "{}",
            String::from_utf8_lossy(&survivors.stdout)
        );
    }

    #[tokio::test]
    async fn background_jobs_holding_the_output_do_not_block_the_result() {
        let root = tempfile::tempdir().unwrap();
        let marker = format!("{}.{}", 900 + std::process::id() % 50, std::process::id());
        let started = std::time::Instant::now();
        let result = run_in(root.path(), &format!("echo done; sleep {marker} &")).await;
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["timed_out"], false);
        assert!(result["output"].as_str().unwrap().starts_with("done"));
        let survivors = std::process::Command::new("/usr/bin/pgrep")
            .args(["-f", &format!("sleep {marker}")])
            .output()
            .unwrap();
        assert!(survivors.stdout.is_empty());
    }

    #[tokio::test]
    async fn long_output_keeps_head_and_tail_with_an_omission_marker() {
        let root = tempfile::tempdir().unwrap();
        let result = run_in(
            root.path(),
            "echo FIRST; i=0; while [ $i -lt 5000 ]; do echo \"line $i é\"; i=$((i+1)); done; echo LAST",
        )
        .await;
        let output = result["output"].as_str().unwrap();
        assert!(
            output.chars().count() < OUTPUT_LIMIT + 200,
            "{}",
            output.len()
        );
        assert!(output.starts_with("FIRST\n"));
        assert!(output.trim_end().ends_with("LAST"));
        assert!(output.contains("bytes of output omitted"), "{output}");
        assert!(!output.contains('\u{fffd}'));
    }

    #[test]
    fn capture_counts_omitted_bytes_and_keeps_short_output_whole() {
        let mut short = Capture::new(20);
        short.push(b"hello ");
        short.push(b"world");
        assert_eq!(short.finish(), "hello world");

        let mut long = Capture::new(10);
        long.push(b"abcdefghij");
        long.push(b"klmnopqrst");
        let text = long.finish();
        assert!(text.starts_with("abcde\n"), "{text}");
        assert!(text.ends_with("\npqrst"), "{text}");
        assert!(
            text.contains("[... 10 bytes of output omitted ...]"),
            "{text}"
        );
    }

    #[test]
    fn arguments_are_validated_and_timeouts_are_capped() {
        assert!(args("  ").validate().is_err());
        assert!(args("a\0b").validate().is_err());
        let mut zero = args("true");
        zero.timeout_seconds = Some(0);
        assert!(zero.validate().is_err());
        let mut huge = args("true");
        huge.timeout_seconds = Some(120_000);
        assert_eq!(huge.timeout(), Duration::from_secs(MAX_TIMEOUT_SECONDS));
        assert_eq!(
            args("true").timeout(),
            Duration::from_secs(DEFAULT_TIMEOUT_SECONDS)
        );
        assert!(shell_program(None).is_absolute());
        let empty = tempfile::tempdir().unwrap();
        let fallback = shell_program(Some(empty.path().as_os_str().to_owned()));
        assert!(fallback.ends_with("bash") || fallback == Path::new("/bin/sh"));
    }
}
