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
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::trace::Trace;

mod patch_preview;
mod sandbox;

const FILE_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 8 * 1024;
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
}

pub(crate) fn sensitive_file(path: &Path) -> bool {
    sandbox::is_sensitive_path(path)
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
        })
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
        let mut tools = vec![
            definition(
                "list_dir",
                "List a workspace directory or an explicitly registered root. Use . for the workspace root.",
                path.clone(),
                &["path"],
            ),
            definition(
                "read_file",
                "Read a UTF-8 file from the workspace or an explicitly registered root, up to 64 KiB.",
                path,
                &["path"],
            ),
        ];
        if self.allow_edits {
            tools.push(definition(
                "edit_file",
                "Apply exact replacements atomically in a writable registered root. Use short unique strings copied from read_file. Batch changes to one file in edits.",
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
                "Create a new UTF-8 file at an unused path in a writable registered root.",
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
        match name {
            "list_dir" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                self.list(Path::new(&args.path))
                    .map(|result| (result, None, None))
            }
            "read_file" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                let (directory, name) = self.parent(Path::new(&args.path), false)?;
                let (content, _) = read_regular_with_policy(&directory, &name, self.check_sandbox)?;
                Ok((json!({"path":args.path,"content":content}), None, None))
            }
            "edit_file" if self.allow_edits => {
                let args: EditArgs = serde_json::from_str(encoded)?;
                self.edit(args, id, trace, approved_preimage_sha256)
                    .map(|(result, preview)| (result, preview, None))
            }
            "write_file" if self.allow_edits => {
                let args: WriteArgs = serde_json::from_str(encoded)?;
                self.write_new(args)
                    .map(|(result, preview)| (result, preview, None))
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
        let edits = match (args.edits, args.old, args.new) {
            (Some(edits), None, None) if (1..=32).contains(&edits.len()) => edits,
            (None, Some(old), Some(new)) => vec![Replacement { old, new }],
            _ => bail!("provide 1 to 32 replacements in edits"),
        };
        let mut replacement = original.clone();
        for (index, edit) in edits.into_iter().enumerate() {
            replacement = replace_unique(&replacement, &edit.old, &edit.new)
                .with_context(|| format!("replacement {}", index + 1))?;
        }
        ensure!(
            replacement.len() <= FILE_LIMIT,
            "edited file exceeds 64 KiB"
        );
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

    fn write_new(&self, args: WriteArgs) -> Result<(Value, Option<String>)> {
        ensure!(args.content.len() <= FILE_LIMIT, "new file exceeds 64 KiB");
        let (directory, name) = self.parent(Path::new(&args.path), true)?;
        self.stage(&directory, args.content.as_bytes(), 0o600, |temp| {
            fs::linkat(&directory, temp, &directory, &name, AtFlags::empty())
                .context("publish new file at an unused path")?;
            Ok(())
        })?;
        let preview = patch_preview::unified_diff(&args.path, None, &args.content);
        Ok((json!({"path":args.path,"created":true}), Some(preview)))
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
        let mut group = ProcessGroup(child.id().and_then(|id| Pid::from_raw(id as i32)));
        let stdout = child.stdout.take().context("missing check stdout")?;
        let stderr = child.stderr.take().context("missing check stderr")?;
        let local_limit = OUTPUT_LIMIT / 2 - 16;
        let execution = tokio::time::timeout(Duration::from_secs(45), async {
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
            Err(_) => bail!("project check exceeded 45 seconds"),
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

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type":"function",
        "function":{
            "name":name,"description":description,
            "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        }
    })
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
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FILE_LIMIT, "file exceeds 64 KiB");
    Ok((
        String::from_utf8(bytes).context("file is not UTF-8")?,
        metadata.permissions().mode(),
    ))
}

fn replace_unique(source: &str, old: &str, new: &str) -> Result<String> {
    ensure!(!old.is_empty(), "the old text must be nonempty");
    let index = source.find(old).context("old text does not match")?;
    ensure!(
        source.rfind(old) == Some(index),
        "old text matches more than once"
    );
    Ok(source.replacen(old, new, 1))
}

async fn limited_output(stream: impl AsyncRead + Unpin) -> std::io::Result<String> {
    limited_output_with_limit(stream, OUTPUT_LIMIT).await
}

async fn limited_output_with_limit(
    mut stream: impl AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<String> {
    // Checks usually print their diagnosis and pass/fail summary last.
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
        let rest = &buffer[take..count];
        let discard = (tail.len() + rest.len()).saturating_sub(half);
        truncated |= discard != 0;
        tail.drain(..discard);
        tail.extend(rest.iter().copied());
    }
    if truncated {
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

        let occupied = json!({"path":"value.txt","content":"replacement\n"}).to_string();
        assert!(
            workspace
                .execute_with_preview("write_file", &occupied, "write-error", &mut trace, None)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "same\n");

        let readonly = Workspace::open(root.path(), false, vec![]).unwrap();
        assert!(
            readonly
                .execute_with_preview("edit_file", &noop, "edit-denied", &mut trace, None)
                .await
                .is_err()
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

        workspace
            .write_new(WriteArgs {
                path: write_scope.to_string_lossy().into_owned(),
                content: "created".into(),
            })
            .unwrap();
        assert!(
            workspace
                .write_new(WriteArgs {
                    path: reference.join("new.md").to_string_lossy().into_owned(),
                    content: "no".into(),
                })
                .is_err()
        );
        assert!(
            workspace
                .write_new(WriteArgs {
                    path: allowed.join("other.md").to_string_lossy().into_owned(),
                    content: "no".into(),
                })
                .is_err()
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
        use std::net::TcpListener;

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

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let source = format!(
            r#"
#[cfg(test)]
mod sandbox_tests {{
    use std::net::{{SocketAddr, TcpStream}};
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
        let address = SocketAddr::from(([127, 0, 0, 1], {port}));
        assert!(TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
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
        drop(listener);
    }
}
