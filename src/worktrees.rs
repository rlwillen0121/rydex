//! Managed git worktrees for harness tasks.
//!
//! Every managed worktree lives at `<data_dir>/worktrees/<project-hash>/<slug>`
//! on branch `harness/<project-hash>/<slug>`, created from the repository HEAD.
//! `<project-hash>` is the first 8 hex chars of the sha256 of the canonical
//! repository root path. Only slugs inside that scope are ever created,
//! inspected, merged, or discarded; git itself does all repository mutations
//! and no shell is involved.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
    pub managed: bool,
}

const SLUG_MAX: usize = 48;

fn valid_slug(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    !name.is_empty()
        && name.len() <= SLUG_MAX
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn validate_selector(selector: &str) -> Result<()> {
    ensure!(
        valid_slug(selector),
        "selector {selector:?} is not a valid managed name; use lowercase letters, digits, and dashes"
    );
    Ok(())
}

fn resolve_selector<'a>(root: &Path, selector: &'a str) -> Result<&'a str> {
    let prefix = format!("harness/{}/", project_hash(root));
    let name = selector.strip_prefix("refs/heads/").unwrap_or(selector);
    let name = name.strip_prefix(&prefix).unwrap_or(name);
    validate_selector(name)?;
    Ok(name)
}

/// Run git with an explicit argument vector (no shell). Diagnostics stay
/// limited to git's own output.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(text)
}

fn repo_root(root: &Path) -> Result<PathBuf> {
    let canonical = root
        .canonicalize()
        .with_context(|| format!("cannot access repository root {}", root.display()))?;
    let top = git(&canonical, &["rev-parse", "--show-toplevel"])?
        .trim()
        .to_string();
    let top = PathBuf::from(top)
        .canonicalize()
        .context("resolve git repository top level")?;
    ensure!(
        top == canonical,
        "{} is not the top level of a git repository",
        root.display()
    );
    Ok(canonical)
}

fn project_hash(root: &Path) -> String {
    let digest = format!("{:x}", Sha256::digest(root.to_string_lossy().as_bytes()));
    digest[..8].to_string()
}

fn list_parsed(root: &Path) -> Result<Vec<Worktree>> {
    let raw = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let mut out: Vec<Worktree> = Vec::new();
    let mut current: Option<Worktree> = None;
    for token in raw.split('\0') {
        if let Some(path) = token.strip_prefix("worktree ") {
            if let Some(worktree) = current.take() {
                out.push(worktree);
            }
            current = Some(Worktree {
                path: PathBuf::from(path),
                branch: None,
                head: String::new(),
                managed: false,
            });
        } else if let Some(worktree) = current.as_mut() {
            if let Some(head) = token.strip_prefix("HEAD ") {
                worktree.head = head.to_string();
            } else if let Some(branch) = token.strip_prefix("branch ") {
                worktree.branch = Some(branch.to_string());
            }
        }
    }
    if let Some(worktree) = current {
        out.push(worktree);
    }
    let prefix = format!("refs/heads/harness/{}/", project_hash(root));
    for worktree in &mut out {
        if let Some(branch) = worktree.branch.as_deref() {
            worktree.managed = branch.strip_prefix(&prefix).is_some_and(valid_slug);
        }
    }
    Ok(out)
}

fn find(root: &Path, selector: &str) -> Result<Worktree> {
    let branch = format!("refs/heads/harness/{}/{}", project_hash(root), selector);
    list_parsed(root)?
        .into_iter()
        .find(|worktree| worktree.branch.as_deref() == Some(branch.as_str()))
        .ok_or_else(|| anyhow::anyhow!("no managed worktree named {selector:?}"))
}

fn is_clean(dir: &Path) -> Result<bool> {
    Ok(git(dir, &["status", "--porcelain"])?.trim().is_empty())
}

pub fn list(root: &Path) -> Result<Vec<Worktree>> {
    list_parsed(&repo_root(root)?)
}

pub fn create(root: &Path, data: &Path, name: &str, base: &str) -> Result<Worktree> {
    validate_selector(name)?;
    let root = repo_root(root)?;
    let dir = data.join("worktrees").join(project_hash(&root));
    let path = dir.join(name);
    ensure!(
        !path.exists(),
        "worktree path {} already exists",
        path.display()
    );
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let branch = format!("harness/{}/{}", project_hash(&root), name);
    let path = path.to_str().context("worktree path is not valid UTF-8")?;
    // New branch from the requested repository HEAD; the branch is retained.
    git(&root, &["worktree", "add", "-b", &branch, path, base])?;
    find(&root, name)
}

pub fn diff(root: &Path, selector: &str) -> Result<String> {
    let root = repo_root(root)?;
    let selector = resolve_selector(&root, selector)?;
    let worktree = find(&root, selector)?;
    let branch = worktree
        .branch
        .clone()
        .context("managed worktree lost its branch")?;
    let base = git(&root, &["merge-base", "HEAD", &branch])?
        .trim()
        .to_string();
    let commits = git(&root, &["log", "--oneline", &format!("{base}..{branch}")])?;
    let dirty = git(
        &worktree.path,
        &["diff", "--no-ext-diff", "--no-textconv", &base, "--"],
    )?;
    let untracked = git(
        &worktree.path,
        &["ls-files", "--others", "--exclude-standard"],
    )?;
    Ok(format!(
        "merge base with HEAD: {base}\n\
         commits since merge base:\n{}\n\
         patch:\n{}\n\
         untracked files:\n{}",
        commits.trim_end(),
        dirty.trim_end(),
        untracked.trim_end()
    ))
}

pub fn merge(root: &Path, selector: &str, snapshot: bool) -> Result<String> {
    let root = repo_root(root)?;
    let selector = resolve_selector(&root, selector)?;
    let worktree = find(&root, selector)?;
    let branch = worktree
        .branch
        .clone()
        .context("managed worktree lost its branch")?;
    let _target_lock = crate::tools::Workspace::open(&root, true, Vec::new())?;
    let _source_lock = crate::tools::Workspace::open(&worktree.path, true, Vec::new())?;
    ensure!(is_clean(&root)?, "repository has uncommitted changes");
    git(&root, &["merge-base", "--is-ancestor", "HEAD", &branch])
        .context("target cannot fast-forward to the worktree")?;
    if !is_clean(&worktree.path)? {
        ensure!(
            snapshot,
            "source worktree has uncommitted changes; use --snapshot after reviewing the diff"
        );
        git(&worktree.path, &["diff", "--check", "HEAD"])?;
        git(&worktree.path, &["add", "-A", "--", "."])?;
        git(
            &worktree.path,
            &["commit", "-m", &format!("Save report {selector}")],
        )?;
    }
    let report = git(&root, &["merge", "--ff-only", &branch])?;
    Ok(report.trim_end().to_string())
}

pub fn discard(root: &Path, selector: &str) -> Result<()> {
    let root = repo_root(root)?;
    let selector = resolve_selector(&root, selector)?;
    let worktree = find(&root, selector)?;
    let path = worktree
        .path
        .to_str()
        .context("worktree path is not valid UTF-8")?;
    // Plain removal: git refuses dirty worktrees, and neither the branch nor
    // any commits it holds are deleted.
    git(&root, &["worktree", "remove", path])?;
    Ok(())
}
