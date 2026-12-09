//! Read-only view of the workspace's uncommitted Git changes.
//!
//! The harness runs `git` itself with a fixed argument vector; the model only
//! chooses a workspace path and two booleans. Git runs with a cleared
//! environment, without system or global configuration, with optional locks,
//! hooks, fsmonitor, external diff drivers and textconv disabled, so reading
//! changes cannot start a program the repository or user configured for diffs.
//! Clean/smudge filters named by `.gitattributes` still apply, as they do for
//! any `git diff` the user runs, but only drivers defined in the repository's
//! own `.git/config` can run, and the workspace tools cannot write there.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::{Workspace, read_regular_with_policy, sensitive_file};

/// Total text returned to the model: summary, untracked listing and diff.
const OUTPUT_BUDGET: usize = 48 * 1024;
/// Listing output (status, numstat) read from git before parsing.
const LISTING_LIMIT: usize = 1024 * 1024;
const STDERR_LIMIT: usize = 4 * 1024;
const MAX_FILES: usize = 200;
const MAX_UNTRACKED: usize = 200;
/// Untracked text files up to this size are shown in full as new files.
const UNTRACKED_CONTENT_BYTES: usize = 4 * 1024;
const MAX_UNTRACKED_CONTENTS: usize = 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitChangesArgs {
    path: Option<String>,
    staged: Option<bool>,
    stat_only: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Working tree and index against HEAD.
    All,
    /// Index against HEAD.
    Staged,
    /// Working tree against the index.
    Unstaged,
}

struct Output {
    success: bool,
    stdout: Vec<u8>,
    truncated: bool,
    stderr: String,
}

struct FileChange {
    path: String,
    status: String,
    added: Option<u64>,
    deleted: Option<u64>,
    withheld: bool,
}

impl Workspace {
    pub(super) async fn git_changes(&self, args: GitChangesArgs) -> Result<Value> {
        let requested = args.path.as_deref().unwrap_or(".");
        let (_, _, target) = self.resolve(Path::new(requested), false)?;
        let relative = target
            .strip_prefix(&self.path)
            .map_err(|_| anyhow::anyhow!("git_changes only covers the workspace"))?
            .to_path_buf();
        let pathspec: OsString = if relative.as_os_str().is_empty() {
            ".".into()
        } else {
            relative.clone().into_os_string()
        };
        let scope = match args.staged {
            None => Scope::All,
            Some(true) => Scope::Staged,
            Some(false) => Scope::Unstaged,
        };

        let top = self
            .git(&["rev-parse", "--show-prefix"], LISTING_LIMIT)
            .await?;
        if !top.success {
            ensure!(
                top.stderr
                    .to_ascii_lowercase()
                    .contains("not a git repository"),
                "git could not read the repository: {}",
                top.stderr
            );
            return Ok(json!({
                "repository": false,
                "message": "The workspace is not inside a Git repository, so there are no uncommitted changes to show.",
            }));
        }
        let prefix = String::from_utf8_lossy(&top.stdout).trim_end().to_owned();
        let head = self
            .git(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], 4096)
            .await?;
        let base = if head.success {
            "HEAD".to_owned()
        } else {
            // A repository without commits: compare with the empty tree.
            let empty = self
                .git(&["hash-object", "-t", "tree", "/dev/null"], 4096)
                .await?;
            ensure!(empty.success, "could not resolve the empty tree");
            String::from_utf8_lossy(&empty.stdout).trim().to_owned()
        };
        let mut diff_args: Vec<OsString> = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--relative",
        ]
        .map(OsString::from)
        .to_vec();
        match scope {
            Scope::All => diff_args.push(base.clone().into()),
            Scope::Staged => diff_args.extend(["--cached".into(), base.clone().into()]),
            Scope::Unstaged => {}
        }

        // Per-file status and line counts.
        let mut statuses = self
            .git_os(
                &with(&diff_args, &["--name-status", "-z"], &pathspec),
                LISTING_LIMIT,
            )
            .await?;
        ensure_success("git diff --name-status", &statuses)?;
        let numstat = self
            .git_os(
                &with(&diff_args, &["--numstat", "-z"], &pathspec),
                LISTING_LIMIT,
            )
            .await?;
        ensure_success("git diff --numstat", &numstat)?;
        let mut files = parse_name_status(&std::mem::take(&mut statuses.stdout));
        for (path, added, deleted) in parse_numstat(&numstat.stdout) {
            if let Some(file) = files.iter_mut().find(|file| file.path == path) {
                file.added = added;
                file.deleted = deleted;
            }
        }
        let mut notes = Vec::new();
        let listing_truncated = statuses.truncated || numstat.truncated;
        files.retain(|file| !self.private_state(&file.path));
        for file in &mut files {
            file.withheld = sensitive_file(&self.path.join(&file.path));
        }
        let mut more_files = 0;
        if files.len() > MAX_FILES {
            more_files = files.len() - MAX_FILES;
            files.truncate(MAX_FILES);
        }

        // Untracked files, listed by name.
        let mut untracked = Vec::new();
        let mut more_untracked = 0;
        if scope != Scope::Staged {
            let mut status_args: Vec<OsString> = [
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--ignore-submodules=dirty",
                "--",
            ]
            .map(OsString::from)
            .to_vec();
            status_args.push(pathspec.clone());
            let status = self.git_os(&status_args, LISTING_LIMIT).await?;
            ensure_success("git status", &status)?;
            for entry in status.stdout.split(|byte| *byte == 0) {
                let Some(path) = entry.strip_prefix(b"?? ") else {
                    continue;
                };
                let path = String::from_utf8_lossy(path);
                let Some(path) = path.strip_prefix(prefix.as_str()) else {
                    continue;
                };
                if path.is_empty() || self.private_state(path) {
                    continue;
                }
                if untracked.len() == MAX_UNTRACKED {
                    more_untracked += 1;
                } else {
                    untracked.push(path.to_owned());
                }
            }
            if status.truncated {
                notes.push("The untracked file listing was truncated.".to_owned());
            }
        }

        let added: u64 = files.iter().filter_map(|file| file.added).sum();
        let deleted: u64 = files.iter().filter_map(|file| file.deleted).sum();
        let changed = files.len() + more_files;
        let mut summary = format!(
            "{changed} file{} changed, {added} insertion{}(+), {deleted} deletion{}(-)",
            plural(changed),
            plural(added as usize),
            plural(deleted as usize),
        );
        if scope != Scope::Staged {
            let count = untracked.len() + more_untracked;
            summary.push_str(&format!("; {count} untracked file{}", plural(count)));
        }
        if more_files > 0 {
            notes.push(format!(
                "{more_files} more changed files are not listed; narrow with path."
            ));
        }
        if more_untracked > 0 {
            notes.push(format!(
                "{more_untracked} more untracked files are not listed."
            ));
        }
        if listing_truncated {
            notes.push("The changed-file listing was truncated.".to_owned());
        }
        let withheld = files.iter().filter(|file| file.withheld).count();
        if withheld > 0 {
            notes.push(format!(
                "{withheld} credential-like file{} listed without content.",
                plural(withheld)
            ));
        }
        if !head.success {
            notes.push(
                "The repository has no commits yet; changes are shown against an empty tree."
                    .to_owned(),
            );
        }

        let file_values = files
            .iter()
            .map(|file| {
                let mut value = json!({"path":file.path,"status":file.status});
                match (file.added, file.deleted) {
                    (Some(added), Some(deleted)) => {
                        value["added"] = json!(added);
                        value["deleted"] = json!(deleted);
                    }
                    _ => value["binary"] = json!(true),
                }
                if file.withheld {
                    value["content_withheld"] = json!(true);
                }
                value
            })
            .collect::<Vec<_>>();
        let mut result = json!({
            "repository": true,
            "scope": match scope {
                Scope::All if head.success => "staged and unstaged changes against HEAD",
                Scope::All => "staged and unstaged changes (no commits yet)",
                Scope::Staged => "staged changes against HEAD",
                Scope::Unstaged => "unstaged changes (working tree against the index)",
            },
            "path": requested,
            "summary": summary,
            "files": file_values,
        });
        if scope != Scope::Staged {
            result["untracked"] = json!(untracked);
        }

        let mut truncated = false;
        if !args.stat_only.unwrap_or(false) {
            let used = result.to_string().len() + notes.iter().map(String::len).sum::<usize>();
            let mut budget = OUTPUT_BUDGET.saturating_sub(used).max(1024);
            let mut diff = String::new();
            let shown = files
                .iter()
                .filter(|file| !file.withheld)
                .map(|file| OsString::from(&file.path))
                .collect::<Vec<_>>();
            if !shown.is_empty() {
                let mut patch_args = diff_args.clone();
                patch_args.push("--".into());
                patch_args.extend(shown);
                let patch = self.git_os(&patch_args, budget).await?;
                ensure_success("git diff", &patch)?;
                diff = String::from_utf8_lossy(&patch.stdout).into_owned();
                truncated |= patch.truncated;
                budget = budget.saturating_sub(patch.stdout.len());
            }
            if !truncated {
                let mut shown_untracked = 0;
                for path in &untracked {
                    if shown_untracked == MAX_UNTRACKED_CONTENTS || budget < 256 {
                        break;
                    }
                    let Some(block) = self.untracked_block(path) else {
                        continue;
                    };
                    if block.len() > budget {
                        truncated = true;
                        break;
                    }
                    budget -= block.len();
                    diff.push_str(&block);
                    shown_untracked += 1;
                }
            }
            if truncated {
                diff.push_str(
                    "\n[diff truncated at 48 KiB; narrow it with path, or use stat_only for the summary]\n",
                );
            }
            result["diff"] = json!(diff);
        }
        result["truncated"] = json!(truncated || listing_truncated);
        if !notes.is_empty() {
            result["notes"] = json!(notes);
        }
        Ok(result)
    }

    /// A small untracked text file shown as a new-file diff, if it is safe to show.
    fn untracked_block(&self, path: &str) -> Option<String> {
        if sensitive_file(&self.path.join(path)) {
            return None;
        }
        let (directory, name) = self.parent(Path::new(path), false).ok()?;
        let metadata =
            rustix::fs::statat(&directory, &name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if metadata.st_size < 0 || metadata.st_size as usize > UNTRACKED_CONTENT_BYTES {
            return None;
        }
        let (content, _) = read_regular_with_policy(&directory, &name, self.check_sandbox).ok()?;
        if content.contains('\0') {
            return None;
        }
        let lines = content.lines().count();
        let mut block = format!(
            "diff --git a/{path} b/{path}\nnew file (untracked)\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{lines} @@\n"
        );
        for line in content.lines() {
            block.push('+');
            block.push_str(line);
            block.push('\n');
        }
        if !content.is_empty() && !content.ends_with('\n') {
            block.push_str("\\ No newline at end of file\n");
        }
        Some(block)
    }

    fn private_state(&self, relative: &str) -> bool {
        let absolute = self.path.join(relative);
        self.protected_state
            .iter()
            .any(|private| absolute.starts_with(private))
            || Path::new(relative)
                .components()
                .any(|component| component.as_os_str() == ".git")
    }

    async fn git(&self, args: &[&str], limit: usize) -> Result<Output> {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        self.git_os(&args, limit).await
    }

    async fn git_os(&self, args: &[OsString], limit: usize) -> Result<Output> {
        let mut command = Command::new("git");
        command
            .args([
                "--no-pager",
                "--literal-pathspecs",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.pager=cat",
                "-c",
                "color.ui=false",
                "-c",
                "diff.noprefix=false",
                "-c",
                "diff.mnemonicPrefix=false",
                "-c",
                "diff.relative=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "status.relativePaths=false",
            ])
            .args(args)
            .current_dir(&self.path)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // macOS's /usr/bin/git is a shim that locates the developer tools.
        if let Some(developer) = std::env::var_os("DEVELOPER_DIR") {
            command.env("DEVELOPER_DIR", developer);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bail!("git is not installed, so uncommitted changes cannot be shown")
            }
            Err(error) => return Err(error).context("start git"),
        };
        let stdout = child.stdout.take().context("missing git stdout")?;
        let stderr = child.stderr.take().context("missing git stderr")?;
        let run = async {
            let ((stdout, truncated), (stderr, _)) = tokio::try_join!(
                read_bounded(stdout, limit),
                read_bounded(stderr, STDERR_LIMIT)
            )?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(Output {
                success: status.success(),
                stdout,
                truncated,
                stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
            })
        };
        match tokio::time::timeout(GIT_TIMEOUT, run).await {
            Ok(output) => output.context("run git"),
            Err(_) => bail!(
                "git did not finish within {} seconds",
                GIT_TIMEOUT.as_secs()
            ),
        }
    }
}

/// Read at most `limit` bytes, then keep draining so the writer never blocks.
async fn read_bounded(
    mut stream: impl AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buffer = [0; 8 * 1024];
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let take = count.min(limit.saturating_sub(kept.len()));
        kept.extend_from_slice(&buffer[..take]);
        truncated |= take < count;
    }
    if truncated {
        // Keep whole lines and whole characters.
        if let Some(end) = kept.iter().rposition(|byte| *byte == b'\n') {
            kept.truncate(end + 1);
        }
    }
    Ok((kept, truncated))
}

fn with(base: &[OsString], extra: &[&str], pathspec: &OsString) -> Vec<OsString> {
    let mut args = base.to_vec();
    args.extend(extra.iter().map(OsString::from));
    args.push("--".into());
    args.push(pathspec.clone());
    args
}

fn ensure_success(what: &str, output: &Output) -> Result<()> {
    ensure!(
        output.success,
        "{what} failed: {}",
        if output.stderr.is_empty() {
            "no details"
        } else {
            output.stderr.as_str()
        }
    );
    Ok(())
}

/// `--name-status -z` without renames: `STATUS\0PATH\0` pairs.
fn parse_name_status(data: &[u8]) -> Vec<FileChange> {
    let mut fields = data
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        files.push(FileChange {
            path: String::from_utf8_lossy(path).into_owned(),
            status: String::from_utf8_lossy(status).into_owned(),
            added: None,
            deleted: None,
            withheld: false,
        });
    }
    files
}

/// `--numstat -z` without renames: `ADDED\tDELETED\tPATH\0`; binary files use `-`.
fn parse_numstat(data: &[u8]) -> Vec<(String, Option<u64>, Option<u64>)> {
    data.split(|byte| *byte == 0)
        .filter_map(|record| {
            let record = String::from_utf8_lossy(record);
            let mut parts = record.splitn(3, '\t');
            let added = parts.next()?;
            let deleted = parts.next()?;
            let path = parts.next()?;
            Some((path.to_owned(), added.parse().ok(), deleted.parse().ok()))
        })
        .collect()
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use serde_json::{Value, json};

    use crate::tools::Workspace;
    use crate::trace::Trace;

    fn git(directory: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        let work = root.path().join("work").canonicalize().unwrap();
        git(&work, &["init", "-q"]);
        std::fs::create_dir(work.join("src")).unwrap();
        std::fs::write(work.join("src/lib.rs"), "fn one() {}\nfn two() {}\n").unwrap();
        std::fs::write(work.join("README.md"), "# Demo\n").unwrap();
        std::fs::write(work.join(".env"), "API_KEY=committed\n").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "initial"]);
        (root, work)
    }

    async fn changes(workspace: &Workspace, arguments: Value) -> anyhow::Result<Value> {
        let scratch = tempfile::tempdir().unwrap();
        let mut trace = Trace::create(&scratch.path().join("trace.jsonl")).unwrap();
        workspace
            .execute(
                "git_changes",
                &arguments.to_string(),
                "git",
                &mut trace,
                None,
            )
            .await
    }

    fn file<'a>(result: &'a Value, path: &str) -> &'a Value {
        result["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == path)
            .unwrap_or_else(|| panic!("{path} missing from {result}"))
    }

    #[tokio::test]
    async fn shows_staged_unstaged_and_untracked_changes_without_secrets() {
        let (_root, work) = repository();
        std::fs::write(work.join("src/lib.rs"), "fn one() {}\nfn three() {}\n").unwrap();
        std::fs::write(work.join("README.md"), "# Demo\n\nStaged line.\n").unwrap();
        git(&work, &["add", "README.md"]);
        std::fs::write(work.join(".env"), "API_KEY=changed-secret\n").unwrap();
        std::fs::write(work.join("notes.txt"), "new untracked note\n").unwrap();
        std::fs::write(work.join(".env.local"), "TOKEN=untracked-secret\n").unwrap();
        let workspace = Workspace::open(&work, false, Vec::new()).unwrap();

        let all = changes(&workspace, json!({})).await.unwrap();
        assert_eq!(all["repository"], true);
        assert_eq!(all["scope"], "staged and unstaged changes against HEAD");
        assert_eq!(file(&all, "src/lib.rs")["status"], "M");
        assert_eq!(file(&all, "src/lib.rs")["added"], 1);
        assert_eq!(file(&all, "src/lib.rs")["deleted"], 1);
        assert_eq!(file(&all, "README.md")["added"], 2);
        assert_eq!(file(&all, ".env")["content_withheld"], true);
        let untracked = all["untracked"].as_array().unwrap();
        assert!(untracked.contains(&json!("notes.txt")));
        let diff = all["diff"].as_str().unwrap();
        assert!(
            diff.contains("diff --git a/src/lib.rs b/src/lib.rs"),
            "{diff}"
        );
        assert!(diff.contains("-fn two() {}\n+fn three() {}"), "{diff}");
        assert!(diff.contains("+Staged line."), "{diff}");
        assert!(diff.contains("+++ b/notes.txt\n@@ -0,0 +1,1 @@\n+new untracked note"));
        let encoded = all.to_string();
        assert!(!encoded.contains("changed-secret"), "{encoded}");
        assert!(!encoded.contains("untracked-secret"), "{encoded}");
        assert!(
            all["summary"]
                .as_str()
                .unwrap()
                .starts_with("3 files changed, 4 insertions(+), 2 deletions(-)")
        );
        assert_eq!(all["truncated"], false);

        let staged = changes(&workspace, json!({"staged":true})).await.unwrap();
        assert_eq!(staged["files"].as_array().unwrap().len(), 1);
        assert_eq!(file(&staged, "README.md")["status"], "M");
        assert!(staged.get("untracked").is_none());

        let unstaged = changes(&workspace, json!({"staged":false})).await.unwrap();
        assert!(
            unstaged["files"]
                .as_array()
                .unwrap()
                .iter()
                .all(|file| file["path"] != "README.md")
        );
        file(&unstaged, "src/lib.rs");

        let narrowed = changes(&workspace, json!({"path":"src","stat_only":true}))
            .await
            .unwrap();
        assert_eq!(narrowed["files"].as_array().unwrap().len(), 1);
        assert!(narrowed.get("diff").is_none());
        assert_eq!(narrowed["untracked"], json!([]));
    }

    #[tokio::test]
    async fn rejects_paths_outside_the_workspace_and_git_internals() {
        let (_root, work) = repository();
        let workspace = Workspace::open(&work, false, Vec::new()).unwrap();
        for path in ["../", ".git", "/etc", "src/../../x"] {
            assert!(
                changes(&workspace, json!({"path":path})).await.is_err(),
                "{path}"
            );
        }
        // Flags cannot be smuggled in as a path: it is a literal pathspec.
        let literal = changes(&workspace, json!({"path":"--output=/tmp/x"}))
            .await
            .unwrap();
        assert_eq!(literal["files"], json!([]));
    }

    #[tokio::test]
    async fn a_plain_directory_is_reported_as_not_a_repository() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), false, Vec::new()).unwrap();
        let result = changes(&workspace, json!({})).await.unwrap();
        assert_eq!(result["repository"], false);
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not inside a Git repository")
        );
    }

    #[tokio::test]
    async fn configured_diff_programs_hooks_and_fsmonitor_never_run() {
        let (root, work) = repository();
        let marker = root.path().join("ran");
        let script = root.path().join("tool.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran >> '{}'\n", marker.display()),
        )
        .unwrap();
        let executable = |path: &Path| {
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        executable(&script);
        let hooks = root.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        for hook in ["post-index-change", "pre-commit"] {
            std::fs::copy(&script, hooks.join(hook)).unwrap();
            executable(&hooks.join(hook));
        }
        let script = script.to_str().unwrap();
        for (key, value) in [
            ("diff.external", script),
            ("diff.demo.textconv", script),
            ("diff.demo.command", script),
            ("core.fsmonitor", script),
            ("core.pager", script),
            ("core.hooksPath", hooks.to_str().unwrap()),
        ] {
            git(&work, &["config", key, value]);
        }
        std::fs::write(work.join(".gitattributes"), "*.rs diff=demo\n").unwrap();
        std::fs::write(work.join("src/lib.rs"), "fn changed() {}\n").unwrap();
        let workspace = Workspace::open(&work, false, Vec::new()).unwrap();
        let result = changes(&workspace, json!({})).await.unwrap();
        assert!(
            result["diff"]
                .as_str()
                .unwrap()
                .contains("+fn changed() {}")
        );
        assert!(!marker.exists(), "a configured program ran");
        // The fixture is live: an ordinary `git diff` here runs the driver.
        Command::new("git")
            .args(["diff"])
            .current_dir(&work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(marker.exists(), "the fixture's diff driver never runs");
    }

    #[tokio::test]
    async fn large_diffs_are_truncated_with_a_note() {
        let (_root, work) = repository();
        let big = (0..6_000)
            .map(|line| format!("line {line} with some padding text\n"))
            .collect::<String>();
        std::fs::write(work.join("src/lib.rs"), &big).unwrap();
        let workspace = Workspace::open(&work, false, Vec::new()).unwrap();
        let result = changes(&workspace, json!({})).await.unwrap();
        assert_eq!(result["truncated"], true);
        let diff = result["diff"].as_str().unwrap();
        assert!(diff.len() <= super::OUTPUT_BUDGET, "{}", diff.len());
        assert!(diff.ends_with("use stat_only for the summary]\n"));
        assert_eq!(file(&result, "src/lib.rs")["added"], 6_000);
        assert!(result.to_string().len() < super::OUTPUT_BUDGET + 4 * 1024);
    }

    #[tokio::test]
    async fn a_workspace_below_the_repository_root_sees_only_its_own_changes() {
        let (_root, work) = repository();
        std::fs::write(work.join("README.md"), "# Changed outside\n").unwrap();
        std::fs::write(work.join("src/lib.rs"), "fn inside() {}\n").unwrap();
        std::fs::write(work.join("src/new.rs"), "fn new() {}\n").unwrap();
        std::fs::write(work.join("outside.txt"), "untracked outside\n").unwrap();
        let workspace = Workspace::open(&work.join("src"), false, Vec::new()).unwrap();
        let result = changes(&workspace, json!({})).await.unwrap();
        assert_eq!(result["files"].as_array().unwrap().len(), 1, "{result}");
        assert_eq!(file(&result, "lib.rs")["status"], "M");
        assert_eq!(result["untracked"], json!(["new.rs"]));
        let diff = result["diff"].as_str().unwrap();
        assert!(diff.contains("diff --git a/lib.rs b/lib.rs"), "{diff}");
        assert!(
            !diff.contains("README") && !diff.contains("outside"),
            "{diff}"
        );
    }

    #[tokio::test]
    async fn a_repository_without_commits_compares_with_the_empty_tree() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().canonicalize().unwrap();
        git(&work, &["init", "-q"]);
        std::fs::write(work.join("a.txt"), "staged\n").unwrap();
        git(&work, &["add", "a.txt"]);
        let workspace = Workspace::open(&work, false, Vec::new()).unwrap();
        let result = changes(&workspace, json!({})).await.unwrap();
        assert_eq!(file(&result, "a.txt")["status"], "A");
        assert!(result["diff"].as_str().unwrap().contains("+staged"));
    }
}
