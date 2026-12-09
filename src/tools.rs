use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, FlockOperation, Mode, OFlags};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::trace::Trace;

mod patch_preview;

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
}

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
        })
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
                "Run the configured project check.",
                json!({}),
                &[],
            ));
        }
        tools
    }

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
    pub async fn execute_with_preview(
        &self,
        name: &str,
        encoded: &str,
        id: &str,
        trace: &mut Trace,
        approved_preimage_sha256: Option<&str>,
    ) -> Result<(Value, Option<String>)> {
        match name {
            "list_dir" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                self.list(Path::new(&args.path))
                    .map(|result| (result, None))
            }
            "read_file" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                let (directory, name) = self.parent(Path::new(&args.path), false)?;
                let (content, _) = read_regular(&directory, &name)?;
                Ok((json!({"path":args.path,"content":content}), None))
            }
            "edit_file" if self.allow_edits => {
                let args: EditArgs = serde_json::from_str(encoded)?;
                self.edit(args, id, trace, approved_preimage_sha256)
            }
            "write_file" if self.allow_edits => {
                let args: WriteArgs = serde_json::from_str(encoded)?;
                self.write_new(args)
            }
            "run_check" if !self.check.is_empty() => {
                let args: Value = serde_json::from_str(encoded)?;
                ensure!(
                    args.as_object().is_some_and(|map| map.is_empty()),
                    "run_check takes no arguments"
                );
                self.run_check().await.map(|result| (result, None))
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
        let (content, _) = read_regular(&directory, &name)?;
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
        let (original, mode) = read_regular(&directory, &name)?;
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
                read_regular(&directory, &name)?.0 == original,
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

    async fn run_check(&self) -> Result<Value> {
        let (program, path) = resolve_check_program(
            &self.check[0],
            std::env::var_os("PATH"),
            std::env::var_os("HOME"),
        )?;
        let mut child = Command::new(program)
            .args(&self.check[1..])
            .current_dir(&self.path)
            .env_clear()
            .env("PATH", path)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0)
            .spawn()
            .context("start project check")?;
        let mut group = ProcessGroup(child.id().and_then(|id| Pid::from_raw(id as i32)));
        let stdout = child.stdout.take().context("missing check stdout")?;
        let stderr = child.stderr.take().context("missing check stderr")?;
        let (status, stdout, stderr) = tokio::time::timeout(Duration::from_secs(45), async {
            tokio::try_join!(child.wait(), limited_output(stdout), limited_output(stderr))
        })
        .await
        .context("project check exceeded 45 seconds")??;
        group.0 = None;
        Ok(json!({"ok":status.success(),"exit_code":status.code(),"stdout":stdout,"stderr":stderr}))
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

fn read_regular(directory: &File, name: &OsStr) -> Result<(String, u32)> {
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

async fn limited_output(mut stream: impl AsyncRead + Unpin) -> std::io::Result<String> {
    // Checks usually print their diagnosis and pass/fail summary last.
    const HALF: usize = OUTPUT_LIMIT / 2;
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut buffer = [0; HALF];
    let mut truncated = false;
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let take = count.min(HALF - head.len());
        head.extend_from_slice(&buffer[..take]);
        let rest = &buffer[take..count];
        let discard = (tail.len() + rest.len()).saturating_sub(HALF);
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
        let result = workspace.run_check().await.unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["exit_code"], 1);
    }
}
