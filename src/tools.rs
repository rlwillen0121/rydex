use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, FlockOperation, Mode, OFlags};
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::trace::Trace;

mod git_changes;
mod matcher;
mod patch_preview;
mod sandbox;
mod search;
mod shell;

/// Bytes returned by one read or search call.
const FILE_LIMIT: usize = 64 * 1024;
/// Largest content `write_file` may create or replace a file with.
const WRITE_FILE_LIMIT: usize = 1024 * 1024;
/// The approval binding of a `write_file` call that was authorized to create
/// a file at an unused path: it must not replace a file that appeared since.
/// Any other binding is the SHA-256 of the file the call was authorized to
/// replace.
pub(crate) const ABSENT_PREIMAGE: &str = "absent";
/// Largest text file `read_file` windows over and `edit_file` rewrites.
const TEXT_FILE_LIMIT: usize = 16 * 1024 * 1024;
const READ_DEFAULT_LINES: usize = 400;
const READ_MAX_LINES: usize = 2_000;
/// Longer lines are shortened in read output; such files are not editable.
const READ_LINE_LIMIT: usize = 8 * 1024;
const OUTPUT_LIMIT: usize = 8 * 1024;
/// Unconfined checks build in the project's own, normally warm, target dir.
const CHECK_TIMEOUT: Duration = Duration::from_secs(45);
/// Confined checks reuse a per-workspace build cache, so a typical edit-test
/// cycle recompiles a few crates and runs the suite.
const CONFINED_CHECK_TIMEOUT: Duration = Duration::from_secs(180);
/// The first confined check of a workspace compiles every dependency once.
const COLD_CONFINED_CHECK_TIMEOUT: Duration = Duration::from_secs(600);
const DIR_LIMIT: usize = 200;
static FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Workspace {
    roots: Vec<AccessRoot>,
    pub path: PathBuf,
    allow_edits: bool,
    check: Vec<String>,
    write_scope: Option<PathBuf>,
    check_sandbox: bool,
    protected_state: Vec<PathBuf>,
    /// Test hooks: where confined builds are cached, and a fixed time limit.
    check_target_cache: Option<PathBuf>,
    check_timeout: Option<Duration>,
    /// Whether the `bash` tool is offered, and environment variable names
    /// (such as a configured provider key) withheld from its commands.
    shell: bool,
    shell_hidden_env: Vec<String>,
}

pub(crate) fn sensitive_file(path: &Path) -> bool {
    sandbox::is_sensitive_path(path)
}

/// True when confined checks cannot start from this test process: either the
/// platform has no check sandbox, or the suite itself runs inside a confined
/// check and macOS cannot apply a nested sandbox. Such tests skip themselves.
#[cfg(test)]
pub(crate) fn confined_checks_unavailable() -> bool {
    #[cfg(target_os = "macos")]
    {
        sandbox::nested_sandbox_unavailable()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckDiagnostic {
    SandboxUnavailable,
    SandboxSetupFailed,
    SandboxLaunchFailed,
    RuntimeLoaderFailed,
    OfflineDependencyResolutionFailed,
    CheckFailed,
    CheckPassed,
    CheckTimedOut,
}

impl CheckDiagnostic {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::SandboxUnavailable => "sandbox_unavailable",
            Self::SandboxSetupFailed => "sandbox_setup_failed",
            Self::SandboxLaunchFailed => "sandbox_launch_failed",
            Self::RuntimeLoaderFailed => "runtime_loader_failed",
            Self::OfflineDependencyResolutionFailed => "offline_dependency_resolution_failed",
            Self::CheckFailed => "check_failed",
            Self::CheckPassed => "check_passed",
            Self::CheckTimedOut => "check_timed_out",
        }
    }
}

#[derive(Debug)]
pub(crate) struct CheckNotStarted {
    diagnostic: CheckDiagnostic,
    operator_output: Option<String>,
}

impl CheckNotStarted {
    fn new(diagnostic: CheckDiagnostic, details: impl AsRef<str>) -> Self {
        Self {
            diagnostic,
            operator_output: sanitize_operator_text(details.as_ref()),
        }
    }

    pub(crate) fn diagnostic(&self) -> CheckDiagnostic {
        self.diagnostic
    }

    pub(crate) fn operator_output(&self) -> Option<&str> {
        self.operator_output.as_deref()
    }
}

impl std::fmt::Display for CheckNotStarted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let description = match self.diagnostic {
            CheckDiagnostic::SandboxUnavailable => {
                "OS confinement for project checks is unavailable"
            }
            CheckDiagnostic::SandboxSetupFailed => "Could not prepare the confined project check",
            CheckDiagnostic::SandboxLaunchFailed => "Could not start the confined project check",
            _ => "Project check did not start",
        };
        formatter.write_str(description)
    }
}

impl std::error::Error for CheckNotStarted {}

struct AccessRoot {
    path: PathBuf,
    directory: File,
    writable: bool,
    reference: bool,
}

#[derive(Debug)]
pub struct WorkspaceBusy;

impl std::fmt::Display for WorkspaceBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another writable session owns this directory")
    }
}

impl std::error::Error for WorkspaceBusy {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old: Option<String>,
    new: Option<String>,
    edits: Option<Vec<Replacement>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

/// Field names models commonly use for a built-in tool's fields. Each is
/// renamed to the real field only when it is the sole spelling present, so an
/// ambiguous call (both `old` and `old_text`) is still rejected.
const PATH_ALIASES: &[&str] = &["file_path", "filepath", "file_name", "filename", "file"];
const OLD_ALIASES: &[&str] = &["old_text", "old_string", "old_str", "oldText", "oldString"];
const NEW_ALIASES: &[&str] = &["new_text", "new_string", "new_str", "newText", "newString"];
const CONTENT_ALIASES: &[&str] = &["contents", "file_content", "file_text"];
const COMMAND_ALIASES: &[&str] = &["cmd", "script", "bash_command", "shell_command"];
const TIMEOUT_ALIASES: &[&str] = &["timeout", "timeout_secs", "timeout_s"];

/// The argument shape of each built-in workspace tool, quoted back to the
/// model when its arguments do not parse. `None` for any other tool.
fn argument_shape(name: &str) -> Option<&'static str> {
    Some(match name {
        "list_dir" => r#"{"path"}"#,
        "read_file" => r#"{"path", "offset"?, "limit"?}"#,
        "grep" => {
            r#"{"pattern", "path"?, "glob"?, "case_insensitive"?, "context"?, "max_results"?}"#
        }
        "glob" => r#"{"pattern", "path"?}"#,
        "edit_file" => r#"{"path", "edits": [{"old", "new"}]}"#,
        "write_file" => r#"{"path", "content"}"#,
        "run_check" => "{} (no arguments)",
        "git_changes" => r#"{"path"?, "staged"?, "stat_only"?}"#,
        "bash" => r#"{"command", "timeout_seconds"?, "description"?}"#,
        _ => return None,
    })
}

/// Rewrite common, unambiguous field-name aliases of a built-in tool's
/// arguments to the real names. Returns whether anything changed.
pub(crate) fn normalize_tool_arguments(name: &str, arguments: &mut Value) -> bool {
    fn rename(object: &mut serde_json::Map<String, Value>, aliases: &[&str], real: &str) -> bool {
        if object.contains_key(real) {
            return false;
        }
        let mut present = aliases.iter().filter(|alias| object.contains_key(**alias));
        let (Some(alias), None) = (present.next(), present.next()) else {
            return false;
        };
        let value = object.remove(*alias).unwrap_or(Value::Null);
        object.insert(real.to_owned(), value);
        true
    }
    if argument_shape(name).is_none() || name == "run_check" {
        return false;
    }
    // Small models often encode a list, number or flag as a JSON string
    // (`"edits": "[{...}]"`, `"offset": "120"`). Decode those when the
    // string holds exactly the expected kind of value.
    fn coerce(object: &mut serde_json::Map<String, Value>) -> bool {
        let mut changed = false;
        for (key, value) in object.iter_mut() {
            let Value::String(text) = value else {
                continue;
            };
            let expected: fn(&Value) -> bool = match key.as_str() {
                "edits" => Value::is_array,
                "offset" | "limit" | "context" | "max_results" | "timeout_seconds" => Value::is_u64,
                "case_insensitive" | "staged" | "stat_only" => Value::is_boolean,
                _ => continue,
            };
            if let Ok(decoded) = serde_json::from_str::<Value>(text.trim())
                && expected(&decoded)
            {
                *value = decoded;
                changed = true;
            }
        }
        changed
    }
    let Some(object) = arguments.as_object_mut() else {
        return false;
    };
    if name == "bash" {
        return rename(object, COMMAND_ALIASES, "command")
            | rename(object, TIMEOUT_ALIASES, "timeout_seconds")
            | coerce(object);
    }
    let mut changed = rename(object, PATH_ALIASES, "path");
    changed |= coerce(object);
    match name {
        "edit_file" => {
            changed |= rename(object, OLD_ALIASES, "old");
            changed |= rename(object, NEW_ALIASES, "new");
            for edit in object
                .get_mut("edits")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(edit) = edit.as_object_mut() {
                    changed |= rename(edit, OLD_ALIASES, "old");
                    changed |= rename(edit, NEW_ALIASES, "new");
                }
            }
        }
        "write_file" => changed |= rename(object, CONTENT_ALIASES, "content"),
        _ => {}
    }
    changed
}

/// Check a built-in tool call's arguments against the tool's real argument
/// type before anything else happens to the call (permission review, an
/// approval card, execution). Other tools are not checked here.
pub(crate) fn validate_tool_arguments(name: &str, arguments: &Value) -> Result<()> {
    fn parse<T: serde::de::DeserializeOwned>(arguments: &Value) -> Result<T> {
        Ok(T::deserialize(arguments)?)
    }
    let Some(shape) = argument_shape(name) else {
        return Ok(());
    };
    let checked = match name {
        "list_dir" => parse::<PathArgs>(arguments).map(drop),
        "read_file" => parse::<ReadArgs>(arguments).map(drop),
        "grep" => parse::<search::GrepArgs>(arguments).map(drop),
        "glob" => parse::<search::GlobArgs>(arguments).map(drop),
        "edit_file" => parse::<EditArgs>(arguments)
            .and_then(|args| replacements(args.edits, args.old, args.new).map(drop)),
        "write_file" => parse::<WriteArgs>(arguments).and_then(|args| {
            ensure!(
                args.content.len() <= WRITE_FILE_LIMIT,
                "content exceeds 1 MiB; write a smaller file or use edit_file"
            );
            Ok(())
        }),
        "git_changes" => parse::<git_changes::GitChangesArgs>(arguments).map(drop),
        "bash" => parse::<shell::ShellArgs>(arguments).and_then(|args| args.validate()),
        _ => {
            if arguments.as_object().is_some_and(|map| map.is_empty()) {
                Ok(())
            } else {
                Err(anyhow::anyhow!("{name} takes no arguments"))
            }
        }
    };
    checked.map_err(|error| anyhow::anyhow!("{name} arguments invalid: {error:#}. Use {shape}"))
}

/// Re-encode a built-in tool call's arguments with aliases resolved.
fn canonical_arguments(name: &str, encoded: &str) -> Result<String> {
    let mut arguments: Value = serde_json::from_str(encoded)?;
    Ok(if normalize_tool_arguments(name, &mut arguments) {
        arguments.to_string()
    } else {
        encoded.to_owned()
    })
}

/// The replacements of one `edit_file` call, in either accepted form.
fn replacements(
    edits: Option<Vec<Replacement>>,
    old: Option<String>,
    new: Option<String>,
) -> Result<Vec<Replacement>> {
    Ok(match (edits, old, new) {
        (Some(edits), None, None) if (1..=32).contains(&edits.len()) => edits,
        (None, Some(old), Some(new)) => vec![Replacement { old, new }],
        _ => bail!("provide 1 to 32 replacements in edits, each with old and new"),
    })
}

/// Apply replacements in order; each `old` must match exactly once.
fn apply_replacements(original: &str, edits: Vec<Replacement>) -> Result<String> {
    let mut replacement = original.to_owned();
    for (index, edit) in edits.into_iter().enumerate() {
        replacement = replace_unique(&replacement, &edit.old, &edit.new)
            .with_context(|| format!("replacement {}", index + 1))?;
    }
    ensure!(
        replacement.len() <= TEXT_FILE_LIMIT,
        "edited file would exceed 16 MiB"
    );
    Ok(replacement)
}

/// A bounded line diff of one replacement's `old` → `new` text, for showing a
/// proposed edit before it runs. Each line starts with ' ' (unchanged), '-'
/// or '+'; `…` separates distant hunks. Control and invisible characters are
/// shown as visible labels.
pub(crate) fn replacement_diff_lines(old: &str, new: &str) -> Vec<String> {
    let (old, new) = if old.ends_with('\n') || new.ends_with('\n') {
        (old.to_owned(), new.to_owned())
    } else {
        (format!("{old}\n"), format!("{new}\n"))
    };
    let diff = patch_preview::unified_diff("", Some(&old), &new);
    let mut lines = Vec::new();
    for line in diff.lines().skip(2) {
        if line.starts_with("@@") {
            if !lines.is_empty() {
                lines.push("…".to_owned());
            }
        } else if line.starts_with("... [preview truncated") {
            lines.push("… [diff truncated]".to_owned());
        } else if !line.starts_with('\\') {
            lines.push(line.to_owned());
        }
    }
    lines
}

impl Workspace {
    pub fn check_artifact_path(&self, path: &Path) -> Result<()> {
        self.resolve(path, false).map(|_| ())
    }

    pub fn open(path: &Path, allow_edits: bool, check: Vec<String>) -> Result<Self> {
        Self::open_scoped(path, allow_edits, check, &[], &[], None)
    }

    /// Open the workspace and the explicitly registered roots for this role.
    /// Descendants are always opened relative to pinned directory descriptors.
    pub fn open_scoped(
        path: &Path,
        allow_edits: bool,
        check: Vec<String>,
        allowed_roots: &[PathBuf],
        reference_roots: &[PathBuf],
        write_scope: Option<&Path>,
    ) -> Result<Self> {
        let path = path.canonicalize().context("resolve workspace")?;
        let root = open_absolute_directory(&path).context("open workspace root")?;
        if allow_edits {
            match fs::flock(&root, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(rustix::io::Errno::WOULDBLOCK) => return Err(WorkspaceBusy.into()),
                Err(error) => return Err(error).context("lock writable workspace"),
            }
        }
        let mut roots = vec![AccessRoot {
            path: path.clone(),
            directory: root.try_clone()?,
            writable: allow_edits,
            reference: false,
        }];
        for registered in allowed_roots {
            add_registered_root(&mut roots, &path, registered, allow_edits, false)?;
        }
        for registered in reference_roots {
            add_registered_root(&mut roots, &path, registered, false, true)?;
        }
        let write_scope = write_scope
            .map(|scope| normalize_scope(scope, &path))
            .transpose()?;
        if let Some(scope) = &write_scope {
            ensure!(
                roots
                    .iter()
                    .any(|root| root.writable && scope.starts_with(&root.path))
                    && !roots
                        .iter()
                        .any(|root| root.reference && scope.starts_with(&root.path)),
                "write scope is outside a writable registered root"
            );
        }
        Ok(Self {
            roots,
            path,
            allow_edits,
            check,
            write_scope,
            check_sandbox: false,
            protected_state: Vec::new(),
            // Keep test builds out of the user's cache directory.
            check_target_cache: cfg!(test)
                .then(|| std::env::temp_dir().join("rydex-test-check-targets")),
            check_timeout: None,
            shell: false,
            shell_hidden_env: Vec::new(),
        })
    }

    /// Offer the `bash` tool. It is only ever offered in a writable workspace
    /// without a single-file write scope, because a command can change any
    /// file. `hidden_env` names variables withheld from commands in addition
    /// to the credential-like names that are always withheld.
    pub fn enable_shell(&mut self, hidden_env: Vec<String>) {
        self.shell = true;
        self.shell_hidden_env = hidden_env;
    }

    fn shell_available(&self) -> bool {
        self.shell && self.allow_edits && self.write_scope.is_none()
    }

    /// Enable or disable OS confinement for configured process checks.
    /// Confined checks can read the checkout and registered roots, but write
    /// only to private scratch. Checks that rewrite workspace files such as
    /// Cargo.lock therefore fail closed; legacy callers remain unchanged.
    pub fn set_sandbox(&mut self, enabled: bool) -> Result<()> {
        self.check_sandbox = enabled;
        Ok(())
    }

    pub fn check_sandboxed(&self) -> bool {
        self.check_sandbox
    }

    /// Exclude the application's private state directory from workspace tools
    /// and confined check read mounts.
    pub fn protect_state(&mut self, path: &Path) -> Result<()> {
        let root = canonical_protected_root(path)?;
        if !self.protected_state.contains(&root) {
            self.protected_state.push(root);
        }
        Ok(())
    }

    pub fn definitions(&self) -> Vec<Value> {
        let extra_roots = self
            .roots
            .iter()
            .skip(1)
            .map(|root| {
                format!(
                    "{} ({})",
                    root.path.display(),
                    if root.reference {
                        "reference, read-only"
                    } else {
                        "allowed"
                    }
                )
            })
            .collect::<Vec<_>>();
        let path_description = if extra_roots.is_empty() {
            "Workspace-relative path; use . for the workspace root.".to_owned()
        } else {
            format!(
                "Workspace-relative path, or an absolute path inside a registered root: {}.",
                extra_roots.join(", ")
            )
        };
        let path = json!({"path":{"type":"string","description":path_description}});
        let search_path = format!(
            "Directory or file to search. {path_description} Defaults to the workspace root."
        );
        let mut tools = vec![
            definition(
                "list_dir",
                "List a workspace directory or an explicitly registered root. Use . for the workspace root.",
                path.clone(),
                &["path"],
            ),
            definition(
                "read_file",
                "Read lines of a UTF-8 file in the workspace or an explicitly registered root. Returns \
                 `lines` (\"1-400 of 5120\"), `content` and, when more follows, `next_offset`. Each content \
                 line is prefixed with its line number and a tab (`    42\\tfn main() {`); the prefix is \
                 NOT part of the file, so never copy it into edit_file. Reads 400 lines by default. For \
                 large files, find the lines with grep first, then read just that window, e.g. \
                 {\"path\":\"src/app.rs\",\"offset\":120,\"limit\":80}.",
                json!({
                    "path":{"type":"string","description":path_description},
                    "offset":{"type":"integer","minimum":1,"description":"1-based line to start at. Default 1."},
                    "limit":{"type":"integer","minimum":1,"maximum":READ_MAX_LINES,"description":"Number of lines to return. Default 400, maximum 2000."}
                }),
                &["path"],
            ),
            definition(
                "grep",
                "Search file contents line by line with a regular expression (Rust regex subset: \
                 literals, . [a-z] [^x] \\d \\w \\s \\b ^ $ ( ) | * + ? {n,m}; no lookaround or \
                 backreferences). Returns `results` with one `path:line: text` line per match \
                 (`path-line- text` for context lines), paths relative to the workspace. Use grep to \
                 locate definitions and usages and to cite path:line, then read_file with offset/limit \
                 for the surrounding code instead of reading whole files. Skips .git, gitignored, \
                 binary and credential-like files; symlinks are not followed. Escape literal regex \
                 characters: {\"pattern\":\"fn execute\\\\(\",\"glob\":\"*.rs\"}.",
                json!({
                    "pattern":{"type":"string","description":"Regular expression matched against each line, e.g. \"struct Workspace\" or \"fn (grep|glob)\\\\b\"."},
                    "path":{"type":"string","description":search_path},
                    "glob":{"type":"string","description":"Only search files matching this pattern. Without a slash it matches the file name at any depth (\"*.rs\"); with a slash it matches the path relative to `path` (\"src/**/*.rs\"). Braces work: \"*.{rs,toml}\"."},
                    "case_insensitive":{"type":"boolean","description":"Ignore letter case. Default false."},
                    "context":{"type":"integer","minimum":0,"maximum":5,"description":"Lines of context before and after each match, 0 to 5. Default 0."},
                    "max_results":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum matching lines to return. Default 100, maximum 500."}
                }),
                &["pattern"],
            ),
            definition(
                "glob",
                "Find files by name pattern; returns sorted `files` (paths relative to the workspace), \
                 at most 500. `*` and `?` stay within one path component, `**` spans directories, \
                 `[abc]` and `{a,b}` work. A pattern without a slash matches the file name at any \
                 depth: \"*.rs\" finds every Rust file; \"src/**/*.rs\" only those under src; \
                 \"src/*.rs\" only those directly in src. Skips .git and gitignored files; symlinks \
                 are not followed. Use grep to search file contents.",
                json!({
                    "pattern":{"type":"string","description":"File pattern relative to `path`, e.g. \"src/**/*.rs\" or \"Cargo.toml\"."},
                    "path":{"type":"string","description":search_path}
                }),
                &["pattern"],
            ),
            definition(
                "git_changes",
                "Show the user's uncommitted Git changes in the workspace: a per-file summary \
                 (status, lines added and removed), untracked files, and the unified diff. Use it \
                 when asked to review, summarise, explain or commit-message the user's uncommitted, \
                 local or pending work (\"my changes\", \"what changed\"). Read-only: the harness \
                 runs git itself with fixed arguments. By default shows staged and unstaged changes \
                 against HEAD; staged:true shows only staged changes, staged:false only unstaged \
                 ones. stat_only:true returns just the summary. Credential-like files are listed \
                 without content. Output is capped at 48 KiB; narrow it with path.",
                json!({
                    "path":{"type":"string","description":"Only changes under this workspace-relative file or directory. Defaults to the workspace root."},
                    "staged":{"type":"boolean","description":"true: only staged changes; false: only unstaged changes. Omit for both."},
                    "stat_only":{"type":"boolean","description":"Return the per-file summary without the diff. Default false."}
                }),
                &[],
            ),
        ];
        if self.allow_edits {
            tools.push(definition(
                "edit_file",
                "Apply exact replacements atomically in a writable registered root. Each old string must match the file exactly once: copy a short unique snippet from read_file content without its line-number-and-tab prefix. Batch changes to one file in edits. Works on files up to 16 MiB.",
                json!({
                    "path":{"type":"string","description":path_description},
                    "edits":{"type":"array","items":{"type":"object","properties":{
                        "old":{"type":"string"},"new":{"type":"string"}
                    },"required":["old","new"],"additionalProperties":false}}
                }),
                &["path", "edits"],
            ));
            tools.push(definition(
                "write_file",
                "Create a file, or replace an existing file's entire contents, up to 1 MiB. Prefer edit_file for small changes to existing files.",
                json!({"path":{"type":"string","description":path_description},"content":{"type":"string"}}),
                &["path", "content"],
            ));
        }
        if !self.check.is_empty() {
            tools.push(definition(
                "run_check",
                "Run the configured project check. Confined checks read the checkout and registered roots but write only to private scratch, so checks that rewrite workspace files such as Cargo.lock fail.",
                json!({}),
                &[],
            ));
        }
        if self.shell_available() {
            tools.push(definition(
                "bash",
                "Run a shell command with bash -c in the workspace root. Returns exit_code, timed_out \
                 and output (stdout and stderr combined; long output keeps its start and end). Use it \
                 to run tests, builds, scripts and CLIs. Non-interactive: stdin is empty, so nothing may \
                 prompt. Each call is a fresh shell: cd and variables do not carry over, and background \
                 processes do not outlive the call. Keep commands quick: the whole task shares one \
                 time budget, so test with a few representative cases rather than running a program \
                 thousands of times. Prefer grep, glob and read_file to read code and edit_file or \
                 write_file to change files.",
                json!({
                    "command":{"type":"string","description":"The command line, e.g. \"npm test\" or \"python -m pytest tests/test_api.py -x\"."},
                    "timeout_seconds":{"type":"integer","minimum":1,"maximum":shell::MAX_TIMEOUT_SECONDS,"description":"Time limit in seconds. Default 120, maximum 600."},
                    "description":{"type":"string","description":"A few words on why, shown to the user, e.g. \"Run the unit tests\"."}
                }),
                &["command"],
            ));
        }
        tools
    }

    #[cfg(test)]
    pub async fn execute(
        &self,
        name: &str,
        encoded: &str,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<Value> {
        self.execute_with_preview(name, encoded, id, trace, approved_preimage_sha256)
            .await
            .map(|(result, _)| result)
    }

    /// Execute a tool and return a human-facing patch preview for successful
    /// file edits. The ordinary tool result remains unchanged for providers.
    #[cfg(test)]
    pub async fn execute_with_preview(
        &self,
        name: &str,
        encoded: &str,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        self.execute_with_preview_and_local_output(
            name,
            encoded,
            id,
            trace,
            approved_preimage_sha256,
        )
        .await
        .map(|(result, preview, _)| (result, preview))
    }

    /// Execute a tool while keeping confined check output available only to
    /// the local operator. The returned tool result is the only value to send
    /// to a provider or persist in the ordinary tool trace.
    pub(crate) async fn execute_with_preview_and_local_output(
        &self,
        name: &str,
        encoded: &str,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<(Value, Option<String>, Option<String>)> {
        let canonical = if argument_shape(name).is_some() {
            canonical_arguments(name, encoded)?
        } else {
            encoded.to_owned()
        };
        let encoded = canonical.as_str();
        match name {
            "list_dir" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                self.list(Path::new(&args.path))
                    .map(|result| (result, None, None))
            }
            "read_file" => {
                let args: ReadArgs = serde_json::from_str(encoded)?;
                let (directory, name) = self.parent(Path::new(&args.path), false)?;
                read_window(&directory, &name, self.check_sandbox, &args)
                    .map(|result| (result, None, None))
            }
            "grep" => {
                let args: search::GrepArgs = serde_json::from_str(encoded)?;
                self.grep(args).map(|result| (result, None, None))
            }
            "glob" => {
                let args: search::GlobArgs = serde_json::from_str(encoded)?;
                self.glob(args).map(|result| (result, None, None))
            }
            "edit_file" if self.allow_edits => {
                let args: EditArgs = serde_json::from_str(encoded)?;
                self.edit(args, id, trace, approved_preimage_sha256)
                    .map(|(result, preview)| (result, preview, None))
            }
            "write_file" if self.allow_edits => {
                let args: WriteArgs = serde_json::from_str(encoded)?;
                self.write(args, id, trace, approved_preimage_sha256)
                    .map(|(result, preview)| (result, preview, None))
            }
            "git_changes" => {
                let args: git_changes::GitChangesArgs = serde_json::from_str(encoded)?;
                self.git_changes(args)
                    .await
                    .map(|result| (result, None, None))
            }
            "run_check" if !self.check.is_empty() => {
                let args: Value = serde_json::from_str(encoded)?;
                ensure!(
                    args.as_object().is_some_and(|map| map.is_empty()),
                    "run_check takes no arguments"
                );
                self.run_check_with_local_output()
                    .await
                    .map(|(result, local_output)| (result, None, local_output))
            }
            "bash" if self.shell_available() => {
                let args: shell::ShellArgs = serde_json::from_str(encoded)?;
                shell::run(&self.path, &args, &self.shell_hidden_env)
                    .await
                    .map(|result| (result, None, None))
            }
            _ => bail!("tool is unavailable: {name}"),
        }
    }

    fn directory(&self, path: &Path) -> Result<File> {
        let (root, relative, _) = self.resolve(path, false)?;
        open_relative_directory(&root.directory, &relative)
    }

    fn parent(&self, path: &Path, for_write: bool) -> Result<(File, std::ffi::OsString)> {
        let (root, relative, _) = self.resolve(path, for_write)?;
        let name = relative
            .file_name()
            .context("a relative file path is required")?;
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let directory = open_relative_directory(&root.directory, parent)?;
        Ok((directory, name.to_os_string()))
    }

    pub fn preimage_sha256(&self, path: &Path) -> Result<String> {
        let (directory, name) = self.parent(path, false)?;
        let (content, _) = read_regular_with_policy(&directory, &name, self.check_sandbox)?;
        Ok(format!("{:x}", Sha256::digest(content.as_bytes())))
    }

    fn list(&self, path: &Path) -> Result<Value> {
        let directory = self.directory(path)?;
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in Dir::read_from(&directory)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy();
            if matches!(name.as_ref(), "." | ".." | ".git") {
                continue;
            }
            if entries.len() == DIR_LIMIT {
                truncated = true;
                break;
            }
            let kind = match entry.file_type() {
                fs::FileType::Directory => "directory",
                fs::FileType::RegularFile => "file",
                fs::FileType::Symlink => "link",
                _ => "unknown",
            };
            entries.push((name.into_owned(), kind));
        }
        entries.sort_unstable();
        Ok(json!({"path":path,"entries":entries,"truncated":truncated}))
    }

    fn edit(
        &self,
        args: EditArgs,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        let (directory, name) = self.parent(Path::new(&args.path), true)?;
        let (original, mode) = read_regular_with_policy(&directory, &name, self.check_sandbox)?;
        let actual_preimage_sha256 = format!("{:x}", Sha256::digest(original.as_bytes()));
        if let Some(expected) = approved_preimage_sha256 {
            ensure!(
                actual_preimage_sha256 == expected,
                "file changed since the approved edit attempt was requested; request permission for a fresh attempt"
            );
        }
        let edits = replacements(args.edits, args.old, args.new)?;
        let replacement = apply_replacements(&original, edits)?;
        trace.record(
            "edit_preimage",
            json!({
                "id":id, "path":args.path, "sha256":actual_preimage_sha256,
            }),
        )?;
        self.stage(&directory, replacement.as_bytes(), mode, |temp| {
            ensure!(
                read_regular_with_policy(&directory, &name, self.check_sandbox)?.0 == original,
                "file changed during edit"
            );
            fs::renameat(&directory, temp, &directory, name)?;
            Ok(())
        })?;
        let preview = (replacement != original)
            .then(|| patch_preview::unified_diff(&args.path, Some(&original), &replacement));
        Ok((json!({"path":args.path,"edited":true}), preview))
    }

    /// Check that an `edit_file` call would apply to the file as it is now,
    /// without writing, so an edit that cannot succeed never reaches a person
    /// for approval. Call only after the policy allows the edit to be considered.
    pub(crate) fn preflight_edit(&self, arguments: &Value) -> Result<()> {
        let args = EditArgs::deserialize(arguments)?;
        let edits = replacements(args.edits, args.old, args.new)?;
        let (directory, name) = self.parent(Path::new(&args.path), true)?;
        let (original, _) = read_regular_with_policy(&directory, &name, self.check_sandbox)?;
        apply_replacements(&original, edits).map(drop)
    }

    /// The current contents of an existing `write_file` target, or `None`
    /// when nothing exists at the path yet. A symlink or other non-regular
    /// file fails here exactly as the write itself would, so a write that
    /// cannot succeed never reaches a person for approval.
    pub(crate) fn write_target(&self, path: &Path) -> Result<Option<String>> {
        let (directory, name) = self.parent(path, true)?;
        if !occupied(&directory, &name)? {
            return Ok(None);
        }
        read_regular_with_policy(&directory, &name, self.check_sandbox)
            .map(|(content, _)| Some(content))
    }

    /// Create a file at an unused path, or atomically replace an existing
    /// regular file's contents while keeping its mode. `approved_preimage_sha256`
    /// binds the call to the file state it was authorized against: the SHA-256
    /// of the file to replace, or [`ABSENT_PREIMAGE`] for a new file.
    fn write(
        &self,
        args: WriteArgs,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        ensure!(
            args.content.len() <= WRITE_FILE_LIMIT,
            "content exceeds 1 MiB; write a smaller file or use edit_file"
        );
        let (directory, name) = self.parent(Path::new(&args.path), true)?;
        if !occupied(&directory, &name)? {
            ensure!(
                approved_preimage_sha256.is_none_or(|expected| expected == ABSENT_PREIMAGE),
                "file was removed since the approved write was requested; request permission for a fresh attempt"
            );
            self.stage(&directory, args.content.as_bytes(), 0o600, |temp| {
                fs::linkat(&directory, temp, &directory, &name, AtFlags::empty())
                    .context("publish new file at an unused path")?;
                Ok(())
            })?;
            let preview = patch_preview::unified_diff(&args.path, None, &args.content);
            return Ok((json!({"path":args.path,"created":true}), Some(preview)));
        }
        ensure!(
            approved_preimage_sha256 != Some(ABSENT_PREIMAGE),
            "file was created since the approved write was requested; request permission for a fresh attempt"
        );
        let (original, mode) = read_regular_with_policy(&directory, &name, self.check_sandbox)?;
        let actual_preimage_sha256 = format!("{:x}", Sha256::digest(original.as_bytes()));
        if let Some(expected) = approved_preimage_sha256 {
            ensure!(
                actual_preimage_sha256 == expected,
                "file changed since the approved write was requested; request permission for a fresh attempt"
            );
        }
        trace.record(
            "edit_preimage",
            json!({
                "id":id, "path":args.path, "sha256":actual_preimage_sha256,
            }),
        )?;
        self.stage(&directory, args.content.as_bytes(), mode, |temp| {
            ensure!(
                read_regular_with_policy(&directory, &name, self.check_sandbox)?.0 == original,
                "file changed during write"
            );
            fs::renameat(&directory, temp, &directory, &name)?;
            Ok(())
        })?;
        let preview = (args.content != original)
            .then(|| patch_preview::unified_diff(&args.path, Some(&original), &args.content));
        Ok((
            json!({"path":args.path,"created":false,"overwritten":true}),
            preview,
        ))
    }

    fn stage(
        &self,
        directory: &File,
        bytes: &[u8],
        mode: u32,
        publish: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let temp = format!(
            ".agent-edit-{}-{}",
            std::process::id(),
            FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let mut staged = File::from(fs::openat(
            directory,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| -> Result<()> {
            staged.write_all(bytes)?;
            staged.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
            publish(&temp)
        })();
        let _ = fs::unlinkat(directory, temp.as_str(), AtFlags::empty());
        result
    }

    fn resolve<'a>(
        &'a self,
        path: &Path,
        for_write: bool,
    ) -> Result<(&'a AccessRoot, PathBuf, PathBuf)> {
        let (root, relative, target) = if path.is_absolute() {
            let target = normalize_absolute(path)?;
            let root = self
                .roots
                .iter()
                .filter(|root| target.starts_with(&root.path))
                .max_by_key(|root| root.path.components().count())
                .context("path is outside the workspace and registered roots")?;
            let relative = target
                .strip_prefix(&root.path)
                .context("path is outside the registered root")?
                .to_path_buf();
            (root, relative, target)
        } else {
            let relative = normalize_relative(path)?;
            (&self.roots[0], relative.clone(), self.path.join(&relative))
        };
        ensure!(
            !self
                .protected_state
                .iter()
                .any(|private| target.starts_with(private)),
            "path is inside private Rydex state"
        );
        if for_write {
            ensure!(self.allow_edits, "write tools are disabled");
            ensure!(
                !self
                    .roots
                    .iter()
                    .any(|registered| registered.reference && target.starts_with(&registered.path)),
                "reference folders are read-only"
            );
            ensure!(
                root.writable && !root.reference,
                "path is not in a writable root"
            );
            if let Some(scope) = &self.write_scope {
                ensure!(
                    target == *scope,
                    "writes in this session are limited to {}",
                    scope.display()
                );
            }
        }
        Ok((root, relative, target))
    }

    async fn run_check_with_local_output(&self) -> Result<(Value, Option<String>)> {
        let sandbox = if self.check_sandbox {
            let sandbox = sandbox::CheckSandbox::new(
                &self.path,
                self.roots
                    .iter()
                    .filter(|root| root.reference)
                    .map(|root| root.path.clone())
                    .collect(),
                self.protected_state.clone(),
                self.check_target_cache.as_deref(),
            );
            Some(match sandbox {
                Ok(sandbox) => sandbox,
                Err(error) => {
                    let details = format!("{error:#}");
                    let lower = details.to_ascii_lowercase();
                    let diagnostic = if ["unavailable", "unsupported", "disabled"]
                        .iter()
                        .any(|word| lower.contains(word))
                    {
                        CheckDiagnostic::SandboxUnavailable
                    } else {
                        CheckDiagnostic::SandboxSetupFailed
                    };
                    return Err(CheckNotStarted::new(diagnostic, &details).into());
                }
            })
        } else {
            None
        };
        let (program, command_args, current_dir, env, output_safe_to_model) = if let Some(sandbox) =
            &sandbox
        {
            let (program, _) = resolve_check_program(
                &self.check[0],
                Some(sandbox.host_path()),
                Some(sandbox.host_home().as_os_str().to_owned()),
            )
            .map_err(|error| {
                CheckNotStarted::new(CheckDiagnostic::SandboxSetupFailed, format!("{error:#}"))
            })?;
            let command = sandbox
                .prepare(&program, &self.check[1..])
                .map_err(|error| {
                    CheckNotStarted::new(CheckDiagnostic::SandboxSetupFailed, format!("{error:#}"))
                })?;
            (
                command.program,
                command.args,
                command.current_dir,
                command.env,
                command.output_safe_to_model,
            )
        } else {
            let (program, path) = resolve_check_program(
                &self.check[0],
                std::env::var_os("PATH"),
                std::env::var_os("HOME"),
            )?;
            (
                program,
                self.check[1..].iter().map(OsString::from).collect(),
                self.path.clone(),
                vec![
                    ("PATH".into(), path),
                    ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ],
                true,
            )
        };
        let mut process = Command::new(program);
        process
            .args(command_args)
            .current_dir(current_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        for (key, value) in env {
            process.env(key, value);
        }
        let mut child = match process.spawn() {
            Ok(child) => child,
            Err(error) if sandbox.is_some() => {
                return Err(CheckNotStarted::new(
                    CheckDiagnostic::SandboxLaunchFailed,
                    error.to_string(),
                )
                .into());
            }
            Err(error) => return Err(error).context("start project check"),
        };
        let time_limit = self.check_timeout.unwrap_or(match &sandbox {
            Some(sandbox) if sandbox.target_is_cold() => COLD_CONFINED_CHECK_TIMEOUT,
            Some(_) => CONFINED_CHECK_TIMEOUT,
            None => CHECK_TIMEOUT,
        });
        let mut group = ProcessGroup(child.id().and_then(|id| Pid::from_raw(id as i32)));
        let stdout = child.stdout.take().context("missing check stdout")?;
        let stderr = child.stderr.take().context("missing check stderr")?;
        let local_limit = OUTPUT_LIMIT / 2 - 16;
        let execution = tokio::time::timeout(time_limit, async {
            if output_safe_to_model {
                let (status, stdout, stderr) =
                    tokio::try_join!(child.wait(), limited_output(stdout), limited_output(stderr))?;
                Ok::<_, std::io::Error>((status, Some(stdout), Some(stderr)))
            } else {
                let (status, stdout, stderr) = tokio::try_join!(
                    child.wait(),
                    limited_output_with_limit(stdout, local_limit),
                    limited_output_with_limit(stderr, local_limit)
                )?;
                Ok((status, Some(stdout), Some(stderr)))
            }
        })
        .await;
        if execution.is_err() {
            group.kill_tree();
        }
        let (status, stdout, stderr) = match execution {
            Err(_) if sandbox.is_some() => {
                return Ok((
                    json!({
                        "ok":false,
                        "exit_code":null,
                        "output_withheld":true,
                        "started":true,
                        "diagnostic":CheckDiagnostic::CheckTimedOut.code(),
                    }),
                    None,
                ));
            }
            Err(_) => bail!("project check exceeded {} seconds", time_limit.as_secs()),
            Ok(result) => result.context("read project check result")?,
        };
        if !self.check_sandbox {
            group.0 = None;
        }
        let mut result = json!({"ok":status.success(),"exit_code":status.code()});
        if output_safe_to_model {
            result["stdout"] = json!(stdout.unwrap_or_default());
            result["stderr"] = json!(stderr.unwrap_or_default());
            Ok((result, None))
        } else {
            result["output_withheld"] = json!(true);
            let stdout = stdout.unwrap_or_default();
            let stderr = stderr.unwrap_or_default();
            let diagnostic = classify_check_diagnostic(status.success(), &stdout, &stderr);
            result["started"] = json!(!matches!(
                diagnostic,
                CheckDiagnostic::SandboxLaunchFailed | CheckDiagnostic::RuntimeLoaderFailed
            ));
            result["diagnostic"] = json!(diagnostic.code());
            let operator_output = combine_operator_output(&stdout, &stderr);
            Ok((result, operator_output))
        }
    }
}

fn resolve_check_program(
    program: &str,
    current_path: Option<OsString>,
    home: Option<OsString>,
) -> Result<(OsString, OsString)> {
    let path = current_path.unwrap_or_else(|| "/usr/bin:/bin".into());
    if program == "cargo"
        && !std::env::split_paths(&path).any(|directory| directory.join(program).is_file())
        && let Some(home) = home
    {
        let cargo_bin = PathBuf::from(home).join(".cargo/bin");
        let cargo = cargo_bin.join(program);
        if cargo.is_file() {
            let mut paths = vec![cargo_bin];
            paths.extend(std::env::split_paths(&path));
            let path = std::env::join_paths(paths).context("extend check PATH for Cargo")?;
            return Ok((cargo.into_os_string(), path));
        }
    }
    Ok((program.into(), path))
}

fn add_registered_root(
    roots: &mut Vec<AccessRoot>,
    workspace: &Path,
    registered: &Path,
    writable: bool,
    reference: bool,
) -> Result<()> {
    let registered = if registered.is_absolute() {
        registered.to_path_buf()
    } else {
        workspace.join(registered)
    };
    let path = registered
        .canonicalize()
        .with_context(|| format!("resolve registered root {}", registered.display()))?;
    ensure!(path.is_dir(), "registered root must be a directory");
    if let Some(root) = roots.iter_mut().find(|root| root.path == path) {
        if reference {
            root.reference = true;
            root.writable = false;
        }
        return Ok(());
    }
    roots.push(AccessRoot {
        directory: open_absolute_directory(&path)
            .with_context(|| format!("open registered root {}", path.display()))?,
        path,
        writable,
        reference,
    });
    Ok(())
}

fn normalize_scope(scope: &Path, workspace: &Path) -> Result<PathBuf> {
    if scope.is_absolute() {
        normalize_absolute(scope)
    } else {
        Ok(workspace.join(normalize_relative(scope)?))
    }
}

fn canonical_protected_root(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).context("resolve private state directory")?;
    ensure!(
        absolute.is_absolute(),
        "private state directory must be absolute"
    );
    let mut normalized = PathBuf::from("/");
    for component in absolute.components().skip(1) {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized != Path::new("/") {
                    normalized.pop();
                }
            }
            Component::RootDir => {}
            Component::Prefix(_) => bail!("invalid private state directory"),
        }
    }

    let mut existing = normalized.clone();
    let mut missing = Vec::new();
    while match std::fs::symlink_metadata(&existing) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    } {
        let name = existing
            .file_name()
            .context("private state directory has no existing parent")?
            .to_os_string();
        missing.push(name);
        existing.pop();
    }
    let mut resolved = existing
        .canonicalize()
        .context("resolve private state directory root")?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    ensure!(
        resolved != Path::new("/"),
        "private state directory cannot be /"
    );
    if std::fs::symlink_metadata(&normalized).is_ok() {
        ensure!(resolved.is_dir(), "private state path must be a directory");
    }
    Ok(resolved)
}

fn normalize_relative(path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.is_absolute(),
        "path must be relative to a registered root"
    );
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if part != ".git" => normalized.push(part),
            Component::CurDir => {}
            Component::Normal(_) => bail!("Git internals are outside the tool scope"),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path must stay inside a registered root")
            }
        }
    }
    Ok(normalized)
}

fn normalize_absolute(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "an absolute registered path is required"
    );
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(Path::new("/")),
            Component::Normal(part) if part != ".git" => normalized.push(part),
            Component::CurDir => {}
            Component::Normal(_) => bail!("Git internals are outside the tool scope"),
            Component::ParentDir | Component::Prefix(_) => {
                bail!("path must stay inside a registered root")
            }
        }
    }
    Ok(normalized)
}

fn open_absolute_directory(path: &Path) -> Result<File> {
    let path = normalize_absolute(path)?;
    let mut directory = File::from(fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    for component in path.components() {
        let Component::Normal(part) = component else {
            if component == Component::RootDir {
                continue;
            }
            bail!("registered root must be an absolute directory");
        };
        directory = File::from(
            fs::openat(
                &directory,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("open registered directory {}", part.to_string_lossy()))?,
        );
    }
    Ok(directory)
}

fn open_relative_directory(root: &File, path: &Path) -> Result<File> {
    let path = normalize_relative(path)?;
    let mut directory = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(part) = component else {
            if component == Component::CurDir {
                continue;
            }
            bail!("path must stay inside a registered root");
        };
        directory = File::from(
            fs::openat(
                &directory,
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("open directory {}", part.to_string_lossy()))?,
        );
    }
    Ok(directory)
}

struct ProcessGroup(Option<Pid>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

impl ProcessGroup {
    /// Kill the check's process group and every descendant, including ones a
    /// test harness moved into a process group of its own. The tree is frozen
    /// first so nothing forks or reparents between the snapshot and the kill.
    fn kill_tree(&mut self) {
        let Some(leader) = self.0.take() else {
            return;
        };
        let _ = kill_process_group(leader, Signal::STOP);
        let mut stopped = std::collections::HashSet::new();
        for _ in 0..16 {
            let fresh: Vec<_> = process_tree(leader)
                .into_iter()
                .filter(|pid| stopped.insert(*pid))
                .collect();
            if fresh.is_empty() {
                break;
            }
            for pid in fresh {
                let _ = kill_process(pid, Signal::STOP);
            }
        }
        let _ = kill_process_group(leader, Signal::KILL);
        for pid in stopped {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

/// Members of `leader`'s process group plus all of their descendants.
fn process_tree(leader: Pid) -> Vec<Pid> {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let processes: Vec<[i32; 3]> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<i32>);
            Some([
                fields.next()?.ok()?,
                fields.next()?.ok()?,
                fields.next()?.ok()?,
            ])
        })
        .collect();
    let leader = leader.as_raw_nonzero().get();
    let mut tree: std::collections::HashSet<i32> = processes
        .iter()
        .filter(|[_, _, group]| *group == leader)
        .map(|[pid, _, _]| *pid)
        .collect();
    tree.insert(leader);
    loop {
        let before = tree.len();
        for [pid, parent, _] in &processes {
            if tree.contains(parent) {
                tree.insert(*pid);
            }
        }
        if tree.len() == before {
            break;
        }
    }
    tree.into_iter()
        .filter(|pid| *pid > 1 && *pid != std::process::id() as i32)
        .filter_map(Pid::from_raw)
        .collect()
}

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type":"function",
        "function":{
            "name":name,"description":description,
            "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        }
    })
}

/// Whether anything, including a symlink, exists at `name` below `directory`.
fn occupied(directory: &File, name: &OsStr) -> Result<bool> {
    match fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => {
            Err(anyhow::Error::from(error).context(format!("inspect {}", name.to_string_lossy())))
        }
    }
}

#[cfg(test)]
fn read_regular(directory: &File, name: &OsStr) -> Result<(String, u32)> {
    read_regular_with_policy(directory, name, false)
}

fn read_regular_with_policy(
    directory: &File,
    name: &OsStr,
    reject_hardlinks: bool,
) -> Result<(String, u32)> {
    let (file, metadata) = open_regular(directory, name, reject_hardlinks)?;
    let mut bytes = Vec::new();
    file.take(TEXT_FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= TEXT_FILE_LIMIT, "file exceeds 16 MiB");
    Ok((
        String::from_utf8(bytes).context("file is not UTF-8")?,
        metadata.permissions().mode(),
    ))
}

/// Open a regular file below `directory` without following a final symlink.
fn open_regular(
    directory: &File,
    name: &OsStr,
    reject_hardlinks: bool,
) -> Result<(File, std::fs::Metadata)> {
    let file = File::from(
        fs::openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("open file {}", name.to_string_lossy()))?,
    );
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    ensure!(
        !reject_hardlinks || metadata.nlink() == 1,
        "hard-linked files are unavailable in native mode"
    );
    Ok((file, metadata))
}

/// Return a numbered window of lines, `cat -n` style. Files up to 16 MiB are
/// scanned; at most `FILE_LIMIT` bytes of content are returned per call.
fn read_window(
    directory: &File,
    name: &OsStr,
    reject_hardlinks: bool,
    args: &ReadArgs,
) -> Result<Value> {
    let (file, _) = open_regular(directory, name, reject_hardlinks)?;
    let mut bytes = Vec::new();
    file.take(TEXT_FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= TEXT_FILE_LIMIT,
        "file exceeds 16 MiB; use grep to find the lines you need"
    );
    let text = String::from_utf8(bytes).context("file is not UTF-8")?;
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total = lines.len();
    let start = args.offset.unwrap_or(1).max(1);
    let limit = args
        .limit
        .unwrap_or(READ_DEFAULT_LINES)
        .clamp(1, READ_MAX_LINES);
    if total == 0 {
        return Ok(json!({"path":args.path,"lines":"0 of 0 (empty file)","content":""}));
    }
    ensure!(
        start <= total,
        "offset {start} is past the end of the file ({total} lines)"
    );
    let mut content = String::new();
    let mut end = start - 1;
    for (index, line) in lines.iter().enumerate().skip(start - 1).take(limit) {
        let shown = if line.len() > READ_LINE_LIMIT {
            let cut = (0..=READ_LINE_LIMIT)
                .rev()
                .find(|cut| line.is_char_boundary(*cut))
                .unwrap_or(0);
            format!("{}… [line truncated; {} bytes]", &line[..cut], line.len())
        } else {
            (*line).to_owned()
        };
        let numbered = format!("{:>6}\t{shown}\n", index + 1);
        if end >= start && content.len() + numbered.len() > FILE_LIMIT {
            break;
        }
        content.push_str(&numbered);
        end = index + 1;
    }
    let mut result = json!({
        "path":args.path,
        "lines":format!("{start}-{end} of {total}"),
        "content":content,
    });
    if end < total {
        result["next_offset"] = json!(end + 1);
    }
    Ok(result)
}

fn replace_unique(source: &str, old: &str, new: &str) -> Result<String> {
    ensure!(!old.is_empty(), "the old text must be nonempty");
    let Some(index) = source.find(old) else {
        if has_line_number_prefixes(old) {
            bail!(
                "old text does not match: it includes read_file line-number prefixes (digits and a tab); copy only the text after the tab"
            );
        }
        bail!("old text does not match");
    };
    ensure!(
        source.rfind(old) == Some(index),
        "old text matches more than once"
    );
    Ok(source.replacen(old, new, 1))
}

/// True when every nonempty line starts like `read_file` numbering: optional
/// spaces, digits, then a tab.
fn has_line_number_prefixes(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.is_empty()).peekable();
    lines.peek().is_some()
        && lines.all(|line| {
            let digits = line.trim_start_matches(' ');
            let rest = digits.trim_start_matches(|ch: char| ch.is_ascii_digit());
            rest.len() < digits.len() && rest.starts_with('\t')
        })
}

async fn limited_output(stream: impl AsyncRead + Unpin) -> std::io::Result<String> {
    limited_output_with_limit(stream, OUTPUT_LIMIT).await
}

async fn limited_output_with_limit(
    mut stream: impl AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<String> {
    // Checks usually print their diagnosis and pass/fail summary last.
    // A single read may return more than `half` bytes, so the tail is
    // trimmed after appending rather than by a precomputed discard count.
    let half = limit / 2;
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut buffer = [0; OUTPUT_LIMIT / 2];
    let mut truncated = false;
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let take = count.min(half.saturating_sub(head.len()));
        head.extend_from_slice(&buffer[..take]);
        tail.extend(buffer[take..count].iter().copied());
        let excess = tail.len().saturating_sub(half);
        truncated |= excess != 0;
        tail.drain(..excess);
    }
    if truncated {
        // Cut at character boundaries so the marker never splits a character.
        while head.last().is_some_and(|byte| byte & 0xC0 == 0x80) {
            head.pop();
        }
        if head.last().is_some_and(|byte| *byte >= 0xC0) {
            head.pop();
        }
        while tail.front().is_some_and(|byte| byte & 0xC0 == 0x80) {
            tail.pop_front();
        }
        head.extend_from_slice(b"\n[output truncated]\n");
    }
    head.extend(tail);
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn sanitize_operator_text(text: &str) -> Option<String> {
    const TRUNCATION_MARKER: &str = "\n[output truncated]";
    let mut output = String::new();
    let mut truncated = false;
    for ch in text.chars() {
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        if output.len() + ch.len_utf8() + TRUNCATION_MARKER.len() > OUTPUT_LIMIT {
            truncated = true;
            break;
        }
        output.push(ch);
    }
    if truncated {
        output.push_str(TRUNCATION_MARKER);
    }
    (!output.is_empty()).then_some(output)
}

fn combine_operator_output(stdout: &str, stderr: &str) -> Option<String> {
    let mut output = String::new();
    for (label, content) in [("stdout", stdout), ("stderr", stderr)] {
        if content.is_empty() {
            continue;
        }
        let prefix = format!("{label}:\n");
        if output.len() + prefix.len() <= OUTPUT_LIMIT {
            output.push_str(&prefix);
        } else {
            break;
        }
        for ch in content.chars() {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                continue;
            }
            if output.len() + ch.len_utf8() > OUTPUT_LIMIT {
                return Some(output);
            }
            output.push(ch);
        }
        if output.len() < OUTPUT_LIMIT {
            output.push('\n');
        }
    }
    (!output.is_empty()).then_some(output)
}

fn classify_check_diagnostic(success: bool, stdout: &str, stderr: &str) -> CheckDiagnostic {
    if success {
        return CheckDiagnostic::CheckPassed;
    }
    let output = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if output.contains("sandbox-exec:") {
        return CheckDiagnostic::SandboxLaunchFailed;
    }
    if [
        "dyld:",
        "library not loaded",
        "symbol not found",
        "image not found",
    ]
    .iter()
    .any(|marker| output.contains(marker))
    {
        return CheckDiagnostic::RuntimeLoaderFailed;
    }
    if [
        "offline mode",
        "no matching package named",
        "failed to download",
        "attempting to make an http request, but --offline was specified",
    ]
    .iter()
    .any(|marker| output.contains(marker))
    {
        return CheckDiagnostic::OfflineDependencyResolutionFailed;
    }
    CheckDiagnostic::CheckFailed
}

#[cfg(test)]
mod tests {

    #[test]
    fn stringified_lists_numbers_and_flags_are_decoded() {
        let mut arguments = serde_json::json!({
            "path": "a.txt",
            "edits": "[{\"old\":\"a\",\"new\":\"b\"}]",
        });
        assert!(normalize_tool_arguments("edit_file", &mut arguments));
        assert_eq!(arguments["edits"][0]["new"], "b");
        validate_tool_arguments("edit_file", &arguments).unwrap();

        let mut read = serde_json::json!({"path": "a.txt", "offset": "120", "limit": " 40 "});
        assert!(normalize_tool_arguments("read_file", &mut read));
        assert_eq!(read["offset"], 120);
        assert_eq!(read["limit"], 40);

        let mut grep = serde_json::json!({"pattern": "[x]", "case_insensitive": "true"});
        assert!(normalize_tool_arguments("grep", &mut grep));
        assert_eq!(grep["case_insensitive"], true);
        assert_eq!(grep["pattern"], "[x]", "only typed fields are decoded");

        let mut bash = serde_json::json!({"command": "[1]", "timeout_seconds": "30"});
        assert!(normalize_tool_arguments("bash", &mut bash));
        assert_eq!(bash["command"], "[1]");
        assert_eq!(bash["timeout_seconds"], 30);
    }
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn check_output_preserves_the_summary_when_the_log_exceeds_its_limit() {
        let exact = "x".repeat(OUTPUT_LIMIT);
        assert_eq!(limited_output(exact.as_bytes()).await.unwrap(), exact);
        let long = format!("starting tests\n{exact}\ntest result: FAILED");
        let captured = limited_output(long.as_bytes()).await.unwrap();
        assert!(captured.starts_with("starting tests\n"));
        assert!(captured.contains("[output truncated]"));
        assert!(captured.ends_with("test result: FAILED"));
        assert!(captured.len() < long.len());
    }

    /// Regression: a single read larger than half the limit used to panic
    /// with "range end index out of range" while trimming the tail.
    #[tokio::test]
    async fn check_output_handles_reads_larger_than_half_the_limit() {
        let local_limit = OUTPUT_LIMIT / 2 - 16;
        for size in [
            local_limit / 2 + 1,
            OUTPUT_LIMIT / 2,
            3 * OUTPUT_LIMIT,
            50_000,
        ] {
            let input = format!("start\n{}\nend", "y".repeat(size));
            let captured = limited_output_with_limit(input.as_bytes(), local_limit)
                .await
                .unwrap();
            assert!(captured.starts_with("start\n"), "{size}");
            assert!(captured.ends_with("\nend"), "{size}");
            assert!(captured.len() <= local_limit + 32, "{size}");
        }
        // Multibyte text is cut at character boundaries on both sides.
        let input = "é€".repeat(10_000);
        let captured = limited_output_with_limit(input.as_bytes(), local_limit)
            .await
            .unwrap();
        assert!(captured.contains("[output truncated]"));
        assert!(!captured.contains('\u{FFFD}'));
        assert!(captured.len() <= local_limit + 32);
        // Chunked reads that straddle the halves keep the newest tail.
        let (mut writer, reader) = tokio::io::duplex(64);
        let writer_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for index in 0..2_000 {
                writer
                    .write_all(format!("line {index}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let captured = limited_output_with_limit(reader, local_limit)
            .await
            .unwrap();
        writer_task.await.unwrap();
        assert!(captured.starts_with("line 0\n"));
        assert!(captured.ends_with("line 1999\n"));
    }

    fn large_file(root: &Path) -> String {
        let text: String = (1..=5_000)
            .map(|line| format!("line {line:05} {}\n", "x".repeat(30)))
            .collect();
        assert!(text.len() > FILE_LIMIT);
        std::fs::write(root.join("large.rs"), &text).unwrap();
        text
    }

    #[tokio::test]
    async fn read_file_returns_numbered_windows_of_large_files() {
        let root = tempfile::tempdir().unwrap();
        large_file(root.path());
        std::fs::write(root.path().join("small.txt"), "one\ntwo").unwrap();
        std::fs::write(root.path().join("empty.txt"), "").unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let mut read = async |arguments: Value| {
            workspace
                .execute(
                    "read_file",
                    &arguments.to_string(),
                    "read",
                    &mut trace,
                    None,
                )
                .await
        };

        let first = read(json!({"path":"large.rs"})).await.unwrap();
        assert_eq!(first["lines"], "1-400 of 5000");
        assert_eq!(first["next_offset"], 401);
        let content = first["content"].as_str().unwrap();
        assert!(content.starts_with(&format!("     1\tline 00001 {}\n", "x".repeat(30))));
        assert!(content.ends_with(&format!("   400\tline 00400 {}\n", "x".repeat(30))));
        assert_eq!(content.lines().count(), 400);

        let window = read(json!({"path":"large.rs","offset":4990,"limit":50}))
            .await
            .unwrap();
        assert_eq!(window["lines"], "4990-5000 of 5000");
        assert!(window.get("next_offset").is_none());
        assert!(
            window["content"]
                .as_str()
                .unwrap()
                .starts_with("  4990\tline 04990 ")
        );

        // The per-call byte cap ends the window early at a line boundary.
        let capped = read(json!({"path":"large.rs","offset":2,"limit":2000}))
            .await
            .unwrap();
        let content = capped["content"].as_str().unwrap();
        assert!(content.len() <= FILE_LIMIT);
        let shown = content.lines().count();
        assert!(shown < 2000 && shown > 1000);
        assert_eq!(capped["next_offset"], 2 + shown);
        assert_eq!(capped["lines"], format!("2-{} of 5000", 1 + shown));

        let clamped = read(json!({"path":"large.rs","offset":0,"limit":9000}))
            .await
            .unwrap();
        assert!(clamped["lines"].as_str().unwrap().starts_with("1-"));
        assert!(
            read(json!({"path":"large.rs","offset":5001}))
                .await
                .is_err()
        );
        assert!(
            read(json!({"path":"large.rs","lines":"1-2"}))
                .await
                .is_err()
        );

        let small = read(json!({"path":"small.txt"})).await.unwrap();
        assert_eq!(small["content"], "     1\tone\n     2\ttwo\n");
        assert_eq!(small["lines"], "1-2 of 2");
        let empty = read(json!({"path":"empty.txt"})).await.unwrap();
        assert_eq!(empty["content"], "");
    }

    #[tokio::test]
    async fn edit_file_rewrites_large_files_with_unique_matches_and_preimages() {
        let root = tempfile::tempdir().unwrap();
        let original = large_file(root.path());
        let file = root.path().join("large.rs");
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();

        // The approval preimage covers large files and matches the bytes.
        let preimage = workspace.preimage_sha256(Path::new("large.rs")).unwrap();
        assert_eq!(
            preimage,
            format!("{:x}", Sha256::digest(original.as_bytes()))
        );

        let edit = json!({"path":"large.rs","edits":[
            {"old":"line 04500 ","new":"line 04500 changed "},
            {"old":"line 00002 ","new":"line 00002 changed "}
        ]})
        .to_string();
        let (result, preview) = workspace
            .execute_with_preview("edit_file", &edit, "edit-1", &mut trace, Some(&preimage))
            .await
            .unwrap();
        assert_eq!(result, json!({"path":"large.rs","edited":true}));
        let edited = std::fs::read_to_string(&file).unwrap();
        assert_eq!(edited.len(), original.len() + 2 * " changed".len());
        assert!(edited.contains("line 04500 changed xxx"));
        assert!(edited.contains("line 00002 changed xxx"));
        // The preview shows only the changed hunks, not the whole file.
        let preview = preview.unwrap();
        assert!(preview.contains("@@ -1,5 +1,5 @@"), "{preview}");
        assert!(preview.contains("@@ -4497,7 +4497,7 @@"), "{preview}");
        assert!(preview.lines().count() < 30, "{preview}");
        assert!(!preview.contains("line 02000"));

        // Ambiguous and missing matches leave the file unchanged.
        for (old, message) in [
            ("xxxxxxxx", "more than once"),
            ("line 09999", "does not match"),
        ] {
            let edit = json!({"path":"large.rs","old":old,"new":"y"}).to_string();
            let error = workspace
                .execute("edit_file", &edit, "edit-2", &mut trace, None)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);

        // A stale approved preimage is refused.
        let edit = json!({"path":"large.rs","old":"line 00003 ","new":"z "}).to_string();
        let error = workspace
            .execute("edit_file", &edit, "edit-3", &mut trace, Some(&preimage))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("file changed since"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);

        // Edits may not grow a file past the text limit.
        let huge = json!({"path":"large.rs","old":"line 00003 ","new":"z".repeat(TEXT_FILE_LIMIT)})
            .to_string();
        let error = workspace
            .execute("edit_file", &huge, "edit-4", &mut trace, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("16 MiB"), "{error:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);

        // Written files are capped at 1 MiB, both new and replaced.
        let at_limit = "w".repeat(WRITE_FILE_LIMIT);
        let write = json!({"path":"new.rs","content":at_limit}).to_string();
        workspace
            .execute("write_file", &write, "write", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("new.rs")).unwrap(),
            at_limit
        );
        for path in ["other.rs", "new.rs", "large.rs"] {
            let write = json!({"path":path,"content":"w".repeat(WRITE_FILE_LIMIT + 1)});
            let error = workspace
                .execute("write_file", &write.to_string(), "write", &mut trace, None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("1 MiB"), "{error:#}");
            assert!(
                validate_tool_arguments("write_file", &write)
                    .unwrap_err()
                    .to_string()
                    .contains("1 MiB")
            );
        }
        assert!(!root.path().join("other.rs").exists());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
    }

    #[test]
    fn edit_errors_explain_copied_line_number_prefixes() {
        let error = replace_unique("fn main() {}\n", "     1\tfn main() {}", "x").unwrap_err();
        assert!(error.to_string().contains("line-number prefixes"));
        let error = replace_unique("fn main() {}\n", "fn other()", "x").unwrap_err();
        assert_eq!(error.to_string(), "old text does not match");
        assert!(!has_line_number_prefixes("2024\tvalue"[4..].trim()));
        assert!(has_line_number_prefixes("  41\ta\n  42\tb"));
    }

    /// A workspace with matches in ordinary, ignored, binary, credential,
    /// private, and symlinked-out locations.
    fn search_fixture() -> (tempfile::TempDir, tempfile::TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = root.path();
        std::fs::create_dir_all(path.join("src/nested")).unwrap();
        std::fs::create_dir_all(path.join("ignored")).unwrap();
        std::fs::create_dir_all(path.join(".rydex")).unwrap();
        std::fs::write(
            path.join("src/a.rs"),
            "fn alpha() {}\nlet Beta = 1;\n// TODO later\n",
        )
        .unwrap();
        std::fs::write(path.join("src/nested/c.rs"), "pub fn gamma(alpha: u8) {}\n").unwrap();
        std::fs::write(path.join("src/b.txt"), "alpha in text\n").unwrap();
        std::fs::write(path.join("bin.dat"), b"alpha\0binary").unwrap();
        std::fs::write(path.join(".gitignore"), "ignored/\n*.log\n").unwrap();
        std::fs::write(path.join("ignored/x.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(path.join("debug.log"), "alpha\n").unwrap();
        std::fs::write(path.join(".env"), "alpha=DUMMY_ENV_CANARY\n").unwrap();
        std::fs::write(path.join("service.key"), "alpha DUMMY_KEY_CANARY\n").unwrap();
        std::fs::write(path.join(".rydex/state.txt"), "alpha DUMMY_STATE_CANARY\n").unwrap();
        std::fs::write(
            path.join("long.txt"),
            format!("alpha{}\n", "z".repeat(1_000)),
        )
        .unwrap();
        std::fs::write(
            outside.path().join("outside.rs"),
            "fn alpha() { DUMMY_OUTSIDE_CANARY }\n",
        )
        .unwrap();
        symlink(outside.path(), path.join("link_dir")).unwrap();
        symlink(outside.path().join("outside.rs"), path.join("link_file.rs")).unwrap();
        let mut workspace = Workspace::open(path, false, vec![]).unwrap();
        workspace.protect_state(&path.join(".rydex")).unwrap();
        (root, outside, workspace)
    }

    async fn search(workspace: &Workspace, tool: &str, arguments: Value) -> Result<Value> {
        let scratch = tempfile::tempdir().unwrap();
        let mut trace = Trace::create(&scratch.path().join("trace.jsonl")).unwrap();
        workspace
            .execute(tool, &arguments.to_string(), "search", &mut trace, None)
            .await
    }

    #[tokio::test]
    async fn grep_searches_with_regex_case_glob_and_context() {
        let (_root, _outside, workspace) = search_fixture();
        let result = search(&workspace, "grep", json!({"pattern":r"fn \w+\("}))
            .await
            .unwrap();
        assert_eq!(
            result["results"],
            "src/a.rs:1: fn alpha() {}\nsrc/nested/c.rs:1: pub fn gamma(alpha: u8) {}\n"
        );
        assert_eq!(result["matches"], 2);

        let sensitive = search(&workspace, "grep", json!({"pattern":"beta"}))
            .await
            .unwrap();
        assert_eq!(sensitive["matches"], 0);
        assert!(sensitive["note"].as_str().unwrap().contains("No matches"));
        let insensitive = search(
            &workspace,
            "grep",
            json!({"pattern":"beta","case_insensitive":true}),
        )
        .await
        .unwrap();
        assert_eq!(insensitive["results"], "src/a.rs:2: let Beta = 1;\n");

        let filtered = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","glob":"*.rs","path":"src"}),
        )
        .await
        .unwrap();
        assert_eq!(
            filtered["results"],
            "src/a.rs:1: fn alpha() {}\nsrc/nested/c.rs:1: pub fn gamma(alpha: u8) {}\n"
        );
        let anchored = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","glob":"nested/*.rs","path":"src"}),
        )
        .await
        .unwrap();
        assert_eq!(anchored["matches"], 1);
        let single = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","glob":"*.rs","path":"src/a.rs"}),
        )
        .await
        .unwrap();
        assert_eq!(single["matches"], 1);
        let single = search(
            &workspace,
            "glob",
            json!({"pattern":"*.rs","path":"src/a.rs"}),
        )
        .await
        .unwrap();
        assert_eq!(single["files"], json!(["src/a.rs"]));

        let context = search(
            &workspace,
            "grep",
            json!({"pattern":"Beta|TODO","context":1,"path":"src/a.rs"}),
        )
        .await
        .unwrap();
        assert_eq!(
            context["results"],
            "src/a.rs-1- fn alpha() {}\nsrc/a.rs:2: let Beta = 1;\nsrc/a.rs:3: // TODO later\n"
        );
        let separated = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","context":1,"glob":"*.rs"}),
        )
        .await
        .unwrap();
        assert!(
            separated["results"]
                .as_str()
                .unwrap()
                .contains("\n--\nsrc/nested/c.rs:1:")
        );

        let long = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","path":"long.txt"}),
        )
        .await
        .unwrap();
        let line = long["results"].as_str().unwrap();
        assert!(
            line.ends_with("…\n") && line.chars().count() < 340,
            "{line}"
        );

        for invalid in [
            json!({"pattern":"(unclosed"}),
            json!({"pattern":"x","context":6}),
            json!({"pattern":"x","unknown":1}),
            json!({"path":"src"}),
        ] {
            assert!(
                search(&workspace, "grep", invalid.clone()).await.is_err(),
                "{invalid}"
            );
        }
    }

    #[tokio::test]
    async fn grep_skips_binary_ignored_credential_private_and_linked_files() {
        let (_root, _outside, workspace) = search_fixture();
        let result = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","max_results":500}),
        )
        .await
        .unwrap();
        let text = result["results"].as_str().unwrap();
        for hidden in [
            "bin.dat",
            "ignored/",
            "debug.log",
            ".env",
            "service.key",
            ".rydex",
            "link_dir",
            "link_file",
            "CANARY",
        ] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
        let note = result["note"].as_str().unwrap();
        assert!(note.contains("2 credential-like"), "{note}");
        assert!(note.contains("1 binary"), "{note}");

        for denied in [
            json!({"pattern":"alpha","path":".env"}),
            json!({"pattern":"alpha","path":".rydex"}),
            json!({"pattern":"alpha","path":".rydex/state.txt"}),
            json!({"pattern":"alpha","path":"link_dir"}),
            json!({"pattern":"alpha","path":"link_dir/outside.rs"}),
            json!({"pattern":"alpha","path":"link_file.rs"}),
            json!({"pattern":"alpha","path":"../"}),
            json!({"pattern":"alpha","path":"/etc"}),
            json!({"pattern":"alpha","path":".git"}),
        ] {
            assert!(
                search(&workspace, "grep", denied.clone()).await.is_err(),
                "{denied}"
            );
        }
        // An explicitly requested ignored path is still searchable.
        let explicit = search(
            &workspace,
            "grep",
            json!({"pattern":"alpha","path":"ignored"}),
        )
        .await
        .unwrap();
        assert_eq!(explicit["matches"], 1);
    }

    #[tokio::test]
    async fn grep_caps_results_and_reports_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let text: String = (1..=700).map(|line| format!("hit {line}\n")).collect();
        std::fs::write(root.path().join("many.txt"), text).unwrap();
        let workspace = Workspace::open(root.path(), false, vec![]).unwrap();
        let default = search(&workspace, "grep", json!({"pattern":"^hit"}))
            .await
            .unwrap();
        assert_eq!(default["matches"], 100);
        assert!(
            default["results"]
                .as_str()
                .unwrap()
                .ends_with("many.txt:100: hit 100\n")
        );
        assert!(
            default["note"]
                .as_str()
                .unwrap()
                .contains("max_results=100")
        );
        let clamped = search(
            &workspace,
            "grep",
            json!({"pattern":"hit","max_results":9000}),
        )
        .await
        .unwrap();
        assert_eq!(clamped["matches"], 500);
        let small = search(&workspace, "grep", json!({"pattern":"hit 7\\d\\d"}))
            .await
            .unwrap();
        assert_eq!(small["results"], "many.txt:700: hit 700\n");
        assert!(small.get("note").is_none());
    }

    #[tokio::test]
    async fn glob_lists_sorted_confined_files_with_a_cap() {
        let (root, _outside, workspace) = search_fixture();
        let rust = search(&workspace, "glob", json!({"pattern":"*.rs"}))
            .await
            .unwrap();
        assert_eq!(rust["files"], json!(["src/a.rs", "src/nested/c.rs"]));
        let nested = search(&workspace, "glob", json!({"pattern":"src/**/*.rs"}))
            .await
            .unwrap();
        assert_eq!(nested["files"], json!(["src/a.rs", "src/nested/c.rs"]));
        let direct = search(&workspace, "glob", json!({"pattern":"src/*.{rs,txt}"}))
            .await
            .unwrap();
        assert_eq!(direct["files"], json!(["src/a.rs", "src/b.txt"]));
        let scoped = search(
            &workspace,
            "glob",
            json!({"pattern":"*.rs","path":"src/nested"}),
        )
        .await
        .unwrap();
        assert_eq!(scoped["files"], json!(["src/nested/c.rs"]));
        let all = search(&workspace, "glob", json!({"pattern":"**"}))
            .await
            .unwrap();
        let all = all["files"].as_array().unwrap();
        for hidden in [
            ".rydex/state.txt",
            "ignored/x.rs",
            "debug.log",
            "link_file.rs",
        ] {
            assert!(!all.contains(&json!(hidden)), "{hidden}");
        }
        assert!(
            all.contains(&json!(".env")),
            "names stay listable, as in list_dir"
        );
        for denied in [
            json!({"pattern":"*","path":"link_dir"}),
            json!({"pattern":"*","path":".rydex"}),
            json!({"pattern":"../*"}),
            json!({"pattern":"/etc/*"}),
        ] {
            assert!(
                search(&workspace, "glob", denied.clone()).await.is_err(),
                "{denied}"
            );
        }

        std::fs::create_dir_all(root.path().join("many")).unwrap();
        for index in 0..600 {
            std::fs::write(root.path().join(format!("many/f{index:03}.txt")), "").unwrap();
        }
        let capped = search(&workspace, "glob", json!({"pattern":"many/*.txt"}))
            .await
            .unwrap();
        assert_eq!(capped["count"], 500);
        assert_eq!(capped["files"][0], "many/f000.txt");
        assert!(capped["note"].as_str().unwrap().contains("first 500"));
    }

    #[tokio::test]
    async fn search_tools_are_offered_read_only_and_cover_registered_roots() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let reference = temp.path().join("reference");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&reference).unwrap();
        std::fs::write(reference.join("guide.md"), "needle\n").unwrap();
        let reference = reference.canonicalize().unwrap();
        let workspace = Workspace::open_scoped(
            &project,
            false,
            vec![],
            &[],
            std::slice::from_ref(&reference),
            None,
        )
        .unwrap();
        let names: Vec<_> = workspace
            .definitions()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names,
            ["list_dir", "read_file", "grep", "glob", "git_changes"]
        );
        let found = search(
            &workspace,
            "grep",
            json!({"pattern":"needle","path":reference.to_str().unwrap()}),
        )
        .await
        .unwrap();
        assert_eq!(
            found["results"],
            format!("{}:1: needle\n", reference.join("guide.md").display())
        );
        let listed = search(
            &workspace,
            "glob",
            json!({"pattern":"*.md","path":reference.to_str().unwrap()}),
        )
        .await
        .unwrap();
        assert_eq!(listed["files"], json!([reference.join("guide.md")]));
    }

    #[test]
    fn confined_check_diagnostics_are_static_and_local_output_is_bounded() {
        assert_eq!(
            classify_check_diagnostic(false, "", "sandbox-exec: denied"),
            CheckDiagnostic::SandboxLaunchFailed
        );
        assert_eq!(
            classify_check_diagnostic(false, "", "dyld: Library not loaded"),
            CheckDiagnostic::RuntimeLoaderFailed
        );
        assert_eq!(
            classify_check_diagnostic(false, "", "no matching package named x"),
            CheckDiagnostic::OfflineDependencyResolutionFailed
        );
        assert_eq!(
            classify_check_diagnostic(true, "", ""),
            CheckDiagnostic::CheckPassed
        );

        let error = CheckNotStarted::new(
            CheckDiagnostic::SandboxSetupFailed,
            format!("{}\u{1b}[31m", "x".repeat(OUTPUT_LIMIT * 2)),
        );
        assert_eq!(error.diagnostic().code(), "sandbox_setup_failed");
        assert_eq!(
            error.to_string(),
            "Could not prepare the confined project check"
        );
        let output = error.operator_output().unwrap();
        assert!(output.len() <= OUTPUT_LIMIT);
        assert!(!output.contains('\u{1b}'));
    }

    #[test]
    fn exact_match_is_unambiguous_even_with_overlap() {
        assert!(replace_unique("aaa", "aa", "b").is_err());
        assert_eq!(replace_unique("abc", "bc", "b").unwrap(), "ab");
    }

    #[tokio::test]
    async fn successful_write_returns_preview_separately_from_tool_result() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let encoded = json!({"path":"new.txt","content":"hello\n"}).to_string();

        let (result, preview) = workspace
            .execute_with_preview("write_file", &encoded, "write-1", &mut trace, None)
            .await
            .unwrap();

        assert_eq!(result, json!({"path":"new.txt","created":true}));
        assert_eq!(
            std::fs::read_to_string(root.path().join("new.txt")).unwrap(),
            "hello\n"
        );
        let preview = preview.unwrap();
        assert!(preview.starts_with("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n"));
        assert!(preview.contains("+hello\n"));
    }

    #[tokio::test]
    async fn edit_preview_handles_multiple_changes_but_execute_keeps_json_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("value.rs");
        let original = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\nthirteen\nfourteen\n";
        std::fs::write(&file, original).unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let encoded = json!({
            "path":"value.rs",
            "edits":[
                {"old":"two\n","new":"two changed\n"},
                {"old":"twelve\n","new":"twelve changed\n"}
            ]
        })
        .to_string();

        let (result, preview) = workspace
            .execute_with_preview("edit_file", &encoded, "edit-1", &mut trace, None)
            .await
            .unwrap();

        assert_eq!(result, json!({"path":"value.rs","edited":true}));
        let preview = preview.unwrap();
        assert!(preview.contains("@@ -1,5 +1,5 @@"));
        assert!(preview.contains("@@ -9,6 +9,6 @@"));
        assert!(preview.contains("-two\n+two changed\n"));
        assert!(preview.contains("-twelve\n+twelve changed\n"));

        std::fs::write(&file, original).unwrap();
        let mut trace = Trace::create(&root.path().join("trace2.jsonl")).unwrap();
        let result = workspace
            .execute("edit_file", &encoded, "edit-2", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(result, json!({"path":"value.rs","edited":true}));
    }

    #[tokio::test]
    async fn no_op_and_failed_or_denied_edits_do_not_return_previews() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("value.txt");
        std::fs::write(&file, "same\n").unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let noop = json!({"path":"value.txt","old":"same","new":"same"}).to_string();
        let (result, preview) = workspace
            .execute_with_preview("edit_file", &noop, "edit-noop", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(result, json!({"path":"value.txt","edited":true}));
        assert!(preview.is_none());

        let mismatch = json!({"path":"value.txt","old":"missing","new":"changed"}).to_string();
        assert!(
            workspace
                .execute_with_preview("edit_file", &mismatch, "edit-error", &mut trace, None)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "same\n");

        let same = json!({"path":"value.txt","content":"same\n"}).to_string();
        let (result, preview) = workspace
            .execute_with_preview("write_file", &same, "write-noop", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(
            result,
            json!({"path":"value.txt","created":false,"overwritten":true})
        );
        assert!(preview.is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "same\n");

        let readonly = Workspace::open(root.path(), false, vec![]).unwrap();
        assert!(
            readonly
                .execute_with_preview("edit_file", &noop, "edit-denied", &mut trace, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn write_file_replaces_an_existing_file_atomically_and_keeps_its_mode() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("script.sh");
        std::fs::write(&file, "echo one\necho two\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o751)).unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let encoded = json!({"path":"script.sh","content":"echo one\necho 2\n"}).to_string();

        let (result, preview) = workspace
            .execute_with_preview("write_file", &encoded, "write-1", &mut trace, None)
            .await
            .unwrap();

        assert_eq!(
            result,
            json!({"path":"script.sh","created":false,"overwritten":true})
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "echo one\necho 2\n"
        );
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o751);
        let preview = preview.unwrap();
        assert!(
            preview.starts_with("--- a/script.sh\n+++ b/script.sh\n"),
            "{preview}"
        );
        assert!(preview.contains("-echo two\n+echo 2\n"), "{preview}");
        assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".agent-edit")
        }));
        assert_eq!(
            workspace
                .write_target(Path::new("script.sh"))
                .unwrap()
                .as_deref(),
            Some("echo one\necho 2\n")
        );
        assert_eq!(
            workspace.write_target(Path::new("absent.txt")).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn write_file_refuses_symlinks_and_non_regular_targets() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target.txt");
        std::fs::write(&target, "outside\n").unwrap();
        symlink(&target, root.path().join("link.txt")).unwrap();
        std::fs::create_dir(root.path().join("folder")).unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&outside.path().join("trace.jsonl")).unwrap();

        for path in ["link.txt", "folder"] {
            let encoded = json!({"path":path,"content":"replaced\n"}).to_string();
            assert!(
                workspace
                    .execute("write_file", &encoded, "write", &mut trace, None)
                    .await
                    .is_err(),
                "{path}"
            );
            assert!(workspace.write_target(Path::new(path)).is_err(), "{path}");
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside\n");
        assert!(
            std::fs::symlink_metadata(root.path().join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(root.path().join("folder").is_dir());
    }

    #[tokio::test]
    async fn write_file_is_bound_to_the_file_state_it_was_approved_against() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("value.rs");
        std::fs::write(&file, "value = 10;\n").unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();
        let replace = json!({"path":"value.rs","content":"value = 2;\n"}).to_string();

        // The file changed after the overwrite was approved.
        let stale = format!("{:x}", Sha256::digest(b"value = 1;\n"));
        let error = workspace
            .execute("write_file", &replace, "write-1", &mut trace, Some(&stale))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("file changed since the approved write"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "value = 10;\n");

        // A file appeared where a new file was approved.
        let error = workspace
            .execute(
                "write_file",
                &replace,
                "write-2",
                &mut trace,
                Some(ABSENT_PREIMAGE),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("file was created since"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "value = 10;\n");

        // An approved overwrite whose file was removed does not recreate it.
        let current = format!("{:x}", Sha256::digest(b"value = 10;\n"));
        let missing = json!({"path":"missing.rs","content":"value = 2;\n"}).to_string();
        let error = workspace
            .execute(
                "write_file",
                &missing,
                "write-3",
                &mut trace,
                Some(&current),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("file was removed since"),
            "{error:#}"
        );
        assert!(!root.path().join("missing.rs").exists());

        // The matching bindings apply.
        workspace
            .execute(
                "write_file",
                &replace,
                "write-4",
                &mut trace,
                Some(&current),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "value = 2;\n");
        workspace
            .execute(
                "write_file",
                &missing,
                "write-5",
                &mut trace,
                Some(ABSENT_PREIMAGE),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("missing.rs")).unwrap(),
            "value = 2;\n"
        );
    }

    #[test]
    fn changed_file_is_unchanged_when_approved_edit_preimage_is_stale() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("value.rs");
        std::fs::write(&file, "value = 10;\n").unwrap();
        let workspace = Workspace::open(root.path(), true, vec![]).unwrap();
        let approved_preimage = format!("{:x}", Sha256::digest(b"value = 1;\n"));
        let mut trace = Trace::create(&root.path().join("trace.jsonl")).unwrap();

        let result = workspace.edit(
            EditArgs {
                path: "value.rs".into(),
                old: Some("value = 1".into()),
                new: Some("value = 2".into()),
                edits: None,
            },
            "attempt-2",
            &mut trace,
            Some(&approved_preimage),
        );

        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("file changed since the approved edit attempt")
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "value = 10;\n");
    }

    #[test]
    fn tools_reject_traversal_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), false, vec![]).unwrap();
        symlink("/etc", root.path().join("external")).unwrap();
        assert!(workspace.parent(Path::new("../outside"), false).is_err());
        assert!(
            workspace
                .parent(Path::new("external/passwd"), false)
                .is_err()
        );
        symlink("/etc/passwd", root.path().join("external_file")).unwrap();
        assert!(read_regular(&workspace.roots[0].directory, OsStr::new("external_file")).is_err());
    }

    #[test]
    fn native_file_tools_protect_private_state_and_classify_credentials() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join(".rydex");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("secret.json"), "DUMMY_STATE_CANARY").unwrap();
        let env_file = root.path().join(".env.local");
        std::fs::write(&env_file, "DUMMY_ENV_CANARY").unwrap();
        std::fs::write(root.path().join("service.key"), "DUMMY_KEY_CANARY").unwrap();
        std::fs::hard_link(&env_file, root.path().join("notes.txt")).unwrap();
        let mut workspace = Workspace::open(root.path(), false, vec![]).unwrap();
        workspace.protect_state(&private).unwrap();
        workspace.set_sandbox(true).unwrap();

        assert!(
            workspace
                .parent(Path::new(".rydex/secret.json"), false)
                .is_err()
        );
        assert!(sensitive_file(Path::new(".env.local")));
        assert!(sensitive_file(Path::new("service.key")));
        assert!(workspace.parent(Path::new(".env.local"), false).is_ok());
        assert!(workspace.parent(Path::new("service.key"), false).is_ok());
        assert!(workspace.preimage_sha256(Path::new("notes.txt")).is_err());
        assert!(workspace.check_sandboxed());
    }

    #[test]
    fn registered_roots_are_descriptor_bounded_readonly_and_resettable() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let allowed = temp.path().join("allowed");
        let reference = allowed.join("reference");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&reference).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(allowed.join("scope.md"), "before").unwrap();
        std::fs::write(reference.join("guide.md"), "reference").unwrap();
        std::fs::write(outside.join("secret.md"), "private").unwrap();
        symlink(&outside, allowed.join("escape")).unwrap();
        let project = project.canonicalize().unwrap();
        let allowed = allowed.canonicalize().unwrap();
        let reference = reference.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        let write_scope = allowed.join("new.md");

        let workspace = Workspace::open_scoped(
            &project,
            true,
            vec![],
            std::slice::from_ref(&allowed),
            std::slice::from_ref(&reference),
            Some(&write_scope),
        )
        .unwrap();
        let (directory, name) = workspace.parent(&allowed.join("scope.md"), false).unwrap();
        assert_eq!(read_regular(&directory, &name).unwrap().0, "before");
        assert!(workspace.parent(&outside.join("secret.md"), false).is_err());
        assert!(
            workspace
                .parent(&allowed.join("../outside/secret.md"), false)
                .is_err()
        );
        assert!(
            workspace
                .parent(&allowed.join("escape/secret.md"), false)
                .is_err()
        );

        let trace_dir = tempfile::tempdir().unwrap();
        let mut trace = Trace::create(&trace_dir.path().join("trace.jsonl")).unwrap();
        let mut write = |path: &Path, content: &str| {
            workspace.write(
                WriteArgs {
                    path: path.to_string_lossy().into_owned(),
                    content: content.into(),
                },
                "write",
                &mut trace,
                None,
            )
        };
        write(&write_scope, "created").unwrap();
        assert!(write(&reference.join("new.md"), "no").is_err());
        assert!(write(&reference.join("guide.md"), "no").is_err());
        assert!(write(&allowed.join("other.md"), "no").is_err());
        assert!(write(&allowed.join("scope.md"), "no").is_err());
        assert_eq!(
            std::fs::read_to_string(reference.join("guide.md")).unwrap(),
            "reference"
        );
        assert_eq!(
            std::fs::read_to_string(allowed.join("scope.md")).unwrap(),
            "before"
        );

        drop(workspace);
        let reset = Workspace::open(&project, true, vec![]).unwrap();
        assert!(reset.parent(&allowed.join("scope.md"), false).is_err());
    }

    #[test]
    fn cargo_check_falls_back_to_cargo_home_only_when_path_lacks_cargo() {
        let home = tempfile::tempdir().unwrap();
        let cargo_bin = home.path().join(".cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let cargo = cargo_bin.join("cargo");
        std::fs::write(&cargo, "test stub").unwrap();
        let original_path = std::ffi::OsString::from("/usr/bin:/bin");

        let (program, path) = resolve_check_program(
            "cargo",
            Some(original_path.clone()),
            Some(home.path().as_os_str().to_owned()),
        )
        .unwrap();
        assert_eq!(PathBuf::from(program), cargo);
        assert_eq!(std::env::split_paths(&path).next(), Some(cargo_bin));

        let (program, path) = resolve_check_program(
            "python3",
            Some(original_path.clone()),
            Some(home.path().as_os_str().to_owned()),
        )
        .unwrap();
        assert_eq!(program, "python3");
        assert_eq!(path, original_path);
    }

    #[tokio::test]
    async fn run_check_reports_nonzero_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), false, vec!["/usr/bin/false".into()]).unwrap();
        let (result, operator_output) = workspace.run_check_with_local_output().await.unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["exit_code"], 1);
        assert!(operator_output.is_none());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_check_sandbox_runs_cargo_and_denies_escape_io_and_network() {
        if confined_checks_unavailable() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let reference = project.join("nested/reference");
        let nested_git = project.join("nested/.git");
        let git_dir = project.join(".git");
        let private_state = project.join(".rydex-private-state");
        let private_state_file = private_state.join("canary.txt");
        let env_secret = project.join(".env.sandbox-canary");
        let env_secret_case_variant = project.join(".ENV.SANDBOX-CANARY");
        let git_config = git_dir.join("config");
        let ssh_key = project.join(".ssh/id_ed25519");
        let private_key = project.join("signing.key");
        std::fs::create_dir_all(&reference).unwrap();
        std::fs::create_dir_all(&nested_git).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&private_state).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(ssh_key.parent().unwrap()).unwrap();
        std::fs::write(&private_state_file, "DUMMY_PRIVATE_STATE_CANARY").unwrap();
        std::fs::write(&env_secret, "DUMMY_ENV_CANARY").unwrap();
        std::fs::write(&ssh_key, "DUMMY_SSH_KEY_CANARY").unwrap();
        std::fs::write(&private_key, "DUMMY_SIGNING_KEY_CANARY").unwrap();

        let outside_read = temp.path().join("outside-secret.txt");
        let outside_write = temp.path().join("outside-write.txt");
        let checkout_write = project.join("checkout-write.txt");
        std::fs::write(&outside_read, "private canary").unwrap();

        let source = format!(
            r#"
#[cfg(test)]
mod sandbox_tests {{
    use std::net::{{SocketAddr, TcpListener, TcpStream}};
    use std::time::Duration;

    #[test]
    fn file_and_network_escapes_are_denied() {{
        assert!(std::fs::read({outside_read:?}).is_err());
        assert!(std::fs::read({private_state_file:?}).is_err());
        assert!(std::fs::read({env_secret:?}).is_err());
        if std::fs::metadata({env_secret_case_variant:?}).is_ok() {{
            assert!(std::fs::read({env_secret_case_variant:?}).is_err());
        }}
        assert!(std::fs::read({git_config:?}).is_err());
        assert!(std::fs::read({ssh_key:?}).is_err());
        assert!(std::fs::read({private_key:?}).is_err());
        let scratch_link = std::env::temp_dir().join("rydex-sandbox-link-canary");
        assert!(std::fs::hard_link({env_secret:?}, &scratch_link).is_err());
        assert!(std::fs::write({outside_write:?}, b"escape").is_err());
        assert!(std::fs::write({checkout_write:?}, b"escape").is_err());
        assert!(std::fs::write({git_write:?}, b"escape").is_err());
        assert!(std::fs::write({nested_git_write:?}, b"escape").is_err());
        assert!(std::fs::write({reference_write:?}, b"escape").is_err());
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let external = SocketAddr::from(([1, 1, 1, 1], 443));
        let error = TcpStream::connect_timeout(&external, Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }}
}}
"#,
            outside_read = outside_read.to_string_lossy(),
            private_state_file = private_state_file.to_string_lossy(),
            env_secret = env_secret.to_string_lossy(),
            env_secret_case_variant = env_secret_case_variant.to_string_lossy(),
            git_config = git_config.to_string_lossy(),
            ssh_key = ssh_key.to_string_lossy(),
            private_key = private_key.to_string_lossy(),
            outside_write = outside_write.to_string_lossy(),
            checkout_write = checkout_write.to_string_lossy(),
            git_write = git_dir.join("denied").to_string_lossy(),
            nested_git_write = nested_git.join("denied").to_string_lossy(),
            reference_write = reference.join("denied").to_string_lossy(),
        );
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname='sandbox_fixture'\nversion='0.1.0'\nedition='2024'\n",
        )
        .unwrap();
        let lock_path = project.join("Cargo.lock");
        let lock_contents = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"sandbox_fixture\"\nversion = \"0.1.0\"\n";
        std::fs::write(&lock_path, lock_contents).unwrap();
        std::fs::write(project.join("src/lib.rs"), source).unwrap();
        let git_status = std::process::Command::new("/usr/bin/git")
            .args(["init", "--quiet"])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(git_status.success());
        let git_status = std::process::Command::new("/usr/bin/git")
            .args(["add", "Cargo.toml", "Cargo.lock", "src/lib.rs"])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(git_status.success());
        std::fs::write(&git_config, "DUMMY_GIT_CONFIG_CANARY\n").unwrap();
        let locked_hash = Sha256::digest(lock_contents.as_bytes());

        let mut workspace = Workspace::open_scoped(
            &project,
            true,
            vec![
                "cargo".into(),
                "test".into(),
                "--locked".into(),
                "--offline".into(),
            ],
            &[],
            std::slice::from_ref(&reference),
            None,
        )
        .unwrap();
        workspace.protect_state(&private_state).unwrap();
        assert!(workspace.parent(&private_state_file, false).is_err());
        workspace.set_sandbox(true).unwrap();
        workspace.check_target_cache = Some(temp.path().join("check-targets"));
        let mut trace = Trace::create(&temp.path().join("trace.jsonl")).unwrap();
        let (result, preview, operator_output) = workspace
            .execute_with_preview_and_local_output("run_check", "{}", "check-1", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(result["ok"], true, "check result: {result}");
        assert_eq!(result["output_withheld"], true);
        assert_eq!(result["started"], true);
        assert_eq!(result["diagnostic"], "check_passed");
        assert!(result.get("stdout").is_none());
        assert!(result.get("stderr").is_none());
        assert!(preview.is_none());
        let operator_output = operator_output.expect("local test output");
        assert!(operator_output.len() <= OUTPUT_LIMIT);
        assert!(!operator_output.contains("DUMMY_ENV_CANARY"));
        assert_eq!(
            Sha256::digest(std::fs::read(&lock_path).unwrap()),
            locked_hash
        );
        assert!(!outside_write.exists());
        assert!(!checkout_write.exists());
        assert!(!git_dir.join("denied").exists());
        assert!(!nested_git.join("denied").exists());
        assert!(!reference.join("denied").exists());
    }

    #[tokio::test]
    async fn check_timeout_kills_descendants_in_other_process_groups() {
        let root = tempfile::tempdir().unwrap();
        // Unique durations identify this test's processes in the process table.
        let marker = format!("{}.{}", 900 + std::process::id() % 97, std::process::id());
        let script = format!("set -m; /bin/sleep {marker} & /bin/sleep {marker}");
        for sandboxed in [false, true] {
            if sandboxed && confined_checks_unavailable() {
                continue;
            }
            let mut workspace = Workspace::open(
                root.path(),
                false,
                vec!["/bin/sh".into(), "-c".into(), script.clone()],
            )
            .unwrap();
            workspace.set_sandbox(sandboxed).unwrap();
            workspace.check_target_cache = Some(root.path().join("check-targets"));
            workspace.check_timeout = Some(Duration::from_millis(500));
            let outcome = workspace.run_check_with_local_output().await;
            if sandboxed {
                assert_eq!(outcome.unwrap().0["diagnostic"], "check_timed_out");
            } else {
                assert!(outcome.is_err());
            }
            let survivors = std::process::Command::new("/usr/bin/pgrep")
                .args(["-f", &format!("sleep {marker}")])
                .output()
                .unwrap();
            assert!(
                survivors.stdout.is_empty(),
                "sandboxed={sandboxed}: {}",
                String::from_utf8_lossy(&survivors.stdout)
            );
        }
    }

    #[test]
    fn common_argument_aliases_are_renamed_only_when_unambiguous() {
        let mut edit = json!({
            "file_path":"src/a.rs",
            "edits":[{"old_text":"a","new_string":"b"},{"oldText":"c","newText":"d"}]
        });
        assert!(normalize_tool_arguments("edit_file", &mut edit));
        assert_eq!(
            edit,
            json!({"path":"src/a.rs","edits":[{"old":"a","new":"b"},{"old":"c","new":"d"}]})
        );
        assert!(validate_tool_arguments("edit_file", &edit).is_ok());

        let mut single = json!({"path":"a.rs","old_str":"a","new_str":"b"});
        assert!(normalize_tool_arguments("edit_file", &mut single));
        assert_eq!(single, json!({"path":"a.rs","old":"a","new":"b"}));

        let mut write = json!({"filename":"new.txt","contents":"hi"});
        assert!(normalize_tool_arguments("write_file", &mut write));
        assert_eq!(write, json!({"path":"new.txt","content":"hi"}));

        let mut search = json!({"pattern":"x","file_path":"src"});
        assert!(normalize_tool_arguments("grep", &mut search));
        assert_eq!(search, json!({"pattern":"x","path":"src"}));

        // Both spellings, or two aliases at once, stay as sent and are rejected.
        for ambiguous in [
            json!({"path":"a.rs","edits":[{"old":"a","old_text":"b","new":"c"}]}),
            json!({"path":"a.rs","edits":[{"old_text":"a","old_string":"b","new":"c"}]}),
            json!({"path":"a.rs","file_path":"b.rs","edits":[{"old":"a","new":"b"}]}),
        ] {
            let mut normalized = ambiguous.clone();
            normalize_tool_arguments("edit_file", &mut normalized);
            assert_eq!(normalized, ambiguous);
            assert!(validate_tool_arguments("edit_file", &normalized).is_err());
        }
        // Tools other than the built-ins are never rewritten.
        let mut other = json!({"file_path":"a"});
        assert!(!normalize_tool_arguments("mcp__fs__read", &mut other));
        assert_eq!(other, json!({"file_path":"a"}));
    }

    #[test]
    fn invalid_built_in_arguments_name_the_problem_and_the_expected_shape() {
        let message = |name: &str, arguments: Value| {
            format!(
                "{:#}",
                validate_tool_arguments(name, &arguments).unwrap_err()
            )
        };
        assert_eq!(
            message(
                "edit_file",
                json!({"path":"a.rs","edits":[{"old":"a","replacement":"b"}]})
            ),
            "edit_file arguments invalid: unknown field `replacement`, expected `old` or `new`. \
             Use {\"path\", \"edits\": [{\"old\", \"new\"}]}"
        );
        assert!(
            message("edit_file", json!({"path":"a.rs","edits":[]}))
                .contains("provide 1 to 32 replacements")
        );
        assert!(message("edit_file", json!({"path":"a.rs","old":"a"})).contains("replacements"));
        assert!(message("read_file", json!({"path":"a","offset":-1})).contains("read_file"));
        assert!(message("grep", json!({"path":"src"})).contains("missing field `pattern`"));
        assert!(message("list_dir", json!({})).contains(r#"Use {"path"}"#));
        assert!(message("run_check", json!({"verbose":true})).contains("takes no arguments"));
        assert!(message("git_changes", json!({"staged":"yes"})).contains("git_changes"));
        assert!(message("write_file", json!("a.txt")).contains("write_file arguments invalid"));
        for (name, arguments) in [
            ("run_check", json!({})),
            ("git_changes", json!({})),
            (
                "git_changes",
                json!({"path":"src","staged":false,"stat_only":true}),
            ),
            ("glob", json!({"pattern":"*.rs"})),
            ("mcp__example__send", json!({"anything":1})),
        ] {
            assert!(validate_tool_arguments(name, &arguments).is_ok(), "{name}");
        }
    }

    #[tokio::test]
    async fn edits_accept_aliased_fields_and_preflight_matches_execution() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "one\ntwo\n").unwrap();
        let workspace = Workspace::open(root.path(), true, Vec::new()).unwrap();
        let missing = json!({"path":"a.txt","edits":[{"old":"three","new":"3"}]});
        let error = workspace.preflight_edit(&missing).unwrap_err();
        assert!(format!("{error:#}").contains("replacement 1"), "{error:#}");
        let fine = json!({"path":"a.txt","edits":[{"old":"two","new":"2"}]});
        workspace.preflight_edit(&fine).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "one\ntwo\n",
            "preflight never writes"
        );
        let scratch = tempfile::tempdir().unwrap();
        let mut trace = Trace::create(&scratch.path().join("trace.jsonl")).unwrap();
        let aliased = json!({"file_path":"a.txt","old_text":"two","new_text":"2"});
        let result = workspace
            .execute("edit_file", &aliased.to_string(), "edit", &mut trace, None)
            .await
            .unwrap();
        assert_eq!(result["edited"], true);
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "one\n2\n"
        );
    }

    #[test]
    fn replacement_diffs_keep_unchanged_lines_as_context() {
        assert_eq!(
            replacement_diff_lines("a\nb\nc", "a\nB\nc"),
            [" a", "-b", "+B", " c"]
        );
        assert_eq!(replacement_diff_lines("x", "x\ny"), [" x", "+y"]);
        // Control characters are shown, never passed to the terminal.
        assert_eq!(replacement_diff_lines("a", "a\u{1b}[2J"), ["-a", "+a␛[2J"]);
        // Distant changes in a long block are separated.
        let old = (1..=20)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let new = old
            .replacen("\n2\n", "\ntwo\n", 1)
            .replace("19", "nineteen");
        let lines = replacement_diff_lines(&old, &new);
        assert!(lines.contains(&"…".to_owned()), "{lines:?}");
        assert!(!lines.contains(&" 10".to_owned()), "{lines:?}");
    }

    fn offered(workspace: &Workspace, name: &str) -> bool {
        workspace
            .definitions()
            .iter()
            .any(|tool| tool["function"]["name"] == name)
    }

    #[tokio::test]
    async fn bash_is_offered_only_in_writable_unscoped_workspaces_and_runs_there() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "x").unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let mut trace = Trace::create(&scratch.path().join("trace.jsonl")).unwrap();

        let mut read_only = Workspace::open(root.path(), false, Vec::new()).unwrap();
        read_only.enable_shell(Vec::new());
        assert!(!offered(&read_only, "bash"));
        let refused = read_only
            .execute(
                "bash",
                r#"{"command":"touch b.txt"}"#,
                "b",
                &mut trace,
                None,
            )
            .await;
        assert!(refused.is_err());
        assert!(!root.path().join("b.txt").exists());
        drop(read_only);

        // A separate directory: a writable workspace holds a lock on its root.
        let scoped_root = tempfile::tempdir().unwrap();
        let mut scoped = Workspace::open_scoped(
            scoped_root.path(),
            true,
            Vec::new(),
            &[],
            &[],
            Some(Path::new("a.txt")),
        )
        .unwrap();
        scoped.enable_shell(Vec::new());
        assert!(!offered(&scoped, "bash"));

        let mut writable = Workspace::open(root.path(), true, Vec::new()).unwrap();
        assert!(
            !offered(&writable, "bash"),
            "off unless the agent enables it"
        );
        writable.enable_shell(Vec::new());
        assert!(offered(&writable, "bash"));
        let definition = writable
            .definitions()
            .into_iter()
            .find(|tool| tool["function"]["name"] == "bash")
            .unwrap();
        assert_eq!(
            definition["function"]["parameters"]["required"],
            json!(["command"])
        );
        assert_eq!(
            definition["function"]["parameters"]["properties"]["timeout_seconds"]["maximum"],
            600
        );
        let result = writable
            .execute(
                "bash",
                r#"{"cmd":"cat a.txt; touch b.txt; exit 4","timeout":30}"#,
                "b",
                &mut trace,
                None,
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 4);
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["output"], "x");
        assert!(root.path().join("b.txt").exists());
    }

    #[test]
    fn bash_arguments_are_validated_and_common_aliases_renamed() {
        let mut aliased = json!({"cmd":"npm test","timeout":30});
        assert!(normalize_tool_arguments("bash", &mut aliased));
        assert_eq!(aliased, json!({"command":"npm test","timeout_seconds":30}));
        assert!(validate_tool_arguments("bash", &aliased).is_ok());
        // Path aliases are not applied to a command.
        let mut path = json!({"command":"ls","file_path":"src"});
        assert!(!normalize_tool_arguments("bash", &mut path));
        assert!(
            validate_tool_arguments(
                "bash",
                &json!({"command":"ls","timeout_seconds":600,"description":"list"})
            )
            .is_ok()
        );
        let message = |arguments: Value| {
            format!(
                "{:#}",
                validate_tool_arguments("bash", &arguments).unwrap_err()
            )
        };
        assert!(message(json!({})).contains("missing field `command`"));
        assert!(message(json!({"command":""})).contains("command is empty"));
        assert!(message(json!({"command":"ls","timeout_seconds":0})).contains("at least 1"));
        assert!(
            message(json!({"command":"ls","timeout_seconds":-5}))
                .contains("bash arguments invalid")
        );
        assert!(message(json!({"command":"ls","path":"src"})).contains("unknown field `path`"));
        assert!(
            message(json!({"command":["npm","test"]}))
                .contains(r#"Use {"command", "timeout_seconds"?, "description"?}"#)
        );
    }
}
