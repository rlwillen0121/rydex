use std::ffi::OsStr;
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

const FILE_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 8 * 1024;
const DIR_LIMIT: usize = 200;
static FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Workspace {
    root: File,
    pub path: PathBuf,
    allow_edits: bool,
    check: Vec<String>,
}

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
        let path = path.canonicalize().context("resolve workspace")?;
        let root = File::from(fs::open(
            &path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if allow_edits {
            fs::flock(&root, FlockOperation::NonBlockingLockExclusive)
                .context("another writable harness run owns this directory")?;
        }
        Ok(Self {
            root,
            path,
            allow_edits,
            check,
        })
    }

    pub fn definitions(&self) -> Vec<Value> {
        let path = json!({"path":{"type":"string"}});
        let mut tools = vec![
            definition(
                "list_dir",
                "List a workspace directory. Use . for the workspace root.",
                path.clone(),
                &["path"],
            ),
            definition(
                "read_file",
                "Read a UTF-8 workspace file up to 64 KiB.",
                path,
                &["path"],
            ),
        ];
        if self.allow_edits {
            tools.push(definition(
                "edit_file",
                "Apply exact replacements atomically. Use short unique strings copied from read_file. Batch changes to one file in edits.",
                json!({
                    "path":{"type":"string"},
                    "edits":{"type":"array","items":{"type":"object","properties":{
                        "old":{"type":"string"},"new":{"type":"string"}
                    },"required":["old","new"],"additionalProperties":false}}
                }),
                &["path", "edits"],
            ));
            tools.push(definition(
                "write_file",
                "Create a new UTF-8 file at an unused workspace path.",
                json!({"path":{"type":"string"},"content":{"type":"string"}}),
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
    ) -> Result<Value> {
        match name {
            "list_dir" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                self.list(Path::new(&args.path))
            }
            "read_file" => {
                let args: PathArgs = serde_json::from_str(encoded)?;
                let (directory, name) = self.parent(Path::new(&args.path))?;
                let (content, _) = read_regular(&directory, name)?;
                Ok(json!({"path":args.path,"content":content}))
            }
            "edit_file" if self.allow_edits => {
                let args: EditArgs = serde_json::from_str(encoded)?;
                self.edit(args, id, trace)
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
                self.run_check().await
            }
            _ => bail!("tool is unavailable: {name}"),
        }
    }

    fn directory(&self, path: &Path) -> Result<File> {
        // Open each directory relative to the prior descriptor, without following links.
        let mut directory = self.root.try_clone()?;
        for component in path.components() {
            let Component::Normal(part) = component else {
                if component == Component::CurDir {
                    continue;
                }
                bail!("path must be relative to the workspace");
            };
            ensure!(part != ".git", "Git internals are outside the tool scope");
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

    fn parent<'a>(&self, path: &'a Path) -> Result<(File, &'a OsStr)> {
        let name = path
            .file_name()
            .context("a relative file path is required")?;
        ensure!(name != ".git", "Git internals are outside the tool scope");
        let directory =
            self.directory(path.parent().context("a relative file path is required")?)?;
        Ok((directory, name))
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

    fn edit(&self, args: EditArgs, id: &str, trace: &mut Trace) -> Result<Value> {
        let (directory, name) = self.parent(Path::new(&args.path))?;
        let (original, mode) = read_regular(&directory, name)?;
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
        trace.record("edit_preimage", json!({
            "id":id, "path":args.path, "sha256":format!("{:x}", Sha256::digest(original.as_bytes())),
        }))?;
        self.stage(&directory, replacement.as_bytes(), mode, |temp| {
            ensure!(
                read_regular(&directory, name)?.0 == original,
                "file changed during edit"
            );
            fs::renameat(&directory, temp, &directory, name)?;
            Ok(())
        })?;
        Ok(json!({"path":args.path,"edited":true}))
    }

    fn write_new(&self, args: WriteArgs) -> Result<Value> {
        ensure!(args.content.len() <= FILE_LIMIT, "new file exceeds 64 KiB");
        let (directory, name) = self.parent(Path::new(&args.path))?;
        self.stage(&directory, args.content.as_bytes(), 0o600, |temp| {
            fs::linkat(&directory, temp, &directory, name, AtFlags::empty())
                .context("publish new file at an unused path")?;
            Ok(())
        })?;
        Ok(json!({"path":args.path,"created":true}))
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

    async fn run_check(&self) -> Result<Value> {
        let mut child = Command::new(&self.check[0])
            .args(&self.check[1..])
            .current_dir(&self.path)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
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
    let mut result = Vec::new();
    let mut buffer = [0; 4096];
    let mut truncated = false;
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let take = count.min(OUTPUT_LIMIT - result.len());
        result.extend_from_slice(&buffer[..take]);
        truncated |= take != count;
    }
    let mut text = String::from_utf8_lossy(&result).into_owned();
    if truncated {
        text.push_str("\n[output truncated]");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn exact_match_is_unambiguous_even_with_overlap() {
        assert!(replace_unique("aaa", "aa", "b").is_err());
        assert_eq!(replace_unique("abc", "bc", "b").unwrap(), "ab");
    }

    #[test]
    fn tools_reject_traversal_and_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), false, vec![]).unwrap();
        symlink("/etc", root.path().join("external")).unwrap();
        assert!(workspace.parent(Path::new("../outside")).is_err());
        assert!(workspace.parent(Path::new("external/passwd")).is_err());
        symlink("/etc/passwd", root.path().join("external_file")).unwrap();
        assert!(read_regular(&workspace.root, OsStr::new("external_file")).is_err());
    }
}
